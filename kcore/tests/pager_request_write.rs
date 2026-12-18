//! AVR1 (OD417, ticket item 3): the kernel's write of a request to a pager's request channel (`hot::kernel_write`) is refused for a **full queue** or a **closed
//! peer** only. A pager's request channel keeps room for the kernel's messages (`channel_reserve_queue`, paid at the pager's creation, with the floor), and a
//! request that fits it is charged nothing more: no limit of the receiving job's IPC bytes, no system budget of queued data and no allocation can refuse it, so
//! a request that was not written is one a full queue holds back, which the pager's own read writes when it makes room (`pager_flush`) and nothing else.
//!
//! Every status the write can answer, and where it comes from:
//! * `Ok`: queued.
//! * `ShouldWait` (`Channel::has_room_for`: the queue's cost and the held cost and this message's over the capacity, which `channel_set_capacity` sets) and
//!   `Full(QueueRoom)` (the maps' kept room, `maps_fit`): **full**. Tests 1 and 2 reach each and show the next write succeeds after a read.
//! * `PeerClosed`: **closed peer** (test 3).
//! * `NoMemory` (the system's queued-data budget `meter_try_add`, or an allocation of the queue's: the floor, the maps' room) and `Quota` (the job's `IpcBytes`
//!   charge, or its `KernelBytes` for the floor): **cannot happen** on a reserved end, shown with the budget at 1 byte, the job's IPC limit at 1 byte and every
//!   allocation failing (tests 1 and 2: the writes are `Ok` until the queue is full).
//! * `TooBig` (the request is one record), `BadHandle`, `WrongType` (the pager's own kernel end, kept as an object): cannot happen for a pager's own end.
use abi::status::Status;
use kcore::handle::HandleTable;
use kcore::ipc::{
    self, hot, HotError, KOwned, Quota, CHANNEL_CAPACITY_MIN, EXC_QUEUE_MSGS, KERNEL_MSG_BYTES,
    MSG_OVERHEAD,
};
use kcore::job::{charged_bytes, JobId, Jobs, Limits, Resource};
use kcore::object::ObjId;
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

    /// A pager's request channel as `pager_make_in` makes it: the pair, the room kept on the user end, the kernel end's object.
    fn request_channel(&mut self, j: JobId) -> (abi::Handle, abi::Handle, ObjId) {
        let mut q = Quota::new(&mut self.jobs, kcore::job::Payer::unpoliced(j));
        let (k, u) = ipc::channel_create_in(&mut self.own.cx(), &mut self.t, &mut q).unwrap();
        ipc::channel_reserve_queue(&mut self.own.cx(), &self.t, u, &mut self.jobs).unwrap();
        let end = ipc::channel_end_obj(&self.own.reg, &self.t, k).unwrap();
        (k, u, end)
    }

    /// The kernel's write of one request, every allocation failing while it runs.
    fn write(&mut self, end: ObjId) -> Result<(), HotError> {
        let data = vec![7u8; KERNEL_MSG_BYTES];
        let mut ans = Answer::new();
        ans.fit(self.own.reg.shared()).unwrap();
        let mut v = View::new(self.own.reg.shared(), &self.own.reg.timers, &mut ans);
        arm(usize::MAX);
        let r = hot::kernel_write(&mut v, end, data, &mut self.jobs);
        arm(0);
        r
    }

    fn read(&mut self, u: abi::Handle) {
        ipc::channel_read_in(&mut self.own.cx(), &mut self.t, u, 64, 0, &mut self.jobs).unwrap();
    }

    fn used(&self, j: JobId, r: Resource) -> u64 {
        self.jobs.usage(j).unwrap().get(r)
    }
}

/// A refusal that is "full": the queue's room in bytes (`ShouldWait`) or in its maps (`Full(QueueRoom)`).
fn is_full(e: &HotError) -> bool {
    matches!(
        e,
        HotError::Status(Status::ShouldWait) | HotError::Full(ipc::Full::QueueRoom)
    )
}

