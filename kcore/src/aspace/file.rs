//! A file VMO's content size and the transfers of a stream (STR1, OD394; KERNEL-V1-SPEC amendment of 2026-12-20, items 1 to 3).
//!
//! Every VMO has a **content size** (STR18), a length in bytes beside its size in pages (`Vmo::content`, set at its creation; the file machinery, `FileRec`, is made when a stream, a view, a grant or a maker first needs it). The bytes and the length change
//! together, in one hold of the family's lock: a stream write copies its bytes, marks the pages and moves `content` and `modified_ns` in the **one section** that applies
//! it, and a read reads `content` and the bytes in the section that ends its copy. Growing the content zeroes what the old end left (the rest of its page, and
//! whatever the VMO holds of the whole pages of a gap), in that same section, so a store a mapping made past the end never shows (`zero_bytes`).
//!
//! The steps here are the **sections** of a call (`ksys::stream`): each takes the `FileAt` the call keeps in its frame, returns `Ok(None)` or `Ok(false)` when its
//! budget ended (the caller ends the section, opens it again by the VMO's `VmoRef` and calls again with the same arguments), and costs what it touches: at most a
//! chunk's pages (`CHUNK_PAGES`) of copying, a budget of pages of zeroing (`ZERO_BUDGET`), and the plan's own slices.

use super::*;

/// The words of a file's holds and streams, made the first time a stream, a view, a grant or a maker needs them (`Vmos::file_rec_ensure`; a file a pager made has it from its creation): a heap cell
/// the VMO's record pays for (`job::VMO_RECORD_BYTES` has the room, held by `kcore/tests/record_bytes.rs`).
pub struct FileRec {
    /// How far the file may grow, in bytes, as the pager named by `granter` has allowed (STR2): whole pages, never below `content` (INVARIANTS ST4). `u64::MAX` while no pager
    /// is named: a stream write is then never asked of anyone.
    pub limit: u64,
    /// The pager that allows the file's growth (`Vmos::attach_grants`): its number, the key its requests carry, and its object. The VMO is **not** a pager's VMO
    /// (`Vmo::pager` stays unset: reclaim, swap, dirty marks and supply all read that); this is the only place that names the pager.
    pub(super) granter: Option<PagerTag>,
    /// The VMO was made with `WRITER_PAYS` (STR5): the job of the process that makes or dirties a page pays for it (`Vmos::pay_core`, `file_pages_charge`). Set once, by `Vmos::set_writer_pays`.
    writer_pays: bool,
    /// STR16: how far the pager is known to hold the file's real bytes, in bytes: **an absent page at or above it is the kernel's zeros** (no request, no supply taken); below it the pager is asked.
    /// Set and read only for a pager's VMO (`has_pager`). The pager holds the file it describes at its creation (`content`); the number falls at a cut and at a growth
    /// (`Vmo::move_content`: the bytes past the old end become zeros even in a page the pager holds) and rises only at `pager_writeback_done` (`Vmos::writeback_done`), over pages the pager holds whole.
    /// **Invariant:** `held <= file_end * PAGE`. A page the pager holds above it is marked in its slot (`PAGER_HAS` on a frame, `Entry::Owed`), so no memory is kept for holes or for islands.
    pub(super) held: u64,
    /// The append hold (`kcore::hold`): one writer at a time advances the end.
    pub append: crate::hold::HoldRec,
    /// The streams made over the VMO, by key: each one's seek offset, append flag and seek hold (`StreamRec`), in the family's heap under the family's lock, so that a thread
    /// that waits for a stream's hold and the stream's destruction meet in one lock (`Vmos::stream_hold`, `HoldState::abolish`). The object a handle names holds the key.
    streams: crate::fmap::FMap<u64, crate::fbox::FBox<StreamRec>>,
    /// The key of the next stream (a number is never used for another stream of this file).
    next_key: u64,
    /// The object of the file's maker (STR7), which carries the level NO_HOLDERS (`ipc::vmo_obj::SERVER`): `None` until a claim (`Vmos::file_claim`: `pager_create_vmo` at creation, `vmo_create_maker`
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
    /// T394 (the pull rule): the stream-write calls that have asked the pager for leave and not yet returned (`Vmos::ask_begin`, `Vmos::ask_end`). While it is not zero the pager's idle-only revoke takes nothing
    /// (`Vmos::trap_revoke_idle`): a grant a call is waiting to use is not taken back from under it. Changed under the family's lock only.
    asking: u32,
    /// An idle-only revoke was refused because `asking` was not zero: the call that brings the count to zero owes the pager one notice (`Vmos::ask_end`).
    idle_wanted: bool,
}

