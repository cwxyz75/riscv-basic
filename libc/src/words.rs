//! The thread's signal words and the handlers' records, for the rules of `waitcore::levels`: **nothing is counted**. Each handler's
//! record (the trailer of a frame of the signal thread's, or a local of `sig::run_caught`) and each `jmp_buf` hold whole values, which
//! are put back. A record names the one under it, so a thread's chain of them lies on its stacks; `SignalState::top` names the
//! innermost.
//!
//! **Only the thread itself reads or writes a record or a wait's record**: the signal thread never touches a target's stack (OD454).
//! A frame it makes carries a record with what is in the thread's block alone ([`pushed`]); what has to be read off the stack is
//! filled in by the thread, before the frame's handler runs and at any earlier look at the record ([`finish`]).

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use rt::sys;
use rt::tls::SignalState;
use waitcore::levels::{self, Fault, Handler, History, Place, Records, Stack, Under, Wait, Words};

/// The words of a handler's record, which is the frame's trailer ([`sigframe::Trailer`]).
pub(crate) type Record = sigframe::Trailer;

/// The words a [`Words`] packs into.
pub(crate) const PACKED: usize = 7;

const MAGIC: usize = 0;
const ID: usize = 1;
/// Low half: `started`; high half: the mark.
const FLAGS: usize = 2;
const PC: usize = 3;
const SP: usize = 4;
const SAVED: usize = 5;
const IN_WAIT: usize = SAVED + PACKED;
const IN_CALL: usize = IN_WAIT + 1;
const IF_LEFT: usize = IN_CALL + 1;
/// The frame's own record is still to be filled in ([`finish`]).
const PENDING: usize = IF_LEFT + PACKED;
/// The thread's mask as the frame was made, which in a wait under a mask of its own is not the one the context says.
pub(crate) const MASK_THEN: usize = PENDING + 1;
/// The words in `SAVED` are to be put back as they are: a return that the thread itself has already worked out.
const DIRECT: usize = MASK_THEN + 1;
const _: () = assert!(DIRECT < sigframe::TRAILER_WORDS);
const RECORD: u64 = 0x6472_6f63_6572_6c68;

/// A record's name (`top`): its address (a multiple of 8, under 2^38) below a count, so that another record later made at the same
/// place is told from it.
const ADDRESS_BITS: u32 = 35;

fn address_of(id: u64) -> u64 {
    (id & ((1 << ADDRESS_BITS) - 1)) << 3
}

fn name(t: &SignalState, at: u64) -> u64 {
    let n = u64::from(t.records.fetch_add(1, Ordering::Relaxed)).wrapping_add(1);
    at >> 3 | n << ADDRESS_BITS
}

/// The record of a wait: a server call's, a library wait's, or a delivery's inside a call. In the frame of the code that waits.
#[repr(C)]
pub(crate) struct WaitRecord {
    magic: u64,
    /// A handler's changed `pc` left the call: its code must not go on.
    left: AtomicU64,
    /// The record of the outermost wait of the same public call.
    call: u64,
}

const WAIT: u64 = 0x6472_6f63_6572_7477;

impl WaitRecord {
    /// A record for a wait made while the words say `around` is the current wait (0: none). It is not in force until
    /// [`address`](Self::address) is stored as `SignalState::in_call`.
    pub(crate) fn new(around: u64) -> Self {
        WaitRecord {
            magic: WAIT,
            left: AtomicU64::new(0),
            call: wait_at(around).map_or(0, |w| w.call),
        }
    }

    pub(crate) fn address(&mut self) -> u64 {
        let at = core::ptr::from_mut(self) as u64;
        if self.call == 0 {
            self.call = at;
        }
        at
    }

    /// Whether this code goes on: false once the call was left, or with the record written over (a come-back after the stack was
    /// used again).
    pub(crate) fn goes_on(&self) -> bool {
        // (read as memory another may have written)
        // SAFETY: the record's own field.
        let magic = unsafe { core::ptr::read_volatile(&self.magic) };
        magic == WAIT && self.left.load(Ordering::SeqCst) == 0
    }
}

