//! A fake of the kernel's RESERVE VMOs, as `Vmos` needs them, that enforces the rules the kernel does (SYSCALLS `vmo_create`, `vmo_commit`,
//! `vmo_set_size`, `vmo_write`): whole pages, nothing charged until committed, a write to a page nobody committed is refused (here a
//! panic: the store must never do it), a shrink drops the tail and may be refused while a stranger maps it, and a commit that the creating
//! job cannot pay is refused with nothing committed. Written from the kernel's text, not from the store.
#![allow(dead_code)]

use memfs::{Fs, Limits, PagedStore, StoreError, Vmos, PAGE};

pub struct Vmo {
    pub size: usize,
    /// One slot per page: `None` is uncommitted.
    pub pages: Vec<Option<Box<[u8; PAGE]>>>,
    /// The content size (STR18: every VMO has one from its creation, `create`'s `len`, never above the size) and the pager key of a VMO that streams are made over (`attach_stream`).
    pub content: usize,
    pub key: Option<u64>,
    /// The file's maker is claimed (`claim_stream`: `vmo_create_maker`, STR15): once, and a size alone does not claim.
    pub maker: bool,
}

#[derive(Default)]
pub struct Fake {
    pub vmos: Vec<Option<Vmo>>,
    /// Pages the creating job can still pay for.
    pub budget: usize,
    pub commits: usize,
    /// A child of the VMOs exists (T326): a growth is fine, `vmo_set_size` below the size is refused (a cut of the content size is not).
    pub has_child: bool,
    /// The next this many `claim_stream` calls are refused (the kernel refuses the claim or the bind), after step one has attached its grants.
    pub fail_claims: usize,
    /// `claim_stream` calls made.
    pub claims: usize,
}

impl Fake {
    pub fn live(&self) -> usize {
        self.vmos.iter().flatten().count()
    }
    pub fn committed_pages(&self) -> usize {
        self.vmos
            .iter()
            .flatten()
            .map(|v| v.pages.iter().flatten().count())
            .sum()
    }
}

impl Vmos for Fake {
    type Vmo = usize;

    fn create(&mut self, bytes: usize, len: usize) -> Result<usize, StoreError> {
        assert!(bytes > 0 && bytes.is_multiple_of(PAGE), "create({bytes})");
        assert!(len <= bytes, "a content size past the VMO");
        self.vmos.push(Some(Vmo {
            size: bytes,
            pages: (0..bytes / PAGE).map(|_| None).collect(),
            content: len,
            key: None,
            maker: false,
        }));
        Ok(self.vmos.len() - 1)
    }

    fn size(&self, v: &usize) -> usize {
        self.vmos[*v].as_ref().expect("a closed VMO").size
    }

    fn decommit(&mut self, v: &usize, offset: usize, len: usize) -> Result<(), StoreError> {
        let vmo = self.vmos[*v].as_mut().expect("a closed VMO");
        for p in &mut vmo.pages[offset / PAGE..(offset + len) / PAGE] {
            *p = None;
        }
        Ok(())
    }

    fn set_size(&mut self, v: &usize, bytes: usize) -> Result<(), StoreError> {
        assert!(bytes > 0 && bytes.is_multiple_of(PAGE), "set_size({bytes})");
        let vmo = self.vmos[*v].as_mut().expect("a closed VMO");
        if bytes < vmo.size {
            if self.has_child {
                return Err(StoreError::NoMemory);
            }
            vmo.pages.truncate(bytes / PAGE);
            // (a shrink below the content size cuts it, as the kernel's `vmo_set_size`; a growth leaves it)
            vmo.content = vmo.content.min(bytes);
        } else {
            vmo.pages.resize_with(bytes / PAGE, || None);
        }
        vmo.size = bytes;
        Ok(())
    }

    fn commit(&mut self, v: &usize, offset: usize, len: usize) -> Result<(), StoreError> {
        assert!(
            offset.is_multiple_of(PAGE) && len.is_multiple_of(PAGE) && len > 0,
            "commit"
        );
        let vmo = self.vmos[*v].as_mut().expect("a closed VMO");
        assert!(offset + len <= vmo.size, "commit past the end");
        let need = vmo.pages[offset / PAGE..(offset + len) / PAGE]
            .iter()
            .filter(|p| p.is_none())
            .count();
        if need > self.budget {
            return Err(StoreError::NoMemory);
        }
        self.budget -= need;
        self.commits += need;
        for p in &mut vmo.pages[offset / PAGE..(offset + len) / PAGE] {
            p.get_or_insert_with(|| Box::new([0; PAGE]));
        }
        Ok(())
    }

    fn read(&self, v: &usize, offset: usize, out: &mut [u8]) -> Result<(), StoreError> {
        let vmo = self.vmos[*v].as_ref().expect("a closed VMO");
        assert!(offset + out.len() <= vmo.size, "read past the end");
        for (i, b) in out.iter_mut().enumerate() {
            let at = offset + i;
            *b = vmo.pages[at / PAGE].as_ref().map_or(0, |p| p[at % PAGE]);
        }
        Ok(())
    }

