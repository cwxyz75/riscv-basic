//! Display names (OF6, INVARIANTS NM1): label an object so that a dump, `ps` or a debugger can say what it is.
//!
//! **A name is for display only. It is not to be relied on as a kernel or OS mechanism for any other purpose**: not to identify, look up, authorise,
//! rate-limit, order, deduplicate, route or log-filter an object. Names are not unique, whoever holds the right sets one, a program can set any name, and a name can
//! be empty. Nothing here compares two names, and no function takes one as a key: [`get`] returns a [`Name`], which has no `PartialEq`, `Eq`, `Hash` or `Ord`, only
//! the bytes to print.

use crate::sys;
use abi::status::Status;

/// A display name read from the kernel: at most 32 bytes of UTF-8. **For display only (NM1)**; it cannot be compared, hashed or ordered.
#[derive(Clone, Copy)]
pub struct Name(abi::info::NameInfo);

impl Name {
    /// The name's bytes, to print.
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }
    /// The name as text (the kernel accepts UTF-8 only), to print.
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(self.as_bytes()).unwrap_or("")
    }
}

impl core::fmt::Display for Name {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl core::fmt::Debug for Name {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Debug::fmt(self.as_str(), f)
    }
}

/// Set the display name of the object `handle` names (SET_NAME; handle 0 names the calling thread). The kernel refuses (INVALID_ARGS) a name over 32 bytes or with a
/// control character. **A label only (NM1).**
pub fn set(handle: u64, name: &str) -> Result<(), Status> {
    let r = sys::object_set_name(handle, name.as_bytes());
    if r.status == 0 {
        Ok(())
    } else {
        Err(Status::from_code(r.status).unwrap_or(Status::InvalidArgs))
    }
}

/// `set` with the name cut to the longest prefix that fits (32 bytes, on a character boundary) and each control character made a `?`: for a label made of a program's
/// name or a path, which a program does not control. **A label only (NM1).**
pub fn set_fitted(handle: u64, name: &str) -> Result<(), Status> {
    let mut buf = [0u8; abi::name::MAX_BYTES];
    let mut n = 0;
    for c in name.chars() {
        let c = if abi::name::is_valid(c.encode_utf8(&mut [0u8; 4]).as_bytes()) {
            c
        } else {
            '?'
        };
        let w = c.len_utf8();
        if n + w > buf.len() {
            break;
        }
        c.encode_utf8(&mut buf[n..n + w]);
        n += w;
    }
    match core::str::from_utf8(&buf[..n]) {
        Ok(s) => set(handle, s),
        Err(_) => Err(Status::InvalidArgs),
    }
}

/// Name the calling thread (handle 0). **A label only (NM1).**
pub fn set_current_thread(name: &str) -> Result<(), Status> {
    set(0, name)
}

/// The display name of the object `handle` names (INSPECT; handle 0 is the calling thread). Empty when none was set. **To print, never to compare (NM1).**
pub fn get(handle: u64) -> Result<Name, Status> {
    sys::name_record(handle)
        .map(Name)
        .map_err(|r| Status::from_code(r.status).unwrap_or(Status::InvalidArgs))
}
