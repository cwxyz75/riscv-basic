//! OSP5: object creation and the last close with no `OBJ0` (`kcore::ipc::hot`'s `channel_create`, `event_create`, `port_create`, `timer_create`,
//! `vmo_object_create` and `close`, over a view with no `&mut Registry`), one thread: a hot creation makes what the full path makes (the same objects,
//! rights, words and charges); a hot close credits the job back exactly, tells the survivor of a pair (PEER_CLOSED, its observer woken), takes a port
//! and its bindings and a timer and its queue entry with it; what the full path must do (a channel end with queued handles) is handed to it with the
//! reference; and every refusal answers `Full` with nothing changed. The concurrency of the same calls is `hot_create_concurrency` (shuttle).
use abi::rights::Rights;
use abi::status::Status;
use abi::Handle;
use kcore::handle::HandleTable;
use kcore::ipc::hot::{self, CreateRoom};
use kcore::ipc::*;
use kcore::job::{JobId, Jobs, Limits, Payer, Resource};
use kcore::observe::{Answer, ObsKind, Via, View};

struct World {
    reg: kcore::ipc::KOwned,
    t: HandleTable,
    jobs: Jobs,
    job: JobId,
}

fn world() -> World {
    let jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    // (LGS3: a destroyed charged object is credited at once to the registry's ledger, which the kernel binds at boot)
    let mut reg = kcore::ipc::KOwned::new();
    reg.reg.bind_ledger(&jobs);
    World {
        reg,
        t: HandleTable::new(kcore::handle::MAX_SLOTS),
        jobs,
        job,
    }
}

fn payer(w: &World, kind: u64) -> Payer {
    w.jobs.admit(w.job, kind).unwrap()
}

/// What the job holds: (objects, kernel bytes, queued bytes).
fn usage(w: &World) -> (u64, u64, u64) {
    let u = w.jobs.usage(w.job).unwrap();
    (
        u.get(Resource::Objects),
        u.get(Resource::KernelBytes),
        u.get(Resource::IpcBytes),
    )
}

/// A view of the caller's own (it may not grow anything under a lock), over `reg`'s shared part, with `ans`.
fn view<'a>(
    reg: &'a kcore::object::Registry<kcore::ipc::KObj>,
    ans: &'a mut Answer,
) -> View<'a, KObj> {
    ans.fit(reg.shared()).unwrap();
    View::new(reg.shared(), &reg.timers, ans)
}

/// A hot close of `h` in `w`, with its after-the-locks work done as the kernel does it (the credit applied, the answer's references released).
fn close_hot(w: &mut World, h: Handle) -> Result<hot::Closed, HotError> {
    let mut ans = Answer::new();
    let r = {
        let mut v = view(&w.reg.reg, &mut ans);
        {
            let mut c = hot::Closed::default();
            hot::close(&mut v, &mut w.t, h, &mut c).map(|()| c)
        }
    };
    if let Ok(c) = &r {
        if let Some(credit) = c.credit {
            apply_credit(&mut w.jobs, credit);
        }
    }
    for &o in ans.release().iter() {
        w.reg.cx().release(o);
    }
    r
}

fn hot_channel(w: &mut World) -> Result<(Handle, Handle), HotError> {
    let p = payer(w, abi::deny::CHANNEL);
    let mut room = CreateRoom::channel(w.reg.shared()).unwrap();
    let mut ans = Answer::new();
    let mut v = view(&w.reg.reg, &mut ans);
    hot::channel_create(&mut v, &mut w.t, &mut room, p, &mut w.jobs)
}

fn hot_event(w: &mut World) -> Result<Handle, HotError> {
    let p = payer(w, abi::deny::EVENT);
    let mut room = CreateRoom::one(w.reg.shared()).unwrap();
    let mut ans = Answer::new();
    let mut v = view(&w.reg.reg, &mut ans);
    hot::event_create(&mut v, &mut w.t, &mut room, p, &mut w.jobs)
}

fn hot_port(w: &mut World) -> Result<Handle, HotError> {
    let p = payer(w, abi::deny::PORT);
    let mut room = CreateRoom::port(w.reg.shared(), 0).unwrap();
    let mut ans = Answer::new();
    let mut v = view(&w.reg.reg, &mut ans);
    hot::port_create(&mut v, &mut w.t, &mut room, p, &mut w.jobs)
}

