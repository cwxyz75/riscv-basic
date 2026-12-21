//! A file VMO's content size and the transfers of a stream (STR1, OD394; KERNEL-V1-SPEC amendment of 2026-12-20, items 1 to 3).
//!
//! A VMO may have a **content size**, a length in bytes beside its size in pages (`FileRec`, made the first time one is set). The bytes and the length change
//! together, in one hold of the family's lock: a stream write copies its bytes, marks the pages and moves `content` and `modified_ns` in the **one section** that applies
//! it, and a read reads `content` and the bytes in the section that ends its copy. Growing the content zeroes what the old end left (the rest of its page, and
//! whatever the VMO holds of the whole pages of a gap), in that same section, so a store a mapping made past the end never shows (`zero_bytes`).
//!
//! The steps here are the **sections** of a call (`ksys::stream`): each takes the `FileAt` the call keeps in its frame, returns `Ok(None)` or `Ok(false)` when its
//! budget ended (the caller ends the section, opens it again by the VMO's `VmoRef` and calls again with the same arguments), and costs what it touches: at most a
//! chunk's pages (`CHUNK_PAGES`) of copying, a budget of pages of zeroing (`ZERO_BUDGET`), and the plan's own slices.

use super::*;

/// The bytes of a file VMO's length and the words of its holds, made the first time a content size is set (`Vmos::set_content_size_step`): a heap cell the VMO's record pays for
/// (`job::VMO_RECORD_BYTES` has the room, held by `kcore/tests/record_bytes.rs`).
pub struct FileRec {
    /// The file's length in bytes, at most the VMO's size. Changes only in a section of the family that also holds the bytes it covers (INVARIANTS ST1).
    pub content: u64,
    /// How far the file may grow, in bytes, as the pager named by `granter` has allowed (STR2): whole pages, never below `content` (INVARIANTS ST4). `u64::MAX` while no pager
    /// is named: a stream write is then never asked of anyone.
    pub limit: u64,
    /// The pager that allows the file's growth (`Vmos::attach_grants`): its number, the key its requests carry, and its object. The VMO is **not** a pager's VMO
    /// (`Vmo::pager` stays unset: reclaim, swap, dirty marks and supply all read that); this is the only place that names the pager.
    pub(super) granter: Option<PagerTag>,
    /// The VMO was made with `TRAP_DIRTY` (STR4): a page of it goes from clean to dirty, or comes into being by growth, only with a grant, through a view, a mapping or a kernel copy.
    /// Set once, by `Vmos::set_trap_dirty`, in the call that made the VMO.
    trap: bool,
    /// The VMO was made with `WRITER_PAYS` (STR5): the job of the process that makes or dirties a page pays for it (`Vmos::pay_core`, `file_pages_charge`). Set once, by `Vmos::set_writer_pays`.
    writer_pays: bool,
    /// STR16: how far the pager is known to hold the file's real bytes, in bytes: **an absent page at or above it is the kernel's zeros** (no request, no supply taken); below it the pager is asked.
    /// Set and read only for a file VMO a pager made (`is_file_pager`). The pager holds the file it describes at its creation (`content`); the number falls at a cut and at a growth
    /// (`Vmo::move_content`: the bytes past the old end become zeros even in a page the pager holds) and rises only at `pager_writeback_done` (`Vmos::writeback_done`), over pages the pager holds whole.
    /// **Invariant:** `held <= file_end * PAGE`. A page the pager holds above it is marked in its slot (`PAGER_HAS` on a frame, `Entry::Owed`), so no memory is kept for holes or for islands.
    pub(super) held: u64,
    /// When the content last changed, on the monotonic clock in nanoseconds.
    pub modified_ns: u64,
    /// Bumped at every change of `content` (wrapping): a call's cursor over a gap is for one value of it, so a shrink and a regrowth to the same size between two sections
    /// throws the cursor away (`FileAt::gap_for`).
    pub gen: u64,
    /// The append hold (`kcore::hold`): one writer at a time advances the end.
    pub append: crate::hold::HoldRec,
    /// The streams made over the VMO, by key: each one's seek offset, append flag and seek hold (`StreamRec`), in the family's heap under the family's lock, so that a thread
    /// that waits for a stream's hold and the stream's destruction meet in one lock (`Vmos::stream_hold`, `HoldState::abolish`). The object a handle names holds the key.
    streams: crate::fmap::FMap<u64, crate::fbox::FBox<StreamRec>>,
    /// The key of the next stream (a number is never used for another stream of this file).
    next_key: u64,
    /// The object of the file's maker (STR7), which carries the level NO_HOLDERS (`ipc::vmo_obj::SERVER`): `None` until a claim (`Vmos::file_claim`: `pager_create_vmo` with FILE at creation, `vmo_create_maker`
    /// after: STR15) and after its object is destroyed (`Vmos::file_unclaim`).
    server: Option<crate::object::ObjId>,
    /// The holders outside the maker (STR7, OD396): view objects, streams made from a view, regions mapped through a view, PRIVATE children made from a view and read requests made from
    /// a view. The maker's own object and streams are not counted. Changed under the family's lock, in the section that makes or ends the holder.
    outside: u32,
    /// How many of them can execute (views made with EXECUTE, executable regions): exact as of the close that ended the last one, since it is changed in that close's own section.
    exec_out: u32,
    /// How many of them can write (views, streams and regions that allow WRITE).
    write_out: u32,
    /// A note for the maker is queued (`Vmos::file_note`): the memory worker clears it and settles the level (`Vmos::take_holders`). One note a file at most.
    pending: bool,
}

impl core::fmt::Debug for FileRec {
    // (by hand: the derive's frame met KT13's 1,024 bytes with the STR7 words)
    #[inline(never)]
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FileRec")
            .field("content", &self.content)
            .field("limit", &self.limit)
            .field("outside", &(self.outside, self.exec_out, self.write_out))
            .finish_non_exhaustive()
    }
}

/// What a counted holder can do (STR7): its share of `exec_out` and `write_out`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hold {
    pub exec: bool,
    pub write: bool,
}

impl Hold {
    /// A holder that can neither execute nor write (a read request).
    pub const NONE: Hold = Hold {
        exec: false,
        write: false,
    };
}

impl Vmo {
    /// A region entry of this VMO changed from `old` to `new` (either may be none): the file's counts follow the entries that were made from a view (STR7). Nothing for a VMO with no file record.
    pub(super) fn view_counts(&mut self, old: Option<MapRef>, new: Option<MapRef>) {
        let Some(f) = self.file.as_deref_mut() else {
            return;
        };
        if let Some(o) = old.filter(|o| o.viewed()) {
            f.outside = f.outside.saturating_sub(1);
            f.exec_out = f.exec_out.saturating_sub(u32::from(o.executable()));
            f.write_out = f.write_out.saturating_sub(u32::from(o.writable()));
        }
        if let Some(n) = new.filter(|n| n.viewed()) {
            f.outside = f.outside.saturating_add(1);
            f.exec_out = f.exec_out.saturating_add(u32::from(n.executable()));
            f.write_out = f.write_out.saturating_add(u32::from(n.writable()));
        }
    }
}

/// A stream's words, shared by every handle to it (STR1): the append flag (and the transfer rights it was made with), the seek offset and the seek hold. Under the family's lock.
#[derive(Debug)]
pub struct StreamRec {
    pub flags: u32,
    pub seek: u64,
    pub hold: crate::hold::HoldRec,
}

/// The pages of zeroing one section does (a gap of more is cleared in several; the budget is the write's own: 16 pages is a chunk).
const ZERO_BUDGET: usize = 17;
/// A zero page to write from.
pub(super) static ZEROS: [u8; PAGE_SIZE as usize] = [0; PAGE_SIZE as usize];

/// What a stream write puts: the byte to begin at (`None`: at the content size, an append), the bytes and the time to give the file.
#[derive(Clone, Copy, Debug)]
pub struct Put<'a> {
    pub off: Option<u64>,
    pub data: &'a [u8],
    pub now: u64,
    /// The bytes of the whole write that come after `data` (STR2): a grant is asked for up to the end of the whole write, in one request.
    pub more: u64,
}

/// Where a call's steps are (the caller's, in its frame): the write's plan, the plan of the zeroing of a tail the parent shows, the first byte the call writes at (an append that
/// finds `content` moved throws its plan away), and how far the zeroing of the gap has got.
pub struct FileAt {
    plan: PlanAt,
    tail: PlanAt,
    /// The plan of the commit of the pages a write covers, in a RESERVE VMO, and whether it is done.
    commit: PlanAt,
    committed: bool,
    anchor: u64,
    gap: u64,
    /// The generation of the content (`FileRec::gen`) the gap's cursor and the tail's plan were made for: another one (a shrink between two sections) throws them away.
    seen: u64,
    read: ReadAt,
    n: usize,
    /// The hold node (STR14) the file record this call may make is given: made by the caller before the section (`HoldNodes::make`), taken by the step that makes the record; one left
    /// is the caller's to retire. 0: none (a store with no donation graph: the hold lends nothing).
    node: NodeSlot,
    /// The caller has no node yet and wants one if the call turns out to make the file's record (`FileAt::wants_node`): the first size sets `needs_node` and answers `Ok(false)` (the
    /// section's budget ended in effect), the caller makes the node outside the section and calls again. A call that has the file's record already never asks.
    node_on_demand: bool,
    needs_node: bool,
    /// The pager refused the growth the write asked for (STR2): the write takes what the limit holds and ends short, where it would otherwise ask again.
    denied: bool,
    /// The range a refused section asked a grant for, in pages (the frame of a section is budgeted: 8 bytes, not 16): the limit it found, and the end of the whole write rounded up
    /// (`VmoError::NeedGrant`).
    need: (u32, u32),
    /// The bytes of the whole write that come after the section's own (`Put::more`), set by each section before it asks the pager's allowance.
    more: u64,
    /// The write goes through a **view** (STR4): a file VMO made with `TRAP_DIRTY` needs a grant for each page it makes dirty. A write through the server's own object needs none.
    view: bool,
    /// The job that makes the write (STR5), as an index plus one, 0 for none: it pays for the pages of a pager's file the write makes dirty or makes.
    actor: u32,
}

