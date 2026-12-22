//! STR23 (OD446): a family with a **pager at its root**: private copies of a file a pager serves, SNAPSHOTs of those copies (what `fork` makes of a private file mapping), PRIVATE
//! children of them, in every order, under random operations on the file and on the members:
//!
//! * the server's writes (a page at a time, past the end too), cuts and growths of the content (the gap reads zeros), the pager's writeback and its supplies of pages nobody asked
//!   for, **the kernel's reclaim** of the file's clean pages (a decommit with the walk down from the file over every mapping below it, hidden nodes between), **swap-out** of pages of
//!   the members' own and of the **hidden nodes** a SNAPSHOT makes (a page out on swap keeps its entry, so a climb stops there and never asks the pager for a page the file never held);
//! * a member's writes through the kernel and through a mapping, loads, decommits, closes of handles and of regions, in any order.
//!
//! The reference keeps the same tree of nodes, hidden ones included, and the file as a vector of one tag per page (byte 0 of the page). **Each member reads its own writes as of the
//! snapshot, and the file's page as it is now elsewhere** (a page past the end of the file is refused, one a growth made is zeros); no translation of any space ever shows other
//! contents than the reference says; the ledger audits (`Vmos::totals` against a recount, the pages charged against the pages the VMOs are charged for); **the file's `outside` and
//! `exec_out` equal a recount of the members that still exist** (a copy is counted, and so is a SNAPSHOT of a counted copy: T390); the family's audit (`audit_families`) holds the
//! pager bit of every node to its parent's and finds no STR16 mark on a hidden node; at the end everything is given back.
//!
//! Mutation checks (run by hand, each fails this model: the bit named, the line, how it fails):
//! 1. the bit left off the hidden node (`place_hidden`'s `pager_above`): the audit says a node's pager bit does not follow its parent's.
//! 2. the SNAPSHOT's child left uncounted (`child_attach`'s `snapshot_outside`): `outside` is lower than the recount of what exists.
//! 3. a swapped entry in a hidden node taken as absent (`hop_entry`: `Entry::Swap` passes the climb): a read asks the pager for a page the file never held, or shows the file's page
//!    instead of the copy's own.
mod common;
use common::{FakeMem, Rng, SEEDS};
use kcore::aspace::{
    Access, AddressSpace, ChildMode, FaultError, FileAt, Put, VmoError, VmoRef, Vmos,
};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits, Resource};
use kcore::mapwalk::MapperWalk;
use kcore::pagetable::{PageTable, Perms, PhysMem};
use kcore::Mm;
use std::collections::{BTreeSet, HashMap};

const PAGE: u64 = 4096;
const BASE: u64 = 0xffff_ffd0_0000_0000;
/// The file's pages the model touches (the root is mapped this long).
const TOP: u64 = 12;
const POISON: u8 = 0xa5;

struct Node {
    /// the pages this node holds, by tag (byte 0); 0 is a page of zeros it owns
    own: HashMap<u64, u8>,
    /// (node, offset in the parent)
    parent: Option<(usize, u64)>,
    inherit: u64,
    pages: u64,
    /// the real VMO, for the members a program can reach; hidden nodes have none
    id: Option<u64>,
    /// a member that exists for the test: its handle is open or a region of it is still mapped
    alive: bool,
    open: bool,
    /// counted in the file's `outside` (a copy of the file, a SNAPSHOT of a counted copy), and with EXECUTE
    counted: Option<bool>,
}

struct Model {
    nodes: Vec<Node>,
    /// the file's pages by tag: its content size in pages is the length
    file: Vec<u8>,
}

impl Model {
    /// The tag of page `p` of node `n`; `None` for a page past the end of the file (the climb ends at the pager's node with nothing to show).
    fn read(&self, mut n: usize, mut p: u64) -> Option<u8> {
        loop {
            let node = &self.nodes[n];
            if let Some(v) = node.own.get(&p) {
                return Some(*v);
            }
            match node.parent {
                Some((up, off)) if p < node.inherit => {
                    n = up;
                    p += off;
                }
                Some(_) => return Some(0),
                None => return self.file.get(p as usize).copied(),
            }
        }
    }

    /// Does the node still exist in the kernel: a member whose handle is open or whose region is mapped, or one with something that exists below it?
    fn exists(&self, n: usize) -> bool {
        self.nodes[n].alive
            || (0..self.nodes.len())
                .any(|k| self.nodes[k].parent.is_some_and(|(p, _)| p == n) && self.exists(k))
    }
}

struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    job: JobId,
    spaces: Vec<AddressSpace>,
    pv: VmoRef,
    m: Model,
    /// The pager's disk: the bytes of each page it has ever written back. **Never truncated.**
    disk: HashMap<u64, Vec<u8>>,
    /// The pages the pager holds: written back since its last cut (a cut keeps those that start below the new end), and the pages of the file as it began.
    holds: BTreeSet<u64>,
    /// What went out to swap: the slot and the bytes.
    swapped: HashMap<u64, Vec<u8>>,
    next_slot: u64,
    /// The requests the pager was asked and the swap reads made.
    asked: u64,
    swaps_in: u64,
    /// The frames the machine began with.
    total: usize,
    /// The SNAPSHOTs of a copy made, and the reads and writes that found the page of a hidden node on swap.
    snapshots: u64,
}

