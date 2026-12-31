//! The thread's signal words and the handlers' records, for the rules of `waitcore::levels`: **nothing is counted**. Each handler's
//! record (the trailer of a frame of the signal thread's, or a local of `sig::run_caught`) and each `jmp_buf` hold whole values, which
//! are put back. A record names the one under it, so a thread's chain of them lies on its stacks; `SignalState::top` names the
//! innermost.
//!
//! **Only the thread itself reads or writes a record or a wait's record**: the signal thread never touches a target's stack (OD454).
//! A frame it makes carries a record with what is in the thread's block alone ([`pushed`]); what has to be read off the stack is
//! filled in by the thread, before the frame's handler runs and at any earlier look at the record ([`finish`]).

use core::sync::atomic::{AtomicU64, Ordering};
use rt::sys;
use rt::tls::SignalState;
use waitcore::levels::{
    self, Fault, Handler, History, Kept, Place, Records, Stack, Under, Wait, Words,
};

/// The words of a handler's record, which is the frame's trailer ([`sigframe::Trailer`]).
pub(crate) type Record = sigframe::Trailer;

/// The words a [`Words`] packs into.
pub(crate) const PACKED: usize = 7;

use waitcore::giveback;
use waitcore::record::{self, CHECK, ID, MAGIC, RECORD};

/// Low half: `started`; high half: the mark.
const FLAGS: usize = 2;
/// In `FLAGS`, bit 0: the handler has begun. This bit: the signal thread made its frame. The top half: the thread's mark.
const ON_FRAME: u64 = 2;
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
const _: () = assert!(MASK_THEN < CHECK && sigframe::TRAILER_WORDS == record::WORDS);
/// The mark of a trailer whose words in `SAVED` are to be put back as they are: a return that the thread itself has already worked
/// out. It is no record, and lies on no chain.
const DIRECT: u64 = 0x6472_6f63_6572_6964;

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

/// How many `fork` children deep a count of parked places is told apart.
pub(crate) const GENERATIONS: u32 = 0x7ff;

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
            | flags << 48
            | u64::from(w.under.slots >> 16 & GENERATIONS) << 53,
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
            slots: (p[0] >> 32) as u32 & 0xff | ((p[0] >> 53) as u32) << 16,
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
            slots: t.nparked.load(Ordering::Relaxed) | t.forks.load(Ordering::Relaxed) << 16,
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
    // (a place to be parked in is the process's: a `fork` child has none of its parent's, whatever a record says)
    let now = t.nparked.load(Ordering::Relaxed) | t.forks.load(Ordering::Relaxed) << 16;
    t.nparked.store(
        levels::places(w.under.slots, now) & 0xffff,
        Ordering::SeqCst,
    );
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
pub(crate) fn put(w: &Words, chain: &Chain) {
    let me = crate::sig::me();
    me.depth.fetch_add(1, Ordering::SeqCst);
    crate::file::leave_holds(w.under.holds as usize, chain);
    write(me, w);
    keep(me, w.top);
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
        started: r[FLAGS] & 1 != 0,
        mark: (r[FLAGS] >> 32) as u32,
        saved: unpack(&r[SAVED..SAVED + PACKED]),
        in_call: Wait {
            serial: r[IN_WAIT],
            call: r[IN_CALL],
            if_left: unpack(&r[IF_LEFT..IF_LEFT + PACKED]),
        },
        pc: r[PC],
        sp: r[SP],
        then: r[MASK_THEN],
        stack: stack_of(t, at),
        at,
    }
}

/// Keep what the block names beside `t`'s innermost record, which is now `top`.
fn keep(t: &SignalState, top: u64) {
    // (the record's words alone are read: a frame's handler on a small alternate stack returns through here)
    let under = believed(t, top).map_or(0, |r| unpack(&r[SAVED..SAVED + PACKED]).top);
    let mut kept = Stacks { t }.kept();
    kept.at(top, under);
    store(t, kept);
}

