//! IOMMU7: interrupt vectors run as the kernel runs them, each phase under its locks of the lock order (OBJ, then IOMMU, then FRAME:
//! INVARIANTS.md), on two harts that take their own file's messages and do their own work in it, a kernel thread, and a device that
//! sends its vector's message and runs the command queue; shuttle explores the schedules. Run with
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test iodomain_vectors_concurrency --target-dir target/shuttle
//! (`make os-models` does). Without the cfg this file is empty.
//!
//! The scenarios are those of the ticket: a revoke against a message in flight, a move against an acknowledgement, and a domain's
//! destruction against the notice interrupt. The property (IO10, 8.1): **a message never lands on a free identity**. An identity is
//! free only after the fence that covered every entry naming it completed and its hart retired it; the device checks, at the moment
//! the IOMMU sends each notice, that its identity is not free. At the end every identity, file frame and charge is back (M3), and the
//! negative control (the old identity of a move retired before the fence) is caught.
//!
//! ODV2: the harts' messages and the acknowledgements run **with no lock of the model** (`take_lockfree`, `ack_lockfree`: the kernel's own `notice_in` and
//! `ack_in` over the route words and the identity words, a view of the registry's shared part and a memory that gives the scheduler a point before each access),
//! as the interrupt path runs; the writers (grant, move, revoke, destruction, leak) are under the model's `obj` lock (`AIA`). Added scenarios: a revoke and a
//! destruction against acknowledgements; a destruction waits for the readers (`RouteWords::quiet`) before the files are freed, and a write to a freed frame
//! panics (`IoMem::strict`); a leak against an acknowledgement ends with the file disabled; the grant's end (`attach`) against a notice ends with D5 (fired
//! exactly when the enable bit is clear). Negative controls (each must fail its test): `fault-readers-uncounted`, `fault-leak-no-recheck`, `fault-attach-split-takes`
//! (kcore features) and the early retirement of a move (caught by the device's IO10 check).
#![cfg(shuttle)]

mod common;
mod iodomain_common;

use iodomain_common::*;
use iommucore::PhysMem64;
use kcore::handle::HandleTable;
use kcore::iodomain::*;
use kcore::iovec::{Harts, Moved, RState, Vectors};
use kcore::ipc::{self, KObj, Kobjs, Quota, VectorRef};
use kcore::job::{IoResource, JobId, Jobs};
use kcore::msiid::{MsiIds, Place, Route, Slot};
use kcore::object::{ObjId, Shared};
use kcore::observe::{Answer, View};
use kcore::timer::TimerSet;
use shuttle::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use shuttle::sync::{Arc, Mutex};
use shuttle::thread;
use std::collections::BTreeSet;

const DID: u32 = 4;
const HARTS: u16 = 2;
const NUM_IDS: u32 = 15;
const IMSIC: u64 = 0x2800_0000;
const K: u16 = 3;
const MESSAGES: usize = 3;

struct HState {
    here: u16,
    asked: BTreeSet<u16>,
}

impl Harts for HState {
    fn here(&self) -> Option<u16> {
        Some(self.here)
    }
    fn usable(&self, f: u16) -> bool {
        f < HARTS
    }
    fn leaving(&self, _f: u16) -> bool {
        false
    }
    fn open_here(&mut self, _id: u16) {}
    fn ask(&mut self, f: u16) {
        self.asked.insert(f);
    }
    fn file_page(&self, f: u16) -> u64 {
        IMSIC + u64::from(f) * 4096
    }
}

/// The state under the object lock (with the ledger reached inside it, as object quotas are).
struct Obj {
    objs: kcore::ipc::KOwned,
    table: HandleTable,
    ids: MsiIds,
    vecs: Vectors,
    harts: HState,
    jobs: Jobs,
}

struct Iommu {
    sim: iommucore::sim::Sim<'static, IoMem>,
    store: IoDomains,
}

struct Frames {
    mm: kcore::Mm<common::FakeMem>,
    counts: FrameCounts,
}

struct Kernel {
    mem: &'static IoMem,
    obj: Mutex<Obj>,
    iommu: Mutex<Iommu>,
    frames: Mutex<Frames>,
    /// Each hart's file: the identities a message is pending on (the IMSIC sets the bit; a leaf, as the hardware is).
    files: Mutex<[BTreeSet<u16>; HARTS as usize]>,
    /// The identities that are free, as of the last object-lock section (a leaf): what the device checks a notice against.
    free: Mutex<BTreeSet<Place>>,
    stop: AtomicBool,
    /// The device keeps sending until the machine stops (the negative control of a move's early retirement: the window is wide).
    keep_sending: AtomicBool,
    /// What the readers share with the writers (ODV2): the registry's shared part, the route words and the identity words.
    shared: std::sync::Arc<Shared<KObj>>,
    rw: Arc<kcore::iovec::RouteWords>,
    idw: Arc<kcore::msiid::IdWords>,
    /// The vector's interrupt file (its physical address), as granted.
    file: AtomicU64,
}

