//! `doofs::bcache` (SIO3): the block cache under the filesystem and the continuation of a request that misses, against the same
//! filesystem on a plain memory disk as the reference: the same bytes and the same errors, whatever order the reads end in, with
//! writes in between. The disk here takes its bytes when a read is **started** (as a device does that serves in order), so a read
//! that a later write overtakes carries the old bytes.

use doofs::bcache::{CachedDevice, Disk, Sink, Suspended, MAX_RUN};
use doofs::{Fs, NodeId, ROOT};
use fsfmt::{mkfs, mount, DevError, Device, MemDevice, BLOCK};
use memfs::Limits;
use std::collections::BTreeSet;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// A read started and not yet ended: its first block and the bytes of each, taken at the start.
struct Flight {
    addr: u64,
    data: Vec<Result<Box<[u8; BLOCK]>, DevError>>,
}

struct Scripted {
    mem: MemDevice,
    flights: Vec<Flight>,
    rng: Rng,
    room: usize,
    bad: BTreeSet<u64>,
    /// Reads left outstanding do not end.
    hold: bool,
    /// The read of this block ends next, held or not.
    release: Option<u64>,
    started: u64,
    longest: usize,
    waits: u64,
}

impl Scripted {
    fn new(mem: MemDevice, seed: u64, room: usize) -> Scripted {
        Scripted {
            mem,
            flights: Vec::new(),
            rng: Rng(seed * 2 + 1),
            room,
            bad: BTreeSet::new(),
            hold: false,
            release: None,
            started: 0,
            longest: 0,
            waits: 0,
        }
    }
}

impl Disk for Scripted {
    fn blocks(&self) -> u64 {
        Device::blocks(&self.mem)
    }

    fn read(&mut self, addr: u64, buf: &mut [u8; BLOCK]) -> Result<(), DevError> {
        self.waits += 1;
        if self.bad.contains(&addr) {
            return Err(DevError::Io);
        }
        self.mem.read(addr, buf)
    }

    fn start_read(&mut self, addr: u64, count: usize) -> Result<bool, DevError> {
        assert!((1..=MAX_RUN).contains(&count) && addr + count as u64 <= Disk::blocks(self));
        for f in &self.flights {
            let end = f.addr + f.data.len() as u64;
            assert!(
                addr + count as u64 <= f.addr || addr >= end,
                "a block is read once at a time"
            );
        }
        if self.flights.len() >= self.room {
            return Ok(false);
        }
        // (a request of the ring has one status: a bad block fails the whole run)
        let bad = (addr..addr + count as u64).any(|a| self.bad.contains(&a));
        let data = (addr..addr + count as u64)
            .map(|a| {
                if bad {
                    return Err(DevError::Io);
                }
                let mut b = Box::new([0; BLOCK]);
                self.mem.read(a, &mut b).map(|()| b)
            })
            .collect();
        self.flights.push(Flight { addr, data });
        self.started += 1;
        self.longest = self.longest.max(count);
        Ok(true)
    }

    fn completion(&mut self, block: &mut Sink<'_>) -> bool {
        if let Some(at) = self.release.take() {
            if let Some(i) = self.flights.iter().position(|f| f.addr == at) {
                let f = self.flights.swap_remove(i);
                for (addr, d) in (f.addr..).zip(&f.data) {
                    block(addr, d.as_deref().map_err(|e| *e));
                }
                return true;
            }
        }
        if self.flights.is_empty() || self.hold || self.rng.below(3) != 0 {
            return false;
        }
        let i = self.rng.below(self.flights.len() as u64) as usize;
        let f = self.flights.swap_remove(i);
        for (addr, d) in (f.addr..).zip(&f.data) {
            block(addr, d.as_deref().map_err(|e| *e));
        }
        true
    }

    fn write(&mut self, addr: u64, data: &[u8; BLOCK]) -> Result<(), DevError> {
        self.mem.write(addr, data)
    }

    fn flush(&mut self) -> Result<(), DevError> {
        self.mem.flush()
    }
}

fn limits() -> Limits {
    Limits {
        max_nodes: 100_000,
        max_bytes: 1 << 30,
        max_file: 1 << 30,
        max_meta: 1 << 30,
    }
}

const FILES: usize = 6;

