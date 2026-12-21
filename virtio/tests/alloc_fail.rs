//! FA4: the split queue under the N-th-allocation-failure sweep. Making a queue asks the heap, and a refusal is `Error::NoMemory`; **adding a
//! chain and taking it back ask the heap for nothing** (the tables are made with the queue), which is what a driver's data path needs.
use failalloc::sweep_eq;
use virtio::*;

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

struct Ram(Vec<u8>);
impl Mem for Ram {
    fn read16(&self, o: u64) -> u16 {
        u16::from_le_bytes(self.0[o as usize..o as usize + 2].try_into().unwrap())
    }
    fn read32(&self, o: u64) -> u32 {
        u32::from_le_bytes(self.0[o as usize..o as usize + 4].try_into().unwrap())
    }
    fn write16(&mut self, o: u64, v: u16) {
        self.0[o as usize..o as usize + 2].copy_from_slice(&v.to_le_bytes())
    }
    fn write32(&mut self, o: u64, v: u32) {
        self.0[o as usize..o as usize + 4].copy_from_slice(&v.to_le_bytes())
    }
    fn write64(&mut self, o: u64, v: u64) {
        self.0[o as usize..o as usize + 8].copy_from_slice(&v.to_le_bytes())
    }
}

#[test]
fn making_a_queue_is_all_or_nothing_and_says_no_memory() {
    let mut seen = false;
    let s = sweep_eq(
        || (),
        |_| {
            let r = SplitQueue::new(8, 0, 4096);
            if let Err(e) = &r {
                assert_eq!(*e, Error::NoMemory);
                seen = true;
            }
            r.map(|q| assert_eq!(q.free(), 8))
        },
        |_| (),
    );
    assert!(s.refusals > 0 && seen, "{s:?}");
}

#[test]
fn a_chain_goes_out_and_comes_back_with_no_allocation() {
    let mut q = SplitQueue::new(8, 0, 4096).unwrap();
    let mut m = Ram(vec![0; 4096]);
    let l = q.layout;
    let chain = [
        Buf {
            addr: 0x1000,
            len: 16,
            device_writes: false,
        },
        Buf {
            addr: 0x2000,
            len: 512,
            device_writes: true,
        },
        Buf {
            addr: 0x3000,
            len: 1,
            device_writes: true,
        },
    ];
    // (counted from here: `start(0)` fails none and counts all)
    failalloc::start(0);
    failalloc::arm();
    for round in 0..4u16 {
        let head = q.add(&mut m, &chain, true).unwrap();
        // (the device returns it)
        let e = l.used_elem(round);
        m.write32(e, u32::from(head));
        m.write32(e + 4, 513);
        m.write16(l.used_idx(), round.wrapping_add(1));
        assert_eq!(q.take_used(&m), Ok(Some((head, 513))));
        assert_eq!(q.free(), 8);
    }
    assert_eq!(
        failalloc::disarm(),
        0,
        "adding and taking back a chain allocated"
    );
}
