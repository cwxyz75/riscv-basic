//! Credential verifiers (USER-VIEW-SPEC section 10.1, step UV5a). `authd` holds these and nothing else; the session manager
//! never sees one. A verifier is a memory-hard hash (scrypt, [`romix`]) of the password with a per-credential salt. Hashing allocates nothing: the caller
//! keeps the working memory.
//!
//! Text form, one per credential: `scrypt$<log2 N>$<r>$<p>$<salt hex>$<hash hex>`. The store is a text file of lines
//! `<profile name> <verifier>`; blank lines and `#` comments are ignored; a name may appear once.
#![no_std]
#![forbid(unsafe_code)]

pub mod boot;
pub mod romix;
pub mod service;

use core::fmt::Write;
use falloc::{try_format, FString, FVec, NoMemory, Reserved};

pub const SALT_LEN: usize = 16;
pub const HASH_LEN: usize = 32;
/// Parameters above these are refused when parsing: a hostile record must not make `authd` allocate gigabytes.
pub const MAX_LOG_N: u8 = 16;
pub const MAX_R: u32 = 16;
pub const MAX_P: u32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Params {
    pub log_n: u8,
    pub r: u32,
    pub p: u32,
}

impl Params {
    /// What a real system uses (16 MiB of working memory per verification).
    pub const STRONG: Params = Params {
        log_n: 14,
        r: 8,
        p: 1,
    };
    /// For tests and the seed credential of a development image: cheap, and good for nothing else.
    pub const TEST: Params = Params {
        log_n: 4,
        r: 8,
        p: 1,
    };

    /// The working memory a derivation with these parameters needs; `None` for parameters that are refused.
    pub const fn work_bytes(self) -> Option<usize> {
        if self.log_n > MAX_LOG_N || self.r > MAX_R || self.p > MAX_P {
            return None;
        }
        romix::work_bytes(self.log_n, self.r, self.p)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Malformed,
    TooCostly,
    BadParams,
    DuplicateName,
    NoMemory,
}

impl From<NoMemory> for Error {
    fn from(_: NoMemory) -> Error {
        Error::NoMemory
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Verifier {
    pub params: Params,
    pub salt: [u8; SALT_LEN],
    pub hash: [u8; HASH_LEN],
}

// (no `Debug` that prints the hash: a verifier does not belong in a log)
impl core::fmt::Debug for Verifier {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Verifier(scrypt, log_n {})", self.params.log_n)
    }
}

fn derive(
    password: &[u8],
    salt: &[u8],
    params: Params,
    work: &mut [u8],
) -> Result<[u8; HASH_LEN], Error> {
    if params.log_n == 0
        || params.log_n > MAX_LOG_N
        || params.r == 0
        || params.r > MAX_R
        || params.p == 0
        || params.p > MAX_P
    {
        return Err(Error::TooCostly);
    }
    let mut out = [0u8; HASH_LEN];
    romix::scrypt(
        password,
        salt,
        params.log_n,
        params.r,
        params.p,
        work,
        &mut out,
    )
    .map_err(|_| Error::BadParams)?;
    Ok(out)
}

/// Equal without stopping at the first difference.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut d = 0u8;
    for (x, y) in a.iter().zip(b) {
        d |= x ^ y;
    }
    d == 0
}

impl Verifier {
    /// Make a verifier from a password and a salt the caller drew from the random service; `work` holds [`Params::work_bytes`] bytes.
    pub fn new(
        password: &[u8],
        salt: [u8; SALT_LEN],
        params: Params,
        work: &mut [u8],
    ) -> Result<Verifier, Error> {
        let hash = derive(password, &salt, params, work)?;
        Ok(Verifier { params, salt, hash })
    }

    /// Is this the password? (`work` smaller than [`Params::work_bytes`] verifies nothing.)
    pub fn verify(&self, password: &[u8], work: &mut [u8]) -> bool {
        match derive(password, &self.salt, self.params, work) {
            Ok(h) => ct_eq(&h, &self.hash),
            Err(_) => false,
        }
    }

    pub fn to_text(&self) -> Result<FString, NoMemory> {
        let mut s = FString::new();
        self.write_text(&mut s)?;
        Ok(s)
    }

    fn write_text(&self, s: &mut FString) -> Result<(), NoMemory> {
        try_format!(
            s,
            "scrypt${}${}${}${}${}",
            self.params.log_n,
            self.params.r,
            self.params.p,
            Hex(&self.salt),
            Hex(&self.hash)
        )
    }

