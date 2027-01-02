//! A module's dynamic section and what it points at: the symbols, the two hash tables, the versions, the relocation tables and the init arrays.

use crate::image::{rest, Segment};
use crate::{half, word, xword, Error};
use falloc::FVec;

const DT_NULL: u64 = 0;
const DT_NEEDED: u64 = 1;
const DT_PLTRELSZ: u64 = 2;
const DT_HASH: u64 = 4;
const DT_STRTAB: u64 = 5;
const DT_SYMTAB: u64 = 6;
const DT_RELA: u64 = 7;
const DT_RELASZ: u64 = 8;
const DT_RELAENT: u64 = 9;
const DT_STRSZ: u64 = 10;
const DT_SYMENT: u64 = 11;
const DT_INIT: u64 = 12;
const DT_FINI: u64 = 13;
const DT_SONAME: u64 = 14;
const DT_REL: u64 = 17;
const DT_RELSZ: u64 = 18;
const DT_PLTREL: u64 = 20;
const DT_TEXTREL: u64 = 22;
const DT_JMPREL: u64 = 23;
const DT_INIT_ARRAY: u64 = 25;
const DT_FINI_ARRAY: u64 = 26;
const DT_INIT_ARRAYSZ: u64 = 27;
const DT_FINI_ARRAYSZ: u64 = 28;
const DT_FLAGS: u64 = 30;
const DT_PREINIT_ARRAY: u64 = 32;
const DT_PREINIT_ARRAYSZ: u64 = 33;
const DT_RELRSZ: u64 = 35;
const DT_RELR: u64 = 36;
const DT_RELRENT: u64 = 37;
const DT_GNU_HASH: u64 = 0x6fff_fef5;
const DT_VERSYM: u64 = 0x6fff_fff0;
const DT_VERDEF: u64 = 0x6fff_fffc;
const DT_VERDEFNUM: u64 = 0x6fff_fffd;
const DT_VERNEED: u64 = 0x6fff_fffe;
const DT_VERNEEDNUM: u64 = 0x6fff_ffff;
const DF_TEXTREL: u64 = 4;

const SYM: usize = 24;
const STB_LOCAL: u8 = 0;
const STB_GLOBAL: u8 = 1;
const STB_WEAK: u8 = 2;
const STB_GNU_UNIQUE: u8 = 10;
const STT_TLS: u8 = 6;
const STT_GNU_IFUNC: u8 = 10;
const STV_DEFAULT: u8 = 0;
const STV_PROTECTED: u8 = 3;
const SHN_UNDEF: u16 = 0;
const SHN_ABS: u16 = 0xfff1;
/// A `DT_VERSYM` word's bit: the definition is not the default one (`name@V`, not `name@@V`).
const VERSYM_HIDDEN: u16 = 0x8000;

/// A dynamic symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Symbol<'a> {
    pub name: &'a [u8],
    /// A link address; for a TLS symbol, the offset in the module's block.
    pub value: u64,
    pub size: u64,
    info: u8,
    other: u8,
    pub(crate) shndx: u16,
}

/// What a symbol's value means: what `dlsym` and a relocation make an address of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// From the module's base.
    Module(u64),
    /// As it is (`SHN_ABS`).
    Absolute(u64),
    /// An offset in the module's TLS block.
    Tls(u64),
    /// An indirect function's resolver, from the module's base: not the function. The loader does not run resolvers.
    Indirect(u64),
}

impl Symbol<'_> {
    pub fn place(&self) -> Place {
        if self.kind() == STT_TLS {
            Place::Tls(self.value)
        } else if self.kind() == STT_GNU_IFUNC {
            Place::Indirect(self.value)
        } else if self.shndx == SHN_ABS {
            Place::Absolute(self.value)
        } else {
            Place::Module(self.value)
        }
    }
    fn kind(&self) -> u8 {
        self.info & 0xf
    }
    fn bind(&self) -> u8 {
        self.info >> 4
    }
    pub(crate) fn weak(&self) -> bool {
        self.bind() == STB_WEAK
    }
    pub(crate) fn defined(&self) -> bool {
        self.shndx != SHN_UNDEF
    }
    /// Does a reference to it from its own module bind to it, whatever other modules define?
    pub(crate) fn own(&self) -> bool {
        self.bind() == STB_LOCAL || (self.defined() && self.other & 3 != STV_DEFAULT)
    }
    /// May other modules bind to it?
    fn exported(&self) -> bool {
        self.defined()
            && matches!(self.bind(), STB_GLOBAL | STB_WEAK | STB_GNU_UNIQUE)
            && matches!(self.other & 3, STV_DEFAULT | STV_PROTECTED)
    }
}