    fn write(&mut self, v: &usize, offset: usize, data: &[u8]) -> Result<(), StoreError> {
        let vmo = self.vmos[*v].as_mut().expect("a closed VMO");
        assert!(offset + data.len() <= vmo.size, "write past the end");
        for (i, b) in data.iter().enumerate() {
            let at = offset + i;
            let Some(page) = vmo.pages.get_mut(at / PAGE).and_then(|p| p.as_mut()) else {
                panic!("a write to a page nobody committed");
            };
            page[at % PAGE] = *b;
        }
        Ok(())
    }

    fn close(&mut self, v: usize) {
        assert!(self.vmos[v].take().is_some(), "closed twice");
    }

    fn attach_stream(&mut self, v: &usize, key: u64) -> Result<(), StoreError> {
        let vmo = self.vmos[*v].as_mut().expect("a closed VMO");
        assert!(vmo.key.is_none(), "attached twice");
        vmo.key = Some(key);
        Ok(())
    }

    fn claim_stream(&mut self, v: &mut usize, _key: u64) -> Result<(), StoreError> {
        self.claims += 1;
        if self.fail_claims > 0 {
            self.fail_claims -= 1;
            return Err(StoreError::NoMemory);
        }
        let vmo = self.vmos[*v].as_mut().expect("a closed VMO");
        assert!(vmo.key.is_some(), "claimed before its grants");
        assert!(!vmo.maker, "claimed twice");
        vmo.maker = true;
        Ok(())
    }

    fn set_content_size(&mut self, v: &usize, len: usize) -> Result<(), StoreError> {
        let vmo = self.vmos[*v].as_mut().expect("a closed VMO");
        assert!(len <= vmo.size, "a content size past the VMO");
        // (the kernel's rule, STR18: every growth zeroes from the old end, in the pages the VMO holds, the last page too; no adoption)
        // (and a cut, whatever maps the file, STR24: the length moves first, the pages past it go (a RESERVE VMO's charge with them), the bytes after the end in the last page read zeros, the VMO's size stays)
        if len < vmo.content {
            for p in vmo.pages.iter_mut().skip(len.div_ceil(PAGE)) {
                *p = None;
            }
            if let Some(page) = vmo.pages.get_mut(len / PAGE).and_then(|p| p.as_mut()) {
                page[len % PAGE..].fill(0);
            }
        }
        for at in vmo.content..len {
            if let Some(page) = vmo.pages.get_mut(at / PAGE).and_then(|p| p.as_mut()) {
                page[at % PAGE] = 0;
            }
        }
        vmo.content = len;
        Ok(())
    }
}

pub type PagedFs = Fs<PagedStore<Fake>>;

/// A tree over the fake with room for everything the walks make.
pub fn paged_fs() -> PagedFs {
    paged_fs_with(Limits::default(), usize::MAX / 2)
}

pub fn paged_fs_with(limits: Limits, budget_pages: usize) -> PagedFs {
    Fs::with_store(
        limits,
        PagedStore::new(Fake {
            budget: budget_pages,
            ..Fake::default()
        }),
    )
    .unwrap()
}

fn round_up(n: usize) -> usize {
    n.div_ceil(PAGE) * PAGE
}

/// The store's own invariants (`PagedFile`): the VMO exists exactly for a file that has length or was shared; its size is the file's
/// pages, at least one; the committed pages are exactly `[0, round_up(len))` (an empty file holds none, shared or not); every byte of them at or
/// past the length is zero; and no VMO is left that no file owns.
pub fn check_paged_invariants(fs: &PagedFs, ctx: &str) {
    let mut owned = 0;
    fs.for_each_file(|id, len, f| {
        let shared = f.is_shared();
        match fs.store().vmo(f) {
            None => assert!(
                len == 0 && !shared,
                "{ctx}: file {id} of {len} bytes has no VMO"
            ),
            Some(h) => {
                owned += 1;
                let v = fs.store().vmos.vmos[*h].as_ref().expect("closed");
                assert!(
                    len > 0 || shared,
                    "{ctx}: empty unshared file {id} keeps a VMO"
                );
                // (STR24: a cut moves the content size alone, so a VMO may be larger than the file needs; it is never smaller)
                assert!(v.size >= round_up(len).max(PAGE), "{ctx}: size of {id}");
                // (STR18: every file's content size is its length, whether or not a stream was ever made over it)
                assert_eq!(v.content, len, "{ctx}: content size of {id}");
                let commit = round_up(len);
                for (i, p) in v.pages.iter().enumerate() {
                    assert_eq!(
                        p.is_some(),
                        i * PAGE < commit,
                        "{ctx}: page {i} of {id} (len {len})"
                    );
                    if let Some(p) = p {
                        for (j, b) in p.iter().enumerate() {
                            if i * PAGE + j >= len {
                                assert_eq!(*b, 0, "{ctx}: stale byte at {} of {id}", i * PAGE + j);
                            }
                        }
                    }
                }
            }
        }
    });
    assert_eq!(fs.store().vmos.live(), owned, "{ctx}: a VMO nobody owns");
}
