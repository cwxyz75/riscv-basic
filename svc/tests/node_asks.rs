//! D20 follow-up: every structure a server grows asks its heap for the tree nodes the insert allocates (`Room::room_blocks`, the real
//! layouts, held at once), not only for bytes. A heap that has the bytes but not the nodes refuses with `NoMemory` and changes nothing.

use svc::{Accounts, ConnTable, Directory, Limits, Refuse, Room, View, ROOT};

/// A heap that answers every ask of bytes yes and every ask of blocks no.
struct NoNodes;

impl Room for NoNodes {
    fn room(&mut self, _bytes: usize) -> bool {
        true
    }

    fn room_blocks(&mut self, _size: usize, _count: usize) -> bool {
        false
    }
}

/// A heap that refuses only the `at`-th ask of blocks (counted from 0) and counts them.
struct NthBlock {
    at: usize,
    asked: usize,
}

impl Room for NthBlock {
    fn room(&mut self, _bytes: usize) -> bool {
        true
    }

    fn room_blocks(&mut self, _size: usize, _count: usize) -> bool {
        self.asked += 1;
        self.asked - 1 != self.at
    }
}

/// Every ask of blocks an operation makes is checked: it succeeds when none is refused, and refuses `NoMemory` when any one is.
fn every_ask_matters(mut op: impl FnMut(&mut NthBlock) -> Result<(), Refuse>, at_least: usize) {
    let mut count = NthBlock {
        at: usize::MAX,
        asked: 0,
    };
    op(&mut count).unwrap();
    assert!(count.asked >= at_least, "{} asks", count.asked);
    for at in 0..count.asked {
        let mut r = NthBlock { at, asked: 0 };
        assert_eq!(op(&mut r), Err(Refuse::NoMemory), "ask {at} refused");
    }
}

#[test]
fn every_tree_a_connection_grows_is_asked_for() {
    // (the table's slot, its index and the runtime's set of channels: three trees)
    every_ask_matters(
        |room| {
            let mut acc = Accounts::new(Limits::NONE);
            let mut t: ConnTable<u32> = ConnTable::new();
            t.insert(&mut acc, room, ROOT, 7).map(|_| ())
        },
        3,
    );
}

#[test]
fn every_tree_a_directory_publish_grows_is_asked_for() {
    every_ask_matters(
        |room| {
            let mut acc = Accounts::new(Limits::NONE);
            let mut d: Directory<u32> = Directory::new();
            d.publish(b"a", 1, ROOT, &mut acc, room).map(|_| ())
        },
        2,
    );
}

#[test]
fn a_directory_publish_asks_for_its_nodes() {
    let mut acc = Accounts::new(Limits::NONE);
    let mut d: Directory<u32> = Directory::new();
    assert_eq!(
        d.publish(b"a", 1, ROOT, &mut acc, &mut NoNodes),
        Err(Refuse::NoMemory)
    );
    assert_eq!(d.len(), 0);
    assert_eq!(acc.usage(ROOT).unwrap().1, 0, "nothing was charged");
}

#[test]
fn a_view_asks_for_its_nodes() {
    assert_eq!(
        View::all().restrict_in(&[b"abc"], &mut NoNodes).err(),
        Some(Refuse::NoMemory)
    );
}

#[test]
fn a_connection_asks_for_its_nodes() {
    let mut acc = Accounts::new(Limits::NONE);
    let mut t: ConnTable<u32> = ConnTable::new();
    assert_eq!(
        t.insert(&mut acc, &mut NoNodes, ROOT, 7),
        Err(Refuse::NoMemory)
    );
    assert_eq!(t.len(), 0);
}

#[test]
fn an_account_asks_for_its_node() {
    let mut acc = Accounts::new(Limits::NONE);
    assert_eq!(
        acc.open(&mut NoNodes, ROOT, Limits::NONE).err(),
        Some(Refuse::NoMemory)
    );
    assert_eq!(acc.count(), 1);
}

#[test]
fn a_hold_asks_for_its_node() {
    let mut acc = Accounts::new(Limits::NONE);
    let mut t: ConnTable<u32> = ConnTable::new();
    let k = t.insert(&mut acc, &mut svc::Always, ROOT, 7).unwrap();
    assert_eq!(
        t.hold(&mut acc, &mut NoNodes, k, vec![1, 2, 3], None, 5),
        Err(Refuse::NoMemory)
    );
    assert_eq!(acc.usage(ROOT).unwrap().1, 0, "nothing was charged");
    assert!(t.held_keys().is_empty());
    assert!(t
        .hold(&mut acc, &mut svc::Always, k, vec![1, 2, 3], None, 5)
        .is_ok());
}
