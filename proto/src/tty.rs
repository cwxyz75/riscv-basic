//! The line discipline of the console server (S4-SPEC section 8), as a pure state machine:
//! `consoled` feeds it serial bytes and client output and does the I/O itself.
//!
//! - Serial input goes through `console::LineEditorN` (echo, backspace, Ctrl-U, Ctrl-C, at most
//!   [`CANON_MAX`] bytes per line: Linux's `N_TTY_BUF_SIZE` less one, the longest canonical line it
//!   delivers). Each finished line is delivered to the client with its `\n`.
//! - **Ctrl-D (0x04)** at an empty line delivers the single byte `0x04` (the shell treats it
//!   as `exit`); in the middle of a line it is ignored.
//! - **Signal keys** (OD263): with `ISIG`, INTR (Ctrl-C), QUIT (Ctrl-\\) and SUSP (Ctrl-Z) name a signal for the
//!   terminal's foreground process group (`Input::signals`, the bits of [`ttysig`]). **A signal key is never data**: nothing is
//!   delivered for it, the half-edited line is dropped and so is the type-ahead behind it (further signal keys in it
//!   still count). Without `ISIG` they are ordinary bytes.
//! - **The escape key** (OD436): [`ESCAPE`] (Ctrl-]) unless [`Tty::set_escape`] names another or none. It is taken before any
//!   mode and before the size-report matcher, so no program sees it or can turn it off: it only raises [`ttysig::KILL`].
//! - **Modes** (step UV4): [`Tty::set_mode`] switches between cooked (the above), cbreak and raw (`console_mode` flags
//!   `ICANON`, `ECHO`, `ISIG`). Without `ICANON` every byte is delivered as it arrives, escape sequences included, with no
//!   editing; `ECHO` echoes it.
//! - **Window size**: 80x24 until told otherwise ([`Tty::set_size`]); [`Tty::query_size`] asks the host terminal with a
//!   cursor-position report, and the `ESC [ rows ; cols R` answer is consumed (never delivered) only while a query is
//!   pending; anything else that starts like it is replayed as ordinary input.
//! - Client output has `\n` expanded to `\r\n` and is queued for the serial line in a bounded
//!   queue: when it is full the *oldest* bytes are dropped and counted; once the queue has
//!   drained, a one-line notice reports the count.
//!
//! Everything it holds is in fixed room reserved when it is made ([`Tty::new`], [`Ring::try_new`]): no byte of input or output asks for memory.

use crate::console::mode;
use crate::pid::ttysig;
use console::{Event, LineEditorN};
use core::fmt::Write;
use falloc::{FVec, NoMemory};

/// The longest canonical line: Linux's `N_TTY_BUF_SIZE` (4096) less one, the longest line its terminal delivers (QDEF3; the home computer's own
/// editor keeps its 255, `console::MAX_LEN`).
pub const CANON_MAX: usize = 4095;

/// The in-band end-of-file byte of a terminal (Ctrl-D at an empty line, delivered in the stream like any byte).
pub const EOF_BYTE: u8 = 0x04;

/// What one read of a terminal takes of the bytes that wait at the front of its stream (`peeked`, the whole of what the read could take).
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Cut {
    /// This many bytes, none of them the end-of-file byte and none after it (0 for nothing waiting).
    Data(usize),
    /// The end-of-file byte is first: the read takes that one byte and returns 0.
    Eof,
}

/// The boundary of a terminal read (SC4, OD467): the bytes before the first end-of-file byte come out first, and a read takes no byte after it, so that what was typed
/// after it is the next read's, whoever makes it (a program started later on the same terminal included). A read never goes past the boundary, and the boundary is never
/// kept back in a buffer of the reader's own.
pub fn eof_cut(peeked: &[u8]) -> Cut {
    match peeked.iter().position(|&b| b == EOF_BYTE) {
        Some(0) => Cut::Eof,
        Some(i) => Cut::Data(i),
        None => Cut::Data(peeked.len()),
    }
}

/// A queue of bytes in room reserved once: nothing it does afterwards allocates.
pub struct Ring {
    buf: FVec<u8>,
    head: usize,
    len: usize,
}

impl Ring {
    pub fn try_new(cap: usize) -> Result<Ring, NoMemory> {
        let mut buf = FVec::try_with_capacity(cap)?;
        buf.try_resize(cap, 0)?;
        Ok(Ring {
            buf,
            head: 0,
            len: 0,
        })
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Add a byte at the end; `false` if there is no room.
    pub fn push(&mut self, b: u8) -> bool {
        let cap = self.buf.len();
        if self.len >= cap {
            return false;
        }
        let at = (self.head + self.len) % cap;
        self.buf[at] = b;
        self.len += 1;
        true
    }

    /// Add bytes at the end, the oldest giving way: what is kept is the newest the ring has room for.
    pub fn push_newest(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if !self.push(b) {
                self.consume(1);
                self.push(b);
            }
        }
    }