fn contents(file: usize, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| (file * 37 + i * 7 + i / 4096) as u8)
        .collect()
}

/// A volume with `FILES` files (and enough names that the tree has some height), and its device.
fn volume() -> (MemDevice, Vec<NodeId>) {
    let mut d = MemDevice::new(4096);
    mkfs(&mut d, [3; 16], "bcache").unwrap();
    let mut fs = Fs::open(mount(d).unwrap(), limits()).unwrap();
    let ids = (0..FILES)
        .map(|f| {
            let id = fs.create_file(ROOT, format!("f{f}").as_bytes()).unwrap();
            fs.write(id, 0, &contents(f, 1000 + f * 9000)).unwrap();
            id
        })
        .collect();
    for i in 0..200 {
        fs.create_file(ROOT, format!("other-file-number-{i}").as_bytes())
            .unwrap();
    }
    fs.commit().unwrap();
    (fs.into_volume().into_device(), ids)
}

fn open(disk: Scripted, cap: usize) -> Fs<CachedDevice<Scripted>> {
    Fs::open(mount(CachedDevice::new(disk, cap)).unwrap(), limits()).unwrap()
}

#[derive(Debug, Clone, Copy)]
enum Req {
    Read(usize, u64, usize),
    Stat(usize),
    Missing,
    Write(usize, u64, usize, u8),
    Truncate(usize, u64),
}

fn request(rng: &mut Rng) -> Req {
    let f = rng.below(FILES as u64) as usize;
    match rng.below(10) {
        0 => Req::Write(
            f,
            rng.below(30_000),
            rng.below(9000) as usize + 1,
            rng.below(255) as u8,
        ),
        1 => Req::Truncate(f, rng.below(40_000)),
        2 => Req::Stat(f),
        3 => Req::Missing,
        _ => Req::Read(f, rng.below(48_000), rng.below(16_384) as usize),
    }
}

/// Run `r` on `fs`: what it answers, as bytes.
fn run<D: Device>(fs: &mut Fs<D>, ids: &[NodeId], r: Req) -> Result<Vec<u8>, String> {
    let s = |e: doofs::FsError| format!("{e:?}");
    match r {
        Req::Read(f, at, len) => fs.read(ids[f], at, len).map(|v| v.to_vec()).map_err(s),
        Req::Stat(f) => {
            let id = fs.lookup(ROOT, format!("f{f}").as_bytes()).map_err(s)?;
            assert_eq!(id, ids[f]);
            Ok(fs.size(id).map_err(s)?.to_le_bytes().to_vec())
        }
        Req::Missing => fs.lookup(ROOT, b"nobody").map(|_| Vec::new()).map_err(s),
        Req::Write(f, at, len, byte) => fs
            .write(ids[f], at, &vec![byte; len])
            .map(|n| (n as u64).to_le_bytes().to_vec())
            .map_err(s),
        Req::Truncate(f, to) => fs.set_size(ids[f], to).map(|()| Vec::new()).map_err(s),
    }
}

/// Many requests at once on a cache of `cap` blocks: each is run, parked on a miss and run again when its block is here; every
/// answer is the reference's at the moment the request completes.
fn differential(seed: u64, cap: usize, room: usize) -> (u64, u64) {
    let (dev, ids) = volume();
    let mut reference = Fs::open(mount(dev.clone()).unwrap(), limits()).unwrap();
    let mut fs = open(Scripted::new(dev, seed, room), cap);
    let mut rng = Rng(seed * 2 + 7);
    let mut parked: Suspended<Req> = Suspended::default();
    let (mut done, mut parks, mut started) = (0u64, 0u64, 0u64);
    for turn in 0..200_000 {
        if done >= 400 {
            break;
        }
        let ready = parked.take_ready(&mut fs.vol.pool.dev);
        let (runs, r) = match ready {
            Some((w, r)) => (w.runs, r),
            None if parked.len() < 8 && started < 400 => {
                started += 1;
                (0, request(&mut rng))
            }
            None => {
                // nothing to run: a read ends (as the loop's doorbell would say)
                fs.vol.pool.dev.drain();
                assert!(
                    parked.is_empty() || fs.vol.pool.dev.reading() > 0 || turn > 0,
                    "a parked request that nothing will wake"
                );
                continue;
            }
        };
        fs.vol.pool.dev.begin(runs);
        let got = run(&mut fs, &ids, r);
        match fs.vol.pool.dev.end(runs) {
            Some(w) => {
                parks += 1;
                parked.push(&mut fs.vol.pool.dev, w, r).expect("room");
            }
            None => {
                assert_eq!(got, run(&mut reference, &ids, r), "seed {seed}: {r:?}");
                done += 1;
            }
        }
        if turn % 97 == 96 {
            fs.commit().unwrap();
        }
    }
    assert_eq!(done, 400, "seed {seed}: the requests did not all end");
    // the volume the cache left behind is the reference's, byte for byte as files
    fs.commit().unwrap();
    let disk = fs.into_volume().into_device().disk().mem.clone();
    let mut back = Fs::open(mount(disk).unwrap(), limits()).unwrap();
    for (f, &id) in ids.iter().enumerate() {
        assert_eq!(
            back.read(id, 0, 1 << 20).unwrap(),
            reference.read(id, 0, 1 << 20).unwrap(),
            "seed {seed}: file {f}"
        );
    }
    (parks, done)
}

