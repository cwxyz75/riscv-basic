//! The exports of `libos.so` this crate calls, as C declares them. `scripts/check_os.py` (the feature gate) fails one that `libos/symbols.txt` does not list
//! at `LIBOS_1`, or whose signature is not the library's.

use core::ffi::{c_char, c_int, c_long, c_void};

/// A program's `main`.
pub type Main =
    unsafe extern "C" fn(argc: c_int, argv: *mut *mut c_char, envp: *mut *mut c_char) -> c_int;

/// `struct addrinfo` (`<netdb.h>`).
#[repr(C)]
pub struct AddrInfo {
    pub ai_flags: c_int,
    pub ai_family: c_int,
    pub ai_socktype: c_int,
    pub ai_protocol: c_int,
    pub ai_addrlen: u32,
    pub ai_addr: *mut c_void,
    pub ai_canonname: *mut c_char,
    pub ai_next: *mut AddrInfo,
}

/// `posix_spawn_file_actions_t` (`<spawn.h>`).
#[repr(C)]
pub struct FileActions {
    pub actions: *mut c_void,
}

extern "C" {
    pub fn __libos_start_main(main: Main) -> !;
    pub fn __errno_location() -> *mut c_int;

    pub fn open(path: *const c_char, flags: c_int, mode: c_int) -> c_int;
    pub fn close(fd: c_int) -> c_int;
    pub fn fcntl(fd: c_int, cmd: c_int, arg: usize) -> c_int;
    pub fn read(fd: c_int, buf: *mut c_void, n: usize) -> isize;
    pub fn write(fd: c_int, buf: *const c_void, n: usize) -> isize;
    pub fn lseek(fd: c_int, off: c_long, whence: c_int) -> c_long;
    pub fn unlink(path: *const c_char) -> c_int;

    pub fn socket(domain: c_int, kind: c_int, protocol: c_int) -> c_int;
    pub fn socketpair(domain: c_int, kind: c_int, protocol: c_int, fds: *mut c_int) -> c_int;
    pub fn connect(fd: c_int, addr: *const c_void, len: u32) -> c_int;
    pub fn getaddrinfo(
        node: *const c_char,
        service: *const c_char,
        hints: *const AddrInfo,
        res: *mut *mut AddrInfo,
    ) -> c_int;
    pub fn freeaddrinfo(ai: *mut AddrInfo);

    pub fn posix_spawn(
        pid: *mut c_int,
        path: *const c_char,
        actions: *const c_void,
        attr: *const c_void,
        argv: *const *const c_char,
        envp: *const *const c_char,
    ) -> c_int;
    pub fn posix_spawn_file_actions_init(actions: *mut FileActions) -> c_int;
    pub fn posix_spawn_file_actions_adddup2(
        actions: *mut FileActions,
        fd: c_int,
        to: c_int,
    ) -> c_int;
    pub fn posix_spawn_file_actions_destroy(actions: *mut FileActions) -> c_int;
    pub fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;

    pub static mut environ: *mut *mut c_char;
    pub fn getenv(name: *const c_char) -> *mut c_char;

    pub fn malloc(size: usize) -> *mut c_void;
    pub fn aligned_alloc(align: usize, size: usize) -> *mut c_void;
    pub fn realloc(ptr: *mut c_void, size: usize) -> *mut c_void;
    pub fn free(ptr: *mut c_void);

    pub fn exit(code: c_int) -> !;

    pub fn os_panic(text: *const u8, len: usize) -> !;
    pub fn os_debug_print(text: *const u8, len: usize) -> c_int;
}
