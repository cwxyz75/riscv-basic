//! S, the send buffer (S9-SPEC 5.4): a ring holding everything taken from the application and not yet acknowledged.
use alloc::vec::Vec;

pub struct SendBuf {
    buf: Vec<u8>,
    head: usize,
    len: usize,
}

impl SendBuf {
    pub fn new(cap: usize) -> SendBuf {
        SendBuf::try_new(cap).expect("the heap has room")
    }
    /// A buffer of `cap` bytes, or `None` when the heap has no room for it.
    pub fn try_new(cap: usize) -> Option<SendBuf> {
        Some(SendBuf {
            buf: crate::footprint::try_zeroed(cap)?,
            head: 0,
            len: 0,
        })
    }
    pub fn capacity(&self) -> usize {
        self.buf.len()
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn free(&self) -> usize {
        self.buf.len() - self.len
    }
    /// Append as much of `data` as fits; returns how much.
    pub fn push(&mut self, data: &[u8]) -> usize {
        let n = data.len().min(self.free());
        if n > 0 {
            let at = (self.head + self.len) % self.buf.len();
            let first = n.min(self.buf.len() - at);
            self.buf[at..at + first].copy_from_slice(&data[..first]);
            self.buf[..n - first].copy_from_slice(&data[first..n]);
        }
        self.len += n;
        n
    }
    /// Copy `out.len()` bytes starting `off` bytes from the oldest unacknowledged one; returns how many were available.
    pub fn peek(&self, off: usize, out: &mut [u8]) -> usize {
        if off >= self.len {
            return 0;
        }
        let n = out.len().min(self.len - off);
        let at = (self.head + off) % self.buf.len();
        let first = n.min(self.buf.len() - at);
        out[..first].copy_from_slice(&self.buf[at..at + first]);
        out[first..n].copy_from_slice(&self.buf[..n - first]);
        n
    }
    /// Make the buffer `cap` bytes (never smaller): the held bytes are copied into a larger ring, in order. `false`, and nothing changed,
    /// when the heap has no room for the larger ring.
    pub fn grow(&mut self, cap: usize) -> bool {
        if cap <= self.buf.len() {
            return true;
        }
        let Some(mut bigger) = crate::footprint::try_zeroed(cap) else {
            return false;
        };
        let n = self.len;
        let first = n.min(self.buf.len() - self.head);
        bigger[..first].copy_from_slice(&self.buf[self.head..self.head + first]);
        bigger[first..n].copy_from_slice(&self.buf[..n - first]);
        self.buf = bigger;
        self.head = 0;
        true
    }
    /// Drop `n` acknowledged bytes from the front.
    pub fn ack(&mut self, n: usize) {
        let n = n.min(self.len);
        self.head = (self.head + n) % self.buf.len().max(1);
        self.len -= n;
    }
}
