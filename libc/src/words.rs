//! The thread's signal words, and its entries for handlers and waits, for the rules of `waitcore::levels`. **Nothing is
//! counted**: each handler's entry and each `jmp_buf` hold whole values, which are put back.
//!
//! **All of it is in the thread's block** (`sigwords::table`, OD514): no frame of the program's can write over an entry, and
//! nothing on a stack is followed. A frame gives one thing, its address, which is compared. The library's signal thread makes a
//! handler's entry for a thread it has stopped, in the block, and never touches the thread's stack (OD454).
//!
//! A handler over a context with nothing of the library's under it has no entry (`levels::plain`): a fault or a timer in the
//! program's own code leaves nothing that a jump the library cannot see could leave behind.

use core::sync::atomic::Ordering;
use rt::sys;
use rt::tls::SignalState;
use waitcore::levels::{self, Fault, Handler, History, Place, Records, Stack, Under, Wait, Words};
use waitcore::table::{self, Key, Tables};

/// The words of a frame's trailer ([`sigframe::Trailer`]).
pub(crate) type Record = sigframe::Trailer;

/// The words a [`Words`] packs into.
pub(crate) const PACKED: usize = 7;

const MAGIC: usize = 0;
const SAVED: usize = 1;
/// The mark of a trailer whose words in `SAVED` are to be put back as they are: a return that the thread itself has already worked
/// out.
const DIRECT: u64 = 0x6472_6f63_6572_6964;

/// How many `fork` children deep a count of parked places is told apart.
pub(crate) const GENERATIONS: u32 = 0x7ff;

/// `t`'s tables.
///
/// # Safety
/// `t` is the calling thread with no handler able to run on it (its depth raised, or a lock of the library's held), or a thread
/// stopped at depth 0; and the reference is gone before anything that may run a handler.
// (the tables are in a cell: the exclusive reference is the contract above)
#[allow(clippy::mut_from_ref)]
pub(crate) unsafe fn tables(t: &SignalState) -> &mut Tables {
    // SAFETY: the caller's.
    unsafe { &mut *(*t.records.load(Ordering::Relaxed)).0.get() }
}

/// The calling thread's, to be read by code that a handler may interrupt: the handler leaves them as it found them.
fn look(t: &SignalState) -> &Tables {
    // SAFETY: a shared look; see above.
    unsafe { &*(*t.records.load(Ordering::Relaxed)).0.get() }
}

/// A new entry's id. The caller as for [`tables`].
pub(crate) fn serial(t: &SignalState) -> u64 {
    // (never wraps: one a nanosecond lasts five centuries)
    let n = t.serial.load(Ordering::Relaxed).wrapping_add(1);
    t.serial.store(n, Ordering::Relaxed);
    n
}

/// Run `f` with no handler run inside it (nothing is delivered as it ends: what is sent meanwhile is seen at the next look).
fn off<R>(t: &SignalState, f: impl FnOnce() -> R) -> R {
    t.depth.fetch_add(1, Ordering::SeqCst);
    let r = f();
    t.depth.fetch_sub(1, Ordering::SeqCst);
    r
}

/// The mapping of the stack `t` began on: asked once, when it is first needed. (0, 0): not known, and nothing is inferred dead on it.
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

/// The entries of `t`.
struct Entries<'a> {
    t: &'a SignalState,
}

impl Records for Entries<'_> {
    fn handler(&self, serial: u64) -> Option<Handler> {
        look(self.t).handlers.get(serial)
    }

    fn leave(&mut self, call: u64) {
        // SAFETY: the callers of the rules hold handlers off.
        let waits = unsafe { &mut tables(self.t).waits };
        let mut i = 0;
        while let Some((id, _, w)) = waits.entry(i) {
            if w.call == call {
                waits.remove(id);
            } else {
                i += 1;
            }
        }
    }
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
    let entries = look(t);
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
            holds: entries.holds.newest(),
        },
        top: entries.handlers.newest(),
    }
}

