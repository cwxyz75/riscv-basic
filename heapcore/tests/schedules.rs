//! The windows outside the lock (LSC1) under shuttle's random schedules: a slot reserved, mapped and then published; a chunk taken
//! out, unmapped and then released; a large run mapped (`map_anywhere`) and unmapped, with nothing in the heap's books. `map`,
//! `map_anywhere` and `unmap` yield, so another thread runs inside every window: a mapping made over one that is still there, a
//! block handed out twice or a block written over fails.

use heapcore::*;
use shuttle::sync::{Arc, Mutex};
use shuttle::thread;
use std::collections::{BTreeMap, HashMap};

const BASE: usize = 0x1_0000_0000;
const ARENA: usize = 0x9_0000_0000;
const THREADS: usize = 3;

type Region = (usize, HashMap<usize, usize>);

struct Sim {
    central: Mutex<Central>,
    // (never held across a yield, so a `std` lock will do)
    regions: std::sync::Mutex<BTreeMap<usize, Region>>,
    live: std::sync::Mutex<BTreeMap<usize, usize>>,
    /// Where the next `map_anywhere` is placed.
    arena: std::sync::Mutex<usize>,
    /// The program's own mappings in the range (start, end): a chunk's map that overlaps one is refused with where it ends.
    foreign: std::sync::Mutex<Vec<(usize, usize)>>,
}

impl Sim {
    fn word(&self, addr: usize, store: Option<usize>) -> usize {
        let mut r = self.regions.lock().unwrap();
        let (&at, region) = r.range_mut(..=addr).next_back().expect("mapped");
        assert!(addr + 8 <= at + region.0, "outside what is mapped");
        match store {
            Some(v) => {
                region.1.insert(addr, v);
                v
            }
            None => region.1.get(&addr).copied().unwrap_or(0),
        }
    }
}

impl Env for Sim {
    fn locked<R>(&self, f: impl FnOnce(&mut Central) -> R) -> R {
        f(&mut self.central.lock().unwrap())
    }

    fn read(&self, addr: usize) -> usize {
        self.word(addr, None)
    }

    fn write(&self, addr: usize, v: usize) {
        self.word(addr, Some(v));
    }

    fn map(&self, addr: usize, len: usize) -> Result<(), MapError> {
        thread::yield_now();
        assert!(
            addr >= BASE && addr + len <= BASE + RANGE,
            "outside the range"
        );
        let mut r = self.regions.lock().unwrap();
        if let Some(&(_, end)) = self
            .foreign
            .lock()
            .unwrap()
            .iter()
            .filter(|&&(from, to)| from < addr + len && addr < to)
            .min()
        {
            return Err(MapError::Overlap(end));
        }
        if let Some((&at, region)) = r.range(..addr + len).next_back() {
            assert!(at + region.0 <= addr, "mapped over a mapping");
        }
        r.insert(addr, (len, HashMap::new()));
        Ok(())
    }

    fn map_anywhere(&self, len: usize, align: usize) -> Option<usize> {
        // (the place is chosen, and then another thread runs before the mapping is there)
        let at = {
            let mut cursor = self.arena.lock().unwrap();
            let at = (*cursor).next_multiple_of(align);
            *cursor = at + len + PAGE;
            at
        };
        thread::yield_now();
        let mut r = self.regions.lock().unwrap();
        assert!(at >= ARENA, "inside the chunk range");
        r.insert(at, (len, HashMap::new()));
        Some(at)
    }

    fn unmap(&self, addr: usize, len: usize) -> bool {
        thread::yield_now();
        let region = self.regions.lock().unwrap().remove(&addr);
        assert_eq!(region.map(|r| r.0), Some(len), "unmapped what is not there");
        true
    }

    fn base(&self) -> usize {
        BASE
    }
}

/// A block: address, size, the tag written in its first word.
type Block = (usize, usize, usize);

fn take(sim: &Sim, cache: Option<&mut ThreadCache>, size: usize, tag: usize) -> Block {
    let at = alloc(sim, cache, size, 8);
    assert_ne!(at, 0);
    let mut live = sim.live.lock().unwrap();
    if let Some((&before, &len)) = live.range(..at + size).next_back() {
        assert!(before + len <= at, "two live blocks overlap");
    }
    live.insert(at, size);
    drop(live);
    sim.write(at, tag);
    (at, size, tag)
}

fn give(sim: &Sim, cache: Option<&mut ThreadCache>, (at, size, tag): Block) {
    assert_eq!(sim.read(at), tag, "written over");
    sim.live.lock().unwrap().remove(&at);
    free(sim, cache, at, size, 8);
}

#[test]
fn reserve_map_publish_and_take_out_unmap_release_under_any_schedule() {
    // (two chunks' worth of page runs, so that chunks are made and given back; blocks of one to a span; runs of two sizes, so
    // that the kept one is replaced)
    const SIZES_USED: [usize; 5] = [40, SMALL_MAX, 100 * 1024, MEDIUM_MAX + 1, 3 * MEDIUM_MAX];
    let mut config = shuttle::Config::new();
    config.stack_size = 1 << 20;
    let scheduler = shuttle::scheduler::RandomScheduler::new_from_seed(0x1517, 2000);
    shuttle::Runner::new(scheduler, config).run(|| {
        let sim = Arc::new(Sim {
            central: Mutex::new(Central::new()),
            regions: Default::default(),
            live: Default::default(),
            arena: std::sync::Mutex::new(ARENA),
            // (a run at the start of the range, and one that arrives while the threads run, over slots a chunk may be mapped at)
            foreign: std::sync::Mutex::new(vec![(BASE, BASE + 2 * CHUNK)]),
        });
        let arriving = {
            let sim = sim.clone();
            thread::spawn(move || {
                thread::yield_now();
                // (a mapping can only arrive where nothing of the heap's is: slots no chunk is in yet)
                let r = sim.regions.lock().unwrap();
                let taken = r.keys().filter(|&&at| at < BASE + RANGE).max().copied();
                let from = taken.map_or(BASE, |at| at + CHUNK) + CHUNK;
                drop(r);
                sim.foreign.lock().unwrap().push((from, from + 3 * CHUNK));
            })
        };
        let passed: Arc<Mutex<Vec<Block>>> = Arc::new(Mutex::new(Vec::new()));
        let threads: Vec<_> = (0..THREADS)
            .map(|t| {
                let (sim, passed) = (sim.clone(), passed.clone());
                thread::spawn(move || {
                    let mut cache = ThreadCache::new();
                    for i in 0..SIZES_USED.len() * 2 {
                        let size = SIZES_USED[(t + i) % SIZES_USED.len()];
                        let b = take(&sim, Some(&mut cache), size, (t + 1) * 100 + i);
                        passed.lock().unwrap().push(b);
                        // (another's block as often as its own)
                        let other = {
                            let mut p = passed.lock().unwrap();
                            (i % 3 != 0).then(|| p.remove(0))
                        };
                        if let Some(b) = other {
                            give(&sim, Some(&mut cache), b);
                        }
                    }
                    retire(&*sim, &mut cache);
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        arriving.join().unwrap();
        let left = std::mem::take(&mut *passed.lock().unwrap());
        for b in left {
            give(&sim, None, b);
        }
        // everything is back but the one empty chunk and the one kept run
        assert!(sim.regions.lock().unwrap().len() <= 2);
    });
}
