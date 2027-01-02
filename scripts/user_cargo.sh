#!/bin/sh
# Cargo for user space (DL2, OD423): `scripts/user_cargo.sh build [--release]`, `scripts/user_cargo.sh clippy -p init -- -D warnings`,
# `scripts/user_cargo.sh -C daemons clippy -p daemons -- -D warnings`.
#
# `build` also runs `scripts/build_dynamic.py` (DL1), which links and checks the dynamic programs.
#
# `libos/` (DL6) is the third package: `build` runs `scripts/build_libos.py`, which links `libos.so` from its static archive and checks it.
#
# `apps/` (DL6) holds the programs written on the `os` crate.
#
# The other packages are `init/` (the tests and the C programs), `daemons/` (the 21 daemons) and `sysinit/` (`init`), whose dependency closures
# `scripts/alloc_check.py` keeps free of `alloc`, and `systools/` (`sh`, `ping`, `netinfo`). All build into `target/user/`, so the boot image's programs
# keep their names and place. `build` builds them all; any other command runs in `init/`, or in the directory `-C` names. User space is built from inside the package, on the pinned nightly of `init/rust-toolchain.toml`, for our own target (`targets/`) with `-Z build-std`
# (`init/.cargo/config.toml`). This installs the pin if it is missing (rustup does not install the toolchain a toolchain file names, and CI's jobs install
# only the root file's), and runs cargo with `--locked`: the nightly cargo must never rewrite `Cargo.lock` into a form the pinned stable cannot read.
set -eu
root="$(cd "$(dirname "$0")/.." && pwd)"
dir=init
if [ "${1:-}" = "-C" ]; then
    dir="$2"
    shift 2
fi
cd "$root/init"
pin="$(sed -n 's/^channel *= *"\(.*\)"/\1/p' rust-toolchain.toml)"
if ! rustup toolchain list | grep -q "^$pin" || ! rustup component list --toolchain "$pin" | grep -q "^clippy.*(installed)" \
    || ! rustup component list --toolchain "$pin" | grep -q "^llvm-tools.*(installed)"; then
    echo "user_cargo: installing $pin (init/rust-toolchain.toml)" >&2
    rustup toolchain install >&2
fi
cmd="$1"
shift
# (`build` passes its arguments to both packages: give it none that name one, such as `--bin`)
if [ "$cmd" = build ] && [ "$dir" = init ]; then
    # (DL6: `libos.so` first, with its own link step and check; `-C libos build` is only its archive)
    python3 "$root/scripts/build_libos.py" "$@"
    (cd "$root/init" && cargo build --locked "$@")
    # (DL1, DL8: the dynamically linked programs, which are linked against the `libos.so` just built, and checked: `apps/`, the C programs from the
    # archives `init/` just made, and the loader's fixtures)
    python3 "$root/scripts/build_dynamic.py" "$@"
    # (DL8 8E: `init` is the one static program of the system set, a package of its own; the rest is built by `build_dynamic.py`)
    (cd "$root/sysinit" && cargo build --locked "$@")
    # (DL8: every program is dynamic but the ones `scripts/static_programs.txt` lists)
    profile=debug
    for a in "$@"; do [ "$a" = --release ] && profile=release; done
    exec python3 "$root/scripts/check_pie.py" "$root/target/user/riscv64gc-unknown-riscv-os/$profile" --linkage
fi
cd "$root/$dir"
exec cargo "$cmd" --locked "$@"
