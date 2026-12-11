//! ODV4 (IOMMU-SPEC 6.4): the fence wait with no lock. A waiter loads the count of commands pushed that the unit published after its last
//! submit (`pushed`), then reads the IOMMU's head, and turns the two into the commands retired (`cmdq::seen`, `cmdq::retired_seen`). The
//! property: what it sees is **never more** than the IOMMU has retired (so a fence it calls done is done), and is exactly that once the IOMMU is
//! idle and no submit is running.
//!
//! * Without a cfg: a model queue of 4 to 256 entries; a submitter pushes runs of 1 to 16 commands (as many as the ring has room for), writes the
//!   tail and later publishes its count; a model IOMMU consumes; the waiter's two loads (in the order `seen` makes them) are split by random
//!   steps of the others. Every look is checked against the count retired after it.
//! * `--cfg loom` (`RUSTFLAGS="--cfg loom" cargo test -p iommucore --release --test cmdq_seen`): the same three as threads over atomics.
//!
//! **Negative control:** `--features fault-cmdq-head-first` (the head read before `pushed`): both find a look that counts more than was retired.

mod common;

/// The commands of a push: what they say does not matter, only that they fill slots.
#[cfg(not(loom))]
mod property {
    use super::common::Rng;
    use iommucore::cmdq::{self, CmdQueue, Command};
    use iommucore::sim::FakeMem;
    use std::cell::RefCell;

    const BASE: u64 = 0x8020_0000;

    /// The machine: the kernel's queue (the submitter's, under its lock), the count it published, the tail the IOMMU was told, and the IOMMU's
    /// consumption (`retired`, the head is that modulo the ring).
    struct M {
        q: CmdQueue,
        mem: FakeMem,
        published: u64,
        /// Commands the IOMMU may consume: the count behind the tail written to `cqt`.
        told: u64,
        retired: u64,
        entries: u32,
    }

    impl M {
        fn head(&self) -> u32 {
            (self.retired % u64::from(self.entries)) as u32
        }

        /// One step of the submitter or the IOMMU, chosen at random.
        fn step(&mut self, rng: &mut Rng) {
            match rng.below(4) {
                // a submit: the head read (under the unit's lock, `refresh`), a run of commands pushed, the tail written
                0 => {
                    let head = self.head();
                    self.q.completed(head).expect("a head the queue gave");
                    let room = u64::from(self.entries) - 1 - self.q.outstanding();
                    let want = 1 + rng.below(16);
                    for _ in 0..want.min(room) {
                        let c = Command {
                            dword0: 1,
                            dword1: 2,
                        };
                        self.q.push(&self.mem, c).expect("room was counted");
                    }
                    self.told = self.q.ticket();
                }
                // the unit's lock let go: the count published (only ever forward: it is stored under the lock)
                1 => self.published = self.q.ticket(),
                // the IOMMU consumes what it was told of
                _ => {
                    if self.retired < self.told {
                        self.retired += 1 + rng.below(self.told - self.retired);
                    }
                }
            }
        }
    }

    #[test]
    fn a_waiter_never_counts_more_than_was_retired() {
        let mut checked = 0u64;
        for log in 2..=8u32 {
            let entries = 1u32 << log;
            for seed in 0..super::common::SEEDS {
                let rng = RefCell::new(Rng::new(seed * 131 + u64::from(log)));
                let m = RefCell::new(M {
                    q: CmdQueue::new(BASE, entries).unwrap(),
                    mem: FakeMem::new(),
                    published: 0,
                    told: 0,
                    retired: 0,
                    entries,
                });
                for _ in 0..super::common::STEPS {
                    let n = rng.borrow_mut().below(4);
                    for _ in 0..n {
                        m.borrow_mut().step(&mut rng.borrow_mut());
                    }
                    // the look: the first read, then (another hart runs meanwhile) the second
                    let s = cmdq::seen(
                        || {
                            let p = m.borrow().published;
                            let k = rng.borrow_mut().below(6);
                            for _ in 0..k {
                                m.borrow_mut().step(&mut rng.borrow_mut());
                            }
                            p
                        },
                        || {
                            let h = m.borrow().head();
                            let k = rng.borrow_mut().below(6);
                            for _ in 0..k {
                                m.borrow_mut().step(&mut rng.borrow_mut());
                            }
                            h
                        },
                        entries,
                    )
                    .expect("a head inside the ring");
                    let retired = m.borrow().retired;
                    assert!(
                        s <= retired,
                        "entries {entries} seed {seed}: the waiter saw {s} retired, the IOMMU had retired {retired}"
                    );
                    checked += 1;
                }
                // idle: everything told is consumed and the last submit published; the look is exact
                let mut x = m.borrow_mut();
                x.published = x.q.ticket();
                x.retired = x.told;
                let (p, h, r) = (x.published, x.head(), x.retired);
                drop(x);
                assert_eq!(
                    cmdq::seen(|| p, || h, entries),
                    Some(r),
                    "entries {entries} seed {seed}: idle, the look is exact"
                );
            }
        }
        assert!(checked >= 7 * super::common::SEEDS * super::common::STEPS);
    }

