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

/// AC1: the two stubs of IOMMU12 are gone, and so are the three root calls: the library has no symbol for any of them.
#[test]
fn the_removed_calls_have_no_symbol() {
    let dir = std::env::temp_dir().join(format!("libsys-test-gone-{}", std::process::id()));
    let good = build::build(&dir).unwrap();
    let len = libsys::image::image_len(&good).unwrap();
    let img = Image::new(&good[..len]).unwrap();
    for name in [
        "sys_vmo_phys_addr",
        "sys_vmo_create_dma",
        "sys_job_root",
        "sys_resource_root",
        "sys_debug_root",
    ] {
        assert!(img.lookup(name).is_none(), "{name} is in the library");
    }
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
        wrapper.contains(&format!("li a7, {}\n", abi::syscall::PORT_WAIT_MANY)),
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
        abi_minor: 3,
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
    // and every call of the table is on the list (a new call is added to the list when it is released)
    for &(name, _) in abi::syscall::TABLE {
        assert!(
            list.lines().any(|l| l == libsys::symbol_name(name)),
            "{name} is not in symbols-v1.txt"
        );
    }
    std::fs::remove_dir_all(dir).ok();
}

// ---- NR12: the shims are pinned. Every `sys_<name>` is `li a7, N; ecall; ret`, in the source and in the object.

/// The instruction `ecall`.
const ECALL: [u8; 4] = [0x73, 0, 0, 0];

/// How many `ecall`s `code` holds (a window at every 2-byte step: an instruction starts at one).
fn ecalls(code: &[u8]) -> usize {
    code.windows(4).step_by(2).filter(|w| **w == ECALL).count()
}

/// Whether `code` ends in a `ret` (`c.ret`, or `jalr x0, 0(ra)`).
fn ends_in_ret(code: &[u8]) -> bool {
    code.ends_with(&[0x82, 0x80]) || code.ends_with(&[0x67, 0x80, 0x00, 0x00])
}

/// Whether the instruction stream of `code` has a backward branch or jump (a loop): a B-type, `jal`, `c.j`, `c.beqz` or `c.bnez` whose offset is negative.
/// (`jalr` and `c.jr` are indirect: the shims have none but the final `ret`.)
fn has_backward_branch(code: &[u8]) -> bool {
    let mut at = 0;
    while at + 2 <= code.len() {
        let lo = u16::from_le_bytes([code[at], code[at + 1]]);
        if lo & 3 == 3 {
            let w = u32::from_le_bytes(code[at..at + 4].try_into().unwrap());
            let op = w & 0x7f;
            if (op == 0x63 || op == 0x6f) && w >> 31 == 1 {
                return true;
            }
            at += 4;
        } else {
            // (compressed: quadrant 01, funct3 101 `c.j`, 110 `c.beqz`, 111 `c.bnez`; the offset's sign is bit 12)
            if lo & 3 == 1 && (lo >> 13) >= 5 && lo >> 12 & 1 == 1 {
                return true;
            }
            at += 2;
        }
    }
    false
}

/// The assembly of `sym` in `src`: from its label to its `.size`.
fn block<'a>(src: &'a str, sym: &str) -> &'a str {
    let from = src
        .find(&format!("{sym}:\n"))
        .unwrap_or_else(|| panic!("{sym} has no label"))
        + sym.len()
        + 2;
    let rest = &src[from..];
    &rest[..rest.find("    .size").unwrap()]
}

/// The checks of NR12 on a library's source and object: `Err` names the first shim that is not `li a7, N; ecall; ret`.
fn check_shims(src: &str, bytes: &[u8]) -> Result<(), String> {
    let len = libsys::image::image_len(bytes).ok_or("not an image")?;
    let img = Image::new(&bytes[..len]).map_err(|e| format!("{e:?}"))?;
    let code = |name: &str| -> Vec<u8> {
        let s = img.lookup(name).unwrap();
        bytes[s.value as usize..(s.value + s.size) as usize].to_vec()
    };
    let one_ecall = |name: &str, c: &[u8]| {
        if ecalls(c) != 1 {
            return Err(format!("{name} holds {} ecalls", ecalls(c)));
        }
        if !ends_in_ret(c) {
            return Err(format!("{name} does not end in ret"));
        }
        if c.len() > 12 {
            return Err(format!("{name} is {} bytes", c.len()));
        }
        Ok(())
    };
    for &(name, n) in abi::syscall::TABLE {
        let sym = libsys::symbol_name(name);
        let want = format!("    li a7, {n}\n    ecall\n    ret\n");
        if block(src, &sym) != want {
            return Err(format!("{sym}'s source is not `li a7, {n}; ecall; ret`"));
        }
        one_ecall(&sym, &code(&sym))?;
    }
    if block(src, "sys_raw") != "    mv a7, a6\n    ecall\n    ret\n" {
        return Err("sys_raw's source is not `mv a7, a6; ecall; ret`".into());
    }
    one_ecall("sys_raw", &code("sys_raw"))?;
    // the three functions of the library's own have no loop
    for f in ["sys_clock_get", "sys_abi_version", "sys_port_wait"] {
        if has_backward_branch(&code(f)) {
            return Err(format!("{f} has a backward branch"));
        }
    }
    Ok(())
}