    /// The bytes at the front that lie together (all of them unless the queue has wrapped; [`Ring::consume`] them and ask again).
    pub fn front(&self) -> &[u8] {
        let n = self.len.min(self.buf.len() - self.head);
        &self.buf[self.head..self.head + n]
    }

    /// Drop `n` bytes (at most what is held) from the front.
    pub fn consume(&mut self, n: usize) {
        let n = n.min(self.len);
        self.len -= n;
        // (an emptied queue starts again at the beginning, so that what is put in next lies together)
        self.head = if self.len == 0 {
            0
        } else {
            (self.head + n) % self.buf.len()
        };
    }

    /// Take from the front into `out`; returns the count.
    pub fn read(&mut self, out: &mut [u8]) -> usize {
        let mut n = 0;
        while n < out.len() && !self.is_empty() {
            let front = self.front();
            let k = front.len().min(out.len() - n);
            out[n..n + k].copy_from_slice(&front[..k]);
            self.consume(k);
            n += k;
        }
        n
    }

    /// Cut back to the first `n` bytes.
    pub fn truncate(&mut self, n: usize) {
        self.len = self.len.min(n);
        if self.len == 0 {
            self.head = 0;
        }
    }

    pub fn clear(&mut self) {
        self.truncate(0);
    }

    /// Put what this ring holds at the end of `to` (the newest that fit), leaving this one as it was.
    pub fn copy_to(&self, to: &mut Ring) {
        let first = self.front();
        to.push_newest(first);
        to.push_newest(&self.buf[..self.len - first.len()]);
    }
}

/// The longest notice of dropped bytes (a count of twenty digits).
const NOTICE_MAX: usize = 64;

/// The longest size report held while it is matched; a longer sequence is not one, and is input.
const REPORT_MAX: usize = 32;

/// What a chunk of serial input asks the server to do.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Input {
    /// Bytes for the client that there was no room for: what one chunk of input delivers goes in whole or not at all.
    pub lost: usize,
    /// The signal keys seen ([`ttysig`] bits): each is for the terminal's foreground process group. Keys pressed twice are
    /// one bit, as pending signals are.
    pub signals: u32,
    /// A size report answered the pending query: `(cols, rows)`.
    pub resized: Option<(u16, u16)>,
}

/// What the cursor-position query writes: save the cursor, go to the far corner (clamped by the terminal to its real
/// size), ask where it is, restore.
pub const SIZE_QUERY: &[u8] = b"\x1b7\x1b[999;999H\x1b[6n\x1b8";

/// The bytes waiting for the serial line.
struct Out {
    ring: Ring,
    /// The most bytes of them: the oldest give way (the ring is longer only if the notice would not fit).
    cap: usize,
    dropped: u64,
    dropped_total: u64,
}

impl Out {
    fn push(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if self.ring.len() >= self.cap {
                self.ring.consume(1);
                self.drop_count(1);
            }
            self.ring.push(b);
        }
    }

    fn drop_count(&mut self, n: usize) {
        self.dropped += n as u64;
        self.dropped_total += n as u64;
    }
}

impl Write for Out {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for b in s.bytes() {
            self.ring.push(b);
        }
        Ok(())
    }
}

/// What one chunk of input delivers, going into the caller's ring.
struct Sink<'a> {
    to: &'a mut Ring,
    made: usize,
    over: bool,
}

impl<'a> Sink<'a> {
    fn new(to: &'a mut Ring) -> Sink<'a> {
        Sink {
            to,
            made: 0,
            over: false,
        }
    }

    fn push(&mut self, b: u8) {
        self.made += 1;
        if !self.over && !self.to.push(b) {
            self.over = true;
        }
    }

    /// All or nothing: the ring goes back to `mark` if any byte did not fit, and every byte is counted as lost.
    fn finish(self, mark: usize, input: &mut Input) {
        if self.over {
            self.to.truncate(mark);
            input.lost = self.made;
        }
    }
}

/// The escape key unless the profile names another (OD436): Ctrl-].
pub const ESCAPE: u8 = 0x1d;

pub struct Tty {
    /// The key that is taken before any mode and ends the foreground job (`None`: there is none).
    escape: Option<u8>,
    editor: LineEditorN<CANON_MAX>,
    /// Nothing is being edited (the line is empty), so Ctrl-D means end of input.
    fresh: bool,
    out: Out,
    mode: u8,
    size: (u16, u16),
    query_pending: bool,
    /// The partial `ESC [ ...` being matched as a size report (only while a query is pending).
    report: [u8; REPORT_MAX],
    report_len: usize,
}

impl Tty {
    /// `cap` is the most bytes held for the serial line; the room is reserved here.
    pub fn new(cap: usize) -> Result<Tty, NoMemory> {
        Ok(Tty {
            escape: Some(ESCAPE),
            editor: LineEditorN::new(),
            fresh: true,
            out: Out {
                ring: Ring::try_new(cap.max(NOTICE_MAX))?,
                cap,
                dropped: 0,
                dropped_total: 0,
            },
            mode: mode::COOKED,
            size: (80, 24),
            query_pending: false,
            report: [0; REPORT_MAX],
            report_len: 0,
        })
    }

