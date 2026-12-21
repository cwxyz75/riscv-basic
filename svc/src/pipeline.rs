//! A **pipelined client** (OD280 D7): up to `limit` requests outstanding on one channel, each with its own transaction id, so a
//! single-threaded server does not stop for its back end. The caller gives each request a token (its continuation: a state its
//! loop owns) and gets it back with the reply, in whatever order the back end answers.
//!
//! This is for a server that must not block: its requests lend the back end no priority (CONCURRENCY rule 3). A caller that
//! cannot go on without the answer uses a call instead, under an id from the same sequence ([`Pipeline::call_id`]).
//!
//! **What ends an outstanding request:** its reply, or the back end's death (the channel says closed), which fails every one of
//! them. There is no deadline (CONCURRENCY rule 2). **At the limit** a request is refused at once (rule 4): nothing is queued and
//! nothing waits.
//!
//! **Ids** are the first four bytes of each message, with bit 31 clear: the kernel reserves it for the ids it stamps on
//! `channel_call` (OD379). The client owns its end of the channel: a message that answers nothing outstanding is dropped, and its
//! handles closed.

use falloc::{FMap, FVec, NoMemory, Reserved};

/// Strays dropped by one [`Pipeline::next`] before it returns (a back end that floods must not hold the caller's loop; what is left
/// stays queued, so the port reports the channel again).
const DROP_BATCH: usize = 16;

/// The highest transaction id: bit 31 stays clear (OD379).
const ID_MASK: u32 = 0x7fff_ffff;

/// The channel a pipeline talks on.
pub trait Link {
    /// Write one request, without waiting.
    fn send(&mut self, msg: &[u8]) -> Result<(), SendError>;
    /// One queued message, without waiting.
    fn recv(&mut self) -> Recv;
    /// Close a handle that came with a message nobody wants.
    fn close(&mut self, handle: u64);
}

/// Why a request could not be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    /// The peer has gone (what it queued before is still to be read).
    Closed,
    /// The channel refused it with this status (no room, no memory, quota).
    Refused(i32),
}

/// What a read of the channel found.
#[derive(Debug)]
pub enum Recv {
    /// A message and the handles that came with it.
    Msg(FVec<u8>, FVec<u64>),
    Empty,
    /// A reply with this transaction id was read and could not be held (no memory): its handles are closed and it is lost. Only the request it
    /// answers fails (UNAVAILABLE); the back end is as it was.
    Lost(u32),
    /// Nothing is queued and nothing more will come: the peer has gone, or what is queued cannot be read.
    Closed,
}

/// Why a request was not taken. Nothing was sent and nothing is outstanding for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// The limit's worth of requests are outstanding.
    Full,
    /// The back end has gone (UNAVAILABLE).
    Unavailable,
    /// The channel refused the write with this status.
    Send(i32),
    /// The heap could not make the room for the request (its table slot, or the message: nothing was sent).
    NoMemory,
}

/// What became of one outstanding request.
#[derive(Debug, PartialEq, Eq)]
pub enum Event<T> {
    /// Its reply, the whole message (the id included), and the handles that came with it, which are now the caller's.
    Reply {
        token: T,
        bytes: FVec<u8>,
        handles: FVec<u64>,
    },
    /// The back end died before answering (UNAVAILABLE).
    Unavailable { token: T },
}

/// The outstanding requests of one channel.
pub struct Pipeline<T> {
    limit: usize,
    last: u32,
    waiting: FMap<u32, T>,
    dead: bool,
}

impl<T> Pipeline<T> {
    pub fn new(limit: usize) -> Pipeline<T> {
        Pipeline {
            limit,
            last: 0,
            waiting: FMap::new(),
            dead: false,
        }
    }

    pub fn outstanding(&self) -> usize {
        self.waiting.len()
    }

    /// The back end has been seen to be gone: every further request is refused.
    pub fn is_dead(&self) -> bool {
        self.dead
    }

    /// Continue the ids after `last` (for a test of the wrap).
    pub fn set_last_id(&mut self, last: u32) {
        self.last = last;
    }

    /// Send one request. `encode` builds the message around the transaction id it is given, which must be its first four bytes.
    /// `token` comes back with the reply, or now if the request is refused.
    pub fn submit(
        &mut self,
        link: &mut impl Link,
        token: T,
        encode: impl FnOnce(u32) -> Result<FVec<u8>, NoMemory>,
    ) -> Result<(), (Refused, T)> {
        if self.dead {
            return Err((Refused::Unavailable, token));
        }
        if self.waiting.len() >= self.limit {
            return Err((Refused::Full, token));
        }
        // (the slot for the request is made before anything is sent: a send that went and then found no room could not be undone)
        if self.waiting.reserve(1).is_err() {
            return Err((Refused::NoMemory, token));
        }
        let id = self.take_id();
        let Ok(msg) = encode(id) else {
            return Err((Refused::NoMemory, token));
        };
        debug_assert_eq!(msg.get(..4), Some(&id.to_le_bytes()[..]));
        match link.send(&msg) {
            Ok(()) => {
                self.waiting.insert_reserved(id, token).reserved();
                Ok(())
            }
            // (not marked dead here: replies queued before the peer went are still to be delivered; `next` finds the end)
            Err(SendError::Closed) => Err((Refused::Unavailable, token)),
            Err(SendError::Refused(s)) => Err((Refused::Send(s), token)),
        }
    }

    /// The id for a request the caller sends and waits for itself, as a call: it is no outstanding request's, and is not counted
    /// against the limit.
    pub fn call_id(&mut self) -> Result<u32, Refused> {
        if self.dead {
            return Err(Refused::Unavailable);
        }
        Ok(self.take_id())
    }

    /// (Ends within one step per outstanding request: there are fewer of those than ids.)
    fn take_id(&mut self) -> u32 {
        let mut id = self.last;
        loop {
            id = id.wrapping_add(1) & ID_MASK;
            if id != 0 && !self.waiting.contains_key(&id) {
                break;
            }
        }
        self.last = id;
        id
    }

    /// The next outstanding request that has ended, without waiting. Once the back end is gone, each call gives one of the rest.
    pub fn next(&mut self, link: &mut impl Link) -> Option<Event<T>> {
        let mut dropped = 0;
        while !self.dead {
            match link.recv() {
                Recv::Msg(bytes, handles) => {
                    let token = bytes
                        .get(..4)
                        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                        .and_then(|id| self.waiting.remove(&id));
                    if let Some(token) = token {
                        return Some(Event::Reply {
                            token,
                            bytes,
                            handles,
                        });
                    }
                    for &h in handles.iter() {
                        link.close(h);
                    }
                    dropped += 1;
                    if dropped == DROP_BATCH {
                        return None;
                    }
                }
                Recv::Lost(id) => {
                    if let Some(token) = self.waiting.remove(&id) {
                        return Some(Event::Unavailable { token });
                    }
                }
                Recv::Empty => return None,
                Recv::Closed => self.dead = true,
            }
        }
        let first = self.waiting.first_key_value().map(|(k, _)| *k)?;
        self.waiting
            .remove(&first)
            .map(|token| Event::Unavailable { token })
    }
}
