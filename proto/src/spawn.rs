//! The spawn protocol (UV8, OD118): how a program asks the shell that started it to start another program.
//!
//! One request, one reply, on the channel a program holds as `Role::ServiceSpawn` (it exists only if the starter granted it).
//! The request carries the argument vector, the extra environment and three handles: the new program's standard input,
//! output and error (the requester passes duplicates; what it does not hold it cannot give). A standard stream that is a **file** (STR9) is two handles, its
//! connection and its **stream** (the same kernel object the requester holds, so the offset and the append flag are shared): a `flags` bit per standard stream says that a
//! second handle follows, and the streams come after the three standard handles, in the order stdin, stdout, stderr (those whose bit is set), then **the descriptor bundle** if
//! `flags` bit 4 is set (DSC2, OD428: one channel end holding the starter's open descriptions, `fdbundle`; the shell passes it on unread as `Role::Descriptors`), and before the strings' VMO. The reply carries the status and,
//! on success, a process handle (WAIT, INSPECT, KILL, TRANSFER) the requester waits on and reads the exit code from.
//!
//! Request (version 2, LLIM3, OD408): `txid:u32, op:u16 (1), reserved:u16 (0), nargs:u32, nenv:u32, strings_len:u32, flags:u32`, then the
//! program's name (`len:u32` and bytes), then `nargs` argument strings (`argv`, whose first is what the program sees as its own name: an
//! applet name for `busybox`, say) and `nenv` environment strings, each `len:u32` and that many bytes: inline (`strings_len` bytes) or, with
//! `flags` bit 0, in a VMO the request carries as its fourth handle. The arguments are held to Linux's `ARG_MAX` (2 MiB, counted as `execve`
//! counts) and `MAX_ARG_STRLEN`. Reply: `txid:u32, status:i32` (the launcher's reply shape).

use crate::{rd_u16, rd_u32, startup, Enc};
use falloc::{FVec, NoMemory};

pub const OP_SPAWN: u16 = 1;
/// Send a signal to a program in the asker's chain: `txid:u32, op:u16 (2), reserved:u16 (0), pid:u32, sig:u32`.
pub const OP_SIGNAL: u16 = 2;
pub const SIGNAL_BYTES: usize = 16;
/// The terminal, for a program that is the foreground job: `txid:u32, op:u16 (3), what:u16, value:u32, reserved:u32 (0)`. The reply
/// is the spawn reply with the answer in its last field. `what`: `TERM_GET_MODE` (the answer is `proto::console::mode` bits),
/// `TERM_GET_SIZE` (`cols | rows << 16`), `TERM_SET_MODE` (`value` is the mode bits). The shell puts the mode back when the job ends.
pub const OP_TERM: u16 = 3;
pub const TERM_BYTES: usize = 16;
pub const TERM_GET_MODE: u16 = 1;
pub const TERM_GET_SIZE: u16 = 2;
pub const TERM_SET_MODE: u16 = 3;
/// Bytes of a request before the program name: `txid:u32, op:u16, reserved:u16, nargs:u32, nenv:u32, strings_len:u32, flags:u32`.
pub const HEADER: usize = 24;
/// The handles a request carries at least: stdin, stdout, stderr.
pub const HANDLES: usize = 3;
/// `flags` bit 1, 2 and 3: the standard input's, output's and error's **stream** follows the three handles (STR9).
pub const FLAG_STDIN_STREAM: u32 = 2;
pub const FLAG_STDOUT_STREAM: u32 = 4;
pub const FLAG_STDERR_STREAM: u32 = 8;
/// The bits of the standard streams' streams.
pub const FLAGS_STREAMS: u32 = FLAG_STDIN_STREAM | FLAG_STDOUT_STREAM | FLAG_STDERR_STREAM;
/// `flags` bit 4: the request carries the descriptor bundle (DSC2), one handle after the streams and before the strings' VMO.
pub const FLAG_BUNDLE: u32 = 16;
/// The most handles a request carries: the three, their streams, the bundle and the strings' VMO.
pub const MAX_HANDLES: usize = HANDLES + 3 + 1 + 1;