fn hot_timer(w: &mut World) -> Result<Handle, HotError> {
    let p = payer(w, abi::deny::TIMER);
    let mut room = CreateRoom::one(w.reg.shared()).unwrap();
    w.reg.reg.timers.reserve().unwrap();
    let mut ans = Answer::new();
    let r = {
        let mut v = view(&w.reg.reg, &mut ans);
        hot::timer_create(
            &mut v,
            &mut w.t,
            &mut room,
            &kcore::timer::Env::default(),
            p,
            &mut w.jobs,
        )
    };
    if r.is_err() {
        w.reg.reg.timers.unreserve();
    }
    r
}

fn hot_vmo(w: &mut World, id: kcore::aspace::VmoRef) -> Result<Handle, HotError> {
    let p = payer(w, abi::deny::VMO);
    let mut room = CreateRoom::one(w.reg.shared()).unwrap();
    let mut ans = Answer::new();
    let mut v = view(&w.reg.reg, &mut ans);
    hot::vmo_object_create(
        &mut v,
        &mut w.t,
        &mut room,
        (id, Rights::VMO),
        p,
        &mut w.jobs,
    )
}

fn obj(w: &World, h: Handle) -> kcore::object::ObjId {
    w.t.get(h).unwrap().obj
}

#[test]
fn a_hot_creation_makes_what_the_full_path_makes() {
    let mut w = world();
    let mut full = world();
    // channels: the same rights, joined, the same words
    let (a, b) = hot_channel(&mut w).unwrap();
    let pf = payer(&full, abi::deny::CHANNEL);
    let (fa, fb) = channel_create_in(
        &mut full.reg.cx(),
        &mut full.t,
        &mut Quota::new(&mut full.jobs, pf),
    )
    .unwrap();
    for (h, f) in [(a, fa), (b, fb)] {
        assert_eq!(w.t.get(h).unwrap().rights, full.t.get(f).unwrap().rights);
        assert_eq!(
            w.reg.stored_signals(obj(&w, h)),
            full.reg.stored_signals(obj(&full, f)),
            "the end's word"
        );
        assert_eq!(
            w.reg.stored_signals(obj(&w, h)),
            w.reg.derived_word(obj(&w, h)),
            "the stored word is the derived one (WOB1)"
        );
    }
    // the ends are joined: a write on one is read on the other
    channel_write_in(&mut w.reg.cx(), &mut w.t, a, b"hi", &[], &mut w.jobs).unwrap();
    let got = channel_read_in(&mut w.reg.cx(), &mut w.t, b, 16, 0, &mut w.jobs).unwrap();
    assert_eq!(got.data, b"hi");
    // (the first message made the floor of the receiving end's maps, charged to the job with it, KLIM15: the full path's pair is written to as well)
    channel_write_in(
        &mut full.reg.cx(),
        &mut full.t,
        fa,
        b"hi",
        &[],
        &mut full.jobs,
    )
    .unwrap();
    channel_read_in(&mut full.reg.cx(), &mut full.t, fb, 16, 0, &mut full.jobs).unwrap();
    // the other kinds: the same rights, and the same charge
    let e = hot_event(&mut w).unwrap();
    let pe = payer(&full, abi::deny::EVENT);
    let fe = event_create_in(
        &mut full.reg.cx(),
        &mut full.t,
        &mut Quota::new(&mut full.jobs, pe),
    )
    .unwrap();
    let p = hot_port(&mut w).unwrap();
    let pp = payer(&full, abi::deny::PORT);
    let fp = port_create_in(
        &mut full.reg.cx(),
        &mut full.t,
        &mut Quota::new(&mut full.jobs, pp),
    )
    .unwrap();
    let t = hot_timer(&mut w).unwrap();
    let pt = payer(&full, abi::deny::TIMER);
    let ft = timer_create_in(
        &mut full.reg.cx(),
        &mut full.t,
        &kcore::timer::Env::default(),
        &mut Quota::new(&mut full.jobs, pt),
    )
    .unwrap();
    let vm = hot_vmo(&mut w, kcore::aspace::VmoRef { id: 77, uid: 77 }).unwrap();
    let pv = payer(&full, abi::deny::VMO);
    let fv = vmo_object_create_with(
        &mut full.reg.cx(),
        &mut full.t,
        kcore::aspace::VmoRef { id: 77, uid: 77 },
        Rights::VMO,
        &mut Quota::new(&mut full.jobs, pv),
    )
    .unwrap();
    for (h, f) in [(e, fe), (p, fp), (t, ft), (vm, fv)] {
        assert_eq!(w.t.get(h).unwrap().rights, full.t.get(f).unwrap().rights);
        assert_eq!(
            w.reg.stored_signals(obj(&w, h)),
            full.reg.stored_signals(obj(&full, f))
        );
    }
    // (the read credited the message's bytes on both; the full world queued none)
    assert_eq!(usage(&w), usage(&full), "the job is charged the same");
    assert_eq!(w.reg.cx().live(), full.reg.cx().live());
    assert_eq!(
        w.reg.reg.timers.live(),
        1,
        "the timer is in its queue's count"
    );
    // a port made hot is a port: a packet queued on it is polled
    port_queue_in(
        &mut w.reg.cx(),
        &w.t,
        p,
        9,
        [0; abi::port_packet::PAYLOAD_BYTES],
        &mut w.jobs,
    )
    .unwrap();
    w.reg.cx().obs_audit().unwrap();
}

