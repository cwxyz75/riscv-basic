//! The AArch64 stub (AR1d, KERNEL-V1-SPEC 2.6): every item of the architecture interface is present and every body is
//! `unimplemented!()`. It carries no behaviour and is never booted. Its only job is to make
//! `cargo check --target aarch64-unknown-none` fail when code outside `arch/` reaches for something the RISC-V directory has and
//! this one lacks, which proves the boundary is complete. A real AArch64 port replaces each body and needs its own profile-floor
//! decision beside OD127 first. Rule for every later item: an interface item added to `arch/riscv64` is added here in the same PR.
#![allow(dead_code, unused_variables, clippy::missing_safety_doc)]

#[cfg(feature = "latency-marks")]
compile_error!(
    "`latency-marks` is riscv64 only: its marks are RISC-V hint instructions (scripts/irqoff.py)"
);

pub mod aia {
    pub const PAGE_COUNT: usize = 0;
    /// (OSP4 part 3) no interrupt vector waits to be placed on this port.
    pub fn vectors_unplaced() -> bool {
        false
    }
    /// A wired source the kernel itself handles (IOMMU5: the IOMMU's own interrupts).
    pub struct KernelSource {
        pub source: u32,
        pub edge: bool,
        pub handler: fn(u32) -> bool,
    }
    pub fn discover(
        nodes: &[kcore::fdt::Node],
        intc: &kcore::fdt::IntcHarts,
        ram: &[(u64, u64)],
        kernel: alloc::vec::Vec<KernelSource>,
    ) {
        unimplemented!()
    }
    pub fn route_of(s: u32) -> Option<u64> {
        unimplemented!()
    }
    pub const IPI_BIT: u64 = 0;
    pub fn lists_hart(hart_id: usize) -> bool {
        unimplemented!()
    }
    pub fn send_ipi(hart_id: usize) {
        unimplemented!()
    }
    pub fn retarget_from(from: usize, to: usize) {
        unimplemented!()
    }
    pub fn claim() -> u64 {
        unimplemented!()
    }
    pub fn deliver(mask: u64, fired: impl FnMut(u32) -> bool) -> bool {
        unimplemented!()
    }
    pub fn slots() -> usize {
        unimplemented!()
    }
    pub fn irq_allowed(irq: u32) -> bool {
        unimplemented!()
    }
    pub fn pages() -> impl Iterator<Item = u64> {
        core::iter::empty()
    }
    pub fn stat(which: u64) -> u64 {
        unimplemented!()
    }
    pub fn present() -> bool {
        unimplemented!()
    }
    pub fn init() {
        unimplemented!()
    }
    pub fn init_hart() {
        unimplemented!()
    }
    pub fn enable_if(irq: u32, still: impl Fn() -> bool) {
        unimplemented!()
    }
    pub fn reenable(irq: u32) {
        unimplemented!()
    }
    pub fn disable(irq: u32) {
        unimplemented!()
    }
    /// IOMMU4's routes (`interrupt_create`, an object's destruction, a hart going offline): stubs, as the rest.
    pub fn take(irq: u32) -> Result<(), abi::status::Status> {
        unimplemented!()
    }
    pub fn release(irq: u32) {
        unimplemented!()
    }
    /// The route table held by a call that takes a hart offline (OLF4): a stub, as the rest.
    pub struct Routes<'a>(core::marker::PhantomData<&'a ()>);
    pub fn with_routes_held<R>(f: impl FnOnce(&mut Routes<'_>) -> R) -> R {
        unimplemented!()
    }
    impl Routes<'_> {
        pub fn evacuate(&mut self, v: usize) -> Result<(), abi::status::Status> {
            unimplemented!()
        }
    }
    pub fn handle(fired: impl FnMut(u32) -> bool) -> bool {
        unimplemented!()
    }
    /// IOMMU7's placement of a wired source (`interrupt_deliver_here`): a stub, as the rest.
    pub fn move_here(irq: u32) -> Result<(), abi::status::Status> {
        unimplemented!()
    }
}

