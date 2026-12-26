//! IPK2: a socket end's data in pages (`kcore::sockbuf`), against a reference. A random walk of writes (small, page-sized, bigger, all-or-nothing), reads (whole,
//! partial, aborted) and capacity changes over one end, under a maker whose limit is a number of pages, and under a heap that sometimes refuses:
//!
//! * the bytes and their order are a plain queue's (the reference);
//! * **WRITABLE is exact**: after every step, if the end says WRITABLE a write of what it needs (`need`: 1, or the size of the all-or-nothing write that was
//!   refused) is taken whole, except once, for the maker's limit, which then tells the end (`charge_refused`) and lowers WRITABLE; if it says not, that write
//!   is refused and nothing changes;
//! * the charge is the pages: `pages_owned == 1 + charged - credited` after every step, and a destroyed end's credit is what is left;
//! * an empty end always takes a write, whatever the limit and the heap say;
//! * a read that gives back a page clears the refusal, and with the job at its limit and the buffer half full a writer is told once and the end's WRITABLE
//!   rises once for each page a read gives back.
use kcore::sockbuf::{
    Charger, Claim, Page, Payload, SockBuf, Stage, WriteCx, WriteErr, MAX_PAGES, PAGE, SMALL,
};
use std::collections::VecDeque;

mod common;
use common::{Rng, SEEDS, STEPS};

/// The maker: a limit in pages, and what is charged now.
struct Maker {
    limit: usize,
    used: usize,
    /// Every charge made and every credit (the sums).
    charged: usize,
    credited: usize,
}

impl Charger for Maker {
    fn charge(&mut self) -> bool {
        if self.used >= self.limit {
            return false;
        }
        self.used += 1;
        self.charged += 1;
        true
    }
    fn credit(&mut self, pages: usize) {
        self.used -= pages;
        self.credited += pages;
    }
}

/// The write as the call does it (`ipc::socket_write_flow`): small bytes stay as they are, bigger ones are staged in pages before the lock (the heap may
/// refuse, from the `heap` pages it has left), a small write that needs a page stages one and writes again, a write with no page to stage claims the reserve.
fn write(
    b: &mut SockBuf,
    m: &mut Maker,
    heap: &mut usize,
    data: &[u8],
    atomic: bool,
) -> Result<usize, WriteErr> {
    let len = data.len();
    let take = |heap: &mut usize| -> Option<Page> {
        if *heap == 0 {
            return None;
        }
        *heap -= 1;
        Page::new().ok()
    };
    if len <= SMALL {
        let mut cx = WriteCx {
            atomic,
            short: false,
            may_grow: true,
            pay: m,
        };
        return match b.write(Payload::Bytes(data), &mut cx) {
            Err(WriteErr::NeedPage) => {
                let Some(mut pg) = take(heap) else {
                    return Err(WriteErr::NoMemory);
                };
                pg.append(data);
                let mut pages = Stage::try_with_room(MAX_PAGES + 1).unwrap();
                pages.push(pg);
                b.write(
                    Payload::Pages {
                        pages: &mut pages,
                        len,
                        reserve: false,
                        head: &[],
                    },
                    &mut cx,
                )
            }
            r => r,
        };
    }
    let want = len.div_ceil(PAGE);
    let mut pages = Stage::try_with_room(MAX_PAGES + 1).unwrap();
    let mut short = false;
    while pages.len() < want {
        let Some(mut pg) = take(heap) else {
            short = true;
            break;
        };
        let at = pages.len() * PAGE;
        pg.append(&data[at..(at + PAGE).min(len)]);
        pages.push(pg);
    }
    let mut cx = WriteCx {
        atomic,
        short,
        may_grow: true,
        pay: m,
    };
    if pages.is_empty() {
        // (no page to stage: the reserve, claimed, filled with no lock held, and linked)
        let Some(mut pg) = b.claim_reserve(true)? else {
            return Err(WriteErr::ShouldWait);
        };
        let n = len.min(PAGE);
        pg.append(&data[..n]);
        pages.push(pg);
        return b.write(
            Payload::Pages {
                pages: &mut pages,
                len: n,
                reserve: true,
                head: &[],
            },
            &mut cx,
        );
    }
    let eff = if pages.len() < want {
        pages.len() * PAGE
    } else {
        len
    };
    b.write(
        Payload::Pages {
            pages: &mut pages,
            len: eff,
            reserve: false,
            head: &[],
        },
        &mut cx,
    )
}

