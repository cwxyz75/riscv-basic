//! The small POSIX and GNU functions BusyBox and other ported software call that are thin glue over what the library already
//! has (UV8): the `*_unlocked` stdio names (a stream has no lock of its own, so they are the plain ones), `dprintf`,
//! `vasprintf`, `getopt`, `dirname`, a few string functions and `dup2` for the standard streams.

use core::ffi::{c_char, c_int, c_void};
use mapcore::{Gone, Kind, Piece, Release, Table};

extern "C" {
    fn getc(f: *mut c_void) -> c_int;
    fn getchar() -> c_int;
    fn putc(c: c_int, f: *mut c_void) -> c_int;
    fn putchar(c: c_int) -> c_int;
    fn fputs(s: *const c_char, f: *mut c_void) -> c_int;
    fn fgets(s: *mut c_char, n: c_int, f: *mut c_void) -> *mut c_char;
    fn ferror(f: *mut c_void) -> c_int;
    fn feof(f: *mut c_void) -> c_int;
    fn fileno(f: *mut c_void) -> c_int;
    fn vsnprintf(buf: *mut c_char, n: usize, fmt: *const c_char, ap: *mut c_void) -> c_int;
    fn malloc(n: usize) -> *mut c_void;
    fn write(fd: c_int, buf: *const c_void, n: usize) -> isize;
    fn getenv(name: *const c_char) -> *mut c_char;
    fn open(path: *const c_char, flags: c_int, mode: c_int) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, n: usize) -> isize;
    fn close(fd: c_int) -> c_int;
    fn fseek(f: *mut c_void, off: i64, whence: c_int) -> c_int;
}

// ---- stdio names ----

// (each only forwards: the function it calls enters the library if it needs to)

#[no_mangle]
pub unsafe extern "C" fn getc_unlocked(f: *mut c_void) -> c_int {
    getc(f)
}
#[no_mangle]
pub unsafe extern "C" fn getchar_unlocked() -> c_int {
    getchar()
}
#[no_mangle]
pub unsafe extern "C" fn putc_unlocked(c: c_int, f: *mut c_void) -> c_int {
    putc(c, f)
}
#[no_mangle]
pub unsafe extern "C" fn putchar_unlocked(c: c_int) -> c_int {
    putchar(c)
}
#[no_mangle]
pub unsafe extern "C" fn fputs_unlocked(s: *const c_char, f: *mut c_void) -> c_int {
    fputs(s, f)
}
#[no_mangle]
pub unsafe extern "C" fn fgets_unlocked(s: *mut c_char, n: c_int, f: *mut c_void) -> *mut c_char {
    fgets(s, n, f)
}
#[no_mangle]
pub unsafe extern "C" fn feof_unlocked(f: *mut c_void) -> c_int {
    feof(f)
}
#[no_mangle]
pub unsafe extern "C" fn ferror_unlocked(f: *mut c_void) -> c_int {
    ferror(f)
}
#[no_mangle]
pub unsafe extern "C" fn fileno_unlocked(f: *mut c_void) -> c_int {
    fileno(f)
}

/// `vasprintf`: format into a fresh `malloc`ed string (null on failure).
#[no_mangle]
pub unsafe extern "C" fn vasprintf(
    out: *mut *mut c_char,
    fmt: *const c_char,
    ap: *mut c_void,
) -> c_int {
    let _entry = crate::sig::enter();
    // (a `va_list` is passed on as it came: the size pass uses a copy, which the C ABI of this target makes a plain pointer)
    let n = vsnprintf(core::ptr::null_mut(), 0, fmt, ap);
    if n < 0 {
        return -1;
    }
    let buf = malloc(n as usize + 1) as *mut c_char;
    if buf.is_null() {
        return -1;
    }
    vsnprintf(buf, n as usize + 1, fmt, ap);
    *out = buf;
    n
}

/// `vdprintf` (`dprintf` is the variadic entry in `stdio.rs`): format and write to a descriptor.
#[no_mangle]
pub unsafe extern "C" fn vdprintf(fd: c_int, fmt: *const c_char, ap: *mut c_void) -> c_int {
    let _entry = crate::sig::enter();
    let mut s: *mut c_char = core::ptr::null_mut();
    let n = vasprintf(&mut s, fmt, ap);
    if n < 0 {
        return -1;
    }
    let mut done = 0usize;
    while done < n as usize {
        let w = write(fd, s.add(done) as *const c_void, n as usize - done);
        if w <= 0 {
            return -1;
        }
        done += w as usize;
    }
    n
}

// ---- strings ----

#[no_mangle]
pub unsafe extern "C" fn strchrnul(s: *const c_char, c: c_int) -> *mut c_char {
    let mut p = s;
    loop {
        if *p == 0 || *p as c_int == (c as c_char) as c_int {
            return p as *mut c_char;
        }
        p = p.add(1);
    }
}

fn lower(c: c_char) -> c_int {
    let c = c as u8;
    (if c.is_ascii_uppercase() { c + 32 } else { c }) as c_int
}

#[no_mangle]
pub unsafe extern "C" fn strcasecmp(a: *const c_char, b: *const c_char) -> c_int {
    strncasecmp(a, b, usize::MAX)
}

