---
id: FA3
kind: slice
title: "kcore leaves the daemons' closure: usync, ring, elf, fdt and iommutree move to alloc-free crates that the kernel and user space share"
area: kernel
horizon: long
complexity: M
change_risk: M
epic: falloc-core
blocked_by: [FA1]
refs: [FA0, FA1, OD422]
---

## Today (research of 2026-12-17)

- `rt` depends on kcore with no feature gate (`rt/Cargo.toml`), to get `kcore::usync`. `netring` depends on kcore for `kcore::ring`
  (`netring/src/lib.rs:76-77`).
- kcore declares `extern crate alloc` (`kcore/src/lib.rs:25`) and is 81,000 lines of kernel logic. It is in every daemon's closure only
  for a few modules:
  - `usync` (rt's locks): uses no alloc;
  - `ring`: uses no alloc;
  - `elf` (used by `rt/src/spawn.rs:11`): pulls in `chunkvec`, `frame` and `pagetable`;
  - `fdt` and `iommutree` (used by `devmgr.rs:491-492` and `:1470`): `fdt::parse` returns `Vec<Node>` (`fdt.rs:648`).

## The change

1. **A new alloc-free crate for the shared pieces**, `kshared` (working name; pick a name in the PR). It is `no_std` and
   `forbid(unsafe_code)` where the code allows. It holds `usync`, `ring`, the parts of `elf` that rt needs (headers and program
   headers, parsed from a slice into fixed arrays), `fdt`, and the parts of `iommutree` that devmgr uses.
   - kcore depends on it and re-exports each module at its old path, so the kernel does not change.
   - rt, netring and the daemons depend on `kshared`, not kcore.
2. **`fdt::parse` stops returning `Vec<Node>`.** It becomes a visitor or cursor over the blob: `Fdt::nodes()` yields nodes borrowed
   from the bytes, and `find(path)` returns one. The kernel's callers keep a `Vec` if they want one, built from the iterator in
   kcore's wrapper.
3. **`elf`.** Split what rt uses (validate, read program headers, find segments, all on a borrowed slice) from what the kernel's loader
   does with frames and page tables, which stays in kcore. If the split shows that rt only needs a few functions, put them in
   `kshared::elf` and have kcore's loader call them.
4. **`iommutree`**: move only what devmgr needs (the parsing of IOMMU topology from the FDT, by the look of `devmgr.rs:1470`), and keep
   the allocating treap in kcore and iommucore.
5. The dependency check (FA2) then shows kcore gone from the daemons' closure. Take kcore off the not-yet list.

## Acceptance

- The kernel builds and kcore's and ksys's tests pass unchanged. The moved modules keep their tests, moved with them.
- `kshared` has no `extern crate alloc`, and the check confirms it.
- `rt`, `netring` and `daemons/` no longer depend on kcore (`Cargo.toml` and `Cargo.lock`).
- devmgr's FDT and IOMMU paths work on the visitor. The epic gate's boot covers device bring-up.
