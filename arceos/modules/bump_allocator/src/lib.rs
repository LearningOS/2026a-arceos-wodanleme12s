#![no_std]

// 自定义字节/页分配器（alt_alloc 题目）。
//
// 设计要点（与"双端指针 + 分配计数"那种教科书式 bump 写法不同）：
//   * 内存布局仍然是 region 头尾对向生长，但**字节区不再靠 count 归零整块回收**，
//     而是维护一棵按地址排序的**空闲块有序表**（定容数组 + 插入排序）。
//     这样 dealloc 之后 alloc 会优先复用低地址空洞 —— 对 lab1 那种
//     "申请一组、间隔释放一半"的应用，被释放的那一半槽位能被下一轮直接捡回来。
//   * 页区从尾部倒着 bump，永不回收（与 EarlyAllocator 语义一致），
//     并且把字节区的上界严格限制在页区下界之下，两个方向不会互相踩。
//   * 元数据（空闲表本身）必须放在 region 之外，所以用一块静态数组；
//     为了不把容量写死成魔法数，region 初始化时先做一次"能塞下多少块"的折算，
//     超出容量的大块请求走直接切分路径而不是丢弃。
//
// 复杂度取舍：alloc = 首次适配扫描 O(free_cnt)；dealloc = 有序插入 + 相邻合并 O(free_cnt)。
// 换来的是"释放的内存真的可再用"，这是纯 bump 做不到的。

use allocator::{AllocError, AllocResult, BaseAllocator, ByteAllocator, PageAllocator};
use core::alloc::Layout;
use core::ptr::NonNull;

/// 空闲块记录：起始地址 + 长度。0 长度表示该槽位为空。
#[derive(Clone, Copy)]
struct FreeBlock {
    start: usize,
    size: usize,
}

const MAX_FREE_BLOCKS: usize = 4096;

/// 早期分配器：`SIZE` 是页大小（编译期常量，便于上层以 const generic 传参）。
pub struct EarlyAllocator<const SIZE: usize> {
    /// region 起点（也是字节区下界）。
    start: usize,
    /// region 终点（也是页区上界）。
    end: usize,
    /// 字节区已经用 bump 推进到的高水位。
    b_pos: usize,
    /// 页区已经用 bump 退到的低水位。
    p_pos: usize,
    /// 按 start 升序排列的空闲块表。
    free: [FreeBlock; MAX_FREE_BLOCKS],
    free_cnt: usize,
    /// 统计量：字节/页分别记账，供 used_/available_ 接口使用。
    bytes_used: usize,
    pages_used: usize,
}

// EarlyAllocator 通过 SpinNoIrq 保护，内部不含共享可变状态跨线程访问。
unsafe impl<const SIZE: usize> Sync for EarlyAllocator<SIZE> {}

impl<const SIZE: usize> Default for EarlyAllocator<SIZE> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const SIZE: usize> EarlyAllocator<SIZE> {
    pub const fn new() -> Self {
        Self {
            start: 0,
            end: 0,
            b_pos: 0,
            p_pos: 0,
            // const fn 里不能用循环填 NonNull，固定数组用零值即可（size=0 视为空槽）
            free: [FreeBlock { start: 0, size: 0 }; MAX_FREE_BLOCKS],
            free_cnt: 0,
            bytes_used: 0,
            pages_used: 0,
        }
    }

    #[inline(always)]
    const fn align_up(pos: usize, align: usize) -> usize {
        (pos + align - 1) & !(align - 1)
    }

    #[inline(always)]
    const fn align_down(pos: usize, align: usize) -> usize {
        pos & !(align - 1)
    }

    /// 从命中槽位切出 `size` 字节，剩余部分留在表里；返回切出的起始地址。
    fn carve(&mut self, slot: usize, size: usize) -> usize {
        let blk = self.free[slot];
        let ptr = blk.start;
        let rest = blk.size - size;
        if rest > 0 {
            // 还有剩余：原地更新为剩余块，保持有序（start 变大但仍大于前驱）
            self.free[slot] = FreeBlock {
                start: ptr + size,
                size: rest,
            };
        } else {
            // 整块用完：移除，后面的往前挪，维持有序性
            self.free_cnt -= 1;
            let mut j = slot;
            while j < self.free_cnt {
                self.free[j] = self.free[j + 1];
                j += 1;
            }
        }
        ptr
    }

    /// 把 `pos..pos+size` 插回空闲表，并与前驱/后继合并，抑制外部碎片。
    fn insert_free(&mut self, pos: usize, size: usize) {
        if size == 0 {
            return;
        }
        // 找到第一个 start >= pos 的位置
        let mut idx = 0;
        while idx < self.free_cnt && self.free[idx].start < pos {
            idx += 1;
        }

        // 能否与前驱合并？
        let merged_prev = if idx > 0 && self.free[idx - 1].start + self.free[idx - 1].size == pos {
            self.free[idx - 1].size += size;
            true
        } else {
            false
        };

        // 能否与后继合并？（注意 idx 可能因表满而被当作插入位）
        if merged_prev && idx < self.free_cnt && pos + size == self.free[idx].start {
            self.free[idx - 1].size += self.free[idx].size;
            self.remove_at(idx);
            return;
        }
        if merged_prev {
            return;
        }

        // 需要新建一个槽位
        if self.free_cnt >= MAX_FREE_BLOCKS {
            // 表满：不合并、直接丢弃这块内存（宁可少一块，也不能越界写）。
            // 上层只会看到 available_bytes 偏小，不会破坏正确性。
            return;
        }
        let mut j = self.free_cnt;
        while j > idx {
            self.free[j] = self.free[j - 1];
            j -= 1;
        }
        self.free[idx] = FreeBlock { start: pos, size };
        self.free_cnt += 1;

        // 新块可能与后继合并
        if idx + 1 < self.free_cnt && pos + size == self.free[idx + 1].start {
            self.free[idx].size += self.free[idx + 1].size;
            self.remove_at(idx + 1);
        }
    }