impl core::fmt::Debug for FileAt {
    /// The fields that say where the call is (a derived `Debug` over every field has a frame the kernel's budget does not allow: KT13).
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FileAt")
            .field("anchor", &self.anchor)
            .field("gap", &self.gap)
            .field("n", &self.n)
            .finish_non_exhaustive()
    }
}

/// The hold node a call may give the file record it makes (see `FileAt::node`).
#[derive(Clone, Copy, Debug)]
struct NodeSlot(crate::sched::Tid);

impl NodeSlot {
    /// Take the node out (0 afterwards).
    fn take(&mut self) -> crate::sched::Tid {
        core::mem::take(&mut self.0)
    }
}

impl FileAt {
    /// A call that has not begun.
    pub const NEW: FileAt = FileAt {
        plan: PlanAt::NEW,
        tail: PlanAt::NEW,
        commit: PlanAt::NEW,
        committed: false,
        anchor: u64::MAX,
        gap: 0,
        seen: u64::MAX,
        read: ReadAt::NEW,
        n: usize::MAX,
        denied: false,
        node: NodeSlot(0),
        node_on_demand: false,
        needs_node: false,
        need: (0, 0),
        more: 0,
        view: false,
        actor: 0,
    };

    /// Set by the caller before the first section: a call whose first content size, if it is one, gives its file record the hold node `node` (STR14).
    pub fn set_node(&mut self, node: crate::sched::Tid) {
        self.node = NodeSlot(node);
    }

    /// Set by the caller instead of [`FileAt::set_node`]: it makes the node only if the call needs one (the first content size of a VMO that has no record), when the step has
    /// said so ([`FileAt::take_needs_node`]); every other call takes no section for it (STR14).
    pub fn wants_node(&mut self) {
        self.node_on_demand = true;
    }

    /// The step that found the file's record to be made, with no node to give it, answered `Ok(false)` for the node: true once (the caller makes it, `set_node`, and calls again).
    pub fn take_needs_node(&mut self) -> bool {
        core::mem::take(&mut self.needs_node)
    }

    /// Whether the last section asked for a node (not yet taken: [`FileAt::provide_node`] takes it).
    pub fn wants_a_node(&self) -> bool {
        self.needs_node
    }

    /// After a section that answered `Ok(false)`: if it asked for a node ([`FileAt::take_needs_node`]), make one with `nodes` (outside every section) and give it to the call;
    /// `NoMemory` if there is none (nothing was changed: the step asked before it did anything). The kernel's `set_size_run` and the host tests' driver both call this.
    pub fn provide_node(&mut self, nodes: &mut dyn crate::hold::HoldNodes) -> Result<(), VmoError> {
        if self.take_needs_node() {
            self.node = NodeSlot(nodes.make().ok_or(VmoError::NoMemory)?);
        }
        Ok(())
    }

    /// The hold node the call was given and the step did not use (the caller retires it), or 0.
    pub fn unused_node(&self) -> crate::sched::Tid {
        self.node.0
    }

    /// The range of bytes the section that answered `NeedGrant` asks the pager to allow: from the limit it found to the end of the whole write, rounded up to a page.
    pub fn grant_need(&self) -> (u64, u64) {
        (
            u64::from(self.need.0).saturating_mul(PAGE_SIZE),
            u64::from(self.need.1).saturating_mul(PAGE_SIZE),
        )
    }

    /// The pages `[first, end)` a cut that `set_content_size_step` began has still to drop (STR3), when it began one: the call then runs the range steps under the VMO's hold
    /// (`Holder::range`, which the step took) and ends it with `Vmos::range_end`. Kept in the word a refused grant uses, which a call that cuts never reads.
    pub fn cut_range(&self) -> Option<(u64, u64)> {
        (self.need.0 < self.need.1).then_some((u64::from(self.need.0), u64::from(self.need.1)))
    }

    /// The write is made by a process of `job` (STR5): the writer of a page pays for it (`Vmos::pay_core`). Set by the caller before the first section.
    pub fn set_actor(&mut self, job: JobId) {
        self.actor = job.index().saturating_add(1);
    }

    /// The call goes through a view (STR4): its writes to a file VMO made with `TRAP_DIRTY` wait for the server's grant of each page they dirty. Set by the caller before the first section.
    pub fn set_view(&mut self, view: bool) {
        self.view = view;
    }

    /// The pager refused what `grant_need` named: the next section writes what the limit holds and ends short (`NeedGrant` again if not one byte fits).
    pub fn deny_grant(&mut self) {
        self.denied = true;
    }

    /// Forget the plans and the cursor (the section found the file moved under the call).
    #[inline(never)]
    fn restart(&mut self, anchor: u64) {
        self.plan = PlanAt::NEW;
        self.tail = PlanAt::NEW;
        self.commit = PlanAt::NEW;
        self.committed = false;
        self.anchor = anchor;
        self.gap = 0;
        self.seen = u64::MAX;
    }

    /// The gap's cursor and the tail's plans are for generation `gen` of the content: if they were made for another, begin them again.
    fn gap_for(&mut self, gen: u64) {
        if self.seen != gen {
            self.plan = PlanAt::NEW;
            self.tail = PlanAt::NEW;
            self.gap = 0;
            self.seen = gen;
        }
    }
}

impl Vmos {
    /// The content size and the time of the last change of VMO `id` (`None`: the VMO is gone, or has no content size).
    pub fn file_content(&self, id: u64) -> Option<(u64, u64)> {
        let v = self.vmo(id)?;
        // (clamped to the size: a shrink under way has cut the size and cuts the content when it ends)
        v.file.as_deref().map(|f| {
            (
                f.content.min(v.pages.saturating_mul(PAGE_SIZE)),
                f.modified_ns,
            )
        })
    }

    /// The generation of VMO `id`'s content (0 for a VMO with none).
    fn file_gen(&self, id: u64) -> u64 {
        self.vmo(id)
            .and_then(|v| v.file.as_deref())
            .map_or(0, |f| f.gen)
    }

    /// Does VMO `id` have a content size?
    pub fn has_file(&self, id: u64) -> bool {
        self.vmo(id).is_some_and(|v| v.file.is_some())
    }

    /// The checks every file call makes: the VMO is there, ordinary memory, not a pager's, not read-only. Its size in bytes, whether it is resizable.
    fn file_check(&self, id: u64) -> Result<(u64, bool), VmoError> {
        let v = self.vmo(id).ok_or(VmoError::Gone)?;
        if v.kind == VmoKind::Device {
            return Err(VmoError::Device);
        }
        // (a pager's VMO is a file only if the pager made it with FILE (STR3: it has a content size from its creation); any other has none, and none can be given)
        if v.kind != VmoKind::Plain
            || (v.pager.is_some() && v.file.is_none())
            || v.large
            || v.hidden
        {
            return Err(VmoError::NotFile);
        }
        // (a RESERVE child's window onto a parent is credited page by page when it is cut, which a content size does not do; and a pager above the VMO would keep a hold across
        // another process's page: neither is a file)
        if v.pager_above || (v.reserve && v.parent.is_some()) {
            return Err(VmoError::NotFile);
        }
        if v.read_only {
            return Err(VmoError::ReadOnly);
        }
        Ok((v.pages.saturating_mul(PAGE_SIZE), v.resizable))
    }

    /// The file's append hold and its list's head, for `f`, in this hold of the family's lock (`None`: no such VMO or no content size).
    pub fn file_hold<R>(
        &mut self,
        id: u64,
        f: impl FnOnce(&mut crate::hold::HoldState, &mut crate::pager::WaitHead) -> R,
    ) -> Option<R> {
        let mut v = Self::vmo_in(&mut self.slots, id)?;
        let rec = v.file.as_deref_mut()?;
        let crate::hold::HoldRec { head, st } = &mut rec.append;
        Some(f(st, head))
    }

    /// Make the VMO big enough for `bytes` (a resizable one grows, as `vmo_set_size` does: charged for what it gains, `Quota` or `NoMemory` and nothing changed); a VMO that
    /// cannot grow answers `OutOfRange`. A frame of its own (KT13).
    #[inline(never)]
    fn file_room(&mut self, jobs: &mut dyn JobsAt, id: u64, bytes: u64) -> Result<(), VmoError> {
        let (cap, resizable) = self.file_check(id)?;
        if bytes <= cap {
            return Ok(());
        }
        if !resizable {
            return Err(VmoError::OutOfRange);
        }
        if bytes > abi::user::TOP {
            return Err(VmoError::OutOfRange);
        }
        let old = cap / PAGE_SIZE;
        let new = bytes.div_ceil(PAGE_SIZE);
        // (a growth changes the size only: no hold is begun, `first == end`)
        self.range_begin(jobs, id, old, old, Some(new)).map(|_| ())
    }