impl W {
    fn new(seed: u64, rng: &mut Rng) -> W {
        let n0 = 3 + rng.below(6);
        W::with_pages(seed, n0)
    }

    /// A file of `n0` pages the pager holds, one tag each (`0x20 + page`), mapped by two spaces.
    fn with_pages(seed: u64, n0: u64) -> W {
        let mut mm = Mm {
            db: FrameDb::new(30000, 500),
            mem: FakeMem::default(),
        };
        let total = mm.db.free_count();
        let mut jobs = Jobs::new();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let mut vmos = Vmos::new();
        vmos.reserve_one().unwrap();
        let pv = vmos
            .create_pager_file_in(
                &mut jobs,
                job,
                (7, None),
                1,
                (n0 * PAGE, 1),
                vmos.host_uids(1),
                0,
            )
            .unwrap();
        let spaces: Vec<AddressSpace> = (0..2u64)
            .map(|i| {
                let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
                a.set_owner_fresh(10 + i);
                a
            })
            .collect();
        let file: Vec<u8> = (0..n0).map(|p| 0x20 + p as u8).collect();
        let mut disk = HashMap::new();
        for (p, t) in file.iter().enumerate() {
            disk.insert(p as u64, vec![*t; PAGE as usize]);
        }
        let mut w = W {
            mm,
            vmos,
            jobs,
            job,
            spaces,
            pv,
            m: Model {
                nodes: vec![],
                file,
            },
            disk,
            holds: (0..n0).collect(),
            swapped: HashMap::new(),
            next_slot: 100 + seed,
            asked: 0,
            swaps_in: 0,
            total,
            snapshots: 0,
        };
        let vr = w.vmos.vr(w.pv.id);
        for s in w.spaces.iter_mut() {
            s.map_region(&mut w.vmos, BASE, 16, vr, 0, Perms::RW)
                .unwrap();
        }
        w.m.nodes.push(Node {
            own: HashMap::new(),
            parent: None,
            inherit: 0,
            pages: 16,
            id: Some(w.pv.id),
            alive: true,
            open: true,
            counted: None,
        });
        w
    }

    fn va(&self, node: usize, page: u64) -> u64 {
        BASE + node as u64 * 0x10_0000 + page * PAGE
    }

    fn pager_bytes(&self, p: u64) -> Vec<u8> {
        self.disk
            .get(&p)
            .cloned()
            .unwrap_or_else(|| vec![POISON; PAGE as usize])
    }

    /// Supply page `p` with `bytes` from a source VMO of its own. Returns whether the pager's page was taken.
    fn supply_bytes(&mut self, p: u64, bytes: &[u8]) -> bool {
        self.vmos.reserve_one().unwrap();
        let src = self.vmos.create(&mut self.jobs, 1).id;
        self.vmos
            .write(&mut self.mm, &mut self.jobs, src, 0, bytes)
            .unwrap();
        let before = self.vmos.committed_pages(self.pv.id).unwrap();
        let r = self
            .vmos
            .supply(&mut self.mm, &mut self.jobs, self.pv.id, p, 1, src, 0);
        assert_eq!(r, Ok(1));
        let taken = self.vmos.committed_pages(self.pv.id).unwrap() > before;
        let _ = self.vmos.release(&mut self.mm, &mut self.jobs, src);
        taken
    }

    /// Answer the need the last refusal posted: the pager's (every page of the run that is still absent is supplied from the disk, and **every page it is asked for is a page it holds**),
    /// or a page out on swap (it comes back in a frame, with its bytes).
    fn serve(&mut self) {
        let need = self.vmos.take_need().expect("a refusal posts its need");
        if need.vmo != self.pv {
            let slot = self
                .vmos
                .swap_still_needed(need)
                .expect("a swap need names the slot the page is out at");
            let bytes = self.swapped.remove(&slot).expect("the slot's bytes");
            let pfn = self.mm.db.alloc().unwrap();
            self.mm.mem.write_bytes(pfn << 12, &bytes);
            assert_eq!(
                self.vmos.swap_in_page(need.vmo.id, need.page, pfn),
                Some(slot)
            );
            self.swaps_in += 1;
            return;
        }
        let end = self.vmos.file_end_pages(self.pv.id).unwrap();
        assert!(
            need.page < end,
            "a page at or past the end of the file is never asked for"
        );
        self.asked += 1;
        for p in need.page..need.page + u64::from(need.pages) {
            if self.vmos.page_state(self.pv.id, p).is_some() {
                continue;
            }
            assert!(
                self.holds.contains(&p),
                "the kernel asked for page {p}, which the pager does not hold (holds {:?})",
                self.holds
            );
            let bytes = self.pager_bytes(p);
            assert!(
                self.supply_bytes(p, &bytes),
                "a page the pager holds is taken"
            );
        }
    }

    /// What the kernel does after every call and fault (each logger's sync).
    fn sync(&mut self) {
        common::sync_every_copy(self.spaces.iter_mut(), &mut self.mm, &mut self.vmos);
    }

    /// The walk down from `id` over every mapping below it (the node's own and every node under it, hidden ones between): the pages `first .. first + n` leave every space
    /// (`ksys` does this before a reclaim, a cut, a swap-out and a decommit).
    fn unmap_down(&mut self, id: u64, first: u64, n: u64) {
        let mut walk = MapperWalk::new(&self.vmos, id, first, n);
        while let Some(v) = walk.next_visit(&self.vmos) {
            let (f, c) = v.span();
            if let Some(s) = self.spaces.iter_mut().find(|s| s.owner() == v.owner) {
                s.unmap_vmo_pages(&mut self.mm, v.node, f, c);
            }
        }
    }

