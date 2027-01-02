//! The safe types over [`ffi`](crate::ffi).

use core::ffi::{c_char, c_int, c_long, c_void, CStr};
use core::fmt;
use core::marker::PhantomData;
use falloc::FVec;

use crate::ffi;
use crate::pure::{c_string, no_memory, ExitStatus};

const EINTR: i32 = 4;
const EIO: i32 = 5;
const O_RDONLY: c_int = 0;
const O_WRONLY: c_int = 1;
const O_RDWR: c_int = 2;
const O_CREAT: c_int = 0x40;
const O_TRUNC: c_int = 0x200;
const O_CLOEXEC: c_int = 0o2000000;
const F_DUPFD_CLOEXEC: c_int = 1030;
const O_NONBLOCK: c_int = 0o4000;
const O_NOFOLLOW_ANY: c_int = 0x20000000;
const CLOCK_MONOTONIC: c_int = 1;
const RLIMIT_NOFILE: c_int = 7;
const S_IFMT: u32 = 0o170000;
const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;
const S_IFLNK: u32 = 0o120000;
const S_IFSOCK: u32 = 0o140000;
const SEEK_SET: c_int = 0;

/// A failed call: its `errno`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error(pub i32);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "errno {}", self.0)
    }
}

pub type Result<T> = core::result::Result<T, Error>;

pub(crate) fn errno() -> Error {
    // SAFETY: the calling thread's `errno`, which lives as long as the thread.
    Error(unsafe { *ffi::__errno_location() })
}

pub(crate) fn check(n: c_int) -> Result<c_int> {
    if n < 0 {
        Err(errno())
    } else {
        Ok(n)
    }
}

pub(crate) fn path(p: &[u8]) -> Result<FVec<u8>> {
    c_string(p).map_err(Error)
}

pub(crate) fn nomem(e: falloc::NoMemory) -> Error {
    Error(no_memory(e))
}

/// The program's arguments, its name first.
#[derive(Debug, Clone, Copy)]
pub struct Args {
    argv: &'static [*mut c_char],
}

impl Args {
    /// # Safety
    /// `argc` and `argv` as a C `main` is given them, living as long as the process.
    pub unsafe fn from_raw(argc: c_int, argv: *mut *mut c_char) -> Args {
        // SAFETY: as this function's contract says.
        let argv = unsafe { core::slice::from_raw_parts(argv, usize::try_from(argc).unwrap_or(0)) };
        Args { argv }
    }

    pub fn len(&self) -> usize {
        self.argv.len()
    }

    pub fn is_empty(&self) -> bool {
        self.argv.is_empty()
    }

    pub fn get(&self, i: usize) -> Option<&'static [u8]> {
        // SAFETY: a NUL-terminated string of `argv`, which lives as long as the process.
        self.argv
            .get(i)
            .map(|&p| unsafe { CStr::from_ptr(p) }.to_bytes())
    }

    pub fn iter(&self) -> impl Iterator<Item = &'static [u8]> + '_ {
        (0..self.len()).filter_map(|i| self.get(i))
    }
}

/// The value of the environment variable `name`, copied.
pub fn var(name: &[u8]) -> Result<Option<FVec<u8>>> {
    let name = path(name)?;
    // SAFETY: `name` is a NUL-terminated string.
    let at = unsafe { ffi::getenv(name.as_ptr().cast::<c_char>()) };
    if at.is_null() {
        return Ok(None);
    }
    // SAFETY: `getenv` answers a NUL-terminated string, read at once.
    let value = unsafe { CStr::from_ptr(at) }.to_bytes();
    let mut v = FVec::new();
    v.try_extend_from_slice(value).map_err(nomem)?;
    Ok(Some(v))
}

/// A descriptor of the program's one table, not closed by this type; one borrowed from a [`File`] or a [`Socket`] lives no longer than it.
#[derive(Debug, Clone, Copy)]
pub struct Stream<'a>(pub(crate) c_int, pub(crate) PhantomData<&'a ()>);

/// Descriptor 0.
pub fn stdin() -> Stream<'static> {
    inherited(0)
}

