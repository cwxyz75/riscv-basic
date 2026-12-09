//! Display names (OF6, INVARIANTS NM1): the label a process, thread, VMO, job, channel, port or timer may carry, so that a dump, `ps` or a debugger can
//! say "thread `rx` of `netd`" and not two numbers.
//!
//! **A name is for display only. It is not to be relied on as a kernel or OS mechanism for any other purpose**: not to identify, look up, authorise,
//! rate-limit, order, deduplicate, route or log-filter an object. Names are not unique, whoever holds the right to set one sets it, a program can set any
//! name it likes, and a name can be empty. The kernel keeps a name inside the object's record, reads it only to print it or to copy it out for
//! `object_get_info`'s NAME topic, and never decides anything by it.
//!
//! The type enforces it: [`DisplayName`] has no `PartialEq`, `Eq`, `Hash`, `Ord` or `Borrow`, and its only accessors are [`DisplayName::as_bytes`] and
//! `Display` (and the constructor that checks a name), so comparing two names or keying a map by one does not compile. The doctests below pin that; each
//! is a `compile_fail` test, so a change that derives `PartialEq` makes the first one stop failing, and the suite stops.
//!
//! ```compile_fail,E0369
//! // Comparing names does not compile (no `PartialEq`).
//! use kcore::name::DisplayName;
//! let a = DisplayName::default();
//! let b = DisplayName::default();
//! let _same = a == b;
//! ```
//!
//! ```compile_fail,E0599
//! // A name is not a map key (no `Ord`, no `Hash`).
//! use kcore::name::DisplayName;
//! let mut m = std::collections::BTreeMap::new();
//! m.insert(DisplayName::default(), 1);
//! ```
//!
//! ```compile_fail,E0599
//! // Nor a hash key.
//! use kcore::name::DisplayName;
//! let mut m = std::collections::HashMap::new();
//! m.insert(DisplayName::default(), 1);
//! ```
//!
//! ```compile_fail,E0277
//! // Nor sortable.
//! use kcore::name::DisplayName;
//! let mut v = vec![DisplayName::default(), DisplayName::default()];
//! v.sort();
//! ```
//!
//! ```compile_fail,E0277
//! // Nor borrowable as bytes or a str, which would give a lookup the comparison it needs.
//! use kcore::name::DisplayName;
//! fn needs_borrow<T: core::borrow::Borrow<[u8]>>(_: &T) {}
//! needs_borrow(&DisplayName::default());
//! ```
//!
//! The one thing that does compile is what a display needs:
//!
//! ```
//! use kcore::name::DisplayName;
//! let n = DisplayName::new(b"netd/rx").unwrap();
//! assert_eq!(n.as_bytes(), b"netd/rx");
//! assert_eq!(format!("{n}"), "netd/rx");
//! assert!(DisplayName::new(b"a\nb").is_err());
//! ```

use abi::name::MAX_BYTES;
use core::fmt;

/// Why a name was refused: it is longer than [`MAX_BYTES`], is not UTF-8, or has a control character or a character that could spoof a line of a dump
/// (`abi::name::is_valid`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidName;

/// A display name: at most 32 bytes of UTF-8 without control characters, stored inline (exactly 32 bytes, zero padded) in the object's record. A name
/// has no NUL (a control character), so the first zero byte ends it and no length is stored.
///
/// **For display only (NM1).** Read the module's text: this type deliberately cannot be compared, hashed, ordered or borrowed.
#[derive(Clone, Copy)]
pub struct DisplayName {
    bytes: [u8; MAX_BYTES],
}

impl DisplayName {
    /// The empty name, which every object starts with.
    pub const EMPTY: DisplayName = DisplayName {
        bytes: [0; MAX_BYTES],
    };

    /// The name `bytes`, or [`InvalidName`] (nothing is stored: a refused name leaves the object's name as it was, because the caller only replaces the
    /// name with a value this returned).
    pub fn new(bytes: &[u8]) -> Result<DisplayName, InvalidName> {
        if !abi::name::is_valid(bytes) {
            return Err(InvalidName);
        }
        let mut name = DisplayName::EMPTY;
        // (`is_valid` bounded the length by `MAX_BYTES`, and `get_mut` keeps even a wrong answer from panicking)
        let n = bytes.len().min(MAX_BYTES);
        if let (Some(dst), Some(src)) = (name.bytes.get_mut(..n), bytes.get(..n)) {
            dst.copy_from_slice(src);
        }
        Ok(name)
    }

    /// The name's bytes as four words (little-endian), for a cell that holds a name in atomics (the kernel's thread record, TTB1: a reader may see a name torn
    /// between an old one and a new one, which is allowed for a display name, NM1).
    pub fn to_words(&self) -> [u64; 4] {
        let mut w = [0u64; 4];
        for (i, word) in w.iter_mut().enumerate() {
            let mut b = [0u8; 8];
            if let Some(src) = self
                .bytes
                .get(i.saturating_mul(8)..i.saturating_mul(8).saturating_add(8))
            {
                b.copy_from_slice(src);
            }
            *word = u64::from_le_bytes(b);
        }
        w
    }

    /// The name of [`DisplayName::to_words`]'s words. Words that do not make a valid name (a torn read of two names) make a name that is displayed as it is: the type's
    /// own invariant (valid UTF-8) is restored by cutting at the first byte that breaks it.
    pub fn from_words(w: [u64; 4]) -> DisplayName {
        let mut bytes = [0u8; MAX_BYTES];
        for (i, word) in w.iter().enumerate() {
            let b = word.to_le_bytes();
            if let Some(dst) =
                bytes.get_mut(i.saturating_mul(8)..i.saturating_mul(8).saturating_add(8))
            {
                dst.copy_from_slice(&b);
            }
        }
        // (a name is cut at its first zero; a torn one that is not valid UTF-8 is cut where it stops being)
        let n = bytes.iter().position(|&b| b == 0).unwrap_or(MAX_BYTES);
        let valid = match core::str::from_utf8(bytes.get(..n).unwrap_or(&[])) {
            Ok(_) => n,
            Err(e) => e.valid_up_to(),
        };
        if let Some(rest) = bytes.get_mut(valid..) {
            rest.fill(0);
        }
        DisplayName { bytes }
    }

    /// The name's bytes, for display and for copying out (`object_get_info`'s NAME topic). Never compare them to decide anything (NM1).
    pub fn as_bytes(&self) -> &[u8] {
        let n = self.bytes.iter().position(|&b| b == 0).unwrap_or(MAX_BYTES);
        self.bytes.get(..n).unwrap_or(&[])
    }
}

impl Default for DisplayName {
    fn default() -> DisplayName {
        DisplayName::EMPTY
    }
}

impl fmt::Display for DisplayName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // (a name is valid UTF-8 by construction; the fallback prints nothing rather than panic in a dump)
        f.write_str(core::str::from_utf8(self.as_bytes()).unwrap_or(""))
    }
}

impl fmt::Debug for DisplayName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(core::str::from_utf8(self.as_bytes()).unwrap_or(""), f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_name_holds_what_it_was_given() {
        for n in [&b""[..], b"a", b"netd/rx", &[b'q'; MAX_BYTES]] {
            let d = DisplayName::new(n).unwrap();
            assert_eq!(d.as_bytes(), n);
        }
        assert!(DisplayName::default().as_bytes().is_empty());
    }

    #[test]
    fn a_refused_name_makes_nothing() {
        for bad in [
            &[b'a'; MAX_BYTES + 1][..],
            b"\n",
            b"x\0",
            b"\xff",
            b"\x1b[0m",
        ] {
            assert!(DisplayName::new(bad).is_err());
        }
    }
}
