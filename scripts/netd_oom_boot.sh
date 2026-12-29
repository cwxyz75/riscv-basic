#!/bin/sh
# FA13 (D20): one boot of `netd_out_of_memory_refuses_and_lives` against a `netd` built with FEATURES (of the daemons package):
# `netd_oom_boot.sh FEATURES [--no-run]`, `--no-run` for the build alone (what `neg_control.sh` asks first). The suite is built to run that test only.
set -eu
cd "$(dirname "$0")/.."
test=netd_out_of_memory_refuses_and_lives
features=$1
export OS_SUITE_ONLY=$test
scripts/user_cargo.sh build
scripts/user_cargo.sh -C daemons build -p daemons --features "$features"
(cd kernel && cargo build --target-dir ../target/os-netd-oom)
if [ "${2:-}" = "--no-run" ]; then
    exit 0
fi
OS_SMP=4 python3 scripts/os_boot_test.py --one "target/os-netd-oom/riscv64gc-unknown-none-elf/debug/kernel" "$test"