/// The memory a lock-free reader writes: the scheduler gets a point before each access, so the window between a reader's look at a route's word and its write to
/// the route's file is one the checker explores.
struct YieldMem<'a>(&'a IoMem);

impl PhysMem64 for YieldMem<'_> {
    fn read(&self, pa: u64) -> u64 {
        thread::yield_now();
        self.0.read(pa)
    }
    fn write(&self, pa: u64, value: u64) {
        thread::yield_now();
        self.0.write(pa, value)
    }
    fn fetch_or(&self, pa: u64, bits: u64) -> u64 {
        thread::yield_now();
        self.0.fetch_or(pa, bits)
    }
    fn fetch_and(&self, pa: u64, bits: u64) -> u64 {
        thread::yield_now();
        self.0.fetch_and(pa, bits)
    }
}

/// Run `f` as the interrupt path runs: over a view of the registry's shared part with an answer of the caller's own, holding no lock of the model.
fn lockfree<T>(k: &Kernel, f: impl FnOnce(&mut View<'_, KObj>, &YieldMem<'_>) -> T) -> T {
    let timers = TimerSet::new();
    let mut ans = Answer::new();
    ans.fit(&k.shared).unwrap();
    let mut v = View::new(&k.shared, &timers, &mut ans);
    f(&mut v, &YieldMem(k.mem))
}

/// A message on identity `p` of a vector, taken with no lock of the model (`notice_in`).
fn notice_lockfree(k: &Kernel, p: Place) {
    match k.idw.slot(p) {
        Some(
            Slot::Live {
                route: Route::Vector(_),
                ..
            }
            | Slot::Moved {
                route: Route::Vector(_),
                ..
            }
            | Slot::Retiring {
                route: Route::Vector(_),
                moved: true,
            },
        ) => {
            let _ = lockfree(k, |v, mem| {
                kcore::iovec::notice_in(&k.rw, &k.idw, v, mem, p)
            });
        }
        Some(Slot::Retiring { moved: false, .. }) => {}
        s => panic!("IO10: a message taken on {p:?}, which is {s:?}"),
    }
}

/// `interrupt_ack` of the vector's object, with no lock of the model (`ack_in`).
fn ack_lockfree(k: &Kernel, obj: ObjId, v: VectorRef) {
    let _ = lockfree(k, |view, mem| {
        kcore::iovec::ack_in(&k.rw, view, mem, obj, v)
    });
}

fn memory() -> &'static IoMem {
    thread_local! {
        static MEM: &'static IoMem = Box::leak(Box::new(IoMem::new()));
    }
    let m = MEM.with(|m| *m);
    m.clear();
    m.strict();
    m
}

impl Kernel {
    /// Publish the free identities (at the end of every section that can change them, before its locks go).
    fn publish(&self, o: &Obj) {
        let mut f = self.free.lock().unwrap();
        f.clear();
        for hart in 0..HARTS {
            for id in 2..=NUM_IDS as u16 {
                let p = Place { hart, id };
                if o.ids.slot(p) == Some(Slot::Free) {
                    f.insert(p);
                }
            }
        }
    }

    fn with_obj<T>(&self, here: u16, f: impl FnOnce(&mut Obj) -> T) -> T {
        let mut o = self.obj.lock().unwrap();
        o.harts.here = here;
        let r = f(&mut o);
        self.publish(&o);
        r
    }

    fn with_obj_iommu<T>(
        &self,
        here: u16,
        f: impl FnOnce(&mut Obj, &mut Iommu, &mut Frames) -> T,
    ) -> T {
        let mut o = self.obj.lock().unwrap();
        let mut i = self.iommu.lock().unwrap();
        let mut fr = self.frames.lock().unwrap();
        o.harts.here = here;
        let r = f(&mut o, &mut i, &mut fr);
        self.publish(&o);
        r
    }

    /// Wait (no lock held) for the fence the store holds for vector `k` of `d`.
    fn wait_vector(&self, d: DomainId, k: u16) {
        loop {
            let done = {
                let mut g = self.iommu.lock().unwrap();
                let Iommu { sim, store } = &mut *g;
                match store.vector_ticket(d, k) {
                    None => true,
                    Some(t) => store.poll(sim, t) == Fence::Done,
                }
            };
            if done {
                return;
            }
            thread::yield_now();
        }
    }
}

