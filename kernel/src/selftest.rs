//! The kernel's self-tests (S1: memory). Each reports as a `##TEST` line. Tests
//! that touch lazily committed memory run inside `balanced`, which also checks the
//! frame count returns to what it was: "map/unmap/fault sequences return
//! allocation counts to baseline" (the old roadmap, S1).

use crate::{kmem, trap};
use abi::layout::LAZY_TEST_BASE;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};
use kcore::aspace::FaultError;
use kcore::pagetable::Perms;

type Outcome = Result<(), String>;

/// A refused allocation in a test, as the outcome's error.
fn oom(_: kcore::fmap::NoMem) -> String {
    String::from("out of memory")
}

fn ensure(condition: bool, what: &str) -> Outcome {
    if condition {
        Ok(())
    } else {
        Err(String::from(what))
    }
}

fn ensure_eq<T: PartialEq + core::fmt::Debug>(got: T, want: T, what: &str) -> Outcome {
    if got == want {
        Ok(())
    } else {
        Err(format!("{what}: got {got:?}, want {want:?}"))
    }
}

/// Run `body`, then require that no frame leaked.
fn balanced(body: impl FnOnce() -> Outcome) -> Outcome {
    let before = kmem::free_frames_accounted();
    body()?;
    let after = kmem::free_frames_accounted();
    ensure_eq(
        after,
        before,
        "free frames after the test (leak if smaller)",
    )?;
    kmem::frame_ops()
        .mm()
        .db
        .audit()
        .map_err(|e| format!("frame database audit: {e}"))
}

/// A VMO of two pages in a family of its own, made through a session as the kernel's calls make one.
fn family_vmo(m: &mut crate::vmofam::Session) -> Result<kcore::aspace::VmoRef, String> {
    use kcore::vmofam::MemAccess;
    let uid = m.uids(1).map_err(|e| format!("a uid: {e:?}"))?;
    let f = m.fresh().map_err(|e| format!("a family: {e:?}"))?;
    f.vmos.reserve_one().map_err(|e| format!("room: {e:?}"))?;
    let r = f
        .vmos
        .create_in(f.jobs, 2, kcore::job::JobId::ROOT, uid)
        .map_err(|e| format!("create: {e:?}"))?;
    m.end();
    Ok(r)
}

/// VID1 (CNT1): the kernel's session checks the uid when it opens a section for a `VmoRef` (`Session::fam_keyed`): the live ref opens its family, a ref of
/// the same id with another uid opens the void and then the live ref opens the family again, `family_of` (by tag, no uid check) opens the family for
/// either, and a ref whose VMO was released opens the void.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn a_stale_uid_opens_the_void_in_the_kernels_session() -> Outcome {
    use kcore::aspace::VmoRef;
    use kcore::vmofam::MemAccess;
    balanced(|| {
        let mut m = crate::vmofam::Session::local();
        let r = family_vmo(&mut m)?;
        ensure_eq(m.fam(r).vmos.pages(r.id), Some(2), "the live ref")?;
        let stale = VmoRef {
            id: r.id,
            uid: r.uid.wrapping_add(1),
        };
        ensure_eq(
            m.fam(stale).vmos.pages(r.id),
            None,
            "the same place with another uid, from the live family's section",
        )?;
        ensure_eq(
            m.fam(r).vmos.pages(r.id),
            Some(2),
            "the live ref again after the void",
        )?;
        m.end();
        ensure_eq(
            m.fam(stale).vmos.pages(r.id),
            None,
            "the same place with another uid, from no section",
        )?;
        ensure_eq(
            m.family_of(stale).vmos.pages(r.id),
            Some(2),
            "the family by its tag, with no uid check",
        )?;
        let f = m.fam(r);
        f.vmos
            .release(f.mm, f.jobs, r.id)
            .map_err(|e| format!("release: {e:?}"))?;
        m.end();
        ensure_eq(m.fam(r).vmos.pages(r.id), None, "a released VMO")?;
        m.end();
        Ok(())
    })
}

/// VID1 review, OMM2: a family whose VMOs are all gone but which has a fence sleeper linked stays in the table (`Session::end` does not retire it while its
/// list of sleepers is not empty), so the walk's end, which finds the family by its tag, collects and wakes the sleeper; the family goes only after.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn a_family_with_a_fence_sleeper_linked_stays_until_the_walks_end_wakes_it() -> Outcome {
    use kcore::fence::{FenceSleeper, Sleepers};
    use kcore::vmofam::MemAccess;
    balanced(|| {
        let mut m = crate::vmofam::Session::local();
        let r = family_vmo(&mut m)?;
        let node = FenceSleeper::new(1, r);
        m.fam(r);
        m.fence_sleepers(|_, l| {
            let id = klock::waitlist::WaitList::id_of(&node);
            l.link(id);
        });
        let f = m.fam(r);
        f.vmos
            .release(f.mm, f.jobs, r.id)
            .map_err(|e| format!("release: {e:?}"))?;
        m.end();
        ensure(
            crate::vmofam::FamPin::of(r).is_some(),
            "the family with a sleeper linked is still in the table after its last VMO went",
        )?;
        let got = {
            let _ = ksys::fence::collect_family(&mut m, r);
            let mut out = [0u64; 4];
            let n = m.fence_sleepers(|_, l| kcore::fence::collect(l, &[r], &mut out));
            ensure_eq(out[0], 1, "the sleeper's thread")?;
            n
        };
        m.end();
        ensure_eq(got, 1, "the walk's end collected the sleeper")?;
        ensure(node.is_woken(), "and woke it")?;
        ensure(
            crate::vmofam::FamPin::of(r).is_none(),
            "with the list empty the family goes",
        )
    })
}

/// VID2 (CNT1, OD415): a family's tag comes round (its slot's generations wrapped), so the family made after one has gone has **its tag**, and its VMO, the first
/// of a fresh store, has its id. A ref of the earlier VMO then opens the void (the uid is the later one's), the later ref opens the family, `family_of` (by tag)
/// opens the later family for either, and the earlier family's pin finds the later cell. The kernel's table with its real cells, on whatever hart this runs.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn a_stale_ref_whose_family_tag_came_round_finds_its_vmo_gone() -> Outcome {
    use kcore::vmofam::MemAccess;
    balanced(|| {
        let mut m = crate::vmofam::Session::local();
        for _ in 0..16 {
            let a = family_vmo(&mut m)?;
            let f = m.fam(a);
            f.vmos
                .release(f.mm, f.jobs, a.id)
                .map_err(|e| format!("release: {e:?}"))?;
            m.end();
            ensure(
                crate::vmofam::FamPin::of(a).is_none(),
                "the family went: its tag opens nothing",
            )?;
            crate::vmofam::bring_tag_round(u32::try_from(a.id >> 32).unwrap_or(0));
            let b = family_vmo(&mut m)?;
            if b.id >> 32 != a.id >> 32 {
                // (another hart took the slot in between: try again)
                let f = m.fam(b);
                f.vmos
                    .release(f.mm, f.jobs, b.id)
                    .map_err(|e| format!("release: {e:?}"))?;
                m.end();
                continue;
            }
            ensure(a.uid != b.uid, "the later VMO has another uid")?;
            ensure_eq(a.id, b.id, "and the same id: the place is the same")?;
            ensure_eq(
                m.fam(a).vmos.pages(a.id),
                None,
                "the earlier ref finds its VMO gone",
            )?;
            ensure_eq(
                m.fam(b).vmos.pages(b.id),
                Some(2),
                "the later ref finds its own",
            )?;
            ensure_eq(
                m.family_of(a).vmos.pages(b.id),
                Some(2),
                "by the tag alone the later family opens",
            )?;
            m.end();
            let pin = crate::vmofam::FamPin::of(a);
            ensure(
                pin.is_some(),
                "a pin by the old ref's id finds the later family's cell (the caller's uid check is what refuses it)",
            )?;
            // (the fence's join: the walker is read by ref, so a walk of the later VMO is not the earlier ref's, and the join links nothing)
            if let Some(pin) = &pin {
                let f = m.fam_pinned(pin);
                f.vmos.set_walker(b.id, 5);
                ensure_eq(f.vmos.walker(a), None, "the earlier ref has no walker")?;
                ensure_eq(f.vmos.walker(b), Some(5), "the later ref has its own")?;
                f.vmos.clear_walker(b, 5);
                m.end();
            }
            drop(pin);
            let f = m.fam(b);
            f.vmos
                .release(f.mm, f.jobs, b.id)
                .map_err(|e| format!("release: {e:?}"))?;
            m.end();
            return Ok(());
        }
        Err(String::from("the tag did not come round in 16 tries"))
    })
}

