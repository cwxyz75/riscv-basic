#!/usr/bin/env python3
"""Build the dynamically linked programs (DL1) and check them: `cdyn`, a C program with two shared libraries of its own (`libc/tests/c/dyn/`), linked against
`libos.so` with `libc/crt/crt1.S`. `scripts/user_cargo.sh build` runs this after the packages are built; its arguments are cargo's (`--release`). The outputs go
beside the other programs (`target/user/<target>/<profile>/`), where `kernel/build.rs` takes them for the boot image.

It is a link step of its own and not `init/build.rs`'s: cargo links only what rustc makes, and these need `libos.so`, which `scripts/build_libos.py` has just
built (a build script also runs under clippy, where there is none). Without a RISC-V C compiler nothing is made, as `ctest` is then a stub."""
import filecmp
import os
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import build_libos  # noqa: E402
import check_pie  # noqa: E402

ROOT = build_libos.ROOT
OUTPUTS = ("libdyna.so", "libdynb.so", "cdyn")
# the same set as `init/build.rs`'s `probe_march`: the profile by name, else its mandatory extensions
MARCH = (
    "rva23u64",
    "rv64imafdcv_zicsr_zifencei_zba_zbb_zbs_zicond_zcb_zfa_zihintpause_zicbom_zicboz_zkt_zvbb_zimop_zcmop_zawrs",
    "rv64imafdcv_zicsr_zifencei_zba_zbb_zbs_zicond_zcb_zfa_zicbom_zicboz",
)
# what every module is linked with: as `libos.so` and the static programs, and no copy relocation (`libos.so` binds its own symbols, so a copy of `environ` or
# `stdout` in a program would split the variable in two)
LINK = [
    "-z", "relro", "-z", "now", "-z", "text", "-z", "nocopyreloc", "-z", "separate-code", "-z", "pack-relative-relocs", "-z", "defs",
    "--hash-style=gnu", "--no-relax", "--strip-all",
]


def quiet(args):
    return subprocess.run(args, stdin=subprocess.DEVNULL, capture_output=True, text=True)


def find_clang():
    named = os.environ.get("CC_RISCV")
    for c in ([named] if named else []) + ["/opt/homebrew/opt/llvm/bin/clang", "/usr/local/opt/llvm/bin/clang", "clang"]:
        try:
            if "riscv64" in quiet([c, "--print-targets"]).stdout:
                return c
        except OSError:
            pass
        if c == named:
            sys.exit(f"build_dynamic: CC_RISCV={c} is not a clang with a riscv64 target")
    return None


def find_march(clang):
    for m in MARCH:
        if quiet([clang, "--target=riscv64-unknown-elf", f"-march={m}", "-mabi=lp64d", "-x", "c", "-c", "-o", "/dev/null", "-"]).returncode == 0:
            return m
    sys.exit(f"build_dynamic: {clang} accepts none of the RVA23U64 -march strings")


def build(out, work):
    clang = find_clang()
    if clang is None:
        print("build_dynamic: no RISC-V C compiler (set CC_RISCV): the dynamic programs are left out", file=sys.stderr)
        return False
    march = find_march(clang)
    lld = os.path.join(build_libos.llvm_tools(), "rust-lld")
    libos = os.path.join(out, "libos.so")
    src = os.path.join(ROOT, "libc", "tests", "c", "dyn")

    def compile(path):
        obj = os.path.join(work, os.path.splitext(os.path.basename(path))[0] + ".o")
        # (`-fPIC` in the program too: its references to another module's data go through the GOT)
        build_libos.run([
            clang, "--target=riscv64-unknown-elf", f"-march={march}", "-mabi=lp64d", "-ffreestanding", "-nostdlibinc", "-fPIC", "-fno-stack-protector",
            "-fno-omit-frame-pointer", "-momit-leaf-frame-pointer", "-O2", "-Wall", "-Werror", "-I" + os.path.join(ROOT, "libc", "include"), "-c", path,
            "-o", obj,
        ])
        return obj

    def link(name, args):
        made = os.path.join(work, name)
        build_libos.run([lld, "-flavor", "gnu", *args, *LINK, "-Map=" + os.path.join(out, name + ".map"), "-o", made])
        return made

    # (the diamond: both libraries need `libos.so`, `libdynb.so` needs `libdyna.so`, and the program needs all three, `libdynb.so` first, so that the order of
    # `DT_NEEDED` alone does not give the order of the constructors)
    a = link("libdyna.so", ["-shared", "-soname=libdyna.so", compile(os.path.join(src, "liba.c")), libos])
    b = link("libdynb.so", ["-shared", "-soname=libdynb.so", compile(os.path.join(src, "libb.c")), a, libos])
    link("cdyn", [
        "-pie", "--dynamic-linker=libos.so", "-e", "_start", compile(os.path.join(ROOT, "libc", "crt", "crt1.S")), compile(os.path.join(src, "main.c")),
        b, a, libos,
    ])
    return True


def main(argv):
    out = os.path.dirname(build_libos.library(argv))
    work = os.path.join(out, "dynamic")
    os.makedirs(work, exist_ok=True)
    made = False
    try:
        if build(out, work):
            bad = check_pie.fixture_problems(work, report=True)
            if bad:
                sys.exit("build_dynamic:\n" + "\n".join(bad))
            # (an unchanged file is left as it is, so that what watches it does not build again)
            for name in OUTPUTS:
                new, old = os.path.join(work, name), os.path.join(out, name)
                if not (os.path.exists(old) and filecmp.cmp(new, old, shallow=False)):
                    os.replace(new, old)
            made = True
    finally:
        # (a build or check that fails, or that could not be made, leaves nothing behind for a later step to take)
        if not made:
            for name in OUTPUTS:
                if os.path.exists(os.path.join(out, name)):
                    os.remove(os.path.join(out, name))


if __name__ == "__main__":
    main(sys.argv[1:])
