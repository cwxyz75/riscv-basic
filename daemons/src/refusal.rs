//! What the supervisors (`netsup`, `volmgr`) share about a start that is refused (FA9, OD422): which statuses are a refusal for room, and the
//! handles a start holds until it hands them on.

use falloc::{NoMemory, OrAbort};
use rt::sys;

/// Why a start did not happen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fail {
    /// The heap refused.
    Heap,
    /// The kernel (or a server) refused for room: `NoMemory`, `Quota`.
    Room,
    /// Anything else, with the exit code of the stage.
    Code(i32),
}

impl Fail {
    pub fn is_refusal(self) -> bool {
        matches!(self, Fail::Heap | Fail::Room)
    }

    #[allow(dead_code)] // (`volmgr` records a volume instead of ending)
    /// At start-up: a refusal of the heap aborts; otherwise the exit code (`code` for the kernel's refusal).
    pub fn at_startup(self, what: &str, code: i32) -> i32 {
        match self {
            Fail::Heap => Err::<i32, _>(NoMemory).or_abort(what),
            Fail::Room => code,
            Fail::Code(c) => c,
        }
    }
}

impl From<NoMemory> for Fail {
    fn from(_: NoMemory) -> Fail {
        Fail::Heap
    }
}

/// Is `status` a refusal for room?
pub fn room(status: i32) -> bool {
    use rt::abi::status::Status;
    status == Status::NoMemory.code()
        || status == Status::Quota.code()
        || status == proto::file::status::QUOTA
}

pub fn refused(status: i32, code: i32) -> Fail {
    if room(status) {
        Fail::Room
    } else {
        Fail::Code(code)
    }
}

pub fn spawn_failed(e: rt::spawn::SpawnError, code: i32) -> Fail {
    use rt::spawn::SpawnError as E;
    match e {
        E::Sys(s) if room(s) => Fail::Room,
        E::ProcessLimit => Fail::Room,
        _ => Fail::Code(code),
    }
}

/// The most handles a child is started with.
const HANDLES: usize = 12;

/// Handles not yet given to anyone: closed on drop. [`Handles::give`] is the moment a spawn or a message takes them.
pub struct Handles {
    h: [u64; HANDLES],
    n: usize,
}

impl Handles {
    pub fn new() -> Handles {
        Handles {
            h: [0; HANDLES],
            n: 0,
        }
    }

    /// Hold `h`; returns its place (the index a startup message names it by).
    pub fn push(&mut self, h: u64) -> u32 {
        let at = self.n;
        match self.h.get_mut(at) {
            Some(slot) => {
                *slot = h;
                self.n += 1;
            }
            // INVARIANT: no child is given more than `HANDLES` handles
            None => {
                sys::handle_close(h);
            }
        }
        at as u32
    }

    /// The handles, which are no longer closed here.
    pub fn give(&mut self) -> ([u64; HANDLES], usize) {
        let n = core::mem::take(&mut self.n);
        (self.h, n)
    }
}

impl Drop for Handles {
    fn drop(&mut self) {
        for &h in &self.h[..self.n] {
            sys::handle_close(h);
        }
    }
}