/// VID2: a session holding a **dead** family's cell open (a fence sleeper's pin, `fam_pinned`, after the family went) does not take it for the later family that
/// has its tag when it opens that family's VMO: `fam` and `family_of` ignore the "same family" shortcut for a dead cell.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn a_session_holding_a_dead_cell_open_opens_the_later_family_with_its_tag() -> Outcome {
    use kcore::vmofam::MemAccess;
    balanced(|| {
        let mut m = crate::vmofam::Session::local();
        for _ in 0..16 {
            let a = family_vmo(&mut m)?;
            let Some(pin) = crate::vmofam::FamPin::of(a) else {
                return Err(String::from("no pin on a live family"));
            };
            let f = m.fam(a);
            f.vmos
                .release(f.mm, f.jobs, a.id)
                .map_err(|e| format!("release: {e:?}"))?;
            m.end(); // (the family goes; the pin keeps its cell)
            crate::vmofam::bring_tag_round(u32::try_from(a.id >> 32).unwrap_or(0));
            let b = family_vmo(&mut m)?;
            if b.id >> 32 != a.id >> 32 {
                let f = m.fam(b);
                f.vmos
                    .release(f.mm, f.jobs, b.id)
                    .map_err(|e| format!("release: {e:?}"))?;
                m.end();
                drop(pin);
                continue;
            }
            let _ = m.fam_pinned(&pin); // (the dead cell of A is open)
            ensure_eq(
                m.fam(b).vmos.pages(b.id),
                Some(2),
                "fam of the later ref, from a section on the dead cell",
            )?;
            let _ = m.fam_pinned(&pin);
            ensure_eq(
                m.family_of(b).vmos.pages(b.id),
                Some(2),
                "family_of by the tag, from a section on the dead cell",
            )?;
            m.end();
            drop(pin);
            let f = m.fam(b);
            f.vmos
                .release(f.mm, f.jobs, b.id)
                .map_err(|e| format!("release: {e:?}"))?;
            m.end();
            return Ok(());
        }
        Err(String::from("the tag did not come round in 16 tries"))
    })
}

const PAGE: u64 = 4096;
const MIB2: u64 = 2 * 1024 * 1024;

fn read(va: u64) -> u64 {
    // SAFETY: deliberately touches a kernel address that may be lazily committed;
    // a missing page faults and the trap handler either maps it or (in the
    // `expect_refused` tests) records the refusal and steps over this load.
    unsafe { read_volatile(va as *const u64) }
}

fn write(va: u64, value: u64) {
    // SAFETY: as for `read`.
    unsafe { write_volatile(va as *mut u64, value) }
}

fn paging_enabled() -> Outcome {
    ensure_eq(
        crate::arch::aspace_current() >> 60,
        8,
        "address-space mode (8 = Sv39)",
    )
}

fn runs_in_the_upper_half() -> Outcome {
    let pc = runs_in_the_upper_half as *const () as u64;
    let marker = 0u8;
    let sp = core::ptr::addr_of!(marker) as u64;
    ensure(
        (pc as i64) >> 38 == -1,
        "code address is in the Sv39 upper half",
    )?;
    ensure(
        (sp as i64) >> 38 == -1,
        "stack address is in the Sv39 upper half",
    )?;
    ensure(
        pc >= abi::layout::KERNEL_VIRT_BASE,
        "code is at the kernel's linked address",
    )
}

fn low_half_is_empty() -> Outcome {
    let mut k_g = crate::vmofam::Session::kernel_as();
    let k = k_g.parts_as();
    for va in [
        0x1000,
        0x10_0000,
        0x1000_0000,
        0x8000_0000,
        0x8020_0000,
        0x8800_0000,
        kmem::stats().image_first << 12, // wherever the image actually is
    ] {
        ensure(
            k.aspace.table().translate(k.mm, va).is_none(),
            &format!("{va:#x} must not be mapped (the boot identity map is gone)"),
        )?;
    }
    Ok(())
}

fn kernel_mappings_are_w_xor_x() -> Outcome {
    let mut k_g = crate::vmofam::Session::kernel_as();
    let k = k_g.parts_as();
    let (mut leaves, mut bad) = (0, 0);
    k.aspace.table().for_each_leaf(k.mm, &mut |va, t, level| {
        leaves += 1;
        // a large leaf is legal only in the direct map (MM3) and only as plain data: read-write, never executable, never user
        let large_ok = level == 0
            || ((crate::kmem::direct_base()..crate::kmem::direct_base() + (1 << 36)).contains(&va)
                && t.perms == Perms::RW);
        if (t.perms.write && t.perms.exec) || !large_ok || t.perms.user {
            bad += 1;
        }
    });
    ensure(leaves > 100, "the kernel table has leaves")?;
    ensure_eq(bad, 0, "leaves that are W+X, huge or user-accessible")
}

#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn kernel_sections_have_the_right_permissions() -> Outcome {
    let mut k_g = crate::vmofam::Session::kernel_as();
    let k = k_g.parts_as();
    let s = kmem::sections();
    // Every page of every section, not just the first.
    for (name, (start, end), want) in [
        ("text", s.text, Perms::RX),
        ("rodata", s.rodata, Perms::R),
        ("data", s.data, Perms::RW),
    ] {
        let mut va = start;
        while va < end {
            let t = k
                .aspace
                .table()
                .translate(k.mm, va)
                .ok_or_else(|| format!("{name} page {va:#x} is unmapped"))?;
            ensure_eq(t.perms, want, &format!("{name} page {va:#x}"))?;
            ensure_eq(
                t.pfn,
                (va - crate::arch::kernel_delta()) >> 12,
                &format!("{name} page {va:#x} maps to its physical load address"),
            )?;
            va += PAGE;
        }
    }
    // Executable pages exist only in the text section.
    let mut stray = 0;
    k.aspace.table().for_each_leaf(k.mm, &mut |va, t, _| {
        if t.perms.exec && !(s.text.0..s.text.1).contains(&va) {
            stray += 1;
        }
    });
    ensure_eq(stray, 0, "executable pages outside text")
}

