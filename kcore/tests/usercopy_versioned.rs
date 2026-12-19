//! Versioned `(ptr, size)` records (AC3, SYSCALLS.md "Versioned records"): `kcore::usercopy::read_versioned`. A record shorter than the kernel's
//! is zero-extended, a longer one is accepted only if its tail is zero (else NOT_SUPPORTED), a size below the first version or above 4096 is
//! INVALID_ARGS, and every error leaves nothing changed (the caller reads the record before any effect).
//!
//! Mutation check (by hand, AC3): accept a non-zero tail in `read_versioned` and `a_non_zero_byte_past_the_known_record_is_not_supported` fails.
mod common;
use abi::status::Status;
use abi::user::{BASE, TOP};
use common::FakeMem;
use kcore::aspace::{AddressSpace, Vmos};
use kcore::frame::FrameDb;
use kcore::pagetable::{PageTable, Perms};
use kcore::usercopy::{read_versioned, VERSIONED_MAX};
use kcore::Mm;

const KERNEL_VA: u64 = 0xffff_ffd0_0000_0000;
/// In the first and last kernel top-level slots (256 and 511), to show the whole upper half is shared.
const KERNEL_LOW_SLOT: u64 = 0xffff_ffc0_0000_1000;
const KERNEL_HIGH_SLOT: u64 = 0xffff_ffff_8020_0000;
const KERNEL_LAST_SLOT: u64 = 0xffff_ffff_c000_0000; // slot 511

struct World {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: kcore::job::Jobs,
    kernel: PageTable,
    proc: AddressSpace,
    baseline: usize,
}

/// A kernel table with one mapped kernel page, and a process table sharing its upper half.
fn world() -> World {
    let mut mm = Mm {
        db: FrameDb::new(3000, 400),
        mem: FakeMem::default(),
    };
    let baseline = mm.db.free_count();
    let mut kernel = PageTable::new(&mut mm).unwrap();
    kernel.map(&mut mm, KERNEL_VA, 3399, Perms::RW).unwrap(); // a kernel-only page
    kernel
        .map(&mut mm, KERNEL_LOW_SLOT, 3398, Perms::RW)
        .unwrap();
    kernel
        .map(&mut mm, KERNEL_HIGH_SLOT, 3397, Perms::RX)
        .unwrap();
    kernel
        .map(&mut mm, KERNEL_LAST_SLOT, 3396, Perms::R)
        .unwrap();
    let proc = AddressSpace::new(PageTable::new_with_kernel_half(&mut mm, &kernel).unwrap());
    World {
        mm,
        vmos: Vmos::new(),
        jobs: kcore::job::Jobs::new(),
        kernel,
        proc,
        baseline,
    }
}

fn region(w: &mut World, start: u64, pages: u64, perms: Perms) -> u64 {
    let id = w.vmos.create(&mut w.jobs, pages).id;
    let rid = w.vmos.vr(id);
    w.proc
        .map_region(&mut w.vmos, start, pages, rid, 0, perms)
        .unwrap();
    id
}

/// The kernel's record: versions 1 (16 bytes) and 2 (24 bytes).
const MIN: usize = 16;
const KNOWN: usize = 24;

impl World {
    fn rec(&mut self, ptr: u64, size: u64) -> Result<Vec<u8>, Status> {
        read_versioned(
            &mut self.proc,
            &mut self.mm,
            &mut self.vmos,
            &mut self.jobs,
            ptr,
            size,
            (MIN, KNOWN),
        )
    }
    fn put(&mut self, va: u64, data: &[u8]) {
        kcore::usercopy::copy_to_user(
            &mut self.proc,
            &mut self.mm,
            &mut self.vmos,
            &mut self.jobs,
            va,
            data,
        )
        .unwrap();
    }
    fn teardown(mut self) {
        for s in [0x1_0000u64, 0x2_0000] {
            let _ = self
                .proc
                .unmap_region(&mut self.mm, &mut self.vmos, &mut self.jobs, s);
        }
        for id in 1..=8u64 {
            let _ = self.vmos.release(&mut self.mm, &mut self.jobs, id);
        }
        self.proc
            .destroy_user(&mut self.mm, &mut self.vmos, &mut self.jobs);
        self.kernel.destroy(&mut self.mm);
        assert_eq!(
            self.mm.db.free_count(),
            self.baseline,
            "everything came back"
        );
    }
}

const AT: u64 = 0x1_0000;

/// A record of `n` bytes at `AT`, byte `i` being `i + 1` (never zero below 255).
fn fill(w: &mut World, n: usize) {
    let data: Vec<u8> = (0..n).map(|i| (i % 250) as u8 + 1).collect();
    w.put(AT, &data);
}

fn want(n: usize) -> Vec<u8> {
    let mut v: Vec<u8> = (0..n.min(KNOWN)).map(|i| (i % 250) as u8 + 1).collect();
    v.resize(KNOWN, 0);
    v
}

#[test]
fn a_size_below_the_minimum_is_invalid_args() {
    let mut w = world();
    region(&mut w, AT, 2, Perms::RW.user());
    fill(&mut w, 64);
    for size in [0, 1, MIN as u64 - 1] {
        assert_eq!(w.rec(AT, size), Err(Status::InvalidArgs), "size {size}");
    }
    // and it is refused before the pointer is looked at
    assert_eq!(w.rec(0, 0), Err(Status::InvalidArgs));
    w.teardown();
}

