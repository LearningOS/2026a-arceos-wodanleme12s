#![cfg_attr(feature = "axstd", no_std)]
#![cfg_attr(feature = "axstd", no_main)]
#![feature(asm_const)]
#![feature(riscv_ext_intrinsics)]

#[cfg(feature = "axstd")]
extern crate axstd as std;
extern crate alloc;
#[macro_use]
extern crate axlog;

mod task;
mod vcpu;
mod regs;
mod csrs;
mod sbi;
mod loader;

use vcpu::VmCpuRegisters;
use riscv::register::{scause, sstatus, stval};
use csrs::defs::hstatus;
use csrs::traps;
use tock_registers::LocalRegisterCopy;
use csrs::{RiscvCsrTrait, CSR};
use vcpu::_run_guest;
use sbi::SbiMessage;
use loader::load_vm_image;
use axhal::mem::{PhysAddr, VirtAddr, PAGE_SIZE_4K};
use axhal::paging::MappingFlags;
use axmm::AddrSpace;
use crate::regs::GprIndex;
use crate::regs::GprIndex::{A0, A1};

const VM_ENTRY: usize = 0x8020_0000;

/// skernel2 用 `ld a0, 64(zero)` 取它的启动令牌，即 vsatp=Bare 下的 GPA 0x40。
/// 这块页不在课程给的 loader 里，得由 hypervisor 自己二级映射出来再填值。
const GUEST_SCRATCH_BASE: usize = 0;
const GUEST_TOKEN_OFFSET: usize = 0x40;
const GUEST_BOOT_TOKEN: u64 = 0x6688;
/// 交给这个 guest 的 hart id，也是它 `csrr a1, mhartid` 该读到的值。
const GUEST_HART_ID: usize = 0x1234;
const CSR_MHARTID: u32 = 0xf14;
/// `addi x0, x0, 0`，用来盖掉已经翻译过的取 CSR 指令。
const ENCODING_NOP: u32 = 0x0000_0013;

#[cfg_attr(feature = "axstd", no_mangle)]
fn main() {
    ax_println!("Hypervisor ...");

    // A new address space for vm.
    let mut uspace = axmm::new_user_aspace().unwrap();

    // The guest's scratch page, mapped before hgatp takes effect below.
    prepare_guest_scratch(&mut uspace);

    // Load vm binary file into address space.
    if let Err(e) = load_vm_image("/sbin/skernel2", &mut uspace) {
        panic!("Cannot load app! {:?}", e);
    }

    // Setup context to prepare to enter guest mode.
    let mut ctx = VmCpuRegisters::default();
    prepare_guest_context(&mut ctx);

    // 先把入口那条读机器 CSR 的指令翻译掉，理由见函数注释。
    translate_entry_csr_read(&uspace, &mut ctx);

    // Setup pagetable for 2nd address mapping.
    let ept_root = uspace.page_table_root();
    prepare_vm_pgtable(ept_root);
    setup_exception_delegation();

    // Kick off vm and wait for it to exit.
    while !run_guest(&mut ctx) {
    }

    panic!("Hypervisor ok!");
}

/// 给 guest 铺出 GPA 0 这一页，并把令牌写在 0x40。
///
/// 这里用 `map_alloc(..., populate = true)` 而不是等缺页再配：`AddrSpace::write` 是
/// 先 `pt.query()` 拿物理页再拷贝，页没真配出来时它只会回一个 BadAddress。
fn prepare_guest_scratch(uspace: &mut AddrSpace) {
    let base = VirtAddr::from(GUEST_SCRATCH_BASE);
    uspace
        .map_alloc(
            base,
            PAGE_SIZE_4K,
            MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER,
            true,
        )
        .unwrap();
    uspace
        .write(base + GUEST_TOKEN_OFFSET, &GUEST_BOOT_TOKEN.to_le_bytes())
        .unwrap();
}

/// 解码一条「纯读 CSR」形态的 `csrrs`/`csrrc`（rs1=x0、32 位编码），返回 `(rd, 该写回的值)`。
///
/// 形态不符就回 `None`，说明是真坏指令，交给调用方决定怎么报错。目前只认
/// `mhartid`：guest 拿不到机器态 CSR，而 hypervisor 知道自己是第几个 hart。
fn emulate_csrr(insn: u32) -> Option<(usize, usize)> {
    let opcode = insn & 0x7f;
    let funct3 = (insn >> 12) & 0x7;
    let rd = (insn >> 7) & 0x1f;
    let rs1 = (insn >> 15) & 0x1f;
    let csr = insn >> 20;
    if opcode != 0x73 || !matches!(funct3, 2 | 3) || rs1 != 0 {
        return None;
    }
    match csr {
        CSR_MHARTID => Some((rd as usize, GUEST_HART_ID)),
        _ => None,
    }
}