    /// The first content size: the file's record (a frame of its own, KT13).
    #[inline(never)]
    fn first_size(
        &mut self,
        id: u64,
        bytes: u64,
        now: u64,
        at: &mut FileAt,
    ) -> Result<bool, VmoError> {
        // (STR7: the room for the note this file's last outside holder's end leaves, made before the record: a hold's end never allocates)
        self.reserve_file_note()?;
        // (the node is the record's only once the record is stored: until then it stays in `at`, and whatever refuses leaves it with the caller, who retires it)
        let rec = new_file(bytes, now, at.node.0)?;
        let Some(mut v) = Self::vmo_in(&mut self.slots, id) else {
            return Err(VmoError::Gone);
        };
        v.file = Some(rec);
        at.node.take();
        self.file_recs = self.file_recs.saturating_add(1);
        Ok(true)
    }

    /// One section of `vmo_set_content_size(id, bytes)`: `Ok(true)` when the size is set, `Ok(false)` when the section's budget ended (call again, with the same `at`).
    /// The first size a VMO is given **adopts what the VMO holds** (a server writes a file's bytes, then says how long it is): nothing is zeroed. A later growth zeroes
    /// what the old end left, in this section (`NeedPager`: the page holding the old end is out on swap, and the need is posted).
    pub fn set_content_size_step<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        bytes: u64,
        now: u64,
        at: &mut FileAt,
    ) -> Result<bool, VmoError> {
        self.file_check(id)?;
        // (STR14: a first size with no node to give the record asks for one **before anything changes**: the caller makes it outside the section, and a refusal for memory (NO_MEMORY)
        // leaves the VMO as it was, its size too)
        if at.node_on_demand && at.node.0 == 0 && self.file_content(id).is_none() {
            at.needs_node = true;
            return Ok(false);
        }
        let pager = self.is_file_pager(id);
        // (STR3: a cut's drop of pages is under way: the length does not move, up or down, until it ends, or a growth would show pages the cut has still to drop, or a later slice
        // would drop pages the growth wrote. The caller waits for the hold's end as for any hold of the VMO)
        if pager && self.vmo(id).is_some_and(|v| v.holder.range) {
            return Err(self.held_refused(id));
        }
        self.file_room(jobs, id, bytes)?;
        let Some(old) = self.file_content(id).map(|c| c.0) else {
            return self.first_size(id, bytes, now, at);
        };
        if pager && bytes < old {
            return self.cut_begin(mm, jobs, id, (old, bytes), now, at);
        }
        if bytes > old && !self.gap_cleared(mm, jobs, id, (old, bytes), at)? {
            return Ok(false);
        }
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            v.move_content(bytes, now);
            if let Some(f) = v.file.as_deref_mut() {
                // (the server's own growth asks nobody: it raises the limit with it, ST4)
                if f.granter.is_some() {
                    f.limit = f.limit.max(bytes.next_multiple_of(PAGE_SIZE));
                }
            }
        }
        Ok(true)
    }

    /// The first section of a cut of a file VMO a pager made, from `old` bytes to `bytes` (STR3): the length is lowered in this section, so a reader is short at once and a touch of a
    /// page past the new end fails; if whole pages are past it, the VMO is held as a range call holds it (`Holder::range`, the pages `[first, end)` still to go, marked as a shrink so
    /// that dirty pages and pinned ones go too) and the range is left in `at` for the call to run. The size in pages is not touched. `Busy` (the fence's need posted) while another
    /// range call or a walk holds the VMO. A frame of its own (KT13).
    #[inline(never)]
    fn cut_begin<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        (old, bytes): (u64, u64),
        now: u64,
        at: &mut FileAt,
    ) -> Result<bool, VmoError> {
        let holder = self.section_thread();
        let (first, end) = (bytes.div_ceil(PAGE_SIZE), old.div_ceil(PAGE_SIZE));
        // (STR4: the grants ahead of the old end go with the cut: its range reaches the last page that holds one; the pages below it are in the range already)
        let ahead = self
            .vmo(id)
            .filter(|v| v.trapped())
            .map_or(0, |v| v.committed.grant_end(end));
        let end = end.max(ahead);
        if self.vmo(id).is_some_and(Self::held_off) {
            return Err(self.held_refused(id));
        }
        // (the page that holds the new end, if the pager has supplied it, has the bytes after the end zeroed here, so that a writeback of it, and a later growth over a page that was
        // reclaimed and supplied again, never bring the bytes the cut forgot back: the zeroing of a growth reaches only the pages the VMO holds)
        if !bytes.is_multiple_of(PAGE_SIZE) {
            let page = bytes / PAGE_SIZE;
            let entry = self.vmo(id).map(|v| v.committed.entry(page));
            if let Some(entry @ (Entry::Frame(_) | Entry::Owed(_))) = entry {
                self.zero_page(
                    mm,
                    jobs,
                    id,
                    (page, entry, bytes % PAGE_SIZE, PAGE_SIZE),
                    true,
                )?;
            }
        }
        let mut g = Self::vmo_in(&mut self.slots, id).ok_or(VmoError::Gone)?;
        g.move_content(bytes, now);
        if first < end {
            // (the marker of a step that drops what a decommit keeps: dirty pages and pinned ones; the size and the window it goes back to are the ones it has)
            g.restore = Restore::of(g.pages, g.inherit);
            g.kept = false;
            g.holder.at = first;
            g.holder.end = end;
            g.holder.range = true;
            g.holder.tid = holder.unwrap_or(0);
            // (as `range_begin`: the call holds the VMO until `range_end`, so a close in the gaps between its steps cannot free the frames it has taken)
            g.refs = g.refs.saturating_add(1);
            at.need = (
                u32::try_from(first).unwrap_or(u32::MAX),
                u32::try_from(end).unwrap_or(u32::MAX),
            );
        }
        Ok(true)
    }

    /// Run the drop of pages a cut began (`FileAt::cut_range`) to its end in one go, and let the VMO go: the host tests', where no mapping holds a page and nothing runs between the steps
    /// (the kernel runs the same steps in batches under `vmo_range_call`'s three parts).
    pub fn file_cut_run<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
    ) -> Result<(), VmoError> {
        self.range_run(mm, jobs, id).map(|_| ())
    }

    /// The gap `[from, to)` of a growth reads as zeros from this section on: the page that holds `from` (the tail the old end left) and the pages after it. Whatever
    /// the VMO holds itself is zeroed (a frame in place; a swapped page that the gap covers whole is dropped), the pages it inherits from a parent are cut off at the
    /// gap's first whole page, and a tail the parent shows is first written zero (`tail`, a plan of its own, before anything else). `Ok(false)`: the budget ended.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: from < to, both at most the VMO's size, which is below the user limit
    fn gap_cleared<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        (from, to): (u64, u64),
        at: &mut FileAt,
    ) -> Result<bool, VmoError> {
        at.gap_for(self.file_gen(id));
        // (a tail the parent shows and the VMO does not hold: written zero through the ordinary write, which copies the page, before the frame-wise zeroing below)
        let tail_page = from / PAGE_SIZE;
        if from % PAGE_SIZE != 0 && self.shows_parent_at(id, tail_page) {
            let n = ((PAGE_SIZE - from % PAGE_SIZE).min(to - from)) as usize;
            let zeros = ZEROS.get(..n).unwrap_or(&[]);
            at.tail.actor = at.actor;
            if !self.write_step_any(mm, jobs, id, from, zeros, &mut at.tail)? {
                return Ok(false);
            }
            at.tail = PlanAt::NEW;
        }
        // (the whole pages the VMO inherits stop being seen at the gap's first whole page: a gap reads as zeros whatever the parent shows)
        let first_whole = from.div_ceil(PAGE_SIZE);
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            if v.parent.is_some() && v.inherit > first_whole {
                v.set_inherit(first_whole);
            }
        }
        self.zero_bytes(mm, jobs, id, (from, to), at)
    }

    /// Does the VMO show a parent's page at `page` (it holds nothing there itself, and the window it inherits covers it)?
    fn shows_parent_at(&self, id: u64, page: u64) -> bool {
        self.vmo(id).is_some_and(|v| {
            v.parent.is_some() && page < v.inherit && matches!(v.committed.entry(page), Entry::None)
        })
    }

    /// Zero the bytes `[from, to)` of what VMO `id` holds: at most `ZERO_BUDGET` pages of it in this section, from the cursor `at.gap` (a page index; 0 begins it).
    /// `Ok(true)`: all of it. A frame is zeroed in place (a page that was on its way to swap is not: the copy written out is stale); a page out on swap that the range covers
    /// whole goes back to a hole; one it covers in part is the swap's to bring in first (`NeedPager`, the need posted); holes and pages nobody holds read as zeros already.
    #[allow(clippy::arithmetic_side_effects)]
    // INVARIANT: from < to, both at most the VMO's size; a page index times 4096 is below the user limit
    #[inline(never)]
    fn zero_bytes<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        (from, to): (u64, u64),
        at: &mut FileAt,
    ) -> Result<bool, VmoError> {
        let last = (to - 1) / PAGE_SIZE;
        let mut cursor = at.gap.max(from / PAGE_SIZE);
        let mut budget = ZERO_BUDGET;
        loop {
            let tracked = self.vmo(id).ok_or(VmoError::Gone)?.tracked();
            let Some((page, entry)) = self
                .vmo(id)
                .and_then(|v| v.committed.next_entry_at_or_after(cursor))
            else {
                break;
            };
            if page > last {
                break;
            }
            if budget == 0 {
                at.gap = page;
                return Ok(false);
            }
            budget -= 1;
            let (lo, hi) = (
                from.max(page * PAGE_SIZE) - page * PAGE_SIZE,
                to.min((page + 1) * PAGE_SIZE) - page * PAGE_SIZE,
            );
            self.zero_page(mm, jobs, id, (page, entry, lo, hi), tracked)?;
            cursor = page + 1;
        }
        at.gap = 0;
        Ok(true)
    }

    /// Zero bytes `[lo, hi)` of page `page` of what the VMO holds, whose entry is `entry`: a frame in place; a swapped page the range covers whole goes back to a hole; one it covers
    /// in part is the swap's to bring in first (`NeedPager`, the need posted). A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: lo <= hi <= PAGE_SIZE, and a frame number shifted is a physical address
    #[inline(never)]
    fn zero_page<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        (page, entry, lo, hi): (u64, Entry, u64, u64),
        tracked: bool,
    ) -> Result<(), VmoError> {
        let whole = lo == 0 && hi == PAGE_SIZE;
        match entry {
            Entry::Frame(pfn) => {
                let n = (hi - lo) as usize;
                mm.mem
                    .write_bytes((pfn << 12) + lo, ZEROS.get(..n).unwrap_or(&[]));
                if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
                    // (T324: the copy written out to swap is stale; a pager's page in transit is a writeback, which is the pager's to end)
                    if v.pager.is_none() {
                        v.committed.cancel_transit(page);
                    }
                    // (STR16: the pager's copy of a marked page keeps its old bytes past `lo`: the kernel zeroes them at its next supply of the page. Nothing is marked dirty: the page
                    // is dirtied by no one's act but a store, ST7)
                    if v.is_file_pager() {
                        v.committed
                            .lower_z(page, u16::try_from(lo).unwrap_or(u16::MAX));
                    }
                }
            }
            // (STR16: a page the pager holds and the kernel has no frame for: the zeroing is the supply's, from this byte on. Nothing is asked and nothing is marked dirty)
            Entry::Owed(_) => {
                if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
                    v.committed
                        .lower_z(page, u16::try_from(lo).unwrap_or(u16::MAX));
                }
            }
            Entry::Swap(slot) if whole && !tracked => {
                if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
                    let _ = v.committed.clear(page);
                }
                jobs.machine().swap().free(slot);
            }
            Entry::Swap(_) => {
                let _ = self.post_swap_need(id, page);
                return Err(VmoError::NeedPager);
            }
            Entry::Hole | Entry::None => {}
        }
        Ok(())
    }

    /// The pager's allowance for a write of `len` bytes at `off`, `more` bytes of the whole write coming after it (STR2): how many of the bytes the limit lets be written. `None`
    /// (`NeedGrant`: the range to ask for is left in `at`) when the end is past the limit and the pager has not refused, or when it has and not one byte fits. A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `off + len` was checked against the user limit by the caller
    #[inline(never)]
    fn grant_gate(&self, id: u64, (off, len): (u64, usize), at: &mut FileAt) -> Option<usize> {
        if at.view && self.is_trapped(id) {
            return self.trap_gate(id, (off, len), at);
        }
        let limit = self.file_limit(id).unwrap_or(u64::MAX);
        let end = off + len as u64;
        if end <= limit {
            return Some(len);
        }
        if !at.denied || off >= limit {
            let to = end.saturating_add(at.more).min(abi::user::TOP);
            at.need = (
                u32::try_from(limit / PAGE_SIZE).unwrap_or(u32::MAX),
                u32::try_from(to.div_ceil(PAGE_SIZE)).unwrap_or(u32::MAX),
            );
            return None;
        }
        Some((limit - off).min(len as u64) as usize)
    }

    /// The bytes of a write of `len` at `off` the pager lets be written ([`Vmos::grant_gate`], `NeedGrant` when none are yet) and the room for them: a VMO that can be resized grows to hold the
    /// end (`file_room`); `cap` is its size now. A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `off + len` was checked against the user limit by the caller
    #[inline(never)]
    fn allowed_room(
        &mut self,
        jobs: &mut dyn JobsAt,
        id: u64,
        (off, len, cap): (u64, usize, u64),
        at: &mut FileAt,
    ) -> Result<usize, VmoError> {
        let Some(len) = self.grant_gate(id, (off, len), at) else {
            return Err(VmoError::NeedGrant);
        };
        let end = off + len as u64;
        if end > cap {
            match self.file_room(jobs, id, end) {
                Ok(()) => {}
                Err(VmoError::OutOfRange) if off < cap => {}
                Err(e) => return Err(e),
            }
        }
        Ok(len)
    }

    /// The checks and the room of a stream write of `len` bytes at `off` (`None`: at the content size), the bytes of the whole write after it in `at.more`: where it begins, how many bytes fit and the
    /// content size now. A file whose growth a pager allows (STR2) and whose end is past the limit answers `NeedGrant` (the range to ask for is in `at`), **before** anything is charged or grown; once
    /// `at` says the pager refused, it takes the bytes the limit holds (`NeedGrant` again if none). A VMO that can be resized grows to hold the end; one that cannot takes the bytes that fit, and
    /// `OutOfRange` if none do. A call that has moved on (an append whose end changed) forgets its plans. A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the end is checked with checked_add against the user limit
    #[inline(never)]
    fn write_prepare(
        &mut self,
        jobs: &mut dyn JobsAt,
        id: u64,
        (off, len): (Option<u64>, usize),
        at: &mut FileAt,
    ) -> Result<(u64, usize, u64), VmoError> {
        let (cap, _) = self.file_check(id)?;
        let content = self.file_content(id).ok_or(VmoError::NotFile)?.0;
        let off = off.unwrap_or(content);
        if at.anchor != off {
            // (an append whose end moved since the last section, or the first section: the plans of the old place are of no use)
            at.restart(off);
        }
        if len == 0 {
            return Ok((off, 0, content));
        }
        let end = off
            .checked_add(len as u64)
            .filter(|&e| e <= abi::user::TOP)
            .ok_or(VmoError::OutOfRange)?;
        // (STR3: a write that ends past the length waits for a cut's drop of pages to end, by the fence wait, before it moves the length: a later slice of the cut would drop the pages it
        // wrote, or the cut's reader would see pages the cut has still to drop. A write inside the length waits for nothing)
        if end > content
            && self
                .vmo(id)
                .is_some_and(|v| v.is_file_pager() && v.holder.range)
        {
            return Err(self.held_refused(id));
        }
        // (STR2: the pager's allowance, then the growth: both read and made in this section, which also writes the bytes: a revoke cannot come between)
        let len = self.allowed_room(jobs, id, (off, len, cap), at)?;
        let cap = self.file_check(id)?.0;
        let n = (cap.saturating_sub(off)).min(len as u64) as usize;
        if n == 0 {
            return Err(VmoError::OutOfRange);
        }
        Ok((off, n, content))
    }

    /// One section of a stream write of `data` at `off` (`None`: at the content size, an append): the plan sliced as `write_step`'s, and in **the section where the plan ends**
    /// the bytes written, the pages marked, the gap zeroed and `content` and `modified_ns` moved together. `Ok(None)`: the budget ended, call again with the same arguments and
    /// `at`. `Ok(Some((n, at)))`: `n` bytes written at byte `at` (where an append found the end): all of `data`, or fewer where the VMO cannot grow (`OutOfRange` if none fit). A VMO that can be resized grows in the first
    /// section, charged as `vmo_set_size` is (`Quota`, `NoMemory`). A write of nothing writes nothing.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the end of a write is checked with checked_add against the user limit before any sum
    pub fn file_write_step<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        put: Put<'_>,
        at: &mut FileAt,
    ) -> Result<Option<(usize, u64)>, VmoError> {
        let Put {
            off,
            data,
            now,
            more,
        } = put;
        at.more = more;
        let (off, n, content) = self.write_prepare(jobs, id, (off, data.len()), at)?;
        if n == 0 {
            return Ok(Some((0, off)));
        }
        let data = data.get(..n).unwrap_or(&[]);
        self.write_file_apply(mm, jobs, id, (off, content, data, now), at)
    }

    /// The plan and the apply of a stream write whose bytes fit (`write_prepare`): `Ok(None)` when a slice's budget ended. A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: off + n was checked against the user limit by `write_prepare`
    #[inline(never)]
    fn write_file_apply<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        (off, content, data, now): (u64, u64, &[u8], u64),
        at: &mut FileAt,
    ) -> Result<Option<(usize, u64)>, VmoError> {
        let n = data.len();
        if off > content {
            at.gap_for(self.file_gen(id));
        }
        // (the tail the old end left, when the write begins past it: a page out on swap is waited for, one the parent shows is written zero, before the write's plan)
        if off > content && !self.tail_ready(mm, jobs, id, (content, off), at)? {
            return Ok(None);
        }
        if !self.reserve_ready(mm, jobs, id, (off, n), at)? {
            return Ok(None);
        }
        // (STR4: the pages a write through a view dirties are the server's to have granted: `write_prepare` found them so in this section, and the apply looks again)
        at.plan.set_trap(at.view);
        at.plan.actor = at.actor;
        if !self.write_step_any(mm, jobs, id, off, data, &mut at.plan)? {
            return Ok(None);
        }
        // (the plan's last section: the bytes are in; the gap below them is zeroed in this same section, then the length moves with them)
        if off > content && !self.zero_bytes(mm, jobs, id, (content, off), at)? {
            at.plan = PlanAt::NEW;
            return Ok(None);
        }
        self.write_done(id, (content, off, n), now);
        at.restart(u64::MAX);
        Ok(Some((n, off)))
    }

    /// The end of a stream write, in the section that wrote its bytes: the length and the time move with them, and a parent's pages the gap covers are no longer shown. A frame of
    /// its own (KT13).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: off + n was checked against the user limit
    #[inline(never)]
    fn write_done(&mut self, id: u64, (content, off, n): (u64, u64, usize), now: u64) {
        let end = off + n as u64;
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            if v.file.is_some() {
                let first_whole = content.div_ceil(PAGE_SIZE);
                if off > content && v.parent.is_some() && v.inherit > first_whole {
                    v.set_inherit(first_whole);
                }
                let content = v.file.as_deref().map_or(end, |f| f.content.max(end));
                v.move_content(content, now);
            }
        }
    }

    /// Before a write into a RESERVE VMO: the pages it covers are committed, and charged, in the write's own sections (nobody committed them before, and a write is not refused for it).
    /// `Ok(false)`: the commit's budget ended. A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: off + n was checked against the user limit
    #[inline(never)]
    fn reserve_ready<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        (off, n): (u64, usize),
        at: &mut FileAt,
    ) -> Result<bool, VmoError> {
        if at.committed || !self.vmo(id).is_some_and(|v| v.reserve) {
            return Ok(true);
        }
        let first = off / PAGE_SIZE;
        let pages = (off + n as u64).div_ceil(PAGE_SIZE) - first;
        if !self.commit_step(mm, jobs, id, (first, pages), false, &mut at.commit)? {
            return Ok(false);
        }
        at.committed = true;
        Ok(true)
    }

    /// Before a write past the end: the page that holds the old end is ready to be zeroed in place: a page out on swap is waited for (`NeedPager`), a page the parent shows is
    /// written zero through the ordinary write. `Ok(false)`: that write's plan ended its slice. A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: content < off
    #[inline(never)]
    fn tail_ready<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        (content, off): (u64, u64),
        at: &mut FileAt,
    ) -> Result<bool, VmoError> {
        if content % PAGE_SIZE == 0 {
            return Ok(true);
        }
        let page = content / PAGE_SIZE;
        if matches!(
            self.vmo(id).map(|v| v.committed.entry(page)),
            Some(Entry::Swap(_))
        ) {
            let _ = self.post_swap_need(id, page);
            return Err(VmoError::NeedPager);
        }
        // (STR16: a page of a file's pager that is absent is not asked for, whoever writes: the bytes past the old end are zeros by the watermark, `held`, which the growth lowers to the old end, and
        // by `z` of an owed page, which the zeroing of the gap lowers: the kernel zeroes them at every supply. A server's own write past the end never waits for itself)
        if self.shows_parent_at(id, page) {
            let n = ((PAGE_SIZE - content % PAGE_SIZE).min(off - content)) as usize;
            let zeros = ZEROS.get(..n).unwrap_or(&[]);
            at.tail.actor = at.actor;
            if !self.write_step_any(mm, jobs, id, content, zeros, &mut at.tail)? {
                return Ok(false);
            }
            at.tail = PlanAt::NEW;
        }
        Ok(true)
    }

    /// One section of a stream read: at most `out.len()` bytes from `off`, cut at the content size, which is read in the section that ends the copy (`Ok(Some(n))`: `n` bytes
    /// are in `out`, and the length they are cut at is the file's in the same hold as the bytes). `Ok(None)`: the walk's budget ended, call again with the same `at`. A read
    /// at or past the end reads nothing.
    pub fn file_read_step<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        id: u64,
        off: u64,
        out: &mut [u8],
        at: &mut FileAt,
    ) -> Result<Option<usize>, VmoError> {
        self.file_check(id).or_else(|e| match e {
            // (a read-only child is read: only a write is refused it)
            VmoError::ReadOnly => Ok((0, false)),
            e => Err(e),
        })?;
        let content = self.file_content(id).ok_or(VmoError::NotFile)?.0;
        if at.n == usize::MAX {
            at.n = (content.saturating_sub(off)).min(out.len() as u64) as usize;
            at.read = ReadAt::NEW;
        }
        let n = at.n;
        if n > 0 {
            let dst = out.get_mut(..n).unwrap_or(&mut []);
            if !self.read_step(mm, id, off, dst, &mut at.read)? {
                return Ok(None);
            }
        }
        // (the length again, in the section that ends the copy: a cut that came between the slices shows no byte past it)
        let content = self.file_content(id).ok_or(VmoError::NotFile)?.0;
        let n = (content.saturating_sub(off)).min(n as u64) as usize;
        at.n = usize::MAX;
        Ok(Some(n))
    }

    /// The limit of VMO `id`'s growth (`None`: the VMO is gone or has no content size; `u64::MAX`: no pager allows its growth).
    pub fn file_limit(&self, id: u64) -> Option<u64> {
        self.vmo(id)?.file.as_deref().map(|f| f.limit)
    }

    /// The pager that allows VMO `id`'s growth, the key its requests carry and its object (`None`: no pager is named). For a file VMO made with `TRAP_DIRTY` it is the VMO's own pager (STR4).
    pub fn granter_of(&self, id: u64) -> Option<(u64, u64, Option<crate::object::ObjId>)> {
        let v = self.vmo(id)?;
        let tag = if v.file.as_deref().is_some_and(|f| f.trap) {
            v.pager
        } else {
            v.file.as_deref()?.granter
        };
        tag.map(|t| (t.pager(), t.key, t.obj()))
    }

    /// Is a wait for the grant of page `page` of VMO `id` still needed (the look under the pager's `OBJ`, in the family's section, that makes a waiter's link and a grant's raise one event: no lost
    /// wake)? For an ordinary file VMO the limit is still at or below that page; for one made with `TRAP_DIRTY` the page is neither dirty nor granted (STR4). A VMO that is gone, or names no pager,
    /// needs nothing.
    pub fn grant_still_needed(&self, id: u64, page: u64) -> bool {
        let Some(v) = self.vmo(id) else { return false };
        let Some(f) = v.file.as_deref() else {
            return false;
        };
        if f.trap {
            return !v.committed.admits_dirty(page);
        }
        f.granter.is_some() && f.limit <= page.saturating_mul(PAGE_SIZE)
    }

    /// Name `pager` (its number, the object, and the key its requests carry) as the one that allows growth of the file VMO `id` (`pager_attach_grants`, STR2). The VMO must be ordinary,
    /// resizable and have a content size; its limit becomes the content size rounded up to a page. The room for the note of its going is made here (`NoMemory`, nothing changed), as for a
    /// pager VMO's. `Granted` if a pager is named already.
    pub fn attach_grants(
        &mut self,
        id: u64,
        (pager, obj): (u64, crate::object::ObjId),
        key: u64,
    ) -> Result<(), VmoError> {
        let (_, resizable) = self.file_check(id)?;
        let tag = PagerTag::new(pager, key, Some(obj)).ok_or(VmoError::OutOfRange)?;
        {
            let v = self.vmo(id).ok_or(VmoError::Gone)?;
            let f = v.file.as_deref().ok_or(VmoError::NotFile)?;
            if f.granter.is_some() {
                return Err(VmoError::Granted);
            }
            if !resizable {
                return Err(VmoError::NotResizable);
            }
        }
        self.reserve_gone(1).map_err(|_| VmoError::NoMemory)?;
        self.pager_vmos = self.pager_vmos.saturating_add(1);
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            if let Some(f) = v.file.as_deref_mut() {
                f.granter = Some(tag);
                f.limit = f.content.next_multiple_of(PAGE_SIZE);
            }
        }
        Ok(())
    }

    /// `pager_grant`: raise the limit of VMO `id`, whose granter is `pager`, to cover `[offset, offset + length)` (whole pages; a range already below the limit changes nothing). `BadState` for
    /// an `offset` above the limit (a grant never covers a gap: the server took back what was there), `AccessDenied` for a VMO another pager allows, `NotFile` for one no pager does. The new limit.
    pub fn grant_raise(
        &mut self,
        id: u64,
        pager: u64,
        offset: u64,
        length: u64,
    ) -> Result<u64, VmoError> {
        let mut v = Self::vmo_in(&mut self.slots, id).ok_or(VmoError::Gone)?;
        let f = v.file.as_deref_mut().ok_or(VmoError::NotFile)?;
        match f.granter {
            Some(t) if t.pager() == pager => {}
            Some(_) => return Err(VmoError::Granted),
            None => return Err(VmoError::NotFile),
        }
        if offset > f.limit {
            return Err(VmoError::NotSuppliable);
        }
        let end = offset
            .checked_add(length)
            .filter(|&e| e <= abi::user::TOP)
            .ok_or(VmoError::OutOfRange)?;
        f.limit = f.limit.max(end);
        Ok(f.limit)
    }

    /// `pager_revoke`: lower the limit of VMO `id` to `offset` (whole pages), and no lower than the content size rounded up to a page, so the unused grant goes back; it never raises it, and never waits
    /// for a writer: a write in the section that follows sees the new limit. The new limit. Errors as [`Vmos::grant_raise`]'s.
    pub fn grant_revoke(&mut self, id: u64, pager: u64, offset: u64) -> Result<u64, VmoError> {
        let mut v = Self::vmo_in(&mut self.slots, id).ok_or(VmoError::Gone)?;
        let f = v.file.as_deref_mut().ok_or(VmoError::NotFile)?;
        match f.granter {
            Some(t) if t.pager() == pager => {}
            Some(_) => return Err(VmoError::Granted),
            None => return Err(VmoError::NotFile),
        }
        let floor = f.content.next_multiple_of(PAGE_SIZE);
        f.limit = f.limit.min(offset.max(floor));
        Ok(f.limit)
    }

    /// A new stream over VMO `id`, which has a content size (`NotFile` if not): its key. `flags` are `abi::stream`'s; the seek offset starts at `seek`; `node` is the seek hold's node in the
    /// donation graph (made by the caller before the section, [`crate::hold::HoldNodes::make`]; on an error it is the caller's to retire). `NoMemory`, nothing made.
    pub fn stream_new(
        &mut self,
        id: u64,
        flags: u32,
        seek: u64,
        node: crate::sched::Tid,
    ) -> Result<u64, VmoError> {
        let rec = new_stream(flags, seek, node)?;
        let mut v = Self::vmo_in(&mut self.slots, id).ok_or(VmoError::Gone)?;
        let f = v.file.as_deref_mut().ok_or(VmoError::NotFile)?;
        let key = f.next_key;
        f.streams
            .try_insert(key, rec)
            .map_err(|_| VmoError::NoMemory)?;
        f.next_key = key.saturating_add(1);
        Ok(key)
    }

    /// The stream `key` of VMO `id`: its flags, its seek offset and the content size (`None`: the stream or the VMO is gone).
    pub fn stream_view(&self, id: u64, key: u64) -> Option<(u32, u64, u64)> {
        let v = self.vmo(id)?;
        let f = v.file.as_deref()?;
        let s = f.streams.get(&key)?;
        // (clamped to the size, as `file_content` is: a shrink under way has cut the size)
        Some((
            s.flags,
            s.seek,
            f.content.min(v.pages.saturating_mul(PAGE_SIZE)),
        ))
    }

    /// Set the append flag of stream `key` (`on`), and nothing else of its flags. Whether the stream is there.
    pub fn stream_set_append(&mut self, id: u64, key: u64, on: bool) -> bool {
        let Some(mut v) = Self::vmo_in(&mut self.slots, id) else {
            return false;
        };
        let Some(s) = v.file.as_deref_mut().and_then(|f| f.streams.get_mut(&key)) else {
            return false;
        };
        if on {
            s.flags |= abi::stream::APPEND as u32;
        } else {
            s.flags &= !(abi::stream::APPEND as u32);
        }
        true
    }

    /// Move the seek offset of stream `key` (`stream_seek`): `whence` from the start, the current offset or the content size, `delta` signed. The new offset; `InvalidArgs`
    /// for one below 0 or above the user limit, `Gone` for a stream that is not there.
    pub fn stream_seek(
        &mut self,
        id: u64,
        key: u64,
        whence: u64,
        delta: i64,
    ) -> Result<u64, VmoError> {
        let mut v = Self::vmo_in(&mut self.slots, id).ok_or(VmoError::Gone)?;
        let size = v.pages.saturating_mul(PAGE_SIZE);
        let f = v.file.as_deref_mut().ok_or(VmoError::Gone)?;
        let content = f.content.min(size);
        let s = f.streams.get_mut(&key).ok_or(VmoError::Gone)?;
        let base = match whence {
            abi::stream::SEEK_SET => 0,
            abi::stream::SEEK_CUR => s.seek,
            abi::stream::SEEK_END => content,
            _ => return Err(VmoError::OutOfRange),
        };
        let new = (i128::from(base))
            .checked_add(i128::from(delta))
            .filter(|n| (0..=i128::from(abi::user::TOP)).contains(n))
            .ok_or(VmoError::OutOfRange)?;
        s.seek = new as u64;
        Ok(s.seek)
    }

    /// Set the seek offset of stream `key` after a transfer that used it (a stream that is gone is left gone).
    pub fn stream_set_seek(&mut self, id: u64, key: u64, pos: u64) {
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            if let Some(s) = v.file.as_deref_mut().and_then(|f| f.streams.get_mut(&key)) {
                s.seek = pos;
            }
        }
    }

    /// Stream `key`'s seek hold and its list's head, for `f`, in this hold of the family's lock (`None`: the stream is gone).
    pub fn stream_hold<R>(
        &mut self,
        id: u64,
        key: u64,
        f: impl FnOnce(&mut crate::hold::HoldState, &mut crate::pager::WaitHead) -> R,
    ) -> Option<R> {
        let mut v = Self::vmo_in(&mut self.slots, id)?;
        let s = v.file.as_deref_mut()?.streams.get_mut(&key)?;
        let crate::hold::HoldRec { head, st } = &mut s.hold;
        Some(f(st, head))
    }

    /// Take stream `key` out of the file (its object is destroyed): [`StreamRemoved::Waiting`] if it has waiters left (the caller drained them with `HoldState::abolish` first; the
    /// stream stays, and the caller drains again), else the stream's hold node, which is the caller's to retire **after** the section (`HoldNodes::retire`). Never allocates.
    pub fn stream_remove(&mut self, id: u64, key: u64) -> StreamRemoved {
        let Some(mut v) = Self::vmo_in(&mut self.slots, id) else {
            return StreamRemoved::Gone(0);
        };
        let Some(f) = v.file.as_deref_mut() else {
            return StreamRemoved::Gone(0);
        };
        if f.streams.get(&key).is_some_and(|s| s.hold.st.waiting() > 0) {
            return StreamRemoved::Waiting;
        }
        let node = f.streams.get(&key).map_or(0, |s| s.hold.st.node());
        f.streams.remove(&key);
        StreamRemoved::Gone(node)
    }
}

