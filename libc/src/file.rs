//! `FILE`: buffered streams over the fd layer (S7c-3). `stdin`, `stdout` and `stderr` are static;
//! `fopen` makes heap `FILE`s. Buffering is the C default: standard output is line buffered on a
//! terminal and fully buffered otherwise, standard error is unbuffered, files are fully buffered.
//! Every open stream is flushed at `exit`.

use crate::errno;
use crate::fd;
use crate::sync::Mutex;
use crate::thread::StreamLock;
use core::ffi::{c_char, c_int, c_long, c_void};
use core::sync::atomic::AtomicBool;

mod lock;
use lock::lock_of;
pub(crate) use lock::{leave_holds, leave_queue, materialize, Hold};

pub const BUFSIZ: usize = 4096;
const EOF: c_int = -1;

const F_EOF: u32 = 1;
const F_ERR: u32 = 2;
const F_READ: u32 = 4;
const F_WRITE: u32 = 8;
/// Buffering: 0 full, 1 line, 2 none (stored in bits 4-5).
const MODE_SHIFT: u32 = 4;
const MODE_MASK: u32 = 3 << MODE_SHIFT;
const F_HEAP: u32 = 64;

#[repr(C)]
pub struct File {
    fd: c_int,
    flags: u32,
    buf: *mut u8,
    cap: usize,
    /// Read side: bytes `rpos..rlen` of `buf` are unread. Write side: `buf[..wlen]` is unwritten.
    rpos: usize,
    rlen: usize,
    wlen: usize,
    ungot: c_int,
    /// The open-stream list (heap streams only; null for the static ones).
    prev: *mut File,
    next: *mut File,
    /// The shell's pid when `popen` made this stream, else 0.
    pub(crate) popen_pid: c_int,
    /// Which opening of this record this is (heap streams, from 1, never twice); 0 once closed, and for the static ones. A record is never
    /// given back to the heap, only to [`OpenList::free`]: whoever holds a pointer and a number can tell whether the stream is still there.
    seq: u64,
    /// Over every field but `prev` and `next` (see [`lock`]). An opening that takes a closed record does not write it.
    lock: StreamLock,
    /// The holder waits for input: a hint for the walk of `exit`, read with no lock.
    reading: AtomicBool,
    /// How many of the holder's takes are `flockfile`'s, which no record of a call names.
    flocked: u32,
    /// The `flockfile` takes a handler made over its thread's input wait, which lifted the mark: the holder's.
    lifted: u32,
    /// Closed, and held still (`fclose` from a handler over a call of this stream): the last take given back retires the record.
    dead: bool,
}

impl File {
    const fn std(fd: c_int, flags: u32) -> File {
        File {
            fd,
            flags,
            buf: core::ptr::null_mut(),
            cap: 0,
            rpos: 0,
            rlen: 0,
            wlen: 0,
            ungot: -1,
            prev: core::ptr::null_mut(),
            next: core::ptr::null_mut(),
            popen_pid: 0,
            seq: 0,
            lock: StreamLock::new(),
            reading: AtomicBool::new(false),
            flocked: 0,
            lifted: 0,
            dead: false,
        }
    }

    // (the rest take a pointer: a `&mut File` would claim the lock's word too, which other threads change at any time)

    unsafe fn mode(f: *mut File) -> u32 {
        ((*f).flags & MODE_MASK) >> MODE_SHIFT
    }

    unsafe fn set_mode(f: *mut File, m: u32) {
        (*f).flags = ((*f).flags & !MODE_MASK) | (m << MODE_SHIFT);
    }

    /// Make sure there is a buffer (allocated on first use).
    unsafe fn ensure_buf(f: *mut File) -> bool {
        if (*f).buf.is_null() {
            let p = crate::stdlib::malloc(BUFSIZ) as *mut u8;
            if p.is_null() {
                return false;
            }
            (*f).buf = p;
            (*f).cap = BUFSIZ;
        }
        true
    }

    unsafe fn discard_read_ahead(f: *mut File) {
        let unread = ((*f).rlen - (*f).rpos) as c_long + c_long::from((*f).ungot >= 0);
        (*f).rpos = 0;
        (*f).rlen = 0;
        (*f).ungot = -1;
        if unread > 0 {
            // (a server's call, bounded: no handler sees the stream between it and the buffer)
            held(|| fd::lseek((*f).fd, -unread, fd::SEEK_CUR));
        }
    }

    /// The next byte, if all that [`getc_in`] would do is take it from the buffer.
    #[inline(always)]
    unsafe fn take_buffered(f: *mut File) -> Option<c_int> {
        if (*f).ungot >= 0 || (*f).wlen != 0 || (*f).rpos >= (*f).rlen {
            return None;
        }
        // SAFETY: `rpos < rlen <= cap`.
        let c = unsafe { *(*f).buf.add((*f).rpos) };
        (*f).rpos += 1;
        Some(c_int::from(c))
    }

    /// Put `c` in the buffer, if that is all [`put`] would do with it: the stream is writing already, the buffer is not filled by it, and
    /// its buffering asks for no write. `None`: nothing was done.
    #[inline(always)]
    unsafe fn put_buffered(f: *mut File, c: u8) -> Option<c_int> {
        let mode = File::mode(f);
        // (`wlen != 0`: there is a buffer and the stream may be written; the rest is what `put` looks at before it copies)
        if (*f).wlen == 0
            || (*f).wlen + 1 >= (*f).cap
            || (*f).ungot >= 0
            || (*f).rlen > (*f).rpos
            || mode == 2
            || (mode == 1 && c == b'\n')
        {
            return None;
        }
        // SAFETY: `wlen + 1 < cap`.
        unsafe { *(*f).buf.add((*f).wlen) = c };
        (*f).wlen += 1;
        Some(c_int::from(c))
    }
}

/// Whether `f` is a stream `fopen` made that has been closed.
unsafe fn closed(f: *mut File) -> bool {
    (*f).flags & F_HEAP != 0 && (*f).seq == 0
}

/// Run `f` with no handler run inside it: a bounded server call in the middle of a stream call.
fn held<R>(f: impl FnOnce() -> R) -> R {
    crate::sync::taken();
    let r = f();
    crate::sync::given();
    r
}

/// The stream of record `f` whose number is `seq`, for [`stdiocore`]'s loops. Every look at the record is made anew: a handler run in a
/// wait may have changed anything of it.
struct Io {
    f: *mut File,
    seq: u64,
    /// The stream writes through its buffer (an unbuffered one has none to ask for).
    buffered: bool,
    /// The last step was a fill: a wait that follows it is for input.
    input: bool,
    fd: fd::step::State,
}

