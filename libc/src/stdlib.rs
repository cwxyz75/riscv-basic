//! `<stdlib.h>`: allocation, number parsing (over `cfmt`), `qsort`/`bsearch`, `rand`, `exit`.

use crate::errno;
use crate::sync::Mutex;
use alloc::alloc::{alloc, dealloc, realloc as rust_realloc, Layout};
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_long, c_longlong, c_ulong, c_ulonglong, c_void};
use core::sync::atomic::{AtomicU64, Ordering};

/// Every block carries, in the 16 bytes below the pointer handed out, the size asked for and the alignment (16 unless
/// `posix_memalign` and its kin asked for more), so `free` and `realloc` need nothing else. The block itself is `rt`'s allocator's
/// (LSC1): the one Rust's `alloc` uses, with no second lock.
const HEADER: usize = 16;

/// The layout of the allocation behind a block of `n` bytes aligned to `align` (at least `HEADER`): the header sits in the
/// `align` bytes before the block.
fn layout_of(n: usize, align: usize) -> Option<Layout> {
    Layout::from_size_align(n.checked_add(align)?, align).ok()
}

fn allocate(n: usize, align: usize) -> *mut c_void {
    let Some(layout) = layout_of(n, align) else {
        return core::ptr::null_mut();
    };
    // SAFETY: a non-zero-size layout.
    let base = unsafe { alloc(layout) };
    if base.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: `base` holds `n + align` bytes aligned to `align`, and `align` is at least `HEADER`.
    unsafe {
        let p = base.add(align);
        let header = p.sub(HEADER) as *mut usize;
        *header = n;
        *header.add(1) = align;
        p as *mut c_void
    }
}

/// The size asked for and the alignment of the live block at `p`.
unsafe fn header(p: *mut c_void) -> (usize, usize) {
    let header = (p as *const u8).sub(HEADER) as *const usize;
    (*header, *header.add(1))
}

#[no_mangle]
pub extern "C" fn malloc(n: usize) -> *mut c_void {
    let _entry = crate::sig::enter();
    let p = allocate(n, HEADER);
    if p.is_null() {
        errno::set(errno::ENOMEM);
    }
    p
}

#[no_mangle]
pub extern "C" fn calloc(count: usize, size: usize) -> *mut c_void {
    let _entry = crate::sig::enter();
    let Some(n) = count.checked_mul(size) else {
        errno::set(errno::ENOMEM);
        return core::ptr::null_mut();
    };
    let p = malloc(n);
    if !p.is_null() {
        // SAFETY: `p` is valid for `n` bytes.
        unsafe { core::ptr::write_bytes(p as *mut u8, 0, n) };
    }
    p
}

#[no_mangle]
pub unsafe extern "C" fn free(p: *mut c_void) {
    let _entry = crate::sig::enter();
    if p.is_null() {
        return;
    }
    let (n, align) = header(p);
    dealloc(
        (p as *mut u8).sub(align),
        Layout::from_size_align_unchecked(n + align, align),
    );
}

#[no_mangle]
pub unsafe extern "C" fn realloc(p: *mut c_void, n: usize) -> *mut c_void {
    let _entry = crate::sig::enter();
    if p.is_null() {
        return malloc(n);
    }
    if n == 0 {
        free(p);
        return core::ptr::null_mut();
    }
    let (old, align) = header(p);
    // (a block of `aligned_alloc` moves to an ordinary one: `realloc` promises no more than `malloc`'s alignment)
    if align == HEADER {
        let (Some(was), Some(is)) = (layout_of(old, HEADER), layout_of(n, HEADER)) else {
            errno::set(errno::ENOMEM);
            return core::ptr::null_mut();
        };
        let base = rust_realloc((p as *mut u8).sub(HEADER), was, is.size());
        if base.is_null() {
            errno::set(errno::ENOMEM);
            return core::ptr::null_mut();
        }
        *(base as *mut usize) = n;
        return base.add(HEADER) as *mut c_void;
    }
    let q = malloc(n);
    if q.is_null() {
        return q;
    }
    core::ptr::copy_nonoverlapping(p as *const u8, q as *mut u8, old.min(n));
    free(p);
    q
}

/// `aligned_alloc` (C11): `align` a power of two, else `EINVAL`.
#[no_mangle]
pub extern "C" fn aligned_alloc(align: usize, n: usize) -> *mut c_void {
    let _entry = crate::sig::enter();
    if !align.is_power_of_two() {
        errno::set(errno::EINVAL);
        return core::ptr::null_mut();
    }
    let p = allocate(n, align.max(HEADER));
    if p.is_null() {
        errno::set(errno::ENOMEM);
    }
    p
}