/// Hart `f` takes the messages pending in its file, then does the work it was asked to (open, retire): one object-lock section, as
/// the kernel's `deliver` is. A retiring identity's pending message is taken first (8.1).
fn hart_step(k: &Kernel, f: u16) {
    // (the messages are taken with no lock of the model, as the interrupt path takes them: ODV2)
    let pending: Vec<u16> = std::mem::take(&mut k.files.lock().unwrap()[usize::from(f)])
        .into_iter()
        .collect();
    for id in pending {
        notice_lockfree(k, Place { hart: f, id });
    }
    k.with_obj(f, |o| {
        if !o.harts.asked.remove(&f) {
            return;
        }
        for id in 2..=o.ids.num_ids() {
            let p = Place { hart: f, id };
            match o.ids.slot(p) {
                Some(Slot::Opening { .. }) => {
                    let _ = o.ids.opened(p);
                }
                Some(Slot::Retiring { .. }) => {
                    // (read and clear the pending bit, delivering it to the route, then close)
                    if k.files.lock().unwrap()[usize::from(f)].remove(&id) {
                        take_one(o, k.mem, p);
                    }
                    if let Some((Route::Vector(n), _)) = o.ids.retired(p) {
                        o.vecs.retired(&o.ids, n);
                    }
                }
                _ => {}
            }
        }
        while let Some(job) = o.vecs.take_spent() {
            credit_vector(&mut o.jobs, job);
        }
    });
}

fn take_one(o: &mut Obj, mem: &IoMem, p: Place) {
    match o.ids.slot(p) {
        Some(
            Slot::Live {
                route: Route::Vector(_),
                ..
            }
            | Slot::Moved {
                route: Route::Vector(_),
                ..
            }
            | Slot::Retiring {
                route: Route::Vector(_),
                moved: true,
            },
        ) => {
            let _ = kcore::iovec::notice_in(
                &o.vecs.words(),
                &o.ids.words(),
                &mut o.objs.cx().view(),
                mem,
                p,
            );
        }
        Some(Slot::Retiring { moved: false, .. }) => {}
        s => panic!("IO10: a message taken on {p:?}, which is {s:?}"),
    }
}

/// The device: runs the command queue and sends its vector's message (data 1) `MESSAGES` times; every notice the IOMMU sends is
/// checked against the free identities at that moment and lands in its hart's file.
fn device(k: Arc<Kernel>) {
    let mut seen = 0;
    let mut sent = 0;
    while !k.stop.load(Ordering::Acquire) {
        {
            let mut g = k.iommu.lock().unwrap();
            // (the message first: it may meet an entry the IOMMU still holds from before a rewrite whose invalidation is queued)
            if sent < MESSAGES || k.keep_sending.load(Ordering::Acquire) {
                let _ = g.sim.write(DID, IoDomains::vector_address(K), 1);
                sent += 1;
            }
            while let Some(d) = g.sim.deliveries().get(seen).copied() {
                seen += 1;
                let p = Place {
                    hart: ((d.page - IMSIC) / 4096) as u16,
                    id: d.identity as u16,
                };
                assert!(
                    !k.free.lock().unwrap().contains(&p),
                    "IO10: the IOMMU sent a notice to {p:?}, a free identity"
                );
                k.files.lock().unwrap()[usize::from(p.hart)].insert(p.id);
            }
        }
        thread::yield_now();
        k.iommu.lock().unwrap().sim.process_commands();
        thread::yield_now();
    }
}

fn hart(k: Arc<Kernel>, f: u16) {
    while !k.stop.load(Ordering::Acquire) {
        hart_step(&k, f);
        thread::yield_now();
    }
}

struct Setup {
    k: Arc<Kernel>,
    d: DomainId,
    v: VectorRef,
    obj: ObjId,
    h: abi::Handle,
    base_free: usize,
    /// Free frames with the domain made and no vector yet.
    dom_free: usize,
    free_ids: u64,
}

/// A domain for `DID` and vector `K` granted (placed on hart 0, the caller), its object armed.
fn setup() -> Setup {
    setup_with(true)
}