/// What taking a stream out of its file came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamRemoved {
    /// Threads still wait for the stream's hold: it stays.
    Waiting,
    /// The stream is out of the file (or was not there): its hold node, to retire (0: none).
    Gone(crate::sched::Tid),
}

/// A file record with content size `content`, built in the box's own room (the value is large: it is made once the room is had and not carried through the caller's frame, KT13).
#[inline(never)]
pub(super) fn new_file(
    content: u64,
    now: u64,
    node: crate::sched::Tid,
) -> Result<crate::fbox::FBox<FileRec>, VmoError> {
    crate::fbox::FBox::try_new_with(move || FileRec {
        content,
        held: content,
        limit: u64::MAX,
        granter: None,
        trap: false,
        writer_pays: false,
        modified_ns: now,
        gen: 0,
        append: crate::hold::HoldRec::new(node),
        streams: crate::fmap::FMap::default(),
        next_key: 1,
        server: None,
        outside: 0,
        exec_out: 0,
        write_out: 0,
        pending: false,
    })
    .map_err(|_| VmoError::NoMemory)
}

/// A stream record, built in its box's room as [`new_file`]'s is.
#[inline(never)]
fn new_stream(
    flags: u32,
    seek: u64,
    node: crate::sched::Tid,
) -> Result<crate::fbox::FBox<StreamRec>, VmoError> {
    crate::fbox::FBox::try_new_with(move || StreamRec {
        flags,
        seek,
        hold: crate::hold::HoldRec::new(node),
    })
    .map_err(|_| VmoError::NoMemory)
}

