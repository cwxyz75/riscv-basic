//! T303 (OD210): the kernel-stack slot allocator (`kcore::kslots::SlotSet`) against a reference, over random walks of alloc, free and trim with
//! the machine side failing at random (no tables, no frames). After every step: no slot is out twice; the slots in use, free and unmapped
//! are exactly the slots made, each in one place; every slot handed out holds frames (an unmapped slot is never handed out without a map);
//! the frames held are the mapped slots' (in use or free), and the formula of the window agrees; no frame is given back before a flush that
//! came after its unmap (TLB2); and a free or a trim allocates nothing (KT9).

use kcore::kslots::{Admission, Kind, Mapped, Refused, SlotPages, SlotSet, KEEP_MIN, TRIM_BATCH};
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeSet;

mod common;
use common::Rng;

thread_local! {
    static COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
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

fn allocs() -> usize {
    COUNT.with(|c| c.get())
}

const PAGES: u64 = 4;

/// What the machine has for one slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum St {
    /// Never made: no tables.
    Never,
    /// Tables, no frames.
    Tables,
    /// Frames mapped.
    Mapped,
    /// Unmapped, its frames in hand; `flushed`: every hart has flushed since.
    InHand { flushed: bool },
}

/// The machine side: a state per slot, the frames held, and failures on demand.
struct Mock {
    st: Vec<St>,
    held: u64,
    in_hand: Vec<u32>,
    fail_tables: bool,
    fail_frames: bool,
}

impl SlotPages for Mock {
    fn map(&mut self, slot: u32, new: bool) -> Mapped {
        let s = &mut self.st[slot as usize];
        assert_eq!(
            new,
            *s == St::Never,
            "slot {slot}: `new` iff it was never made ({s:?})"
        );
        assert!(
            matches!(*s, St::Never | St::Tables),
            "slot {slot} mapped twice ({s:?})"
        );
        if new && self.fail_tables {
            return Mapped::NoTables;
        }
        if self.fail_frames {
            *s = St::Tables;
            return Mapped::NoFrames;
        }
        *s = St::Mapped;
        self.held += PAGES;
        Mapped::Yes
    }
    fn unmap(&mut self, slot: u32, _poisoned: u32) {
        let s = &mut self.st[slot as usize];
        assert_eq!(*s, St::Mapped, "slot {slot} unmapped while not mapped");
        *s = St::InHand { flushed: false };
        self.in_hand.push(slot);
    }
    fn flush(&mut self) {
        for &slot in &self.in_hand {
            self.st[slot as usize] = St::InHand { flushed: true };
        }
    }
    fn release(&mut self) {
        for slot in self.in_hand.drain(..) {
            let s = &mut self.st[slot as usize];
            assert_eq!(
                *s,
                St::InHand { flushed: true },
                "slot {slot}: frames given back before every hart flushed (TLB2)"
            );
            *s = St::Tables;
            self.held -= PAGES;
        }
    }
}

fn check(set: &SlotSet, m: &Mock, live: &BTreeSet<u32>, seed: u64, step: usize) {
    let at = format!("seed {seed}, step {step}");
    let free: Vec<u32> = set.free_slots().iter().map(|&(s, _)| s).collect();
    let unmapped = set.unmapped_slots();
    let mut all: Vec<u32> = live
        .iter()
        .copied()
        .chain(free.iter().copied())
        .chain(unmapped.iter().copied())
        .collect();
    all.sort_unstable();
    let made: Vec<u32> = (0..set.next()).collect();
    assert_eq!(
        all, made,
        "{at}: the slots in use, free and unmapped are the slots made, each once"
    );
    for &s in live.iter().chain(free.iter()) {
        assert_eq!(
            m.st[s as usize],
            St::Mapped,
            "{at}: slot {s} in use or free holds no frames"
        );
    }
    for &s in &unmapped {
        assert_eq!(m.st[s as usize], St::Tables, "{at}: unmapped slot {s}");
    }
    for s in set.next()..m.st.len() as u32 {
        assert_eq!(
            m.st[s as usize],
            St::Never,
            "{at}: slot {s} past the slots made"
        );
    }
    assert!(m.in_hand.is_empty(), "{at}: frames left in hand");
    assert_eq!(
        u64::from(set.mapped()) * PAGES,
        m.held,
        "{at}: the frames held are the mapped slots'"
    );
    assert_eq!(
        set.mapped() as usize,
        live.len() + free.len(),
        "{at}: mapped is in use plus free"
    );
    assert!(
        set.has_room(),
        "{at}: the lists have room for every slot made"
    );
    // (the window's formula, with the kernel's geometry: the frames held and one level-0 table per 64 slots made and the level-1 table)
    let made = u64::from(set.next());
    let tables = if made == 0 { 0 } else { 1 + made.div_ceil(64) };
    assert_eq!(
        kcore::kwindow::stack_window(made, u64::from(set.mapped()), PAGES, 32 * 1024, 1),
        m.held + tables,
        "{at}: the window's formula"
    );
}