#[no_mangle]
pub extern "C" fn memalign(align: usize, n: usize) -> *mut c_void {
    let _entry = crate::sig::enter();
    aligned_alloc(align, n)
}

/// `posix_memalign`: the error is the result (`errno` is left alone), and `*out` is written only on success.
#[no_mangle]
pub unsafe extern "C" fn posix_memalign(out: *mut *mut c_void, align: usize, n: usize) -> c_int {
    let _entry = crate::sig::enter();
    if !align.is_power_of_two() || !align.is_multiple_of(core::mem::size_of::<*mut c_void>()) {
        return errno::EINVAL;
    }
    let p = allocate(n, align.max(HEADER));
    if p.is_null() {
        return errno::ENOMEM;
    }
    *out = p;
    0
}

#[no_mangle]
pub extern "C" fn abs(x: c_int) -> c_int {
    x.wrapping_abs()
}
#[no_mangle]
pub extern "C" fn labs(x: c_long) -> c_long {
    x.wrapping_abs()
}
#[no_mangle]
pub extern "C" fn llabs(x: c_longlong) -> c_longlong {
    x.wrapping_abs()
}

/// The bytes of the C string at `s` (without the NUL), for the parsers. This scans to the NUL, so
/// each `strtol`/`strtod` call is O(strlen); fine for the short buffers C programs tokenise.
unsafe fn text<'a>(s: *const c_char) -> &'a [u8] {
    let mut n = 0;
    while *s.add(n) != 0 {
        n += 1;
    }
    core::slice::from_raw_parts(s as *const u8, n)
}

unsafe fn set_end(end: *mut *mut c_char, s: *const c_char, used: usize) {
    if !end.is_null() {
        *end = s.add(used) as *mut c_char;
    }
}

#[no_mangle]
pub unsafe extern "C" fn strtol(s: *const c_char, end: *mut *mut c_char, base: c_int) -> c_long {
    let r = cfmt::strtol(text(s), base as u32);
    set_end(end, s, r.len);
    if r.range_error {
        errno::set(errno::ERANGE);
    }
    r.value as c_long
}

#[no_mangle]
pub unsafe extern "C" fn strtoll(
    s: *const c_char,
    end: *mut *mut c_char,
    base: c_int,
) -> c_longlong {
    strtol(s, end, base) as c_longlong
}

#[no_mangle]
pub unsafe extern "C" fn strtoul(s: *const c_char, end: *mut *mut c_char, base: c_int) -> c_ulong {
    let r = cfmt::strtoul(text(s), base as u32);
    set_end(end, s, r.len);
    if r.range_error {
        errno::set(errno::ERANGE);
    }
    r.value as c_ulong
}

#[no_mangle]
pub unsafe extern "C" fn strtoull(
    s: *const c_char,
    end: *mut *mut c_char,
    base: c_int,
) -> c_ulonglong {
    strtoul(s, end, base) as c_ulonglong
}

#[no_mangle]
pub unsafe extern "C" fn strtod(s: *const c_char, end: *mut *mut c_char) -> f64 {
    let r = cfmt::strtod(text(s));
    set_end(end, s, r.len);
    if r.range_error {
        errno::set(errno::ERANGE);
    }
    r.value
}

#[no_mangle]
pub unsafe extern "C" fn atoi(s: *const c_char) -> c_int {
    strtol(s, core::ptr::null_mut(), 10) as c_int
}
#[no_mangle]
pub unsafe extern "C" fn atol(s: *const c_char) -> c_long {
    strtol(s, core::ptr::null_mut(), 10)
}
#[no_mangle]
pub unsafe extern "C" fn atof(s: *const c_char) -> f64 {
    strtod(s, core::ptr::null_mut())
}

type Compare = unsafe extern "C" fn(*const c_void, *const c_void) -> c_int;

unsafe fn swap(a: *mut u8, b: *mut u8, size: usize) {
    if a != b {
        core::ptr::swap_nonoverlapping(a, b, size);
    }
}

/// Heapsort: in place, O(n log n), no recursion (qsort need not be stable).
#[no_mangle]
pub unsafe extern "C" fn qsort(base: *mut c_void, n: usize, size: usize, cmp: Compare) {
    if n < 2 || size == 0 {
        return;
    }
    let at = |i: usize| (base as *mut u8).add(i * size);
    let sift = |mut root: usize, end: usize| loop {
        let mut child = 2 * root + 1;
        if child >= end {
            return;
        }
        if child + 1 < end && cmp(at(child) as *const c_void, at(child + 1) as *const c_void) < 0 {
            child += 1;
        }
        if cmp(at(root) as *const c_void, at(child) as *const c_void) >= 0 {
            return;
        }
        swap(at(root), at(child), size);
        root = child;
    };
    for start in (0..n / 2).rev() {
        sift(start, n);
    }
    for end in (1..n).rev() {
        swap(at(0), at(end), size);
        sift(0, end);
    }
}

