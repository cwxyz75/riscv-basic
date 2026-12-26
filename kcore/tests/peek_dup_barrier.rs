//! OQ2 review, SW1: the steps of `socket_dup_entry` (the reference, `socket_dup_take`, then `HandleTable::insert`) with the collector's pass ending between them. The entry a peek
//! copied out of a ring is no longer covered by the ring's count when another reader takes the record and closes its handle; a duplicate's reference must shade the object in the
//! same hold of its slot's lock, or a pass that gathered it dooms it before the insert's shade. Negative control `fault-socket-dup-plain-retain` must fail it.
use kcore::collect::Pass;
use kcore::dying::Dying;
use kcore::handle::HandleTable;
use kcore::ipc::*;
use kcore::object::{Cx, Reach, SweepStep};
use kcore::observe::Answer;
use kcore::timer::TimerSet;

#[test]
fn a_peek_duplicate_made_while_a_pass_frees_its_object() {
    let mut reg = KOwned::new();
    reg.cx().obs_enable().unwrap();
    let mut peeker = HandleTable::new(64);
    let mut other = HandleTable::new(64);
    // S: the socket the peeker reads; X: a socket end queued in its own ring, and in S's ring
    let (sa, sb) = socket_create_rights(&mut reg.cx(), &mut peeker).unwrap();
    let (xa, xb) = socket_create_rights(&mut reg.cx(), &mut other).unwrap();
    let x_dup = other
        .duplicate(&mut reg.cx(), xb, abi::rights::Rights::SAME)
        .unwrap();
    socket_write_rights(&mut reg.cx(), &mut other, xa, x_dup, b"s").unwrap(); // X in its own ring
                                                                              // (the other process holds S's writing end and a second handle to its reading end)
    let e = peeker.remove_for_transfer(&mut reg, sa).unwrap();
    let sa = other.insert(&mut reg, e.obj, e.rights).unwrap();
    let sb2 = {
        let en = peeker.get(sb).unwrap();
        assert!(reg.cx().retain(en.obj));
        other.insert(&mut reg, en.obj, en.rights).unwrap()
    };
    socket_write_rights(&mut reg.cx(), &mut other, sa, xb, b"r").unwrap(); // X in S's ring
    other.close(&mut reg.cx(), xa).unwrap();

    // the peeker's PEEK|RIGHTS: the entry copied out under the end's lock (step 1 of the call)
    let mut buf = [0u8; 8];
    let (_, rec) = socket_peek_rights(&mut reg.cx(), &peeker, sb, (8, None), &mut buf, &mut |_| {
        Ok(())
    })
    .unwrap();
    let e = rec.expect("the record's entry");

    // meanwhile the other process reads the record with RIGHTS and closes the handle: X is held by its own ring alone (garbage)
    let (_, hx) = socket_read_rights(&mut reg.cx(), &mut other, sb2, 8).unwrap();
    other.close(&mut reg.cx(), hx.unwrap()).unwrap();
    assert!(reg.cx().is_alive(e.obj));

    // the collector's pass gathers X as a candidate ...
    let shared = reg.shared().clone();
    let timers = TimerSet::new();
    let reach = Reach {
        shared: &shared,
        timers: &timers,
        ledger: None,
        bracket: None,
    };
    let mut dying = Dying::new();
    let mut ans = Answer::new();
    ans.fit(&shared).unwrap();
    let mut cx = Cx {
        reach: &reach,
        dying: &mut dying,
        ans: &mut ans,
    };
    let mut pass = Pass::new();
    assert!(pass.begin(&mut cx));
    while !pass.flooding() {
        assert!(matches!(pass.step(&mut cx, 1), SweepStep::More));
    }
    // ... the peeker's `socket_dup_entry` takes its reference (`reg.retain`): it succeeds, the object is live ...
    assert!(
        socket_dup_take(&mut reg.cx(), e.obj),
        "the duplicate's reference found the object live"
    );
    // ... the pass ends (the doom) before the insert's shade ...
    while !matches!(pass.step(&mut cx, 1), SweepStep::Done(_)) {}
    while !cx.release_step(kcore::object::RELEASE_UNITS) {}
    // ... and the insert puts the handle in the table
    let h = peeker.insert(&mut reg, e.obj, e.rights).unwrap();
    let o = peeker.get(h).unwrap().obj;
    assert!(reg.cx().is_alive(o), "SW1: the pass freed an object the peeker holds a counted reference to and now names in its table");
}
