//! Where a file's bytes live (T16). The tree (`Fs`) keeps names, lengths, quotas and owners; the bytes are a **store**'s: `ChunkStore`
//! keeps them in the heap (host tests, the reference every other store must match), `PagedStore` keeps each file in a VMO of its own
//! (`memfsd`: the file *is* its VMO, so `GetVmo` can hand it out and a mapping, `read` and `write` all see the same bytes).
//!
//! `PagedStore` is written against the narrow `Vmos` trait (the few calls it needs on a RESIZABLE **RESERVE** VMO, KERNEL-V1-SPEC 4.3,
//! SYSCALLS `vmo_create`, `vmo_commit`, `vmo_set_size`), so the host tests run its arithmetic against a fake that enforces the kernel's rules.

use alloc::boxed::Box;
use alloc::vec::Vec;

/// Why a store could not do what the tree asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreError {
    /// No memory, or the creating job's quota (becomes `Error::Quota`).
    NoMemory,
    /// A shrink the kernel refuses because a process of another job has the tail mapped (V4; becomes `Error::Busy`, NT's
    /// `STATUS_USER_MAPPED_FILE`).
    Busy,
}

/// The bytes of the files of one `Fs`. The tree holds each file's length and passes it to every call, so a store need not keep it; a store
/// keeps only what a file needs besides its length (`File`), which is empty when the file is.
pub trait Store {
    type File;

    /// A file of length 0 (must not allocate: a node costs the tree's budget, not the store's).
    fn new_file(&mut self) -> Self::File;

    /// Up to `n` bytes at `offset` of a file of length `len` (fewer at the end, none past it). `None`: no memory for the answer.
    fn read(&self, f: &Self::File, len: usize, offset: usize, n: usize) -> Option<Vec<u8>>;

    /// Copy `data` in at `offset`; the tree has made the file long enough (`resize`) first.
    fn write(
        &mut self,
        f: &mut Self::File,
        len: usize,
        offset: usize,
        data: &[u8],
    ) -> Result<(), StoreError>;

    /// Make a file of length `len` hold `new_len` bytes: growth reads as zeros, a shrink drops the tail (and what it held). On an error
    /// nothing has changed.
    fn resize(&mut self, f: &mut Self::File, len: usize, new_len: usize) -> Result<(), StoreError>;

    /// The file is gone (its node was freed): give back everything it held.
    fn discard(&mut self, f: Self::File, len: usize);

    /// Bytes of memory the file holds now.
    fn capacity(&self, f: &Self::File) -> usize;
}

// ---------------------------------------------------------------------------------------------------------------------------- the heap

/// Bytes per chunk.
pub const CHUNK: usize = 16 * 1024;

/// File contents in the heap: fixed-size chunks, so a file holds (about) the bytes it counts. One growing `Vec` either doubled its capacity
/// (twice the counted memory) or, grown exactly, copied the whole file on every append and needed old plus new at once.
pub struct Blob {
    len: usize,
    chunks: Vec<Box<[u8]>>,
}

impl Blob {
    fn read(&self, offset: usize, len: usize) -> Option<Vec<u8>> {
        let start = offset.min(self.len);
        let end = start.saturating_add(len).min(self.len);
        let mut out = Vec::new();
        out.try_reserve_exact(end - start).ok()?;
        let mut at = start;
        while at < end {
            let (c, o) = (at / CHUNK, at % CHUNK);
            let n = (CHUNK - o).min(end - at);
            out.extend_from_slice(&self.chunks[c][o..o + n]);
            at += n;
        }
        Some(out)
    }

    /// Copy `data` in at `offset` (the blob is already long enough).
    fn write_at(&mut self, offset: usize, data: &[u8]) {
        let mut at = offset;
        let mut rest = data;
        while !rest.is_empty() {
            let (c, o) = (at / CHUNK, at % CHUNK);
            let n = (CHUNK - o).min(rest.len());
            self.chunks[c][o..o + n].copy_from_slice(&rest[..n]);
            at += n;
            rest = &rest[n..];
        }
    }

