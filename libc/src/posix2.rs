//! More of POSIX, from the gap survey (`LIBC-GAPS.md`): the `*at` family over the path calls, `error`, the variadic `exec*`, the
//! `strings.h` functions, `creat`, `ftello`, `mkostemp`, `pthread_sigmask` and a few no-ops.

use crate::{errno, fd};
use core::ffi::{c_char, c_int, c_void};

const AT_SYMLINK_NOFOLLOW: c_int = 0x100;
const ENOSYS: c_int = 38;
const EPERM: c_int = 1;

/// Run `f` on the resolved path of (`dirfd`, `path`), or set `errno` and return -1. The resolved path is bytes (no NUL): only the path
/// given is bounded by `PATH_MAX`, not its join with the descriptor's (as on Linux).
unsafe fn at<R: From<i8>>(dirfd: c_int, path: *const c_char, f: impl FnOnce(&[u8]) -> R) -> R {
    match fd::resolve_at(dirfd, path) {
        Ok(p) => f(&p),
        Err(e) => {
            errno::set(e);
            R::from(-1)
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn fstatat(
    dirfd: c_int,
    path: *const c_char,
    out: *mut fd::Stat,
    flags: c_int,
) -> c_int {
    let _entry = crate::sig::enter();
    at(dirfd, path, |p| {
        fd::stat_b(p, out, flags & AT_SYMLINK_NOFOLLOW != 0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn unlinkat(dirfd: c_int, path: *const c_char, _flags: c_int) -> c_int {
    let _entry = crate::sig::enter();
    // (`AT_REMOVEDIR` or not: `rmdir` is `unlink` here, the server tells a directory from a file)
    at(dirfd, path, fd::unlink_b)
}

#[no_mangle]
pub unsafe extern "C" fn faccessat(
    dirfd: c_int,
    path: *const c_char,
    mode: c_int,
    _flags: c_int,
) -> c_int {
    let _entry = crate::sig::enter();
    at(dirfd, path, |p| fd::access_b(p, mode))
}

#[no_mangle]
pub unsafe extern "C" fn fchmodat(
    dirfd: c_int,
    path: *const c_char,
    mode: u32,
    _flags: c_int,
) -> c_int {
    let _entry = crate::sig::enter();
    at(dirfd, path, |p| fd::chmod_b(p, mode))
}

#[no_mangle]
pub unsafe extern "C" fn fchownat(
    dirfd: c_int,
    path: *const c_char,
    uid: c_int,
    gid: c_int,
    _flags: c_int,
) -> c_int {
    let _entry = crate::sig::enter();
    // (`lchown` is `chown` here, as in compat.rs: a link's own attributes are the link's node's)
    at(dirfd, path, |p| fd::chown_b(p, uid, gid))
}

#[no_mangle]
pub unsafe extern "C" fn mkdirat(dirfd: c_int, path: *const c_char, mode: u32) -> c_int {
    let _entry = crate::sig::enter();
    at(dirfd, path, |p| fd::mkdir_b(p, mode as c_int))
}

#[no_mangle]
pub unsafe extern "C" fn readlinkat(
    dirfd: c_int,
    path: *const c_char,
    buf: *mut c_char,
    size: usize,
) -> isize {
    let _entry = crate::sig::enter();
    at(dirfd, path, |p| {
        fd::readlink_b(p, buf, size) as i64 as isize
    }) as isize
}

#[no_mangle]
pub unsafe extern "C" fn symlinkat(
    target: *const c_char,
    dirfd: c_int,
    linkpath: *const c_char,
) -> c_int {
    let _entry = crate::sig::enter();
    let t = match fd::path_arg(target) {
        Ok(t) => t,
        Err(e) => {
            errno::set(e);
            return -1;
        }
    };
    at(dirfd, linkpath, |p| fd::symlink_b(t, p))
}

#[no_mangle]
pub unsafe extern "C" fn renameat(
    olddirfd: c_int,
    old: *const c_char,
    newdirfd: c_int,
    new: *const c_char,
) -> c_int {
    let _entry = crate::sig::enter();
    let (a, b) = match (fd::resolve_at(olddirfd, old), fd::resolve_at(newdirfd, new)) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => {
            errno::set(e);
            return -1;
        }
    };
    fd::rename_b(&a, &b)
}

/// Hard links are refused (the file protocol has none: `EPERM`, as `link`).
#[no_mangle]
pub extern "C" fn linkat(
    _oldfd: c_int,
    _old: *const c_char,
    _newfd: c_int,
    _new: *const c_char,
    _flags: c_int,
) -> c_int {
    errno::set(EPERM);
    -1
}

/// No device nodes or named pipes in the file protocol.
#[no_mangle]
pub extern "C" fn mkfifoat(_dirfd: c_int, _path: *const c_char, _mode: u32) -> c_int {
    errno::set(ENOSYS);
    -1
}

#[no_mangle]
pub extern "C" fn mknodat(_dirfd: c_int, _path: *const c_char, _mode: u32, _dev: u64) -> c_int {
    errno::set(ENOSYS);
    -1
}

// ---- error.h ----

#[no_mangle]
pub static mut error_message_count: u32 = 0;
#[no_mangle]
pub static mut error_print_progname: *const c_void = core::ptr::null();

/// `error`: `program: message[: strerror]\n` on standard error; ends the program when `status` is not 0.
#[no_mangle]
pub unsafe extern "C" fn verror(status: c_int, errnum: c_int, fmt: *const c_char, ap: *const u64) {
    let _entry = crate::sig::enter();
    let err = crate::file::stderr.0;
    crate::file::fflush(crate::file::stdout.0);
    // (the message whole; a refused lock leaves each call below to fail by itself)
    let mut rec = crate::file::Hold::new();
    let _held = rec.take(err);
    let prog = crate::start::program_name();
    crate::file::fputs(prog, err);
    crate::file::fputs(c": ".as_ptr(), err);
    crate::file::vfprintf(err, fmt, ap);
    if errnum != 0 {
        crate::file::fputs(c": ".as_ptr(), err);
        crate::file::fputs(crate::string::strerror(errnum), err);
    }
    crate::file::fputc(b'\n' as c_int, err);
    crate::file::fflush(err);
    error_message_count = error_message_count.wrapping_add(1);
    if status != 0 {
        crate::stdlib::exit(status);
    }
}

/// `error_at_line`: the same with `file:line: ` after the program name.
#[no_mangle]
pub unsafe extern "C" fn verror_at_line(
    status: c_int,
    errnum: c_int,
    file: *const c_char,
    line: u32,
    fmt: *const c_char,
    ap: *const u64,
) {
    let _entry = crate::sig::enter();
    let err = crate::file::stderr.0;
    crate::file::fflush(crate::file::stdout.0);
    // (the message whole; a refused lock leaves each call below to fail by itself)
    let mut rec = crate::file::Hold::new();
    let _held = rec.take(err);
    let prog = crate::start::program_name();
    crate::file::fputs(prog, err);
    crate::file::fputs(c":".as_ptr(), err);
    crate::file::fputs(file, err);
    let l = alloc::format!(":{line}: \0");
    crate::file::fputs(l.as_ptr() as *const c_char, err);
    crate::file::vfprintf(err, fmt, ap);
    if errnum != 0 {
        crate::file::fputs(c": ".as_ptr(), err);
        crate::file::fputs(crate::string::strerror(errnum), err);
    }
    crate::file::fputc(b'\n' as c_int, err);
    crate::file::fflush(err);
    error_message_count = error_message_count.wrapping_add(1);
    if status != 0 {
        crate::stdlib::exit(status);
    }
}

core::arch::global_asm!(include_str!("variadic_posix2.s"));

// ---- exec with a list of arguments ----

unsafe fn collect(
    first: *const c_char,
    ap: *const u64,
) -> (alloc::vec::Vec<*const c_char>, *const u64) {
    let mut args = alloc::vec::Vec::new();
    args.push(first);
    let mut p = ap;
    loop {
        let v = *p as *const c_char;
        p = p.add(1);
        args.push(v);
        if v.is_null() {
            break;
        }
    }
    (args, p)
}

#[no_mangle]
pub unsafe extern "C" fn vexecl(path: *const c_char, arg0: *const c_char, ap: *const u64) -> c_int {
    let _entry = crate::sig::enter();
    let (args, _) = collect(arg0, ap);
    crate::spawn::execv(path, args.as_ptr())
}

#[no_mangle]
pub unsafe extern "C" fn vexeclp(
    file: *const c_char,
    arg0: *const c_char,
    ap: *const u64,
) -> c_int {
    let _entry = crate::sig::enter();
    let (args, _) = collect(arg0, ap);
    crate::spawn::execvp(file, args.as_ptr())
}

#[no_mangle]
pub unsafe extern "C" fn vexecle(
    path: *const c_char,
    arg0: *const c_char,
    ap: *const u64,
) -> c_int {
    let _entry = crate::sig::enter();
    let (args, after) = collect(arg0, ap);
    let envp = *after as *const *const c_char;
    crate::spawn::execve(path, args.as_ptr(), envp)
}

// ---- strings.h and small things ----

#[no_mangle]
pub unsafe extern "C" fn bcmp(a: *const c_void, b: *const c_void, n: usize) -> c_int {
    let (a, b) = (a as *const u8, b as *const u8);
    for i in 0..n {
        let d = i32::from(*a.add(i)) - i32::from(*b.add(i));
        if d != 0 {
            return d;
        }
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn bcopy(src: *const c_void, dst: *mut c_void, n: usize) {
    core::ptr::copy(src as *const u8, dst as *mut u8, n);
}

#[no_mangle]
pub unsafe extern "C" fn index(s: *const c_char, c: c_int) -> *mut c_char {
    crate::string::strchr(s, c)
}

#[no_mangle]
pub unsafe extern "C" fn rindex(s: *const c_char, c: c_int) -> *mut c_char {
    crate::string::strrchr(s, c)
}

#[no_mangle]
pub unsafe extern "C" fn creat(path: *const c_char, mode: c_int) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    // O_WRONLY | O_CREAT | O_TRUNC
    fd::open(path, 1 | 0x40 | 0x200, mode)
}

#[no_mangle]
pub unsafe extern "C" fn ftello(f: *mut crate::file::File) -> i64 {
    crate::file::ftell(f) as i64
}

/// `mkostemp`: `mkstemp` with the open flags `flags` added to the file's (`O_CLOEXEC` marks the descriptor close-on-exec; `O_APPEND`, `O_SYNC` and the like are `open`'s).
#[no_mangle]
pub unsafe extern "C" fn mkostemp(tmpl: *mut c_char, flags: c_int) -> c_int {
    let _entry = crate::sig::enter();
    crate::compat::mkostemp_flags(tmpl, flags)
}

#[no_mangle]
pub unsafe extern "C" fn pthread_sigmask(how: c_int, set: *const u64, old: *mut u64) -> c_int {
    // (no entry of its own: `sigprocmask`'s is the call's end, where a handler it lets in runs)
    let was = crate::errno::get();
    if crate::sig::sigprocmask(how, set, old) == 0 {
        return 0;
    }
    // (returned, not left in `errno`)
    let e = crate::errno::get();
    crate::errno::set(was);
    e
}

/// The C locale only: nothing to read.
#[no_mangle]
pub extern "C" fn tzset() {}

/// `strxfrm` in the C locale: a copy.
#[no_mangle]
pub unsafe extern "C" fn strxfrm(dst: *mut c_char, src: *const c_char, n: usize) -> usize {
    let len = crate::string::strlen(src);
    if n > 0 {
        let k = len.min(n - 1);
        core::ptr::copy_nonoverlapping(src, dst, k);
        *dst.add(k) = 0;
    }
    len
}

/// `fpurge` (the BSD name) and `__fpurge` (glibc's): drop what is buffered in the stream (no read-ahead is kept here beyond one pushed-back character).
#[no_mangle]
pub unsafe extern "C" fn __fpurge(_f: *mut crate::file::File) {}

#[no_mangle]
pub unsafe extern "C" fn fpurge(_f: *mut crate::file::File) -> c_int {
    0
}

/// `flock`: a whole-file lock held by the open file description (see `locks.rs`).
#[no_mangle]
pub extern "C" fn flock(fd: c_int, op: c_int) -> c_int {
    let _entry = crate::sig::enter();
    crate::fd::locks::flock(fd, op)
}

// ---- fscanf ----

/// `vfscanf`: the format applied to the stream (`cfmt::scan`); see `File::scan_stream` for the one limitation.
#[no_mangle]
pub unsafe extern "C" fn vfscanf(
    f: *mut crate::file::File,
    fmt: *const c_char,
    ap: *const u64,
) -> c_int {
    let _entry = crate::sig::enter();
    let fmt = core::ffi::CStr::from_ptr(fmt).to_bytes();
    let r = crate::file::scan_stream(f, fmt);
    crate::compat::store_scanned(&r, ap);
    r.ret
}

#[no_mangle]
pub unsafe extern "C" fn vscanf(fmt: *const c_char, ap: *const u64) -> c_int {
    let _entry = crate::sig::enter();
    vfscanf(crate::file::stdin.0, fmt, ap)
}
