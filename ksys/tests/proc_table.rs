//! OSP5 item 3: the process table (`ksys::ProcTable` over `klock::ptab`) against a reference map, over random inserts, replaces and removes: the
//! full path's view (pid order, `get`, `get_mut`, `len`, `range`) and the lock-free index (`head`, read in an epoch section with no lock) agree with the
//! reference after every step, a removed process's header is gone, and the shard count follows the hart count.
use kcore::aspace::AddressSpace;
use kcore::job::JobId;
use ksys::{ProcState, ProcTable, Process};
use std::collections::BTreeMap;

fn process(pid: u64, job: u32) -> Process {
    Process {
        live_tids: Default::default(),
        aspace: std::sync::Arc::new(klock::aslock::AsCell::new(pid, AddressSpace::vacant())),
        handles: kcore::fbox::FBox::try_new(klock::htcell::HtCell::standalone(pid, 8))
            .ok()
            .expect("a handle table"),
        tag: kcore::asid::AsTag { asid: 1, gen: 1 },
        vmos: Vec::new(),
        entry: pid,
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
        job: JobId::from_index(job),
        stacks: Default::default(),
        stack_hint: 0,
        libsys: Default::default(),
        clock: 0,
    }
}

fn boxed(p: Process) -> kcore::fbox::FBox<Process> {
    kcore::fbox::FBox::try_new(p).ok().expect("a record")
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

/// The table equals the reference (pid -> the record's `entry`, which the test sets and changes through `get_mut`), on both paths.
fn agree(t: &ProcTable, reference: &BTreeMap<u64, u64>, what: &str) {
    assert_eq!(t.len(), reference.len(), "{what}: len");
    let keys: Vec<u64> = t.keys().copied().collect();
    let want: Vec<u64> = reference.keys().copied().collect();
    assert_eq!(keys, want, "{what}: the processes in pid order");
    let pin = klock::kdomain::pin();
    for (&pid, &entry) in reference {
        let p = t.get(&pid).expect("in the table");
        assert_eq!(p.entry, entry, "{what}: the record of {pid}");
        let h = t
            .head(pid, &pin)
            .expect("a header for every process in the table");
        assert_eq!(h.pid(), pid, "{what}: the header's id");
        assert_eq!(h.job(), p.job, "{what}: the header's job");
        assert_eq!(
            h.aspace_addr(),
            std::sync::Arc::as_ptr(&p.aspace) as usize,
            "{what}: the header's address space"
        );
    }
    // (every id up to the largest used, and a few past it: none that is not in the table has a header)
    for pid in 0..300u64 {
        if !reference.contains_key(&pid) {
            assert!(
                t.head(pid, &pin).is_none(),
                "{what}: a header for {pid}, which is not in the table"
            );
        }
    }
    assert_eq!(
        t.shared().count(),
        reference.len(),
        "{what}: the shards' counts"
    );
}

#[test]
fn the_table_and_its_lock_free_index_agree_with_a_reference() {
    let mut t = ProcTable::for_harts(2);
    let mut reference = BTreeMap::new();
    let mut r = Rng(7);
    for step in 0..2000 {
        // (ids below 256 over 8 shards of 16 buckets: two ids in a bucket are common, so removes from the middle and the end of a list are made)
        let pid = r.next(256) + 1;
        match r.next(4) {
            0 | 1 => {
                t.reserve(1).expect("room");
                let entry = step + 1000;
                let old = t.insert_reserved(pid, boxed(process(pid, (pid % 3) as u32)));
                assert_eq!(
                    old.map(|p| p.entry),
                    reference.insert(pid, pid),
                    "step {step}: a replace returns the old record"
                );
                // (the body changes through the full path; the header does not move)
                t.get_mut(&pid).expect("just put in").entry = entry;
                reference.insert(pid, entry);
            }
            2 => {
                assert_eq!(
                    t.remove(&pid).map(|p| p.entry),
                    reference.remove(&pid),
                    "step {step}: remove {pid}"
                );
            }
            _ => {
                let lo = r.next(256);
                let got: Vec<u64> = t.range(lo..lo + 40).map(|(&k, _)| k).collect();
                let want: Vec<u64> = reference.range(lo..lo + 40).map(|(&k, _)| k).collect();
                assert_eq!(got, want, "step {step}: range");
            }
        }
        agree(&t, &reference, &format!("step {step}"));
    }
    assert_eq!(t.short_inserts(), 0, "every insert had its room reserved");
    for p in t.values_mut() {
        p.entry = 1;
    }
    assert!(t.values().all(|p| p.entry == 1));
}

#[test]
fn the_shards_are_four_per_hart_rounded_up_to_a_power_of_two() {
    assert_eq!(ProcTable::new().shared().shards(), 4);
    assert_eq!(ProcTable::for_harts(1).shared().shards(), 4);
    assert_eq!(ProcTable::for_harts(3).shared().shards(), 16);
    assert_eq!(ProcTable::for_harts(4).shared().shards(), 16);
    assert_eq!(ProcTable::for_harts(5).shared().shards(), 32);
    assert!(ProcTable::for_harts(64).shared().shards() >= 4 * 64);
}

#[test]
fn a_put_process_is_in_both_halves() {
    let mut t = ProcTable::new();
    ksys::put_process(&mut t, 5, process(5, 2));
    let pin = klock::kdomain::pin();
    assert_eq!(t.head(5, &pin).map(|h| h.job()), Some(JobId::from_index(2)));
    drop(pin);
    let p = t.remove(&5).expect("in the table");
    assert_eq!(p.entry, 5);
    let pin = klock::kdomain::pin();
    assert!(t.head(5, &pin).is_none());
    assert!(t.is_empty());
}