    /// Grow to `new_len` (zero-filled) or shrink. `Err` if memory ran out, with nothing changed.
    fn resize(&mut self, new_len: usize) -> Result<(), StoreError> {
        let need = new_len.div_ceil(CHUNK);
        if need > self.chunks.len() {
            let missing = need - self.chunks.len();
            self.chunks
                .try_reserve_exact(missing)
                .map_err(|_| StoreError::NoMemory)?;
            let mut fresh: Vec<Box<[u8]>> = Vec::new();
            fresh
                .try_reserve_exact(missing)
                .map_err(|_| StoreError::NoMemory)?;
            for _ in 0..missing {
                let mut c: Vec<u8> = Vec::new();
                c.try_reserve_exact(CHUNK)
                    .map_err(|_| StoreError::NoMemory)?;
                c.resize(CHUNK, 0);
                fresh.push(c.into_boxed_slice());
            }
            self.chunks.extend(fresh);
        } else {
            self.chunks.truncate(need);
            // the unused tail of the last chunk must read as zeros if the file grows again
            if !new_len.is_multiple_of(CHUNK) {
                if let Some(last) = self.chunks.last_mut() {
                    last[new_len % CHUNK..].fill(0);
                }
            }
        }
        self.len = new_len;
        Ok(())
    }
}

/// The heap store.
#[derive(Default)]
pub struct ChunkStore;

impl Store for ChunkStore {
    type File = Blob;

    fn new_file(&mut self) -> Blob {
        Blob {
            len: 0,
            chunks: Vec::new(),
        }
    }

    fn read(&self, f: &Blob, _len: usize, offset: usize, n: usize) -> Option<Vec<u8>> {
        f.read(offset, n)
    }

    fn write(
        &mut self,
        f: &mut Blob,
        _len: usize,
        offset: usize,
        data: &[u8],
    ) -> Result<(), StoreError> {
        f.write_at(offset, data);
        Ok(())
    }

    fn resize(&mut self, f: &mut Blob, _len: usize, new_len: usize) -> Result<(), StoreError> {
        f.resize(new_len)
    }

    fn discard(&mut self, _f: Blob, _len: usize) {}

    fn capacity(&self, f: &Blob) -> usize {
        f.chunks.len() * CHUNK
    }
}

// ---------------------------------------------------------------------------------------------------------------------------- VMOs

/// The page size of a VMO.
pub const PAGE: usize = 4096;

fn round_up(n: usize) -> usize {
    n.div_ceil(PAGE).saturating_mul(PAGE)
}

/// The calls `PagedStore` makes on a VMO (a RESIZABLE **RESERVE** VMO: nothing is charged when it is made, `commit` charges the pages, a read
/// of an uncommitted page is zeros, a write to one is an error, and a touch through a mapping is a fault that ends the toucher).
pub trait Vmos {
    type Vmo;

