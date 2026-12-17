//! The walk over every mapping of a VMO's pages (T335 slice A, KERNEL-V1-SPEC 4.3: "a VMO knows its mappings"): one walker for the decommit's part B,
//! reclaim aging and swap-out, and for the walks that come after them.
//!
//! A change to pages `first .. first + pages` of a VMO (frames taken out of its index, accessed flags to be taken, a page leaving for swap) is made under
//! the family's lock; then every address space that may hold a translation of those pages, in the VMO or in a node below it (a PRIVATE or SNAPSHOT child
//! shows its source's pages), is visited **one at a time**: the caller takes that space's `AS` lock, then the family's, applies the change to that
//! space's mappings of that node (`AddressSpace::unmap_vmo_pages`, `age_vmo_pages`), shoots down the harts that ran the space (TLB2), lets go and passes
//! a switch point. The walker is the pure half: which `(node, owner)` comes next, read from the lists of mappings (ML1, `Vmos::maps`) under the family's
//! lock, with nothing held between two calls.
//!
//! **Node-major.** The cursor is `(node, owner)`: the nodes below the VMO (the VMO included) in the order of their slots in the family's store, and in
//! each node the owners in ascending order whose window meets the walk's pages. Each call costs what it looks at. The next node is found by a descent
//! from the VMO when its subtree is small (at most 64 nodes and 8 links: the subtree's nodes, again at each node), otherwise by a scan of the family's
//! slots from the cursor (the slots passed, free ones included, and for each mapped node the links climbed to see whether it is below the VMO, at most
//! the family's depth); then the entries of the node passed over. A whole walk is O(mapped nodes x subtree + mappings), at most 64 x 64 for the
//! descent, and O(slots + mapped nodes x depth + mappings) for the scan, whatever the number of owners: a PRIVATE parent with a thousand mapped children is a thousand visits, not a descent over a thousand children for each of a thousand owners
//! (the owner-major walk this replaced). An owner that maps two nodes is visited twice: every apply is idempotent.
//!
//! **Why nothing is missed** (the reference is "every owner of every node", `kcore/tests/cow_rmap_model.rs`). Let the change be made at `t0`. A stale
//! translation of a changed page in space `S` was installed before `t0`, under `S`'s lock and the family's, inside a region of `S` on some node `n`
//! below the VMO whose window holds the page; so at `t0` `n`'s list has an entry of `S.owner` meeting the walk's pages, and `S.owner <= bound` (the
//! greatest owner below the VMO, read in the same hold as the change). Until the walk reaches `(n, S.owner)`:
//! * `n` stays below the VMO and keeps its slot: a node's id (and so its slot) is fixed for its life, a merge moves a child up into its hidden
//!   parent's place keeping the child's id and its base relative to the VMO, and a SNAPSHOT adds a node; a node that dies had no mapping left;
//! * `S`'s entries on `n` that hold the page still meet the walk's pages however its regions are split, merged or rekeyed, and an unmap of them
//!   removes the translation with its own shootdown;
//! * a slot passed by the cursor and taken by a new node, an owner below the cursor that maps `n` afresh, an owner above `bound`: all are mappings
//!   made after `t0`, whose translations show the changed state.
//!
//! **A step budget (KW1, OD289 (3)).** One [`MapperWalk::next`] does at most [`WALK_BUDGET`] units of work (a slot passed, a link climbed, an entry looked
//! at, a node of a descent) plus [`STEP_SLACK`] for the one unit it was in the middle of, whatever the size of the family or of the list it is in. When
//! the budget is spent before a visit is found it answers [`WalkStep::NotYet`] with the cursor kept (the slot or the entry it stopped at): the caller
//! lets go of its locks, passes a switch point (a preemption point where its path has one) and calls again. A walk is the same visits in the same
//! order whatever the budget (`kcore/tests/cow_rmap_model.rs` runs every walk with a budget of 1 and of 2); the work of a whole walk is the sum of its
//! steps, each unit looked at once. The bound the walk reads in `new` looks at no more than 64 nodes (a larger subtree has no bound, which only costs
//! visits of owners that mapped after the change).
//!
//! The walker allocates nothing and is `Copy`, so a caller keeps it in the record that carries the walk from one section to the next.

use crate::aspace::{NodeStep, Vmos};

/// The work one `MapperWalk::next` does before it answers `WalkStep::NotYet` (KW1): slots passed, links climbed, entries looked at, nodes of a
/// descent. A kernel constant; the cost of a hold of the family's lock in a walk, not the size of the family.
pub const WALK_BUDGET: u64 = 128;

