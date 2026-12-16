//! The pieces of a process's `mmap` mappings, as the C library keeps them (MM7 T306, S11-MMAP, OD220).
//!
//! The kernel's address space knows regions and VMOs; POSIX asks more of `munmap`, `mprotect` and `fork` than that: what a partial `munmap`
//! of anonymous memory gives back, what a file's pages must never be asked to give back, which mappings a `fork` child shares and which it
//! copies. The library therefore keeps, by address, one [`Piece`] for each stretch of a mapping that has one kind, and this crate is that
//! table without any kernel call: the C library does the calls and keeps the table in step.
//!
//! The table is a map keyed by address ([`tree::Tree`], an arena-backed AVL tree), with a second map beside it of how many pieces hold each
//! handle, so that every call costs O(log pieces + the pieces it touches), not a scan and a shift of the whole table (LLIM5). Growth is a
//! separate, fallible step ([`Table::reserve`]) made before the kernel call, so that nothing can fail after it.
//!
//! * [`Kind::Anon`]: a RESERVE VMO the library made for the mapping and holds a handle to (`vmo`); a `munmap` decommits what it took, and the
//!   handle is closed with the last piece of the VMO. `shared` is `MAP_SHARED` (a `fork` child maps the same pages; otherwise it gets a copy).
//! * [`Kind::File`]: a mapping of a file server's VMO, or a PRIVATE child of it. **No handle is kept** (`vmo` is 0: the mapping holds the VMO
//!   alive), and the library never decommits it (the file's pages are the server's). A private mapping made without write access keeps `src`,
//!   a read-only handle to the file's VMO, so an `mprotect` that gives it write access can map a writable private child in its place.
//! * [`Kind::Hole`]: the part of a file mapping past the end of the file's VMO, mapped as a range nothing can touch (a touch ends the
//!   process, which is SIGBUS's place until SIG3 delivers it); it holds nothing and `mprotect` gives it no pages.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::vec::Vec;

pub mod tree;
use tree::{Tree, NIL};

/// The page size every piece is a whole number of.
pub const PAGE: usize = 4096;

/// What a piece is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Anonymous memory (a RESERVE VMO of the library's own); `shared` for `MAP_SHARED`.
    Anon { shared: bool },
    /// A mapping of a file server's VMO (`shared`) or of a private child of it.
    File { shared: bool },
    /// The part of a file mapping past the end of the file.
    Hole,
}

impl Kind {
    /// A `fork` child shares this piece's pages with its parent (the others are copied).
    pub fn shared(self) -> bool {
        matches!(
            self,
            Kind::Anon { shared: true } | Kind::File { shared: true }
        )
    }
}

/// One piece of a mapping: `len` bytes at `base`, which are the bytes of VMO `vmo` from `off` (`vmo` is 0 when the library holds no handle:
/// a file's or a hole's piece).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Piece {
    pub base: usize,
    pub len: usize,
    pub off: u64,
    pub vmo: u64,
    /// A read-only handle to the file's VMO that a private mapping without write access keeps (0: none).
    pub src: u64,
    pub kind: Kind,
    /// Its pages are committed (an anonymous `PROT_NONE` piece is not until an `mprotect` gives it access; files and holes count as committed:
    /// there is nothing for the library to commit).
    pub committed: bool,
}

impl Piece {
    pub fn end(&self) -> usize {
        self.base + self.len
    }

    /// The piece of `[a, b)` inside this one (`base <= a < b <= end`).
    pub fn slice(&self, a: usize, b: usize) -> Piece {
        Piece {
            base: a,
            len: b - a,
            off: self.off + (a - self.base) as u64,
            ..*self
        }
    }
}

/// What a cut took out of one piece: the VMO range it covered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gone {
    pub vmo: u64,
    pub src: u64,
    pub off: u64,
    pub len: u64,
    pub kind: Kind,
}

/// What the library does after a cut, in order, once the address range is unmapped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Release {
    /// Give back the pages `[off, off + len)` of an anonymous VMO another piece still maps.
    Decommit { vmo: u64, off: u64, len: u64 },
    /// Close a handle no piece holds any more (with the mapping gone too, the VMO and every page of it go).
    Close(u64),
}

