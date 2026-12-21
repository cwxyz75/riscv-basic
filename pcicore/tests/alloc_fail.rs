//! FA4: the lists `pcicore` makes (capabilities, BARs, assignments, virtio capabilities) under the N-th-allocation-failure sweep: each call answers
//! `Error::NoMemory` or succeeds, and a refusal leaves nothing behind (the functions are pure: there is no state to change).
use failalloc::sweep_eq;
use pcicore::*;

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

fn cfg_with_caps(n: usize) -> Vec<u8> {
    let mut c = vec![0u8; CFG_BYTES];
    c[reg::STATUS as usize] = 0x10; // the capability list bit
    c[reg::CAP_PTR as usize] = 0x40;
    for i in 0..n {
        let at = 0x40 + 4 * i;
        c[at] = cap_id::VENDOR;
        c[at + 1] = if i + 1 < n { (at + 4) as u8 } else { 0 };
        c[at + 2] = 16;
        c[at + 3] = virtio_cfg::COMMON;
    }
    c
}

#[test]
fn the_lists_are_all_or_nothing() {
    let mut refusals = 0;
    for n in [1usize, 3, 6] {
        let cfg = cfg_with_caps(n);
        let s = sweep_eq(
            || (),
            |_| capabilities(&cfg).map(|c| assert_eq!(c.len(), n)),
            |_| (),
        );
        refusals += s.refusals;
        let caps = capabilities(&cfg).unwrap();
        let s = sweep_eq(
            || (),
            |_| virtio_caps(&cfg, &caps).map(|c| assert_eq!(c.len(), n)),
            |_| (),
        );
        refusals += s.refusals;
    }
    // BARs: a 64-bit memory BAR, a 32-bit one and an I/O one
    let masks = [0xffff_c004, 0xffff_ffff, 0xffff_f000, 0x0000_fff1, 0, 0];
    let s = sweep_eq(
        || (),
        |_| decode_bars(&masks).map(|b| assert_eq!(b.len(), 3)),
        |_| (),
    );
    refusals += s.refusals;
    let bars = decode_bars(&masks).unwrap();
    let pairs: Vec<(Bdf, Bar)> = bars
        .iter()
        .map(|&b| (Bdf::new(0, 1, 0).unwrap(), b))
        .collect();
    let s = sweep_eq(
        || (),
        |_| assign((0x4000_0000, 0x1000_0000), &pairs).map(|a| assert_eq!(a.len(), 2)),
        |_| (),
    );
    refusals += s.refusals;
    assert!(refusals > 0);
}

#[test]
fn a_refusal_is_no_memory() {
    let cfg = cfg_with_caps(2);
    let mut seen = false;
    sweep_eq(
        || (),
        |_| {
            let r = capabilities(&cfg);
            if let Err(e) = &r {
                assert_eq!(*e, Error::NoMemory);
                seen = true;
            }
            r.map(|_| ())
        },
        |_| (),
    );
    assert!(seen);
}

/// A claim makes its lists before the kernel gives it a handle: a heap that refuses them is `Failed::NoMemory` with no domain made (so no handle is
/// left without a place to be closed from).
#[test]
fn a_claim_refused_its_lists_makes_no_domain() {
    use pcicore::claim::{self, Failed, Kernel};
    struct Fake {
        domains: usize,
    }
    impl Kernel for Fake {
        fn set_io_limits(&mut self, _: u64, _: u64) -> bool {
            true
        }
        fn domain_create(&mut self) -> Option<u64> {
            self.domains += 1;
            Some(1)
        }
        fn dma_create(&mut self, _: u32) -> Option<u64> {
            None
        }
        fn grant(&mut self, _: u64, _: u16) -> Option<(u64, u64)> {
            None
        }
        fn domain_destroy(&mut self, _: u64) -> bool {
            true
        }
        fn close(&mut self, _: u64) {}
    }
    struct NoRegs;
    impl MsixAccess for NoRegs {
        fn cfg_read16(&mut self, _: u16) -> u16 {
            0
        }
        fn cfg_write16(&mut self, _: u16, _: u16) {}
        fn bar_read32(&mut self, _: u8, _: u64) -> u32 {
            0
        }
        fn bar_write32(&mut self, _: u8, _: u64, _: u32) {}
    }
    let m = Msix {
        cap: 0x40,
        table_size: 8,
        table_bar: 0,
        table_offset: 0,
        pba_bar: 0,
        pba_offset: 0x800,
    };
    let mut k = Fake { domains: 0 };
    failalloc::start(1);
    failalloc::set_persist(true);
    failalloc::arm();
    let r = claim::claim(&claim::BLOCK, &m, &[], 1, &mut k, &mut NoRegs);
    failalloc::disarm();
    failalloc::set_persist(false);
    assert_eq!(r.err(), Some(Failed::NoMemory));
    assert_eq!(k.domains, 0, "no domain was made");
}