/// How many handles a request with these stream bits (`flags & FLAGS_STREAMS`) carries: the three, a stream for each bit set, the bundle if `bundle`, and the strings' VMO if `in_vmo`.
pub const fn handle_count(streams: u32, bundle: bool, in_vmo: bool) -> usize {
    HANDLES + (streams & FLAGS_STREAMS).count_ones() as usize + bundle as usize + in_vmo as usize
}
/// `flags` bit 0: the strings are in a VMO, the request's fourth handle (read with `vmo_read`, `strings_len` bytes), not inline.
pub const FLAG_STRINGS_VMO: u32 = 1;
/// The most bytes of a request that carries its strings inline: one channel message.
pub const MAX_BYTES: usize = abi::limits::MAX_MSG_BYTES;
/// The handles of a request whose strings are in a VMO.
pub const HANDLES_WITH_VMO: usize = HANDLES + 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request<'a> {
    pub txid: u32,
    /// The `FLAG_*_STREAM` bits: which standard streams are followed by their stream handle.
    pub streams: u32,
    /// The request carries the descriptor bundle ([`FLAG_BUNDLE`]).
    pub bundle: bool,
    /// The program, by the name the shell knows commands by.
    pub prog: &'a [u8],
    pub args: Strings<'a>,
    pub env: Strings<'a>,
}

/// The strings of a request, read one at a time from the bytes (their lengths were all checked when the request was decoded): nothing is copied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Strings<'a> {
    rest: &'a [u8],
    left: usize,
}

impl<'a> Strings<'a> {
    /// The strings that are left.
    pub fn len(&self) -> usize {
        self.left
    }

    pub fn is_empty(&self) -> bool {
        self.left == 0
    }
}

impl<'a> Iterator for Strings<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        if self.left == 0 {
            return None;
        }
        let n = rd_u32(self.rest, 0)? as usize;
        let s = self.rest.get(4..4 + n)?;
        self.rest = &self.rest[4 + n..];
        self.left -= 1;
        Some(s)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.left, Some(self.left))
    }
}

impl ExactSizeIterator for Strings<'_> {}

/// A request whose strings may not have been read yet: [`decode_head`]'s answer. The strings are `inline` (all of them) or, when `in_vmo`, the
/// first `strings_len` bytes of the request's fourth handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head<'a> {
    pub txid: u32,
    /// The `FLAG_*_STREAM` bits (see [`Request::streams`]).
    pub streams: u32,
    /// The request carries the descriptor bundle (see [`Request::bundle`]).
    pub bundle: bool,
    pub prog: &'a [u8],
    pub nargs: usize,
    pub nenv: usize,
    pub strings_len: usize,
    pub in_vmo: bool,
    pub inline: &'a [u8],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnError {
    TooShort,
    BadOp,
    TooMany,
    /// The arguments are over [`startup::ARG_MAX`] (by Linux's count), a string over [`startup::ARG_STRLEN_MAX`], or the request over what one
    /// message or [`startup::BLOCK_MAX`] bounds: the shell answers `file::status::ARG_TOO_BIG` (E2BIG).
    TooBig,
    /// Trailing bytes, or no program name.
    BadLength,
    /// [`decode`] of a request whose strings are in a VMO: use [`decode_head`].
    BlockMissing,
    /// The request could not be built: the heap refused its room (nothing was written).
    NoMemory,
}

impl From<NoMemory> for SpawnError {
    fn from(_: NoMemory) -> SpawnError {
        SpawnError::NoMemory
    }
}

/// An encoded request: inline, or a head and the strings for the VMO (the request's fourth handle).
#[derive(Debug, PartialEq, Eq)]
pub enum Encoded {
    Inline(FVec<u8>),
    Split { head: FVec<u8>, strings: FVec<u8> },
}

impl Encoded {
    /// The request bytes (the head of a split one).
    pub fn bytes(&self) -> &[u8] {
        match self {
            Encoded::Inline(b) => b,
            Encoded::Split { head, .. } => head,
        }
    }
}

/// The arguments' size by Linux's rule (see [`startup::arg_size`]), `None` when it is over [`startup::ARG_MAX`] or a string is
/// [`startup::ARG_STRLEN_MAX`] bytes or more.
fn check_args<'a>(
    prog: &[u8],
    strings: impl Iterator<Item = &'a [u8]> + Clone,
) -> Result<(), SpawnError> {
    if prog.len() >= startup::ARG_STRLEN_MAX
        || strings.clone().any(|s| s.len() >= startup::ARG_STRLEN_MAX)
        || startup::arg_size(prog.len(), strings) > startup::ARG_MAX
    {
        return Err(SpawnError::TooBig);
    }
    Ok(())
}

