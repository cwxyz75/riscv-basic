//! The oracles (FA12): every running count and index against a scan of what it counts. Tests only (feature `oracle`), and allocating nothing.
use super::*;
use crate::slab::NONE;

use crate::{FRAME_SLOT_BYTES, UNRES_QLEN_BYTES};

impl Core {
    /// The frame counts against a walk of every queue, and the indices of the neighbour table against what they index.
    #[doc(hidden)]
    pub fn check_frame_bytes(&self) -> Result<(), &'static str> {
        let walk = |q: &slab::Queue| {
            let (mut i, mut n) = (q.front().unwrap_or(NONE), 0usize);
            while i != NONE && n <= q.len() {
                n += 1;
                i = self.slab.next(i);
            }
            n == q.len()
        };
        if !walk(&self.outq) || !walk(&self.tcp.loopback) || !walk(&self.tcp.udp_loop) {
            return Err("a queue's length is not what it holds");
        }
        let mut held = self.outq.len() + self.tcp.loopback.len() + self.tcp.udp_loop.len();
        let (mut frames, mut owned) = (0usize, 0usize);
        for (ip, r) in self.resolving.iter() {
            if !walk(&r.queue) {
                return Err("a neighbour's queue's length is not what it holds");
            }
            if r.queue.is_empty() {
                return Err("a neighbour is resolving with nothing queued");
            }
            if !self.resolve_timers.contains(&(r.next, *ip)) {
                return Err("a neighbour has no timer row");
            }
            let mut i = r.queue.front().unwrap_or(NONE);
            while i != NONE {
                let s = self.slab.get(i);
                if s.hop != *ip {
                    return Err("a queued packet names another neighbour");
                }
                frames += 1;
                owned += usize::from(s.owner.is_some());
                i = self.slab.next(i);
            }
            if r.queue.len() * FRAME_SLOT_BYTES > UNRES_QLEN_BYTES {
                return Err("a neighbour's queue holds more than it may");
            }
        }
        held += frames;
        let mut listed = 0usize;
        for (&ep, e) in self.endpoints.iter() {
            let (mut i, mut prev) = (e.pending, NONE);
            while i != NONE && listed <= owned {
                let s = self.slab.get(i);
                if s.own_prev != prev || s.owner.is_none_or(|(o, _)| o != ep) {
                    return Err("an endpoint's list of waiting packets is broken");
                }
                listed += 1;
                prev = i;
                i = s.own_next;
            }
        }
        if listed != owned {
            return Err("a waiting packet is not in its endpoint's list");
        }
        if self.resolve_timers.len() != self.resolving.len() {
            return Err("timer rows and neighbours differ");
        }
        if self.arp_expiry.len() != self.arp.len()
            || self
                .arp
                .iter()
                .any(|(ip, e)| !self.arp_expiry.contains(&(e.expires, *ip)))
        {
            return Err("the expiry order and the table disagree");
        }
        if frames != self.pending_frames {
            return Err("pending_frames is wrong");
        }
        if self.pending_frames > crate::neighbour_share(self.slab.limit_slots()) {
            return Err("the neighbour queues hold more than their share");
        }
        if held != self.slab.used() {
            return Err("a slot is in no queue, or in two");
        }
        if self.udp_ports.len() + self.idents.len() != self.endpoints.len() {
            return Err("the port and identifier indices");
        }
        for (&ep, e) in self.endpoints.iter() {
            let found = match e.kind {
                Kind::Udp { port, .. } => self.udp_ports.get(&port),
                Kind::Echo { ident } => self.idents.get(&ident),
            };
            if found != Some(&ep) {
                return Err("an endpoint is not under its port or identifier");
            }
        }
        Ok(())
    }
}

impl Core {
    /// Every index of TCP against a scan of what it indexes.
    #[doc(hidden)]
    pub fn tcp_check_indices(&self) -> Result<(), &'static str> {
        self.tcp.check_indices()
    }
}
