//! A supervisor's decisions as pure logic (NET-SPEC 9.2): given that a child exited at time `now`, restart it (after
//! what delay) or give up. The restart *intensity* rule: more than `per_child` restarts of one child within
//! `per_child_window`, or more than `overall` restarts of all children within `overall_window`, and the supervisor is
//! `Down` for good. The restart delay grows with the number of recent restarts of that child, so a crash loop does not
//! spin. `no_std`, no `alloc` (the history is a `falloc::FVec`, its room made when the supervisor is: `on_exit` never allocates, so one refusal cannot take a running supervisor down), no `unsafe`; time is an opaque nanosecond count the caller passes in.
#![no_std]
#![forbid(unsafe_code)]

pub mod console;
pub mod wait;

use falloc::{FVec, NoMemory, Reserved};

pub type Time = u64;
pub const MS: Time = 1_000_000;
pub const SEC: Time = 1_000_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    pub per_child: usize,
    pub per_child_window: Time,
    pub overall: usize,
    pub overall_window: Time,
    /// The delay before restart number `n` within the window (`n` counts from 0; beyond the table, the last entry).
    pub delays: [Time; 3],
}

impl Policy {
    /// The network stack's: 3 restarts in 30 s per child, 6 in 60 s overall, delays 0, 250 ms, 1 s.
    pub const NET: Policy = Policy {
        per_child: 3,
        per_child_window: 30 * SEC,
        overall: 6,
        overall_window: 60 * SEC,
        delays: [0, 250 * MS, SEC],
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Start the child again after `delay`.
    Restart { delay: Time },
    /// The restart intensity was exceeded (or the child may not be restarted): the supervisor stops restarting.
    Down,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownReason {
    ChildIntensity,
    OverallIntensity,
    NoRestart,
}

/// The restart history of a set of children.
pub struct Supervisor {
    policy: Policy,
    /// `(child, time)` of every restart granted, oldest first.
    restarts: FVec<(usize, Time)>,
    down: Option<DownReason>,
}

impl Supervisor {
    /// A supervisor of `children` children. The room for its whole history is made here (the entries kept are fewer than `overall`, and fewer than
    /// `per_child` for each child, within the windows, plus the one being added), so `on_exit` allocates nothing: `NoMemory` is for the starter to
    /// answer, once.
    pub fn new(policy: Policy, children: usize) -> Result<Supervisor, NoMemory> {
        let most = policy
            .overall
            .max(policy.per_child.saturating_mul(children))
            .saturating_add(1);
        let mut restarts = FVec::new();
        restarts.try_reserve_exact(most)?;
        Ok(Supervisor {
            policy,
            restarts,
            down: None,
        })
    }

    pub fn is_down(&self) -> bool {
        self.down.is_some()
    }

    pub fn down_reason(&self) -> Option<DownReason> {
        self.down
    }

    /// Restarts of `child` granted within the window ending at `now`.
    pub fn recent(&self, child: usize, now: Time) -> usize {
        self.restarts
            .iter()
            .filter(|&&(c, t)| c == child && now.saturating_sub(t) < self.policy.per_child_window)
            .count()
    }

    /// Restarts of any child within the overall window ending at `now`.
    pub fn recent_overall(&self, now: Time) -> usize {
        self.restarts
            .iter()
            .filter(|&&(_, t)| now.saturating_sub(t) < self.policy.overall_window)
            .count()
    }

    /// `child` exited at `now`. `restartable` false: its exit code says it must not be started again (a driver that
    /// found the device unusable): the supervisor is down at once. Once down, always `Down`.
    pub fn on_exit(&mut self, child: usize, now: Time, restartable: bool) -> Action {
        if self.down.is_some() {
            return Action::Down;
        }
        if !restartable {
            self.down = Some(DownReason::NoRestart);
            return Action::Down;
        }
        let own = self.recent(child, now);
        if own >= self.policy.per_child {
            self.down = Some(DownReason::ChildIntensity);
            return Action::Down;
        }
        if self.recent_overall(now) >= self.policy.overall {
            self.down = Some(DownReason::OverallIntensity);
            return Action::Down;
        }
        // forget history older than the longest window
        let keep = self.policy.per_child_window.max(self.policy.overall_window);
        let mut kept = 0;
        for i in 0..self.restarts.len() {
            let entry = self.restarts[i];
            if now.saturating_sub(entry.1) < keep {
                self.restarts[kept] = entry;
                kept += 1;
            }
        }
        self.restarts.truncate(kept);
        // (the room was made in `new`: a history over its bound is a caller with more children than it said)
        self.restarts.try_push((child, now)).reserved();
        let delay = self.policy.delays[own.min(self.policy.delays.len() - 1)];
        Action::Restart { delay }
    }
}

/// What ended a login session, from the watch key that fired first (`init`'s session supervisor: key 0 the shell, 1 `consoled`,
/// 2 the launcher, 3 `memfsd`, 9 a `halt` message). A port reports what became ready **oldest first** (PQ1), so when the shell
/// exits normally `consoled` can be reported before it: `consoled` ends with code 0 as soon as the shell's console closes, which is
/// before the shell process has finished ending. That is the session ending, not a service dying; only a `consoled` that ended
/// with a failure code, or any other service that ended, is a service dying.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionEnd {
    Halt,
    /// The shell ended (exit, Ctrl-D, crash), or a server of the session left cleanly because the shell's connections to it closed.
    ShellEnded,
    ServiceDied,
}

pub const KEY_SHELL: u64 = 0;
pub const KEY_CONSOLED: u64 = 1;
pub const KEY_LAUNCHER: u64 = 2;
pub const KEY_MEMFSD: u64 = 3;
pub const KEY_HALT: u64 = 9;

/// `exit` is the exit code of the server the key names, when it has ended (`None` when it cannot be read). Each of them ends with 0 only
/// once its last client has gone, which is the shell ending: its handles close a moment before the shell itself is reported ended, and a port
/// reports the oldest ready thing first (T418).
pub fn session_end(key: u64, exit: Option<u64>) -> SessionEnd {
    match key {
        KEY_HALT => SessionEnd::Halt,
        KEY_SHELL => SessionEnd::ShellEnded,
        KEY_CONSOLED | KEY_LAUNCHER | KEY_MEMFSD if exit == Some(0) => SessionEnd::ShellEnded,
        _ => SessionEnd::ServiceDied,
    }
}