fn store(t: &SignalState, kept: Kept) {
    t.parent.store(kept.parent, Ordering::Relaxed);
    t.first.store(kept.first, Ordering::Relaxed);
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
    record::believed(at, id, &r, record::Fault::None).then_some(r)
}

/// Whether the record at `at` lies below the code that runs, on its stack or off the alternate one: what is there is read, for it
/// may still say what lay under it, but nothing is written into it.
fn given_up(t: &SignalState, at: u64) -> bool {
    let sp = crate::sig::stack_pointer() as u64;
    levels::gone(at, stack_of(t, at), stack_of(t, sp), sp, Fault::None)
}

/// The record named `id`, which was read as `old`, is to say `new`. No handler runs while it is half changed, so none finds a
/// record that is there wanting (`waitcore::record`).
fn change(t: &SignalState, id: u64, old: &Record, new: &Record) {
    let at = address_of(id);
    if given_up(t, at) {
        return;
    }
    record::update(at, old, new, record::Fault::None, |step| match step {
        record::Step::Off => {
            t.depth.fetch_add(1, Ordering::SeqCst);
        }
        // SAFETY: the record, believed just now, above the code that runs.
        record::Step::Store(i, w) => unsafe { (at as *mut u64).add(i).write_volatile(w) },
        record::Step::On => {
            t.depth.fetch_sub(1, Ordering::SeqCst);
        }
    });
}

