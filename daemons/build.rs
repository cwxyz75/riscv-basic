// The link arguments of every user program (FA2: the same as `init/build.rs`'s, which also builds the C test programs, none of which is a daemon).
// Every program is a static-PIE (HD2, DL2): lld's default layout with `-pie`, no interpreter, `-z relro -z now`, `-z pack-relative-relocs`, and
// `-z text`: **the link fails if anything would relocate read-only memory**. `-z separate-code` keeps text and the headers on pages of their own,
// which the loader (`kshared::elf`: no two segments share a page) needs. See `init/build.rs` for the reasons in full.
fn main() {
    for arg in [
        "-pie",
        "--no-dynamic-linker",
        "-zrelro",
        "-znow",
        "-ztext",
        "-zseparate-code",
        "-zpack-relative-relocs",
    ] {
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
