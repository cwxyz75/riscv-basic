//! The loops of a stdio stream's buffer (T52, `docs/records/notes/t52-stream-locks.md`).
//!
//! A signal's handler runs on the thread while a stream call waits for its descriptor, and may use the same stream, close it, or leave by
//! `siglongjmp`. So a call never blocks inside a transfer: [`Stream::step`] moves what can be moved **now**, and no handler runs between
//! the bytes moving and the count reaching the stream's record. Waiting is [`Stream::wait`], a step of its own, and after it the record is
//! read again: nothing a loop here holds across a wait refers to the buffer.
#![no_std]
#![forbid(unsafe_code)]

/// What one transfer is to do.
pub enum Op<'a> {
    /// Write the first `n` bytes of the stream's buffer.
    Buffered(usize),
    /// Write the caller's bytes (an unbuffered stream).
    Write(&'a [u8]),
    /// Read into the stream's buffer, which holds nothing.
    Fill,
}

/// What one transfer did. It did not wait and ran no handler.
pub enum Step<W, E> {
    /// This many bytes moved. A read's 0 is the end of input.
    Moved(usize),
    /// Nothing moved: wait for this and try again.
    Would(W),
    /// Nothing moved.
    Fail(E),
}

/// The stream's buffer and where it stands. `data[..wlen]` is output not yet written; `data[rpos..rlen]` is input not yet taken.
pub struct Buf<'a> {
    pub data: &'a mut [u8],
    pub rpos: &'a mut usize,
    pub rlen: &'a mut usize,
    pub wlen: &'a mut usize,
}

/// A stream over its descriptor.
pub trait Stream {
    type Wait;
    type Error;

    /// The record as it is now, with its buffer allocated; `None`: the stream was closed (by a handler, in a wait). No handler runs while
    /// this is borrowed.
    fn buf(&mut self) -> Option<Buf<'_>>;
    /// Called before each transfer, and before the record is looked at for it. **Handlers may run here** too.
    fn prepare(&mut self, write: bool) -> Result<(), Self::Error>;
    /// One transfer. Runs no handler.
    fn step(&mut self, op: Op<'_>) -> Step<Self::Wait, Self::Error>;
    /// Wait. **Handlers run here.**
    fn wait(&mut self, on: Self::Wait) -> Result<(), Self::Error>;
    /// Whether the bytes of a write that ended in `e` stay, to be written later (an interrupted or a non-waiting write).
    fn keeps(e: &Self::Error) -> bool;
    /// The error of a call whose stream was closed under it.
    fn closed() -> Self::Error;
}

/// Write out what the buffer holds now. What is added by a handler meanwhile may stay. Each byte leaves the record as it is written; on a
/// failure that does not keep them ([`Stream::keeps`]) the rest is dropped.
pub fn flush<S: Stream>(s: &mut S) -> Result<(), S::Error> {
    // (the bytes that were there at the first look, so that a busy writer cannot keep a flush for ever)
    write_from(s, false)
}

/// [`flush`], and what is added meanwhile too (a handler's on this thread): on success nothing is left, unless a transfer moved nothing.
pub fn drain<S: Stream>(s: &mut S) -> Result<(), S::Error> {
    write_from(s, true)
}

fn write_from<S: Stream>(s: &mut S, added_too: bool) -> Result<(), S::Error> {
    let mut left = usize::MAX;
    loop {
        if let Err(e) = s.prepare(true) {
            return Err(failed(s, e));
        }
        let n = {
            let b = s.buf().ok_or_else(S::closed)?;
            left = if added_too {
                *b.wlen
            } else {
                left.min(*b.wlen)
            };
            left
        };
        if n == 0 {
            return Ok(());
        }
        match s.step(Op::Buffered(n)) {
            Step::Moved(k) if k != 0 => {
                let b = s.buf().ok_or_else(S::closed)?;
                let k = k.min(*b.wlen);
                b.data.copy_within(k..*b.wlen, 0);
                *b.wlen -= k;
                left = left.saturating_sub(k);
            }
            // (a transfer that moves nothing and says nothing: there is no more to do)
            Step::Moved(_) => return Ok(()),
            Step::Would(w) => {
                if let Err(e) = s.wait(w) {
                    return Err(failed(s, e));
                }
            }
            Step::Fail(e) => return Err(failed(s, e)),
        }
    }
}

fn failed<S: Stream>(s: &mut S, e: S::Error) -> S::Error {
    if !S::keeps(&e) {
        if let Some(b) = s.buf() {
            *b.wlen = 0;
        }
    }
    e
}

/// Put `data` in the buffer, writing it out as it fills, and at the end if it is full or `line` (line buffering and the data ends a line).
/// The count is of the bytes the stream took: those are written, or in its buffer. An error with every byte taken and kept is no error of
/// the call's (the second value is it, for the stream's error flag).
pub fn put<S: Stream>(s: &mut S, data: &[u8], line: bool) -> (usize, Option<S::Error>) {
    let mut taken = 0;
    while taken < data.len() {
        let Some(b) = s.buf() else {
            return (taken, Some(S::closed()));
        };
        let room = b.data.len() - *b.wlen;
        if room == 0 {
            if let Err(e) = flush(s) {
                return (taken, Some(e));
            }
            continue;
        }
        let k = room.min(data.len() - taken);
        // (input a handler read ahead in a wait is dropped: C wants a positioning call between the two)
        *b.rpos = 0;
        *b.rlen = 0;
        b.data[*b.wlen..*b.wlen + k].copy_from_slice(&data[taken..taken + k]);
        *b.wlen += k;
        taken += k;
    }
    let full = s.buf().is_some_and(|b| *b.wlen == b.data.len());
    if full || line {
        if let Err(e) = flush(s) {
            let lost = !S::keeps(&e);
            return (if lost { 0 } else { taken }, Some(e));
        }
    }
    (taken, None)
}

/// Write the caller's bytes straight to the descriptor: how many were written.
pub fn write<S: Stream>(s: &mut S, data: &[u8]) -> (usize, Option<S::Error>) {
    let mut done = 0;
    while done < data.len() {
        if let Err(e) = s.prepare(true) {
            return (done, Some(e));
        }
        if s.buf().is_none() {
            return (done, Some(S::closed()));
        }
        match s.step(Op::Write(&data[done..])) {
            Step::Moved(0) => break,
            Step::Moved(k) => done += k.min(data.len() - done),
            Step::Would(w) => {
                if let Err(e) = s.wait(w) {
                    return (done, Some(e));
                }
            }
            Step::Fail(e) => return (done, Some(e)),
        }
    }
    (done, None)
}

/// Have input in the buffer: true if there is some (maybe what a handler read in a wait), false at the end of input.
pub fn fill<S: Stream>(s: &mut S) -> Result<bool, S::Error> {
    loop {
        s.prepare(false)?;
        let b = s.buf().ok_or_else(S::closed)?;
        if *b.wlen != 0 {
            // (output first, a handler's during a wait included: the fill would write over it)
            flush(s)?;
            continue;
        }
        if *b.rpos < *b.rlen {
            return Ok(true);
        }
        *b.rpos = 0;
        *b.rlen = 0;
        match s.step(Op::Fill) {
            Step::Moved(0) => return Ok(false),
            Step::Moved(k) => {
                let b = s.buf().ok_or_else(S::closed)?;
                *b.rlen = k.min(b.data.len());
                return Ok(true);
            }
            Step::Would(w) => s.wait(w)?,
            Step::Fail(e) => return Err(e),
        }
    }
}