impl Records for Stacks<'_> {
    fn handler(&self, serial: u64) -> Option<Handler> {
        let mut r = believed(self.t, serial)?;
        if r[PENDING] != 0 {
            r = finish(self.t, serial, false)?;
        }
        Some(decode(self.t, &r))
    }

    fn kept(&self) -> Kept {
        Kept {
            parent: self.t.parent.load(Ordering::Relaxed),
            first: self.t.first.load(Ordering::Relaxed),
        }
    }

    fn leave(&mut self, call: u64) {
        if stack_of(self.t, call) == Stack::Other && !mapped(call, size_of::<WaitRecord>()) {
            return;
        }
        if given_up(self.t, call) {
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
    r[MASK_THEN] = h.then;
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
    (mark, then): (u32, u64),
) -> Handler {
    let new = Handler {
        serial: name(t, at),
        mark,
        then,
        pc,
        sp,
        at,
        ..Handler::default()
    };
    levels::deliver(records, now, wait, new, Fault::None)
}

/// The calling thread runs a handler itself: the record to put at `at`, the handler having begun.
pub(crate) fn deliver(
    _: Chain,
    now: &mut Words,
    at: u64,
    taken: (u64, u64),
    run: (u32, u64),
) -> Record {
    let t = crate::sig::me();
    let records = Stacks { t };
    let wait = wait_of(&records, now);
    let mut h = handler_of(&records, t, now, wait, at, taken, run);
    h.started = true;
    let mut kept = records.kept();
    kept.began(&h);
    store(t, kept);
    let mut r = encode(&h);
    record::seal(at, &mut r);
    r
}

/// Nothing is read for the signal thread: what a record would say is filled in by the thread ([`finish`]).
struct Unread;

impl Records for Unread {
    fn handler(&self, _serial: u64) -> Option<Handler> {
        None
    }
    fn leave(&mut self, _call: u64) {}
    fn kept(&self) -> Kept {
        Kept::default()
    }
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
    let h = handler_of(&Unread, t, now, None, at, taken, (mark, mask));
    // (the record under this one is named by the thread as it fills this one in)
    if h.saved.top == 0 {
        t.first.store(h.serial, Ordering::Relaxed);
    }
    let mut r = encode(&h);
    r[PENDING] = 1;
    r[FLAGS] |= ON_FRAME;
    record::seal(at, &mut r);
    r
}

/// [`finish`] with a handler under the frame, which may have to be looked through, or may be one that a jump nobody saw has left:
/// the signal thread made this frame over words that it could not heal, so they are healed here, for the code the frame
/// interrupted at `sp`. `arriving`: the frame is the innermost and about to run, and the block's words are healed with it and
/// name its record; true then, and what was dropped is to be given back before the record is written.
#[inline(never)]
fn finish_over(
    t: &SignalState,
    id: u64,
    mut under: Words,
    (sp, full): (u64, &mut Record),
    arriving: bool,
) -> bool {
    let records = Stacks { t };
    levels::heal(&records, &mut under, stack_of(t, sp), sp, Fault::None);
    // (over a frame that has not begun, what that one was made over is healed by now, and this one's is the same)
    if under.place.depth == 0 && records.handler(under.top).is_some_and(|o| !o.started) {
        under.under = levels::program(&records, under.top).under;
    }
    let parent = under.top;
    let innermost = arriving && t.top.load(Ordering::SeqCst) == id;
    if innermost {
        let mut now = read(t);
        now.under = under.under;
        now.under.calling |= under.place.depth > 0;
        t.holds.store(now.under.holds as usize, Ordering::Relaxed);
        write_under(t, &now);
        t.top.store(id, Ordering::SeqCst);
        t.parent.store(parent, Ordering::Relaxed);
        if parent == 0 {
            t.first.store(id, Ordering::Relaxed);
        }
    }
    let saved = under;
    let wait = wait_of(&records, &under);
    let new = Handler {
        serial: id,
        ..Handler::default()
    };
    let h = levels::deliver(&records, &mut under, wait, new, Fault::None);
    let healed = encode(&h);
    full[IN_WAIT..PENDING].copy_from_slice(&healed[IN_WAIT..PENDING]);
    full[SAVED..SAVED + PACKED].copy_from_slice(&pack(&saved));
    innermost
}

/// Whether there is nothing to heal or to look through in what lies under a frame that interrupted the code at `sp`, the innermost
/// record there being `top`: the words that record was made over, if there is one.
fn plain_under(t: &SignalState, top: u64, sp: u64) -> Option<Option<Words>> {
    if top == 0 {
        return Some(None);
    }
    let at = address_of(top);
    if levels::gone(at, stack_of(t, at), stack_of(t, sp), sp, Fault::None) {
        return None;
    }
    let r = believed(t, top).filter(|r| r[FLAGS] & 1 != 0 && r[PENDING] == 0)?;
    Some(Some(unpack(&r[SAVED..SAVED + PACKED])))
}

/// Fill in the record `id` of a frame of the calling thread's: the wait it was taken in, looking through a handler under it that
/// has not begun. Handlers are off until it is written (`waitcore::giveback::arrive`). The record as it then says (written back
/// unless its stack has been given up).
pub(crate) fn finish(t: &SignalState, id: u64, arriving: bool) -> Option<Record> {
    let r = believed(t, id)?;
    if r[PENDING] == 0 {
        return Some(r);
    }
    let mut frame = Arrival {
        t,
        id,
        r,
        full: r,
        arriving,
        innermost: false,
    };
    giveback::arrive(&mut frame, giveback::Fault::None);
    Some(frame.full)
}

/// A pending record of the calling thread's, as `waitcore::giveback` completes it.
struct Arrival<'a> {
    t: &'a SignalState,
    id: u64,
    r: Record,
    full: Record,
    arriving: bool,
    innermost: bool,
}

