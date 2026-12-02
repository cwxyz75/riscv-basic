//! The pieces of a process's `mmap` mappings, as the C library keeps them (MM7 T306, S11-MMAP, OD220).
//!
//! The kernel's address space knows regions and VMOs; POSIX asks more of `munmap`, `mprotect` and `fork` than that: what a partial `munmap`
//! of anonymous memory gives back, what a file's pages must never be asked to give back, which mappings a `fork` child shares and which it
//! copies. The library therefore keeps, by address, one [`Piece`] for each stretch of a mapping that has one kind, and this crate is that
//! table without any kernel call: the C library does the calls and keeps the table in step.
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

/// The pieces, by address, none overlapping.
#[derive(Default)]
pub struct Table {
    pub pieces: Vec<Piece>,
    /// Set once the table has been through a `fork`: a shared anonymous VMO is then mapped by more than one process, so a cut of it gives back nothing
    /// (decommitting a range the other process may be using would zero its pages).
    pub keep_shared: bool,
}

impl Table {
    pub const fn new() -> Table {
        Table {
            pieces: Vec::new(),
            keep_shared: false,
        }
    }

    /// Room for `n` more pieces (a cut in the middle of a piece makes two of it).
    pub fn reserve(&mut self, n: usize) -> bool {
        self.pieces.try_reserve(n).is_ok()
    }

    /// How many pieces touch `[lo, hi)`.
    pub fn touching(&self, lo: usize, hi: usize) -> usize {
        self.pieces
            .iter()
            .filter(|p| p.base < hi && p.end() > lo)
            .count()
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

    /// Take `[lo, hi)` out of the table: the pieces in it go, those across its edges are cut. `gone` lists what went and `rel` what to release
    /// (`cut_room` made the room, with the table as it was; the table has room for two more pieces, `reserve`).
    pub fn cut(&mut self, lo: usize, hi: usize, gone: &mut Vec<Gone>, rel: &mut Vec<Release>) {
        let mut i = 0;
        while i < self.pieces.len() {
            let p = self.pieces[i];
            if p.end() <= lo || p.base >= hi {
                i += 1;
                continue;
            }
            let (a, b) = (p.base.max(lo), p.end().min(hi));
            gone.push(Gone {
                vmo: p.vmo,
                src: p.src,
                off: p.off + (a - p.base) as u64,
                len: (b - a) as u64,
                kind: p.kind,
            });
            let head = (a > p.base).then(|| p.slice(p.base, a));
            let tail = (b < p.end()).then(|| p.slice(b, p.end()));
            self.pieces.remove(i);
            if let Some(t) = tail {
                self.pieces.insert(i, t);
            }
            if let Some(h) = head {
                self.pieces.insert(i, h);
            }
            i += usize::from(head.is_some()) + usize::from(tail.is_some());
        }
        self.releases(gone, rel);
    }

    /// What giving up `gone` releases (the table has already lost it): the range of an anonymous VMO another piece still maps is decommitted;
    /// a handle no piece holds is closed, once however many pieces of it went.
    fn releases(&self, gone: &[Gone], rel: &mut Vec<Release>) {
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
                } else if !rel.contains(&Release::Close(g.vmo)) {
                    rel.push(Release::Close(g.vmo));
                }
            }
            if g.src != 0 && !self.holds(g.src) && !rel.contains(&Release::Close(g.src)) {
                rel.push(Release::Close(g.src));
            }
        }
    }

    /// Some piece holds handle `h`.
    pub fn holds(&self, h: u64) -> bool {
        self.pieces.iter().any(|p| p.vmo == h || p.src == h)
    }

    /// Put `p` in place (the table is sorted by address).
    pub fn insert(&mut self, p: Piece) {
        let at = self.pieces.partition_point(|q| q.base < p.base);
        self.pieces.insert(at, p);
    }

    /// The pieces that cover every page of `[lo, hi)` with no gap (`lo < hi`): what `msync` needs (the range must be mapped).
    pub fn covered(&self, lo: usize, hi: usize) -> bool {
        let mut at = lo;
        for p in &self.pieces {
            if p.end() <= at {
                continue;
            }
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
}