#[no_mangle]
pub unsafe extern "C" fn strncasecmp(a: *const c_char, b: *const c_char, n: usize) -> c_int {
    let mut i = 0;
    while i < n {
        let (x, y) = (lower(*a.add(i)), lower(*b.add(i)));
        if x != y {
            return x - y;
        }
        if x == 0 {
            return 0;
        }
        i += 1;
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn stpcpy(d: *mut c_char, s: *const c_char) -> *mut c_char {
    let mut i = 0;
    loop {
        *d.add(i) = *s.add(i);
        if *s.add(i) == 0 {
            return d.add(i);
        }
        i += 1;
    }
}

/// `strsep`: split off the next token at any of `delim`.
#[no_mangle]
pub unsafe extern "C" fn strsep(sp: *mut *mut c_char, delim: *const c_char) -> *mut c_char {
    let s = *sp;
    if s.is_null() {
        return s;
    }
    let mut p = s;
    while *p != 0 {
        let mut d = delim;
        while *d != 0 {
            if *d == *p {
                *p = 0;
                *sp = p.add(1);
                return s;
            }
            d = d.add(1);
        }
        p = p.add(1);
    }
    *sp = core::ptr::null_mut();
    s
}

/// `strverscmp`: compare with runs of digits as numbers (`file9` before `file10`).
#[no_mangle]
pub unsafe extern "C" fn strverscmp(a: *const c_char, b: *const c_char) -> c_int {
    cfmt::glob::strverscmp(
        core::ffi::CStr::from_ptr(a).to_bytes(),
        core::ffi::CStr::from_ptr(b).to_bytes(),
    )
}

// ---- libgen ----

/// `dirname`: the directory part, edited in place (`"."` for a name with no slash).
#[no_mangle]
pub unsafe extern "C" fn dirname(path: *mut c_char) -> *mut c_char {
    static DOT: [c_char; 2] = [b'.' as c_char, 0];
    if path.is_null() || *path == 0 {
        return DOT.as_ptr() as *mut c_char;
    }
    let mut end = crate::string::strlen(path) as usize;
    while end > 1 && *path.add(end - 1) == b'/' as c_char {
        end -= 1;
    }
    while end > 0 && *path.add(end - 1) != b'/' as c_char {
        end -= 1;
    }
    if end == 0 {
        return DOT.as_ptr() as *mut c_char;
    }
    while end > 1 && *path.add(end - 1) == b'/' as c_char {
        end -= 1;
    }
    *path.add(end) = 0;
    path
}

// ---- getopt ----

#[no_mangle]
pub static mut optarg: *mut c_char = core::ptr::null_mut();
#[no_mangle]
pub static mut optind: c_int = 1;
#[no_mangle]
pub static mut opterr: c_int = 1;
#[no_mangle]
pub static mut optopt: c_int = 0;
static GETOPT: crate::sync::Mutex<cfmt::getopt::GetOpt> =
    crate::sync::Mutex::new(cfmt::getopt::GetOpt::new());

/// POSIX `getopt` (the core is `cfmt::getopt`): options end at the first argument that does not start with `-` (no permutation),
/// `--` ends them, and a leading `:` in `optstring` makes a missing argument return `:` instead of `?`.
#[no_mangle]
pub unsafe extern "C" fn getopt(
    argc: c_int,
    argv: *const *mut c_char,
    optstring: *const c_char,
) -> c_int {
    let _entry = crate::sig::enter();
    optarg = core::ptr::null_mut();
    let mut st = GETOPT.lock();
    if optind == 0 {
        // the C library's way to ask for a fresh start
        optind = 1;
        st.reset();
    }
    // (a caller may set `optind` itself, as BusyBox does to skip arguments)
    st.optind = optind.max(0) as usize;
    let args: alloc::vec::Vec<&[u8]> = (0..argc.max(0) as usize)
        .map(|i| {
            let p = *argv.add(i);
            if p.is_null() {
                &[][..]
            } else {
                core::ffi::CStr::from_ptr(p).to_bytes()
            }
        })
        .collect();
    let step = st.next(&args, core::ffi::CStr::from_ptr(optstring).to_bytes());
    optind = st.optind as c_int;
    if let Some((i, off)) = step.optarg {
        optarg = (*argv.add(i)).add(off);
    }
    if let Some(c) = step.optopt {
        optopt = c as c_int;
    }
    let quiet = *optstring == b':' as c_char;
    if opterr != 0 && !quiet {
        let msg = match step.fault {
            Some(cfmt::getopt::Fault::Invalid(c)) => Some(alloc::format!(
                "getopt: invalid option -- '{}'\n",
                c as char
            )),
            Some(cfmt::getopt::Fault::MissingArgument(c)) => Some(alloc::format!(
                "getopt: option requires an argument -- '{}'\n",
                c as char
            )),
            None => None,
        };
        if let Some(m) = msg {
            // (nobody may be reading: no lock of the library's is held while it is written)
            drop(st);
            write(2, m.as_ptr() as *const c_void, m.len());
        }
    }
    step.ret
}

/// A long option as the C caller declares it (`struct option`).
#[repr(C)]
pub struct COption {
    name: *const c_char,
    has_arg: c_int,
    flag: *mut c_int,
    val: c_int,
}

static GETOPT_LONG: crate::sync::Mutex<cfmt::getopt_long::GetOptLong> =
    crate::sync::Mutex::new(cfmt::getopt_long::GetOptLong::new());

/// GNU `getopt_long` (the core is `cfmt::getopt_long`, tested against the host's): options may follow operands (the vector is
/// permuted so that the options come first) unless the option string starts with `+` or `POSIXLY_CORRECT` is set.
#[no_mangle]
pub unsafe extern "C" fn getopt_long(
    argc: c_int,
    argv: *const *mut c_char,
    optstring: *const c_char,
    longopts: *const COption,
    longind: *mut c_int,
) -> c_int {
    let _entry = crate::sig::enter();
    use cfmt::getopt_long::{Fault, LongOpt};
    optarg = core::ptr::null_mut();
    let mut st = GETOPT_LONG.lock();
    if optind == 0 {
        optind = 1;
        st.reset();
    }
    st.optind = optind.max(1) as usize;
    let mut args: alloc::vec::Vec<&[u8]> = (0..argc.max(0) as usize)
        .map(|i| {
            let p = *argv.add(i);
            if p.is_null() {
                &[][..]
            } else {
                core::ffi::CStr::from_ptr(p).to_bytes()
            }
        })
        .collect();
    let mut flags: alloc::vec::Vec<*mut c_int> = alloc::vec::Vec::new();
    let mut lo: alloc::vec::Vec<LongOpt> = alloc::vec::Vec::new();
    let mut k = 0;
    while !longopts.is_null() && !(*longopts.add(k)).name.is_null() {
        let o = &*longopts.add(k);
        lo.push(LongOpt {
            name: core::ffi::CStr::from_ptr(o.name).to_bytes(),
            has_arg: o.has_arg as u8,
            flag: !o.flag.is_null(),
            val: o.val,
        });
        flags.push(o.flag);
        k += 1;
    }
    let optstr = core::ffi::CStr::from_ptr(optstring).to_bytes();
    let posixly = !getenv(c"POSIXLY_CORRECT".as_ptr()).is_null();
    let step = st.next(&mut args, optstr, &lo, posixly);
    // the permuted vector goes back (the slices are the original C strings)
    for (i, a) in args.iter().enumerate() {
        *(argv.add(i) as *mut *const c_char) = a.as_ptr() as *const c_char;
    }
    optind = st.optind as c_int;
    if let Some((i, off)) = step.optarg {
        optarg = (*argv.add(i)).add(off);
    }
    if let Some(c) = step.optopt {
        optopt = c;
    }
    if let (Some(l), false) = (step.longind, longind.is_null()) {
        *longind = l as c_int;
    }
    if let (Some(v), Some(l)) = (step.flag_val, step.longind) {
        *flags[l] = v;
    }
    let body = optstr
        .strip_prefix(b"+")
        .or(optstr.strip_prefix(b"-"))
        .unwrap_or(optstr);
    if opterr != 0 && body.first() != Some(&b':') {
        let prog = args.first().copied().unwrap_or(b"?");
        let name = |i: usize| lo[i].name;
        let msg = match &step.fault {
            Some(Fault::Invalid(c)) => Some(alloc::format!("invalid option -- '{}'", *c as char)),
            Some(Fault::MissingShort(c)) => Some(alloc::format!(
                "option requires an argument -- '{}'",
                *c as char
            )),
            Some(Fault::Ambiguous(n)) => Some(alloc::format!(
                "option '--{}' is ambiguous",
                alloc::string::String::from_utf8_lossy(n)
            )),
            Some(Fault::Unrecognized(n)) => Some(alloc::format!(
                "unrecognized option '--{}'",
                alloc::string::String::from_utf8_lossy(n)
            )),
            Some(Fault::NoArgument(i)) => Some(alloc::format!(
                "option '--{}' doesn't allow an argument",
                alloc::string::String::from_utf8_lossy(name(*i))
            )),
            Some(Fault::MissingLong(i)) => Some(alloc::format!(
                "option '--{}' requires an argument",
                alloc::string::String::from_utf8_lossy(name(*i))
            )),
            None => None,
        };
        if let Some(m) = msg {
            let full = alloc::format!("{}: {m}\n", alloc::string::String::from_utf8_lossy(prog));
            // (nobody may be reading: no lock of the library's is held while it is written)
            drop(st);
            write(2, full.as_ptr() as *const c_void, full.len());
        }
    }
    step.ret
}

// ---- identity ----

/// The number in the environment variable `name` (the session's profile puts `UID` and `GID` there), or `default`.
unsafe fn env_number(name: &[u8], default: u32) -> u32 {
    let p = getenv(name.as_ptr() as *const c_char);
    if p.is_null() {
        return default;
    }
    let mut n: u32 = 0;
    let mut i = 0;
    while (*p.add(i) as u8).is_ascii_digit() {
        n = n
            .wrapping_mul(10)
            .wrapping_add((*p.add(i) as u8 - b'0') as u32);
        i += 1;
    }
    if i == 0 {
        default
    } else {
        n
    }
}

#[no_mangle]
pub unsafe extern "C" fn getuid() -> u32 {
    env_number(b"UID\0", 0)
}
#[no_mangle]
pub unsafe extern "C" fn geteuid() -> u32 {
    env_number(b"UID\0", 0)
}
#[no_mangle]
pub unsafe extern "C" fn getgid() -> u32 {
    env_number(b"GID\0", 0)
}
#[no_mangle]
pub unsafe extern "C" fn getegid() -> u32 {
    env_number(b"GID\0", 0)
}
/// The one group of the session's identity.
#[no_mangle]
pub unsafe extern "C" fn getgroups(size: c_int, list: *mut u32) -> c_int {
    if size == 0 {
        return 1;
    }
    if size < 1 {
        return -1;
    }
    *list = getgid();
    1
}
#[no_mangle]
pub extern "C" fn getpagesize() -> c_int {
    4096
}

/// `sysconf` for the limits the system has fixed (declared in `unistd.h` since the start, defined with S11-MMAP, whose conformance tests ask
/// for `_SC_PAGE_SIZE`): the argument size (`_SC_ARG_MAX`), the page size and the descriptor table's size, the stream, `atexit` and thread-key limits (none: lists), and the harts. Any other name is `EINVAL`: a limit this system has not fixed is not guessed.
#[no_mangle]
pub extern "C" fn sysconf(name: c_int) -> core::ffi::c_long {
    match name {
        0 => proto::startup::ARG_MAX as core::ffi::c_long, // _SC_ARG_MAX: Linux's (RLIMIT_STACK / 4 with the 8 MiB default), LLIM3, OD408
        4 => crate::fd::limits().0 as core::ffi::c_long,   // _SC_OPEN_MAX
        30 => 4096,                                        // _SC_PAGESIZE
        2 => CLK_TCK as core::ffi::c_long,                 // _SC_CLK_TCK
        32 => -1, // _SC_SEM_NSEMS_MAX: no limit (the result is -1 with errno untouched, which POSIX says of an indeterminate limit)
        33 => 0x7fff_ffff, // _SC_SEM_VALUE_MAX
        5 => 16, // _SC_STREAM_MAX: what POSIX guarantees (FOPEN_MAX), not a cap: streams are a list (OD406)
        87 => i32::MAX as core::ffi::c_long, // _SC_ATEXIT_MAX: a list, as glibc's
        11 | 138 | 139 | 149 => 200809, // _SC_TIMERS, _SC_CPUTIME, _SC_THREAD_CPUTIME, _SC_MONOTONIC_CLOCK (SGN5)
        26 => i32::MAX as core::ffi::c_long, // _SC_DELAYTIMER_MAX
        9 => 200809,                    // _SC_REALTIME_SIGNALS (SGN8)
        31 => (cfmt::sigrt::LAST - cfmt::sigrt::FIRST + 1) as core::ffi::c_long, // _SC_RTSIG_MAX
        34 => -1, // _SC_SIGQUEUE_MAX: no fixed count, a queued signal is memory of its sender's
        74 => -1, // _SC_THREAD_KEYS_MAX: no limit (-1 with errno untouched)
        83 | 84 => rt::library::page().map_or(1, |p| p.harts_online.max(1)) as core::ffi::c_long, // _SC_NPROCESSORS_CONF, _ONLN
        16 | 82 | 137 => 200809, // _SC_MAPPED_FILES, _SC_THREAD_PROCESS_SHARED, _SC_CLOCK_SELECTION (T334)
        10 | 79 => 200809,       // _SC_PRIORITY_SCHEDULING, _SC_THREAD_PRIORITY_SCHEDULING
        75 => 16 * 1024, // _SC_THREAD_STACK_MIN: PTHREAD_STACK_MIN, `pthread_create`'s floor
        _ => {
            crate::errno::set(22);
            -1
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn strndup(s: *const c_char, n: usize) -> *mut c_char {
    let _entry = crate::sig::enter();
    let mut len = 0;
    while len < n && *s.add(len) != 0 {
        len += 1;
    }
    let d = malloc(len + 1) as *mut c_char;
    if d.is_null() {
        return d;
    }
    core::ptr::copy_nonoverlapping(s, d, len);
    *d.add(len) = 0;
    d
}

#[no_mangle]
pub unsafe extern "C" fn fseeko(f: *mut c_void, off: i64, whence: c_int) -> c_int {
    fseek(f, off, whence)
}

/// `mmap`, `munmap`, `mprotect` and `msync` (MM7, T306, S11-MMAP), over `process_map` (ANYWHERE, or REPLACE at the address of `MAP_FIXED`),
/// `process_unmap` and `process_protect`, and the VMOs behind them: real mappings of a fresh **RESERVE** VMO, zeroed, page aligned, unmapped or
/// re-protected in whole pages or in part. `MAP_PRIVATE` and `MAP_SHARED` anonymous memory are the same thing in one process (the table records
/// which, for a `fork` child). A file descriptor is mapped over `GetVmo` (`map_file`). Writable with executable is `ENOTSUP` (M2).
///
/// - **Memory is committed at once** (OD192 (7)): `mmap` commits the whole VMO before it maps it (`vmo_commit`), so a touch never fails and never
///   ends the program; a mapping the job or the machine cannot pay for is `MAP_FAILED` with `ENOMEM`, and nothing was mapped.
/// - **`PROT_NONE`** (NT's `PAGE_NOACCESS`, OD209) maps with no permissions: a guard page, which faults on any access (SIGSEGV) and costs no frame
///   (nothing of its VMO is committed). `mprotect` that gives such a range access commits it first.
/// - **A partial `munmap` gives the memory back** (NT's `MEM_DECOMMIT`, OD211): the library keeps each mapping's VMO handle in a table of the
///   pieces of its mappings, and decommits what a `munmap` (or a `MAP_FIXED` over it) took, which credits the job; the handle is closed with the
///   last piece of its VMO.
/// - **`MAP_FIXED` is atomic** (`process_map` with REPLACE, KERNEL-V1-SPEC 3.5 as amended 2026-11-30): a sibling thread sees the old mapping or the
///   new one, never a hole, and a mapping that is refused (`ENOMEM`) leaves the old one and its contents as they were. A range over more than
///   the kernel replaces at once (`TOO_BIG`: more than 64 mappings in it) is replaced in parts, each of them atomic; a refusal of a later part
///   leaves the earlier parts replaced (POSIX allows it of a failed `MAP_FIXED`), and the table records them.
/// - **`EAGAIN`**: a call on a range another thread of the process is replacing, unmapping or protecting waits for it inside the kernel (OD419), as
///   a map, a commit or a child of a VMO that a decommit or shrink keeps busy does: `EAGAIN` is no answer of these calls.
const PAGE: usize = 4096;

/// The most `vmo_commit` takes in one call (`SYSCALLS.md`: larger is TOO_BIG).
const COMMIT_CHUNK: u64 = 1024 * 4096;

/// The process's own handle, fetched once (every `process_self` call makes a new handle).
static ME: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

pub(crate) fn my_process() -> Option<u64> {
    let known = ME.load(core::sync::atomic::Ordering::Acquire);
    if known != 0 {
        return Some(known);
    }
    let r = rt::sys::process_self();
    if r.status != 0 {
        return None;
    }
    // (two threads that race each keep a handle; the loser's is closed)
    match ME.compare_exchange(
        0,
        r.a1 as u64,
        core::sync::atomic::Ordering::AcqRel,
        core::sync::atomic::Ordering::Acquire,
    ) {
        Ok(_) => Some(r.a1 as u64),
        Err(winner) => {
            rt::sys::handle_close(r.a1 as u64);
            Some(winner)
        }
    }
}

/// What `fork` needs of the pieces table (S11-FORK): a copy of it, taken before the child is made (it allocates).
pub(crate) fn pieces_for_fork() -> alloc::vec::Vec<mapcore::Piece> {
    let mut t = MAPS.lock();
    t.keep_shared = true;
    t.to_vec()
}

/// In a `fork` child: the handle to its parent's process this table cached is closed (it names the parent), and every anonymous private VMO the
/// parent made a snapshot child of is now the child's own: the table's handle `old` (the parent's VMO) is closed in this process and replaced by
/// `new` (a handle to the child's), in every piece that held it.
pub(crate) fn fork_child_fix(remap: &[(u64, u64)]) {
    let me = ME.swap(0, core::sync::atomic::Ordering::AcqRel);
    if me != 0 {
        rt::sys::handle_close(me);
    }
    let mut t = MAPS.lock();
    for p in t.iter_mut() {
        if let Some(new) = mapcore::fork::remapped(remap, p.vmo, &mut ()) {
            p.vmo = new;
        }
    }
    // (the count of pieces holding each handle follows the rename)
    for &(old, new) in remap {
        t.rename(old, new);
    }
    drop(t);
    for &(old, _) in remap {
        rt::sys::handle_close(old);
    }
}

/// The `process_map` flags of a POSIX `prot` (`PROT_NONE` is no permissions): `None` when it asks for something the kernel does not do.
fn map_flags(prot: c_int) -> Option<u64> {
    if prot & !7 != 0 {
        return None;
    }
    if prot == 0 {
        return Some(0);
    }
    Some(1 | u64::from(prot & 2 != 0) << 1 | u64::from(prot & 4 != 0) << 2)
}

/// The errno of a failed memory call.
fn mem_errno(status: i32) -> c_int {
    use rt::abi::status::Status;
    match Status::from_code(status) {
        Some(Status::NoMemory) | Some(Status::Quota) | Some(Status::TooBig) => 12,
        Some(Status::AccessDenied) => 13,
        Some(Status::InvalidArgs) => 22,
        _ => 12,
    }
}

/// The pieces of the mappings `mmap` made (`mapcore`, which holds the logic and its host tests). A thread that changes the mappings holds the
/// lock across its kernel calls, so the table and the address space agree whenever it is free.
static MAPS: crate::sync::Mutex<mapcore::Table> = crate::sync::Mutex::new(mapcore::Table::new());

/// Commit `[off, off + len)` of `vmo`, in chunks the kernel takes; on a refusal the chunks committed are given back. The status, 0 when done.
fn commit(vmo: u64, off: u64, len: u64) -> i32 {
    let mut done = 0;
    while done < len {
        let n = (len - done).min(COMMIT_CHUNK);
        let r = rt::sys::vmo_commit(vmo, off + done, n);
        if r.status != 0 {
            if done > 0 {
                rt::sys::vmo_decommit(vmo, off, done);
            }
            return r.status;
        }
        done += n;
    }
    0
}

/// Do what a cut of the table says (the address range is unmapped already): decommit the range of an anonymous VMO another piece still maps, close
/// the handles no piece holds.
fn release(rel: &[Release]) {
    for r in rel {
        match *r {
            Release::Decommit { vmo, off, len } => {
                rt::sys::vmo_decommit(vmo, off, len);
            }
            Release::Close(h) => {
                rt::sys::handle_close(h);
            }
        }
    }
}

/// Cut `[lo, hi)` out of the table and release what it held. The table has room for two more pieces and `gone` and `rel` for the cut
/// (`Table::cut_room`); both are left empty for the next cut.
fn cut(
    maps: &mut Table,
    gone: &mut alloc::vec::Vec<Gone>,
    rel: &mut alloc::vec::Vec<Release>,
    lo: usize,
    hi: usize,
) {
    maps.cut(lo, hi, gone, rel);
    release(rel);
    gone.clear();
    rel.clear();
}

/// A handle that is closed when it goes out of scope (an `mmap` that is refused part-way gives back what it made).
struct Own(u64);

impl Own {
    /// The handle, no longer closed here.
    fn take(mut self) -> u64 {
        core::mem::take(&mut self.0)
    }
}

impl Drop for Own {
    fn drop(&mut self) {
        if self.0 != 0 {
            rt::sys::handle_close(self.0);
        }
    }
}

/// `h` with no more rights than `rights` (a new handle; `h` is closed): a child of a VMO comes with the full rights of a VMO, EXECUTE among
/// them, and a file's mapping must not be raised to executable by `mprotect` (M2; ENOTSUP/EACCES until DL1).
fn narrow(h: Own, rights: u32) -> Result<Own, c_int> {
    let d = rt::sys::handle_duplicate(h.0, rights);
    if d.status != 0 {
        return Err(mem_errno(d.status));
    }
    Ok(Own(d.a1 as u64))
}

/// The room a cut of `[lo, hi)` and the pieces a mapping adds need, made before any kernel call (`None`: no memory, `ENOMEM` with nothing
/// changed): three pieces for each of the cuts and inserts of one `mmap`, and lists for what its cuts give back.
fn cut_room(
    maps: &mut Table,
    lo: usize,
    hi: usize,
) -> Option<(alloc::vec::Vec<Gone>, alloc::vec::Vec<Release>)> {
    if !maps.reserve(8) {
        return None;
    }
    maps.cut_room(lo, hi)
}

#[no_mangle]
pub extern "C" fn mmap(
    addr: *mut c_void,
    len: usize,
    prot: c_int,
    flags: c_int,
    fd: c_int,
    off: i64,
) -> *mut c_void {
    let _entry = crate::sig::enter();
    let failed = usize::MAX as *mut c_void;
    // (exactly one of private and shared)
    if flags & 0x3 == 0x3 || flags & 0x3 == 0 {
        crate::errno::set(22);
        return failed;
    }
    if len == 0 {
        crate::errno::set(22);
        return failed;
    }
    let Some(pf) = map_flags(prot) else {
        crate::errno::set(22);
        return failed;
    };
    if pf & 6 == 6 {
        crate::errno::set(95); // (writable and executable: M2, ENOTSUP: POSIX's answer to a combination of accesses the system does not support; found before anything changes)
        return failed;
    }
    let Some(size) = len.checked_add(PAGE - 1).map(|n| n / PAGE * PAGE) else {
        crate::errno::set(12);
        return failed;
    };
    let fixed = flags & 0x10 != 0;
    if fixed && !(addr as usize).is_multiple_of(PAGE) {
        crate::errno::set(22);
        return failed;
    }
    let anon = flags & 0x20 != 0;
    if !anon && off % PAGE as i64 != 0 {
        crate::errno::set(22);
        return failed;
    }
    if !anon && off < 0 {
        // (as Linux answers, which is the oracle: an aligned negative offset is past what the file system can hold, EOVERFLOW, which POSIX allows)
        crate::errno::set(75);
        return failed;
    }
    let Some(me) = my_process() else {
        crate::errno::set(12);
        return failed;
    };
    let shared = flags & 1 != 0;
    let r = if anon {
        map_anon(me, addr as usize, size, pf, shared, fixed)
    } else if off.checked_add(size as i64).is_none() {
        Err(75) // EOVERFLOW (the last byte's offset is not an `off_t`)
    } else {
        map_file(me, addr as usize, size, pf, shared, fixed, fd, off as u64)
    };
    match r {
        Ok(base) => base as *mut c_void,
        Err(e) => {
            crate::errno::set(e);
            failed
        }
    }
}

/// Anonymous memory: a fresh RESERVE VMO, committed whole unless it is a guard, mapped (`MAP_FIXED`: over what is there, atomically). The mapping
/// is shared (`MAP_SHARED`) or private as far as a `fork` child is concerned (S11-FORK); in one process they are the same.
fn map_anon(
    me: u64,
    addr: usize,
    size: usize,
    pf: u64,
    shared: bool,
    fixed: bool,
) -> Result<usize, c_int> {
    let v = rt::sys::vmo_create_bytes(size as u64, 0, rt::abi::vmo_flags::RESERVE);
    if v.status != 0 {
        // (including a size over the cap: what callers expect is ENOMEM)
        return Err(12);
    }
    let vmo = Own(v.a1 as u64);
    // committed whole before it is mapped (a guard mapping is not: it is never touched)
    if pf != 0 {
        let st = commit(vmo.0, 0, size as u64);
        if st != 0 {
            return Err(mem_errno(st));
        }
    }
    let mut maps = MAPS.lock();
    // (a replacement may cut a piece in two, and adds one: room first, so nothing fails once the mapping is made)
    let (lo, hi) = if fixed {
        (addr, addr.saturating_add(size))
    } else {
        (0, 0)
    };
    let Some((mut gone, mut rel)) = cut_room(&mut maps, lo, hi) else {
        return Err(12);
    };
    let piece = |base, len| Piece {
        base,
        len,
        off: 0,
        vmo: vmo.0,
        src: 0,
        kind: Kind::Anon { shared },
        committed: pf != 0,
    };
    if fixed {
        // (atomic: what is there stays until the new mapping takes its place, and stays as it was if the new one is refused)
        let (done, st) = replace(me, vmo.0, addr, 0, size, pf);
        if done > 0 {
            // (a part of a range too big to replace at once: what was replaced is the new mapping's, the rest of its VMO goes)
            if done < size {
                rt::sys::vmo_decommit(vmo.0, done as u64, (size - done) as u64);
            }
            cut(&mut maps, &mut gone, &mut rel, addr, addr + done);
            maps.insert(piece(addr, done));
            vmo.take();
        }
        return if st != 0 {
            Err(mem_errno(st))
        } else {
            Ok(addr)
        };
    }
    let r = rt::sys::process_map(
        me,
        vmo.0,
        0,
        0,
        size as u64,
        pf | rt::abi::map_flags::ANYWHERE,
    );
    if r.status != 0 {
        return Err(mem_errno(r.status));
    }
    let base = r.a1 as usize;
    maps.insert(piece(base, size));
    vmo.take();
    Ok(base)
}

/// A duplicate of the VMO behind the anonymous mapping that holds `addr` (an eventfd's counter page), with the rights the library's own handle has: what a started
/// program is given to map the same page (DSC2). `None`: no such mapping, or no room for the handle.
pub(crate) fn mapping_vmo_dup(addr: usize) -> Option<u64> {
    // (the handle is duplicated under the table's lock: a `munmap` of the page closes it under the same lock)
    let maps = MAPS.lock();
    let vmo = maps.piece_at(addr)?.vmo;
    let d = rt::sys::handle_duplicate(vmo, rt::abi::rights::Rights::SAME.0);
    drop(maps);
    (d.status == 0).then_some(d.a1 as u64)
}

/// Map the committed VMO `vmo` (a page or more, read and write) shared and anonymous, as `mmap` would have mapped it: the mapping and the table's
/// piece own the handle from here. On an error the handle is still the caller's.
pub(crate) fn map_shared_vmo(vmo: u64, size: usize) -> Result<usize, c_int> {
    let Some(me) = my_process() else {
        return Err(12);
    };
    let mut maps = MAPS.lock();
    if !maps.reserve(8) {
        return Err(12);
    }
    let r = rt::sys::process_map(me, vmo, 0, 0, size as u64, 3 | rt::abi::map_flags::ANYWHERE);
    if r.status != 0 {
        return Err(mem_errno(r.status));
    }
    let base = r.a1 as usize;
    maps.insert(Piece {
        base,
        len: size,
        off: 0,
        vmo,
        src: 0,
        kind: Kind::Anon { shared: true },
        committed: true,
    });
    Ok(base)
}

/// What a file mapping asks of the kernel went wrong with `st`: the `errno`. A shared writable mapping the connection may make but the VMO's
/// handle cannot (a file server that does not back one: a handle without WRITE) is `ENODEV`.
fn file_errno(st: i32, pf: u64, shared: bool, writable: bool) -> c_int {
    if rt::abi::status::Status::from_code(st) == Some(rt::abi::status::Status::AccessDenied) {
        return if shared && pf & 2 != 0 && writable {
            19
        } else {
            13
        };
    }
    mem_errno(st)
}

/// A file (S11-MMAP): `GetVmo` on the descriptor's connection (a **File**, STR20), then `MAP_SHARED` maps the File itself and `MAP_PRIVATE` a private copy of
/// it (`file_copy`, WRITABLE when `PROT_WRITE` is asked, charged whole to the caller's job at the call; without it a read-only child of a read-only
/// handle, which costs nothing, and the library keeps a read-only handle to the file's VMO (`src`) so an `mprotect` that adds write access can
/// map a writable child in its place). The VMO handles are closed once the range is mapped: the mapping keeps them alive.
///
/// The part of the range past the end of the file's VMO (whole pages past the file's length) is mapped as a placeholder ([`past_end`]), so that
/// the addresses stay the mapping's; a touch is SIGBUS (SGN3). A file that grows later does not grow into it.
#[allow(clippy::too_many_arguments)]
fn map_file(
    me: u64,
    addr: usize,
    size: usize,
    pf: u64,
    shared: bool,
    fixed: bool,
    fd: c_int,
    off: u64,
) -> Result<usize, c_int> {
    let src = crate::fd::map_source(fd, shared)?;
    let h = Own(src.vmo);
    // (the connection a shared writable mapping keeps to ask for its pages to be written back: given to the piece, or closed with the call)
    let sync = Own(src.sync);
    // (a file server's VMO has no EXECUTE right, S4-SPEC 7: a file is mapped to be read or written, and executable is a combination of accesses
    // that is not supported, ENOTSUP, until DL1 maps program text)
    if pf & 4 != 0 {
        return Err(95);
    }
    if shared && pf & 2 != 0 && !src.writable {
        return Err(13);
    }
    if !src.off.is_multiple_of(PAGE as u64) {
        return Err(19);
    }
    let vsz = rt::sys::bytes_held(h.0);
    if vsz.status != 0 {
        return Err(19);
    }
    // the pages of the file the mapping reaches: inside the VMO and inside the file's last page
    let page_len = src.len.div_ceil(PAGE as u64) * PAGE as u64;
    // (a File's `bytes_held` is its content size, not a whole number of pages: the mapping reaches the pages of the file, the last one whole, and `file_copy` takes pages)
    let held = (vsz.a1 as u64).div_ceil(PAGE as u64) * PAGE as u64;
    let window = held.saturating_sub(src.off).min(page_len);
    let avail = window.saturating_sub(off).min(size as u64) as usize;
    let Some(at_file) = src.off.checked_add(off) else {
        return Err(75);
    };
    // the VMO the file part maps and where in it, and the read-only handle a private read-only mapping keeps
    let mut fv = Own(0);
    let mut fvoff = 0;
    let mut keep = Own(0);
    if avail > 0 {
        if shared {
            if src.writable {
                fv = h;
                keep = Own(sync.take());
            } else {
                // (a descriptor that may not write, or is append-only, maps a handle that cannot be raised to write access by `mprotect`)
                use rt::abi::rights::Rights;
                let d = rt::sys::handle_duplicate(
                    h.0,
                    Rights::READ.0
                        | rt::abi::rights::VmoRights::MAP.bits()
                        | Rights::DUPLICATE.0
                        | Rights::INSPECT.0,
                );
                if d.status != 0 {
                    return Err(mem_errno(d.status));
                }
                fv = Own(d.a1 as u64);
            }
            fvoff = at_file;
        } else if pf & 2 != 0 {
            // (a memfd is a plain VMO, so its private copy is a child of it, not a File's copy)
            let c = if src.memfd {
                rt::sys::vmo_create_child(
                    h.0,
                    at_file,
                    avail as u64,
                    0,
                    rt::abi::child_flags::PRIVATE | rt::abi::child_flags::WRITABLE,
                )
            } else {
                rt::sys::file_copy(
                    h.0,
                    at_file,
                    avail as u64,
                    0,
                    rt::abi::file_copy_flags::WRITABLE,
                )
            };
            if c.status != 0 {
                return Err(mem_errno(c.status));
            }
            use rt::abi::rights::Rights;
            fv = narrow(
                Own(c.a1 as u64),
                Rights::READ.0
                    | Rights::WRITE.0
                    | rt::abi::rights::VmoRights::MAP.bits()
                    | Rights::DUPLICATE.0
                    | Rights::INSPECT.0,
            )?;
        } else {
            use rt::abi::rights::Rights;
            let c = if src.memfd {
                // (no `keep`: a memfd's private mapping cannot be raised to write access by `mprotect`, which copies a File)
                rt::sys::vmo_create_child(
                    h.0,
                    at_file,
                    avail as u64,
                    0,
                    rt::abi::child_flags::PRIVATE,
                )
            } else {
                let d = rt::sys::handle_duplicate(
                    h.0,
                    Rights::READ.0
                        | rt::abi::rights::VmoRights::MAP.bits()
                        | Rights::DUPLICATE.0
                        | Rights::INSPECT.0,
                );
                if d.status != 0 {
                    return Err(mem_errno(d.status));
                }
                keep = Own(d.a1 as u64);
                rt::sys::file_copy(keep.0, at_file, avail as u64, 0, 0)
            };
            if c.status != 0 {
                return Err(mem_errno(c.status));
            }
            fv = narrow(
                Own(c.a1 as u64),
                Rights::READ.0
                    | rt::abi::rights::VmoRights::MAP.bits()
                    | Rights::DUPLICATE.0
                    | Rights::INSPECT.0,
            )?;
        }
    }
    let mut maps = MAPS.lock();
    let (lo, hi) = if fixed {
        (addr, addr.saturating_add(size))
    } else {
        (0, 0)
    };
    let Some((mut gone, mut rel)) = cut_room(&mut maps, lo, hi) else {
        return Err(12);
    };
    let keepv = keep.0;
    let file_piece = |base, len| Piece {
        base,
        len,
        off: at_file,
        vmo: 0,
        src: keepv,
        kind: Kind::File { shared },
        committed: true,
    };
    let hole_piece = |base, len| Piece {
        base,
        len,
        off: 0,
        vmo: 0,
        src: 0,
        kind: Kind::Hole,
        committed: true,
    };
    // (STR21: a File is mapped only by a caller that asks for a mapping whose touch may wait for the file's server; `mmap` of a file is that, whatever backs the file, so that a program does not work on `/tmp` and fail on the disk)
    let pf_file = pf | rt::abi::map_flags::MAY_WAIT;
    let errno = |st| {
        // (a writable shared mapping of a memfd sealed against writes is `EPERM`, as Linux's)
        if src.memfd
            && rt::abi::status::Status::from_code(st) == Some(rt::abi::status::Status::AccessDenied)
        {
            return 1;
        }
        file_errno(st, pf, shared, src.writable)
    };
    // MAP_FIXED over a range that reaches past the file: the file's part replaces first and the placeholder after it, each step atomic, so that
    // no stretch of what was there is ever left as the placeholder while the file's part is refused
    if fixed && avail > 0 && avail < size {
        let tail = size - avail;
        let (hv, hole_flags) = past_end(tail, pf)?; // (before anything is replaced)
        let (done, st) = replace(me, fv.0, addr, fvoff as usize, avail, pf_file);
        if done > 0 {
            cut(&mut maps, &mut gone, &mut rel, addr, addr + done);
            maps.insert(file_piece(addr, done));
            keep.take();
        }
        if st != 0 {
            return Err(errno(st));
        }
        let (d2, st2) = replace(me, hv.0, addr + avail, 0, tail, hole_flags);
        if d2 > 0 {
            cut(
                &mut maps,
                &mut gone,
                &mut rel,
                addr + avail,
                addr + avail + d2,
            );
            maps.insert(hole_piece(addr + avail, d2));
        }
        return if st2 != 0 {
            Err(mem_errno(st2))
        } else {
            Ok(addr)
        };
    }
    // the whole range, or the part past the file when there is one, is a placeholder nothing can touch
    let mut base = addr;
    if avail < size {
        let (hv, hole_flags) = past_end(size, pf)?;
        if fixed {
            let (done, st) = replace(me, hv.0, addr, 0, size, hole_flags);
            if done > 0 {
                cut(&mut maps, &mut gone, &mut rel, addr, addr + done);
                maps.insert(hole_piece(addr, done));
            }
            if st != 0 {
                return Err(mem_errno(st));
            }
        } else {
            let r = rt::sys::process_map(
                me,
                hv.0,
                0,
                0,
                size as u64,
                hole_flags | rt::abi::map_flags::ANYWHERE,
            );
            if r.status != 0 {
                return Err(mem_errno(r.status));
            }
            base = r.a1 as usize;
            maps.insert(hole_piece(base, size));
        }
        if avail == 0 {
            return Ok(base);
        }
    }
    // the file's part
    if avail == size && !fixed {
        let r = rt::sys::process_map(
            me,
            fv.0,
            0,
            fvoff,
            size as u64,
            pf_file | rt::abi::map_flags::ANYWHERE,
        );
        if r.status != 0 {
            return Err(errno(r.status));
        }
        base = r.a1 as usize;
        maps.insert(file_piece(base, avail));
        keep.take();
        return Ok(base);
    }
    let (done, st) = replace(me, fv.0, base, fvoff as usize, avail, pf_file);
    if done > 0 {
        cut(&mut maps, &mut gone, &mut rel, base, base + done);
        maps.insert(file_piece(base, done));
        keep.take();
    }
    if st != 0 {
        if !fixed {
            // (the placeholder was ours alone: it goes)
            rt::sys::process_unmap_range(me, base as u64, size as u64);
            cut(&mut maps, &mut gone, &mut rel, base, base + size);
        }
        return Err(errno(st));
    }
    Ok(base)
}

/// The VMO a file mapping's pages past the end of the file are mapped from, `len` bytes of it, and the flags of that mapping: a pager's VMO whose
/// pager is gone, so that a touch of it is a PAGER exception (SIGBUS, as on a host, caught or not; SGN3) and nothing is ever committed. A job
/// that may make no pager gets memory nothing may touch instead (SIGSEGV).
fn past_end(len: usize, pf: u64) -> Result<(Own, u64), c_int> {
    let p = rt::sys::pager_create();
    if p.status == 0 {
        let v = rt::sys::pager_create_vmo(p.a1 as u64, 1, len as u64, 0);
        // (the user end's last handle: the pager is dead from here)
        rt::sys::handle_close(p.a2 as u64);
        rt::sys::handle_close(p.a1 as u64);
        if v.status == 0 {
            return Ok((Own(v.a1 as u64), pf | rt::abi::map_flags::MAY_WAIT));
        }
    }
    let v = rt::sys::vmo_create_bytes(len as u64, 0, rt::abi::vmo_flags::RESERVE);
    if v.status != 0 {
        return Err(12);
    }
    Ok((Own(v.a1 as u64), 0))
}

/// `MAP_FIXED`: `[at, at + len)` replaced by VMO `vmo` from `off` (`process_map` with REPLACE). A range the kernel will not replace at once
/// (TOO_BIG: it takes too many mappings away in one section) is replaced in halves, in order. Returns how many bytes from `at` were replaced and the
/// status of the refusal that stopped it (0 when the whole range was).
fn replace(me: u64, vmo: u64, at: usize, off: usize, len: usize, pf: u64) -> (usize, i32) {
    let r = rt::sys::process_map(
        me,
        vmo,
        at as u64,
        off as u64,
        len as u64,
        pf | rt::abi::map_flags::REPLACE,
    );
    if rt::abi::status::Status::from_code(r.status) != Some(rt::abi::status::Status::TooBig)
        || len <= PAGE
    {
        return (if r.status == 0 { len } else { 0 }, r.status);
    }
    let half = len / PAGE / 2 * PAGE;
    let (a, st) = replace(me, vmo, at, off, half, pf);
    if st != 0 {
        return (a, st);
    }
    let (b, st) = replace(me, vmo, at + half, off + half, len - half, pf);
    (half + b, st)
}

#[no_mangle]
pub extern "C" fn munmap(addr: *mut c_void, len: usize) -> c_int {
    let _entry = crate::sig::enter();
    let Some(size) = len.checked_add(PAGE - 1).map(|n| n / PAGE * PAGE) else {
        crate::errno::set(22);
        return -1;
    };
    if len == 0 || !(addr as usize).is_multiple_of(PAGE) {
        crate::errno::set(22);
        return -1;
    }
    let Some(me) = my_process() else {
        crate::errno::set(12);
        return -1;
    };
    let mut maps = MAPS.lock();
    // (the cut below may split a piece in two, and lists what it gives back)
    let lo = addr as usize;
    let hi = lo.saturating_add(size);
    let Some((mut gone, mut rel)) = cut_room(&mut maps, lo, hi) else {
        crate::errno::set(12);
        return -1;
    };
    let r = rt::sys::process_unmap_range(me, addr as u64, size as u64);
    if r.status != 0 {
        crate::errno::set(mem_errno(r.status));
        return -1;
    }
    // the pages of anonymous memory unmapped are given back (a partial munmap frees what it took, not only the last one); a file's are not ours
    cut(&mut maps, &mut gone, &mut rel, lo, hi);
    0
}

/// `PROT_WRITE` for a private mapping of a file that was mapped without it (S11-MMAP): each such piece of `[lo, hi)` becomes a writable PRIVATE
/// child of the file's VMO (from the read-only handle the piece keeps), mapped over it with read access (`mprotect` then raises the whole range);
/// nothing of the old child was written, so nothing is lost. The charge is the whole piece, at the call: `ENOMEM` when it cannot be paid, with
/// the earlier pieces done.
fn make_writable(maps: &mut Table, me: u64, lo: usize, hi: usize) -> Result<(), c_int> {
    // (a range that is not all mapped is refused before any child is charged: ENOMEM, as for the rest of `mprotect`)
    let has = |p: &Piece| p.src != 0 && p.kind == (Kind::File { shared: false });
    if maps.next_from(lo, hi, has).is_some() && !maps.covered(lo, hi) {
        return Err(12);
    }
    let mut at = lo;
    loop {
        // (the table changes under the loop: look again from where we are)
        let Some(p) = maps.next_from(at, hi, has) else {
            return Ok(());
        };
        let (a, b) = (p.base.max(lo), p.end().min(hi));
        let Some((mut gone, mut rel)) = cut_room(maps, a, b) else {
            return Err(12);
        };
        let c = rt::sys::file_copy(
            p.src,
            p.off + (a - p.base) as u64,
            (b - a) as u64,
            0,
            rt::abi::file_copy_flags::WRITABLE,
        );
        if c.status != 0 {
            return Err(mem_errno(c.status));
        }
        use rt::abi::rights::Rights;
        let child = narrow(
            Own(c.a1 as u64),
            Rights::READ.0
                | Rights::WRITE.0
                | rt::abi::rights::VmoRights::MAP.bits()
                | Rights::DUPLICATE.0
                | Rights::INSPECT.0,
        )?;
        let (done, st) = replace(me, child.0, a, 0, b - a, 1 | rt::abi::map_flags::MAY_WAIT);
        if done > 0 {
            cut(maps, &mut gone, &mut rel, a, a + done);
            maps.insert(Piece {
                base: a,
                len: done,
                off: p.off + (a - p.base) as u64,
                vmo: 0,
                src: 0,
                kind: Kind::File { shared: false },
                committed: true,
            });
        }
        if st != 0 {
            return Err(mem_errno(st));
        }
        at = b;
    }
}

#[no_mangle]
pub extern "C" fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int {
    let _entry = crate::sig::enter();
    let Some(size) = len.checked_add(PAGE - 1).map(|n| n / PAGE * PAGE) else {
        crate::errno::set(22);
        return -1;
    };
    if len == 0 || !(addr as usize).is_multiple_of(PAGE) {
        crate::errno::set(22);
        return -1;
    }
    let Some(pf) = map_flags(prot) else {
        crate::errno::set(22);
        return -1;
    };
    if pf & 6 == 6 {
        crate::errno::set(95); // (writable and executable: M2, ENOTSUP as for `mmap`)
        return -1;
    }
    let Some(me) = my_process() else {
        crate::errno::set(12);
        return -1;
    };
    let (lo, hi) = (addr as usize, (addr as usize).saturating_add(size));
    let mut maps = MAPS.lock();
    // write access to a private mapping of a file that has none: a writable private child takes its place
    if pf & 2 != 0 {
        if let Err(e) = make_writable(&mut maps, me, lo, hi) {
            crate::errno::set(e);
            return -1;
        }
    }
    // access to a guard range: its pages are committed first (a touch of a page that is not ends the program), the pieces split where the
    // range cuts them so that each knows whether it is committed (a piece that is committed is left whole)
    let mut fresh: alloc::vec::Vec<Piece> = alloc::vec::Vec::new();
    if pf != 0 {
        // (room is made only if an edge cuts an uncommitted piece: a range of committed pieces needs none)
        let cuts = |maps: &Table, edge: usize| {
            maps.piece_at(edge)
                .is_some_and(|p| !p.committed && p.base < edge)
        };
        if (cuts(&maps, lo) || cuts(&maps, hi)) && !maps.reserve(2) {
            crate::errno::set(12);
            return -1;
        }
        for edge in [lo, hi] {
            if cuts(&maps, edge) {
                maps.split_at(edge);
            }
        }
        let mut failed: Option<c_int> = None;
        maps.range_mut(lo, hi, |p| {
            if p.committed || failed.is_some() {
                return;
            }
            if fresh.try_reserve(1).is_err() {
                failed = Some(12);
                return;
            }
            let st = commit(p.vmo, p.off, p.len as u64);
            if st != 0 {
                failed = Some(mem_errno(st));
                return;
            }
            p.committed = true;
            fresh.push(*p);
        });
        if let Some(e) = failed {
            undo_commits(&mut maps, &fresh);
            crate::errno::set(e);
            return -1;
        }
    }
    let r = rt::sys::process_protect(me, addr as u64, size as u64, pf);
    if r.status != 0 {
        undo_commits(&mut maps, &fresh);
        // (the range is not all mapped: POSIX says ENOMEM; the other refusals are the kernel's own codes)
        crate::errno::set(if r.status == -4 {
            12
        } else {
            mem_errno(r.status)
        });
        return -1;
    }
    0
}

/// An `mprotect` that was refused gives back what it committed: those pieces are guard pieces again (the split pieces stay split; each is
/// still a piece of its VMO).
fn undo_commits(maps: &mut Table, fresh: &[Piece]) {
    for f in fresh {
        rt::sys::vmo_decommit(f.vmo, f.off, f.len as u64);
        if let Some(p) = maps.get_mut(&f.base) {
            p.committed = false;
        }
    }
}

/// `msync` (S11-MMAP, T317): `MS_ASYNC`, `MS_SYNC` and `MS_INVALIDATE`. The mappings of files in memory (`memfsd`) need nothing written back: a
/// shared mapping is the file's own pages, so every `read` and every other mapping sees a store at once, and a private mapping has nothing to
/// give the file. A file server that keeps a file on a disk (`fsd`) holds the stores of a shared writable mapping as dirty pages and writes
/// them to the file on its commit interval; `MS_SYNC` asks it to do so now and to commit (a `Sync` on the connection the mapping keeps, which
/// the server answers when the pages are in the file and the file is durable; its failure is `EIO` or the server's own error). `MS_ASYNC` asks
/// for nothing: the interval does it. The range must be mapped by `mmap` (`ENOMEM`: the library's table holds the ranges), `addr` page aligned
/// and the flags the three bits with not both of `MS_ASYNC` and `MS_SYNC` (`EINVAL`, as Linux and the BSDs have it; neither means
/// `MS_ASYNC`). `MS_INVALIDATE` is accepted and does nothing: a mapping here is never a stale copy of the file.
#[no_mangle]
pub extern "C" fn msync(addr: *mut c_void, len: usize, flags: c_int) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    const MS_ASYNC: c_int = 1;
    const MS_INVALIDATE: c_int = 2;
    const MS_SYNC: c_int = 4;
    if flags & !(MS_ASYNC | MS_INVALIDATE | MS_SYNC) != 0
        || (flags & MS_ASYNC != 0 && flags & MS_SYNC != 0)
        || !(addr as usize).is_multiple_of(PAGE)
    {
        crate::errno::set(22);
        return -1;
    }
    if len == 0 {
        return 0;
    }
    let Some(size) = len.checked_add(PAGE - 1).map(|n| n / PAGE * PAGE) else {
        crate::errno::set(12);
        return -1;
    };
    let lo = addr as usize;
    let hi = lo.saturating_add(size);
    let maps = MAPS.lock();
    if !maps.covered(lo, hi) {
        crate::errno::set(12);
        return -1;
    }
    if flags & MS_SYNC != 0 {
        // one `Sync` for each connection the shared writable file pieces of the range keep (the table is held across the calls: a `munmap` in
        // another thread could close one meanwhile)
        let mut done: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
        for p in maps.iter_touching(lo, hi) {
            if p.src == 0 || p.kind != (Kind::File { shared: true }) {
                continue;
            }
            if done.try_reserve(1).is_err() {
                crate::errno::set(12);
                return -1;
            }
            done.push(p.src);
        }
        // (each connection once: sorted and deduplicated, not searched for each piece)
        done.sort_unstable();
        done.dedup();
        for &src in &done {
            if let Err(status) = crate::fd::dir_view(src).sync() {
                crate::errno::set(crate::fd::errno_of(status.status()));
                return -1;
            }
        }
    }
    0
}

/// No call that sets file times (the file protocol has none yet: work item T134).
#[no_mangle]
pub extern "C" fn utimensat(
    _dirfd: c_int,
    _path: *const c_char,
    _times: *const c_void,
    _flags: c_int,
) -> c_int {
    crate::errno::set(38);
    -1
}
#[no_mangle]
pub extern "C" fn futimens(_fd: c_int, _times: *const c_void) -> c_int {
    crate::errno::set(38);
    -1
}

// ---- directories ----

#[repr(C)]
pub struct Dirent {
    d_ino: u64,
    d_off: i64,
    d_reclen: u16,
    d_type: u8,
    d_name: [u8; 256],
}

/// `DIR`: the entries read when it was opened, and where `readdir` is in them.
pub struct Dir {
    entries: alloc::vec::Vec<crate::fd::DirEntryInfo>,
    next: usize,
    out: Dirent,
}

#[no_mangle]
pub unsafe extern "C" fn opendir(path: *const c_char) -> *mut Dir {
    let _entry = crate::sig::enter();
    let bytes = core::ffi::CStr::from_ptr(path).to_bytes();
    match crate::fd::dir_entries(bytes) {
        Ok(entries) => alloc::boxed::Box::into_raw(alloc::boxed::Box::new(Dir {
            entries,
            next: 0,
            out: Dirent {
                d_ino: 0,
                d_off: 0,
                d_reclen: 280,
                d_type: 0,
                d_name: [0; 256],
            },
        })),
        Err(e) => {
            crate::errno::set(e);
            core::ptr::null_mut()
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn readdir(d: *mut Dir) -> *mut Dirent {
    let d = &mut *d;
    let Some((name, is_dir, is_link, id, is_socket)) = d.entries.get(d.next) else {
        return core::ptr::null_mut();
    };
    d.next += 1;
    let n = name.len().min(255);
    d.out.d_name = [0; 256];
    d.out.d_name[..n].copy_from_slice(&name[..n]);
    // (the node's id on its server, the `st_ino` of the same file; a server that gives none: the entry's place)
    d.out.d_ino = if *id != 0 { *id } else { d.next as u64 };
    d.out.d_off = d.next as i64;
    d.out.d_type = if *is_link {
        10
    } else if *is_dir {
        4
    } else if *is_socket {
        12 // DT_SOCK
    } else {
        8
    };
    &mut d.out
}

#[no_mangle]
pub unsafe extern "C" fn closedir(d: *mut Dir) -> c_int {
    let _entry = crate::sig::enter();
    drop(alloc::boxed::Box::from_raw(d));
    0
}
#[no_mangle]
pub unsafe extern "C" fn rewinddir(d: *mut Dir) {
    (*d).next = 0;
}

// ---- fnmatch ----

/// `fnmatch`: shell patterns (`*`, `?`, `[...]` with classes and ranges, `\` escapes) with `FNM_*` flags.
#[no_mangle]
pub unsafe extern "C" fn fnmatch(
    pattern: *const c_char,
    string: *const c_char,
    flags: c_int,
) -> c_int {
    let p = core::ffi::CStr::from_ptr(pattern).to_bytes();
    let s = core::ffi::CStr::from_ptr(string).to_bytes();
    // (the core is `cfmt::glob`; 0 is a match)
    if cfmt::glob::fnmatch(p, s, flags) {
        0
    } else {
        1
    }
}

// ---- descriptors ----

/// `dup2`: `to` shares `from`'s open file description.
#[no_mangle]
pub extern "C" fn dup2(from: c_int, to: c_int) -> c_int {
    let _entry = crate::sig::enter();
    crate::fd::dup_to(from, to, false, false)
}

/// `dup3`: `dup2` with `O_CLOEXEC` for the new descriptor, and `EINVAL` for the same number twice or any other flag.
#[no_mangle]
pub extern "C" fn dup3(from: c_int, to: c_int, flags: c_int) -> c_int {
    let _entry = crate::sig::enter();
    if flags & !crate::fd::O_CLOEXEC != 0 {
        crate::errno::set(22);
        return -1;
    }
    crate::fd::dup_to(from, to, flags & crate::fd::O_CLOEXEC != 0, true)
}

#[no_mangle]
pub extern "C" fn dup(fd: c_int) -> c_int {
    let _entry = crate::sig::enter();
    crate::fd::dup_from(fd, 0, false)
}

#[no_mangle]
pub extern "C" fn _exit(code: c_int) -> ! {
    let _entry = crate::sig::enter();
    crate::spawn::vfork_child_exit(code);
    rt::sys::exit(code)
}

// ---- regular expressions (the `pregex` crate) ----

#[repr(C)]
pub struct RegexT {
    re_nsub: usize,
    /// A `Box<pregex::Regex>` while compiled.
    private: *mut c_void,
}

#[repr(C)]
pub struct RegMatch {
    rm_so: i64,
    rm_eo: i64,
}

fn reg_error_code(e: pregex::Error) -> c_int {
    use pregex::Error::*;
    match e {
        BadPattern => 2,
        BadClass => 4,
        TrailingBackslash => 5,
        BadBackref => 6,
        UnmatchedBracket => 7,
        UnmatchedParen => 8,
        UnmatchedBrace => 9,
        BadBrace => 10,
        BadRange => 11,
        TooBig => 12,
        BadRepeat => 13,
    }
}

#[no_mangle]
pub unsafe extern "C" fn regcomp(
    preg: *mut RegexT,
    pattern: *const c_char,
    cflags: c_int,
) -> c_int {
    let _entry = crate::sig::enter();
    let pat = core::ffi::CStr::from_ptr(pattern).to_bytes();
    let flags = pregex::Flags {
        extended: cflags & 1 != 0,
        icase: cflags & 2 != 0,
        newline: cflags & 8 != 0,
    };
    match pregex::compile(pat, flags) {
        Ok(re) => {
            (*preg).re_nsub = re.groups();
            (*preg).private =
                alloc::boxed::Box::into_raw(alloc::boxed::Box::new(re)) as *mut c_void;
            0
        }
        Err(e) => reg_error_code(e),
    }
}

#[no_mangle]
pub unsafe extern "C" fn regexec(
    preg: *const RegexT,
    string: *const c_char,
    nmatch: usize,
    pmatch: *mut RegMatch,
    eflags: c_int,
) -> c_int {
    let _entry = crate::sig::enter();
    let re = &*((*preg).private as *const pregex::Regex);
    let text = core::ffi::CStr::from_ptr(string).to_bytes();
    match re.exec(text, eflags & 1 != 0, eflags & 2 != 0) {
        None => 1, // REG_NOMATCH
        Some(caps) => {
            for i in 0..nmatch {
                let (so, eo) = match caps.get(i).copied().flatten() {
                    Some((s, e)) => (s as i64, e as i64),
                    None => (-1, -1),
                };
                *pmatch.add(i) = RegMatch {
                    rm_so: so,
                    rm_eo: eo,
                };
            }
            0
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn regfree(preg: *mut RegexT) {
    let _entry = crate::sig::enter();
    if !(*preg).private.is_null() {
        drop(alloc::boxed::Box::from_raw(
            (*preg).private as *mut pregex::Regex,
        ));
        (*preg).private = core::ptr::null_mut();
    }
}

#[no_mangle]
pub unsafe extern "C" fn regerror(
    code: c_int,
    _preg: *const RegexT,
    buf: *mut c_char,
    size: usize,
) -> usize {
    let msg: &[u8] = match code {
        1 => b"No match\0",
        2 => b"Invalid regular expression\0",
        4 => b"Invalid character class name\0",
        5 => b"Trailing backslash\0",
        6 => b"Invalid back reference\0",
        7 => b"Unmatched [ or [^\0",
        8 => b"Unmatched ( or \\(\0",
        9 => b"Unmatched { or \\{\0",
        10 => b"Invalid content of \\{\\}\0",
        11 => b"Invalid range end\0",
        12 => b"Pattern too complex\0",
        13 => b"Invalid preceding regular expression\0",
        _ => b"Unknown regular expression error\0",
    };
    if size > 0 {
        let n = msg.len().min(size);
        core::ptr::copy_nonoverlapping(msg.as_ptr() as *const c_char, buf, n);
        *buf.add(n - 1) = 0;
    }
    msg.len()
}

// ---- small system calls with honest answers ----

/// The processors, counted from `/proc/cpuinfo` (UV6); one if there is no `/proc`.
#[no_mangle]
pub unsafe extern "C" fn sched_getaffinity(_pid: c_int, size: usize, set: *mut u64) -> c_int {
    let _entry = crate::sig::enter();
    let mut n = 1usize;
    let fd = open(c"/proc/cpuinfo".as_ptr(), 0, 0);
    if fd >= 0 {
        let mut buf = [0u8; 2048];
        let r = read(fd, buf.as_mut_ptr() as *mut c_void, buf.len());
        if r > 0 {
            n = buf[..r as usize]
                .split(|&b| b == b'\n')
                .filter(|l| l.starts_with(b"processor"))
                .count()
                .max(1);
        }
        close(fd);
    }
    for i in 0..size / 8 {
        *set.add(i) = 0;
    }
    for c in 0..n.min(size * 8) {
        *set.add(c / 64) |= 1 << (c % 64);
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn __cpu_count(set: *const u64) -> c_int {
    (0..16).map(|i| (*set.add(i)).count_ones() as c_int).sum()
}

/// Not built (work item T134): a program that parses dates with a format gets `NULL`.
#[no_mangle]
pub extern "C" fn strptime(
    _s: *const c_char,
    _fmt: *const c_char,
    _tm: *mut c_void,
) -> *mut c_char {
    core::ptr::null_mut()
}

/// There is no mount table to read: `getmntent` ends at once.
#[no_mangle]
pub extern "C" fn setmntent(_path: *const c_char, _mode: *const c_char) -> *mut c_void {
    crate::errno::set(2);
    core::ptr::null_mut()
}
#[no_mangle]
pub extern "C" fn getmntent(_f: *mut c_void) -> *mut c_void {
    core::ptr::null_mut()
}
#[no_mangle]
pub extern "C" fn endmntent(_f: *mut c_void) -> c_int {
    1
}

// ---- the environment ----

extern "C" {
    static mut environ: *mut *mut c_char;
    fn fgetc(f: *mut c_void) -> c_int;
    fn realloc(p: *mut c_void, n: usize) -> *mut c_void;
    fn clock_gettime(clock: c_int, ts: *mut i64) -> c_int;
    fn getcwd(buf: *mut c_char, size: usize) -> *mut c_char;
    fn stat(path: *const c_char, out: *mut c_void) -> c_int;
    fn chown(path: *const c_char, uid: c_int, gid: c_int) -> c_int;
    fn mkdir(path: *const c_char, mode: c_int) -> c_int;
}

/// The process's environment: one growable array, NUL-terminated (`v.last()` is null), owned by this library (LLIM3, OD408). `run_main` builds it from the
/// startup message's environment and points `environ` at it; `setenv`, `putenv`, `unsetenv` and `clearenv` edit it in place, so a call costs the time of its
/// scan and leaks no array. **Strings** a call makes stay leaked (a `getenv` result stays valid: glibc's choice); an array is never leaked by a call, but for the one a program's own assignment to `environ` replaced (it may still hold that pointer).
struct EnvArray {
    v: alloc::vec::Vec<*mut c_char>,
}

// SAFETY: the pointers are NUL-terminated strings that live (leaked) as long as the process; every use of the array is under the `ENV` lock.
unsafe impl Send for EnvArray {}

/// The lock of [`EnvArray`]: taken by the four editing calls only (`getenv` walks `environ` with no lock, as POSIX lets a program edit `environ` itself).
/// A leaf: nothing is taken while it is held but the heap's own lock.
static ENV: crate::sync::Mutex<EnvArray> = crate::sync::Mutex::new(EnvArray {
    v: alloc::vec::Vec::new(),
});

/// Make `entries` (leaked NUL-terminated `NAME=value` strings) the environment (`run_main`, once, before `main`).
///
/// # Safety
/// Every pointer is a NUL-terminated string that is never freed; no other thread runs yet.
pub unsafe fn env_init(entries: alloc::vec::Vec<*mut c_char>) {
    let mut g = ENV.lock();
    g.v = entries;
    g.v.push(core::ptr::null_mut());
    environ = g.v.as_mut_ptr();
}

impl EnvArray {
    /// The program assigned `environ` itself: copy its entries into a fresh array once (the program's array is the program's; it is not freed or edited).
    unsafe fn adopt(&mut self) -> bool {
        if core::ptr::eq(environ as *const *mut c_char, self.v.as_ptr()) && !self.v.is_empty() {
            // (the program may have cut the array short in place, `environ[0] = NULL` say: the first NULL ends it, as it does for every libc)
            if let Some(n) = self.v.iter().position(|e| e.is_null()) {
                self.v.truncate(n + 1);
            }
            return true;
        }
        let mut fresh: alloc::vec::Vec<*mut c_char> = alloc::vec::Vec::new();
        let mut p = environ;
        if !p.is_null() {
            while !(*p).is_null() {
                if fresh.try_reserve(1).is_err() {
                    return false;
                }
                fresh.push(*p);
                p = p.add(1);
            }
        }
        if fresh.try_reserve(1).is_err() {
            return false;
        }
        fresh.push(core::ptr::null_mut());
        // (the array `environ` pointed to before is kept, not freed: a program that saved that pointer and puts it back must find it whole. It is the
        // library's own first array or one this call made, and each swap of `environ` by the program costs one such array, as in glibc)
        core::mem::forget(core::mem::replace(&mut self.v, fresh));
        true
    }

    /// Where the entry for `name` is (the first), a byte-wise walk that stops at the first byte that differs.
    unsafe fn index(&self, name: &[u8]) -> Option<usize> {
        let n = self.v.len().saturating_sub(1);
        self.v[..n].iter().position(|&e| {
            name.iter().enumerate().all(|(i, &b)| *e.add(i) as u8 == b)
                && *e.add(name.len()) as u8 == b'='
        })
    }

    /// `environ` follows the array (it may have moved when it grew).
    unsafe fn publish(&mut self) {
        environ = self.v.as_mut_ptr();
    }
}

#[no_mangle]
pub unsafe extern "C" fn putenv(s: *mut c_char) -> c_int {
    let _entry = crate::sig::enter();
    let b = core::ffi::CStr::from_ptr(s).to_bytes();
    let Some(eq) = b.iter().position(|&c| c == b'=') else {
        return unsetenv(s);
    };
    let mut g = ENV.lock();
    if !g.adopt() || (g.index(&b[..eq]).is_none() && g.v.try_reserve(1).is_err()) {
        crate::errno::set(12);
        return -1;
    }
    match g.index(&b[..eq]) {
        Some(i) => g.v[i] = s,
        None => {
            let at = g.v.len() - 1;
            g.v.insert(at, s);
        }
    }
    g.publish();
    0
}

#[no_mangle]
pub unsafe extern "C" fn setenv(
    name: *const c_char,
    value: *const c_char,
    overwrite: c_int,
) -> c_int {
    let _entry = crate::sig::enter();
    let n = core::ffi::CStr::from_ptr(name).to_bytes();
    if n.is_empty() || n.contains(&b'=') {
        crate::errno::set(22);
        return -1;
    }
    let mut g = ENV.lock();
    if !g.adopt() {
        crate::errno::set(12);
        return -1;
    }
    let at = g.index(n);
    if at.is_some() && overwrite == 0 {
        return 0;
    }
    // (nothing changes if the memory is refused)
    if at.is_none() && g.v.try_reserve(1).is_err() {
        crate::errno::set(12);
        return -1;
    }
    let val = core::ffi::CStr::from_ptr(value).to_bytes();
    let mut entry: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    if entry
        .try_reserve_exact(n.len() + 1 + val.len() + 1)
        .is_err()
    {
        crate::errno::set(12);
        return -1;
    }
    entry.extend_from_slice(n);
    entry.push(b'=');
    entry.extend_from_slice(val);
    entry.push(0);
    let p = alloc::boxed::Box::leak(entry.into_boxed_slice()).as_mut_ptr() as *mut c_char;
    match at {
        Some(i) => g.v[i] = p,
        None => {
            let at = g.v.len() - 1;
            g.v.insert(at, p);
        }
    }
    g.publish();
    0
}

#[no_mangle]
pub unsafe extern "C" fn unsetenv(name: *const c_char) -> c_int {
    let _entry = crate::sig::enter();
    let n = core::ffi::CStr::from_ptr(name).to_bytes();
    if n.is_empty() || n.contains(&b'=') {
        crate::errno::set(22);
        return -1;
    }
    let mut g = ENV.lock();
    if !g.adopt() {
        crate::errno::set(12);
        return -1;
    }
    // (glibc removes every entry of the name; the order of the rest is kept)
    while let Some(i) = g.index(n) {
        g.v.remove(i);
    }
    g.publish();
    0
}

#[no_mangle]
pub unsafe extern "C" fn clearenv() -> c_int {
    let _entry = crate::sig::enter();
    let mut g = ENV.lock();
    g.v.clear();
    if g.v.try_reserve(1).is_err() {
        crate::errno::set(12);
        return -1;
    }
    g.v.push(core::ptr::null_mut());
    g.publish();
    0
}

// ---- more strings, time, files ----

#[no_mangle]
pub unsafe extern "C" fn mempcpy(d: *mut c_void, s: *const c_void, n: usize) -> *mut c_void {
    core::ptr::copy_nonoverlapping(s as *const u8, d as *mut u8, n);
    (d as *mut u8).add(n) as *mut c_void
}

#[no_mangle]
pub unsafe extern "C" fn strcasestr(h: *const c_char, n: *const c_char) -> *mut c_char {
    let nl = crate::string::strlen(n);
    if nl == 0 {
        return h as *mut c_char;
    }
    let hl = crate::string::strlen(h);
    let mut i = 0;
    while i + nl <= hl {
        if strncasecmp(h.add(i), n, nl) == 0 {
            return h.add(i) as *mut c_char;
        }
        i += 1;
    }
    core::ptr::null_mut()
}

/// `getline`: read up to and including a newline into a growing buffer.
#[no_mangle]
pub unsafe extern "C" fn getline(line: *mut *mut c_char, cap: *mut usize, f: *mut c_void) -> isize {
    let _entry = crate::sig::enter();
    if (*line).is_null() || *cap == 0 {
        *cap = 128;
        *line = realloc(*line as *mut c_void, *cap) as *mut c_char;
        if (*line).is_null() {
            return -1;
        }
    }
    let mut n = 0usize;
    loop {
        let c = fgetc(f);
        if c < 0 {
            break;
        }
        if n + 2 > *cap {
            *cap *= 2;
            let p = realloc(*line as *mut c_void, *cap) as *mut c_char;
            if p.is_null() {
                return -1;
            }
            *line = p;
        }
        *(*line).add(n) = c as c_char;
        n += 1;
        if c == b'\n' as c_int {
            break;
        }
    }
    if n == 0 {
        return -1;
    }
    *(*line).add(n) = 0;
    n as isize
}

#[no_mangle]
pub unsafe extern "C" fn gettimeofday(tv: *mut i64, _tz: *mut c_void) -> c_int {
    let mut ts = [0i64; 2];
    if clock_gettime(0, ts.as_mut_ptr()) != 0 {
        return -1;
    }
    if !tv.is_null() {
        *tv = ts[0];
        *tv.add(1) = ts[1] / 1000;
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn uname(u: *mut c_char) -> c_int {
    // five 65-byte fields: sysname, nodename, release, version, machine (and a domain name)
    let fields: [&[u8]; 6] = [
        b"riscv-os",
        b"localhost",
        b"0.1",
        b"UV8",
        b"riscv64",
        b"(none)",
    ];
    for (i, f) in fields.iter().enumerate() {
        let d = u.add(i * 65);
        core::ptr::write_bytes(d, 0, 65);
        core::ptr::copy_nonoverlapping(f.as_ptr() as *const c_char, d, f.len());
    }
    0
}

/// A path made absolute and cleaned of `.`, `..` and repeated slashes, and checked to exist (symlinks are not resolved).
#[no_mangle]
pub unsafe extern "C" fn realpath(path: *const c_char, resolved: *mut c_char) -> *mut c_char {
    let _entry = crate::sig::enter();
    let p = core::ffi::CStr::from_ptr(path).to_bytes();
    let mut full: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    if p.first() != Some(&b'/') {
        let mut cwd = [0 as c_char; 4096];
        if getcwd(cwd.as_mut_ptr(), cwd.len()).is_null() {
            return core::ptr::null_mut();
        }
        full.extend_from_slice(core::ffi::CStr::from_ptr(cwd.as_ptr()).to_bytes());
        full.push(b'/');
    }
    full.extend_from_slice(p);
    let mut parts: alloc::vec::Vec<&[u8]> = alloc::vec::Vec::new();
    for comp in full.split(|&b| b == b'/') {
        match comp {
            b"" | b"." => {}
            b".." => {
                parts.pop();
            }
            c => parts.push(c),
        }
    }
    let mut out: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    for c in &parts {
        out.push(b'/');
        out.extend_from_slice(c);
    }
    if out.is_empty() {
        out.push(b'/');
    }
    out.push(0);
    let mut st = [0u8; 160];
    if stat(
        out.as_ptr() as *const c_char,
        st.as_mut_ptr() as *mut c_void,
    ) != 0
    {
        return core::ptr::null_mut();
    }
    let dst = if resolved.is_null() {
        malloc(out.len()) as *mut c_char
    } else {
        resolved
    };
    if dst.is_null() {
        return dst;
    }
    core::ptr::copy_nonoverlapping(out.as_ptr() as *const c_char, dst, out.len());
    dst
}

static TEMP_COUNTER: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Fill the `XXXXXX` at the end of `tmpl` with letters made from the clock and a counter.
unsafe fn temp_fill(tmpl: *mut c_char) -> bool {
    let n = crate::string::strlen(tmpl);
    if n < 6 || core::slice::from_raw_parts(tmpl.add(n - 6) as *const u8, 6) != b"XXXXXX" {
        crate::errno::set(22);
        return false;
    }
    let mut ts = [0i64; 2];
    clock_gettime(1, ts.as_mut_ptr());
    let mut x = (ts[0] as u64)
        .wrapping_mul(1_000_000_007)
        .wrapping_add(ts[1] as u64)
        ^ (TEMP_COUNTER.fetch_add(1, core::sync::atomic::Ordering::Relaxed) << 17);
    for i in 0..6 {
        *tmpl.add(n - 6 + i) = b"abcdefghijklmnopqrstuvwxyz0123456789"[(x % 36) as usize] as c_char;
        x = (x / 36) ^ x.rotate_left(7);
    }
    true
}

#[no_mangle]
pub unsafe extern "C" fn mkstemp(tmpl: *mut c_char) -> c_int {
    let _entry = crate::sig::enter();
    mkostemp_flags(tmpl, 0)
}

/// `mkstemp` with `flags` (`mkostemp`'s) added to the file's open flags.
pub(crate) unsafe fn mkostemp_flags(tmpl: *mut c_char, flags: c_int) -> c_int {
    for _ in 0..100 {
        if !temp_fill(tmpl) {
            return -1;
        }
        let fd = open(tmpl, 2 | 0x40 | 0x80 | flags, 0o600);
        if fd >= 0 || *crate::errno::__errno_location() != 17 {
            return fd;
        }
    }
    -1
}

#[no_mangle]
pub unsafe extern "C" fn mkdtemp(tmpl: *mut c_char) -> *mut c_char {
    let _entry = crate::sig::enter();
    for _ in 0..100 {
        if !temp_fill(tmpl) {
            return core::ptr::null_mut();
        }
        if mkdir(tmpl, 0o700) == 0 {
            return tmpl;
        }
        if *crate::errno::__errno_location() != 17 {
            return core::ptr::null_mut();
        }
    }
    core::ptr::null_mut()
}

#[no_mangle]
pub unsafe extern "C" fn mktemp(tmpl: *mut c_char) -> *mut c_char {
    if temp_fill(tmpl) {
        tmpl
    } else {
        *tmpl = 0;
        tmpl
    }
}

#[no_mangle]
pub unsafe extern "C" fn lchown(path: *const c_char, uid: c_int, gid: c_int) -> c_int {
    let _entry = crate::sig::enter();
    chown(path, uid, gid)
}

/// Not built (work item T134): no devices or fifos can be made by a program, no file-system statistics, no file times.
macro_rules! unsupported {
    ($($name:ident($($a:ident: $t:ty),*) -> $r:ty = $v:expr;)*) => {
        $( #[no_mangle] pub extern "C" fn $name($(_: $t),*) -> $r { crate::errno::set(38); $v } )*
    };
}
unsupported! {
    mkfifo(a: *const c_char, b: u32) -> c_int = -1;
    mknod(a: *const c_char, b: u32, c: u64) -> c_int = -1;
    statvfs(a: *const c_char, b: *mut c_void) -> c_int = -1;
    fstatvfs(a: c_int, b: *mut c_void) -> c_int = -1;
    utimes(a: *const c_char, b: *const c_void) -> c_int = -1;
    utime(a: *const c_char, b: *const c_void) -> c_int = -1;
}

/// `getrusage`: the process's CPU time (AB6) as `ru_utime` (the kernel does not split user from system time); everything else zero.
#[no_mangle]
pub unsafe extern "C" fn getrusage(_who: c_int, ru: *mut u8) -> c_int {
    core::ptr::write_bytes(ru, 0, 144);
    let ns = rt::sys::process_cpu_ns(rt::sys::process_self().a1 as u64).a1 as u64;
    let (sec, usec) = (
        (ns / 1_000_000_000) as i64,
        ((ns % 1_000_000_000) / 1000) as i64,
    );
    // SAFETY: `ru` is the caller's struct rusage (144 bytes); ru_utime is its first timeval.
    unsafe {
        (ru as *mut i64).write(sec);
        (ru as *mut i64).add(1).write(usec);
    }
    0
}

/// Ticks per second of `times` and `_SC_CLK_TCK`.
const CLK_TCK: u64 = 100;

#[repr(C)]
pub struct Tms {
    utime: i64,
    stime: i64,
    cutime: i64,
    cstime: i64,
}

/// `times`: the process's CPU time (AB6) as `tms_utime` (the kernel does not split user from system time), in `CLK_TCK` ticks; the return value is
/// the ticks of the monotonic clock. The children's times (`tms_cutime`, `tms_cstime`) are 0: the C library does not collect what a waited child ran.
#[no_mangle]
pub unsafe extern "C" fn times(buf: *mut Tms) -> i64 {
    if !buf.is_null() {
        let ns = my_process().map_or(0, |me| rt::sys::process_cpu_ns(me).a1 as u64);
        *buf = Tms {
            utime: (ns / (1_000_000_000 / CLK_TCK)) as i64,
            stime: 0,
            cutime: 0,
            cstime: 0,
        };
    }
    (rt::sys::clock_get() * CLK_TCK / 1000) as i64
}

/// `getrlimit`: a process's limits are its job's, set by whoever made the job (`job_create`), not by the process: the stack of the main thread is
/// what it is, a core file is never written, everything else has no limit of the process's own, but the descriptor table (RLIMIT_NOFILE, which
/// the library itself holds: OD373).
#[no_mangle]
pub unsafe extern "C" fn getrlimit(resource: c_int, rlim: *mut [u64; 2]) -> c_int {
    let v = match resource {
        4 => 0, // RLIMIT_CORE
        7 => {
            // RLIMIT_NOFILE
            let (soft, hard) = crate::fd::limits();
            *rlim = [soft, hard];
            return 0;
        }
        3 => abi::user::STACK_RESERVE_PAGES * 4096, // RLIMIT_STACK: the main stack the spawner made (KLIM4; LLIM4)
        0 => {
            // RLIMIT_CPU (SGN5)
            let (soft, hard) = crate::ptimer::cpu_limits();
            *rlim = [soft, hard];
            return 0;
        }
        1 | 2 | 9 => u64::MAX, // FSIZE, DATA, AS
        _ => {
            crate::errno::set(22);
            return -1;
        }
    };
    *rlim = [v, v];
    0
}

/// `setrlimit`: RLIMIT_NOFILE is the library's to change (the soft limit below the hard one, the hard one only down). For the others, asking for
/// what `getrlimit` says is accepted (nothing changes) and any other value is `EPERM`: only the job's maker can change a limit.
#[no_mangle]
pub unsafe extern "C" fn setrlimit(resource: c_int, rlim: *const [u64; 2]) -> c_int {
    // (RLIMIT_CPU takes the signal table's lock and may start the watchdog)
    let _entry = crate::sig::enter();
    let mut cur = [0u64; 2];
    if getrlimit(resource, &mut cur) != 0 {
        return -1;
    }
    if resource == 7 || resource == 0 {
        let (soft, hard) = ((*rlim)[0], (*rlim)[1]);
        let set = if resource == 7 {
            crate::fd::set_limits(soft, hard)
        } else {
            crate::ptimer::set_cpu_limits(soft, hard)
        };
        return match set {
            Ok(()) => 0,
            Err(e) => {
                crate::errno::set(e);
                -1
            }
        };
    }
    if (*rlim)[0] == cur[0] && (*rlim)[1] == cur[1] {
        return 0;
    }
    crate::errno::set(1);
    -1
}

// ---- the user database: the session's own identity (USER, UID, GID, HOME in the environment) ----

#[repr(C)]
pub struct Passwd {
    pw_name: *mut c_char,
    pw_passwd: *mut c_char,
    pw_uid: u32,
    pw_gid: u32,
    pw_gecos: *mut c_char,
    pw_dir: *mut c_char,
    pw_shell: *mut c_char,
}

#[repr(C)]
pub struct Group {
    gr_name: *mut c_char,
    gr_passwd: *mut c_char,
    gr_gid: u32,
    gr_mem: *mut *mut c_char,
}

static mut PW: Passwd = Passwd {
    pw_name: core::ptr::null_mut(),
    pw_passwd: core::ptr::null_mut(),
    pw_uid: 0,
    pw_gid: 0,
    pw_gecos: core::ptr::null_mut(),
    pw_dir: core::ptr::null_mut(),
    pw_shell: core::ptr::null_mut(),
};
static mut GR: Group = Group {
    gr_name: core::ptr::null_mut(),
    gr_passwd: core::ptr::null_mut(),
    gr_gid: 0,
    gr_mem: core::ptr::null_mut(),
};
static mut GR_MEM: [*mut c_char; 1] = [core::ptr::null_mut()];

unsafe fn env_or(name: &[u8], default: &'static [u8]) -> *mut c_char {
    let p = getenv(name.as_ptr() as *const c_char);
    if p.is_null() {
        default.as_ptr() as *mut c_char
    } else {
        p
    }
}

/// The one user this session knows: the entry for `USER` (default `user`) when `uid` or `name` matches it.
unsafe fn session_passwd() -> *mut Passwd {
    PW = Passwd {
        pw_name: env_or(b"USER\0", b"user\0"),
        pw_passwd: c"x".as_ptr() as *mut c_char,
        pw_uid: getuid(),
        pw_gid: getgid(),
        pw_gecos: c"".as_ptr() as *mut c_char,
        pw_dir: env_or(b"HOME\0", b"/home\0"),
        pw_shell: c"/bin/sh".as_ptr() as *mut c_char,
    };
    &raw mut PW
}

#[no_mangle]
pub unsafe extern "C" fn getpwuid(uid: u32) -> *mut Passwd {
    let p = session_passwd();
    if (*p).pw_uid == uid {
        p
    } else {
        core::ptr::null_mut()
    }
}

#[no_mangle]
pub unsafe extern "C" fn getpwnam(name: *const c_char) -> *mut Passwd {
    let p = session_passwd();
    if crate::string::strcmp(name, (*p).pw_name) == 0 {
        p
    } else {
        core::ptr::null_mut()
    }
}

/// The database is the session's one entry, so an enumeration gives it once (`setpwent` starts again).
static PW_READ: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

#[no_mangle]
pub extern "C" fn setpwent() {
    PW_READ.store(false, core::sync::atomic::Ordering::Relaxed);
}

#[no_mangle]
pub extern "C" fn endpwent() {
    PW_READ.store(false, core::sync::atomic::Ordering::Relaxed);
}

#[no_mangle]
pub unsafe extern "C" fn getpwent() -> *mut Passwd {
    if PW_READ.swap(true, core::sync::atomic::Ordering::Relaxed) {
        return core::ptr::null_mut();
    }
    session_passwd()
}

unsafe fn session_group() -> *mut Group {
    GR = Group {
        gr_name: env_or(b"USER\0", b"user\0"),
        gr_passwd: c"x".as_ptr() as *mut c_char,
        gr_gid: getgid(),
        gr_mem: (&raw mut GR_MEM) as *mut *mut c_char,
    };
    &raw mut GR
}

#[no_mangle]
pub unsafe extern "C" fn getgrgid(gid: u32) -> *mut Group {
    let g = session_group();
    if (*g).gr_gid == gid {
        g
    } else {
        core::ptr::null_mut()
    }
}

#[no_mangle]
pub unsafe extern "C" fn getgrnam(name: *const c_char) -> *mut Group {
    let g = session_group();
    if crate::string::strcmp(name, (*g).gr_name) == 0 {
        g
    } else {
        core::ptr::null_mut()
    }
}

#[no_mangle]
pub unsafe extern "C" fn getgrouplist(
    _user: *const c_char,
    group: u32,
    groups: *mut u32,
    n: *mut c_int,
) -> c_int {
    if *n < 1 {
        *n = 1;
        return -1;
    }
    *groups = group;
    *n = 1;
    1
}

#[no_mangle]
pub unsafe extern "C" fn getlogin_r(buf: *mut c_char, n: usize) -> c_int {
    let u = env_or(b"USER\0", b"user\0");
    let l = crate::string::strlen(u);
    if l + 1 > n {
        return 34; // ERANGE
    }
    core::ptr::copy_nonoverlapping(u, buf, l + 1);
    0
}

// ---- sscanf ----

/// The arguments of a `va_list` are 8-byte slots (see `stdio.rs`).
struct ArgSlots(*const u64);
impl ArgSlots {
    unsafe fn next_ptr(&mut self) -> *mut c_void {
        let v = *self.0;
        self.0 = self.0.add(1);
        v as *mut c_void
    }
}

/// `vsscanf`: the scan itself is `cfmt::scan::scan` (host-tested against the host's `sscanf`); this stores what it found through the
/// pointers in the argument slots, in order.
#[no_mangle]
pub unsafe extern "C" fn vsscanf(s: *const c_char, fmt: *const c_char, ap: *const u64) -> c_int {
    let _entry = crate::sig::enter();
    let input = core::ffi::CStr::from_ptr(s).to_bytes();
    let f = core::ffi::CStr::from_ptr(fmt).to_bytes();
    let r = cfmt::scan::scan(input, f);
    store_scanned(&r, ap);
    r.ret
}

/// Store what a scan found through the pointers in the argument slots, in order.
pub(crate) unsafe fn store_scanned(r: &cfmt::scan::Scanned, ap: *const u64) {
    use cfmt::scan::Item;
    let mut args = ArgSlots(ap);
    for item in &r.items {
        let p = args.next_ptr();
        match item {
            Item::Int { value, len } => match len {
                0 => *(p as *mut u32) = *value as u32,
                1 | 2 | 5 => *(p as *mut u64) = *value,
                3 => *(p as *mut u16) = *value as u16,
                _ => *(p as *mut u8) = *value as u8,
            },
            Item::Float { value, len } => {
                if *len == 1 || *len == 5 {
                    *(p as *mut f64) = *value;
                } else {
                    *(p as *mut f32) = *value as f32;
                }
            }
            Item::Str(b) => {
                let d = p as *mut u8;
                core::ptr::copy_nonoverlapping(b.as_ptr(), d, b.len());
                *d.add(b.len()) = 0;
            }
            Item::Chars(b) => core::ptr::copy_nonoverlapping(b.as_ptr(), p as *mut u8, b.len()),
            Item::Count(n) => *(p as *mut c_int) = *n,
        }
    }
}

// ---- ctime ----

extern "C" {
    fn localtime(t: *const i64) -> *const [i32; 9];
}

static mut CTIME_BUF: [u8; 32] = [0; 32];

/// `asctime`: `Sun Jan  1 00:00:00 1970\n`, from a broken-down time (`struct tm`'s first nine ints).
#[no_mangle]
pub unsafe extern "C" fn asctime(tm: *const [i32; 9]) -> *mut c_char {
    let _entry = crate::sig::enter();
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let t = &*tm; // sec, min, hour, mday, mon, year, wday, yday, isdst
    let s = alloc::format!(
        "{} {} {:2} {:02}:{:02}:{:02} {}\n",
        DAYS[(t[6].rem_euclid(7)) as usize],
        MONTHS[(t[4].rem_euclid(12)) as usize],
        t[3],
        t[2],
        t[1],
        t[0],
        t[5] + 1900
    );
    #[allow(clippy::deref_addrof)]
    let buf = &mut *(&raw mut CTIME_BUF); // (one static buffer, as ctime has always had)
    let n = s.len().min(buf.len() - 1);
    buf[..n].copy_from_slice(&s.as_bytes()[..n]);
    buf[n] = 0;
    buf.as_mut_ptr() as *mut c_char
}

#[no_mangle]
pub unsafe extern "C" fn ctime(t: *const i64) -> *mut c_char {
    let _entry = crate::sig::enter();
    asctime(localtime(t))
}
