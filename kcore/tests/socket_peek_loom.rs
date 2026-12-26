//! IPK3: a peek racing a read, under loom and shuttle. The end (`kcore::sockbuf::SockBuf`) is behind one mutex (the pair's lock). One thread reads the whole stream (a claim of up to
//! two pages, then its commit, in two takes of the lock, as a read does); the other peeks twice, each in slices of half a page with the lock taken for one slice at a time and let go
//! for its copy, as `socket_peek_copy_in` does. The stream is a pattern (the byte at position `p` is `p % 251`) that two pages and a half long.
//! **Whatever the interleaving: every byte a peek returns is the stream's byte at its position (a run of the stream, never a gap and never a byte twice), the run starts at the front
//! of the stream when the peek began (not before what was taken), the read never finds nothing to claim while bytes are queued (a peek holds nothing: the read does not start again, wait or
//! fail because of it), and the reader reads every byte once, in order.**
//!
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test socket_peek_loom --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test socket_peek_loom --target-dir target/shuttle
#![cfg(any(loom, shuttle))]

use kcore::sockbuf::{Charger, Claim, Page, Payload, SockBuf, Stage, WriteCx, PAGE};
use std::sync::Arc;

#[cfg(loom)]
use loom::{sync::Mutex, thread};
#[cfg(shuttle)]
use shuttle::{sync::Mutex, thread};

fn explore(f: impl Fn() + Send + Sync + 'static) {
    #[cfg(loom)]
    {
        let mut b = loom::model::Builder::new();
        b.preemption_bound = Some(3);
        b.check(f);
    }
    #[cfg(shuttle)]
    {
        let f = Arc::new(f);
        let g = f.clone();
        shuttle::check_random(move || f(), 3000);
        shuttle::check_pct(move || g(), 3000, 3);
    }
}

struct Free;
impl Charger for Free {
    fn charge(&mut self) -> bool {
        true
    }
    fn credit(&mut self, _: usize) {}
}

const TOTAL: usize = 2 * PAGE + PAGE / 2;

fn pat(p: usize) -> u8 {
    (p % 251) as u8
}

fn world() -> Arc<Mutex<SockBuf>> {
    let mut b = SockBuf::new().unwrap();
    let mut pay = Free;
    let mut at = 0usize;
    for chunk in [PAGE, PAGE, PAGE / 2] {
        let mut pg = Page::new().unwrap();
        pg.append(&(at..at + chunk).map(pat).collect::<Vec<_>>());
        let mut pages = Stage::try_with_room(2).unwrap();
        pages.push(pg);
        let mut cx = WriteCx {
            atomic: false,
            short: false,
            may_grow: true,
            pay: &mut pay,
        };
        b.write(
            Payload::Pages {
                pages: &mut pages,
                len: chunk,
                reserve: false,
                head: &[],
            },
            &mut cx,
        )
        .unwrap();
        at += chunk;
    }
    assert_eq!((b.written() as usize, b.taken()), (TOTAL, 0));
    Arc::new(Mutex::new(b))
}

/// The reader: claims, copies, commits, until the stream is read; a claim that finds nothing while bytes are queued is the failure the test looks for.
fn reader(sh: Arc<Mutex<SockBuf>>) -> Vec<u8> {
    let mut out = Vec::new();
    while out.len() < TOTAL {
        let mut claim = Claim::new();
        let n = {
            let mut g = sh.lock().unwrap();
            let q = g.queued();
            let n = g.claim(2 * PAGE, &mut claim);
            assert!(
                n.is_some() || q == 0,
                "a read found nothing to claim with {q} bytes queued: a peek held the end"
            );
            n
        };
        let Some(n) = n else {
            // (not all written yet: nothing is, the stream is all queued at the start)
            panic!("the stream was queued whole");
        };
        // (the first read commits only part of what it claimed, a page and a bit less: the rest goes back at the front, as a copy that fell short does)
        let keep = if out.is_empty() {
            n.min(PAGE + PAGE / 2 - 1)
        } else {
            n
        };
        let mut got = Vec::new();
        for s in claim.slices(n) {
            got.extend_from_slice(s);
        }
        got.truncate(keep);
        out.extend_from_slice(&got);
        let mut g = sh.lock().unwrap();
        g.commit(&mut claim, keep);
    }
    out
}

/// One peek of up to `max` bytes, a half page a slice: the position it began at and its bytes.
fn peek(sh: &Arc<Mutex<SockBuf>>, max: usize) -> Option<(u64, Vec<u8>)> {
    let mut slice = vec![0u8; PAGE / 2];
    let (pos, n, first) = {
        let g = sh.lock().unwrap();
        let (pos, n) = g.peek_start(max)?;
        let k = n.min(slice.len());
        let got = g.peek_copy(pos, &mut slice[..k]);
        (pos, n, slice[..got].to_vec())
    };
    let mut bytes = first;
    while bytes.len() < n {
        let k = (n - bytes.len()).min(slice.len());
        let got = {
            let g = sh.lock().unwrap();
            g.peek_copy(pos + bytes.len() as u64, &mut slice[..k])
        };
        if got == 0 {
            break;
        }
        bytes.extend_from_slice(&slice[..got]);
    }
    Some((pos, bytes))
}

#[test]
fn a_peek_racing_a_read_sees_bytes_of_the_stream_and_the_read_never_starts_again() {
    explore(|| {
        let sh = world();
        let p = sh.clone();
        let t = thread::spawn(move || {
            let mut runs = Vec::new();
            for _ in 0..2 {
                if let Some(r) = peek(&p, 3 * PAGE) {
                    runs.push(r);
                }
            }
            runs
        });
        let out = reader(sh.clone());
        let runs = t.join().unwrap();
        assert_eq!(out.len(), TOTAL);
        assert!(
            out.iter().enumerate().all(|(i, &b)| b == pat(i)),
            "the read's bytes, in order, once"
        );
        for (pos, bytes) in runs {
            assert!(
                !bytes.is_empty(),
                "a peek that began returned its first slice"
            );
            for (i, &b) in bytes.iter().enumerate() {
                assert_eq!(
                    b,
                    pat(pos as usize + i),
                    "a peeked byte is the stream's at its position"
                );
            }
        }
    });
}