#[test]
fn every_shim_is_li_ecall_ret_and_the_library_functions_have_no_loop() {
    let dir = std::env::temp_dir().join(format!("libsys-test-shims-{}", std::process::id()));
    let good = build::build(&dir).unwrap();
    let src = build::source();
    assert_eq!(check_shims(&src, &good), Ok(()));
    std::fs::remove_dir_all(dir).ok();
}

/// Mutation check: a planted second `ecall` in one wrapper, in the object or in the source, a wrapper with more in it, and a loop in a library function each fail it.
#[test]
fn a_planted_second_ecall_a_longer_wrapper_or_a_loop_fails_the_shim_check() {
    let dir = std::env::temp_dir().join(format!("libsys-test-shims-neg-{}", std::process::id()));
    let good = build::build(&dir).unwrap();
    let src = build::source();
    let len = libsys::image::image_len(&good).unwrap();
    let img = Image::new(&good[..len]).unwrap();
    // (in the object: over the 4-byte `li` of the first wrapper that has one)
    let wide = abi::syscall::TABLE
        .iter()
        .map(|&(name, _)| img.lookup(&libsys::symbol_name(name)).unwrap())
        .find(|s| s.size == 10)
        .expect("a wrapper with a 4-byte li");
    let mut bad = good.clone();
    bad[wide.value as usize..wide.value as usize + 4].copy_from_slice(&ECALL);
    let e = check_shims(&src, &bad).unwrap_err();
    assert!(e.contains("2 ecalls"), "{e}");
    // (in the source: a second ecall, a different number)
    let (name, n) = abi::syscall::TABLE[3];
    let sym = libsys::symbol_name(name);
    let two = src.replacen(
        &format!("{sym}:\n    li a7, {n}\n    ecall\n"),
        &format!("{sym}:\n    li a7, {n}\n    ecall\n    ecall\n"),
        1,
    );
    assert!(check_shims(&two, &good).unwrap_err().contains(&sym));
    let other = src.replacen(
        &format!("{sym}:\n    li a7, {n}\n"),
        &format!("{sym}:\n    li a7, {}\n", n + 1),
        1,
    );
    assert!(check_shims(&other, &good).unwrap_err().contains(&sym));
    // (a loop: the forward branch of `sys_port_wait` made a branch back, by the sign bit of its offset)
    let pw = img.lookup("sys_port_wait").unwrap();
    let body = &good[pw.value as usize..(pw.value + pw.size) as usize];
    assert!(!has_backward_branch(body));
    let mut at = 0;
    let mut planted = None;
    while at + 2 <= body.len() {
        let lo = u16::from_le_bytes([body[at], body[at + 1]]);
        if lo & 3 == 3 {
            let w = u32::from_le_bytes(body[at..at + 4].try_into().unwrap());
            if w & 0x7f == 0x63 {
                planted = Some((at, (w | 1 << 31).to_le_bytes().to_vec()));
                break;
            }
            at += 4;
        } else {
            // (`c.beqz` and `c.bnez`)
            if lo & 3 == 1 && lo >> 13 >= 6 {
                planted = Some((at, (lo | 1 << 12).to_le_bytes().to_vec()));
                break;
            }
            at += 2;
        }
    }
    let (off, bytes) = planted.expect("a branch in sys_port_wait");
    let mut looped = good.clone();
    let abs = pw.value as usize + off;
    looped[abs..abs + bytes.len()].copy_from_slice(&bytes);
    assert!(check_shims(&src, &looped)
        .unwrap_err()
        .contains("sys_port_wait has a backward branch"));
    std::fs::remove_dir_all(dir).ok();
}
