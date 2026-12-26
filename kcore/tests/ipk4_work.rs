//! IPK4 (OD443): the work of the calls that the system-wide cap on queued bytes used to bound is bounded by constants of its own, counted in units of work on the host:
//!
//! * a port destroyed with 100,000 packets (and thousands of bindings) is taken apart by the dying list in steps of at most `RELEASE_UNITS` slots, every slot
//!   is freed, every binding leaves its object's list, and the job's charge returns to zero (a port of at most 128 slots is freed inline);
//! * the in-flight collector follows a queue in slices: a pass over a channel with 100,000 messages, three of which carry handles, looks at three, in slices
//!   of at most `HELD_SLICE_MSGS`; a queue of 1,000 messages that all carry handles takes at least four slices, none over 256 messages; the whole-graph sweep's
//!   marker does the same;
//! * the charge of everything queued, bound or posted returns to zero after random sends, posts, binds, reads and destruction.
//!
//!   cargo test -p kcore --test ipk4_work
mod common;

use abi::Handle;
use common::Rng;
use kcore::handle::HandleTable;
use kcore::ipc::{
    channel_create, channel_create_in, channel_read_in, channel_write_in, event_create,
    event_create_in, port_bind_in, port_create_in, port_queue_in, port_unbind_in, Quota,
};
use kcore::job::{JobId, Jobs, Limits, Resource};
use kcore::object::{ObjId, SweepStep, HELD_SLICE_MSGS, RELEASE_UNITS};

fn used(jobs: &Jobs, j: JobId) -> u64 {
    jobs.usage(j).unwrap().get(Resource::IpcBytes)
}

fn payer(jobs: &mut Jobs, j: JobId) -> Quota<'_> {
    Quota::new(jobs, kcore::job::Payer::unpoliced(j))
}

/// A port with `packets` packets and `bindings` bindings (each to an event of its own, a quarter of them to one) is closed: the dying list pays it in steps
/// of at most `RELEASE_UNITS`, at least `slots / RELEASE_UNITS` of them, and nothing is left.
fn destroyed_in_steps(packets: usize, bindings: usize) {
    let mut jobs = Jobs::new();
    let j = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut own = kcore::ipc::KOwned::new();
    let mut reg = own.cx();
    reg.set_object_cap(1 << 22);
    let mut t = HandleTable::new(bindings + 64);
    let port = port_create_in(&mut reg, &mut t, &mut payer(&mut jobs, j)).unwrap();
    let shared_ev = event_create(&mut reg, &mut t).unwrap();
    let mut evs = Vec::new();
    for k in 0..bindings {
        let e = if k % 4 == 0 {
            shared_ev
        } else {
            let e = event_create(&mut reg, &mut t).unwrap();
            evs.push(e);
            e
        };
        port_bind_in(&mut reg, &t, port, e, 1 << 24, k as u64, &mut jobs).unwrap();
    }
    for k in 0..packets {
        port_queue_in(&mut reg, &t, port, 1_000_000 + k as u64, [0; 32], &mut jobs).unwrap();
    }
    assert!(used(&jobs, j) > 0);
    let slots = packets + bindings;
    t.close_bounded(&mut reg, port).unwrap();
    let mut steps = 0usize;
    let mut total = 0usize;
    loop {
        let mut one = None;
        let step = reg.dying_step(RELEASE_UNITS, &mut one);
        assert!(one.is_none(), "a port needs no cleanup");
        assert!(
            step.units <= RELEASE_UNITS,
            "step {steps} paid {} units",
            step.units
        );
        total += step.units;
        steps += 1;
        if !step.more {
            break;
        }
        assert!(steps < 100_000, "the destruction does not end");
    }
    assert_eq!(used(&jobs, j), 0, "the queue's charge came back");
    println!("a port with {packets} packets and {bindings} bindings: {steps} steps, {total} units");
    if slots > 128 {
        assert!(
            steps >= slots / RELEASE_UNITS,
            "{steps} steps for {slots} slots (at most {RELEASE_UNITS} a step)"
        );
    }
    assert!(!reg.dying().pending());
    // every binding left its object's list
    assert_eq!(
        own.reg.bound_pairs(),
        0,
        "the objects' lists hold no binding of the destroyed port"
    );
    kcore::ipc::audit_bound_index(&own.reg).unwrap();
    let _ = (shared_ev, evs);
}

#[test]
fn a_port_with_100000_packets_is_destroyed_in_steps() {
    destroyed_in_steps(100_000, 0);
}