impl Io {
    /// # Safety
    /// `f` is a static stream or a record [`adopt`] made.
    unsafe fn new(f: *mut File) -> Io {
        Io {
            f,
            seq: (*f).seq,
            buffered: File::mode(f) != 2,
            input: false,
            fd: Default::default(),
        }
    }
}

const EBADF: c_int = 9;
const EINTR: c_int = 4;
const EAGAIN: c_int = 11;
const EPIPE: c_int = 32;
const ENOMEM: c_int = 12;

impl stdiocore::Stream for Io {
    type Wait = fd::step::Wait;
    type Error = c_int;

    fn buf(&mut self) -> Option<stdiocore::Buf<'_>> {
        // SAFETY: a record is never freed; `buf` has `cap` bytes; no handler runs while the borrow lives.
        unsafe {
            let f = self.f;
            if (*f).seq != self.seq || (self.buffered && !File::ensure_buf(f)) {
                return None;
            }
            let data: &mut [u8] = if (*f).buf.is_null() {
                &mut []
            } else {
                core::slice::from_raw_parts_mut((*f).buf, (*f).cap)
            };
            Some(stdiocore::Buf {
                data,
                rpos: &mut (*f).rpos,
                rlen: &mut (*f).rlen,
                wlen: &mut (*f).wlen,
            })
        }
    }

    fn prepare(&mut self, write: bool) -> Result<(), c_int> {
        // SAFETY: as `buf`.
        fd::step::prepare(unsafe { (*self.f).fd }, write, &mut self.fd)
    }

    fn step(&mut self, op: stdiocore::Op<'_>) -> stdiocore::Step<fd::step::Wait, c_int> {
        self.input = matches!(op, stdiocore::Op::Fill);
        // SAFETY: as `buf`; the caller looked at it just now, and nothing has run since.
        unsafe {
            let f = self.f;
            let (write, data, len) = match op {
                stdiocore::Op::Buffered(n) => (true, (*f).buf, n),
                stdiocore::Op::Write(d) => (true, d.as_ptr() as *mut u8, d.len()),
                stdiocore::Op::Fill => (false, (*f).buf, (*f).cap),
            };
            fd::step::transfer((*f).fd, write, data, len, &mut self.fd)
        }
    }

    fn wait(&mut self, on: fd::step::Wait) -> Result<(), c_int> {
        let mut rec = Hold::new();
        // SAFETY: the stream of this call, inside its entry; the mark is taken back before the call goes on.
        let _mark = unsafe {
            if self.input {
                rec.input_wait(self.f)
            } else {
                None
            }
        };
        fd::step::wait(on, &mut self.fd)
    }

    fn keeps(e: &c_int) -> bool {
        *e == EINTR || *e == EAGAIN
    }

    fn closed() -> c_int {
        EBADF
    }
}

/// A stream call failed with `e`.
///
/// # Safety
/// `f` is a static stream or a record.
unsafe fn broke(f: *mut File, seq: u64, e: c_int) {
    if (*f).seq == seq {
        (*f).flags |= F_ERR;
    }
    errno::set(e);
    if e == EPIPE {
        // (the record is as the write left it: a handler may leave from here)
        crate::sig::sigpipe();
        errno::set(e);
    }
}

/// Write out the pending output.
///
/// # Safety
/// `f` is a static stream or a record, inside an entry.
unsafe fn flush(f: *mut File) -> bool {
    if (*f).wlen == 0 {
        return true;
    }
    let mut io = Io::new(f);
    match stdiocore::flush(&mut io) {
        Ok(()) => true,
        Err(e) => {
            broke(f, io.seq, e);
            false
        }
    }
}

/// [`flush`], and what a handler's calls add while it waits: nothing is left behind unless a write fails.
///
/// # Safety
/// As [`flush`].
unsafe fn drain(f: *mut File) {
    let mut io = Io::new(f);
    if let Err(e) = stdiocore::drain(&mut io) {
        broke(f, io.seq, e);
    }
}

/// Put `data` in the stream: how many bytes it took (written, or in its buffer to be).
///
/// # Safety
/// As [`flush`].
unsafe fn put(f: *mut File, data: &[u8]) -> usize {
    let mut rec = Hold::new();
    // (dropped, and so written out, as this returns: a handler's `*_unlocked` write over its thread's input wait)
    let _over = rec.over_wait(f);
    if (*f).flags & F_READ != 0 && (*f).flags & F_WRITE == 0 {
        errno::set(EBADF);
        (*f).flags |= F_ERR;
        return 0;
    }
    // switching from reading to writing: drop the read-ahead, and move the fd offset back
    if (*f).rlen > (*f).rpos || (*f).ungot >= 0 {
        File::discard_read_ahead(f);
    }
    let mode = File::mode(f);
    if mode != 2 && !File::ensure_buf(f) {
        errno::set(ENOMEM);
        (*f).flags |= F_ERR;
        return 0;
    }
    let mut io = Io::new(f);
    let (taken, e) = if mode == 2 {
        // unbuffered
        stdiocore::write(&mut io, data)
    } else {
        stdiocore::put(&mut io, data, mode == 1 && data.contains(&b'\n'))
    };
    if let Some(e) = e {
        broke(f, io.seq, e);
    }
    taken
}

/// Whether `put` took all of `data`.
///
/// # Safety
/// As [`flush`].
unsafe fn put_all(f: *mut File, data: &[u8]) -> bool {
    put(f, data) == data.len()
}

/// A whole call's bytes into the buffer, if the program has had one thread only and that is all the call would do: nothing is written, so
/// nothing waits, no handler runs inside, and there is nothing to record. `false`: nothing was done.
///
/// # Safety
/// `f` is a live stream; inside an entry (which keeps a handler from making a second thread here).
unsafe fn alone_buffered(f: *mut File, data: &[u8], newline: bool) -> bool {
    if crate::thread::threaded() {
        return false;
    }
    let mode = File::mode(f);
    let total = data.len() + usize::from(newline);
    // (as `put_buffered`; `total < cap - wlen`, or `put` would write)
    if (*f).wlen == 0
        || total >= (*f).cap - (*f).wlen
        || (*f).ungot >= 0
        || (*f).rlen > (*f).rpos
        || mode == 2
        || (mode == 1 && (newline || data.contains(&b'\n')))
    {
        return false;
    }
    // SAFETY: `wlen + total < cap`.
    unsafe {
        let at = (*f).buf.add((*f).wlen);
        core::ptr::copy_nonoverlapping(data.as_ptr(), at, data.len());
        if newline {
            *at.add(data.len()) = b'\n';
        }
    }
    (*f).wlen += total;
    true
}

