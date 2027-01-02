// `init` is a static-PIE, as `init/build.rs` says in full: the kernel starts it, before there is any loader service. The link fails if anything would
// relocate read-only memory, and text and headers are on pages of their own (`kshared::elf`: no two segments share a page). A linker map beside it
// gives `kernel/build.rs` the names a `##TRACE` line is resolved with.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    for arg in [
        "-pie",
        "-zrelro",
        "-znow",
        "-ztext",
        "-zseparate-code",
        "-zpack-relative-relocs",
        "--no-dynamic-linker",
        "--no-relax",
        "--strip-all",
    ] {
        println!("cargo:rustc-link-arg={arg}");
    }
    // (`<target>/<triple>/<profile>/build/...`: how deep is cargo's to choose)
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let profile = out
        .ancestors()
        .find(|p| p.file_name().is_some_and(|n| n == "build"))
        .and_then(|p| p.parent())
        .unwrap();
    println!(
        "cargo:rustc-link-arg-bin=init=-Map={}",
        profile.join("init.map").display()
    );
}