/// Every direct-map leaf maps usable RAM (the frames the database manages and the metadata the database lives in; never the kernel image
/// or the firmware's reserved ranges), or is one of the device pages or the tree's own frames.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn direct_map_does_not_alias_the_image() -> Outcome {
    let mut k_g = crate::vmofam::Session::kernel_as();
    let k = k_g.parts_as();
    let st = kmem::stats();
    // (the whole image, page by page: nothing of it is reachable through the direct map, whatever the leaf sizes. The firmware's own
    // reservation is the tree's business; the RAM between it and the image is ordinary usable memory now)
    for pfn in st.image_first..st.image_end {
        ensure(
            k.aspace
                .table()
                .translate(k.mm, crate::kmem::direct_base() + (pfn << 12))
                .is_none(),
            "a page of the kernel image or firmware is reachable through the direct map",
        )?;
    }
    let usable = kmem::usable_ranges();
    let (mut in_map, mut aliases, mut devices, mut outside) = (0, 0, 0, 0);
    let (mut leaves, mut level1) = (0u64, 0u64);
    k.aspace.table().for_each_leaf(k.mm, &mut |va, t, level| {
        if (crate::kmem::direct_base()..crate::kmem::direct_base() + (1 << 36)).contains(&va) {
            let pages = 1u64 << (9 * level);
            in_map += pages; // pages, whatever the leaf's size
            leaves += 1;
            if level >= 1 {
                level1 += pages; // pages covered by large leaves (2 MiB, and 1 GiB on a big machine)
            }
            if t.pfn < st.image_end && t.pfn + pages > st.image_first {
                aliases += 1; // a leaf that covers part of the image
            }
            if t.pfn < st.ram_first {
                devices += 1;
            }
            if va - crate::kmem::direct_base() != t.pfn << 12 {
                aliases += 1; // not the direct map's own formula
            }
            // a read-write leaf lies wholly inside a usable range; anything else is a device page (below RAM) or one of the tree's
            // read-only pages
            let inside = usable
                .iter()
                .any(|&(f, c)| t.pfn >= f && t.pfn + pages <= f + c as u64);
            if t.perms.write && !inside && t.pfn >= st.ram_first {
                outside += 1;
            }
            if !t.perms.write && t.pfn >= st.ram_first && !(t.perms.read && pages == 1) {
                outside += 1; // only the tree's pages are read-only RAM, one frame each
            }
        }
    });
    ensure(in_map > 1000, "the direct map has pages")?;
    // MM3: RAM is mapped with 2 MiB pages (a 256 MiB machine has about 126 of them) and 4 KiB pages only at the edges and around the
    // tree, not tens of thousands of small leaves
    ensure(
        level1 >= st.usable_frames / 2,
        "most of the direct map is large pages",
    )?;
    // leaves: large pages are few; the small ones are the edges and the tree's pages
    ensure(leaves < 3000, "the direct map has few leaves")?;
    ensure_eq(
        devices,
        2 + crate::aia::pages().count() + crate::iommu::page().iter().count(),
        "device pages in the direct map",
    )?;
    ensure_eq(
        outside,
        0,
        "direct-map leaves that are not usable memory, a device page or a tree page",
    )?;
    ensure_eq(
        aliases,
        0,
        "direct-map leaves aliasing the image, firmware or a wrong address",
    )
}

/// PL4: the frame count matches the machine. What does not need the harness's word is checked always: the allocator's total is the managed
/// frames, and the reserved part of RAM covers at least the kernel image (a tree that reserved nothing would hand out the image's frames)
/// and is the image plus a little (firmware, the tree). The harness says how much RAM it gave QEMU (`ram=<size>` on the kernel line:
/// `128M`, `4G`, or bytes); the tree must describe exactly that.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn ram_matches_the_machine() -> Outcome {
    let st = kmem::stats();
    let image = st.image_end - st.image_first;
    let reserved = st.memory_frames - st.usable_frames;
    ensure_eq(
        k_total_frames(),
        st.managed_frames,
        "the allocator's total is the managed frames",
    )?;
    ensure(
        reserved >= image,
        "the reserved part of RAM covers the image",
    )?;
    ensure(
        st.meta_frames * 4096
            >= st.managed_frames * (kcore::buddy::LINK_BYTES + kcore::frame::RECORD_BYTES) as u64,
        "the frames set aside for the metadata hold one entry per managed frame",
    )?;
    ensure(
        reserved < image + 2048,
        "the reserved part of RAM is the image and a little more",
    )?;
    let Some(want) = crate::dtb::boot_arg_value("ram=") else {
        return Ok(()); // a boot without the harness (the interactive targets): nothing to compare
    };
    let (num, shift) = match want.as_bytes().last() {
        Some(b'M') => (&want[..want.len() - 1], 20),
        Some(b'G') => (&want[..want.len() - 1], 30),
        _ => (want.as_str(), 0),
    };
    let bytes = num.parse::<u64>().map_err(|_| "ram= is not a number")? << shift;
    ensure_eq(
        st.memory_frames,
        bytes.min(abi::layout::DIRECT_MAP_PHYS_LIMIT - st.ram_first * 4096) / 4096,
        "the frames of RAM the device tree describes",
    )
}

/// PL5b: the console fallback proves itself. Under the boot word `console=sbi` (`make os-boot-test-sbi-console`) output must really go through the
/// firmware: the switch happened, bytes went that way (this test's own line included) and the firmware refused none. Without the word the
/// kernel prints on the UART the tree named, and nothing went through the firmware.
fn the_console_is_where_the_boot_line_says() -> Outcome {
    let (bytes, refused) = crate::console::sbi_counts();
    if crate::dtb::boot_arg_present("console=sbi") {
        ensure(
            crate::console::sbi_forced(),
            "console=sbi switched the console",
        )?;
        ensure(
            bytes > 0,
            "output went through the firmware's debug console",
        )?;
        ensure_eq(refused, 0, "bytes the firmware's debug console refused")
    } else {
        ensure(
            !crate::console::sbi_forced(),
            "the console was not switched without the word",
        )?;
        ensure(
            crate::console::base().is_some(),
            "the tree named a UART and the kernel found it",
        )?;
        ensure_eq(bytes, 0, "bytes sent through the firmware without the word")
    }
}

/// PL4c: the image is where the loader put it, and the kernel found out. The harness names the address it built the image for
/// (`load=0x...` on the kernel line; only the load-address boot test does) and the image's physical start, worked out by the early boot
/// code from its own address, must be that: a kernel that quietly ran from the default address would pass every other test.
/// HD1: the pool is seeded exactly when the tree has a seed (a stripped tree is booted with `-dtb`), and what it produces is not constant.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn the_entropy_pool_is_seeded_as_the_tree_says() -> Outcome {
    let blob = crate::dtb::dtb_blob().ok_or_else(|| String::from("no device tree"))?;
    let seeds = kcore::fdt::chosen_seeds(blob).unwrap_or_default();
    let nonzero = |r: Option<(usize, usize)>| {
        r.and_then(|(o, l)| blob.get(o..o + l))
            .is_some_and(|b| b.iter().any(|&x| x != 0))
    };
    let want = nonzero(seeds.rng_seed) || nonzero(seeds.kaslr_seed);
    ensure_eq(
        crate::entropy::seeded(),
        want,
        "seeded exactly when the tree has a non-zero seed (this machine has no Zkr)",
    )?;
    let (mut a, mut b) = ([0u8; 16], [0u8; 16]);
    ensure(
        crate::entropy::fill(&mut a) && crate::entropy::fill(&mut b),
        "the pool fills",
    )?;
    ensure(a != b && a != [0; 16], "two draws differ and are not zero")?;
    ensure(crate::entropy::below(0).is_none(), "below(0) is refused")?;
    ensure(
        (0..50).all(|_| crate::entropy::below(7).is_some_and(|x| x < 7)),
        "below(7) stays below 7",
    )?;
    ensure(
        crate::entropy::first_output() != 0,
        "the first output was recorded",
    )
}

