//! MM8: families of VMOs (SNAPSHOT and PRIVATE children) against a reference, through the kernel's own paths: `Vmos::read` and `write`, and
//! two address spaces whose regions map every member, driven the way hardware drives them (access, fault if there is no translation or it
//! does not allow the access, retry). The reference keeps the same tree of nodes, hidden ones included, but its lookup is a few lines over
//! plain vectors, so what is checked is the kernel's page handling: moving pages into the hidden node, copying on write, merging a hidden
//! node into its last child, giving pages back and resizing members, the charge of every frame, and above all that **no translation ever
//! shows other contents than the reference says** (COW1: a stale read-only translation of a page that was copied, or the shared zero frame
//! of a page a parent has since written) and that **no translation of an inherited page is writable** (a write must fault and copy).
//! After every step the family's shape is audited (`Vmos::audit_families`: a hidden node has two or more children, no chain is deeper than
//! the limit). At the end everything is released and no frame, VMO or charge is left.
mod common;
use common::{FakeMem, Rng};
use kcore::aspace::{Access, AddressSpace, ChildMode, VmoError, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits, Resource};
use kcore::pagetable::{PageTable, Perms, PhysMem};
use kcore::Mm;

const PAGE: u64 = 4096;
const BASE: u64 = 0xffff_ffd0_0000_0000;

struct Node {
    own: Vec<Option<u8>>,
    /// (node, offset in the parent)
    parent: Option<(usize, u64)>,
    /// pages `0 .. inherit` not held here are looked up in the parent
    inherit: u64,
    job: usize,
    /// the real VMO, for the members a program can reach; hidden nodes have none
    id: Option<u64>,
    /// a member that exists for the test: its handle is open or a region of it is still mapped
    alive: bool,
    /// its handle (the creator's reference) has not been closed yet
    open: bool,
    resizable: bool,
}

struct Model {
    nodes: Vec<Node>,
}

impl Model {
    fn read(&self, mut n: usize, mut p: u64) -> u8 {
        loop {
            let node = &self.nodes[n];
            if let Some(Some(v)) = node.own.get(p as usize) {
                return *v;
            }
            match node.parent {
                Some((up, off)) if p < node.inherit => {
                    n = up;
                    p += off;
                }
                _ => return 0,
            }
        }
    }

    /// Does the node still exist in the kernel: a member whose handle is open, or one with something that exists below it?
    fn exists(&self, n: usize) -> bool {
        self.nodes[n].alive
            || (0..self.nodes.len())
                .any(|k| self.nodes[k].parent.is_some_and(|(p, _)| p == n) && self.exists(k))
    }
}

struct World {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    job_ids: Vec<JobId>,
    spaces: Vec<AddressSpace>,
    m: Model,
    total: usize,
    /// How many SNAPSHOTs gave their child frames to copy the source's pages into (the shallow plan, VID5, with pages to copy).
    copies_made: usize,
}

impl World {
    fn usage(&self, j: usize) -> u64 {
        self.jobs
            .usage(self.job_ids[j])
            .unwrap()
            .get(Resource::Pages)
    }

    fn va(&self, node: usize, page: u64) -> u64 {
        BASE + node as u64 * 0x10_0000 + page * PAGE
    }

    /// A member: a new real VMO is mapped by both spaces.
    fn add_member(&mut self, node: Node) -> usize {
        let pages = node.own.len() as u64;
        let id = node.id.unwrap();
        self.m.nodes.push(node);
        let n = self.m.nodes.len() - 1;
        let vr_idx = self.vmos.vr(id);
        for s in self.spaces.iter_mut() {
            s.map_region(
                &mut self.vmos,
                BASE + n as u64 * 0x10_0000,
                pages,
                vr_idx,
                0,
                Perms::RW,
            )
            .unwrap();
        }
        n
    }

