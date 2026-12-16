//! Fallible admission (QDEF2, OD409, INVARIANTS SV1): a server admits new state for a client (a connection, an account, a held reply, a
//! request-id entry) only after asking whether its heap can grow by the bytes the state costs. The answer is a plain yes or no, never
//! a wait: a no is `NO_MEMORY` to the client, and the server lives on. The runtime's answer probes the real heap (`rt::service::HeapRoom`);
//! the host tests use [`Budget`] and [`Always`].

/// Can the server's heap take `bytes` more? Asked **before** anything is changed, so a refusal changes nothing.
pub trait Room {
    fn room(&mut self, bytes: usize) -> bool;

    /// Can the heap take `count` blocks of `size` bytes at once? What a tree insert allocates is nodes of one size, each cut from a span
    /// of its class (`heapcore::span_pages`), so the runtime probes the real layouts (D20). The default is the bytes.
    fn room_blocks(&mut self, size: usize, count: usize) -> bool {
        self.room(size.saturating_mul(count))
    }
}

/// A heap that can always grow (the host tests that do not exercise memory).
#[derive(Debug, Default, Clone, Copy)]
pub struct Always;

impl Room for Always {
    fn room(&mut self, _bytes: usize) -> bool {
        true
    }
}

/// A heap with `left` bytes of room: each admission takes what it asks for, and `give` returns bytes (a record that went away).
#[derive(Debug, Default, Clone, Copy)]
pub struct Budget {
    left: usize,
}

impl Budget {
    pub fn new(bytes: usize) -> Budget {
        Budget { left: bytes }
    }

    pub fn left(&self) -> usize {
        self.left
    }

    pub fn give(&mut self, bytes: usize) {
        self.left = self.left.saturating_add(bytes);
    }
}

impl Room for Budget {
    fn room(&mut self, bytes: usize) -> bool {
        if bytes > self.left {
            return false;
        }
        self.left -= bytes;
        true
    }
}