/// HD3: the slide and the direct map's move that the early boot code (assembly, reading the tree itself) chose are what `kcore::kaslr` says the tree's seed gives, or
/// nothing under `kaslr=off` or with no seed; the slide is a multiple of 2 MiB and the image still lies inside its slot; and the direct map starts where the
/// move says.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn kaslr_choice_follows_the_seed() -> Outcome {
    let blob = crate::dtb::dtb_blob().ok_or("no device tree")?;
    let seeds = kcore::fdt::chosen_seeds(blob).ok_or("the tree has no /chosen")?;
    let part = |r: Option<(usize, usize)>| -> Option<&[u8]> {
        r.and_then(|(o, l)| blob.get(o..o.checked_add(l)?))
    };
    let seed = kcore::kaslr::seed(part(seeds.kaslr_seed), part(seeds.rng_seed));
    let sec = kmem::sections();
    let pages = (sec.data.1 - sec.text.0).div_ceil(2 << 20);
    let off = crate::dtb::boot_arg_value("kaslr=").as_deref() == Some("off");
    let (s, k) = if off {
        (0, 0)
    } else {
        kcore::kaslr::choose(seed, pages)
    };
    ensure_eq(crate::arch::slide() >> 21, s, "the slide, in 2 MiB pages")?;
    ensure(
        crate::arch::slide().is_multiple_of(2 << 20),
        "the slide is a multiple of 2 MiB",
    )?;
    ensure_eq(
        crate::arch::direct_shift(),
        k,
        "the direct map's move, in GiB",
    )?;
    ensure_eq(
        crate::kmem::direct_base(),
        abi::layout::DIRECT_BASE + (k << 30),
        "the direct map starts where the move says",
    )?;
    ensure(
        sec.text.0 >= abi::layout::KERNEL_VIRT_BASE && sec.data.1 <= 0xffff_ffff_c000_0000,
        "the image lies inside its top-level slot",
    )
}

fn the_image_is_where_the_loader_put_it() -> Outcome {
    let st = kmem::stats();
    let delta = crate::arch::kernel_delta();
    ensure_eq(
        abi::layout::KERNEL_VIRT_BASE + crate::arch::slide() - delta,
        st.image_first << 12,
        "the image's physical start is its link address plus the slide minus the delta",
    )?;
    ensure(
        (st.image_first << 12).is_multiple_of(2 << 20),
        "the image is loaded at a multiple of 2 MiB",
    )?;
    let Some(want) = crate::dtb::boot_arg_value("load=") else {
        // a boot without the harness (the interactive targets) says nothing; the harness always does (`ram=` is its mark)
        return if crate::dtb::boot_arg_value("ram=").is_some() {
            Err("the harness did not say where it loaded the image (load=)".into())
        } else {
            Ok(())
        };
    };
    let want =
        u64::from_str_radix(want.trim_start_matches("0x"), 16).map_err(|_| "load= is not hex")?;
    ensure_eq(
        st.image_first << 12,
        want,
        "the image's physical start is where the harness loaded it",
    )
}

fn k_total_frames() -> u64 {
    crate::irq::off(|| kmem::frame_ops().mm().db.total() as u64)
}

#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn heap_works() -> Outcome {
    let mut v: kcore::chunkvec::ChunkVec<u64> = kcore::chunkvec::ChunkVec::new(); // (in blocks of at most the stated order, OD227 point 7)
    for i in 0..10_000 {
        v.try_push(i * 3).map_err(oom)?;
    }
    ensure_eq(v.iter().sum::<u64>(), 3 * (9_999 * 10_000 / 2), "sum")?;
    let b = Box::new([7u8; 4096]);
    ensure_eq(
        b.iter().map(|&x| x as u32).sum::<u32>(),
        7 * 4096,
        "boxed array",
    )?;
    drop(v);
    drop(b);
    let strings: Vec<String> = (0..200).map(|i| format!("entry {i}")).collect();
    ensure_eq(strings[199].as_str(), "entry 199", "strings")
}

fn frame_database_is_sane() -> Outcome {
    let mut g = kmem::frame_ops();
    let db = &g.mm().db;
    ensure(db.free_count() > 20_000, "plenty of free frames at boot")?;
    db.audit().map_err(|e| format!("audit: {e}"))
}

/// Create a VMO of `pages` pages and one region over all of it at `va`.
fn region(va: u64, pages: u64, perms: Perms) -> kcore::aspace::VmoRef {
    let mut k_g = crate::vmofam::Session::kernel_as();
    let uid = kcore::vmofam::MemAccess::uids(&mut k_g, 1).expect("a uid");
    let k = k_g.parts_as();
    let id = k
        .vmos
        .create_in(k.jobs, pages, kcore::job::JobId::ROOT, uid)
        .expect("the root job can commit");
    // (the region's page tables are built and charged to the root job when it is mapped, as `process_map` does it: T297)
    k.aspace
        .reserve_tables(k.mm, k.jobs, kcore::job::JobId::ROOT, va, pages)
        .expect("reserve_tables");
    k.aspace
        .map_region(k.vmos, va, pages, id, 0, perms)
        .expect("map_region");
    id
}

/// The most pages any region of these tests has: `teardown` gives back the tables of that many pages from each start.
const REGION_PAGES_MAX: u64 = 8;

fn teardown(vmo: kcore::aspace::VmoRef, starts: &[u64]) {
    let mut k_g = crate::vmofam::Session::kernel_as();
    let k = k_g.parts_as();
    for &s in starts {
        k.aspace
            .unmap_region(k.mm, k.vmos, k.jobs, s)
            .expect("unmap_region");
        k.aspace
            .release_tables(k.mm, k.jobs, kcore::job::JobId::ROOT, s, REGION_PAGES_MAX);
    }
    trap::flush_tlb();
    k.vmos.release(k.mm, k.jobs, vmo.id).expect("destroy vmo");
}

fn free() -> usize {
    kmem::free_frames_accounted()
}

fn lazy_commit_on_read() -> Outcome {
    balanced(|| {
        let before = free();
        let vmo = region(LAZY_TEST_BASE, 4, Perms::RW);
        // the level-1 and level-0 tables under an empty slot are built with the region (T297), and no data page
        ensure_eq(
            before - free(),
            2,
            "creating a region builds its tables and allocates nothing else",
        )?;
        ensure_eq(read(LAZY_TEST_BASE + 8), 0, "a fresh page reads as zero")?;
        ensure_eq(
            before - free(),
            3,
            "the first fault takes one data page and no table",
        )?;
        teardown(vmo, &[LAZY_TEST_BASE]);
        Ok(())
    })
}

/// MLK4 (census G3): a page fault taken from supervisor mode keeps the path of the code it interrupted and counts no entry of a fault path. This thread reads a lazy
/// kernel page under its own tag (a kernel thread's: `other_kernel_thread`, whose rows the allow-list has for the classes the fault takes; a stand-in tag such as 200 would
/// need rows of its own for the fault's `KSTACK` takes, which the census gate would list): the fault's work is on that tag, the tag is the same after, and
/// neither fault path has an entry.
fn kernel_fault_keeps_its_path() -> Outcome {
    if !crate::census::on() {
        return Ok(()); // (a boot with `census=on` checks it)
    }
    let entries = || {
        [
            crate::census::path::FAULT_QUIET,
            crate::census::path::FAULT_FULL,
        ]
        .map(|p| crate::census::entries(usize::from(p)))
    };
    balanced(|| {
        let vmo = region(LAZY_TEST_BASE, 4, Perms::RW);
        let before = crate::irq::off(crate::census::path_now);
        let e0 = entries();
        let own = usize::from(before);
        let on_own = || -> u64 {
            (0..32)
                .map(|c| {
                    crate::census::takes(own, c, false)
                        .wrapping_add(crate::census::takes(own, c, true))
                })
                .fold(0, u64::wrapping_add)
        };
        let t0 = on_own();
        let got = read(LAZY_TEST_BASE + 8);
        let during = crate::irq::off(crate::census::path_now);
        let e1 = entries();
        let t1 = on_own();
        teardown(vmo, &[LAZY_TEST_BASE]);
        ensure(
            t1 != t0,
            "the fault's own takes are counted under the code's path",
        )?;
        ensure_eq(got, 0, "the page reads as zero")?;
        ensure_eq(during, before, "the tag after the fault is the code's own")?;
        ensure(
            before != crate::census::path::FAULT_FULL && before != crate::census::path::FAULT_QUIET,
            "the test runs under a tag that is no fault path",
        )?;
        ensure_eq(
            e1,
            e0,
            "a kernel page fault counts no entry of a fault path",
        )?;
        Ok(())
    })
}

