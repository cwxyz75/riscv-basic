//! IPK2, the work of a socket call under the end's lock: the bytes copied and the pages moved (and the entries of the queue's map stepped over) by one write or one read do not
//! depend on the capacity or on how long the queue is. The same calls are made on an end whose capacity is 64 KiB and on one of 16 MiB, each with its queue nearly full (15 pages,
//! and 4,095): the counts are equal, and bounded by a page of bytes and `MAX_PAGES` moves. (The old queue copied up to 64 KiB under the lock for a read, and a write's
//! check walked the length of what was queued.) The work counters are the process's (one test reads them); the slot-take counts of the second test are the thread's.
use kcore::sockbuf::{
    work, Charger, Claim, Page, Payload, SockBuf, Stage, WriteCx, MAX_PAGES, PAGE, SMALL,
};

struct Free;
impl Charger for Free {
    fn charge(&mut self) -> bool {
        true
    }
    fn credit(&mut self, _: usize) {}
}

/// A write as the call makes it: staged pages (or the bytes), then one take.
fn write(b: &mut SockBuf, data: &[u8]) -> usize {
    let len = data.len();
    let mut pay = Free;
    let mut cx = WriteCx {
        atomic: false,
        short: false,
        may_grow: true,
        pay: &mut pay,
    };
    if len <= SMALL {
        if let Ok(n) = b.write(Payload::Bytes(data), &mut cx) {
            return n;
        }
    }
    let mut pages = Stage::try_with_room(MAX_PAGES + 1).unwrap();
    for chunk in data.chunks(PAGE) {
        let mut pg = Page::new().unwrap();
        pg.append(chunk);
        pages.push(pg);
    }
    b.write(
        Payload::Pages {
            pages: &mut pages,
            len,
            reserve: false,
            head: &[],
        },
        &mut cx,
    )
    .unwrap()
}

fn read(b: &mut SockBuf, max: usize) -> usize {
    let mut claim = Claim::new();
    let n = b.claim(max, &mut claim).unwrap();
    let got = n.min(max);
    let d = b.commit(&mut claim, got);
    let _ = d;
    got
}

/// The work of each call, on an end of `capacity` bytes whose queue holds all but about two pages of it.
fn work_at(capacity: usize) -> Vec<(u64, u64, u64)> {
    let mut b = SockBuf::new().unwrap();
    b.set_capacity(capacity as u64);
    let fill = vec![5u8; PAGE * 8];
    while b.room() > PAGE * 5 {
        write(&mut b, &fill[..PAGE]);
    }
    // (a partial tail: the next writes fill it first)
    write(&mut b, &fill[..100]);
    let mut out = Vec::new();
    let calls: [(&str, usize); 7] = [
        ("write 1 byte", 1),
        ("write 100 bytes", 100),
        ("write a page", PAGE),
        ("write 2 pages", 2 * PAGE),
        ("read 100", 100),
        ("read 8 pages", 8 * PAGE),
        ("read 64 KiB", 65536),
    ];
    for (name, n) in calls {
        let (c0, m0) = work();
        let v0 = kcore::fmap::visits();
        if name.starts_with("write") {
            write(&mut b, &fill[..n]);
        } else {
            read(&mut b, n);
        }
        let (c1, m1) = work();
        let v1 = kcore::fmap::visits();
        println!(
            "capacity {capacity}: {name}: copied {} moved {} visits {}",
            c1 - c0,
            m1 - m0,
            v1 - v0
        );
        out.push((c1 - c0, m1 - m0, v1 - v0));
    }
    out
}

#[test]
fn the_work_under_the_lock_does_not_depend_on_the_capacity() {
    let small = work_at(64 * 1024);
    let big = work_at(16 * 1024 * 1024);
    // (the last call, a read of everything the end may give: 17 pages at most, and the 64 KiB end holds fewer: it is bounded, not equal)
    let n = small.len() - 1;
    assert_eq!(small[..n], big[..n], "the bytes copied, pages moved and entries visited per call are the same at 64 KiB and 16 MiB");
    assert!(small[n].1 <= big[n].1 && small[n].0 == 0 && big[n].0 == 0);
    for (c, m, _) in small.iter().chain(&big) {
        assert!(*c <= (PAGE * 2) as u64, "{c} bytes copied under the lock");
        assert!(
            *m <= (2 * MAX_PAGES) as u64,
            "{m} pages moved under the lock"
        );
    }
}

/// OQ2: a pair made without RIGHTS pays nothing for the rights: a plain write and a plain read take the same slot locks (pinned: 3 and 6) as on a pair made with RIGHTS that holds no record (the
/// ring's test is one `Option` and one length, under the lock the call already holds), and a write that carries a handle takes the same as a plain one (the record is queued in the
/// take that queues the bytes: no lock of its own).
#[test]
fn a_plain_pair_takes_the_locks_it_took_before_rights() {
    use kcore::handle::HandleTable;
    use kcore::ipc::{
        event_create, socket_create, socket_create_rights, socket_read, socket_write,
        socket_write_rights,
    };
    use kcore::order::slot_takes;
    fn takes<R>(f: impl FnOnce() -> R) -> (R, u64) {
        let before = slot_takes();
        let r = f();
        (r, slot_takes() - before)
    }
    let mut own = kcore::ipc::KOwned::new();
    let mut reg = own.cx();
    reg.obs_enable().unwrap();
    let mut t = HandleTable::new(64);
    let (px, py) = socket_create(&mut reg, &mut t).unwrap();
    let (rx, ry) = socket_create_rights(&mut reg, &mut t).unwrap();
    assert!(slot_takes() > 0, "the host build counts no slot takes");
    // (warm: the first write of an end makes its queue's first entries)
    socket_write(&mut reg, &t, px, b"w").unwrap();
    socket_write(&mut reg, &t, rx, b"w").unwrap();
    socket_read(&mut reg, &t, py, 8).unwrap();
    socket_read(&mut reg, &t, ry, 8).unwrap();
    let (r, plain_write) = takes(|| socket_write(&mut reg, &t, px, b"abc"));
    r.unwrap();
    let (r, rights_write) = takes(|| socket_write(&mut reg, &t, rx, b"abc"));
    r.unwrap();
    let (r, plain_read) = takes(|| socket_read(&mut reg, &t, py, 8));
    r.unwrap();
    let (r, rights_read) = takes(|| socket_read(&mut reg, &t, ry, 8));
    r.unwrap();
    // (absolute counts, pinned: a comparison of the two pairs in one build cannot see both gain a take. The numbers are the ones observed on the pair's two ends before rights: a write is one
    // take of the pair's locks and its settle, a read the claim's and the commit's)
    assert_eq!(
        (plain_write, rights_write),
        (3, 3),
        "a write's slot takes (plain pair, pair with RIGHTS)"
    );
    assert_eq!(
        (plain_read, rights_read),
        (6, 6),
        "a read's slot takes (plain pair, pair with RIGHTS)"
    );
    let e = event_create(&mut reg, &mut t).unwrap();
    let (r, carrying) = takes(|| socket_write_rights(&mut reg, &mut t, rx, e, b"abc"));
    r.unwrap();
    // (the handle's detach and finish are the table's: they look at the object as a channel write's handles do, so the count is the plain write's plus what they add: none of its own for the record)
    assert_eq!(
        carrying, 6,
        "a write that carries a handle: the plain write's 3 and the table's detach and finish, none for the record"
    );
    eprintln!(
        "slot takes: plain write {plain_write}, read {plain_read}, carrying write {carrying}"
    );
}