    /// A call that may need the pager or the swap: served and made again.
    fn retry<T>(
        &mut self,
        mut f: impl FnMut(&mut W) -> Result<T, VmoError>,
    ) -> Result<T, VmoError> {
        for _ in 0..200 {
            match f(self) {
                Err(VmoError::NeedPager) => self.serve(),
                r => return r,
            }
        }
        panic!("a call that was served 200 times");
    }

    /// A touch of page `page` of node `n` in space `si`, as a thread's access: use the translation if it allows the access, else fault (a need is served) and retry.
    fn access(&mut self, si: usize, n: usize, page: u64, access: Access) -> u64 {
        let va = self.va(n, page);
        for _ in 0..40 {
            if let Some(t) = self.spaces[si].table().translate(&self.mm, va) {
                let ok = match access {
                    Access::Write => t.perms.write,
                    _ => t.perms.read,
                };
                if ok {
                    return t.pfn;
                }
            }
            match self.spaces[si].handle_fault(
                &mut self.mm,
                &mut self.vmos,
                &mut self.jobs,
                va,
                access,
            ) {
                Ok(_) => {}
                Err(FaultError::NeedPager(_)) => self.serve(),
                Err(e) => panic!("the fault at node {n} page {page}: {e:?}"),
            }
            self.sync();
        }
        panic!("the access never resolved");
    }

    fn add_member(&mut self, node: Node) -> usize {
        let (pages, id) = (node.pages, node.id.unwrap());
        self.m.nodes.push(node);
        let n = self.m.nodes.len() - 1;
        let vr = self.vmos.vr(id);
        let va = self.va_of(n);
        for s in self.spaces.iter_mut() {
            s.map_region(&mut self.vmos, va, pages, vr, 0, Perms::RW)
                .unwrap();
        }
        n
    }

    fn va_of(&self, n: usize) -> u64 {
        BASE + n as u64 * 0x10_0000
    }

    /// A child of `source`, made as the kernel makes it (a SNAPSHOT's walk and fence after the attach).
    fn child(
        &mut self,
        source: u64,
        (off, len): (u64, u64),
        mode: ChildMode,
    ) -> Result<u64, VmoError> {
        self.vmos.reserve_n(2).unwrap();
        let c = self.vmos.child_prepare(
            &mut self.jobs,
            source,
            off,
            len,
            self.job,
            mode,
            self.vmos.host_uids(2),
        )?;
        if mode == ChildMode::Snapshot {
            self.vmos
                .child_stage(&mut self.mm, &mut self.jobs, (c.id, source), (off, len));
            self.vmos
                .child_settle(&mut self.mm, &mut self.jobs, (c.id, source), (off, len));
        }
        self.vmos
            .child_attach(&mut self.jobs, c.id, source, off, len, mode);
        if mode == ChildMode::Snapshot {
            self.vmos.snapshot_fence(source, c.id);
            for s in self.spaces.iter_mut() {
                s.write_protect_vmo(&mut self.mm, self.vmos.vr(source));
            }
            let (sr, cr) = (self.vmos.vr(source), self.vmos.vr(c.id));
            self.vmos
                .snapshot_unfence(&mut self.mm, &mut self.jobs, sr, cr);
        }
        Ok(c.id)
    }

    /// A private copy of `len` pages of the file from page `off` (`file_copy`): counted in the file, with EXECUTE or not. The member's index.
    fn copy(&mut self, (off, len): (u64, u64), exec: bool) -> usize {
        let c = self
            .child(self.pv.id, (off, len), ChildMode::Private)
            .unwrap_or_else(|e| panic!("a private copy: {e:?}"));
        assert!(self.vmos.child_outside(c, self.pv.id, exec));
        self.add_member(Node {
            own: HashMap::new(),
            parent: Some((0, off)),
            inherit: len,
            pages: len,
            id: Some(c),
            alive: true,
            open: true,
            counted: Some(exec),
        })
    }

    /// A SNAPSHOT of `len` pages of member `i` from page `off` (what `fork` makes of a region): the pages the member has written are fixed for both, the rest follows the file.
    /// The new member's index.
    fn snapshot(&mut self, i: usize, (off, len): (u64, u64)) -> usize {
        let id = self.m.nodes[i].id.unwrap();
        let pages = self.m.nodes[i].pages;
        let c = self
            .child(id, (off, len), ChildMode::Snapshot)
            .unwrap_or_else(|e| panic!("a SNAPSHOT of member {i}: {e:?}"));
        self.snapshots += 1;
        // (the hidden node takes the member's pages and its place; the member and the child hang under it)
        let h = self.m.nodes.len();
        let own = std::mem::take(&mut self.m.nodes[i].own);
        let (old_parent, inherit) = (self.m.nodes[i].parent, self.m.nodes[i].inherit);
        let counted = self.m.nodes[i].counted;
        self.m.nodes.push(Node {
            own,
            parent: old_parent,
            inherit,
            pages,
            id: None,
            alive: false,
            open: false,
            counted: None,
        });
        self.m.nodes[i].parent = Some((h, 0));
        self.m.nodes[i].inherit = pages;
        self.add_member(Node {
            own: HashMap::new(),
            parent: Some((h, off)),
            inherit: len,
            pages: len,
            id: Some(c),
            alive: true,
            open: true,
            counted,
        })
    }