impl SpawnError {
    /// What the shell answers a refused request with, and whether it keeps the connection: over the arguments' bounds (`TooBig`) it is
    /// `file::status::ARG_TOO_BIG` (the requester's `E2BIG`) and the channel is fine; any other fault is `BAD_REQUEST` and the channel ends.
    pub fn refusal(&self) -> (i32, bool) {
        match self {
            SpawnError::TooBig => (crate::file::status::ARG_TOO_BIG, true),
            _ => (crate::file::status::BAD_REQUEST, false),
        }
    }
}

pub fn encode(
    txid: u32,
    prog: &[u8],
    args: &[&[u8]],
    env: &[&[u8]],
) -> Result<Encoded, SpawnError> {
    encode_with_streams(txid, prog, args, env, 0)
}

/// [`encode`] for a request whose standard streams that are files carry their stream handle too: `streams` is the `FLAG_*_STREAM` bits (any other bit is `BadOp`).
pub fn encode_with_streams(
    txid: u32,
    prog: &[u8],
    args: &[&[u8]],
    env: &[&[u8]],
    streams: u32,
) -> Result<Encoded, SpawnError> {
    encode_with(txid, prog, args, env, streams, false)
}

/// [`encode_with_streams`] for a request that may carry the descriptor bundle (`bundle`: [`FLAG_BUNDLE`]).
pub fn encode_with(
    txid: u32,
    prog: &[u8],
    args: &[&[u8]],
    env: &[&[u8]],
    streams: u32,
    bundle: bool,
) -> Result<Encoded, SpawnError> {
    if streams & !FLAGS_STREAMS != 0 {
        return Err(SpawnError::BadOp);
    }
    if prog.is_empty() {
        return Err(SpawnError::BadLength);
    }
    check_args(prog, args.iter().chain(env).copied())?;
    let strings_len: usize = args.iter().chain(env).map(|s| 4 + s.len()).sum();
    let in_vmo = strings_len > startup::INLINE_STRINGS;
    let head_len = HEADER + 4 + prog.len();
    // (the head is always inline: a program's name of 131,071 bytes with it can be over a message)
    if in_vmo {
        if strings_len > startup::BLOCK_MAX || head_len > MAX_BYTES {
            return Err(SpawnError::TooBig);
        }
    } else if head_len + strings_len > MAX_BYTES {
        return Err(SpawnError::TooBig);
    }
    let put_head = |w: &mut Enc<'_>| {
        w.u32(txid)
            .u16(OP_SPAWN)
            .u16(0)
            .u32(args.len() as u32)
            .u32(env.len() as u32)
            .u32(strings_len as u32)
            .u32(
                streams
                    | if bundle { FLAG_BUNDLE } else { 0 }
                    | if in_vmo { FLAG_STRINGS_VMO } else { 0 },
            )
            .u32(prog.len() as u32)
            .bytes(prog);
    };
    let put_strings = |w: &mut Enc<'_>| {
        for s in args.iter().chain(env) {
            w.u32(s.len() as u32).bytes(s);
        }
    };
    let mut out = FVec::new();
    if !in_vmo {
        // (one reservation for the head and the strings after it)
        let mut w = Enc::new(&mut out, head_len + strings_len)?;
        put_head(&mut w);
        put_strings(&mut w);
        w.done()?;
        return Ok(Encoded::Inline(out));
    }
    let mut w = Enc::new(&mut out, head_len)?;
    put_head(&mut w);
    w.done()?;
    let mut strings = FVec::new();
    let mut w = Enc::new(&mut strings, strings_len)?;
    put_strings(&mut w);
    w.done()?;
    Ok(Encoded::Split { head: out, strings })
}

/// [`encode`] for a request that must be inline (a fixed small one): `TooBig` if its strings would need a VMO.
pub fn encode_inline(
    txid: u32,
    prog: &[u8],
    args: &[&[u8]],
    env: &[&[u8]],
) -> Result<FVec<u8>, SpawnError> {
    match encode(txid, prog, args, env)? {
        Encoded::Inline(b) => Ok(b),
        Encoded::Split { .. } => Err(SpawnError::TooBig),
    }
}

