//! OSP5 item 4 (OD316, SCHED-SMP-SPEC amendment 2026-12-06 (e)): an interrupt object's state is under its own lock, and the external-interrupt path
//! reaches it with no `&mut Kobjs` (no `OBJ0`): the owner of a source is a word read with no lock (`kcore::irqown`), and the fire is one take of the
//! object's lock through a view whose answer has a fixed room (`Answer::with_room`, made once per hart at boot), so a fire allocates nothing (X8). The
//! word is a hint and the object's own state the authority: a word left naming a slot whose object went, or that holds another object, fires nothing.

use abi::signals;
use abi::Handle;
use kcore::handle::HandleTable;
use kcore::ipc::*;
use kcore::irqown::IrqOwners;
use kcore::job::{JobId, Jobs, Payer};
use kcore::object::ObjId;
use kcore::observe::{Answer, ObsKind, Via, View};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static COUNT: Cell<usize> = const { Cell::new(0) };
}
struct Counting;
// SAFETY: forwards to the system allocator; the counter is per thread.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        COUNT.with(|c| c.set(c.get() + 1));
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        COUNT.with(|c| c.set(c.get() + 1));
        System.realloc(p, l, n)
    }
}
#[global_allocator]
static A: Counting = Counting;

/// What `f` allocates.
fn count<R>(f: impl FnOnce() -> R) -> (R, usize) {
    let before = COUNT.with(|c| c.get());
    let r = f();
    (r, COUNT.with(|c| c.get()) - before)
}

const IRQ: u32 = 5;

struct Rig {
    reg: kcore::ipc::KOwned,
    t: HandleTable,
    jobs: Jobs,
    owners: IrqOwners,
}

fn rig() -> Rig {
    let mut reg = kcore::ipc::KOwned::new();
    for th in 1..=4u64 {
        reg.cx().obs_admit(th).unwrap();
    }
    Rig {
        reg,
        t: HandleTable::new(64),
        jobs: Jobs::new(),
        owners: IrqOwners::new(8),
    }
}

impl Rig {
    /// A new interrupt object of `IRQ`, its handle in the table, and the source's word naming it (as `interrupt_create` does).
    fn create(&mut self) -> (Handle, ObjId) {
        let reg = &self.reg.reg;
        self.owners
            .claim(reg.shared().cells(), IRQ, |o| interrupt_owns(reg, o, IRQ))
            .unwrap();
        let (h, obj) = interrupt_object_create_in(
            &mut self.reg.cx(),
            &mut self.t,
            IRQ,
            &mut Quota::new(&mut self.jobs, Payer::unpoliced(JobId::ROOT)),
        )
        .unwrap();
        self.owners.set(IRQ, obj);
        (h, obj)
    }

    /// The source `irq` fires, through the owners' word and a view over the registry's shared part with `ans` (the external-interrupt path's shape).
    fn fire(&mut self, ans: &mut Answer, irq: u32) -> bool {
        let mut v = View::new(self.reg.reg.shared(), &self.reg.reg.timers, ans);
        interrupt_fire_owner(&mut v, &self.owners, irq)
    }

    fn wait(&mut self, th: u64, h: Handle) {
        let obj = self.t.get(h).unwrap().obj;
        let via = Via {
            table: self.t.id(),
            handle: h.0,
        };
        assert!(self
            .reg
            .cx()
            .obs_register(th, obj, ObsKind::Mask(signals::INTERRUPT), via)
            .unwrap());
    }
}

#[test]
fn a_fire_reaches_the_owner_through_its_word_and_allocates_nothing() {
    let mut r = rig();
    let (h, obj) = r.create();
    r.wait(1, h);
    let mut ans = Answer::with_room(4, 2).unwrap();
    let (first, a) = count(|| r.fire(&mut ans, IRQ));
    assert!(first, "the first fire is the one that raises it");
    assert_eq!(a, 0, "a fire allocated {a} times");
    assert_eq!(
        ans.threads().iter().copied().collect::<Vec<_>>(),
        vec![1],
        "the waiter's wake is in the interrupt's answer"
    );
    assert!(interrupt_fired(&r.reg.reg, obj));
    assert_ne!(
        signals_of(&r.reg.reg, &r.t, h).unwrap() & signals::INTERRUPT,
        0
    );
    // (a second fire before the ack counts its claim and is not the first)
    let (again, a) = count(|| r.fire(&mut ans, IRQ));
    assert!(!again);
    assert_eq!(a, 0);
    assert_eq!(interrupt_claims(&r.reg.reg, obj), 2);
    // (a source no object owns, and one past the table, fire nothing)
    assert!(!r.fire(&mut ans, 6));
    assert!(!r.fire(&mut ans, 99));
}

