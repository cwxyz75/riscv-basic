//! The client of the AF_UNIX record service (`/svc/unix`, D31, OQ7; `proto::unixrec`): what `unix.rs` asks of `unixd` for a socket description that more than one process holds.
//!
//! * [`make`] gives a description a record: the one handle `R` that every holder will hold (the library closes it with the description).
//! * [`fetch`] reads the record's state **with no call**: it walks the queue of `R` with `channel_read` PEEK|DUP|FROM and takes the newest message, which holds a version, a body and
//!   the duplicates of the handles of one commit (nothing is taken out of the queue, and no server is asked).
//! * [`claim`] takes the record's exclusive claim (the server's answer is its version), takes out of `R`'s queue every message older than that version (the one thing a claim holder
//!   alone does to the queue), and reads the state; [`Claim::commit`] sends the new state with its handles, which the server parks in `R`'s queue, and ends the claim, and dropping a
//!   claim ends it with no change (a process that dies in between ends it too: the server serves one end of the claim's channel). A claim waits while another holds the record: **the
//!   server answers when the claim before it ends** (nothing here retries or times out), so a bind, a listen or a connect that races another holder's is ordered by the record.
//!
//! **The order** (see `proto::unixrec`): the server parks a commit's message behind the old one and flips `R`'s change bit; nothing a holder does after sending `Commit` is part of
//! the commit. A holder killed at any point leaves the record at the last commit the server accepted, and a queue the next claim trims.
//!
//! The service connection is the process's own, opened on first use under `/svc` (`socket::SVC`). A program with no `/svc/unix` in its view has no record service: [`make`] says
//! so (`Unavailable`) and the description is shared as it was before D31, by its flags alone.
use crate::socket::SVC;
use alloc::vec::Vec;
use core::ffi::c_int;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use proto::unixrec as pu;
use rt::abi::status::Status;
use rt::fs::Fs;
use rt::sys;

/// The process's connection to the service (0: not open). A `fork`ed child holds the same handle number: the kernel gives each call its own reply, so both may use it.
static CONN: AtomicU64 = AtomicU64::new(0);
static TXID: AtomicU32 = AtomicU32::new(0);

/// Why a call to the service failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Error {
    /// The program has no record service in its view (no `/svc`, or no `unix` in it), or the service is gone.
    Unavailable,
    /// An errno.
    Errno(c_int),
}

impl Error {
    pub(crate) fn errno(self) -> c_int {
        match self {
            Error::Unavailable => 111, // ECONNREFUSED: not reached by a caller that handled `Unavailable`
            Error::Errno(e) => e,
        }
    }
}

fn status_error(s: i32) -> Error {
    Error::Errno(match s {
        pu::status::NO_MEMORY => 12,
        pu::status::QUOTA => 24, // EMFILE
        _ => 5,                  // EIO: GONE, NOT_YOURS, BAD_REQUEST: the library's own mistake
    })
}

fn kernel_error(s: i32) -> Error {
    if s == Status::PeerClosed.code() {
        Error::Unavailable
    } else if s == Status::NoMemory.code() {
        Error::Errno(12)
    } else {
        Error::Errno(5)
    }
}

fn txid() -> u32 {
    TXID.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
}

/// The service connection, opened on first use. Two threads that find none open one each; the first to publish wins.
fn service() -> Result<u64, Error> {
    let h = CONN.load(Ordering::Acquire);
    if h != 0 {
        return Ok(h);
    }
    let svc = SVC.load(Ordering::Relaxed);
    if svc == 0 {
        return Err(Error::Unavailable);
    }
    let mut fs = Fs::new(svc);
    let Ok(f) = fs.open(b"unix", 0, proto::file::rights::READ) else {
        return Err(Error::Unavailable);
    };
    match CONN.compare_exchange(0, f.ch, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => Ok(f.ch),
        Err(theirs) => {
            sys::handle_close(f.ch);
            Ok(theirs)
        }
    }
}

/// An `exec` that waits for the program it started has let go of its descriptors: the connection goes too (a later use opens a new one).
pub(crate) fn release_for_exec() {
    let h = CONN.swap(0, Ordering::AcqRel);
    if h != 0 {
        sys::handle_close(h);
    }
}

/// What a state reply holds.
pub(crate) struct Fetched {
    pub ver: u64,
    /// The serial of the message in `R`'s queue (the cursor of the next walk).
    pub serial: u64,
    pub body: Vec<u8>,
    pub handles: Vec<u64>,
}

