//! A file's data held by the client (SIO4, OD383): the file's own pager VMO, read with `vmo_read` and written with `vmo_write`, and the server's state
//! page, which says how long the file is ([`FileState`]). A read below the size and a write inside it are one system call each and no message; a
//! write that lengthens the file, an append and a truncate stay requests (`WRITE`, `APPEND`, `SETSIZE`).
//!
//! **Waits.** A page nobody has supplied is asked of the pager by the kernel, which waits for it (lending no priority) and then answers `RETRY`: the call
//! is made again. After [`PAGE_RETRIES`] of those it is made a page at a time (a cache with a small cap may drop one page of a run while another is
//! supplied), and after [`MAX_TRIES`] the caller is told to go by the protocol, so no call here loops for ever.

use crate::fs::Fs;
use crate::sys;
use abi::status::Status;
use core::sync::atomic::{AtomicU64, Ordering};
use proto::file::{status, FileState};

const PAGE: u64 = 4096;
/// The retries made with the whole range before a page at a time.
const PAGE_RETRIES: u32 = 2;
/// The tries (a `RETRY`, or a cut of the file under the call) before the protocol does it.
const MAX_TRIES: u32 = 32;

/// The file's data and its state page, as one description holds them.
pub struct Direct {
    data: u64,
    /// The address the state page is mapped at, read-only.
    state: u64,
}

impl Direct {
    /// Ask the server `fs` is a connection to for the file's data. `Err`: it has none to give (or no room), and the protocol is the way.
    pub fn attach(fs: &mut Fs) -> Result<Direct, i32> {
        let data = fs.data_vmo(0)?;
        let state = match fs.data_vmo(1) {
            Ok(h) => h,
            Err(e) => {
                sys::handle_close(data);
                return Err(e.status());
            }
        };
        let me = sys::process_self();
        let mapped = if me.status == 0 {
            let m = sys::process_map_anywhere(me.a1 as u64, state, 0, PAGE, 1);
            sys::handle_close(me.a1 as u64);
            m
        } else {
            me
        };
        // (the mapping holds the page; the handle has no other use)
        sys::handle_close(state);
        if mapped.status != 0 {
            sys::handle_close(data);
            return Err(mapped.status);
        }
        Ok(Direct {
            data,
            state: mapped.a1 as u64,
        })
    }

    /// The data's handle (a test looks at its rights).
    pub fn handle(&self) -> u64 {
        self.data
    }

    /// What the server says of the file now.
    pub fn state(&self) -> FileState {
        // SAFETY: `state` is the base of a mapping of one readable page, made by `attach` and removed only by `drop`; the word at its start is
        // written by the server alone, atomically.
        FileState(unsafe { &*(self.state as *const AtomicU64) }.load(Ordering::Acquire))
    }

    /// Read at `off`: `Ok(Some(n))`, the first `n` bytes of `out` are the file's (0: `off` is at or past the end; fewer than asked is possible: ask
    /// for the rest); `Ok(None)`, do it by the protocol; `Err`, the pager could not get the file's bytes (`IO_ERROR`).
    pub fn read(&self, off: u64, out: &mut [u8]) -> Result<Option<usize>, i32> {
        let mut tries = 0;
        while tries < MAX_TRIES {
            let before = self.state();
            if off >= before.size() || out.is_empty() {
                return Ok(Some(0));
            }
            let mut n = (out.len() as u64)
                .min(before.size() - off)
                .min(abi::limits::MAX_MSG_BYTES as u64);
            if tries > PAGE_RETRIES {
                n = n.min(PAGE - off % PAGE);
            }
            let r = sys::vmo_read(self.data, off, out.as_mut_ptr(), n as usize);
            if r.status == 0 && self.state().cuts() == before.cuts() {
                return Ok(Some(n as usize));
            }
            if r.status == status::IO_ERROR {
                return Err(r.status);
            }
            if r.status != 0
                && r.status != Status::Retry.code()
                && r.status != Status::Interrupted.code()
                && self.state() == before
            {
                return Ok(None);
            }
            tries += 1;
        }
        Ok(None)
    }

    /// Write `data` at `off` if the file is long enough to hold all of it: how many bytes went (a prefix; 0: none), the rest being the protocol's.
    /// `Err` (nothing written): the pager could not get the page that was to be written.
    pub fn write(&self, off: u64, data: &[u8]) -> Result<usize, i32> {
        let inside = off
            .checked_add(data.len() as u64)
            .is_some_and(|end| end <= self.state().size());
        if !inside {
            return Ok(0);
        }
        let (mut done, mut tries) = (0, 0);
        while done < data.len() && tries < MAX_TRIES {
            let at = off + done as u64;
            let mut n = ((data.len() - done) as u64).min(abi::limits::MAX_MSG_BYTES as u64);
            if tries > PAGE_RETRIES {
                n = n.min(PAGE - at % PAGE);
            }
            let r = sys::vmo_write(self.data, at, data[done..].as_ptr(), n as usize);
            if r.status == 0 {
                done += n as usize;
                tries = 0;
            } else if r.status == Status::Retry.code() || r.status == Status::Interrupted.code() {
                tries += 1;
            } else if r.status == status::IO_ERROR && done == 0 {
                return Err(r.status);
            } else {
                break;
            }
        }
        Ok(done)
    }
}

impl Drop for Direct {
    fn drop(&mut self) {
        sys::handle_close(self.data);
        let me = sys::process_self();
        if me.status == 0 {
            sys::process_unmap_range(me.a1 as u64, self.state, PAGE);
            sys::handle_close(me.a1 as u64);
        }
    }
}
