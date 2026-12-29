//! FA9 (FA0, OD422): the sync of the volumes at a session's end takes no room, so a refused allocation cannot skip it. The listing is the registry's
//! wire format, prebuilt; then every allocation fails.

use failalloc::{arm, disarm, set_persist, start, EXEMPT};
use falloc::FVec;
use proto::file::{decode_entries, push_entry, Request, MAX_COMPONENT, REQUEST_HEADER};
use proto::volsync::{sync_volumes, Volumes};
use std::sync::atomic::Ordering::Relaxed;

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

/// A registry that answers two names to a page.
struct Fake {
    names: Vec<Vec<u8>>,
    pages: Vec<FVec<u8>>,
    synced: Vec<Vec<u8>>,
    /// Pages asked for: bounded, so that a walk that does not advance fails and does not run for ever.
    asked: usize,
}

impl Fake {
    fn new(names: &[&[u8]]) -> Fake {
        let names: Vec<Vec<u8>> = names.iter().map(|n| n.to_vec()).collect();
        // (the page after nothing, then after each name)
        let pages = (0..=names.len())
            .map(|from| {
                let mut out = FVec::new();
                for n in names.iter().skip(from).take(2) {
                    assert!(push_entry(&mut out, 4096, false, false, 0, n).unwrap());
                }
                out
            })
            .collect();
        Fake {
            names,
            pages,
            synced: Vec::new(),
            asked: 0,
        }
    }
}

impl Volumes for Fake {
    type Error = ();
    fn page(&mut self, after: &[u8], name: &mut dyn FnMut(&[u8])) -> Result<(), ()> {
        self.asked += 1;
        if self.asked > 4 * self.names.len() {
            return Err(());
        }
        let from = if after.is_empty() {
            0
        } else {
            1 + self.names.iter().position(|n| n == after).ok_or(())?
        };
        for e in decode_entries(&self.pages[from]).map_err(|_| ())? {
            name(e.name);
        }
        Ok(())
    }
    fn sync(&mut self, name: &[u8]) {
        EXEMPT.fetch_add(1, Relaxed);
        self.synced.push(name.to_vec());
        EXEMPT.fetch_sub(1, Relaxed);
    }
}

#[test]
fn every_volume_is_synced_when_no_allocation_succeeds() {
    let long = [b"vol-uuid-".as_slice(), &[b'f'; MAX_COMPONENT - 9]].concat();
    let mut reg = Fake::new(&[
        b"clock",
        b"memd",
        b"vol-data",
        b"vol-uuid-1",
        b"vol-uuid-2",
        b"vol-uuid-3",
        &long,
        b"zzz",
    ]);
    start(1);
    set_persist(true);
    arm();
    let r = sync_volumes(&mut reg);
    disarm();
    set_persist(false);
    assert_eq!(r, Ok(()));
    assert_eq!(
        reg.synced,
        [
            b"vol-uuid-1".to_vec(),
            b"vol-uuid-2".to_vec(),
            b"vol-uuid-3".to_vec(),
            long
        ]
    );
}

#[test]
fn the_reserved_request_buffer_holds_the_longest_listing_request() {
    let cookie = [b'c'; MAX_COMPONENT];
    let mut req = FVec::try_with_capacity(REQUEST_HEADER + MAX_COMPONENT).unwrap();
    start(1);
    set_persist(true);
    arm();
    let r = Request {
        txid: 1,
        op: proto::file::op::READDIR,
        flags: 0,
        rights: 0,
        a: 0,
        b: 0,
        payload: &cookie,
    }
    .encode_into(&mut req);
    let asked = disarm();
    set_persist(false);
    assert!(r.is_ok() && asked == 0, "{asked} allocations");
}
