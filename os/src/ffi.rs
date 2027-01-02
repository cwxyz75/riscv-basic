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

/// `struct timespec`.
#[repr(C)]
pub struct Timespec {
    pub tv_sec: i64,
    pub tv_nsec: i64,
}

/// `struct stat` (`<sys/stat.h>`).
#[repr(C)]
pub struct Stat {
    pub st_dev: u64,
    pub st_ino: u64,
    pub st_mode: u32,
    pub st_nlink: u32,
    pub st_uid: u32,
    pub st_gid: u32,
    pub st_rdev: u64,
    pub st_size: i64,
    pub st_blksize: i64,
    pub st_blocks: i64,
    pub st_atim: Timespec,
    pub st_mtim: Timespec,
    pub st_ctim: Timespec,
}

/// `struct dirent` (`<dirent.h>`).
#[repr(C)]
pub struct Dirent {
    pub d_ino: u64,
    pub d_off: i64,
    pub d_reclen: u16,
    pub d_type: u8,
    pub d_name: [u8; 256],
}

/// `struct pollfd` (`<poll.h>`).
#[repr(C)]
pub struct PollFd {
    pub fd: c_int,
    pub events: i16,
    pub revents: i16,
}

/// `struct epoll_event` (`<sys/epoll.h>`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct EpollEvent {
    pub events: u32,
    pub data: u64,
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

    pub fn pread(fd: c_int, buf: *mut c_void, n: usize, off: c_long) -> isize;
    pub fn lstat(path: *const c_char, out: *mut Stat) -> c_int;
    pub fn fstat(fd: c_int, out: *mut Stat) -> c_int;
    pub fn readlink(path: *const c_char, buf: *mut c_char, size: usize) -> isize;
    pub fn opendir(path: *const c_char) -> *mut c_void;
    pub fn readdir(d: *mut c_void) -> *mut Dirent;
    pub fn closedir(d: *mut c_void) -> c_int;

    pub fn bind(fd: c_int, addr: *const c_void, len: u32) -> c_int;
    pub fn listen(fd: c_int, backlog: c_int) -> c_int;
    pub fn accept4(fd: c_int, addr: *mut c_void, len: *mut u32, flags: c_int) -> c_int;
    pub fn getsockname(fd: c_int, addr: *mut c_void, len: *mut u32) -> c_int;
    pub fn shutdown(fd: c_int, how: c_int) -> c_int;
    pub fn setsockopt(fd: c_int, level: c_int, name: c_int, val: *const c_void, len: u32) -> c_int;
    pub fn send(fd: c_int, buf: *const c_void, n: usize, flags: c_int) -> isize;
    pub fn recvfrom(
        fd: c_int,
        buf: *mut c_void,
        n: usize,
        flags: c_int,
        from: *mut c_void,
        fromlen: *mut u32,
    ) -> isize;
    pub fn sendto(
        fd: c_int,
        buf: *const c_void,
        n: usize,
        flags: c_int,
        to: *const c_void,
        tolen: u32,
    ) -> isize;
    pub fn poll(fds: *mut PollFd, nfds: u64, timeout_ms: c_int) -> c_int;
    pub fn epoll_create1(flags: c_int) -> c_int;
    pub fn epoll_ctl(epfd: c_int, op: c_int, fd: c_int, event: *mut EpollEvent) -> c_int;
    pub fn epoll_wait(
        epfd: c_int,
        events: *mut EpollEvent,
        maxevents: c_int,
        timeout_ms: c_int,
    ) -> c_int;

    pub fn usleep(us: u32) -> c_int;
    pub fn clock_gettime(clock: c_int, ts: *mut Timespec) -> c_int;
    pub fn getrlimit(resource: c_int, rlim: *mut [u64; 2]) -> c_int;
    pub fn setrlimit(resource: c_int, rlim: *const [u64; 2]) -> c_int;
    pub fn setenv(name: *const c_char, value: *const c_char, overwrite: c_int) -> c_int;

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
