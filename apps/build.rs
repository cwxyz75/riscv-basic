// A program written on `os` is linked as `init/`'s are (`init/build.rs`): statically, a static-PIE with RELRO, `-z now` and no text relocation, with a linker
// map beside it, which `kernel/build.rs` takes the names for `##TRACE` from. (A dynamic build, without the `static` feature, takes its own link arguments.)
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var_os("CARGO_FEATURE_STATIC").is_none() {
        return;
    }
    for arg in [
        "-pie",
        "--no-dynamic-linker",
        "-zrelro",
        "-znow",
        "-ztext",
        "-zseparate-code",
        "-zpack-relative-relocs",
        "--no-relax",
        "--strip-all",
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
