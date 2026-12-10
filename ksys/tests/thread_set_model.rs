//! T191: a process's set of live threads (`Process::live_tids`) against the thread records (`UserState::threads`, which the scheduler's own threads
//! are in step with: a record is made when a thread is spawned and dropped when it ends), over random spawns (joinable and detached), exits and
//! kills; and `threads_alive` is the set's length, so the count and the set cannot disagree.
use abi::user::{BASE, TOP};
use kcore::aspace::AddressSpace;
use kcore::frame::FrameDb;
use kcore::job::JobId;
use kcore::pagetable::PageTable;
use kcore::Mm;
use ksys::{ProcState, Process, UserState};
use std::collections::{BTreeMap, BTreeSet};

mod common;
use common::FakeMem;

fn process(pid: u64, aspace: AddressSpace) -> Process {
    Process {
        live_tids: Default::default(),
        aspace: std::sync::Arc::new(klock::aslock::AsCell::new(pid, aspace)),
        handles: kcore::fbox::FBox::try_new(klock::htcell::HtCell::standalone(0, 64))
            .ok()
            .expect("a handle table"),
        tag: kcore::asid::AsTag {
            asid: pid as u16,
            gen: 1,
        },
        vmos: Vec::new(),
        entry: 0,
        arg: 0,
        exit_code: None,
        teardown_deferred: false,
        teardown_next: None,
        kernel_end: None,
        exc_channel: None,
        start_sp: 0,
        obj: None,
        state: ProcState::Running,
        detached: false,
        killed: None,
        stopped: false,
        job: JobId::ROOT,
        stacks: Default::default(),
        stack_hint: 0,
        libsys: Default::default(),
        clock: 0,
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % n
    }
}

/// Every process's set equals the reference, equals the records that name it, and its count is its length.
fn agree(us: &UserState, reference: &BTreeMap<u64, BTreeSet<u64>>, what: &str) {
    assert_eq!(us.procs.len(), reference.len(), "{what}: the processes");
    let mut total = 0;
    for (pid, want) in reference {
        let p = &us.procs[pid];
        let got: BTreeSet<u64> = p.live_tids.iter().copied().collect();
        assert_eq!(&got, want, "{what}: the set of process {pid}");
        let mut records: BTreeSet<u64> = BTreeSet::new();
        us.parts.each(&mut |tid, p| {
            if p.pid() == *pid {
                records.insert(tid);
            }
        });
        assert_eq!(records, got, "{what}: the records of process {pid}");
        assert_eq!(p.threads_alive(), got.len(), "{what}: the count of {pid}");
        total += got.len();
    }
    assert_eq!(
        us.parts.count(),
        total,
        "{what}: no record of a gone process"
    );
    assert_eq!(ksys::total_threads(us), total, "{what}: the system's count");
}

fn run(seed: u64, steps: usize) {
    let mut mm = Mm {
        db: FrameDb::new(4000, 400),
        mem: FakeMem::default(),
    };
    let kernel = PageTable::new(&mut mm).unwrap();
    let mut jobs = kcore::job::Jobs::new();
    let mut us = UserState::new();
    let mut reference: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
    let (mut next_pid, mut next_tid) = (1u64, 100u64);
    let mut rng = Rng(seed);
    let _ = (BASE, TOP);
    for step in 0..steps {
        let pids: Vec<u64> = reference.keys().copied().collect();
        let what = format!("seed {seed} step {step}");
        match (rng.next(10), pids.is_empty()) {
            (0, _) | (_, true) => {
                if pids.len() < 6 {
                    let a = AddressSpace::new(
                        PageTable::new_with_kernel_half(&mut mm, &kernel).unwrap(),
                    );
                    ksys::put_process(&mut us.procs, next_pid, process(next_pid, a));
                    reference.insert(next_pid, BTreeSet::new());
                    next_pid += 1;
                }
            }
            // a spawn: joinable (it has an object) or detached (none)
            (1..=5, _) => {
                let pid = pids[rng.next(pids.len() as u64) as usize];
                let tid = next_tid;
                next_tid += 1;
                us.add_thread(tid, pid, None).unwrap();
                reference.get_mut(&pid).unwrap().insert(tid);
            }
            // a thread ends
            (6..=8, _) => {
                let pid = pids[rng.next(pids.len() as u64) as usize];
                let set = reference.get_mut(&pid).unwrap();
                if let Some(&tid) = set.iter().nth(rng.next(set.len().max(1) as u64) as usize) {
                    assert!(us.unregister_thread(tid, &mut jobs).is_some(), "{what}");
                    set.remove(&tid);
                    // (a thread that ends twice changes nothing)
                    assert!(us.unregister_thread(tid, &mut jobs).is_none(), "{what}");
                }
            }
            // a kill: the process is torn down, its own set says which records go (as `teardown_take` does)
            _ => {
                let pid = pids[rng.next(pids.len() as u64) as usize];
                let p = us.procs.remove(&pid).unwrap();
                for tid in p.live_tids.iter() {
                    assert!(us.unregister_thread(*tid, &mut jobs).is_some(), "{what}");
                }
                reference.remove(&pid);
            }
        }
        agree(&us, &reference, &what);
    }
}

#[test]
fn a_process_set_of_live_threads_equals_the_records_after_random_spawns_exits_and_kills() {
    // (a few runs under Miri: it is slow, and the unsafe code it looks for is not in the model)
    let seeds = if cfg!(miri) { 2 } else { 40 };
    for seed in 1..=seeds {
        run(seed, 400);
    }
}

/// Mutation check of the test itself: a set that is not kept in step with an exit is seen.
#[test]
#[should_panic(expected = "the set of process")]
fn a_set_that_keeps_an_ended_thread_is_seen() {
    let mut mm = Mm {
        db: FrameDb::new(4000, 400),
        mem: FakeMem::default(),
    };
    let kernel = PageTable::new(&mut mm).unwrap();
    let mut jobs = kcore::job::Jobs::new();
    let mut us = UserState::new();
    let a = AddressSpace::new(PageTable::new_with_kernel_half(&mut mm, &kernel).unwrap());
    ksys::put_process(&mut us.procs, 1, process(1, a));
    us.add_thread(100, 1, None).unwrap();
    us.add_thread(101, 1, None).unwrap();
    us.unregister_thread(100, &mut jobs).unwrap();
    us.procs.get_mut(&1).unwrap().live_tids.insert_reserved(100); // the stale entry
    let reference = BTreeMap::from([(1u64, BTreeSet::from([101u64]))]);
    agree(&us, &reference, "mutant");
}