// ---- the holders outside a file's maker (STR7, OD396) ----

impl Vmos {
    /// Make the room for one more file record's note (`NoMemory`, nothing changed): the notes owed and the file VMOs held are all within the room, so a hold's end never allocates.
    pub(super) fn reserve_file_note(&mut self) -> Result<(), VmoError> {
        let want = (self.file_recs as usize).saturating_add(1);
        self.released
            .try_reserve_exact(want)
            .map_err(|_| VmoError::NoMemory)?;
        self.retired
            .try_reserve_exact(want)
            .map_err(|_| VmoError::NoMemory)
    }

    /// The hold node of a file record that went is left to be retired by the memory worker after the family's section (`take_retired`). The room is there (`reserve_file_note`).
    pub(super) fn node_retired(&mut self, node: crate::sched::Tid) {
        if node == 0 {
            return;
        }
        if self.retired.len() == self.retired.capacity() && self.retired.try_reserve(1).is_err() {
            // (not reached in the kernel: the file's record made the room; a node whose room was not made leaks, which is a bounded loss of one record's node)
            debug_assert!(
                false,
                "a file's hold node has no room to be retired: its record made it"
            );
            return;
        }
        self.retired.push(node);
    }

    /// The next hold node of a file record that went, to retire after the family's section (`HoldNodes::retire`).
    pub fn take_retired(&mut self) -> Option<crate::sched::Tid> {
        self.retired.pop()
    }