/// [`setup`], with the grant's end (`attach`) left for the caller when `attach_now` is false: the object is made, not armed.
fn setup_with(attach_now: bool) -> Setup {
    let mem = memory();
    let mut w = World::with_frames(mem, false, 512, false);
    let base_free = w.mm.db.free_count();
    let d = ready(&mut w, DID, JobId::ROOT);
    let dom_free = w.mm.db.free_count();
    let ids = MsiIds::with_routes(usize::from(HARTS), NUM_IDS, 64).unwrap();
    let free_ids = ids.free_total();
    // (each object's slot is under a lock of its own, the checker's: the readers take it with no lock of the model beside it, as the kernel's `OBJ` is)
    let objs = kcore::ipc::KOwned::new();
    let vecs = Vectors::new(64).unwrap();
    let (shared, rw, idw) = (objs.reg.shared().clone(), vecs.words(), ids.words());
    let World {
        sim,
        store,
        mm,
        jobs,
        counts,
        ..
    } = w;
    let k = Arc::new(Kernel {
        mem,
        obj: Mutex::new(Obj {
            objs,
            table: HandleTable::new(1000),
            ids,
            vecs,
            harts: HState {
                here: 0,
                asked: BTreeSet::new(),
            },
            jobs,
        }),
        iommu: Mutex::new(Iommu { sim, store }),
        frames: Mutex::new(Frames { mm, counts }),
        files: Mutex::new(Default::default()),
        free: Mutex::new(BTreeSet::new()),
        stop: AtomicBool::new(false),
        keep_sending: AtomicBool::new(false),
        shared,
        rw,
        idw,
        file: AtomicU64::new(0),
    });
    let v = k.with_obj(0, |o| {
        charge_vector(&mut o.jobs, JobId::ROOT).unwrap();
        o.vecs
            .grant_begin(&mut o.ids, &mut o.harts, d, K, JobId::ROOT)
            .unwrap()
    });
    let t = k.with_obj_iommu(0, |o, i, f| {
        let Obj {
            ids, vecs, harts, ..
        } = o;
        let Iommu { sim, store } = i;
        let mut fr = DbFrames {
            db: &mut f.mm.db,
            mem,
            counts: &mut f.counts,
            fail: None,
        };
        store.with_io(sim, |s| vecs.grant_write(ids, harts, s, mem, &mut fr, v))
    });
    assert!(t.is_ok(), "placed on the calling hart: open at once");
    k.iommu.lock().unwrap().sim.process_commands();
    k.wait_vector(d, K);
    let (obj, h) = k.with_obj_iommu(0, |o, i, _| {
        assert_eq!(
            {
                let Iommu { sim, store } = &mut *i;
                store.with_io(sim, |s| o.vecs.fenced(&mut o.ids, &mut o.harts, s, v))
            },
            Ok(true)
        );
        let (h, obj) = ipc::vector_object_create_in(
            &mut o.objs.cx(),
            &mut o.table,
            v,
            &mut Quota::new(&mut o.jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
        )
        .unwrap();
        if attach_now {
            assert_eq!(
                o.vecs.attach(&mut o.objs.cx().view(), mem, v, obj),
                kcore::iovec::Attached::Done
            );
        }
        (obj, h)
    });
    if attach_now {
        k.file.store(k.rw.read(v.n).unwrap().file, Ordering::SeqCst);
    }
    Setup {
        k,
        d,
        v,
        obj,
        h,
        base_free,
        dom_free,
        free_ids,
    }
}

/// The grant's end, as the kernel's `interrupt_create` of a vector does it: the object attached and the file armed, under the model's `obj` lock (`AIA`).
fn attach(k: &Kernel, s: &Setup) {
    // (the file's accesses give the scheduler a point each: a notice can come between the arm and the fire, if they are two takes)
    let ok = k.with_obj(0, |o| {
        o.vecs
            .attach(&mut o.objs.cx().view(), &YieldMem(k.mem), s.v, s.obj)
    });
    assert_eq!(ok, kcore::iovec::Attached::Done);
    k.file
        .store(k.rw.read(s.v.n).unwrap().file, Ordering::SeqCst);
}

/// Acknowledgements of the vector's object, with no lock of the model, until the machine stops.
fn spawn_acker(s: &Setup) -> thread::JoinHandle<()> {
    let (k, obj, v) = (s.k.clone(), s.obj, s.v);
    thread::spawn(move || {
        while !k.stop.load(Ordering::Acquire) {
            ack_lockfree(&k, obj, v);
            thread::yield_now();
        }
    })
}

fn spawn_machine(s: &Setup) -> Vec<thread::JoinHandle<()>> {
    let mut out = vec![];
    let k = s.k.clone();
    out.push(thread::spawn(move || device(k)));
    for f in 0..HARTS {
        let k = s.k.clone();
        out.push(thread::spawn(move || hart(k, f)));
    }
    out
}

/// Stop the machine, take what is left (the queue run, every hart's file and work), and check the counts.
fn finish(s: Setup, machine: Vec<thread::JoinHandle<()>>, live: u64, destroyed: bool) {
    let k = &s.k;
    k.stop.store(true, Ordering::Release);
    for t in machine {
        t.join().unwrap();
    }
    for _ in 0..4 {
        k.iommu.lock().unwrap().sim.process_commands();
        for f in 0..HARTS {
            k.obj.lock().unwrap().harts.asked.insert(f);
            hart_step(k, f);
        }
    }
    let o = k.obj.lock().unwrap();
    let c = o.vecs.counts();
    assert_eq!((c.dead, c.leaked), (0, 0), "{c:?}");
    assert_eq!(
        o.ids.free_total(),
        s.free_ids - live,
        "every identity but the live vector's is free"
    );
    assert_eq!(
        o.jobs.io_usage(JobId::ROOT, IoResource::Vectors),
        Some(live),
        "J1: the vector charge"
    );
    if live == 0 {
        let want = if destroyed { s.base_free } else { s.dom_free };
        assert_eq!(
            k.frames.lock().unwrap().mm.db.free_count(),
            want,
            "M3: the file frame is back (and the domain's, if destroyed)"
        );
    }
}

/// Revoke steps: the last handle (OBJ, then IOMMU: enable off, entry invalid, invalidation and fence queued), the wait with no lock,
/// then the file and the identity (OBJ, IOMMU, FRAME), and the retirement by its hart.
fn revoke(k: &Kernel, s: &Setup) {
    let here = 1;
    k.with_obj_iommu(here, |o, i, _| {
        o.table.close(&mut o.objs.cx(), s.h).unwrap();
        for dead in o.objs.cx().take_cleanups() {
            let KObj::Interrupt(x) = dead else { panic!() };
            let Iommu { sim, store } = i;
            let vecs = &mut o.vecs;
            assert!(store
                .with_io(sim, |st| vecs.revoke_begin(st, k.mem, x.vector.unwrap()))
                .is_some());
        }
    });
    thread::yield_now();
    k.wait_vector(s.d, K);
    let r = k.with_obj_iommu(here, |o, i, f| {
        let Obj {
            ids, vecs, harts, ..
        } = o;
        let mut fr = DbFrames {
            db: &mut f.mm.db,
            mem: k.mem,
            counts: &mut f.counts,
            fail: None,
        };
        i.store.with_io(&mut i.sim, |st| {
            vecs.revoke_end(ids, harts, st, k.mem, &mut fr, s.v)
        })
    });
    assert_eq!(r, Ok(()));
    while k.with_obj(here, |o| o.vecs.state(s.v).is_some()) {
        thread::yield_now();
    }
}

/// A move to hart `to` (`interrupt_deliver_here`): the new identity opened by its hart, the entry rewritten (OBJ, IOMMU), the fence
/// waited for with no lock, then `fenced` asks the old hart to retire the old identity. `early`: the negative control's bug, the old
/// identity drained and retired before the fence, while the device keeps sending through the entry the IOMMU may still hold.
fn move_to(k: &Kernel, s: &Setup, to: u16, early: bool) {
    if early {
        k.keep_sending.store(true, Ordering::Release);
    }
    let m = k.with_obj(to, |o| o.vecs.move_here(&mut o.ids, &mut o.harts, s.v));
    if m != Ok(Moved::Retarget) {
        return;
    }
    let queued = loop {
        let r = k.with_obj_iommu(to, |o, i, _| {
            let Obj {
                ids, vecs, harts, ..
            } = o;
            let Iommu { sim, store } = i;
            store.with_io(sim, |st| vecs.retarget_begin(ids, harts, st, k.mem, s.v))
        });
        if r != Err(IoError::NotDone) {
            break r;
        }
        thread::yield_now();
    };
    assert!(matches!(queued, Ok(Some(_))), "{queued:?}");
    if early {
        k.with_obj(to, |o| {
            let old: Vec<Place> = o
                .ids
                .places_of(Route::Vector(s.v.n))
                .filter(|(_, sl)| matches!(sl, Slot::Moved { .. }))
                .map(|(p, _)| p)
                .collect();
            for p in old {
                // (drained, and retired by its hart at once: the control's bug is the retirement, not the hart's being slow to make it)
                o.ids.drained(p);
                o.ids.retired(p);
            }
        });
    }
    thread::yield_now();
    k.wait_vector(s.d, K);
    let f = k.with_obj_iommu(to, |o, i, _| {
        let Iommu { sim, store } = &mut *i;
        store.with_io(sim, |st| o.vecs.fenced(&mut o.ids, &mut o.harts, st, s.v))
    });
    assert_eq!(f, Ok(true));
}

/// 10.6: the destruction's fence waited for with no lock, then the routes ended (OBJ) before the store hands the files back (IOMMU),
/// and the release (FRAME, the ledger).
fn destroy(k: &Kernel, s: &Setup) {
    let x = {
        let mut g = k.iommu.lock().unwrap();
        let Iommu { sim, store } = &mut *g;
        store.destroy(k.mem, sim, s.d).unwrap()
    };
    loop {
        let done = {
            let mut g = k.iommu.lock().unwrap();
            let Iommu { sim, store } = &mut *g;
            store.poll(sim, x.ticket()) == Fence::Done
        };
        if done {
            break;
        }
        thread::yield_now();
    }
    let det = k.with_obj_iommu(0, |o, i, _| {
        if i.store.destroy_done(&x) {
            o.vecs.domain_gone(&mut o.ids, &mut o.harts, x.domain());
        }
        i.store.destroy_complete(k.mem, &x)
    });
    let mut det = det.unwrap().unwrap();
    assert!(det.next_record().is_none());
    // (the routes have ended: a notice or an acknowledgement that read a route's word before is still inside its file operation. The files are freed after it:
    // `ksys`' `wait_readers_gone`)
    while !k.rw.quiet() {
        thread::yield_now();
    }
    let mut o = k.obj.lock().unwrap();
    let mut f = k.frames.lock().unwrap();
    let Frames { mm, counts } = &mut *f;
    let mut fr = DbFrames {
        db: &mut mm.db,
        mem: k.mem,
        counts,
        fail: None,
    };
    while !det.step(k.mem, &mut fr) {}
    let strays = det.finish(k.mem, &mut fr, &mut o.jobs);
    drop(f);
    k.publish(&o);
    drop(o);
    k.iommu.lock().unwrap().store.count_strays(strays);
    k.iommu.lock().unwrap().store.destroy_released();
}

const SCHEDULES: usize = 3000;

#[test]
fn shuttle_revoke_against_a_message_in_flight() {
    shuttle::check_random(
        || {
            let s = setup();
            let mut m = spawn_machine(&s);
            m.push(spawn_acker(&s));
            revoke(&s.k, &s);
            assert_eq!(s.k.obj.lock().unwrap().vecs.state(s.v), None);
            finish(s, m, 0, false);
        },
        SCHEDULES,
    );
}

#[test]
fn shuttle_move_against_an_acknowledgement() {
    shuttle::check_random(
        || {
            let s = setup();
            let m = spawn_machine(&s);
            let (k, obj, v) = (s.k.clone(), s.obj, s.v);
            let t = thread::spawn(move || {
                for _ in 0..3 {
                    ack_lockfree(&k, obj, v);
                    thread::yield_now();
                }
            });
            move_to(&s.k, &s, 1, false);
            t.join().unwrap();
            {
                let o = s.k.obj.lock().unwrap();
                assert_eq!(o.vecs.state(s.v), Some(RState::Live));
                assert_eq!(o.vecs.current(&o.ids, s.v).map(|(p, _)| p.hart), Some(1));
            }
            finish(s, m, 1, false);
        },
        SCHEDULES,
    );
}

#[test]
fn shuttle_destroy_against_the_notice_interrupt() {
    shuttle::check_random(
        || {
            let s = setup();
            // (messages keep coming while the domain is destroyed: a notice or an acknowledgement is in flight whenever the routes end)
            s.k.keep_sending.store(true, Ordering::Release);
            let mut m = spawn_machine(&s);
            m.push(spawn_acker(&s));
            destroy(&s.k, &s);
            // (the oracle bites: the file's frame is freed, and a write to it panics)
            let (mem, file) = (s.k.mem, s.k.file.load(Ordering::SeqCst));
            assert!(
                std::panic::catch_unwind(|| mem.write(file, 0)).is_err(),
                "the destroyed domain's file frame is marked freed"
            );
            {
                let o = s.k.obj.lock().unwrap();
                assert!(
                    o.objs.with_obj(s.obj, |x| matches!(x, KObj::Interrupt(_))) == Some(true),
                    "the handle stays, dead"
                );
            }
            finish(s, m, 0, true);
        },
        SCHEDULES,
    );
}

/// The negative control: a move that retires the old identity before its entry's fence (the IOMMU may still hold the old entry, and
/// the device keeps sending). The device's check (or a hart's, on the identity it finds free) must catch the notice on the freed identity: the oracle of the
/// positive tests, through some schedule.
#[test]
#[should_panic(expected = "IO10")]
fn shuttle_negative_control_retiring_before_the_fence_is_caught() {
    let model = || {
        let s = setup();
        let m = spawn_machine(&s);
        move_to(&s.k, &s, 1, true);
        finish(s, m, 1, false);
    };
    shuttle::check_random(model, SCHEDULES);
}

/// What a file looks like to D5 (the object's flag and the file's enable bit), read at the end: the object has fired exactly when the file is disabled.
fn d5(s: &Setup) {
    let o = s.k.obj.lock().unwrap();
    let fired = ipc::interrupt_fired(&o.objs.reg, s.obj);
    let f = iommucore::msi::Mrif::new(s.k.file.load(Ordering::SeqCst)).unwrap();
    let enabled = f.is_enabled(s.k.mem, kcore::iodomain::VECTOR_DATA).unwrap();
    assert_eq!(
        fired, !enabled,
        "D5: the object's fired flag ({fired}) and the file's enable bit ({enabled}) disagree"
    );
}

/// The grant's end against a message: the file armed and the object fired for a message that came before, in one take of the object's lock.
#[test]
fn shuttle_attach_against_a_notice() {
    shuttle::check_random(
        || {
            let s = setup_with(false);
            s.k.keep_sending.store(true, Ordering::Release);
            let mut m = spawn_machine(&s);
            m.push(spawn_acker(&s));
            attach(&s.k, &s);
            // (the device's messages are all sent and taken, and the last acknowledgement made, before the check)
            s.k.stop.store(true, Ordering::Release);
            for t in m {
                t.join().unwrap();
            }
            for f in 0..HARTS {
                s.k.obj.lock().unwrap().harts.asked.insert(f);
                hart_step(&s.k, f);
            }
            d5(&s);
            // (revoke it, so the counts at the end are the machine's: not checked here)
        },
        SCHEDULES,
    );
}

/// A memory whose first access waits (a reader that read the route's word and was then slow: a straggler) until its file's frame is freed, or the gate opens
/// (the bound: a destruction that waits for the reader leaves the frame alone until the reader is done).
struct GateMem<'a> {
    inner: &'a IoMem,
    file: u64,
    reached: &'a AtomicBool,
    gate: &'a AtomicBool,
}