/// One call on `ch`: the request, the handles it carries (the service's from then on, whether or not the call fails: they are closed here if it did not go), and the
/// reply `(status, rest, handles)`. The wait is the server's answer, which a claim's may be late: an interrupted wait is taken up again (it sends nothing).
fn call(ch: u64, req: &[u8], send: &[u64]) -> Result<(i32, Vec<u8>, Vec<u64>), Error> {
    let close = |hs: &[u64]| {
        for &h in hs {
            sys::handle_close(h);
        }
    };
    // (a reply is at most a header and a version: it always fits)
    let size = pu::REPLY_HEADER + 8;
    let mut rep: Vec<u8> = Vec::new();
    let mut got = [0u64; pu::MAX_HANDLES];
    let mut r;
    let mut kept: Option<u64> = None;
    loop {
        if rep.try_reserve_exact(size).is_err() {
            close(send);
            return Err(Error::Errno(12));
        }
        rep.resize(size, 0);
        r = match kept {
            None => rt::rpc::call(ch, req, send, &mut rep, &mut got, u64::MAX),
            Some(id) => rt::rpc::resume(ch, id, &mut rep, &mut got, u64::MAX),
        };
        match r {
            Err(rt::rpc::CallError::Interrupted(id)) => kept = Some(id),
            _ => break,
        }
    }
    match r {
        Ok((n, nh)) => {
            rep.truncate(n);
            let hs = got[..nh].to_vec();
            match pu::decode_reply(&rep) {
                Some((_, st, rest)) => {
                    let rest = rest.to_vec();
                    if st != pu::status::OK {
                        close(&hs);
                    }
                    Ok((st, rest, hs))
                }
                None => {
                    close(&hs);
                    Err(Error::Errno(5))
                }
            }
        }
        Err(e) => {
            if kept.is_none() || e.not_sent() {
                close(send);
            }
            Err(kernel_error(e.status()))
        }
    }
}

/// Give a description a record holding `body` and `handles` (duplicates of the description's own: the service keeps them in `R`'s queue). **The caller makes the record's channel**
/// and sends the service its one end after the state's handles, so that this process's job is charged for both ends and for every message parked (a holder can set the queue's
/// capacity as large as it likes, and only the quota of the job that made the record is what it can fill). The result is `R`, the caller's end, the one handle every holder holds.
/// On `Err` the handles are closed.
pub(crate) fn make(body: &[u8], handles: &[u64]) -> Result<u64, Error> {
    let close = |hs: &[u64]| {
        for &h in hs {
            sys::handle_close(h);
        }
    };
    let ch = match service() {
        Ok(c) => c,
        Err(e) => {
            close(handles);
            return Err(e);
        }
    };
    if handles.len() > pu::MAX_HANDLES {
        close(handles);
        return Err(Error::Errno(22));
    }
    let Ok(req) = pu::encode_make(txid(), handles.len(), body) else {
        close(handles);
        return Err(Error::Errno(12));
    };
    let c = sys::channel_create();
    if c.status != 0 {
        close(handles);
        return Err(Error::Errno(12));
    }
    let (r, theirs) = (c.a1 as u64, c.a2 as u64);
    let mut sent = [0u64; pu::MAX_HANDLES + 1];
    let n = handles.len();
    sent[..n].copy_from_slice(&handles[..n]);
    sent[n] = theirs;
    let st = match call(ch, &req, &sent[..n + 1]) {
        Ok((st, _, hs)) => {
            close(&hs);
            st
        }
        Err(e) => {
            // (the handles went with the call, or were closed by it; the end that stayed is closed here)
            sys::handle_close(r);
            return Err(e);
        }
    };
    if st != pu::status::OK {
        sys::handle_close(r);
        return Err(status_error(st));
    }
    Ok(r)
}

/// How many times a walk that ended on a message it could not use begins again before it is an error: a message whose handle vanished under a claimant's trim has a newer message
/// behind it, which the next walk finds; a queue that stays unusable is not the server's.
const WALKS: usize = 4;

