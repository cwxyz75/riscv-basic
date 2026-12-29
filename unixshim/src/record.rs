//! The body of a socket description's record in `unixd` (D31; `proto::unixrec`): what a holder reads back to know what the description is now. The record's handles
//! (up to three) are the ones the role names; this is the rest: the role (`fdbundle`'s numbering, the same in a bundle record), the socket's own name and its peer's. Pure;
//! `libc/src/unix.rs` applies it.
//!
//! `version u8 | role u8 | flags u8 | local_len u8 | peer_len u8 | local | peer`. `flags` bit 0: there is a peer (its address may be [`Addr::Unnamed`], a pair's); bit 1 (`BY_HOLDERS`): the record holds none of the
//! description's own handles (the holders have them, as they were when the record was made); a record whose state a call changed holds the handles that call made.
//! A record is never empty (the service refuses an empty body: a parked state always has one).
use crate::{format_sockaddr_un, parse_sockaddr_un, Addr, SOCKADDR_UN_MAX};
use alloc::vec::Vec;

pub const WIRE_VERSION: u8 = 1;
const HEADER: usize = 5;
const HAS_PEER: u8 = 1;
const BY_HOLDERS: u8 = 2;

/// What a record says of a description.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecState {
    pub role: u8,
    pub local: Addr,
    pub peer: Option<Addr>,
    /// The record holds none of the description's handles: every holder has them already (D31: a record made when the description crossed).
    pub by_holders: bool,
}

/// The body of `s`, or `None` when it is longer than the service takes.
pub fn encode(s: &RecState) -> Option<Vec<u8>> {
    let local = format_sockaddr_un(&s.local);
    let peer = s.peer.as_ref().map(format_sockaddr_un);
    let plen = peer.as_ref().map_or(0, Vec::len);
    let total = HEADER + local.len() + plen;
    if total > proto::unixrec::MAX_BODY {
        return None;
    }
    let mut v = Vec::with_capacity(total);
    v.extend_from_slice(&[
        WIRE_VERSION,
        s.role,
        if peer.is_some() { HAS_PEER } else { 0 } | if s.by_holders { BY_HOLDERS } else { 0 },
        local.len() as u8,
        plen as u8,
    ]);
    v.extend_from_slice(&local);
    if let Some(p) = &peer {
        v.extend_from_slice(p);
    }
    Some(v)
}

/// The state a body says; `None` for anything that is not one (a version this library does not know, an address that does not parse, a length that runs past the body).
pub fn decode(b: &[u8]) -> Option<RecState> {
    let [version, role, flags, llen, plen] = *b.get(..HEADER)? else {
        return None;
    };
    let (llen, plen) = (usize::from(llen), usize::from(plen));
    if version != WIRE_VERSION
        || flags & !(HAS_PEER | BY_HOLDERS) != 0
        || !(2..=SOCKADDR_UN_MAX).contains(&llen)
        || plen > SOCKADDR_UN_MAX
        || (flags & HAS_PEER == 0) != (plen == 0)
        || (flags & HAS_PEER != 0 && plen < 2)
    {
        return None;
    }
    let rest = b.get(HEADER..)?;
    if rest.len() != llen + plen {
        return None;
    }
    let local = parse_sockaddr_un(rest.get(..llen)?).ok()?;
    let peer = if flags & HAS_PEER != 0 {
        Some(parse_sockaddr_un(rest.get(llen..llen + plen)?).ok()?)
    } else {
        None
    };
    Some(RecState {
        role,
        local,
        peer,
        by_holders: flags & BY_HOLDERS != 0,
    })
}
