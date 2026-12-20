//! A host rig for the PI futex (NR10): the threads' futex nodes (`kcore::futex::Arena`), the donation graph (`HostGraph`) and one bucket's `PiFutexes`, with
//! the sink the kernel makes: a change of a thread's effective priority marks its node (`FutexNode::mark_stale`), and the thread files itself again when it
//! runs (`PiFutexes::refile`: here `Rig::refile_marked`, which `unlock` makes first, so the pick of the best waiter is the pick at the priorities of now).
//! Included by `#[path = "common/pirig.rs"] mod pirig;`.
#![allow(dead_code)]

use kcore::donate::{self, host::HostGraph, Change};
use kcore::futex::{Arena, FutexNode, Key, NodeId, Nodes};
use kcore::pifutex::{Lock, Outcome, Owner, PiError, PiFutexes, Unlock, Word};
use std::cell::Cell;

/// What the kernel's sink does for a change: the node of a queued PI waiter is marked, its thread files it again.
pub fn mark(arena: &Arena, c: Change) {
    if let Some(n) = arena.get(c.tid) {
        n.mark_stale();
    }
}

/// The nodes through which the table is reached, counting each look at a node (a touch: following a link, or reading a head).
pub struct Counted<'a>(pub &'a Arena, pub &'a Cell<usize>);

impl Nodes for Counted<'_> {
    fn node(&self, id: NodeId) -> &FutexNode {
        self.1.set(self.1.get() + 1);
        self.0.node(id)
    }
}

pub struct Rig {
    pub arena: Arena,
    pub d: HostGraph,
    pub pi: PiFutexes,
    /// The waiters an operation ended, in the order `then` was told them.
    pub woken: Vec<u64>,
    /// How many marks a change made (a mark that was new).
    pub marks: usize,
    /// How many times an operation looked at a node by its name (`Counted`): what an operation costs in nodes.
    pub touches: Cell<usize>,
    tids: Vec<u64>,
}

impl Rig {
    pub fn new(threads: &[(u64, u8)]) -> Rig {
        let mut r = Rig {
            arena: Arena::new(),
            d: HostGraph::new(),
            pi: PiFutexes::new(0),
            woken: Vec::new(),
            marks: 0,
            touches: Cell::new(0),
            tids: Vec::new(),
        };
        for &(t, b) in threads {
            r.add(t, b);
        }
        r
    }

    /// A thread joins, with its node armed.
    pub fn add(&mut self, t: u64, base: u8) {
        self.d.add(t, base);
        self.arena.node_for(t);
        // (the host graph's lock of the thread is made on its first take, which allocates on some platforms: the rig's own, not the table's)
        let _ = donate::target(&self.d, t);
        self.tids.push(t);
        self.tids.sort_unstable();
    }