fn wait_at(at: u64) -> Option<&'static WaitRecord> {
    if at == 0 || at % 8 != 0 {
        return None;
    }
    // SAFETY: the current wait's record, or the one of a call a live handler's record names: on a stack of this process.
    let w = unsafe { &*(at as *const WaitRecord) };
    (w.magic == WAIT).then_some(w)
}

pub(crate) fn pack(w: &Words) -> [u64; PACKED] {
    let flags = u64::from(w.under.calling)
        | u64::from(w.place.point) << 1
        | u64::from(w.place.put_back.is_some()) << 2
        | u64::from(w.history.cancel & crate::cancel::ACTING != 0) << 3
        | u64::from(w.history.cancel & crate::cancel::MOVED != 0) << 4;
    [
        u64::from(w.place.depth)
            | u64::from(w.under.slots & 0xff) << 32
            | u64::from(w.under.clocks & 0xff) << 40
            | flags << 48,
        u64::from(w.history.ran) | u64::from(w.history.effect) << 32,
        w.under.masked,
        w.place.put_back.unwrap_or(0),
        w.place.wait,
        w.top,
        w.under.holds,
    ]
}

pub(crate) fn unpack(p: &[u64]) -> Words {
    let flags = p[0] >> 48;
    let bit = |n: u32, v: u32| if flags & 1 << n != 0 { v } else { 0 };
    Words {
        place: Place {
            depth: p[0] as u32,
            point: flags & 2 != 0,
            wait: p[4],
            put_back: (flags & 4 != 0).then_some(p[3]),
        },
        history: History {
            ran: p[1] as u32,
            effect: (p[1] >> 32) as u32,
            cancel: bit(3, crate::cancel::ACTING) | bit(4, crate::cancel::MOVED),
        },
        under: Under {
            calling: flags & 1 != 0,
            slots: (p[0] >> 32) as u32 & 0xff,
            masked: p[2],
            clocks: (p[0] >> 40) as u32 & 0xff,
            holds: p[6],
        },
        top: p[5],
    }
}

/// The words of `t`, which is the calling thread or one that is stopped.
pub(crate) fn read(t: &SignalState) -> Words {
    let cancel = t.cancel.load(Ordering::SeqCst);
    Words {
        place: Place {
            depth: t.depth.load(Ordering::SeqCst),
            point: cancel & crate::cancel::POINT != 0,
            wait: t.in_call.load(Ordering::SeqCst) as u64,
            put_back: (t.under_at.load(Ordering::Relaxed) != 0)
                .then(|| t.under_mask.load(Ordering::Relaxed)),
        },
        history: History {
            ran: t.ran.load(Ordering::Relaxed),
            effect: t.effect.load(Ordering::Relaxed),
            cancel: cancel & (crate::cancel::ACTING | crate::cancel::MOVED),
        },
        under: Under {
            calling: t.calling.load(Ordering::SeqCst) != 0,
            slots: t.nparked.load(Ordering::Relaxed),
            masked: t.masked_was.load(Ordering::SeqCst),
            clocks: t.realwait.load(Ordering::SeqCst),
            holds: t.holds.load(Ordering::Relaxed) as u64,
        },
        top: t.top.load(Ordering::SeqCst),
    }
}

/// What lies under the code that runs, put in force.
fn write_under(t: &SignalState, w: &Words) {
    t.calling
        .store(u32::from(w.under.calling), Ordering::SeqCst);
    t.nparked.store(w.under.slots, Ordering::SeqCst);
    t.masked_was.store(w.under.masked, Ordering::SeqCst);
    t.realwait.store(w.under.clocks, Ordering::SeqCst);
    t.top.store(w.top, Ordering::SeqCst);
}

/// Put `w` in force for `t`, which is stopped, or is the calling thread with its depth raised. The depth goes last. The locks
/// held are not let go here: the thread itself does that ([`put`]).
pub(crate) fn write(t: &SignalState, w: &Words) {
    let of_call = crate::cancel::POINT | crate::cancel::ACTING | crate::cancel::MOVED;
    let on = w.history.cancel
        | if w.place.point {
            crate::cancel::POINT
        } else {
            0
        };
    // (the bits a request or a setting made are not the call's: they stay)
    t.cancel.fetch_and(!(of_call & !on), Ordering::SeqCst);
    t.cancel.fetch_or(on, Ordering::SeqCst);
    t.in_call.store(w.place.wait as usize, Ordering::SeqCst);
    t.under_mask
        .store(w.place.put_back.unwrap_or(0), Ordering::Relaxed);
    t.under_at
        .store(u32::from(w.place.put_back.is_some()), Ordering::Relaxed);
    t.ran.store(w.history.ran, Ordering::Relaxed);
    t.effect.store(w.history.effect, Ordering::Relaxed);
    t.holds.store(w.under.holds as usize, Ordering::Relaxed);
    write_under(t, w);
    t.depth.store(w.place.depth, Ordering::SeqCst);
}