#[test]
fn slots_are_handed_out_once_hold_frames_and_trim_after_a_flush() {
    let mut trims = 0;
    for seed in 1..=60u64 {
        let max = 160 + (seed % 3) as u32 * 20;
        let mut rng = Rng::new(seed);
        let mut set = SlotSet::new(max);
        let mut m = Mock {
            st: vec![St::Never; max as usize],
            held: 0,
            in_hand: Vec::with_capacity(TRIM_BATCH + 1),
            fail_tables: false,
            fail_frames: false,
        };
        let mut live = BTreeSet::new();
        // (phases: grow towards the window's end, then shrink, so the free list passes the keep mark and trims run)
        for step in 0..4000 {
            let growing = (step / 500) % 2 == 0;
            m.fail_tables = rng.below(12) == 0;
            m.fail_frames = rng.below(10) == 0;
            match rng.below(10) {
                0..=4 if growing || rng.below(4) == 0 => {
                    let got = match set.take_free() {
                        Some((s, _)) => Ok(s),
                        None => set.take_mapped(&mut m),
                    };
                    match got {
                        Ok(s) => {
                            assert!(live.insert(s), "seed {seed}: slot {s} handed out twice");
                            assert_eq!(
                                m.st[s as usize],
                                St::Mapped,
                                "seed {seed}: slot {s} handed out without frames"
                            );
                        }
                        Err(Refused::Full) => {
                            assert_eq!(
                                set.next(),
                                max,
                                "seed {seed}: Full with slots left to make"
                            );
                            assert_eq!(
                                set.unmapped_len() + set.free_len(),
                                0,
                                "seed {seed}: Full with a slot to reuse"
                            );
                        }
                        Err(Refused::NoMemory) => {
                            assert!(
                                m.fail_tables || m.fail_frames,
                                "seed {seed}: NoMemory with memory"
                            );
                        }
                    }
                }
                0..=6 => {
                    if let Some(&s) = live
                        .iter()
                        .nth(rng.below(live.len().max(1) as u64) as usize)
                    {
                        live.remove(&s);
                        let before = allocs();
                        set.free(s, rng.below(100) as u32);
                        assert_eq!(allocs(), before, "seed {seed}: a free allocated");
                    }
                }
                7 => {
                    // (the self-test's trim of one slot, parked and then put on the unmapped list; the other free slots keep their order)
                    let pick = rng.below(set.free_len().max(1) as u64) as usize;
                    if let Some(&(s, _)) = set.free_slots().get(pick) {
                        let mut rest: Vec<(u32, u32)> = set.free_slots().to_vec();
                        rest.remove(pick);
                        let before = allocs();
                        assert!(set.trim_slot_parked(&mut m, s));
                        assert_eq!(
                            allocs(),
                            before,
                            "seed {seed}: a trim of one slot allocated"
                        );
                        assert_eq!(m.st[s as usize], St::Tables);
                        assert_eq!(
                            set.free_slots(),
                            &rest[..],
                            "seed {seed}: the free list's order"
                        );
                        assert!(
                            !set.unmapped_slots().contains(&s),
                            "seed {seed}: a parked slot is listed"
                        );
                        // (parked: no alloc may map it)
                        if let Ok(t) = set.take_mapped(&mut m) {
                            assert_ne!(t, s, "seed {seed}: a parked slot was mapped again");
                            set.free(t, 0);
                        }
                        let before = allocs();
                        set.unpark(s);
                        assert_eq!(allocs(), before, "seed {seed}: an unpark allocated");
                    }
                }
                _ => {
                    let (free, wanted) = (set.free_len(), set.wants_trim());
                    let before = allocs();
                    let n = set.trim(&mut m);
                    assert_eq!(allocs(), before, "seed {seed}: a trim allocated");
                    assert_eq!(n > 0, wanted, "seed {seed}: a trim ran iff it was wanted");
                    assert!(n <= TRIM_BATCH);
                    assert_eq!(set.free_len(), free - n);
                    assert!(
                        set.free_len() >= KEEP_MIN.min(free),
                        "seed {seed}: a trim went below the keep mark"
                    );
                    trims += n;
                }
            }
            check(&set, &m, &live, seed, step);
        }
        // everything freed and trimmed to the mark: only the kept slots hold frames
        for s in std::mem::take(&mut live) {
            set.free(s, 0);
        }
        while set.trim(&mut m) > 0 {}
        assert_eq!(set.free_len(), set.free_len().min(set.keep()));
        assert!(!set.wants_trim());
        check(&set, &m, &live, seed, usize::MAX);
    }
    assert!(trims > 1000, "the walks trimmed {trims} slots");
}

