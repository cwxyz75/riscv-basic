#!/usr/bin/env python3
"""Build the dynamically linked programs (DL1, DL8) and check them, once `libos.so` is built. `scripts/user_cargo.sh build` runs this; its arguments are
cargo's (`--release`). The outputs go beside the other programs (`target/user/<target>/<profile>/`), where `kernel/build.rs` takes them for the boot image.

  * the programs written on the `os` crate (`apps/`), which cargo links against the built `libos.so` (`apps/build.rs`, `LIBOS_SO`);
  * the C programs, `ctest`, `forkbomb` and the ports, from the archives `init/build.rs` compiled (`cports/`), each linked with `libc/crt/crt1.S`;
  * DL9's changed-protocol pair, `variant/libos.so` and `variant/memfsd`;
  * the loader's tests' fixtures (`libc/tests/c/dyn/`): `cdyn` with two libraries of its own, `dyntest`, `dynmissing`, `dynversion`, and `dlopen`'s
    (DL7): `dltest` with the modules it loads, a Lua C module and an SQLite extension.

It is a link step of its own and not `init/build.rs`'s: cargo links only what rustc makes, and these need `libos.so`, which `scripts/build_libos.py` has
just built (a build script also runs under clippy, where there is none). Without a RISC-V C compiler the C programs and modules are not made."""
import filecmp
import os
import shutil
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import build_libos  # noqa: E402
import check_pie  # noqa: E402

ROOT = build_libos.ROOT
C_OUTPUTS = ("libdyna.so", "libdynb.so", "cdyn", "dyntest", "dynmissing", "dynversion",
             # DL7: `dlopen`'s tests, and what Lua loads
             "libplugdep.so", "libplug.so", "libglob.so", "libmiss.so", "libbigtls.so", "dltest", "lua-hello.so")
# DL9: what `build_variant` leaves
VARIANT = ("variant/libos.so", "variant/memfsd")
# the C programs `init/build.rs` compiles, one archive each in `cports/` (`ctest`'s has `pts` beside it where the suite's sources were fetched)
PORTS = ("ctest", "forkbomb", "lua", "sqlite3", "busybox", "kilo", "gzip")
# made where SQLite's sources have been fetched (`make suite-sources`)
SQLITE_OUTPUTS = ("sqlite-double.so",)
SQLITE = os.path.join(ROOT, "third_party", "fetched", "sqlite", "src", "sqlite-amalgamation-3450100")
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


def apps():
    """The names of `apps/`'s programs."""
    return tuple(sorted(f[:-3] for f in os.listdir(os.path.join(ROOT, "apps", "src", "bin")) if f.endswith(".rs")))


def build_rust(out, argv):
    # (`apps/build.rs` links against `LIBOS_SO`)
    build_libos.run(
        [os.path.join(ROOT, "scripts", "user_cargo.sh"), "-C", "apps", "build", *argv],
        env={**os.environ, "LIBOS_SO": os.path.join(out, "libos.so")},
    )


def build_system(out, argv):
    """DL8: the system set (`check_pie.SYSTEM_PROGRAMS`): the daemons and `sh`, `ping` and `netinfo` (`systools/`), each package built from inside, and
    held to the system set's rule."""
    for package in ("daemons", "systools"):
        build_libos.run(
            [os.path.join(ROOT, "scripts", "user_cargo.sh"), "-C", package, "build", *argv],
            env={**os.environ, "LIBOS_SO": os.path.join(out, "libos.so")},
        )
    bad = []
    for name in check_pie.SYSTEM_PROGRAMS:
        bad += [f"{name}: {m}" for m in check_pie.program_problems(os.path.join(out, name), name)]
    if bad:
        sys.exit("build_dynamic:\n" + "\n".join(bad))


