//! HR1 (INVARIANTS C3b): what a read that copies with no lock held has claimed when its copy starts. For a read that copies first and commits after (the held channel read, the socket read), a writer waiting on the end is claimed
//! at the **commit**, after the copy. A **port's** waiter can be claimed at the **take**: the take changes the end's word, a port bound to the end is told, and
//! its rule wakes a waiter it owed one (a woken waiter that has left and not polled yet). The copy has preemption points, so the kernel makes what the take
//! collected first (`kernel/src/user/hot.rs` `wake_before_copy`).

use abi::signals;
use abi::Handle;
use kcore::handle::HandleTable;
use kcore::ipc::*;
use kcore::job::Jobs;
use kcore::observe::{Answer, ObsKind, Via, View};

fn waiter(reg: &mut KOwned, t: &HandleTable, h: Handle, sig: u32) {
    let obj = t.get(h).unwrap().obj;
    let via = Via {
        table: t.id(),
        handle: h.0,
    };
    let mut cx = reg.cx();
    cx.obs_admit(7).unwrap();
    assert!(
        cx.obs_register(7, obj, ObsKind::Mask(sig), via).unwrap(),
        "the writer waits"
    );
}

/// A channel with `a`'s writes filling `b`'s queue, and a writer waiting for room.
fn full_channel() -> (KOwned, HandleTable, Jobs, Handle, Handle) {
    let mut reg = KOwned::new();
    reg.reg.set_obs_capacity(64).unwrap();
    let mut t = HandleTable::new(kcore::handle::MAX_SLOTS);
    let mut jobs = Jobs::new();
    let (a, b) =
        channel_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    let msg = vec![1u8; 30_000];
    while channel_write_in(&mut reg.cx(), &mut t, a, &msg, &[], &mut jobs).is_ok() {}
    while channel_write_in(&mut reg.cx(), &mut t, a, &[1], &[], &mut jobs).is_ok() {}
    reg.cx().drop_wakes();
    waiter(&mut reg, &t, a, signals::WRITABLE);
    (reg, t, jobs, a, b)
}

#[test]
fn a_held_channel_read_claims_the_writer_s_wake_at_its_commit() {
    let (reg, t, mut jobs, _a, b) = full_channel();
    let mut ans = Answer::new();
    ans.fit().unwrap();
    let mut v = View::new(reg.reg.shared(), &reg.reg.timers, &mut ans);
    let mut reads = 0;
    let (mut at_take, mut at_commit) = (false, false);
    while !at_take && !at_commit {
        let held =
            kcore::ipc::hot::read_begin(&mut v, &t, b, None, (65_536, 0), usize::MAX).unwrap();
        at_take = v.answer().has_wakes();
        held.commit(&mut v, &mut jobs, &mut |_| {});
        at_commit = v.answer().has_wakes();
        reads += 1;
    }
    assert!(
        !at_take && at_commit,
        "read {reads}: claimed at the take: {at_take}, at the commit: {at_commit}"
    );
}

#[test]
fn a_socket_read_claims_the_writer_s_wake_at_its_commit() {
    let mut reg = KOwned::new();
    reg.reg.set_obs_capacity(64).unwrap();
    let mut t = HandleTable::new(kcore::handle::MAX_SLOTS);
    let mut jobs = Jobs::new();
    let (a, b) = socket_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    let bytes = vec![1u8; 65_536];
    while socket_write_in(&mut reg.cx(), &t, a, &bytes, 0, &mut jobs).is_ok() {}
    reg.cx().drop_wakes();
    waiter(&mut reg, &t, a, signals::WRITABLE);
    let mut ans = Answer::new();
    ans.fit().unwrap();
    let mut v = View::new(reg.reg.shared(), &reg.reg.timers, &mut ans);
    let mut claimed = false;
    kcore::ipc::hot::socket_read(&mut v, &t, b, 65_536, &mut jobs, |v, _| {
        claimed = v.answer().has_wakes();
        Ok(())
    })
    .unwrap();
    assert!(!claimed, "the take claimed a wake");
    assert!(v.answer().has_wakes(), "the commit claims the writer's");
}

/// An unlimited port with two waiters, woken once for a ready event and the woken one gone with no poll yet (so a second is owed), and the read end bound
/// to it: whether the take of a read of that end has a wake on the answer.
fn take_claims_a_ports_waiter(sock: bool) -> bool {
    let mut reg = KOwned::new();
    reg.reg.set_obs_capacity(64).unwrap();
    let mut t = HandleTable::new(kcore::handle::MAX_SLOTS);
    let mut jobs = Jobs::new();
    let (a, b) = if sock {
        socket_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap()
    } else {
        channel_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap()
    };
    let port = port_create(&mut reg.cx(), &mut t).unwrap();
    let ev = event_create(&mut reg.cx(), &mut t).unwrap();
    let bit = 1u32 << 24;
    port_bind_in(&mut reg.cx(), &t, port, ev, bit as u64, 1, &mut jobs).unwrap();
    let closed = signals::PEER_CLOSED as u64;
    port_bind_in(&mut reg.cx(), &t, port, b, closed, 2, &mut jobs).unwrap();
    let po = t.get(port).unwrap().obj;
    let mut recs = Vec::new();
    for th in 1..=2u64 {
        reg.cx().obs_admit(th).unwrap();
        let r = reg.reg.obs_rec_of(th).unwrap();
        recs.push(r);
        assert!(reg
            .cx()
            .view()
            .port_waiter_register(r, po, Via::NONE, || 10)
            .unwrap());
    }
    let msg = vec![7u8; 30_000];
    if sock {
        socket_write_in(&mut reg.cx(), &t, a, &msg, 0, &mut jobs).unwrap();
    } else {
        channel_write_in(&mut reg.cx(), &mut t, a, &msg, &[], &mut jobs).unwrap();
    }
    reg.cx().drop_wakes();
    object_signal(&mut reg.cx(), &t, ev, 0, bit).unwrap();
    reg.cx().drop_wakes();
    let assoc = kcore::portwait::Assoc::new();
    let left = recs
        .iter()
        .filter(|&&r| {
            !reg.reg.shared().port_waiting(r) && reg.cx().view().port_waiter_leave(r, &assoc)
        })
        .count();
    assert_eq!(left, 1, "one waiter was woken, and has left");
    let mut ans = Answer::new();
    ans.fit().unwrap();
    let mut v = View::new(reg.reg.shared(), &reg.reg.timers, &mut ans);
    let mut at_take = false;
    if sock {
        kcore::ipc::hot::socket_read(&mut v, &t, b, 65_536, &mut jobs, |v, _| {
            at_take = v.answer().has_wakes();
            Ok(())
        })
        .unwrap();
    } else {
        let held = kcore::ipc::hot::read_begin(&mut v, &t, b, None, (65_536, 0), usize::MAX);
        let held = held.unwrap();
        at_take = v.answer().has_wakes();
        held.commit(&mut v, &mut jobs, &mut |_| {});
    }
    at_take
}

#[test]
fn a_held_channel_read_s_take_can_claim_a_port_s_waiter() {
    assert!(take_claims_a_ports_waiter(false));
}

#[test]
fn a_socket_read_s_take_can_claim_a_port_s_waiter() {
    assert!(take_claims_a_ports_waiter(true));
}
