//! KLIM15 (OD407 (6)): a channel end's two maps hold no block until its first message. The first write makes the floor (charged to the end's job with the message,
//! credited with the object); a read and a put-back after it never allocate; the floor is kept when the queue drains; a write that cannot make it (no memory, or
//! no quota) is refused with the message's charge undone.
use abi::status::Status;
use kcore::handle::HandleTable;
use kcore::ipc::{
    self, hot, KOwned, Quota, CHANNEL_FLOOR_BYTES, CHANNEL_RECORD_BYTES, OBJECT_BYTES,
};
use kcore::job::{charged_bytes, JobId, Jobs, Limits, Resource};
use kcore::observe::{Answer, View};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Mutex;

thread_local! {
    static HELD: Cell<i64> = const { Cell::new(0) };
    /// Allocations made since the test armed the allocator, and the one to fail (0: none; `usize::MAX`: all of them).
    static COUNT: Cell<usize> = const { Cell::new(0) };
    static FAIL_AT: Cell<usize> = const { Cell::new(0) };
}
static ONE: Mutex<()> = Mutex::new(());

fn should_fail() -> bool {
    let at = FAIL_AT.try_with(Cell::get).unwrap_or(0);
    if at == 0 {
        return false;
    }
    if at == usize::MAX {
        return true;
    }
    COUNT
        .try_with(|c| {
            c.set(c.get() + 1);
            c.get() == at
        })
        .unwrap_or(false)
}

struct Counting;
// SAFETY: every call is passed to the system allocator unchanged, or fails (null, which the contract allows) when the test arms it; the counters are the thread's own.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if should_fail() {
            return std::ptr::null_mut();
        }
        let _ = HELD.try_with(|h| h.set(h.get() + charged_bytes(l.size() as u64) as i64));
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        let _ = HELD.try_with(|h| h.set(h.get() - charged_bytes(l.size() as u64) as i64));
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        if should_fail() {
            return std::ptr::null_mut();
        }
        let _ = HELD.try_with(|h| {
            h.set(h.get() + charged_bytes(n as u64) as i64 - charged_bytes(l.size() as u64) as i64)
        });
        System.realloc(p, l, n)
    }
}
#[global_allocator]
static ALLOC: Counting = Counting;

fn held() -> i64 {
    HELD.with(Cell::get)
}
fn arm(at: usize) {
    COUNT.with(|c| c.set(0));
    FAIL_AT.with(|f| f.set(at));
}

struct W {
    own: KOwned,
    t: HandleTable,
    jobs: Jobs,
}
impl W {
    fn new() -> W {
        let mut w = W {
            own: KOwned::new(),
            t: HandleTable::new(1 << 16),
            jobs: Jobs::new(),
        };
        w.own.cx().set_caps(1 << 20, 1 << 30);
        w
    }
    fn pair(&mut self, j: JobId) -> Result<(abi::Handle, abi::Handle), Status> {
        let mut q = Quota::new(&mut self.jobs, kcore::job::Payer::unpoliced(j));
        ipc::channel_create_in(&mut self.own.cx(), &mut self.t, &mut q)
    }
    fn write(&mut self, h: abi::Handle) -> Result<(), Status> {
        ipc::channel_write_in(
            &mut self.own.cx(),
            &mut self.t,
            h,
            b"abcd",
            &[],
            &mut self.jobs,
        )
    }
    fn used(&self, j: JobId, r: Resource) -> u64 {
        self.jobs.usage(j).unwrap().get(r)
    }
}

/// Warm the store's and the table's first rooms and the job's records, so that the counts below are the channels'.
fn warm(w: &mut W, j: JobId) {
    let (a, b) = w.pair(j).unwrap();
    w.write(a).unwrap();
    ipc::channel_read_in(&mut w.own.cx(), &mut w.t, b, 16, 0, &mut w.jobs).unwrap();
    w.t.close(&mut w.own.cx(), a).unwrap();
    w.t.close(&mut w.own.cx(), b).unwrap();
}