    /// The file's counts of VMO `id`: (`outside`, `exec_out`, `write_out`), `None` for a VMO that is gone or has no content size.
    pub fn file_counts(&self, id: u64) -> Option<(u32, u32, u32)> {
        let f = self.vmo(id)?.file.as_deref()?;
        Some((f.outside, f.exec_out, f.write_out))
    }

    /// The holders outside the maker (`None`: no such file).
    pub fn file_outside(&self, id: u64) -> Option<u32> {
        self.file_counts(id).map(|c| c.0)
    }

    /// Whether file `id` can be claimed: `Some(true)` for a file with no maker, `Some(false)` with one, `None` for a VMO that is gone or has no file record (no content size). A look, for the claimer's pre-check (STR15).
    pub fn file_claimable(&self, id: u64) -> Option<bool> {
        Some(self.vmo(id)?.file.as_deref()?.server.is_none())
    }

    /// The object of the file's maker, if one has claimed it (`None`: gone, no file, or no claim).
    pub fn file_server(&self, id: u64) -> Option<crate::object::ObjId> {
        self.vmo(id)?.file.as_deref()?.server
    }

    /// The object `obj` is the file's maker, if no object is yet: the holders outside it **read in the same section** (STR15). `None` (nothing changed) for a VMO that is gone, has no file
    /// record, or has a maker. Done under `obj`'s `OBJ`, which sets the flag in the object's body and settles its level from the count returned, in the same take (`ksys::stream::claim`).
    ///
    /// Negative control `fault-holders-claim-no-read` (`holders_loom` must fail with it) is in `holders::claim`, which raises the level from this count.
    pub fn file_claim(&mut self, id: u64, obj: crate::object::ObjId) -> Option<u32> {
        let mut v = Self::vmo_in(&mut self.slots, id)?;
        let f = v.file.as_deref_mut()?;
        if f.server.is_some() {
            return None;
        }
        f.server = Some(obj);
        Some(f.outside)
    }

