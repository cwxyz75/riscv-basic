// Cargo runs rustc from the workspace root, so a relative `-Tlinker.ld` would not be
// found; point the linker at the script by absolute path instead.
//
// The user programs (init/, built by `make os-user` for the user target) are embedded in
// the kernel image. If they have not been built yet (a bare `cargo clippy` here, say) an
// empty file stands in, and the kernel reports that no user program is available.
use std::path::PathBuf;

mod image_budget;

fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR");
    // The linker script is a template: the physical address the image is loaded at is substituted here (the default QEMU's firmware jumps
    // to, or $KERNEL_LMA for the load-address boot test, `make os-boot-test-loadaddr`). Defining it on the linker's command line does not
    // work: lld evaluates the script's `AT()` addresses before it sees `--defsym`.
    let lma = std::env::var("KERNEL_LMA").unwrap_or_else(|_| "0x80200000".to_string());
    // (the early boot code maps the image with 2 MiB pages: any other load address would stop it before there is a console to say so)
    let value = u64::from_str_radix(lma.trim_start_matches("0x"), 16)
        .expect("KERNEL_LMA is a hexadecimal address, like 0x80600000");
    assert!(
        value.is_multiple_of(2 << 20),
        "KERNEL_LMA must be a multiple of 2 MiB"
    );
    let template = std::fs::read_to_string(format!("{dir}/linker.ld")).expect("read linker.ld");
    let out_dir = std::env::var("OUT_DIR").expect("cargo sets OUT_DIR");
    std::fs::write(
        format!("{out_dir}/linker.ld"),
        template.replace("@KERNEL_LMA@", &lma),
    )
    .expect("write the linker script");
    println!("cargo:rustc-link-arg=-T{out_dir}/linker.ld");
    // We never initialise the global pointer register, so stop the linker from
    // relaxing accesses into gp-relative form.
    println!("cargo:rustc-link-arg=--no-relax");
    // HD3: a static-PIE (`_start` relocates the image by the slide it chose); no interpreter, and no read-only relocation protection (nothing could apply it)
    println!("cargo:rustc-link-arg=-pie");
    println!("cargo:rustc-link-arg=--no-dynamic-linker");
    println!("cargo:rustc-link-arg=-znotext");
    println!("cargo:rustc-link-arg=-znorelro");
    println!("cargo:rerun-if-env-changed=KERNEL_LMA");
    println!("cargo:rerun-if-changed=linker.ld");
    println!("cargo:rerun-if-changed=build.rs");

    let out = PathBuf::from(std::env::var("OUT_DIR").expect("cargo sets OUT_DIR"));
    // AB7: the system library, built (and checked) here from `abi::syscall::TABLE`, and embedded; the kernel maps it into every process.
    println!("cargo:rerun-if-changed=../libsys/src");
    println!("cargo:rerun-if-changed=../abi/src");
    let lib = libsys::build::build(&out.join("libsys")).expect("build libsys.so");
    std::fs::write(out.join("libsys.so"), lib).expect("write libsys.so");
    // The user programs come from the dev build unless the release boot test asks otherwise.
    println!("cargo:rerun-if-env-changed=OS_USER_PROFILE");
    println!("cargo:rerun-if-env-changed=ABI_SHUFFLE_SEED");
    let profile = std::env::var("OS_USER_PROFILE").unwrap_or_else(|_| "debug".into());
    let built = PathBuf::from(&dir).join(format!(
        "../target/user/riscv64gc-unknown-riscv-os/{profile}"
    ));
    let mut image_files: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut symbols = String::new();
    let list = PathBuf::from(&dir).join("../scripts/static_programs.txt");
    println!("cargo:rerun-if-changed={}", list.display());
    let list = std::fs::read_to_string(list).expect("read static_programs.txt");
    let statics: Vec<&str> = list
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once(':'))
        .map(|(name, _)| name.trim())
        .collect();
    for name in [
        "suite",
        "abi_conformance",
        "kfuzz",
        "init",
        "initdemo",
        "crash",
        "hello",
        "launcher",
        "memfsd",
        "consoled",
        "spin",
        "echo",
        "cat",
        "ls",
        "probe",
        "sh",
        "hog",
        "bomb",
        "ipchog",
        "blkd",
        "devmgr",
        "basic",
        "ctest",
        "lua",
        "registryd",
        "netsup",
        "netdrv",
        "netd",
        "dhcpc",
        "ping",
        "udpecho",
        "netinfo",
        "rngd",
        "fetch",
        "httpd",
        "fsd",
        "clockd",
        "volmgr",
        "devd",
        "authd",
        "busybox",
        "kilo",
        "sqlite3",
        "gzip",
        "sessiond",
        "pidd",
        "procd",
        "ps",
        "free",
        "nproc",
        "memd",
        "unixd",
        "forkbomb",
        "waitkid",
        "oshello",
        // (DL1: the shared library a dynamic program is started as; in the boot image as `lib/libos.so`)
        "libos.so",
        // DL1: the C program with its two libraries (`scripts/build_dynamic.py`)
        "cdyn",
        // DL1: the dynamic loader's tests' two programs (`libc/tests/c/dyn/`)
        "dyntest",
        "dynmissing",
        "dynversion",
        "libdyna.so",
        "libdynb.so",
        // DL7: `dlopen`'s test program and its modules, a Lua C module and an SQLite extension
        "dltest",
        "libplugdep.so",
        "libplug.so",
        "libglob.so",
        "libmiss.so",
        "libbigtls.so",
        "lua-hello.so",
        "sqlite-double.so",
    ] {
        let src = built.join(name);
        println!("cargo:rerun-if-changed={}", src.display());
        let bytes = std::fs::read(&src).unwrap_or_default();
        if !bytes.is_empty() {
            let map = std::fs::read_to_string(built.join(format!("{name}.map")));
            add_symbols(&mut symbols, name, &map.unwrap_or_default());
        }
        // AC1b (P10): a program that lost its ABI note, or carries another pair than this build's, fails the build (a missing program is an empty
        // entry, so that a bare `cargo clippy` still builds). The loaders refuse such a program at run time; this is the same check made before any boot.
        // DL1: a dynamic program carries no note (its ABI check is `libos.so`'s symbol versions, made as it loads) and names `libos.so`, which carries one
        // and is checked here as every static program is. No other shared object carries one either.
        let library = name.ends_with(".so") && name != "libos.so";
        let dynamic = !bytes.is_empty()
            && match kcore::elf::interpreter_source(bytes.as_slice(), b"libos.so") {
                Ok(kcore::elf::Interpreter::Static) => false,
                Ok(kcore::elf::Interpreter::Named) => true,
                other => panic!(
                    "{}: its interpreter is {other:?}, want libos.so or none",
                    src.display()
                ),
            };
        // DL8: every program is dynamic but the ones `scripts/static_programs.txt` lists, so that a stale or a half-made one is not taken
        if !bytes.is_empty() && !name.ends_with(".so") && dynamic == statics.contains(&name) {
            panic!(
                "{}: dynamic is {dynamic}, which scripts/static_programs.txt says it is not",
                src.display()
            );
        }
        if !bytes.is_empty() && !dynamic && !library {
            let want = (abi::version::MAJOR, abi::version::MINOR);
            match kcore::elf::abi_note(&bytes) {
                Ok(pair) if pair == want => {}
                other => panic!(
                    "{}: the ABI note is {other:?}, want Ok({want:?}): every program must carry `.note.sysabi` with the pair of `abi::version` (rt emits it; a program with its own `_start` must emit it itself)",
                    src.display()
                ),
            }
        }
        if !matches!(name, "suite" | "abi_conformance" | "kfuzz" | "initdemo") {
            // (a language's modules are in a directory of `lib/`, where it looks for them)
            let at = match name {
                "lua-hello.so" => "lib/lua/hello.so".into(),
                "sqlite-double.so" => "lib/sqlite/double.so".into(),
                _ if name.ends_with(".so") => format!("lib/{name}"),
                _ => format!("bin/{name}"),
            };
            image_files.push((at.into_bytes(), bytes.clone()));
        }
        std::fs::write(out.join(format!("{name}.elf")), bytes).expect("write the embedded program");
    }
    // The names of the programs' functions, beside this kernel (`<target>/<triple>/<profile>/kernel.syms`): the programs have no symbol
    // tables, and `scripts/os_boot_test.py` resolves their `##TRACE` lines with this.
    let beside = out
        .ancestors()
        .find(|p| p.file_name().is_some_and(|n| n == "build"))
        .and_then(|p| p.parent())
        .expect("OUT_DIR is under a `build` directory");
    std::fs::write(beside.join("kernel.syms"), symbols).expect("write the programs' symbols");
    // The boot image: every program (not the test suite) plus the fixture files. A missing
    // program is an empty entry, so a bare `cargo clippy` still builds.
    let fixtures = PathBuf::from(&dir).join("../bootfs");
    println!("cargo:rerun-if-changed={}", fixtures.display());
    // Programs are `bin/<name>`; everything under `bootfs/` keeps its relative path (`etc/trusted`,
    // `home/hello.txt`): an image name is the absolute path of the file without the leading slash.
    fn walk(dir: &std::path::Path, prefix: &str, out: &mut Vec<(Vec<u8>, Vec<u8>)>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<_> = rd.filter_map(|e| e.ok()).collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let fname = e.file_name().to_string_lossy().into_owned();
            // Hidden files (`.DS_Store`) and symlinks are not boot-image content.
            if fname.starts_with('.') || e.file_type().map(|t| t.is_symlink()).unwrap_or(true) {
                continue;
            }
            let name = format!("{prefix}/{fname}");
            if prefix.is_empty() && fname == "tmp" {
                panic!(
                    "bootfs/tmp: `/tmp` is made by memfsd and must not come from the boot image"
                );
            }
            if e.path().is_dir() {
                walk(&e.path(), &name, out);
            } else if e.path().is_file() {
                out.push((
                    name.into_bytes(),
                    std::fs::read(e.path()).unwrap_or_default(),
                ));
            }
        }
    }
    let mut files = Vec::new();
    walk(&fixtures, "", &mut files);
    // A test overlay (UV5a): `OS_BOOTFS_OVERLAY` names a directory whose files replace or add image files, and a file named
    // `<path>.rm` removes `<path>`; this is how the tests build images with no profile, or with a seed credential.
    println!("cargo:rerun-if-env-changed=OS_BOOTFS_OVERLAY");
    if let Ok(overlay) = std::env::var("OS_BOOTFS_OVERLAY") {
        let overlay = PathBuf::from(overlay);
        println!("cargo:rerun-if-changed={}", overlay.display());
        let mut extra = Vec::new();
        walk(&overlay, "", &mut extra);
        for (name, bytes) in extra {
            if let Some(gone) = name.strip_suffix(b".rm") {
                files.retain(|(n, _)| n != gone);
            } else {
                files.retain(|(n, _)| n != &name);
                files.push((name, bytes));
            }
        }
    }
    // The BASIC golden corpus and the demo programs it loads, for `basic --golden` (S7a): the
    // scripts and their expected outputs under /etc/basic/golden, the examples under /etc/basic/examples.
    for (src, prefix) in [
        ("../home/basic/tests/golden", "/etc/basic/golden"),
        ("../home/examples", "/etc/basic/examples"),
        // the Lua acceptance script (S7d)
        ("../tests/lua", "/etc/lua"),
        // the upstream Lua test suite (S7e)
        ("../third_party/lua-tests", "/etc/lua-tests"),
    ] {
        let path = PathBuf::from(&dir).join(src);
        println!("cargo:rerun-if-changed={}", path.display());
        walk(&path, prefix, &mut files);
    }
    for (n, d) in files {
        // walk() prefixes every name with "/": drop it
        image_files.push((n[1..].to_vec(), d));
    }
    // DL9 9A: the protocol-change test's files, in every kernel that runs the suite and not in the interactive ones, the shipped one among them. The stored `dyncat` is committed
    // and never built (`tests/dyncat/PROVENANCE.txt`). `image` is a boot image of its own: the stored program with the changed `libos.so`.
    // (the same condition as `main.rs`'s choice between the suite and the interactive boot)
    let suite = std::env::var_os("CARGO_FEATURE_INTERACTIVE").is_none()
        || std::env::var_os("CARGO_FEATURE_RELEASE_SUITE").is_some();
    if suite {
        let stored = PathBuf::from(&dir).join("../tests/dyncat/dyncat");
        println!("cargo:rerun-if-changed={}", stored.display());
        let stored = std::fs::read(&stored).expect("read tests/dyncat/dyncat");
        let read = |name: &str| {
            let path = built.join(name);
            println!("cargo:rerun-if-changed={}", path.display());
            std::fs::read(path).unwrap_or_default()
        };
        let variant = proto::bootimg::build(&[
            (&b"lib/variant/dyncat"[..], &stored[..]),
            (&b"lib/libos.so"[..], &read("variant/libos.so")),
        ])
        .expect("build the variant's boot image");
        for (name, bytes) in [
            ("lib/variant/dyncat", stored),
            ("lib/variant/memfsd", read("variant/memfsd")),
            ("lib/variant/image", variant.to_vec()),
        ] {
            image_files.push((name.as_bytes().to_vec(), bytes));
        }
    }
    let refs: Vec<(&[u8], &[u8])> = image_files
        .iter()
        .map(|(n, d)| (n.as_slice(), d.as_slice()))
        .collect();
    let image = proto::bootimg::build(&refs).expect("build the boot image");
    // DL8: what each file of the image takes, and the image's size, beside the kernel (`image-sizes.txt`), and held to `image-budget.txt`.
    let mut sizes: Vec<_> = image_files
        .iter()
        .map(|(n, d)| (d.len(), String::from_utf8_lossy(n).into_owned()))
        .collect();
    sizes.sort_by(|a, b| b.cmp(a));
    let mut report = format!("{:>10} the image ({profile})\n", image.len());
    for (len, name) in sizes {
        report.push_str(&format!("{len:>10} {name}\n"));
    }
    std::fs::write(beside.join("image-sizes.txt"), report).expect("write the image's sizes");
    println!("cargo:rerun-if-changed=image-budget.txt");
    println!("cargo:rerun-if-changed=image_budget.rs");
    if std::env::var_os("OS_BOOTFS_OVERLAY").is_none() {
        let budget = std::fs::read_to_string(format!("{dir}/image-budget.txt"))
            .expect("read image-budget.txt");
        if let Err(why) = image_budget::check(&budget, &profile, image.len() as u64) {
            panic!("{why}");
        }
    }
    std::fs::write(out.join("bootimg.bin"), image).expect("write the boot image");
}