#[test]
fn an_end_holds_no_block_until_its_first_message_and_keeps_the_floor_after() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = W::new();
    let j = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    warm(&mut w, j);
    let mut pairs = Vec::new();
    let h0 = held();
    let kb0 = w.used(j, Resource::KernelBytes);
    for _ in 0..50 {
        pairs.push(w.pair(j).unwrap());
    }
    let heap = held() - h0;
    let charged = w.used(j, Resource::KernelBytes) - kb0;
    assert_eq!(charged, 50 * 2 * (OBJECT_BYTES + CHANNEL_RECORD_BYTES));
    // (beside what is charged, the heap holds what other records pay for: the handle table's entries, one 16-byte entry each and a table's own doubling)
    let table = 50 * 2 * 256;
    assert!(
        heap <= charged as i64 + table,
        "50 empty pairs hold {heap}, charged {charged}"
    );
    // the first message makes the floor of its receiving end, and is charged for it
    let (a, b) = pairs[0];
    let (h1, kb1) = (held(), w.used(j, Resource::KernelBytes));
    w.write(a).unwrap();
    let made = held() - h1;
    assert!(
        made > 0 && made <= CHANNEL_FLOOR_BYTES as i64,
        "the floor holds {made}, charged {CHANNEL_FLOOR_BYTES}"
    );
    assert_eq!(w.used(j, Resource::KernelBytes) - kb1, CHANNEL_FLOOR_BYTES);
    // a second message, a read of both, and a drain: no new floor and none given back
    let (h2, kb2) = (held(), w.used(j, Resource::KernelBytes));
    w.write(a).unwrap();
    assert_eq!(w.used(j, Resource::KernelBytes), kb2);
    assert!(
        held() - h2 <= 64,
        "a second message makes no block of the floor"
    );
    for _ in 0..2 {
        ipc::channel_read_in(&mut w.own.cx(), &mut w.t, b, 16, 0, &mut w.jobs).unwrap();
    }
    assert_eq!(
        w.used(j, Resource::KernelBytes),
        kb2,
        "the floor stays charged at a drain"
    );
    assert!(held() - h1 >= made / 2, "and stays held at a drain");
    // (the sending end of the first message holds no floor of its own: the one floor measured above is the whole of what the first write made)
    ipc::audit_bound_index(&w.own.reg).unwrap();
    // destroyed: the floor and the rest come back
    let before = held();
    for (a, b) in pairs {
        w.t.close(&mut w.own.cx(), a).unwrap();
        w.t.close(&mut w.own.cx(), b).unwrap();
    }
    assert!(before - held() >= made, "the floor goes with the end");
    assert_eq!(
        w.used(j, Resource::KernelBytes),
        kb0,
        "every charge comes back"
    );
}

#[test]
fn a_read_and_a_put_back_after_the_first_write_never_allocate() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = W::new();
    let j = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    warm(&mut w, j);
    let (a, b) = w.pair(j).unwrap();
    w.write(a).unwrap();
    w.write(a).unwrap();
    let mut ans = Answer::new();
    ans.fit(w.own.reg.shared()).unwrap();
    let ask = hot::OnceAsk {
        reply: None,
        max: (16, 0),
        calls_only: false,
    };
    // (every allocation fails while a call into the kernel runs: a read, its put-back, the read again and the ones that take it, in the floor's room)
    for take in [false, false, false, true, true] {
        let mut v = View::new(w.own.reg.shared(), &w.own.reg.timers, &mut ans);
        let at = hot::once_end(&v, &w.t, b).unwrap();
        let mut read = hot::OnceRead::new();
        arm(usize::MAX);
        let r = hot::read_once(&mut v, Some(&mut w.t), at, &ask, &mut w.jobs, &mut read);
        if take {
            read.done(&mut v, Some(&mut w.t), &mut w.jobs);
        } else {
            read.restore(&mut v, Some(&mut w.t), &mut w.jobs);
        }
        arm(0);
        r.unwrap();
    }
    ipc::audit_bound_index(&w.own.reg).unwrap();
}