    /// A VMO of `bytes` (a whole number of pages, not 0) with nothing committed, **whose content size is `len`** (STR18: every VMO has one from its creation, and the file's length is it: `len <= bytes`).
    fn create(&mut self, bytes: usize, len: usize) -> Result<Self::Vmo, StoreError>;
    /// Its size in bytes now.
    fn size(&self, v: &Self::Vmo) -> usize;
    /// Give back the committed pages of `[offset, offset + len)` (whole pages): they read as zeros, a RESERVE VMO's charge goes with them.
    /// Refused (`Busy`) while a process of another job has any of the range mapped.
    fn decommit(&mut self, v: &Self::Vmo, offset: usize, len: usize) -> Result<(), StoreError>;
    /// Resize it (whole pages, not 0). Growing charges nothing and commits nothing; a shrink drops the pages past the end (and may be
    /// `Busy`: a stranger has part of the tail mapped).
    fn set_size(&mut self, v: &Self::Vmo, bytes: usize) -> Result<(), StoreError>;
    /// Commit `[offset, offset + len)` (pages): all or nothing.
    fn commit(&mut self, v: &Self::Vmo, offset: usize, len: usize) -> Result<(), StoreError>;
    fn read(&self, v: &Self::Vmo, offset: usize, out: &mut [u8]) -> Result<(), StoreError>;
    fn write(&mut self, v: &Self::Vmo, offset: usize, data: &[u8]) -> Result<(), StoreError>;
    /// The file is gone: drop the server's handle (mappings and clients' handles keep the pages).
    fn close(&mut self, v: Self::Vmo);
    /// Make the VMO a file that streams can be made over (STR9), step one: its growth past its pages asks the server's pager, with `key` in the request. **It sets no size** (STR18: the content size is the file's
    /// length from the VMO's creation, and every resize says the new one: `set_content_size`). Not called twice for one VMO **that it succeeded for** (`PagedFile::granted`): after a failure the next open calls it again, so it
    /// must leave nothing attached when it fails. The default does nothing (a store without streams).
    fn attach_stream(&mut self, _v: &Self::Vmo, _key: u64) -> Result<(), StoreError> {
        Ok(())
    }
    /// Step two (STR15): **the file's maker.** The store claims the file with `vmo_create_maker` and puts the maker's handle in `v`'s place, closing the handle it replaces, and arms the report of the last
    /// holder's going on it, **only once every step has succeeded**: on a failure `v` is as it was and nothing is claimed, so that a later call can try again (the grants of step one stay: they are
    /// the VMO's, and step one is not called again). The maker has `v`'s rights and WAIT: the level NO_HOLDERS is on it. Not called twice for one VMO it succeeded for. The default does nothing.
    fn claim_stream(&mut self, _v: &mut Self::Vmo, _key: u64) -> Result<(), StoreError> {
        Ok(())
    }
    /// The file's length changed (the server's own `SetSize`): say so to the VMO's content size (STR18: for **every** file that has a VMO, streamed or not, so that its content size is its length
    /// whenever a stream or a mapper looks). A growth is zeroed from the old end by the kernel, in the last page too.
    fn set_content_size(&mut self, _v: &Self::Vmo, _len: usize) -> Result<(), StoreError> {
        Ok(())
    }
}

/// A file in a VMO. **The invariant:** the VMO exists exactly when the file has ever held a byte or been asked for (`share`) and still does
/// (`len > 0`, or `shared`); its size is `max(PAGE, round_up(len))` (a file with a child of its VMO may leave it larger); the pages
/// `[0, round_up(len))` are committed and no others (so an empty file holds no page, whatever has been handed out, and a stranger maps only
/// what is there, V1: a RESERVE VMO is mapped only over committed pages); every byte of the committed pages at or past `len` is zero.
pub struct PagedFile<H> {
    vmo: Option<H>,
    /// The file's lenders (STR17): the Files of its VMO that the server answers duplicates of, and the connections counted at each.
    lenders: Lenders<H>,
    /// A handle to the VMO has been handed out (`share`): it is kept (a client's mapping must stay the file) while the file lives.
    shared: bool,
    /// Streams can be made over the VMO (`PagedStore::open_stream`): its grants are asked of this server's pager and its maker is claimed.
    streamed: bool,
    /// Step one of the stream's making (`Vmos::attach_stream`: the grants) has succeeded for the VMO and is not made again, whether or not step two (`claim_stream`) has.
    granted: bool,
}

/// The lenders of a file (STR17): up to two Files of its VMO that the server keeps for as long as a connection needs them, a **read** lender and a **write** lender (index 0 and
/// 1). An `OPEN` or a `CLONE` answers a duplicate of the lender of the connection's kind, so that an open makes no object of the server's: the lender is made at the first open of
/// its kind and closed when the last connection counted at it has ended. This is the state only: a lender is a handle the server's code makes (`put`) and closes (what `unlend`
/// gives back); nothing here allocates.
///
/// `made` is the count of lenders made since the last time the file had no holder outside (`reset_made`): the account of the file is charged for each (`Fs::set_hold_cost`), because
/// the kernel counts objects and a client that keeps a duplicate keeps its lender's object alive after the server has closed its handle, so the number of objects the server made
/// for the file is not the number it holds.
pub struct Lenders<H> {
    handle: [Option<H>; 2],
    count: [u32; 2],
    made: u32,
}