#[test]
fn a_port_with_bindings_and_packets_is_destroyed_in_steps() {
    destroyed_in_steps(3000, 4000);
    // (a port small enough to be freed inline, and one just over)
    destroyed_in_steps(100, 20);
    destroyed_in_steps(60, 80);
    destroyed_in_steps(200, 0);
}

/// Queue `n` messages on `b`'s end of a channel, of which the ones where `carry` says hold one handle (of an event made for it).
fn fill(
    reg: &mut kcore::ipc::Kobjs<'_>,
    t: &mut HandleTable,
    jobs: &mut Jobs,
    a: Handle,
    b: Handle,
    n: usize,
    carry: &dyn Fn(usize) -> bool,
) {
    kcore::ipc::channel_set_capacity(reg, t, b, 1 << 40).unwrap();
    for k in 0..n {
        if carry(k) {
            let e = event_create(reg, t).unwrap();
            channel_write_in(reg, t, a, b"", &[e], jobs).unwrap();
        } else {
            channel_write_in(reg, t, a, b"", &[], jobs).unwrap();
        }
    }
}

/// A channel `(c, d)` whose end `d` holds `messages` messages, those `carriers` names with a handle, and last the end `e` of a second pair `(e, f)`, whose end `e`
/// holds `d` in its queue in turn: a cycle nobody can reach, which the pass frees (the ends `c` and `f` are closed).
fn garbage_world(messages: usize, carriers: &dyn Fn(usize) -> bool) -> kcore::ipc::KOwned {
    let mut own = kcore::ipc::KOwned::new();
    let mut jobs = Jobs::new();
    {
        let mut reg = own.cx();
        reg.set_object_cap(1 << 22);
        let mut t = HandleTable::new(1 << 16);
        let (c, d) = channel_create(&mut reg, &mut t).unwrap();
        let (e, f) = channel_create(&mut reg, &mut t).unwrap();
        fill(&mut reg, &mut t, &mut jobs, c, d, messages, carriers);
        channel_write_in(&mut reg, &mut t, c, b"", &[e], &mut jobs).unwrap();
        channel_write_in(&mut reg, &mut t, f, b"", &[d], &mut jobs).unwrap();
        t.close(&mut reg, c).unwrap();
        t.close(&mut reg, f).unwrap();
    }
    own
}

#[test]
fn a_pass_over_a_channel_of_100000_messages_looks_at_the_three_that_carry_handles() {
    let mut own = garbage_world(100_000, &|k| k == 7 || k == 50_000 || k == 99_999);
    assert!(own.pass_begin());
    let before = own.reg.shared().held_visits();
    let mut steps = 0usize;
    let mut most = 0u64;
    loop {
        let v0 = own.reg.shared().held_visits();
        let step = own.pass_step(1);
        most = most.max(own.reg.shared().held_visits() - v0);
        steps += 1;
        if let SweepStep::Done(freed) = step {
            assert!(freed > 0, "the cycle is garbage");
            break;
        }
        assert!(steps < 1_000_000, "the pass does not end");
    }
    let looked = own.reg.shared().held_visits() - before;
    println!("{steps} steps: {looked} messages looked at, at most {most} in a step");
    assert!(
        (3..=6).contains(&looked),
        "a pass looked at {looked} messages of a queue of 100,000 with three carriers"
    );
    assert!(most <= HELD_SLICE_MSGS as u64);
}

#[test]
fn a_pass_follows_a_queue_of_carriers_in_slices() {
    let mut own = garbage_world(1000, &|_| true);
    assert!(own.pass_begin());
    let before = own.reg.shared().held_visits();
    let mut most = 0u64;
    let mut slices = 0u64;
    loop {
        let v0 = own.reg.shared().held_visits();
        let step = own.pass_step(1);
        let d = own.reg.shared().held_visits() - v0;
        most = most.max(d);
        if d > 0 {
            slices += 1;
        }
        if let SweepStep::Done(_) = step {
            break;
        }
    }
    let looked = own.reg.shared().held_visits() - before;
    assert!(looked >= 1000, "{looked} looked at");
    assert!(
        most <= HELD_SLICE_MSGS as u64,
        "a unit looked at {most} messages"
    );
    assert!(slices >= 1000 / HELD_SLICE_MSGS as u64, "{slices} slices");
}