#[test]
fn exactly_the_minimum_and_between_versions_are_zero_extended() {
    let mut w = world();
    region(&mut w, AT, 2, Perms::RW.user());
    fill(&mut w, 64);
    for size in MIN..KNOWN {
        let r = w.rec(AT, size as u64).unwrap();
        assert_eq!(r.len(), KNOWN, "the result is always the kernel's size");
        assert_eq!(
            r,
            want(size),
            "size {size}: the bytes asked for, the rest zero"
        );
        assert!(
            r[size..].iter().all(|&b| b == 0),
            "size {size}: missing fields are zero"
        );
    }
    w.teardown();
}

#[test]
fn exactly_known_is_copied_whole() {
    let mut w = world();
    region(&mut w, AT, 2, Perms::RW.user());
    fill(&mut w, 64);
    assert_eq!(w.rec(AT, KNOWN as u64).unwrap(), want(KNOWN));
    w.teardown();
}

#[test]
fn a_longer_record_with_a_zero_tail_is_accepted() {
    let mut w = world();
    region(&mut w, AT, 2, Perms::RW.user());
    for size in [KNOWN + 1, KNOWN + 8, 100, VERSIONED_MAX] {
        let mut data: Vec<u8> = (0..size).map(|i| (i % 250) as u8 + 1).collect();
        data[KNOWN..].fill(0);
        w.put(AT, &data);
        let r = w.rec(AT, size as u64).unwrap();
        assert_eq!(r, want(KNOWN), "size {size}");
    }
    w.teardown();
}

#[test]
fn a_non_zero_byte_past_the_known_record_is_not_supported() {
    let mut w = world();
    region(&mut w, AT, 2, Perms::RW.user());
    for size in [KNOWN + 1, KNOWN + 9, 200] {
        for at in KNOWN..size {
            let mut data = vec![0u8; size];
            data[..KNOWN].fill(0x55);
            data[at] = 1;
            w.put(AT, &data);
            assert_eq!(
                w.rec(AT, size as u64),
                Err(Status::NotSupported),
                "size {size}, byte {at}"
            );
        }
    }
    // the last byte of the largest record
    let mut data = vec![0u8; VERSIONED_MAX];
    data[VERSIONED_MAX - 1] = 0x80;
    w.put(AT, &data);
    assert_eq!(w.rec(AT, VERSIONED_MAX as u64), Err(Status::NotSupported));
    w.teardown();
}

#[test]
fn a_size_over_4096_is_invalid_args_whatever_it_holds() {
    let mut w = world();
    region(&mut w, AT, 2, Perms::RW.user());
    for size in [VERSIONED_MAX as u64 + 1, 1 << 20, u64::MAX, 1 << 32 | 24] {
        assert_eq!(w.rec(AT, size), Err(Status::InvalidArgs), "size {size}");
    }
    w.teardown();
}

#[test]
fn a_bad_pointer_is_invalid_args() {
    let mut w = world();
    region(&mut w, AT, 2, Perms::RW.user());
    region(&mut w, 0x2_0000, 1, Perms::R); // mapped, but not for users
    for ptr in [
        0,
        BASE - 1,
        KERNEL_VA,
        0x9_0000,
        0x2_0000,
        TOP - 8,
        u64::MAX - 7,
    ] {
        assert_eq!(
            w.rec(ptr, KNOWN as u64),
            Err(Status::InvalidArgs),
            "ptr {ptr:#x}"
        );
    }
    // a record that runs off the end of the mapping: the second page is not there
    assert_eq!(
        w.rec(AT + 2 * 4096 - 8, KNOWN as u64),
        Err(Status::InvalidArgs)
    );
    // a long record whose zero tail runs off the end of the mapping is as bad: the whole record is read
    assert_eq!(w.rec(AT + 2 * 4096 - 32, 64), Err(Status::InvalidArgs));
    w.teardown();
}

#[test]
fn a_record_may_cross_a_page_boundary() {
    let mut w = world();
    region(&mut w, AT, 2, Perms::RW.user());
    for back in [1u64, 8, 16, 23] {
        let at = AT + 4096 - back;
        let data: Vec<u8> = (0..KNOWN).map(|i| (i % 250) as u8 + 1).collect();
        w.put(at, &data);
        assert_eq!(
            w.rec(at, KNOWN as u64).unwrap(),
            data,
            "{back} bytes before the boundary"
        );
    }
    // the first page of a record that is short and ends exactly at the boundary
    w.put(AT + 4096 - 16, &[9u8; 16]);
    let mut short = vec![9u8; 16];
    short.resize(KNOWN, 0);
    assert_eq!(w.rec(AT + 4096 - 16, 16).unwrap(), short);
    w.teardown();
}

#[test]
fn a_refused_read_changes_nothing() {
    let mut w = world();
    region(&mut w, AT, 2, Perms::RW.user());
    let mut data = vec![0u8; 64];
    data[..KNOWN].fill(0x33);
    data[40] = 9;
    w.put(AT, &data);
    let free = w.mm.db.free_count();
    for (ptr, size) in [(AT, 64u64), (AT, 8), (0, 24), (AT, 5000)] {
        assert!(w.rec(ptr, size).is_err());
    }
    assert_eq!(w.mm.db.free_count(), free, "no frame taken");
    let back =
        kcore::usercopy::copy_from_user(&mut w.proc, &mut w.mm, &mut w.vmos, &mut w.jobs, AT, 64)
            .unwrap();
    assert_eq!(back, data, "user memory is as it was");
    w.teardown();
}