impl<H> Lenders<H> {
    pub const fn new() -> Lenders<H> {
        Lenders {
            handle: [None, None],
            count: [0, 0],
            made: 0,
        }
    }

    fn at(write: bool) -> usize {
        usize::from(write)
    }

    /// The server's handle to the read (`write` false) or write lender, if it has one.
    pub fn handle(&self, write: bool) -> Option<&H> {
        self.handle[Self::at(write)].as_ref()
    }

    /// The connections counted at the lender.
    pub fn count(&self, write: bool) -> u32 {
        self.count[Self::at(write)]
    }

    /// The lenders made since the last `reset_made`.
    pub fn made(&self) -> u32 {
        self.made
    }

    /// Does the file keep a lender now?
    pub fn any(&self) -> bool {
        self.handle.iter().any(Option::is_some)
    }

    /// A new lender `h` (the kind has none: a lender is put once and closed before the next), with no connection counted at it yet.
    pub fn put(&mut self, write: bool, h: H) {
        let i = Self::at(write);
        debug_assert!(self.handle[i].is_none() && self.count[i] == 0);
        self.handle[i] = Some(h);
        self.made += 1;
    }

    /// A connection is counted at the lender (which exists).
    pub fn lend(&mut self, write: bool) {
        let i = Self::at(write);
        debug_assert!(self.handle[i].is_some());
        self.count[i] += 1;
    }

    /// A connection counted at the lender has ended: the count falls, and the lender's handle is given back for the server to close when it was the last.
    pub fn unlend(&mut self, write: bool) -> Option<H> {
        let i = Self::at(write);
        debug_assert!(self.count[i] > 0);
        self.count[i] = self.count[i].saturating_sub(1);
        if self.count[i] == 0 {
            self.handle[i].take()
        } else {
            None
        }
    }

    /// Take back the lender made and not counted by anybody (an open that made it failed after): `unlend` for a count that was never raised.
    pub fn drop_unused(&mut self, write: bool) -> Option<H> {
        let i = Self::at(write);
        if self.count[i] == 0 {
            self.made = self.made.saturating_sub(1);
            self.handle[i].take()
        } else {
            None
        }
    }

    /// Every old lender is gone (the last holder outside has left): the account's charge for them is returned.
    pub fn reset_made(&mut self) {
        self.made = 0;
    }
}

impl<H> Default for Lenders<H> {
    fn default() -> Self {
        Self::new()
    }
}

impl<H> PagedFile<H> {
    /// The file's lenders (STR17).
    pub fn lenders(&self) -> &Lenders<H> {
        &self.lenders
    }

    /// The file's lenders, to change.
    pub fn lenders_mut(&mut self) -> &mut Lenders<H> {
        &mut self.lenders
    }

    /// Has the file's VMO a pager for its growth and a maker (can streams be made over it)?
    pub fn is_streamed(&self) -> bool {
        self.streamed
    }

    /// Has a handle to the file's VMO been handed out?
    pub fn is_shared(&self) -> bool {
        self.shared
    }
}

pub struct PagedStore<V: Vmos> {
    pub vmos: V,
}

impl<V: Vmos> PagedStore<V> {
    pub fn new(vmos: V) -> PagedStore<V> {
        PagedStore { vmos }
    }

