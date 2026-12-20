//! T248, NR10: the PI futex allocates nothing (a waiter is its thread's own node, so `lock` is never refused for memory either): a counting allocator over a
//! random walk of every operation; and the owner's death finds its word with a lookup that allocates nothing.

use kcore::pifutex::{PiFutexes, Unlock, Word};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

mod common;
#[path = "common/pirig.rs"]
mod pirig;
use common::Rng;
use pirig::Rig;

thread_local! {
    static COUNT: Cell<usize> = const { Cell::new(0) };
    static FAILING: Cell<bool> = const { Cell::new(false) };
}
struct Counting;
// SAFETY: forwards to the system allocator (or fails, which the contract allows); the counters are per thread.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if FAILING.with(|c| c.get()) {
            return std::ptr::null_mut();
        }
        COUNT.with(|c| c.set(c.get() + 1));
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        if FAILING.with(|c| c.get()) {
            return std::ptr::null_mut();
        }
        COUNT.with(|c| c.set(c.get() + 1));
        System.realloc(p, l, n)
    }
}
#[global_allocator]
static A: Counting = Counting;

fn allocs() -> usize {
    COUNT.with(|c| c.get())
}

struct W(Cell<u64>);
impl Word for W {
    fn load(&self) -> u64 {
        self.0.get()
    }
    fn cas(&self, old: u64, new: u64) -> Result<u64, u64> {
        if self.0.get() == old {
            self.0.set(new);
            Ok(old)
        } else {
            Err(self.0.get())
        }
    }
}

/// NR10: every operation of the PI futex allocates nothing, `lock` included (it reserved before; now a waiter is its thread's own node, and nothing can be
/// refused for memory): a counting allocator over a random walk of locks, polls, unlocks, stale records, raised waiters, give-ups and owners' deaths.
#[test]
fn every_operation_allocates_nothing() {
    for seed in 0..60 {
        let mut rng = Rng::new(seed);
        let threads: Vec<(u64, u8)> = (1..=8u64).map(|t| (t, (rng.below(40) + 1) as u8)).collect();
        let mut rig = Rig::new(&threads);
        rig.woken.reserve(256);
        let words: Vec<W> = (0..3).map(|_| W(Cell::new(0))).collect();
        let keys: Vec<kcore::futex::Key> = (0..3)
            .map(|k| kcore::futex::Key::private(1, 0x1000 + k * 8))
            .collect();
        for _ in 0..300 {
            let (t, k) = (rng.below(8) + 1, rng.below(3) as usize);
            rig.woken.clear();
            match rng.below(8) {
                0 | 1 => {
                    // (a queued thread is blocked and calls nothing)
                    if rig.still_waiting(t) {
                        continue;
                    }
                    let wait = rng.below(5) != 0;
                    let at = allocs();
                    let r = rig.lock(&words[k], keys[k], t, |_| true, wait);
                    assert_eq!(allocs() - at, 0, "lock {r:?}");
                }
                2 => {
                    if rig.still_waiting(t) {
                        continue;
                    }
                    let at = allocs();
                    let r = rig.unlock(&words[k], keys[k], t);
                    assert_eq!(allocs() - at, 0, "unlock {r:?}");
                    if let Ok(Unlock::Handed { to }) = r {
                        rig.take_outcome(to);
                    }
                }
                3 => {
                    // user code rewrites the word outside the protocol (to the caller itself), then unlocks: the stale record is dissolved, which
                    // must not allocate either
                    if rig.still_waiting(t) {
                        continue;
                    }
                    words[k].0.set(t);
                    let at = allocs();
                    let r = rig.unlock(&words[k], keys[k], t);
                    assert_eq!(allocs() - at, 0, "stale unlock {r:?}");
                    // (the ended waiters take their outcomes, as the woken threads do)
                    for w in 1..=8 {
                        rig.take_outcome(w);
                    }
                }
                4 => {
                    // a base priority moves (the waiters it reaches are marked), and the marked file themselves again
                    let at = allocs();
                    rig.set_base(t, (rng.below(40) + 1) as u8);
                    rig.refile_marked();
                    assert_eq!(allocs() - at, 0, "set_base and refile");
                }
                5 => {
                    // an owner dies: its records end one at a time, with the word as it is or as someone else's
                    if rig.still_waiting(t) {
                        continue;
                    }
                    while let Some((donor, key)) = common::pi_donor(&rig.d, t) {
                        let word = keys
                            .iter()
                            .position(|k| *k == key)
                            .map(|i| words[i].0.get());
                        let at = allocs();
                        let poison = rig.owner_died_one((t, donor), key, word);
                        assert_eq!(allocs() - at, 0, "owner_died_one");
                        if poison {
                            if let Some(i) = keys.iter().position(|k| *k == key) {
                                PiFutexes::poison(&words[i], t);
                            }
                        }
                        for w in 1..=8 {
                            rig.take_outcome(w);
                        }
                    }
                }
                _ => {
                    let at = allocs();
                    // (with the word found, as the kernel's give-up finds it, or without)
                    if rng.below(4) == 0 {
                        rig.cancel(t, None::<&W>);
                    } else {
                        let kk = PiFutexes::queued_key(rig.node(t))
                            .and_then(|q| keys.iter().position(|x| *x == q));
                        match kk {
                            Some(i) => rig.cancel(t, Some(&words[i])),
                            None => rig.cancel(t, None::<&W>),
                        }
                    }
                    assert_eq!(allocs() - at, 0, "cancel");
                }
            }
            assert!(
                rig.woken.capacity() >= 256,
                "the list of the woken did not grow"
            );
            rig.audit().unwrap();
        }
    }
}

