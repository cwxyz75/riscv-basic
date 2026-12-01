//! OD229: a promised build is paid from its promise whatever the ordinary allocations do. A VMO's index leaves are promised at a share
//! of a slab frame each (`pagemap::PROMISE_LEAF_BYTES`); the heap pays a promised build's new slab frame from the promise, and that frame's
//! spare objects must serve the later promised builds, or the promise falls short. Here a machine whose commit is full (the ordinary headroom
//! a handful of frames, topped up by nothing) builds the promised leaves of many VMOs while ordinary allocations of the same size class (a
//! RESERVE VMO's leaves, map chunks) come and go between them as fast as the headroom lets them, and every promised build is paid from the
//! promise: the class-N reserve is never drawn. The heap's pieces are the kernel's own: `slab::Slab` pools (the promise's is
//! `Slab::pool(PROMISE_POOL)`, which only promised builds allocate from and every free of its objects returns to), and `HeapAccount` with the
//! promised part set at each section's end to the promises plus `PROMISE_SLACK`. Mutation-checked: promised builds made from the shared slab
//! (as before OD229) draw the reserve on every seed.
mod common;
use common::{Rng, SEEDS};
use kcore::heapacct::{HeapAccount, Paid, PROMISE_POOL, PROMISE_SLACK};
use kcore::pagemap::{promise_frames, PROMISE_LEAF_BYTES, PROMISE_MAP_BYTES};
use kcore::palloc::Class;
use kcore::slab::{class_for, pool_of_addr, FrameSource, Slab, SlabMem};
use std::collections::HashMap;

const BASE: u64 = 0x4000_0000;
const FRAME: u64 = 4096;

#[derive(Default)]
struct Mem(HashMap<u64, u64>);

impl SlabMem for Mem {
    fn read(&self, addr: u64) -> u64 {
        self.0.get(&addr).copied().unwrap_or(0)
    }
    fn write(&mut self, addr: u64, value: u64) {
        self.0.insert(addr, value);
    }
}

/// The heap's frames as the kernel's `Inline` takes them: paid first (a promised build from the promise, else ordinary headroom, class R),
/// given back as headroom (the promise pool's as promised headroom).
struct Src<'a> {
    acct: &'a mut HeapAccount,
    next: &'a mut u64,
    spare: &'a mut Vec<u64>,
    promised: bool,
    pool: bool,
    draws: &'a mut u64,
}

