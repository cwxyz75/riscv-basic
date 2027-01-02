//! Binding over the modules in search order, and the relocations of one module (`-z now`: all of them at load).

use crate::object::{Object, Place, Symbol};
use crate::tls::TlsSlot;
use crate::{xword, Error};
use core::borrow::Borrow;
use kshared::tls::DTPREL_BIAS;

const R_RISCV_NONE: u32 = 0;
const R_RISCV_RELATIVE: u32 = 3;
const R_RISCV_64: u32 = 2;
const R_RISCV_JUMP_SLOT: u32 = 5;
const R_RISCV_TLS_DTPMOD64: u32 = 7;
const R_RISCV_TLS_DTPREL64: u32 = 9;
const R_RISCV_TLS_TPREL64: u32 = 11;

/// A loaded module. A slice of them is in **search order**: the program, its `DT_NEEDED` closure breadth-first, then what is preloaded.
#[derive(Debug)]
pub struct Module<'a> {
    pub object: Object<'a>,
    /// Where link address 0 is.
    pub base: u64,
    /// Its static TLS, if it has a `PT_TLS`.
    pub tls: Option<TlsSlot>,
}

/// The writable words of the module being relocated, by link address. `None` and `false`: the 8 bytes are not all in a writable segment. A word
/// need not be aligned (a pointer in packed data is relocated where it is), so an implementation reads and writes it as bytes.
pub trait Words {
    fn read(&self, vaddr: u64) -> Option<u64>;
    fn write(&mut self, vaddr: u64, value: u64) -> bool;
}

/// Whether a module's relative relocations (`DT_RELR` and `R_RISCV_RELATIVE`) are still to be applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relative {
    Apply,
    /// Somebody else applied them: `libos.so`, which the spawner relocates as any static PIE. A second time would add the base to a packed word
    /// twice. The symbolic and TLS relocations are still made.
    Done,
}

