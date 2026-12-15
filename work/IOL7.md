---
id: IOL7
kind: slice
title: "memfsd's ceilings are tmpfs's: half of RAM, no node count of its own"
area: fs
horizon: long
complexity: M
change_risk: M
epic: io-limits
blocked_by: [KLIM9, LLIM1, QDEF1, IOL2]
refs: [IOL0, OD406, OD410, S4-SPEC, OD191, OD197, T294, OD394]
---

## Today

- `memfs/src/lib.rs:151-158` `Limits::default`: `max_nodes` 8192, `max_bytes` 8 MiB, `max_file` 4 MiB, `max_meta` 2 MiB. memfsd uses it.
- `memfs/src/lib.rs:205-207,396-398` `OWNER_SPARE` 1024: the owner table's capacity is `max_nodes + OWNER_SPARE`.
- memfsd's file data is in 16 KiB chunks in its heap (S4-SPEC 7, l.205: "16 MiB cap"); its heap's ceiling is LLIM1's (libc-limits) and its
  job's limits are QDEF1's (quota-defaults: no limits of its own), and its pool's `file_bytes` (`init/src/bin/memfsd.rs:26-33`, 8 MiB) is
  QDEF1's too. **This ticket owns `memfs::Limits` as memfsd sets them, and the owner table**; QDEF1 owns memfsd's job and pool.

## Solution

1. Linux's tmpfs defaults: `size` is half of RAM, `nr_inodes` half of RAM's pages. Add `memfs::Limits::for_ram(ram_pages: u64) -> Limits`:
   `max_bytes` = `max_file` = `ram_pages * 4096 / 2`, `max_nodes` = `ram_pages / 2`, `max_meta` = `ram_pages * 4096 / 2` (names and overhead
   are memory of the same heap; the heap and the job refuse first if the data has used it). `Limits::default()` stays for host tests.
2. memfsd at start reads the machine's RAM pages from KLIM9's MACHINE topic (`rt::sys::machine()`'s `MachineInfo::ram_pages`, KLIM9 section 4) and uses
   `Limits::for_ram`.
3. **The owner table grows**: it is indexed by owner id; make it a `Vec` that grows on `owner_open` (a growth the heap refuses is `NoMemory`, step 4; `Quota`
   stays only for the `Limits` figures) and delete `OWNER_SPARE` and `owner_cap`. A living owner is still bounded by connections (OD198), which the
   accounts bound.
4. **A heap refusal is `NO_MEMORY`, not `Quota`** (OD409 (7), SV1). File data already grows with `try_reserve_exact`
   (`memfs/src/store.rs:69,99-107,260`), but `memfs/src/lib.rs:289` maps `StoreError::NoMemory` to `Error::Quota`. Add
   `memfs::Error::NoMemory`, map `StoreError::NoMemory` to it, and have memfsd (`init/src/bin/memfsd.rs`'s status mapping beside `:186`)
   answer the kernel's `NO_MEMORY` status for it (the C library gives `ENOMEM`); doofs, which re-exports memfs's `Error`, answers the same
   if it ever meets it. `Quota` (and `NoSpace` on a volume) stay for the `Limits` figures alone. LLIM1 makes the heap's growth fallible,
   so nothing new aborts. When OD394 moves memfsd's data into VMOs,
   the same ceilings apply to those pages.

## Acceptance check (written first)

- Host (run once): `memfs/tests/model.rs`: `Limits::for_ram(262_144)` (1 GiB) gives 512 MiB, 512 MiB per file and 131,072 nodes; a memfs
  with `max_nodes` 100 opens 2000 owners (accounts) without a refusal; a `Store` whose allocation fails answers `Error::NoMemory`, not `Quota`. Fails today (no function; the owner table is capped at 1124).
- Suite on the default test machine (256 MiB, `OS_RAM` in `scripts/os_boot_test.py:1505`; `/tmp` may then hold 128 MiB and 32,768 nodes):
  a 32 MiB file is written to `/tmp` and read back, and 20,000 empty files are made in `/tmp` and removed. Fails today: `Quota` at 4 MiB of file and at 8192 nodes.

## Tests and docs in the same PR

The suite's memfsd quota tests that pin 8192 nodes or 8 MiB (`grep -n "8192\|8 \* 1024 \* 1024" init/src/bin/suite.rs` near the
`memfsd_` tests: they start memfsd with explicit `Limits` or move to the new figures); `docs/reference/TEST-TOOLS.md` for the suite test.
S4-SPEC 7 is amended by OD410.

## Review and gates

Default review. No lock census. 150-300 lines.
