//! What a heal gives back (OD512). A jump nobody saw leaves calls whose records may be written over before the thread next looks,
//! so nothing is undone record by record: the records gone are dropped unread, and what the thread holds or is marked for is worked
//! out again from what is still there to say so.
//!
//! A stream is held as often as `flockfile` (counted on the stream) and the surviving calls' records say, is marked as waited on only
//! if a surviving record waits for its input, and the thread is queued as a walk only if a surviving record is a walk's. All of it is
//! done with handlers off, from the first record dropped to the last thing given back: one that came between and jumped away would
//! leave the rest undone for good, since nothing is left that looks gone.
//!
//! Handlers run on a thread only where no call of its is half made (a lock granted and not yet recorded, a take recorded and not yet
//! counted), which the records do not describe.

/// The kind of a call's record.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// A take of a stream's lock.
    Take,
    /// A take made while the process had one thread: no lock is held.
    Unlocked,
    /// The holder waits for input.
    Input,
    /// A walk queued for a busy stream.
    Queued,
}

/// A fault planted by the model's test, to see that it is caught. The library passes [`Fault::None`].
#[doc(hidden)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fault {
    None,
    /// Handlers run while the heal does.
    HandlersOn,
    /// Nothing is given back.
    KeepsAll,
    /// A stream's lock is not given back.
    KeepsHold,
    /// A stream stays marked as waited on.
    KeepsMark,
    /// The thread stays queued as a walk.
    KeepsQueued,
    /// What `flockfile` took is given back too.
    TakesFlocked,
    /// A frame's arrival lets handlers come before the record it has named is written.
    OnBeforeWritten,
}

/// What the surviving records of a thread say of one stream (`takes`, `input`) and of the thread (`queued`).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Said {
    pub takes: u32,
    pub input: bool,
    pub queued: bool,
}

impl Said {
    /// Count a surviving record, `of` being whether it names the stream asked about.
    pub fn record(&mut self, kind: Kind, of: bool) {
        match kind {
            Kind::Queued => self.queued = true,
            Kind::Take if of => self.takes += 1,
            Kind::Input if of => self.input = true,
            _ => {}
        }
    }
}

/// Whether a stream whose lock the thread holds `held` times, `flocked` of them by `flockfile`, and that is `marked` as waited on, is
/// held once more than anything says, and whether its mark is one that nothing says.
pub fn owed(held: u32, flocked: u32, marked: bool, said: Said, fault: Fault) -> (bool, bool) {
    let by_program = if fault == Fault::TakesFlocked {
        0
    } else {
        flocked
    };
    (
        fault != Fault::KeepsHold && held > by_program.saturating_add(said.takes),
        fault != Fault::KeepsMark && marked && !said.input,
    )
}

/// The thread being healed.
pub trait Healing {
    /// No handler runs from here (`true`), or one may again.
    fn handlers_off(&mut self, off: bool);
    /// Drop the records that are gone, unread, and put the words in force.
    fn drop_records(&mut self);
    /// Leave the walks' queue if no surviving record is a walk's.
    fn mend_queue(&mut self, fault: Fault);
    /// Give back what each stream is held or marked for that nothing says.
    fn mend_streams(&mut self, fault: Fault);
}

/// The heal of a thread.
pub fn heal(thread: &mut impl Healing, fault: Fault) {
    if fault != Fault::HandlersOn {
        thread.handlers_off(true);
    }
    thread.drop_records();
    if fault != Fault::KeepsAll {
        if fault != Fault::KeepsQueued {
            thread.mend_queue(fault);
        }
        thread.mend_streams(fault);
    }
    if fault != Fault::HandlersOn {
        thread.handlers_off(false);
    }
}

/// A frame of the signal thread's whose handler is about to run. Its record is pending: what lies under it is healed, it is named in
/// the block and then written.
pub trait Arriving {
    /// No handler runs from here (`true`), or one may again.
    fn handlers_off(&mut self, off: bool);
    /// Heal what lies under the frame, and name the record in the block.
    fn heal_and_name(&mut self);
    /// Give back what the heal dropped.
    fn mend(&mut self);
    /// Write the record whole.
    fn write_record(&mut self);
}

/// Complete an arriving frame's record. Handlers stay off until it is written: one that came between would find a record the block
/// names and that does not yet say what lies under it, and completing it from there leads back to it without end.
pub fn arrive(frame: &mut impl Arriving, fault: Fault) {
    frame.handlers_off(true);
    frame.heal_and_name();
    frame.mend();
    if fault == Fault::OnBeforeWritten {
        frame.handlers_off(false);
    }
    frame.write_record();
    if fault != Fault::OnBeforeWritten {
        frame.handlers_off(false);
    }
}