    /// The server writes a page of the file whole (`tag` in every byte): the length grows to it, and the gap before it reads zeros.
    fn server_write(&mut self, p: u64, tag: u8) {
        let data = vec![tag; PAGE as usize];
        let mut at = FileAt::NEW;
        loop {
            match self.vmos.file_write_step(
                &mut self.mm,
                &mut self.jobs,
                self.pv.id,
                Put {
                    off: Some(p * PAGE),
                    data: &data,
                    now: 5,
                    more: 0,
                },
                &mut at,
            ) {
                Ok(Some(x)) => {
                    assert_eq!(x, (PAGE as usize, p * PAGE));
                    break;
                }
                Ok(None) => {}
                Err(VmoError::NeedPager) => self.serve(),
                Err(e) => panic!("a server write: {e:?}"),
            }
        }
        if self.m.file.len() <= p as usize {
            self.m.file.resize(p as usize + 1, 0);
        }
        self.m.file[p as usize] = tag;
        self.sync();
    }

    /// `vmo_set_content_size` of the server to `pages` pages: the sections, the walk down from the file over what a cut drops, and the drop. The pager's disk is not touched.
    fn set_content(&mut self, pages: u64) {
        let old = self.vmos.file_content(self.pv.id).unwrap().0;
        let bytes = pages * PAGE;
        let mut at = FileAt::NEW;
        while !self
            .vmos
            .set_content_size_step(&mut self.mm, &mut self.jobs, self.pv.id, bytes, 6, &mut at)
            .unwrap_or_else(|e| panic!("set_content_size {bytes}: {e:?}"))
        {}
        if let Some((first, end)) = at.cut_range() {
            self.unmap_down(self.pv.id, first, end - first);
            self.vmos
                .file_cut_run(&mut self.mm, &mut self.jobs, self.pv.id)
                .unwrap();
        }
        if bytes < old {
            self.holds.retain(|&p| p * PAGE < bytes);
        }
        self.m.file.resize(pages as usize, 0);
        self.sync();
    }

    /// The pager's writeback: the dirty runs are listed; of each run, now and then, none; else begun, the frames copied to the disk, and ended whole or page by page in any order.
    fn writeback(&mut self, rng: &mut Rng) {
        let end = self.vmos.file_end_pages(self.pv.id).unwrap();
        let mut out = [(0u64, 0u64); 64];
        let (n, _) = self
            .vmos
            .dirty_query(self.pv.id, 0, end.max(1), &mut out)
            .unwrap();
        for &(first, count) in out.iter().take(n) {
            if rng.chance(25) {
                continue;
            }
            self.vmos.writeback_begin(self.pv.id, first, count).unwrap();
            self.spaces.iter_mut().for_each(|a| {
                a.write_protect_vmo_range(&mut self.mm, self.pv, first, count);
            });
            for p in first..first + count {
                let mut page = vec![0u8; PAGE as usize];
                self.vmos
                    .read(&mut self.mm, self.pv.id, p * PAGE, &mut page)
                    .unwrap();
                self.disk.insert(p, page);
                self.holds.insert(p);
            }
            if rng.chance(50) {
                self.vmos
                    .writeback_done(&mut self.jobs, self.pv.id, first, count)
                    .unwrap();
            } else {
                for p in first..first + count {
                    self.vmos
                        .writeback_done(&mut self.jobs, self.pv.id, p, 1)
                        .unwrap();
                }
            }
        }
        self.sync();
    }

    /// The kernel's reclaim of pages of the file, or the server's decommit: the walk down, then the drop of the clean ones (a dirty page is kept: BAD_STATE).
    fn reclaim(&mut self, p: u64, n: u64) {
        self.unmap_down(self.pv.id, p, n);
        let _ = self
            .vmos
            .decommit(&mut self.mm, &mut self.jobs, self.pv.id, p, n);
        self.sync();
    }

