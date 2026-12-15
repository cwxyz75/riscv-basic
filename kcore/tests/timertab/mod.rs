//! The timers as the table-level tests drive them (OSP4), by slot number: the real parts the kernel runs, put together the way `kcore::ipc`'s timer calls put
//! them together, with no registry around them. The bodies are `kcore::timer::Timer`s (an object's body under its lock is its place in a vector here: the
//! tests are one thread), the queues are `kcore::timer::Queues` over the host's per-hart locks, the CPU list is the `TimerSet`'s. Expiry is the kernel's two
//! steps: `Queues::pop` under the hart's queue lock, then `Timer::raise` of each with the generation it popped. A slot number is the object's index, never
//! reused (an object id does not come back).
#![allow(dead_code)] // (each test uses its own part of it)

use kcore::object::ObjId;
use kcore::timer::{
    CpuSource, CpuSubject, Popped, Queues, Reading, Spec, Subject, Timer, TimerSet, BATCH,
};
use std::sync::Arc;

/// The object id of slot `s`.
pub fn id(s: u32) -> ObjId {
    ObjId::from_words([u64::from(s), 0]).unwrap()
}

pub struct Tab {
    pub ts: TimerSet,
    pub qs: Arc<Queues>,
    pub bodies: Vec<Option<Timer>>,
}

/// The hints of a `Tab`'s queues (read with no lock).
#[derive(Clone)]
pub struct Hs(pub Arc<Queues>);

impl Hs {
    pub fn due(&self, hart: usize, now: u64) -> bool {
        self.0.hints().due(hart, now)
    }
    pub fn hard(&self, hart: usize) -> Option<u64> {
        self.0.hints().hard(hart)
    }
}

