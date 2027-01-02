//! A walk of a thread's frame records (user programs are built with frame pointers, non-leaf): `s0` points at the caller's `sp`, with the
//! return address at `s0 - 8` and the caller's `s0` at `s0 - 16`. A thread's first frame has `s0` and `ra` zero. A leaf keeps its return
//! address in `ra` and makes no record.
//!
//! A walk reads memory a broken chain may point anywhere with, so every word is asked about first and a bad one ends the walk: it never
//! faults. A handler the signal thread started returns to the library's restorer (`SIGNAL_RETURN`) with `s0` still the interrupted code's;
//! the walk reads the interrupted `pc`, `ra` and `s0` from the frame's `ucontext`. Stacks may change on the way (an alternate stack, a
//! handler's), so the addresses need not rise: a walk is bounded in length instead.

use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

use crate::abi::status::Status;
use crate::sys;

/// The longest walk.
pub const MAX_FRAMES: usize = 64;

/// Where a signal handler's return goes (`__os_sigreturn`), and where the `ucontext`'s registers are above the handler's `sp` at entry:
/// set by the C library before it can deliver (0: no C library).
pub static SIGNAL_RETURN: AtomicUsize = AtomicUsize::new(0);
pub static SIGNAL_REGS: AtomicUsize = AtomicUsize::new(0);

/// The word at `at`, if it is aligned and can be read. (A futex poll reads the word and refuses an address it cannot read. It is not queued,
/// but a word in a page that a pager still owes is waited for: a corrupt chain that leads into such a page waits as any read of it would.)
fn word(at: usize) -> Option<usize> {
    if at % 8 != 0 {
        return None;
    }
    match sys::futex_wait(at as *const u32, 0, 0).status() {
        Some(Status::ShouldWait | Status::TimedOut) => {
            // SAFETY: the kernel has just read the word at `at`; 8-aligned, it is in one page.
            Some(unsafe { core::ptr::read_volatile(at as *const usize) })
        }
        _ => None,
    }
}

/// The record at `fp`: the return address and the caller's `s0`.
fn record(fp: usize) -> Option<(usize, usize)> {
    if fp % 16 != 0 || fp < 16 {
        return None;
    }
    Some((word(fp - 8)?, word(fp - 16)?))
}

/// The calling function's `s0`.
#[inline(always)]
pub fn frame_pointer() -> usize {
    let fp: usize;
    // SAFETY: reads a register.
    unsafe { core::arch::asm!("mv {}, s0", out(reg) fp, options(nomem, nostack)) };
    fp
}

/// Call `f` with each return address from the record at `fp` outwards, and with the interrupted `pc` where the walk crosses a signal frame.
pub fn walk(fp: usize, f: &mut dyn FnMut(usize)) {
    walk_from(0, fp, f);
}

/// [`walk`] for code that was interrupted with `ra` and `s0 = fp` (a signal's context; report its `pc` first). Its `ra` is reported if the
/// record at `fp` does not hold the same: a leaf's return address is nowhere else, nor is that of a function whose record is not made yet.
/// (A function interrupted after a call it made holds a stale `ra`: the walk then reports one address more, inside that function.)
pub fn walk_from(ra: usize, fp: usize, f: &mut dyn FnMut(usize)) {
    let (mut held, mut fp) = (ra, fp);
    for _ in 0..MAX_FRAMES {
        let next = record(fp);
        if held != 0 && next.map(|n| n.0) != Some(held) {
            f(held);
        }
        held = 0;
        let Some((ra, up)) = next else { break };
        if ra == 0 {
            break;
        }
        if ra == SIGNAL_RETURN.load(Ordering::Relaxed) {
            // (this record is the handler's, and `fp` its `sp` at entry: the frame)
            let regs = fp.wrapping_add(SIGNAL_REGS.load(Ordering::Relaxed));
            let (Some(pc), Some(ra), Some(s0)) = (
                word(regs),
                word(regs.wrapping_add(8)),
                word(regs.wrapping_add(8 * 8)),
            ) else {
                break;
            };
            f(pc);
            (held, fp) = (ra, s0);
            continue;
        }
        f(ra);
        fp = up;
    }
}

/// A module of a dynamic program, for `##TRACE` (DL1): where it is mapped and what it is called.
pub struct Module {
    /// Where link address 0 is, and the end of what is mapped.
    pub base: usize,
    pub end: usize,
    pub name: &'static [u8],
}

/// A [`Module`] on the list: the loader allocates it before it can no longer fail, and [`add_module`] then links it.
pub struct Traced {
    pub module: Module,
    next: AtomicPtr<Traced>,
}

impl Traced {
    pub const fn new(module: Module) -> Traced {
        Traced {
            module,
            next: AtomicPtr::new(core::ptr::null_mut()),
        }
    }
}

/// The modules named so far, newest first. Only ever grows: a walk (also one from a panic) takes no lock.
static MODULES: AtomicPtr<Traced> = AtomicPtr::new(core::ptr::null_mut());

/// Name a module a dynamic loader mapped: a return address in it is written as `name+0x<link address>`. Each `Traced` is added once.
pub fn add_module(traced: &'static Traced) {
    let mut head = MODULES.load(Ordering::Acquire);
    loop {
        traced.next.store(head, Ordering::Relaxed);
        match MODULES.compare_exchange(
            head,
            core::ptr::from_ref(traced).cast_mut(),
            Ordering::Release,
            Ordering::Acquire,
        ) {
            Ok(_) => return,
            Err(now) => head = now,
        }
    }
}

/// The module that `at` is in.
pub fn module_of(at: usize) -> Option<&'static Module> {
    let mut p = MODULES.load(Ordering::Acquire);
    // SAFETY: every pointer on the list was made from a `&'static Traced`.
    while let Some(t) = unsafe { p.as_ref() } {
        if t.module.base <= at && at < t.module.end {
            return Some(&t.module);
        }
        p = t.next.load(Ordering::Relaxed);
    }
    None
}