/// What one step may do beyond its budget: the unit it is in the middle of when the budget is spent (a descent of at most 64 nodes, or a slot and the
/// at most 65 links it climbs).
pub const STEP_SLACK: u64 = 132;

/// What one `MapperWalk::next` answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalkStep {
    /// The next `(node, owner)` to visit.
    Visit(Visit),
    /// The step's budget is spent: nothing was found yet, and the cursor is kept. Let go of every lock, pass a switch point and call `next` again.
    NotYet,
    /// The walk is over, and stays over.
    Done,
}

/// One step of a walk: the space of process `owner` has a region on node `node` whose window meets the walk's pages. `base` is the node's place under
/// the walked VMO: the VMO's page `p` is the node's page `p - base` (when `p >= base`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Visit {
    pub owner: u64,
    pub node: crate::aspace::VmoRef,
    pub base: u64,
    first: u64,
    pages: u64,
}

impl Visit {
    /// The walk's pages as pages of this node: `(first, count)`, the part of `first .. first + pages` of the VMO the node shows.
    pub fn span(&self) -> (u64, u64) {
        node_window(self.first, self.pages, self.base)
            .map_or((0, 0), |(lo, hi)| (lo, hi.saturating_sub(lo)))
    }
}

impl Visit {
    /// Aging's window in this node (reclaim and swap-out, T321): `mask` names pages `leaf + i` of the walked VMO (bit `i`); the same pages of the node
    /// are `(first, mask >> up)` with bit `j` page `first + j` of the node, and the bits it answers move back up by `up`. `None`: the node starts past the
    /// leaf's 64 pages.
    pub fn age_window(&self, leaf: u64, mask: u64) -> Option<(u64, u64, u64)> {
        age_window(self.base, leaf, mask)
    }
}

/// `Visit::age_window` for a node at `base` under the walked VMO.
pub fn age_window(base: u64, leaf: u64, mask: u64) -> Option<(u64, u64, u64)> {
    if base <= leaf {
        Some((leaf.saturating_sub(base), mask, 0))
    } else {
        let up = base.saturating_sub(leaf);
        (up < 64).then(|| (0, mask >> up, up))
    }
}

/// The pages `first .. first + pages` of the walked VMO as pages `lo .. hi` of a node at `base`, `None` when the node shows none of them.
fn node_window(first: u64, pages: u64, base: u64) -> Option<(u64, u64)> {
    let end = first.saturating_add(pages);
    if pages == 0 || end <= base {
        return None;
    }
    Some((first.saturating_sub(base), end.saturating_sub(base)))
}

/// The walk over every space that maps pages `first .. first + pages` of a VMO or of a node below it (the module's comment).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct MapperWalk {
    vmo: u64,
    /// The walked VMO's uid (OD415): the walk is kept across sections, and each opens the family through `vmo()`, which checks it.
    uid: u64,
    first: u64,
    pages: u64,
    /// The greatest owner with a mapping of the VMO or a node below it when the walk began (in the hold that made the change).
    bound: u64,
    /// The node being walked (0: none yet, or the last one is done) and its base.
    node: u64,
    /// The uid the node had when the walk reached it (OD415): the walk is kept across sections, and a node's id may come back for another VMO (VID2), so
    /// every read of the node's list checks that the id still names the same VMO, and a node that does not is a node with no mapping left.
    node_uid: u64,
    base: u64,
    /// The last entry of `node` looked at, `(owner, base)`; an owner visited has its whole run passed (`None`: none yet).
    after: Option<(u64, u64)>,
    /// The slot the next node is looked for from.
    slot: usize,
    /// The VMO had no child when the walk first looked for a node: it is the only node, and the walk ends with it.
    alone: bool,
    /// The next node is looked for by descent from the VMO (until its subtree is found too large for it).
    descend: bool,
    done: bool,
    /// The work one `next` does (`WALK_BUDGET`; the model tests run tiny ones) and what the current call has done.
    budget: u64,
    spent: u64,
    /// What the walk has looked at so far: diagnostic only (the cost check of `cow_rmap_model.rs`); nothing decides by it.
    work: u64,
}

/// By hand: the derived one's frame is over KT13's bound.
impl core::fmt::Debug for MapperWalk {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "MapperWalk {{ vmo: {:#x}, pages: {}+{}, bound: {}, at: ({:#x}, {:?}), done: {} }}",
            self.vmo, self.first, self.pages, self.bound, self.node, self.after, self.done
        )
    }
}