fn lazy_commit_on_write() -> Outcome {
    balanced(|| {
        let vmo = region(LAZY_TEST_BASE, 4, Perms::RW);
        write(LAZY_TEST_BASE + PAGE + 16, 0x1122_3344_5566_7788);
        let after_first = free();
        ensure_eq(
            read(LAZY_TEST_BASE + PAGE + 16),
            0x1122_3344_5566_7788,
            "read back",
        )?;
        write(LAZY_TEST_BASE + PAGE + 24, 5);
        ensure_eq(
            free(),
            after_first,
            "touching a mapped page again allocates nothing",
        )?;
        write(LAZY_TEST_BASE + 3 * PAGE, 9); // another page: one more frame, same tables
        ensure_eq(free(), after_first - 1, "a second page costs one frame")?;
        teardown(vmo, &[LAZY_TEST_BASE]);
        Ok(())
    })
}

fn unmapped_region_is_gone() -> Outcome {
    balanced(|| {
        let vmo = region(LAZY_TEST_BASE, 2, Perms::RW);
        write(LAZY_TEST_BASE, 1);
        teardown(vmo, &[LAZY_TEST_BASE]);
        let unmapped = {
            let mut k_g = crate::vmofam::Session::kernel_as();
            let k = k_g.parts_as(); // (dropped before the access below: the fault handler takes the same locks)
            k.aspace.table().translate(k.mm, LAZY_TEST_BASE).is_none()
        };
        ensure(unmapped, "the page is unmapped")?;
        let refused = trap::expect_refused(|| {
            read(LAZY_TEST_BASE);
        });
        ensure_eq(
            refused.map(|r| r.error),
            Some(FaultError::NoRegion),
            "touching it again is refused",
        )
    })
}

#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn fault_outside_region_is_refused() -> Outcome {
    balanced(|| {
        let vmo = region(LAZY_TEST_BASE, 4, Perms::RW);
        let refused = trap::expect_refused(|| {
            read(LAZY_TEST_BASE + 4 * PAGE); // one page past the end
        });
        let r = refused.ok_or("no fault was refused")?;
        ensure_eq(r.error, FaultError::NoRegion, "error")?;
        ensure_eq(r.access, kcore::aspace::Access::Read, "the access (a load)")?;
        ensure_eq(r.addr, LAZY_TEST_BASE + 4 * PAGE, "the faulting address")?;
        teardown(vmo, &[LAZY_TEST_BASE]);
        Ok(())
    })
}

#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn write_to_read_only_region_is_refused() -> Outcome {
    balanced(|| {
        let vmo = region(LAZY_TEST_BASE, 2, Perms::R);
        ensure_eq(read(LAZY_TEST_BASE), 0, "reading is allowed")?;
        let r =
            trap::expect_refused(|| write(LAZY_TEST_BASE + 8, 1)).ok_or("no fault was refused")?;
        ensure_eq(r.error, FaultError::Denied, "error")?;
        ensure_eq(
            r.access,
            kcore::aspace::Access::Write,
            "the access (a store)",
        )?;
        ensure_eq(
            read(LAZY_TEST_BASE + 8),
            0,
            "the refused write changed nothing",
        )?;
        teardown(vmo, &[LAZY_TEST_BASE]);
        Ok(())
    })
}

#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn shared_vmo_is_one_memory() -> Outcome {
    balanced(|| {
        let a = LAZY_TEST_BASE;
        let b = LAZY_TEST_BASE + MIB2;
        let vmo = region(a, 2, Perms::RW);
        {
            let mut k_g = crate::vmofam::Session::kernel_as();
            let k = k_g.parts_as();
            k.aspace
                .reserve_tables(k.mm, k.jobs, kcore::job::JobId::ROOT, b, 2)
                .map_err(|e| format!("reserve_tables b: {e:?}"))?;
            k.aspace
                .map_region(k.vmos, b, 2, vmo, 0, Perms::R)
                .map_err(|e| format!("map_region b: {e:?}"))?;
        }
        write(a + 8, 0xfeed_f00d);
        ensure_eq(
            read(b + 8),
            0xfeed_f00d,
            "the write is visible through the other mapping",
        )?;
        {
            let mut k_g = crate::vmofam::Session::kernel_as();
            let k = k_g.parts_as(); // (dropped before `teardown`, which takes the locks again)
            let pfn = k.aspace.table().translate(k.mm, a).ok_or("a unmapped")?.pfn;
            ensure_eq(
                k.mm.db.refs(pfn),
                Some(3),
                "one reference for the VMO and one per mapping",
            )?;
            ensure_eq(
                k.aspace.table().translate(k.mm, b).ok_or("b unmapped")?.pfn,
                pfn,
                "same frame",
            )?;
        }
        teardown(vmo, &[a, b]);
        Ok(())
    })
}

fn churn_does_not_leak() -> Outcome {
    balanced(|| {
        for round in 0..200u64 {
            let vmo = region(LAZY_TEST_BASE, 8, Perms::RW);
            for p in 0..8 {
                if (round + p) % 3 != 0 {
                    write(LAZY_TEST_BASE + p * PAGE, round * 8 + p);
                }
            }
            for p in 0..8 {
                if (round + p) % 3 != 0 {
                    ensure_eq(read(LAZY_TEST_BASE + p * PAGE), round * 8 + p, "value")?;
                }
            }
            teardown(vmo, &[LAZY_TEST_BASE]);
        }
        Ok(())
    })
}