/// Decode and check everything but the strings' own content: the counts, where the strings are and the program's name.
pub fn decode_head(b: &[u8]) -> Result<Head<'_>, SpawnError> {
    if b.len() < HEADER + 4 {
        return Err(SpawnError::TooShort);
    }
    if b.len() > MAX_BYTES {
        return Err(SpawnError::TooBig);
    }
    if rd_u16(b, 4) != Some(OP_SPAWN) || rd_u16(b, 6) != Some(0) {
        return Err(SpawnError::BadOp);
    }
    let nargs = rd_u32(b, 8).ok_or(SpawnError::TooShort)? as usize;
    let nenv = rd_u32(b, 12).ok_or(SpawnError::TooShort)? as usize;
    let strings_len = rd_u32(b, 16).ok_or(SpawnError::TooShort)? as usize;
    let flags = rd_u32(b, 20).ok_or(SpawnError::TooShort)?;
    if flags & !(FLAG_STRINGS_VMO | FLAGS_STREAMS | FLAG_BUNDLE) != 0 {
        return Err(SpawnError::BadOp);
    }
    let streams = flags & FLAGS_STREAMS;
    let bundle = flags & FLAG_BUNDLE != 0;
    let in_vmo = flags & FLAG_STRINGS_VMO != 0;
    if strings_len > startup::BLOCK_MAX {
        return Err(SpawnError::TooBig);
    }
    // the cost of the arguments is at least the strings and 5 bytes a string (its length word is 4, and the count of Linux's own is 9): over ARG_MAX before any read
    if strings_len > startup::ARG_MAX
        || nargs
            .checked_add(nenv)
            .and_then(|n| n.checked_mul(9))
            .is_none_or(|n| n > startup::ARG_MAX)
    {
        return Err(SpawnError::TooBig);
    }
    // each string is at least its length word: the counts cannot ask for more than the strings hold
    if nargs
        .checked_add(nenv)
        .and_then(|n| n.checked_mul(4))
        .is_none_or(|n| n > strings_len)
    {
        return Err(SpawnError::BadLength);
    }
    let n = rd_u32(b, HEADER).ok_or(SpawnError::TooShort)? as usize;
    if n >= startup::ARG_STRLEN_MAX {
        return Err(SpawnError::TooBig);
    }
    let end = (HEADER + 4).checked_add(n).ok_or(SpawnError::TooShort)?;
    let prog = b.get(HEADER + 4..end).ok_or(SpawnError::TooShort)?;
    if prog.is_empty() {
        return Err(SpawnError::BadLength);
    }
    let inline = &b[end..];
    if in_vmo {
        if !inline.is_empty() {
            return Err(SpawnError::BadLength);
        }
    } else if inline.len() != strings_len {
        return Err(SpawnError::BadLength);
    }
    Ok(Head {
        txid: rd_u32(b, 0).ok_or(SpawnError::TooShort)?,
        streams,
        bundle,
        prog,
        nargs,
        nenv,
        strings_len,
        in_vmo,
        inline,
    })
}

impl Head<'_> {
    /// How many handles the request carries (see [`handle_count`]).
    pub fn handle_count(&self) -> usize {
        handle_count(self.streams, self.bundle, self.in_vmo)
    }
}

impl Request<'_> {
    /// How many handles the request carries (its strings are inline).
    pub fn handle_count(&self) -> usize {
        handle_count(self.streams, self.bundle, false)
    }
}