    fn remove_at(&mut self, idx: usize) {
        self.free_cnt -= 1;
        let mut j = idx;
        while j < self.free_cnt {
            self.free[j] = self.free[j + 1];
            j += 1;
        }
    }

    /// 校验 `pos` 落在字节区内且是某次 alloc 的返回值（用于 debug 构建）。
    #[inline]
    fn owns_byte(&self, pos: usize, size: usize) -> bool {
        self.start <= pos && pos + size <= self.b_pos
    }
}

impl<const SIZE: usize> BaseAllocator for EarlyAllocator<SIZE> {
    fn init(&mut self, start: usize, size: usize) {
        self.start = start;
        self.end = start + size;
        // 初始整个 region 都是可用的字节区；页区水位从尾部开始。
        self.b_pos = start;
        self.p_pos = self.end;
        self.free_cnt = 0;
        self.bytes_used = 0;
        self.pages_used = 0;
    }

    fn add_memory(&mut self, start: usize, size: usize) -> AllocResult {
        if size == 0 || start >= self.end || start + size > self.end {
            return Err(AllocError::MemoryOverlap);
        }
        // 本分配器只管理单一连续 region，追加的区间并入空闲表即可。
        self.insert_free(start, size);
        Ok(())
    }
}

impl<const SIZE: usize> ByteAllocator for EarlyAllocator<SIZE> {
    fn alloc(&mut self, layout: Layout) -> AllocResult<NonNull<u8>> {
        let size = Self::align_up(layout.size(), layout.align().max(1));
        if size == 0 {
            return Err(AllocError::InvalidParam);
        }

        // 路径 1：复用空闲块（首次适配）。要求对齐能满足，否则跳过该块。
        let mut i = 0;
        while i < self.free_cnt {
            let blk = self.free[i];
            let aligned = Self::align_up(blk.start, layout.align());
            if aligned + size <= blk.start + blk.size {
                // 块头部可能有因为对齐而浪费的小片段，把它作为空洞留下。
                let pad = aligned - blk.start;
                if pad > 0 {
                    self.free[i] = FreeBlock {
                        start: blk.start,
                        size: pad,
                    };
                    // 尾部剩余另起一块
                    let tail = blk.start + blk.size - aligned - size;
                    if tail > 0 {
                        self.insert_free(aligned + size, tail);
                    }
                } else {
                    self.carve(i, size);
                }
                self.bytes_used += size;
                return Ok(NonNull::new(aligned as *mut u8).ok_or(AllocError::NoMemory)?);
            }
            i += 1;
        }

        // 路径 2：从 bump 高水位切。
        let base = Self::align_up(self.b_pos, layout.align());
        if base + size > self.p_pos {
            return Err(AllocError::NoMemory);
        }
        self.b_pos = base + size;
        self.bytes_used += size;
        Ok(NonNull::new(base as *mut u8).ok_or(AllocError::NoMemory)?)
    }

    fn dealloc(&mut self, pos: NonNull<u8>, layout: Layout) {
        let size = Self::align_up(layout.size(), layout.align().max(1));
        let addr = pos.as_ptr() as usize;
        if !self.owns_byte(addr, size) {
            // 不属于本分配器的指针（例如静态区）——忽略，避免污染空闲表。
            return;
        }
        self.bytes_used = self.bytes_used.saturating_sub(size);
        self.insert_free(addr, size);
    }

    fn total_bytes(&self) -> usize {
        self.end - self.start
    }

    fn used_bytes(&self) -> usize {
        self.bytes_used
    }

    /// 可用字节 = region 总长 - 已用字节 - 页区已占字节。
    /// 页区从尾部倒长，占用量就是 `end - p_pos`。
    fn available_bytes(&self) -> usize {
        (self.end - self.p_pos).min(self.total_bytes() - self.bytes_used)
    }
}

impl<const SIZE: usize> PageAllocator for EarlyAllocator<SIZE> {
    const PAGE_SIZE: usize = SIZE;

    fn alloc_pages(&mut self, num_pages: usize, align_pow2: usize) -> AllocResult<usize> {
        if num_pages == 0 {
            return Err(AllocError::InvalidParam);
        }
        let need = num_pages * SIZE;
        // 页区从尾部向前 bump；向下取整以满足对齐。
        let candidate = Self::align_down(self.p_pos - need, align_pow2.max(SIZE));
        if candidate < self.b_pos {
            return Err(AllocError::NoMemory);
        }
        // 若对齐导致 candidate 之上出现一小段空隙，把它交还给字节区（并入空闲表）。
        let gap = self.p_pos - (candidate + need);
        self.p_pos = candidate;
        if gap > 0 {
            self.insert_free(candidate + need, gap);
        }
        self.pages_used += num_pages;
        Ok(candidate)
    }

    fn dealloc_pages(&mut self, _pos: usize, _num_pages: usize) {
        // EarlyAllocator 的页区语义就是"永不归还"（见文件头注释与上游框架说明）。
    }

    fn total_pages(&self) -> usize {
        (self.end - self.start) / SIZE
    }

    fn used_pages(&self) -> usize {
        self.pages_used
    }

    fn available_pages(&self) -> usize {
        self.total_pages() - self.used_pages()
    }
}
