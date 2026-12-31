//! The signal table of a program: the dispositions, the masks and the flags set by `sigaction`, the blocked set and the pending set,
//! and the one step that decides what is delivered next. The table and the process-wide pending set are the process's; the mask and the
//! pending set of one thread are the caller's to keep and are passed in (SGN2). Pure (no handler is called here); the C library runs the handler and puts
//! the blocked set back. Tested on the host against the host's own `sigaction` and `sigprocmask` (nesting, masks, `SA_NODEFER`,
//! `SA_RESETHAND`).

pub const SIG_DFL: usize = 0;
pub const SIG_IGN: usize = 1;

#[derive(Clone, Copy)]
pub struct SigTable {
    pub handler: [usize; 65],
    pub mask: [u64; 65],
    pub flags: [i32; 65],
    /// The signals sent to the process and not yet taken by a thread.
    pub pending: u64,
}

/// A signal chosen for delivery and what the table was before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ready {
    pub sig: i32,
    pub handler: usize,
    pub flags: i32,
    /// The blocked set to put back when a handler returns.
    pub old_blocked: u64,
}

pub fn bit(sig: i32) -> u64 {
    1u64 << (sig - 1)
}

impl SigTable {
    pub const fn new() -> Self {
        SigTable {
            handler: [SIG_DFL; 65],
            mask: [0; 65],
            flags: [0; 65],
            pending: 0,
        }
    }

    /// Before `sig`'s disposition changes: a signal that is pending, not blocked (`blocked`: the caller's mask) and ignored (by `SIG_IGN` or by its default) was
    /// discarded when it came, and a handler installed now does not get it. A blocked one stays.
    pub fn discard_ignored(&mut self, sig: i32, own: &mut u64, blocked: u64) {
        let ignored = match self.handler[sig as usize] {
            SIG_IGN => true,
            SIG_DFL => matches!(default_action(sig), Action::Ignore),
            _ => false,
        };
        let bit = 1u64 << (sig - 1);
        if ignored && blocked & bit == 0 {
            self.pending &= !bit;
            *own &= !bit;
        }
    }

    /// The signals a thread with the pending set `own` and the mask `blocked` could be given now.
    pub fn open(&self, own: u64, blocked: u64) -> u64 {
        (self.pending | own) & !blocked
    }

    /// Take the lowest-numbered signal that is pending for the thread (`own`) or the process and is not in `blocked`, if any; one pending
    /// for both is taken from the thread's set first. When it has a handler (neither default nor ignored), `blocked` grows by the
    /// handler's mask and, unless `nodefer` is set in its flags, the signal itself, and `resethand` makes the disposition the default
    /// again, as `sigaction` says; the caller runs the handler and then sets the mask back to `old_blocked`. The flag values are the
    /// caller's (they differ between systems).
    pub fn take_ready(
        &mut self,
        own: &mut u64,
        blocked: &mut u64,
        nodefer: i32,
        resethand: i32,
    ) -> Option<Ready> {
        let ready = self.open(*own, *blocked);
        if ready == 0 {
            return None;
        }
        let sig = ready.trailing_zeros() as i32 + 1;
        if *own & bit(sig) != 0 {
            *own &= !bit(sig);
        } else {
            self.pending &= !bit(sig);
        }
        Some(self.take(sig, blocked, nodefer, resethand))
    }

    /// The delivery of `sig` itself, whatever is pending (a fault is delivered with nothing pended, SGN3): `blocked` grows and `resethand`
    /// acts as for [`take_ready`](Self::take_ready).
    pub fn take(&mut self, sig: i32, blocked: &mut u64, nodefer: i32, resethand: i32) -> Ready {
        let (handler, mask, flags) = (
            self.handler[sig as usize],
            self.mask[sig as usize],
            self.flags[sig as usize],
        );
        let old_blocked = *blocked;
        if handler > SIG_IGN {
            *blocked |= mask | if flags & nodefer == 0 { bit(sig) } else { 0 };
            if flags & resethand != 0 {
                self.handler[sig as usize] = SIG_DFL;
            }
        }
        Ready {
            sig,
            handler,
            flags,
            old_blocked,
        }
    }
}

/// What a signal does to a program that has not asked for anything else (POSIX 2.4.3, the table of default actions).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// T: end the program as killed by the signal.
    Terminate,
    /// A: end it as killed by the signal, "with additional actions" (a core file on Unix; there are none here, so the same).
    Abort,
    /// I: nothing.
    Ignore,
    /// S: stop the program (needs the kernel's suspend; until then the library treats it as `Ignore`).
    Stop,
    /// C: continue a stopped program, otherwise nothing.
    Continue,
}

/// The default action of signal `sig` (Linux numbers). Signals with no number of their own (the real-time range) terminate; the
/// non-POSIX `SIGWINCH` is ignored, as everywhere.
pub fn default_action(sig: i32) -> Action {
    match sig {
        1 | 2 | 9 | 10 | 12 | 13 | 14 | 15 | 26 | 27 | 29 => Action::Terminate,
        3 | 4 | 5 | 6 | 7 | 8 | 11 | 24 | 25 | 31 => Action::Abort,
        17 | 23 | 28 => Action::Ignore,
        19..=22 => Action::Stop,
        18 => Action::Continue,
        _ => Action::Terminate,
    }
}