impl giveback::Arriving for Arrival<'_> {
    fn handlers_off(&mut self, off: bool) {
        handlers_off(self.t, off);
    }

    fn heal_and_name(&mut self) {
        let under = unpack(&self.r[SAVED..SAVED + PACKED]);
        self.full[PENDING] = 0;
        // (no handler under it, or one that has begun and is not below the code interrupted: the wait is the one the words name.
        // This is the whole of it on a handler's own stack, which may be a small alternate one: little is used)
        match plain_under(self.t, under.top, self.r[SP]) {
            Some(below) => {
                if let Some(w) = wait_at(under.place.wait) {
                    (self.full[IN_WAIT], self.full[IN_CALL]) = (under.place.wait, w.call);
                    let if_left = levels::over(below, under.top);
                    self.full[IF_LEFT..IF_LEFT + PACKED].copy_from_slice(&pack(&if_left));
                }
            }
            None => {
                self.innermost = finish_over(
                    self.t,
                    self.id,
                    under,
                    (self.r[SP], &mut self.full),
                    self.arriving,
                );
            }
        }
    }

    fn mend(&mut self) {
        if self.innermost {
            crate::file::mend_queue(&Chain(()));
            crate::file::mend_streams(&Chain(()));
        }
    }

    fn write_record(&mut self) {
        self.full[CHECK] = record::check(address_of(self.id), &self.full, record::Fault::None);
        change(self.t, self.id, &self.r, &self.full);
    }
}

