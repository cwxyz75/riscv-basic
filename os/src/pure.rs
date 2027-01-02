//! The parts of the crate that call nothing, tested on the host (`tests/pure.rs`).

use core::fmt;
use falloc::{FVec, NoMemory};

/// `EINVAL`.
pub const EINVAL: i32 = 22;
/// `ENOMEM`.
pub const ENOMEM: i32 = 12;

/// `s` with the NUL a C call wants. A string that holds a NUL names nothing a C call can ask for: `EINVAL`.
pub fn c_string(s: &[u8]) -> Result<FVec<u8>, i32> {
    if s.contains(&0) {
        return Err(EINVAL);
    }
    let mut v = FVec::try_with_capacity(s.len() + 1).map_err(no_memory)?;
    v.try_extend_from_slice(s).map_err(no_memory)?;
    v.try_push(0).map_err(no_memory)?;
    Ok(v)
}

pub fn no_memory(_: NoMemory) -> i32 {
    ENOMEM
}

/// A port as the service string `getaddrinfo` takes, NUL-terminated.
pub fn port_string(port: u16) -> [u8; 6] {
    let mut out = [0u8; 6];
    let mut digits = [0u8; 5];
    let (mut n, mut at) = (port, 0);
    loop {
        digits[at] = b'0' + (n % 10) as u8;
        n /= 10;
        at += 1;
        if n == 0 {
            break;
        }
    }
    for (o, d) in out.iter_mut().zip(digits[..at].iter().rev()) {
        *o = *d;
    }
    out
}

/// How a child ended, from the status `waitpid` gives (`<sys/wait.h>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitStatus(pub i32);

impl ExitStatus {
    /// The exit code, if it exited.
    pub fn code(self) -> Option<i32> {
        (self.0 & 0x7f == 0).then_some((self.0 >> 8) & 0xff)
    }

    /// The signal that ended it, if one did.
    pub fn signal(self) -> Option<i32> {
        let s = self.0 & 0x7f;
        (s != 0 && s != 0x7f).then_some(s)
    }

    pub fn success(self) -> bool {
        self.code() == Some(0)
    }
}

/// A formatter into a fixed buffer: what does not fit is left out (a panic message, which allocates nothing).
pub struct Fixed<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> Fixed<N> {
    pub const fn new() -> Self {
        Fixed {
            buf: [0; N],
            len: 0,
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl<const N: usize> Default for Fixed<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> fmt::Write for Fixed<N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let n = s.len().min(N - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}
