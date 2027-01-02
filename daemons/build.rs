// DL8: every daemon is a dynamic program (`libos.so` its interpreter), linked against the built library (`LIBOS_SO` names it, which
// `scripts/build_dynamic.py` gives), with no copy relocation, as `apps/build.rs` links its dynamic programs. `systools/build.rs` includes this file.
//
// Every program is position-independent (HD2, DL2): lld's default layout with `-pie`, `-z relro -z now`, `-z pack-relative-relocs`, and `-z text`: **the
// link fails if anything would relocate read-only memory**. `-z separate-code` keeps text and the headers on pages of their own, which the loader
// (`kshared::elf`: no two segments share a page) needs. See `init/build.rs` for the reasons in full.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=LIBOS_SO");
    // (without the library to link against, as under clippy, there is nothing to say about the link)
    let Ok(libos) = std::env::var("LIBOS_SO") else {
        return;
    };
    println!("cargo:rerun-if-changed={libos}");
    for arg in [
        "-pie",
        "-zrelro",
        "-znow",
        "-ztext",
        "-zseparate-code",
        "-zpack-relative-relocs",
        "--no-relax",
        // (the programs are embedded in the boot image: no symbol tables, as `init/build.rs` says)
        "--strip-all",
        "--dynamic-linker=libos.so",
        "-znocopyreloc",
        "--hash-style=gnu",
        &libos,
    ] {
        println!("cargo:rustc-link-arg={arg}");
    }
    link_maps();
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
