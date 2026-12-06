//! OSP4 review of part 1: the shapes that must hold once `OBJ0` goes, on the host.
//!
//! - Finding 1: an object's list of the port bindings that name it, and the cascade's scratch, are kept in blocks of at most `BLOCK_BYTES` (OD227 point 7)
//!   however many bindings name the object; a removal leaves the rest in order.
//! - Finding 5: a read's commit finds its message by its serial in the take that removes it, so a take of the same message by another read between the
//!   look and the commit is seen (`Moved`) and the handles the first read put in its table go back.
//! - Finding 4: a registration that finds its predicate already true under the list's lock is not made (the caller does not sleep).

use abi::rights::Rights;
use abi::signals;
use kcore::chunkvec::BLOCK_BYTES;
use kcore::handle::HandleTable;
use kcore::ipc::*;
use kcore::job::Jobs;
use kcore::observe::{ObsKind, Via};

#[test]
fn bindings_of_one_object_stay_in_blocks_of_the_stated_order() {
    let mut reg = Kobjs::new();
    reg.obs_enable().unwrap();
    let mut t = HandleTable::new(4096);
    let event = event_create(&mut reg, &mut t).unwrap();
    let obj = t.get(event).unwrap().obj;
    // (a list of (port, slot) pairs past 64 KiB as one vector: 24 bytes an entry)
    let want = BLOCK_BYTES / 24 + 1000;
    let per_port = 512usize;
    let mut ports = Vec::new();
    let mut made = 0usize;
    while made < want {
        let port = port_create(&mut reg, &mut t).unwrap();
        for k in 0..per_port {
            port_bind(
                &mut reg,
                &t,
                port,
                event,
                u64::from(signals::USER_MASK),
                k as u64,
            )
            .unwrap();
            made += 1;
        }
        ports.push(port);
    }
    assert_eq!(reg.watch_count(obj) as usize, made);
    assert!(
        reg.bound_largest_block(obj) <= BLOCK_BYTES,
        "the object's bindings hold a block of {} bytes",
        reg.bound_largest_block(obj)
    );
    // a touch tells every binding through the cascade's scratch: it too is in blocks
    event_signal(&mut reg, &t, event, 0, 1 << 24).unwrap();
    assert!(
        reg.casc_largest_block() <= BLOCK_BYTES,
        "the cascade's scratch holds a block of {} bytes",
        reg.casc_largest_block()
    );
    assert_eq!(reg.bound_short_inserts(), 0);
    audit_bound_index(&reg).unwrap();
    // removals (one port's bindings, from the middle of the order) leave the others whole and in order
    let mid = ports[ports.len() / 2];
    for k in 0..per_port {
        port_unbind(&mut reg, &t, mid, k as u64).unwrap();
    }
    assert_eq!(reg.watch_count(obj) as usize, made - per_port);
    audit_bound_index(&reg).unwrap();
    let mut n = 0usize;
    let mut after = None;
    while let Some(b) = reg.bound_next(obj, after) {
        if let Some(a) = after {
            assert!(a < b, "the list is in order");
        }
        after = Some(b);
        n += 1;
    }
    assert_eq!(n, made - per_port);
}

#[test]
fn a_commit_after_another_read_took_the_message_is_moved_and_gives_its_handles_back() {
    let mut reg = Kobjs::new();
    reg.obs_enable().unwrap();
    let mut t = HandleTable::new(64);
    let mut jobs = Jobs::new();
    let (a, b) = channel_create(&mut reg, &mut t).unwrap();
    let ev = event_create(&mut reg, &mut t).unwrap();
    channel_write(&mut reg, &mut t, a, b"one", &[ev]).unwrap();
    channel_write(&mut reg, &mut t, a, b"two", &[]).unwrap();
    let live_before = t.len();
    // the first read's look
    let (claim, bytes, handles) = channel_claim(&reg, &t, b, None, 64, 4).unwrap();
    assert_eq!((bytes, handles), (3, 1));
    // another read takes the same message between the look and the commit (the claim and commit of a second reader)
    let (other, _, _) = channel_claim(&reg, &t, b, None, 64, 4).unwrap();
    let got = channel_commit(&mut reg, &mut t, b, &other, &mut jobs, |_, _| Ok(())).unwrap();
    assert_eq!(got.data, b"one");
    assert_eq!(got.handles.len(), 1);
    let live_after_other = t.len();
    // the first read's commit finds its message gone by its serial: Moved, and nothing of its own stays in the table
    let r = channel_commit(&mut reg, &mut t, b, &claim, &mut jobs, |_, _| Ok(()));
    assert_eq!(r.unwrap_err(), CommitError::Moved);
    assert_eq!(t.len(), live_after_other, "the moved commit left no handle");
    assert_eq!(
        live_after_other,
        live_before + 1,
        "the other read's handle is in the table"
    );
    // the next message is still there, whole, for the next read
    let next = channel_read(&mut reg, &mut t, b, 64, 4).unwrap();
    assert_eq!(next.data, b"two");
    audit_bound_index(&reg).unwrap();
    reg.obs_audit().unwrap();
}

#[test]
fn a_registration_whose_predicate_already_holds_is_not_made() {
    let mut reg = Kobjs::new();
    reg.obs_enable().unwrap();
    let mut t = HandleTable::new(64);
    let ev = event_create(&mut reg, &mut t).unwrap();
    let obj = t.get(ev).unwrap().obj;
    reg.obs_admit(1).unwrap();
    let via = Via {
        table: t.id(),
        handle: ev.0,
    };
    let bit = 1u32 << 24;
    // the signal goes up between the caller's look and its registration: the registration sees it under the list's lock
    event_signal(&mut reg, &t, ev, 0, bit).unwrap();
    assert_eq!(
        reg.obs_register(1, obj, ObsKind::Mask(bit), via),
        Ok(false),
        "the predicate holds: no registration, no sleep"
    );
    assert!(reg.obs_registration(1).is_none());
    // a predicate that does not hold registers, and the change wakes it
    assert_eq!(
        reg.obs_register(1, obj, ObsKind::Mask(1 << 25), via),
        Ok(true)
    );
    event_signal(&mut reg, &t, ev, 0, 1 << 25).unwrap();
    let n = reg.take_notify();
    assert_eq!(n.threads.to_vec(), vec![1]);
    reg.recycle_notify(n);
    let _ = Rights::NONE;
}
