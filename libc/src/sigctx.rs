//! The `ucontext` of a handler that its own thread runs: at a library call's return and in a blocking call (the signal thread makes the
//! others: `sigthread.rs`). The frame is the same, `sigframe`'s, on the handler's stack.
//!
//! **What the context is of.** The thread as it is in [`__os_context_call`], in the library: every register is live there, `s0` is a frame
//! record over `ra`, and `sp` is below the interrupted call's caller. The registers are the library's at that point, not the program's at
//! its call.
//!
//! **What a handler may change.** `uc_sigmask`, `uc_stack` and `fcsr` are applied as the handler returns. With the `pc` left alone no other
//! register is loaded back: at this point they may hold the library's own values, and a changed one could leave a mask or a depth wrong.
//! A changed `pc` is a jump out of the handler: the library's state is reset as `siglongjmp` resets it, and the whole context is loaded
//! (but `t5` and `t6`, which carry the jump). Code that comes back to the old `pc` ends the process: what it left is gone.

use core::ffi::{c_int, c_void};

/// Where a handler and its frame go.
pub(crate) struct Stacks {
    /// The alternate stack as it is set (0, 0: none).
    pub ss: usize,
    pub size: usize,
    /// The handler is to switch to it.
    pub switch: bool,
    /// The thread is on it already.
    pub on: bool,
}

// The capture in `__os_context_call`: GENERAL as `thread_read_state` lays it out (x1 to x31, pc), FP (f0 to f31, fcsr), 8 bytes of
// padding, then the VECTOR record (vtype, vl, vstart, vcsr, v0 to v31).
const FLOAT_AT: usize = 256;
const VECTOR_AT: usize = 528;

extern "C" {
    /// Capture the thread's registers on its stack, call `f(arg, capture)`, and go on: as a return if it answers 0 (with the capture's
    /// `fcsr`), or by loading the whole capture and jumping to its `pc`.
    fn __os_context_call(f: extern "C" fn(*mut c_void, *mut u8) -> u64, arg: *mut c_void);
    /// The capture's `pc`.
    fn __os_context_point();
    /// `f(arg, base)` with `sp` just under `base`, `size` bytes below `top` (0: below here), aligned to 16.
    fn __os_call_below(
        top: usize,
        size: usize,
        f: extern "C" fn(*mut c_void, *mut u8),
        arg: *mut c_void,
    );
}

