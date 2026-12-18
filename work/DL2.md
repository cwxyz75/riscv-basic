---
id: DL2
kind: slice
title: "Toolchain: user space on a pinned nightly with our own Rust target (PIC, dynamic linking) and build-std, the root toolchain pinned to stable; a real RELRO layout with packed relocations and -z now; -z text replaces -znotext; kcore::elf accepts RELR and RELRO and allows relocations only in writable or RELRO segments"
area: platform
horizon: long
complexity: M
change_risk: M
epic: dynlink-base
blocked_by: []
refs: [DL0, OD423, OD405, T187, HD2, AC1b, KERNEL-V1-SPEC]
---

## Today (research of 2026-12-17)

**Toolchains:**
- `rust-toolchain.toml` says `channel = "stable"`, unpinned (T187 flags it).
- Miri runs on an unpinned `nightly` (`Makefile:639-675`, `soak.yml:108-129`).

**Build configuration:**
- `init/.cargo/config.toml` targets `riscv64gc-unknown-none-elf` with `-C relocation-model=pic` and the extension list (`+zba,+zbb,+zbs,+zicond,+zcb,+zicbom,+zicboz,+zihintpause,+zkt,+zimop,+zcmop,+zawrs`). V, Zvbb and Zfa are left out because stable calls them unstable (OD405).
- The prebuilt `core`/`alloc` for that target are `relocation-model: static`.

**Linking:**
- `init/build.rs:457-472` links every program with `-T link-pie.ld -pie -znotext --no-dynamic-linker --no-relax --strip-all`.
- `link-pie.ld` folds `.data.rel.ro` into `.rodata` (:31), puts `.rela.dyn` in the read-only segment (:34), and **discards `.dynsym .dynstr .hash .gnu.hash .interp`** (:47).
- rust-lld is LLD 23.1.5. It accepts `-z relro`, `-z now` and `-z pack-relative-relocs`, but an explicit `PHDRS` block suppresses the headers it doesn't list (including PT_GNU_RELRO).

**Hard-coded target names:**
- `kernel/build.rs:52` reads user binaries from `target/riscv64gc-unknown-none-elf/<profile>`;
- `scripts/check_ecall.py:63`;
- `scripts/ci_deny_warnings.sh:14`;
- the Makefile's `KERNEL_TARGET` is reused for user output paths (`check_pie`, :748).

**`kcore::elf`** (`kcore/src/elf.rs`):
- refuses `PT_INTERP` (:331), `DT_NEEDED` and DT_RELR;
- ignores PT_GNU_RELRO and PT_TLS;
- accepts `R_RISCV_RELATIVE` targeting **any** segment's file bytes (:526-534; KERNEL-V1-SPEC HD2);
- tolerates `DT_TEXTREL`.

**Who else builds what:**
- libsys.so is built by the kernel's stable rustc (`libsys/src/build.rs:83-122`).
- CI jobs each install toolchains from rust-toolchain.toml and have a 10-minute budget.

## The change

1. **Pin the toolchains.**
   - Root `rust-toolchain.toml` becomes `channel = "1.100.1"` for the kernel, home kernel and host. That closes T187's point.
   - Add `init/rust-toolchain.toml` (rustup uses the nearest file, and the Makefile always works from `cd init`) pinning `nightly-YYYY-MM-DD` with `rust-src`, `clippy`, `rustfmt` and `llvm-tools`.
   - Point Miri at the same pin.
   - A pin bump is a deliberate PR of its own.
2. **Our target**, `targets/riscv64gc-unknown-<os>.json`:
   - Start from the pinned nightly's built-in `riscv64gc-unknown-none-elf` spec. **Re-print `data-layout`** from that nightly (`rustc +<pin> -Z unstable-options --print target-spec-json`), as it tracks LLVM.
   - Set `os`, `features` (the base set, today's extension list, and `+v,+zvbb,+zfa`, which nightly allows: that clears OD405's gap), `relocation-model: "pic"`, `position-independent-executables: true`, `static-position-independent-executables: true`, `dynamic-linking: true`, `relro-level: "full"`, `has-thread-local: true`, `crt-static-respected: true`, `panic-strategy: "abort"`, `linker-flavor: "gnu-lld"`, `linker: "rust-lld"`.
   - `pre-link-args`: `-z pack-relative-relocs --no-relax`. gp is never set, so relaxation stays off.
   - No `target-family: unix` yet: no std port in this epic.
3. **build-std.** `init/.cargo/config.toml` gets `[unstable] build-std = ["core","alloc","compiler_builtins"]`, `build-std-features = ["compiler-builtins-mem"]`, and `build.target` pointing at the JSON. The rustflags the spec now carries come out of it.
   - Add `[profile.*.package.core|alloc|compiler_builtins]` with `opt-level = 2, debug = 0`. A dev-profile `core` at opt 0 with debug info would threaten the launcher's 4 MiB image limit.
   - User space gets **its own target dir** (`target/user`), so stable and nightly don't thrash the host's build-script outputs.
   - CI runs Cargo with `--locked`, so nightly cargo never rewrites `Cargo.lock` into a format stable can't read.
4. **Layout.**
   - Drop `link-pie.ld` for programs and use lld's default layout with `-z relro -z now -z pack-relative-relocs`. lld emits PT_GNU_RELRO, splits the RW segment into a RELRO part and a plain part, and pads the RELRO end to a page.
   - Keep `.dynsym` and `.dynstr`; the loader of DL1 needs them.
   - **Replace `-znotext` with `-z text`.** The link then **fails** if anything would relocate read-only memory: a free, permanent check.
   - The ABI note (AC1b) must still be alone in its PT_NOTE. lld gathers `.note*` sections into PT_NOTE, and `abi_note_source` tolerates other well-formed notes. Check that a build-id or other note doesn't break the "exactly one ABI note" rule.
5. **`kcore::elf`.**
   - Accept `DT_RELR`, `DT_RELRSZ` and `DT_RELRENT`, decoding RELR into the same sorted relocation list.
   - Record PT_GNU_RELRO's range.
   - **Allow `R_RISCV_RELATIVE` only in writable segments or the RELRO range**, and refuse `DT_TEXTREL`. This tightens HD2 (spec amendment, see DL0).
   - Keep `PT_INTERP` refused here. DL1's loader parses dynamic programs itself, and the kernel only ever starts static PIEs (`init`, `libos.so`).
6. **Paths and scripts.** Add a Makefile `USER_TARGET`, and update `kernel/build.rs:52`, `check_ecall.py`, `ci_deny_warnings.sh` (the new triple) and `check_pie.py`.
7. **CI.**
   - Install the pinned nightly with `rust-src` in each job that builds user space, and give rust-cache a key per toolchain.
   - If cold `build-std` pushes jobs past their 10-minute budget, build user space once in one job and share the artifact with the boot jobs.

## Acceptance

- The whole system builds. The feature gate builds `daemons/` (FA2) and `init/` with the new target. The kernel builds on pinned stable.
- Every user program links with `-z text` (no read-only relocations) and has a PT_GNU_RELRO. `scripts/check_pie.py` gains both checks.
- Measured and recorded in the PR: `.rela.dyn` versus `.relr.dyn` size for a few programs, and image sizes before and after against the 4 MiB limit.
- **Host:** `kcore/tests/elf*.rs`.
  - Accept a RELR image and decode it to the same relocations as the RELA form.
  - Refuse a relocation in a read-only non-RELRO segment, and refuse `DT_TEXTREL`.
  - Mutation check: allow any segment again, and see the test fail.
- **CI:** the epic gate's boots run everything, as before.