    pub fn node(&self, t: u64) -> &'static FutexNode {
        self.arena.get(t).expect("a thread of the rig")
    }

    #[allow(clippy::too_many_arguments)]
    pub fn lock<W: Word, L: Into<Owner>>(
        &mut self,
        w: &W,
        key: impl Into<Key>,
        t: u64,
        live: impl Fn(u64) -> L,
        wait: bool,
    ) -> Result<Lock, PiError> {
        let Rig {
            arena,
            d,
            pi,
            woken,
            marks,
            touches,
            ..
        } = self;
        let arena: &Arena = arena;
        let me = arena.get(t).expect("a thread of the rig");
        let mut sink = |c: Change| {
            if arena.get(c.tid).is_some_and(|n| n.mark_stale()) {
                *marks += 1;
            }
        };
        let mut then = |p: &[u64]| woken.extend_from_slice(p);
        let nodes = Counted(arena, touches);
        pi.lock(
            (&nodes, &*d),
            w,
            key,
            me,
            live,
            wait,
            (&mut sink, &mut then),
        )
    }

    /// `lock` of a live owner, waiting.
    pub fn lock_wait<W: Word>(
        &mut self,
        w: &W,
        key: impl Into<Key>,
        t: u64,
    ) -> Result<Lock, PiError> {
        self.lock(w, key, t, |_| true, true)
    }

    /// The marked waiters file themselves again (each as its thread runs), in thread order.
    pub fn refile_marked(&mut self) {
        for i in 0..self.tids.len() {
            let n = self.node(self.tids[i]);
            if n.is_stale() {
                let nodes = Counted(&self.arena, &self.touches);
                self.pi.refile((&nodes, &self.d), n);
            }
        }
    }

    /// `futex_unlock_pi` of `t`: the waiters whose priorities moved are filed again first (they were marked, and run before the owner's call, or the owner's call
    /// finds them filed where they were).
    pub fn unlock<W: Word>(
        &mut self,
        w: &W,
        key: impl Into<Key>,
        t: u64,
    ) -> Result<Unlock, PiError> {
        self.refile_marked();
        self.unlock_as_is(w, key, t)
    }

    /// `unlock` with no filing again first.
    pub fn unlock_as_is<W: Word>(
        &mut self,
        w: &W,
        key: impl Into<Key>,
        t: u64,
    ) -> Result<Unlock, PiError> {
        let Rig {
            arena,
            d,
            pi,
            woken,
            marks,
            touches,
            ..
        } = self;
        let arena: &Arena = arena;
        let mut sink = |c: Change| {
            if arena.get(c.tid).is_some_and(|n| n.mark_stale()) {
                *marks += 1;
            }
        };
        let mut then = |p: &[u64]| woken.extend_from_slice(p);
        let nodes = Counted(arena, touches);
        pi.unlock((&nodes, &*d), w, key, t, (&mut sink, &mut then))
    }

    pub fn cancel<W: Word>(&mut self, t: u64, word: Option<&W>) {
        let Rig {
            arena,
            d,
            pi,
            marks,
            touches,
            ..
        } = self;
        let arena: &Arena = arena;
        let mut sink = |c: Change| {
            if arena.get(c.tid).is_some_and(|n| n.mark_stale()) {
                *marks += 1;
            }
        };
        let who = arena.get(t).expect("a thread of the rig");
        let nodes = Counted(arena, touches);
        pi.cancel((&nodes, &*d), who, word, &mut sink);
    }

    pub fn owner_died_one(
        &mut self,
        (dead, donor): (u64, u64),
        key: impl Into<Key>,
        word: Option<u64>,
    ) -> bool {
        let Rig {
            arena,
            d,
            pi,
            woken,
            marks,
            touches,
            ..
        } = self;
        let arena: &Arena = arena;
        let mut sink = |c: Change| {
            if arena.get(c.tid).is_some_and(|n| n.mark_stale()) {
                *marks += 1;
            }
        };
        let mut then = |p: &[u64]| woken.extend_from_slice(p);
        let nodes = Counted(arena, touches);
        pi.owner_died_one(
            (&nodes, &*d),
            (dead, donor),
            key,
            word,
            (&mut sink, &mut then),
        )
    }

    /// A base priority changes.
    pub fn set_base(&mut self, t: u64, base: u8) {
        let Rig {
            arena, d, marks, ..
        } = self;
        let arena: &Arena = arena;
        let mut sink = |c: Change| {
            if arena.get(c.tid).is_some_and(|n| n.mark_stale()) {
                *marks += 1;
            }
        };
        donate::set_base(&*d, t, base, &mut sink);
    }

    /// A thread's donations end (it left the graph's waiting, or died).
    pub fn revoke(&mut self, t: u64) {
        let Rig {
            arena, d, marks, ..
        } = self;
        let arena: &Arena = arena;
        let mut sink = |c: Change| {
            if arena.get(c.tid).is_some_and(|n| n.mark_stale()) {
                *marks += 1;
            }
        };
        donate::revoke(&*d, t, &mut sink);
    }

    /// The waiters the operations ended since the last call.
    pub fn take_woken(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.woken)
    }

    pub fn take_outcome(&self, t: u64) -> Option<Outcome> {
        PiFutexes::take_outcome(self.node(t))
    }

    pub fn still_waiting(&self, t: u64) -> bool {
        PiFutexes::still_waiting(self.node(t))
    }

    pub fn len(&self) -> usize {
        self.pi.len(&self.arena)
    }

    pub fn is_empty(&self) -> bool {
        self.pi.is_empty()
    }

    pub fn eff(&self, t: u64) -> Option<u8> {
        donate::eff(&self.d, t)
    }

    /// The structure's audit and the graph's.
    pub fn audit(&self) -> Result<(), String> {
        self.d.audit()?;
        self.pi.audit(&self.arena, &self.d)
    }
}