#[test]
fn a_hot_close_credits_the_job_back_exactly() {
    let mut w = world();
    let before = usage(&w);
    let (a, b) = hot_channel(&mut w).unwrap();
    let e = hot_event(&mut w).unwrap();
    let p = hot_port(&mut w).unwrap();
    let t = hot_timer(&mut w).unwrap();
    let vm = hot_vmo(&mut w, kcore::aspace::VmoRef { id: 5, uid: 5 }).unwrap();
    assert_eq!(usage(&w).0, 6, "six objects charged");
    // a queued message's bytes are the channel's to credit with it
    channel_write_in(&mut w.reg.cx(), &mut w.t, a, b"queued", &[], &mut w.jobs).unwrap();
    assert!(usage(&w).2 > 0);
    for h in [a, b, e, p, t] {
        let c = close_hot(&mut w, h).unwrap();
        assert!(c.destroyed(), "the last handle's close destroys");
        assert_eq!(c.vmo, None);
    }
    let c = close_hot(&mut w, vm).unwrap();
    // (the object that went is named too: `release_vmo_object` asserts it is the file's maker when it has SERVER, STR15)
    let gone = c.vmo.map(|(v, f, _)| (v, f));
    assert_eq!(
        gone,
        Some((kcore::aspace::VmoRef { id: 5, uid: 5 }, 0)),
        "the VMO's store id is the caller's to release"
    );
    assert_eq!(usage(&w), before, "everything comes back, with no settle");
    assert_eq!(w.reg.cx().live(), 0);
    assert_eq!(w.reg.reg.timers.live(), 0);
    assert_eq!(
        w.reg.cx().queued_bytes_scan(),
        0,
        "the queued bytes left the meter"
    );
    // a close of a handle that is gone changes nothing
    assert_eq!(
        close_hot(&mut w, a).err(),
        Some(HotError::Status(Status::BadHandle))
    );
    w.reg.cx().obs_audit().unwrap();
}

#[test]
fn a_hot_close_of_one_handle_of_two_leaves_the_object() {
    let mut w = world();
    let e = hot_event(&mut w).unwrap();
    let d = w.t.duplicate(&mut w.reg.cx(), e, Rights::SAME).unwrap();
    let id = obj(&w, e);
    let events = w.reg.cx().shared().events();
    let c = close_hot(&mut w, d).unwrap();
    assert!(!c.destroyed());
    assert_eq!(w.reg.cx().refs(id), Some(1));
    assert!(
        w.reg.cx().shared().events() > events,
        "a dropped reference is an event that can make garbage (KSC6)"
    );
    assert!(close_hot(&mut w, e).unwrap().destroyed());
    assert_eq!(usage(&w).0, 0);
}