    /// The escape key. It is set by whoever starts the terminal: no request of its owner or of a program reaches it.
    pub fn set_escape(&mut self, key: Option<u8>) {
        self.escape = key;
    }

    pub fn mode(&self) -> u8 {
        self.mode
    }

    /// Change the mode (undefined bits are ignored). **Typed input is not lost** (SGN11): a half-edited line that leaves canonical mode is ordinary
    /// input of the new mode and goes to `deliver`, as typed so far, with no newline; a change that stays canonical keeps the line being edited.
    /// Returns the bytes there was no room for (all of the line or none of it goes in).
    pub fn set_mode(&mut self, m: u8, deliver: &mut Ring) -> usize {
        let m = m & mode::ALL;
        let leaves = self.mode & mode::ICANON != 0 && m & mode::ICANON == 0;
        self.mode = m;
        if !leaves {
            return 0;
        }
        let mut input = Input::default();
        let mark = deliver.len();
        let mut sink = Sink::new(deliver);
        // (the editor still shows a line that has been delivered: only one still being typed is moved)
        if !self.fresh {
            for &c in self.editor.line() {
                sink.push(c);
            }
        }
        sink.finish(mark, &mut input);
        self.editor = LineEditorN::new();
        self.fresh = true;
        input.lost
    }

    /// `(cols, rows)`.
    pub fn size(&self) -> (u16, u16) {
        self.size
    }

    pub fn set_size(&mut self, cols: u16, rows: u16) {
        if cols != 0 && rows != 0 {
            self.size = (cols, rows);
        }
    }

    /// Ask the host terminal for its size; the answer shows up in a later `serial_in` as `Input::resized`.
    pub fn query_size(&mut self) {
        self.query_pending = true;
        self.report_len = 0;
        self.out.push(SIZE_QUERY);
    }

    /// Give up waiting for the answer (it did not come); the bytes held so far are ordinary input after all, and go to `deliver`.
    pub fn cancel_query(&mut self, deliver: &mut Ring) -> Input {
        let mut input = Input::default();
        let mark = deliver.len();
        let mut sink = Sink::new(deliver);
        self.query_pending = false;
        self.replay(&mut input, &mut sink);
        sink.finish(mark, &mut input);
        input
    }

    pub fn query_pending(&self) -> bool {
        self.query_pending
    }

    /// Bytes read from the serial line. What they deliver to the client (lines with their `\n`, `0x04`) is put at the end of `deliver`,
    /// all of it or, if it does not fit, none of it (`Input::lost`).
    pub fn serial_in(&mut self, bytes: &[u8], deliver: &mut Ring) -> Input {
        let mut input = Input::default();
        let mark = deliver.len();
        let mut sink = Sink::new(deliver);
        for &b in bytes {
            // (before the matcher and whatever the mode: OD436)
            if Some(b) == self.escape {
                input.signals |= ttysig::KILL;
                continue;
            }
            self.byte(b, &mut input, &mut sink);
        }
        sink.finish(mark, &mut input);
        input
    }

    /// The held part of what looked like a report is ordinary input.
    fn replay(&mut self, input: &mut Input, sink: &mut Sink<'_>) {
        let held = self.report;
        let n = core::mem::replace(&mut self.report_len, 0);
        for &x in &held[..n] {
            self.plain(x, input, sink);
        }
    }

    /// One byte, through the size-report matcher first.
    fn byte(&mut self, b: u8, input: &mut Input, sink: &mut Sink<'_>) {
        if !self.query_pending {
            return self.plain(b, input, sink);
        }
        let n = self.report_len;
        let held = &self.report[..n];
        let fits = n < REPORT_MAX
            && match (n, b) {
                (0, 0x1b) => true,
                (1, b'[') => true,
                (n, b'0'..=b'9') if n >= 2 => true,
                (n, b';') if n >= 3 && !held.contains(&b';') => true,
                _ => false,
            };
        if fits {
            self.report[n] = b;
            self.report_len += 1;
            return;
        }
        if n >= 5 && b == b'R' && held.contains(&b';') && held.last() != Some(&b';') {
            let body = &held[2..];
            let mut parts = body.split(|&c| c == b';');
            let num = |p: Option<&[u8]>| {
                p.unwrap_or(&[])
                    .iter()
                    .fold(0u32, |a, &d| (a * 10 + u32::from(d - b'0')).min(65_535))
            };
            let (rows, cols) = (num(parts.next()), num(parts.next()));
            self.report_len = 0;
            self.query_pending = false;
            if rows != 0 && cols != 0 {
                self.size = (cols as u16, rows as u16);
                input.resized = Some(self.size);
            }
            return;
        }
        // not a report after all: what was held is ordinary input, and so is this byte (which may start a new match)
        if n == 0 {
            return self.plain(b, input, sink);
        }
        self.replay(input, sink);
        self.byte(b, input, sink);
    }

