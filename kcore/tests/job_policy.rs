//! AC4: the creation-policy mask of a job (`Limits::deny`, `abi::deny`) obeys J5 and the new J-row: the effective mask is the union of the job's own and every ancestor's,
//! `Jobs::set_limits` adds bits and never clears one (the call is refused, nothing changes), and `Jobs::admit` refuses exactly the kinds in the effective mask and
//! touches no usage (a denied create charges nothing). A random model over a tree of jobs, replayable by its seed.
//!
//! T329: the policy is carried by the charge. `Jobs::admit` gives a `Payer` (the job and the kinds), the only way to charge a job for a new object
//! (`ipc::Quota::new`), and the object charge asks the policy again, so a payer admitted before a denial was added (here or above) is refused at the charge,
//! ACCESS_DENIED with nothing charged or made.
mod common;
use common::{Rng, SEEDS};
use kcore::handle::HandleTable;
use kcore::ipc::{self, Quota};
use kcore::job::{JobError, JobId, Jobs, Limits, Payer, Resource, Usage};

const KINDS: [u64; 12] = [
    abi::deny::PROCESS,
    abi::deny::JOB,
    abi::deny::THREAD,
    abi::deny::VMO,
    abi::deny::CHANNEL,
    abi::deny::SOCKET,
    abi::deny::EVENT,
    abi::deny::PORT,
    abi::deny::PAGER,
    abi::deny::INTERRUPT,
    abi::deny::DEVICE_DOMAIN,
    abi::deny::PRESSURE,
];

/// The model: the parent and the own mask of every job made (index 0 is the root).
struct Model {
    parent: Vec<Option<usize>>,
    own: Vec<u64>,
}

impl Model {
    fn effective(&self, mut j: usize) -> u64 {
        let mut m = 0;
        loop {
            m |= self.own[j];
            match self.parent[j] {
                Some(p) => j = p,
                None => return m,
            }
        }
    }
}

fn limits(deny: u64) -> Limits {
    Limits {
        deny,
        ..Limits::UNLIMITED
    }
}

fn some_bits(rng: &mut Rng) -> u64 {
    let mut m = 0;
    for k in KINDS {
        if rng.chance(20) {
            m |= k;
        }
    }
    m
}

fn usage_of(jobs: &Jobs, ids: &[JobId]) -> Vec<Usage> {
    ids.iter().map(|&j| jobs.usage(j).unwrap()).collect()
}

#[test]
fn the_effective_mask_is_the_union_along_the_ancestors_and_only_grows() {
    // (the payers refused at the charge, over every seed: the late check is exercised, not only passed)
    let mut refused_at_charge = 0u32;
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed + 1);
        let mut jobs = Jobs::new();
        let mut ids = vec![JobId::ROOT];
        let mut m = Model {
            parent: vec![None],
            own: vec![0],
        };
        // (the objects the charges below make, and the payers admitted so far: some are charged at once, some later, after the policy may have grown)
        let mut own_reg = kcore::ipc::KOwned::new();
        let mut reg = own_reg.cx();
        let mut table = HandleTable::new(1000);
        let mut payers: Vec<(usize, Payer)> = Vec::new();
        for step in 0..120 {
            let ctx = format!("seed {seed} step {step}");
            match rng.below(4) {
                0 if ids.len() < 40 => {
                    let p = rng.below(ids.len() as u64) as usize;
                    let own = if rng.chance(50) {
                        some_bits(&mut rng)
                    } else {
                        0
                    };
                    let id = jobs.create(ids[p], limits(own)).unwrap();
                    ids.push(id);
                    m.parent.push(Some(p));
                    m.own.push(own);
                }
                1 => {
                    // set_limits with the job's own mask plus some bits: allowed, and the mask grows
                    let j = rng.below(ids.len() as u64) as usize;
                    let new = m.own[j] | some_bits(&mut rng);
                    jobs.set_limits(ids[j], limits(new)).unwrap();
                    m.own[j] = new;
                }
                2 => {
                    // set_limits with a mask that drops a bit of the own mask: refused, nothing changes (a mask that drops nothing is allowed)
                    let j = rng.below(ids.len() as u64) as usize;
                    let new = some_bits(&mut rng);
                    let before = jobs.limits(ids[j]).unwrap();
                    let r = jobs.set_limits(ids[j], limits(new));
                    if m.own[j] & !new != 0 {
                        assert_eq!(r, Err(JobError::Widened), "{ctx}: a cleared bit is refused");
                        assert_eq!(
                            jobs.limits(ids[j]).unwrap(),
                            before,
                            "{ctx}: nothing changed"
                        );
                    } else {
                        assert_eq!(r, Ok(()), "{ctx}");
                        m.own[j] = new;
                    }
                }
                _ => {}
            }
            // every job: the effective mask is the union along the chain, and admit refuses exactly its kinds
            let snapshot = usage_of(&jobs, &ids);
            for (j, &id) in ids.iter().enumerate() {
                let want = m.effective(j);
                assert_eq!(jobs.effective_deny(id), want, "{ctx}: job {j}");
                for k in KINDS {
                    let r = jobs.admit(id, k);
                    if want & k != 0 {
                        assert_eq!(r, Err(JobError::Denied), "{ctx}: job {j} kind {k:#x}");
                    } else {
                        let p = r.unwrap_or_else(|e| panic!("{ctx}: job {j} kind {k:#x}: {e:?}"));
                        assert_eq!(
                            (p.job(), p.kinds()),
                            (id, k),
                            "{ctx}: the payer names the job and the kind"
                        );
                        // (the kinds the charge below can make an object of)
                        let ipc_kind = [
                            abi::deny::CHANNEL,
                            abi::deny::SOCKET,
                            abi::deny::EVENT,
                            abi::deny::PORT,
                        ]
                        .contains(&k);
                        if ipc_kind && payers.len() < 64 && rng.chance(30) {
                            payers.push((j, p));
                        }
                    }
                }
                // a child inherits every kind its parent denies (J5: never more than the parent allows)
                if let Some(p) = m.parent[j] {
                    assert_eq!(
                        jobs.effective_deny(id) & jobs.effective_deny(ids[p]),
                        jobs.effective_deny(ids[p]),
                        "{ctx}: job {j} lost a bit of its parent's"
                    );
                }
            }
            // a refusal charges nothing: no job's usage moved while the policy was asked (J1)
            assert_eq!(
                usage_of(&jobs, &ids),
                snapshot,
                "{ctx}: admit changed usage"
            );
            // the charge: a payer admitted at some earlier step is charged now, through the quota; it is refused exactly when the job's effective mask (the
            // union along its ancestors, as it is now) has the payer's kind, and a refusal charges and makes nothing
            if !payers.is_empty() {
                let (j, p) = payers.swap_remove(rng.below(payers.len() as u64) as usize);
                let before = (usage_of(&jobs, &ids), reg.live());
                let mut q = Quota::new(&mut jobs, p);
                let (r, n) = match p.kinds() {
                    abi::deny::CHANNEL => (
                        ipc::channel_create_in(&mut reg, &mut table, &mut q).map(|_| ()),
                        2,
                    ),
                    abi::deny::SOCKET => (
                        ipc::socket_create_in(&mut reg, &mut table, &mut q).map(|_| ()),
                        2,
                    ),
                    abi::deny::PORT => (
                        ipc::port_create_in(&mut reg, &mut table, &mut q).map(|_| ()),
                        1,
                    ),
                    _ => (
                        ipc::event_create_in(&mut reg, &mut table, &mut q).map(|_| ()),
                        1,
                    ),
                };
                if m.effective(j) & p.kinds() != 0 {
                    assert_eq!(
                        r.err(),
                        Some(abi::status::Status::AccessDenied),
                        "{ctx}: a payer of job {j} whose kind is denied now is refused at the charge"
                    );
                    assert_eq!(
                        (usage_of(&jobs, &ids), reg.live()),
                        before,
                        "{ctx}: and nothing changed"
                    );
                    refused_at_charge += 1;
                } else {
                    assert!(r.is_ok(), "{ctx}: job {j} kind {:#x}: {r:?}", p.kinds());
                    assert_eq!(
                        jobs.usage(ids[j]).unwrap().get(Resource::Objects),
                        before.0[j].get(Resource::Objects) + n,
                        "{ctx}: the object is charged to the payer's job"
                    );
                }
            }
        }
    }
    assert!(
        refused_at_charge > 0,
        "no payer was ever refused at the charge"
    );
}

