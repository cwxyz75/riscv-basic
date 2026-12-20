#!/bin/sh
# Warnings are errors in CI (OD405): every rustc warning of every crate we build, for every target, fails the job. Local builds are not
# changed (the commit hook's clippy already refuses a warning at commit time).
#
# How: a cargo configuration in CARGO_HOME with `-Dwarnings` in the rustflags of each target we build. Cargo joins the rustflags arrays of
# every configuration file, so the flags of kernel/.cargo/config.toml, init/.cargo/config.toml and home/kernel/.cargo/config.toml are kept
# (RUSTFLAGS in the environment would replace them, and `build.rustflags` is ignored once a target has rustflags of its own). Third-party
# crates are not affected: cargo caps the lints of dependencies. A recipe that sets RUSTFLAGS itself (the loom and shuttle models) replaces
# this, as it replaces the project's flags.
set -eu
home="${CARGO_HOME:-$HOME/.cargo}"
mkdir -p "$home"
host="$(rustc -vV | sed -n 's/^host: //p')"
# (riscv64gc-unknown-riscv-os is user space's own target, `targets/`, DL2: cargo names a JSON target by the file's stem)
for t in "$host" riscv64gc-unknown-riscv-os riscv64gc-unknown-none-elf riscv64imac-unknown-none-elf aarch64-unknown-none; do
    printf '[target.%s]\nrustflags = ["-Dwarnings"]\n\n' "$t"
done >> "$home/config.toml"
echo "ci_deny_warnings: -Dwarnings for $host and the OS targets in $home/config.toml"
