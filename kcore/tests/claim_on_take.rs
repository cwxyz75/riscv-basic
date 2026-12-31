//! HR1 (INVARIANTS C3b): where a read that copies with no lock held claims the wake of a writer waiting for room: at its **commit**, after the copy, not
//! at its take. So the copy's preemption points (`kernel/src/user/hot.rs`) have no writer's wake owed; the kernel makes any wake a take did collect first
//! all the same (`wake_before_copy`).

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