/// What lies under the code that runs, put in force.
fn write_under(t: &SignalState, under: &Under) {
    t.calling.store(u32::from(under.calling), Ordering::SeqCst);
    // (a place to be parked in is the process's: a `fork` child has none of its parent's, whatever an entry says)
    let now = t.nparked.load(Ordering::Relaxed) | t.forks.load(Ordering::Relaxed) << 16;
    t.nparked
        .store(levels::places(under.slots, now) & 0xffff, Ordering::SeqCst);
    t.masked_was.store(under.masked, Ordering::SeqCst);
    t.realwait.store(under.clocks, Ordering::SeqCst);
}

/// Put `w` in force for `t`, which is stopped, or is the calling thread with its depth raised, and cut its entries back to those
/// the words know. The depth goes last. The locks held are not let go here: the thread itself does that ([`put`]).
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
    // SAFETY: the caller's.
    unsafe { tables(t) }.back_to(w.top, w.place.wait, table::Fault::None);
    write_under(t, &w.under);
    t.depth.store(w.place.depth, Ordering::SeqCst);
}

/// A `siglongjmp` goes to the words `to`: the waits made since `setjmp` found them are left. (A wait that was there then, and
/// is under the code gone to, is older than the handler's entry above it.) The caller holds handlers off.
pub(crate) fn jumped(to: &Words, sp: u64) {
    let t = crate::sig::me();
    let class = |x: u64| stack_of(t, x);
    let (top, wait) = (to.top, to.place.wait);
    // SAFETY: the caller's.
    unsafe { tables(t) }.jumped(class, stack_of(t, sp), sp, top, wait, table::Fault::None);
}

/// [`write`] for the calling thread, which first lets go of the locks that the calls it leaves hold.
pub(crate) fn put(w: &Words, upto: u64) {
    let me = crate::sig::me();
    me.depth.fetch_add(1, Ordering::SeqCst);
    crate::file::leave_holds(w.under.holds, upto);
    write(me, w);
}

/// [`prune`] for a stream's entry about to be made at `at` (`Tables::prune_for_hold`). The caller as for [`tables`].
pub(crate) fn prune_for_hold(t: &SignalState, sp: u64, at: u64) {
    if !look(t).holds.is_empty() {
        let stack = stack_of(t, sp);
        let class = |x: u64| stack_of(t, x);
        // SAFETY: the caller's.
        unsafe { tables(t) }.prune_for_hold(class, stack, sp, at, table::Fault::None);
    }
}

/// An entry is about to be made at `at` by code of `t` that stands at `sp`: what that shows to be dead goes (`table::dead`), and
/// nothing is released. `outermost`: the code is in no library call and no wait, so what lay under the oldest dead handler is what
/// lies under it, and is put back; elsewhere handlers' entries wait for such a look, but one whose very place is taken.
///
/// The caller as for [`tables`].
#[inline]
pub(crate) fn prune(t: &SignalState, sp: u64, at: u64, outermost: bool) {
    if any(t) || !look(t).holds.is_empty() {
        prune_some(t, sp, at, outermost);
    }
}

#[inline(never)]
fn prune_some(t: &SignalState, sp: u64, at: u64, outermost: bool) {
    let stack = stack_of(t, sp);
    let class = |x: u64| stack_of(t, x);
    // SAFETY: the caller's.
    let entries = unsafe { tables(t) };
    if let Some(h) = entries.prune(class, stack, sp, at, outermost, table::Fault::None) {
        let under = levels::left_under(&Entries { t }, &h);
        write_under(t, &under);
    }
    // (said under the caller's contract: no entry can be made meanwhile)
    if look(t).nothing_to_look_for(table::Fault::None) {
        t.any_entry.store(0, Ordering::Relaxed);
    }
}

/// Whether `t` may have something to look for: one load, which every entry of the library's pays. A handler's or a wait's entry
/// sets it (a stream's says nothing of the words), and a look that leaves nothing entered clears it.
#[inline]
pub(crate) fn any(t: &SignalState) -> bool {
    t.any_entry.load(Ordering::Relaxed) != 0
}

/// An entry has been made for `t`.
#[inline]
pub(crate) fn note_entry(t: &SignalState) {
    t.any_entry.store(1, Ordering::Relaxed);
}

