//! KSC4: the registry's log of destroyed peers (`Object::close_watch`, `Registry::closed_take`). An owner that keeps ends of channels and wants to know which
//! have lost their peer (a pager's request channel, a job's exception channel) finds them from the log, which costs what the closed ends cost, not a look at every
//! end. The log must equal the scan it replaces after every step of a random run; its room is made at each watch, so logging allocates nothing and does not overflow.
mod common;
use common::{Rng, SEEDS, STEPS};
use kcore::handle::HandleTable;
use kcore::ipc::{self, Kobjs};
use kcore::object::{ObjId, Object, Registry, CLOSE_JOB_EXC, CLOSE_PAGER};

/// The oracle: every watched end (by tag) whose peer has gone, as a scan of what the owner keeps.
fn scan(reg: &Kobjs, table: &HandleTable, owned: &[(u64, abi::Handle)]) -> Vec<u64> {
    let mut v: Vec<u64> = owned
        .iter()
        .filter(|(_, h)| ipc::channel_peer_closed(reg, table, *h))
        .map(|(t, _)| *t)
        .collect();
    v.sort_unstable();
    v
}

fn pending(reg: &Kobjs, kind: usize) -> Vec<u64> {
    let mut v: Vec<u64> = reg.closed_pending(kind).iter().map(|&(_, t)| t).collect();
    v.sort_unstable();
    v
}

fn run(seed: u64) {
    let mut rng = Rng::new(seed);
    let mut reg = Kobjs::new();
    let mut table = HandleTable::new(512);
    // the owner's watched ends (kernel ends, kept in `table`) with their tags, and the user ends it handed out
    let mut owned: Vec<(u64, abi::Handle)> = Vec::new();
    let mut users: Vec<(u64, abi::Handle)> = Vec::new();
    let mut next_tag = 1u64;
    let mut taken: Vec<u64> = Vec::new();
    for step in 0..STEPS {
        let ctx = format!("seed {seed} step {step}");
        match rng.below(8) {
            0 | 1 if owned.len() < 60 => {
                let (k, u) = ipc::channel_create(&mut reg, &mut table).unwrap();
                ipc::channel_watch_peer_close(&mut reg, &table, k, CLOSE_PAGER, next_tag).unwrap();
                owned.push((next_tag, k));
                users.push((next_tag, u));
                next_tag += 1;
            }
            2 | 3 if !users.is_empty() => {
                // the peer goes
                let i = rng.below(users.len() as u64) as usize;
                let (_, u) = users.remove(i);
                table.close(&mut reg, u).unwrap();
            }
            4 if !owned.is_empty() => {
                // the watched end itself is closed first (its own end goes: its watch ends with it)
                let i = rng.below(owned.len() as u64) as usize;
                let (tag, k) = owned.remove(i);
                table.close(&mut reg, k).unwrap();
                taken.retain(|t| *t != tag);
            }
            5 => {
                // the owner takes what the log holds (a reap)
                while let Some((id, tag)) = reg.closed_take(CLOSE_PAGER) {
                    assert!(!taken.contains(&tag), "{ctx}: {tag} logged twice");
                    if owned.iter().any(|(t, _)| *t == tag) {
                        taken.push(tag);
                    }
                    let _ = id;
                }
            }
            _ => {}
        }
        // the log, with what the owner took, is the scan (a taken end stays closed: the scan keeps finding it)
        let mut want = scan(&reg, &table, &owned);
        want.retain(|t| !taken.contains(t));
        let have: Vec<u64> = pending(&reg, CLOSE_PAGER)
            .into_iter()
            .filter(|t| owned.iter().any(|(o, _)| o == t))
            .collect();
        assert_eq!(have, want, "{ctx}: the log is the scan");
        assert!(
            !reg.closed_overflow_take(CLOSE_PAGER),
            "{ctx}: the room made at each watch is enough"
        );
        // armed watches are the ends whose peer is alive
        let alive = owned
            .iter()
            .filter(|(_, h)| !ipc::channel_peer_closed(&reg, &table, *h))
            .count();
        assert_eq!(reg.close_armed(CLOSE_PAGER), alive, "{ctx}: armed watches");
        assert!(reg.closed_pending(CLOSE_JOB_EXC).is_empty());
    }
}

#[test]
fn the_log_of_destroyed_peers_equals_the_scan() {
    for seed in 0..SEEDS {
        run(seed);
    }
}