    #[test]
    fn a_head_outside_the_ring_is_no_count() {
        assert_eq!(cmdq::seen(|| 5, || 8, 8), None);
        assert_eq!(cmdq::seen(|| 5, || 4, 8), Some(4));
        // (a head past a small snapshot: nothing is counted)
        assert_eq!(cmdq::seen(|| 5, || 7, 8), Some(0));
        // (a head that ran past the snapshot's tail: an under-count, a multiple of the ring less)
        assert_eq!(cmdq::retired_seen(8, 2, 8), 2);
        assert_eq!(cmdq::retired_seen(12, 4, 8), 12);
        assert_eq!(cmdq::retired_seen(12, 3, 8), 11);
    }
}

#[cfg(loom)]
mod model {
    use iommucore::cmdq::{self, CmdQueue, Command};
    use iommucore::PhysMem64;
    use loom::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use loom::sync::Arc;
    use loom::thread;

    const ENTRIES: u32 = 4;

    /// The ring's memory: nothing reads it here (the model IOMMU counts, it does not decode).
    struct NoMem;
    impl PhysMem64 for NoMem {
        fn read(&self, _pa: u64) -> u64 {
            0
        }
        fn write(&self, _pa: u64, _value: u64) {}
        fn fetch_or(&self, _pa: u64, _bits: u64) -> u64 {
            0
        }
        fn fetch_and(&self, _pa: u64, _bits: u64) -> u64 {
            0
        }
    }

    struct Shared {
        /// `cqt`: the commands the IOMMU was told of (a count; the register is it modulo the ring).
        cqt: AtomicU64,
        /// `cqh` and the count behind it (the IOMMU stores the count, then the head).
        cqh: AtomicU32,
        retired: AtomicU64,
        /// `iommu::PUSHED`.
        pushed: AtomicU64,
    }

    /// A submit under the unit's lock (the submitter is the only one here: the queue is its own).
    fn submit(s: &Shared, q: &mut CmdQueue, n: u64) {
        q.completed(s.cqh.load(Ordering::Acquire)).unwrap();
        let room = u64::from(ENTRIES) - 1 - q.outstanding();
        for _ in 0..n.min(room) {
            q.push(
                &NoMem,
                Command {
                    dword0: 1,
                    dword1: 2,
                },
            )
            .unwrap();
        }
        s.cqt.store(q.ticket(), Ordering::Release);
        // (the lock let go after the submit: the count published, under the lock)
        if s.pushed.load(Ordering::Relaxed) != q.ticket() {
            s.pushed.store(q.ticket(), Ordering::Release);
        }
    }

    #[test]
    fn a_waiter_never_counts_more_than_was_retired() {
        // (three preemptions: the over-count of the negative control needs the waiter held between its reads while a submit, the IOMMU's
        // consumption and a second submit run, about 160,000 schedules and a few seconds)
        let mut b = loom::model::Builder::new();
        b.preemption_bound = Some(3);
        b.check(|| {
            let s = Arc::new(Shared {
                cqt: AtomicU64::new(0),
                cqh: AtomicU32::new(0),
                retired: AtomicU64::new(0),
                pushed: AtomicU64::new(0),
            });
            let sub = {
                let s = s.clone();
                let mut q = CmdQueue::new(0x8000_0000, ENTRIES).unwrap();
                thread::spawn(move || {
                    submit(&s, &mut q, 3);
                    submit(&s, &mut q, 2);
                })
            };
            let dev = {
                let s = s.clone();
                thread::spawn(move || {
                    // (four looks at the tail, each consuming one command if there is one: no wait, so every order of the looks and the submits is a
                    // schedule of its own)
                    for _ in 0..4 {
                        let told = s.cqt.load(Ordering::Acquire);
                        let r = s.retired.load(Ordering::Relaxed);
                        if r < told {
                            s.retired.store(r + 1, Ordering::Release);
                            s.cqh
                                .store(((r + 1) % u64::from(ENTRIES)) as u32, Ordering::Release);
                        }
                    }
                })
            };
            // (loom's scheduler explores a switch at a yield: one before the look and one after each of its two reads, so the others run between them)
            thread::yield_now();
            let seen = cmdq::seen(
                || {
                    let p = s.pushed.load(Ordering::Acquire);
                    thread::yield_now();
                    p
                },
                || {
                    let h = s.cqh.load(Ordering::Acquire);
                    thread::yield_now();
                    h
                },
                ENTRIES,
            )
            .unwrap();
            let retired = s.retired.load(Ordering::Acquire);

            assert!(
                seen <= retired,
                "the waiter saw {seen} retired, the IOMMU had retired {retired}"
            );
            sub.join().unwrap();
            dev.join().unwrap();
            // the IOMMU drains what is left, and with no submit running the look is exact
            let told = s.cqt.load(Ordering::Acquire);
            s.retired.store(told, Ordering::Release);
            s.cqh
                .store((told % u64::from(ENTRIES)) as u32, Ordering::Release);
            let seen = cmdq::seen(
                || s.pushed.load(Ordering::Acquire),
                || s.cqh.load(Ordering::Acquire),
                ENTRIES,
            );
            assert_eq!(seen, Some(told), "idle: the look is exact");
        });
    }
}