#[no_mangle]
pub unsafe extern "C" fn bsearch(
    key: *const c_void,
    base: *const c_void,
    n: usize,
    size: usize,
    cmp: Compare,
) -> *mut c_void {
    let (mut lo, mut hi) = (0usize, n);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let p = (base as *const u8).add(mid * size);
        let c = cmp(key, p as *const c_void);
        if c == 0 {
            return p as *mut c_void;
        }
        if c < 0 {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    core::ptr::null_mut()
}

static RAND_STATE: AtomicU64 = AtomicU64::new(1);

#[no_mangle]
pub extern "C" fn srand(seed: u32) {
    RAND_STATE.store(u64::from(seed), Ordering::Relaxed);
}

/// A 64-bit LCG (Knuth's MMIX constants); the high bits are returned, 31 of them. The load and the store are no one step: two threads may get
/// the same number, which POSIX allows of `rand`.
#[no_mangle]
pub extern "C" fn rand() -> c_int {
    let s = RAND_STATE
        .load(Ordering::Relaxed)
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    RAND_STATE.store(s, Ordering::Relaxed);
    (s >> 33) as c_int
}

/// The handlers, in registration order. Taken only to push or pop (never across a handler's call), so it is a leaf lock.
static ATEXIT: Mutex<Vec<extern "C" fn()>> = Mutex::new(Vec::new());

/// Register `f` to run at exit. No count (OD406): the list grows with memory, and a refusal (-1) is the allocator's.
#[no_mangle]
pub extern "C" fn atexit(f: extern "C" fn()) -> c_int {
    let _entry = crate::sig::enter();
    let mut list = ATEXIT.lock();
    if list.try_reserve(1).is_err() {
        return -1;
    }
    list.push(f);
    0
}

/// Run the registered handlers, last registered first (each at most once). One entry is popped under the lock and called
/// with the lock released, so a handler may register another, which runs next (as glibc's).
pub fn run_atexit() {
    let _entry = crate::sig::enter();
    loop {
        let f = ATEXIT.lock().pop();
        match f {
            Some(f) => crate::sig::callback(f),
            None => break,
        }
    }
}

#[no_mangle]
pub extern "C" fn exit(code: c_int) -> ! {
    let _entry = crate::sig::enter();
    // (an `exit` from a handler leaves the stream calls under it for good: their locks are let go)
    crate::file::leave_holds(0, u64::MAX);
    run_atexit();
    // (DL1: the fini arrays of a dynamic program and its libraries, after the handlers)
    crate::start::run_fini();
    // (and the streams it holds that no call of its records: `flockfile`'s, and those of calls a jump nobody saw left)
    crate::file::release_owned();
    crate::file::flush_all();
    // (what the flush raised, a `SIGPIPE`, is acted on: this entry is never left)
    crate::sig::deliver();
    rt::sys::exit(code)
}

#[no_mangle]
pub extern "C" fn _Exit(code: c_int) -> ! {
    let _entry = crate::sig::enter();
    rt::sys::exit(code)
}

#[no_mangle]
pub extern "C" fn abort() -> ! {
    let _entry = crate::sig::enter();
    crate::sig::abort_signal()
}

/// The environment (`NAME=value` strings, NUL-terminated), set by `run_main`; C sees it as `environ`.
#[export_name = "environ"]
pub static mut ENVIRON: *mut *mut c_char = core::ptr::null_mut();

#[no_mangle]
pub unsafe extern "C" fn getenv(name: *const c_char) -> *mut c_char {
    let want = text(name);
    let mut p = ENVIRON;
    if p.is_null() {
        return core::ptr::null_mut();
    }
    while !(*p).is_null() {
        let e = text(*p);
        if e.len() > want.len() && &e[..want.len()] == want && e[want.len()] == b'=' {
            return (*p).add(want.len() + 1);
        }
        p = p.add(1);
    }
    core::ptr::null_mut()
}

#[no_mangle]
pub unsafe extern "C" fn __assert_fail(expr: *const c_char, file: *const c_char, line: c_int) -> ! {
    let _entry = crate::sig::enter();
    let mut msg: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    msg.extend_from_slice(b"assertion failed: ");
    msg.extend_from_slice(text(expr));
    msg.extend_from_slice(b", file ");
    msg.extend_from_slice(text(file));
    msg.extend_from_slice(b", line ");
    msg.extend_from_slice(alloc::format!("{line}\n").as_bytes());
    crate::file::write_stderr_now(&msg);
    abort()
}
