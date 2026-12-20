#!/bin/sh
# Cargo for user space (DL2, OD423): `scripts/user_cargo.sh build [--release]`, `scripts/user_cargo.sh clippy -p init -- -D warnings`.
#
# User space is built from inside `init/`, on the pinned nightly of `init/rust-toolchain.toml`, for our own target (`targets/`) with `-Z build-std`
# (`init/.cargo/config.toml`). This installs the pin if it is missing (rustup does not install the toolchain a toolchain file names, and CI's jobs install
# only the root file's), and runs cargo with `--locked`: the nightly cargo must never rewrite `Cargo.lock` into a form the pinned stable cannot read.
set -eu
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root/init"
pin="$(sed -n 's/^channel *= *"\(.*\)"/\1/p' rust-toolchain.toml)"
if ! rustup toolchain list | grep -q "^$pin" || ! rustup component list --toolchain "$pin" | grep -q "^clippy.*(installed)"; then
    echo "user_cargo: installing $pin (init/rust-toolchain.toml)" >&2
    rustup toolchain install >&2
fi
cmd="$1"
shift
exec cargo "$cmd" --locked "$@"
