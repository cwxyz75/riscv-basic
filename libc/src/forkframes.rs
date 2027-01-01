//! A signal handler's frames in a `fork` child. The kernel maps the system library into the child at a base of its own
//! (KERNEL-V1-SPEC 4.5), so a frame made in the parent may say addresses of a mapping the child has not got: its saved `pc`, if the
//! thread was in the library, and whatever registers held an address of the library's code or data page (the program's own stubs
//! hold the entry they are about to call in one). Each frame says where the library was when it was made; as its handler returns
//! they are moved to where it is now. (The handler itself, in the child, is shown the addresses the frame was made with.) By value:
//! an integer of the program's that lay in those pages of the parent's as the signal came is moved too.

/// The bytes from the library's code to the end of what a program may hold the address of: its code, then its data page.
fn library() -> (u64, u64) {
    let (base, text_end) = rt::library::text();
    let end = text_end.max(rt::library::data_addr() + 4096);
    (base as u64, (end - base) as u64)
}

/// Where the library's code is, as a frame made now says it.
pub(crate) fn here() -> u64 {
    library().0
}

/// Move what the frame at `frame` says of an earlier library. The answer, if it said one: how an address that the library's records
/// hold of that one is moved ([`Moved`]).
///
/// # Safety
/// `frame` is a whole signal frame on a stack of the calling thread's, and no handler can run over it now.
pub(crate) unsafe fn frame(frame: *mut u8) -> Option<Moved> {
    let (here, len) = library();
    let vlenb = crate::sigthread::vlenb();
    // SAFETY: the caller's.
    let frame = unsafe { core::slice::from_raw_parts_mut(frame, sigframe::frame_size(vlenb)) };
    sigframe::relocate(frame, vlenb, here, len).map(|was| Moved { was, here, len })
}

/// Where the library was and is.
#[derive(Clone, Copy)]
pub(crate) struct Moved {
    pub was: u64,
    pub here: u64,
    pub len: u64,
}