/// Standard output is written out before standard input is read from a terminal, so that a prompt is seen. Only if nobody has it: this waits
/// for no stream.
unsafe fn flush_prompt() {
    let out = std_stream(1);
    if core::ptr::read_volatile(core::ptr::addr_of!((*out).wlen)) == 0
        || !fd::is_tty((*std_stream(0)).fd)
    {
        return;
    }
    let mut rec = Hold::new();
    if let Ok(_held) = rec.try_take(out) {
        flush(out);
    };
}

/// The next byte, or EOF.
///
/// # Safety
/// As [`flush`].
unsafe fn getc_in(f: *mut File) -> c_int {
    // (first: a handler run in that write may use this stream)
    if f == std_stream(0) && (*f).ungot < 0 && (*f).rpos >= (*f).rlen {
        flush_prompt();
    }
    if (*f).ungot >= 0 {
        let c = (*f).ungot;
        (*f).ungot = -1;
        return c;
    }
    if (*f).flags & F_WRITE != 0 && (*f).flags & F_READ == 0 {
        errno::set(EBADF);
        (*f).flags |= F_ERR;
        return EOF;
    }
    if (*f).wlen != 0 || (*f).rpos >= (*f).rlen {
        if !File::ensure_buf(f) {
            errno::set(ENOMEM);
            (*f).flags |= F_ERR;
            return EOF;
        }
        let mut io = Io::new(f);
        // (a terminal line or a pipe returns what there is: no wait for a full buffer)
        match stdiocore::fill(&mut io) {
            Ok(true) => {}
            Ok(false) => {
                (*f).flags |= F_EOF;
                return EOF;
            }
            Err(e) => {
                broke(f, io.seq, e);
                return EOF;
            }
        }
    }
    // SAFETY: `rpos < rlen <= cap`.
    let c = *(*f).buf.add((*f).rpos);
    (*f).rpos += 1;
    c_int::from(c)
}

/// `fscanf`'s reader: scan the buffered input (reading more when a number or word may continue past the end), and leave the unconsumed bytes
/// in the stream. A token that runs on past what the format takes is read from the stream and cannot all be given back (the buffer and one
/// pushed-back byte hold what is left), so reading several fields from one very long word loses its tail.
///
/// # Safety
/// As [`flush`].
pub(crate) unsafe fn scan_stream(f: *mut File, fmt: &[u8]) -> cfmt::scan::Scanned {
    let _entry = crate::sig::enter();
    let mut data: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    let mut rec = Hold::new();
    let _held = match rec.take(f) {
        Ok(h) => h,
        Err(e) => {
            errno::set(e);
            return cfmt::scan::scan(&data, fmt);
        }
    };
    // (a handler run in a read's wait may close the stream: it is not looked at again)
    let seq = (*f).seq;
    if (*f).ungot >= 0 {
        data.push((*f).ungot as u8);
        (*f).ungot = -1;
    }
    if (*f).rpos == (*f).rlen {
        let c = getc_in(f);
        if c != EOF {
            data.push(c as u8);
        }
        if (*f).seq != seq {
            return cfmt::scan::scan(&data, fmt);
        }
    }
    if (*f).rpos < (*f).rlen {
        // SAFETY: `rpos..rlen` is initialised input in `buf`.
        data.extend_from_slice(core::slice::from_raw_parts(
            (*f).buf.add((*f).rpos),
            (*f).rlen - (*f).rpos,
        ));
        (*f).rpos = (*f).rlen;
    }
    let mut r = cfmt::scan::scan(&data, fmt);
    // everything was used: the input may continue (a number or word at the end of the buffer): read on to the next white space
    if r.consumed == data.len() && (*f).flags & F_EOF == 0 && data.len() < 4096 {
        loop {
            let c = getc_in(f);
            if (*f).seq != seq {
                if c != EOF {
                    data.push(c as u8);
                }
                return cfmt::scan::scan(&data, fmt);
            }
            if c == EOF {
                break;
            }
            data.push(c as u8);
            if (c as u8).is_ascii_whitespace() || data.len() >= 4096 {
                break;
            }
        }
        r = cfmt::scan::scan(&data, fmt);
    }
    let tail = &data[r.consumed.min(data.len())..];
    // (ahead of what a handler may have read in meanwhile)
    let left = (*f).rlen - (*f).rpos;
    if !tail.is_empty() && File::ensure_buf(f) && tail.len() + left <= (*f).cap {
        // SAFETY: `buf` has `cap >= tail.len() + left` bytes.
        core::ptr::copy((*f).buf.add((*f).rpos), (*f).buf.add(tail.len()), left);
        core::ptr::copy_nonoverlapping(tail.as_ptr(), (*f).buf, tail.len());
        (*f).rpos = 0;
        (*f).rlen = tail.len() + left;
    }
    r
}

static mut STD: [File; 3] = [
    File::std(0, F_READ),
    File::std(1, F_WRITE),
    File::std(2, F_WRITE),
];

#[repr(transparent)]
pub struct FilePtr(pub(crate) *mut File);
// SAFETY: the pointers name the static streams, each of which has its lock.
unsafe impl Sync for FilePtr {}

#[no_mangle]
pub static stdin: FilePtr = FilePtr(core::ptr::addr_of_mut!(STD) as *mut File);
#[no_mangle]
pub static stdout: FilePtr = FilePtr(unsafe { (core::ptr::addr_of_mut!(STD) as *mut File).add(1) });
#[no_mangle]
pub static stderr: FilePtr = FilePtr(unsafe { (core::ptr::addr_of_mut!(STD) as *mut File).add(2) });

fn std_stream(i: usize) -> *mut File {
    // SAFETY: `STD` has three elements.
    unsafe { (core::ptr::addr_of_mut!(STD) as *mut File).add(i) }
}

/// Set the default buffering of the standard streams (once the environment is known).
pub fn init_std_buffering() {
    // SAFETY: start-up, single thread.
    unsafe {
        File::set_mode(std_stream(1), if fd::is_tty(1) { 1 } else { 0 });
        File::set_mode(std_stream(2), 2);
    }
}