/// The free list keeps the order of the frees: a trim takes the slots free longest, and a stack is handed out from the most recently freed.
#[test]
fn a_trim_takes_the_slots_free_longest() {
    let mut set = SlotSet::new(1000);
    let mut m = Mock {
        st: vec![St::Never; 1000],
        held: 0,
        in_hand: Vec::new(),
        fail_tables: false,
        fail_frames: false,
    };
    let slots: Vec<u32> = (0..100).map(|_| set.take_mapped(&mut m).unwrap()).collect();
    for &s in &slots {
        set.free(s, 0);
    }
    assert_eq!(set.keep(), KEEP_MIN);
    assert_eq!(set.trim(&mut m), TRIM_BATCH);
    assert_eq!(set.unmapped_slots(), &slots[..TRIM_BATCH]);
    assert_eq!(set.take_free(), Some((99, 0)));
    // an unmapped slot is mapped again before a new one is made
    for _ in 0..set.free_len() {
        set.take_free();
    }
    let again = set.take_mapped(&mut m).unwrap();
    assert!(slots[..TRIM_BATCH].contains(&again));
    assert_eq!(set.next(), 100);
}

fn mock(n: usize) -> Mock {
    Mock {
        st: vec![St::Never; n],
        held: 0,
        in_hand: Vec::new(),
        fail_tables: false,
        fail_frames: false,
    }
}

/// A stack for `kind` as the kernel takes it: admitted, then a free slot or a mapped one.
fn take(adm: &Admission, set: &mut SlotSet, m: &mut Mock, kind: Kind) -> Option<u32> {
    take_with(Some(adm), set, m, kind)
}

/// `take`, with or without the admission (without: the window as it was, one pool).
fn take_with(adm: Option<&Admission>, set: &mut SlotSet, m: &mut Mock, kind: Kind) -> Option<u32> {
    let admission = adm.is_some();
    if adm.is_some_and(|a| !a.admit(kind)) {
        return None;
    }
    let got = match set.take_free() {
        Some((s, _)) => Ok(s),
        None => set.take_mapped(m),
    };
    match got {
        Ok(s) => Some(s),
        Err(e) if admission => panic!("an admitted {kind:?} stack got {e:?}"),
        Err(_) => None,
    }
}

/// OD294: user threads that ended and are not reaped yet still hold their stacks, so the threads that live and those that ended together never pass the
/// user part of the window (the backstop): at the backstop a user stack is refused (NO_MEMORY for the call), and a kernel thread's stack is still made,
/// as many as the kernel's creators need, whatever the user threads did. Reaping a thread frees its user slot again and no kernel one.
#[test]
fn ended_unreaped_user_threads_at_the_backstop_leave_the_kernel_its_slots() {
    const USER: u32 = 200;
    const KERNEL: u32 = 6;
    let mut set = SlotSet::with_caps(USER, KERNEL);
    let adm = Admission::with_caps(USER, KERNEL);
    let mut m = mock((USER + KERNEL) as usize);
    let mut users = Vec::new();
    while let Some(s) = take(&adm, &mut set, &mut m, Kind::User) {
        users.push(s);
    }
    assert_eq!(users.len() as u32, USER, "the user part is the backstop");
    assert_eq!(adm.out(Kind::User), USER);
    // (every user thread has ended and none is reaped: the stacks are all still out)
    assert!(take(&adm, &mut set, &mut m, Kind::User).is_none());
    let kernel: Vec<u32> = (0..KERNEL)
        .map(|_| take(&adm, &mut set, &mut m, Kind::Kernel).expect("a kernel thread's slot"))
        .collect();
    assert!(take(&adm, &mut set, &mut m, Kind::Kernel).is_none());
    let mut all: Vec<u32> = users.iter().chain(&kernel).copied().collect();
    all.sort_unstable();
    all.dedup();
    assert_eq!(all.len() as u32, USER + KERNEL, "no slot out twice");
    // a reap frees one user stack: a user thread can be made again, a kernel one still cannot
    let s = users.pop().unwrap();
    set.free(s, 0);
    adm.release(Kind::User);
    assert!(take(&adm, &mut set, &mut m, Kind::Kernel).is_none());
    assert_eq!(take(&adm, &mut set, &mut m, Kind::User), Some(s));
    // and a kernel thread that ends gives its own back
    let k = kernel[0];
    set.free(k, 0);
    adm.release(Kind::Kernel);
    assert_eq!(take(&adm, &mut set, &mut m, Kind::Kernel), Some(k));
}

/// The negative control: the same walk on the window as it was, one pool for both (no admission): the user threads that never end take every slot, and the
/// kernel thread's stack is then refused (`Full`, which the kernel answered with a panic).
#[test]
fn the_old_shared_pool_loses_the_kernel_its_slot() {
    const USER: u32 = 200;
    const KERNEL: u32 = 6;
    let mut set = SlotSet::new(USER + KERNEL);
    let mut m = mock((USER + KERNEL) as usize);
    let mut users = 0;
    while take_with(None, &mut set, &mut m, Kind::User).is_some() {
        users += 1;
    }
    assert!(
        users > USER,
        "with no admission the users pass the backstop ({users})"
    );
    assert_eq!(users, USER + KERNEL, "and take every slot of the window");
    assert_eq!(take_with(None, &mut set, &mut m, Kind::Kernel), None);
    assert_eq!(set.take_mapped(&mut m), Err(Refused::Full));
}