/// The handles a piece holds (0 is none; a handle named as both `vmo` and `src` counts once).
fn handles(p: &Piece) -> [u64; 2] {
    [p.vmo, if p.src != p.vmo { p.src } else { 0 }]
}

/// The pieces, by address, none overlapping, and how many of them hold each handle.
///
/// The fields are private: the second map must follow every change of the first. A caller that changes a piece through [`Table::get_mut`],
/// [`Table::iter_mut`] or [`Table::range_mut`] may change only `committed` (and `vmo`, with a matching [`Table::rename`]), never `base`,
/// `len`, `src` or the kind.
#[derive(Default)]
pub struct Table {
    pieces: Tree<usize, Piece>,
    /// How many pieces hold each handle (`vmo` or `src`; no entry for 0 or for a handle nothing holds).
    held: Tree<u64, u32>,
    /// Set once the table has been through a `fork`: a shared anonymous VMO is then mapped by more than one process, so a cut of it gives back nothing
    /// (decommitting a range the other process may be using would zero its pages).
    pub keep_shared: bool,
}

impl Table {
    pub const fn new() -> Table {
        Table {
            pieces: Tree::new(),
            held: Tree::new(),
            keep_shared: false,
        }
    }

    /// Room for `n` more pieces (a cut in the middle of a piece makes two of it), and for the handles they hold. `false`: no memory, nothing
    /// changed. The room is what [`Table::insert`] and [`Table::split_at`] use; a cut returns what it frees.
    pub fn reserve(&mut self, n: usize) -> bool {
        self.pieces.reserve(n) && self.held.reserve(n.saturating_mul(2))
    }

    /// How many pieces there are.
    pub fn len(&self) -> usize {
        self.pieces.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pieces.is_empty()
    }

    /// The pieces in address order.
    pub fn iter(&self) -> impl Iterator<Item = &Piece> {
        self.pieces.iter().map(|(_, p)| p)
    }

    /// A copy of the pieces in address order.
    pub fn to_vec(&self) -> Vec<Piece> {
        self.iter().copied().collect()
    }

    /// The pieces, mutably, in no particular order (see the type's note on what may change).
    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut Piece> {
        self.pieces.iter_mut()
    }

    /// The piece based at `base`, mutably (see the type's note on what may change).
    pub fn get_mut(&mut self, base: &usize) -> Option<&mut Piece> {
        self.pieces.get_mut(base)
    }

    /// The piece that contains `addr`.
    pub fn piece_at(&self, addr: usize) -> Option<Piece> {
        let (_, p) = self.pieces.floor(&addr)?;
        (p.end() > addr).then_some(*p)
    }

    /// The first node that touches `[at, ..)`.
    fn start(&self, at: usize) -> u32 {
        match self.pieces.floor_idx(&at) {
            Some(i) if self.pieces.val_at(i).end() > at => i,
            Some(i) => self.pieces.next(i).unwrap_or(NIL),
            None => self.pieces.first().unwrap_or(NIL),
        }
    }