#[test]
fn the_survivor_of_a_hot_close_sees_peer_closed_and_its_observer_wakes() {
    let mut w = world();
    let (a, b) = hot_channel(&mut w).unwrap();
    let bo = obj(&w, b);
    w.reg.cx().obs_admit(7).unwrap();
    let via = Via {
        table: w.t.id(),
        handle: b.0,
    };
    assert_eq!(
        w.reg
            .cx()
            .obs_register(7, bo, ObsKind::Mask(abi::signals::PEER_CLOSED), via),
        Ok(true)
    );
    let mut ans = Answer::new();
    let c = {
        let mut v = view(&w.reg.reg, &mut ans);
        {
            let mut c = hot::Closed::default();
            hot::close(&mut v, &mut w.t, a, &mut c).map(|()| c)
        }
        .unwrap()
    };
    assert!(c.destroyed());
    assert_eq!(
        ans.threads().try_to_vec().unwrap(),
        vec![7],
        "the observer is woken by the close's answer"
    );
    let word = w.reg.stored_signals(bo).unwrap();
    assert_ne!(word & abi::signals::PEER_CLOSED, 0, "PEER_CLOSED stored");
    assert_eq!(Some(word), w.reg.derived_word(bo));
    assert!(
        w.reg.cx().obs_registration(7).is_none(),
        "the registration went with the wake"
    );
    // a write on the survivor finds its peer gone
    assert_eq!(
        channel_write_in(&mut w.reg.cx(), &mut w.t, b, b"x", &[], &mut w.jobs),
        Err(Status::PeerClosed)
    );
    w.reg.cx().obs_audit().unwrap();
}

#[test]
fn a_port_with_bindings_is_destroyed_with_them() {
    let mut w = world();
    let p = hot_port(&mut w).unwrap();
    let e = hot_event(&mut w).unwrap();
    let e2 = hot_event(&mut w).unwrap();
    for (ev, key) in [(e, 1), (e2, 2)] {
        port_bind_in(&mut w.reg.cx(), &w.t, p, ev, 1 << 24, key, &mut w.jobs).unwrap();
    }
    let (eo, eo2) = (obj(&w, e), obj(&w, e2));
    let po = obj(&w, p);
    assert!(w.reg.cx().bound_has(eo, po, 0) || w.reg.cx().bound_has(eo, po, 1));
    let charged = usage(&w);
    assert!(charged.2 > 0, "the bindings are charged");
    // a packet queued too
    port_queue_in(
        &mut w.reg.cx(),
        &w.t,
        p,
        3,
        [0; abi::port_packet::PAYLOAD_BYTES],
        &mut w.jobs,
    )
    .unwrap();
    let c = close_hot(&mut w, p).unwrap();
    assert!(c.destroyed());
    for o in [eo, eo2] {
        for slot in 0..4 {
            assert!(
                !w.reg.cx().bound_has(o, po, slot),
                "the bound object forgot the port"
            );
        }
    }
    assert_eq!(
        usage(&w).2,
        0,
        "the bindings' and the packet's bytes are credited"
    );
    assert_eq!(usage(&w).0, 2, "the two events are left");
    assert_eq!(w.reg.cx().queued_bytes_scan(), 0);
    // the events still signal (no binding is left to tell)
    object_signal(&mut w.reg.cx(), &w.t, e, 0, 1 << 24).unwrap();
    // the port count of the answers follows (a port made next finds room)
    hot_port(&mut w).unwrap();
    w.reg.cx().obs_audit().unwrap();
}

#[test]
fn a_timer_leaves_its_queue_with_a_hot_close() {
    let mut w = world();
    let t = hot_timer(&mut w).unwrap();
    let spec = kcore::timer::Spec {
        clock: abi::timer::CLOCK_MONOTONIC,
        deadline: 1_000_000,
        period: 0,
        slack: None,
    };
    timer_set_in(
        &mut w.reg.cx(),
        &w.t,
        t,
        &kcore::timer::Env::default(),
        (spec, 0),
    )
    .unwrap();
    let qs = w.reg.reg.timers.queues().unwrap().clone();
    assert_eq!(qs.homed(0), 1);
    assert!(qs.next_hard(0).is_some(), "armed");
    assert!(close_hot(&mut w, t).unwrap().destroyed());
    assert_eq!(qs.homed(0), 0, "out of its hart's queue");
    assert_eq!(qs.next_hard(0), None);
    assert_eq!(
        w.reg.reg.timers.live(),
        0,
        "its room in the queues given back"
    );
    qs.audit().unwrap();
}