/// A read of up to `max` bytes, taking `take` of what it claimed (a short copy), or none (`abort`). The bytes taken.
fn read(b: &mut SockBuf, m: &mut Maker, max: usize, abort: bool, frac: u64) -> Option<Vec<u8>> {
    let mut claim = Claim::new();
    let n = b.claim(max, &mut claim)?;
    let mut bytes = Vec::new();
    for s in claim.slices(n) {
        bytes.extend_from_slice(s);
    }
    assert_eq!(bytes.len(), n);
    if abort {
        b.abort(&mut claim);
        return Some(Vec::new());
    }
    let k = (n as u64 * frac / 100).max(1) as usize;
    let k = k.min(n);
    bytes.truncate(k);
    let done = b.commit(&mut claim, k);
    if done.freed > 0 {
        m.credit(done.freed);
    }
    Some(bytes)
}

struct Ref {
    q: VecDeque<u8>,
}

fn check(b: &SockBuf, m: &Maker, r: &Ref) {
    assert_eq!(b.unread(), r.q.len(), "the bytes queued");
    assert_eq!(b.readable(), !r.q.is_empty() && !b.reading());
    assert_eq!(
        b.pages_owned(),
        1 + m.charged - m.credited,
        "the charge is the pages (the reserve is the one page made with the end)"
    );
    assert_eq!(m.used, 1 + m.charged - m.credited);
    b.audit().unwrap();
}

/// What a writer that is told WRITABLE does: a write of `need`.
fn probe(b: &mut SockBuf, m: &mut Maker, heap: &mut usize, r: &mut Ref, tag: u64) {
    let (flag_before, need) = b.flags();
    let was = b.writable();
    let need = need as usize;
    let data: Vec<u8> = (0..need).map(|i| (i as u64 ^ tag) as u8).collect();
    let used_before = m.used;
    let res = write(b, m, heap, &data, need > 1);
    match res {
        Ok(n) => {
            assert!(
                was || flag_before != 0,
                "a write of {need} was taken though WRITABLE was low and no refusal was remembered"
            );
            if need > 1 {
                assert_eq!(n, need, "all or nothing");
            }
            r.q.extend(&data[..n]);
        }
        Err(WriteErr::ShouldWait) => {
            assert!(
                !was || (m.used == m.limit && used_before == m.limit),
                "WRITABLE was up for a write of {need} that was refused (job {}/{}, heap {})",
                m.used,
                m.limit,
                *heap
            );
            assert!(!b.writable(), "told SHOULD_WAIT, and WRITABLE is still up");
        }
        Err(WriteErr::NoMemory) => {
            assert!(*heap == 0, "no heap");
            assert!(!was || *heap == 0);
        }
        Err(e) => panic!("{e:?}"),
    }
}