impl FrameSource for Src<'_> {
    fn alloc_frame(&mut self) -> Option<u64> {
        let paid = if self.promised {
            self.acct.pay_promised(1)
        } else {
            self.acct.pay(1, Class::R)?
        };
        if paid == Paid::Reserve {
            *self.draws += 1;
        }
        Some(self.spare.pop().unwrap_or_else(|| {
            let f = BASE + *self.next * FRAME;
            *self.next += 1;
            f
        }))
    }
    fn free_frame(&mut self, addr: u64) {
        self.spare.push(addr);
        if self.pool {
            self.acct.give_back_promised(1);
        } else {
            self.acct.give_back(1);
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mutation {
    None,
    /// Promised builds allocate from the shared slab, as before OD229.
    Shared,
}

struct Heap {
    mem: Mem,
    shared: Slab,
    promise: Slab,
    acct: HeapAccount,
    next: u64,
    spare: Vec<u64>,
    draws: u64,
    m: Mutation,
}

/// The size class of a leaf's slots (64 `u64`s) and of a map chunk (16 entries of 32 bytes): both 512 bytes.
fn leaf_class() -> usize {
    class_for(512, 8).unwrap()
}

impl Heap {
    fn src(&mut self, promised: bool, pool: bool) -> (&mut Mem, Src<'_>) {
        (
            &mut self.mem,
            Src {
                acct: &mut self.acct,
                next: &mut self.next,
                spare: &mut self.spare,
                promised,
                pool,
                draws: &mut self.draws,
            },
        )
    }

    /// An object for a promised build: the promise's pool (the shared slab under the mutation).
    fn promised_alloc(&mut self) -> u64 {
        let class = leaf_class();
        let shared = self.m == Mutation::Shared;
        let mut slab = if shared { self.shared } else { self.promise };
        let (mem, mut src) = self.src(true, !shared);
        let a = slab
            .alloc(mem, &mut src, class)
            .expect("a promised build is never refused");
        if shared {
            self.shared = slab;
        } else {
            self.promise = slab;
        }
        a
    }

    /// An ordinary allocation: the shared slab, paid from ordinary headroom (refused without it).
    fn ordinary_alloc(&mut self) -> Option<u64> {
        let class = leaf_class();
        let mut slab = self.shared;
        let (mem, mut src) = self.src(false, false);
        let a = slab.alloc(mem, &mut src, class);
        self.shared = slab;
        a
    }

    /// A free, to the pool the object's slab names (as `heap::small_free`).
    fn free(&mut self, addr: u64) {
        let (pool, _) = pool_of_addr(&self.mem, addr).unwrap();
        let mine = pool == PROMISE_POOL;
        let mut slab = if mine { self.promise } else { self.shared };
        let (mem, mut src) = self.src(false, mine);
        slab.free(mem, &mut src, addr).unwrap();
        if mine {
            self.promise = slab;
        } else {
            self.shared = slab;
        }
    }
}

/// A VMO's promise: leaves not built yet, and whether its map is built.
struct Vmo {
    left: u64,
    built: Vec<u64>,
    map: bool,
}

impl Vmo {
    fn promised_bytes(&self) -> u64 {
        if self.left == 0 {
            return 0;
        }
        self.left * PROMISE_LEAF_BYTES + if self.map { 0 } else { PROMISE_MAP_BYTES }
    }
}

fn run(seed: u64, m: Mutation) -> Result<(), String> {
    let mut rng = Rng::new(seed);
    let mut heap = Heap {
        mem: Mem::default(),
        shared: Slab::new(),
        promise: Slab::pool(PROMISE_POOL),
        acct: HeapAccount::new(),
        next: 0,
        spare: Vec::new(),
        draws: 0,
        m,
    };
    // the slack the heap keeps from boot, and a little ordinary headroom; the commit is full: nothing tops it up
    heap.acct.grant(PROMISE_SLACK);
    heap.acct.top_up(4);
    let mut vmos: Vec<Vmo> = Vec::new();
    let mut ordinary: Vec<u64> = Vec::new();
    for step in 0..3000u64 {
        // a VMO is made when every promise has been built (so the builds use up what was promised, as the writes of a filled machine do): its
        // promise is charged with it, a grant of the frames its leaves and map may take
        if !vmos.iter().any(|v| v.left > 0) {
            let v = Vmo {
                left: 1 + rng.below(400),
                built: Vec::new(),
                map: false,
            };
            heap.acct.grant(promise_frames(v.promised_bytes()));
            vmos.push(v);
        }
        // a touch builds a promised leaf: its slots, and a map chunk with the first and every eighth
        if let Some(i) = vmos.iter().position(|v| v.left > 0) {
            let chunk = !vmos[i].map || vmos[i].built.len() % 8 == 7;
            let mut objs = vec![heap.promised_alloc()];
            if chunk {
                objs.push(heap.promised_alloc());
            }
            let v = &mut vmos[i];
            v.built.extend(objs);
            v.left -= 1;
            v.map = true;
        }
        // ordinary allocations of the same class (a RESERVE VMO's leaves, other maps' chunks), as many as the heap will give, a few given back
        for _ in 0..rng.below(8) {
            if let Some(a) = heap.ordinary_alloc() {
                ordinary.push(a);
            }
        }
        for _ in 0..rng.below(2) {
            if !ordinary.is_empty() {
                let a = ordinary.swap_remove(rng.below(ordinary.len() as u64) as usize);
                heap.free(a);
            }
        }
        // now and then a VMO whose leaves are all built goes: they are freed
        if rng.below(16) == 0 {
            if let Some(i) = vmos.iter().position(|v| v.left == 0) {
                for a in vmos.swap_remove(i).built {
                    heap.free(a);
                }
            }
        }
        // a section's end: the promised part is the promises and the slack (as far as the headroom holds it), and the safe point credits the
        // ordinary headroom above a handful back to the commit, which the jobs fill again at once
        if step % 4 == 3 {
            let bytes: u64 = vmos.iter().map(Vmo::promised_bytes).sum();
            heap.acct
                .set_promised(promise_frames(bytes).saturating_add(PROMISE_SLACK));
            heap.acct.surplus(4);
        }
        if heap.draws > 0 {
            return Err(format!(
                "seed {seed}: a promised build drew the class-N reserve ({} frames)",
                heap.draws
            ));
        }
    }
    Ok(())
}

#[test]
fn promised_builds_on_a_full_machine_are_paid_from_the_promise_whatever_ordinary_allocations_take()
{
    for seed in 0..SEEDS {
        run(seed, Mutation::None).unwrap();
    }
}

#[test]
fn promised_builds_from_the_shared_slab_draw_the_reserve() {
    let caught = (0..SEEDS)
        .filter(|&s| run(s, Mutation::Shared).is_err())
        .count();
    assert_eq!(caught as u64, SEEDS, "the mutation survived some seeds");
}