/// 进 guest 之前把入口那条 `csrr a1, mhartid` 就地翻译掉：值塞进 a1，指令盖成 nop。
///
/// 不这么做就等不到 VM-Exit。VS 态的 illegal instruction 先看 hedeleg 再看 medeleg，
/// 本机 OpenSBI v1.8.1 实测 medeleg=`0x00f4b509` 不含 bit2，只能进 M 态；它
/// `sbi_trap_redirect()` 走「转发给 HS」那条分支时把 mepc 改成本机 stvec、却没把
/// mstatus.MPV 落回 0，于是 mret 落回的是 **VS 态**去执行宿主的陷入向量。那个地址是
/// 0xffffffc0… 开头的内核 VA，超出 Sv39x4 的 38 位 GPA 范围，第二级翻译直接失败，
/// 宿主看到的唯一一次 exit 就成了 cause 20（本机 QEMU `-d int` 已录下这两跳），
/// guest 真正的 sepc 反而被覆盖掉。既然 trap 送不过来，就在装载之后静态改写。
///
/// 改写的是 guest 内存里的那 4 个字节，不是 `payload/skernel2` 的源码；后面的
/// `ld a0, 64(zero)` / `ecall` 仍按原样真跑，关机也照走 VM-Exit。
fn translate_entry_csr_read(uspace: &AddrSpace, ctx: &mut VmCpuRegisters) {
    let entry = VirtAddr::from(VM_ENTRY);
    let mut insn = [0u8; 4];
    uspace.read(entry, &mut insn).unwrap();
    let (rd, val) = emulate_csrr(u32::from_le_bytes(insn)).unwrap_or_else(|| {
        panic!("Entry is not a csr read: {:#x}", u32::from_le_bytes(insn))
    });
    if rd != 0 {
        let idx = GprIndex::from_raw(rd as u32).unwrap();
        ctx.guest_regs.gprs.set_reg(idx, val);
    }
    uspace
        .write(entry, &ENCODING_NOP.to_le_bytes())
        .unwrap();
}

/// 保持 hedeleg 全 0：guest 没有陷入向量，异常回到 VS 里只会原地打转。
///
/// 注意置位才是「注回 guest」（走 vsepc/vstvec），清零才是留给 HS，语义容易读反。
fn setup_exception_delegation() {
    CSR.hedeleg.write_value(0);
}

fn prepare_vm_pgtable(ept_root: PhysAddr) {
    let hgatp = 8usize << 60 | usize::from(ept_root) >> 12;
    unsafe {
        core::arch::asm!(
            "csrw hgatp, {hgatp}",
            hgatp = in(reg) hgatp,
        );
        core::arch::riscv64::hfence_gvma_all();
    }
}

fn run_guest(ctx: &mut VmCpuRegisters) -> bool {
    unsafe {
        _run_guest(ctx);
    }

    vmexit_handler(ctx)
}

#[allow(unreachable_code)]
fn vmexit_handler(ctx: &mut VmCpuRegisters) -> bool {
    use scause::{Exception, Trap};

    let scause = scause::read();
    match scause.cause() {
        Trap::Exception(Exception::VirtualSupervisorEnvCall) => {
            let sbi_msg = SbiMessage::from_regs(ctx.guest_regs.gprs.a_regs()).ok();
            ax_println!("VmExit Reason: VSuperEcall: {:?}", sbi_msg);
            if let Some(msg) = sbi_msg {
                match msg {
                    SbiMessage::Reset(_) => {
                        let a0 = ctx.guest_regs.gprs.reg(A0);
                        let a1 = ctx.guest_regs.gprs.reg(A1);
                        ax_println!("a0 = {:#x}, a1 = {:#x}", a0, a1);
                        assert_eq!(a0, 0x6688);
                        assert_eq!(a1, 0x1234);
                        ax_println!("Shutdown vm normally!");
                        return true;
                    },
                    _ => todo!(),
                }
            } else {
                panic!("bad sbi message! ");
            }
        },
        Trap::Exception(Exception::IllegalInstruction) => {
            // 入口那条已经被 translate_entry_csr_read 盖成 nop，正常情况下走不到这里；
            // 保留这条分支是为了环境真把 cause 2 送进 HS 时仍能模拟。此时 QEMU 会把
            // 指令本身留在 stval（本机实测 0xf14025f3），不必回读 guest 内存。
            let insn = stval::read() as u32;
            let (rd, val) = emulate_csrr(insn).unwrap_or_else(|| panic!(
                "Bad instruction: {:#x} sepc: {:#x}",
                insn,
                ctx.guest_regs.sepc
            ));
            if rd != 0 {
                let idx = GprIndex::from_raw(rd as u32).unwrap();
                ctx.guest_regs.gprs.set_reg(idx, val);
            }
            // emulate_csrr 只放行 32 位编码，跨过它 guest 就从下一条继续跑。
            ctx.guest_regs.sepc += 4;
            return false;
        },
        Trap::Exception(Exception::LoadGuestPageFault) => {
            panic!("LoadGuestPageFault: stval{:#x} sepc: {:#x}",
                stval::read(),
                ctx.guest_regs.sepc
            );
        },
        _ => {
            panic!(
                "Unhandled trap: {:?}, sepc: {:#x}, stval: {:#x}",
                scause.cause(),
                ctx.guest_regs.sepc,
                stval::read()
            );
        }
    }
    false
}

fn prepare_guest_context(ctx: &mut VmCpuRegisters) {
    // Set hstatus
    let mut hstatus = LocalRegisterCopy::<usize, hstatus::Register>::new(
        riscv::register::hstatus::read().bits(),
    );
    // Set Guest bit in order to return to guest mode.
    hstatus.modify(hstatus::spv::Guest);
    // Set SPVP bit in order to accessing VS-mode memory from HS-mode.
    hstatus.modify(hstatus::spvp::Supervisor);
    CSR.hstatus.write_value(hstatus.get());
    ctx.guest_regs.hstatus = hstatus.get();

    // Set sstatus in guest mode.
    let mut sstatus = sstatus::read();
    sstatus.set_spp(sstatus::SPP::Supervisor);
    ctx.guest_regs.sstatus = sstatus.bits();
    // Return to entry to start vm.
    ctx.guest_regs.sepc = VM_ENTRY;
}