/// Descriptor 1.
pub fn stdout() -> Stream<'static> {
    inherited(1)
}

/// Descriptor 2.
pub fn stderr() -> Stream<'static> {
    inherited(2)
}

/// Descriptor `fd`, as the starter gave it ([`Child::spawn`]'s `give`).
pub fn inherited(fd: i32) -> Stream<'static> {
    Stream(fd, PhantomData)
}

impl Stream<'_> {
    /// The descriptor's number.
    pub fn number(&self) -> i32 {
        self.0
    }

    /// `read(2)`: 0 is the end of the input.
    pub fn read(&self, buf: &mut [u8]) -> Result<usize> {
        // SAFETY: `buf` is writable for its length.
        let n = unsafe { ffi::read(self.0, buf.as_mut_ptr().cast::<c_void>(), buf.len()) };
        usize::try_from(n).map_err(|_| errno())
    }

    /// `write(2)`.
    pub fn write(&self, bytes: &[u8]) -> Result<usize> {
        // SAFETY: `bytes` is readable for its length.
        let n = unsafe { ffi::write(self.0, bytes.as_ptr().cast::<c_void>(), bytes.len()) };
        usize::try_from(n).map_err(|_| errno())
    }

    /// `write(2)` until every byte is written (a call a signal interrupted is made again).
    pub fn write_all(&self, mut bytes: &[u8]) -> Result<()> {
        while !bytes.is_empty() {
            match self.write(bytes) {
                Ok(0) => return Err(Error(EIO)), // (nothing was taken, and nothing says why)
                Ok(n) => bytes = bytes.get(n..).unwrap_or(&[]),
                Err(Error(EINTR)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Read to the end of the input, appending to `out`. On a failure `out` holds what was read.
    pub fn read_to_end(&self, out: &mut FVec<u8>) -> Result<()> {
        let mut buf = [0u8; 1024];
        loop {
            match self.read(&mut buf) {
                Ok(0) => return Ok(()),
                Ok(n) => out
                    .try_extend_from_slice(buf.get(..n).unwrap_or(&[]))
                    .map_err(nomem)?,
                Err(Error(EINTR)) => {}
                Err(e) => return Err(e),
            }
        }
    }
}

impl fmt::Write for Stream<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.write_all(s.as_bytes()).map_err(|_| fmt::Error)
    }
}

/// A descriptor this value owns, closed when dropped.
#[derive(Debug)]
pub(crate) struct Owned(pub(crate) c_int);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: this value's own descriptor.
        unsafe { ffi::close(self.0) };
    }
}

/// An open file, close-on-exec: a child gets it only by being given it ([`Child::spawn`]). It reads and writes as a [`Stream`] does (`stream`).
#[derive(Debug)]
pub struct File(Owned);

impl File {
    fn open_with(name: &[u8], flags: c_int) -> Result<File> {
        let p = path(name)?;
        // SAFETY: `p` is a NUL-terminated string.
        let fd =
            check(unsafe { ffi::open(p.as_ptr().cast::<c_char>(), flags | O_CLOEXEC, 0o644) })?;
        Ok(File(Owned(fd)))
    }

    /// For reading.
    pub fn open(name: &[u8]) -> Result<File> {
        Self::open_with(name, O_RDONLY)
    }

    /// For writing: made if it is not there, emptied if it is.
    pub fn create(name: &[u8]) -> Result<File> {
        Self::open_with(name, O_WRONLY | O_CREAT | O_TRUNC)
    }

    /// For reading and writing a file that is there.
    pub fn open_rw(name: &[u8]) -> Result<File> {
        Self::open_with(name, O_RDWR)
    }

