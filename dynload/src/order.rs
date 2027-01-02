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

/// The load order. Index 0 is the program; the libraries follow in the order to load them.
#[derive(Debug)]
pub struct LoadOrder<'a> {
    entries: FVec<Entry<'a>>,
    preloaded: FVec<&'a [u8]>,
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

    fn known(&self, name: &[u8]) -> bool {
        self.preloaded.contains(&name)
            || self
                .entries
                .iter()
                .skip(1)
                .any(|e| e.name == name || e.soname == Some(name))
    }

    /// The library [`LoadOrder::next`] named is loaded: its `DT_SONAME` and `DT_NEEDED`. A refusal changes nothing.
    pub fn loaded(
        &mut self,
        soname: Option<&'a [u8]>,
        needed: &[&'a [u8]],
    ) -> Result<(), Error<'a>> {
        if self.loaded >= self.entries.len() {
            return Err(Error::Malformed("a library nobody asked for"));
        }
        let mut mine = FVec::new();
        mine.try_extend_from_slice(needed)?;
        self.entries.try_reserve(needed.len())?;
        if let Some(e) = self.entries.get_mut(self.loaded) {
            e.soname = soname;
        }
        for &name in needed {
            if !self.known(name) {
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
        Ok(())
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
            let dep = self
                .entries
                .iter()
                .enumerate()
                .skip(1)
                .find(|(_, e)| e.name == name || e.soname == Some(name))
                .map(|(i, _)| i);
            // (none: a preloaded one)
            if let Some(dep) = dep {
                if !seen.contains(&dep) {
                    seen.try_insert(dep)?;
                    walk.try_push((dep, 0))?;
                }
            }
        }
        Ok(out)
    }
}
