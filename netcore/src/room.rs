//! Asking the heap before a tree grows. `BTreeMap` cannot report a refused allocation, so the owner of a connection (netd) gives the core a
//! probe of its heap, and the places where the stack's own tables grow ask it first (the shape of `svc::tree_ask`: the nodes one insert may
//! allocate, held at once). A refusal is an ordinary outcome of the call (a dropped segment, a refused open), never an abort.
#![allow(deprecated)] // (the probe `Room` and `tree_ask` go with the conversion of the network stack, FA10-FA13)
use svc::Room;

/// `room(size, count)`: can the heap take `count` blocks of `size` bytes at once? A plain function, so that it is `Copy` and carries no state
/// (the runtime's probe is `rt::service::HeapRoom`).
pub type NodeRoom = fn(size: usize, count: usize) -> bool;

struct Probe(NodeRoom);

impl Room for Probe {
    fn room(&mut self, bytes: usize) -> bool {
        (self.0)(bytes, 1)
    }
    fn room_blocks(&mut self, size: usize, count: usize) -> bool {
        (self.0)(size, count)
    }
}

/// Can an ordered map or set of `len` entries of `entry` bytes (key and value) take one more? `true` with no probe set.
pub fn tree_room(room: Option<NodeRoom>, entry: usize, len: usize) -> bool {
    match room {
        None => true,
        Some(f) => svc::tree_ask(&mut Probe(f), entry, len),
    }
}

/// Can every tree of `entries` (entry size, length) take one more row, all at once? `true` with no probe set.
pub fn trees_room(room: Option<NodeRoom>, entries: &[(usize, usize)]) -> bool {
    match room {
        None => true,
        Some(f) => {
            let mut p = Probe(f);
            entries
                .iter()
                .all(|&(entry, len)| svc::tree_ask(&mut p, entry, len))
        }
    }
}