/// Every stream `fopen` made (the standard ones are static): the head of an intrusive doubly linked list through
/// `File::prev` and `next`, as musl's, newest first, so that `seq` falls along it. No count (OD406): a stream is linked and unlinked in O(1).
/// The lock is never held across a write: a write waits for whoever reads, and no handler runs under a lock of the library's.
struct OpenList {
    head: *mut File,
    /// The records of closed streams, through `next`, for the next openings.
    free: *mut File,
    /// The walks queued for busy streams ([`lock`]).
    walkers: *const rt::tls::SignalState,
    /// Closed streams still held (`fclose` from a handler over a call of theirs), through `next`: they are on no other list, and a
    /// heal must still find them.
    held: *mut File,
    /// The last number given to an opening.
    seq: u64,
}
// SAFETY: guarded by the mutex; the pointers are FILEs this module allocated.
unsafe impl Send for OpenList {}
static OPEN: Mutex<OpenList> = Mutex::new(OpenList {
    head: core::ptr::null_mut(),
    free: core::ptr::null_mut(),
    walkers: core::ptr::null(),
    held: core::ptr::null_mut(),
    seq: 0,
});

/// Flush every output stream (`fflush(NULL)`, and at exit): the standard ones, then every one that was open at the start and is still, newest
/// first. False: a write or a stream's lock failed. A stream another thread is using is waited for, but one whose user waits for input. No
/// other lock is held while one is waited for or written, so handlers run, streams open and close, and a handler may leave by `siglongjmp`.
pub fn flush_all() -> bool {
    let mut ok = true;
    for i in 0..3 {
        // SAFETY: the static streams.
        ok &= unsafe { walk_flush(std_stream(i), 0) };
    }
    // where the walk is: the record it last wrote, and that stream's number (every one still to see has a smaller one)
    let mut at: *mut File = core::ptr::null_mut();
    let mut below = u64::MAX;
    loop {
        let (f, seq) = {
            let list = OPEN.lock();
            // SAFETY: a record is never freed; a linked one's `next` is linked or null (changed only under the lock).
            unsafe {
                // (from there, if that stream is still open; else from the newest, passing those already seen)
                let mut f = if !at.is_null() && (*at).seq == below {
                    (*at).next
                } else {
                    list.head
                };
                // (`wlen` is its holder's: a glance, looked at again under the stream's lock)
                while !f.is_null()
                    && ((*f).seq >= below
                        || core::ptr::read_volatile(core::ptr::addr_of!((*f).wlen)) == 0)
                {
                    f = (*f).next;
                }
                if f.is_null() {
                    return ok;
                }
                (f, (*f).seq)
            }
        };
        // SAFETY: a record is never freed.
        ok &= unsafe { walk_flush(f, seq) };
        (at, below) = (f, seq);
    }
}

/// The walk's flush of one stream, if it is still the opening `seq`.
///
/// # Safety
/// As [`flush`].
unsafe fn walk_flush(f: *mut File, seq: u64) -> bool {
    if core::ptr::read_volatile(core::ptr::addr_of!((*f).wlen)) == 0 {
        return true;
    }
    let mut rec = Hold::new();
    let r = match rec.walk_take(f) {
        Ok(Some(_held)) => (*f).seq != seq || flush(f),
        Ok(None) => true,
        Err(e) => {
            errno::set(e);
            false
        }
    };
    r
}

/// In a `fork` child: the streams the forking thread held (its id in the parent `old`) are held by the child's (`new`).
pub(crate) fn fork_child(old: u64, new: u64) {
    for i in 0..3 {
        // SAFETY: the static streams.
        unsafe { lock_of(std_stream(i)).after_fork(old, new) };
    }
    // (a stream closed by a handler over one of its calls is on the list of those still held, and is held by a record)
    lock::after_fork_held(old, new);
    let mut list = OPEN.lock();
    lock::after_fork_walkers(&mut list);
    for mut f in [list.head, list.free, list.held] {
        while !f.is_null() {
            // SAFETY: a record, open or closed: none is ever freed.
            unsafe {
                lock_of(f).after_fork(old, new);
                f = (*f).next;
            }
        }
    }
}

/// The calling thread ends, or ends the process: every stream it owns is let go, with its input mark. The lock word says which
/// those are, so it needs no entry of a call's.
pub(crate) fn release_owned() {
    let _entry = crate::sig::enter();
    for i in 0..3 {
        // SAFETY: the static streams; inside an entry.
        unsafe { lock::release_if_owned(std_stream(i)) };
    }
    loop {
        let found = {
            let list = OPEN.lock();
            let mut f = core::ptr::null_mut();
            for head in [list.head, list.held] {
                f = head;
                // SAFETY: a record is never freed; a linked one's `next` is linked or null (changed only under the lock).
                unsafe {
                    while !f.is_null() && !lock::owned(f) {
                        f = (*f).next;
                    }
                }
                if !f.is_null() {
                    break;
                }
            }
            (!f.is_null()).then_some(f)
        };
        let Some(f) = found else { return };
        // SAFETY: inside an entry, and `OPEN` is let go (a release may retire the record).
        unsafe { lock::release_if_owned(f) };
    }
}

/// Give a closed record to the next opening.
///
/// # Safety
/// `f` is a closed record that no one holds; inside an entry.
unsafe fn retire(f: *mut File) {
    let mut list = OPEN.lock();
    // SAFETY: the caller's; the records on `held` are linked through `next`, under the lock.
    unsafe {
        let mut at = core::ptr::addr_of_mut!(list.held);
        while !(*at).is_null() {
            if *at == f {
                *at = (*f).next;
                break;
            }
            at = core::ptr::addr_of_mut!((**at).next);
        }
        (*f).next = list.free;
    }
    list.free = f;
}

/// `exec` has started its program and waits for it ([`fd::release_for_exec`]): every stream's buffer is given back to the heap, and what was unread or
/// unwritten in it is dropped (an `exec` discards unflushed output, and the descriptors are closed by now). The `FILE`s themselves stay, empty (a stray use
/// from a signal handler finds an empty stream and takes a new buffer). Only for a process with no other thread (the caller checks), so no stream's lock is taken; `OPEN` guards the list.
pub fn release_for_exec() {
    let release = |f: *mut File| {
        // SAFETY: a live stream (static, or linked in `OPEN` under the lock the caller holds); its buffer, if any, is `malloc`'s.
        unsafe {
            let b = core::mem::replace(&mut (*f).buf, core::ptr::null_mut());
            (*f).cap = 0;
            (*f).rpos = 0;
            (*f).rlen = 0;
            (*f).wlen = 0;
            (*f).ungot = -1;
            crate::stdlib::free(b as *mut c_void);
        }
    };
    for i in 0..3 {
        release(std_stream(i));
    }
    let list = OPEN.lock();
    // (closed records keep their buffers too)
    for mut f in [list.head, list.free] {
        while !f.is_null() {
            release(f);
            // SAFETY: a record, open or closed: none is ever freed.
            f = unsafe { (*f).next };
        }
    }
}