    fn plain(&mut self, b: u8, input: &mut Input, sink: &mut Sink<'_>) {
        let key = match b {
            0x03 => Some((ttysig::INT, &b"^C\r\n"[..])),
            0x1c => Some((ttysig::QUIT, &b"^\\\r\n"[..])),
            0x1a => Some((ttysig::TSTP, &b"^Z\r\n"[..])),
            _ => None,
        };
        if let Some((signal, echo)) = key.filter(|_| self.mode & mode::ISIG != 0) {
            // (in canonical mode the line is echoed as it is edited, whatever `ECHO` says)
            if self.mode & (mode::ECHO | mode::ICANON) != 0 {
                self.out.push(echo);
            }
            // (a half-typed line is dropped)
            self.editor = LineEditorN::new();
            self.fresh = true;
            input.signals |= signal;
            return;
        }
        // (type-ahead behind a signal key is discarded)
        if input.signals & (ttysig::INT | ttysig::QUIT | ttysig::TSTP) != 0 {
            return;
        }
        if self.mode & mode::ICANON == 0 {
            sink.push(b);
            if self.mode & mode::ECHO != 0 {
                if b == b'\r' || b == b'\n' {
                    self.out.push(b"\r\n");
                } else {
                    self.out.push(&[b]);
                }
            }
            return;
        }
        // (without `ISIG` Ctrl-C is a control byte the editor has no use for)
        if b == 0x03 {
            return;
        }
        if b == 0x04 {
            if self.fresh {
                sink.push(0x04);
            }
            return;
        }
        let out = &mut self.out;
        let ev = self.editor.feed(b, &mut |s| out.push(s));
        match ev {
            Event::Pending => self.fresh = self.editor.line().is_empty(),
            Event::Line => {
                for &c in self.editor.line() {
                    sink.push(c);
                }
                sink.push(b'\n');
                self.fresh = true;
            }
            // (never: 0x03 is taken above)
            Event::Break => self.fresh = true,
        }
    }

    /// Output written by the client: `\n` becomes `\r\n`.
    pub fn client_out(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if b == b'\n' {
                self.out.push(b"\r\n");
            } else {
                self.out.push(&[b]);
            }
        }
    }

    /// Take bytes for the serial line into `to`; returns the count. When the queue is empty and bytes were dropped, the notice goes out first.
    pub fn take_out(&mut self, to: &mut [u8]) -> usize {
        if self.out.ring.is_empty() && self.out.dropped > 0 {
            let dropped = core::mem::replace(&mut self.out.dropped, 0);
            // the notice is not itself droppable (it is short and the queue is empty)
            let _ = write!(self.out, "\r\n[console: {dropped} bytes dropped]\r\n");
        }
        self.out.ring.read(to)
    }

    pub fn has_output(&self) -> bool {
        !self.out.ring.is_empty() || self.out.dropped > 0
    }

    /// `n` bytes taken from the queue could not be delivered and are gone (the serial socket refused them for quota with nothing unread: no event
    /// would say that room is back): they are counted, and the next notice says so.
    pub fn note_dropped(&mut self, n: usize) {
        self.out.drop_count(n);
    }