    /// The file's VMO, made if it has none yet, and kept for as long as the file lives. `len` is the file's length. The caller hands out
    /// handles to it, which never carry COMMIT or RESIZE (T326, OD241: the kernel refuses a client the size and the pages of the file), so the VMO
    /// is what the invariant says whatever a client does.
    pub fn share<'a>(
        &mut self,
        f: &'a mut PagedFile<V::Vmo>,
        len: usize,
    ) -> Result<&'a V::Vmo, StoreError> {
        if f.vmo.is_none() {
            f.vmo = Some(self.vmos.create(round_up(len).max(PAGE), len)?);
        }
        f.shared = true;
        Ok(f.vmo.as_ref().expect("made above"))
    }

    /// The file's VMO, made if it has none yet, with the grants of its growth asked of the server's pager under `key` (STR9) and its maker claimed (STR15): what streams
    /// are made over. The VMO is kept as `share` keeps it. `len` is the file's length, which is the VMO's content size from its creation (STR18).
    pub fn open_stream<'a>(
        &mut self,
        f: &'a mut PagedFile<V::Vmo>,
        len: usize,
        key: u64,
    ) -> Result<&'a V::Vmo, StoreError> {
        let made = f.vmo.is_none();
        if made {
            f.vmo = Some(self.vmos.create(round_up(len).max(PAGE), len)?);
        }
        if !f.streamed {
            let v = f.vmo.as_mut().expect("made above");
            // (step one once; step two until it succeeds. A VMO this call made is closed on a failure and made again by the next open, with nothing attached to it)
            let r = if f.granted {
                Ok(())
            } else {
                self.vmos.attach_stream(v, key)
            };
            let r = r.and_then(|()| {
                f.granted = true;
                self.vmos.claim_stream(v, key)
            });
            if let Err(e) = r {
                if made {
                    if let Some(v) = f.vmo.take() {
                        self.vmos.close(v);
                    }
                    f.granted = false;
                }
                return Err(e);
            }
            f.streamed = true;
        }
        f.shared = true;
        Ok(f.vmo.as_ref().expect("made above"))
    }

    /// The file's VMO if it has one.
    pub fn vmo<'a>(&self, f: &'a PagedFile<V::Vmo>) -> Option<&'a V::Vmo> {
        f.vmo.as_ref()
    }
}

impl<V: Vmos> Store for PagedStore<V> {
    type File = PagedFile<V::Vmo>;

    fn new_file(&mut self) -> PagedFile<V::Vmo> {
        PagedFile {
            vmo: None,
            lenders: Lenders::new(),
            shared: false,
            streamed: false,
            granted: false,
        }
    }

    fn read(&self, f: &PagedFile<V::Vmo>, len: usize, offset: usize, n: usize) -> Option<Vec<u8>> {
        let start = offset.min(len);
        let end = start.saturating_add(n).min(len);
        let mut out = Vec::new();
        out.try_reserve_exact(end - start).ok()?;
        out.resize(end - start, 0);
        if end > start {
            let v = f.vmo.as_ref()?;
            self.vmos.read(v, start, &mut out).ok()?;
        }
        Some(out)
    }

    fn write(
        &mut self,
        f: &mut PagedFile<V::Vmo>,
        _len: usize,
        offset: usize,
        data: &[u8],
    ) -> Result<(), StoreError> {
        let Some(v) = f.vmo.as_ref() else {
            return Err(StoreError::NoMemory);
        };
        // (the pages up to the file's length are committed and no client can take them: a handle to the VMO has no RESIZE, T326)
        self.vmos.write(v, offset, data)
    }

    fn resize(
        &mut self,
        f: &mut PagedFile<V::Vmo>,
        len: usize,
        new_len: usize,
    ) -> Result<(), StoreError> {
        if new_len == len {
            return Ok(());
        }
        self.resize_pages(f, len, new_len)?;
        // (STR18: every file's content size is its length, from the VMO's creation: a streamed file's, and one only messages and mappings have touched, which a stream is made over later)
        if let Some(v) = f.vmo.as_ref() {
            self.vmos.set_content_size(v, new_len)?;
        }
        Ok(())
    }

    fn discard(&mut self, f: PagedFile<V::Vmo>, _len: usize) {
        // (the lenders first: they are Files of the VMO, and a node is let go only when none is kept (STR17), but a file whose last connection went mid-way keeps none to leak)
        for h in f.lenders.handle.into_iter().flatten() {
            self.vmos.close(h);
        }
        if let Some(v) = f.vmo {
            self.vmos.close(v);
        }
    }