/// IOMMU5's bring-up (the SMMU would stand here): stubs, as the rest.
pub mod iommu {
    pub fn discover(nodes: &[kcore::fdt::Node], ram: &[(u64, u64)]) {
        unimplemented!()
    }
    pub fn kernel_sources() -> alloc::vec::Vec<super::aia::KernelSource> {
        unimplemented!()
    }
    pub fn page() -> Option<u64> {
        unimplemented!()
    }
    pub fn is_on() -> bool {
        unimplemented!()
    }
    pub fn init() {
        unimplemented!()
    }
    pub fn stat(which: u64) -> u64 {
        unimplemented!()
    }
    pub fn call(cx: crate::user::DevCx<'_>, n: usize, a: [u64; 6]) -> Option<ksys::Reply> {
        unimplemented!()
    }
    pub fn closed(domain: u64) {
        unimplemented!()
    }
    pub fn device_unit() -> (bool, bool) {
        unimplemented!()
    }
    pub fn device_outstanding() -> bool {
        unimplemented!()
    }
    pub fn directory_frames() -> usize {
        unimplemented!()
    }
    /// IOMMU7's vectors: stubs, as the rest.
    pub fn vector_closed(v: kcore::ipc::VectorRef) {
        unimplemented!()
    }
    pub fn request_placement(v: kcore::ipc::VectorRef) {
        unimplemented!()
    }
    pub fn interrupt_ack_vector(
        objs: &mut kcore::ipc::Kobjs,
        obj: kcore::object::ObjId,
        v: kcore::ipc::VectorRef,
    ) -> Result<u64, abi::status::Status> {
        unimplemented!()
    }
    pub fn deliver_here_vector(v: kcore::ipc::VectorRef) -> Result<(), abi::status::Status> {
        unimplemented!()
    }
    pub fn settle_moves() {
        unimplemented!()
    }
    pub fn vector_route(
        objs: &kcore::object::Registry<kcore::ipc::KObj>,
        handles: &dyn kcore::hview::Lookup,
        h: u64,
    ) -> Option<u64> {
        unimplemented!()
    }
    #[cfg(not(feature = "release"))]
    pub fn selftest() -> Result<(), alloc::string::String> {
        unimplemented!()
    }
}

pub mod finisher {
    pub fn init(base: Option<u64>) {
        unimplemented!()
    }
    pub fn base() -> Option<u64> {
        unimplemented!()
    }
    pub fn exit(ok: bool) -> ! {
        unimplemented!()
    }
}

pub mod fp {
    use super::trap::TrapFrame;
    /// (OSP4 part 3, debug_stat 337 and 338) the lock-free loads and the locked returns: none on this port.
    pub static QUIET_LOADS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    pub static LOCKED_RETURNS: core::sync::atomic::AtomicU64 =
        core::sync::atomic::AtomicU64::new(0);
    /// A hart's bookkeeping of a unit (`PerHart`): nothing on this port.
    pub struct HartCell;
    impl HartCell {
        pub const fn new() -> HartCell {
            HartCell
        }
    }
    /// (OSP7, debug_stat 343) the entry saves that took the slow way: none on this port.
    pub static SLOW_SAVES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    pub fn return_to_user(frame: &mut TrapFrame) {
        unimplemented!()
    }
    pub fn first_use(frame: &mut TrapFrame) -> bool {
        unimplemented!()
    }
    pub fn init_boot_hart() {
        unimplemented!()
    }
    pub fn enable_cache_block_ops_or_stop() {
        unimplemented!()
    }
    pub fn check_hart() {
        unimplemented!()
    }
    pub fn thread_gone(tid: u64) {
        unimplemented!()
    }
    #[cfg(not(feature = "release"))]
    pub fn reset_vector_config() {
        unimplemented!()
    }
    pub struct Spares {
        pub fp: kcore::fbox::FBox<kcore::fp::FpThread>,
        pub vec: kcore::fbox::FBox<kcore::fp::VecThread>,
    }
    pub fn make_spares() -> Option<Spares> {
        unimplemented!()
    }
    pub fn vector_vlenb() -> Option<usize> {
        unimplemented!()
    }
    pub const FP_STATE_LEN: usize = 33 * 8;
    pub fn read_fp(t: &ksys::UThread, out: &mut [u8; FP_STATE_LEN]) {
        unimplemented!()
    }
    pub fn write_fp(t: &mut ksys::UThread, tid: u64, w: &[u64; 33]) -> bool {
        unimplemented!()
    }
    pub fn vec_state_len() -> usize {
        unimplemented!()
    }
    pub fn read_vec(t: &ksys::UThread, at: usize, out: &mut [u8]) {
        unimplemented!()
    }
    pub fn write_vec(t: &mut ksys::UThread, tid: u64, at: usize, data: &[u8]) -> bool {
        unimplemented!()
    }
    pub fn apply_written(tid: u64, frame: &mut TrapFrame, fp: bool, vec: bool) {
        unimplemented!()
    }
    pub fn mark_present(tid: u64, frame: &mut TrapFrame) {
        unimplemented!()
    }
    pub fn entry_count() -> usize {
        unimplemented!()
    }
    pub fn tokens_exhausted() -> (bool, bool) {
        unimplemented!()
    }
}