/// What the state of a record is as `R`'s queue shows it: the newest parked message, whole. **No call is made and nothing is taken out**: the walk peeks each message in turn (a
/// duplicate of its handles, which the walk closes again for every message but the last) and goes on past the serial it saw. Messages are in version order (the server parks them
/// one at a time), so the last is the last commit the server accepted; a commit parked after the walk passed it is a change the change bit tells of.
///
/// `after` is the serial of the newest message the caller has seen (0: none): the walk begins above it, and `Ok(None)` says the queue has nothing newer (**one syscall and no handle
/// made**, for a copy that is up to date).
///
/// A message that does not decode, or whose handle is gone (a claimant's trim took the message between the peek's pick of it and its duplicates: the kernel then answers 0 for the
/// handle), is **skipped**: the duplicates that were made are closed and the walk goes on from the next serial. Only a bad *last* message is an error, and the walk begins again
/// from the start of what it was asked ([`WALKS`] times). Messages are at most [`pu::PARKED_MAX`] bytes, far under a page, so a peek is one slice and is never overtaken (the kernel's
/// restarts, whose exhaustion would answer SHOULD_WAIT as the end of a walk, cannot happen).
pub(crate) fn fetch_after(r: u64, after: u64) -> Result<Option<Fetched>, Error> {
    for _ in 0..WALKS {
        let mut last: Option<Fetched> = None;
        let mut bad_last = false;
        let mut from = after.wrapping_add(u64::from(after != 0));
        loop {
            let mut buf = [0u8; pu::PARKED_MAX];
            let mut hs = [0u64; pu::MAX_HANDLES];
            let ret = sys::channel_peek_dup_from(
                r,
                buf.as_mut_ptr(),
                buf.len(),
                hs.as_mut_ptr(),
                hs.len(),
                from,
            );
            match ret.status() {
                Some(Status::Ok) => {}
                // (the end of the walk, or an empty queue; PEER_CLOSED: the record service is gone and nothing is queued)
                Some(Status::ShouldWait) => break,
                Some(Status::PeerClosed) => {
                    if last.is_none() {
                        return Err(Error::Unavailable);
                    }
                    break;
                }
                _ => {
                    if let Some(l) = last {
                        close_all(&l.handles);
                    }
                    return Err(kernel_error(ret.status));
                }
            }
            let n = ret.a1.min(buf.len());
            let nh = ret.a2 & 0xff;
            let serial = (ret.a2 >> rt::abi::channel_read_flags::SERIAL_SHIFT) as u64;
            from = serial.wrapping_add(1);
            let got = &hs[..nh.min(hs.len())];
            let msg = pu::decode_parked(&buf[..n])
                .filter(|_| ret.a1 <= buf.len() && nh <= hs.len() && !got.contains(&0));
            let Some((ver, body)) = msg else {
                // (not a message that can be used now: whatever was duplicated is closed, and the walk goes on)
                for &h in got {
                    if h != 0 {
                        sys::handle_close(h);
                    }
                }
                bad_last = true;
                continue;
            };
            bad_last = false;
            if let Some(prev) = last.replace(Fetched {
                ver,
                serial,
                body: body.to_vec(),
                handles: got.to_vec(),
            }) {
                close_all(&prev.handles);
            }
        }
        if !bad_last {
            return Ok(last).and_then(|l| {
                // (a walk from a cursor that finds nothing: nothing newer; a walk from the start that finds nothing is an unusable queue)
                if l.is_none() && after == 0 {
                    Err(Error::Errno(5))
                } else {
                    Ok(l)
                }
            });
        }
        if let Some(l) = last {
            close_all(&l.handles);
        }
    }
    Err(Error::Errno(5))
}

/// The whole queue's newest state (a walk from the start).
pub(crate) fn fetch(r: u64) -> Result<Fetched, Error> {
    fetch_after(r, 0).and_then(|f| f.ok_or(Error::Errno(5)))
}

/// Whether `R`'s queue holds a message past serial `after` (a copy that has looked at the newest serial `after` asks: one call, and no handle kept). The queue's serials only rise.
pub(crate) fn has_newer(r: u64, after: u64) -> bool {
    let mut buf = [0u8; pu::PARKED_MAX];
    let mut hs = [0u64; pu::MAX_HANDLES];
    let from = after.wrapping_add(u64::from(after != 0));
    let ret = sys::channel_peek_dup_from(
        r,
        buf.as_mut_ptr(),
        buf.len(),
        hs.as_mut_ptr(),
        hs.len(),
        from,
    );
    if ret.status() == Some(Status::Ok) {
        close_all(&hs[..(ret.a2 & 0xff).min(hs.len())]);
        true
    } else {
        false
    }
}

fn close_all(hs: &[u64]) {
    for &h in hs {
        sys::handle_close(h);
    }
}

/// The claim holder's trim: every message at the front of `R`'s queue older than `claim_ver` is taken out (and its handles closed). Safe because the claim is exclusive and every
/// other reader only peeks; it stops at the first message that is not older, which is the claim's own version.
fn trim(r: u64, claim_ver: u64) {
    loop {
        let mut buf = [0u8; pu::PARKED_MAX];
        let ret = sys::channel_peek(r, buf.as_mut_ptr(), buf.len());
        if ret.status != 0 || ret.a1 > buf.len() {
            return;
        }
        match pu::decode_parked(&buf[..ret.a1]) {
            Some((v, _)) if pu::trim_takes(v, claim_ver) => {}
            _ => return,
        }
        let mut hs = [0u64; pu::MAX_HANDLES];
        let t = sys::channel_read(r, buf.as_mut_ptr(), buf.len(), hs.as_mut_ptr(), hs.len());
        if t.status != 0 {
            return;
        }
        close_all(&hs[..t.a2.min(hs.len())]);
    }
}