    pub fn stream(&self) -> Stream<'_> {
        Stream((self.0).0, PhantomData)
    }

    /// For reading, refusing a symbolic link **anywhere** in the path (`ELOOP`), and never waiting for the other end of a FIFO: a server's open of a file below
    /// a directory it serves, which a link cannot lead out of.
    pub fn open_confined(name: &[u8]) -> Result<File> {
        Self::open_with(name, O_RDONLY | O_NONBLOCK | O_NOFOLLOW_ANY)
    }

    /// `fstat(2)`.
    pub fn metadata(&self) -> Result<Metadata> {
        // SAFETY: an all-zero `struct stat` is valid, and there is room for one.
        let mut st: ffi::Stat = unsafe { core::mem::zeroed() };
        // SAFETY: as above.
        check(unsafe { ffi::fstat((self.0).0, &mut st) })?;
        Ok(Metadata::from(&st))
    }

    /// `pread(2)`: from offset `off`; 0 is the end of the file.
    pub fn read_at(&self, buf: &mut [u8], off: u64) -> Result<usize> {
        let off = c_long::try_from(off).map_err(|_| Error(crate::pure::EINVAL))?;
        // SAFETY: `buf` is writable for its length.
        let n = unsafe { ffi::pread((self.0).0, buf.as_mut_ptr().cast(), buf.len(), off) };
        usize::try_from(n).map_err(|_| errno())
    }

    /// Set the offset from the start.
    pub fn seek(&self, to: u64) -> Result<()> {
        let to = c_long::try_from(to).map_err(|_| Error(crate::pure::EINVAL))?;
        // SAFETY: a call on a number.
        if unsafe { ffi::lseek((self.0).0, to, SEEK_SET) } < 0 {
            return Err(errno());
        }
        Ok(())
    }
}

/// What `stat` says of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Metadata {
    /// The type and the permission bits (`st_mode`).
    pub mode: u32,
    pub size: u64,
}

impl Metadata {
    fn from(st: &ffi::Stat) -> Metadata {
        Metadata {
            mode: st.st_mode,
            size: u64::try_from(st.st_size).unwrap_or(0),
        }
    }

    pub fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }

    pub fn is_file(&self) -> bool {
        self.mode & S_IFMT == S_IFREG
    }

    pub fn is_link(&self) -> bool {
        self.mode & S_IFMT == S_IFLNK
    }

    pub fn is_socket(&self) -> bool {
        self.mode & S_IFMT == S_IFSOCK
    }
}

/// `lstat(2)`: a link is described itself.
pub fn symlink_metadata(name: &[u8]) -> Result<Metadata> {
    let p = path(name)?;
    // SAFETY: an all-zero `struct stat` is valid.
    let mut st: ffi::Stat = unsafe { core::mem::zeroed() };
    // SAFETY: `p` is a NUL-terminated string and there is room for the answer.
    check(unsafe { ffi::lstat(p.as_ptr().cast::<c_char>(), &mut st) })?;
    Ok(Metadata::from(&st))
}

/// `readlink(2)`: the target of the link.
pub fn read_link(name: &[u8]) -> Result<FVec<u8>> {
    let p = path(name)?;
    let mut buf = FVec::new();
    buf.try_resize(PATH_MAX, 0).map_err(nomem)?;
    // SAFETY: `p` is a NUL-terminated string, `buf` writable for its length.
    let n = unsafe {
        ffi::readlink(
            p.as_ptr().cast::<c_char>(),
            buf.as_mut_ptr().cast::<c_char>(),
            buf.len(),
        )
    };
    buf.truncate(usize::try_from(n).map_err(|_| errno())?);
    Ok(buf)
}

const PATH_MAX: usize = 4096;

/// A directory being read (`opendir`, `readdir`, `closedir`).
#[derive(Debug)]
pub struct Dir(core::ptr::NonNull<c_void>);

/// One entry of a [`Dir`]. `.` and `..` are not among them.
#[derive(Debug)]
pub struct DirEntry<'a> {
    pub name: &'a [u8],
    pub is_dir: bool,
    pub is_link: bool,
}

const DT_DIR: u8 = 4;
const DT_LNK: u8 = 10;

impl Dir {
    pub fn open(name: &[u8]) -> Result<Dir> {
        let p = path(name)?;
        // SAFETY: `p` is a NUL-terminated string.
        let d = unsafe { ffi::opendir(p.as_ptr().cast::<c_char>()) };
        core::ptr::NonNull::new(d).map(Dir).ok_or_else(errno)
    }