#[test]
fn a_channel_end_with_queued_handles_goes_to_the_full_path() {
    let mut w = world();
    let (a, b) = hot_channel(&mut w).unwrap();
    let e = hot_event(&mut w).unwrap();
    let (bo, eo) = (obj(&w, b), obj(&w, e));
    channel_write_in(&mut w.reg.cx(), &mut w.t, a, b"h", &[e], &mut w.jobs).unwrap();
    let mut ans = Answer::new();
    let c = {
        let mut v = view(&w.reg.reg, &mut ans);
        {
            let mut c = hot::Closed::default();
            hot::close(&mut v, &mut w.t, b, &mut c).map(|()| c)
        }
        .unwrap()
    };
    assert!(!c.destroyed(), "not destroyed here");
    assert_eq!(w.t.get(b), Err(Status::BadHandle), "the handle is gone");
    assert!(
        w.reg.cx().is_alive(bo),
        "the end lives until the full path releases it"
    );
    assert_eq!(
        ans.release().try_to_vec().unwrap(),
        vec![bo],
        "its reference is the full path's"
    );
    assert!(ans.needs_full_after());
    // (the full path: the reference released, the message and its handle with it)
    for &o in ans.release().iter() {
        w.reg.cx().release(o);
    }
    assert!(!w.reg.cx().is_alive(bo));
    assert!(
        !w.reg.cx().is_alive(eo),
        "the queued event went with its message"
    );
    // a survivor watched for its peer's close (KSC4) makes the close the full path's too
    let (x, y) = hot_channel(&mut w).unwrap();
    channel_watch_peer_close(&mut w.reg.cx(), &w.t, y, kcore::object::CLOSE_JOB_EXC, 1).unwrap();
    let mut ans = Answer::new();
    let c = {
        let mut v = view(&w.reg.reg, &mut ans);
        {
            let mut c = hot::Closed::default();
            hot::close(&mut v, &mut w.t, x, &mut c).map(|()| c)
        }
        .unwrap()
    };
    assert!(!c.destroyed());
    assert_eq!(ans.release().len(), 1);
    for &o in ans.release().iter() {
        w.reg.cx().release(o);
    }
    assert_eq!(
        w.reg
            .cx()
            .shared()
            .dead_peers_take(kcore::object::CLOSE_JOB_EXC),
        1,
        "the full path counted the watched close"
    );
}