/// `__assert_fail`'s message: on the stream if nobody else has it, else straight to descriptor 2, so that an assertion never waits.
///
/// Inside an entry.
pub fn write_stderr_now(bytes: &[u8]) {
    let err = std_stream(2);
    let mut rec = Hold::new();
    // SAFETY: the static stderr stream; the caller's entry was made before the record.
    unsafe {
        match rec.try_take(err) {
            Ok(_held) => {
                put(err, bytes);
            }
            Err(_) => {
                fd::write(2, bytes.as_ptr() as *const c_void, bytes.len());
            }
        };
    }
}

/// `fopen`'s mode string as open(2) flags and `FILE` flags.
unsafe fn parse_mode(mode: *const c_char) -> Option<(c_int, u32)> {
    let m = core::ffi::CStr::from_ptr(mode).to_bytes();
    let plus = m.contains(&b'+');
    // ("e": the descriptor is close-on-exec, as glibc and musl)
    let cx = if m.contains(&b'e') { fd::O_CLOEXEC } else { 0 };
    Some(match m.first() {
        Some(b'r') => (
            if plus { fd::O_RDWR } else { fd::O_RDONLY },
            F_READ | if plus { F_WRITE } else { 0 },
        ),
        Some(b'w') => (
            (if plus { fd::O_RDWR } else { fd::O_WRONLY }) | fd::O_CREAT | fd::O_TRUNC,
            F_WRITE | if plus { F_READ } else { 0 },
        ),
        Some(b'a') => (
            (if plus { fd::O_RDWR } else { fd::O_WRONLY }) | fd::O_CREAT | fd::O_APPEND,
            F_WRITE | if plus { F_READ } else { 0 },
        ),
        _ => return None,
    })
    .map(|(flags, fl)| (flags | cx, fl))
}

#[no_mangle]
pub unsafe extern "C" fn fopen(path: *const c_char, mode: *const c_char) -> *mut File {
    let _entry = crate::sig::enter();
    let Some((flags, fl)) = parse_mode(mode) else {
        errno::set(22);
        return core::ptr::null_mut();
    };
    let n = fd::open(path, flags, 0);
    if n < 0 {
        return core::ptr::null_mut();
    }
    adopt(n, fl)
}

/// `fdopen`: a stream on an open descriptor.
#[no_mangle]
pub unsafe extern "C" fn fdopen(fd: c_int, mode: *const c_char) -> *mut File {
    let _entry = crate::sig::enter();
    let Some((flags, fl)) = parse_mode(mode) else {
        errno::set(22);
        return core::ptr::null_mut();
    };
    // ("e" marks the descriptor close-on-exec; a bad descriptor is `fdopen`'s EBADF)
    if flags & fd::O_CLOEXEC != 0 && fd::fcntl(fd, 2, 1) != 0 {
        return core::ptr::null_mut();
    }
    adopt(fd, fl)
}

/// Wrap an open fd in a new heap `FILE` (closing the fd if that fails).
fn adopt(n: c_int, fl: u32) -> *mut File {
    let spare = {
        let mut list = OPEN.lock();
        let p = list.free;
        if !p.is_null() {
            // SAFETY: a record on the free list, which is changed only under the lock.
            list.free = unsafe { (*p).next };
        }
        p
    };
    let p = if spare.is_null() {
        crate::stdlib::malloc(core::mem::size_of::<File>()) as *mut File
    } else {
        spare
    };
    if p.is_null() {
        fd::close(n);
        return p;
    }
    let mut list = OPEN.lock();
    list.seq += 1;
    // SAFETY: `p` is ours, fresh or off the free list, of the right size and alignment (a walk that still holds it locks it and reads its
    // `seq`: a spare's lock is not written); a record off the list has its buffer, or none; the old head is a live registered FILE (changed only
    // under the lock).
    unsafe {
        if spare.is_null() {
            p.write(File::std(n, 0));
        }
        (*p).fd = n;
        (*p).flags = fl | F_HEAP;
        (*p).rpos = 0;
        (*p).rlen = 0;
        (*p).wlen = 0;
        (*p).ungot = -1;
        (*p).prev = core::ptr::null_mut();
        (*p).next = list.head;
        (*p).popen_pid = 0;
        (*p).seq = list.seq;
        if !list.head.is_null() {
            (*list.head).prev = p;
        }
    }
    list.head = p;
    p
}

/// Reuse `f` for another file (the stream object stays: `freopen(p, m, stdout)` redirects standard
/// output, and a heap stream's pointer stays valid).
#[no_mangle]
pub unsafe extern "C" fn freopen(
    path: *const c_char,
    mode: *const c_char,
    f: *mut File,
) -> *mut File {
    let _entry = crate::sig::enter();
    if path.is_null() {
        errno::set(22); // changing the mode of an open stream is not supported
        return core::ptr::null_mut();
    }
    let Some((flags, fl)) = parse_mode(mode) else {
        errno::set(22);
        return core::ptr::null_mut();
    };
    let mut rec = Hold::new();
    let guard = match rec.take(f) {
        Ok(h) => h,
        Err(e) => {
            errno::set(e);
            return core::ptr::null_mut();
        }
    };
    let seq = (*f).seq;
    flush(f);
    // (a handler run in the flush may have closed it)
    if (*f).seq != seq {
        errno::set(EBADF);
        return core::ptr::null_mut();
    }
    let n = held(|| fd::open(path, flags, 0));
    if n < 0 {
        fclose(f);
        return core::ptr::null_mut();
    }
    // `fd::open` filled the slot `n`; put the stream on it and release the old descriptor
    let old = (*f).fd;
    (*f).fd = n;
    (*f).flags = ((*f).flags & (F_HEAP | MODE_MASK)) | fl;
    (*f).rpos = 0;
    (*f).rlen = 0;
    (*f).wlen = 0;
    (*f).ungot = -1;
    // (last, with the stream already on the new one and given back: a handler may run in the close, and may leave from it)
    drop(guard);
    fd::close(old);
    f
}

