//! What a pager tells `memd` of its page cache: the figure, when it changed, at most once in an interval.

use falloc::FVec;

/// A server's registration with `memd`, and what it last said there.
pub struct Report {
    /// The connection the report goes on.
    pub key: u64,
    reported: usize,
    last: u64,
    txid: u32,
}

impl Report {
    /// Registered at `now` on `key`, with nothing reported (the registration's transaction is 1).
    pub fn new(key: u64, now: u64) -> Report {
        Report {
            key,
            reported: 0,
            last: now,
            txid: 1,
        }
    }

    /// When the next report of `resident` pages may go, if the figure is not the one said.
    pub fn due(&self, resident: usize, interval: u64) -> Option<u64> {
        (self.reported != resident).then(|| self.last + interval)
    }

    /// The request to send for `resident` pages at `now`: none if the figure is the one said, or the interval has not passed (`at_once` does not wait for it).
    pub fn request(
        &mut self,
        resident: usize,
        now: u64,
        interval: u64,
        at_once: bool,
    ) -> Option<FVec<u8>> {
        if self.reported == resident || (!at_once && now < self.last + interval) {
            return None;
        }
        self.txid = self.txid.wrapping_add(1).max(2);
        let req = proto::memd::encode_request(
            self.txid,
            proto::memd::OP_REPORT,
            &(resident as u64).to_le_bytes(),
        );
        // (one that could not be built was not said: the figure goes at the next interval)
        self.last = now;
        let req = req.ok()?;
        self.reported = resident;
        Some(req)
    }
}