/// The claim channels this process holds (`T` of every [`Claim`] alive), so that a `fork` child closes the copies it was given: the server ends a claim when it hears the close of `T`
/// or a release, and a clone of `T` in a child that never ends would keep the record claimed for good. A fixed table (no lock: a `fork` may copy it held); a claim with no slot
/// ends by its release alone.
static CLAIMS: [AtomicU64; 32] = [const { AtomicU64::new(0) }; 32];

fn register(t: u64) {
    for s in &CLAIMS {
        if s.compare_exchange(0, t, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            return;
        }
    }
}

/// A claim channel that ended with no [`Claim`]: forgotten and closed.
fn end(t: u64) {
    unregister(t);
    sys::handle_close(t);
}

fn unregister(t: u64) {
    for s in &CLAIMS {
        if s.compare_exchange(t, 0, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            return;
        }
    }
}

/// In a `fork` child: the claims of the parent's other threads are not this process's: the copies of their channels are closed.
pub(crate) fn fork_child() {
    for s in &CLAIMS {
        let t = s.swap(0, Ordering::AcqRel);
        if t != 0 {
            sys::handle_close(t);
        }
    }
}

/// The record's claim, held until [`Claim::commit`] or the drop.
pub(crate) struct Claim {
    /// The caller's end of the claim's channel.
    t: u64,
    /// The claim has ended by its commit.
    done: bool,
    /// The state as the claim found it: the newest message of `R`'s queue, after the older ones were taken out.
    pub fetched: Fetched,
}

/// Take the record's exclusive claim (waiting while another holds it), trim `R`'s queue to the state the claim was granted at, and read it.
pub(crate) fn claim(r: u64) -> Result<Claim, Error> {
    let c = sys::channel_create();
    if c.status != 0 {
        return Err(Error::Errno(24));
    }
    let (mine, theirs) = (c.a1 as u64, c.a2 as u64);
    // (registered before the call, which may wait behind other claims: a `fork` meanwhile gives its child a clone that the child closes)
    register(mine);
    let req = match pu::encode_claim(txid()) {
        Ok(r) => r,
        Err(_) => {
            end(mine);
            sys::handle_close(theirs);
            return Err(Error::Errno(12));
        }
    };
    let (st, rest, hs) = match call(r, &req, &[theirs]) {
        Ok(x) => x,
        Err(e) => {
            end(mine);
            return Err(e);
        }
    };
    close_all(&hs);
    let ver = if st == pu::status::OK {
        pu::decode_ver(&rest)
    } else {
        end(mine);
        return Err(status_error(st));
    };
    // (from here the claim is **granted**: it is given back with a `Release`, as a dropped claim does, so that a clone of `T` a `fork` made does not keep the record claimed)
    let Some(ver) = ver else {
        give_back(mine);
        return Err(Error::Errno(5));
    };
    trim(r, ver);
    match fetch(r) {
        // (the claim is exclusive: what is newest in the queue is the version the server answered)
        Ok(fetched) if fetched.ver == ver => Ok(Claim {
            t: mine,
            done: false,
            fetched,
        }),
        Ok(fetched) => {
            close_all(&fetched.handles);
            give_back(mine);
            Err(Error::Errno(5))
        }
        Err(e) => {
            give_back(mine);
            Err(e)
        }
    }
}

/// End a granted claim that is not committed: a `Release` on `T`, then the end is forgotten and closed.
fn give_back(t: u64) {
    if let Ok(req) = pu::encode_release(txid()) {
        let _ = call(t, &req, &[]);
    }
    end(t);
}

impl Claim {
    /// Send the new state with `handles` (duplicates; the server parks them in `R`'s queue, and they are closed here on `Err`): the new version. The claim ends with the commit. The
    /// older message stays in the queue until the next claim takes it out.
    pub(crate) fn commit(mut self, body: &[u8], handles: &[u64]) -> Result<u64, Error> {
        let Ok(req) = pu::encode_commit(txid(), body) else {
            close_all(handles);
            return Err(Error::Errno(12));
        };
        let (st, rest, got) = call(self.t, &req, handles)?;
        close_all(&got);
        if st != pu::status::OK {
            return Err(status_error(st));
        }
        self.done = true;
        pu::decode_ver(&rest).ok_or(Error::Errno(5))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if self.done {
            end(self.t);
        } else {
            give_back(self.t);
        }
    }
}