impl<'a> Head<'a> {
    /// The request, given the strings (`block`: exactly `strings_len` bytes: [`Head::inline`] or what was read from the VMO). Checks every string
    /// against [`startup::ARG_STRLEN_MAX`] and the whole against [`startup::ARG_MAX`] (Linux's count, with the program's name).
    pub fn with_strings(&self, block: &'a [u8]) -> Result<Request<'a>, SpawnError> {
        if block.len() != self.strings_len {
            return Err(SpawnError::BadLength);
        }
        let mut at = 0;
        let take = |at: &mut usize| -> Result<&'a [u8], SpawnError> {
            let n = rd_u32(block, *at).ok_or(SpawnError::TooShort)? as usize;
            if n >= startup::ARG_STRLEN_MAX {
                return Err(SpawnError::TooBig);
            }
            let s = block
                .get(*at + 4..*at + 4 + n)
                .ok_or(SpawnError::TooShort)?;
            *at += 4 + n;
            Ok(s)
        };
        let args_at = at;
        let mut cost = startup::arg_size(self.prog.len(), core::iter::empty());
        for _ in 0..self.nargs {
            let s = take(&mut at)?;
            cost = cost.saturating_add(startup::arg_cost(s.len()));
        }
        let env_at = at;
        for _ in 0..self.nenv {
            let s = take(&mut at)?;
            cost = cost.saturating_add(startup::arg_cost(s.len()));
        }
        if at != block.len() {
            return Err(SpawnError::BadLength);
        }
        if cost > startup::ARG_MAX {
            return Err(SpawnError::TooBig);
        }
        Ok(Request {
            txid: self.txid,
            streams: self.streams,
            bundle: self.bundle,
            prog: self.prog,
            args: Strings {
                rest: &block[args_at..],
                left: self.nargs,
            },
            env: Strings {
                rest: &block[env_at..],
                left: self.nenv,
            },
        })
    }
}

/// Decode a request that carries its strings inline (one with `FLAG_STRINGS_VMO` is `BlockMissing`).
pub fn decode(b: &[u8]) -> Result<Request<'_>, SpawnError> {
    let h = decode_head(b)?;
    if h.in_vmo {
        return Err(SpawnError::BlockMissing);
    }
    h.with_strings(h.inline)
}

/// The reply to a spawn: `txid:u32, status:i32, pid:u32` (the new program's pid, 0 on failure), and on success its process
/// handle. The reply to a signal request is the same shape with pid 0.
pub fn encode_reply(txid: u32, status: i32, pid: u32) -> Result<FVec<u8>, NoMemory> {
    crate::new_buf(|out| encode_reply_into(out, txid, status, pid))
}

/// [`encode_reply`] into a buffer the caller keeps (appended to; `NoMemory` leaves it as it was).
pub fn encode_reply_into(
    out: &mut FVec<u8>,
    txid: u32,
    status: i32,
    pid: u32,
) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, 12)?;
    e.u32(txid).i32(status).u32(pid);
    e.done()
}

pub fn decode_reply(b: &[u8]) -> Option<(u32, i32, u32)> {
    if b.len() != 12 {
        return None;
    }
    Some((rd_u32(b, 0)?, rd_u32(b, 4)? as i32, rd_u32(b, 8)?))
}

pub fn encode_signal(txid: u32, pid: u32, sig: u32) -> Result<FVec<u8>, NoMemory> {
    crate::new_buf(|out| encode_signal_into(out, txid, pid, sig))
}

/// [`encode_signal`] into a buffer the caller keeps (appended to; `NoMemory` leaves it as it was).
pub fn encode_signal_into(
    out: &mut FVec<u8>,
    txid: u32,
    pid: u32,
    sig: u32,
) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, SIGNAL_BYTES)?;
    e.u32(txid).u16(OP_SIGNAL).u16(0).u32(pid).u32(sig);
    e.done()
}

/// A request a program sends the shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message<'a> {
    Spawn(Request<'a>),
    /// A spawn request whose strings are in the VMO it carries as its fourth handle (read them, then [`Head::with_strings`]).
    SpawnSplit(Head<'a>),
    Signal {
        txid: u32,
        pid: u32,
        sig: u32,
    },
    Term {
        txid: u32,
        what: u16,
        value: u32,
    },
}

pub fn encode_term(txid: u32, what: u16, value: u32) -> Result<FVec<u8>, NoMemory> {
    crate::new_buf(|out| encode_term_into(out, txid, what, value))
}

/// [`encode_term`] into a buffer the caller keeps (appended to; `NoMemory` leaves it as it was).
pub fn encode_term_into(
    out: &mut FVec<u8>,
    txid: u32,
    what: u16,
    value: u32,
) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, TERM_BYTES)?;
    e.u32(txid).u16(OP_TERM).u16(what).u32(value).u32(0);
    e.done()
}