#[test]
fn random_walk_against_a_queue() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed);
        let mut b = SockBuf::new().unwrap();
        let mut m = Maker {
            limit: 1 + rng.below(20) as usize,
            used: 1,
            charged: 1 - 1,
            credited: 0,
        };
        // (the reserve was charged with the end: the limit counts it)
        m.used = 1;
        m.charged = 0;
        let mut heap;
        let mut r = Ref { q: VecDeque::new() };
        let mut tag = 0u64;
        check(&b, &m, &r);
        for _ in 0..STEPS {
            tag += 1;
            match rng.below(10) {
                0..=3 => {
                    let n = match rng.below(4) {
                        0 => 1 + rng.below(SMALL as u64) as usize,
                        1 => 1 + rng.below(PAGE as u64) as usize,
                        2 => PAGE,
                        _ => 1 + rng.below(70_000) as usize,
                    };
                    let atomic = n <= PAGE && rng.chance(30);
                    heap = if rng.chance(20) {
                        rng.below(3) as usize
                    } else {
                        usize::MAX
                    };
                    let data: Vec<u8> = (0..n).map(|i| (i as u64 ^ tag) as u8).collect();
                    let empty = r.q.is_empty() && !b.reading() && b.reserve_free();
                    let res = write(&mut b, &mut m, &mut heap, &data, atomic);
                    match res {
                        Ok(k) => {
                            assert!((1..=n).contains(&k));
                            if atomic {
                                assert_eq!(k, n);
                            }
                            r.q.extend(&data[..k]);
                        }
                        Err(WriteErr::ShouldWait) => {
                            assert!(!empty || n > PAGE && false, "an empty end took no write");
                            assert!(!r.q.is_empty() || b.reserve_claimed());
                        }
                        Err(WriteErr::NoMemory) => {
                            assert!(!empty, "an empty end always takes a write");
                        }
                        Err(e) => panic!("{e:?}"),
                    }
                    if empty && n <= PAGE {
                        assert!(
                            res.is_ok(),
                            "an empty socket takes a write of up to PIPE_BUF: {res:?}"
                        );
                    }
                }
                4..=6 => {
                    let max = 1 + rng.below(70_000) as usize;
                    let abort = rng.chance(10);
                    let frac = [100, 100, 50, 1][rng.below(4) as usize];
                    let had = r.q.clone();
                    match read(&mut b, &mut m, max, abort, frac) {
                        None => assert!(r.q.is_empty(), "a read found nothing with bytes queued"),
                        Some(bytes) => {
                            assert!(abort || !bytes.is_empty());
                            let want: Vec<u8> = had.iter().take(bytes.len()).copied().collect();
                            assert_eq!(bytes, want, "the bytes and their order");
                            r.q.drain(..bytes.len());
                        }
                    }
                }
                7 => {
                    let cap = match rng.below(4) {
                        0 => PAGE as u64,
                        1 => 1 + rng.below(100_000),
                        2 => 65536,
                        _ => 1 << 20,
                    };
                    b.set_capacity(cap);
                    assert_eq!(b.capacity() % PAGE, 0);
                    assert!(b.capacity() as u64 >= cap.max(PAGE as u64));
                }
                _ => {
                    heap = usize::MAX;
                    probe(&mut b, &mut m, &mut heap, &mut r, tag);
                }
            }
            check(&b, &m, &r);
        }
        // the destroyed end's credit is what it owns
        let owned = b.pages_owned();
        assert_eq!(owned, 1 + m.charged - m.credited);
    }
}

/// With the job at its limit and the buffer half full, a writer is told once, WRITABLE is low, and it rises once for each page a read gives back.
#[test]
fn a_writer_at_the_limit_is_told_once_and_woken_once_per_page_read() {
    let mut b = SockBuf::new().unwrap();
    // (the limit: the reserve and two pages more)
    let mut m = Maker {
        limit: 3,
        used: 1,
        charged: 0,
        credited: 0,
    };
    let mut heap = usize::MAX;
    let page = vec![5u8; PAGE];
    // two pages are charged; the third finds the limit and takes the reserve (the last page: it is a page given back that the next write waits for)
    assert_eq!(write(&mut b, &mut m, &mut heap, &page, false), Ok(PAGE));
    assert_eq!(write(&mut b, &mut m, &mut heap, &page, false), Ok(PAGE));
    assert!(b.writable(), "room up to the capacity, nothing refused yet");
    assert_eq!(write(&mut b, &mut m, &mut heap, &page, false), Ok(PAGE));
    assert_eq!(m.charged, 2);
    assert!(
        !b.writable(),
        "the refusal for the limit is remembered: low until a page is given back"
    );
    // the limit: the next page cannot be charged: SHOULD_WAIT once, and WRITABLE is low
    assert_eq!(
        write(&mut b, &mut m, &mut heap, &page, false),
        Err(WriteErr::ShouldWait)
    );
    assert!(!b.writable(), "told once: WRITABLE is low");
    assert_eq!(
        write(&mut b, &mut m, &mut heap, &page, false),
        Err(WriteErr::ShouldWait)
    );
    assert!(!b.writable());
    // a read that takes part of a page gives none back: still low
    assert!(read(&mut b, &mut m, 10, false, 100).is_some());
    assert!(!b.writable(), "no page given back");
    // a read that gives a page back raises it, once
    assert!(read(&mut b, &mut m, PAGE, false, 100).is_some());
    assert!(b.writable(), "a page was given back");
    // that page is taken by the next write, and the end is told again
    assert!(write(&mut b, &mut m, &mut heap, &page, false).is_ok());
    assert_eq!(
        write(&mut b, &mut m, &mut heap, &page, false),
        Err(WriteErr::ShouldWait)
    );
    assert!(!b.writable());
}