/// The signal a fault kind (`abi::arch::fault`, the number in a fault exit code `-1000 - kind`) stands for: a misaligned access
/// SIGBUS, as a pager's failure is (a touch past a file's end, a store a full disk refuses, a page that could not be read: SGN3), an illegal
/// instruction SIGILL, a breakpoint SIGTRAP, every access and page fault SIGSEGV.
pub fn fault_signal(kind: u64) -> i32 {
    match kind {
        4 | 6 => 7,
        2 => 4,
        3 => 5,
        _ => 11,
    }
}

impl Default for SigTable {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Action::*;

    /// POSIX 2.4.3's table (and `SIGSTKFLT`'s absence): every signal of the base and XSI lists, Linux numbers.
    #[test]
    fn default_actions_are_the_posix_table() {
        let table: &[(i32, &str, Action)] = &[
            (6, "ABRT", Abort),
            (14, "ALRM", Terminate),
            (7, "BUS", Abort),
            (17, "CHLD", Ignore),
            (18, "CONT", Continue),
            (8, "FPE", Abort),
            (1, "HUP", Terminate),
            (4, "ILL", Abort),
            (2, "INT", Terminate),
            (9, "KILL", Terminate),
            (13, "PIPE", Terminate),
            (3, "QUIT", Abort),
            (11, "SEGV", Abort),
            (19, "STOP", Stop),
            (15, "TERM", Terminate),
            (20, "TSTP", Stop),
            (21, "TTIN", Stop),
            (22, "TTOU", Stop),
            (10, "USR1", Terminate),
            (12, "USR2", Terminate),
            (29, "POLL", Terminate),
            (27, "PROF", Terminate),
            (31, "SYS", Abort),
            (5, "TRAP", Abort),
            (23, "URG", Ignore),
            (26, "VTALRM", Terminate),
            (24, "XCPU", Abort),
            (25, "XFSZ", Abort),
        ];
        for &(n, name, want) in table {
            assert_eq!(default_action(n), want, "SIG{name}");
        }
        assert_eq!(default_action(28), Ignore); // SIGWINCH
        for rt in 34..=64 {
            assert_eq!(default_action(rt), Terminate, "real-time {rt}");
        }
    }

    #[test]
    fn a_handler_installed_later_does_not_get_a_signal_that_was_ignored() {
        let (chld, term) = (17, 15);
        let bit = |s: i32| 1u64 << (s - 1);
        let mut t = SigTable::new();
        // ignored by its default, and by SIG_IGN: discarded
        t.pending = bit(chld) | bit(term);
        t.handler[term as usize] = SIG_IGN;
        let mut own = bit(chld);
        t.discard_ignored(chld, &mut own, 0);
        t.discard_ignored(term, &mut own, 0);
        assert_eq!((t.pending, own), (0, 0));
        // blocked: it stays
        t.pending = bit(chld);
        t.discard_ignored(chld, &mut own, bit(chld));
        assert_eq!(t.pending, bit(chld));
        assert_eq!(t.open(0, bit(chld)), 0);
        // a default that acts, and a handler: it stays
        t.handler[term as usize] = SIG_DFL;
        t.pending = bit(term);
        t.discard_ignored(term, &mut own, 0);
        t.handler[chld as usize] = 2;
        t.pending |= bit(chld);
        t.discard_ignored(chld, &mut own, 0);
        assert_eq!(t.open(0, 0), bit(term) | bit(chld));
    }

    /// SGN2: the lowest number of both pending sets; one in both is the thread's first, and the process's stays for the next.
    #[test]
    fn a_thread_takes_from_its_own_set_and_the_processs() {
        let (mut t, mut own, mut blocked) = (SigTable::new(), bit(15), 0);
        t.pending = bit(10) | bit(15);
        t.handler[10] = 2;
        t.handler[15] = 2;
        let r = t.take_ready(&mut own, &mut blocked, 0, 0).unwrap();
        assert_eq!(
            (r.sig, t.pending, own, blocked),
            (10, bit(15), bit(15), bit(10))
        );
        let r = t.take_ready(&mut own, &mut blocked, 0, 0).unwrap();
        assert_eq!(
            (r.sig, t.pending, own, r.old_blocked),
            (15, bit(15), 0, bit(10))
        );
        assert!(t.take_ready(&mut own, &mut blocked, 0, 0).is_none());
    }

    #[test]
    fn faults_become_the_signals_linux_gives() {
        // the kinds of `abi::arch::fault`: PAGE_FAULT 1, ILLEGAL 2, BREAKPOINT 3, MISALIGNED 4, ACCESS 5, PAGER 6, STACK_OVERFLOW 7
        for (kind, sig) in [(1, 11), (2, 4), (3, 5), (4, 7), (5, 11), (6, 7), (7, 11)] {
            assert_eq!(fault_signal(kind), sig, "kind {kind}");
        }
    }
}