/// [`write`] for the calling thread, which first lets go of the locks that the calls it leaves hold: the one place where a call
/// that is left gives its holds up (`file::leave_holds`).
pub(crate) fn put(w: &Words) {
    let me = crate::sig::me();
    me.depth.fetch_add(1, Ordering::SeqCst);
    crate::file::leave_holds(w.under.holds as usize);
    write(me, w);
}

/// The mapping of the stack `t` began on: asked once, when it is first needed. (0, 0): not known, and nothing is found gone on it.
fn own_stack(t: &SignalState) -> (u64, u64) {
    let hi = t.own_hi.load(Ordering::Acquire) as u64;
    if hi != 0 {
        return (t.own_lo.load(Ordering::Relaxed) as u64, hi);
    }
    // (until then `own_lo` is an address on that stack)
    let at = t.own_lo.load(Ordering::Relaxed) as u64;
    let Some(me) = crate::compat::my_process().filter(|_| at != 0) else {
        return (0, 0);
    };
    let mut rec = [0u64; 8];
    let r = sys::process_map_info_raw(me, at, rec.as_mut_ptr() as usize, 48);
    if r.status != 0 || !(rec[0] <= at && at - rec[0] < rec[1]) {
        return (0, 0);
    }
    t.own_lo.store(rec[0] as usize, Ordering::Relaxed);
    t.own_hi
        .store((rec[0] + rec[1]) as usize, Ordering::Release);
    (rec[0], rec[0] + rec[1])
}

/// Which of `t`'s stacks `at` is on.
pub(crate) fn stack_of(t: &SignalState, at: u64) -> Stack {
    let (ss, size) = (
        t.altstack_sp.load(Ordering::Relaxed) as u64,
        t.altstack_size.load(Ordering::Relaxed) as u64,
    );
    if size != 0 && at > ss && at - ss <= size {
        return Stack::Alternate;
    }
    let (lo, hi) = own_stack(t);
    if at >= lo && at < hi {
        Stack::Own
    } else {
        Stack::Other
    }
}

fn mapped(at: u64, len: usize) -> bool {
    let Some(me) = crate::compat::my_process() else {
        return false;
    };
    let mut rec = [0u64; 8];
    let r = sys::process_map_info_raw(me, at, rec.as_mut_ptr() as usize, 48);
    r.status == 0 && rec[0] <= at && at + len as u64 <= rec[0] + rec[1]
}

/// The records of `t`.
struct Stacks<'a> {
    t: &'a SignalState,
}

fn decode(t: &SignalState, r: &Record) -> Handler {
    let at = address_of(r[ID]);
    Handler {
        serial: r[ID],
        started: r[FLAGS] as u32 != 0,
        mark: (r[FLAGS] >> 32) as u32,
        saved: unpack(&r[SAVED..SAVED + PACKED]),
        in_call: Wait {
            serial: r[IN_WAIT],
            call: r[IN_CALL],
            if_left: unpack(&r[IF_LEFT..IF_LEFT + PACKED]),
        },
        pc: r[PC],
        sp: r[SP],
        stack: stack_of(t, at),
        at,
    }
}

/// The record that `id` names, if it is still there to be read.
fn believed(t: &SignalState, id: u64) -> Option<Record> {
    if id == 0 {
        return None;
    }
    let at = address_of(id);
    // (a stack of the program's own may have been unmapped since: asked before it is read)
    if stack_of(t, at) == Stack::Other && !mapped(at, size_of::<Record>()) {
        return None;
    }
    // SAFETY: mapped (the thread's own stack and its alternate one are).
    let r = unsafe { core::ptr::read_volatile(at as *const Record) };
    (r[MAGIC] == RECORD && r[ID] == id).then_some(r)
}