    pub fn parse(text: &str) -> Result<Verifier, Error> {
        let mut it = text.split('$');
        if it.next() != Some("scrypt") {
            return Err(Error::Malformed);
        }
        let log_n: u8 = it
            .next()
            .and_then(|v| v.parse().ok())
            .ok_or(Error::Malformed)?;
        let r: u32 = it
            .next()
            .and_then(|v| v.parse().ok())
            .ok_or(Error::Malformed)?;
        let p: u32 = it
            .next()
            .and_then(|v| v.parse().ok())
            .ok_or(Error::Malformed)?;
        let salt = it
            .next()
            .and_then(unhex::<SALT_LEN>)
            .ok_or(Error::Malformed)?;
        let hash = it
            .next()
            .and_then(unhex::<HASH_LEN>)
            .ok_or(Error::Malformed)?;
        if it.next().is_some() {
            return Err(Error::Malformed);
        }
        if log_n == 0 || log_n > MAX_LOG_N || r == 0 || r > MAX_R || p == 0 || p > MAX_P {
            return Err(Error::TooCostly);
        }
        Ok(Verifier {
            params: Params { log_n, r, p },
            salt,
            hash,
        })
    }
}

struct Hex<'a>(&'a [u8]);

impl core::fmt::Display for Hex<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        for b in self.0 {
            f.write_char(char::from_digit(u32::from(b >> 4), 16).ok_or(core::fmt::Error)?)?;
            f.write_char(char::from_digit(u32::from(b & 15), 16).ok_or(core::fmt::Error)?)?;
        }
        Ok(())
    }
}

fn unhex<const N: usize>(t: &str) -> Option<[u8; N]> {
    let b = t.as_bytes();
    if b.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    for i in 0..N {
        let d = |c: u8| match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            _ => None,
        };
        out[i] = d(b[2 * i])? << 4 | d(b[2 * i + 1])?;
    }
    Some(out)
}

/// The credential store: which profile names have a verifier.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Store {
    entries: FVec<(FString, Verifier)>,
}