#[test]
fn refusals_change_nothing() {
    let mut w = world();
    // a full table
    // (a first channel in a table with room, so the store has the slots of one: the host's store grows a slot at a time)
    let (x, y) = hot_channel(&mut w).unwrap();
    close_hot(&mut w, x).unwrap();
    close_hot(&mut w, y).unwrap();
    w.t = HandleTable::new(1);
    let (live, use0, chunks) = (
        w.reg.cx().live(),
        usage(&w),
        w.reg.cx().shared().cells().chunks(),
    );
    assert_eq!(
        hot_channel(&mut w).err(),
        Some(HotError::Full(Full::Refused))
    );
    assert_eq!((w.reg.cx().live(), usage(&w)), (live, use0));
    assert_eq!(w.t.len(), 0);
    // the slots the room took went back: the next creation reuses them, the store did not grow again
    let e = hot_event(&mut w).unwrap();
    assert_eq!(
        w.reg.cx().shared().cells().chunks(),
        chunks,
        "the store did not grow: the refused creation's slots went back"
    );
    assert!(close_hot(&mut w, e).unwrap().destroyed());
    // a job's quota: the objects limit
    w.t = HandleTable::new(64);
    let mut l = Limits::UNLIMITED;
    l.objects = 1;
    let small = w.jobs.create(JobId::ROOT, l).unwrap();
    let p = w.jobs.admit(small, abi::deny::CHANNEL).unwrap();
    let (live, root) = (
        w.reg.cx().live(),
        w.jobs.usage(JobId::ROOT).unwrap().get(Resource::Objects),
    );
    {
        let mut room = CreateRoom::channel(w.reg.shared()).unwrap();
        let mut ans = Answer::new();
        let mut v = view(&w.reg.reg, &mut ans);
        assert_eq!(
            hot::channel_create(&mut v, &mut w.t, &mut room, p, &mut w.jobs).err(),
            Some(HotError::Full(Full::Refused))
        );
    }
    assert_eq!(w.reg.cx().live(), live);
    assert_eq!(w.jobs.usage(small).unwrap().get(Resource::Objects), 0);
    assert_eq!(
        w.jobs.usage(JobId::ROOT).unwrap().get(Resource::Objects),
        root
    );
    assert_eq!(w.t.len(), 0);
    // the policy: a job that denies channels
    let denying = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let pd = w.jobs.admit(denying, abi::deny::CHANNEL).unwrap();
    let mut dl = Limits::UNLIMITED;
    dl.deny = abi::deny::CHANNEL;
    w.jobs.set_limits(denying, dl).unwrap();
    {
        let mut room = CreateRoom::channel(w.reg.shared()).unwrap();
        let mut ans = Answer::new();
        let mut v = view(&w.reg.reg, &mut ans);
        assert_eq!(
            hot::channel_create(&mut v, &mut w.t, &mut room, pd, &mut w.jobs).err(),
            Some(HotError::Full(Full::Refused))
        );
    }
    assert_eq!(w.reg.cx().live(), live);
    // a destruction of the full path's credits at once (LGS3: no credit is owed), so the next hot creation is admitted
    let e = hot_event(&mut w).unwrap();
    w.t.close(&mut w.reg.cx(), e).unwrap();
    assert_eq!(
        usage(&w).0,
        0,
        "the full path's destruction credited at once"
    );
    let e = hot_event(&mut w).unwrap();
    w.t.close(&mut w.reg.cx(), e).unwrap();
    // a registry with no ledger bound: a hot charged creation is the full path's, which binds it
    {
        let fresh = kcore::ipc::KOwned::new();
        let mut t = HandleTable::new(kcore::handle::MAX_SLOTS);
        let p = payer(&w, abi::deny::EVENT);
        let mut room = CreateRoom::one(fresh.reg.shared()).unwrap();
        let mut ans = Answer::new();
        let mut v = view(&fresh.reg, &mut ans);
        assert_eq!(
            hot::event_create(&mut v, &mut t, &mut room, p, &mut w.jobs).err(),
            Some(HotError::Full(Full::Unbound))
        );
    }
    assert_eq!(usage(&w).0, 0);
    w.t = HandleTable::new(kcore::handle::MAX_SLOTS);
    // the cap is exact (ORG2: no slack, no lists' room to wait for): hot creations stop at the cap and a close makes room again
    let cap = w.reg.cx().live() + 3;
    w.reg.cx().set_object_cap(cap);
    let mut made = Vec::new();
    let refused = loop {
        match hot_event(&mut w) {
            Ok(h) => made.push(h),
            Err(e) => break e,
        }
        assert!(made.len() < 10_000);
    };
    assert_eq!(refused, HotError::Full(Full::Refused));
    assert_eq!(made.len(), 3);
    assert_eq!(w.reg.cx().live(), cap, "admitted exactly up to the cap");
    close_hot(&mut w, made.pop().unwrap()).unwrap();
    made.push(hot_event(&mut w).unwrap());
    for h in made {
        close_hot(&mut w, h).unwrap();
    }
    assert_eq!(w.reg.cx().live(), 0);
    assert_eq!(usage(&w).0, 0);
}

/// KSC6's live trigger (kept as the `fault-collect-live-trigger` control of OSP6): a hot creation past the threshold of live objects goes to the full path.
#[cfg(feature = "fault-collect-live-trigger")]
#[test]
fn a_creation_past_the_collectors_threshold_goes_to_the_full_path() {
    let mut w = world();
    let pe = payer(&w, abi::deny::EVENT);
    // (the full path's creations: the lists grow with them, and nothing asks for a pass here)
    let mut made = Vec::new();
    while w.reg.live() < 256 {
        made.push(
            event_create_in(&mut w.reg.cx(), &mut w.t, &mut Quota::new(&mut w.jobs, pe)).unwrap(),
        );
    }
    let live = w.reg.live();
    assert_eq!(
        hot_event(&mut w).err(),
        Some(HotError::Full(Full::Collect)),
        "the threshold trigger would fire"
    );
    assert_eq!(w.reg.live(), live);
    // once a pass is asked for (the full path's creation past the threshold asks), the threshold asks nothing more (until the overdue mark)
    made.push(
        event_create_in(&mut w.reg.cx(), &mut w.t, &mut Quota::new(&mut w.jobs, pe)).unwrap(),
    );
    assert!(w.reg.reg.collect_due());
    made.push(hot_event(&mut w).unwrap());
    for h in made {
        close_hot(&mut w, h).unwrap();
    }
}

