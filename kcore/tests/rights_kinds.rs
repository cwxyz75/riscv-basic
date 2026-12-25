//! AC2, P3, INVARIANTS H3: rights are a generic range (bits 0 to 15) and a per-kind range (bits 16 to 30). Every kind's default rights lie within
//! generic | its own mask; a duplicate, a replacement or a transfer never produces a right the source lacked, and a bit of another kind is refused
//! (ACCESS_DENIED), even when the source handle itself was made to hold it; a per-kind right is looked up only after the kind check.
mod common;
use abi::rights::{
    DomainRights, JobRights, ProcessRights, Rights, VmoRights, GENERIC_MASK, KIND_MASK,
};
use abi::status::Status;
use abi::Handle;
use common::Rng;
use kcore::handle::HandleTable;
use kcore::ipc::{self, Quota};
use kcore::job::{JobId, Jobs};
use kcore::object::Object;

struct Kit {
    reg: kcore::ipc::KOwned,
    t: HandleTable,
    jobs: Jobs,
}

/// One handle of every kind that can be made on the host, with its default rights, and the kind's name.
fn one_of_each(k: &mut Kit) -> Vec<(&'static str, Handle)> {
    let Kit { reg, t, jobs } = k;
    let mut out = Vec::new();
    macro_rules! q {
        () => {
            &mut Quota::uncharged(&mut *jobs)
        };
    }
    let (a, _) = ipc::channel_create_in(&mut reg.cx(), t, q!()).unwrap();
    out.push(("channel", a));
    out.push((
        "event",
        ipc::event_create_in(&mut reg.cx(), t, q!()).unwrap(),
    ));
    let (a, _) = ipc::socket_create_in(&mut reg.cx(), t, q!()).unwrap();
    out.push(("socket", a));
    out.push(("port", ipc::port_create_in(&mut reg.cx(), t, q!()).unwrap()));
    out.push((
        "vmo",
        ipc::vmo_object_create_in(
            &mut reg.cx(),
            t,
            kcore::aspace::VmoRef { id: 9, uid: 9 },
            q!(),
        )
        .unwrap(),
    ));
    let (h, _) = ipc::process_object_create_in(&mut reg.cx(), t, 3, false, q!()).unwrap();
    out.push(("process", h));
    let (h, _) = ipc::thread_object_create_in(&mut reg.cx(), t, 3, q!()).unwrap();
    out.push(("thread", h));
    jobs.retain(JobId::ROOT);
    let h = ipc::job_object_create(&mut reg.cx(), t, JobId::ROOT, Rights::JOB, q!()).unwrap();
    out.push(("job", h));
    let (h, _) = ipc::pager_object_create_in(
        &mut reg.cx(),
        t,
        (1, abi::Handle(0), kcore::object::ObjId::NONE, JobId::ROOT),
        Rights::PAGER,
        q!(),
    )
    .unwrap();
    out.push(("pager", h));
    let (h, _) = ipc::iodomain_object_create_in(&mut reg.cx(), t, 5, JobId::ROOT, q!()).unwrap();
    out.push(("iodomain", h));
    out.push((
        "resource",
        ipc::resource_object_create_in(&mut reg.cx(), t, q!()).unwrap(),
    ));
    out.push((
        "debug",
        ipc::debug_object_create_in(&mut reg.cx(), t, q!()).unwrap(),
    ));
    out
}

fn kit() -> Kit {
    Kit {
        reg: kcore::ipc::KOwned::new(),
        t: HandleTable::new(4096),
        jobs: Jobs::new(),
    }
}

fn mask_of(k: &Kit, h: Handle) -> u32 {
    let e = k.t.get(h).unwrap();
    k.reg.with_obj(e.obj, |o| o.kind_rights_mask()).unwrap()
}