impl Store {
    pub fn parse(text: &str) -> Result<Store, Error> {
        let mut s = Store::default();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (name, v) = line.split_once(' ').ok_or(Error::Malformed)?;
            if name.is_empty() || name.contains(char::is_whitespace) {
                return Err(Error::Malformed);
            }
            let v = Verifier::parse(v.trim())?;
            if s.entries.iter().any(|(n, _)| n.as_str() == name) {
                return Err(Error::DuplicateName);
            }
            s.push(name, v)?;
        }
        Ok(s)
    }

    pub fn to_text(&self) -> Result<FString, NoMemory> {
        let mut out = FString::new();
        for (n, v) in self.entries.iter() {
            out.try_push_str(n)?;
            out.try_push_str(" ")?;
            v.write_text(&mut out)?;
            out.try_push_str("\n")?;
        }
        Ok(out)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|(n, _)| n.as_str())
    }

    /// The parameters of every record (what a check may cost).
    pub fn params(&self) -> impl Iterator<Item = Params> + '_ {
        self.entries.iter().map(|(_, v)| v.params)
    }

    fn push(&mut self, name: &str, v: Verifier) -> Result<(), NoMemory> {
        let name = FString::try_from_str(name)?;
        self.entries.try_reserve(1)?;
        self.entries.try_push((name, v)).reserved();
        Ok(())
    }

    /// Set (or replace) a profile's verifier. Replacing allocates nothing; a new name that there is no room for changes nothing.
    pub fn set(&mut self, name: &str, v: Verifier) -> Result<(), NoMemory> {
        match self.entries.iter_mut().find(|(n, _)| n.as_str() == name) {
            Some(e) => {
                e.1 = v;
                Ok(())
            }
            None => self.push(name, v),
        }
    }

    /// May this password obtain a session for `name`? An unknown name does the same work as a wrong password (no timing
    /// difference that tells the two apart). `work` is the hash's working memory.
    pub fn check(&self, name: &str, password: &[u8], work: &mut [u8]) -> bool {
        match self.entries.iter().find(|(n, _)| n.as_str() == name) {
            Some((_, v)) => v.verify(password, work),
            None => {
                // the same work as a real check, at the cost the first entry has
                let params = self.entries.first().map_or(Params::TEST, |(_, v)| v.params);
                let _ = derive(password, &[0u8; SALT_LEN], params, work);
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::{format, string::String, string::ToString, vec, vec::Vec};

    const SALT: [u8; SALT_LEN] = [7; SALT_LEN];

    /// Working memory for the cheap parameters.
    fn work() -> Vec<u8> {
        vec![0; Params::TEST.work_bytes().unwrap()]
    }

    fn make(pw: &[u8], salt: [u8; SALT_LEN]) -> Verifier {
        Verifier::new(pw, salt, Params::TEST, &mut work()).unwrap()
    }

    fn check(s: &Store, name: &str, pw: &[u8]) -> bool {
        s.check(name, pw, &mut work())
    }

    #[test]
    fn right_password_passes_and_wrong_ones_fail() {
        let v = make(b"correct horse", SALT);
        assert!(v.verify(b"correct horse", &mut work()));
        assert!(!v.verify(b"correct hors", &mut work()));
        assert!(!v.verify(b"correct horsex", &mut work()));
        assert!(!v.verify(b"", &mut work()));
    }

    #[test]
    fn the_salt_matters() {
        let a = make(b"pw", [1; SALT_LEN]);
        let b = make(b"pw", [2; SALT_LEN]);
        assert_ne!(a.hash, b.hash);
    }

    #[test]
    fn text_round_trip() {
        let v = make(b"pw", SALT);
        assert_eq!(Verifier::parse(&v.to_text().unwrap()).unwrap(), v);
    }

    #[test]
    fn malformed_records_are_refused() {
        let v = make(b"pw", SALT).to_text().unwrap().to_string();
        for bad in [
            "",
            "argon2$4$8$1$00$00",
            &v.replace("scrypt", "scrpyt"),
            &v[..v.len() - 2],
            &format!("{v}$x"),
            &v.replace("$4$", "$x$"),
            &v.replace(&hex_of(&SALT), &"zz".repeat(SALT_LEN)),
        ] {
            assert_eq!(Verifier::parse(bad), Err(Error::Malformed), "{bad}");
        }
    }

    fn hex_of(b: &[u8]) -> String {
        Hex(b).to_string()
    }

    #[test]
    fn costly_parameters_are_refused_not_run() {
        let v = make(b"pw", SALT).to_text().unwrap().to_string();
        assert_eq!(
            Verifier::parse(&v.replace("$4$8$1$", "$30$8$1$")),
            Err(Error::TooCostly)
        );
        assert_eq!(
            Verifier::parse(&v.replace("$4$8$1$", "$4$8$9$")),
            Err(Error::TooCostly)
        );
        assert_eq!(
            Verifier::parse(&v.replace("$4$8$1$", "$0$8$1$")),
            Err(Error::TooCostly)
        );
        assert!(Verifier::new(
            b"pw",
            SALT,
            Params {
                log_n: 30,
                r: 8,
                p: 1
            },
            &mut work()
        )
        .is_err());
    }

    #[test]
    fn store_checks_by_name() {
        let mut s = Store::default();
        s.set("alice", make(b"a-pass", SALT)).unwrap();
        s.set("bob", make(b"b-pass", SALT)).unwrap();
        assert!(check(&s, "alice", b"a-pass"));
        assert!(!check(&s, "alice", b"b-pass"));
        assert!(check(&s, "bob", b"b-pass"));
        assert!(!check(&s, "carol", b"a-pass"));
        assert!(!check(&s, "", b""));
    }

    #[test]
    fn store_round_trip_and_rules() {
        let mut s = Store::default();
        s.set("alice", make(b"x", SALT)).unwrap();
        s.set("alice", make(b"y", SALT)).unwrap(); // replaces
        assert_eq!(s.names().count(), 1);
        assert!(check(&s, "alice", b"y") && !check(&s, "alice", b"x"));
        let text = s.to_text().unwrap();
        assert_eq!(Store::parse(&format!("# note\n\n{}", &*text)).unwrap(), s);
        assert_eq!(
            Store::parse(&format!("{0}{0}", &*text)),
            Err(Error::DuplicateName)
        );
        assert_eq!(Store::parse("alice"), Err(Error::Malformed));
        assert!(Store::parse("").unwrap().is_empty());
    }

    #[test]
    fn a_verifier_does_not_print_its_hash() {
        let v = make(b"pw", SALT);
        let shown = format!("{v:?}");
        assert!(!shown.contains(&hex_of(&v.hash)));
    }
}