impl GateMem<'_> {
    fn first(&self) {
        if !self.reached.swap(true, Ordering::SeqCst) {
            while !(self.gate.load(Ordering::SeqCst) || self.inner.is_freed(self.file)) {
                thread::yield_now();
            }
        }
    }
}

impl PhysMem64 for GateMem<'_> {
    fn read(&self, pa: u64) -> u64 {
        self.first();
        self.inner.read(pa)
    }
    fn write(&self, pa: u64, value: u64) {
        self.first();
        self.inner.write(pa, value)
    }
    fn fetch_or(&self, pa: u64, bits: u64) -> u64 {
        self.first();
        self.inner.fetch_or(pa, bits)
    }
    fn fetch_and(&self, pa: u64, bits: u64) -> u64 {
        self.first();
        self.inner.fetch_and(pa, bits)
    }
}

/// A thread that runs the IOMMU's command queue until the machine stops (the fence of a destruction needs it), and no device.
fn spawn_queue_runner(s: &Setup) -> thread::JoinHandle<()> {
    let k = s.k.clone();
    thread::spawn(move || {
        while !k.stop.load(Ordering::Acquire) {
            k.iommu.lock().unwrap().sim.process_commands();
            thread::yield_now();
        }
    })
}

/// A destruction against a notice that read the route's word before the routes ended and then stalled (a reader slow to write the file): the destruction waits
/// for it (`RouteWords::quiet`) before it frees the file, so the reader never writes a freed frame (a write to one panics: `IoMem::strict`). The negative control
/// `fault-readers-uncounted` (readers not counted) must fail this.
#[test]
fn shuttle_destroy_waits_for_a_reader_that_read_the_route_before() {
    shuttle::check_random(
        || {
            let s = setup();
            let runner = spawn_queue_runner(&s);
            let reached = Arc::new(AtomicBool::new(false));
            let gate = Arc::new(AtomicBool::new(false));
            let (p, _) =
                s.k.with_obj(0, |o| o.vecs.current(&o.ids, s.v))
                    .expect("the vector has an identity");
            let reader = {
                let (k, reached, gate) = (s.k.clone(), reached.clone(), gate.clone());
                thread::spawn(move || {
                    let mem = GateMem {
                        inner: k.mem,
                        file: k.file.load(Ordering::SeqCst),
                        reached: &reached,
                        gate: &gate,
                    };
                    let r = lockfree(&k, |v, _| {
                        kcore::iovec::notice_in(&k.rw, &k.idw, v, &mem, p)
                    });
                    assert!(r.is_some());
                })
            };
            while !reached.load(Ordering::SeqCst) {
                thread::yield_now();
            }
            // (the reader is inside its file operation, before its first access; the gate opens a little later, at whatever point of the destruction)
            // (the bound: the gate opens after a long while, so that a destruction that waits for the reader ends)
            let opener = {
                let gate = gate.clone();
                thread::spawn(move || {
                    for _ in 0..3000 {
                        thread::yield_now();
                    }
                    gate.store(true, Ordering::SeqCst);
                })
            };
            destroy(&s.k, &s);
            opener.join().unwrap();
            reader.join().unwrap();
            s.k.stop.store(true, Ordering::Release);
            runner.join().unwrap();
        },
        SCHEDULES,
    );
}