/// Every test, in order. The boot test requires exactly these names.
type Test = (&'static str, fn() -> Outcome);

/// T271 PR B (KERNEL-V1-SPEC 4.2): a request above the slabs' largest class is a whole run of frames from the leaf, addressed through the direct
/// map: 8 MiB is one block of 2048 frames (`slab::run_order`), aligned to its size, its first frame's record keeping the order, handed out
/// zeroed (OD226), paid for by a charge the allocation makes itself (it is more than the headroom's target: OD227); and when it is freed every
/// frame comes back to the leaf, exactly (the leaf's free count is what it was), the heap's run frames with it, and the next safe point credits
/// the units above the high mark (L7 holds). Boot quiet (the boot hart alone, before the scheduler): nothing else takes a frame between its
/// steps.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn a_large_allocation_is_a_frame_run_that_comes_back_exactly() -> Outcome {
    const BYTES: usize = 8 * 1024 * 1024;
    const FRAMES: usize = BYTES / 4096;
    irq_service(); // (the headroom at its target, the magazines settled)
    ensure(
        crate::heap::headroom() < FRAMES,
        "the run is more than the headroom, so it charges itself",
    )?;
    let leaf_free = || crate::irq::off(|| kmem::frame_ops().mm().db.free_count());
    let runs = || crate::heap::locked(|h| h.run_frames);
    let charge = || kmem::jobs().jobs().own(kcore::job::Own::Heap);
    let (free0, runs0, refused0) = (leaf_free(), runs(), crate::heap::refusals().0);
    let accounted = kmem::free_frames_accounted();
    let layout = core::alloc::Layout::from_size_align(BYTES, 8).map_err(|_| "a layout")?;
    // SAFETY: a valid layout of non-zero size; the block is freed below with the same layout and not used after.
    let p = crate::heap::transient(|| unsafe { alloc::alloc::alloc(layout) });
    ensure(!p.is_null(), "8 MiB from the heap")?;
    let addr = p as u64;
    let base = kmem::direct_base();
    let checks = (|| -> Outcome {
        ensure(
            addr >= base && addr < base + abi::layout::DIRECT_MAP_PHYS_LIMIT,
            "the run is in the direct map",
        )?;
        ensure(addr.is_multiple_of(BYTES as u64), "aligned to its size")?;
        let pfn = (addr - base) >> 12;
        ensure_eq(
            kmem::run_order_of(pfn),
            Some(11),
            "its first frame's record keeps the order",
        )?;
        ensure_eq(kmem::run_order_of(pfn + 1), None, "and only the first")?;
        ensure_eq(free0 - leaf_free(), FRAMES, "2048 frames left the leaf")?;
        ensure_eq(runs() - runs0, FRAMES, "and are the heap's")?;
        ensure_eq(
            kmem::free_frames_accounted(),
            accounted,
            "held by the heap, not lost",
        )?;
        ensure_eq(
            crate::heap::refusals().0,
            refused0,
            "the charge went through",
        )?;
        // SAFETY: the run this test was just given, alive until the free below, page-aligned (so word-aligned).
        let words = unsafe { core::slice::from_raw_parts_mut(p.cast::<u64>(), BYTES / 8) };
        ensure(words.iter().all(|&w| w == 0), "handed out zeroed")?;
        words.fill(0x3c3c_3c3c_3c3c_3c3c);
        ensure(
            words.iter().all(|&w| w == 0x3c3c_3c3c_3c3c_3c3c),
            "and holds what was written",
        )
    })();
    // SAFETY: allocated above with this layout, not used after.
    unsafe { alloc::alloc::dealloc(p, layout) };
    checks?;
    ensure_eq(leaf_free(), free0, "every frame came back to the leaf")?;
    ensure_eq(runs(), runs0, "the heap holds no run frame more")?;
    ensure_eq(
        crate::heap::slab_violations(),
        0,
        "the heap refused no free",
    )?;
    irq_service(); // (the units the run gave back, above the high mark, are credited)
                   // (the charge is the heap's frames and headroom less what class N drew, L7: with the run's units credited back the headroom is at most the
                   // high mark, and the account balances as before)
    let after = (
        charge(),
        crate::heap::frames_held() as u64,
        crate::heap::headroom() as u64,
        crate::heap::drawn().0,
    );
    ensure(
        after.2 <= crate::heap::HEADROOM_HIGH as u64,
        &format!(
            "the run's units went back to the commit (charge, frames, headroom, drawn {after:?})"
        ),
    )?;
    ensure_eq(
        after.0 + after.3,
        after.1 + after.2,
        "and the heap's charge is its frames and headroom (L7)",
    )
}

/// L16: this hart's frame cache hands out frames with one reference, refills in batches (the database's free count drops by whole
/// batches, not per frame), takes frames back without the database, and the leak oracle counts what it holds as free.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn frame_cache_serves_and_accounts() -> Outcome {
    use alloc::vec::Vec;
    irq_service();
    let accounted = kmem::free_frames_accounted();
    let db_free = || kmem::frame_ops().mm().db.free_count();
    let db_before = db_free();
    let mut got: Vec<u64> = Vec::new();
    for _ in 0..40 {
        got.push(kmem::frame_alloc().ok_or("a frame")?);
    }
    let mut sorted = got.clone();
    sorted.sort_unstable();
    sorted.dedup();
    ensure_eq(sorted.len(), 40, "forty different frames")?;
    ensure_eq(
        kmem::free_frames_accounted(),
        accounted - 40,
        "forty frames are out",
    )?;
    let taken = db_before - db_free();
    ensure(
        taken % kcore::fcache::BATCH == 0 && taken <= 40 + kcore::fcache::BATCH,
        "the database was asked in batches",
    )?;
    {
        let mut k = kmem::frame_ops();
        for &p in &got {
            ensure_eq(k.mm().db.refs(p), Some(1), "one reference each")?;
        }
    }
    for &p in &got {
        kmem::frame_free_sole(p);
    }
    ensure_eq(
        kmem::free_frames_accounted(),
        accounted,
        "the frames are back (the cache counts as free)",
    )?;
    ensure(
        kmem::cached_frames() > 0,
        "the cache keeps frames for the next allocation",
    )?;
    kmem::frame_ops()
        .mm()
        .db
        .audit()
        .map_err(|e| format!("frame database audit: {e}"))
}

/// MM4: small objects come from the slabs (in the direct map, aligned to their class), keep what is written, and when they are all freed the
/// frames and bytes the heap holds are back where they were: the churn test of T-SPEC section 8 for the slab path.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn slab_serves_small_objects_and_everything_comes_back() -> Outcome {
    use alloc::boxed::Box;
    use alloc::vec::Vec;
    irq_service(); // (the headroom topped up, the magazines settled)
    let frames_before = crate::kmem::free_frames_accounted();
    let bytes_before = crate::thread::heap_free();
    let direct = crate::kmem::direct_base() as usize
        ..(crate::kmem::direct_base() + abi::layout::DIRECT_MAP_PHYS_LIMIT) as usize;
    // many objects of every size class, written with a pattern
    let mut held: kcore::chunkvec::ChunkVec<(Box<[u8]>, u8)> = kcore::chunkvec::ChunkVec::new(); // (in blocks of at most the stated order, OD227 point 7)
    for round in 0..6000usize {
        let size = [8usize, 16, 24, 48, 100, 200, 400, 1000, 2000][round % 9];
        let pattern = (round % 251) as u8;
        if round % 40 == 0 {
            irq_service(); // (a safe point: the headroom is topped up again; a burst past it charges what it lacks itself, OD227)
        }
        let b: Box<[u8]> = alloc::vec![pattern; size].into_boxed_slice();
        let addr = b.as_ptr() as usize;
        ensure(
            direct.contains(&addr),
            "a small object lives in the direct map",
        )?;
        ensure(
            addr.is_multiple_of(16),
            "and is aligned to its class (at least 16)",
        )?;
        held.try_push((b, pattern)).map_err(oom)?;
    }
    ensure(
        held.iter().all(|(b, p)| b.iter().all(|x| x == p)),
        "every object holds what was written",
    )?;
    // something big is a run of frames (two, for 8 KiB), not a slab object
    let big: Vec<u8> = alloc::vec![3u8; 8192];
    ensure_eq(
        kmem::run_order_of((big.as_ptr() as u64).wrapping_sub(crate::kmem::direct_base()) >> 12),
        Some(1),
        "a large block is a run of frames, not a slab object",
    )?;
    ensure(
        crate::thread::heap_free() != bytes_before,
        "the live objects show in the leak oracle",
    )?;
    drop(big);
    // free in a different order than allocated (every other one first), so slabs go from full to partial to empty
    let mut later = kcore::chunkvec::ChunkVec::new();
    for (i, o) in held.drain_all().enumerate() {
        if i % 2 == 0 {
            drop(o);
        } else {
            later.try_push(o).map_err(oom)?;
        }
    }
    drop(later);
    drop(held); // (the vector's own buffer is heap too)
    irq_service(); // (the headroom above its high mark is credited back to the commit)
    ensure_eq(
        crate::thread::heap_free(),
        bytes_before,
        "the heap holds the same bytes once everything is freed",
    )?;
    ensure_eq(
        crate::heap::slab_violations(),
        0,
        "the slab refused no free",
    )?;
    ensure(
        crate::kmem::free_frames_accounted() == frames_before,
        "and the frames are all accounted for",
    )?;
    Ok(())
}

