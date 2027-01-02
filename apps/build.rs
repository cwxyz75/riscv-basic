// A program written on `os` is a dynamic program (DL1, DL8): `libos.so` is its interpreter and its one library (`LIBOS_SO` names the built one to link
// against, which `scripts/build_dynamic.py` gives), a static-PIE's rules with no copy relocation, and a linker map beside it, which `kernel/build.rs`
// takes the names for `##TRACE` from.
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
        "--strip-all",
        "--dynamic-linker=libos.so",
        "-znocopyreloc",
        "--hash-style=gnu",
        &libos,
    ] {
        println!("cargo:rustc-link-arg={arg}");
    }
    // (`<target>/<triple>/<profile>/build/...`)
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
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