#[test]
fn the_ranges_are_disjoint_and_the_masks_are_inside_the_kind_range() {
    assert_eq!(GENERIC_MASK & KIND_MASK, 0);
    assert_eq!(GENERIC_MASK | KIND_MASK | Rights::SAME.0, u32::MAX);
    // the generic constants keep their numbers (the owner's Q5 (a))
    for (r, bit) in [
        (Rights::DUPLICATE, 0),
        (Rights::TRANSFER, 1),
        (Rights::READ, 2),
        (Rights::WRITE, 3),
        (Rights::SIGNAL, 6),
        (Rights::WAIT, 7),
        (Rights::MANAGE, 8),
        (Rights::INSPECT, 9),
        (Rights::SET_NAME, 10),
        (Rights::SIGNAL_PEER, 11),
    ] {
        assert_eq!(r.0, 1 << bit);
        assert_eq!(r.0 & !GENERIC_MASK, 0);
    }
    // each kind's own constants are distinct bits of the per-kind range
    for (mask, bits) in [
        (
            VmoRights::MASK.bits(),
            vec![
                VmoRights::EXECUTE.bits(),
                VmoRights::MAP.bits(),
                VmoRights::RESIZE.bits(),
                VmoRights::COMMIT.bits(),
                VmoRights::DMA.bits(),
            ],
        ),
        (
            ProcessRights::MASK.bits(),
            vec![
                ProcessRights::START.bits(),
                ProcessRights::MAP_INTO.bits(),
                ProcessRights::THREADS.bits(),
                ProcessRights::KILL.bits(),
                ProcessRights::SUSPEND.bits(),
                ProcessRights::EXCEPTION.bits(),
                ProcessRights::CLONE_FROM.bits(),
            ],
        ),
        (
            JobRights::MASK.bits(),
            vec![JobRights::KILL.bits(), JobRights::SET_LIMITS.bits()],
        ),
        (
            DomainRights::MASK.bits(),
            vec![
                DomainRights::IO_MAP.bits(),
                DomainRights::IO_UNMAP.bits(),
                DomainRights::IO_GRANT.bits(),
                DomainRights::IO_DESTROY.bits(),
            ],
        ),
    ] {
        assert_eq!(mask & !KIND_MASK, 0);
        let mut seen = 0u32;
        for b in &bits {
            assert_eq!(b.count_ones(), 1);
            assert_eq!(seen & b, 0, "two rights of one kind share a bit");
            seen |= b;
        }
        assert_eq!(seen, mask);
    }
    // two kinds do use the same bit, with different meanings
    assert_eq!(VmoRights::EXECUTE.bits(), ProcessRights::START.bits());
    assert_eq!(ProcessRights::KILL.bits(), 1 << 19);
    assert_eq!(JobRights::KILL.bits(), 1 << 16);
}

#[test]
fn every_kinds_default_rights_are_generic_or_of_the_kind() {
    let mut k = kit();
    let all = one_of_each(&mut k);
    for (name, h) in &all {
        let e = k.t.get(*h).unwrap();
        let mask = mask_of(&k, *h);
        assert!(
            e.rights.is_valid_for(mask),
            "{name}: {:#x} outside generic | {mask:#x}",
            e.rights.0
        );
        // a kind with no per-kind rights has no per-kind bit in its defaults
        if mask == 0 {
            assert_eq!(e.rights.0 & KIND_MASK, 0, "{name}");
        }
        assert_eq!(e.rights.0 & Rights::SAME.0, 0, "{name}");
    }
    // and the sets the kinds are made with are the documented ones
    let rights = |n: &str| {
        let (_, h) = all.iter().find(|(m, _)| *m == n).unwrap();
        k.t.get(*h).unwrap().rights
    };
    assert_eq!(rights("vmo"), Rights::VMO);
    assert_eq!(rights("process"), Rights::PROCESS);
    assert_eq!(rights("job"), Rights::JOB);
    assert_eq!(rights("iodomain"), Rights::IODOMAIN);
    assert!(
        !Rights::PROCESS.contains(Rights::MANAGE),
        "MANAGE is no longer a process right (T5)"
    );
    assert!(Rights::VMO.contains(Rights::INSPECT));
    assert!(Rights::PROCESS_SELF.is_valid_for(ProcessRights::MASK.bits()));
    assert!(!Rights::PROCESS_SELF.has(ProcessRights::KILL));
}

