#!/usr/bin/env python3
"""Build the dynamically linked programs (DL1) and check them: `cdyn`, a C program with two shared libraries of its own, and the loader's tests' `dyntest`
and `dynmissing` (`libc/tests/c/dyn/`), linked against `libos.so` with `libc/crt/crt1.S`; and `oshello-dyn`, `apps/oshello` built without the `static` feature. `scripts/user_cargo.sh build` runs this once
`libos.so` is built; its arguments are cargo's (`--release`). The outputs go
beside the other programs (`target/user/<target>/<profile>/`), where `kernel/build.rs` takes them for the boot image.

It is a link step of its own and not `init/build.rs`'s: cargo links only what rustc makes, and these need `libos.so`, which `scripts/build_libos.py` has just
built (a build script also runs under clippy, where there is none). Without a RISC-V C compiler the C modules are not made, as `ctest` is then a stub."""
import filecmp
import os
import shutil
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import build_libos  # noqa: E402
import check_pie  # noqa: E402

ROOT = build_libos.ROOT
C_OUTPUTS = ("libdyna.so", "libdynb.so", "cdyn", "dyntest", "dynmissing", "dynversion")
RUST_OUTPUTS = ("oshello-dyn",)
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
    "--hash-style=gnu", "--no-relax", "--strip-all", "--gc-sections",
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


def build_rust(out, work, argv):
    # (`apps/build.rs` links against `LIBOS_SO`; the binary lands under the static one's name, which the static build that follows takes back)
    build_libos.run(
        [os.path.join(ROOT, "scripts", "user_cargo.sh"), "-C", "apps", "build", "--bin", "oshello", "--no-default-features", *argv],
        env={**os.environ, "LIBOS_SO": os.path.join(out, "libos.so")},
    )
    shutil.copy(os.path.join(out, "oshello"), os.path.join(work, "oshello-dyn"))
    os.remove(os.path.join(out, "oshello"))


def build_builtins(out, work):
    """The compiler's builtins (`__multi3`, quad-precision arithmetic) as a static archive: `compiler_builtins`' members of the library's own build, with
    every name `libos.so` exports made local in them. Its members define weak hidden `mem*` and the like beside what they are linked for, and one hidden
    definition would take the name from the library."""
    tools = build_libos.llvm_tools()
    ar = os.path.join(tools, "llvm-ar")
    at = os.path.join(work, "builtins")
    shutil.rmtree(at, ignore_errors=True)
    os.makedirs(at)
    # (`build_libos.py` builds the library's archive in a target directory of its own)
    target_dir = os.path.dirname(os.path.dirname(out))
    whole = os.path.join(target_dir, "libos-build", build_libos.TARGET, os.path.basename(out), "liblibos.a")
    names = [n for n in quiet([ar, "t", whole]).stdout.split() if n.startswith("compiler_builtins-")]
    if not names:
        sys.exit(f"build_dynamic: no compiler_builtins member in {whole}")
    build_libos.run([ar, "x", "--output=" + at, whole, *names])
    exports = os.path.join(work, "exports.txt")
    with open(os.path.join(ROOT, "libos", "symbols.txt")) as f, open(exports, "w") as g:
        g.write("".join(l.split("@")[0].strip() + "\n" for l in f if l.strip() and not l.startswith("#")))
    for n in names:
        build_libos.run([os.path.join(tools, "llvm-objcopy"), "--localize-symbols=" + exports, os.path.join(at, n)])
    archive = os.path.join(work, "libbuiltins.a")
    if os.path.exists(archive):
        os.remove(archive)
    build_libos.run([ar, "rcs", archive, *[os.path.join(at, n) for n in names]])
    return archive


def build_c(out, work):
    """The C modules; False without a compiler."""
    clang = find_clang()
    if clang is None:
        print("build_dynamic: no RISC-V C compiler (set CC_RISCV): the dynamic C program and its libraries are left out", file=sys.stderr)
        return False
    march = find_march(clang)
    lld = os.path.join(build_libos.llvm_tools(), "rust-lld")
    libos = os.path.join(out, "libos.so")
    builtins = build_builtins(out, work)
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
        # (the builtins after `libos.so`, so that what the library has, `memcpy` among it, is taken from the library)
        build_libos.run([lld, "-flavor", "gnu", *args, builtins, *LINK, "-Map=" + os.path.join(out, name + ".map"), "-o", made])
        return made

    # (the diamond: both libraries need `libos.so`, `libdynb.so` needs `libdyna.so`, and the program needs all three, `libdynb.so` first, so that the order of
    # `DT_NEEDED` alone does not give the order of the constructors)
    a = link("libdyna.so", ["-shared", "-soname=libdyna.so", compile(os.path.join(src, "liba.c")), libos])
    b = link("libdynb.so", ["-shared", "-soname=libdynb.so", compile(os.path.join(src, "libb.c")), a, libos])
    crt1 = compile(os.path.join(ROOT, "libc", "crt", "crt1.S"))
    program = ["-pie", "--dynamic-linker=libos.so", "-e", "_start", crt1]
    link("cdyn", [*program, compile(os.path.join(src, "main.c")), b, a, libos])
    link("dyntest", [*program, compile(os.path.join(src, "dyntest.c")), a, libos])
    # (linked against a library that is shipped nowhere, and that the boot image does not hold: the load of it fails)
    gone = link("libgone.so", ["-shared", "-soname=libgone.so", compile(os.path.join(src, "gone.c"))])
    link("dynmissing", [*program, compile(os.path.join(src, "missing.c")), gone, libos])
    # (and against a `libdyna.so` that has a versioned symbol the shipped one lacks: the binding of it fails)
    stub = link("libdynastub.so", ["-shared", "-soname=libdyna.so", "--version-script=" + os.path.join(src, "stub.map"), compile(os.path.join(src, "stub.c"))])
    link("dynversion", [*program, compile(os.path.join(src, "version.c")), stub, libos])
    return True


def main(argv):
    out = os.path.dirname(build_libos.library(argv))
    work = os.path.join(out, "dynamic")
    os.makedirs(work, exist_ok=True)
    made = ()
    try:
        build_rust(out, work, argv)
        names = RUST_OUTPUTS + (C_OUTPUTS if build_c(out, work) else ())
        bad = check_pie.fixture_problems(work, report=True, fixtures={n: check_pie.FIXTURES[n] for n in names})
        if bad:
            sys.exit("build_dynamic:\n" + "\n".join(bad))
        # (an unchanged file is left as it is, so that what watches it does not build again)
        for name in names:
            new, old = os.path.join(work, name), os.path.join(out, name)
            if not (os.path.exists(old) and filecmp.cmp(new, old, shallow=False)):
                shutil.copy(new, old)
        made = names
    finally:
        # (a build or check that fails, or that could not be made, leaves nothing behind for a later step to take)
        for name in RUST_OUTPUTS + C_OUTPUTS:
            if name not in made and os.path.exists(os.path.join(out, name)):
                os.remove(os.path.join(out, name))


if __name__ == "__main__":
    main(sys.argv[1:])
