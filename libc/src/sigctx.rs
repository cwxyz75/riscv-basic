//! The `ucontext` of a handler that its own thread runs: at a library call's return and in a blocking call (the signal thread makes the
//! others: `sigthread.rs`). The frame is the same, `sigframe`'s, on the handler's stack.
//!
//! **What the context is of.** The thread as a call of [`__os_context_call`] leaves it: `pc` and `ra` are its return point, `s0` a frame record
//! over the call's own return address, `sp` below the interrupted call's caller. Every register a call does not keep is dead there; the
//! ones it keeps are the program's, or the library's frames' own.
//!
//! **What a handler may change.** Everything counts. `uc_sigmask` and `uc_stack` are applied as the handler returns, the floating-point and
//! vector registers are loaded from the context. With the `pc` left alone the general registers are loaded here (but `t5` and `t6`, dead at
//! this point). A changed `pc` leaves for it through the signal thread's return (`__os_sigreturn`), which writes all of them.
//!
//! **Coming back.** All of the library's bookkeeping is done before the registers are loaded. At a call's end, code that was sent elsewhere
//! and comes back to the old `pc` goes on with the call's return. In a wait, a changed `pc` leaves the call for good (as `siglongjmp`
//! does), and coming back ends the process ([`came_back`]); the same for a frame of the signal thread's taken inside a server call
//! (`words.rs`). What says so is a flag in the left call's own frame, set before any register is loaded: a come-back after
//! the program has used that stack again returns through overwritten frames, with or without the flag, as on Linux.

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
    /// Capture the thread's registers on its stack, call `f(arg, capture)`, and return: with the floating-point and vector state of the
    /// capture, and if `f` answered 1, with its general registers too (its `pc` is then [`__os_context_resume`]).
    fn __os_context_call(f: extern "C" fn(*mut c_void, *mut u8) -> u64, arg: *mut c_void);
    /// The capture's `pc` and `ra`: the return out of [`__os_context_call`], which needs `s0` alone.
    fn __os_context_resume();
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
    "  la t0, __os_context_resume",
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
    "  bnez a0, 1f",
    ".globl __os_context_resume",
    "__os_context_resume:",
    "  ld ra, -8(s0)",
    "  ld t0, -16(s0)",
    "  mv sp, s0",
    "  mv s0, t0",
    "  ret",
    // (the handler changed general registers and left the pc: they are loaded from the capture, which is above `sp` until the last
    // instructions)
    "1:",
    "  mv t6, sp",
    ".irp n,1,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29",
    "  ld x\\n, (\\n*8-8)(t6)",
    ".endr",
    "  ld t5, 8(t6)",
    "  ld t6, 248(t6)",
    "  mv sp, t5",
    "  jr t6",
    ".option pop",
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

/// Code that a handler in a wait sent elsewhere has come back into the call it left.
pub(crate) fn came_back() -> ! {
    // (no handler from here: the depth is raised and never lowered, and the thread counts as holding a lock, under which no server call or
    // wait lets one run)
    crate::sig::hold_for_exit();
    crate::sync::taken();
    let line = b"libc: code that a signal handler sent elsewhere came back to the old pc: the process ends\n";
    if !crate::fd::try_stderr(line) {
        // (no stream there, or the table is busy: written as any write is)
        // SAFETY: the line's own bytes.
        unsafe { crate::fd::write(2, line.as_ptr().cast(), line.len()) };
    }
    crate::sig::terminate(11)
}

/// Run `f` with a capture of the thread's registers. It answers whether to load the capture's general registers as this returns.
pub(crate) fn with_capture(f: &mut dyn FnMut(*mut u8) -> bool) {
    extern "C" fn run(arg: *mut c_void, capture: *mut u8) -> u64 {
        // SAFETY: the pointer `with_capture` made of its own local.
        let f = unsafe { &mut *arg.cast::<&mut dyn FnMut(*mut u8) -> bool>() };
        u64::from(f(capture))
    }
    let mut f = f;
    // SAFETY: `f` outlives the call, and the call returns as any does.
    unsafe { __os_context_call(run, core::ptr::from_mut(&mut f).cast()) };
}

