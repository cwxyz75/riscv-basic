//! **Deprecated (FA4, OD422): the heap probe.** A server used to admit new state only after asking whether its heap could grow by the bytes the
//! state costs (QDEF2, OD409, SV1), because the ordered maps it kept (`BTreeMap`) could not report a refused allocation. That is a race and a
//! stand-in: svc's own tables are `falloc` types now and make the real, fallible call. What is left here is for the servers that still keep a
//! `BTreeMap` of their own (netcore, netd, procd, memd, registryd, httpd): each deletes its use in its own ticket (FA6-FA13), and this module goes
//! with the last. Nothing in `svc` calls it.
#![allow(deprecated)]

/// Can the server's heap take `bytes` more? Asked **before** anything is changed, so a refusal changes nothing.
#[deprecated(
    note = "a heap probe: use the real falloc call that can say no (FA4, OD422); the servers that still call it convert in FA6-FA13"
)]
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
#[deprecated(note = "a heap probe (FA4)")]
pub struct Always;

impl Room for Always {
    fn room(&mut self, _bytes: usize) -> bool {
        true
    }
}

/// A heap with `left` bytes of room: each admission takes what it asks for, and `give` returns bytes (a record that went away).
#[derive(Debug, Default, Clone, Copy)]
#[deprecated(note = "a heap probe (FA4)")]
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

/// The bytes the heap must be able to take for a node of an ordered map or set that holds one more entry of `entry` bytes: the whole
/// node a lone entry may need (11 entries and 12 edges, and its header).
const fn node_bytes(entry: usize) -> usize {
    16 + 11 * entry + 12 * 8
}

/// The nodes of one tree one insert into `len` entries may allocate: the height's worth of splits and a root.
const fn chain_count(len: usize) -> usize {
    let n = len as u64 + 1;
    let (mut h, mut reach) = (1usize, 6u64);
    while reach < n {
        reach = reach.saturating_mul(6);
        h += 1;
    }
    h + 2
}

/// Ask `room` for what one insert of an entry of `entry` bytes into a `BTreeMap` or `BTreeSet` of `len` entries allocates: a chain of nodes held at once
/// (half of them leaves, the smaller blocks).
#[deprecated(note = "a heap probe for a BTreeMap: use an FMap and its reserve (FA4, OD422)")]
pub fn tree_ask(room: &mut dyn Room, entry: usize, len: usize) -> bool {
    let count = chain_count(len);
    let leaves = count.div_ceil(2).max(1);
    room.room_blocks(16 + 11 * entry, leaves)
        && room.room_blocks(node_bytes(entry), count.saturating_sub(leaves))
}