/// An init or fini array: `count` function addresses at link address `vaddr`, to be read **after** the module is relocated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Array {
    pub vaddr: u64,
    pub count: u64,
}

#[derive(Debug, Clone, Copy)]
enum Hash<'a> {
    Gnu(&'a [u8]),
    SysV(&'a [u8]),
}

/// A parsed module. It borrows the read-only segments and copies nothing of them.
#[derive(Debug)]
pub struct Object<'a> {
    symtab: &'a [u8],
    strtab: &'a [u8],
    hash: Hash<'a>,
    versym: Option<&'a [u8]>,
    /// The versions this module defines and needs: a `DT_VERSYM` index and its name.
    versions: FVec<(u16, &'a [u8])>,
    pub(crate) rela: &'a [u8],
    pub(crate) jmprel: &'a [u8],
    pub(crate) relr: &'a [u8],
    needed: FVec<&'a [u8]>,
    soname: Option<&'a [u8]>,
    init: Option<Array>,
    fini: Option<Array>,
    preinit: Option<Array>,
}

const BAD: Error<'static> = Error::Malformed("the dynamic section");
const BAD_SYM: Error<'static> = Error::Malformed("a symbol");
const BAD_VER: Error<'static> = Error::Malformed("the version tables");

/// The NUL-ended string at `at`.
fn string(strtab: &[u8], at: u64) -> Option<&[u8]> {
    let s = strtab.get(usize::try_from(at).ok()?..)?;
    s.get(..s.iter().position(|&c| c == 0)?)
}

/// `size` bytes at link address `vaddr`, a whole number of `entry`-byte records.
fn table<'a>(
    image: &[Segment<'a>],
    vaddr: Option<u64>,
    size: u64,
    entry: u64,
) -> Result<&'a [u8], Error<'a>> {
    if size == 0 {
        return Ok(&[]);
    }
    let size_ok = size.checked_rem(entry) == Some(0);
    vaddr
        .filter(|_| size_ok)
        .and_then(|v| rest(image, v))
        .and_then(|b| b.get(..usize::try_from(size).ok()?))
        .ok_or(BAD)
}

fn array<'a>(vaddr: Option<u64>, size: u64) -> Result<Option<Array>, Error<'a>> {
    match vaddr {
        _ if size == 0 => Ok(None),
        Some(vaddr)
            if vaddr.is_multiple_of(8)
                && size.is_multiple_of(8)
                && vaddr.checked_add(size).is_some() =>
        {
            Ok(Some(Array {
                vaddr,
                count: size / 8,
            }))
        }
        _ => Err(BAD),
    }
}

impl<'a> Object<'a> {
    /// Parse a module: `image` its read-only segments, `dynamic` the bytes of its `PT_DYNAMIC`, as in the file (not relocated).
    pub fn parse(image: &[Segment<'a>], dynamic: &[u8]) -> Result<Object<'a>, Error<'a>> {
        // (the tags' values; `None`: not there)
        let (mut symtab, mut strtab, mut strsz) = (None, None, 0);
        let (mut hash, mut gnu_hash, mut soname) = (None, None, None);
        let (mut rela, mut relasz, mut jmprel, mut pltrelsz) = (None, 0, None, 0);
        let (mut relr, mut relrsz) = (None, 0);
        let (mut versym, mut verdef, mut verdefnum) = (None, None, 0);
        let (mut verneed, mut verneednum) = (None, 0);
        let (mut init, mut initsz, mut fini, mut finisz) = (None, 0, None, 0);
        let (mut preinit, mut preinitsz) = (None, 0);
        let mut needed_at: FVec<u64> = FVec::new();
        let mut terminated = false;
        for e in dynamic.as_chunks::<16>().0 {
            let (Some(tag), Some(v)) = (xword(e, 0), xword(e, 8)) else {
                return Err(BAD);
            };
            match tag {
                DT_NULL => {
                    terminated = true;
                    break;
                }
                DT_NEEDED => needed_at.try_push(v)?,
                DT_SONAME => soname = Some(v),
                DT_SYMTAB => symtab = Some(v),
                DT_STRTAB => strtab = Some(v),
                DT_STRSZ => strsz = v,
                DT_SYMENT if v != SYM as u64 => return Err(BAD),
                DT_HASH => hash = Some(v),
                DT_GNU_HASH => gnu_hash = Some(v),
                DT_RELA => rela = Some(v),
                DT_RELASZ => relasz = v,
                DT_RELAENT if v != 24 => return Err(BAD),
                DT_JMPREL => jmprel = Some(v),
                DT_PLTRELSZ => pltrelsz = v,
                DT_PLTREL if v != DT_RELA => return Err(Error::Unsupported("DT_REL relocations")),
                DT_RELR => relr = Some(v),
                DT_RELRSZ => relrsz = v,
                DT_RELRENT if v != 8 => return Err(BAD),
                DT_REL | DT_RELSZ => return Err(Error::Unsupported("DT_REL relocations")),
                DT_TEXTREL => return Err(Error::Unsupported("text relocations")),
                DT_FLAGS if v & DF_TEXTREL != 0 => {
                    return Err(Error::Unsupported("text relocations"))
                }
                // (a function run by the old rule would be left out silently: the toolchain's startup files use the arrays)
                DT_INIT | DT_FINI => return Err(Error::Unsupported("DT_INIT and DT_FINI")),
                DT_INIT_ARRAY => init = Some(v),
                DT_INIT_ARRAYSZ => initsz = v,
                DT_FINI_ARRAY => fini = Some(v),
                DT_FINI_ARRAYSZ => finisz = v,
                DT_PREINIT_ARRAY => preinit = Some(v),
                DT_PREINIT_ARRAYSZ => preinitsz = v,
                DT_VERSYM => versym = Some(v),
                DT_VERDEF => verdef = Some(v),
                DT_VERDEFNUM => verdefnum = v,
                DT_VERNEED => verneed = Some(v),
                DT_VERNEEDNUM => verneednum = v,
                _ => {}
            }
        }
        if !terminated {
            return Err(BAD);
        }
        let strtab = table(image, strtab, strsz, 1)?;
        let symtab = symtab.and_then(|v| rest(image, v)).ok_or(BAD)?;
        let hash = match (gnu_hash, hash) {
            (Some(v), _) => Hash::Gnu(rest(image, v).ok_or(BAD)?),
            (None, Some(v)) => Hash::SysV(rest(image, v).ok_or(BAD)?),
            (None, None) => return Err(Error::Unsupported("no hash table")),
        };
        let versym = match versym {
            Some(v) => Some(rest(image, v).ok_or(BAD_VER)?),
            None => None,
        };
        let mut versions = FVec::new();
        if let Some(v) = verdef {
            defined_versions(
                rest(image, v).ok_or(BAD_VER)?,
                verdefnum,
                strtab,
                &mut versions,
            )?;
        }
        if let Some(v) = verneed {
            needed_versions(
                rest(image, v).ok_or(BAD_VER)?,
                verneednum,
                strtab,
                &mut versions,
            )?;
        }
        let mut needed = FVec::try_with_capacity(needed_at.len())?;
        for &at in needed_at.iter() {
            needed.try_push(string(strtab, at).ok_or(BAD)?)?;
        }
        let soname = match soname {
            Some(at) => Some(string(strtab, at).ok_or(BAD)?),
            None => None,
        };
        Ok(Object {
            symtab,
            strtab,
            hash,
            versym,
            versions,
            rela: table(image, rela, relasz, 24)?,
            jmprel: table(image, jmprel, pltrelsz, 24)?,
            relr: table(image, relr, relrsz, 8)?,
            needed,
            soname,
            init: array(init, initsz)?,
            fini: array(fini, finisz)?,
            preinit: array(preinit, preinitsz)?,
        })
    }

    /// The names of `DT_NEEDED`, in order.
    pub fn needed(&self) -> &[&'a [u8]] {
        &self.needed
    }
    pub fn soname(&self) -> Option<&'a [u8]> {
        self.soname
    }
    pub fn init_array(&self) -> Option<Array> {
        self.init
    }
    pub fn fini_array(&self) -> Option<Array> {
        self.fini
    }
    /// The program's `DT_PREINIT_ARRAY`, run before any module's init array.
    pub fn preinit_array(&self) -> Option<Array> {
        self.preinit
    }

    /// Symbol `index` of the dynamic symbol table.
    pub fn symbol(&self, index: u32) -> Result<Symbol<'a>, Error<'a>> {
        let at = (index as usize).checked_mul(SYM).ok_or(BAD_SYM)?;
        let s = self
            .symtab
            .get(at..)
            .and_then(|s| s.get(..SYM))
            .ok_or(BAD_SYM)?;
        let (Some(name), Some(shndx), Some(value), Some(size), &[_, _, _, _, info, other, ..]) =
            (word(s, 0), half(s, 6), xword(s, 8), xword(s, 16), s)
        else {
            return Err(BAD_SYM);
        };
        Ok(Symbol {
            name: string(self.strtab, u64::from(name)).ok_or(BAD_SYM)?,
            value,
            size,
            info,
            other,
            shndx,
        })
    }

    /// `DT_VERSYM`'s word for symbol `index`, if the module has versions.
    fn versym(&self, index: u32) -> Result<Option<u16>, Error<'a>> {
        let Some(t) = self.versym else {
            return Ok(None);
        };
        let at = (index as usize).checked_mul(2).ok_or(BAD_VER)?;
        half(t, at).map(Some).ok_or(BAD_VER)
    }

    fn version_name(&self, index: u16) -> Option<&'a [u8]> {
        self.versions.iter().find(|v| v.0 == index).map(|v| v.1)
    }

    /// The version a reference through symbol `index` asks for (`None`: any, that is the default one).
    pub(crate) fn wanted(&self, index: u32) -> Result<Option<&'a [u8]>, Error<'a>> {
        match self.versym(index)?.map(|v| v & !VERSYM_HIDDEN) {
            None | Some(0 | 1) => Ok(None),
            Some(v) => self.version_name(v).map(Some).ok_or(BAD_VER),
        }
    }

    /// Is symbol `index` a definition of `name` that a reference asking for `version` binds to? A versioned reference binds only to that version (a
    /// module without versions has none); an unversioned one to an unversioned definition or to the default version.
    fn matches(
        &self,
        index: u32,
        name: &[u8],
        version: Option<&[u8]>,
    ) -> Result<Option<Symbol<'a>>, Error<'a>> {
        let s = self.symbol(index)?;
        if !s.exported() || s.name != name {
            return Ok(None);
        }
        let v = self.versym(index)?;
        let ok = match (version, v) {
            (None, None) => true,
            (None, Some(v)) => v != 0 && v & VERSYM_HIDDEN == 0,
            (Some(_), None) => false,
            (Some(w), Some(v)) => {
                let i = v & !VERSYM_HIDDEN;
                i > 1 && self.version_name(i) == Some(w)
            }
        };
        Ok(ok.then_some(s))
    }

    /// How many entries the dynamic symbol table has: what the hash table says (`DT_HASH` counts them; `DT_GNU_HASH` ends at the last chain's end).
    fn symbols(&self) -> Result<u32, Error<'a>> {
        const BAD_HASH: Error<'static> = Error::Malformed("the hash table");
        let t = match self.hash {
            Hash::SysV(t) => return word(t, 4).ok_or(BAD_HASH),
            Hash::Gnu(t) => t,
        };
        let field = |at: usize| word(t, at).ok_or(BAD_HASH);
        let (buckets, first, bloom) = (field(0)?, field(4)?, field(8)?);
        let bucket_at = (bloom as usize)
            .checked_mul(8)
            .and_then(|n| n.checked_add(16))
            .ok_or(BAD_HASH)?;
        let chain_at = (buckets as usize)
            .checked_mul(4)
            .and_then(|n| n.checked_add(bucket_at))
            .ok_or(BAD_HASH)?;
        let mut last = 0;
        for b in 0..buckets as usize {
            let at = b
                .checked_mul(4)
                .and_then(|o| o.checked_add(bucket_at))
                .ok_or(BAD_HASH)?;
            last = last.max(field(at)?);
        }
        if last < first {
            return Ok(first);
        }
        // (ends at the chain's last word, or where the table's bytes do)
        loop {
            let at = (last.checked_sub(first).ok_or(BAD_HASH)? as usize)
                .checked_mul(4)
                .and_then(|o| o.checked_add(chain_at))
                .ok_or(BAD_HASH)?;
            let end = field(at)? & 1 != 0;
            last = last.checked_add(1).ok_or(BAD_HASH)?;
            if end {
                return Ok(last);
            }
        }
    }

    /// The exported symbol with the greatest value at or below `vaddr` (a link address), for `dladdr`: code and data of the module, never a
    /// thread-local's offset or an absolute value. It is a walk of the symbol table.
    pub fn nearest(&self, vaddr: u64) -> Result<Option<Symbol<'a>>, Error<'a>> {
        let mut best: Option<Symbol<'a>> = None;
        for i in 1..self.symbols()? {
            let s = self.symbol(i)?;
            let value = match s.place() {
                Place::Module(v) if s.exported() && !s.name.is_empty() => v,
                _ => continue,
            };
            if value <= vaddr && best.is_none_or(|b| b.value < value) {
                best = Some(s);
            }
        }
        Ok(best)
    }

    /// The module's definition of `name` for a reference that asks for `version`.
    pub fn lookup(
        &self,
        name: &[u8],
        version: Option<&[u8]>,
    ) -> Result<Option<Symbol<'a>>, Error<'a>> {
        match self.hash {
            Hash::Gnu(t) => self.lookup_gnu(t, name, version),
            Hash::SysV(t) => self.lookup_sysv(t, name, version),
        }
    }

    /// `DT_GNU_HASH`: the header, a Bloom filter of 64-bit words, the buckets and the chain words of the symbols from `symoffset` on.
    fn lookup_gnu(
        &self,
        t: &'a [u8],
        name: &[u8],
        version: Option<&[u8]>,
    ) -> Result<Option<Symbol<'a>>, Error<'a>> {
        const BAD_HASH: Error<'static> = Error::Malformed("the GNU hash table");
        let field = |at| word(t, at).ok_or(BAD_HASH);
        let (buckets, first, bloom, shift) = (field(0)?, field(4)?, field(8)?, field(12)?);
        if buckets == 0 || bloom == 0 {
            return Err(BAD_HASH);
        }
        let h = name.iter().fold(5381u32, |h, &c| {
            h.wrapping_mul(33).wrapping_add(u32::from(c))
        });
        // (`bloom` and `buckets` are not zero; the offsets are checked)
        let at = |base: usize, i: u32, size: usize| {
            (i as usize)
                .checked_mul(size)
                .and_then(|o| o.checked_add(base))
                .ok_or(BAD_HASH)
        };
        let filter =
            xword(t, at(16, (h / 64).checked_rem(bloom).ok_or(BAD_HASH)?, 8)?).ok_or(BAD_HASH)?;
        let mask = 1u64.wrapping_shl(h) | 1u64.wrapping_shl(h.wrapping_shr(shift));
        if filter & mask != mask {
            return Ok(None);
        }
        let bucket_at = at(16, bloom, 8)?;
        let chain_at = at(bucket_at, buckets, 4)?;
        let mut i = field(at(bucket_at, h.checked_rem(buckets).ok_or(BAD_HASH)?, 4)?)?;
        if i < first {
            return Ok(None); // (an empty bucket is 0)
        }
        // (ends at the chain's last word, or where the table's bytes do)
        loop {
            let c = field(at(chain_at, i.checked_sub(first).ok_or(BAD_HASH)?, 4)?)?;
            if c | 1 == h | 1 {
                if let Some(s) = self.matches(i, name, version)? {
                    return Ok(Some(s));
                }
            }
            if c & 1 != 0 {
                return Ok(None);
            }
            i = i.checked_add(1).ok_or(BAD_HASH)?;
        }
    }

    /// `DT_HASH`: the counts, the buckets and one chain link for each symbol.
    fn lookup_sysv(
        &self,
        t: &'a [u8],
        name: &[u8],
        version: Option<&[u8]>,
    ) -> Result<Option<Symbol<'a>>, Error<'a>> {
        const BAD_HASH: Error<'static> = Error::Malformed("the hash table");
        let entry = |i: usize| i.checked_mul(4).and_then(|at| word(t, at)).ok_or(BAD_HASH);
        let (buckets, chains) = (entry(0)?, entry(1)?);
        // (both counts are the file's: the table they describe must be there, which bounds the walk below by the file's size)
        let words = u64::from(buckets)
            .checked_add(u64::from(chains))
            .and_then(|n| n.checked_add(2));
        if words.is_none_or(|n| n > (t.len() / 4) as u64) {
            return Err(BAD_HASH);
        }
        let h = name.iter().fold(0u32, |h, &c| {
            let h = h.wrapping_shl(4).wrapping_add(u32::from(c));
            (h ^ ((h & 0xf000_0000) >> 24)) & 0x0fff_ffff
        });
        let bucket = h.checked_rem(buckets).ok_or(BAD_HASH)? as usize;
        let mut i = entry(bucket.checked_add(2).ok_or(BAD_HASH)?)?;
        // (a chain names each symbol once at most: more steps than there are symbols is a cycle)
        for _ in 0..chains {
            if i == 0 {
                return Ok(None);
            }
            if let Some(s) = self.matches(i, name, version)? {
                return Ok(Some(s));
            }
            let link = (i as usize)
                .checked_add(buckets as usize)
                .and_then(|l| l.checked_add(2))
                .ok_or(BAD_HASH)?;
            i = entry(link)?;
        }
        if i == 0 {
            Ok(None)
        } else {
            Err(BAD_HASH)
        }
    }
}

