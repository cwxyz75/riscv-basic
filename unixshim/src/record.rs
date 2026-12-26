//! The body of a socket description's record in `unixd` (D31; `proto::unixrec`): what a holder reads back to know what the description is now. The record's handles
//! (up to three) are the ones the role names; this is the rest: the role (`fdbundle`'s numbering, the same in a bundle record), the socket's own name, its peer's, and
//! **the held part of a stream's side message** (D33): the bytes and the bundle of rights a read took and gave only a part of, which every holder then sees. Pure; `libc/src/unix.rs` and
//! `unixrights.rs` apply it.
//!
//! `version u8 | role u8 | flags u8 | local_len u8 | peer_len u8 | local | peer | held`. `flags` bit 0: there is a peer (its address may be [`Addr::Unnamed`], a pair's); bit 1 (`BY_HOLDERS`): the record holds none of the
//! description's own handles (the holders have them, as they were when the record was made); a record whose state a call changed holds the handles that call made;
//! the held part is whatever follows the two addresses, empty for none. A record is never empty (the service refuses an empty body: it means "unchanged").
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
    pub held: Vec<u8>,
    /// The record holds none of the description's handles: every holder has them already (D31: a record made when the description crossed).
    pub by_holders: bool,
}

/// The body of `s`, or `None` when its held part is longer than the service takes.
pub fn encode(s: &RecState) -> Option<Vec<u8>> {
    let local = format_sockaddr_un(&s.local);
    let peer = s.peer.as_ref().map(format_sockaddr_un);
    let plen = peer.as_ref().map_or(0, Vec::len);
    let total = HEADER + local.len() + plen + s.held.len();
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
    v.extend_from_slice(&s.held);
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
        held: rest.get(llen + plen..)?.to_vec(),
        by_holders: flags & BY_HOLDERS != 0,
    })
}

/// What of a stream's side message a read took and did not give out whole (D33), as it is in a record: the message's offset, whether its rights are still to be given (the bundle is
/// the record's third handle), and the bytes still to be given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldMsg {
    pub offset: u64,
    pub has_rights: bool,
    pub bytes: Vec<u8>,
}

/// The `held` field of a record for `m`: empty for none, else `offset u64 | rights u8 | bytes`.
pub fn encode_held(m: &HeldMsg) -> Vec<u8> {
    let mut v = Vec::with_capacity(9 + m.bytes.len());
    v.extend_from_slice(&m.offset.to_le_bytes());
    v.push(u8::from(m.has_rights));
    v.extend_from_slice(&m.bytes);
    v
}

/// The message a record's `held` field says: `Ok(None)` for none, `Err(())` for a field that is no message.
#[allow(clippy::result_unit_err)]
pub fn decode_held(b: &[u8]) -> Result<Option<HeldMsg>, ()> {
    if b.is_empty() {
        return Ok(None);
    }
    if b.len() < 9 || b[8] > 1 {
        return Err(());
    }
    Ok(Some(HeldMsg {
        offset: u64::from_le_bytes(b[..8].try_into().map_err(|_| ())?),
        has_rights: b[8] == 1,
        bytes: b[9..].to_vec(),
    }))
}