def build_variant(out, argv):
    """DL9 9A: `libos.so` and `memfsd` with the file protocol changed (`proto/variant`), for the protocol-change test alone: `<out>/variant/`. Each is built
    in a target directory of its own, so that the feature unifies into nothing else, and always release builds optimised for size: the boot image holds them."""
    target_dir = os.path.join(os.path.dirname(os.path.dirname(out)), "variant")
    env = {**os.environ, "CARGO_TARGET_DIR": target_dir, "CARGO_PROFILE_RELEASE_OPT_LEVEL": "s"}
    args = ["--release", "--features", "proto/variant"]
    build_libos.run([sys.executable, os.path.join(ROOT, "scripts", "build_libos.py"), *args], env=env)
    # (`memfsd` is dynamic, DL8 8E: linked against the changed library, and speaking the changed protocol with the `proto` linked into it)
    build_libos.run([os.path.join(ROOT, "scripts", "user_cargo.sh"), "-C", "daemons", "build", "--bin", "memfsd", *args],
                    env={**env, "LIBOS_SO": os.path.join(target_dir, build_libos.TARGET, "release", "libos.so")})
    at = os.path.join(out, "variant")
    os.makedirs(at, exist_ok=True)
    for name in ("libos.so", "memfsd"):
        new, old = os.path.join(target_dir, build_libos.TARGET, "release", name), os.path.join(at, name)
        if not (os.path.exists(old) and filecmp.cmp(new, old, shallow=False)):
            shutil.copy(new, old)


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
    """The C programs and modules; False without a compiler."""
    clang = find_clang()
    if clang is None:
        print("build_dynamic: no RISC-V C compiler (set CC_RISCV): the C programs and modules are left out", file=sys.stderr)
        return False
    march = find_march(clang)
    lld = os.path.join(build_libos.llvm_tools(), "rust-lld")
    libos = os.path.join(out, "libos.so")
    builtins = build_builtins(out, work)
    src = os.path.join(ROOT, "libc", "tests", "c", "dyn")

    def compile(path, flags=("-O2", "-Wall", "-Werror")):
        obj = os.path.join(work, os.path.splitext(os.path.basename(path))[0] + ".o")
        # (`-fPIC` in the program too: its references to another module's data go through the GOT)
        build_libos.run([
            clang, "--target=riscv64-unknown-elf", f"-march={march}", "-mabi=lp64d", "-ffreestanding", "-nostdlibinc", "-fPIC", "-fno-stack-protector",
            "-fno-omit-frame-pointer", "-momit-leaf-frame-pointer", *flags, "-I" + os.path.join(ROOT, "libc", "include"), "-c", path, "-o", obj,
        ])
        return obj

    def link(name, args, undefined=False):
        made = os.path.join(work, name)
        # (a module that is loaded into one program leaves that program's names undefined)
        flags = LINK
        if undefined:
            at = LINK.index("defs")
            flags = LINK[: at - 1] + LINK[at + 1 :]
        # (the builtins after `libos.so`, so that what the library has, `memcpy` among it, is taken from the library)
        build_libos.run([lld, "-flavor", "gnu", *args, builtins, *flags, "-Map=" + os.path.join(out, name + ".map"), "-o", made])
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

    # DL7: what `dltest` loads at run time (through the loader service, by name)
    def module(name, sources, *needed, **how):
        return link(name, ["-shared", "-soname=" + name, *[compile(os.path.join(src, s)) for s in sources], *needed, libos], **how)

    dep = module("libplugdep.so", ["plugdep.c"])
    module("libplug.so", ["plug.c"], dep)
    module("libglob.so", ["glob.c"])
    module("libmiss.so", ["miss.c"], gone)
    module("libbigtls.so", ["bigtls.c"])
    # (`--export-dynamic`: `dlsym` of the program's own, and a module's references to its names)
    link("dltest", [*program, "--export-dynamic", compile(os.path.join(src, "dltest.c")), libos])

    # what the oracles load: a C module of Lua's, which calls the interpreter's API, and an extension of SQLite's
    lua = os.path.join(ROOT, "third_party", "lua")
    flags = ("-w", "-O2", "-DOS_LUA_DYNAMIC", "-include", os.path.join(lua, "os_lua.h"))
    hello = compile(os.path.join(src, "luahello.c"), (*flags, "-I" + os.path.join(lua, "src")))
    link("lua-hello.so", ["-shared", "-soname=lua-hello.so", hello, libos], undefined=True)
    if has_sqlite():
        link("sqlite-double.so", ["-shared", "-soname=sqlite-double.so", compile(os.path.join(src, "sqlitedouble.c"), ("-O2", "-I" + SQLITE)), libos])

    # the programs: `crt1`, the archive (`main` pulls in what it needs) and the library
    for name in PORTS:
        archive = os.path.join(out, "cports", name + ".a")
        if not os.path.exists(archive):
            sys.exit(f"build_dynamic: no {archive} (`init/build.rs` leaves it)")
        inputs = [*program, archive]
        pts = os.path.join(out, "cports", "pts.a")
        if name == "ctest" and os.path.exists(pts):
            # (`pts.c` names the table weakly, which pulls nothing out of an archive: take every member)
            inputs += ["--whole-archive", pts, "--no-whole-archive"]
        # (a C module that Lua loads calls the interpreter's API)
        link(name, [*(["--export-dynamic"] if name == "lua" else []), *inputs, libos])
    return True


def has_sqlite():
    return os.path.exists(os.path.join(SQLITE, "sqlite3.c"))


def main(argv):
    out = os.path.dirname(build_libos.library(argv))
    work = os.path.join(out, "dynamic")
    os.makedirs(work, exist_ok=True)
    made = ()
    try:
        build_rust(out, argv)
        build_system(out, argv)
        build_variant(out, argv)
        c = build_c(out, work)
        names = C_OUTPUTS + PORTS + (SQLITE_OUTPUTS if has_sqlite() else ()) if c else ()
        fixtures = {n: check_pie.FIXTURES[n] for n in names if n in check_pie.FIXTURES}
        bad = check_pie.fixture_problems(work, report=True, fixtures=fixtures)
        # (the programs that are no fixture: held to the rules of every program, and to `libos.so` alone)
        for name in [n for n in names if n not in check_pie.FIXTURES]:
            bad += [f"{name}: {m}" for m in check_pie.program_problems(os.path.join(work, name), name)]
        for name in apps():
            bad += [f"{name}: {m}" for m in check_pie.program_problems(os.path.join(out, name), name)]
        if bad:
            sys.exit("build_dynamic:\n" + "\n".join(bad))
        # (an unchanged file is left as it is, so that what watches it does not build again)
        for name in names:
            new, old = os.path.join(work, name), os.path.join(out, name)
            if not (os.path.exists(old) and filecmp.cmp(new, old, shallow=False)):
                shutil.copy(new, old)
        made = names + apps() + check_pie.SYSTEM_PROGRAMS + VARIANT
    finally:
        # (a build or check that fails, or that could not be made, leaves nothing behind for a later step to take)
        for name in C_OUTPUTS + PORTS + SQLITE_OUTPUTS + apps() + check_pie.SYSTEM_PROGRAMS + VARIANT:
            if name not in made and os.path.exists(os.path.join(out, name)):
                os.remove(os.path.join(out, name))


if __name__ == "__main__":
    main(sys.argv[1:])
