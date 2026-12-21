//! A DNS stub resolver's pure core (S9-SPEC 11): build a query, parse and validate an answer, follow CNAMEs inside it, keep a
//! small cache, and drive the retry schedule. Sans-IO: time and bytes are passed in. Total: no input can make it panic,
//! loop, or allocate more than a fixed bound.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::vec::Vec;
use falloc::{FMap, FVec, NoMemory};

/// The longest name (RFC 1035: 255 bytes on the wire, 253 as text).
pub const MAX_NAME: usize = 253;
/// The most compression pointers followed in one name.
pub const MAX_JUMPS: usize = 16;
/// The most CNAME links followed.
pub const MAX_CNAMES: usize = 8;
pub const TYPE_A: u16 = 1;
pub const TYPE_CNAME: u16 = 5;
pub const CLASS_IN: u16 = 1;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// The name is empty, too long, has an empty or over-long label, or a character that does not belong.
    BadName,
    /// The message is shorter than it claims or malformed (a pointer loop, a label past the end, ...).
    Malformed,
}

/// Is `name` a plausible host name? Letters, digits, `-` (not first or last in a label), `_`, labels of 1 to 63 bytes, at most 253 in all, an optional
/// trailing dot.
pub fn valid_name(name: &[u8]) -> bool {
    let name = name.strip_suffix(b".").unwrap_or(name);
    if name.is_empty() || name.len() > MAX_NAME {
        return false;
    }
    name.split(|&c| c == b'.').all(|l| {
        !l.is_empty()
            && l.len() <= 63
            && l[0] != b'-'
            && l[l.len() - 1] != b'-'
            && l.iter()
                .all(|&c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    })
}

/// Build a query for `name` (type A, class IN, recursion desired, no EDNS) with identifier `id`.
pub fn build_query(id: u16, name: &[u8]) -> Result<Vec<u8>, Error> {
    if !valid_name(name) {
        return Err(Error::BadName);
    }
    let name = name.strip_suffix(b".").unwrap_or(name);
    let mut m = Vec::with_capacity(18 + name.len());
    m.extend_from_slice(&id.to_be_bytes());
    m.extend_from_slice(&[0x01, 0x00]); // RD
    m.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]); // one question
    for l in name.split(|&c| c == b'.') {
        m.push(l.len() as u8);
        m.extend_from_slice(l);
    }
    m.push(0);
    m.extend_from_slice(&TYPE_A.to_be_bytes());
    m.extend_from_slice(&CLASS_IN.to_be_bytes());
    Ok(m)
}

fn be16(b: &[u8], at: usize) -> Result<u16, Error> {
    b.get(at..at + 2)
        .map(|x| u16::from_be_bytes([x[0], x[1]]))
        .ok_or(Error::Malformed)
}

/// Decode the name at `at` (following at most `MAX_JUMPS` pointers) into lowercase text with dots; returns the name and the
/// offset just past it *in the original position* (after the first pointer or the terminating zero).
pub fn read_name(msg: &[u8], at: usize) -> Result<(Vec<u8>, usize), Error> {
    let mut out: Vec<u8> = Vec::new();
    let mut pos = at;
    let mut end: Option<usize> = None;
    let mut jumps = 0;
    loop {
        let len = *msg.get(pos).ok_or(Error::Malformed)?;
        match len & 0xc0 {
            0 => {
                pos += 1;
                if len == 0 {
                    return Ok((out, end.unwrap_or(pos)));
                }
                let l = usize::from(len);
                let label = msg.get(pos..pos + l).ok_or(Error::Malformed)?;
                if !out.is_empty() {
                    out.push(b'.');
                }
                if out.len() + l > MAX_NAME {
                    return Err(Error::Malformed);
                }
                out.extend(label.iter().map(|c| c.to_ascii_lowercase()));
                pos += l;
            }
            0xc0 => {
                let target = (usize::from(len & 0x3f) << 8)
                    | usize::from(*msg.get(pos + 1).ok_or(Error::Malformed)?);
                if end.is_none() {
                    end = Some(pos + 2);
                }
                jumps += 1;
                // a pointer must point backwards (strictly before itself) and only so many may be followed
                if jumps > MAX_JUMPS || target >= pos {
                    return Err(Error::Malformed);
                }
                pos = target;
            }
            _ => return Err(Error::Malformed), // the reserved label types
        }
    }
}

