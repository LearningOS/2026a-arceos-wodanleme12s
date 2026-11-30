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
const CSR_MHARTID: usize = 0xf14;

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

/// 把 guest 那条读机器 CSR 的 `csrr` 模拟掉，返回 `(rd, 该写回的值)`。
///
/// VS-mode 读 mhartid 是非法指令，而 QEMU 陷入时会把**指令本身**留在 stval 里
/// （本机实测 0xf14025f3），所以不必回读 guest 内存就能解码。只认纯读形态
/// （csrrs/csrrc 且 rs1=x0、32 位编码）；形态不符就说明是真坏指令，交给调用方 panic。
fn emulate_csrr(insn: usize) -> Option<(usize, usize)> {
    let opcode = insn & 0x7f;
    let funct3 = (insn >> 12) & 0x7;
    let rd = (insn >> 7) & 0x1f;
    let rs1 = (insn >> 15) & 0x1f;
    let csr = (insn >> 20) & 0xfff;
    if opcode != 0x73 || !matches!(funct3, 2 | 3) || rs1 != 0 || insn & 0x3 != 0x3 {
        return None;
    }
    match csr {
        CSR_MHARTID => Some((rd, GUEST_HART_ID)),
        _ => None,
    }
}

/// 保持 hedeleg 全 0，让 guest 的异常停在 HS 而不是回到 guest。
///
/// hedeleg 的语义很容易读反：OpenSBI `sbi_trap_redirect()` 只在「来自 VS/VU 且
/// hedeleg 对应位为 1」时才注回 guest（走 vsepc/vstvec），QEMU 的 S 态分支同样把
/// 置位当作 "Trap to VS mode"，所以要让 hypervisor 收到就得清零。guest 读 mhartid
/// 报的是 cause 2，OpenSBI 的 medeleg（实测 0x00f4b509）不含 bit 2，`sbi_emulate_csr_read`
/// 也只模拟 time/cycle/instret 而不认 mhartid，因此这一趟必进 M 态、再转发给 HS。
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
            let insn = stval::read();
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
