//! IPK2, the work of a socket call under the end's lock: the bytes copied and the pages moved (and the entries of the queue's map stepped over) by one write or one read do not
//! depend on the capacity or on how long the queue is. The same calls are made on an end whose capacity is 64 KiB and on one of 16 MiB, each with its queue nearly full (15 pages,
//! and 4,095): the counts are equal, and bounded by a page of bytes and `MAX_PAGES` moves. (The old queue copied up to 64 KiB under the lock for a read, and a write's
//! check walked the length of what was queued.) One test in this binary: the counters are the process's.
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
