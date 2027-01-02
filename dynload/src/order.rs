//! The `DT_NEEDED` closure: which library to ask for next (breadth-first, the ELF rule) and the order the init arrays run in.

use crate::Error;
use falloc::{FSet, FVec};

#[derive(Debug)]
struct Entry<'a> {
    /// The name it was asked for by (empty for the program).
    name: &'a [u8],
    soname: Option<&'a [u8]>,
    /// `None` until it is loaded.
    needed: Option<FVec<&'a [u8]>>,
}

/// What [`LoadOrder::loaded`] found the library to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Loaded {
    /// A module of the load.
    New,
    /// Library `i` again, loaded before under another name: the caller drops what it mapped.
    Library(usize),
    /// A preloaded module again: the caller drops what it mapped.
    Preloaded,
}

/// A second name of a library already loaded.
#[derive(Debug)]
struct Alias<'a> {
    name: &'a [u8],
    index: usize,
}

/// The load order. Index 0 is the program; the libraries follow in the order to load them.
#[derive(Debug)]
pub struct LoadOrder<'a> {
    entries: FVec<Entry<'a>>,
    preloaded: FVec<&'a [u8]>,
    aliases: FVec<Alias<'a>>,
    /// The entries loaded so far: a prefix.
    loaded: usize,
}

impl<'a> LoadOrder<'a> {
    /// The program needs `needed`; `preloaded` are the names already there (`libsys.so`), which are never asked for and have no init of their own here.
    pub fn new(needed: &[&'a [u8]], preloaded: &[&'a [u8]]) -> Result<Self, Error<'a>> {
        let mut mine = FVec::new();
        mine.try_extend_from_slice(preloaded)?;
        let mut order = LoadOrder {
            entries: FVec::new(),
            preloaded: mine,
            aliases: FVec::new(),
            loaded: 0,
        };
        order.entries.try_push(Entry {
            name: b"",
            soname: None,
            needed: None,
        })?;
        order.loaded(None, needed)?;
        Ok(order)
    }

    /// The name of the next library to load, until the closure is complete.
    #[allow(clippy::should_implement_trait)] // (not an iterator: `loaded` must come between)
    pub fn next(&self) -> Option<&'a [u8]> {
        self.entries.get(self.loaded).map(|e| e.name)
    }

    /// The index of the library that `name` means, as [`LoadOrder::loaded`] decided it (`DT_NEEDED` edges are resolved by it).
    /// (`None`: a preloaded one)
    pub fn index(&self, name: &[u8]) -> Option<usize> {
        self.index_of(name)
    }

    /// The index of the library that `name` means (`None`: a preloaded one, or none yet): the one asked for under it, before one whose
    /// `DT_SONAME` says it is it.
    fn index_of(&self, name: &[u8]) -> Option<usize> {
        let libraries = || self.entries.iter().enumerate().skip(1);
        libraries()
            .find(|(_, e)| e.name == name)
            .map(|(i, _)| i)
            .or_else(|| {
                self.aliases
                    .iter()
                    .find(|a| a.name == name)
                    .map(|a| a.index)
            })
            .or_else(|| {
                if self.preloaded.contains(&name) {
                    return None;
                }
                libraries()
                    .find(|(_, e)| e.soname == Some(name))
                    .map(|(i, _)| i)
            })
    }

    /// The library [`LoadOrder::next`] named is loaded: its `DT_SONAME` and `DT_NEEDED`. Anything but [`Loaded::New`]: its `DT_SONAME` says it is
    /// one that is already there, so it is not a module of the load. A refusal changes nothing.
    pub fn loaded(
        &mut self,
        soname: Option<&'a [u8]>,
        needed: &[&'a [u8]],
    ) -> Result<Loaded, Error<'a>> {
        if self.loaded >= self.entries.len() {
            return Err(Error::Malformed("a library nobody asked for"));
        }
        if let (Some(so), Some(name)) = (soname, self.next()) {
            if self.preloaded.contains(&so) {
                self.preloaded.try_push(name)?;
                self.entries.remove(self.loaded);
                return Ok(Loaded::Preloaded);
            }
            // (a library with a `DT_SONAME` is that, whatever it was asked for as)
            let same = self
                .entries
                .iter()
                .enumerate()
                .take(self.loaded)
                .skip(1)
                .find(|(_, e)| e.soname.unwrap_or(e.name) == so)
                .map(|(index, _)| index);
            if let Some(index) = same {
                self.aliases.try_push(Alias { name, index })?;
                self.entries.remove(self.loaded);
                return Ok(Loaded::Library(index));
            }
        }
        let mut mine = FVec::new();
        mine.try_extend_from_slice(needed)?;
        self.entries.try_reserve(needed.len())?;
        if let Some(e) = self.entries.get_mut(self.loaded) {
            e.soname = soname;
        }
        for &name in needed {
            if !self.preloaded.contains(&name) && self.index_of(name).is_none() {
                // (room reserved above)
                self.entries.try_push(Entry {
                    name,
                    soname: None,
                    needed: None,
                })?;
            }
        }
        if let Some(e) = self.entries.get_mut(self.loaded) {
            e.needed = Some(mine);
        }
        self.loaded = self.loaded.saturating_add(1);
        Ok(Loaded::New)
    }

    /// The indices (in load order) in the order their init arrays run: a module after everything it needs, the program last. A cycle is broken where
    /// it is met again. The fini arrays run in the reverse order.
    pub fn init_order(&self) -> Result<FVec<usize>, Error<'a>> {
        if self.next().is_some() {
            return Err(Error::Malformed("the closure is not complete"));
        }
        let mut out = FVec::try_with_capacity(self.entries.len())?;
        let mut seen = FSet::new();
        // (a walk on a list, not on the stack: how deep the needs go is the files' choice)
        let mut walk: FVec<(usize, usize)> = FVec::new();
        seen.try_insert(0)?;
        walk.try_push((0, 0))?;
        while let Some((module, at)) = walk.pop() {
            let need = self
                .entries
                .get(module)
                .and_then(|e| e.needed.as_ref())
                .and_then(|n| n.get(at));
            let Some(&name) = need else {
                out.try_push(module)?;
                continue;
            };
            walk.try_push((module, at.saturating_add(1)))?;
            // (none: a preloaded one)
            if let Some(dep) = self.index_of(name) {
                if !seen.contains(&dep) {
                    seen.try_insert(dep)?;
                    walk.try_push((dep, 0))?;
                }
            }
        }
        Ok(out)
    }
}