impl core::fmt::Debug for FileRec {
    // (by hand: the derive's frame met KT13's 1,024 bytes with the STR7 words)
    #[inline(never)]
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FileRec")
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
    /// The pager refused the growth the write asked for (STR2): the write takes what the limit holds and ends short, where it would otherwise ask again.
    denied: bool,
    /// The range a refused section asked a grant for, in pages (the frame of a section is budgeted: 8 bytes, not 16): the limit it found, and the end of the whole write rounded up
    /// (`VmoError::NeedGrant`).
    need: (u32, u32),
    /// The server's own write raised the limit of a file whose growth a pager allows (STR26): a writer waiting for a grant the new limit covers must go on, and no hold keeps the server's write out while one waits.
    raised: bool,
    /// The call holds a hold (the stream's seek hold or the file's append hold): carried for the caller's wait policy only (STR26: a call that holds one does not wait for a server).
    holding: bool,
    /// The page [`Vmos::file_look_step`] has got to in a trapped file's grant bits (`u32::MAX`: not begun).
    look: u32,
    /// The bytes of the whole write that come after the section's own (`Put::more`), set by each section before it asks the pager's allowance.
    more: u64,
    /// The write goes through a **File** (STR4, STR20): the server's grants bind it (the limit of a file whose growth a pager allows, and each page of a pager's VMO). A write through a VMO handle, the server's
    /// own, needs none and raises the limit.
    view: bool,
    /// The job that makes the write (STR5), as an index plus one, 0 for none: it pays for the pages of a pager's file the write makes dirty or makes.
    actor: u32,
    /// The stream the write goes through was made from a handle with COMMIT (STR18, item 11): its write may commit the pages of a RESERVE VMO that nobody has committed.
    may_commit: bool,
    /// The stream was made from a handle with RESIZE (STR18, review item 1): its write may grow a resizable VMO that has no granter.
    may_resize: bool,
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
        need: (0, 0),
        look: u32::MAX,
        raised: false,
        holding: false,
        more: 0,
        view: false,
        actor: 0,
        may_commit: false,
        may_resize: false,
    };

    /// The range of bytes the section that answered `NeedGrant` asks the pager to allow: from the limit it found to the end of the whole write, rounded up to a page.
    pub fn grant_need(&self) -> (u64, u64) {
        (
            u64::from(self.need.0).saturating_mul(PAGE_SIZE),
            u64::from(self.need.1).saturating_mul(PAGE_SIZE),
        )
    }

    /// Did a section of this call raise the limit of a file whose growth a pager allows (the server's own write: a stream made from a VMO handle)? The caller then ends the waits for a grant the limit covers (STR26: no hold keeps
    /// the server's write out while a client waits for a grant, so the raise is the waiter's wake, as `vmo_set_content_size`'s is).
    pub fn limit_raised(&self) -> bool {
        self.raised
    }

    /// The pager refused the range (`denied`, as [`FileAt::deny_grant`]), and whether the call holds a hold (STR26: the caller's wait policy, which no section reads).
    pub fn set_call(&mut self, denied: bool, holding: bool) {
        self.denied = denied;
        self.holding = holding;
    }

    /// Does the call hold a hold ([`FileAt::set_call`])?
    pub fn holding(&self) -> bool {
        self.holding
    }

    /// The pages `[from, to)` the section that answered `NeedGrant`, or [`Vmos::file_look_step`] with [`Look::Ask`], asks the pager to allow (STR26: whole pages, so a call can carry the range in one word).
    pub fn grant_pages(&self) -> (u32, u32) {
        self.need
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

    /// The call goes through a File (STR4, STR20): its writes are bound by the server's grants (the limit, and each page of a pager's VMO). Set by the caller before the first section.
    pub fn set_view(&mut self, view: bool) {
        self.view = view;
    }

    /// The rights of the stream the call goes through (STR18): `commit` (made from a handle with COMMIT, or when the file had a granter: its write may commit a RESERVE VMO's pages, OD445) and `resize` (made
    /// from a handle with RESIZE: its write may grow a resizable VMO that has no granter). Set by the caller before the first section.
    pub fn set_rights(&mut self, commit: bool, resize: bool) {
        self.may_commit = commit;
        self.may_resize = resize;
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

/// What [`Vmos::file_look_step`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
    /// Every page of the range has leave: the write may begin.
    Leave,
    /// A page of the range has none: `FileAt::grant_pages` is the range to ask the pager for, from that page to the end of the write.
    Ask,
}

impl Vmos {
    /// The content size and the time of the last change of VMO `id` (`None`: the VMO is gone). Every VMO has both (STR18).
    pub fn file_content(&self, id: u64) -> Option<(u64, u64)> {
        let v = self.vmo(id)?;
        // (clamped to the size: a shrink under way has cut the size and cuts the content when it ends)
        Some((
            v.content.min(v.pages.saturating_mul(PAGE_SIZE)),
            v.modified_ns,
        ))
    }

    /// The generation of VMO `id`'s content (0 for a VMO that is gone).
    fn file_gen(&self, id: u64) -> u64 {
        self.vmo(id).map_or(0, |v| u64::from(v.content_gen))
    }

    /// Does VMO `id` have its file record (STR18: made when a stream, a view, a grant or a maker first needs it)? A look, for the caller that makes the hold node the record is given before
    /// the section ([`Vmos::file_rec_ensure`]).
    pub fn has_file(&self, id: u64) -> bool {
        self.vmo(id).is_some_and(|v| v.file.is_some())
    }

    /// Make VMO `id`'s file record if it has none (STR18, U6): in the caller's section of the family, which is exclusive, so two callers on two harts cannot both make one. `node` is the record's hold
    /// node (STR14), made by the caller **before** the section (`HoldNodes::make`) only if [`Vmos::has_file`] said there was no record; it is **taken** (set to 0) if the record is made with it, and the caller
    /// retires what is left (a record made meanwhile by another call, or an error). `NoMemory` (nothing changed: no record, no count, the node still the caller's) when the room for the record's note or the
    /// record cannot be had. The VMO's job pays through `VMO_RECORD_BYTES`, as before (OD212).
    pub fn file_rec_ensure(
        &mut self,
        id: u64,
        node: &mut crate::sched::Tid,
    ) -> Result<bool, VmoError> {
        let v = self.vmo(id).ok_or(VmoError::Gone)?;
        if v.file.is_some() {
            return Ok(false);
        }
        // (review round 2: a record is never built with no node: a caller that saw `has_file` true and finds no record (it cannot go while the VMO lives, but a caller must not rely on it) gets NO_MEMORY and retries)
        debug_assert!(
            *node != 0,
            "a file's record needs the hold node its caller made"
        );
        if *node == 0 {
            return Err(VmoError::NoMemory);
        }
        let held = v.content;
        // (STR7: the room for the note this file's last outside holder's end leaves, made before the record: a hold's end never allocates)
        self.reserve_file_note()?;
        let rec = new_file(held, *node)?;
        let mut v = Self::vmo_in(&mut self.slots, id).ok_or(VmoError::Gone)?;
        v.file = Some(rec);
        *node = 0;
        self.file_recs = self.file_recs.saturating_add(1);
        Ok(true)
    }

    /// Take back the record `file_rec_ensure` made **in this same section** (it answered `true`) because a later step of the caller's refused (`NoMemory`): nothing else can have used it, so the VMO is
    /// as it was, the record's node is given back in `node` (to retire after the section), and the count is as before. Does nothing for a VMO that has no record.
    pub fn file_rec_unmake(&mut self, id: u64, node: &mut crate::sched::Tid) {
        let Some(mut v) = Self::vmo_in(&mut self.slots, id) else {
            return;
        };
        if let Some(rec) = v.file.take() {
            *node = rec.append.st.node();
            self.file_recs = self.file_recs.saturating_sub(1);
        }
    }

    /// A File has been made from VMO `id` (`file_create`, STR24): the fact that it is a file's VMO, **set once and never cleared** (the VMO's pages past its content size are the file's to cut, and a File's
    /// touch at or past the end of its last page is a fault). Called in the section that counts the File. Nothing happens for a VMO that is gone. The climb's note (`FB_NOTED`) is set with it.
    pub fn file_mark(&mut self, id: u64) {
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            v.fbits |= FB_FILED | FB_NOTED;
        }
    }

    /// Has a File been made from VMO `id` (`Vmos::file_mark`), or is it a file VMO a pager made?
    pub fn is_filed(&self, id: u64) -> bool {
        self.vmo(id)
            .is_some_and(|v| v.has_pager() || v.fbits & FB_FILED != 0)
    }

    /// Does the file of VMO `id` have a granter (a pager that allows its growth, STR2)? A stream records it when it is made (`StreamObj::granted`).
    pub fn file_has_granter(&self, id: u64) -> bool {
        self.vmo(id)
            .is_some_and(|v| v.file.as_deref().is_some_and(|f| f.granter.is_some()))
    }

    /// **The read gate** (STR18, U5): what a stream read passes: the VMO is there and is not device memory, which `vmo_read` refuses too. Any other VMO `vmo_read` can read is read through a stream: a
    /// DMA VMO, a LARGE one, one with a pager above it, a RESERVE child, a read-only child. The size in bytes.
    fn read_gate(&self, id: u64) -> Result<u64, VmoError> {
        let v = self.vmo(id).ok_or(VmoError::Gone)?;
        if v.kind == VmoKind::Device {
            return Err(VmoError::Device);
        }
        Ok(v.pages.saturating_mul(PAGE_SIZE))
    }

    /// **The write gate** (STR18, U5): what a stream write, a growth of the content, and a grant pass: the memory can be written and grown by the transfer machinery. Refused as `NotFile` (NOT_SUPPORTED, a
    /// property of the memory, not a missing content size): a DMA VMO, a LARGE VMO, a hidden node, a VMO with a pager above it and a RESERVE child; `Device` for device
    /// memory; `ReadOnly` for a read-only child. Its size in bytes, whether it is resizable.
    fn file_check(&self, id: u64) -> Result<(u64, bool), VmoError> {
        let v = self.vmo(id).ok_or(VmoError::Gone)?;
        if v.kind == VmoKind::Device {
            return Err(VmoError::Device);
        }
        if v.kind != VmoKind::Plain || v.large || v.hidden {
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

    /// STR24: the pages a cut of VMO `id`'s content size to `bytes` would take, `(first page, pages)`, **when V4 binds it**: a VMO a File has been made from that no pager supplies, cut to fewer bytes than it
    /// holds, with pages to go. A mapping of the VMO itself by a process of another job refuses it (BAD_STATE, nothing changed); a mapping made through a File does not (`StrangerKey::plain`). `None`: nothing
    /// for V4 to look at (the VMO is a pager's file, which is cut under every mapping, or not a file's, whose content size moves a number, or the cut takes no whole page).
    pub fn cut_window(&self, id: u64, bytes: u64) -> Option<(u64, u64)> {
        let v = self.vmo(id)?;
        if v.fbits & FB_FILED == 0 || v.has_pager() || bytes >= v.content {
            return None;
        }
        let (first, end) = (bytes.div_ceil(PAGE_SIZE), v.pages);
        (first < end).then(|| (first, end.saturating_sub(first)))
    }

    /// One section of `vmo_set_content_size(id, bytes)`: `Ok(true)` when the size is set, `Ok(false)` when the section's budget ended (call again, with the same `at`).
    /// **Every growth zeroes from the old end** (STR18, U4: there is no adoption: every VMO has a content size from its creation, so a server that writes bytes and then says how long they are
    /// makes the VMO at that length or writes through a stream): what the old end left, in this section (`NeedPager`: the page holding the old end is out on swap, and the need is posted).
    /// The call makes no file record.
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
        // (STR24: a cut is one thing for every file: one a pager made and any VMO a File was made from)
        let pager = self.is_filed(id);
        // (DSC4: SHRINK and GROW refuse a content size that goes down or up. A growth zeroes from the old end, over pages a mapping may have written, and a cut of a file's VMO drops pages:
        // each changes bytes a VMO sealed against writes keeps)
        self.content_seal_check(id, bytes, pager)?;
        // (STR3: a cut's drop of pages is under way: the length does not move, up or down, until it ends, or a growth would show pages the cut has still to drop, or a later slice
        // would drop pages the growth wrote. The caller waits for the hold's end as for any hold of the VMO)
        if pager && self.vmo(id).is_some_and(|v| v.holder.range) {
            return Err(self.held_refused(id));
        }
        self.file_room(jobs, id, bytes)?;
        let old = self.file_content(id).ok_or(VmoError::Gone)?.0;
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

    /// The last page (exclusive) a cut of VMO `id` reaches, from `end`, the page after the old end's: the grants ahead of the old end go with the cut of a trapped file (STR4: its range reaches the last page that
    /// holds one), and **a VMO no pager made** has its range reach its last page when it holds any page at or past `end` (STR24: a store through a mapping of the VMO itself can leave one, and a cut leaves none of
    /// the file's pages past its new end; one entry look, and the steps skip what is not there). A frame of its own (KT13).
    #[inline(never)]
    fn cut_reach(&self, id: u64, end: u64) -> u64 {
        let Some(v) = self.vmo(id) else { return end };
        let ahead = if v.has_pager() {
            v.committed.grant_end(end)
        } else {
            0
        };
        let end = end.max(ahead);
        if !v.has_pager() && v.committed.next_entry_at_or_after(end).is_some() {
            return end.max(v.pages);
        }
        end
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
        let end = self.cut_reach(id, end);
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
                    if v.has_pager() {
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
        // (STR20, item 8: the grants bind what is written through a **File**. A stream made from a VMO handle is the server's own side: it asks no grant, and raises the limit with the length, `write_done`)
        if !at.view {
            return Some(len);
        }
        if self.is_pager(id) {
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

    /// **STR26, item 1: the look at the whole write, before its first byte.** Does every page of `[off, off + total)` have the pager's leave, the first being asked for if not? A stream write calls this once, with its holds
    /// taken, when it is larger than its first chunk (a write of one chunk is looked at by that chunk's own section); a write through a VMO handle (the server's own side) needs no leave. A file whose growth a pager allows is
    /// one comparison with the limit (`grant_gate`, which is the rule of each chunk's section too, so the two never differ); a pager's file is a walk of the grant bits, **the pages of one leaf (64) a step**, `Ok(None)`
    /// meaning that a step ended and the cursor in `at` says where the next begins (the caller passes a preemption point, then calls again with the same arguments and `at`). The range left in `at` for `Look::Ask` is from the first
    /// page without leave to the end of the write, as the request of a chunk's section would have asked it. Changes nothing of the file.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the end is clamped to the user limit, and a page number times the page size is below it
    pub fn file_look_step(
        &self,
        id: u64,
        (off, total): (u64, u64),
        at: &mut FileAt,
    ) -> Result<Option<Look>, VmoError> {
        self.file_check(id)?;
        if total == 0 || !at.view {
            return Ok(Some(Look::Leave));
        }
        let end = off.saturating_add(total).min(abi::user::TOP);
        if !self.is_pager(id) {
            at.more = 0;
            let len = (end.saturating_sub(off)) as usize;
            return Ok(Some(match self.grant_gate(id, (off, len), at) {
                None => Look::Ask,
                Some(_) => Look::Leave,
            }));
        }
        let last = end.div_ceil(PAGE_SIZE);
        let cur = if at.look == u32::MAX {
            off / PAGE_SIZE
        } else {
            u64::from(at.look)
        };
        let stop = ((cur / GRANT_STEP_PAGES + 1) * GRANT_STEP_PAGES).min(last);
        if let Some(page) = self.first_ungranted(id, cur, stop) {
            at.need = (
                u32::try_from(page).unwrap_or(u32::MAX),
                u32::try_from(last).unwrap_or(u32::MAX),
            );
            at.look = u32::MAX;
            return Ok(Some(Look::Ask));
        }
        if stop >= last {
            at.look = u32::MAX;
            return Ok(Some(Look::Leave));
        }
        at.look = u32::try_from(stop).unwrap_or(u32::MAX);
        Ok(None)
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
        // (STR18, review items 1 and 2: the write grows the VMO only if the stream may: it was made from a handle with RESIZE, or the file has a granter (its grant bounded `len` above); and a RESERVE VMO
        // a stream may not commit is not grown for a write that can only end `NotCommitted`: a refused write leaves nothing grown. Otherwise it takes the bytes that fit)
        if end > cap && !self.write_may_grow(id, at) {
            if off < cap {
                return Ok(len);
            }
            return Err(VmoError::OutOfRange);
        }
        if end > cap {
            match self.file_room(jobs, id, end) {
                Ok(()) => {}
                Err(VmoError::OutOfRange) if off < cap => {}
                Err(e) => return Err(e),
            }
        }
        Ok(len)
    }

    /// May the write `at` describes grow VMO `id` past its size (STR18, review items 1 and 2)?
    fn write_may_grow(&self, id: u64, at: &FileAt) -> bool {
        let Some(v) = self.vmo(id) else {
            return false;
        };
        // (STR20: a stream made from a File of a file with a granter grows it within the server's grant (the gate above bounded `len`); a stream made from a VMO handle only if the handle has RESIZE)
        let granter = at.view && v.file.as_deref().is_some_and(|f| f.granter.is_some());
        (at.may_resize || granter) && !(v.reserve && !at.may_commit)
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
        // (DSC4: the seals are looked at in the section that writes: WRITE refuses every write, GROW one that would move the content size up. The apply looks again, `write_range`)
        let (cap, content, off) = self.write_gate(id, off, len)?;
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
            && self.vmo(id).is_some_and(|v| {
                (v.has_pager() || v.fbits & super::FB_FILED != 0) && v.holder.range
            })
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
        if self.write_done(id, (content, off, n), (now, !at.view)) {
            at.raised = true;
        }
        at.restart(u64::MAX);
        Ok(Some((n, off)))
    }

    /// The end of a stream write, in the section that wrote its bytes: the length and the time move with them, and a parent's pages the gap covers are no longer shown. Whether the limit of a file whose growth a pager
    /// allows was raised by it (the server's own write). A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: off + n was checked against the user limit
    #[inline(never)]
    fn write_done(
        &mut self,
        id: u64,
        (content, off, n): (u64, u64, usize),
        (now, raise): (u64, bool),
    ) -> bool {
        let end = off + n as u64;
        let mut raised = false;
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            let first_whole = content.div_ceil(PAGE_SIZE);
            if off > content && v.parent.is_some() && v.inherit > first_whole {
                v.set_inherit(first_whole);
            }
            let content = v.content.max(end);
            v.move_content(content, now);
            // (STR20, item 8: the server's own write asks nobody: it raises the limit of a file whose growth a pager allows with it, as `vmo_set_content_size` does, ST4. STR26: a writer waiting for a grant holds nothing, so
            // the server's write is not kept out while one waits: the caller ends the waits the new limit covers (`FileAt::limit_raised`), as `vmo_set_content_size`'s caller does)
            if raise {
                if let Some(f) = v.file.as_deref_mut() {
                    if f.granter.is_some() {
                        let to = f.limit.max(content.next_multiple_of(PAGE_SIZE));
                        raised = to != f.limit;
                        f.limit = to;
                    }
                }
            }
        }
        raised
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
        // (STR18, item 11, OD445: a stream commits and charges a RESERVE VMO's pages only if it was made from a handle with COMMIT or when the file had a granter (`at.may_commit`: the grant gate ran before anything is
        // charged: the write is inside what the server allowed). Otherwise the write goes over the pages that are committed and `NotCommitted` (BAD_STATE, as `vmo_write` answers) ends it at the
        // first that is not: nothing is charged to the VMO's creator by a holder of WRITE alone, INVARIANTS V3)
        if !at.may_commit {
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
        self.read_gate(id)?;
        let content = self.file_content(id).ok_or(VmoError::Gone)?.0;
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
        let content = self.file_content(id).ok_or(VmoError::Gone)?.0;
        let n = (content.saturating_sub(off)).min(n as u64) as usize;
        at.n = usize::MAX;
        Ok(Some(n))
    }

    /// The limit of VMO `id`'s growth (`None`: the VMO is gone; `u64::MAX`: no pager allows its growth, which every VMO without a file record is).
    pub fn file_limit(&self, id: u64) -> Option<u64> {
        Some(self.vmo(id)?.file.as_deref().map_or(u64::MAX, |f| f.limit))
    }

    /// The pager that allows VMO `id`'s growth, the key its requests carry and its object (`None`: no pager is named). For a pager's VMO it is the VMO's own pager (STR4).
    pub fn granter_of(&self, id: u64) -> Option<(u64, u64, Option<crate::object::ObjId>)> {
        let v = self.vmo(id)?;
        let tag = if v.has_pager() {
            v.pager
        } else {
            v.file.as_deref()?.granter
        };
        tag.map(|t| (t.pager(), t.key, t.obj()))
    }

    /// Is a wait for the grant of page `page` of VMO `id` still needed (the look under the pager's `OBJ`, in the family's section, that makes a waiter's link and a grant's raise one event: no lost
    /// wake)? For an ordinary file VMO the limit is still at or below that page; for a pager's own VMO the page is neither dirty nor granted (STR4). A VMO that is gone, or names no pager,
    /// needs nothing.
    pub fn grant_still_needed(&self, id: u64, page: u64) -> bool {
        let Some(v) = self.vmo(id) else { return false };
        let Some(f) = v.file.as_deref() else {
            return false;
        };
        if v.has_pager() {
            return !v.committed.admits_dirty(page);
        }
        f.granter.is_some() && f.limit <= page.saturating_mul(PAGE_SIZE)
    }

    /// Name `pager` (its number, the object, and the key its requests carry) as the one that allows growth of the file VMO `id` (`pager_attach_grants`, STR2). The VMO must pass the write gate and be
    /// resizable; its limit becomes the content size rounded up to a page (every VMO has one, STR18). The file's record is made here if the VMO has none (`file_rec_ensure`: `node` is its hold node,
    /// made by the caller only if `has_file` said there was none). The room for the note of its going is made here (`NoMemory`, nothing changed, no record), as for a pager VMO's. `Granted` if a pager is
    /// named already.
    pub fn attach_grants(
        &mut self,
        id: u64,
        (pager, obj): (u64, crate::object::ObjId),
        (key, node): (u64, &mut crate::sched::Tid),
    ) -> Result<(), VmoError> {
        let (_, resizable) = self.file_check(id)?;
        let tag = PagerTag::new(pager, key, Some(obj)).ok_or(VmoError::OutOfRange)?;
        {
            let v = self.vmo(id).ok_or(VmoError::Gone)?;
            if v.file.as_deref().is_some_and(|f| f.granter.is_some()) {
                return Err(VmoError::Granted);
            }
            if !resizable {
                return Err(VmoError::NotResizable);
            }
        }
        self.reserve_gone(1).map_err(|_| VmoError::NoMemory)?;
        self.file_rec_ensure(id, node)?;
        self.pager_vmos = self.pager_vmos.saturating_add(1);
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            let content = v.content;
            if let Some(f) = v.file.as_deref_mut() {
                f.granter = Some(tag);
                f.limit = content.next_multiple_of(PAGE_SIZE);
            }
        }
        Ok(())
    }

    /// `pager_grant` of an ordinary file (one whose growth a pager allows, STR2): raise the limit of VMO `id`, whose granter is `pager`, to cover `[offset, offset + length)` (whole pages; a range already below
    /// the limit changes nothing). `NotSuppliable` (BAD_STATE) for an `offset` above the limit (a grant never covers a gap: the server took back what was there), `Granted` (ACCESS_DENIED) for a VMO another
    /// pager allows, `NotFile` for one no pager does. The limit before and after, so that the call answers the bytes granted, as a trapped file's grant does (STR18, item 10).
    pub fn grant_raise(
        &mut self,
        id: u64,
        pager: u64,
        offset: u64,
        length: u64,
    ) -> Result<(u64, u64), VmoError> {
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
        let old = f.limit;
        f.limit = f.limit.max(end);
        Ok((old, f.limit))
    }

    /// `pager_revoke` of an ordinary file (STR18, item 10): the range `[offset, offset + length)` must **reach the limit** (`OutOfRange`, INVALID_ARGS, otherwise: a limit has no hole), and the limit falls to
    /// `offset`, and no lower than the content size rounded up to a page, so the unused grant goes back; it never raises it, and never waits for a writer: a write in the section that follows sees the new limit.
    /// The limit before and after, so that the call answers the bytes taken back. Errors as [`Vmos::grant_raise`]'s.
    pub fn grant_revoke(
        &mut self,
        id: u64,
        pager: u64,
        (offset, length): (u64, u64),
    ) -> Result<(u64, u64), VmoError> {
        let mut v = Self::vmo_in(&mut self.slots, id).ok_or(VmoError::Gone)?;
        let floor = v.content.next_multiple_of(PAGE_SIZE);
        let f = v.file.as_deref_mut().ok_or(VmoError::NotFile)?;
        match f.granter {
            Some(t) if t.pager() == pager => {}
            Some(_) => return Err(VmoError::Granted),
            None => return Err(VmoError::NotFile),
        }
        let end = offset
            .checked_add(length)
            .filter(|&e| e <= abi::user::TOP)
            .ok_or(VmoError::OutOfRange)?;
        if end < f.limit {
            return Err(VmoError::OutOfRange);
        }
        let old = f.limit;
        f.limit = f.limit.min(offset.max(floor));
        Ok((old, f.limit))
    }

    /// `set_content_size_step`'s look at the seals (DSC4): a content size that goes down is `SHRINK`'s (and, for a file's VMO, whose cut drops pages, `WRITE`'s), one that goes up `GROW`'s and `WRITE`'s (it zeroes from the old end).
    #[inline(never)]
    fn content_seal_check(&self, id: u64, bytes: u64, pager: bool) -> Result<(), VmoError> {
        if let (Some(v), Some((old, _))) = (self.vmo(id), self.file_content(id)) {
            if bytes < old {
                Self::sealed_by(v, abi::vmo_seals::SHRINK)?;
                if pager {
                    Self::sealed_by(v, abi::vmo_seals::WRITE)?;
                }
            } else if bytes > old {
                Self::sealed_by(v, abi::vmo_seals::GROW)?;
                Self::sealed_by(v, abi::vmo_seals::WRITE)?;
            }
        }
        Ok(())
    }

    /// `write_prepare`'s gate: the file check, the content size, the offset (the end if none) and the seals (DSC4): `WRITE` refuses every write, `GROW` one that would move the content size up.
    #[inline(never)]
    fn write_gate(
        &self,
        id: u64,
        off: Option<u64>,
        len: usize,
    ) -> Result<(u64, u64, u64), VmoError> {
        let (cap, _) = self.file_check(id)?;
        let content = self.file_content(id).ok_or(VmoError::Gone)?.0;
        let off = off.unwrap_or(content);
        if let Some(v) = self.vmo(id) {
            Self::sealed_by(v, abi::vmo_seals::WRITE)?;
            if len > 0 && off.saturating_add(len as u64) > content {
                Self::sealed_by(v, abi::vmo_seals::GROW)?;
            }
        }
        Ok((cap, content, off))
    }

    /// The gate a stream's flags pass at its creation (`write`: the write gate, `file_check`; otherwise the read gate): nothing is made before it (STR18, review item 10).
    pub fn stream_gate(&self, id: u64, write: bool) -> Result<(), VmoError> {
        if write {
            self.file_check(id)?;
            // (DSC4: a stream that could write is not made over a VMO sealed against writes, as one is not made over a read-only child)
            self.vmo(id)
                .map_or(Ok(()), |v| Self::sealed_by(v, abi::vmo_seals::WRITE))
        } else {
            self.read_gate(id).map(|_| ())
        }
    }

    /// A new stream over VMO `id` (STR18, U5): its key. `flags` are `abi::stream`'s; the seek offset starts at `seek`; `node` is the seek hold's node in the donation graph (made by the caller before the section,
    /// [`crate::hold::HoldNodes::make`]; on an error it is the caller's to retire), and `rec_node` the node of the file's record, which the caller made only if [`Vmos::has_file`] said there was none: it is
    /// **taken** (0) if the record is made here ([`Vmos::file_rec_ensure`]), and the caller retires what is left. A stream with WRITE passes **the write gate** at its creation (`NotFile`: NOT_SUPPORTED for a
    /// VMO the transfer machinery cannot write, `ReadOnly`, `Device`); one with READ only passes the read gate (`Device` only). `NoMemory`: nothing made, and no record either.
    pub fn stream_new(
        &mut self,
        id: u64,
        (flags, seek): (u32, u64),
        (node, rec_node): (crate::sched::Tid, &mut crate::sched::Tid),
    ) -> Result<u64, VmoError> {
        self.stream_gate(id, flags & abi::stream::WRITE as u32 != 0)?;
        let rec = new_stream(flags, seek, node)?;
        let made = self.file_rec_ensure(id, rec_node)?;
        let mut v = Self::vmo_in(&mut self.slots, id).ok_or(VmoError::Gone)?;
        let Some(f) = v.file.as_deref_mut() else {
            return Err(VmoError::Gone);
        };
        let key = f.next_key;
        if f.streams.try_insert(key, rec).is_err() {
            drop(v);
            if made {
                self.file_rec_unmake(id, rec_node);
            }
            return Err(VmoError::NoMemory);
        }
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
            v.content.min(v.pages.saturating_mul(PAGE_SIZE)),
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
        let content = v.content.min(size);
        let f = v.file.as_deref_mut().ok_or(VmoError::Gone)?;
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

/// A file record whose pager is known to hold the file's first `held` bytes (STR16), built in the box's own room (the value is large: it is made once the room is had and not carried through the caller's frame, KT13).
#[inline(never)]
pub(super) fn new_file(
    held: u64,
    node: crate::sched::Tid,
) -> Result<crate::fbox::FBox<FileRec>, VmoError> {
    crate::fbox::FBox::try_new_with(move || FileRec {
        held,
        limit: u64::MAX,
        granter: None,
        writer_pays: false,
        append: crate::hold::HoldRec::new(node),
        streams: crate::fmap::FMap::default(),
        next_key: 1,
        server: None,
        outside: 0,
        exec_out: 0,
        write_out: 0,
        pending: false,
        asking: 0,
        idle_wanted: false,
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

    /// Whether VMO `id` can be claimed: `Some(true)` for a VMO with no maker (it has no file record yet, or has one with no maker), `Some(false)` with one, `None` for a VMO that is gone. A look, for the claimer's pre-check (STR15, STR18).
    pub fn file_claimable(&self, id: u64) -> Option<bool> {
        Some(
            self.vmo(id)?
                .file
                .as_deref()
                .is_none_or(|f| f.server.is_none()),
        )
    }

    /// The object of the file's maker, if one has claimed it (`None`: gone, no file, or no claim).
    pub fn file_server(&self, id: u64) -> Option<crate::object::ObjId> {
        self.vmo(id)?.file.as_deref()?.server
    }

    /// The object `obj` is the file's maker, if no object is yet: the holders outside it **read in the same section** (STR15). `Ok(None)` (nothing changed) for a VMO that is gone or has a maker. **The
    /// claim makes the file's record if the VMO has none** (STR18, [`Vmos::file_rec_ensure`] with `node`, which the caller made only if [`Vmos::has_file`] said there was none): `NoMemory` leaves
    /// the VMO as it was. Done under `obj`'s `OBJ`, which sets the flag in the object's body and settles its level from the count returned, in the same take (`ksys::stream::claim`).
    ///
    /// Negative control `fault-holders-claim-no-read` (`holders_loom` must fail with it) is in `holders::claim`, which raises the level from this count.
    pub fn file_claim(
        &mut self,
        id: u64,
        obj: crate::object::ObjId,
        node: &mut crate::sched::Tid,
    ) -> Result<Option<u32>, VmoError> {
        let Some(v) = self.vmo(id) else {
            return Ok(None);
        };
        if v.file.as_deref().is_some_and(|f| f.server.is_some()) {
            return Ok(None);
        }
        self.file_rec_ensure(id, node)?;
        let Some(mut v) = Self::vmo_in(&mut self.slots, id) else {
            return Ok(None);
        };
        let Some(f) = v.file.as_deref_mut() else {
            return Ok(None);
        };
        f.server = Some(obj);
        Ok(Some(f.outside))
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

    /// `child` is a private copy of a File (`file_copy`): its mappings were made through a File whatever the count says (STR24). Set once, in the hold that attaches it, never cleared.
    pub fn file_copy_mark(&mut self, child: u64) {
        if let Some(mut c) = Self::vmo_in(&mut self.slots, child) {
            c.fbits |= super::FB_COPY;
        }
    }

    /// Was VMO `id` made through a File (a private copy of one, or a SNAPSHOT of a copy or of a viewed region: `FB_COPY`)?
    pub fn is_file_copy(&self, id: u64) -> bool {
        self.vmo(id).is_some_and(|v| v.fbits & super::FB_COPY != 0)
    }

    /// A SNAPSHOT `child` of `source` was attached (T390): if `source` is counted in a file (a private copy made from a view, or a SNAPSHOT of one), the child shows the file's pages
    /// too, so it is counted in the same file with the same EXECUTE bit, in the hold that attaches it. No walk, no lock, no allocation: the copy names its file. A merge of the hidden
    /// node counts nothing and changes no count.
    pub(super) fn snapshot_outside(&mut self, child: u64, source: u64) {
        // (STR24: a SNAPSHOT of a copy of a File is a copy, counted or not)
        if self
            .vmo(source)
            .is_some_and(|v| v.fbits & super::FB_COPY != 0)
        {
            self.file_copy_mark(child);
        }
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
            if self.index_charged() && self.committed.leaf_count() as u64 >= self.leaf_floor.get() {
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

impl Vmos {
    /// Was VMO `id` made with `WRITER_PAYS` (STR21, the VMO topic's WRITER_PAYS)?
    pub fn is_writer_pays(&self, id: u64) -> bool {
        self.vmo(id)
            .is_some_and(|v| v.file.as_deref().is_some_and(|f| f.writer_pays))
    }

    /// Make file VMO `id` one whose writers pay (`pager_create_vmo` with `WRITER_PAYS`, in the call that made it, before any page exists): `false` if it is not a pager's VMO.
    pub fn set_writer_pays(&mut self, id: u64) -> bool {
        let Some(mut v) = Self::vmo_in(&mut self.slots, id) else {
            return false;
        };
        if !v.has_pager() {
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
        if !v.has_pager() {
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
        if !v.has_pager() {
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

    /// `pager_revoke` with the idle-only flag (T394, the pull rule): as [`Vmos::trap_revoke`], **unless a stream-write call of the file has asked for leave and not returned** (`asking`): then nothing is taken back, the file is
    /// marked (`idle_wanted`) and `Ok(None)` answers "busy". The check and the revoke are one section of the family's lock, so a call that has begun asking is never missed. `Ok(Some(pages))` as `trap_revoke`'s.
    pub fn trap_revoke_idle(
        &mut self,
        jobs: &mut dyn JobsAt,
        id: u64,
        pager: u64,
        (first, end): (u64, u64),
    ) -> Result<Option<u64>, VmoError> {
        {
            let mut v = Self::vmo_in(&mut self.slots, id).ok_or(VmoError::Gone)?;
            if !v.has_pager() {
                return Err(VmoError::NotFile);
            }
            if v.pager.is_none_or(|t| t.pager() != pager) {
                return Err(VmoError::Granted);
            }
            if let Some(f) = v.file.as_deref_mut() {
                if f.asking > 0 {
                    f.idle_wanted = true;
                    return Ok(None);
                }
            }
        }
        self.trap_revoke(jobs, id, pager, (first, end)).map(Some)
    }

    /// A stream-write call of file VMO `id` is about to ask its pager for leave: count it (T394). `false` when the VMO has no file record (nothing is counted, and `ask_end` is not owed).
    pub fn ask_begin(&mut self, id: u64) -> bool {
        let Some(mut v) = Self::vmo_in(&mut self.slots, id) else {
            return false;
        };
        match v.file.as_deref_mut() {
            Some(f) => {
                f.asking = f.asking.saturating_add(1);
                true
            }
            None => false,
        }
    }

    /// The call counted by [`Vmos::ask_begin`] returns, by any exit: uncount it. `true` when this brought the count to zero **and** an idle-only revoke was refused meanwhile: the caller owes the pager one
    /// notice ("look again"), and the mark is cleared. A VMO that is gone owes nothing.
    pub fn ask_end(&mut self, id: u64) -> bool {
        let Some(mut v) = Self::vmo_in(&mut self.slots, id) else {
            return false;
        };
        match v.file.as_deref_mut() {
            Some(f) => {
                f.asking = f.asking.saturating_sub(1);
                if f.asking == 0 && f.idle_wanted {
                    f.idle_wanted = false;
                    true
                } else {
                    false
                }
            }
            None => false,
        }
    }

    /// The notice [`Vmos::ask_end`] owed could not be written (a full channel, a dead pager): the mark is set again, so that the next call of the file to return owes it (T394).
    pub fn ask_rearm(&mut self, id: u64) {
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            if let Some(f) = v.file.as_deref_mut() {
                f.idle_wanted = true;
            }
        }
    }

    /// How many calls of file VMO `id` have asked for leave and not returned (T394; a leak check).
    pub fn asking_of(&self, id: u64) -> u32 {
        self.vmo(id)
            .and_then(|v| v.file.as_deref())
            .map_or(0, |f| f.asking)
    }

    /// The first page of `[first, end)` of VMO `id` that may not become dirty (a trapped VMO's: not dirty, not granted), `None` when every one may, or the VMO is not trapped.
    pub fn first_ungranted(&self, id: u64, first: u64, end: u64) -> Option<u64> {
        let v = self.vmo(id).filter(|v| v.has_pager())?;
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
