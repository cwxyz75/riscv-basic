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