/// An empty end always takes a write, whatever the limit and the heap: the reserve.
#[test]
fn an_empty_socket_takes_a_write_at_a_spent_limit_and_with_no_heap() {
    for len in [1usize, 100, SMALL, SMALL + 1, 1000, PAGE] {
        for (limit, heap0) in [(1usize, usize::MAX), (1, 0), (100, 0)] {
            let mut b = SockBuf::new().unwrap();
            let mut m = Maker {
                limit,
                used: 1,
                charged: 0,
                credited: 0,
            };
            let mut heap = heap0;
            let data = vec![9u8; len];
            for atomic in [false, true] {
                let mut b2 = SockBuf::new().unwrap();
                let mut m2 = Maker {
                    limit,
                    used: 1,
                    charged: 0,
                    credited: 0,
                };
                let mut h2 = heap0;
                assert_eq!(
                    write(&mut b2, &mut m2, &mut h2, &data, atomic),
                    Ok(len),
                    "len {len} limit {limit} heap {heap0} atomic {atomic}"
                );
                assert_eq!(b2.unread(), len);
            }
            assert_eq!(write(&mut b, &mut m, &mut heap, &data, false), Ok(len));
            assert_eq!(m.charged, 0, "the reserve was used: nothing charged");
        }
    }
}

/// A write of more than a page to an empty socket with no heap takes a page's worth (the reserve), not nothing.
#[test]
fn a_big_write_with_no_heap_takes_the_reserve() {
    let mut b = SockBuf::new().unwrap();
    let mut m = Maker {
        limit: 1,
        used: 1,
        charged: 0,
        credited: 0,
    };
    let mut heap = 0;
    let data = vec![1u8; 30_000];
    assert_eq!(write(&mut b, &mut m, &mut heap, &data, false), Ok(PAGE));
    // (the reserve is in the queue: the end holds bytes and has no room: SHOULD_WAIT, WRITABLE low)
    assert_eq!(
        write(&mut b, &mut m, &mut heap, &data, false),
        Err(WriteErr::ShouldWait)
    );
    assert!(!b.writable());
}

/// An all-or-nothing write that is refused for room is queued whole once there is room, never in part, and WRITABLE rises exactly then.
#[test]
fn an_atomic_write_is_all_or_nothing() {
    let mut b = SockBuf::new().unwrap();
    let mut m = Maker {
        limit: 1000,
        used: 1,
        charged: 0,
        credited: 0,
    };
    let mut heap = usize::MAX;
    b.set_capacity(PAGE as u64 * 2);
    // fill 1.5 pages: a page and 2048 bytes
    assert!(write(&mut b, &mut m, &mut heap, &vec![1u8; PAGE + 2048], false).is_ok());
    // room: the tail's 2048 and no more page (capacity two pages): a write of 3000 is refused, nothing queued
    let before = b.unread();
    assert_eq!(
        write(&mut b, &mut m, &mut heap, &vec![2u8; 3000], true),
        Err(WriteErr::ShouldWait)
    );
    assert_eq!(b.unread(), before, "nothing queued");
    assert_eq!(b.flags().1, 3000, "the refused size is remembered");
    assert!(!b.writable());
    // a read of one page frees a page: the room is 2048 + 4096 >= 3000
    assert!(read(&mut b, &mut m, PAGE, false, 100).is_some());
    assert!(b.writable(), "the room reached what was needed");
    assert_eq!(b.flags().1, 1, "need is back to 1 once the room reaches it");
    assert_eq!(
        write(&mut b, &mut m, &mut heap, &vec![2u8; 3000], true),
        Ok(3000)
    );
}

/// A read that does not reach the room an atomic write needs does not lower `need`: WRITABLE stays low.
#[test]
fn a_read_does_not_reset_need_until_the_room_reaches_it() {
    let mut b = SockBuf::new().unwrap();
    let mut m = Maker {
        limit: 1000,
        used: 1,
        charged: 0,
        credited: 0,
    };
    let mut heap = usize::MAX;
    b.set_capacity(PAGE as u64 * 2);
    // two full pages
    assert!(write(&mut b, &mut m, &mut heap, &vec![1u8; PAGE * 2], false).is_ok());
    assert_eq!(
        write(&mut b, &mut m, &mut heap, &vec![2u8; PAGE], true),
        Err(WriteErr::ShouldWait)
    );
    assert_eq!(b.flags().1, PAGE as u32);
    // 100 bytes read, no page freed: the room is still 0
    assert!(read(&mut b, &mut m, 100, false, 100).is_some());
    assert!(!b.writable());
    assert_eq!(b.flags().1, PAGE as u32, "a read alone does not reset need");
}