/// What a validated answer said.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Reply {
    /// One or more A records for the name asked (CNAME chain followed): the addresses and the smallest TTL.
    Addresses { addrs: Vec<[u8; 4]>, ttl: u32 },
    /// NXDOMAIN.
    NoSuchName,
    /// A good response with no A record for the name.
    NoData,
    /// SERVFAIL or REFUSED and the like: as good as no answer.
    ServerFailure,
    /// The truncated bit was set and no usable A record came with it.
    Truncated,
}

/// Parse `msg` as the response to the query `(id, name)`. `Ok(None)` for anything that is not our answer (wrong id, not a
/// response, a different question): the caller keeps waiting.
pub fn parse_response(msg: &[u8], id: u16, name: &[u8]) -> Result<Option<Reply>, Error> {
    if msg.len() < 12 {
        return Err(Error::Malformed);
    }
    if be16(msg, 0)? != id {
        return Ok(None);
    }
    let flags = be16(msg, 2)?;
    if flags & 0x8000 == 0 {
        return Ok(None); // a query, not a response
    }
    let (qd, an) = (usize::from(be16(msg, 4)?), usize::from(be16(msg, 6)?));
    if qd != 1 {
        return Ok(None);
    }
    let want = name.strip_suffix(b".").unwrap_or(name);
    let (qname, mut pos) = read_name(msg, 12)?;
    if be16(msg, pos)? != TYPE_A
        || be16(msg, pos + 2)? != CLASS_IN
        || !qname.eq_ignore_ascii_case(want)
    {
        return Ok(None);
    }
    pos += 4;
    let rcode = flags & 0xf;
    let truncated = flags & 0x0200 != 0;
    match rcode {
        0 => {}
        3 => return Ok(Some(Reply::NoSuchName)),
        _ => return Ok(Some(Reply::ServerFailure)),
    }
    // the answers: follow the CNAME chain from the name asked
    let mut current: Vec<u8> = qname;
    let mut cnames = 0;
    let mut addrs: Vec<[u8; 4]> = Vec::new();
    let mut ttl = u32::MAX;
    for _ in 0..an.min(64) {
        let (owner, p) = match read_name(msg, pos) {
            Ok(x) => x,
            Err(_) if truncated => break, // a cut-off record at the end of a truncated answer
            Err(e) => return Err(e),
        };
        let (ty, class, rttl, rdlen) = match (
            be16(msg, p),
            be16(msg, p + 2),
            msg.get(p + 4..p + 8),
            be16(msg, p + 8),
        ) {
            (Ok(t), Ok(c), Some(l), Ok(r)) => (
                t,
                c,
                u32::from_be_bytes([l[0], l[1], l[2], l[3]]),
                usize::from(r),
            ),
            _ if truncated => break,
            _ => return Err(Error::Malformed),
        };
        // (RFC 2181 8: a TTL with the top bit set is taken as zero)
        let rttl = if rttl >> 31 == 1 { 0 } else { rttl };
        let rdata_at = p + 10;
        let Some(rdata) = msg.get(rdata_at..rdata_at + rdlen) else {
            if truncated {
                break;
            }
            return Err(Error::Malformed);
        };
        pos = rdata_at + rdlen;
        if class != CLASS_IN || owner != current {
            continue;
        }
        match ty {
            TYPE_A if rdlen == 4 => {
                addrs.push([rdata[0], rdata[1], rdata[2], rdata[3]]);
                ttl = ttl.min(rttl);
            }
            TYPE_CNAME => {
                cnames += 1;
                if cnames > MAX_CNAMES {
                    return Err(Error::Malformed);
                }
                let (target, _) = read_name(msg, rdata_at)?;
                current = target;
                ttl = ttl.min(rttl);
            }
            _ => {}
        }
    }
    if !addrs.is_empty() {
        return Ok(Some(Reply::Addresses { addrs, ttl }));
    }
    Ok(Some(if truncated {
        Reply::Truncated
    } else {
        Reply::NoData
    }))
}

// ---------------------------------------------------------------------------------------------------- cache

/// The most names the cache holds (systemd-resolved's `CACHE_MAX`: 4096; a cap the ticket keeps, NLIM4).
pub const CACHE_ENTRIES: usize = 4096;
/// The longest an answer is kept, whatever its TTL says (systemd-resolved's cache maximum, 2 hours).
pub const MAX_TTL_SECS: u32 = 7200;

