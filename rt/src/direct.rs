//! A file's data held by the client (SIO4, OD383): the file's own pager VMO, read with `vmo_read` and written with `vmo_write`, and the server's state
//! page, which says how long the file is ([`FileState`]). A read below the size and a write inside it are one system call each and no message; a
//! write that lengthens the file, an append and a truncate stay requests (`WRITE`, `APPEND`, `SETSIZE`).
//!
//! **Waits.** A page nobody has supplied is asked of the pager by the kernel, which waits for the whole range's absent pages in one round and makes the call
//! again (NR1): nothing here loops on it, and a call that comes back is the answer. An `INTERRUPTED` (a `thread_interrupt` of this thread) is the caller's:
//! it is returned as `Err`, not made again.
//!
//! **A run a call.** A call of `n` pages needs all `n` resident at once (the kernel copies what is there, and at the first page a pager owes it waits for
//! the pager and makes the call again from its start), and a server's cache may hold fewer (`fsd`'s `CACHE_PAGES`, a test setting): supplying the last pages
//! of a run drops the first, and a call over more pages than the cache holds would be made again for ever. The server says in the state page how many pages a
//! call may cover ([`proto::file::RUN_PAGES_AT`]: a call's longest with no cap, so a read of resident pages is one call), and no call here covers more; a caller
//! asks again for the rest of what it wants (`read` may return fewer bytes than asked).

use crate::fs::Fs;
use crate::sys;
use abi::status::Status;
use core::sync::atomic::{AtomicU64, Ordering};
use proto::file::{status, FileState};

const PAGE: u64 = 4096;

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

    /// The most bytes a call may cover from `off`: the server's run of pages, from the page `off` is in.
    fn reach(&self, off: u64) -> u64 {
        // SAFETY: as `state`: the second word of the same page, aligned, written by the server alone, atomically.
        let word = unsafe { &*((self.state + proto::file::RUN_PAGES_AT) as *const AtomicU64) }
            .load(Ordering::Acquire);
        proto::file::run_pages(word) * PAGE - off % PAGE
    }

    /// What the server says of the file now.
    pub fn state(&self) -> FileState {
        // SAFETY: `state` is the base of a mapping of one readable page, made by `attach` and removed only by `drop`; the word at its start is
        // written by the server alone, atomically.
        FileState(unsafe { &*(self.state as *const AtomicU64) }.load(Ordering::Acquire))
    }

    /// Read at `off`: `Ok(Some(n))`, the first `n` bytes of `out` are the file's (0: `off` is at or past the end; fewer than asked is possible: ask
    /// for the rest); `Ok(None)`, do it by the protocol (the call failed, or the file was cut while it ran: the bytes read are not used); `Err`, the pager
    /// could not get the file's bytes (`IO_ERROR`), or the call was interrupted (`INTERRUPTED`: nothing was taken).
    pub fn read(&self, off: u64, out: &mut [u8]) -> Result<Option<usize>, i32> {
        let before = self.state();
        if off >= before.size() || out.is_empty() {
            return Ok(Some(0));
        }
        let n = (out.len() as u64)
            .min(before.size() - off)
            .min(self.reach(off));
        let r = sys::vmo_read(self.data, off, out.as_mut_ptr(), n as usize);
        if r.status == 0 {
            // (an optimistic read: a cut of the file while it ran may have shown zeros, and the protocol says what the file holds)
            return Ok((self.state().cuts() == before.cuts()).then_some(n as usize));
        }
        if r.status == status::IO_ERROR || r.status == Status::Interrupted.code() {
            return Err(r.status);
        }
        Ok(None)
    }

    /// Write `data` at `off` if the file is long enough to hold all of it: how many bytes went (a prefix; 0: none), the rest being the protocol's.
    /// `Err` (nothing written): the pager could not get the page that was to be written (`IO_ERROR`), or the call was interrupted (`INTERRUPTED`). An
    /// interrupt after some bytes went ends the write there: `Ok` with the prefix.
    pub fn write(&self, off: u64, data: &[u8]) -> Result<usize, i32> {
        let inside = off
            .checked_add(data.len() as u64)
            .is_some_and(|end| end <= self.state().size());
        if !inside {
            return Ok(0);
        }
        let mut done = 0;
        while done < data.len() {
            let at = off + done as u64;
            let n = ((data.len() - done) as u64).min(self.reach(at));
            let r = sys::vmo_write(self.data, at, data[done..].as_ptr(), n as usize);
            if r.status == 0 {
                done += n as usize;
            } else if (r.status == status::IO_ERROR || r.status == Status::Interrupted.code())
                && done == 0
            {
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