#[test]
fn a_bit_of_another_kind_is_refused_by_duplicate_and_replace() {
    let mut k = kit();
    let all = one_of_each(&mut k);
    for (name, h) in &all {
        let mask = mask_of(&k, *h);
        for bit in 16..31 {
            let want = Rights(1 << bit);
            let foreign = mask & want.0 == 0;
            let r = k.t.duplicate(&mut k.reg.cx(), *h, want);
            let held = k.t.get(*h).unwrap().rights.0 & want.0 != 0;
            if foreign || !held {
                assert_eq!(r, Err(Status::AccessDenied), "{name} bit {bit}");
            } else {
                assert!(r.is_ok(), "{name} bit {bit}");
            }
            let r = k.t.replace(&mut k.reg.cx(), *h, want);
            if foreign || !held {
                assert_eq!(r, Err(Status::AccessDenied), "{name} bit {bit}");
                assert!(k.t.get(*h).is_ok(), "{name}: a refused replace keeps it");
            } else {
                // (narrowed to one right: this handle is spent)
                assert!(r.is_ok(), "{name} bit {bit}");
                break;
            }
        }
    }
}

#[test]
fn a_handle_made_to_hold_a_bit_of_another_kind_cannot_pass_it_on() {
    // `insert` trusts its caller (the kernel's own constructors); the check in duplicate and replace is the second line: a source that somehow holds a
    // bit its kind does not use still cannot give it away by name.
    let mut k = kit();
    let all = one_of_each(&mut k);
    let (_, ev) = all.iter().find(|(n, _)| *n == "event").unwrap();
    let obj = k.t.get(*ev).unwrap().obj;
    let odd =
        k.t.insert(
            &mut k.reg,
            obj,
            Rights(Rights::EVENT.0 | VmoRights::MAP.bits()),
        )
        .unwrap();
    assert_eq!(
        k.t.duplicate(&mut k.reg.cx(), odd, VmoRights::MAP.rights()),
        Err(Status::AccessDenied)
    );
    assert_eq!(
        k.t.replace(&mut k.reg.cx(), odd, VmoRights::MAP.rights()),
        Err(Status::AccessDenied)
    );
    // SAME is unchanged (it copies what the source holds)
    assert!(k.t.duplicate(&mut k.reg.cx(), odd, Rights::SAME).is_ok());
}

#[test]
fn the_vmo_process_job_and_domain_rights_shrink_as_ever() {
    let mut k = kit();
    let all = one_of_each(&mut k);
    let get = |n: &str| all.iter().find(|(m, _)| *m == n).unwrap().1;
    let v = get("vmo");
    let no_resize = Rights(Rights::VMO.0 & !VmoRights::RESIZE.bits());
    let weak = k.t.replace(&mut k.reg.cx(), v, no_resize).unwrap();
    assert_eq!(
        k.t.duplicate(&mut k.reg.cx(), weak, Rights::VMO),
        Err(Status::AccessDenied)
    );
    assert_eq!(
        k.t.duplicate(&mut k.reg.cx(), weak, VmoRights::RESIZE.rights()),
        Err(Status::AccessDenied)
    );
    let same = k.t.duplicate(&mut k.reg.cx(), weak, Rights::SAME).unwrap();
    assert_eq!(k.t.get(same).unwrap().rights, no_resize);
    // a process handle with START only holds START and what it was narrowed to
    let p = get("process");
    let start_only =
        k.t.duplicate(
            &mut k.reg.cx(),
            p,
            Rights(Rights::DUPLICATE.0 | ProcessRights::START.bits()),
        )
        .unwrap();
    assert_eq!(
        k.t.duplicate(&mut k.reg.cx(), start_only, ProcessRights::THREADS.rights()),
        Err(Status::AccessDenied)
    );
    assert_eq!(
        k.t.duplicate(&mut k.reg.cx(), start_only, Rights::MANAGE),
        Err(Status::AccessDenied),
        "MANAGE is not a process right"
    );
}

