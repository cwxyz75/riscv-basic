//! A signal handler's frames in a `fork` child. The kernel maps the system library into the child at a base of its own
//! (KERNEL-V1-SPEC 4.5), so a frame the signal thread made may say addresses of a mapping the child has not got: its saved `pc`, if
//! the thread was in the library, and whatever registers held an address of the library's code or data page (the program's own
//! stubs hold the entry they are about to call in one). They are moved to the child's mapping, in the frame's context and in its
//! trailer, which the return compares, as the frame's handler returns. (The handler itself, in the child, is shown the addresses
//! the frame was made with.)

use core::sync::atomic::{AtomicUsize, Ordering};

/// The library's code and data page as the processes this one was forked from had them (0: none). A frame is moved as its handler
/// returns, however many forks are between, so the ranges before the parent's are kept too, the oldest given up first.
static BEFORE: [[AtomicUsize; 2]; 8] = [const { [const { AtomicUsize::new(0) }; 2] }; 8];
static NEXT: AtomicUsize = AtomicUsize::new(0);

/// `fork`, in the parent, before the memory is copied: the library's code and data page are at `lo..hi`.
pub(crate) fn note_library(lo: usize, hi: usize) {
    if BEFORE.iter().any(|r| r[0].load(Ordering::SeqCst) == lo) {
        return;
    }
    let i = NEXT.fetch_add(1, Ordering::SeqCst) % BEFORE.len();
    BEFORE[i][1].store(hi, Ordering::SeqCst);
    BEFORE[i][0].store(lo, Ordering::SeqCst);
}

/// Where `v` is now, if it is an address in the library as a process before this one had it mapped. (By value: an integer of the
/// program's that happens to lie in those few pages of the address space moves too; the library's base is random.)
fn moved(v: u64, here: u64) -> Option<u64> {
    BEFORE.iter().find_map(|r| {
        let [lo, hi] = [0, 1].map(|i| r[i].load(Ordering::SeqCst) as u64);
        (lo != here && (lo..hi).contains(&v)).then(|| v - lo + here)
    })
}

/// Move what the frame at `frame` says of an earlier library.
///
/// # Safety
/// `frame` is a whole signal frame on a stack of the calling thread's, and no handler can run over it now.
pub(crate) unsafe fn frame(frame: *mut u8) {
    if NEXT.load(Ordering::SeqCst) == 0 {
        return;
    }
    let here = rt::library::text().0 as u64;
    let vlenb = crate::sigthread::vlenb();
    // SAFETY: the caller's.
    let frame = unsafe { core::slice::from_raw_parts_mut(frame, sigframe::frame_size(vlenb)) };
    sigframe::relocate(frame, vlenb, |v| moved(v, here));
}