#[no_mangle]
pub unsafe extern "C" fn fclose(f: *mut File) -> c_int {
    let _entry = crate::sig::enter();
    let mut rec = Hold::new();
    // (refused for a stream closed already: its descriptor's number may be another's)
    let guard = match rec.take(f) {
        Ok(h) => h,
        Err(e) => {
            errno::set(e);
            return EOF;
        }
    };
    let seq = (*f).seq;
    let ok = flush(f);
    // (a handler run in the flush may have closed it, and then its descriptor's number may be another's)
    if (*f).seq != seq || closed(f) {
        errno::set(EBADF);
        return EOF;
    }
    let n = (*f).fd;
    if (*f).flags & F_HEAP != 0 {
        {
            let mut list = OPEN.lock();
            let (prev, next) = ((*f).prev, (*f).next);
            if prev.is_null() {
                list.head = next;
            } else {
                (*prev).next = next;
            }
            if !next.is_null() {
                (*next).prev = prev;
            }
            (*f).seq = 0;
            (*f).next = list.held;
            list.held = f;
        }
        (*f).wlen = 0;
        // (the record keeps its buffer, and is retired by the last take given back)
        (*f).dead = true;
    }
    // (last, with the record closed and given back: a handler may run in the close, and may leave from it)
    drop(guard);
    fd::close(n);
    if ok {
        0
    } else {
        EOF
    }
}

/// Take `$f` for the rest of this entry, or fail the call (returning `$ret`, if it returns anything) with `errno` set.
macro_rules! take {
    ($f:expr, $held:ident $(, $ret:expr)?) => {
        let mut rec = Hold::new();
        let $held = match rec.take($f) {
            Ok(h) => h,
            Err(e) => {
                errno::set(e);
                return $($ret)?;
            }
        };
    };
}

#[no_mangle]
pub unsafe extern "C" fn fflush(f: *mut File) -> c_int {
    let _entry = crate::sig::enter();
    if f.is_null() {
        return if flush_all() { 0 } else { EOF };
    }
    take!(f, _held, EOF);
    if flush(f) {
        0
    } else {
        EOF
    }
}

#[no_mangle]
pub unsafe extern "C" fn fwrite(p: *const c_void, size: usize, n: usize, f: *mut File) -> usize {
    let _entry = crate::sig::enter();
    let total = size.saturating_mul(n);
    if total == 0 {
        return 0;
    }
    let data = core::slice::from_raw_parts(p as *const u8, total);
    if alone_buffered(f, data, false) {
        return n;
    }
    take!(f, _held, 0);
    let taken = put(f, data);
    if taken == total {
        n
    } else {
        taken / size
    }
}

#[no_mangle]
pub unsafe extern "C" fn fread(p: *mut c_void, size: usize, n: usize, f: *mut File) -> usize {
    let _entry = crate::sig::enter();
    let total = size.saturating_mul(n);
    if total == 0 {
        return 0;
    }
    take!(f, _held, 0);
    let out = p as *mut u8;
    for i in 0..total {
        let c = getc_in(f);
        if c == EOF {
            return i / size;
        }
        *out.add(i) = c as u8;
    }
    n
}

// The calls that move one byte: a byte the buffer has, or has room for, takes no count and allocates nothing, so it is no entry (SGN2), only
// [`crate::sig::unseen`]: a handler (which may use the same stream, flush it at `exit`, or leave by `siglongjmp`) finds it before or after the
// byte. Anything else is an entry, takes the stream as the other calls do, and looks at it again.

/// `op` on `f` with the stream's lock, if that can be had with one compare-and-swap (or is not needed: one thread). The entry: threads wait
/// for the lock, which is still held, and is handed over inside it.
///
/// # Safety
/// As [`lock_of`]; under `sig::unseen`.
#[inline]
unsafe fn quick<R>(
    f: *mut File,
    op: impl FnOnce(*mut File) -> Option<R>,
) -> (Option<R>, Option<crate::sig::Entry>) {
    if !crate::thread::threaded() {
        return (op(f), None);
    }
    let tid = crate::thread::my_tid();
    let lock = lock_of(f);
    // (held by this thread already: `flockfile`, or a handler's call under one of this stream's)
    if lock.mine(tid) {
        return (op(f), None);
    }
    if !lock.try_free(tid) {
        return (None, None);
    }
    let r = op(f);
    if lock.release_free(tid) {
        (r, None)
    } else {
        (r, Some(waiters_entry()))
    }
}

/// [`quick`]'s entry, for the rare call that has waiters to hand the lock to. Out of line: inlined, it made `quick` and its caller
/// too big to be inlined into the byte calls, which then paid for a call.
#[cold]
#[inline(never)]
fn waiters_entry() -> crate::sig::Entry {
    crate::sig::enter()
}

/// [`quick`], and the hand-over it may owe. `None`: nothing was done.
///
/// # Safety
/// `f` is a live stream.
#[inline]
unsafe fn at_once<R>(f: *mut File, op: impl FnOnce(*mut File) -> Option<R>) -> Option<R> {
    // (a bad `f` faults here, in the program's call and not as a fault inside the library, which no handler is given)
    core::ptr::read_volatile(core::ptr::addr_of!((*f).flags));
    let (r, waiters) = crate::sig::unseen(|| quick(f, op));
    if let Some(entry) = waiters {
        lock_of(f).hand_over();
        drop(entry);
    }
    r
}

// In the two that follow only the one-thread path is inline: it is `getc_unlocked`'s, and costs no more (a single thread has no lock to
// take; `rdinstret` rows `c_stdio_*_locking`).

/// # Safety
/// `f` is a live stream.
#[inline(always)]
unsafe fn get_byte(f: *mut File) -> c_int {
    core::ptr::read_volatile(core::ptr::addr_of!((*f).flags));
    // (the thread count is read with handlers off: one could make a second thread between a look and the byte)
    match crate::sig::unseen(|| (!crate::thread::threaded()).then(|| File::take_buffered(f))) {
        Some(Some(c)) => c,
        Some(None) => get_byte_entry(f),
        None => get_byte_threaded(f),
    }
}

#[inline(never)]
unsafe fn get_byte_threaded(f: *mut File) -> c_int {
    if let Some(c) = at_once(f, |f| File::take_buffered(f)) {
        return c;
    }
    get_byte_entry(f)
}

/// [`get_byte`] for a byte the buffer does not have, or a lock that is not free.
#[inline(never)]
unsafe fn get_byte_entry(f: *mut File) -> c_int {
    let _entry = crate::sig::enter();
    take!(f, _held, EOF);
    getc_in(f)
}