/// A capacity lower than what is queued is allowed: nothing is lost, and WRITABLE stays low until the end drains below it.
#[test]
fn a_capacity_below_the_queue_is_allowed() {
    let mut b = SockBuf::new().unwrap();
    let mut m = Maker {
        limit: 1000,
        used: 1,
        charged: 0,
        credited: 0,
    };
    let mut heap = usize::MAX;
    assert!(write(&mut b, &mut m, &mut heap, &vec![3u8; PAGE * 5], false).is_ok());
    b.set_capacity(PAGE as u64);
    assert_eq!(b.unread(), PAGE * 5, "nothing is lost");
    assert!(!b.writable());
    while b.unread() > PAGE {
        assert!(read(&mut b, &mut m, PAGE, false, 100).is_some());
    }
    assert!(!b.writable(), "one page queued: full at one page");
    assert!(read(&mut b, &mut m, PAGE, false, 100).is_some());
    assert!(b.writable());
}

/// A page is as the module says: a read claims at most `MAX_PAGES` pages, and the claim is the read's alone.
#[test]
fn a_second_read_waits_while_pages_are_out() {
    let mut b = SockBuf::new().unwrap();
    let mut m = Maker {
        limit: 1000,
        used: 1,
        charged: 0,
        credited: 0,
    };
    let mut heap = usize::MAX;
    assert!(write(&mut b, &mut m, &mut heap, &vec![3u8; 3 * PAGE], false).is_ok());
    let mut c1 = Claim::new();
    let mut c2 = Claim::new();
    assert_eq!(b.claim(PAGE, &mut c1), Some(PAGE));
    assert!(!b.readable(), "READABLE is down while pages are out");
    assert_eq!(b.claim(PAGE, &mut c2), None);
    b.abort(&mut c1);
    assert!(b.readable(), "put back as they were");
    assert_eq!(b.unread(), 3 * PAGE);
}

/// IPK2 review: whatever the queue holds, a claim of the reserve that succeeds is followed by a write of the claimed page that does too (the claim makes the map
/// room that link needs): neither may need to grow the map, which a hot call cannot do.
#[test]
fn a_claimed_reserve_never_fails_for_the_maps_room() {
    for queued_pages in 0..60usize {
        let mut b = SockBuf::new().unwrap();
        b.set_capacity(1 << 20);
        let mut m = Maker {
            limit: 1000,
            used: 0,
            charged: 0,
            credited: 0,
        };
        let mut heap = usize::MAX;
        for _ in 0..queued_pages {
            assert_eq!(
                write(&mut b, &mut m, &mut heap, &[7u8; PAGE], false),
                Ok(PAGE)
            );
        }
        let Ok(Some(mut page)) = b.claim_reserve(false) else {
            continue; // (no room made and growth refused: the call is the full path's)
        };
        page.append(&[9u8; 100]);
        let mut pages = Stage::one(page);
        let mut cx = WriteCx {
            atomic: false,
            short: false,
            may_grow: false,
            pay: &mut m,
        };
        let r = b.write(
            Payload::Pages {
                pages: &mut pages,
                len: 100,
                reserve: true,
                head: &[],
            },
            &mut cx,
        );
        assert_eq!(r, Ok(100), "with {queued_pages} pages queued");
    }
}

/// IPK2 follow-up: the figure the programs see is the figure the kernel charges (a page's block and its share of the queue's map).
#[test]
fn the_abi_page_cost_is_the_kernels() {
    assert_eq!(abi::limits::SOCKET_PAGE_COST, kcore::sockbuf::PAGE_COST);
}

/// IPK2 follow-up (finding 7): a read whose claim list the heap refused (a claim with no room, `Claim::default()`) uses the end's own, gives its pages back, and the
/// end has the list again for the next read, whatever happens to the read (a commit that frees, one that frees nothing, an abort).
#[test]
fn a_read_with_no_heap_for_its_list_uses_the_ends_and_gives_it_back() {
    let mut b = SockBuf::new().unwrap();
    b.set_capacity(1 << 20);
    let mut m = Maker {
        limit: 1000,
        used: 0,
        charged: 0,
        credited: 0,
    };
    let mut heap = usize::MAX;
    for _ in 0..40 {
        assert_eq!(
            write(&mut b, &mut m, &mut heap, &[3u8; PAGE], false),
            Ok(PAGE)
        );
    }
    for (max, take, abort) in [
        (100usize, 100usize, false),
        (PAGE * 3, PAGE * 3, false),
        (PAGE, 0, true),
        (PAGE * 20, PAGE * 17, false),
        (PAGE, PAGE, false),
    ] {
        let mut c = Claim::default();
        let n = b
            .claim(max, &mut c)
            .expect("the end's spare list serves the read");
        assert!(n > 0);
        if abort {
            b.abort(&mut c);
        } else {
            let done = b.commit(&mut c, take.min(n));
            m.credit(done.freed);
        }
    }
    // (the next read, with a list of its own, and then another without: the spare is back every time)
    let mut c = Claim::new();
    assert!(b.claim(PAGE, &mut c).is_some());
    b.abort(&mut c);
    let mut c = Claim::default();
    assert!(b.claim(PAGE, &mut c).is_some());
    b.abort(&mut c);
}

