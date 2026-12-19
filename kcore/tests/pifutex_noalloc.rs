//! T248: the PI futex allocates only in `lock`, in one reservation made before anything changes. A failing allocator makes `lock` report
//! `NoMemory` with the word, the graph and the tables as they were; once a waiter is queued, hand-over, cancel and the owner's death allocate
//! nothing (a counting allocator over a random walk).

use kcore::donate::{self, host::HostGraph};
use kcore::pifutex::{Lock, PiError, PiFutexes, Unlock, Word};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

mod common;
use common::Rng;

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

#[test]
fn a_refused_reservation_leaves_the_word_and_the_tables_as_they_were() {
    let mut d = HostGraph::new();
    for t in 1..=3 {
        d.add(t, 5 + t as u8);
    }
    let mut pi = PiFutexes::new();
    let w = W(Cell::new(0));
    let key = (1, 0x1000);
    assert_eq!(
        pi.lock(&d, &w, key, 1, |_| true, true, &mut |_| {}),
        Ok(Lock::Acquired)
    );
    FAILING.with(|c| c.set(true));
    let r = pi.lock(&d, &w, key, 2, |_| true, true, &mut |_| {});
    FAILING.with(|c| c.set(false));
    assert_eq!(r, Err(PiError::NoMemory));
    assert_eq!(w.0.get(), 1, "the WAITERS bit was not set");
    assert!(pi.is_empty() && donate::target(&d, 2).is_none());
    pi.audit(&d).unwrap();
    // (and with memory the same call queues)
    assert_eq!(
        pi.lock(&d, &w, key, 2, |_| true, true, &mut |_| {}),
        Ok(Lock::Blocked)
    );
}

#[test]
fn hand_over_cancel_and_death_allocate_nothing_once_queued() {
    for seed in 0..60 {
        let mut rng = Rng::new(seed);
        let mut d = HostGraph::new();
        for t in 1..=8u64 {
            d.add(t, (rng.below(40) + 1) as u8);
        }
        let mut pi = PiFutexes::new();
        let words: Vec<W> = (0..3).map(|_| W(Cell::new(0))).collect();
        let keys: Vec<kcore::futex::Key> = (0..3)
            .map(|k| kcore::futex::Key::private(1, 0x1000 + k * 8))
            .collect();
        for _ in 0..300 {
            let (t, k) = (rng.below(8) + 1, rng.below(3) as usize);
            match rng.below(6) {
                0 | 1 => {
                    // (lock may allocate: it is the reportable step; a queued thread is blocked and calls nothing)
                    if pi.still_waiting(t) {
                        continue;
                    }
                    let _ = pi.lock(&d, &words[k], keys[k], t, |_| true, true, &mut |_| {});
                }
                2 => {
                    if pi.still_waiting(t) {
                        continue;
                    }
                    let at = allocs();
                    let r = pi.unlock(&d, &words[k], keys[k], t, &mut |_| {});
                    assert_eq!(allocs() - at, 0, "unlock {r:?}");
                    if let Ok(Unlock::Handed { to }) = r {
                        pi.take_outcome(to);
                    }
                    pi.drain_wake_into(|_| {});
                }
                3 => {
                    // user code rewrites the word outside the protocol (to the caller itself), then unlocks: the stale record is dissolved, which
                    // must not allocate either
                    if pi.still_waiting(t) {
                        continue;
                    }
                    words[k].0.set(t);
                    let at = allocs();
                    let r = pi.unlock(&d, &words[k], keys[k], t, &mut |_| {});
                    assert_eq!(allocs() - at, 0, "stale unlock {r:?}");
                    pi.drain_wake_into(|_| {});
                    // (the ended waiters take their outcomes, as the woken threads do)
                    for w in 1..=8 {
                        pi.take_outcome(w);
                    }
                }
                5 => {
                    // an owner dies: its records end one at a time, with the word as it is or as someone else's
                    if pi.still_waiting(t) {
                        continue;
                    }
                    while let Some((donor, key)) = common::pi_donor(&d, t) {
                        let word = keys
                            .iter()
                            .position(|k| *k == key)
                            .map(|i| words[i].0.get());
                        let at = allocs();
                        let poison = pi.owner_died_one(&d, (t, donor), key, word, &mut |_| {});
                        assert_eq!(allocs() - at, 0, "owner_died_one");
                        if poison {
                            if let Some(i) = keys.iter().position(|k| *k == key) {
                                PiFutexes::poison(&words[i], t);
                            }
                        }
                        pi.drain_wake_into(|_| {});
                        for w in 1..=8 {
                            pi.take_outcome(w);
                        }
                    }
                }
                _ => {
                    let at = allocs();
                    // (with the word found, as the kernel's give-up finds it, or without)
                    if rng.below(4) == 0 {
                        pi.cancel(&d, t, None::<&W>, &mut |_| {});
                    } else {
                        let kk = pi
                            .queued_key(t)
                            .and_then(|q| keys.iter().position(|x| *x == q));
                        match kk {
                            Some(i) => pi.cancel(&d, t, Some(&words[i]), &mut |_| {}),
                            None => pi.cancel(&d, t, None::<&W>, &mut |_| {}),
                        }
                    }
                    assert_eq!(allocs() - at, 0, "cancel");
                }
            }
            pi.audit(&d).unwrap();
            d.audit().unwrap();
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