    fn child(
        &mut self,
        source: u64,
        off: u64,
        len: u64,
        job: usize,
        mode: ChildMode,
    ) -> Result<u64, VmoError> {
        self.vmos.reserve_n(2).unwrap();
        let c = self.vmos.child_prepare(
            &mut self.jobs,
            source,
            off,
            len,
            self.job_ids[job],
            mode,
            self.vmos.host_uids(2),
        )?;
        if mode == ChildMode::Snapshot {
            // (VID5: the kernel stages the frames of a shallow SNAPSHOT's copies after the prepare, and keeps them at the attach if the plan holds)
            self.vmos
                .child_stage(&mut self.mm, &mut self.jobs, (c.id, source), (off, len));
            self.vmos
                .child_settle(&mut self.mm, &mut self.jobs, (c.id, source), (off, len));
        }
        let staged =
            mode == ChildMode::Snapshot && self.vmos.committed_pages(c.id).is_some_and(|n| n > 0);
        self.vmos
            .child_attach(&mut self.jobs, c.id, source, off, len, mode);
        // (a SNAPSHOT that kept frames staged for copies: the shallow plan with pages to copy)
        self.copies_made += usize::from(staged);
        // (the kernel write-protects the source's mappings after a SNAPSHOT, a space at a time, with the fence up: `ksys::walks`; the copies of a shallow SNAPSHOT are
        // made by the fence's end)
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

    /// What the kernel does after every call and fault (each logger's sync, `ksys::copy_sync`; here every entry at once).
    fn sync(&mut self) {
        common::sync_every_copy(self.spaces.iter_mut(), &mut self.mm, &mut self.vmos);
    }

    /// Access `page` of node `n` in space `si` like hardware: use the translation if it allows the access, else fault and retry.
    fn access(&mut self, si: usize, n: usize, page: u64, access: Access) -> u64 {
        let va = self.va(n, page);
        for _ in 0..4 {
            if let Some(t) = self.spaces[si].table().translate(&self.mm, va) {
                let ok = match access {
                    Access::Write => t.perms.write,
                    _ => t.perms.read,
                };
                if ok {
                    return t.pfn;
                }
            }
            self.spaces[si]
                .handle_fault(&mut self.mm, &mut self.vmos, &mut self.jobs, va, access)
                .unwrap();
            // (the kernel runs `cow_sync` before the thread continues)
            self.sync();
        }
        panic!("the access never resolved");
    }

    /// Unmap `first .. first + n` of the member's VMO and of everything below it, in every space (`ksys` does this before a decommit).
    fn unmap_below(&mut self, id: u64, first: u64, n: u64) {
        let (spaces, mm) = (&mut self.spaces, &mut self.mm);
        for (d, base) in self.vmos.subtree_nodes(id) {
            if let Some(f) = first.checked_sub(base).or((first + n > base).then_some(0)) {
                let k = (first + n).saturating_sub(base).saturating_sub(f);
                for s in spaces.iter_mut() {
                    s.unmap_vmo_pages(mm, self.vmos.vr(d), f, k);
                }
            }
        }
    }

    fn check(&mut self, ctx: &str) {
        let members: Vec<usize> = (0..self.m.nodes.len())
            .filter(|&i| self.m.nodes[i].alive && self.m.nodes[i].id.is_some())
            .collect();
        for &i in &members {
            let id = self.m.nodes[i].id.unwrap();
            for p in 0..self.m.nodes[i].own.len() as u64 {
                let mut b = [0u8; 1];
                self.vmos.read(&mut self.mm, id, p * PAGE, &mut b).unwrap();
                assert_eq!(
                    b[0],
                    self.m.read(i, p),
                    "{ctx}: member {i} page {p} through the VMO"
                );
                // every translation shows what the reference says, and a writable one is the member's own page
                for (si, s) in self.spaces.iter().enumerate() {
                    if let Some(t) = s.table().translate(&self.mm, self.va(i, p)) {
                        let mut f = [0u8; 1];
                        self.mm.mem.read_bytes(t.pfn << 12, &mut f);
                        assert_eq!(
                            f[0],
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
        }
        // every page is charged once, whole, when its VMO is made (OD192): the pages the jobs are charged for are the charges of the VMOs, and the frames
        // the VMOs hold (hidden nodes too) never pass them: a touch finds its frame with nothing more charged
        assert_eq!(
            self.usage(0) + self.usage(1),
            self.vmos.charged_pages(),
            "{ctx}: every page is charged to exactly one job"
        );
        assert!(
            self.vmos.frames_held() <= self.vmos.charged_pages(),
            "{ctx}: frames held {} pass the pages charged {}",
            self.vmos.frames_held(),
            self.vmos.charged_pages()
        );
        self.vmos
            .audit_families(true)
            .unwrap_or_else(|e| panic!("{ctx}: {e}"));
        // T305 B: the running totals a section's end publishes are what a walk of every slot counts
        assert_eq!(
            self.vmos.totals(),
            self.vmos.recount(),
            "{ctx}: the running totals"
        );
        // (the one-walk recount a debug kernel runs at a section's end is the three walks of their own)
        assert_eq!(
            self.vmos.recount(),
            self.vmos.recount_by_walks(),
            "{ctx}: the recount's one walk"
        );
    }
}

#[test]
fn families_agree_with_the_reference_through_every_path_and_no_translation_goes_stale() {
    // (VID5: the SNAPSHOTs of the run that gave their child copies of the source's own pages: the step is reached)
    let mut copies = 0;
    for seed in 1..=400u64 {
        let mut rng = Rng::new(seed);
        let mut mm = Mm {
            db: FrameDb::new(20000, 500),
            mem: FakeMem::default(),
        };
        let total = mm.db.free_count();
        let jobs = Jobs::new();
        // (job 1 has a page limit, so that its address spaces prepay from it)
        let mut limited = Limits::UNLIMITED;
        limited.pages = 100_000;
        let job_ids: Vec<JobId> = vec![
            jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap(),
            jobs.create(JobId::ROOT, limited).unwrap(),
        ];
        let spaces: Vec<AddressSpace> = (0..2)
            .map(|_| AddressSpace::new(PageTable::new(&mut mm).unwrap()))
            .collect();
        let mut w = World {
            mm,
            vmos: Vmos::new(),
            jobs,
            job_ids,
            spaces,
            m: Model { nodes: vec![] },
            total,
            copies_made: 0,
        };
        for j in 0..2 {
            let pages = 2 + rng.below(6);
            let id = w
                .vmos
                .create_in(&mut w.jobs, pages, w.job_ids[j], w.vmos.host_uids(1))
                .unwrap();
            w.vmos.set_resizable(id.id);
            w.add_member(Node {
                own: vec![None; pages as usize],
                parent: None,
                inherit: 0,
                job: j,
                id: Some(id.id),
                alive: true,
                open: true,
                resizable: true,
            });
        }
        for step in 0..300 {
            let ctx = format!("seed {seed} step {step}");
            let alive: Vec<usize> = (0..w.m.nodes.len())
                .filter(|&i| w.m.nodes[i].alive && w.m.nodes[i].id.is_some())
                .collect();
            if alive.is_empty() {
                break;
            }
            let pick = |rng: &mut Rng| {
                if rng.below(3) == 0 {
                    *alive.last().unwrap()
                } else {
                    alive[rng.below(alive.len() as u64) as usize]
                }
            };
            let op = rng.below(18);
            if std::env::var("FAMTRACE").is_ok() {
                eprintln!("{ctx}: op {op} alive {alive:?}");
            }
            match op {
                0 if rng.below(2) == 0 => {
                    // T307 B (V2): a write of several pages through the kernel while the machine has only a few frames left: it is done whole or
                    // refused (NO_MEMORY) with nothing changed, the frames, the charges and every page (the check below reads them all)
                    let i = pick(&mut rng);
                    let id = w.m.nodes[i].id.unwrap();
                    let len = w.m.nodes[i].own.len() as u64;
                    let p = rng.below(len);
                    let n = 1 + rng.below(len - p);
                    let v = 1 + rng.below(250) as u8;
                    let mut held = vec![];
                    let free = rng.below(3) as usize;
                    while w.mm.db.free_count() > free {
                        held.push(w.mm.db.alloc().unwrap());
                    }
                    let before = (w.mm.db.free_count(), w.usage(0), w.usage(1));
                    let data = vec![v; (n * PAGE) as usize];
                    match w.vmos.write(&mut w.mm, &mut w.jobs, id, p * PAGE, &data) {
                        Ok(()) => {
                            for q in p..p + n {
                                w.m.nodes[i].own[q as usize] = Some(v);
                            }
                        }
                        Err(VmoError::NoMemory) => assert_eq!(
                            (w.mm.db.free_count(), w.usage(0), w.usage(1)),
                            before,
                            "{ctx}: a refused write changed the frames or a charge"
                        ),
                        Err(e) => panic!("{ctx}: write {e:?}"),
                    }
                    for pfn in held {
                        w.mm.db.dec(pfn).unwrap();
                    }
                    w.sync();
                }
                0 | 1 => {
                    // a write through the kernel (`vmo_write`): charged to the member's job at once
                    let i = pick(&mut rng);
                    let id = w.m.nodes[i].id.unwrap();
                    let p = rng.below(w.m.nodes[i].own.len() as u64);
                    let v = 1 + rng.below(250) as u8;
                    let job = w.m.nodes[i].job;
                    let before = [w.usage(0), w.usage(1)];
                    w.vmos
                        .write(&mut w.mm, &mut w.jobs, id, p * PAGE, &[v])
                        .unwrap();
                    w.sync();
                    w.m.nodes[i].own[p as usize] = Some(v);
                    // (the exact amount is not predicted: a page the reference sees as inherited may be the member's own by now, a merge moved the
                    // hidden node's pages into it; the sum over all frames is checked after every step)
                    let after = [w.usage(0), w.usage(1)];
                    // (a write charges nothing: every page was paid for when its VMO was made (OD192); a frame a hidden node held may be given back)
                    assert!(
                        after[0] <= before[0] && after[1] <= before[1],
                        "{ctx}: a write charged a job: {before:?} -> {after:?}"
                    );
                    let _ = job;
                }
                2 | 3 => {
                    // a store through a mapping
                    let i = pick(&mut rng);
                    let si = rng.below(2) as usize;
                    let p = rng.below(w.m.nodes[i].own.len() as u64);
                    let v = 1 + rng.below(250) as u8;
                    let pfn = w.access(si, i, p, Access::Write);
                    if std::env::var("FAMTRACE").is_ok() {
                        eprintln!(
                            "  store member {i} page {p} space {si} frame {pfn} chain {:?}",
                            {
                                let mut v = vec![];
                                let mut n = i;
                                let mut pg = p;
                                loop {
                                    let nd = &w.m.nodes[n];
                                    v.push((
                                        n,
                                        nd.id.is_none(),
                                        nd.alive,
                                        pg,
                                        nd.own.get(pg as usize).cloned(),
                                        nd.inherit,
                                    ));
                                    match nd.parent {
                                        Some((u, o)) => {
                                            n = u;
                                            pg += o;
                                        }
                                        None => break,
                                    }
                                }
                                v
                            }
                        );
                    }
                    w.mm.mem.write_bytes(pfn << 12, &[v]);
                    w.m.nodes[i].own[p as usize] = Some(v);
                }
                4 | 5 => {
                    // a load through a mapping
                    let i = pick(&mut rng);
                    let si = rng.below(2) as usize;
                    let p = rng.below(w.m.nodes[i].own.len() as u64);
                    let pfn = w.access(si, i, p, Access::Read);
                    let mut b = [0u8; 1];
                    w.mm.mem.read_bytes(pfn << 12, &mut b);
                    assert_eq!(b[0], w.m.read(i, p), "{ctx}: a load of member {i} page {p}");
                    // (a first touch of a page of a VMO that inherits nothing commits a zero page; in one that inherits, nothing is committed)
                    if w.m.nodes[i].parent.is_none() && w.m.nodes[i].own[p as usize].is_none() {
                        w.m.nodes[i].own[p as usize] = Some(0);
                    }
                }
                6 => {
                    // a SNAPSHOT child, same job
                    let i = pick(&mut rng);
                    let id = w.m.nodes[i].id.unwrap();
                    let pages = w.m.nodes[i].own.len() as u64;
                    let off = rng.below(pages);
                    let len = 1 + rng.below(pages - off);
                    let job = w.m.nodes[i].job;
                    let r = w.child(id, off, len, job, ChildMode::Snapshot);
                    // the reference mirrors the structure: the same reuse rule (VID4: there is no limit on the longest chain)
                    let src = &w.m.nodes[i];
                    // (VID5: a source with at most `SHALLOW_COPY_PAGES` pages of its own inside the window gives the child copies of them and makes no hidden node,
                    // whatever it holds outside the window; with none at all that is the reuse of its hidden parent)
                    let window = &src.own[off as usize..(off + len) as usize];
                    let copies: Vec<Option<u8>> = window.to_vec();
                    let reuse = src.parent.is_some_and(|(h, _)| w.m.nodes[h].id.is_none())
                        && off + len <= src.inherit
                        && copies.iter().filter(|e| e.is_some()).count() <= 16;
                    {
                        let child = r.unwrap();
                        let (hn, old_parent) = if reuse {
                            let (h, o) = w.m.nodes[i].parent.unwrap();
                            (h, o)
                        } else {
                            let h = w.m.nodes.len();
                            let own = std::mem::replace(
                                &mut w.m.nodes[i].own,
                                vec![None; pages as usize],
                            );
                            let old_parent = w.m.nodes[i].parent;
                            let inherit = w.m.nodes[i].inherit;
                            w.m.nodes.push(Node {
                                own,
                                parent: old_parent,
                                inherit,
                                job,
                                id: None,
                                alive: false, // (a hidden node exists while something below it does)
                                open: false,
                                resizable: false,
                            });
                            w.m.nodes[i].parent = Some((h, 0));
                            w.m.nodes[i].inherit = pages;
                            (h, 0)
                        };
                        w.add_member(Node {
                            own: if reuse {
                                copies
                            } else {
                                vec![None; len as usize]
                            },
                            parent: Some((hn, old_parent + off)),
                            inherit: len,
                            job,
                            id: Some(child),
                            alive: true,
                            open: true,
                            resizable: false,
                        });
                    }
                }
                7 => {
                    // a PRIVATE child, any job
                    let i = pick(&mut rng);
                    let id = w.m.nodes[i].id.unwrap();
                    let pages = w.m.nodes[i].own.len() as u64;
                    let off = rng.below(pages);
                    let len = 1 + rng.below(pages - off);
                    let job = rng.below(2) as usize;
                    let r = w.child(id, off, len, job, ChildMode::Private);
                    {
                        let child = r.unwrap();
                        w.add_member(Node {
                            own: vec![None; len as usize],
                            parent: Some((i, off)),
                            inherit: len,
                            job,
                            id: Some(child),
                            alive: true,
                            open: true,
                            resizable: false,
                        });
                    }
                }
                8 => {
                    // decommit a range of a member: it reads zeros afterwards, in the member and in everything that sees it
                    let i = pick(&mut rng);
                    let id = w.m.nodes[i].id.unwrap();
                    let pages = w.m.nodes[i].own.len() as u64;
                    let first = rng.below(pages);
                    let n = 1 + rng.below(pages - first);
                    w.unmap_below(id, first, n);
                    w.sync();
                    w.vmos
                        .decommit(&mut w.mm, &mut w.jobs, id, first, n)
                        .unwrap();
                    for p in first..first + n {
                        // inside the window a member inherits, the page becomes an explicit hole: zeros, whatever its parent shows now or later
                        let inside = w.m.nodes[i].parent.is_some() && p < w.m.nodes[i].inherit;
                        w.m.nodes[i].own[p as usize] = inside.then_some(0);
                    }
                }
                9 => {
                    // resize a resizable member
                    let i = pick(&mut rng);
                    if !w.m.nodes[i].resizable {
                        continue;
                    }
                    let id = w.m.nodes[i].id.unwrap();
                    let size = w.m.nodes[i].own.len() as u64;
                    let new = 1 + rng.below(8);
                    let has_children = (0..w.m.nodes.len())
                        .any(|k| w.m.nodes[k].parent.is_some_and(|(p, _)| p == i) && w.m.exists(k));
                    assert_eq!(w.vmos.has_children(id), has_children, "{ctx}");
                    if new < size {
                        w.unmap_below(id, new, size - new);
                        w.sync();
                    }
                    let r = w.vmos.set_size(&mut w.mm, &mut w.jobs, id, new);
                    // (T326: a VMO with children may grow, a child's window being fixed when it was made; it may not shrink)
                    if has_children && new < size {
                        assert_eq!(r, Err(VmoError::HasChildren), "{ctx}");
                    } else {
                        r.unwrap();
                        let n = &mut w.m.nodes[i];
                        n.own.resize(new as usize, None);
                        n.inherit = n.inherit.min(new);
                        // (the regions keep their length: a touch past the end is refused, so the check below reads only what is there)
                    }
                    // the regions of this member are as long as they were made: keep the reference's pages and the regions in step by
                    // remapping the member (nothing is lost: the new region maps the same VMO)
                    for si in 0..2 {
                        let base = w.va(i, 0);
                        w.spaces[si]
                            .unmap_region(&mut w.mm, &mut w.vmos, &mut w.jobs, base)
                            .unwrap();
                        let pages = w.m.nodes[i].own.len() as u64;
                        let vr_id = w.vmos.vr(id);
                        w.spaces[si]
                            .map_region(&mut w.vmos, base, pages, vr_id, 0, Perms::RW)
                            .unwrap();
                    }
                    w.sync();
                }
                10 => {
                    // protect a member's region read-only and back (what an allocator or a loader does): no inherited page becomes writable
                    let i = pick(&mut rng);
                    let si = rng.below(2) as usize;
                    let pages = w.m.nodes[i].own.len() as u64;
                    let base = w.va(i, 0);
                    for perms in [Perms::R, Perms::RW] {
                        let r = w.spaces[si].protect_range(
                            &mut w.mm,
                            &mut w.vmos,
                            &mut w.jobs,
                            base,
                            pages * PAGE,
                            perms,
                        );
                        assert!(r.is_ok(), "{ctx}: {r:?}");
                    }
                }
                11 => {
                    // refused operations change nothing
                    let i = pick(&mut rng);
                    let id = w.m.nodes[i].id.unwrap();
                    let job = w.m.nodes[i].job;
                    let pages = w.m.nodes[i].own.len() as u64;
                    w.vmos.reserve_n(2).unwrap();
                    assert_eq!(
                        w.vmos.child_prepare(
                            &mut w.jobs,
                            id,
                            0,
                            1,
                            w.job_ids[1 - job],
                            ChildMode::Snapshot,
                            w.vmos.host_uids(2)
                        ),
                        Err(VmoError::JobMismatch),
                        "{ctx}: a SNAPSHOT child is charged to the source's job"
                    );
                    assert_eq!(
                        w.vmos.child_prepare(
                            &mut w.jobs,
                            id,
                            pages,
                            1,
                            w.job_ids[job],
                            ChildMode::Private,
                            w.vmos.host_uids(2)
                        ),
                        Err(VmoError::OutOfRange)
                    );
                    // a prepared child that is not attached (the handle had no room) leaves the source as it was
                    let before = w.vmos.count();
                    let c = w
                        .vmos
                        .child_prepare(
                            &mut w.jobs,
                            id,
                            0,
                            1,
                            w.job_ids[job],
                            ChildMode::Snapshot,
                            w.vmos.host_uids(2),
                        )
                        .unwrap();
                    assert!(!w.vmos.has_parent(c.id));
                    w.vmos.release(&mut w.mm, &mut w.jobs, c.id).unwrap();
                    assert_eq!(w.vmos.count(), before, "{ctx}: nothing was made");
                }
                12 => {
                    // `vmo_commit` of a range: every page of it is the member's own afterwards (copied, or a zero page)
                    let i = pick(&mut rng);
                    let id = w.m.nodes[i].id.unwrap();
                    let pages = w.m.nodes[i].own.len() as u64;
                    let first = rng.below(pages);
                    let n = 1 + rng.below(pages - first);
                    let seen: Vec<u8> = (first..first + n).map(|p| w.m.read(i, p)).collect();
                    w.vmos.commit(&mut w.mm, &mut w.jobs, id, first, n).unwrap();
                    w.sync();
                    for (k, p) in (first..first + n).enumerate() {
                        if w.m.nodes[i].own[p as usize].is_none() {
                            w.m.nodes[i].own[p as usize] = Some(seen[k]);
                        }
                    }
                }
                13 => {
                    // the handle closes while the regions stay: the VMO lives on through them
                    let i = pick(&mut rng);
                    if w.m.nodes[i].open {
                        let id = w.m.nodes[i].id.unwrap();
                        w.vmos.release(&mut w.mm, &mut w.jobs, id).unwrap();
                        w.m.nodes[i].open = false;
                    }
                }
                16 | 17 => {
                    // T315 (OD235 (2)): a PRIVATE | WRITABLE child of a read-only source: a read-only child `r` of a member (charged nothing, and
                    // closed at once: a pure link in the chain, which is what an `O_RDONLY` file's VMO is), and a writable child `x` of `r`
                    // (charged its whole size). Its writes copy into it and never reach `r` or the member (COW1, COW2); the reference sees `x`
                    // as a PRIVATE child of the member
                    let i = pick(&mut rng);
                    let id = w.m.nodes[i].id.unwrap();
                    let pages = w.m.nodes[i].own.len() as u64;
                    let off = rng.below(pages);
                    let len = 1 + rng.below(pages - off);
                    let job = rng.below(2) as usize;
                    let before = [w.usage(0), w.usage(1)];
                    w.vmos.reserve_n(2).unwrap();
                    let r = w
                        .vmos
                        .child_prepare_as(
                            &mut w.jobs,
                            id,
                            off,
                            len,
                            w.job_ids[job],
                            ChildMode::Private,
                            false,
                            w.vmos.host_uids(2),
                        )
                        .unwrap();
                    w.vmos
                        .child_attach(&mut w.jobs, r.id, id, off, len, ChildMode::Private);
                    assert_eq!(
                        [w.usage(0), w.usage(1)],
                        before,
                        "{ctx}: a read-only child is charged nothing for its size"
                    );
                    w.vmos.reserve_n(2).unwrap();
                    let x = w
                        .vmos
                        .child_prepare_as(
                            &mut w.jobs,
                            r.id,
                            0,
                            len,
                            w.job_ids[job],
                            ChildMode::Private,
                            true,
                            w.vmos.host_uids(2),
                        )
                        .unwrap();
                    w.vmos
                        .child_attach(&mut w.jobs, x.id, r.id, 0, len, ChildMode::Private);
                    let mut gone = before;
                    gone[job] += len;
                    assert_eq!(
                        [w.usage(0), w.usage(1)],
                        gone,
                        "{ctx}: the writable child is charged its whole size"
                    );
                    // (the read-only child lives on through its child, as an image file's VMO does once its handle is closed)
                    w.vmos.release(&mut w.mm, &mut w.jobs, r.id).unwrap();
                    let rn = w.m.nodes.len();
                    w.m.nodes.push(Node {
                        own: vec![None; len as usize],
                        parent: Some((i, off)),
                        inherit: len,
                        job,
                        id: Some(r.id),
                        alive: false,
                        open: false,
                        resizable: false,
                    });
                    w.add_member(Node {
                        own: vec![None; len as usize],
                        parent: Some((rn, 0)),
                        inherit: len,
                        job,
                        id: Some(x.id),
                        alive: true,
                        open: true,
                        resizable: false,
                    });
                }
                _ => {
                    // a member goes away: its regions, then its handle
                    if alive.len() > 2 {
                        let i = pick(&mut rng);
                        let id = w.m.nodes[i].id.unwrap();
                        for si in 0..2 {
                            let base = w.va(i, 0);
                            w.spaces[si]
                                .unmap_region(&mut w.mm, &mut w.vmos, &mut w.jobs, base)
                                .unwrap();
                        }
                        if w.m.nodes[i].open {
                            w.vmos.release(&mut w.mm, &mut w.jobs, id).unwrap();
                        }
                        w.sync();
                        w.m.nodes[i].alive = false;
                        w.m.nodes[i].open = false;
                    }
                }
            }
            w.check(&ctx);
        }
        // everything back
        for i in 0..w.m.nodes.len() {
            if w.m.nodes[i].alive {
                if let Some(id) = w.m.nodes[i].id {
                    for si in 0..2 {
                        let base = w.va(i, 0);
                        w.spaces[si]
                            .unmap_region(&mut w.mm, &mut w.vmos, &mut w.jobs, base)
                            .unwrap();
                    }
                    if w.m.nodes[i].open {
                        w.vmos.release(&mut w.mm, &mut w.jobs, id).unwrap();
                    }
                }
            }
        }
        copies += w.copies_made;
        let World {
            mut mm,
            mut vmos,
            mut jobs,
            spaces,
            total,
            job_ids,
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
            mm.db.free_count(),
            total,
            "seed {seed}: no frame left, the zero frame included"
        );
        for j in job_ids {
            assert_eq!(
                jobs.usage(j).unwrap().get(Resource::Pages),
                0,
                "seed {seed}"
            );
        }
        mm.db.audit().unwrap();
    }
    assert!(
        copies >= 400,
        "the shallow SNAPSHOT's copies were made {copies} times in the run: the plan is not reached"
    );
    eprintln!("{copies} SNAPSHOTs copied the source's own pages");
}

/// VID4: a chain of children has no depth limit (the climb that reads through it is sliced, `chain_slices.rs`), a SNAPSHOT of its root is not refused, and every read
/// finds the root's byte.
#[test]
fn a_chain_of_children_has_no_depth_limit() {
    let mut mm = Mm {
        db: FrameDb::new(400, 100),
        mem: FakeMem::default(),
    };
    let free_before = mm.db.free_count();
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut cur = vmos
        .create_in(&mut jobs, 2, job, vmos.host_uids(1))
        .unwrap();
    vmos.write(&mut mm, &mut jobs, cur.id, 0, &[7]).unwrap();
    let mut made = vec![cur];
    for _ in 0..300 {
        vmos.reserve_n(2).unwrap();
        let c = vmos
            .child_prepare(
                &mut jobs,
                cur.id,
                0,
                2,
                job,
                ChildMode::Private,
                vmos.host_uids(2),
            )
            .unwrap();
        vmos.child_attach(&mut jobs, c.id, cur.id, 0, 2, ChildMode::Private);
        cur = c;
        made.push(c);
    }
    let mut b = [0u8; 1];
    vmos.read(&mut mm, cur.id, 0, &mut b).unwrap();
    assert_eq!(b[0], 7);
    // a SNAPSHOT of the root pushes every leaf one level down: it is not refused, and the leaf still reads 7
    vmos.reserve_n(2).unwrap();
    let snap = vmos
        .child_prepare(
            &mut jobs,
            made[0].id,
            0,
            2,
            job,
            ChildMode::Snapshot,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, snap.id, made[0].id, 0, 2, ChildMode::Snapshot);
    vmos.read(&mut mm, cur.id, 0, &mut b).unwrap();
    assert_eq!(b[0], 7);
    vmos.release(&mut mm, &mut jobs, snap.id).unwrap();
    for id in made.into_iter().rev() {
        vmos.release(&mut mm, &mut jobs, id.id).unwrap();
    }
    assert_eq!(vmos.count(), 0);
    assert_eq!(
        mm.db.free_count(),
        free_before,
        "no frame left, the zero frame included"
    );
}

#[test]
fn a_write_takes_over_the_frame_when_no_other_leaf_can_see_it_and_copies_otherwise() {
    let mut mm = Mm {
        db: FrameDb::new(400, 100),
        mem: FakeMem::default(),
    };
    let free0 = mm.db.free_count();
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let src = vmos
        .create_in(&mut jobs, 2, job, vmos.host_uids(1))
        .unwrap();
    vmos.write(&mut mm, &mut jobs, src.id, 0, &[7]).unwrap();
    vmos.write(&mut mm, &mut jobs, src.id, 4096, &[8]).unwrap();
    vmos.reserve_n(2).unwrap();
    let c = vmos
        .child_prepare(
            &mut jobs,
            src.id,
            0,
            2,
            job,
            ChildMode::Snapshot,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, c.id, src.id, 0, 2, ChildMode::Snapshot);
    assert_eq!(vmos.frames_held(), 2, "the hidden node holds the two pages");
    // the source writes page 0: the child still sees it, so it is copied
    vmos.write(&mut mm, &mut jobs, src.id, 0, &[70]).unwrap();
    assert_eq!(vmos.frames_held(), 3, "a copy");
    // the child writes page 0: the source holds its own, nothing else sees the old frame, so the child takes it over
    let used = mm.db.free_count();
    vmos.write(&mut mm, &mut jobs, c.id, 0, &[71]).unwrap();
    assert_eq!(vmos.frames_held(), 3, "taken over, not copied");
    assert_eq!(mm.db.free_count(), used, "no frame was taken");
    // page 1 is still seen by both: the first writer copies, the second takes over
    vmos.write(&mut mm, &mut jobs, c.id, 4096, &[81]).unwrap();
    assert_eq!(vmos.frames_held(), 4, "a copy");
    vmos.write(&mut mm, &mut jobs, src.id, 4096, &[80]).unwrap();
    assert_eq!(vmos.frames_held(), 4, "taken over");
    let mut b = [0u8; 1];
    for (id, page, want) in [(src, 0, 70), (c, 0, 71), (src, 1, 80), (c, 1, 81)] {
        vmos.read(&mut mm, id.id, page * 4096, &mut b).unwrap();
        assert_eq!(b[0], want, "vmo {} page {page}", id.id);
    }
    vmos.audit_families(true).unwrap();
    for id in [src, c] {
        vmos.release(&mut mm, &mut jobs, id.id).unwrap();
    }
    assert_eq!(vmos.count(), 0);
    assert_eq!(mm.db.free_count(), free0);
}

#[test]
fn two_buffers_that_alias_one_inherited_page_both_verify_and_copy() {
    use kcore::usercopy::{copy_to_user_verified, verify_writable};
    let mut mm = Mm {
        db: FrameDb::new(400, 100),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut space = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let src = vmos
        .create_in(&mut jobs, 1, job, vmos.host_uids(1))
        .unwrap();
    vmos.write(&mut mm, &mut jobs, src.id, 0, &[5]).unwrap();
    vmos.reserve_n(2).unwrap();
    let c = vmos
        .child_prepare(
            &mut jobs,
            src.id,
            0,
            1,
            job,
            ChildMode::Snapshot,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, c.id, src.id, 0, 1, ChildMode::Snapshot);
    let user_rw = Perms {
        user: true,
        ..Perms::RW
    };
    // the child mapped twice in one space (two aliases of the same inherited page), both read first (read-only translations)
    let (a1, a2) = (0x40_0000u64, 0x50_0000u64);
    space.map_region(&mut vmos, a1, 1, c, 0, user_rw).unwrap();
    space.map_region(&mut vmos, a2, 1, c, 0, user_rw).unwrap();
    for va in [a1, a2] {
        space
            .handle_fault(&mut mm, &mut vmos, &mut jobs, va, Access::Read)
            .unwrap();
    }
    verify_writable(&mut space, &mut mm, &mut vmos, &mut jobs, a1, 8).unwrap();
    verify_writable(&mut space, &mut mm, &mut vmos, &mut jobs, a2 + 8, 8).unwrap();
    copy_to_user_verified(&mut space, &mut mm, a1, &[1; 8]).expect("the first buffer");
    copy_to_user_verified(&mut space, &mut mm, a2 + 8, &[2; 8]).expect("the second buffer");
    common::sync_every_copy(std::iter::once(&mut space), &mut mm, &mut vmos);
    space.destroy(&mut mm, &mut vmos, &mut jobs);
    vmos.release(&mut mm, &mut jobs, c.id).unwrap();
    vmos.release(&mut mm, &mut jobs, src.id).unwrap();
}

/// T305 B: a family's running totals (`Vmos::totals`, what a section's end publishes without walking the family) agree with a walk of every slot
/// (`recount`) after every step of a random mix of the calls that change pages: VMOs small and big (a big one's pages go back in batches, dying),
/// committed, written, decommitted, children made, released, and the dying drained a batch at a time. The comparison here holds in a release build
/// too, where the debug assertion in `totals` is gone; four steps in five go by unsettled, so a slot changed many times (made, released, dying,
/// drained, reused) is on the list once.
#[test]
fn the_running_totals_agree_with_a_recount() {
    let mut mm = Mm {
        db: FrameDb::new(20000, 500),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut rng = Rng::new(0x7305);
    let mut live: Vec<(u64, u64)> = Vec::new();
    for step in 0..3000 {
        match rng.below(7) {
            0 | 1 if live.len() < 40 => {
                let pages = if rng.below(3) == 0 {
                    70 + rng.below(100)
                } else {
                    1 + rng.below(8)
                };
                vmos.reserve_one().unwrap();
                let id = vmos
                    .create_in(&mut jobs, pages, job, vmos.host_uids(1))
                    .unwrap();
                live.push((id.id, pages));
            }
            2 if !live.is_empty() => {
                let (id, pages) = live[rng.below(live.len() as u64) as usize];
                let first = rng.below(pages);
                let n = 1 + rng.below(pages - first);
                let _ = vmos.commit(&mut mm, &mut jobs, id, first, n);
            }
            3 if !live.is_empty() => {
                let (id, pages) = live[rng.below(live.len() as u64) as usize];
                let at = rng.below(pages) * PAGE;
                let _ = vmos.write(&mut mm, &mut jobs, id, at, &[step as u8]);
            }
            4 if !live.is_empty() => {
                let (id, pages) = live[rng.below(live.len() as u64) as usize];
                let first = rng.below(pages);
                let _ = vmos.decommit(&mut mm, &mut jobs, id, first, 1);
            }
            5 if !live.is_empty() && live.len() < 40 => {
                let (id, pages) = live[rng.below(live.len() as u64) as usize];
                if vmos.reserve_n(2).is_ok() {
                    if let Ok(c) = vmos.child_prepare(
                        &mut jobs,
                        id,
                        0,
                        pages,
                        job,
                        ChildMode::Snapshot,
                        vmos.host_uids(2),
                    ) {
                        vmos.child_attach(&mut jobs, c.id, id, 0, pages, ChildMode::Snapshot);
                        live.push((c.id, pages));
                    }
                }
            }
            6 if !live.is_empty() => {
                let i = rng.below(live.len() as u64) as usize;
                let (id, _) = live.swap_remove(i);
                vmos.release(&mut mm, &mut jobs, id).unwrap();
            }
            _ => {
                let _ = vmos.drain_dying(&mut mm, &mut jobs, 16);
            }
        }
        if step % 5 == 0 {
            assert_eq!(
                vmos.totals(),
                vmos.recount(),
                "step {step}: the running totals"
            );
            assert_eq!(
                vmos.recount(),
                vmos.recount_by_walks(),
                "step {step}: the recount's one walk"
            );
        }
    }
    for (id, _) in live {
        vmos.release(&mut mm, &mut jobs, id).unwrap();
        assert_eq!(vmos.totals(), vmos.recount(), "a release");
    }
    while vmos.drain_dying(&mut mm, &mut jobs, 16) {
        assert_eq!(vmos.totals(), vmos.recount(), "a drain");
    }
    assert_eq!(vmos.totals(), vmos.recount(), "the end");
    assert_eq!(vmos.totals().frames, 0);
}

/// J6 (L1): a big DMA VMO whose last holder went drains in batches, its frames leaving the DMA backstop (`dma`) as they are freed; while it
/// drains, every frame it still holds is counted once, in `dma`, not again in `frames` (the ledger sums the two).
#[test]
fn a_dying_dma_vmo_is_counted_once() {
    let mut mm = Mm {
        db: FrameDb::new(4000, 1000),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    vmos.set_dma_total_cap(1000);
    let free0 = mm.db.free_count() as u64;
    let id = vmos
        .create_dma_in(&mut mm, &mut jobs, 300, job, vmos.host_uids(1))
        .unwrap();
    let held = |mm: &Mm<FakeMem>| free0 - mm.db.free_count() as u64;
    let t = vmos.totals();
    assert_eq!(t.frames + t.dma, held(&mm), "a live DMA VMO");
    vmos.release(&mut mm, &mut jobs, id.id).unwrap();
    loop {
        let t = vmos.totals();
        assert_eq!(t, vmos.recount());
        assert_eq!(
            t.frames + t.dma,
            held(&mm),
            "a dying DMA VMO's frames, counted once"
        );
        if !vmos.drain_dying(&mut mm, &mut jobs, 16) {
            break;
        }
    }
    let t = vmos.totals();
    assert_eq!((t.frames, t.dma, held(&mm)), (0, 0, 0));
}

/// T261 PR 3 (OD158 (1)), as T335 slice E (OD285) does it: the logger's walk visits each space that maps the node, and a visit says whether that space
/// lost a translation, so the shootdown goes to the harts that ran those spaces and no others. Two spaces map a child of a snapshot; only the first has
/// read (and so holds a translation of) the inherited page; a write to the child (by thread 7) then replaces the page it shared.
#[test]
fn a_loggers_walk_names_the_spaces_that_lost_a_translation() {
    let mut mm = Mm {
        db: FrameDb::new(400, 100),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut spaces = [
        AddressSpace::new(PageTable::new(&mut mm).unwrap()),
        AddressSpace::new(PageTable::new(&mut mm).unwrap()),
    ];
    spaces[0].set_owner_fresh(1);
    spaces[1].set_owner_fresh(2);
    let src = vmos
        .create_in(&mut jobs, 1, job, vmos.host_uids(1))
        .unwrap();
    vmos.write(&mut mm, &mut jobs, src.id, 0, &[5]).unwrap();
    vmos.reserve_n(2).unwrap();
    let c = vmos
        .child_prepare(
            &mut jobs,
            src.id,
            0,
            1,
            job,
            ChildMode::Snapshot,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, c.id, src.id, 0, 1, ChildMode::Snapshot);
    let user_rw = Perms {
        user: true,
        ..Perms::RW
    };
    let at = 0x40_0000u64;
    for s in spaces.iter_mut() {
        s.map_region(&mut vmos, at, 1, c, 0, user_rw).unwrap();
    }
    spaces[0]
        .handle_fault(&mut mm, &mut vmos, &mut jobs, at, Access::Read)
        .unwrap();
    // the child's page is written by thread 7: the inherited frame it shared is replaced by a copy, and thread 7 owes the spaces that mapped it a clear
    vmos.set_logger(7);
    vmos.write(&mut mm, &mut jobs, c.id, 0, &[9]).unwrap();
    assert!(vmos.has_copies_of(7) && !vmos.has_copies_of(0));
    let (mut named, mut visited, mut cleared) = (Vec::new(), Vec::new(), 0);
    while let Some(mut w) = vmos.copy_sync_begin(7) {
        while let Some(v) = w.next_visit(&vmos) {
            visited.push(v.owner);
            let (first, count) = v.span();
            let i = (v.owner - 1) as usize;
            let n = spaces[i].unmap_vmo_pages(&mut mm, v.node, first, count);
            if n > 0 {
                named.push(i);
            }
            cleared += n;
        }
        while vmos.copy_sync_end(&mut mm) {}
    }
    assert_eq!(visited, vec![1, 2], "both mappers are visited, once each");
    assert_eq!(
        named,
        vec![0],
        "only the space that held a translation is named"
    );
    assert!(cleared > 0, "the write must have made a translation stale");
    assert!(!vmos.has_copies(), "the logger took its entries");
    for s in spaces {
        s.destroy(&mut mm, &mut vmos, &mut jobs);
    }
    vmos.release(&mut mm, &mut jobs, c.id).unwrap();
    vmos.release(&mut mm, &mut jobs, src.id).unwrap();
}

/// (A REPLACE through a view, with its refusal when the view's close came first, is `region_ops_model`'s `a_replace_through_a_view_counts_its_region_and_is_refused_when_the_views_close_came_first`; a clone's region is a viewed mapping like any other here; a region's front cut, the `maps_shift`, is the unmap of a prefix, which the random unmaps make.)
/// STR7: a file's counts of the holders outside its maker (`outside`, `exec_out`, `write_out`) against a recount from the things that hold it (the views and streams a list keeps, the regions
/// `regions_info` shows, the PRIVATE children made from a view), after random views, maps, splits (unmap and protect of part of a region), merges, children and closes; and the note the last
/// close leaves: one per change of the count to 0, none otherwise, and none once the maker is gone.
///
/// **STR15: the claim, the maker's death and the re-claim are steps too**, checked against a reference that keeps the maker, the note's bit and the level (the flags of the maker's object, settled as
/// the kernel settles them). A claim succeeds exactly when the reference has no maker (the VMO has a content size from the start); `file_server` is the reference's maker after every step; a file
/// never has two notes queued, whatever the sequence of deaths and claims (half the seeds leave the notes queued until a step drains them, so a note outlives its maker); and after the notes are
/// drained the level of the current maker is up exactly when the count is 0. (A claim **through a view** is not a step: `ksys::stream::claim` refuses an object with VIEW (BAD_STATE; no call reaches it, since
/// `create_maker_in` refuses a view with ACCESS_DENIED first, `ksys/tests/create_calls.rs`), tested there on the host with `after_the_makers_death_only_a_non_view_object_can_claim_the_file`.) Negative control `fault-holders-unclaim-clears-pending` (an unclaim that clears the note's bit) must fail it with two notes for one file.
#[test]
fn a_files_outside_counts_equal_a_recount_of_its_holders() {
    use kcore::aspace::Hold;
    use kcore::object::ObjId;
    for seed in 1..=40u64 {
        let mut rng = Rng::new(0x57_0007 + seed);
        let mut mm = Mm {
            db: FrameDb::new(4000, 500),
            mem: FakeMem::default(),
        };
        let mut vmos = Vmos::new();
        let mut jobs = Jobs::new();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
        const WIN: u64 = 24;
        const VPAGES: u64 = 8;
        vmos.reserve_one().unwrap();
        let file = vmos
            .create_in(&mut jobs, VPAGES, job, vmos.host_uids(1))
            .unwrap();
        // (STR18: every VMO has a content size from its creation; the file's record is made by the first thing that needs it: here the model's own, with no node)
        assert_eq!(vmos.file_content(file.id).map(|c| c.0), Some(VPAGES * PAGE));
        assert_eq!(vmos.file_rec_ensure(file.id, &mut 1), Ok(true));
        assert_eq!(
            vmos.file_rec_ensure(file.id, &mut 1),
            Ok(false),
            "made once"
        );
        // (the reference: the file's maker, the level of its object's flags, and whether a note is queued)
        let mut maker: Option<ObjId> = None;
        let mut next_obj = 7u64;
        let mut flags = 0u8;
        let mut ref_pending = false;
        // (half the seeds drain the notes at every step, as the worker does after a section; the others only when a step says so, so that a note outlives its maker)
        let lazy = seed % 2 == 0;
        // (views and streams: what each was counted with)
        let mut holds: Vec<Hold> = Vec::new();
        let mut children: Vec<(u64, bool)> = Vec::new();
        // (T390: VMOs the file does not count: copies not made from a view, their SNAPSHOTs, and PRIVATE grandchildren of counted copies)
        let mut plain: Vec<u64> = Vec::new();
        // (counted copies whose handle was released while a descendant (a PRIVATE grandchild, a SNAPSHOT's node) keeps them alive: they hold the file until their last reference goes)
        let mut zombies: Vec<(u64, bool)> = Vec::new();
        for step in 0..400 {
            let ctx = format!("seed {seed} step {step}");
            let before = vmos.file_outside(file.id).unwrap();
            let s = rng.below(WIN);
            let n = 1 + rng.below((WIN - s).min(6));
            let arm = rng.below(18);
            match arm {
                0 if holds.len() < 12 => {
                    let h = Hold {
                        exec: rng.chance(30),
                        write: rng.chance(50),
                    };
                    assert!(vmos.file_out_add(file.id, h), "{ctx}");
                    holds.push(h);
                }
                1 | 2 if !holds.is_empty() => {
                    let h = holds.swap_remove(rng.below(holds.len() as u64) as usize);
                    vmos.file_out_drop(file.id, h);
                }
                3 | 4 => {
                    // a mapping, from a view or not
                    let exec = rng.chance(25);
                    let perms = Perms {
                        user: true,
                        read: true,
                        write: !exec && rng.chance(50),
                        exec,
                    };
                    let vp = rng.below(VPAGES - n.min(VPAGES) + 1);
                    let free = (s..s + n).all(|p| {
                        a.regions_info().iter().all(|r| {
                            p < (r.start - BASE) / PAGE || p >= (r.start - BASE) / PAGE + r.pages
                        })
                    });
                    if n <= VPAGES && free {
                        let vr = vmos.vr(file.id);
                        a.map_region_max(&mut vmos, BASE + s * PAGE, n, vr, vp, perms, perms)
                            .unwrap();
                        if rng.chance(70) {
                            assert!(a.set_viewed(&mut vmos, BASE + s * PAGE), "{ctx}");
                        }
                        a.merge_near(
                            &mut mm,
                            &mut vmos,
                            &mut jobs,
                            BASE + s * PAGE,
                            BASE + (s + n) * PAGE,
                        );
                    }
                }
                5 => {
                    a.unmap_range(&mut mm, &mut vmos, &mut jobs, BASE + s * PAGE, n * PAGE)
                        .unwrap();
                }
                6 => {
                    let want = Perms {
                        user: true,
                        read: true,
                        write: rng.chance(50),
                        exec: false,
                    };
                    let _ = a.protect_range(
                        &mut mm,
                        &mut vmos,
                        &mut jobs,
                        BASE + s * PAGE,
                        n * PAGE,
                        want,
                    );
                }
                7 if children.len() < 6 && vmos.reserve_n(2).is_ok() => {
                    if let Ok(c) = vmos.child_prepare(
                        &mut jobs,
                        file.id,
                        0,
                        VPAGES,
                        job,
                        ChildMode::Private,
                        vmos.host_uids(1),
                    ) {
                        vmos.child_attach(&mut jobs, c.id, file.id, 0, VPAGES, ChildMode::Private);
                        // (a child made from a view is counted; a child made from the maker's own object is not)
                        if rng.chance(70) {
                            // (counted with the EXECUTE its handle was made with: it can run the file's bytes)
                            let exec = rng.chance(40);
                            assert!(vmos.child_outside(c.id, file.id, exec), "{ctx}");
                            assert!(!vmos.child_outside(c.id, file.id, exec), "{ctx}: once");
                            children.push((c.id, exec));
                        } else if plain.len() < 6 {
                            plain.push(c.id);
                        } else {
                            vmos.release(&mut mm, &mut jobs, c.id).unwrap();
                        }
                    }
                }
                // (T390: a SNAPSHOT of a copy counted in the file: the child shows the file's pages through the node put over the copy, so it is counted in the same file with the
                // same EXECUTE bit, in the attach, and it outlives the copy or is outlived by it; a merge of the node counts nothing. The kernel's fork does this to every private
                // mapping of a view)
                13 if !children.is_empty() && children.len() < 10 && vmos.reserve_n(2).is_ok() => {
                    let (src, exec) = children[rng.below(children.len() as u64) as usize];
                    if let Ok(c) = vmos.child_prepare(
                        &mut jobs,
                        src,
                        0,
                        VPAGES,
                        job,
                        ChildMode::Snapshot,
                        vmos.host_uids(2),
                    ) {
                        vmos.child_stage(&mut mm, &mut jobs, (c.id, src), (0, VPAGES));
                        vmos.child_settle(&mut mm, &mut jobs, (c.id, src), (0, VPAGES));
                        vmos.child_attach(&mut jobs, c.id, src, 0, VPAGES, ChildMode::Snapshot);
                        vmos.snapshot_fence(src, c.id);
                        let (sr, cr) = (vmos.vr(src), vmos.vr(c.id));
                        vmos.snapshot_unfence(&mut mm, &mut jobs, sr, cr);
                        children.push((c.id, exec));
                    }
                }
                // (a SNAPSHOT of a copy the file does not count is not counted: nothing is made of what the source's own count was not)
                14 if !plain.is_empty() && plain.len() < 8 && vmos.reserve_n(2).is_ok() => {
                    let src = plain[rng.below(plain.len() as u64) as usize];
                    if let Ok(c) = vmos.child_prepare(
                        &mut jobs,
                        src,
                        0,
                        VPAGES,
                        job,
                        ChildMode::Snapshot,
                        vmos.host_uids(2),
                    ) {
                        vmos.child_stage(&mut mm, &mut jobs, (c.id, src), (0, VPAGES));
                        vmos.child_settle(&mut mm, &mut jobs, (c.id, src), (0, VPAGES));
                        vmos.child_attach(&mut jobs, c.id, src, 0, VPAGES, ChildMode::Snapshot);
                        vmos.snapshot_fence(src, c.id);
                        let (sr, cr) = (vmos.vr(src), vmos.vr(c.id));
                        vmos.snapshot_unfence(&mut mm, &mut jobs, sr, cr);
                        plain.push(c.id);
                    }
                }
                // (a write to a copy or a snapshot: a page of its own, so that the next SNAPSHOT takes the shallow plan or makes a hidden node, and a release merges one)
                15 if !children.is_empty() || !plain.is_empty() => {
                    let all = children.len() + plain.len();
                    let i = rng.below(all as u64) as usize;
                    let id = children
                        .get(i)
                        .map_or_else(|| plain[i - children.len()], |c| c.0);
                    let _ = vmos.write(
                        &mut mm,
                        &mut jobs,
                        id,
                        rng.below(VPAGES) * PAGE,
                        &[step as u8],
                    );
                }
                // (a PRIVATE grandchild of a counted copy or snapshot: it keeps its parent alive and is not counted itself)
                16 if !children.is_empty() && plain.len() < 8 && vmos.reserve_n(2).is_ok() => {
                    let (src, _) = children[rng.below(children.len() as u64) as usize];
                    if let Ok(c) = vmos.child_prepare(
                        &mut jobs,
                        src,
                        0,
                        VPAGES,
                        job,
                        ChildMode::Private,
                        vmos.host_uids(1),
                    ) {
                        vmos.child_attach(&mut jobs, c.id, src, 0, VPAGES, ChildMode::Private);
                        plain.push(c.id);
                    }
                }
                17 if !plain.is_empty() => {
                    let c = plain.swap_remove(rng.below(plain.len() as u64) as usize);
                    vmos.release(&mut mm, &mut jobs, c).unwrap();
                    while vmos.drain_dying(&mut mm, &mut jobs, 16) {}
                }
                8 if !children.is_empty() => {
                    let (c, x) = children.swap_remove(rng.below(children.len() as u64) as usize);
                    vmos.release(&mut mm, &mut jobs, c).unwrap();
                    zombies.push((c, x));
                    while vmos.drain_dying(&mut mm, &mut jobs, 16) {}
                }
                9 | 10 if step > 20 => {
                    // a claim by a new object (twice in a row, as 10 does after 9, is refused): it succeeds exactly when the reference has no maker, and answers the count its own section read
                    next_obj += 1;
                    let obj = ObjId::from_words([next_obj, 0]).unwrap();
                    let r = vmos.file_claim(file.id, obj, &mut 1);
                    if maker.is_none() {
                        assert_eq!(
                            r,
                            Ok(Some(before)),
                            "{ctx}: a claim of a file with no maker"
                        );
                        maker = Some(obj);
                        // (a claim settles from the count it read: the claimer's own, no note)
                        flags = 0;
                        kcore::holders::claim(&mut flags, before);
                    } else {
                        assert_eq!(r, Ok(None), "{ctx}: a second claim");
                    }
                }
                11 if step > 20 => {
                    // the maker's object is destroyed: the file has none, a note already queued stays
                    if let Some(m) = maker.take() {
                        vmos.file_unclaim(file.id, Some(m));
                    }
                }
                12 if step > 20 => {
                    // everything outside lets go (the count reaches 0 with a maker, and often)
                    for h in holds.drain(..) {
                        vmos.file_out_drop(file.id, h);
                    }
                    a.unmap_range(&mut mm, &mut vmos, &mut jobs, BASE, WIN * PAGE)
                        .unwrap();
                    for (c, x) in children.drain(..) {
                        vmos.release(&mut mm, &mut jobs, c).unwrap();
                        zombies.push((c, x));
                    }
                    for c in plain.drain(..) {
                        vmos.release(&mut mm, &mut jobs, c).unwrap();
                    }
                    while vmos.drain_dying(&mut mm, &mut jobs, 16) {}
                }
                _ => {}
            }
            let regions: Vec<_> = a
                .regions_info()
                .into_iter()
                .filter(|r| r.viewed && r.vmo.id == file.id)
                .collect();
            let (mut out, mut ex, mut wr) = (0u32, 0u32, 0u32);
            for h in &holds {
                out += 1;
                ex += u32::from(h.exec);
                wr += u32::from(h.write);
            }
            for r in &regions {
                out += 1;
                ex += u32::from(r.max_perms.exec);
                wr += u32::from(r.max_perms.write);
            }
            for (_, exec) in &children {
                out += 1;
                ex += u32::from(*exec);
            }
            zombies.retain(|(c, _)| vmos.job_of(*c).is_some());
            for (_, exec) in &zombies {
                out += 1;
                ex += u32::from(*exec);
            }
            assert_eq!(
                vmos.file_counts(file.id),
                Some((out, ex, wr)),
                "{ctx}: the counts against a recount of the holders"
            );
            // (a hold's end never allocates: the notes queued never exceed the room made with the file's record)
            let (queued, room) = vmos.file_notes_room();
            assert!(
                queued <= room,
                "{ctx}: {queued} notes queued, room for {room}"
            );
            // (an add that raises the count from 0 settles the maker's level, as `file_create` does)
            if before == 0 && out > 0 && maker.is_some() {
                kcore::holders::settle(&mut flags, || Some(out), false);
            }
            // (the note: one when the count fell to 0 under a maker and none is queued)
            let posted = out < before && out == 0 && maker.is_some() && !ref_pending;
            ref_pending |= posted;
            assert_eq!(
                vmos.file_notes_queued(file.id),
                usize::from(ref_pending),
                "{ctx}: at most one note for a file, and one exactly when the reference says"
            );
            assert_eq!(vmos.file_server(file.id), maker, "{ctx}: the file's maker");
            if !lazy || rng.below(13) < 3 {
                let mut notes = 0;
                while let Some((v, o)) = vmos.take_holders() {
                    assert_eq!(
                        (v.id, Some(o)),
                        (file.id, maker),
                        "{ctx}: the current maker"
                    );
                    notes += 1;
                    kcore::holders::settle(&mut flags, || Some(out), true);
                }
                // (a note queued under a maker that died serves the next one; with none it is passed over)
                assert_eq!(notes, usize::from(ref_pending && maker.is_some()), "{ctx}");
                if !lazy && maker.is_some() && before > 0 && out == 0 {
                    assert_eq!(
                        notes, 1,
                        "{ctx}: the close that ended the last holder leaves one note"
                    );
                }
                ref_pending = false;
                assert_eq!(vmos.file_notes_queued(file.id), 0, "{ctx}");
                if maker.is_some() {
                    assert_eq!(
                        flags & kcore::ipc::vmo_obj::NO_HOLDERS != 0,
                        out == 0,
                        "{ctx}: after the notes, the level is up exactly when nothing outside holds the file"
                    );
                }
            }
        }
        for h in holds.drain(..) {
            vmos.file_out_drop(file.id, h);
        }
        a.unmap_range(&mut mm, &mut vmos, &mut jobs, BASE, WIN * PAGE)
            .unwrap();
        if let Some(m) = maker {
            vmos.file_unclaim(file.id, Some(m));
        }
        // (T390: in a third of the seeds the file's own handle goes first, while its copies and their snapshots live on; each release then leaves the counts equal to a recount of
        // what is left, in the order the list has, and the file goes with the last of them)
        let file_first = seed % 3 == 0;
        if file_first {
            vmos.release(&mut mm, &mut jobs, file.id).unwrap();
            while vmos.drain_dying(&mut mm, &mut jobs, 16) {}
        }
        for c in plain.drain(..) {
            vmos.release(&mut mm, &mut jobs, c).unwrap();
        }
        zombies.retain(|(z, _)| vmos.job_of(*z).is_some());
        while let Some((c, x)) = children.pop() {
            vmos.release(&mut mm, &mut jobs, c).unwrap();
            zombies.push((c, x));
            while vmos.drain_dying(&mut mm, &mut jobs, 16) {}
            zombies.retain(|(z, _)| vmos.job_of(*z).is_some());
            if file_first && (!children.is_empty() || !zombies.is_empty()) {
                let (ex, n) = children
                    .iter()
                    .chain(zombies.iter())
                    .fold((0, 0), |(e, n), (_, x)| (e + u32::from(*x), n + 1));
                assert_eq!(
                    vmos.file_counts(file.id),
                    Some((n, ex, 0)),
                    "seed {seed}: the file lives on for its copies, counted as they are"
                );
            }
        }
        if file_first {
            assert_eq!(
                vmos.file_counts(file.id),
                None,
                "seed {seed}: the file went with its last copy"
            );
        } else {
            assert_eq!(
                vmos.file_counts(file.id),
                Some((0, 0, 0)),
                "seed {seed}: all given back"
            );
            assert!(vmos.take_holders().is_none());
            vmos.release(&mut mm, &mut jobs, file.id).unwrap();
        }
        while vmos.drain_dying(&mut mm, &mut jobs, 16) {}
    }
}