/// IPK2 review (Opus): a write the heap refused, with bytes unread and the reserve in the queue, leaves WRITABLE down although the tail page has room (the writer
/// would be told SHOULD_WAIT again and again otherwise), until a read gives a page back.
#[test]
fn a_heap_refusal_lowers_writable_even_with_room_in_the_tail() {
    let mut b = SockBuf::new().unwrap();
    let mut m = Maker {
        limit: 1000,
        used: 0,
        charged: 0,
        credited: 0,
    };
    let mut heap = 0usize;
    assert_eq!(
        write(&mut b, &mut m, &mut heap, &[1u8; 100], false),
        Ok(100)
    );
    assert!(b.writable(), "the tail has room");
    assert!(
        matches!(b.claim_reserve(true), Ok(None)),
        "the reserve is in the queue"
    );
    b.note_short();
    assert!(
        !b.writable(),
        "refused for the heap: low, though 3,996 bytes are free in the tail"
    );
    let mut c = Claim::new();
    let n = b.claim(PAGE, &mut c).unwrap();
    let done = b.commit(&mut c, n);
    m.credit(done.freed);
    assert!(b.writable(), "a page given back: up again");
}

/// T409: a write staged for a tail of `head.len()` free bytes that finds another is `Restage` with nothing changed (flags, room, queue, charges); one staged for the tail
/// it finds links every page whole and is taken byte for byte. A head that is not shorter than the write is `Restage` too.
#[test]
fn a_write_staged_for_another_tail_is_restaged_and_changes_nothing() {
    let mut b = SockBuf::new().unwrap();
    let mut m = Maker {
        used: 0,
        limit: 100,
        charged: 0,
        credited: 0,
    };
    let mut heap = usize::MAX;
    assert_eq!(
        write(&mut b, &mut m, &mut heap, &vec![1u8; 1000], false),
        Ok(1000)
    );
    let free = b.tail_free();
    assert_eq!(free, PAGE - 1000);
    let data: Vec<u8> = (0..9000u32).map(|i| i as u8).collect();
    let stage = |head_len: usize, len: usize| {
        let mut pages = Stage::try_with_room(MAX_PAGES + 1).unwrap();
        let mut at = head_len;
        while at < len {
            let mut pg = Page::new().unwrap();
            pg.append(&data[at..(at + PAGE).min(len)]);
            pages.push(pg);
            at += PAGE;
        }
        pages
    };
    for (head_len, len) in [
        (free - 1, 9000),
        (free + 1, 9000),
        (free, free),
        (free, free - 1),
    ] {
        let before = (b.flags(), b.room(), b.queued(), b.queue_len(), m.charged);
        let mut pages = stage(head_len.min(len), len);
        let mut cx = WriteCx {
            atomic: false,
            short: false,
            may_grow: true,
            pay: &mut m,
        };
        let r = b.write(
            Payload::Pages {
                pages: &mut pages,
                len,
                reserve: false,
                head: &data[..head_len.min(len)],
            },
            &mut cx,
        );
        assert_eq!(r, Err(WriteErr::Restage), "head {head_len} of {len}");
        assert_eq!(
            before,
            (b.flags(), b.room(), b.queued(), b.queue_len(), m.charged),
            "nothing changed"
        );
    }
    // the head that is the tail's free bytes: every page linked whole, the bytes in order
    let mut pages = stage(free, 9000);
    let mut cx = WriteCx {
        atomic: false,
        short: false,
        may_grow: true,
        pay: &mut m,
    };
    let r = b.write(
        Payload::Pages {
            pages: &mut pages,
            len: 9000,
            reserve: false,
            head: &data[..free],
        },
        &mut cx,
    );
    assert_eq!(r, Ok(9000));
    assert_eq!(b.queued(), 10_000);
    assert_eq!(b.queue_len(), 3, "10,000 bytes in three whole pages");
    assert_eq!(b.tail_free(), 3 * PAGE - 10_000);
}