    /// Every VMO a swap-out can take pages of: the members' and the hidden nodes above them (not the pager's).
    fn swap_targets(&self) -> Vec<u64> {
        let mut out = vec![];
        for n in self.m.nodes.iter().skip(1) {
            if let Some(mut id) = n.id.filter(|_| n.alive) {
                out.push(id);
                while let Some(p) = self.vmos.parent_of(id) {
                    if !self.vmos.is_hidden(p) {
                        break;
                    }
                    out.push(p);
                    id = p;
                }
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// One page of VMO `id` goes out to swap, if it has a frame of its own that can: the walk down first, then the entry becomes the slot and the frame is freed.
    fn swap_out(&mut self, id: u64, p: u64) -> bool {
        if self.vmos.own_frame(id, p).is_none() {
            return false;
        }
        self.unmap_down(id, p, 1);
        let slot = self.next_slot;
        let mm = &self.mm;
        let Some(pfn) = self
            .vmos
            .swap_out_page(id, p, slot, &|f| mm.db.is_pinned(f))
        else {
            return false;
        };
        self.next_slot += 1;
        let mut bytes = vec![0u8; PAGE as usize];
        self.mm.mem.read_bytes(pfn << 12, &mut bytes);
        self.swapped.insert(slot, bytes);
        self.mm.db.dec(pfn).unwrap();
        self.sync();
        true
    }

    fn release_member(&mut self, i: usize) {
        let id = self.m.nodes[i].id.unwrap();
        for si in 0..self.spaces.len() {
            let base = self.va_of(i);
            self.spaces[si]
                .unmap_region(&mut self.mm, &mut self.vmos, &mut self.jobs, base)
                .unwrap();
        }
        if self.m.nodes[i].open {
            self.vmos.release(&mut self.mm, &mut self.jobs, id).unwrap();
        }
        self.sync();
        self.m.nodes[i].alive = false;
        self.m.nodes[i].open = false;
    }

    /// A member's page read through the kernel: what the reference says, or the refusal for a page past the end of the file.
    fn read_member(&mut self, i: usize, p: u64, ctx: &str) {
        let id = self.m.nodes[i].id.unwrap();
        let want = self.m.read(i, p);
        let mut b = [0u8; 1];
        let r = self.retry(|w| w.vmos.read(&mut w.mm, id, p * PAGE, &mut b));
        match want {
            Some(v) => {
                assert_eq!(r, Ok(()), "{ctx}: member {i} page {p} through the VMO");
                assert_eq!(b[0], v, "{ctx}: member {i} page {p} through the VMO");
            }
            None => assert_eq!(
                r,
                Err(VmoError::OutOfRange),
                "{ctx}: member {i} page {p}: past the end of the file"
            ),
        }
        self.sync();
    }

    /// The views, the translations and the books after a step.
    fn check(&mut self, ctx: &str, full: bool) {
        // every translation shows what the reference says, and a writable one is the member's own page
        let mut members = vec![];
        for (i, n) in self.m.nodes.iter().enumerate().skip(1) {
            if n.alive {
                members.push(i);
            }
        }
        for &i in &members {
            let id = self.m.nodes[i].id.unwrap();
            for p in 0..self.m.nodes[i].pages {
                for si in 0..self.spaces.len() {
                    let Some(t) = self.spaces[si].table().translate(&self.mm, self.va(i, p)) else {
                        continue;
                    };
                    let mut f = [0u8; 1];
                    self.mm.mem.read_bytes(t.pfn << 12, &mut f);
                    assert_eq!(
                        Some(f[0]),
                        self.m.read(i, p),
                        "{ctx}: space {si} member {i} page {p}: a translation shows other contents (stale)"
                    );
                    if t.perms.write {
                        assert_eq!(
                            self.vmos.frame_info(id, p),
                            Some((t.pfn, true)),
                            "{ctx}: space {si} member {i} page {p}: writable, but the member does not own the frame"
                        );
                    }
                }
            }
        }
        // the members read as the reference says (all of them now and then: a read supplies what it needs, so a sample keeps the pages out)
        let pick: Vec<(usize, u64)> = if full {
            members
                .iter()
                .flat_map(|&i| (0..self.m.nodes[i].pages).map(move |p| (i, p)))
                .collect()
        } else {
            vec![]
        };
        for (i, p) in pick {
            self.read_member(i, p, ctx);
        }
        // the file reads as the model's
        if full {
            let n = self.m.file.len() as u64;
            for p in 0..n {
                let mut b = [0u8; 1];
                let r = self.retry(|w| w.vmos.read(&mut w.mm, w.pv.id, p * PAGE, &mut b));
                assert_eq!(r, Ok(()), "{ctx}: the file's page {p}");
                assert_eq!(b[0], self.m.file[p as usize], "{ctx}: the file's page {p}");
            }
            self.sync();
        }
        assert_eq!(
            self.vmos.file_content(self.pv.id).unwrap().0,
            self.m.file.len() as u64 * PAGE,
            "{ctx}: the length"
        );
        // the file's holders outside its maker: a recount of the copies and SNAPSHOTs that still exist
        let (mut out, mut exec) = (0u32, 0u32);
        for (i, n) in self.m.nodes.iter().enumerate().skip(1) {
            if let Some(e) = n.counted {
                if self.m.exists(i) {
                    out += 1;
                    exec += u32::from(e);
                }
            }
        }
        assert_eq!(
            self.vmos.file_counts(self.pv.id),
            Some((out, exec, 0)),
            "{ctx}: the file's outside and exec_out equal a recount of the copies that exist"
        );
        // the ledger: every page charged once, the frames held never past it, the totals a recount
        assert_eq!(
            self.jobs.usage(self.job).unwrap().get(Resource::Pages),
            self.vmos.charged_pages(),
            "{ctx}: the job pays for exactly what the VMOs are charged"
        );
        self.vmos
            .audit_families(true)
            .unwrap_or_else(|e| panic!("{ctx}: {e}"));
        assert_eq!(
            self.vmos.totals(),
            self.vmos.recount(),
            "{ctx}: the running totals"
        );
        assert_eq!(
            self.vmos.recount(),
            self.vmos.recount_by_walks(),
            "{ctx}: the recount's one walk"
        );
    }
}

fn run(seed: u64) -> (u64, u64, u64) {
    let mut rng = Rng::new(0x57_0023 + seed);
    let mut w = W::new(seed, &mut rng);
    for step in 0..260 {
        let ctx = format!("seed {seed} step {step}");
        let alive: Vec<usize> = (1..w.m.nodes.len())
            .filter(|&i| w.m.nodes[i].alive)
            .collect();
        let pick = |rng: &mut Rng| alive[rng.below(alive.len() as u64) as usize];
        let op = rng.below(26);
        match op {
            0 | 1 => {
                let p = rng.below(TOP);
                let tag = 1 + rng.below(250) as u8;
                w.server_write(p, tag);
            }
            2 | 3 if !alive.is_empty() => {
                // a write through the kernel (`vmo_write`), one byte at the page's start
                let i = pick(&mut rng);
                let id = w.m.nodes[i].id.unwrap();
                let p = rng.below(w.m.nodes[i].pages);
                let v = 1 + rng.below(250) as u8;
                let r = w.retry(|w| w.vmos.write(&mut w.mm, &mut w.jobs, id, p * PAGE, &[v]));
                assert_eq!(r, Ok(()), "{ctx}: member {i} page {p}: write");
                w.sync();
                w.m.nodes[i].own.insert(p, v);
            }
            4 | 5 if !alive.is_empty() => {
                // a store through a mapping, of a page that the file shows (or the member holds)
                let i = pick(&mut rng);
                let p = rng.below(w.m.nodes[i].pages);
                if w.m.read(i, p).is_some() {
                    let si = rng.below(2) as usize;
                    let v = 1 + rng.below(250) as u8;
                    let pfn = w.access(si, i, p, Access::Write);
                    w.mm.mem.write_bytes(pfn << 12, &[v]);
                    w.m.nodes[i].own.insert(p, v);
                }
            }
            6 | 7 if !alive.is_empty() => {
                // a load through a mapping
                let i = pick(&mut rng);
                let p = rng.below(w.m.nodes[i].pages);
                if let Some(want) = w.m.read(i, p) {
                    let si = rng.below(2) as usize;
                    let pfn = w.access(si, i, p, Access::Read);
                    let mut b = [0u8; 1];
                    w.mm.mem.read_bytes(pfn << 12, &mut b);
                    assert_eq!(b[0], want, "{ctx}: a load of member {i} page {p}");
                }
            }
            8 | 9 if !alive.is_empty() => {
                // a read through the kernel
                let i = pick(&mut rng);
                let p = rng.below(w.m.nodes[i].pages);
                w.read_member(i, p, &ctx);
            }
            10 | 11 if !w.m.file.is_empty() && w.m.nodes.len() < 40 => {
                // a private copy of the file (`file_copy`): counted in the file, with EXECUTE or not
                let len = 1 + rng.below(w.m.file.len() as u64);
                let off = rng.below(w.m.file.len() as u64 - len + 1);
                let exec = rng.chance(30);
                w.copy((off, len), exec);
            }
            12..=14 if !alive.is_empty() && w.m.nodes.len() < 40 => {
                // a SNAPSHOT of a member (what `fork` makes of a region): the pages the member has written are fixed for both, the rest follows the file
                let i = pick(&mut rng);
                let pages = w.m.nodes[i].pages;
                let (off, len) = if rng.chance(70) {
                    (0, pages)
                } else {
                    let off = rng.below(pages);
                    (off, 1 + rng.below(pages - off))
                };
                w.snapshot(i, (off, len));
            }
            15 if !alive.is_empty() && w.m.nodes.len() < 40 => {
                // a PRIVATE child of a member: it keeps the member alive, and follows it
                let i = pick(&mut rng);
                let id = w.m.nodes[i].id.unwrap();
                let pages = w.m.nodes[i].pages;
                let off = rng.below(pages);
                let len = 1 + rng.below(pages - off);
                let c = w
                    .child(id, (off, len), ChildMode::Private)
                    .unwrap_or_else(|e| panic!("{ctx}: a private child of member {i}: {e:?}"));
                w.add_member(Node {
                    own: HashMap::new(),
                    parent: Some((i, off)),
                    inherit: len,
                    pages: len,
                    id: Some(c),
                    alive: true,
                    open: true,
                    counted: None,
                });
            }
            16 | 17 if !w.m.file.is_empty() => {
                // the kernel's reclaim, or a decommit of the server's, of some of the file's pages
                let end = w.m.file.len() as u64;
                let p = rng.below(end);
                let n = 1 + rng.below((end - p).min(3));
                w.reclaim(p, n);
            }
            18 => w.writeback(&mut rng),
            19 => {
                // a cut or a growth of the file, on a page (the gap and the tail read zeros)
                let k = rng.below(TOP + 1);
                w.set_content(k);
            }
            20 | 21 => {
                // a page of a member's own, or of a hidden node, goes out to swap
                let targets = w.swap_targets();
                if !targets.is_empty() {
                    let id = targets[rng.below(targets.len() as u64) as usize];
                    let p = rng.below(TOP);
                    w.swap_out(id, p);
                }
            }
            22 => {
                // the pager supplies a page nobody asked for, with what its store has: a page it does not hold is not taken
                let p = rng.below(TOP + 1);
                let bytes = w.pager_bytes(p);
                let present = w.vmos.page_state(w.pv.id, p).is_some();
                let taken = w.supply_bytes(p, &bytes);
                let end = w.vmos.file_end_pages(w.pv.id).unwrap();
                assert!(
                    !taken || (!present && p < end && w.holds.contains(&p)),
                    "{ctx}: a supply of page {p} the pager does not hold was taken"
                );
            }
            23 if !alive.is_empty() => {
                // a decommit of a range of a member: it reads zeros inside what it inherits, and what it held is gone
                let i = pick(&mut rng);
                let id = w.m.nodes[i].id.unwrap();
                let pages = w.m.nodes[i].pages;
                let first = rng.below(pages);
                let n = 1 + rng.below(pages - first);
                w.unmap_down(id, first, n);
                w.sync();
                let r = w.vmos.decommit(&mut w.mm, &mut w.jobs, id, first, n);
                assert!(r.is_ok(), "{ctx}: decommit {r:?}");
                for p in first..first + n {
                    let inside = w.m.nodes[i].parent.is_some() && p < w.m.nodes[i].inherit;
                    if inside {
                        w.m.nodes[i].own.insert(p, 0);
                    } else {
                        w.m.nodes[i].own.remove(&p);
                    }
                }
                w.sync();
            }
            24 if !alive.is_empty() => {
                // the handle closes while the regions stay, or a member goes away whole
                let i = pick(&mut rng);
                if rng.chance(40) && w.m.nodes[i].open {
                    let id = w.m.nodes[i].id.unwrap();
                    w.vmos.release(&mut w.mm, &mut w.jobs, id).unwrap();
                    w.m.nodes[i].open = false;
                } else {
                    w.release_member(i);
                }
            }
            25 if !alive.is_empty() => {
                // refused operations change nothing: a SNAPSHOT of the pager's own VMO
                let before = w.vmos.count();
                w.vmos.reserve_n(2).unwrap();
                assert_eq!(
                    w.vmos.child_prepare(
                        &mut w.jobs,
                        w.pv.id,
                        0,
                        1,
                        w.job,
                        ChildMode::Snapshot,
                        w.vmos.host_uids(2)
                    ),
                    Err(VmoError::NotCopyable),
                    "{ctx}: a SNAPSHOT of a pager's VMO is refused"
                );
                assert_eq!(w.vmos.count(), before, "{ctx}: nothing was made");
            }
            _ => {}
        }
        w.check(&ctx, step % 13 == 12);
    }
    // everything is read once more, then given back
    w.check(&format!("seed {seed} end"), true);
    let (asked, swaps, snaps) = (w.asked, w.swaps_in, w.snapshots);
    for i in 1..w.m.nodes.len() {
        if w.m.nodes[i].alive {
            w.release_member(i);
        }
    }
    w.sync();
    // (a page still out on swap goes back with its VMO: its slot is the swap area's)
    assert_eq!(
        w.vmos.file_counts(w.pv.id),
        Some((0, 0, 0)),
        "seed {seed}: nothing outside holds the file at the end"
    );
    for s in w.spaces.iter_mut() {
        s.unmap_region(&mut w.mm, &mut w.vmos, &mut w.jobs, BASE)
            .unwrap();
    }
    let _ = w.vmos.release(&mut w.mm, &mut w.jobs, w.pv.id);
    let W {
        mut mm,
        mut vmos,
        mut jobs,
        spaces,
        job,
        total,
        ..
    } = w;
    for s in spaces {
        s.destroy(&mut mm, &mut vmos, &mut jobs);
    }
    assert_eq!(
        vmos.count(),
        0,
        "seed {seed}: no VMO left, hidden nodes included"
    );
    assert_eq!(
        jobs.usage(job).unwrap().get(Resource::Pages),
        0,
        "seed {seed}: every charge came back"
    );
    assert_eq!(mm.db.free_count(), total, "seed {seed}: no frame left");
    (asked, swaps, snaps)
}

#[test]
fn a_family_under_a_pager_reads_as_the_reference_and_keeps_its_books() {
    let (mut asked, mut swaps, mut snaps) = (0, 0, 0);
    for seed in 0..SEEDS {
        let (a, s, n) = run(seed);
        asked += a;
        swaps += s;
        snaps += n;
    }
    eprintln!("{asked} requests of the pager, {swaps} swap-ins, {snaps} SNAPSHOTs of copies");
    assert!(snaps >= 500, "the SNAPSHOTs of copies are reached: {snaps}");
    assert!(asked >= 200, "the pager was asked: {asked}");
    assert!(swaps >= 50, "pages came back from swap: {swaps}");
}

/// The links above VMO `id`: itself to the root of its chain.
fn depth(w: &W, id: u64) -> usize {
    let (mut n, mut at) = (0, id);
    while let Some(p) = w.vmos.parent_of(at) {
        n += 1;
        at = p;
    }
    n
}

/// **The swap-climb trap** (STR23): a page of the hidden node a SNAPSHOT puts over a copy goes out to swap. The climb of a read through the copy or the SNAPSHOT's child stops at the entry
/// (the slot) and asks the swap for it, whatever the file has for that page: it never goes on to ask the pager for a page the file never held, and never shows the file's page in place of
/// the copy's own. Mutation: a climb that passes a swapped entry of a hidden node fails this at the first read.
#[test]
fn a_swapped_page_of_a_hidden_node_stops_the_climb_and_is_never_the_pagers() {
    let mut w = W::with_pages(1, 3);
    let c = w.copy((0, 3), false);
    let cid = w.m.nodes[c].id.unwrap();
    // (the copy's own page 1: the file's has 0x21)
    w.retry(|w| w.vmos.write(&mut w.mm, &mut w.jobs, cid, PAGE, &[0x77]))
        .unwrap();
    w.asked = 0;
    w.m.nodes[c].own.insert(1, 0x77);
    let n = w.snapshot(c, (0, 3));
    let nid = w.m.nodes[n].id.unwrap();
    let hidden = w.vmos.parent_of(cid).expect("the copy hangs under a node");
    assert!(w.vmos.is_hidden(hidden));
    assert_eq!(w.vmos.parent_of(nid), Some(hidden));
    assert!(w.swap_out(hidden, 1), "the hidden node's page goes out");
    for id in [cid, nid] {
        let mut b = [0u8];
        assert_eq!(
            w.vmos.read(&mut w.mm, id, PAGE, &mut b),
            Err(VmoError::NeedPager)
        );
        let need = w.vmos.take_need().expect("a need was posted");
        assert_eq!(
            need.vmo.id, hidden,
            "the swap is asked for the page, not the pager (the file's page 1 is 0x21)"
        );
        assert_ne!(need.vmo, w.pv);
        assert!(w.vmos.swap_still_needed(need).is_some());
    }
    assert_eq!(w.asked, 0, "the pager was asked for nothing");
    // (the same by a fault, a store and a read of the other page: the swapped page is the copy's, the others the file's)
    let pfn = w.access(0, c, 1, Access::Read);
    let mut b = [0u8];
    w.mm.mem.read_bytes(pfn << 12, &mut b);
    assert_eq!(b[0], 0x77);
    assert_eq!(w.swaps_in, 1);
    assert_eq!(w.asked, 0, "the pager was asked for nothing");
    w.read_member(n, 1, "after the swap-in");
    w.read_member(n, 0, "the file's page");
    w.check("swap", true);
}

/// **No layer is added by a later `fork`** (STR23, the shallow plan): a hundred SNAPSHOTs of one private copy of a file, the copy written between them, leave the copy and every child at most
/// two links deep (the copy or the child, the node over them, and then the file: the node's parent). A shallow plan that excluded a node with a pager above it makes a node for each: the
/// chain is a hundred deep. Mutation: `copy_window` refusing `pager_above` again fails it.
#[test]
fn a_hundred_snapshots_of_a_copy_do_not_deepen_the_chain() {
    let mut w = W::with_pages(2, 4);
    let c = w.copy((0, 4), false);
    let cid = w.m.nodes[c].id.unwrap();
    let mut kids = vec![];
    for i in 0..100u64 {
        // (the copy writes a page now and then: its own pages are what a shallow SNAPSHOT copies)
        if i % 3 == 0 {
            let v = 1 + (i % 200) as u8;
            let p = i % 4;
            w.vmos
                .write(&mut w.mm, &mut w.jobs, cid, p * PAGE, &[v])
                .map(|_| ())
                .or_else(|e| match e {
                    VmoError::NeedPager => {
                        w.serve();
                        w.vmos.write(&mut w.mm, &mut w.jobs, cid, p * PAGE, &[v])
                    }
                    e => Err(e),
                })
                .unwrap();
            w.m.nodes[c].own.insert(p, v);
        }
        kids.push(w.snapshot(c, (0, 4)));
        assert!(
            depth(&w, cid) <= 2,
            "SNAPSHOT {i}: the copy is {} links deep",
            depth(&w, cid)
        );
        let k = kids[i as usize];
        assert!(
            depth(&w, w.m.nodes[k].id.unwrap()) <= 2,
            "SNAPSHOT {i}: the child"
        );
        w.sync();
    }
    w.check("a hundred", true);
    // (and each child reads as the copy did when it was made: the model's own pages are the check)
    for &k in kids.iter().step_by(7) {
        w.release_member(k);
    }
    w.check("fewer", true);
}

/// **A cut under a copy and its SNAPSHOT** (STR23): the file is cut to nothing and grown again. Each member keeps the pages it has written; the pages it has not are the file's, which the cut
/// took (a read is refused past the end of the file, and after the growth reads zeros): the pager is asked for none of them and the stale bytes of its disk never show.
#[test]
fn a_cut_under_a_copy_and_its_snapshot() {
    let mut w = W::with_pages(3, 4);
    let c = w.copy((0, 4), false);
    let cid = w.m.nodes[c].id.unwrap();
    w.retry(|w| w.vmos.write(&mut w.mm, &mut w.jobs, cid, 0, &[0x55]))
        .unwrap();
    w.m.nodes[c].own.insert(0, 0x55);
    let n = w.snapshot(c, (0, 4));
    // (a touch of every page by both, mapped: the file's pages 1 to 3 are in the translations)
    for m in [c, n] {
        for p in 0..4 {
            w.access(0, m, p, Access::Read);
        }
    }
    w.set_content(0);
    w.check("cut", true);
    for m in [c, n] {
        assert_eq!(w.m.read(m, 0), Some(0x55));
        assert_eq!(w.m.read(m, 1), None, "past the end of the file");
        assert!(
            w.spaces[0].table().translate(&w.mm, w.va(m, 1)).is_none(),
            "the cut took the translation of page 1 from the member {m}"
        );
    }
    w.set_content(4);
    // (zeros, whatever the pager's store still holds: nothing is asked of it)
    let asked = w.asked;
    w.check("regrown", true);
    assert_eq!(
        w.asked, asked,
        "the pager was asked for a page it does not hold"
    );
    for m in [c, n] {
        assert_eq!(w.m.read(m, 2), Some(0));
    }
}