impl Records for Stacks<'_> {
    fn handler(&self, serial: u64) -> Option<Handler> {
        let mut r = believed(self.t, serial)?;
        if r[PENDING] != 0 {
            finish(self.t, serial);
            r = believed(self.t, serial)?;
        }
        Some(decode(self.t, &r))
    }

    fn leave(&mut self, call: u64) {
        if stack_of(self.t, call) == Stack::Other && !mapped(call, size_of::<WaitRecord>()) {
            return;
        }
        if let Some(w) = wait_at(call) {
            w.left.store(1, Ordering::SeqCst);
        }
    }
}

/// The words of a record.
fn encode(h: &Handler) -> Record {
    let mut r: Record = [0; sigframe::TRAILER_WORDS];
    r[MAGIC] = RECORD;
    r[ID] = h.serial;
    r[FLAGS] = u64::from(h.started) | u64::from(h.mark) << 32;
    (r[PC], r[SP]) = (h.pc, h.sp);
    r[SAVED..SAVED + PACKED].copy_from_slice(&pack(&h.saved));
    (r[IN_WAIT], r[IN_CALL]) = (h.in_call.serial, h.in_call.call);
    r[IF_LEFT..IF_LEFT + PACKED].copy_from_slice(&pack(&h.in_call.if_left));
    r
}

/// The wait that code with the words `now` runs in, read off the calling thread's stack.
fn wait_of(records: &Stacks<'_>, now: &Words) -> Option<Wait> {
    wait_at(now.place.wait).map(|w| Wait {
        serial: now.place.wait,
        call: w.call,
        if_left: levels::program(records, now.top),
    })
}

/// A handler is to run over the code whose words are `now`, taken at `pc` and `sp`; its record will lie at `at`. Makes `now` the
/// words the handler starts with.
fn handler_of(
    records: &impl Records,
    t: &SignalState,
    now: &mut Words,
    wait: Option<Wait>,
    at: u64,
    (pc, sp): (u64, u64),
    mark: u32,
) -> Handler {
    let new = Handler {
        serial: name(t, at),
        mark,
        pc,
        sp,
        at,
        ..Handler::default()
    };
    levels::deliver(records, now, wait, new, Fault::None)
}

/// The calling thread runs a handler itself: the record to put at `at`, the handler having begun.
pub(crate) fn deliver(now: &mut Words, at: u64, taken: (u64, u64), mark: u32) -> Record {
    let t = crate::sig::me();
    let records = Stacks { t };
    let wait = wait_of(&records, now);
    let mut h = handler_of(&records, t, now, wait, at, taken, mark);
    h.started = true;
    encode(&h)
}

/// Nothing is read for the signal thread: what a record would say is filled in by the thread ([`finish`]).
struct Unread;

impl Records for Unread {
    fn handler(&self, _serial: u64) -> Option<Handler> {
        None
    }
    fn leave(&mut self, _call: u64) {}
}

/// The signal thread makes a frame for `t`, which is stopped: the record it carries, to lie at `at` on `t`'s stack.
pub(crate) fn pushed(
    t: &SignalState,
    now: &mut Words,
    at: u64,
    taken: (u64, u64),
    mark: u32,
    mask: u64,
) -> Record {
    let mut r = encode(&handler_of(&Unread, t, now, None, at, taken, mark));
    r[PENDING] = 1;
    r[MASK_THEN] = mask;
    r
}

/// [`finish`] with a handler under the frame, which may have to be looked through.
#[inline(never)]
fn finish_over(t: &SignalState, id: u64, mut under: Words, full: &mut Record) {
    let records = Stacks { t };
    let wait = wait_of(&records, &under);
    let new = Handler {
        serial: id,
        ..Handler::default()
    };
    let h = levels::deliver(&records, &mut under, wait, new, Fault::None);
    *full = encode(&h);
}