pub mod irq {
    pub static WINDOWS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    pub fn save_and_disable() -> bool {
        unimplemented!()
    }
    pub fn restore(was_enabled: bool) {
        unimplemented!()
    }
    pub fn enable() {
        unimplemented!()
    }
    pub fn enabled() -> bool {
        unimplemented!()
    }
    pub fn enable_timer_interrupt() {
        unimplemented!()
    }
    pub fn without<R>(f: impl FnOnce() -> R) -> R {
        unimplemented!()
    }
    pub fn off<R>(f: impl FnOnce() -> R) -> R {
        unimplemented!()
    }
    pub fn window() {
        unimplemented!()
    }
    pub fn timer_pending() -> bool {
        unimplemented!()
    }
    pub struct Kept;
    impl Kept {
        pub fn let_in(&mut self) {
            unimplemented!()
        }
    }
    pub fn kept<R>(f: impl FnOnce(&mut Kept) -> R) -> R {
        unimplemented!()
    }
}

pub mod timer {
    pub fn set_frequency(hz: u64) -> bool {
        unimplemented!()
    }
    pub fn cycles_from_ns(ns: u64) -> u64 {
        unimplemented!()
    }
    pub fn timebase() -> u64 {
        unimplemented!()
    }
    pub fn now_ns() -> u64 {
        unimplemented!()
    }
    pub fn clock_params() -> (u64, u64, u64) {
        unimplemented!()
    }
    pub fn now() -> u64 {
        unimplemented!()
    }
    pub fn ns_from_cycles(cycles: u64) -> u64 {
        unimplemented!()
    }
    pub fn ns_at(cycles: u64) -> u64 {
        unimplemented!()
    }
    pub fn write_raw(cycles: u64) {
        unimplemented!()
    }
    pub fn start() {
        unimplemented!()
    }
    pub fn program(event: Option<u64>) {
        unimplemented!()
    }
}

pub mod trap {
    pub static WINDOW_TRAPS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    use crate::arch::UserTrap;
    use kcore::aspace::{Access, FaultError};

    pub const FRAME_BYTES: u64 = 288;
    pub struct TrapFrame;

    impl TrapFrame {
        pub const ZERO: TrapFrame = TrapFrame;
        pub fn is_from_user(&self) -> bool {
            unimplemented!()
        }
        pub fn is_syscall(&self) -> bool {
            unimplemented!()
        }
        pub fn decode_user(&self) -> UserTrap {
            unimplemented!()
        }
        pub fn skip_trap_instruction(&mut self) {
            unimplemented!()
        }
        pub fn pc(&self) -> u64 {
            unimplemented!()
        }
        pub fn arg(&self, n: usize) -> u64 {
            unimplemented!()
        }
        pub fn from_general(words: &[u64; 32]) -> TrapFrame {
            unimplemented!()
        }
        pub fn general(&self) -> [u64; 32] {
            unimplemented!()
        }
        pub fn set_general(&mut self, words: &[u64; 32]) {
            unimplemented!()
        }
        pub fn set_a3(&mut self, v: u64) {
            unimplemented!()
        }
        pub fn set_return(&mut self, a0: u64, a1: Option<u64>, a2: Option<u64>) {
            unimplemented!()
        }
    }