#[test]
fn lookups_test_a_per_kind_right_only_after_the_kind() {
    let mut k = kit();
    let all = one_of_each(&mut k);
    let get = |n: &str| all.iter().find(|(m, _)| *m == n).unwrap().1;
    let (v, p, j, d, e) = (
        get("vmo"),
        get("process"),
        get("job"),
        get("iodomain"),
        get("event"),
    );
    // WRONG_TYPE comes before ACCESS_DENIED, whatever the right asked for
    assert_eq!(
        ipc::vmo_of(&k.reg.reg, &k.t, p, VmoRights::COMMIT).err(),
        Some(Status::WrongType)
    );
    assert_eq!(
        ipc::process_of(&k.reg.reg, &k.t, v, ProcessRights::KILL).err(),
        Some(Status::WrongType)
    );
    assert_eq!(
        ipc::job_of(&k.reg.reg, &k.t, e, JobRights::SET_LIMITS).err(),
        Some(Status::WrongType)
    );
    assert_eq!(
        ipc::iodomain_of(&k.reg.reg, &k.t, j, DomainRights::IO_MAP).err(),
        Some(Status::WrongType)
    );
    // the right of the kind: held (a default handle), refused (one narrowed away)
    assert!(ipc::vmo_of(&k.reg.reg, &k.t, v, VmoRights::MAP).is_ok());
    assert_eq!(
        ipc::vmo_of(&k.reg.reg, &k.t, v, VmoRights::COMMIT).err(),
        Some(Status::AccessDenied),
        "an ordinary VMO handle has no COMMIT"
    );
    assert!(ipc::process_of(&k.reg.reg, &k.t, p, ProcessRights::THREADS).is_ok());
    assert!(ipc::job_of(&k.reg.reg, &k.t, j, JobRights::SET_LIMITS | Rights::MANAGE).is_ok());
    assert!(ipc::iodomain_of(&k.reg.reg, &k.t, d, DomainRights::IO_DESTROY).is_ok());
    // a rights word with another kind's bit in it is a need no handle meets, not a need that is quietly smaller
    assert_eq!(
        ipc::vmo_of(&k.reg.reg, &k.t, v, ProcessRights::START.rights()).err(),
        Some(Status::AccessDenied)
    );
    assert_eq!(
        ipc::process_of(&k.reg.reg, &k.t, p, Rights::PROCESS).err(),
        Some(Status::AccessDenied)
    );
}

