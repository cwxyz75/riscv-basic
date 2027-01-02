#!/bin/sh
# FA13 (D20): one boot of `netd_out_of_memory_refuses_and_lives` against a `netd` built with FEATURES (of the daemons package):
# `netd_oom_boot.sh FEATURES [--must-fail]`, `--must-fail` for the negative control: the test must report FAIL (a build that fails ends the script
# first). The suite is built to run that test only.
set -eu
cd "$(dirname "$0")/.."
test=netd_out_of_memory_refuses_and_lives
features=$1
export OS_SUITE_ONLY=$test
scripts/user_cargo.sh build
LIBOS_SO="$PWD/target/user/riscv64gc-unknown-riscv-os/debug/libos.so" scripts/user_cargo.sh -C daemons build -p daemons --features "$features"
# (cargo puts an already built feature variant back with its old mtime, which `kernel/build.rs` watches: without this the kernel could keep the
# `netd` of the boot before)
touch target/user/riscv64gc-unknown-riscv-os/debug/netd target/user/riscv64gc-unknown-riscv-os/debug/suite
(cd kernel && cargo build --target-dir ../target/os-netd-oom)
mode=--one
if [ "${2:-}" = "--must-fail" ]; then
    mode=--one-fails
fi
OS_SMP=4 python3 scripts/os_boot_test.py "$mode" "target/os-netd-oom/riscv64gc-unknown-none-elf/debug/kernel" "$test"