    pub fn init() {
        unimplemented!()
    }

    #[derive(Debug, PartialEq, Eq)]
    pub struct Refused {
        pub access: Access,
        pub addr: u64,
        pub error: FaultError,
    }

    pub fn expect_refused(access: impl FnOnce()) -> Option<Refused> {
        unimplemented!()
    }

    pub fn flush_tlb() {
        unimplemented!()
    }
}

pub mod sbi {
    //! Firmware calls (RISC-V only: `smp.rs` still reaches for them, T179 moves that behind `ipi_send`, `cpu_start`, ...).
    pub const EID_HSM: usize = 0;
    pub const FID_HART_START: usize = 0;
    pub const FID_HART_GET_STATUS: usize = 0;
    pub const FID_HART_SUSPEND: usize = 0;
    pub const SBI_ERR_NOT_SUPPORTED: isize = 0;
    pub const EID_RFENCE: usize = 0;
    pub const FID_REMOTE_FENCE_I: usize = 0;
    pub const FID_REMOTE_SFENCE_VMA: usize = 0;
    pub const EID_IPI: usize = 0;
    pub fn system_suspend_present() -> bool {
        unimplemented!()
    }
    pub fn ipi_calls() -> usize {
        unimplemented!()
    }
    pub const HSM_STOPPED: usize = 0;
    pub struct SbiRet {
        pub error: isize,
        pub value: usize,
    }
    pub fn sbi(eid: usize, fid: usize, a0: usize, a1: usize, a2: usize) -> SbiRet {
        unimplemented!()
    }
    pub fn sbi5(eid: usize, fid: usize, a: [usize; 5]) -> SbiRet {
        unimplemented!()
    }
    pub fn secondary_entry() {
        unimplemented!()
    }
}

pub use cpu::*;

/// The firmware's debug console and reset.
pub fn debug_console_write_byte(byte: u8) -> bool {
    unimplemented!()
}
pub fn system_reset(reboot: bool, failure: bool) {
    unimplemented!()
}

/// Virtual minus physical for the kernel image.
/// (HD3 is RISC-V only for now: no slide, the direct map where `abi::layout` puts it.)
pub fn slide() -> u64 {
    0
}

pub fn direct_shift() -> u64 {
    0
}

/// The kernel-stack window's bounds, for the trap entry's guard test (OD293).
pub fn set_stack_window(_lo: u64, _hi: u64) {
    unimplemented!()
}

pub fn kernel_delta() -> u64 {
    unimplemented!()
}
pub use switch::{switch, Context};
pub use usermode::enter_user_frame_raw as enter_user_frame;