#[test]
fn a_wake_past_the_fixed_room_is_chained_not_lost() {
    let mut r = rig();
    let (h, _) = r.create();
    r.wait(1, h);
    r.wait(2, h);
    // (an answer with no room at all: both wakes go on the answer's chain)
    let mut ans = Answer::with_room(0, 0).unwrap();
    let (first, a) = count(|| r.fire(&mut ans, IRQ));
    assert!(first);
    assert_eq!(a, 0);
    assert!(!ans.is_empty(), "the answer has wakes to make");
    let mut woken = Vec::new();
    ans.drain_wakes(r.reg.reg.shared().recs(), &mut |t| woken.push(t));
    woken.sort_unstable();
    assert_eq!(woken, vec![1, 2], "every chained wake is made");
}

#[test]
fn a_destroyed_owner_s_word_is_cleared_and_fires_nothing_and_a_newer_owner_is_kept() {
    let mut r = rig();
    let (h, obj) = r.create();
    r.t.close(&mut r.reg.cx(), h).unwrap();
    assert!(!interrupt_owns(&r.reg.reg, obj, IRQ), "the object went");
    // (the word still names the slot until the cleanup: a fire there finds no interrupt object of the source)
    let mut ans = Answer::with_room(4, 2).unwrap();
    assert!(!r.fire(&mut ans, IRQ), "a stale word fires nothing");
    // a newer owner made before the old one's cleanup ran: the cleanup keeps the word and the source
    let (h2, obj2) = r.create();
    let cells = r.reg.reg.shared().cells();
    assert!(
        !r.owners
            .release_unless_owned(cells, IRQ, |o| interrupt_owns(&r.reg.reg, o, IRQ)),
        "a newer owner keeps the source"
    );
    assert_eq!(r.owners.owner(cells, IRQ), Some(obj2));
    assert!(r.fire(&mut ans, IRQ), "the newer owner fires");
    // its own destruction and cleanup clear the word
    r.t.close(&mut r.reg.cx(), h2).unwrap();
    let cells = r.reg.reg.shared().cells();
    let (released, a) = count(|| {
        r.owners
            .release_unless_owned(cells, IRQ, |o| interrupt_owns(&r.reg.reg, o, IRQ))
    });
    assert!(released, "the source is released");
    assert_eq!(a, 0, "the release allocated");
    assert_eq!(r.owners.owner(cells, IRQ), None);
    assert!(!r.fire(&mut ans, IRQ));
}

/// ODV3 follow-up review, finding 2: a burial reads its dead owner's word, finds the slot empty, and is about to swap the word to `BURY`; meanwhile a creator
/// claims the source, makes its object **in the same slot** (a newer generation) and names it. The burial's swap must fail: the new owner's word is a different
/// word, so its route is not ended. (With the slot index alone in the word the two words were equal and the burial took the new owner's source.)
#[test]
fn a_burial_does_not_take_a_word_a_new_owner_in_the_same_slot_wrote_meanwhile() {
    let owners = IrqOwners::new(8);
    let old = ObjId::from_words([3, 7]).unwrap();
    let new = ObjId::from_words([3, 8]).unwrap();
    owners.claim_with(&|_| Some(7), IRQ, |_| false).unwrap();
    owners.set(IRQ, old);
    // the old object dies; the burial's look at the slot is where the creator runs (the slot empty at its claim, then holding the new object)
    let interleaved = Cell::new(false);
    let buried = owners.release_unless_owned_with(
        &|_| {
            if !interleaved.replace(true) {
                owners.claim_with(&|_| None, IRQ, |_| false).unwrap();
                owners.set(IRQ, new);
            }
            None
        },
        IRQ,
        |_| false,
    );
    assert!(
        interleaved.get(),
        "the creator ran inside the burial's look"
    );
    assert!(!buried, "the burial left the new owner's source alone");
    assert_eq!(owners.owner_with(&|_| Some(8), IRQ), Some(new));
}