    /// The next entry; `None` at the end.
    pub fn next_entry(&mut self) -> Option<DirEntry<'_>> {
        loop {
            // SAFETY: this value's own open directory.
            let e = unsafe { ffi::readdir(self.0.as_ptr()).as_ref() }?;
            let n = e
                .d_name
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(e.d_name.len());
            let name = &e.d_name[..n];
            if name != b"." && name != b".." {
                return Some(DirEntry {
                    name,
                    is_dir: e.d_type == DT_DIR,
                    is_link: e.d_type == DT_LNK,
                });
            }
        }
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        // SAFETY: this value's own directory, closed once.
        unsafe { ffi::closedir(self.0.as_ptr()) };
    }
}

/// Sleep for `ms` milliseconds (`usleep`). A signal ends it early.
pub fn sleep_ms(ms: u32) {
    // SAFETY: a call on a number.
    unsafe { ffi::usleep(ms.saturating_mul(1000)) };
}

/// Milliseconds on the monotonic clock.
pub fn millis() -> u64 {
    let mut ts = ffi::Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: room for the time.
    unsafe { ffi::clock_gettime(CLOCK_MONOTONIC, &mut ts) };
    u64::try_from(ts.tv_sec).unwrap_or(0) * 1000
        + u64::try_from(ts.tv_nsec).unwrap_or(0) / 1_000_000
}

/// `setenv(name, value, 1)`.
pub fn set_var(name: &[u8], value: &[u8]) -> Result<()> {
    let (name, value) = (path(name)?, path(value)?);
    // SAFETY: two NUL-terminated strings, copied by the call.
    check(unsafe { ffi::setenv(name.as_ptr().cast(), value.as_ptr().cast(), 1) }).map(drop)
}

/// Raise the soft limit of the descriptor table to the hard one, as a server that holds many connections does.
pub fn raise_descriptor_limit() -> Result<()> {
    let mut lim = [0u64; 2];
    // SAFETY: room for the two limits.
    check(unsafe { ffi::getrlimit(RLIMIT_NOFILE, &mut lim) })?;
    lim[0] = lim[1];
    // SAFETY: the two limits.
    check(unsafe { ffi::setrlimit(RLIMIT_NOFILE, &lim) }).map(drop)
}

/// `unlink(2)`.
pub fn remove_file(name: &[u8]) -> Result<()> {
    let p = path(name)?;
    // SAFETY: `p` is a NUL-terminated string.
    check(unsafe { ffi::unlink(p.as_ptr().cast::<c_char>()) }).map(drop)
}

/// A program this one started.
#[derive(Debug)]
pub struct Child {
    pid: c_int,
}