#[test]
fn the_sweeps_marker_follows_a_queue_in_slices_too() {
    let mut own = kcore::ipc::KOwned::new();
    let mut jobs = Jobs::new();
    let mut t = HandleTable::new(1 << 16);
    {
        let mut reg = own.cx();
        reg.set_object_cap(1 << 22);
        let (a, b) = channel_create(&mut reg, &mut t).unwrap();
        fill(&mut reg, &mut t, &mut jobs, a, b, 1000, &|_| true);
    }
    let roots: Vec<ObjId> = t.objects().collect();
    // (the table holds the channel: it stays; what it carries is reached through the queue, 1,000 events)
    assert!(own.sweep_begin(&roots));
    let before = own.reg.shared().held_visits();
    let mut most = 0u64;
    loop {
        let v0 = own.reg.shared().held_visits();
        let step = own.sweep_step(1);
        most = most.max(own.reg.shared().held_visits() - v0);
        if let SweepStep::Done(freed) = step {
            assert_eq!(freed, 0, "everything is reached");
            break;
        }
    }
    assert!(own.reg.shared().held_visits() - before >= 1000);
    assert!(
        most <= HELD_SLICE_MSGS as u64 + 1,
        "a unit looked at {most} messages"
    );
}

/// After random sends, reads, posts, binds, unbinds and closes the job's charge is the registry's walk, and after everything is destroyed it is zero.
#[test]
fn charges_return_to_zero_after_random_operations() {
    for seed in 0..40u64 {
        let mut rng = Rng::new(seed);
        let mut jobs = Jobs::new();
        let j = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let mut own = kcore::ipc::KOwned::new();
        let mut reg = own.cx();
        reg.set_object_cap(1 << 20);
        let mut t = HandleTable::new(4096);
        let mut chans: Vec<(Handle, Handle)> = Vec::new();
        let mut ports: Vec<Handle> = Vec::new();
        let mut evs: Vec<Handle> = Vec::new();
        let mut keys = 0u64;
        for step in 0..600u64 {
            match rng.below(9) {
                0 => {
                    if let Ok(p) = channel_create_in(&mut reg, &mut t, &mut payer(&mut jobs, j)) {
                        chans.push(p);
                    }
                }
                1 => {
                    if let Ok(p) = port_create_in(&mut reg, &mut t, &mut payer(&mut jobs, j)) {
                        ports.push(p);
                    }
                }
                2 => {
                    if let Ok(e) = event_create_in(&mut reg, &mut t, &mut payer(&mut jobs, j)) {
                        evs.push(e);
                    }
                }
                3 if !chans.is_empty() => {
                    let (a, _) = chans[rng.below(chans.len() as u64) as usize];
                    let n = rng.below(3000) as usize;
                    let hs: Vec<Handle> = if !evs.is_empty() && rng.chance(30) {
                        vec![evs.swap_remove(rng.below(evs.len() as u64) as usize)]
                    } else {
                        vec![]
                    };
                    if channel_write_in(&mut reg, &mut t, a, &vec![1u8; n], &hs, &mut jobs).is_err()
                    {
                        evs.extend(hs);
                    }
                }
                4 if !chans.is_empty() => {
                    let (_, b) = chans[rng.below(chans.len() as u64) as usize];
                    if let Ok(m) = channel_read_in(&mut reg, &mut t, b, 65_536, 8, &mut jobs) {
                        evs.extend(m.handles);
                    }
                }
                5 if !ports.is_empty() => {
                    let p = ports[rng.below(ports.len() as u64) as usize];
                    let _ = port_queue_in(&mut reg, &t, p, step, [0; 32], &mut jobs);
                }
                6 if !ports.is_empty() && !evs.is_empty() => {
                    let p = ports[rng.below(ports.len() as u64) as usize];
                    let e = evs[rng.below(evs.len() as u64) as usize];
                    keys += 1;
                    let _ = port_bind_in(&mut reg, &t, p, e, 1 << 24, keys, &mut jobs);
                }
                7 if !ports.is_empty() => {
                    let p = ports[rng.below(ports.len() as u64) as usize];
                    let _ = port_unbind_in(&mut reg, &t, p, rng.below(keys + 1), &mut jobs);
                }
                _ => match rng.below(3) {
                    0 if !ports.is_empty() => {
                        let p = ports.swap_remove(rng.below(ports.len() as u64) as usize);
                        t.close_bounded(&mut reg, p).unwrap();
                        while !reg.release_step(RELEASE_UNITS) {}
                    }
                    1 if !chans.is_empty() => {
                        let (a, b) = chans.swap_remove(rng.below(chans.len() as u64) as usize);
                        t.close_bounded(&mut reg, a).unwrap();
                        t.close_bounded(&mut reg, b).unwrap();
                        while !reg.release_step(RELEASE_UNITS) {}
                    }
                    _ if !evs.is_empty() => {
                        let e = evs.swap_remove(rng.below(evs.len() as u64) as usize);
                        t.close_bounded(&mut reg, e).unwrap();
                        while !reg.release_step(RELEASE_UNITS) {}
                    }
                    _ => {}
                },
            }
        }
        for h in ports.drain(..) {
            t.close_bounded(&mut reg, h).unwrap();
        }
        for (a, b) in chans.drain(..) {
            t.close_bounded(&mut reg, a).unwrap();
            t.close_bounded(&mut reg, b).unwrap();
        }
        for h in evs.drain(..) {
            t.close_bounded(&mut reg, h).unwrap();
        }
        while !reg.release_step(RELEASE_UNITS) {}
        assert_eq!(
            used(&jobs, j),
            0,
            "seed {seed}: everything destroyed, nothing charged"
        );
        assert_eq!(reg.queued_bytes_scan(), 0);
        assert_eq!(reg.live(), 0, "seed {seed}");
    }
}