/// T271 (OD224): a frame is taken and freed inside the ledger's gate with `FRAME` and `HEAP` held, as the heap's inline refill and a commit under the memory
/// locks do; the leaf's lock, `PALLOC`, ranks after all three. The lock-order checker is the oracle (a take out of order panics), and the
/// frame comes back.
fn a_frame_is_taken_under_the_memory_locks_and_the_heap() -> Outcome {
    balanced(|| {
        let mut j = kmem::jobs();
        let _ = j.jobs();
        let mut f = kmem::frame_ops();
        let _ = f.mm();
        let got = crate::heap::locked(|_| {
            let p = kmem::frame_alloc();
            if let Some(p) = p {
                kmem::frame_free_sole(p);
            }
            p
        });
        drop(f);
        drop(j);
        ensure(
            got.is_some(),
            "a frame inside the ledger's gate under FRAME and HEAP",
        )
    })
}

/// T315 (OD226): a kernel frame comes zeroed, all of it, even one the cache has just taken back dirty: `frame_alloc` hands the dirtied frame
/// out again (the cache is a stack) with no byte of it left, and a 2048-byte slab object's frame, taken inline just after a dirty frame went
/// back to the cache, is zero in the part the slab never writes (past its header, before the object: the object is the frame's second half,
/// the header's slot the first). Under QEMU a part left as it was keeps whatever code it held translated, and every store to the page then
/// takes the emulator's slow path: the T315 hang. It counts on the boot self-tests' quiet (the boot hart alone, before the scheduler and
/// before frames can be tight): nothing else takes a frame or a 2048-byte object between its steps.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: offsets inside one direct-mapped frame
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn kernel_frames_come_zeroed() -> Outcome {
    let base = kmem::direct_base();
    let dirty = |pfn: u64| {
        // SAFETY: a frame `frame_alloc` just gave this test (reference count 1, its alone), direct-mapped RAM, one page.
        unsafe { core::ptr::write_bytes((base + (pfn << 12)) as *mut u8, 0xa5, 4096) }
    };
    let nonzero_in = |pfn: u64, range: core::ops::Range<u64>| {
        range
            .step_by(8)
            // SAFETY: an aligned word of a direct-mapped frame this test holds (directly, or through the slab object on it).
            .find(|&o| unsafe { core::ptr::read_volatile((base + (pfn << 12) + o) as *const u64) } != 0)
    };
    balanced(|| {
        // the frame cache: a frame dirtied and given back comes out again, zeroed
        let a = kmem::frame_alloc().ok_or("a frame")?;
        dirty(a);
        let again = crate::irq::off(|| {
            kmem::frame_free_sole(a);
            kmem::frame_alloc()
        })
        .ok_or("the frame again")?;
        let left = nonzero_in(again, 0..4096);
        kmem::frame_free_sole(again);
        ensure_eq(
            again,
            a,
            "the cache hands the frame just given back out again",
        )?;
        ensure(
            left.is_none(),
            &format!("frame_alloc zeroed the frame (byte {left:?} is not)"),
        )?;
        // a slab's frame: no 2048-byte object waiting in a magazine, and the headroom the inline refill needs; the class may keep one empty
        // slab, its only one with room, which `first` fills (black_box: an allocation nothing reads may be elided), so the box below takes a
        // new slab
        crate::heap::return_magazines();
        crate::heap::top_up_headroom();
        let first = core::hint::black_box(Box::<[u8; 2048]>::new_uninit());
        let b = kmem::frame_alloc().ok_or("a frame")?;
        dirty(b);
        let (boxed, frame) = crate::irq::off(|| {
            kmem::frame_free_sole(b);
            let boxed = Box::<[u8; 2048]>::new_uninit();
            let frame = (boxed.as_ptr() as u64 & !0xfff).wrapping_sub(base) >> 12;
            (boxed, frame)
        });
        let offset = boxed.as_ptr() as u64 & 0xfff;
        // (read only once the box is known to be on frame `b`, a slab frame the test holds through it)
        let untouched = (frame == b && offset == 2048)
            .then(|| nonzero_in(frame, kcore::slab::HEADER_BYTES as u64..2048));
        drop(boxed);
        drop(first);
        crate::heap::return_magazines();
        ensure_eq(frame, b, "the slab took the frame just given back")?;
        ensure_eq(
            offset,
            2048,
            "a 2048-byte object is the slab frame's second half",
        )?;
        let untouched = untouched.flatten();
        ensure(
            untouched.is_none(),
            &format!("the slab's frame is zero between its header and its object (byte {untouched:?} is not)"),
        )
    })
}

/// T315 (OD226), T271 PR B: a heap run is zeroed as it is handed out: 64 frames are taken from the database, dirtied and given back (the
/// leaf's lists are LIFO, so a one-frame run, a page-aligned page, is one of them), and the run is zero, all of it. Boot quiet, as
/// `kernel_frames_come_zeroed`.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: offsets inside one direct-mapped frame
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn a_heap_run_takes_zeroed_frames() -> Outcome {
    crate::heap::flush_run_cache(); // (MLK4: a run this hart's cache holds is not one of the frames dirtied below; the refill takes from the leaf)
    let base = kmem::direct_base();
    let dirtied: Vec<u64> = {
        let mut f = kmem::frame_ops();
        let mm = f.mm();
        let mut got = Vec::with_capacity(64);
        for _ in 0..64 {
            got.push(mm.db.alloc().ok_or("a frame")?);
        }
        for &p in &got {
            // SAFETY: a frame the database just gave this test (reference count 1, its alone, not mapped anywhere else), direct-mapped RAM.
            unsafe { core::ptr::write_bytes((base + (p << 12)) as *mut u8, 0xa5, 4096) };
            let _ = mm.db.dec(p);
        }
        got
    };
    let layout = core::alloc::Layout::from_size_align(4096, 4096).map_err(|_| "a layout")?;
    // SAFETY: a valid layout of non-zero size; freed below with the same layout.
    let p = unsafe { alloc::alloc::alloc(layout) };
    ensure(!p.is_null(), "a page from the heap")?;
    let pfn = (p as u64 - base) >> 12;
    let left = (0..4096u64)
        .step_by(8)
        // SAFETY: an aligned word of the page the heap just gave this test, direct-mapped.
        .find(|&o| unsafe { core::ptr::read_volatile((p as u64 + o) as *const u64) } != 0);
    // SAFETY: allocated above with this layout, not used after.
    unsafe { alloc::alloc::dealloc(p, layout) };
    ensure(
        dirtied.contains(&pfn),
        "the run took one of the frames just dirtied",
    )?;
    ensure(
        left.is_none(),
        &format!("the run is zero (byte {left:?} is not)"),
    )
}

