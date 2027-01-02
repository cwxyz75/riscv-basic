// DL8: with the `system` feature (`scripts/build_dynamic.py`) a daemon is a dynamic program, linked against `libos.so` (`LIBOS_SO` names the built one), with
// no copy relocation, as `apps/build.rs` links its dynamic programs. Without it (every other daemon, until 8E) it is static.
//
// The link arguments of every user program (FA2: the same as `init/build.rs`'s, which also builds the C test programs, none of which is a daemon).
// Every program is a static-PIE (HD2, DL2): lld's default layout with `-pie`, no interpreter, `-z relro -z now`, `-z pack-relative-relocs`, and
// `-z text`: **the link fails if anything would relocate read-only memory**. `-z separate-code` keeps text and the headers on pages of their own,
// which the loader (`kshared::elf`: no two segments share a page) needs. See `init/build.rs` for the reasons in full.
fn main() {
    println!("cargo:rerun-if-env-changed=LIBOS_SO");
    let kind: Vec<String> = if std::env::var_os("CARGO_FEATURE_SYSTEM").is_none() {
        vec!["--no-dynamic-linker".into()]
    } else if let Ok(libos) = std::env::var("LIBOS_SO") {
        println!("cargo:rerun-if-changed={libos}");
        vec![
            "--dynamic-linker=libos.so".into(),
            "-znocopyreloc".into(),
            "--hash-style=gnu".into(),
            libos,
        ]
    } else {
        // (no library to link against, as under clippy: nothing to say about the link)
        Vec::new()
    };
    for arg in [
        "-pie",
        "-zrelro",
        "-znow",
        "-ztext",
        "-zseparate-code",
        "-zpack-relative-relocs",
    ] {
        println!("cargo:rustc-link-arg={arg}");
    }
    for arg in kind {
        println!("cargo:rustc-link-arg={arg}");
    }
    println!("cargo:rustc-link-arg=--no-relax");
    // (the programs are embedded in the boot image: no symbol tables, as `init/build.rs` says)
    println!("cargo:rustc-link-arg=--strip-all");
    link_maps();
    println!("cargo:rerun-if-changed=build.rs");
}

/// A linker map beside each program (`<profile>/<name>.map`): the programs have no symbol tables, and `kernel/build.rs` takes from the maps the
/// names that a `##TRACE` line is resolved with.
fn link_maps() {
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    // (`<target>/<triple>/<profile>/build/...`: how deep is cargo's to choose)
    let profile = out
        .ancestors()
        .find(|p| p.file_name().is_some_and(|n| n == "build"))
        .and_then(|p| p.parent())
        .unwrap();
    for entry in std::fs::read_dir("src/bin").unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_stem().unwrap().to_str().unwrap();
        println!(
            "cargo:rustc-link-arg-bin={name}=-Map={}",
            profile.join(format!("{name}.map")).display()
        );
    }
}