fn handlers_off(t: &SignalState, off: bool) {
    if off {
        t.depth.fetch_add(1, Ordering::SeqCst);
    } else {
        t.depth.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The handler of the calling thread's record `r` has returned, its context saying `pc`, `sp` and `mask`: what its words are to
/// be, and the mask the thread goes on with. A call left for good is marked so here.
pub(crate) fn returns(r: &Record, pc: u64, sp: u64, mask: u64) -> (Words, u64) {
    // (the usual way, which reads the record alone: a frame's handler may be on a small alternate stack)
    if same(r, pc, sp) {
        let saved = unpack(&r[SAVED..SAVED + PACKED]);
        let mark = (r[FLAGS] >> 32) as u32;
        return levels::resumes(saved, mark, r[MASK_THEN], mask, Fault::None);
    }
    elsewhere(r, pc, sp, mask)
}

/// [`returns`] for a context that says somewhere else.
#[inline(never)]
fn elsewhere(r: &Record, pc: u64, sp: u64, mask: u64) -> (Words, u64) {
    let t = crate::sig::me();
    let h = decode(t, r);
    let stack = stack_of(t, sp);
    let mut now = read(t);
    let then = levels::handler_returns(
        &mut Stacks { t },
        &mut now,
        &h,
        pc,
        sp,
        stack,
        mask,
        Fault::None,
    );
    (now, then)
}

/// The innermost handler is now `top`, which the calling thread is about to put in force: what its block names beside it.
pub(crate) fn kept_under(top: u64) {
    keep(crate::sig::me(), top);
}

/// Whether the context of `r` still says where it was taken.
pub(crate) fn same(r: &Record, pc: u64, sp: u64) -> bool {
    (r[PC], r[SP]) == (pc, sp)
}

/// The record of a frame whose return is to put `w` in force as it is.
pub(crate) fn direct(w: &Words) -> Record {
    let mut r: Record = [0; sigframe::TRAILER_WORDS];
    r[SAVED..SAVED + PACKED].copy_from_slice(&pack(w));
    r[MAGIC] = DIRECT;
    r
}

/// The words of a record that [`direct`] made.
pub(crate) fn of_direct(r: &Record) -> Option<Words> {
    (r[MAGIC] == DIRECT).then(|| unpack(&r[SAVED..SAVED + PACKED]))
}

/// The calling thread's handlers: how many run on frames the signal thread made, and how many the thread runs itself (a test hook).
pub(crate) fn paths() -> (u32, u32) {
    let t = crate::sig::me();
    let _chain = healed();
    let (mut id, mut pushed, mut own) = (t.top.load(Ordering::SeqCst), 0, 0);
    while let Some(r) = believed(t, id) {
        if r[FLAGS] & ON_FRAME != 0 {
            pushed += 1;
        } else {
            own += 1;
        }
        id = unpack(&r[SAVED..SAVED + PACKED]).top;
    }
    (pushed, own)
}

/// The handler of the calling thread's innermost record has begun.
pub(crate) fn started(t: &SignalState) {
    let id = t.top.load(Ordering::SeqCst);
    if let Some(r) = believed(t, id) {
        let mut new = r;
        new[FLAGS] |= 1;
        change(t, id, &r, &new);
    }
}

/// **The one gate to the chains**, the handlers' records and the calls' records of their streams: a value that says they have
/// been healed for the code that asks, made only here. What delivers a handler or walks a chain takes one, so that a path that
/// does not heal does not compile. (A frame of the signal thread's goes through [`finish`], which heals as it completes the
/// record.) The raw reads of the two heads that remain are counted by the docs check (`CHAIN_READS`).
pub(crate) struct Chain(());

/// The chains, healed for the calling code: what was recorded below where it runs is gone.
pub(crate) fn healed() -> Chain {
    healed_at(crate::sig::stack_pointer() as u64)
}

/// The chains, healed for code that runs, or is about to be returned to, at `sp`.
pub(crate) fn healed_at(sp: u64) -> Chain {
    let me = crate::sig::me();
    if me.top.load(Ordering::Relaxed) != 0 {
        heal(me, sp);
    }
    Chain(())
}

/// The newest record of the calling thread's calls (`file::Hold`), 0: none.
pub(crate) fn holds(_: &Chain) -> usize {
    crate::sig::me().holds.load(Ordering::Relaxed)
}

/// The program's code of `t` runs at `sp`: the records gone below it are popped, and what they said lay under them. One load when
/// no handler is on the chain. The records of the locks of the calls given up cannot be trusted: the streams are told from their
/// own side what they are still held for (`file::mend_streams`).
fn heal(t: &SignalState, sp: u64) {
    let id = t.top.load(Ordering::Relaxed);
    if id == 0 {
        return;
    }
    let stack = stack_of(t, sp);
    let at = address_of(id);
    if !levels::gone(at, stack_of(t, at), stack, sp, Fault::None) {
        return;
    }
    giveback::heal(&mut Healed { t, stack, sp }, giveback::Fault::None);
    // (what was sent meanwhile)
    if crate::sig::due() {
        crate::sig::flush();
    }
}

/// The calling thread, whose program's code runs at `sp`, as `waitcore::giveback` heals it.
struct Healed<'a> {
    t: &'a SignalState,
    stack: Stack,
    sp: u64,
}

impl giveback::Healing for Healed<'_> {
    fn handlers_off(&mut self, off: bool) {
        handlers_off(self.t, off);
    }

    fn drop_records(&mut self) {
        let t = self.t;
        let mut now = read(t);
        levels::heal(&Stacks { t }, &mut now, self.stack, self.sp, Fault::None);
        t.holds.store(now.under.holds as usize, Ordering::Relaxed);
        write_under(t, &now);
        keep(t, now.top);
    }

    fn mend_queue(&mut self, _fault: giveback::Fault) {
        crate::file::mend_queue(&Chain(()));
    }

    fn mend_streams(&mut self, _fault: giveback::Fault) {
        crate::file::mend_streams(&Chain(()));
    }
}

/// Where the frame that the signal thread is about to make on `t`'s stack may end, `sp` being where it would: below the innermost
/// record if that lies within `bytes` under `sp`. A jump nobody saw leaves a record there, which says what lies under it and is read
/// before it is popped (the address alone is looked at here).
pub(crate) fn clear_of_record(t: &SignalState, sp: u64, bytes: u64) -> u64 {
    let id = t.top.load(Ordering::SeqCst);
    let at = address_of(id);
    if id != 0 && at < sp && sp - at <= bytes + size_of::<Record>() as u64 {
        at & !15
    } else {
        sp
    }
}

/// Whether `t`, stopped at `sp`, runs below the reach of its innermost record, which only its address says: the signal thread
/// reads no record. What the block says of the thread is then not to be acted on until the thread has healed.
pub(crate) fn looks(t: &SignalState, sp: u64) -> bool {
    let id = t.top.load(Ordering::SeqCst);
    let at = address_of(id);
    levels::looks(
        &read(t),
        at,
        stack_of(t, at),
        stack_of(t, sp),
        sp,
        Fault::None,
    )
}