/// OSP6: the trigger counts the objects in flight, not the live ones: past any number of live objects a hot creation stays hot and no pass is asked for.
#[cfg(not(feature = "fault-collect-live-trigger"))]
#[test]
fn live_objects_alone_ask_for_no_pass() {
    let mut w = world();
    let pe = payer(&w, abi::deny::EVENT);
    let mut made = Vec::new();
    while w.reg.cx().live() < 600 {
        made.push(
            event_create_in(&mut w.reg.cx(), &mut w.t, &mut Quota::new(&mut w.jobs, pe)).unwrap(),
        );
    }
    assert!(w.reg.cx().live() > 2 * w.reg.cx().threshold());
    made.push(hot_event(&mut w).unwrap());
    assert!(!w.reg.cx().collect_due(), "live objects asked for a pass");
    for h in made {
        close_hot(&mut w, h).unwrap();
    }
}

/// OD343: an object that holds its own koid (a process object's id is its koid) is built from the koid its creation took, so a lock-free
/// creation on another hart between a read of the counter and the creation cannot give it a koid that is not its own. The other hart's
/// creation is made inside `make`, the widest window there is; the boot found it as `a process id is its object's koid` after LGS3.
#[test]
fn an_object_built_from_its_koid_keeps_it_beside_a_lock_free_creation() {
    let mut w = world();
    let shared = w.reg.cx().shared().clone();
    let mut given = None;
    let mut other = None;
    let mut tickets = kcore::object::SlotTickets::new();
    w.reg.cx().reserve_for(&mut tickets, 1).unwrap();
    let obj = w.reg.cx().create_charged_with(
        &mut tickets,
        |koid| {
            given = Some(koid);
            other = Some(
                shared
                    .create(KObj::Vmo(kcore::aspace::VmoRef { id: 1, uid: 1 }, 0), None)
                    .unwrap(),
            );
            KObj::Vmo(
                kcore::aspace::VmoRef {
                    id: koid,
                    uid: koid,
                },
                0,
            )
        },
        None,
    );
    let (given, other) = (given.unwrap(), other.unwrap());
    assert_eq!(w.reg.cx().koid(obj), Some(given));
    assert_ne!(w.reg.cx().koid(other), Some(given));
    // (and the process object's id is its koid, by the same construction: a sanity check of the caller, which has no window to interleave a
    // creation in; the race itself is pinned on `create_charged_with` above)
    let mut jobs = w.jobs.clone();
    let (_, pobj, pid) = process_object_create_own_in(
        &mut w.reg.cx(),
        &mut w.t,
        false,
        &mut Quota::uncharged(&mut jobs),
    )
    .unwrap();
    assert_eq!(w.reg.cx().koid(pobj), Some(pid));
}

/// IPK4 (OD443 (2)): the hot last close frees a small port inline, and leaves a port with more slots than `INLINE_PORT_SLOTS` (128) to the full path, whose dying
/// list frees it in slices (a close with no preemption point must not free a million packets).
#[test]
fn a_big_ports_last_close_is_left_to_the_full_path() {
    let mut w = world();
    let small = kcore::ipc::port_create(&mut w.reg.cx(), &mut w.t).unwrap();
    for k in 0..100u64 {
        kcore::ipc::port_queue(&mut w.reg.cx(), &w.t, small, k, [0; 32]).unwrap();
    }
    let big = kcore::ipc::port_create(&mut w.reg.cx(), &mut w.t).unwrap();
    for k in 0..300u64 {
        kcore::ipc::port_queue(&mut w.reg.cx(), &w.t, big, k, [0; 32]).unwrap();
    }
    let s0 = w.reg.cx().slices_paid();
    close_hot(&mut w, small).unwrap();
    assert_eq!(
        w.reg.cx().slices_paid(),
        s0,
        "a small port is destroyed by the hot close, no slice paid"
    );
    close_hot(&mut w, big).unwrap();
    // (the full path frees the port in steps of at most RELEASE_UNITS: 300 slots take at least one slice)
    assert!(
        w.reg.cx().slices_paid() > s0,
        "a port of 300 slots is left to the full path's slices"
    );
    let mut steps = 0;
    while !w.reg.cx().release_step(kcore::object::RELEASE_UNITS) {
        steps += 1;
        assert!(steps < 100);
    }
    assert_eq!(w.reg.cx().live(), 0);
}
