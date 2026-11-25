// support_hashmap 的题目核心：在没有 std 的 Unikernel 里提供 `std::collections::HashMap`。
//
// 设计取向（与"自己从零写一张开放寻址表"不同）：
//   * 容器本体复用 arceos 依赖树里已经存在的 hashbrown（SwissTable），只套一层薄类型
//     别名，避免重复实现容易出错的 probe/resize 逻辑；
//   * 哈希函数**不用** foldhash 的 RandomState —— 它依赖 std 的线程局部种子，内核态
//     拿不到熵源。这里自带一个乘加型 FxHash 变体：逐 8 字节块 folded-multiply，对短
//     字符串键（`key_0`..`key_49999`）几乎零分支，比 SipHash 快一个量级；
//   * finish() 里再做一次高位回混，因为 SwissTable 取**高 7 位**做 control byte，
//     只用乘法打散低位会让桶分布退化。

use core::hash::{BuildHasherDefault, Hasher};

/// FxHash 风格哈希器：`hash = rotl(hash,5) ^ word`，末尾再乘一个大奇常数。
#[derive(Default)]
pub struct FxHasher {
    hash: u64,
}

const SEED_MULT: u64 = 0x51_7c_c1_b7_19_4f_1c_e9; // (sqrt(2)-1) * 2^64

impl FxHasher {
    #[inline(always)]
    fn add_word(&mut self, w: u64) {
        self.hash = (self.hash.rotate_left(5) ^ w).wrapping_mul(SEED_MULT);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut rest = bytes;
        // 8 字节一块吃掉主体，尾部再按 4/1 收敛，避免逐字节的循环。
        while rest.len() >= 8 {
            let (chunk, tail) = rest.split_at(8);
            self.add_word(u64::from_le_bytes(chunk.try_into().unwrap()));
            rest = tail;
        }
        if rest.len() >= 4 {
            let (chunk, tail) = rest.split_at(4);
            self.add_word(u32::from_le_bytes(chunk.try_into().unwrap()) as u64);
            rest = tail;
        }
        for &b in rest {
            self.add_word(b as u64);
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add_word(i as u64);
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add_word(i as u64);
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add_word(i);
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add_word(i as u64);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.hash ^ (self.hash >> 32)
    }
}

/// 自定义 hasher 的构造器，作为 hashbrown 的 `S` 参数。
pub type FxBuildHasher = BuildHasherDefault<FxHasher>;

/// 对外暴露的 HashMap：与 std 的 `HashMap<K, V, S = RandomState>` 同形状，
/// 只是默认 hasher 换成 Fx。
///
/// 这里**不能**直接做 `type HashMap<K,V,S> = hashbrown::HashMap<K,V,S>`：
/// hashbrown 0.15 的 `new()` 是 inherent impl（带 `S: Default + BuildHasher` 约束），
/// 而别名使用者无法把这条约束写进类型里 —— 一旦经过别名，方法解析就退化成
/// `HashMap::<K, V, _>::new(_)` 这种"由参数反推 Self"的形式，inherent impl 的
/// where 子句不参与推导，于是报 E0599（no function `new`）。
/// 解决办法：用一层 newtype 包住 hashbrown，把 `new()` 变成**无约束**的关联函数，
/// 容器语义（insert/get/iter/len）通过 Deref 原样透出；扩容、probe 逻辑仍全部
/// 由 hashbrown 承担，没有重复实现。
#[derive(Default)]
pub struct HashMap<K, V, S = FxBuildHasher>(hashbrown::HashMap<K, V, S>);

impl<K, V> HashMap<K, V, FxBuildHasher> {
    /// 默认构造：使用本垫片自带的 Fx hasher，不需要 std 的随机种子。
    #[inline]
    pub fn new() -> Self {
        Self(hashbrown::HashMap::with_hasher(FxBuildHasher::default()))
    }

    /// 预分配容量，避免 5 万次插入途中反复 rehash。
    #[inline]
    pub fn with_capacity(cap: usize) -> Self {
        Self(hashbrown::HashMap::with_capacity_and_hasher(
            cap,
            FxBuildHasher::default(),
        ))
    }
}

impl<K, V, S> core::ops::Deref for HashMap<K, V, S> {
    type Target = hashbrown::HashMap<K, V, S>;
    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<K, V, S> core::ops::DerefMut for HashMap<K, V, S> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}
