//! A handler's record as words on a stack, and when it is to be believed.
//!
//! A record that a jump nobody saw left behind lies where the library's own frames run: any of its words may have been written over,
//! and it is still read (it says what lay under it). So a record is believed only whole: its last word checks every other one and the
//! address it lies at. And no record that is there may ever be found wanting, so it is changed only while no handler can run on the
//! thread ([`update`]).

/// The words of a record.
pub const WORDS: usize = 24;
/// The mark of a record.
pub const MAGIC: usize = 0;
/// Its serial, which is also where it lies.
pub const ID: usize = 1;
/// The check of the words before it and of the record's address.
pub const CHECK: usize = WORDS - 1;
/// What [`MAGIC`] says of a record.
pub const RECORD: u64 = 0x6472_6f63_6572_6c68;

/// A fault planted by the test, to see that it is caught. The library passes [`Fault::None`].
#[doc(hidden)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fault {
    None,
    /// The mark and the serial alone are looked at.
    TwoWords,
    /// The address is not checked.
    NoAddress,
    /// A word is left out of the check.
    SkipsAWord,
    /// A record is changed while handlers can run.
    Unexcluded,
}

/// The check word of the record `r` that lies at `at`. Each word goes in with its place, through a multiplication, so that a run
/// of zeros, a repeated word, words that changed places and another record's words do not give the same.
pub fn check(at: u64, r: &[u64; WORDS], fault: Fault) -> u64 {
    let mix = |c: u64, w: u64| {
        (c ^ w)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .rotate_left(29)
            .wrapping_add(0x2545_f491_4f6c_dd1d)
    };
    let mut c = 0x1319_8a2e_0370_7344;
    if fault != Fault::NoAddress {
        c = mix(c, at);
    }
    for (i, &w) in r.iter().enumerate().take(CHECK) {
        if fault != Fault::SkipsAWord || i != CHECK - 1 {
            c = mix(c, w.wrapping_add(i as u64));
        }
    }
    c
}

/// Make `r`, which is to lie at `at`, a record that is believed.
pub fn seal(at: u64, r: &mut [u64; WORDS]) {
    r[CHECK] = check(at, r, Fault::None);
}

/// Whether what was read at `at` is the whole record named `id`.
pub fn believed(at: u64, id: u64, r: &[u64; WORDS], fault: Fault) -> bool {
    r[MAGIC] == RECORD
        && r[ID] == id
        && (fault == Fault::TwoWords || r[CHECK] == check(at, r, fault))
}

/// A step of a change to a record that is there.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Step {
    /// No handler may run on the thread from here (the library's depth is raised)...
    Off,
    /// Store this word.
    Store(usize, u64),
    /// ... to here.
    On,
}

/// The record at `at`, which says `old`, is to say `new`: the steps, the check word rewritten among them.
pub fn update(
    at: u64,
    old: &[u64; WORDS],
    new: &[u64; WORDS],
    fault: Fault,
    mut step: impl FnMut(Step),
) {
    if old[..CHECK] == new[..CHECK] {
        return;
    }
    if fault != Fault::Unexcluded {
        step(Step::Off);
    }
    for i in 0..CHECK {
        if old[i] != new[i] {
            step(Step::Store(i, new[i]));
        }
    }
    step(Step::Store(CHECK, check(at, new, fault)));
    if fault != Fault::Unexcluded {
        step(Step::On);
    }
}