    fn capacity(&self, f: &PagedFile<V::Vmo>) -> usize {
        f.vmo.as_ref().map_or(0, |v| self.vmos.size(v))
    }
}

impl<V: Vmos> PagedStore<V> {
    /// The pages of a resize: the VMO's size and commit, and the zeros the invariant asks for.
    fn resize_pages(
        &mut self,
        f: &mut PagedFile<V::Vmo>,
        len: usize,
        new_len: usize,
    ) -> Result<(), StoreError> {
        let size = round_up(new_len).max(PAGE);
        let pages_change = round_up(new_len) != round_up(len);
        if new_len > len {
            // Grow: the VMO first (so the pages have a place), then their commit; either failing leaves the file as it was.
            let made = f.vmo.is_none();
            let mut old_size = None;
            if made {
                // (made at the length the file has: the kernel's growth to `new_len` follows, which zeroes from there)
                f.vmo = Some(self.vmos.create(size, len)?);
            } else if pages_change {
                let v = f.vmo.as_ref().expect("checked");
                let have = self.vmos.size(v);
                // (only a growth: a VMO may be larger than the file needs, and a shrink is refused while a child of it exists, T326)
                if have < size {
                    self.vmos.set_size(v, size)?;
                    old_size = Some(have);
                }
            }
            let v = f.vmo.as_ref().expect("made above");
            if pages_change {
                let (from, to) = (round_up(len), round_up(new_len));
                if let Err(e) = self.vmos.commit(v, from, to - from) {
                    // Put it back. The slices that did commit are given back first (a size put back takes the pages past it with it, but a
                    // shrink is refused while a child of the VMO exists, T326); the pages past the old size were never committed before, so no
                    // stranger maps them. A VMO that stays larger than it needs to be is allowed by the invariant.
                    if made {
                        if let Some(v) = f.vmo.take() {
                            self.vmos.close(v);
                        }
                    } else {
                        let _ = self.vmos.decommit(v, from, to - from);
                        if let Some(old) = old_size {
                            let _ = self.vmos.set_size(v, old);
                        }
                    }
                    return Err(e);
                }
            }
            // (What lies in the last page past the old end is zero as the invariant says, even if a client stored there through a mapping (it may write the whole page): the file grows over it,
            // and `vmo_set_content_size`, which `resize` calls next for every file, clears from the old end in one step, as a POSIX file system does (STR18).)
            return Ok(());
        }
        // Shrink. A file nobody was handed a handle to goes when it is emptied; the pages are the file's alone.
        if new_len == 0 && !f.shared {
            if let Some(v) = f.vmo.take() {
                self.vmos.close(v);
            }
            return Ok(());
        }
        let v = f.vmo.as_ref().ok_or(StoreError::NoMemory)?;
        if new_len == 0 {
            // A shared file keeps its VMO but no page: the decommit comes first, and the kernel refuses it whole (`Busy`) while a stranger
            // has any of it mapped (V4); once it is done the file is empty whatever the resize says (a VMO that is larger than a page,
            // because it has children, holds nothing).
            let have = self.vmos.size(v);
            self.vmos.decommit(v, 0, have)?;
            let _ = self.vmos.set_size(v, PAGE);
            return Ok(());
        }
        if pages_change {
            // (the kernel drops the pages past the new end, and refuses with `Busy` if a stranger maps part of them)
            self.vmos.set_size(v, size)?;
        }
        // The pages that stay but are now partly or wholly past the end must read as zeros when the file grows again. (These pages are
        // committed and the handle has WRITE, so the write has nowhere to fail.)
        let zero_to = round_up(len).min(size);
        if zero_to > new_len {
            let zeros = [0u8; PAGE];
            let mut at = new_len;
            while at < zero_to {
                let n = (zero_to - at).min(PAGE);
                let _ = self.vmos.write(v, at, &zeros[..n]);
                at += n;
            }
        }
        Ok(())
    }
}