/// `DT_VERDEF`: a chain of definitions, each with its index and (first) name.
fn defined_versions<'a>(
    t: &[u8],
    count: u64,
    strtab: &'a [u8],
    out: &mut FVec<(u16, &'a [u8])>,
) -> Result<(), Error<'a>> {
    let mut at = 0usize;
    for _ in 0..count {
        let (Some(index), Some(aux), Some(next)) = (
            half(t, at.checked_add(4).ok_or(BAD_VER)?),
            word(t, at.checked_add(12).ok_or(BAD_VER)?),
            word(t, at.checked_add(16).ok_or(BAD_VER)?),
        ) else {
            return Err(BAD_VER);
        };
        let aux = at.checked_add(aux as usize).ok_or(BAD_VER)?;
        let name = word(t, aux)
            .and_then(|n| string(strtab, u64::from(n)))
            .ok_or(BAD_VER)?;
        out.try_push((index, name))?;
        // (forward only, so the walk is as long as the table at most)
        if next == 0 {
            break;
        }
        at = at.checked_add(next as usize).ok_or(BAD_VER)?;
    }
    Ok(())
}

/// `DT_VERNEED`: a chain of files, each with a chain of the versions needed of it; `vna_other` is the index `DT_VERSYM` uses.
fn needed_versions<'a>(
    t: &[u8],
    count: u64,
    strtab: &'a [u8],
    out: &mut FVec<(u16, &'a [u8])>,
) -> Result<(), Error<'a>> {
    let mut at = 0usize;
    // (entries in all: a table of overlapping chains cannot be walked for longer than it is long)
    let mut left = t.len() / 16;
    for _ in 0..count {
        let (Some(versions), Some(aux), Some(next)) = (
            half(t, at.checked_add(2).ok_or(BAD_VER)?),
            word(t, at.checked_add(8).ok_or(BAD_VER)?),
            word(t, at.checked_add(12).ok_or(BAD_VER)?),
        ) else {
            return Err(BAD_VER);
        };
        let mut a = at.checked_add(aux as usize).ok_or(BAD_VER)?;
        for _ in 0..versions {
            left = left.checked_sub(1).ok_or(BAD_VER)?;
            let (Some(index), Some(name), Some(next)) = (
                half(t, a.checked_add(6).ok_or(BAD_VER)?),
                word(t, a.checked_add(8).ok_or(BAD_VER)?),
                word(t, a.checked_add(12).ok_or(BAD_VER)?),
            ) else {
                return Err(BAD_VER);
            };
            let name = string(strtab, u64::from(name)).ok_or(BAD_VER)?;
            out.try_push((index & !VERSYM_HIDDEN, name))?;
            if next == 0 {
                break;
            }
            a = a.checked_add(next as usize).ok_or(BAD_VER)?;
        }
        if next == 0 {
            break;
        }
        at = at.checked_add(next as usize).ok_or(BAD_VER)?;
    }
    Ok(())
}