pub fn decode_message(b: &[u8]) -> Result<Message<'_>, SpawnError> {
    if rd_u16(b, 4) == Some(OP_TERM) {
        if b.len() != TERM_BYTES || rd_u32(b, 12) != Some(0) {
            return Err(SpawnError::BadLength);
        }
        return Ok(Message::Term {
            txid: rd_u32(b, 0).ok_or(SpawnError::TooShort)?,
            what: rd_u16(b, 6).ok_or(SpawnError::TooShort)?,
            value: rd_u32(b, 8).ok_or(SpawnError::TooShort)?,
        });
    }
    if rd_u16(b, 4) == Some(OP_SIGNAL) {
        if b.len() != SIGNAL_BYTES || rd_u16(b, 6) != Some(0) {
            return Err(SpawnError::BadLength);
        }
        return Ok(Message::Signal {
            txid: rd_u32(b, 0).ok_or(SpawnError::TooShort)?,
            pid: rd_u32(b, 8).ok_or(SpawnError::TooShort)?,
            sig: rd_u32(b, 12).ok_or(SpawnError::TooShort)?,
        });
    }
    let h = decode_head(b)?;
    if h.in_vmo {
        return Ok(Message::SpawnSplit(h));
    }
    h.with_strings(h.inline).map(Message::Spawn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    fn inline(e: Encoded) -> Vec<u8> {
        match e {
            Encoded::Inline(b) => b.to_vec(),
            Encoded::Split { .. } => panic!("split"),
        }
    }

    #[test]
    fn round_trip() {
        let b = inline(encode(7, b"busybox", &[b"echo", b"hi"], &[b"A=1"]).unwrap());
        let r = decode(&b).unwrap();
        assert_eq!(r.txid, 7);
        assert_eq!(r.prog, b"busybox");
        assert_eq!(r.args.collect::<Vec<_>>(), [&b"echo"[..], b"hi"]);
        assert_eq!(r.env.collect::<Vec<_>>(), [&b"A=1"[..]]);
    }

    #[test]
    fn spawn_v2_golden_bytes() {
        let b = inline(encode(7, b"ls", &[b"ls", b"-l"], &[b"A=1"]).unwrap());
        let mut want = Vec::new();
        want.extend_from_slice(&7u32.to_le_bytes());
        want.extend_from_slice(&[1, 0, 0, 0]); // op 1, reserved 0
        for v in [2u32, 1, 4 + 2 + 4 + 2 + 4 + 3, 0, 2] {
            want.extend_from_slice(&v.to_le_bytes());
        }
        want.extend_from_slice(b"ls");
        for s in [&b"ls"[..], b"-l", b"A=1"] {
            want.extend_from_slice(&(s.len() as u32).to_le_bytes());
            want.extend_from_slice(s);
        }
        assert_eq!(b, want);
    }

    #[test]
    fn standard_streams_that_are_files_carry_their_stream() {
        // no bit: the three handles, as ever, and the same bytes as `encode`
        let plain = inline(encode(7, b"ls", &[b"ls"], &[]).unwrap());
        let none = inline(encode_with_streams(7, b"ls", &[b"ls"], &[], 0).unwrap());
        assert_eq!(plain, none);
        assert_eq!(decode(&plain).unwrap().handle_count(), 3);
        // stdout and stderr: golden flags word, and five handles
        let b = inline(
            encode_with_streams(
                7,
                b"ls",
                &[b"ls"],
                &[],
                FLAG_STDOUT_STREAM | FLAG_STDERR_STREAM,
            )
            .unwrap(),
        );
        assert_eq!(b[20..24], 12u32.to_le_bytes());
        let r = decode(&b).unwrap();
        assert_eq!(r.streams, 12);
        assert_eq!(r.handle_count(), 5);
        assert_eq!(handle_count(FLAGS_STREAMS, true, true), MAX_HANDLES);
        assert_eq!(handle_count(FLAG_STDIN_STREAM, false, true), 5);
        assert_eq!(handle_count(0, false, true), HANDLES_WITH_VMO);
        // a bit that is not a stream's is refused by the encoder and the decoder
        assert_eq!(
            encode_with_streams(7, b"ls", &[], &[], 16),
            Err(SpawnError::BadOp)
        );
        // the bundle is one more handle, after the streams and before the strings' VMO
        let b = inline(encode_with(7, b"ls", &[b"ls"], &[], FLAG_STDOUT_STREAM, true).unwrap());
        assert_eq!(b[20..24], (FLAG_STDOUT_STREAM | FLAG_BUNDLE).to_le_bytes());
        let r = decode(&b).unwrap();
        assert!(r.bundle);
        assert_eq!(r.handle_count(), 5);
        assert_eq!(handle_count(0, true, false), 4);
        assert_eq!(handle_count(0, true, true), 5);
        // with the strings in a VMO the stream bits and the VMO flag are both in the head
        let big: Vec<Vec<u8>> = (0..5000u32)
            .map(|i| alloc::format!("argument-{i}").into_bytes())
            .collect();
        let a: Vec<&[u8]> = big.iter().map(|v| &v[..]).collect();
        let Encoded::Split { head, .. } =
            encode_with_streams(1, b"p", &a, &[], FLAG_STDIN_STREAM).unwrap()
        else {
            panic!("inline")
        };
        let Ok(Message::SpawnSplit(h)) = decode_message(&head) else {
            panic!("not split")
        };
        assert_eq!((h.streams, h.in_vmo, h.handle_count()), (2, true, 5));
    }

    #[test]
    fn refuses_what_is_malformed() {
        assert_eq!(encode(1, b"", &[], &[]), Err(SpawnError::BadLength));
        let good = inline(encode(1, b"x", &[b"x"], &[]).unwrap());
        for cut in 0..good.len() {
            assert!(decode(&good[..cut]).is_err(), "cut {cut}");
        }
        let mut longer = good.clone();
        longer.push(0);
        assert_eq!(decode(&longer), Err(SpawnError::BadLength));
        let mut op = good.clone();
        op[4] = 2;
        assert_eq!(decode(&op), Err(SpawnError::BadOp));
        // a request with no argv is fine (the program's name is its own); one with an empty program name is not
        assert_eq!(
            decode(&inline(encode(1, b"x", &[], &[]).unwrap()))
                .unwrap()
                .args
                .len(),
            0
        );
        let mut noname = good.clone();
        noname[HEADER..HEADER + 4].copy_from_slice(&[0; 4]);
        assert!(decode(&noname).is_err());
        let big = alloc::vec![0u8; startup::ARG_STRLEN_MAX];
        assert_eq!(encode(1, b"x", &[&big], &[]), Err(SpawnError::TooBig));
        let ok = alloc::vec![b'a'; startup::ARG_STRLEN_MAX - 1];
        assert!(encode(1, b"x", &[&ok], &[]).is_ok());
        // unknown flag bits (2, 4 and 8 are the streams', 16 the bundle's)
        let mut flags = good.clone();
        flags[20] = 32;
        assert_eq!(decode(&flags), Err(SpawnError::BadOp));
    }

    #[test]
    fn counts_cannot_exceed_what_the_strings_hold() {
        let mut good = inline(encode(1, b"x", &[b"x"], &[]).unwrap());
        good[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode(&good).is_err());
        assert!(decode_head(&good).is_err());
    }

    #[test]
    fn spawn_request_carries_100000_arguments_in_a_vmo() {
        let args: Vec<Vec<u8>> = (0..100_000u32)
            .map(|i| alloc::format!("a{i}").into_bytes())
            .collect();
        let env: Vec<Vec<u8>> = (0..1000u32)
            .map(|i| alloc::format!("E{i}={}", "v".repeat(500)).into_bytes())
            .collect();
        let a: Vec<&[u8]> = args.iter().map(|v| &v[..]).collect();
        let e: Vec<&[u8]> = env.iter().map(|v| &v[..]).collect();
        let Encoded::Split { head, strings } = encode(5, b"prog", &a, &e).unwrap() else {
            panic!("inline");
        };
        // the head alone does not decode (its strings are elsewhere); with them it does
        assert_eq!(decode(&head), Err(SpawnError::BlockMissing));
        let Ok(Message::SpawnSplit(h)) = decode_message(&head) else {
            panic!("not split")
        };
        assert!(h.in_vmo && h.strings_len == strings.len());
        let r = h.with_strings(&strings).unwrap();
        assert_eq!(r.args.collect::<Vec<_>>(), a);
        assert_eq!(r.env.collect::<Vec<_>>(), e);
        // a short block is refused, a long one too
        assert!(h.with_strings(&strings[1..]).is_err());
        let mut longer = strings.to_vec();
        longer.push(0);
        assert!(h.with_strings(&longer).is_err());
    }

    /// Linux's count: the path and its NUL, then every string, its NUL and 8 bytes of pointer.
    fn built(total: usize) -> (Vec<Vec<u8>>, usize) {
        // arguments of 131,000 bytes (a whole number of them, then one that makes up the rest)
        let mut left = total - (4 + 1); // "prog" and its NUL
        let mut v = Vec::new();
        while left > 0 {
            let cost = left.min(131_000 + 9);
            assert!(cost >= 9);
            v.push(alloc::vec![b'a'; cost - 9]);
            left -= cost;
        }
        (v, total)
    }

    #[test]
    fn arg_max_boundary_is_exactly_two_mib() {
        let (v, _) = built(startup::ARG_MAX);
        let a: Vec<&[u8]> = v.iter().map(|x| &x[..]).collect();
        assert_eq!(startup::arg_size(4, a.iter().copied()), startup::ARG_MAX);
        let r = inline_or_split(encode(1, b"prog", &a, &[]).unwrap());
        assert!(r.is_some());
        let (v, _) = built(startup::ARG_MAX + 1);
        let a: Vec<&[u8]> = v.iter().map(|x| &x[..]).collect();
        assert_eq!(encode(1, b"prog", &a, &[]), Err(SpawnError::TooBig));
        // a decoder refuses a hand-made request one byte over, too
        let (v, _) = built(startup::ARG_MAX);
        let mut a: Vec<Vec<u8>> = v;
        a.last_mut().unwrap().push(b'a');
        let strings_len: usize = a.iter().map(|s| 4 + s.len()).sum();
        let mut head = Vec::new();
        head.extend_from_slice(&1u32.to_le_bytes());
        head.extend_from_slice(&[1, 0, 0, 0]);
        for x in [a.len() as u32, 0, strings_len as u32, FLAG_STRINGS_VMO, 4] {
            head.extend_from_slice(&x.to_le_bytes());
        }
        head.extend_from_slice(b"prog");
        let mut block = Vec::new();
        for s in &a {
            block.extend_from_slice(&(s.len() as u32).to_le_bytes());
            block.extend_from_slice(s);
        }
        let h = decode_head(&head).unwrap();
        assert_eq!(h.with_strings(&block), Err(SpawnError::TooBig));
    }

    fn inline_or_split(e: Encoded) -> Option<usize> {
        Some(match e {
            Encoded::Inline(b) => b.len(),
            Encoded::Split { strings, .. } => strings.len(),
        })
    }

    #[test]
    fn never_panics_on_mutations() {
        let good =
            inline(encode(9, b"find", &[b"find", b"-name", b"a"], &[b"K=V", b"X="]).unwrap());
        for i in 0..good.len() {
            for v in [0u8, 1, 0x7f, 0xff] {
                let mut m = good.clone();
                m[i] = v;
                let _ = decode(&m);
                let _ = decode_message(&m);
            }
        }
    }

    #[test]
    fn replies_and_signals_round_trip() {
        assert_eq!(
            decode_reply(&encode_reply(5, -3, 9).unwrap()),
            Some((5, -3, 9))
        );
        assert_eq!(decode_reply(&[0; 8]), None);
        let m = encode_signal(4, 77, 15).unwrap().to_vec();
        assert_eq!(
            decode_message(&m),
            Ok(Message::Signal {
                txid: 4,
                pid: 77,
                sig: 15
            })
        );
        for cut in 0..m.len() {
            assert!(decode_message(&m[..cut]).is_err(), "cut {cut}");
        }
        let mut longer = m.clone();
        longer.push(0);
        assert!(decode_message(&longer).is_err());
        let t = encode_term(6, TERM_SET_MODE, 5).unwrap().to_vec();
        assert_eq!(
            decode_message(&t),
            Ok(Message::Term {
                txid: 6,
                what: TERM_SET_MODE,
                value: 5
            })
        );
        for cut in 0..t.len() {
            assert!(decode_message(&t[..cut]).is_err(), "cut {cut}");
        }
        let mut dirty = t.clone();
        dirty[12] = 1;
        assert!(decode_message(&dirty).is_err());
        let sp = inline(encode(1, b"x", &[b"x"], &[]).unwrap());
        assert!(matches!(decode_message(&sp), Ok(Message::Spawn(_))));
    }
}