impl Tab {
    pub fn new(harts: usize) -> Tab {
        let mut ts = TimerSet::new();
        ts.set_harts(harts).unwrap();
        let qs = ts.queues().unwrap().clone();
        Tab {
            ts,
            qs,
            bodies: Vec::new(),
        }
    }
    pub fn hints(&self) -> Hs {
        Hs(self.qs.clone())
    }
    pub fn set_cpu_source(&mut self, src: &'static dyn CpuSource) {
        self.ts.set_cpu_source(src);
    }
    fn body(&mut self, s: u32) -> &mut Timer {
        self.bodies[s as usize].as_mut().unwrap()
    }
    /// `timer_create`: the room, then the body, then its entry.
    pub fn alloc(&mut self, hart: usize, slack: u64) -> Result<u32, abi::status::Status> {
        self.ts.reserve()?;
        let s = self.bodies.len() as u32;
        let mut t = Timer::new(hart, slack);
        t.enter(&self.qs, id(s));
        self.bodies.push(Some(t));
        Ok(s)
    }
    /// `timer_set` on the monotonic clock.
    pub fn set(&mut self, s: u32, hart: usize, now: u64, spec: Spec) -> bool {
        let qs = self.qs.clone();
        let t = self.body(s);
        let was = t.cpu_wait().map(|w| w.subject);
        let c = t.set(&qs, id(s), hart, now, spec);
        self.ts.cpu_sync_snapshot(id(s), was, None, None);
        c
    }
    /// `timer_set` on a CPU clock.
    pub fn set_cpu(
        &mut self,
        s: u32,
        spec: Spec,
        sub: CpuSubject,
    ) -> Result<bool, abi::status::Status> {
        let plan = self.ts.cpu_plan(id(s), spec, sub)?;
        let qs = self.qs.clone();
        let t = self.body(s);
        let was = t.cpu_wait().map(|w| w.subject);
        let c = t.set_cpu(&qs, id(s), spec, plan);
        let w = t.cpu_wait();
        self.ts.cpu_sync_snapshot(id(s), was, w, Some(&plan));
        Ok(c)
    }
    pub fn cancel(&mut self, s: u32) -> bool {
        let qs = self.qs.clone();
        let t = self.body(s);
        let was = t.cpu_wait().map(|w| w.subject);
        let c = t.cancel(&qs, id(s));
        let w = t.cpu_wait();
        self.ts.cpu_sync_snapshot(id(s), was, w, None);
        c
    }
    pub fn take(&mut self, s: u32, now: u64) -> (u64, bool) {
        let h = self.hart_of(s).unwrap();
        self.take_on(s, h, now)
    }
    pub fn take_on(&mut self, s: u32, hart: usize, now: u64) -> (u64, bool) {
        let qs = self.qs.clone();
        let t = self.body(s);
        let was = t.cpu_wait().map(|w| w.subject);
        let r = t.take_on(&qs, id(s), hart, now);
        let w = t.cpu_wait();
        self.ts.cpu_sync_snapshot(id(s), was, w, None);
        r
    }
    /// What the registry does when a timer's object is destroyed (`TimerSet::destroy`).
    pub fn destroy(&mut self, s: u32) {
        let t = self.bodies[s as usize].take().unwrap();
        self.ts.destroy(id(s), &t);
    }
    /// The second step for one popped timer (none if it is gone).
    pub fn raise(&mut self, p: Popped, now: u64) -> bool {
        let qs = self.qs.clone();
        match self.bodies.get_mut(p.obj.to_words()[0] as usize) {
            Some(Some(t)) => t.raise(&qs, p.obj, p.gen, now),
            _ => false,
        }
    }
    /// Both steps of an expiry: the pop, then each raise; the timers raised in `out`.
    pub fn expire(&mut self, hart: usize, now: u64, out: &mut [Option<ObjId>]) -> usize {
        let mut popped = [None::<Popped>; BATCH];
        let k = self.qs.pop(hart, now, &mut popped[..out.len().min(BATCH)]);
        let mut n = 0;
        for p in popped.iter().take(k).flatten() {
            if self.raise(*p, now) {
                out[n] = Some(p.obj);
                n += 1;
            }
        }
        n
    }
    /// `cpu_timers_expire`: the CPU list's pop, then each raise and the list after it; the timers raised in `out`.
    pub fn expire_cpu(&mut self, out: &mut [Option<ObjId>]) -> usize {
        self.expire_cpu_for(kcore::cpuclock::CpuHits::all(), out)
    }
    /// `expire_cpu` for the buckets a hit names.
    pub fn expire_cpu_for(
        &mut self,
        hits: kcore::cpuclock::CpuHits,
        out: &mut [Option<ObjId>],
    ) -> usize {
        self.expire_cpu_again(hits, out).0
    }
    /// `expire_cpu_for`, and the hit the interrupt raises again (KLIM2: subjects with timers still due, a walk not finished).
    pub fn expire_cpu_again(
        &mut self,
        hits: kcore::cpuclock::CpuHits,
        out: &mut [Option<ObjId>],
    ) -> (usize, kcore::cpuclock::CpuHits) {
        let mut popped = [None::<Popped>; BATCH];
        let (k, again) = self
            .ts
            .expire_cpu_again(hits, &mut popped[..out.len().min(BATCH)]);
        let mut n = 0;
        for p in popped.iter().take(k).flatten() {
            let Some(Some(t)) = self.bodies.get_mut(p.obj.to_words()[0] as usize) else {
                continue;
            };
            let was = t.cpu_wait().map(|w| w.subject);
            let up = t.raise_cpu(p.gen, p.gone);
            let w = t.cpu_wait();
            self.ts.cpu_sync_snapshot(p.obj, was, w, None);
            if up {
                out[n] = Some(p.obj);
                n += 1;
            }
        }
        (n, again)
    }
    /// `cpu_subject_gone`, one batch: the timers raised in `out`; a full `out` means more may remain.
    pub fn subject_gone(&mut self, sub: Subject, out: &mut [Option<ObjId>]) -> usize {
        let mut popped = [None::<Popped>; BATCH];
        let k = self
            .ts
            .subject_gone(sub, &mut popped[..out.len().min(BATCH)]);
        let mut n = 0;
        for p in popped.iter().take(k).flatten() {
            let Some(Some(t)) = self.bodies.get_mut(p.obj.to_words()[0] as usize) else {
                continue;
            };
            if t.raise_gone(p.gen) {
                out[n] = Some(p.obj);
                n += 1;
            }
        }
        debug_assert_eq!(n, k, "a timer the list named was not raised");
        k
    }
    pub fn migrate(&mut self, from: usize, to: usize, budget: usize) -> usize {
        if from == to {
            return self.qs.homed(from);
        }
        let qs = self.qs.clone();
        for _ in 0..budget {
            let Some(o) = qs.last_on(from) else { break };
            assert!(self.body(o.to_words()[0] as u32).carry(&qs, o, from, to));
        }
        qs.homed(from)
    }
    pub fn clock_time(&self, s: u32, mono: u64) -> u64 {
        match self.bodies.get(s as usize) {
            Some(Some(t)) => self.ts.clock_time(t, mono),
            _ => mono,
        }
    }
    pub fn reading(&self, s: u32, now: u64) -> Option<Reading> {
        Some(self.bodies.get(s as usize)?.as_ref()?.reading(now))
    }
    pub fn signaled(&self, s: u32) -> bool {
        self.bodies[s as usize]
            .as_ref()
            .is_some_and(Timer::signaled)
    }
    pub fn is_live(&self, s: u32) -> bool {
        self.bodies.get(s as usize).is_some_and(Option::is_some)
    }
    pub fn hart_of(&self, s: u32) -> Option<usize> {
        Some(self.bodies.get(s as usize)?.as_ref()?.hart())
    }
    pub fn homed(&self, hart: usize) -> usize {
        self.qs.homed(hart)
    }
    pub fn next_hard(&self, hart: usize) -> Option<u64> {
        self.qs.next_hard(hart)
    }
    pub fn live(&self) -> usize {
        self.qs.live()
    }
    pub fn cpu_armed(&self) -> usize {
        self.ts.cpu_armed()
    }
    pub fn audit(&self) -> Result<(), String> {
        self.audit_flying(&[])
    }
    /// `audit`, with the timers `flying` popped and not raised: their entries are keyed NEVER with the body's generation.
    pub fn audit_flying(&self, flying: &[u32]) -> Result<(), String> {
        self.ts.audit()?;
        let mut n = 0;
        for (i, b) in self.bodies.iter().enumerate() {
            if let Some(t) = b {
                let o = id(i as u32);
                t.check(&self.qs, o, flying.contains(&(i as u32)))?;
                if self.ts.cpu_entry(o) != t.cpu_wait() {
                    return Err(format!(
                        "timer {i}: CPU list {:?}, the body wants {:?}",
                        self.ts.cpu_entry(o),
                        t.cpu_wait()
                    ));
                }
                n += 1;
            }
        }
        let homed: usize = (0..self.qs.harts()).map(|h| self.qs.homed(h)).sum();
        if n != self.qs.live() || homed != n {
            return Err(format!(
                "{n} timers, {} counted, {homed} queued",
                self.qs.live()
            ));
        }
        Ok(())
    }
}
