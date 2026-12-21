//! `FString`: UTF-8 text in a `String` that is never grown by an infallible call, every allocation in a `try_*` call (FA1), and [`try_format!`](crate::try_format): formatted text
//! appended with room made before each write.
//!
//! ```compile_fail
//! let mut s = falloc::FString::new();
//! s.push_str("x");
//! ```
//!
//! ```
//! let mut s = falloc::FString::new();
//! falloc::try_format!(&mut s, "{}-{:02}", "ab", 7).unwrap();
//! s.try_push_str("!").unwrap();
//! assert_eq!(&*s, "ab-07!");
//! ```

use crate::NoMemory;
use alloc::string::String;
use core::borrow::Borrow;
use core::fmt;
use core::ops::Deref;

/// A string that can say no. A `String` inside, so `as_str` is free and the UTF-8 is the standard library's; only `try_*` calls grow it.
#[derive(Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct FString(String);

impl FString {
    pub const fn new() -> FString {
        FString(String::new())
    }

    /// A string of a copy of `s`, or no memory.
    pub fn try_from_str(s: &str) -> Result<FString, NoMemory> {
        let mut t = FString::new();
        t.0.try_reserve_exact(s.len()).map_err(|_| NoMemory)?; // (a copy: the size it needs, as `FVec::try_from_slice` takes)
        t.0.push_str(s);
        Ok(t)
    }

    pub fn try_reserve(&mut self, n: usize) -> Result<(), NoMemory> {
        self.0.try_reserve(n).map_err(|_| NoMemory)
    }

    /// Append `s`, or no memory (the string is as it was).
    pub fn try_push_str(&mut self, s: &str) -> Result<(), NoMemory> {
        self.0.try_reserve(s.len()).map_err(|_| NoMemory)?;
        self.0.push_str(s); // (room was made above: no allocation)
        Ok(())
    }

    /// Append `c`, or no memory (the string is as it was).
    pub fn try_push(&mut self, c: char) -> Result<(), NoMemory> {
        let mut b = [0u8; 4];
        self.try_push_str(c.encode_utf8(&mut b))
    }

    /// A copy, or no memory.
    pub fn try_clone(&self) -> Result<FString, NoMemory> {
        FString::try_from_str(self)
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }

    pub fn capacity(&self) -> usize {
        self.0.capacity()
    }

    pub fn clear(&mut self) {
        self.0.clear()
    }

    /// Cut the string to `n` bytes, or to the last character boundary below `n` if `n` is inside a character. Never allocates.
    pub fn truncate(&mut self, n: usize) {
        let mut n = n.min(self.len());
        while n > 0 && !self.is_char_boundary(n) {
            n = n.saturating_sub(1);
        }
        self.0.truncate(n)
    }
}

/// Hashes as a `str` does, so that `Borrow<str>` agrees with `Hash`.
impl core::hash::Hash for FString {
    fn hash<H: core::hash::Hasher>(&self, h: &mut H) {
        self.as_str().hash(h)
    }
}

impl Deref for FString {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl Borrow<str> for FString {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for FString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for FString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl PartialEq<str> for FString {
    fn eq(&self, o: &str) -> bool {
        self.as_str() == o
    }
}

impl PartialEq<&str> for FString {
    fn eq(&self, o: &&str) -> bool {
        self.as_str() == *o
    }
}

/// The adapter of [`try_format!`](crate::try_format): room is made before each piece is written, and a refusal is `fmt::Error`.
struct Reserving<'a>(&'a mut FString);

impl fmt::Write for Reserving<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0.try_push_str(s).map_err(|_| fmt::Error)
    }
}

/// Append the formatted `args` to `dst`: all of it or, on a refusal, none (`dst` is as it was). The body of [`try_format!`](crate::try_format).
pub fn write_fmt(dst: &mut FString, args: fmt::Arguments<'_>) -> Result<(), NoMemory> {
    let before = dst.len();
    match fmt::write(&mut Reserving(dst), args) {
        Ok(()) => Ok(()),
        Err(fmt::Error) => {
            dst.truncate(before);
            Err(NoMemory)
        }
    }
}