/// The first definition of `name` at `version` in search order: the module's index and the symbol.
pub fn resolve<'a, M: Borrow<Module<'a>>>(
    modules: &[M],
    name: &[u8],
    version: Option<&[u8]>,
) -> Result<Option<(usize, Symbol<'a>)>, Error<'a>> {
    for (i, m) in modules.iter().map(Borrow::borrow).enumerate() {
        if let Some(s) = m.object.lookup(name, version)? {
            return Ok(Some((i, s)));
        }
    }
    Ok(None)
}

const OUTSIDE: Error<'static> = Error::Malformed("a relocation outside the writable segments");
const NOT_TLS: Error<'static> = Error::Malformed("a TLS relocation of what is not TLS");
const NOT_DATA: Error<'static> = Error::Malformed("an address relocation of a TLS symbol");

/// What the symbol of a relocation is bound to: the defining module and the symbol, or nothing (an undefined weak one).
fn bind<'a, M: Borrow<Module<'a>>>(
    modules: &[M],
    which: usize,
    index: u32,
) -> Result<Option<(usize, Symbol<'a>)>, Error<'a>> {
    let module: &Module<'a> = modules
        .get(which)
        .ok_or(Error::Malformed("no such module"))?
        .borrow();
    let object = &module.object;
    let s = object.symbol(index)?;
    if s.own() {
        return Ok(Some((which, s)));
    }
    let version = object.wanted(index)?;
    match resolve(modules, s.name, version)? {
        Some(found) => Ok(Some(found)),
        None if s.weak() => Ok(None),
        None => Err(Error::Missing {
            symbol: s.name,
            version,
        }),
    }
}

/// The value of one `R_RISCV_*` relocation of module `which` against symbol `index`.
fn value<'a, M: Borrow<Module<'a>>>(
    modules: &[M],
    which: usize,
    kind: u32,
    index: u32,
    addend: u64,
) -> Result<u64, Error<'a>> {
    let module: &Module<'a> = modules
        .get(which)
        .ok_or(Error::Malformed("no such module"))?
        .borrow();
    match kind {
        R_RISCV_RELATIVE if index == 0 => Ok(module.base.wrapping_add(addend)),
        R_RISCV_RELATIVE => Err(Error::Malformed("a relative relocation with a symbol")),
        R_RISCV_64 | R_RISCV_JUMP_SLOT => {
            if index == 0 {
                return Ok(addend);
            }
            let Some((d, s)) = bind(modules, which, index)? else {
                return Ok(addend); // (an undefined weak symbol is 0)
            };
            let value = match s.place() {
                Place::Module(v) => modules.get(d).ok_or(OUTSIDE)?.borrow().base.wrapping_add(v),
                Place::Absolute(v) => v,
                Place::Tls(_) => return Err(NOT_DATA),
                Place::Indirect(_) => return Err(Error::Unsupported("an indirect function")),
            };
            Ok(value.wrapping_add(addend))
        }
        R_RISCV_TLS_DTPMOD64 | R_RISCV_TLS_DTPREL64 | R_RISCV_TLS_TPREL64 => {
            // (with no symbol: the module's own block, as for its local symbols)
            let (d, offset) = if index == 0 {
                (which, 0)
            } else {
                match bind(modules, which, index)? {
                    Some((d, s)) => match s.place() {
                        Place::Tls(v) => (d, v),
                        _ => return Err(NOT_TLS),
                    },
                    // (an undefined weak symbol: every word about it is 0, as glibc leaves them. The address code makes of them is not
                    // null, so a test of it does not work for a thread-local symbol.)
                    None => return Ok(0),
                }
            };
            let slot = modules.get(d).and_then(|m| m.borrow().tls).ok_or(NOT_TLS)?;
            let offset = offset.wrapping_add(addend);
            Ok(match kind {
                R_RISCV_TLS_DTPMOD64 => slot.id,
                R_RISCV_TLS_DTPREL64 => offset.wrapping_sub(DTPREL_BIAS as u64),
                // (initial-exec code of a module that is not in the static TLS)
                _ => slot
                    .offset
                    .ok_or(Error::Unsupported("initial-exec TLS in a loaded module"))?
                    .wrapping_add(offset),
            })
        }
        kind => Err(Error::Relocation { kind }),
    }
}

/// `DT_RELR`: an even entry is the address of a word to relocate; an odd one a bitmap of which of the 63 words after the last are. The addend is
/// the word's content. The addresses go up, so no word gets the base twice.
fn packed<'a>(table: &[u8], base: u64, words: &mut impl Words) -> Result<(), Error<'a>> {
    const BAD: Error<'static> = Error::Malformed("the packed relocations");
    let mut next: Option<u64> = None; // the word a bitmap's first bit is about
    let mut add = |at: u64| -> Result<(), Error<'static>> {
        let w = words.read(at).ok_or(OUTSIDE)?;
        words
            .write(at, base.wrapping_add(w))
            .then_some(())
            .ok_or(OUTSIDE)
    };
    for e in table.as_chunks::<8>().0 {
        let entry = xword(e, 0).ok_or(BAD)?;
        if entry & 1 == 0 {
            if next.is_some_and(|n| entry < n) {
                return Err(BAD);
            }
            add(entry)?;
            next = Some(entry.checked_add(8).ok_or(BAD)?);
        } else {
            let first = next.ok_or(BAD)?;
            let (mut at, mut bits) = (first, entry >> 1);
            while bits != 0 {
                if bits & 1 != 0 {
                    add(at)?;
                }
                bits >>= 1;
                at = at.checked_add(8).ok_or(BAD)?;
            }
            next = Some(first.checked_add(63 * 8).ok_or(BAD)?);
        }
    }
    Ok(())
}

/// Relocate module `which`: its packed table, `DT_RELA` and `DT_JMPREL`, once. An error leaves the words partly written, and the load is over.
pub fn relocate<'a, M: Borrow<Module<'a>>>(
    modules: &[M],
    which: usize,
    words: &mut impl Words,
    relative: Relative,
) -> Result<(), Error<'a>> {
    const BAD: Error<'static> = Error::Malformed("the relocations");
    let module: &Module<'a> = modules
        .get(which)
        .ok_or(Error::Malformed("no such module"))?
        .borrow();
    if relative == Relative::Apply {
        packed(module.object.relr, module.base, words)?;
    }
    for table in [module.object.rela, module.object.jmprel] {
        for e in table.as_chunks::<24>().0 {
            let (Some(at), Some(info), Some(addend)) = (xword(e, 0), xword(e, 8), xword(e, 16))
            else {
                return Err(BAD);
            };
            // (the type in the low half, the symbol in the high)
            let kind = info as u32;
            if kind == R_RISCV_NONE || (relative == Relative::Done && kind == R_RISCV_RELATIVE) {
                continue;
            }
            let v = value(modules, which, kind, (info >> 32) as u32, addend)?;
            if !words.write(at, v) {
                return Err(OUTSIDE);
            }
        }
    }
    Ok(())
}
