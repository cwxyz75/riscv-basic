//! A queue of requests that wait for a back end, with no count of its own (QDEF2, OD409): each entry is charged to its client's account
//! as held bytes (its own bytes and the place it takes in the queue) and admitted only if the queue can make the room for it. Pulled out of `devd`
//! so that the charge and the credit have a host oracle: whatever happens to an entry, its charge is credited exactly once.
use crate::{AccountId, Accounts, Refuse};
use falloc::FDeque;

/// What one queued entry costs besides its own bytes: its place in the queue, twice (a queue that grows by doubling holds up to twice
/// what it uses).
pub const fn entry_bytes<T>() -> u32 {
    (2 * (core::mem::size_of::<T>() + core::mem::size_of::<AccountId>() + 4)) as u32
}

/// An entry taken from the queue. Its charge (`bytes`, held bytes of `account`) is still on the account: the one who takes it credits it
/// (`Accounts::release_held`) when the request is answered or dropped.
pub struct Queued<T> {
    pub item: T,
    pub account: AccountId,
    pub bytes: u32,
}

pub struct WaitQueue<T> {
    q: FDeque<Queued<T>>,
}

impl<T> Default for WaitQueue<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> WaitQueue<T> {
    pub const fn new() -> Self {
        WaitQueue { q: FDeque::new() }
    }

    pub fn len(&self) -> usize {
        self.q.len()
    }

    pub fn is_empty(&self) -> bool {
        self.q.is_empty()
    }

    /// Queue `item`, which will carry `own` bytes, for `account`. Refused with the item back and nothing changed: `Quota` if the
    /// account's chain cannot hold `own` and the entry, `NoMemory` if the queue cannot make the room.
    pub fn enqueue(
        &mut self,
        accounts: &mut Accounts,
        account: AccountId,
        own: u32,
        item: T,
    ) -> Result<(), (T, Refuse)> {
        let bytes = entry_bytes::<T>().saturating_add(own);
        if let Err(e) = accounts.charge_held(account, bytes) {
            return Err((item, e));
        }
        // (the room is made for the one entry before it is pushed: a refusal gives the charge back and the item with it)
        if self.q.try_reserve(1).is_err() {
            accounts.release_held(account, bytes);
            return Err((item, Refuse::NoMemory));
        }
        let queued = Queued {
            item,
            account,
            bytes,
        };
        match self.q.push_back_reserved(queued) {
            Ok(()) => Ok(()),
            Err(q) => {
                accounts.release_held(account, bytes);
                Err((q.item, Refuse::NoMemory))
            }
        }
    }

    /// The oldest entry. An empty queue gives its storage back.
    pub fn pop(&mut self) -> Option<Queued<T>> {
        let e = self.q.pop_front();
        self.q.release_if_empty();
        e
    }
}