impl MapperWalk {
    /// A walk that visits nothing (the place a caller keeps a walk in before it begins one). A constant, not a function: nothing builds one in a frame
    /// at run time (KT13).
    pub const EMPTY: MapperWalk = MapperWalk {
        vmo: 0,
        uid: 0,
        first: 0,
        pages: 0,
        bound: 0,
        node: 0,
        node_uid: 0,
        base: 0,
        after: None,
        slot: 0,
        alone: false,
        descend: true,
        done: true,
        budget: WALK_BUDGET,
        spent: 0,
        work: 0,
    };

    /// Begin a walk over the mappings of pages `first .. first + pages` of VMO `vmo` and the nodes below it. **Call it under the family's lock in the
    /// same hold as the change the walk carries out**: the bound it reads is what makes a mapping made later safe to leave alone. Allocates nothing.
    pub fn new(vmos: &Vmos, vmo: u64, first: u64, pages: u64) -> MapperWalk {
        let mut work = 0u64;
        let bound = if pages == 0 {
            0
        } else {
            vmos.max_mapper_below(vmo, &mut work)
        };
        MapperWalk {
            vmo,
            uid: vmos.uid(vmo).unwrap_or(0),
            first,
            pages,
            bound,
            done: pages == 0,
            work,
            ..MapperWalk::EMPTY
        }
    }

    /// `new` for a VMO named by a `VmoRef` kept from an earlier section (a copy-log entry): when the id no longer names that VMO it has gone, and with it
    /// every translation of its pages, so the walk is empty (and still keeps the ref, for the one that ends it).
    pub fn new_of(vmos: &Vmos, vmo: crate::aspace::VmoRef, first: u64, pages: u64) -> MapperWalk {
        if vmos.uid(vmo.id) == Some(vmo.uid) {
            return MapperWalk::new(vmos, vmo.id, first, pages);
        }
        MapperWalk {
            vmo: vmo.id,
            uid: vmo.uid,
            ..MapperWalk::EMPTY
        }
    }

    /// A walk over the mappings of VMO `vmo`'s own node only, not the nodes below it (T335 slice C): a SNAPSHOT's write-protect of its source, whose
    /// children's translations of the pages it moved are read-only already (COW1: a translation of a page a VMO does not own is never writable), and a
    /// writeback's or a supply's of a VMO that has no child. Called, as `new`, in the hold that made the change.
    pub fn own(vmos: &Vmos, vmo: u64, first: u64, pages: u64) -> MapperWalk {
        let w = MapperWalk::new(vmos, vmo, first, pages);
        if w.done {
            return w;
        }
        MapperWalk {
            node: vmo,
            node_uid: w.uid,
            base: 0,
            after: None,
            alone: true,
            ..w
        }
    }

    /// The walked VMO.
    pub fn vmo(&self) -> crate::aspace::VmoRef {
        crate::aspace::VmoRef {
            id: self.vmo,
            uid: self.uid,
        }
    }

    /// **For the model tests only** (`cow_rmap_model.rs`): the same walk, finding every next node by the scan of the family's slots and never by descent (the model runs the walk both ways, so that the
    /// scan, which a large subtree takes, is checked under random changes too).
    #[doc(hidden)]
    pub fn without_descent(mut self) -> MapperWalk {
        self.descend = false;
        self
    }

    /// **For the model tests only**: the same walk with a step budget of `n` units (at least 1).
    #[doc(hidden)]
    pub fn with_budget(mut self, n: u64) -> MapperWalk {
        self.budget = n.max(1);
        self
    }

    /// **For the model tests only** (a negative control): the same walk that ignores its budget, as `next` did before the budget.
    #[doc(hidden)]
    pub fn ignoring_budget(mut self) -> MapperWalk {
        self.budget = u64::MAX;
        self
    }

    /// The greatest owner the walk visits (`u64::MAX`: the walk's subtree was too large for a bound).
    pub fn bound(&self) -> u64 {
        self.bound
    }

    /// What the walk has looked at so far: slots, links and entries (the cost check).
    pub fn work(&self) -> u64 {
        self.work
    }

    /// The walked pages of the VMO: `(first, count)`.
    pub fn range(&self) -> (u64, u64) {
        (self.first, self.pages)
    }