/// Fill in the record `id` of a frame of the calling thread's, which lies whole on its stack: the wait it was taken in, looking
/// through a handler under it that has not begun. Done again, or by a handler that interrupts it, it writes the same.
pub(crate) fn finish(t: &SignalState, id: u64) {
    let Some(r) = believed(t, id).filter(|r| r[PENDING] != 0) else {
        return;
    };
    let under = unpack(&r[SAVED..SAVED + PACKED]);
    let mut full: Record = [0; sigframe::TRAILER_WORDS];
    if under.top == 0 {
        // (no handler under it, so the wait is the one the words name. This is the whole of it on a handler's own stack, which may
        // be a small alternate one: little is used)
        if let Some(w) = wait_at(under.place.wait) {
            (full[IN_WAIT], full[IN_CALL]) = (under.place.wait, w.call);
            full[IF_LEFT..IF_LEFT + PACKED].copy_from_slice(&pack(&Words::default()));
        }
    } else {
        finish_over(t, id, under, &mut full);
    }
    let at = address_of(id) as *mut u64;
    // SAFETY: the record, just read, on the calling thread's stack.
    unsafe {
        for (i, &word) in full.iter().enumerate().take(PENDING).skip(IN_WAIT) {
            at.add(i).write_volatile(word);
        }
        core::sync::atomic::compiler_fence(Ordering::SeqCst);
        at.add(PENDING).write_volatile(0);
    }
}

/// The handler of the calling thread's record `r` has returned, its context saying `pc`, `sp` and `mask`: what its words are to
/// be. A call left for good is marked so here.
pub(crate) fn returns(r: &Record, pc: u64, sp: u64, mask: u64) -> Words {
    let t = crate::sig::me();
    let h = decode(t, r);
    let stack = stack_of(t, sp);
    let mut now = read(t);
    levels::handler_returns(
        &mut Stacks { t },
        &mut now,
        &h,
        pc,
        sp,
        stack,
        mask,
        Fault::None,
    );
    now
}

/// Whether the context of `r` still says where it was taken.
pub(crate) fn same(r: &Record, pc: u64, sp: u64) -> bool {
    (r[PC], r[SP]) == (pc, sp)
}

/// The record of a frame whose return is to put `w` in force as it is.
pub(crate) fn direct(w: &Words) -> Record {
    let mut r: Record = [0; sigframe::TRAILER_WORDS];
    r[SAVED..SAVED + PACKED].copy_from_slice(&pack(w));
    r[DIRECT] = 1;
    r
}

/// The words of a record that [`direct`] made.
pub(crate) fn of_direct(r: &Record) -> Option<Words> {
    (r[DIRECT] != 0).then(|| unpack(&r[SAVED..SAVED + PACKED]))
}

/// The handler of the calling thread's innermost record has begun: one store, to the record on its stack.
pub(crate) fn started(t: &SignalState) {
    let id = t.top.load(Ordering::SeqCst);
    if believed(t, id).is_some() {
        let at = address_of(id) as usize + 8 * FLAGS;
        // SAFETY: the record, just read; `started` is its own word (the low half).
        unsafe { &*(at as *const AtomicU32) }.store(1, Ordering::SeqCst);
    }
}

/// The program's code of `t` runs at `sp`: the records gone below it are popped, and what they said lay under them. One load when
/// no handler is on the chain. A lock whose record was on the stack given up stays held: its record cannot be trusted.
pub(crate) fn heal(t: &SignalState, sp: u64) {
    let id = t.top.load(Ordering::Relaxed);
    if id == 0 {
        return;
    }
    let stack = stack_of(t, sp);
    let at = address_of(id);
    if !levels::gone(at, stack_of(t, at), stack, sp, Fault::None) {
        return;
    }
    let mut now = read(t);
    levels::heal(&Stacks { t }, &mut now, stack, sp, Fault::None);
    t.holds.store(now.under.holds as usize, Ordering::Relaxed);
    write_under(t, &now);
}

/// Where the frame that the signal thread is about to make on `t`'s stack may end, `sp` being where it would: below the innermost
/// record if that lies within `bytes` under `sp`. A jump nobody saw leaves a record there, which says what lies under it and is read
/// before it is popped (the address alone is looked at here).
pub(crate) fn clear_of_record(t: &SignalState, sp: u64, bytes: u64) -> u64 {
    let id = t.top.load(Ordering::SeqCst);
    let at = address_of(id);
    if id != 0 && at < sp && sp - at <= bytes {
        at & !15
    } else {
        sp
    }
}