/// Whether `t` has no room for another handler's or wait's entry: no handler is then run on it, as with every place to park a
/// call in taken.
pub(crate) fn full(t: &SignalState) -> bool {
    let entries = look(t);
    entries.handlers.is_full() || entries.waits.is_full()
}

/// The calling thread makes a wait, in the frame at `at`, while the words name the wait `around` (0: none). The entry's id, 0 if
/// there is no room: that wait is then not to be interrupted.
pub(crate) fn wait_begin(around: u64, at: u64) -> u64 {
    let t = crate::sig::me();
    let program = t.depth.load(Ordering::Relaxed) == 0 && t.in_call.load(Ordering::Relaxed) == 0;
    off(t, || {
        if any(t) {
            let sp = crate::sig::stack_pointer() as u64;
            let (stack, class) = (stack_of(t, sp), |x: u64| stack_of(t, x));
            // SAFETY: handlers are off.
            let entries = unsafe { tables(t) };
            let none = table::Fault::None;
            if let Some(h) = entries.prune_for_wait(class, stack, sp, at, program, none) {
                let under = levels::left_under(&Entries { t }, &h);
                write_under(t, &under);
            }
        }
        let id = serial(t);
        let if_left = levels::program(&Entries { t }, look(t).handlers.newest());
        // SAFETY: handlers are off.
        let waits = unsafe { &mut tables(t).waits };
        let wait = Wait {
            serial: id,
            call: waits.get(around).map_or(id, |w| w.call),
            if_left,
        };
        note_entry(t);
        if waits.push(id, Key { at, pinned: false }, wait) {
            id
        } else {
            0
        }
    })
}

/// The wait `id` is over, however its code was come to. False: its call was left, and this code must not go on.
pub(crate) fn wait_end(id: u64) -> bool {
    if id == 0 {
        return true;
    }
    let t = crate::sig::me();
    off(t, || {
        // SAFETY: handlers are off.
        let waits = unsafe { &mut tables(t).waits };
        let on = waits.get(id).is_some();
        waits.remove(id);
        on
    })
}

/// A handler is to run over the code of `t` whose words are `now`, taken at `pc` and `sp`, its frame at `at`: `now` becomes the
/// words it starts with. Its entry is made, unless nothing of the library's is under the context. False: there was no room for
/// it. The caller as for [`tables`], and has [`prune`]d.
#[allow(clippy::too_many_arguments)]
fn enter_handler(
    t: &SignalState,
    now: &mut Words,
    at: u64,
    (pc, sp): (u64, u64),
    (mark, then): (u32, u64),
    framed: bool,
) -> bool {
    let wait = look(t).waits.get(now.place.wait);
    let new = Handler {
        serial: serial(t),
        mark,
        then,
        pc,
        sp,
        framed,
        ..Handler::default()
    };
    let mut h = levels::deliver(&Entries { t }, now, wait, new, Fault::None);
    if levels::unrecorded(&h, Fault::None) {
        now.top = h.saved.top;
        return true;
    }
    h.started = !framed;
    let key = Key {
        at,
        // (a fault inside a library function: it is left by a seen exit or not at all)
        pinned: h.saved.place.depth > 0 && h.in_call.call == 0,
    };
    note_entry(t);
    // SAFETY: the caller's.
    unsafe { tables(t) }.handlers.push(h.serial, key, h)
}

/// The calling thread runs a handler itself, which begins at once.
pub(crate) fn deliver(now: &mut Words, at: u64, taken: (u64, u64), run: (u32, u64)) {
    // (there is room: a thread without is given none)
    enter_handler(crate::sig::me(), now, at, taken, run, false);
}

/// The signal thread makes a frame at `at` for `t`, which is stopped. False: no room for its entry.
#[must_use]
pub(crate) fn pushed(
    t: &SignalState,
    now: &mut Words,
    at: u64,
    taken: (u64, u64),
    run: (u32, u64),
) -> bool {
    enter_handler(t, now, at, taken, run, true)
}