/// A watch is refused on an end that is not a live channel, or whose peer has gone already, or that is watched; nothing changes then.
#[test]
fn a_watch_is_refused_where_it_means_nothing() {
    let mut reg = Kobjs::new();
    let mut table = HandleTable::new(16);
    let (k, u) = ipc::channel_create(&mut reg, &mut table).unwrap();
    let ev = ipc::event_create(&mut reg, &mut table).unwrap();
    assert_eq!(
        ipc::channel_watch_peer_close(&mut reg, &table, ev, CLOSE_PAGER, 1),
        Err(abi::status::Status::BadHandle)
    );
    assert_eq!(
        ipc::channel_watch_peer_close(&mut reg, &table, abi::Handle(999), CLOSE_PAGER, 1),
        Err(abi::status::Status::BadHandle)
    );
    assert_eq!(
        ipc::channel_watch_peer_close(&mut reg, &table, k, 7, 1),
        Err(abi::status::Status::InvalidArgs)
    );
    ipc::channel_watch_peer_close(&mut reg, &table, k, CLOSE_PAGER, 1).unwrap();
    assert_eq!(
        ipc::channel_watch_peer_close(&mut reg, &table, k, CLOSE_PAGER, 2),
        Err(abi::status::Status::BadState),
        "one watch to an end"
    );
    assert_eq!(reg.close_armed(CLOSE_PAGER), 1);
    table.close(&mut reg, u).unwrap();
    assert_eq!(reg.closed_pending(CLOSE_PAGER).len(), 1);
    assert_eq!(reg.close_armed(CLOSE_PAGER), 0, "the watch fired");
    assert_eq!(
        ipc::channel_watch_peer_close(&mut reg, &table, k, CLOSE_JOB_EXC, 3),
        Err(abi::status::Status::BadState),
        "the peer is gone already"
    );
}

/// An object kind that does not reserve room for its watch overflows the log instead of allocating, and the flag says so once (the owner then looks at
/// everything it keeps).
struct Mock {
    peer: Option<ObjId>,
    armed: bool,
}
impl Object for Mock {
    type Q = ();
    fn held(&self, _out: &mut dyn FnMut(ObjId)) {}
    fn peer(&self) -> Option<ObjId> {
        self.peer
    }
    fn peer_destroyed(&mut self) {
        self.peer = None;
        self.armed = false;
    }
    fn close_watch(&self) -> Option<(usize, u64)> {
        self.armed.then_some((CLOSE_PAGER, 9))
    }
}

#[test]
fn a_watch_without_room_overflows_the_log_and_the_flag_says_so_once() {
    let mut reg: Registry<Mock> = Registry::new();
    let a = reg.create(Mock {
        peer: None,
        armed: true,
    });
    let b = reg.create(Mock {
        peer: Some(a),
        armed: false,
    });
    reg.with_obj(a, |o| o.peer = Some(b)).unwrap();
    reg.release(b);
    assert!(reg.closed_pending(CLOSE_PAGER).is_empty(), "nothing fit");
    assert!(reg.closed_overflow_take(CLOSE_PAGER));
    assert!(!reg.closed_overflow_take(CLOSE_PAGER), "said once");
    // with room reserved the same thing is logged
    let c = reg.create(Mock {
        peer: None,
        armed: true,
    });
    let d = reg.create(Mock {
        peer: Some(c),
        armed: false,
    });
    reg.with_obj(c, |o| o.peer = Some(d)).unwrap();
    reg.close_watch_reserve(CLOSE_PAGER).unwrap();
    reg.release(d);
    assert_eq!(reg.closed_take(CLOSE_PAGER), Some((c, 9)));
    assert_eq!(reg.closed_take(CLOSE_PAGER), None);
}

/// Handles moved into queues and closed, then a sweep over the one root left: the accounting of watches agrees with the ends that live, whether the release or
/// the sweep (`doom_slot`) freed their peers.
#[test]
fn the_sweep_ends_watches_and_logs_once() {
    let mut reg = Kobjs::new();
    let mut table = HandleTable::new(64);
    // a watched kernel end whose user end is only reachable from a cycle
    let (k, u) = ipc::channel_create(&mut reg, &mut table).unwrap();
    ipc::channel_watch_peer_close(&mut reg, &table, k, CLOSE_PAGER, 5).unwrap();
    let (x, y) = ipc::channel_create(&mut reg, &mut table).unwrap();
    // u goes into x's peer's queue and y goes into ... the cycle: x and y each hold the other's end
    let (a, b) = ipc::channel_create(&mut reg, &mut table).unwrap();
    ipc::channel_write(&mut reg, &mut table, x, b"", &[u]).unwrap();
    ipc::channel_write(&mut reg, &mut table, a, b"", &[y]).unwrap();
    // close the handles to everything but k: x, a, b stay referenced by queued messages, y by a's peer queue
    for h in [x, y, a, b] {
        let _ = table.close(&mut reg, h);
    }
    let roots: Vec<ObjId> = vec![table.get(k).unwrap().obj];
    reg.sweep(&roots);
    // the cycle (x's peer's queue holds u; ...) is freed or not, whichever: the accounting must agree with the live ends
    let alive = !ipc::channel_peer_closed(&reg, &table, k);
    assert_eq!(reg.close_armed(CLOSE_PAGER), usize::from(alive));
    assert_eq!(reg.closed_pending(CLOSE_PAGER).len(), usize::from(!alive));
    assert!(!reg.closed_overflow_take(CLOSE_PAGER));
}
