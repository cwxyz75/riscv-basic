//! What a program written in Rust uses of the library (OT2; the native commands in `init/src/bin/`): safe forms of the descriptor and path calls, over the one
//! descriptor table and working directory, and the startup message the library read. Such a program starts as a C program does ([`crate::run_main`]) and names
//! its body `main`. Every call here is the C call of the same name, so signals, cancellation and `SIGPIPE` are what they are for a C program. A failed call is
//! its `errno`.

use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_void};
use core::sync::atomic::{AtomicPtr, Ordering};
use rt::startup::Env;

use crate::fd;
pub use crate::fd::DirEntryInfo;

static ENV: AtomicPtr<Env> = AtomicPtr::new(core::ptr::null_mut());

/// Start-up (`run_main`): keep the startup message for [`env`].
pub(crate) fn keep(env: &'static Env) {
    ENV.store(core::ptr::from_ref(env).cast_mut(), Ordering::Release);
}

/// The startup message, for the arguments, the environment and the service handles a program is given by role or by name (`/svc`). The standard streams and
/// the working directory are **not** to be taken from it: they are descriptors 0 to 2 and [`cwd`]. `None` before `run_main` has read it.
pub fn env() -> Option<&'static Env> {
    let p = ENV.load(Ordering::Acquire);
    // SAFETY: null, or the message `run_main` leaked, which nothing changes after [`keep`].
    unsafe { p.as_ref() }
}

fn errno() -> c_int {
    crate::errno::get()
}

fn c_path(path: &[u8]) -> Result<Vec<u8>, c_int> {
    // (a path with a NUL in it names nothing a C call can ask for)
    if path.contains(&0) {
        return Err(crate::errno::EINVAL);
    }
    let mut v = Vec::new();
    v.try_reserve_exact(path.len() + 1)
        .map_err(|_| crate::errno::ENOMEM)?;
    v.extend_from_slice(path);
    v.push(0);
    Ok(v)
}

/// `read(2)`: 0 is the end of the input (on the terminal, `^D`).
pub fn read(fd: c_int, buf: &mut [u8]) -> Result<usize, c_int> {
    // SAFETY: `buf` is writable for its length.
    let n = unsafe { fd::read(fd, buf.as_mut_ptr().cast::<c_void>(), buf.len()) };
    usize::try_from(n).map_err(|_| errno())
}

/// `isatty(3)`: whether descriptor `fd`'s description is the terminal.
pub fn isatty(fd: c_int) -> bool {
    crate::fd::isatty(fd) != 0
}

/// `write(2)` until every byte of `bytes` is written.
pub fn write_all(fd: c_int, mut bytes: &[u8]) -> Result<(), c_int> {
    while !bytes.is_empty() {
        // SAFETY: `bytes` is readable for its length.
        let n = unsafe { fd::write(fd, bytes.as_ptr().cast::<c_void>(), bytes.len()) };
        match usize::try_from(n) {
            Ok(0) => return Err(5), // EIO: nothing was taken, and nothing says why
            Ok(n) => bytes = bytes.get(n..).unwrap_or(&[]),
            Err(_) => return Err(errno()),
        }
    }
    Ok(())
}

/// A file open for reading, closed when dropped.
pub struct File(c_int);

impl File {
    /// `open(path, O_RDONLY)`.
    pub fn open(path: &[u8]) -> Result<File, c_int> {
        let p = c_path(path)?;
        // SAFETY: `p` is a NUL-terminated string.
        let n = unsafe { fd::open(p.as_ptr().cast::<c_char>(), fd::O_RDONLY, 0) };
        if n < 0 {
            return Err(errno());
        }
        Ok(File(n))
    }

    pub fn read(&self, buf: &mut [u8]) -> Result<usize, c_int> {
        read(self.0, buf)
    }
}

impl Drop for File {
    fn drop(&mut self) {
        fd::close(self.0);
    }
}

/// The entries of a directory (`opendir`).
pub fn read_dir(path: &[u8]) -> Result<Vec<DirEntryInfo>, c_int> {
    // (`open("")` is ENOENT)
    if path.is_empty() {
        return Err(2);
    }
    // (an entry of the library, as `opendir` is: the calls below take its locks)
    let _entry = crate::sig::enter();
    fd::dir_entries(path)
}

/// What `lstat` says that a listing shows: the type and permission bits, and the size.
pub fn lstat(path: &[u8]) -> Result<(u32, u64), c_int> {
    let p = c_path(path)?;
    let mut st = core::mem::MaybeUninit::<fd::Stat>::zeroed();
    // SAFETY: `p` is a NUL-terminated string and `st` is room for one `struct stat`.
    if unsafe { fd::lstat(p.as_ptr().cast::<c_char>(), st.as_mut_ptr()) } != 0 {
        return Err(errno());
    }
    // SAFETY: zeroed is a value of the struct of integers, and `lstat` filled it.
    let st = unsafe { st.assume_init() };
    Ok((st.st_mode, st.st_size.max(0) as u64))
}

/// `readlink`: the text of the link at `path`.
pub fn readlink(path: &[u8]) -> Result<Vec<u8>, c_int> {
    let p = c_path(path)?;
    let mut buf = alloc::vec![0u8; pathres::PATH_MAX];
    // SAFETY: `p` is a NUL-terminated string and `buf` is writable for its length.
    let n = unsafe {
        fd::readlink(
            p.as_ptr().cast::<c_char>(),
            buf.as_mut_ptr().cast::<c_char>(),
            buf.len(),
        )
    };
    let n = usize::try_from(n).map_err(|_| errno())?;
    buf.truncate(n);
    Ok(buf)
}

/// The connection of the working directory, which stays the library's (a program that speaks the file protocol itself uses it and never closes it). `None`:
/// the program has none.
pub fn cwd() -> Option<u64> {
    let _entry = crate::sig::enter();
    fd::cwd_handle()
}

/// The working directory's path from the root, if the program has one: with [`cwd`], what a program that starts another by the spawn protocol itself puts in the bundle.
pub fn cwd_path() -> Option<Vec<u8>> {
    let _entry = crate::sig::enter();
    fd::cwd_path()
}

/// The kernel socket behind descriptor `fd`, if it is a pipe's end or the terminal; it stays the library's (a program that waits on it itself, or hands on
/// a duplicate).
pub fn socket_handle(fd: c_int) -> Option<u64> {
    let _entry = crate::sig::enter();
    fd::stream_handle(fd)
}