#[test]
fn requests_parked_on_misses_answer_as_the_synchronous_filesystem_does() {
    let mut parks = 0;
    for seed in 0..12 {
        parks += differential(seed, 16, 4).0;
    }
    assert!(parks > 100, "the cache was missed: {parks}");
    // a cache too small for one request's blocks, and a disk with room for one read
    for seed in 0..4 {
        differential(seed + 100, 2, 1);
    }
    differential(200, 1024, 32);
}

#[test]
fn a_cached_read_is_answered_while_another_waits() {
    let (dev, ids) = volume();
    let mut fs = open(Scripted::new(dev, 1, 8), 1024);
    let a = Req::Read(5, 0, 16_384);
    let b = Req::Read(4, 0, 16_384);
    let want_b = run(&mut fs, &ids, b);
    fs.vol.pool.dev.disk_mut().hold = true;
    fs.vol.pool.dev.begin(0);
    let _ = run(&mut fs, &ids, a);
    let w = fs.vol.pool.dev.end(0).expect("file 5 was not cached");
    for _ in 0..100 {
        fs.vol.pool.dev.begin(0);
        assert_eq!(run(&mut fs, &ids, b), want_b);
        assert!(fs.vol.pool.dev.end(0).is_none(), "a cached read missed");
    }
    assert!(!fs.vol.pool.dev.ready(&w), "and file 5 still waits");
}

#[test]
fn a_read_is_one_request_of_the_disk_for_neighbouring_blocks() {
    let (dev, ids) = volume();
    let mut d = dev;
    // a file written in one go has neighbouring blocks
    let mut fs = Fs::open(mount(d.clone()).unwrap(), limits()).unwrap();
    let id = fs.create_file(ROOT, b"long").unwrap();
    fs.write(id, 0, &contents(1, 64 * BLOCK)).unwrap();
    fs.commit().unwrap();
    d = fs.into_volume().into_device();
    let mut fs = open(Scripted::new(d, 1, 32), 1024);
    let _ = ids;
    let before = fs.vol.pool.dev.disk().started;
    assert_eq!(fs.read(id, 0, 16 * BLOCK).unwrap(), contents(1, 16 * BLOCK));
    let disk = fs.vol.pool.dev.disk();
    assert!(disk.longest > 1, "a run of blocks in one read");
    assert!(
        disk.started - before < 16,
        "{} reads for 16 blocks",
        disk.started - before
    );
}

#[test]
fn a_read_that_a_write_overtook_is_thrown_away() {
    let (dev, _) = volume();
    let mut c = CachedDevice::new(Scripted::new(dev, 1, 8), 64);
    c.disk_mut().hold = true;
    let addr = 3000;
    c.prefetch(&[addr]);
    assert_eq!(c.reading(), 1);
    let new = [0x5a; BLOCK];
    c.write(addr, &new).unwrap();
    c.drop_cache();
    c.disk_mut().hold = false;
    let mut got = [0; BLOCK];
    c.read(addr, &mut got).unwrap();
    assert!(got == new, "the old bytes came back");
}