#[test]
fn a_write_that_cannot_make_the_floor_is_refused_and_its_charge_undone() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = W::new();
    let j = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    warm(&mut w, j);
    let (a, b) = w.pair(j).unwrap();
    let state = |w: &W| {
        (
            w.used(j, Resource::KernelBytes),
            w.used(j, Resource::IpcBytes),
        )
    };
    let (s0, mut h0) = (state(&w), held());
    let mut refusals = 0;
    for n in 1.. {
        arm(n);
        let r = w.write(a);
        arm(0);
        match r {
            Err(e) => {
                refusals += 1;
                assert_eq!(e, Status::NoMemory, "allocation {n}");
                assert_eq!(state(&w), s0, "allocation {n}: the charges are undone");
                // (the first refusal leaves nothing; the registry's own first scratch is made by the first attempt that gets that far, and stays)
                if n == 2 {
                    h0 = held();
                }
                assert_eq!(held(), h0, "allocation {n}: nothing is held");
                ipc::audit_bound_index(&w.own.reg).unwrap();
            }
            Ok(()) => break,
        }
        assert!(n < 100);
    }
    assert!(
        refusals >= 2,
        "the floor takes several allocations ({refusals})"
    );
    // the write that was made reads back
    ipc::channel_read_in(&mut w.own.cx(), &mut w.t, b, 16, 0, &mut w.jobs).unwrap();
    ipc::audit_bound_index(&w.own.reg).unwrap();
}

#[test]
fn a_write_the_jobs_kernel_bytes_cannot_take_the_floor_for_is_refused_with_quota() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = W::new();
    let warm_job = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    warm(&mut w, warm_job);
    let per_pair = 2 * (OBJECT_BYTES + CHANNEL_RECORD_BYTES);
    let mut l = Limits::UNLIMITED;
    l.pages = per_pair.div_ceil(512);
    assert!(l.pages * 512 - per_pair < CHANNEL_FLOOR_BYTES);
    let j = w.jobs.create(JobId::ROOT, l).unwrap();
    let (a, b) = w.pair(j).unwrap();
    let s0 = (
        w.used(j, Resource::KernelBytes),
        w.used(j, Resource::IpcBytes),
    );
    assert_eq!(w.write(a), Err(Status::Quota));
    assert_eq!(
        (
            w.used(j, Resource::KernelBytes),
            w.used(j, Resource::IpcBytes)
        ),
        s0,
        "nothing stays charged"
    );
    let _ = b;
    ipc::audit_bound_index(&w.own.reg).unwrap();
}

/// The room kept for the kernel's messages on an end (`channel_reserve_queue`) makes the floor too, and charges it once: with the room on an end that has none, and
/// with only the room on an end a write made the floor of; the end's destruction credits all of it.
#[test]
fn the_room_kept_for_the_kernel_makes_and_charges_the_floor_once() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = W::new();
    let j = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    warm(&mut w, j);
    let kb = |w: &W| w.used(j, Resource::KernelBytes);
    let room = ipc::queue_room_bytes(ipc::EXC_QUEUE_MSGS);
    let base = kb(&w);
    let (a, b) = w.pair(j).unwrap();
    let pair = kb(&w) - base;
    // an end with no floor: the room and the floor
    ipc::channel_reserve_queue(&mut w.own.cx(), &w.t, b, &mut w.jobs).unwrap();
    assert_eq!(kb(&w) - base - pair, room + CHANNEL_FLOOR_BYTES);
    ipc::channel_reserve_queue(&mut w.own.cx(), &w.t, b, &mut w.jobs).unwrap();
    assert_eq!(
        kb(&w) - base - pair,
        room + CHANNEL_FLOOR_BYTES,
        "kept already"
    );
    ipc::audit_bound_index(&w.own.reg).unwrap();
    // an end a write made the floor of: the room only
    w.write(b).unwrap();
    let (e, f) = w.pair(j).unwrap();
    w.write(e).unwrap();
    let before = kb(&w);
    ipc::channel_reserve_queue(&mut w.own.cx(), &w.t, f, &mut w.jobs).unwrap();
    assert_eq!(kb(&w) - before, room);
    // refused for memory: the maps are given up whole and every charge is credited
    let (g, h) = w.pair(j).unwrap();
    let (kb0, h0) = (kb(&w), held());
    arm(1);
    let r = ipc::channel_reserve_queue(&mut w.own.cx(), &w.t, h, &mut w.jobs);
    arm(0);
    assert_eq!(r, Err(Status::NoMemory));
    assert_eq!((kb(&w), held()), (kb0, h0));
    ipc::audit_bound_index(&w.own.reg).unwrap();
    let _ = g;
    for x in [a, b, e, f, g, h] {
        w.t.close(&mut w.own.cx(), x).unwrap();
    }
    assert_eq!(kb(&w), base, "every charge comes back");
}