    /// The maker's object was destroyed (the caller saw `vmo_obj::SERVER` in its body, which only the object that claimed the file carries): the file has none, and no note is posted from now
    /// on. Done from the object's cleanup, with no lock held. **`server` is cleared only by the destruction of the object it names** (SERVER is set only by a claim, a claim needs `server` to be `None`,
    /// so a destroyed object with SERVER is the current maker: ST5), which is why no object need be named (the hot close names it, for a debug assertion). A note already queued stays: `pending` is the queue's, not the maker's (the next maker is served by it).
    ///
    /// Negative control `fault-holders-unclaim-clears-pending` (the model's "never two notes for one file" must fail with it): the unclaim clears `pending` as it did before STR15.
    pub fn file_unclaim(&mut self, id: u64, obj: Option<crate::object::ObjId>) {
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            if let Some(f) = v.file.as_deref_mut() {
                debug_assert!(
                    f.server.is_some(),
                    "a maker's object went and the file has none"
                );
                // (the hot close knows the object that went: it is the one the file names; the cold cleanup does not carry it)
                if let Some(o) = obj {
                    debug_assert_eq!(f.server, Some(o), "the object that went is not the maker");
                }
                f.server = None;
                if cfg!(feature = "fault-holders-unclaim-clears-pending") {
                    f.pending = false;
                }
            }
        }
    }

    /// The notes queued for file `id` (the host tests': at most one, whatever sequence of claims and deaths).
    pub fn file_notes_queued(&self, id: u64) -> usize {
        let Some(uid) = self.vmo(id).map(|v| v.uid) else {
            return 0;
        };
        self.released
            .iter()
            .filter(|&&(i, u)| i == id && u == uid)
            .count()
    }

    /// The notes queued and the room for them (the host tests': never more than the room).
    pub fn file_notes_room(&self) -> (usize, usize) {
        (self.released.len(), self.released.capacity())
    }

    /// One more holder outside the maker (STR7: a view, a stream made from a view, a read request made from one): counted, with `exec_out` and `write_out` as `h` says. `false` (nothing
    /// counted) for a VMO that is gone or has no content size: a view of one is refused (`BAD_STATE`).
    pub fn file_out_add(&mut self, id: u64, h: Hold) -> bool {
        let Some(mut v) = Self::vmo_in(&mut self.slots, id) else {
            return false;
        };
        let Some(f) = v.file.as_deref_mut() else {
            return false;
        };
        f.outside = f.outside.saturating_add(1);
        f.exec_out = f.exec_out.saturating_add(u32::from(h.exec));
        f.write_out = f.write_out.saturating_add(u32::from(h.write));
        true
    }

    /// A holder outside the maker is gone (the section that ends it: its object's destruction, a close that ended a region, a child's last reference): the counts fall, and when the last one is
    /// gone the maker is told (`file_note`). A VMO that is gone or has no file record changes nothing.
    pub fn file_out_drop(&mut self, id: u64, h: Hold) {
        {
            let Some(mut v) = Self::vmo_in(&mut self.slots, id) else {
                return;
            };
            let Some(f) = v.file.as_deref_mut() else {
                return;
            };
            f.outside = f.outside.saturating_sub(1);
            f.exec_out = f.exec_out.saturating_sub(u32::from(h.exec));
            f.write_out = f.write_out.saturating_sub(u32::from(h.write));
        }
        self.file_note(id);
    }

    /// If file `id` has no holder outside its maker, has a maker, and no note is pending, queue the note (STR7): the room was made with the file's record, so this never allocates. The
    /// memory worker settles the maker's level NO_HOLDERS (`take_holders`) after the family's section, under the maker's `OBJ`.
    pub(super) fn file_note(&mut self, id: u64) {
        let uid;
        {
            let Some(mut v) = Self::vmo_in(&mut self.slots, id) else {
                return;
            };
            uid = v.uid;
            let Some(f) = v.file.as_deref_mut() else {
                return;
            };
            if f.server.is_none() || f.outside != 0 || f.pending {
                return;
            }
            f.pending = true;
        }
        if self.released.len() == self.released.capacity() && self.released.try_reserve(1).is_err()
        {
            // (not reached in the kernel: the file's record made the room; a store whose room was not made (a host test's) has none to spare)
            debug_assert!(false, "a file's note has no room: its record made it");
            if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
                if let Some(f) = v.file.as_deref_mut() {
                    f.pending = false;
                }
            }
            return;
        }
        self.released.push((id, uid));
    }

    /// The next file whose maker is to be told that nothing outside holds it (STR7): the VMO and the **current** maker's object, with the note's bit cleared **now** (on every pop, before the maker is looked
    /// at: a file with none is passed over, and its bit must not stay set, or no later maker would be told), so that the next last end posts again. The note names the file, not the maker (STR15): one queued
    /// under a maker that has died serves the next. The caller ends the family's section, takes the maker's `OBJ` and settles NO_HOLDERS from `file_outside` read there. A note for a VMO that went is passed over.
    pub fn take_holders(&mut self) -> Option<(VmoRef, crate::object::ObjId)> {
        while let Some((id, uid)) = self.released.pop() {
            let Some(mut v) = Self::vmo_in(&mut self.slots, id).filter(|v| v.uid == uid) else {
                continue;
            };
            let Some(f) = v.file.as_deref_mut() else {
                continue;
            };
            f.pending = false;
            if let Some(obj) = f.server {
                return Some((VmoRef { id, uid }, obj));
            }
        }
        None
    }

    /// A PRIVATE child `child` of file `source` was made from a view (STR7): the file's `outside` counts it until the child's last reference goes. `false` (nothing counted) if `source` has no file
    /// record, or the child is not there or is counted already.
    pub fn child_outside(&mut self, child: u64, source: u64, exec: bool) -> bool {
        if !self.vmo(source).is_some_and(|v| v.file.is_some()) {
            return false;
        }
        match Self::vmo_in(&mut self.slots, child) {
            Some(mut c)
                if c.out_file.is_none() && c.parent.is_some_and(|l| l.id.get() == source) =>
            {
                c.out_file = core::num::NonZeroU64::new(source);
                c.out_exec = exec;
            }
            _ => return false,
        }
        self.file_out_add(source, Hold { exec, write: false })
    }

    /// A SNAPSHOT `child` of `source` was attached (T390): if `source` is counted in a file (a private copy made from a view, or a SNAPSHOT of one), the child shows the file's pages
    /// too, so it is counted in the same file with the same EXECUTE bit, in the hold that attaches it. No walk, no lock, no allocation: the copy names its file. A merge of the hidden
    /// node counts nothing and changes no count.
    pub(super) fn snapshot_outside(&mut self, child: u64, source: u64) {
        let Some((file, exec)) = self
            .vmo(source)
            .and_then(|v| v.out_file.map(|f| (f, v.out_exec)))
        else {
            return;
        };
        match Self::vmo_in(&mut self.slots, child) {
            Some(mut c) if c.out_file.is_none() => {
                c.out_file = Some(file);
                c.out_exec = exec;
            }
            _ => return,
        }
        let counted = self.file_out_add(file.get(), Hold { exec, write: false });
        debug_assert!(counted, "the file of a counted copy is gone");
    }
}

// ---- the dirty trap (STR4, OD394) ----

/// The pages one step of `pager_grant` covers at most: the pages of one leaf, so that a step makes at most one leaf (charged, built) and sets at most 64 bits.
pub const GRANT_STEP_PAGES: u64 = crate::pagemap::CHUNK;

impl Vmo {
    /// Was this file VMO made with `TRAP_DIRTY`?
    pub(super) fn trapped(&self) -> bool {
        self.file.as_deref().is_some_and(|f| f.trap)
    }

    /// The job that pays for the pages a write by `actor` makes or dirties: `actor` for a VMO made with `WRITER_PAYS`, and none otherwise (the VMO's own job pays, as before STR5).
    pub(super) fn writer(&self, actor: Option<JobId>) -> Option<JobId> {
        actor.filter(|_| self.file.as_deref().is_some_and(|f| f.writer_pays))
    }