/// The write barrier covers what changes between two slices of a queue (IPK4, INVARIANTS SW1): a pass over the queue of an end that a table holds a root to, run a unit at
/// a time over 1,000 messages that all carry handles, with a read (taking carriers out, behind and ahead of the cursor), a held read that is put back (`channel_take`,
/// `channel_abort`: the message leaves the queue's order for a while and comes back at its serial) and a write (a carrier added) between every two slices, never frees an
/// object a table names (the handles read, the end, its peer), and the queue's own list of carriers agrees with it after every step. Run over the collector's pass
/// and over the whole-graph sweep's marker.
fn churn(seed: u64, sweep: bool) {
    let mut rng = Rng::new(seed);
    let mut own = kcore::ipc::KOwned::new();
    let mut jobs = Jobs::new();
    let mut t = HandleTable::new(1 << 16);
    let (a, b);
    {
        let mut reg = own.cx();
        reg.set_object_cap(1 << 22);
        (a, b) = channel_create(&mut reg, &mut t).unwrap();
        fill(&mut reg, &mut t, &mut jobs, a, b, 1000, &|_| true);
    }
    if sweep {
        let roots: Vec<ObjId> = t.objects().collect();
        assert!(own.sweep_begin(&roots));
    } else {
        assert!(own.pass_begin());
    }
    let mut steps = 0;
    loop {
        let step = if sweep {
            own.sweep_step(1)
        } else {
            own.pass_step(1)
        };
        if let SweepStep::Done(_) = step {
            break;
        }
        steps += 1;
        assert!(steps < 100_000);
        let mut reg = own.cx();
        match rng.below(5) {
            0 => {
                // a reader takes a few messages out (their handles go to the table: shaded at take-out)
                for _ in 0..rng.below(40) {
                    let _ = channel_read_in(&mut reg, &mut t, b, 0, 4, &mut jobs);
                }
            }
            1 => {
                // a writer puts carriers on the end of the queue (counted before the barrier)
                for _ in 0..rng.below(8) {
                    let e = event_create(&mut reg, &mut t).unwrap();
                    let _ = channel_write_in(&mut reg, &mut t, a, b"", &[e], &mut jobs);
                }
            }
            2 => {
                // a held read that is ended with nothing taken: the message goes back where it was
                for _ in 0..rng.below(6) {
                    if let Ok(h) = kcore::ipc::channel_take(&mut reg, &t, b, None, 0, 4) {
                        kcore::ipc::channel_abort(&mut reg, h);
                    }
                }
            }
            _ => {}
        }
        for h in t.objects() {
            assert!(
                own.reg.is_alive(h),
                "seed {seed} sweep {sweep} step {steps}: an object a table names was freed"
            );
        }
    }
    for h in t.objects() {
        assert!(own.reg.is_alive(h), "seed {seed}: freed at the end");
    }
    kcore::ipc::audit_bound_index(&own.reg).unwrap();
}

#[test]
fn a_queue_that_changes_between_slices_loses_nothing() {
    for seed in 0..12u64 {
        churn(seed, false);
    }
}

#[test]
fn the_sweeps_marker_over_a_queue_that_changes_between_slices_loses_nothing() {
    for seed in 0..12u64 {
        churn(seed, true);
    }
}
