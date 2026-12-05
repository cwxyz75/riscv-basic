//! The RISC-V implementation of the architecture boundary (KERNEL-V1-SPEC 2.6, AR1). Everything that names a
//! register, a control register, an instruction or a firmware call lives under this directory.

pub mod aia;
pub mod boot;
pub mod cpu;
pub mod finisher;
pub mod fp;
pub mod iommu;
pub mod irq;
pub mod sbi;
pub mod switch;
pub mod timer;
pub mod trap;
pub mod usermode;

/// Size the architecture code's per-hart tables from the device tree's hart count (OD279): once, on the boot hart, after the heap.
pub fn size_for(harts: usize) {
    aia::size_for(harts);
    fp::size_for(harts);
    trap::size_for(harts);
}

pub use boot::{direct_shift, kernel_delta, slide};
pub use cpu::*;
pub use sbi::{
    debug_console_write_byte, icache_shootdown, set_rfence_order, system_reset, tlb_shootdown,
};
pub use switch::{switch, Context};
pub use trap::set_stack_window;
pub use usermode::enter_user_frame_raw as enter_user_frame;