/// The handler of the frame at `at` has begun.
pub(crate) fn started(at: u64) {
    let t = crate::sig::me();
    off(t, || {
        // SAFETY: handlers are off.
        let handlers = unsafe { &mut tables(t).handlers };
        if let Some((id, _)) = handlers.at(at) {
            if let Some(h) = handlers.entry_mut(id) {
                h.started = true;
            }
        }
    });
}

/// The newest hold there was as the handler `top` was delivered (0: no record of one): the most a seen exit out of it lets go of.
pub(crate) fn held_under(top: u64) -> u64 {
    let entries = look(crate::sig::me());
    entries.handlers.get(top).map_or(0, |h| h.saved.under.holds)
}

/// The handler whose frame is at `at` has returned, its context saying `pc`, `sp` and `mask`: what the thread's words are to be,
/// the mask it goes on with, whether the context says where it was taken, and what [`held_under`] it. `None`: it has no entry. A call left for good is
/// left here. The caller holds handlers off.
#[inline(never)]
pub(crate) fn returns(at: u64, pc: u64, sp: u64, mask: u64) -> Option<(Words, u64, bool, u64)> {
    let t = crate::sig::me();
    let (_, h) = look(t).handlers.at(at)?;
    if (h.pc, h.sp) == (pc, sp) {
        let (w, then) = levels::resumes(h.saved, h.mark, h.then, mask, Fault::None);
        return Some((w, then, true, h.saved.under.holds));
    }
    let mut now = read(t);
    let then = levels::handler_returns(&mut Entries { t }, &mut now, &h, pc, sp, mask, Fault::None);
    Some((now, then, false, h.saved.under.holds))
}

/// The words for code that goes on with nothing of the library's under it, after a handler that had no entry: the streams held
/// stay held.
pub(crate) fn plain_now(t: &SignalState, w: Words) -> Words {
    let entries = look(t);
    // (the places parked are the thread's: counted from what it says now)
    let mut now = w;
    now.under.slots = read(t).under.slots;
    levels::goes_on_unrecorded(now, entries.handlers.newest(), entries.holds.newest())
}

/// The trailer of a frame whose return is to put `w` in force as it is.
pub(crate) fn direct(w: &Words) -> Record {
    let mut r: Record = [0; sigframe::TRAILER_WORDS];
    r[SAVED..SAVED + PACKED].copy_from_slice(&pack(w));
    r[MAGIC] = DIRECT;
    r
}

/// The words of a trailer that [`direct`] made.
pub(crate) fn of_direct(r: &Record) -> Option<Words> {
    (r[MAGIC] == DIRECT).then(|| unpack(&r[SAVED..SAVED + PACKED]))
}

/// The calling thread, a `fork` child's, found the library elsewhere than where a frame of its parent's was made: the `pc` of
/// each entry of a handler on a frame of the signal thread's is moved as that frame's registers are, all at once (a handler may load
/// the context of one further down). A handler the thread runs itself is compared with the capture it took, which is not moved.
pub(crate) fn relocate(moved: crate::forkframes::Moved) {
    let t = crate::sig::me();
    off(t, || {
        // SAFETY: handlers are off.
        let handlers = unsafe { &mut tables(t).handlers };
        for i in 0..handlers.len() {
            let Some((id, _, _)) = handlers.entry(i) else {
                continue;
            };
            if let Some(h) = handlers.entry_mut(id) {
                if h.framed && h.pc.wrapping_sub(moved.was) < moved.len {
                    h.pc = h.pc - moved.was + moved.here;
                }
            }
        }
    });
}

/// Whether `t` has a handler's entry (a test hook; read as `t` runs).
pub(crate) fn recorded(t: &SignalState) -> bool {
    !look(t).handlers.is_empty()
}

/// The calling thread's handlers (a test hook): how many run on frames the signal thread made, and how many of those it runs
/// itself have an entry.
pub(crate) fn paths() -> (u32, u32) {
    let t = crate::sig::me();
    let (mut i, mut own) = (0, 0);
    while let Some((_, _, h)) = look(t).handlers.entry(i) {
        own += u32::from(!h.framed);
        i += 1;
    }
    (t.framed.load(Ordering::Relaxed), own)
}