core::arch::global_asm!(
    ".option push",
    ".option arch, +v",
    ".globl __os_context_call",
    "__os_context_call:",
    "  addi sp, sp, -16",
    "  sd ra, 8(sp)",
    "  sd s0, 0(sp)",
    "  addi s0, sp, 16",
    "  csrr t0, vlenb",
    "  slli t0, t0, 5",
    "  addi t0, t0, 575", // (the record's head at 528, 32 registers, rounded up to 16)
    "  andi t0, t0, -16",
    // (a page at a time, so that a guard page is met: the vector registers can make this longer than one)
    "  li t1, 4096",
    "2:",
    "  bltu t0, t1, 3f",
    "  sub sp, sp, t1",
    "  sd zero, 0(sp)",
    "  sub t0, t0, t1",
    "  j 2b",
    "3:",
    "  sub sp, sp, t0",
    ".irp n,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31",
    "  sd x\\n, (\\n*8-8)(sp)",
    ".endr",
    "  la t0, __os_context_point",
    "  sd t0, 248(sp)",
    ".irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31",
    "  fsd f\\n, (256+\\n*8)(sp)",
    ".endr",
    "  frcsr t0",
    "  sd t0, 512(sp)",
    "  csrr t0, vtype",
    "  sd t0, 528(sp)",
    "  csrr t0, vl",
    "  sd t0, 536(sp)",
    "  csrr t0, vstart",
    "  sd t0, 544(sp)",
    "  csrr t0, vcsr",
    "  sd t0, 552(sp)",
    "  addi t0, sp, 560",
    "  csrr t1, vlenb",
    "  slli t1, t1, 3",
    ".irp n,0,8,16,24",
    "  vs8r.v v\\n, (t0)",
    "  add t0, t0, t1",
    ".endr",
    "  mv t0, a0",
    "  mv a0, a1",
    "  mv a1, sp",
    "  jalr t0",
    "  bnez a0, 1f",
    "  ld t0, 512(sp)",
    "  fscsr t0",
    "  ld ra, -8(s0)",
    "  ld t0, -16(s0)",
    "  mv sp, s0",
    "  mv s0, t0",
    "  ret",
    // (the handler changed the pc: everything is loaded from the capture, which is above `sp` until the last instructions)
    "1:",
    "  csrw vstart, zero",
    "  addi t0, sp, 560",
    "  csrr t1, vlenb",
    "  slli t1, t1, 3",
    ".irp n,0,8,16,24",
    "  vl8re8.v v\\n, (t0)",
    "  add t0, t0, t1",
    ".endr",
    "  ld t0, 528(sp)",
    "  ld t1, 536(sp)",
    "  vsetvl zero, t1, t0",
    "  ld t0, 544(sp)",
    "  csrw vstart, t0",
    "  ld t0, 552(sp)",
    "  csrw vcsr, t0",
    "  ld t0, 512(sp)",
    "  fscsr t0",
    ".irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31",
    "  fld f\\n, (256+\\n*8)(sp)",
    ".endr",
    "  mv t6, sp",
    ".irp n,1,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29",
    "  ld x\\n, (\\n*8-8)(t6)",
    ".endr",
    "  ld t5, 8(t6)",
    "  ld t6, 248(t6)",
    "  mv sp, t5",
    "  jr t6",
    // (reached by a jump alone)
    ".globl __os_context_point",
    "__os_context_point:",
    "  tail {came_back}",
    ".option pop",
    came_back = sym came_back,
);

core::arch::global_asm!(
    ".globl __os_call_below",
    "__os_call_below:",
    "  bnez a0, 1f",
    "  mv a0, sp",
    "1:",
    "  sub a0, a0, a1",
    "  andi a0, a0, -16",
    // (the frame is written from its low end: touch its pages from the top first, so that a guard page is met)
    "  add t0, a0, a1",
    "  li t1, 4096",
    "2:",
    "  sub t0, t0, t1",
    "  bleu t0, a0, 3f",
    "  sd zero, 0(t0)",
    "  j 2b",
    "3:",
    "  addi t0, a0, -16",
    "  sd ra, 0(t0)",
    "  sd sp, 8(t0)",
    "  mv sp, t0",
    "  mv t1, a2",
    "  mv a1, a0",
    "  mv a0, a3",
    "  jalr t1",
    "  ld ra, 0(sp)",
    "  ld sp, 8(sp)",
    "  ret",
);

extern "C" fn came_back() -> ! {
    // (no handler from here: the depth is raised and never lowered)
    crate::sig::hold_for_exit();
    crate::fd::try_stderr(
        b"libc: code that a signal handler sent elsewhere came back to the old pc: the process ends\n",
    );
    crate::sig::terminate(11)
}

/// Run `f` with a capture of the thread's registers. It answers whether to resume from the capture and not return.
pub(crate) fn with_capture(f: &mut dyn FnMut(*mut u8) -> bool) {
    extern "C" fn run(arg: *mut c_void, capture: *mut u8) -> u64 {
        // SAFETY: the pointer `with_capture` made of its own local.
        let f = unsafe { &mut *arg.cast::<&mut dyn FnMut(*mut u8) -> bool>() };
        u64::from(f(capture))
    }
    let mut f = f;
    // SAFETY: `f` outlives the call, and the call returns as any does unless `f` answers that the capture names somewhere else to go.
    unsafe { __os_context_call(run, core::ptr::from_mut(&mut f).cast()) };
}