/// Test 1: the job's IPC limit at 1 byte, the system's budget of queued data at 1 byte, every allocation failing: requests are written until the queue is full,
/// and only then refused, as full; one read makes room for one more; nothing is charged to the job's IPC bytes at any time.
#[test]
fn a_request_is_refused_only_when_the_queue_is_full_whatever_the_limits_say() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = W::new();
    let mut l = Limits::UNLIMITED;
    l.ipc_bytes = 1;
    let j = w.jobs.create(JobId::ROOT, l).unwrap();
    let (_k, u, end) = w.request_channel(j);
    w.own.cx().set_caps(1 << 20, 1);
    let mut n = 0usize;
    let refusal = loop {
        match w.write(end) {
            Ok(()) => n += 1,
            Err(e) => break e,
        }
        assert!(n < 100_000, "never refused");
    };
    assert!(
        is_full(&refusal),
        "the refusal is for a full queue: {refusal:?}"
    );
    assert!(n >= 1, "the first message of an end is written");
    assert_eq!(
        w.used(j, Resource::IpcBytes),
        0,
        "a request is paid by the room kept"
    );
    // a read makes room for exactly the room it freed
    w.read(u);
    assert_eq!(w.write(end), Ok(()), "room made by a read");
    assert!(is_full(&w.write(end).unwrap_err()), "and full again");
    ipc::audit_bound_index(&w.own.reg).unwrap();
}

/// Test 2: the capacity (`channel_set_capacity`) is what makes it full: at the least capacity, the requests that fit are written, the next is `ShouldWait`, and
/// a read of one makes room for one.
#[test]
fn the_capacity_alone_decides_what_is_full() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = W::new();
    let mut l = Limits::UNLIMITED;
    l.ipc_bytes = 1;
    let j = w.jobs.create(JobId::ROOT, l).unwrap();
    let (_k, u, end) = w.request_channel(j);
    w.own.cx().set_caps(1 << 20, 1);
    ipc::channel_set_capacity(&mut w.own.cx(), &w.t, u, CHANNEL_CAPACITY_MIN as u64).unwrap();
    let cost = MSG_OVERHEAD + KERNEL_MSG_BYTES;
    let fits = CHANNEL_CAPACITY_MIN / cost;
    assert!(
        (1..EXC_QUEUE_MSGS).contains(&fits),
        "the capacity is reached before the room's count"
    );
    for i in 0..fits {
        assert_eq!(w.write(end), Ok(()), "request {i} of {fits}");
    }
    assert_eq!(
        w.write(end),
        Err(HotError::Status(Status::ShouldWait)),
        "the next is over the capacity"
    );
    w.read(u);
    assert_eq!(w.write(end), Ok(()), "a read makes room for one");
    assert_eq!(w.write(end), Err(HotError::Status(Status::ShouldWait)));
}

/// Test 3: the reader's end closed: `PeerClosed`, nothing else; the credit of what was queued is the destruction's (nothing is charged for a request).
#[test]
fn a_request_to_a_closed_reader_is_refused_with_peer_closed() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = W::new();
    let j = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let (_k, u, end) = w.request_channel(j);
    assert_eq!(w.write(end), Ok(()));
    w.t.close(&mut w.own.cx(), u).unwrap();
    assert_eq!(w.write(end), Err(HotError::Status(Status::PeerClosed)));
    assert_eq!(w.used(j, Resource::IpcBytes), 0);
}

/// A kernel message on an end that kept no room is charged as any other, and is refused for the job's limit (`Quota`): the free request is the room kept's
/// only. (Mutation: `free` taken whether or not the room was kept: this test fails.)
#[test]
fn an_end_with_no_room_kept_still_charges_a_kernel_message() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = W::new();
    let mut l = Limits::UNLIMITED;
    // (room for one small message of the user's: the floor is made by it, and credited back by its read)
    l.ipc_bytes = (MSG_OVERHEAD + 4) as u64;
    let j = w.jobs.create(JobId::ROOT, l).unwrap();
    let mut q = Quota::new(&mut w.jobs, kcore::job::Payer::unpoliced(j));
    let (k, u) = ipc::channel_create_in(&mut w.own.cx(), &mut w.t, &mut q).unwrap();
    ipc::channel_write_in(&mut w.own.cx(), &mut w.t, k, b"abcd", &[], &mut w.jobs).unwrap();
    w.read(u);
    assert_eq!(w.used(j, Resource::IpcBytes), 0);
    let end = ipc::channel_end_obj(&w.own.reg, &w.t, k).unwrap();
    assert_eq!(
        w.write(end),
        Err(HotError::Status(Status::Quota)),
        "charged as any message"
    );
}