#[test]
fn a_failed_read_reaches_the_request_that_waited() {
    let (dev, _) = volume();
    let mut c = CachedDevice::new(Scripted::new(dev, 1, 8), 64);
    c.disk_mut().bad.insert(3000);
    let mut buf = [0; BLOCK];
    c.begin(0);
    assert_eq!(c.read(3000, &mut buf), Err(DevError::Io));
    let w = c.end(0).expect("a miss");
    while !c.ready(&w) {
        c.drain();
    }
    c.begin(w.runs);
    assert_eq!(c.read(3000, &mut buf), Err(DevError::Io));
    assert!(c.end(w.runs).is_none(), "it is told, not parked again");
}

#[test]
fn a_read_ahead_that_fails_fails_only_the_block_that_is_bad() {
    let (dev, _) = volume();
    let mut c = CachedDevice::new(Scripted::new(dev, 1, 8), 64);
    c.disk_mut().bad.insert(3002);
    c.prefetch(&[3000, 3001, 3002, 3003]);
    while c.reading() > 0 {
        c.drain();
    }
    let mut buf = [0; BLOCK];
    for addr in [3000, 3001, 3003, 3002] {
        // (asked for, a block is read alone: a miss, then its own answer)
        c.begin(0);
        let first = c.read(addr, &mut buf);
        if let Some(w) = c.end(0) {
            while !c.ready(&w) {
                c.drain();
            }
            c.begin(w.runs);
            let second = c.read(addr, &mut buf);
            assert!(c.end(w.runs).is_none(), "block {addr} is not parked again");
            assert_eq!(second.is_err(), addr == 3002, "block {addr}");
        } else {
            assert_eq!(first.is_err(), addr == 3002, "block {addr}");
        }
    }
    // until the cache is dropped, which forgets that the run failed
    c.drop_cache();
    let before = c.disk().started;
    c.prefetch(&[3000, 3001]);
    assert!(c.disk().started > before);
}

#[test]
fn a_failure_of_a_read_that_a_call_overtook_is_nobodys() {
    let (dev, _) = volume();
    let mut c = CachedDevice::new(Scripted::new(dev, 1, 8), 1);
    let mut buf = [0; BLOCK];
    c.disk_mut().hold = true;
    c.disk_mut().bad.insert(3000);
    c.begin(0);
    assert!(c.read(3000, &mut buf).is_err());
    assert!(c.end(0).is_some());
    // the call reads it (the fault was a passing one) while the read is still out
    c.disk_mut().bad.clear();
    c.read(3000, &mut buf).unwrap();
    c.disk_mut().hold = false;
    while c.reading() > 0 {
        c.drain();
    }
    // the block is dropped, and read again
    c.read(3001, &mut buf).unwrap();
    c.read(3000, &mut buf).unwrap();
}

#[test]
fn after_a_commit_point_a_miss_waits_and_after_a_miss_nothing_is_done() {
    let (dev, _) = volume();
    let mut c = CachedDevice::new(Scripted::new(dev, 1, 8), 64);
    let mut buf = [0; BLOCK];
    c.begin(0);
    assert!(c.commit_point());
    c.read(3000, &mut buf).unwrap();
    assert!(c.end(0).is_none());
    c.begin(0);
    assert!(c.read(3001, &mut buf).is_err());
    assert!(c.missed() && !c.commit_point());
    assert!(c.write(3002, &buf).is_err() && c.flush().is_err());
    assert!(c.read(3000, &mut buf).is_err(), "not even a cached block");
    assert!(c.end(0).is_some());
}

#[test]
fn a_request_run_too_often_waits() {
    let (dev, _) = volume();
    let mut c = CachedDevice::new(Scripted::new(dev, 1, 8), 64);
    let mut buf = [0; BLOCK];
    c.begin(doofs::bcache::MAX_RESTARTS);
    c.read(3000, &mut buf).unwrap();
    assert!(c.end(doofs::bcache::MAX_RESTARTS).is_none());
}