    /// Is the walk over?
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// The next step, under the family's lock (no address-space lock is needed: the lists are kept under both): a visit, `NotYet` (the step's budget
    /// is spent: the caller lets go, passes a switch point and calls again) or `Done`. Does at most `WALK_BUDGET + STEP_SLACK` units of work.
    pub fn next(&mut self, vmos: &Vmos) -> WalkStep {
        self.spent = 0;
        while !self.done {
            if self.node != 0 {
                match self.in_node(vmos) {
                    InNode::Found(v) => return WalkStep::Visit(v),
                    InNode::End => {}
                }
                self.node = 0;
                if self.alone {
                    self.done = true;
                    break;
                }
            }
            if self.spent >= self.budget {
                return WalkStep::NotYet;
            }
            self.next_node(vmos);
        }
        WalkStep::Done
    }

    /// The whole walk in one go: the next visit, taking `NotYet` as nothing to let go of. **For the one-go forms where nothing runs between two visits
    /// (the host tests' and `ksys`'s `*_all`)**; the kernel's sections call `next` and end at `NotYet`.
    pub fn next_visit(&mut self, vmos: &Vmos) -> Option<Visit> {
        loop {
            match self.next(vmos) {
                WalkStep::Visit(v) => return Some(v),
                WalkStep::NotYet => {}
                WalkStep::Done => return None,
            }
        }
    }

    /// The next owner above the cursor (and not above the bound) in the node being walked whose window meets the walk's pages, within the budget
    /// (a frame of its own: KT13).
    #[inline(never)]
    fn in_node(&mut self, vmos: &Vmos) -> InNode {
        use core::ops::Bound::{Excluded, Unbounded};
        if vmos.uid(self.node) != Some(self.node_uid) {
            return InNode::End;
        }
        let Some(maps) = vmos.maps_of(self.node) else {
            return InNode::End;
        };
        let Some((lo, hi)) = node_window(self.first, self.pages, self.base) else {
            return InNode::End;
        };
        let from = match self.after {
            Some(k) => Excluded(k),
            None => Unbounded,
        };
        for (&(o, b), m) in maps.range((from, Unbounded)) {
            self.work = self.work.saturating_add(1);
            self.spent = self.spent.saturating_add(1);
            if o > self.bound {
                break;
            }
            if m.vmo_page < hi && lo < m.vmo_page.saturating_add(m.pages) {
                // (the owner's other entries in this node are passed: one visit of an owner for each node)
                self.after = Some((o, u64::MAX));
                return InNode::Found(self.visit(o));
            }
            self.after = Some((o, b));
            if self.spent >= self.budget {
                // (the budget ends in the middle of an owner's run. A merge of the owner's regions (`merge_pair` keeps the lower key) can grow an entry the
                // cursor has passed over a later one that meets the pages, which a resume past the entry would never see: so the owner is visited now,
                // whether or not an entry passed met the pages: a visit covers all the owner's regions of the node, and is idempotent. The run's rest is
                // passed)
                self.after = Some((o, u64::MAX));
                return InNode::Found(self.visit(o));
            }
        }
        InNode::End
    }

    /// The visit of owner `o` in the node the walk is in. A frame of its own (KT13).
    #[inline(never)]
    fn visit(&self, o: u64) -> Visit {
        Visit {
            owner: o,
            node: crate::aspace::VmoRef {
                id: self.node,
                uid: self.node_uid,
            },
            base: self.base,
            first: self.first,
            pages: self.pages,
        }
    }

    /// Move to the next node below the VMO, or end the walk, within the budget left; a step that spends it ends with the cursor where the scan
    /// stopped (a frame of its own: KT13).
    #[inline(never)]
    fn next_node(&mut self, vmos: &Vmos) {
        // (the first look: a VMO with no child is the only node below itself, whatever the family holds, so a leaf's walk costs its own list)
        if self.slot == 0 && !self.alone && vmos.childless(self.vmo) {
            self.alone = true;
            (self.node, self.node_uid, self.base, self.after) = (self.vmo, self.uid, 0, None);
            return;
        }
        let before = self.work;
        let step = vmos.next_node_below(
            self.vmo,
            self.slot,
            (self.first, self.pages),
            &mut self.descend,
            (&mut self.work, self.budget.saturating_sub(self.spent)),
        );
        self.spent = self.spent.saturating_add(self.work.saturating_sub(before));
        match step {
            NodeStep::Found(slot, node, base) => {
                self.slot = slot.saturating_add(1);
                (self.node, self.node_uid, self.base, self.after) =
                    (node, vmos.uid(node).unwrap_or(0), base, None);
            }
            NodeStep::More(slot) => self.slot = slot,
            NodeStep::End => self.done = true,
        }
    }
}

/// What `MapperWalk::in_node` found.
enum InNode {
    Found(Visit),
    End,
}