    /// Bytes dropped since the start.
    pub fn dropped_total(&self) -> u64 {
        self.out.dropped_total
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::string::String;
    use std::vec;
    use std::vec::Vec;

    /// What a chunk of input did: the flags, and what it delivered.
    #[derive(Debug, Default, PartialEq, Eq)]
    struct Got {
        input: Input,
        deliver: Vec<u8>,
    }

    impl core::ops::Deref for Got {
        type Target = Input;
        fn deref(&self) -> &Input {
            &self.input
        }
    }

    fn got(run: impl FnOnce(&mut Ring) -> Input) -> Got {
        let mut ring = Ring::try_new(8192).unwrap();
        let input = run(&mut ring);
        let mut deliver = std::vec![0; ring.len()];
        ring.read(&mut deliver);
        Got { input, deliver }
    }

    fn feed(t: &mut Tty, bytes: &[u8]) -> Got {
        got(|r| t.serial_in(bytes, r))
    }

    fn tty(cap: usize) -> Tty {
        Tty::new(cap).unwrap()
    }

    fn take(t: &mut Tty, max: usize) -> Vec<u8> {
        let mut b = std::vec![0; max];
        let n = t.take_out(&mut b);
        b.truncate(n);
        b
    }

    #[test]
    fn a_ring_keeps_the_order_across_its_end_and_the_newest_when_full() {
        let mut r = Ring::try_new(5).unwrap();
        assert!(r.push(b'a') && r.push(b'b') && r.push(b'c'));
        r.consume(2);
        for b in *b"defg" {
            assert!(r.push(b));
        }
        assert!(!r.push(b'x'), "full");
        assert_eq!(r.len(), 5);
        let mut to = Ring::try_new(4).unwrap();
        r.copy_to(&mut to);
        let mut out = [0u8; 8];
        let n = to.read(&mut out);
        assert_eq!(&out[..n], b"defg");
        r.push_newest(b"hi");
        r.truncate(4);
        let n = r.read(&mut out);
        assert_eq!(&out[..n], b"efgh");
        assert!(r.is_empty() && r.front().is_empty());
    }

    #[test]
    fn what_a_chunk_delivers_goes_in_whole_or_not_at_all() {
        let mut t = tty(1024);
        let mut ring = Ring::try_new(4).unwrap();
        assert_eq!(t.serial_in(b"ab\r", &mut ring).lost, 0);
        assert_eq!(ring.len(), 3);
        assert_eq!(t.serial_in(b"c\rd\r", &mut ring).lost, 4);
        assert_eq!(ring.front(), b"ab\n");
        // and a report that is replayed when its query is given up, the same way
        let mut t = raw();
        t.query_size();
        let _ = t.serial_in(b"\x1b[2", &mut ring);
        assert_eq!(t.cancel_query(&mut ring).lost, 3);
        assert_eq!(ring.front(), b"ab\n");
    }

    #[test]
    fn a_sequence_longer_than_any_report_is_input() {
        let mut t = raw();
        t.query_size();
        let long = b"\x1b[111111111111111111111111111111111111";
        let i = feed(&mut t, long);
        assert_eq!(i.deliver, long);
        assert!(t.query_pending());
    }

    fn drain(t: &mut Tty) -> String {
        let mut s = Vec::new();
        while t.has_output() {
            s.extend(take(t, 7)); // small chunks: chunking must not matter
        }
        String::from_utf8(s).unwrap()
    }

    #[test]
    fn a_line_is_echoed_and_delivered_with_its_newline() {
        let mut t = tty(1024);
        let i = feed(&mut t, b"ls -l\r");
        assert_eq!(i.deliver, b"ls -l\n");
        assert_eq!(i.signals, 0);
        assert_eq!(drain(&mut t), "ls -l\r\n");
    }

    #[test]
    fn crlf_and_lf_each_end_one_line() {
        let mut t = tty(1024);
        assert_eq!(feed(&mut t, b"a\r\nb\nc\r").deliver, b"a\nb\nc\n");
    }

    #[test]
    fn a_line_split_across_reads_is_delivered_once_complete() {
        let mut t = tty(1024);
        assert_eq!(feed(&mut t, b"he").deliver, b"");
        assert_eq!(feed(&mut t, b"llo").deliver, b"");
        assert_eq!(feed(&mut t, b"\r").deliver, b"hello\n");
    }

    #[test]
    fn editing_keys_work() {
        let mut t = tty(1024);
        let i = feed(&mut t, b"abx\x7fc\r");
        assert_eq!(i.deliver, b"abc\n");
        assert_eq!(drain(&mut t), "abx\x08 \x08c\r\n");
        let mut t = tty(1024);
        assert_eq!(feed(&mut t, b"junk\x15ok\r").deliver, b"ok\n");
    }

    #[test]
    fn escape_sequences_are_swallowed() {
        let mut t = tty(1024);
        assert_eq!(feed(&mut t, b"a\x1b[Ab\x1bOPc\r").deliver, b"abc\n");
    }

    #[test]
    fn a_line_is_capped_at_linuxs_canonical_length() {
        let mut t = tty(4096);
        let mut input = std::vec![b'x'; CANON_MAX + 5];
        input.push(b'\r');
        let i = feed(&mut t, &input);
        assert_eq!(
            i.deliver.len(),
            CANON_MAX + 1,
            "the bytes past 4095 are dropped"
        );
        assert_eq!(*i.deliver.last().unwrap(), b'\n');
        // a line of 1000 bytes arrives whole (it was cut at 255)
        let mut t = tty(4096);
        let mut input = std::vec![b'y'; 1000];
        input.push(b'\r');
        let i = feed(&mut t, &input);
        assert_eq!(i.deliver.len(), 1001);
    }

    #[test]
    fn a_terminal_read_stops_at_the_end_of_file_byte() {
        assert_eq!(eof_cut(b""), Cut::Data(0));
        assert_eq!(eof_cut(b"ab\n"), Cut::Data(3));
        // the bytes before the boundary, then the boundary, never the bytes after it
        assert_eq!(eof_cut(b"a\n\x04b\nc\n"), Cut::Data(2));
        assert_eq!(eof_cut(b"\x04b\nc\n"), Cut::Eof);
        assert_eq!(eof_cut(b"\x04"), Cut::Eof);
        // only the first boundary counts: the next read finds the second
        assert_eq!(eof_cut(b"x\x04\x04"), Cut::Data(1));
        // taking what the cut says leaves the rest exactly (the boundary byte is taken alone, as an end of file)
        let stream = b"a\n\x04b\n\x04\x04c";
        let mut at = 0;
        let mut seen: Vec<Option<&[u8]>> = Vec::new();
        while at < stream.len() {
            match eof_cut(&stream[at..]) {
                Cut::Data(k) => {
                    seen.push(Some(&stream[at..at + k]));
                    at += k;
                }
                Cut::Eof => {
                    seen.push(None);
                    at += 1;
                }
            }
        }
        let want: Vec<Option<&[u8]>> = std::vec![
            Some(&b"a\n"[..]),
            None,
            Some(&b"b\n"[..]),
            None,
            None,
            Some(&b"c"[..])
        ];
        assert_eq!(seen, want);
    }

    #[test]
    fn ctrl_d_on_an_empty_line_delivers_one_eof_byte() {
        let mut t = tty(1024);
        let i = feed(&mut t, b"\x04");
        assert_eq!(i.deliver, [0x04]);
        assert_eq!(drain(&mut t), ""); // no echo
                                       // also right after a finished line
        assert_eq!(feed(&mut t, b"x\r\x04").deliver, b"x\n\x04");
        // and after a line that was erased down to nothing
        assert_eq!(feed(&mut t, b"ab\x7f\x7f\x04").deliver, [0x04]);
    }

    #[test]
    fn ctrl_d_in_the_middle_of_a_line_is_ignored() {
        let mut t = tty(1024);
        assert_eq!(feed(&mut t, b"ab\x04c\r").deliver, b"abc\n");
    }

    #[test]
    fn ctrl_c_signals_discards_type_ahead_and_echoes_and_is_no_byte() {
        let mut t = tty(1024);
        let i = feed(&mut t, b"abc\x03def\rghi\r");
        assert_eq!(i.signals, ttysig::INT);
        assert_eq!(i.deliver, b""); // no byte, nothing from the type-ahead
        assert_eq!(drain(&mut t), "abc^C\r\n");
        // the editor is clean afterwards
        assert_eq!(feed(&mut t, b"ok\r").deliver, b"ok\n");
    }

    #[test]
    fn signal_keys_behind_one_another_are_all_kept() {
        // (only data is type-ahead: a key's signal is never lost, the escape key's above all)
        let mut t = tty(1024);
        let i = feed(&mut t, b"\x03x\r\x1c\x1a\x1d");
        assert_eq!(
            i.signals,
            ttysig::INT | ttysig::QUIT | ttysig::TSTP | ttysig::KILL
        );
        assert_eq!(i.deliver, b"");
    }

    #[test]
    fn each_signal_key_in_each_mode_gives_the_signal_or_the_byte() {
        for m in 0..=mode::ALL {
            for (key, signal) in [
                (0x03u8, ttysig::INT),
                (0x1c, ttysig::QUIT),
                (0x1a, ttysig::TSTP),
            ] {
                let mut t = tty(1024);
                switch(&mut t, m);
                let i = feed(&mut t, &[b'a', key, b'b', b'\r']);
                if m & mode::ISIG != 0 {
                    assert_eq!(i.signals, signal, "mode {m} key {key}");
                    // (what was delivered before the key stays; nothing of the key or behind it)
                    let want: &[u8] = if m & mode::ICANON != 0 { b"" } else { b"a" };
                    assert_eq!(i.deliver, want, "mode {m} key {key}");
                } else if m & mode::ICANON != 0 {
                    assert_eq!(i.signals, 0, "mode {m} key {key}");
                    // (a control byte the editor has no use for)
                    assert_eq!(i.deliver, b"ab\n", "mode {m} key {key}");
                } else {
                    assert_eq!(i.signals, 0, "mode {m} key {key}");
                    assert_eq!(i.deliver, [b'a', key, b'b', b'\r'], "mode {m} key {key}");
                }
            }
        }
    }

    #[test]
    fn the_escape_key_is_taken_in_every_mode_and_no_program_sees_it() {
        for m in 0..=mode::ALL {
            let mut t = tty(1024);
            switch(&mut t, m);
            let i = feed(&mut t, b"a\x1db\r");
            assert_eq!(i.signals, ttysig::KILL, "mode {m}");
            // (nothing else changes: the bytes around it are delivered as they are)
            let want: &[u8] = if m & mode::ICANON != 0 {
                b"ab\n"
            } else {
                b"ab\r"
            };
            assert_eq!(i.deliver, want, "mode {m}");
            assert!(!drain(&mut t).contains(']'), "mode {m}: not echoed");
        }
        // inside a size report too
        let mut t = raw();
        t.query_size();
        let i = feed(&mut t, b"\x1b[24;\x1d80R");
        assert_eq!(
            (i.signals, i.resized),
            (ttysig::KILL, Some((80, 24))),
            "{i:?}"
        );
    }

    #[test]
    fn the_escape_key_can_be_another_or_none() {
        let mut t = raw();
        t.set_escape(Some(0x1e));
        let i = feed(&mut t, b"\x1d\x1e");
        assert_eq!(i.signals, ttysig::KILL);
        assert_eq!(i.deliver, b"\x1d");
        t.set_escape(None);
        let i = feed(&mut t, b"\x1d\x1e");
        assert_eq!(i.signals, 0);
        assert_eq!(i.deliver, b"\x1d\x1e");
        // one that is also a signal key is the escape key
        let mut t = tty(1024);
        t.set_escape(Some(0x03));
        assert_eq!(feed(&mut t, b"\x03").signals, ttysig::KILL);
    }

    #[test]
    fn ctrl_d_after_ctrl_c_is_end_of_input() {
        let mut t = tty(1024);
        feed(&mut t, b"x\x03");
        assert_eq!(feed(&mut t, b"\x04").deliver, [0x04]);
    }

    #[test]
    fn client_output_gets_crlf() {
        let mut t = tty(1024);
        t.client_out(b"one\ntwo\n\nend");
        assert_eq!(drain(&mut t), "one\r\ntwo\r\n\r\nend");
    }

    #[test]
    fn echo_and_client_output_interleave_in_arrival_order() {
        let mut t = tty(1024);
        t.client_out(b"$ ");
        feed(&mut t, b"hi\r");
        t.client_out(b"out\n");
        assert_eq!(drain(&mut t), "$ hi\r\nout\r\n");
    }

    #[test]
    fn a_full_queue_drops_the_oldest_and_reports_once_drained() {
        let mut t = tty(10);
        t.client_out(b"0123456789ABCDE"); // 15 bytes, room for 10: "01234" dropped
        assert_eq!(t.dropped_total(), 5);
        assert_eq!(
            drain(&mut t),
            "56789ABCDE\r\n[console: 5 bytes dropped]\r\n"
        );
        assert!(!t.has_output());
        // the report is made once
        t.client_out(b"x");
        assert_eq!(drain(&mut t), "x");
    }

    #[test]
    fn bytes_the_serial_line_refused_are_counted_in_the_notice() {
        let mut t = tty(64);
        t.client_out(b"abc");
        let taken = take(&mut t, 512);
        assert_eq!(taken, b"abc");
        t.note_dropped(taken.len()); // refused for quota with nothing unread: gone
        assert_eq!(t.dropped_total(), 3);
        assert!(t.has_output());
        assert_eq!(drain(&mut t), "\r\n[console: 3 bytes dropped]\r\n");
    }

    #[test]
    fn any_serial_bytes_are_handled() {
        // every byte value in every position of a short stream, with a small queue
        let mut t = tty(32);
        for a in 0..=255u8 {
            for b in 0..=255u8 {
                let i = feed(&mut t, &[a, b, b'x', b'\r']);
                assert!(i.deliver.len() <= 8);
                while t.has_output() {
                    let _ = take(&mut t, 16);
                }
            }
        }
    }

    #[test]
    fn the_queue_never_exceeds_its_cap_whatever_arrives() {
        let mut t = tty(64);
        for _ in 0..1000 {
            t.client_out(b"flood\n");
            feed(&mut t, b"abc\r");
        }
        let mut total = 0;
        while t.has_output() {
            let c = take(&mut t, 1000);
            assert!(c.len() <= 64 + 64); // the cap plus the notice
            total += c.len();
        }
        assert!(total > 0);
    }

    // ---- modes, size, interrupts (UV4) ----

    fn raw() -> Tty {
        let mut t = tty(1024);
        switch(&mut t, mode::RAW);
        t
    }

    #[test]
    fn raw_mode_delivers_every_byte_at_once_and_does_not_echo() {
        let mut t = raw();
        let i = feed(&mut t, b"a\x7f\x1b[A\x04\r\x15");
        assert_eq!(i.deliver, b"a\x7f\x1b[A\x04\r\x15");
        assert_eq!(i.signals, 0);
        assert_eq!(drain(&mut t), "");
    }

    #[test]
    fn cbreak_echoes_and_signals_without_a_byte() {
        let mut t = tty(1024);
        switch(&mut t, mode::CBREAK);
        let i = feed(&mut t, b"ab\rc\x03def");
        assert_eq!(i.deliver, b"ab\rc"); // the key delivers nothing, the type-ahead is dropped
        assert_eq!(i.signals, ttysig::INT);
        assert_eq!(drain(&mut t), "ab\r\nc^C\r\n");
        // and later input works
        assert_eq!(feed(&mut t, b"z").deliver, b"z");
    }

    #[test]
    fn the_quit_and_stop_keys_are_echoed() {
        let mut t = tty(1024);
        assert_eq!(feed(&mut t, b"ab\x1c").signals, ttysig::QUIT);
        assert_eq!(drain(&mut t), "ab^\\\r\n");
        assert_eq!(feed(&mut t, b"cd\x1a").signals, ttysig::TSTP);
        assert_eq!(drain(&mut t), "cd^Z\r\n");
        assert_eq!(feed(&mut t, b"ok\r").deliver, b"ok\n");
    }

    /// The mode changed, and what it delivered of itself.
    fn switch(t: &mut Tty, m: u8) -> Vec<u8> {
        let mut ring = Ring::try_new(64).unwrap();
        assert_eq!(t.set_mode(m, &mut ring), 0);
        let mut out = vec![0; ring.len()];
        ring.read(&mut out);
        out
    }

    #[test]
    fn a_half_typed_line_is_not_lost_by_a_mode_switch() {
        let mut t = tty(1024);
        feed(&mut t, b"ec");
        // (the shell takes the terminal for its own line editor: what was typed is its to read)
        assert_eq!(switch(&mut t, mode::RAW), b"ec");
        assert_eq!(feed(&mut t, b"ho").deliver, b"ho");
        // and nothing of it comes out again
        assert_eq!(switch(&mut t, mode::COOKED), b"");
        // a line already delivered is not moved again (the editor keeps it until the next key)
        assert_eq!(feed(&mut t, b"done\r").deliver, b"done\n");
        assert_eq!(switch(&mut t, mode::RAW), b"");
        assert_eq!(switch(&mut t, mode::COOKED), b"");
        assert_eq!(feed(&mut t, b"ok\r").deliver, b"ok\n");
        // a change that stays canonical keeps the line being edited
        feed(&mut t, b"ha");
        assert_eq!(switch(&mut t, mode::ICANON), b"");
        assert_eq!(feed(&mut t, b"lf\r").deliver, b"half\n");
        switch(&mut t, 0xff); // undefined bits are ignored
        assert_eq!(t.mode(), mode::ALL);
        // no room: the line goes whole or not at all
        let mut t = tty(1024);
        feed(&mut t, b"long");
        let mut small = Ring::try_new(2).unwrap();
        assert_eq!(t.set_mode(mode::RAW, &mut small), 4);
        assert!(small.is_empty());
    }

    #[test]
    fn the_default_size_is_80_by_24_and_set_size_refuses_zero() {
        let mut t = tty(64);
        assert_eq!(t.size(), (80, 24));
        t.set_size(132, 43);
        assert_eq!(t.size(), (132, 43));
        t.set_size(0, 10);
        t.set_size(10, 0);
        assert_eq!(t.size(), (132, 43));
    }

    #[test]
    fn a_size_query_writes_the_probe_and_the_report_is_consumed() {
        let mut t = raw();
        t.query_size();
        assert_eq!(drain(&mut t).as_bytes(), SIZE_QUERY);
        let i = feed(&mut t, b"\x1b[40;132R");
        assert_eq!(i.resized, Some((132, 40)));
        assert!(i.deliver.is_empty());
        assert_eq!(t.size(), (132, 40));
        assert!(!t.query_pending());
        // the same bytes with no query pending are ordinary input
        assert_eq!(feed(&mut t, b"\x1b[41;133R").deliver, b"\x1b[41;133R");
        assert_eq!(t.size(), (132, 40));
    }

    #[test]
    fn a_report_split_across_reads_still_matches() {
        let mut t = raw();
        t.query_size();
        for part in [&b"\x1b"[..], b"[2", b"5;8", b"0"] {
            assert_eq!(feed(&mut t, part), Got::default());
        }
        assert_eq!(feed(&mut t, b"R").resized, Some((80, 25)));
    }

    #[test]
    fn a_non_report_escape_sequence_during_a_query_is_replayed_as_input() {
        let mut t = raw();
        t.query_size();
        let i = feed(&mut t, b"\x1b[Ax");
        assert_eq!(i.deliver, b"\x1b[Ax");
        assert_eq!(i.resized, None);
        assert!(t.query_pending());
        // a malformed report, and a real one right behind it
        let i = feed(&mut t, b"\x1b[1;;R\x1b[24;80R");
        assert_eq!(i.deliver, b"\x1b[1;;R");
        assert_eq!(i.resized, Some((80, 24)));
        // a lone ESC held when the query is cancelled comes out as input
        t.query_size();
        assert_eq!(feed(&mut t, b"\x1b[2"), Got::default());
        let c = got(|r| t.cancel_query(r));
        assert_eq!(c.deliver, b"\x1b[2");
        assert!(!t.query_pending());
    }

    #[test]
    fn a_zero_report_changes_nothing_but_ends_the_query() {
        let mut t = raw();
        t.query_size();
        let i = feed(&mut t, b"\x1b[0;0R");
        assert_eq!(i.resized, None);
        assert!(i.deliver.is_empty());
        assert_eq!(t.size(), (80, 24));
        assert!(!t.query_pending());
    }

    #[test]
    fn huge_numbers_in_a_report_saturate_instead_of_overflowing() {
        let mut t = raw();
        t.query_size();
        let i = feed(&mut t, b"\x1b[99999999999;1R");
        assert_eq!(i.resized, Some((1, 65535)));
    }

    #[test]
    fn any_bytes_in_any_mode_during_a_query_are_handled() {
        for m in 0..=mode::ALL {
            let mut t = tty(64);
            switch(&mut t, m);
            for a in 0..=255u8 {
                t.query_size();
                for b in [0x1b, b'[', b'1', b';', b'R', 0x03, a] {
                    let _ = feed(&mut t, &[a, b, b'R']);
                }
                while t.has_output() {
                    let _ = take(&mut t, 64);
                }
            }
        }
    }
}