/// IOL3: `trim_to` drops the least recently used blocks and no others, and leaves alone a block that is being read (it is not cached yet).
#[test]
fn trim_to_drops_the_oldest_blocks_and_none_being_read() {
    let (dev, _) = volume();
    let mut c = CachedDevice::new(Scripted::new(dev, 1, 8), 64);
    let mut buf = [0; BLOCK];
    for addr in 3000..3010u64 {
        c.read(addr, &mut buf).unwrap();
    }
    // 3000 is used again: it is the newest now, 3001 the oldest
    c.read(3000, &mut buf).unwrap();
    assert_eq!(c.resident(), 10);
    // a read under way, held back
    c.disk_mut().hold = true;
    c.begin(0);
    assert!(c.read(3500, &mut buf).is_err());
    assert!(c.end(0).is_some());
    assert_eq!(c.reading(), 1);
    assert_eq!(c.trim_to(7), 3, "three went");
    assert_eq!(c.resident(), 7);
    assert_eq!(c.reading(), 1, "the read under way is not touched");
    // 3001, 3002 and 3003 were the oldest: reading them goes to the disk again, the newer ones do not
    let before = c.disk().waits;
    c.disk_mut().hold = false;
    for addr in [3000, 3004, 3009] {
        c.read(addr, &mut buf).unwrap();
    }
    assert_eq!(c.disk().waits, before, "the newer blocks are still cached");
    c.read(3001, &mut buf).unwrap();
    assert!(c.disk().waits > before, "the oldest were dropped");
    assert_eq!(
        c.trim_to(100),
        0,
        "a target above what is cached drops nothing"
    );
    let held = c.resident();
    assert_eq!(c.trim_to(0), held, "all of them");
    assert_eq!(c.resident(), 0);
}

/// A thousand requests each wait for a block of their own: when one block's read ends, one request is ready, and the server looked at one (a
/// walk of the parked ones would look at a thousand).
#[test]
fn one_completion_makes_one_of_a_thousand_parked_requests_ready() {
    let (dev, _) = volume();
    let mut c = CachedDevice::new(Scripted::new(dev, 1, 4000), 4096);
    c.disk_mut().hold = true;
    let mut parked: Suspended<u64> = Suspended::default();
    let mut buf = [0; BLOCK];
    for i in 0..1000u64 {
        let addr = 100 + i;
        c.begin(0);
        assert!(c.read(addr, &mut buf).is_err());
        let w = c.end(0).expect("a miss");
        parked.push(&mut c, w, addr).expect("room");
    }
    assert_eq!(parked.len(), 1000);
    assert!(!parked.any_ready(&mut c));
    assert!(parked.take_ready(&mut c).is_none());
    assert_eq!(parked.examined(), 0, "nothing ended, nothing looked at");
    for (n, addr) in [(1, 600), (2, 100), (3, 1099)] {
        c.disk_mut().release = Some(addr);
        c.drain();
        let (_, work) = parked
            .take_ready(&mut c)
            .expect("the request whose block came");
        assert_eq!(work, addr);
        assert!(parked.take_ready(&mut c).is_none());
        assert_eq!(
            parked.examined(),
            n,
            "one completion, one request looked at"
        );
    }
    assert_eq!(parked.len(), 997);
}

/// A request whose read could not be started (the disk has no room) waits for a read to end, one request for each that does, and for an idle disk.
#[test]
fn a_request_with_no_room_for_its_read_is_woken_by_a_read_that_ends() {
    let (dev, _) = volume();
    let mut c = CachedDevice::new(Scripted::new(dev, 1, 1), 64);
    c.disk_mut().hold = true;
    let mut parked: Suspended<u64> = Suspended::default();
    let mut buf = [0; BLOCK];
    for addr in [200u64, 300, 400] {
        c.begin(0);
        assert!(c.read(addr, &mut buf).is_err());
        let w = c.end(0).expect("a miss");
        parked.push(&mut c, w, addr).expect("room");
    }
    // (the first got the disk's one place; the others have none)
    assert_eq!(c.reading(), 1);
    assert!(!parked.any_ready(&mut c));
    c.disk_mut().release = Some(200);
    c.drain();
    // the request whose block is here, and one of the two that had no room
    let order: Vec<u64> =
        std::iter::from_fn(|| parked.take_ready(&mut c).map(|(_, w)| w)).collect();
    assert_eq!(order[..2], [200, 300]);
    // the disk is idle now: the last one may try again, and does not wait for ever
    assert_eq!(order, [200, 300, 400]);
    assert!(parked.is_empty());
}