/// A memory that, at the grant's end, lets a message arrive in the middle of the arm: after the first change of the file (the enable bit) the message's
/// pending bit is set and `msg` is raised (the notice that follows it is another thread's).
struct InjectMem<'a> {
    inner: &'a IoMem,
    done: AtomicBool,
    msg: &'a AtomicBool,
}

impl InjectMem<'_> {
    fn after(&self, pa: u64) {
        if !self.done.swap(true, Ordering::SeqCst) {
            // (`pa` is the enable word of identity 1: the pending word is the one before it)
            self.inner
                .fetch_or(pa - 8, 1 << kcore::iodomain::VECTOR_DATA);
            self.msg.store(true, Ordering::SeqCst);
        }
    }
}

impl PhysMem64 for InjectMem<'_> {
    fn read(&self, pa: u64) -> u64 {
        thread::yield_now();
        self.inner.read(pa)
    }
    fn write(&self, pa: u64, value: u64) {
        thread::yield_now();
        self.inner.write(pa, value)
    }
    fn fetch_or(&self, pa: u64, bits: u64) -> u64 {
        thread::yield_now();
        let old = self.inner.fetch_or(pa, bits);
        self.after(pa);
        old
    }
    fn fetch_and(&self, pa: u64, bits: u64) -> u64 {
        thread::yield_now();
        self.inner.fetch_and(pa, bits)
    }
}