    /// Grant the pages `first .. end` of this VMO, which lie in the leaf of `first`: the leaf is made first when it is not there, charged to the VMO's job as a leaf of the index is (`Quota`,
    /// `NoMemory`, nothing changed), and its bits are set. A leaf that holds a grant is not freed when its last page goes. Returns the pages the step covers. A frame of its own (KT13).
    #[inline(never)]
    fn grant_leaf(&mut self, jobs: &mut dyn JobsAt, first: u64, end: u64) -> Result<u64, VmoError> {
        let mut charged = false;
        if !self.committed.has_leaf(first) {
            if self.index_charged() && self.committed.leaf_count() as u64 >= self.leaf_floor {
                jobs.ledger()
                    .charge(self.job, Resource::KernelBytes, crate::pagemap::LEAF_BYTES)
                    .map_err(|e| VmoError::from_status(e.status()))?;
                charged = true;
            }
            if let Err(e) = self.committed.make_leaf(first) {
                if charged {
                    jobs.ledger().credit(
                        self.job,
                        Resource::KernelBytes,
                        crate::pagemap::LEAF_BYTES,
                    );
                }
                return Err(VmoError::from_status(e));
            }
        }
        self.committed.grant(first, end);
        Ok(end.saturating_sub(first))
    }
}

/// What a writer waiting for room asks of the VMO it asks the pager to write back (STR6, [`Vmos::writeback_ask`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WbAsk {
    /// The first dirty run, as (first page, pages): the request names it.
    Dirty(u64, u64),
    /// No page is dirty and some are in transit: the pager is writing them, and their return is the event.
    Transit,
    /// Nothing is dirty or in transit: a write-back has nothing to give back.
    Nothing,
}

impl Vmos {
    /// Does a write by `actor` to file VMO `id` pay for its pages from the actor's job (a file made with `WRITER_PAYS`, written from a job other than the VMO's: STR6, the writers that may wait
    /// for room)?
    pub fn writer_waits(&self, id: u64, actor: JobId) -> bool {
        self.vmo(id)
            .is_some_and(|v| v.job != actor && v.file.as_deref().is_some_and(|f| f.writer_pays))
    }

    /// What a writeback of VMO `id` would give a writer waiting for room (STR6): its first dirty run, else whether pages are in transit. `None` for a VMO that is gone or has no pager.
    pub fn writeback_ask(&self, id: u64) -> Option<WbAsk> {
        let v = self.vmo(id)?;
        v.pager?;
        let end = v.file_end().max(v.pages);
        Some(match v.committed.first_dirty_run(0, end) {
            Some((first, pages)) => WbAsk::Dirty(first, pages),
            None if v.committed.has_transit() => WbAsk::Transit,
            None => WbAsk::Nothing,
        })
    }

    /// Make file VMO `id` one whose writers pay (`pager_create_vmo` with `WRITER_PAYS`, in the call that made it, before any page exists): `false` if it is not a file VMO a pager made.
    pub fn set_writer_pays(&mut self, id: u64) -> bool {
        let Some(mut v) = Self::vmo_in(&mut self.slots, id) else {
            return false;
        };
        if !v.is_file_pager() {
            return false;
        }
        match v.file.as_deref_mut() {
            Some(f) => {
                f.writer_pays = true;
                true
            }
            None => false,
        }
    }

    /// Is VMO `id` a file VMO made with `TRAP_DIRTY`?
    pub fn is_trapped(&self, id: u64) -> bool {
        self.vmo(id).is_some_and(Vmo::trapped)
    }

    /// Make file VMO `id` a trapped one (`pager_create_vmo` with `TRAP_DIRTY`, in the call that made it, before any page exists): `false` if it is not a file VMO a pager made.
    pub fn set_trap_dirty(&mut self, id: u64) -> bool {
        let Some(mut v) = Self::vmo_in(&mut self.slots, id) else {
            return false;
        };
        if !v.is_file_pager() {
            return false;
        }
        match v.file.as_deref_mut() {
            Some(f) => {
                f.trap = true;
                true
            }
            None => false,
        }
    }

    /// The pages `[first, end)` a trapped VMO's writer needs a grant for, answered for the write at byte `off` of `len` bytes through a view: `Some(n)` the bytes it may write now (all of them when every
    /// page is dirty or granted; the prefix below the first page that is not when the server refused the range, `at.denied`), `None` (`NeedGrant`, the range to ask for left in `at`) when the first
    /// page it needs is one the server has not allowed and has not refused. A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)]
    // INVARIANT: `off + len` was checked against the user limit by the caller; a page number times the page size is below it
    #[inline(never)]
    fn trap_gate(&self, id: u64, (off, len): (u64, usize), at: &mut FileAt) -> Option<usize> {
        let end = off + len as u64;
        let first_missing = self.vmo(id).and_then(|v| {
            v.committed
                .first_ungranted(off / PAGE_SIZE, end.div_ceil(PAGE_SIZE))
        });
        let Some(page) = first_missing else {
            return Some(len);
        };
        let stop = page * PAGE_SIZE;
        if !at.denied || off >= stop {
            let to = end.saturating_add(at.more).min(abi::user::TOP);
            at.need = (
                u32::try_from(page).unwrap_or(u32::MAX),
                u32::try_from(to.div_ceil(PAGE_SIZE)).unwrap_or(u32::MAX),
            );
            return None;
        }
        Some((stop - off).min(len as u64) as usize)
    }

    /// The page `first_ungranted` found for a write through a view or a store: post the need of its grant (`PagerNeed` whose page is `GRANT_KEY` plus the page, for the `pages` the call needs from
    /// there), which the caller waits for like the need of a page's contents (`pager_wait_page` tells the two apart by the key).
    pub(super) fn post_grant_need(&mut self, id: u64, page: u64, pages: u64) -> Option<PagerNeed> {
        let v = self.vmo(id)?;
        let pager = u32::try_from(v.pager?.pager()).ok()?;
        let need = PagerNeed {
            pager,
            vmo: VmoRef { id, uid: v.uid },
            page: crate::pager::GRANT_KEY.saturating_add(page),
            pages: u32::try_from(pages).unwrap_or(u32::MAX).max(1),
        };
        self.need = Some(need);
        self.flag(&PAGER_NEED_PENDING, true);
        Some(need)
    }

    /// One step of `pager_grant` on a trapped file VMO `id` of `pager`: the pages from `first` to `end` or to the end of `first`'s leaf, whichever is first, are granted (their leaf is made first, charged
    /// to the VMO's job). Returns the pages the step covers, at least one. `AccessDenied` for another pager's VMO, `NotFile` for one that is not trapped, `Quota` and `NoMemory` for the leaf.
    pub fn trap_grant(
        &mut self,
        jobs: &mut dyn JobsAt,
        id: u64,
        pager: u64,
        (first, end): (u64, u64),
    ) -> Result<u64, VmoError> {
        let mut v = Self::vmo_in(&mut self.slots, id).ok_or(VmoError::Gone)?;
        if !v.trapped() {
            return Err(VmoError::NotFile);
        }
        if v.pager.is_none_or(|t| t.pager() != pager) {
            return Err(VmoError::Granted);
        }
        let stop = end.min(
            (first / GRANT_STEP_PAGES)
                .saturating_add(1)
                .saturating_mul(GRANT_STEP_PAGES),
        );
        v.grant_leaf(jobs, first, stop)
    }

    /// `pager_revoke` on a trapped file VMO `id` of `pager`: the grants of the pages `first .. end` that nobody spent are taken back, the leaves that held nothing else are freed and credited. Returns
    /// how many grants were taken back. Never waits. Errors as [`Vmos::trap_grant`]'s.
    pub fn trap_revoke(
        &mut self,
        jobs: &mut dyn JobsAt,
        id: u64,
        pager: u64,
        (first, end): (u64, u64),
    ) -> Result<u64, VmoError> {
        let mut v = Self::vmo_in(&mut self.slots, id).ok_or(VmoError::Gone)?;
        if !v.trapped() {
            return Err(VmoError::NotFile);
        }
        if v.pager.is_none_or(|t| t.pager() != pager) {
            return Err(VmoError::Granted);
        }
        let before = v.committed.leaf_count();
        let keep = v.keep();
        let n = v.committed.revoke(first, end, keep);
        v.credit_leaves(jobs, before);
        Ok(n)
    }

    /// The first page of `[first, end)` of VMO `id` that may not become dirty (a trapped VMO's: not dirty, not granted), `None` when every one may, or the VMO is not trapped.
    pub fn first_ungranted(&self, id: u64, first: u64, end: u64) -> Option<u64> {
        let v = self.vmo(id).filter(|v| v.trapped())?;
        v.committed.first_ungranted(first, end)
    }

    /// How many pages of VMO `id` hold a grant (a leak check).
    pub fn granted_pages(&self, id: u64) -> u64 {
        self.vmo(id).map_or(0, |v| v.committed.granted_count())
    }

    /// `pager_writeback_fail` (STR4): the pages of `first .. first + count` of the pager's VMO `id` that are in transit are dirty again, keeping the reservation they spent. Returns how many.
    pub fn writeback_fail(&mut self, id: u64, first: u64, count: u64) -> Result<u64, VmoError> {
        self.writeback_fail_span(id, first, count)
            .map(|(n, _, _)| n)
    }

    /// [`Vmos::writeback_fail`] with the smallest span of pages that became dirty again (`lo .. hi`), the waits for a grant of which end.
    pub fn writeback_fail_span(
        &mut self,
        id: u64,
        first: u64,
        count: u64,
    ) -> Result<(u64, u64, u64), VmoError> {
        let mut v = Self::vmo_in(&mut self.slots, id).ok_or(VmoError::Gone)?;
        let end = Self::pager_window(&v, first, count)?;
        Ok(v.committed.fail_writeback(first, end))
    }
}