/// One name's answer in the cache.
struct Entry {
    addrs: FVec<[u8; 4]>,
    /// When it expires (ms).
    until: u64,
    /// Which put made it: with `until`, its place in the expiry order.
    seq: u64,
}

/// The cache: the answers by name (lower-cased, no final dot), and the same names ordered by when they expire. A lookup costs `O(log n)`;
/// expired entries leave from the front of the order when the cache is looked at, so expiry costs only the expired. A full cache gives up
/// the entry that expires soonest. Every table is a `falloc` type (FA5, OD422): a `put` that finds no room for its entry makes none of it (the answer is
/// simply not kept), and a lookup or an expiry allocates nothing.
#[derive(Default)]
pub struct Cache {
    by_name: FMap<FVec<u8>, Entry>,
    /// `(expires at ms, put number)` to the name, in expiry order.
    expiry: FMap<(u64, u64), FVec<u8>>,
    seq: u64,
    visits: u64,
}

impl Cache {
    pub fn new() -> Cache {
        Cache::default()
    }

    /// The names held (expired ones not yet looked past included).
    pub fn len(&self) -> usize {
        self.by_name.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_name.is_empty()
    }

    /// The entries examined so far, expired ones popped and names looked up (a test's step count).
    pub fn visits(&self) -> u64 {
        self.visits
    }

    /// The oldest-expiring entry out (it allocates nothing).
    fn evict_first(&mut self) -> Option<u64> {
        let (&k, name) = self.expiry.first_key_value()?;
        self.by_name.discard(name.as_slice());
        self.expiry.discard(&k);
        self.visits += 1;
        Some(k.0)
    }

    fn expire(&mut self, now_ms: u64) {
        while let Some((&(t, _), _)) = self.expiry.first_key_value() {
            if t > now_ms {
                break;
            }
            self.evict_first();
        }
    }

    fn entry(&mut self, name: &[u8], now_ms: u64) -> Option<&Entry> {
        self.expire(now_ms);
        let n = name.strip_suffix(b".").unwrap_or(name);
        if n.len() > MAX_NAME {
            return None; // (no such name is ever held)
        }
        // (the name lower-cased on the stack: a lookup allocates nothing for its key)
        let mut key = [0u8; MAX_NAME];
        let key = &mut key[..n.len()];
        key.copy_from_slice(n);
        key.make_ascii_lowercase();
        self.visits += 1;
        self.by_name.get(&*key)
    }

    /// The first address held for `name` that has not expired by `now_ms`, changing nothing (no expiry, no count): a read for a test or a display.
    pub fn peek(&self, name: &[u8], now_ms: u64) -> Option<[u8; 4]> {
        let n = name.strip_suffix(b".").unwrap_or(name);
        if n.len() > MAX_NAME {
            return None;
        }
        let mut key = [0u8; MAX_NAME];
        let key = &mut key[..n.len()];
        key.copy_from_slice(n);
        key.make_ascii_lowercase();
        let e = self.by_name.get(&*key)?;
        (e.until > now_ms)
            .then(|| e.addrs.first().copied())
            .flatten()
    }

    /// The first address held for `name`, if any (it allocates nothing).
    pub fn first(&mut self, name: &[u8], now_ms: u64) -> Option<[u8; 4]> {
        self.entry(name, now_ms)?.addrs.first().copied()
    }

    /// All the addresses held for `name`, copied out.
    pub fn get(&mut self, name: &[u8], now_ms: u64) -> Option<Vec<[u8; 4]>> {
        self.entry(name, now_ms).map(|e| e.addrs.to_vec())
    }