/// T346 (OD160): schedules known to show a planted fault, run before the random search so that the fault's negative control is caught on every run, not on
/// most (`fault-attach-split-takes` was missed on 2 of 15 runs). Each seed is one schedule of shuttle's random scheduler: the one it prints as "failing seed" when a run catches the
/// fault, replayed with `check_random_with_seed(.., seed, 1)`. Without the fault they are a few more schedules of the search. When a change moves the schedules
/// and the control is no longer caught (`scripts/neg_control.sh` says so), run the control's command with the fault, take the "failing seed" lines from its output
/// and put them here.
fn known_schedules(f: impl Fn() + Send + Sync + 'static, seeds: &[u64]) {
    let f = Arc::new(f);
    for &seed in seeds {
        let f = f.clone();
        shuttle::check_random_with_seed(move || f(), seed, 1);
    }
}

/// The grant's end with a message arriving in the middle of the arm (after the enable bit is set, before the pending bit is taken), and its notice on
/// another hart: whichever of the two fires the object, the object has fired exactly when the file is disabled (D5). The negative control
/// `fault-attach-split-takes` (the arm and the fire in two takes) must fail this.
#[test]
fn shuttle_attach_with_a_message_in_the_arm() {
    let model = || {
        let s = setup_with(false);
        let msg = Arc::new(AtomicBool::new(false));
        let (p, _) =
            s.k.with_obj(0, |o| o.vecs.current(&o.ids, s.v))
                .expect("the vector has an identity");
        let notice = {
            let (k, msg) = (s.k.clone(), msg.clone());
            thread::spawn(move || {
                while !msg.load(Ordering::SeqCst) {
                    thread::yield_now();
                }
                notice_lockfree(&k, p);
            })
        };
        let ok = s.k.with_obj(0, |o| {
            let mem = InjectMem {
                inner: s.k.mem,
                done: AtomicBool::new(false),
                msg: &msg,
            };
            o.vecs.attach(&mut o.objs.cx().view(), &mem, s.v, s.obj)
        });
        assert_eq!(ok, kcore::iovec::Attached::Done);
        s.k.file
            .store(s.k.rw.read(s.v.n).unwrap().file, Ordering::SeqCst);
        notice.join().unwrap();
        d5(&s);
    };
    known_schedules(
        model,
        &[
            2800315620642176401,
            7759713452976504287,
            14708241751642529153,
            10276446380192493814,
            17446678913546414031,
            17459181969329381623,
            // (the io-vmo-async epic moved them again: ten more, found by replaying 30,000 seeds one schedule each, about one in 2,500)
            10383044421002099391,
            2327703059124228231,
            12468069171038163068,
            7717529270655269379,
            5604237065121416995,
            14569810502733388875,
            7259220649779173507,
            15894586620384190101,
            4921939841627808740,
            3400223118659728367,
        ],
    ); // (`fault-attach-split-takes`; taken again after ODV4's route words (`aim`) moved the schedules)
    shuttle::check_random(model, SCHEDULES);
}

/// A leak (IO8) against an acknowledgement: the file is disabled at the end whatever the reader did, and a leaked vector sends no notice for ever (8.4).
#[test]
fn shuttle_leak_against_an_acknowledgement() {
    shuttle::check_random(
        || {
            let s = setup();
            let mut m = spawn_machine(&s);
            m.push(spawn_acker(&s));
            thread::yield_now();
            s.k.with_obj_iommu(1, |o, i, _| o.vecs.domain_leaked(s.k.mem, s.d));
            s.k.stop.store(true, Ordering::Release);
            for t in m {
                t.join().unwrap();
            }
            let f = iommucore::msi::Mrif::new(s.k.file.load(Ordering::SeqCst)).unwrap();
            assert!(
                !f.is_enabled(s.k.mem, kcore::iodomain::VECTOR_DATA).unwrap(),
                "a leaked vector's file is disabled (8.4: it cannot flood)"
            );
        },
        SCHEDULES,
    );
}