pub mod cpu {
    pub fn aspace_token(root: u64) -> u64 {
        unimplemented!()
    }
    pub fn aspace_token_asid(root: u64, asid: u16) -> u64 {
        unimplemented!()
    }
    pub fn aspace_current() -> u64 {
        unimplemented!()
    }
    /// # Safety
    /// `token` names a live address space's root with an ASID of the current generation; the caller has interrupts off. (The stub does nothing: AR1c.)
    pub unsafe fn aspace_install(token: u64) {
        unimplemented!()
    }
    pub fn tlb_flush_all() {
        unimplemented!()
    }
    pub fn asid_bits() -> u32 {
        unimplemented!()
    }
    /// # Safety
    /// As `aspace_install`, and no flush is done: the ASID's translations are tagged, so the caller has refreshed the tag after any generation turn. (A stub: AR1c.)
    pub unsafe fn aspace_install_noflush(token: u64) {
        unimplemented!()
    }
    pub fn aspace_current_asid() -> u16 {
        unimplemented!()
    }
    pub fn icache_flush_local() {
        unimplemented!()
    }
    pub fn tlb_flush_page(va: u64, asid: u16) {
        unimplemented!()
    }
    pub fn tlb_flush_asid(asid: u16) {
        unimplemented!()
    }
    /// Have the harts in `set` drop cached translations: of `asid` (`None`: of every ASID), of the byte range `(start, length)`
    /// (`None`: all of them). (A stub: AR1c.)
    pub fn tlb_shootdown(
        in_set: &dyn Fn(usize) -> bool,
        asid: Option<u16>,
        range: Option<(u64, u64)>,
    ) {
        unimplemented!()
    }
    /// Have the harts in `set` make their instruction fetches agree with memory. (A stub: AR1c.)
    pub fn icache_shootdown(in_set: &dyn Fn(usize) -> bool) {
        unimplemented!()
    }
    /// Record the order of the `started` harts by their ids for the remote fences. (A stub: AR1c.)
    pub fn size_for(harts: usize) {
        unimplemented!()
    }
    pub fn set_rfence_order(started: usize) {
        unimplemented!()
    }
    pub fn enable_cache_block_ops() -> bool {
        unimplemented!()
    }
    pub fn vlenb_read() -> usize {
        unimplemented!()
    }
    pub fn seed_csr_read() -> usize {
        unimplemented!()
    }
    pub fn instret() -> u64 {
        unimplemented!()
    }
    #[cfg(feature = "fatal-trap-demo")]
    pub fn illegal_instruction() {
        unimplemented!()
    }
    pub fn cpu_idle() {
        unimplemented!()
    }
    pub fn stack_pointer() -> usize {
        unimplemented!()
    }
    /// # Safety
    /// As the riscv64 layer's.
    pub unsafe fn fill_words(_p: *mut u64, _n: usize, _v: u64) {
        unimplemented!()
    }
    /// # Safety
    /// As the riscv64 layer's.
    pub unsafe fn first_word_not(_p: *const u64, _n: usize, _v: u64) -> usize {
        unimplemented!()
    }
    pub fn thread_pointer() -> usize {
        unimplemented!()
    }
    /// # Safety
    /// As the riscv64 layer's. (A stub: AR1c.)
    pub unsafe fn word_at_thread_pointer(offset: usize) -> usize {
        unimplemented!()
    }
    /// # Safety
    /// `p` is the address of this hart's per-CPU record, alive for as long as the hart runs. (A stub: AR1c.)
    pub unsafe fn set_thread_pointer(p: usize) {
        unimplemented!()
    }
    /// # Safety
    /// Interrupts are off on this hart, and no live code of this hart uses the floating-point or vector unit. (A stub: AR1c.)
    pub unsafe fn lazy_units_off() {
        unimplemented!()
    }
    pub fn lazy_units_are_off() -> bool {
        unimplemented!()
    }
}

pub mod switch {
    #[derive(Default)]
    pub struct Context;
    impl Context {
        pub fn new(
            entry: fn(usize),
            arg: usize,
            stack_top: usize,
            path: u16,
        ) -> alloc::boxed::Box<Context> {
            unimplemented!()
        }
        pub fn saved(&self) -> (u64, u64) {
            (0, 0)
        }
    }
    /// # Safety
    /// `old` is the running thread's context slot and `new` a context that was saved by `switch` or made by `Context::new`, neither borrowed elsewhere; interrupts are off. (A stub: AR1c.)
    pub unsafe fn switch(old: *mut Context, new: *const Context) {
        unimplemented!()
    }
}

pub mod usermode {
    /// # Safety
    /// `frame` is this hart's static entry frame, `token` an address-space token of the thread's process, `kernel_top` the thread's own kernel stack top; interrupts are off and no lock is held. (A stub: AR1c.)
    pub unsafe fn enter_user_frame_raw(
        frame: *const super::trap::TrapFrame,
        token: u64,
        kernel_top: u64,
    ) -> ! {
        unimplemented!()
    }
}