/// # Safety
/// `f` is a live stream.
#[inline(always)]
unsafe fn put_byte(c: c_int, f: *mut File) -> c_int {
    core::ptr::read_volatile(core::ptr::addr_of!((*f).flags));
    // (as [`get_byte`])
    match crate::sig::unseen(|| {
        (!crate::thread::threaded()).then(|| File::put_buffered(f, c as u8))
    }) {
        Some(Some(c)) => c,
        Some(None) => put_byte_entry(c, f),
        None => put_byte_threaded(c, f),
    }
}

#[inline(never)]
unsafe fn put_byte_threaded(c: c_int, f: *mut File) -> c_int {
    if let Some(c) = at_once(f, |f| File::put_buffered(f, c as u8)) {
        return c;
    }
    put_byte_entry(c, f)
}

/// As [`get_byte_entry`].
#[inline(never)]
unsafe fn put_byte_entry(c: c_int, f: *mut File) -> c_int {
    let _entry = crate::sig::enter();
    take!(f, _held, EOF);
    if put_all(f, &[c as u8]) {
        c & 0xff
    } else {
        EOF
    }
}

#[no_mangle]
pub unsafe extern "C" fn fgetc(f: *mut File) -> c_int {
    get_byte(f)
}

#[no_mangle]
pub unsafe extern "C" fn getc(f: *mut File) -> c_int {
    get_byte(f)
}

#[no_mangle]
pub unsafe extern "C" fn getchar() -> c_int {
    get_byte(std_stream(0))
}

// (the `*_unlocked` calls take no lock: the caller holds the stream, by `flockfile`, or is its only user)

#[no_mangle]
pub unsafe extern "C" fn getc_unlocked(f: *mut File) -> c_int {
    core::ptr::read_volatile(core::ptr::addr_of!((*f).flags));
    if let Some(c) = crate::sig::unseen(|| File::take_buffered(f)) {
        return c;
    }
    let _entry = crate::sig::enter();
    getc_in(f)
}

#[no_mangle]
pub unsafe extern "C" fn getchar_unlocked() -> c_int {
    getc_unlocked(std_stream(0))
}

#[no_mangle]
pub unsafe extern "C" fn putc_unlocked(c: c_int, f: *mut File) -> c_int {
    core::ptr::read_volatile(core::ptr::addr_of!((*f).flags));
    if let Some(c) = crate::sig::unseen(|| File::put_buffered(f, c as u8)) {
        return c;
    }
    let _entry = crate::sig::enter();
    if put_all(f, &[c as u8]) {
        c & 0xff
    } else {
        EOF
    }
}

#[no_mangle]
pub unsafe extern "C" fn putchar_unlocked(c: c_int) -> c_int {
    putc_unlocked(c, std_stream(1))
}

/// # Safety
/// As [`lock_of`]; the caller holds the stream or is under `quick`.
unsafe fn unget(c: c_int, f: *mut File) -> c_int {
    if c == EOF || (*f).ungot >= 0 {
        return EOF;
    }
    (*f).ungot = c & 0xff;
    (*f).flags &= !F_EOF;
    c & 0xff
}

#[no_mangle]
pub unsafe extern "C" fn ungetc(c: c_int, f: *mut File) -> c_int {
    // (a look and a change: no handler between)
    if let Some(r) = at_once(f, |f| Some(unget(c, f))) {
        return r;
    }
    let _entry = crate::sig::enter();
    take!(f, _held, EOF);
    unget(c, f)
}

/// # Safety
/// As [`flush`].
unsafe fn gets_in(s: *mut c_char, n: c_int, f: *mut File) -> *mut c_char {
    let mut i = 0usize;
    while i + 1 < n as usize {
        let c = getc_in(f);
        if c == EOF {
            break;
        }
        *s.add(i) = c as c_char;
        i += 1;
        if c == c_int::from(b'\n') {
            break;
        }
    }
    if i == 0 {
        return core::ptr::null_mut();
    }
    *s.add(i) = 0;
    s
}

#[no_mangle]
pub unsafe extern "C" fn fgets(s: *mut c_char, n: c_int, f: *mut File) -> *mut c_char {
    let _entry = crate::sig::enter();
    if n <= 0 {
        return core::ptr::null_mut();
    }
    take!(f, _held, core::ptr::null_mut());
    gets_in(s, n, f)
}

#[no_mangle]
pub unsafe extern "C" fn fgets_unlocked(s: *mut c_char, n: c_int, f: *mut File) -> *mut c_char {
    let _entry = crate::sig::enter();
    if n <= 0 {
        return core::ptr::null_mut();
    }
    gets_in(s, n, f)
}

/// # Safety
/// As [`flush`].
unsafe fn puts_in(s: *const c_char, f: *mut File) -> c_int {
    if put_all(f, core::ffi::CStr::from_ptr(s).to_bytes()) {
        0
    } else {
        EOF
    }
}

#[no_mangle]
pub unsafe extern "C" fn fputs(s: *const c_char, f: *mut File) -> c_int {
    let _entry = crate::sig::enter();
    let data = core::ffi::CStr::from_ptr(s).to_bytes();
    if alone_buffered(f, data, false) {
        return 0;
    }
    take!(f, _held, EOF);
    if put_all(f, data) {
        0
    } else {
        EOF
    }
}

#[no_mangle]
pub unsafe extern "C" fn fputs_unlocked(s: *const c_char, f: *mut File) -> c_int {
    let _entry = crate::sig::enter();
    puts_in(s, f)
}

#[no_mangle]
pub unsafe extern "C" fn puts(s: *const c_char) -> c_int {
    let _entry = crate::sig::enter();
    let out = std_stream(1);
    let data = core::ffi::CStr::from_ptr(s).to_bytes();
    if alone_buffered(out, data, true) {
        return 1;
    }
    take!(out, _held, EOF);
    if put_all(out, data) && put_all(out, b"\n") {
        1
    } else {
        EOF
    }
}

#[no_mangle]
pub unsafe extern "C" fn fputc(c: c_int, f: *mut File) -> c_int {
    put_byte(c, f)
}

#[no_mangle]
pub unsafe extern "C" fn putc(c: c_int, f: *mut File) -> c_int {
    put_byte(c, f)
}

#[no_mangle]
pub unsafe extern "C" fn putchar(c: c_int) -> c_int {
    put_byte(c, std_stream(1))
}

