//! A descriptor bundle's channel (DSC2, OD428; S4-SPEC, the amendments of 2026-12-20 (second) and 2026-12-30 (sixth)): the messages `fdbundle::Writer` made, written into a
//! channel with room for them, whose other end is what a start carries (the role `Descriptors`). [`seal`] is the one place that does it, for the C library (which makes
//! the records from its descriptor table) and for a program without that table; [`standard`] is that program's common case.

use abi::rights::Rights;
use fdbundle::{End, FileEnd, Given, Message, Way, Writer};

use crate::sys;

/// What the cost of a message in the channel's queue is beyond its bytes: an upper bound of the kernel's per-message overhead, and of what each handle costs
/// (`kcore::ipc::MSG_OVERHEAD` and `HANDLE_COST`; the capacity is a limit, and charges nothing, so a generous one costs nothing).
const MSG_COST: usize = 1024;
const HANDLE_COST: usize = 32;
/// The least capacity worth setting (the kernel's floor is one maximum message with its handles, about 72 KiB).
const CAPACITY_FLOOR: usize = 256 * 1024;

/// Why there is no bundle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// No channel could be made.
    NoChannel,
    /// The channel could not take the messages (no memory, or the job's quota).
    NoRoom,
    /// The records could not be written (no memory, a path no record can hold).
    Records,
}

fn close_all(msgs: &[Message]) {
    for m in msgs {
        for &h in &m.handles {
            sys::handle_close(h);
        }
    }
}

/// A bundle of the messages `msgs`, in order: the end of a new channel that holds them. The other end is closed: the bundle is whole before its reader runs, and nobody
/// waits for it. The handles of `msgs` are the bundle's once this returns `Ok`; on an error they are closed.
pub fn seal(msgs: &[Message]) -> Result<u64, Error> {
    let c = sys::channel_create();
    if c.status != 0 {
        close_all(msgs);
        return Err(Error::NoChannel);
    }
    let (ours, theirs) = (c.a1 as u64, c.a2 as u64);
    // (the queue is the end we pass on: it is that program's, and what it holds is charged there; it needs room for all of the bundle at once)
    let cost: usize = msgs
        .iter()
        .map(|m| m.bytes.len() + MSG_COST + HANDLE_COST * m.handles.len())
        .sum();
    if sys::channel_set_capacity(theirs, cost.max(CAPACITY_FLOOR) as u64).status != 0 {
        sys::handle_close(ours);
        sys::handle_close(theirs);
        close_all(msgs);
        return Err(Error::NoRoom);
    }
    for (i, m) in msgs.iter().enumerate() {
        let r = sys::channel_write(
            ours,
            m.bytes.as_ptr(),
            m.bytes.len(),
            m.handles.as_ptr(),
            m.handles.len(),
        );
        if r.status != 0 {
            // (what was written is in the queue, and goes when both ends do; what was not is still ours)
            sys::handle_close(ours);
            sys::handle_close(theirs);
            close_all(&msgs[i..]);
            return Err(Error::NoRoom);
        }
    }
    sys::handle_close(ours);
    Ok(theirs)
}

/// A standard stream for [`standard`]: a pipe's end or the terminal.
#[derive(Clone, Copy, Debug)]
pub struct Stream {
    pub handle: u64,
    pub tty: bool,
}

/// Which way the end `s` goes: its handle's rights say (the terminal is both).
fn way(s: Stream) -> Way {
    let have = match sys::handle_basic(s.handle) {
        Ok(b) if !s.tty => b.rights as u32,
        _ => return Way::Duplex,
    };
    match (have & Rights::READ.0 != 0, have & Rights::WRITE.0 != 0) {
        (true, false) => Way::Read,
        (false, true) => Way::Write,
        _ => Way::Duplex,
    }
}

/// What [`given`] is given at one of descriptors 0, 1 and 2: a pipe's end or the terminal, or an open file.
#[derive(Clone, Copy, Debug)]
pub enum Std<'a> {
    Stream(Stream),
    /// See [`fdbundle::FileEnd`].
    File(FileEnd<'a>),
}

impl Std<'_> {
    fn handles(&self) -> [u64; 2] {
        match self {
            Std::Stream(s) => [s.handle, 0],
            Std::File(f) => [f.conn, f.stream],
        }
    }
}

/// A bundle of descriptors 0, 1 and 2 (`None`: nothing there, and the program started has a dead end) and the working directory (its path from the root and its
/// connection). Streams that name the same handle are one description at each of their numbers (`2>&1`). **Every handle given is this function's**: the bundle's on
/// `Ok`, closed on an error.
pub fn standard(std: [Option<Stream>; 3], cwd: Option<(&[u8], u64)>) -> Result<u64, Error> {
    given(std.map(|s| s.map(Std::Stream)), cwd)
}

/// [`standard`], where a descriptor may also be an open file (a redirection).
pub fn given(std: [Option<Std<'_>>; 3], cwd: Option<(&[u8], u64)>) -> Result<u64, Error> {
    let ends = std.map(|s| {
        s.map(|s| match s {
            Std::Stream(s) => Given::End(End {
                handle: s.handle,
                way: way(s),
                tty: s.tty,
            }),
            Std::File(f) => Given::File(f),
        })
    });
    let mut w = Writer::new();
    match w.given(&ends, cwd).and_then(|()| w.finish()) {
        Ok(msgs) => seal(&msgs),
        Err(_) => {
            close_std(&std);
            if let Some((_, h)) = cwd {
                sys::handle_close(h);
            }
            Err(Error::Records)
        }
    }
}

/// Close what `std` holds, once for a description at more than one place.
pub fn close_std(std: &[Option<Std<'_>>; 3]) {
    for (i, s) in std.iter().enumerate() {
        let Some(s) = s else { continue };
        let mine = s.handles();
        if !std[..i].iter().flatten().any(|e| e.handles() == mine) {
            for h in mine {
                if h != 0 {
                    sys::handle_close(h);
                }
            }
        }
    }
}
