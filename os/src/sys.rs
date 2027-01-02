//! The safe types over [`ffi`](crate::ffi).

use core::ffi::{c_char, c_int, c_long, c_void, CStr};
use core::fmt;
use core::marker::PhantomData;
use falloc::FVec;

use crate::ffi;
use crate::pure::{c_string, no_memory, port_string, ExitStatus};

const EINTR: i32 = 4;
const EIO: i32 = 5;
const O_RDONLY: c_int = 0;
const O_WRONLY: c_int = 1;
const O_RDWR: c_int = 2;
const O_CREAT: c_int = 0x40;
const O_TRUNC: c_int = 0x200;
const O_CLOEXEC: c_int = 0o2000000;
const SOCK_CLOEXEC: c_int = 0o2000000;
const F_DUPFD_CLOEXEC: c_int = 1030;
const EAGAIN: i32 = 11;
const ENOMEM: i32 = 12;
const EAI_AGAIN: c_int = -3;
const EAI_MEMORY: c_int = -10;
const EAI_SYSTEM: c_int = -11;
const SEEK_SET: c_int = 0;
const AF_UNIX: c_int = 1;
const SOCK_STREAM: c_int = 1;

/// A failed call: its `errno`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error(pub i32);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "errno {}", self.0)
    }
}

pub type Result<T> = core::result::Result<T, Error>;

fn errno() -> Error {
    // SAFETY: the calling thread's `errno`, which lives as long as the thread.
    Error(unsafe { *ffi::__errno_location() })
}

fn check(n: c_int) -> Result<c_int> {
    if n < 0 {
        Err(errno())
    } else {
        Ok(n)
    }
}

fn path(p: &[u8]) -> Result<FVec<u8>> {
    c_string(p).map_err(Error)
}

fn nomem(e: falloc::NoMemory) -> Error {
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
pub struct Stream<'a>(c_int, PhantomData<&'a ()>);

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
struct Owned(c_int);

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

/// `unlink(2)`.
pub fn remove_file(name: &[u8]) -> Result<()> {
    let p = path(name)?;
    // SAFETY: `p` is a NUL-terminated string.
    check(unsafe { ffi::unlink(p.as_ptr().cast::<c_char>()) }).map(drop)
}

/// A stream socket, close-on-exec as a [`File`] is.
#[derive(Debug)]
pub struct Socket(Owned);

impl Socket {
    /// Two connected sockets (`socketpair`, `AF_UNIX`).
    pub fn pair() -> Result<(Socket, Socket)> {
        let mut fds = [0 as c_int; 2];
        // SAFETY: room for the two numbers.
        check(unsafe {
            ffi::socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, fds.as_mut_ptr())
        })?;
        Ok((Socket(Owned(fds[0])), Socket(Owned(fds[1]))))
    }

    /// Resolve `host` and connect to `port` over TCP: the first address that takes the connection. A name that does not resolve is `EINVAL` (`EAGAIN`,
    /// `ENOMEM` or the resolver's `errno` where that is why).
    pub fn connect(host: &[u8], port: u16) -> Result<Socket> {
        let host = path(host)?;
        let service = port_string(port);
        let hints = ffi::AddrInfo {
            ai_flags: 0,
            ai_family: 0,
            ai_socktype: SOCK_STREAM,
            ai_protocol: 0,
            ai_addrlen: 0,
            ai_addr: core::ptr::null_mut(),
            ai_canonname: core::ptr::null_mut(),
            ai_next: core::ptr::null_mut(),
        };
        let mut list: *mut ffi::AddrInfo = core::ptr::null_mut();
        // SAFETY: NUL-terminated strings, hints and room for the list.
        let failed = unsafe {
            ffi::getaddrinfo(
                host.as_ptr().cast(),
                service.as_ptr().cast(),
                &hints,
                &mut list,
            )
        };
        match failed {
            0 => {}
            EAI_AGAIN => return Err(Error(EAGAIN)),
            EAI_MEMORY => return Err(Error(ENOMEM)),
            EAI_SYSTEM => return Err(errno()),
            _ => return Err(Error(crate::pure::EINVAL)),
        }
        let mut result = Err(Error(crate::pure::EINVAL));
        let mut at = list;
        // SAFETY: the list `getaddrinfo` made, until it is freed below.
        while let Some(a) = unsafe { at.as_ref() } {
            // SAFETY: a call on numbers.
            result = check(unsafe {
                ffi::socket(a.ai_family, a.ai_socktype | SOCK_CLOEXEC, a.ai_protocol)
            })
            .and_then(|fd| {
                let s = Socket(Owned(fd));
                // SAFETY: the entry's address, of the entry's length.
                check(unsafe { ffi::connect(fd, a.ai_addr, a.ai_addrlen) })?;
                Ok(s)
            });
            if result.is_ok() {
                break;
            }
            at = a.ai_next;
        }
        // SAFETY: the list, freed once.
        unsafe { ffi::freeaddrinfo(list) };
        result
    }

    /// What reads and writes the socket.
    pub fn stream(&self) -> Stream<'_> {
        Stream((self.0).0, PhantomData)
    }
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
