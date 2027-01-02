//! `dynload`: the pure half of the dynamic loader (DL1). The loader in `libos.so` maps the modules and does every system call; this crate reads what it
//! mapped and says what to write.
//!
//! * [`ehdr`] and [`layout()`]: the checked header and the pieces a loader maps, RELRO a piece of its own;
//! * [`headers`]: the program headers a loader needs of a module (`PT_DYNAMIC`, `PT_TLS`);
//! * [`Object`]: a module's dynamic section, its symbols (`DT_GNU_HASH`, or `DT_HASH` for `libsys.so`) and their versions;
//! * [`resolve`] and [`relocate`]: binding over the modules in search order, and the relocations of one module;
//! * [`LoadOrder`]: the `DT_NEEDED` closure, breadth-first, and the order the init arrays run in;
//! * [`closure`], [`postorder`] and [`after`]: `dlopen`'s scopes and init order (DL7);
//! * [`static_tls`]: each module's TLS id and offset from `tp` (the arithmetic is `kshared::tls`'s).
//!
//! **The order a loader uses.** Map a module and [`Object::parse`] it; ask [`LoadOrder`] what is next until there is nothing; [`static_tls`] over the
//! modules in load order (`libsys.so`, preloaded, last); [`relocate`] each module once (a second time would add the base to a packed relocation twice;
//! `libos.so`, which the spawner relocated as a static PIE, takes [`Relative::Done`]);
//! make RELRO read-only; run the init arrays in [`LoadOrder::init_order`] (the program's `DT_PREINIT_ARRAY` first of all), and the fini arrays in the
//! reverse order, each array from its end.
//!
//! Every byte read here is the file's, which is data: a damaged one is an [`Error`], never a panic. The crate links no `alloc` of its own (what it
//! keeps is in `falloc`'s types, and a refusal is [`Error::NoMemory`]) and is `no_std` and `forbid(unsafe_code)`.
#![no_std]
#![forbid(unsafe_code)]
#![deny(clippy::large_stack_frames)]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects,
        clippy::panic,
        clippy::unreachable,
        clippy::undocumented_unsafe_blocks
    )
)]

mod image;
mod layout;
mod object;
mod order;
mod reloc;
mod scope;
mod tls;

pub use image::{headers, Headers, Segment};
pub use layout::{ehdr, layout, loads, Ehdr, Layout, Load, Piece, Source, EHDR, MAX_PHDRS};
pub use object::{Array, Object, Place, Symbol};
pub use order::{LoadOrder, Loaded};
pub use reloc::{relocate, resolve, Module, Relative, Words};
pub use scope::{after, closure, postorder};
pub use tls::{static_tls, StaticTls, TlsSlot};

use falloc::NoMemory;

/// Why a load cannot go on. The names are the module's own bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<'a> {
    NoMemory,
    /// A table or a header makes no sense.
    Malformed(&'static str),
    /// Something the loader does not do.
    Unsupported(&'static str),
    /// A relocation type the loader does not know (`R_RISCV_COPY` among them).
    Relocation {
        kind: u32,
    },
    /// No module defines the symbol, at that version.
    Missing {
        symbol: &'a [u8],
        version: Option<&'a [u8]>,
    },
}

impl From<NoMemory> for Error<'_> {
    fn from(_: NoMemory) -> Self {
        Error::NoMemory
    }
}

/// The little-endian integer of `N` bytes at `at`, if they are all there.
fn bytes<const N: usize>(b: &[u8], at: usize) -> Option<[u8; N]> {
    b.get(at..at.checked_add(N)?)?.try_into().ok()
}
fn half(b: &[u8], at: usize) -> Option<u16> {
    bytes(b, at).map(u16::from_le_bytes)
}
fn word(b: &[u8], at: usize) -> Option<u32> {
    bytes(b, at).map(u32::from_le_bytes)
}
fn xword(b: &[u8], at: usize) -> Option<u64> {
    bytes(b, at).map(u64::from_le_bytes)
}