/// What [`call`] found in the context as the handler left it.
pub(crate) struct Left {
    pub context: sigframe::Context,
    /// The handler changed the `pc`: the capture is to be resumed.
    pub jumps: bool,
}

/// Write the frame of `info` on the handler's stack from `capture`, call `handler` with it, and read it back into `capture`. A frame that
/// does not fit the alternate stack, or whose records the handler broke, ends the process with `SIGSEGV`, as on Linux.
pub(crate) fn call(
    capture: *mut u8,
    handler: usize,
    info: &sigframe::Info,
    sigmask: u64,
    stacks: &Stacks,
) -> Left {
    struct State<'a> {
        capture: *mut u8,
        handler: usize,
        info: &'a sigframe::Info,
        stacks: &'a Stacks,
        context: sigframe::Context,
    }
    extern "C" fn on_frame(arg: *mut c_void, base: *mut u8) {
        // SAFETY: the pointer `call` made of its own local.
        let state = unsafe { &mut *arg.cast::<State>() };
        let s = state.stacks;
        if (s.on || s.switch) && (base as usize) < s.ss {
            crate::sig::terminate(11);
        }
        let vlenb = crate::sigthread::vlenb();
        // SAFETY: `__os_call_below` left these bytes above this call's `sp`, on the stack the handler is to have.
        let frame = unsafe { core::slice::from_raw_parts_mut(base, sigframe::frame_size(vlenb)) };
        // SAFETY: `__os_context_call`'s capture, above every frame of this delivery, laid out as these three: this call's alone.
        let (general, float, vector) = unsafe {
            (
                &mut *state.capture.cast::<sigframe::General>(),
                &mut *state.capture.add(FLOAT_AT).cast::<sigframe::Float>(),
                core::slice::from_raw_parts_mut(
                    state.capture.add(VECTOR_AT),
                    sigframe::vector_state_len(vlenb),
                ),
            )
        };
        let (ra, point) = (general[0], __os_context_point as *const () as u64);
        let trailer = sigframe::Trailer::default();
        if !sigframe::write(
            frame,
            base as u64,
            state.info,
            &state.context,
            general,
            float,
            vector,
            vlenb,
            &trailer,
        ) {
            crate::sig::terminate(11);
        }
        // SAFETY: a function pointer the program registered with `sigaction` and `SA_SIGINFO`: three arguments.
        let f: extern "C" fn(c_int, *const u8, *const u8) =
            unsafe { core::mem::transmute(state.handler) };
        // SAFETY: both are within the frame.
        f(state.info.signo, base, unsafe {
            base.add(sigframe::UCONTEXT_AT)
        });
        match sigframe::read(frame, general, float, vector, vlenb) {
            Some((context, _)) => state.context = context,
            None => crate::sig::terminate(11),
        }
        // (a jump with `ra` left alone: a function jumped to would return into the middle of the library. It returns to the point
        // that ends the process instead)
        if general[31] != point && general[0] == ra {
            general[0] = point;
        }
    }
    let mut state = State {
        capture,
        handler,
        info,
        stacks,
        context: sigframe::Context {
            flags: 0,
            link: 0,
            stack_sp: stacks.ss as u64,
            stack_flags: if stacks.size == 0 {
                crate::sig::SS_DISABLE
            } else {
                0
            },
            stack_size: stacks.size as u64,
            sigmask,
        },
    };
    let top = if stacks.switch {
        stacks.ss + stacks.size
    } else {
        0
    };
    // SAFETY: the room is below this frame or at the top of the stack the program gave for its handlers; `state` outlives the call.
    unsafe {
        __os_call_below(
            top,
            sigframe::frame_size(crate::sigthread::vlenb()),
            on_frame,
            core::ptr::from_mut(&mut state).cast(),
        )
    };
    // SAFETY: the capture's pc, the 32nd of its general registers.
    let pc = unsafe { capture.cast::<u64>().add(31).read() };
    Left {
        context: state.context,
        jumps: pc != __os_context_point as *const () as u64,
    }
}