#[test]
fn a_denied_kind_is_refused_before_a_quota_charge_and_leaves_the_ledger_alone() {
    let jobs = Jobs::new();
    let sandbox = jobs
        .create(JobId::ROOT, limits(abi::deny::CHANNEL | abi::deny::PROCESS))
        .unwrap();
    let below = jobs.create(sandbox, Limits::UNLIMITED).unwrap();
    for j in [sandbox, below] {
        assert_eq!(jobs.admit(j, abi::deny::CHANNEL), Err(JobError::Denied));
        assert_eq!(jobs.admit(j, abi::deny::PROCESS), Err(JobError::Denied));
        assert!(jobs.admit(j, abi::deny::EVENT).is_ok());
    }
    assert!(
        jobs.admit(JobId::ROOT, abi::deny::CHANNEL).is_ok(),
        "the parent is not bound by its child"
    );
    assert_eq!(JobError::Denied.status(), abi::status::Status::AccessDenied);
    assert_eq!(
        JobError::Widened.status(),
        abi::status::Status::AccessDenied
    );
    // a limit and a policy are different things: the object limit of zero is QUOTA, the policy ACCESS_DENIED, and the policy is asked first by the calls
    let mut tight = Limits::UNLIMITED;
    tight.objects = 0;
    tight.deny = abi::deny::EVENT;
    let j = jobs.create(JobId::ROOT, tight).unwrap();
    assert_eq!(jobs.admit(j, abi::deny::EVENT), Err(JobError::Denied));
    assert_eq!(
        jobs.charge(j, Resource::Objects, 1),
        Err(JobError::Exceeded)
    );
    assert_eq!(jobs.usage(j).unwrap().objects, 0);
}

/// T329: an admission names a kind (0 is refused, so no policed payer is an unpoliced one), and a payer pays only for objects of its kinds (a payer admitted
/// for one kind charged for another is a kernel bug: debug builds stop at it).
#[test]
fn a_payer_names_its_kinds_and_pays_only_for_them() {
    let mut jobs = Jobs::new();
    assert_eq!(jobs.admit(JobId::ROOT, 0), Err(JobError::Denied));
    let p = jobs.admit(JobId::ROOT, abi::deny::PORT).unwrap();
    assert_eq!((p.job(), p.kinds()), (JobId::ROOT, abi::deny::PORT));
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut table = HandleTable::new(8);
    assert!(ipc::port_create_in(&mut reg, &mut table, &mut Quota::new(&mut jobs, p)).is_ok());
    let wrong = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        ipc::event_create_in(&mut reg, &mut table, &mut Quota::new(&mut jobs, p))
    }));
    match wrong {
        Err(_) => {
            let debug = cfg!(debug_assertions);
            assert!(debug, "only a debug build stops")
        }
        Ok(r) => assert_eq!(r.err(), Some(abi::status::Status::AccessDenied)),
    }
}