// (one load each: no lock)

#[no_mangle]
pub unsafe extern "C" fn feof(f: *mut File) -> c_int {
    c_int::from(core::ptr::read_volatile(core::ptr::addr_of!((*f).flags)) & F_EOF != 0)
}

#[no_mangle]
pub unsafe extern "C" fn feof_unlocked(f: *mut File) -> c_int {
    feof(f)
}

#[no_mangle]
pub unsafe extern "C" fn ferror(f: *mut File) -> c_int {
    c_int::from(core::ptr::read_volatile(core::ptr::addr_of!((*f).flags)) & F_ERR != 0)
}

#[no_mangle]
pub unsafe extern "C" fn ferror_unlocked(f: *mut File) -> c_int {
    ferror(f)
}

#[no_mangle]
pub unsafe extern "C" fn clearerr(f: *mut File) {
    // (a read and a write of the word: no handler between)
    let clear = |f: *mut File| {
        (*f).flags &= !(F_EOF | F_ERR);
        Some(())
    };
    if at_once(f, clear).is_some() {
        return;
    }
    let _entry = crate::sig::enter();
    take!(f, _held);
    clear(f);
}

#[no_mangle]
pub unsafe extern "C" fn fileno(f: *mut File) -> c_int {
    (*f).fd
}

#[no_mangle]
pub unsafe extern "C" fn fileno_unlocked(f: *mut File) -> c_int {
    fileno(f)
}

#[no_mangle]
pub unsafe extern "C" fn fseek(f: *mut File, off: c_long, whence: c_int) -> c_int {
    let _entry = crate::sig::enter();
    take!(f, _held, -1);
    if !flush(f) {
        return -1;
    }
    // SEEK_CUR is relative to the *logical* position: the read-ahead has not been consumed. Seek
    // first and drop the buffered input only if that worked (a failed seek changes nothing).
    let adjust = if whence == fd::SEEK_CUR {
        -(((*f).rlen - (*f).rpos) as c_long) - c_long::from((*f).ungot >= 0)
    } else {
        0
    };
    if held(|| fd::lseek((*f).fd, off + adjust, whence)) < 0 {
        return -1;
    }
    (*f).rpos = 0;
    (*f).rlen = 0;
    (*f).ungot = -1;
    (*f).flags &= !F_EOF;
    0
}

#[no_mangle]
pub unsafe extern "C" fn ftell(f: *mut File) -> c_long {
    let _entry = crate::sig::enter();
    take!(f, _held, -1);
    let pos = held(|| fd::lseek((*f).fd, 0, fd::SEEK_CUR));
    if pos < 0 {
        return -1;
    }
    pos - ((*f).rlen - (*f).rpos) as c_long - c_long::from((*f).ungot >= 0) + (*f).wlen as c_long
}

#[no_mangle]
pub unsafe extern "C" fn rewind(f: *mut File) {
    let _entry = crate::sig::enter();
    take!(f, _held);
    fseek(f, 0, fd::SEEK_SET);
    clearerr(f);
}

#[no_mangle]
pub unsafe extern "C" fn setvbuf(
    f: *mut File,
    buf: *mut c_char,
    mode: c_int,
    size: usize,
) -> c_int {
    let _entry = crate::sig::enter();
    take!(f, _held, -1);
    if !flush(f) {
        return -1;
    }
    let _ = (buf, size); // the library keeps its own buffer
    match mode {
        0..=2 => {
            File::set_mode(f, mode as u32);
            0
        }
        _ => -1,
    }
}

#[no_mangle]
pub unsafe extern "C" fn setbuf(f: *mut File, buf: *mut c_char) {
    setvbuf(f, buf, if buf.is_null() { 2 } else { 0 }, BUFSIZ);
}

#[no_mangle]
pub unsafe extern "C" fn tmpfile() -> *mut File {
    let _entry = crate::sig::enter();
    let mut name = fd::scratch_name();
    name.push(0);
    let n = fd::open(
        name.as_ptr() as *const c_char,
        fd::O_RDWR | fd::O_CREAT | fd::O_EXCL,
        0,
    );
    if n < 0 {
        return core::ptr::null_mut();
    }
    // the file lives until it is closed: unlink the name at once (the server keeps open files)
    fd::unlink(name.as_ptr() as *const c_char);
    adopt(n, F_READ | F_WRITE)
}

#[no_mangle]
pub unsafe extern "C" fn tmpnam(buf: *mut c_char) -> *mut c_char {
    let _entry = crate::sig::enter();
    static mut OWN: [u8; 64] = [0; 64];
    let mut name = fd::scratch_name();
    name.push(0);
    let dest = if buf.is_null() {
        core::ptr::addr_of_mut!(OWN) as *mut u8
    } else {
        buf as *mut u8
    };
    core::ptr::copy_nonoverlapping(name.as_ptr(), dest, name.len().min(63));
    *dest.add(name.len().min(63)) = 0;
    dest as *mut c_char
}

#[no_mangle]
pub unsafe extern "C" fn remove(path: *const c_char) -> c_int {
    let _entry = crate::sig::enter();
    fd::unlink(path)
}

#[no_mangle]
pub unsafe extern "C" fn perror(msg: *const c_char) {
    let _entry = crate::sig::enter();
    let code = *crate::errno::__errno_location();
    let e = crate::errno::message(code);
    let err = std_stream(2);
    // (one message, whole; with the lock refused nothing is written)
    let mut rec = Hold::new();
    let Ok(_held) = rec.take(err) else {
        return;
    };
    if !msg.is_null() && *msg != 0 {
        put(err, core::ffi::CStr::from_ptr(msg).to_bytes());
        put(err, b": ");
    }
    put(err, &e[..e.len() - 1]);
    put(err, b"\n");
}

#[no_mangle]
pub unsafe extern "C" fn vfprintf(f: *mut File, fmt: *const c_char, ap: *const u64) -> c_int {
    let _entry = crate::sig::enter();
    let Some(out) = crate::stdio::render(fmt, ap) else {
        return -1;
    };
    // (rendered with no lock: it allocates, and reads the caller's strings)
    if alone_buffered(f, &out, false) {
        return out.len() as c_int;
    }
    take!(f, _held, -1);
    if put_all(f, &out) {
        out.len() as c_int
    } else {
        -1
    }
}

#[no_mangle]
pub unsafe extern "C" fn vprintf(fmt: *const c_char, ap: *const u64) -> c_int {
    vfprintf(std_stream(1), fmt, ap)
}
