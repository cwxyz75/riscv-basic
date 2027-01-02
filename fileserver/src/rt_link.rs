//! `Transport` for the runtime's `Core` (feature `rt`): the one place the handler meets the kernel's calls.

use crate::{Conn, Req, Sent, Transport};
use falloc::FVec;
use rt::service::{self, Core};
use svc::{AccountId, Limits, Refuse};

impl<N, E> Transport<Conn<N, E>> for Core<Conn<N, E>> {
    fn conn(&self, key: u64) -> Option<&Conn<N, E>> {
        Core::conn(self, key)
    }

    fn conn_mut(&mut self, key: u64) -> Option<&mut Conn<N, E>> {
        Core::conn_mut(self, key)
    }

    fn account_of(&self, key: u64) -> Option<AccountId> {
        Core::account_of(self, key)
    }

    fn admit(&mut self, account: AccountId) -> Result<(), Refuse> {
        Core::admit(self, account)
    }

    fn open_account(&mut self, parent: AccountId, limits: Limits) -> Result<AccountId, Refuse> {
        Core::open_account(self, parent, limits)
    }

    fn close_account(&mut self, account: AccountId) {
        let _ = self.accounts().close(account);
    }

    fn charge_held(&mut self, account: AccountId, bytes: u32) -> Result<(), Refuse> {
        self.accounts().charge_held(account, bytes)
    }

    fn release_held(&mut self, account: AccountId, bytes: u32) {
        Core::release_held(self, account, bytes);
    }

    fn try_add_conn(
        &mut self,
        ch: u64,
        account: AccountId,
        conn: Conn<N, E>,
    ) -> Result<u64, Refuse> {
        Core::try_add_conn(self, ch, account, conn)
    }

    fn close_conn(&mut self, key: u64) {
        Core::close_conn(self, key);
    }

    fn peer_closed(&mut self, key: u64) -> bool {
        let Some(ch) = self.channel_of(key) else {
            return false;
        };
        let r = rt::sys::object_signals(ch);
        let pending = r.a1 as u32 & (rt::abi::signals::PEER_CLOSED | rt::abi::signals::READABLE);
        r.status == 0 && pending == rt::abi::signals::PEER_CLOSED
    }

    fn pop_closed(&mut self) -> Option<Conn<N, E>> {
        Core::pop_closed(self)
    }

    fn reply_copy(&mut self, rq: Req, bytes: &[u8], handle: Option<u64>) -> Sent {
        let rq = service::Req {
            key: rq.key,
            rid: rq.rid,
        };
        sent(Core::reply_copy(self, rq, bytes, handle))
    }

    fn reply(&mut self, rq: Req, bytes: FVec<u8>, handle: Option<u64>) -> Sent {
        let rq = service::Req {
            key: rq.key,
            rid: rq.rid,
        };
        sent(Core::reply(self, rq, bytes, handle))
    }

    fn close_handle(&mut self, handle: u64) {
        rt::sys::handle_close(handle);
    }

    fn notify(&mut self, handle: u64) -> bool {
        // (one byte on the waiter's own channel: its room is the waiter's, and a write that is refused for want of it, or because the end is gone, is not a grant)
        let r = rt::sys::channel_write(handle, [1u8].as_ptr(), 1, core::ptr::null(), 0);
        rt::sys::handle_close(handle);
        r.status == 0
    }

    fn koids(&mut self, handle: u64) -> (u64, u64) {
        let r = rt::sys::koids(handle);
        if r.status == 0 {
            (r.a1 as u64, r.a2 as u64)
        } else {
            (0, 0)
        }
    }

    fn park(&mut self, key: u64) {
        Core::park(self, key);
    }

    fn resume(&mut self, key: u64) {
        Core::resume(self, key);
    }
}

fn sent(s: service::Sent) -> Sent {
    match s {
        service::Sent::Sent => Sent::Sent,
        service::Sent::Held => Sent::Held,
        service::Sent::Refused => Sent::Refused,
        service::Sent::Closed => Sent::Closed,
    }
}