/// T257: the death of a PI futex's owner (the kernel's `pi_thread_gone`, which cannot be refused) finds each word it must poison with a lookup
/// that allocates nothing: a mapped, user-writable page gives the word's address; a page that is not there (or not writable) gives `None` and
/// nothing is done, and only then does the kernel try the full resolve, which may fault the page in and may be refused.
#[test]
fn the_owner_death_finds_its_word_without_allocating() {
    use kcore::aspace::{AddressSpace, Vmos};
    use kcore::pagetable::{PageTable, Perms};
    use kcore::usercopy::{resolve_user_word_for_write, resolve_user_word_present};
    let mut mm = kcore::Mm {
        db: kcore::frame::FrameDb::new(3000, 400),
        mem: common::FakeMem::default(),
    };
    let kernel = PageTable::new(&mut mm).unwrap();
    let mut a = AddressSpace::new(PageTable::new_with_kernel_half(&mut mm, &kernel).unwrap());
    let (mut vmos, mut jobs) = (Vmos::new(), kcore::job::Jobs::new());
    let base = abi::user::BASE;
    let rw = vmos.create(&mut jobs, 2).id;
    let vr_8104 = vmos.vr(rw);
    a.map_region(&mut vmos, base, 2, vr_8104, 0, Perms::RW.user())
        .unwrap();
    let ro = vmos.create(&mut jobs, 1).id;
    let vr_8245 = vmos.vr(ro);
    a.map_region(&mut vmos, base + 0x10_000, 1, vr_8245, 0, Perms::R.user())
        .unwrap();
    // the owner locked the word on the first page: the page is there
    let word = base + 0x48;
    let pa = resolve_user_word_for_write(&mut a, &mut mm, &mut vmos, &mut jobs, word).unwrap();
    assert_eq!(
        resolve_user_word_for_write(&mut a, &mut mm, &mut vmos, &mut jobs, word + 4),
        Err(abi::status::Status::InvalidArgs),
        "a misaligned lock word is INVALID_ARGS"
    );
    let _ = kcore::usercopy::read_user_u32(&mut a, &mut mm, &mut vmos, &mut jobs, base + 0x10_000);
    let at = allocs();
    assert_eq!(resolve_user_word_present(&a, &mm, word), Some(pa));
    assert_eq!(
        resolve_user_word_present(&a, &mm, base + 4096 + 8),
        None,
        "a page never touched is not there"
    );
    assert_eq!(
        resolve_user_word_present(&a, &mm, base + 0x10_000),
        None,
        "a read-only page is not a lock word's"
    );
    assert_eq!(
        resolve_user_word_present(&a, &mm, word + 1),
        None,
        "unaligned"
    );
    assert_eq!(
        resolve_user_word_present(&a, &mm, word + 4),
        None,
        "4-aligned is not enough for the 64-bit word (OD289)"
    );
    assert_eq!(
        resolve_user_word_present(&a, &mm, 0x10),
        None,
        "below the user half"
    );
    assert_eq!(allocs() - at, 0, "the lookups allocated");
    // and with every allocation refused, the lookup still answers
    FAILING.with(|f| f.set(true));
    let r = resolve_user_word_present(&a, &mm, word);
    FAILING.with(|f| f.set(false));
    assert_eq!(r, Some(pa));
}
