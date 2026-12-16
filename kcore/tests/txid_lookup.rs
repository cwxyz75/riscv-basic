//! KLIM6: a read by transaction id finds its message by the end's index, not by walking the queue. The oracle is the maps' own count of the entries an
//! iteration steps over (`kcore::fmap::visits`, feature `count-visits`): independent of the pick's own bookkeeping, so a linear walk written with any iterator of
//! the maps shows. This file is a binary of its own, so that no other test moves the counter.
use kcore::handle::HandleTable;
use kcore::ipc::{channel_create, channel_read_txid, channel_write};

fn queue_of(n: usize) -> (kcore::ipc::KOwned, HandleTable, abi::Handle, abi::Handle) {
    let mut own = kcore::ipc::KOwned::new();
    own.cx().set_caps(abi::limits::MAX_OBJECTS, 1 << 30);
    let mut t = HandleTable::new(64);
    {
        let mut reg = own.cx();
        let (a, b) = channel_create(&mut reg, &mut t).unwrap();
        kcore::ipc::channel_set_capacity(&mut reg, &t, b, 1 << 40).unwrap();
        for i in 0..n {
            // (a thousand numbers, a hundred messages of each at 100,000)
            let mut m = ((i % 1000) as u32).to_le_bytes().to_vec();
            m.extend_from_slice(&(i as u32).to_le_bytes());
            channel_write(&mut reg, &mut t, a, &m, &[])
                .unwrap_or_else(|e| panic!("message {i}: {e:?}"));
        }
        (own, t, a, b)
    }
}

/// The entries stepped over by the pick of the oldest message of one number, and by taking it, in a queue of `n` messages with two of that number held by other
/// reads (so that the pick steps over them).
fn visits_for(n: usize) -> u64 {
    let (mut own, mut t, _a, b) = queue_of(n);
    let mut reg = own.cx();
    let bo = t.get(b).unwrap().obj;
    let h1 = kcore::ipc::channel_take(&mut reg, &t, b, Some(999), 64, 0).unwrap();
    let h2 = kcore::ipc::channel_take(&mut reg, &t, b, Some(999), 64, 0).unwrap();
    let before = kcore::fmap::visits();
    let (found, _) = kcore::ipc::channel_pick_probe(&reg, bo, Some(999)).unwrap();
    assert_eq!(found, Some(2999), "the third message of number 999");
    let got = channel_read_txid(&mut reg, &mut t, b, 5, 64, 0).unwrap();
    assert_eq!(&got.data[..4], &5u32.to_le_bytes());
    assert_eq!(
        &got.data[4..],
        &5u32.to_le_bytes(),
        "the oldest of number 5"
    );
    let after = kcore::fmap::visits();
    kcore::ipc::channel_abort(&mut reg, h2);
    kcore::ipc::channel_abort(&mut reg, h1);
    after - before
}

#[test]
fn read_txid_finds_its_message_without_a_scan() {
    let small = visits_for(4_000);
    let big = visits_for(100_000);
    println!("visits: {small} at 4,000 messages, {big} at 100,000");
    // (a handful: the held messages stepped over and the one read; the same at any depth)
    assert!(
        big <= 16,
        "a pick and a read in 100,000 messages stepped over {big} entries"
    );
    assert!(
        big <= small + 4,
        "the steps grew with the queue: {small} at 4,000, {big} at 100,000"
    );
}