/// The functions of one program from its linker map: `= <program> <rt_start> <app_main>` (a module of a dynamic program: `@ <module>`), then `<address> <size> <name>` for each symbol of
/// `.text`. The map's columns are VMA, LMA, Size and Align (49 characters), and a symbol is indented 16 more; an output section not at all.
fn add_symbols(out: &mut String, program: &str, map: &str) {
    use std::fmt::Write;
    let (mut text, mut rows) = (false, String::new());
    let (mut start, mut main) = (None, None);
    for line in map.lines() {
        let Some((columns, name)) = line.split_at_checked(49) else {
            continue;
        };
        if !name.starts_with(' ') {
            text = name == ".text";
            continue;
        }
        let Some(symbol) = name.strip_prefix("                ") else {
            continue;
        };
        let mut c = columns.split_whitespace();
        let (Some(at), Some(_), Some(size)) = (c.next(), c.next(), c.next()) else {
            continue;
        };
        // (a symbol of no size is a local label, of which there are hundreds of thousands)
        if !text || size == "0" || symbol.starts_with(' ') {
            continue;
        }
        match symbol {
            "rt_start" => start = Some(at),
            "app_main" => main = Some(at),
            _ => {}
        }
        writeln!(rows, "{at} {size} {symbol}").unwrap();
    }
    if let (Some(start), Some(main)) = (start, main) {
        write!(out, "= {program} {start} {main}\n{rows}").unwrap();
    } else if !rows.is_empty() {
        // (DL1: a module of a dynamic program, which has no start of its own: `##TRACE` names it)
        write!(out, "@ {program}\n{rows}").unwrap();
    }
}