/// The parts of a capture, as `sigframe` takes them.
///
/// # Safety
/// `capture` is `__os_context_call`'s, above every frame of this delivery, and no other reference to it is live.
unsafe fn parts<'a>(
    capture: *mut u8,
    vlenb: usize,
) -> (
    &'a mut sigframe::General,
    &'a mut sigframe::Float,
    &'a mut [u8],
) {
    // SAFETY: the caller's; the capture is laid out as these three.
    unsafe {
        (
            &mut *capture.cast::<sigframe::General>(),
            &mut *capture.add(FLOAT_AT).cast::<sigframe::Float>(),
            core::slice::from_raw_parts_mut(
                capture.add(VECTOR_AT),
                sigframe::vector_state_len(vlenb),
            ),
        )
    }
}

/// What [`call`] found in the context as the handler left it.
pub(crate) struct Left {
    pub context: sigframe::Context,
    /// The handler changed a general register.
    pub changed: bool,
    /// The handler changed `s0`, the frame the return point returns through: the context is another delivery's.
    pub switched: bool,
    /// The handler changed the `pc`: the capture is to be gone to ([`leave_for`]).
    pub jumps: bool,
    /// Where the context says to go on.
    pub pc: u64,
    pub sp: u64,
}

/// The `pc` and `sp` of the context that [`call`] writes of `capture`.
pub(crate) fn taken(capture: *mut u8) -> (u64, u64) {
    // SAFETY: the capture's general registers, `x2` second.
    let sp = unsafe { capture.cast::<u64>().add(1).read() };
    (__os_context_resume as *const () as u64, sp)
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
        changed: bool,
        switched: bool,
        jumps: bool,
        pc: u64,
        sp: u64,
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
        // SAFETY: this delivery's capture, this call's alone.
        let (general, float, vector) = unsafe { parts(state.capture, vlenb) };
        // (the context is of the return out of the capture: `ra` is that point too, so that a function jumped to returns there)
        let point = __os_context_resume as *const () as u64;
        (general[0], general[31]) = (point, point);
        let taken = *general;
        let trailer = [0; sigframe::TRAILER_WORDS];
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
        state.changed = *general != taken;
        // (x8: every delivery's return point is the same `pc`, and its frame tells them apart)
        state.switched = general[7] != taken[7];
        state.jumps = general[31] != point;
        (state.pc, state.sp) = (general[31], general[1]);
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
        changed: false,
        switched: false,
        jumps: false,
        pc: 0,
        sp: 0,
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
    Left {
        context: state.context,
        changed: state.changed,
        switched: state.switched,
        jumps: state.jumps,
        pc: state.pc,
        sp: state.sp,
    }
}

/// Go where the capture says, through the signal thread's return of a handler: a frame of it is made below here and given to
/// `__os_sigreturn`, which writes every register and does what any handler's return does (the mask, the alternate stack, a cancellation,
/// the next signal). The caller has counted the frame and seen that the thread has a save area.
pub(crate) fn leave_for(
    capture: *mut u8,
    info: &sigframe::Info,
    context: &sigframe::Context,
    trailer: &sigframe::Trailer,
) -> ! {
    struct State<'a> {
        capture: *mut u8,
        info: &'a sigframe::Info,
        context: &'a sigframe::Context,
        trailer: &'a sigframe::Trailer,
    }
    extern "C" fn on_frame(arg: *mut c_void, base: *mut u8) {
        // SAFETY: the pointer `leave_for` made of its own local.
        let state = unsafe { &*arg.cast::<State>() };
        let vlenb = crate::sigthread::vlenb();
        // SAFETY: `__os_call_below` left these bytes above this call's `sp`.
        let frame = unsafe { core::slice::from_raw_parts_mut(base, sigframe::frame_size(vlenb)) };
        // SAFETY: this delivery's capture, this call's alone.
        let (general, float, vector) = unsafe { parts(state.capture, vlenb) };
        if !sigframe::write(
            frame,
            base as u64,
            state.info,
            state.context,
            general,
            float,
            vector,
            vlenb,
            state.trailer,
        ) {
            crate::sig::terminate(11);
        }
        // SAFETY: the restorer takes a whole frame at `sp` and never returns; nothing below `base` is used again.
        unsafe {
            core::arch::asm!(
                "mv sp, {base}",
                "tail __os_sigreturn",
                base = in(reg) base,
                options(noreturn)
            )
        }
    }
    let mut state = State {
        capture,
        info,
        context,
        trailer,
    };
    // SAFETY: the room is below this frame; `on_frame` does not return.
    unsafe {
        __os_call_below(
            0,
            sigframe::frame_size(crate::sigthread::vlenb()),
            on_frame,
            core::ptr::from_mut(&mut state).cast(),
        )
    };
    crate::sig::terminate(11)
}
