//! AB7's host acceptance: build the object and check it (no relocations, a symbol per call, the data page).
use libsys::{build, Image};

#[test]
fn the_library_builds_and_passes_its_checks() {
    let dir = std::env::temp_dir().join(format!("libsys-test-{}", std::process::id()));
    let bytes = build::build(&dir).expect("build the library");
    let len = libsys::image::image_len(&bytes).unwrap();
    let img = Image::new(&bytes[..len]).unwrap();
    // every call has a symbol, and the symbols are distinct and in the code
    let mut seen = std::collections::BTreeSet::new();
    for &(name, _) in abi::syscall::TABLE {
        let s = img.lookup(&libsys::symbol_name(name)).unwrap();
        assert!(seen.insert(s.value));
    }
    std::fs::remove_dir_all(dir).ok();
}

/// IOMMU12 (IOMMU-SPEC 4.8): `sys_vmo_phys_addr` and the two-argument `sys_vmo_create_dma` are stubs: each is its own symbol, in the code,
/// and makes no system call (the check refuses a stub with an `ecall`, and one that is missing).
#[test]
fn the_retired_calls_are_stubs_that_never_enter_the_kernel() {
    let dir = std::env::temp_dir().join(format!("libsys-test-stub-{}", std::process::id()));
    let good = build::build(&dir).unwrap();
    let len = libsys::image::image_len(&good).unwrap();
    let img = Image::new(&good[..len]).unwrap();
    for name in ["sys_vmo_phys_addr", "sys_vmo_create_dma"] {
        let s = img.lookup(name).unwrap();
        assert!(s.size >= 4 && s.size <= 16, "{name}: {} bytes", s.size);
    }
    assert!(build::source().contains("sys_vmo_phys_addr:\n    li a0, -11\n"));
    // a stub that traps is refused: put an `ecall` where the phys_addr stub starts
    let at = img.lookup("sys_vmo_phys_addr").unwrap().value as usize;
    let mut bad = good.clone();
    bad[at..at + 4].copy_from_slice(&[0x73, 0, 0, 0]);
    assert!(build::check(&bad).is_err());
    // and so is a missing one
    let mut bad = good.clone();
    let n = bad
        .windows(b"sys_vmo_phys_addr".len())
        .position(|w| w == b"sys_vmo_phys_addr")
        .unwrap();
    bad[n + 4] = b'X';
    assert!(build::check(&bad).is_err());
    std::fs::remove_dir_all(dir).ok();
}

/// OD158 (3), T313: the kernel answers neither `clock_get` nor `port_wait` any more. `sys_clock_get` (and `sys_abi_version`) make no kernel
/// entry, and the check refuses one that does; `sys_port_wait` is a wrapper that enters the kernel once, with `port_wait_many`'s number.
#[test]
fn the_library_answers_clock_get_itself_and_wraps_port_wait() {
    let dir = std::env::temp_dir().join(format!("libsys-test-t313-{}", std::process::id()));
    let good = build::build(&dir).unwrap();
    let len = libsys::image::image_len(&good).unwrap();
    let img = Image::new(&good[..len]).unwrap();
    let code = |name: &str| {
        let s = img.lookup(name).unwrap();
        good[s.value as usize..(s.value + s.size) as usize].to_vec()
    };
    let ecalls = |c: &[u8]| {
        c.windows(4)
            .step_by(2)
            .filter(|w| *w == [0x73, 0, 0, 0])
            .count()
    };
    assert_eq!(ecalls(&code("sys_clock_get")), 0);
    assert_eq!(ecalls(&code("sys_port_wait")), 1);
    let src = build::source();
    let wrapper = &src[src.find("sys_port_wait:\n").unwrap()..];
    let wrapper = &wrapper[..wrapper.find(".size").unwrap()];
    assert!(
        wrapper.contains(&format!("li a7, {}\n", abi::syscall::PORT_WAIT_MANY))
            && !wrapper.contains(&format!("li a7, {}\n", abi::syscall::PORT_WAIT)),
        "{wrapper}"
    );
    // a clock that traps is refused: an `ecall` where `sys_clock_get` starts
    let at = img.lookup("sys_clock_get").unwrap().value as usize;
    let mut bad = good.clone();
    bad[at..at + 4].copy_from_slice(&[0x73, 0, 0, 0]);
    assert!(build::check(&bad).is_err());
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn a_check_refuses_a_relocation_tag_and_a_missing_symbol() {
    let dir = std::env::temp_dir().join(format!("libsys-test-neg-{}", std::process::id()));
    let good = build::build(&dir).unwrap();
    // cut the image short: not the library
    assert!(build::check(&good[..64]).is_err());
    // corrupt a symbol's name so a call has none
    let mut bad = good.clone();
    let at = bad
        .windows(b"sys_process_exit".len())
        .position(|w| w == b"sys_process_exit")
        .unwrap();
    bad[at + 4] = b'X';
    assert!(build::check(&bad).is_err());
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn the_page_layout_round_trips() {
    let p = libsys::page::Page {
        abi_version: 1,
        time_mult: 7,
        time_shift: 24,
        page_size: 4096,
        cbom_block: 64,
        cboz_block: 64,
        harts_online: 4,
        flags: 0,
        time_base: 9,
    };
    assert_eq!(libsys::page::Page::from_bytes(&p.to_bytes()), Some(p));
}

/// The symbols of the previous release (`symbols-v1.txt`) that `img` lacks.
fn missing(list: &str, img: &Image) -> Vec<String> {
    list.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter(|l| img.lookup(l).is_none())
        .map(String::from)
        .collect()
}

/// AB9, the versioning rule: the library only grows. Every symbol of the checked-in list of the previous release is still there.
#[test]
fn no_symbol_of_the_previous_release_is_missing() {
    let dir = std::env::temp_dir().join(format!("libsys-test-v1-{}", std::process::id()));
    let bytes = build::build(&dir).unwrap();
    let len = libsys::image::image_len(&bytes).unwrap();
    let img = Image::new(&bytes[..len]).unwrap();
    let list = include_str!("../symbols-v1.txt");
    assert_eq!(missing(list, &img), Vec::<String>::new());
    // the check sees a removal
    let with_removed = format!("{list}\nsys_a_call_that_was_removed\n");
    assert_eq!(
        missing(&with_removed, &img),
        vec!["sys_a_call_that_was_removed".to_string()]
    );
    // and every call of the table is on the list (a new call is added to the list when it is released), and so is every retired
    // call's stub (IOMMU-SPEC 4.8: the library keeps them)
    for &(name, _) in abi::syscall::TABLE.iter().chain(abi::syscall::RETIRED) {
        assert!(
            list.lines().any(|l| l == libsys::symbol_name(name)),
            "{name} is not in symbols-v1.txt"
        );
    }
    std::fs::remove_dir_all(dir).ok();
}