/// T271 PR B (OD227 point 7, INVARIANTS HP1): a long-lived table that grows to megabytes asks the heap for no run above the stated order: a
/// `ChunkVec` of 16 MiB of words (two million) and a registry-sized reservation of slots of a third of a KiB take only runs of at most
/// `chunkvec::BLOCK_ORDER` (the run counts above it stand still), where one `Vec` would have doubled to a run of 2048 frames. The debug
/// kernel's allocator would panic at such a run outside `heap::transient`; this shows the tables need none.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn a_large_table_asks_for_no_run_above_the_stated_order() -> Outcome {
    let above = || -> u64 {
        (kcore::chunkvec::BLOCK_ORDER as u64 + 1..=kcore::buddy::MAX_ORDER as u64)
            .map(|o| crate::heap::run_stats(o).1)
            .sum()
    };
    let before = above();
    let mut words: kcore::chunkvec::ChunkVec<u64> = kcore::chunkvec::ChunkVec::new();
    for i in 0..(2u64 << 20) {
        if words.try_reserve(1).is_err() {
            return Err("room for the words".into());
        }
        words.try_push(i).map_err(oom)?;
    }
    let mut slots: kcore::chunkvec::ChunkVec<[u64; 40]> = kcore::chunkvec::ChunkVec::new();
    slots
        .try_reserve(16384)
        .map_err(|_| String::from("room for the slots"))?;
    ensure(
        words.largest_block() <= kcore::chunkvec::BLOCK_BYTES
            && slots.largest_block() <= kcore::chunkvec::BLOCK_BYTES,
        "every block is at most the stated order's",
    )?;
    ensure_eq(words.get(1_234_567).copied(), Some(1_234_567), "a word")?;
    drop((words, slots));
    ensure_eq(
        above(),
        before,
        "no run above the stated order was asked for",
    )
}

/// T271 PR B (KERNEL-V1-SPEC 4.2): the early-boot arena served boot until frames existed and kept a margin: at most half of it used (its
/// size is the measured high-water mark with a margin, `heap::ARENA_BYTES`), and nothing is taken from it once the heap has frames (its mark
/// stands still across an allocation).
fn the_early_boot_arena_kept_its_margin() -> Outcome {
    let (used, cap, _, refused) = crate::heap::arena_stats();
    ensure(used > 0, "boot used the arena")?;
    ensure_eq(refused, 0, "and it refused nothing")?;
    ensure(
        used * 2 <= cap,
        &format!("the arena is at most half used ({used} of {cap} bytes)"),
    )?;
    let v: Vec<u64> = (0..100).collect();
    let after = crate::heap::arena_stats().0;
    drop(v);
    ensure_eq(
        after,
        used,
        "an allocation after boot does not touch the arena",
    )
}

/// T271 (OD225): a slab's frames come inline, from the frame cache and the leaf under `HEAP`, with no pool between: a burst of small objects
/// with no safe point in it refills slabs inline (`debug_stat` 251 moves) and none is refused (252 does not), the headroom standing ahead of
/// it.
fn slabs_refill_inline_without_a_pool() -> Outcome {
    use alloc::boxed::Box;
    use alloc::vec::Vec;
    irq_service(); // (the magazines settled)
                   // (the headroom at its target, 1024 units: the burst below needs about 32 slab frames, three 1024-byte objects to a frame)
    crate::heap::top_up_headroom();
    let (refills, fallbacks) = crate::heap::inline_stats();
    let mut held: Vec<Box<[u8]>> = Vec::with_capacity(96);
    for i in 0..96usize {
        held.push(alloc::vec![(i % 251) as u8; 1000].into_boxed_slice());
    }
    let (refills_after, fallbacks_after) = crate::heap::inline_stats();
    drop(held);
    irq_service();
    ensure(refills_after > refills, "a slab was refilled inline")?;
    ensure_eq(
        fallbacks_after,
        fallbacks,
        "and no small object was refused",
    )
}

fn irq_service() {
    crate::irq::off(crate::heap::service);
}

/// IOMMU5 (A11): QEMU's own walker, through the IOMMU's debug translation interface, agrees with `iommucore`'s tables; every frame
/// comes back (`iommu::selftest`).
fn iommu_translation_matches_the_tables() -> Outcome {
    balanced(crate::iommu::selftest)
}

pub const TESTS: &[Test] = &[
    (
        "iommu_translation_matches_the_tables",
        iommu_translation_matches_the_tables,
    ),
    (
        "a_large_allocation_is_a_frame_run_that_comes_back_exactly",
        a_large_allocation_is_a_frame_run_that_comes_back_exactly,
    ),
    (
        "a_large_table_asks_for_no_run_above_the_stated_order",
        a_large_table_asks_for_no_run_above_the_stated_order,
    ),
    (
        "the_early_boot_arena_kept_its_margin",
        the_early_boot_arena_kept_its_margin,
    ),
    (
        "frame_cache_serves_and_accounts",
        frame_cache_serves_and_accounts,
    ),
    (
        "slab_serves_small_objects_and_everything_comes_back",
        slab_serves_small_objects_and_everything_comes_back,
    ),
    (
        "a_frame_is_taken_under_the_memory_locks_and_the_heap",
        a_frame_is_taken_under_the_memory_locks_and_the_heap,
    ),
    (
        "slabs_refill_inline_without_a_pool",
        slabs_refill_inline_without_a_pool,
    ),
    ("kernel_frames_come_zeroed", kernel_frames_come_zeroed),
    (
        "a_heap_run_takes_zeroed_frames",
        a_heap_run_takes_zeroed_frames,
    ),
    ("paging_enabled", paging_enabled),
    ("runs_in_the_upper_half", runs_in_the_upper_half),
    ("low_half_is_empty", low_half_is_empty),
    ("kernel_mappings_are_w_xor_x", kernel_mappings_are_w_xor_x),
    (
        "kernel_sections_have_the_right_permissions",
        kernel_sections_have_the_right_permissions,
    ),
    (
        "direct_map_does_not_alias_the_image",
        direct_map_does_not_alias_the_image,
    ),
    ("ram_matches_the_machine", ram_matches_the_machine),
    (
        "the_console_is_where_the_boot_line_says",
        the_console_is_where_the_boot_line_says,
    ),
    (
        "the_entropy_pool_is_seeded_as_the_tree_says",
        the_entropy_pool_is_seeded_as_the_tree_says,
    ),
    (
        "the_image_is_where_the_loader_put_it",
        the_image_is_where_the_loader_put_it,
    ),
    (
        "kaslr_choice_follows_the_seed",
        kaslr_choice_follows_the_seed,
    ),
    ("heap_works", heap_works),
    ("frame_database_is_sane", frame_database_is_sane),
    (
        "kernel_windows_hold_what_their_formulas_say",
        crate::user_tests::windows_hold_what_their_formulas_say,
    ),
    ("lazy_commit_on_read", lazy_commit_on_read),
    ("kernel_fault_keeps_its_path", kernel_fault_keeps_its_path),
    ("lazy_commit_on_write", lazy_commit_on_write),
    ("unmapped_region_is_gone", unmapped_region_is_gone),
    (
        "fault_outside_region_is_refused",
        fault_outside_region_is_refused,
    ),
    (
        "write_to_read_only_region_is_refused",
        write_to_read_only_region_is_refused,
    ),
    ("shared_vmo_is_one_memory", shared_vmo_is_one_memory),
    ("churn_does_not_leak", churn_does_not_leak),
    (
        "a_stale_uid_opens_the_void_in_the_kernels_session",
        a_stale_uid_opens_the_void_in_the_kernels_session,
    ),
    (
        "a_family_with_a_fence_sleeper_linked_stays_until_the_walks_end_wakes_it",
        a_family_with_a_fence_sleeper_linked_stays_until_the_walks_end_wakes_it,
    ),
    (
        "a_stale_ref_whose_family_tag_came_round_finds_its_vmo_gone",
        a_stale_ref_whose_family_tag_came_round_finds_its_vmo_gone,
    ),
    (
        "a_session_holding_a_dead_cell_open_opens_the_later_family_with_its_tag",
        a_session_holding_a_dead_cell_open_opens_the_later_family_with_its_tag,
    ),
];