/// A random model of duplicate, replace and transfer over handles of every kind: whatever is asked, a result is within the source's rights and within
/// what its kind may hold (H3), and the model says which requests succeed.
#[test]
fn random_duplicate_replace_and_transfer_never_make_a_right_the_source_lacked() {
    for seed in 0..40u64 {
        let mut rng = Rng::new(seed);
        let mut k = kit();
        let all = one_of_each(&mut k);
        // live handles: (handle, the kind's name, its rights, its kind mask)
        let mut live: Vec<(Handle, &'static str, Rights, u32)> = all
            .iter()
            .map(|&(n, h)| (h, n, k.t.get(h).unwrap().rights, mask_of(&k, h)))
            .collect();
        for step in 0..600 {
            let ctx = format!("seed {seed} step {step}");
            let i = rng.below(live.len() as u64) as usize;
            let (h, name, have, mask) = live[i];
            let want = match rng.below(6) {
                0 => Rights::SAME,
                1 => Rights(rng.below(1 << 31) as u32),
                2 => Rights(have.0 & rng.below(1 << 31) as u32), // a subset of what it has
                3 => Rights(have.0 | 1 << (16 + rng.below(15))), // maybe a bit of another kind
                4 => Rights::NONE,
                _ => Rights(rng.next() as u32), // any word, SAME's bit included
            };
            let expect_ok =
                want == Rights::SAME || (want.is_valid_for(mask) && want.is_subset_of(have));
            match rng.below(3) {
                0 => {
                    let r = k.t.duplicate(&mut k.reg.cx(), h, want);
                    if !have.contains(Rights::DUPLICATE) {
                        assert_eq!(r, Err(Status::AccessDenied), "{ctx} {name}");
                        continue;
                    }
                    match r {
                        Ok(n) => {
                            assert!(expect_ok, "{ctx} {name}: {want:?} given from {have:?}");
                            let got = k.t.get(n).unwrap().rights;
                            assert!(got.is_subset_of(have), "{ctx} {name}: widened");
                            assert!(
                                got.is_valid_for(mask),
                                "{ctx} {name}: a bit of another kind"
                            );
                            live.push((n, name, got, mask));
                        }
                        Err(e) => {
                            assert!(!expect_ok, "{ctx} {name}: refused {want:?} from {have:?}");
                            assert_eq!(e, Status::AccessDenied, "{ctx}");
                        }
                    }
                }
                1 => {
                    let r = k.t.replace(&mut k.reg.cx(), h, want);
                    match r {
                        Ok(n) => {
                            assert!(expect_ok, "{ctx} {name}");
                            let got = k.t.get(n).unwrap().rights;
                            assert!(got.is_subset_of(have), "{ctx} {name}: widened");
                            assert!(got.is_valid_for(mask), "{ctx} {name}");
                            live[i] = (n, name, got, mask);
                        }
                        Err(e) => {
                            assert!(!expect_ok, "{ctx} {name}");
                            assert_eq!(e, Status::AccessDenied, "{ctx}");
                            assert!(k.t.get(h).is_ok(), "{ctx}: kept on a refusal");
                        }
                    }
                }
                _ => {
                    // transfer out and straight back in (a channel message): the entry keeps its rights exactly
                    match k.t.remove_for_transfer(&mut k.reg, h) {
                        Ok(entry) => {
                            assert!(have.contains(Rights::TRANSFER), "{ctx} {name}");
                            assert_eq!(entry.rights, have, "{ctx} {name}");
                            let n = k.t.insert(&mut k.reg, entry.obj, entry.rights).unwrap();
                            assert_eq!(k.t.get(n).unwrap().rights, have);
                            live[i] = (n, name, have, mask);
                        }
                        Err(e) => {
                            assert!(!have.contains(Rights::TRANSFER), "{ctx} {name}");
                            assert_eq!(e, Status::AccessDenied, "{ctx}");
                        }
                    }
                }
            }
            // a handle's value never goes bad by accident
            for (h, name, have, _) in &live {
                assert_eq!(k.t.get(*h).map(|e| e.rights), Ok(*have), "{ctx} {name}");
            }
        }
    }
}

#[test]
fn each_kinds_mask_is_pinned_to_the_abi_constants() {
    let mut k = kit();
    let all = one_of_each(&mut k);
    for (name, h) in &all {
        let want = match *name {
            "vmo" => abi::rights::VmoRights::MASK.bits(),
            "process" => abi::rights::ProcessRights::MASK.bits(),
            "job" => abi::rights::JobRights::MASK.bits(),
            "iodomain" => abi::rights::DomainRights::MASK.bits(),
            _ => 0,
        };
        assert_eq!(mask_of(&k, *h), want, "{name}");
    }
    // a handle made to hold a bit of another kind still cannot name it in a duplicate
    for (name, bit) in [("vmo", 1u32 << 21), ("job", 1u32 << 18)] {
        let h = all.iter().find(|(n, _)| *n == name).unwrap().1;
        let e = k.t.get(h).unwrap();
        let obj = e.obj;
        let odd =
            k.t.insert(&mut k.reg, obj, Rights(Rights::DUPLICATE.0 | bit))
                .unwrap();
        assert_eq!(
            k.t.duplicate(&mut k.reg.cx(), odd, Rights(bit)),
            Err(Status::AccessDenied),
            "{name}"
        );
    }
}