    /// The pieces that touch `[lo, hi)`, in address order.
    pub fn iter_touching(&self, lo: usize, hi: usize) -> Touching<'_> {
        Touching {
            table: self,
            cur: self.start(lo),
            hi,
        }
    }

    /// How many pieces touch `[lo, hi)`.
    pub fn touching(&self, lo: usize, hi: usize) -> usize {
        self.iter_touching(lo, hi).count()
    }

    /// Room for what the cuts of one mapping of `[lo, hi)` list and release (each cut empties the lists after it).
    pub fn cut_room(&self, lo: usize, hi: usize) -> Option<(Vec<Gone>, Vec<Release>)> {
        // (a mapping makes up to three cuts, each of which lists what it takes: room for the pieces now, and for a few more)
        let n = self.touching(lo, hi) + 4;
        let mut gone = Vec::new();
        gone.try_reserve_exact(n).ok()?;
        let mut rel = Vec::new();
        rel.try_reserve_exact(2 * n).ok()?;
        Some((gone, rel))
    }

    /// `p` holds one more (`+1`) or one fewer (`-1`) of each handle it names.
    fn count(&mut self, p: &Piece, by: i32) {
        for h in handles(p) {
            if h == 0 {
                continue;
            }
            match self.held.find(&h) {
                Some(i) => {
                    let c = self.held.val_at_mut(i);
                    if by > 0 {
                        *c += by as u32;
                    } else if *c as i32 + by <= 0 {
                        self.held.remove_at(i);
                    } else {
                        *c = (*c as i32 + by) as u32;
                    }
                }
                None if by > 0 => {
                    self.held.insert(h, by as u32);
                }
                None => {}
            }
        }
    }

    /// Take `[lo, hi)` out of the table: the pieces in it go, those across its edges are cut. `gone` lists what went and `rel` what to release
    /// (`cut_room` made the room, with the table as it was; the table has room for two more pieces, `reserve`).
    pub fn cut(&mut self, lo: usize, hi: usize, gone: &mut Vec<Gone>, rel: &mut Vec<Release>) {
        let first = gone.len();
        let mut at = lo;
        while at < hi {
            let i = self.start(at);
            if i == NIL || self.pieces.val_at(i).base >= hi {
                break;
            }
            let p = *self.pieces.val_at(i);
            let (a, b) = (p.base.max(lo), p.end().min(hi));
            gone.push(Gone {
                vmo: p.vmo,
                src: p.src,
                off: p.off + (a - p.base) as u64,
                len: (b - a) as u64,
                kind: p.kind,
            });
            let head = a > p.base;
            let tail = b < p.end();
            // the handles it names: one piece becomes `head + tail` pieces
            let by = i32::from(head) + i32::from(tail) - 1;
            if head {
                // (the piece stays where it is, shorter)
                self.pieces.val_at_mut(i).len = a - p.base;
            } else {
                self.pieces.remove_at(i);
            }
            if tail {
                self.pieces.insert(b, p.slice(b, p.end()));
            }
            if by != 0 {
                self.count(&p, by);
            }
            at = b;
        }
        self.releases(&gone[first..], rel);
    }

    /// What giving up `gone` releases (the table has already lost it): the range of an anonymous VMO another piece still maps is decommitted;
    /// a handle no piece holds is closed, once however many pieces of it went.
    fn releases(&self, gone: &[Gone], rel: &mut Vec<Release>) {
        let first = rel.len();
        let mut closes = false;
        for g in gone {
            if g.vmo != 0 {
                if self.holds(g.vmo) {
                    if matches!(g.kind, Kind::Anon { shared } if !(shared && self.keep_shared)) {
                        rel.push(Release::Decommit {
                            vmo: g.vmo,
                            off: g.off,
                            len: g.len,
                        });
                    }
                } else {
                    rel.push(Release::Close(g.vmo));
                    closes = true;
                }
            }
            if g.src != 0 && !self.holds(g.src) {
                rel.push(Release::Close(g.src));
                closes = true;
            }
        }
        if closes {
            // each handle once (a sort, not a search for each: no allocation)
            let key = |r: &Release| match *r {
                Release::Decommit { vmo, off, .. } => (0u8, vmo, off),
                Release::Close(h) => (1u8, h, 0),
            };
            rel[first..].sort_unstable_by_key(key);
            let mut w = first + 1;
            for r in first + 1..rel.len() {
                if !(matches!(rel[r], Release::Close(_)) && rel[r] == rel[w - 1]) {
                    rel[w] = rel[r];
                    w += 1;
                }
            }
            rel.truncate(w);
        }
    }

    /// Some piece holds handle `h`.
    pub fn holds(&self, h: u64) -> bool {
        self.held.find(&h).is_some()
    }

    /// Put `p` in place (the table has room, `reserve`).
    pub fn insert(&mut self, p: Piece) {
        if let Some(old) = self.pieces.insert(p.base, p) {
            self.count(&old, -1);
        }
        self.count(&p, 1);
    }

    /// The pieces that cover every page of `[lo, hi)` with no gap (`lo < hi`): what `msync` needs (the range must be mapped).
    pub fn covered(&self, lo: usize, hi: usize) -> bool {
        let mut at = lo;
        for p in self.iter_touching(lo, hi) {
            if p.base > at {
                return false;
            }
            at = p.end();
            if at >= hi {
                return true;
            }
        }
        false
    }

    /// A piece that strictly contains `addr` becomes two, at `addr` (needs room for a piece, `reserve`): whether it split.
    pub fn split_at(&mut self, addr: usize) -> bool {
        let Some(i) = self.pieces.floor_idx(&addr) else {
            return false;
        };
        let p = *self.pieces.val_at(i);
        if p.base >= addr || p.end() <= addr {
            return false;
        }
        self.pieces.val_at_mut(i).len = addr - p.base;
        self.pieces.insert(addr, p.slice(addr, p.end()));
        self.count(&p, 1);
        true
    }

    /// Visit the pieces that lie wholly inside `[lo, hi)` (a piece across an edge is not visited: `split_at` the edge first), in address order.
    /// `f` may change only what the type's note allows.
    pub fn range_mut(&mut self, lo: usize, hi: usize, mut f: impl FnMut(&mut Piece)) {
        let mut cur = self.pieces.ceil_idx(&lo);
        while let Some(i) = cur {
            let p = self.pieces.val_at_mut(i);
            if p.end() > hi {
                break;
            }
            let (base, len, vmo, src, kind) = (p.base, p.len, p.vmo, p.src, p.kind);
            f(p);
            debug_assert!(
                (p.base, p.len, p.vmo, p.src, p.kind) == (base, len, vmo, src, kind),
                "range_mut changed what the maps are keyed on"
            );
            cur = self.pieces.next(i);
        }
    }

    /// The first piece that touches `[at, hi)` and satisfies `pred`.
    pub fn next_from(&self, at: usize, hi: usize, pred: impl Fn(&Piece) -> bool) -> Option<Piece> {
        self.iter_touching(at, hi).find(|p| pred(p)).copied()
    }

    /// Handle `old` is now named `new` in the pieces (the caller has changed their `vmo`, through [`Table::iter_mut`]).
    pub fn rename(&mut self, old: u64, new: u64) {
        let Some(c) = self.held.remove(&old) else {
            return;
        };
        match self.held.get_mut(&new) {
            Some(n) => *n += c,
            None => {
                self.held.insert(new, c);
            }
        }
    }

    /// Nodes visited by the lookups since [`Table::reset_visits`] (the step-count tests).
    pub fn visits(&self) -> u64 {
        self.pieces.visits() + self.held.visits()
    }

    pub fn reset_visits(&self) {
        self.pieces.reset_visits();
        self.held.reset_visits();
    }

    /// Check the structure of both maps and that every handle count is what the pieces say (tests).
    pub fn check(&self) {
        self.pieces.check();
        self.held.check();
        let mut want: alloc::collections::BTreeMap<u64, u32> = alloc::collections::BTreeMap::new();
        let mut prev_end = 0usize;
        for p in self.iter() {
            assert!(p.base >= prev_end, "pieces overlap");
            prev_end = p.end();
            for h in handles(p) {
                if h != 0 {
                    *want.entry(h).or_insert(0) += 1;
                }
            }
        }
        let got: alloc::collections::BTreeMap<u64, u32> =
            self.held.iter().map(|(k, v)| (k, *v)).collect();
        assert_eq!(got, want, "handle counts");
    }
}

/// See [`Table::iter_touching`].
pub struct Touching<'a> {
    table: &'a Table,
    cur: u32,
    hi: usize,
}

impl<'a> Iterator for Touching<'a> {
    type Item = &'a Piece;
    fn next(&mut self) -> Option<&'a Piece> {
        if self.cur == NIL {
            return None;
        }
        let p = self.table.pieces.val_at(self.cur);
        if p.base >= self.hi {
            self.cur = NIL;
            return None;
        }
        self.cur = self.table.pieces.next(self.cur).unwrap_or(NIL);
        Some(p)
    }
}
