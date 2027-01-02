#!/usr/bin/env python3
"""Build `libos.so` (DL6): `libos/` as a static archive on user space's pinned nightly, then one `rust-lld` step, and the check of the result
(`check_libos.py`), so that a build that succeeds has passed it. `scripts/user_cargo.sh build` runs this; its arguments are cargo's (`--release`).

The link has its own step because a `cdylib` cannot have our version script: rustc writes an anonymous one of its own. The script is made from
`libos/symbols.txt`, which is therefore the one place an export is declared; everything else is local, and `--gc-sections` drops what no export reaches.
The library is linked `-Bsymbolic`, so it binds its own symbols and is relocated by relative relocations alone, as any static-PIE."""
import filecmp
import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
TARGET = "riscv64gc-unknown-riscv-os"
def run(args, **kw):
    print("build_libos: " + " ".join(args), file=sys.stderr)
    status = subprocess.run(args, **kw).returncode
    if status:
        sys.exit(f"build_libos: {os.path.basename(args[0])} failed ({status})")


def llvm_tools():
    """The directory of the pinned nightly's `rust-lld` and `llvm-objcopy` (the `llvm-tools` component)."""
    at = os.path.join(ROOT, "libos")
    rustc = lambda *a: subprocess.run(["rustc", *a], cwd=at, check=True, capture_output=True, text=True).stdout
    host = next(l.split()[1] for l in rustc("-vV").splitlines() if l.startswith("host:"))
    return os.path.join(rustc("--print", "sysroot").strip(), "lib", "rustlib", host, "bin")


def version_script(symbols):
    nodes = {}
    for line in symbols.splitlines():
        line = line.strip()
        if line and not line.startswith("#"):
            name, node = line.split("@")
            nodes.setdefault(node, []).append(name)
    out = []
    # (the first node also makes everything no node names local)
    for i, node in enumerate(sorted(nodes)):
        out.append(node + " {\n  global:\n" + "".join(f"    {n};\n" for n in nodes[node]) + ("  local: *;\n" if i == 0 else "") + "};\n")
    return "".join(out)


def main(argv):
    try:
        build(argv)
    except BaseException:
        # (a build, link or check that fails leaves no library behind for a later step to take)
        if os.path.exists(library(argv)):
            os.remove(library(argv))
        raise


def library(argv):
    target_dir = os.environ.get("CARGO_TARGET_DIR") or os.path.join(ROOT, "target", "user")
    return os.path.join(target_dir, TARGET, "release" if "--release" in argv or "-r" in argv else "debug", "libos.so")


def build(argv):
    profile = "release" if "--release" in argv or "-r" in argv else "debug"
    target_dir = os.environ.get("CARGO_TARGET_DIR") or os.path.join(ROOT, "target", "user")
    # (the archive is built in a directory of its own, as `libos/.cargo/config.toml` says: its compiler flags are not `init/`'s)
    built = os.path.join(target_dir, "libos-build")
    run([os.path.join(ROOT, "scripts", "user_cargo.sh"), "-C", "libos", "build", *argv], env={**os.environ, "CARGO_TARGET_DIR": built})
    out = os.path.join(target_dir, TARGET, profile)
    os.makedirs(out, exist_ok=True)
    work = os.path.join(target_dir, "libos", profile)
    os.makedirs(work, exist_ok=True)
    so = os.path.join(out, "libos.so")
    bin = llvm_tools()
    archive = os.path.join(work, "liblibos.a")
    # the surface, from the archive as compiled: the version script is made from the list, so only this sees a name the list does not have
    symtabs = os.path.join(work, "symtabs.txt")
    with open(symtabs, "w") as f:
        subprocess.run([os.path.join(bin, "llvm-readobj"), "--elf-output-style=GNU", "--symbols", os.path.join(built, TARGET, profile, "liblibos.a")], check=True, stdout=f)
    run([sys.executable, os.path.join(ROOT, "scripts", "check_libos.py"), "--surface", symtabs, os.path.join(ROOT, "libos", "symbols.txt"), os.path.join(ROOT, "libos", "local.txt")])
    script = os.path.join(work, "libos.map")
    with open(os.path.join(ROOT, "libos", "symbols.txt")) as f:
        symbols = f.read()
    # `compiler_builtins` defines weak *hidden* copies of `mem*`, `strlen`, the maths functions and more, and one hidden definition hides the name, the C library's
    # strong one too (`--no-undefined-version` says nothing of it): every listed name is made visible in the archive before the link
    visible = os.path.join(work, "visible.txt")
    with open(visible, "w") as f:
        f.write("".join(l.split("@")[0].strip() + "\n" for l in symbols.splitlines() if l.strip() and not l.strip().startswith("#")))
    run([os.path.join(bin, "llvm-objcopy"), f"--set-symbols-visibility={visible}=default", os.path.join(built, TARGET, profile, "liblibos.a"), archive])
    with open(script, "w") as f:
        f.write(version_script(symbols))
    linked = os.path.join(work, "libos.so")
    run([
        os.path.join(bin, "rust-lld"), "-flavor", "gnu", "-shared", "-soname=libos.so", "-e", "_start",
        "--whole-archive", archive, "--no-whole-archive", "--gc-sections", "--version-script=" + script, "--no-undefined-version", "-Bsymbolic",
        "-z", "relro", "-z", "now", "-z", "text", "-z", "pack-relative-relocs", "-z", "separate-code", "-z", "defs", "--hash-style=gnu",
        "--no-relax", "--strip-all", "-Map=" + so + ".map", "-o", linked,
    ])
    run([sys.executable, os.path.join(ROOT, "scripts", "check_libos.py"), linked, os.path.join(ROOT, "libos", "symbols.txt"), os.path.join(ROOT, "libos", "budget.txt"), profile])
    # AB7, as for every program (`check_ecall.py`): the library makes no system call of its own, they all go through `libsys.so`
    code = subprocess.run([os.path.join(bin, "llvm-objdump"), "-d", "--no-show-raw-insn", linked], check=True, capture_output=True, text=True).stdout
    own = len(re.findall(r"^\s*[0-9a-f]+:\s+ecall\b", code, re.M))
    if own:
        sys.exit(f"build_libos: {own} ecall instruction(s) in libos.so")
    # (an unchanged library is left as it is, so that what watches it does not build again)
    if os.path.exists(so) and filecmp.cmp(linked, so, shallow=False):
        os.remove(linked)
    else:
        os.replace(linked, so)


if __name__ == "__main__":
    main(sys.argv[1:])
