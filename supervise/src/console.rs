//! The session manager's line at the login prompts (WN7), over a [`Serial`] so that the host can give it one that fails. The terminal being gone and a
//! read that failed are different ends, with different exit codes.

use abi::status::Status;

/// `sessiond`'s exit code when the other end of the serial line is gone.
pub const EXIT_TERMINAL_GONE: i32 = 47;
/// `sessiond`'s exit code when a read of the serial line failed: a defect, not a terminal that left.
pub const EXIT_READ_FAILED: i32 = 48;

/// Why there is no line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadEnd {
    /// The end of the stream.
    Gone,
    /// The read failed with this status.
    Failed(i32),
}

impl ReadEnd {
    pub fn exit_code(self) -> i32 {
        match self {
            ReadEnd::Gone => EXIT_TERMINAL_GONE,
            ReadEnd::Failed(_) => EXIT_READ_FAILED,
        }
    }
}

pub trait Serial {
    /// Wait for at least one byte: how many, 0 at the end of the stream, `Err(status)` for a call that failed.
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, i32>;
    fn echo(&mut self, text: &str);
}

/// Lines from a serial line: what was read and not yet used is kept for the next.
pub struct LineReader {
    /// `pending[at..len]` is read and not used.
    pending: [u8; 64],
    at: usize,
    len: usize,
}

impl Default for LineReader {
    fn default() -> LineReader {
        LineReader::new()
    }
}

impl LineReader {
    pub const fn new() -> LineReader {
        LineReader {
            pending: [0; 64],
            at: 0,
            len: 0,
        }
    }

    /// One line into `out`, its length (echoed unless `secret`; what does not fit is dropped). Takes no room.
    pub fn read_line(
        &mut self,
        serial: &mut impl Serial,
        secret: bool,
        out: &mut [u8],
    ) -> Result<usize, ReadEnd> {
        let mut n = 0;
        loop {
            if self.at == self.len {
                match serial.read(&mut self.pending) {
                    Ok(0) => return Err(ReadEnd::Gone),
                    Ok(got) => {
                        self.at = 0;
                        self.len = got;
                    }
                    Err(s) if s == Status::PeerClosed.code() => return Err(ReadEnd::Gone),
                    Err(s) => return Err(ReadEnd::Failed(s)),
                }
            }
            let b = self.pending[self.at];
            self.at += 1;
            match b {
                b'\r' | b'\n' => {
                    // (a \n straight after \r belongs to the same Enter)
                    if b == b'\r' && self.at < self.len && self.pending[self.at] == b'\n' {
                        self.at += 1;
                    }
                    serial.echo("\r\n");
                    return Ok(n);
                }
                0x7f | 0x08 => {
                    if n > 0 {
                        n -= 1;
                        if !secret {
                            serial.echo("\x08 \x08");
                        }
                    }
                }
                b if b >= 0x20 && n < out.len() => {
                    out[n] = b;
                    n += 1;
                    if !secret {
                        serial.echo(core::str::from_utf8(&[b]).unwrap_or("?"));
                    }
                }
                _ => {}
            }
        }
    }
}