    /// Keep `addrs` for `name` for `ttl_secs` (capped). `NoMemory`: nothing was kept, and what the cache held is as it was; the lookup that asked is not
    /// in error for it.
    pub fn put(
        &mut self,
        name: &[u8],
        addrs: &[[u8; 4]],
        ttl_secs: u32,
        now_ms: u64,
    ) -> Result<(), NoMemory> {
        if addrs.is_empty() || ttl_secs == 0 {
            return Ok(());
        }
        let n = name.strip_suffix(b".").unwrap_or(name);
        // (every allocation first: the name twice, the addresses, the room in both tables; then steps that cannot refuse)
        let mut key = FVec::try_from_slice(n)?;
        key.as_mut_slice().make_ascii_lowercase();
        let by_expiry = key.try_clone()?;
        let addrs = FVec::try_from_slice(addrs)?;
        self.by_name.reserve(1)?;
        self.expiry.reserve(1)?;
        self.expire(now_ms);
        if let Some(old) = self.by_name.remove(key.as_slice()) {
            self.visits += 1;
            self.expiry.discard(&(old.until, old.seq));
        }
        if self.by_name.len() >= CACHE_ENTRIES {
            self.evict_first();
        }
        let until = now_ms.saturating_add(u64::from(ttl_secs.min(MAX_TTL_SECS)) * 1000);
        self.seq = self.seq.wrapping_add(1);
        let seq = self.seq;
        // (room was made above for one more in each)
        falloc::Reserved::reserved(self.expiry.insert_reserved((until, seq), by_expiry));
        falloc::Reserved::reserved(
            self.by_name
                .insert_reserved(key, Entry { addrs, until, seq }),
        );
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------------- the query

/// What the caller should do next.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Step {
    /// Send this query now (then call `next_deadline` for when to look again).
    Send(Vec<u8>),
    /// Nothing to do until the deadline.
    Wait,
    /// The lookup is over: the addresses and their TTL in seconds (the smallest of the address records and the CNAME records that led to
    /// them), or why not.
    Done(Result<(Vec<[u8; 4]>, u32), Failure>),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Failure {
    NoSuchName,
    NoData,
    Truncated,
    /// No answer in time (or only server failures).
    Timeout,
    BadName,
}

/// One lookup: sends at 0, 1 s and 3 s, fails 4 s after the last send (7 s in all).
pub struct Query {
    name: Vec<u8>,
    first_id: u16,
    sent: usize,
    start_ms: u64,
    started: bool,
    done: bool,
}

const SENDS: [u64; 3] = [0, 1000, 3000];
const FAIL_AT: u64 = 7000;

impl Query {
    /// `id_seed` makes the first identifier; each re-send uses the next one (so a late answer to an earlier send is still ours).
    pub fn new(name: &[u8], id_seed: u16) -> Query {
        Query {
            name: name.to_vec(),
            first_id: id_seed,
            sent: 0,
            start_ms: 0,
            started: false,
            done: false,
        }
    }

    fn id(&self, n: usize) -> u16 {
        self.first_id.wrapping_add(n as u16)
    }

    pub fn poll(&mut self, now_ms: u64) -> Step {
        if self.done {
            return Step::Wait;
        }
        if !self.started {
            self.started = true;
            self.start_ms = now_ms;
        }
        if self.sent < SENDS.len() && now_ms >= self.start_ms + SENDS[self.sent] {
            let id = self.id(self.sent);
            self.sent += 1;
            return match build_query(id, &self.name) {
                Ok(q) => Step::Send(q),
                Err(_) => {
                    self.done = true;
                    Step::Done(Err(Failure::BadName))
                }
            };
        }
        if self.sent == SENDS.len() && now_ms >= self.start_ms + FAIL_AT {
            self.done = true;
            return Step::Done(Err(Failure::Timeout));
        }
        Step::Wait
    }

    /// When `poll` next has something to do (milliseconds on the caller's clock).
    pub fn next_deadline(&self) -> u64 {
        if self.sent < SENDS.len() {
            self.start_ms + SENDS[self.sent]
        } else {
            self.start_ms + FAIL_AT
        }
    }

    /// Feed a received datagram. `Some(Done(..))` when it settles the lookup; ignored (None) otherwise.
    pub fn on_response(&mut self, msg: &[u8]) -> Option<Step> {
        if self.done {
            return None;
        }
        for n in 0..self.sent {
            match parse_response(msg, self.id(n), &self.name) {
                Ok(Some(r)) => {
                    let out = match r {
                        Reply::Addresses { addrs, ttl } => Ok((addrs, ttl)),
                        Reply::NoSuchName => Err(Failure::NoSuchName),
                        Reply::NoData => Err(Failure::NoData),
                        Reply::Truncated => Err(Failure::Truncated),
                        Reply::ServerFailure => return None, // as good as no answer: keep waiting and retrying
                    };
                    self.done = true;
                    return Some(Step::Done(out));
                }
                Ok(None) => continue,
                Err(_) => return None,
            }
        }
        None
    }
}