impl Child {
    /// `posix_spawn(path, args, env)`: `args` from the program's name on; `env` of `None` is this program's environment. The child gets descriptors 0 to 2,
    /// the working directory, and each descriptor of `give` at the number beside it (`inherited(number)` there). Nothing else that this crate opened.
    pub fn spawn(
        name: &[u8],
        args: &[&[u8]],
        env: Option<&[&[u8]]>,
        give: &[(Stream<'_>, i32)],
    ) -> Result<Child> {
        let name = path(name)?;
        let args = Strings::new(args)?;
        let env = env.map(Strings::new).transpose()?;
        let actions = Actions::new(give)?;
        let mut pid = 0;
        // SAFETY: NUL-terminated strings and NULL-terminated arrays of them, which live over the call; `environ` is the library's own.
        let failed = unsafe {
            let own = core::ptr::addr_of!(ffi::environ).read();
            let envp = env
                .as_ref()
                .map_or(own.cast_const().cast(), Strings::as_ptr);
            let actions = core::ptr::addr_of!(actions.made).cast::<c_void>();
            ffi::posix_spawn(
                &mut pid,
                name.as_ptr().cast(),
                actions,
                core::ptr::null(),
                args.as_ptr(),
                envp,
            )
        };
        if failed != 0 {
            return Err(Error(failed));
        }
        Ok(Child { pid })
    }

    pub fn id(&self) -> i32 {
        self.pid
    }

    /// Wait for the child to end.
    pub fn wait(self) -> Result<ExitStatus> {
        let mut status = 0;
        loop {
            // SAFETY: room for the status.
            match check(unsafe { ffi::waitpid(self.pid, &mut status, 0) }) {
                Ok(_) => return Ok(ExitStatus(status)),
                Err(Error(EINTR)) => {}
                Err(e) => return Err(e),
            }
        }
    }
}

/// The file actions of a start, freed when dropped, and the descriptors they copy from.
struct Actions {
    made: ffi::FileActions,
    /// Copies of the sources that an earlier action's target would have overwritten; close-on-exec, so the child does not get them.
    _moved: FVec<Owned>,
}

impl Actions {
    /// The actions that put each descriptor of `give` at its number. They run one after another on one table, so a source that is an earlier target is
    /// copied out of the way first, above every target.
    fn new(give: &[(Stream<'_>, i32)]) -> Result<Actions> {
        let above = give.iter().map(|&(_, to)| to).max().unwrap_or(0).max(2);
        let above = usize::try_from(above).unwrap_or(0) + 1;
        let mut moved = FVec::try_with_capacity(give.len()).map_err(nomem)?;
        let mut made = ffi::FileActions {
            actions: core::ptr::null_mut(),
        };
        // SAFETY: room for one `posix_spawn_file_actions_t`.
        let failed = unsafe { ffi::posix_spawn_file_actions_init(&mut made) };
        if failed != 0 {
            return Err(Error(failed));
        }
        let mut actions = Actions {
            made,
            _moved: FVec::new(),
        };
        for (i, &(Stream(mut fd, _), to)) in give.iter().enumerate() {
            if give.iter().take(i).any(|&(_, earlier)| earlier == fd) {
                // SAFETY: a call on numbers.
                fd = check(unsafe { ffi::fcntl(fd, F_DUPFD_CLOEXEC, above) })?;
                moved.try_push(Owned(fd)).map_err(nomem)?;
            }
            // SAFETY: the actions made above.
            let failed =
                unsafe { ffi::posix_spawn_file_actions_adddup2(&mut actions.made, fd, to) };
            if failed != 0 {
                return Err(Error(failed));
            }
        }
        actions._moved = moved;
        Ok(actions)
    }
}

impl Drop for Actions {
    fn drop(&mut self) {
        // SAFETY: the actions `init` made, destroyed once.
        unsafe { ffi::posix_spawn_file_actions_destroy(&mut self.made) };
    }
}

/// A `char *const []`: the strings and the NULL-terminated array of their addresses.
struct Strings {
    _strings: FVec<FVec<u8>>,
    at: FVec<*const c_char>,
}

impl Strings {
    fn new(from: &[&[u8]]) -> Result<Strings> {
        let mut strings = FVec::try_with_capacity(from.len()).map_err(nomem)?;
        let mut at = FVec::try_with_capacity(from.len() + 1).map_err(nomem)?;
        for s in from {
            let s = path(s)?;
            // (the bytes are on the heap: they stay where they are when `s` moves)
            at.try_push(s.as_ptr().cast::<c_char>()).map_err(nomem)?;
            strings.try_push(s).map_err(nomem)?;
        }
        at.try_push(core::ptr::null()).map_err(nomem)?;
        Ok(Strings {
            _strings: strings,
            at,
        })
    }

    fn as_ptr(&self) -> *const *const c_char {
        self.at.as_ptr()
    }
}

/// `exit(3)`: the `atexit` handlers run and the streams are flushed.
pub fn exit(code: i32) -> ! {
    // SAFETY: the C call.
    unsafe { ffi::exit(code) }
}

/// A line on the kernel's debug output, for a program that was given the debug resource.
pub fn debug_print(text: &str) -> Result<()> {
    // SAFETY: `text` is readable for its length.
    match unsafe { ffi::os_debug_print(text.as_ptr(), text.len()) } {
        0 => Ok(()),
        _ => Err(Error(EIO)),
    }
}
