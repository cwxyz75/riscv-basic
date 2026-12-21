//! The pipelined client (OD280 D7) on a kernel channel: `svc::pipeline` (the ids, the limit, what ends a request) with the
//! system calls underneath. A server keeps a [`Backend`] beside its state, has the loop watch its channel
//! (`service::Core::watch_backend`), submits from a request handler, parks the connection that waits (`Core::park`) and takes the
//! replies in `Service::backend`.
//!
//! `submit` is a plain write and `next` a plain read: the back end is **lent no priority** (OD380). A caller that cannot go on
//! without the answer uses [`Backend::call`], a `channel_call`, which lends it (DC1; CONCURRENCY rule 3).

use crate::{rpc, sys};
use abi::status::Status;
use falloc::{FVec, NoMemory};
pub use svc::pipeline::{Event, Refused};
use svc::pipeline::{Link, Pipeline, Recv, SendError};

struct ChannelLink {
    ch: u64,
    rx: FVec<u8>,
}

impl Link for ChannelLink {
    fn send(&mut self, msg: &[u8]) -> Result<(), SendError> {
        let r = sys::channel_write(self.ch, msg.as_ptr(), msg.len(), core::ptr::null(), 0);
        match r.status() {
            Some(Status::Ok) => Ok(()),
            Some(Status::PeerClosed) => Err(SendError::Closed),
            _ => Err(SendError::Refused(r.status)),
        }
    }

    fn recv(&mut self) -> Recv {
        let mut hs = [0u64; abi::limits::MAX_MSG_HANDLES];
        let r = sys::channel_read(
            self.ch,
            self.rx.as_mut_ptr(),
            self.rx.len(),
            hs.as_mut_ptr(),
            hs.len(),
        );
        match r.status() {
            Some(Status::Ok) => {
                match (
                    FVec::try_from_slice(&self.rx[..r.a1]),
                    FVec::try_from_slice(&hs[..r.a2]),
                ) {
                    (Ok(bytes), Ok(handles)) => Recv::Msg(bytes, handles),
                    _ => {
                        // (a reply that cannot be held is lost, and its handles closed: the request it answers fails UNAVAILABLE and the back end goes on)
                        for &h in &hs[..r.a2] {
                            sys::handle_close(h);
                        }
                        let id = self
                            .rx
                            .get(..4)
                            .map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
                        Recv::Lost(id)
                    }
                }
            }
            Some(Status::ShouldWait) => Recv::Empty,
            // (PEER_CLOSED; or a message that does not fit, which would stay at the head of the queue for ever)
            _ => Recv::Closed,
        }
    }

    fn close(&mut self, handle: u64) {
        sys::handle_close(handle);
    }
}

/// One back end: a channel this client alone reads, and what is outstanding on it.
pub struct Backend<T> {
    pipe: Pipeline<T>,
    link: ChannelLink,
}

impl<T> Backend<T> {
    /// At most `limit` requests outstanding on `ch`; `max_reply` is the largest reply in bytes. The channel stays the caller's to
    /// close. `NoMemory` if the reply buffer cannot be had.
    pub fn new(ch: u64, limit: usize, max_reply: usize) -> Result<Backend<T>, NoMemory> {
        let mut rx = FVec::try_with_capacity(max_reply)?;
        rx.try_resize(max_reply, 0)?;
        Ok(Backend {
            pipe: Pipeline::new(limit),
            link: ChannelLink { ch, rx },
        })
    }

    pub fn channel(&self) -> u64 {
        self.link.ch
    }

    pub fn outstanding(&self) -> usize {
        self.pipe.outstanding()
    }

    pub fn is_dead(&self) -> bool {
        self.pipe.is_dead()
    }

    /// See `svc::pipeline::Pipeline::submit`.
    pub fn submit(
        &mut self,
        token: T,
        encode: impl FnOnce(u32) -> Result<FVec<u8>, NoMemory>,
    ) -> Result<(), (Refused, T)> {
        self.pipe.submit(&mut self.link, token, encode)
    }

    /// The next request that has ended, without waiting.
    // (not an `Iterator`: `None` is "nothing yet", not the end)
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<Event<T>> {
        self.pipe.next(&mut self.link)
    }

    /// Send one request and wait for its reply, the whole message, in one `channel_call`: the back end runs it at the caller's
    /// priority (DC1). It ends with the reply or the back end's death, not by a deadline. It is not counted against the limit, and
    /// the replies of outstanding requests stay queued. A reply with handles is refused. `Err` is the status.
    pub fn call(
        &mut self,
        encode: impl FnOnce(u32) -> Result<FVec<u8>, NoMemory>,
    ) -> Result<&[u8], i32> {
        self.call_until(encode, u64::MAX)
    }

    /// [`Backend::call`] under a deadline of the caller's own (an absolute tick): `Err(TIMED_OUT)` when the service has not answered by then. The
    /// back end stays usable; nothing is sent again.
    pub fn call_until(
        &mut self,
        encode: impl FnOnce(u32) -> Result<FVec<u8>, NoMemory>,
        deadline: u64,
    ) -> Result<&[u8], i32> {
        let id = self.pipe.call_id().map_err(|_| Status::PeerClosed.code())?;
        let req = encode(id).map_err(|_| Status::NoMemory.code())?;
        let (len, _) = rpc::call(
            self.link.ch,
            &req,
            &[],
            &mut self.link.rx,
            &mut [],
            deadline,
        )
        .map_err(|e| e.status())?;
        Ok(&self.link.rx[..len])
    }
}
