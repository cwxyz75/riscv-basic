// A program written on `os` is linked as `init/`'s are (`init/build.rs`): statically, a static-PIE with RELRO, `-z now` and no text relocation, with a linker
// map beside it, which `kernel/build.rs` takes the names for `##TRACE` from. Built without the `static` feature (`scripts/build_dynamic.py`, DL1) it is a
// dynamic program: `libos.so` is its interpreter and its one library (`LIBOS_SO` names the built one to link against), under the same rules and with no copy
// relocation; the script takes the binary as `<name>-dyn`, and the map is written under that name.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=LIBOS_SO");
    let (kind, suffix) = if std::env::var_os("CARGO_FEATURE_STATIC").is_some() {
        (vec!["--no-dynamic-linker".to_string()], "")
    } else {
        // (without the library to link against, as under clippy, there is nothing to say about the link)
        let Ok(libos) = std::env::var("LIBOS_SO") else {
            return;
        };
        println!("cargo:rerun-if-changed={libos}");
        let args = [
            "--dynamic-linker=libos.so",
            "-znocopyreloc",
            "--hash-style=gnu",
        ];
        (
            args.iter().map(|a| a.to_string()).chain([libos]).collect(),
            "-dyn",
        )
    };
    let common = [
        "-pie",
        "-zrelro",
        "-znow",
        "-ztext",
        "-zseparate-code",
        "-zpack-relative-relocs",
        "--no-relax",
        "--strip-all",
    ];
    for arg in common.iter().map(|a| a.to_string()).chain(kind) {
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
            profile.join(format!("{name}{suffix}.map")).display()
        );
    }
}
