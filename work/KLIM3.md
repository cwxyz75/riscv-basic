---
id: KLIM3
kind: slice
title: "Widths and directories from RAM: the VMO family tag's split chosen at boot, CPU-clock tags of 22 bits, 2^22 processes, 65,530 regions, object cells sized at boot"
area: kernel
horizon: long
complexity: M
change_risk: M
epic: kernel-limits
blocked_by: []
refs: [KLIM0, OD406, OD407, CNT1, T305, MLK3, T335, PL8, KERNEL-V1-SPEC, HP1]
---

**What.** OD407 (3). Bit widths and fixed directories that cap a count stop doing so below what RAM allows. A remaining figure is
Linux's (2^22 processes, `PID_MAX_LIMIT`; 65,530 regions, `vm.max_map_count`).

## Today

**The VMO family tag (`u32`).**
- 20 bits of index and 12 of generation: `TAG_INDEX_BITS = 20`, `MAX_FAMILIES = 2^20-1` and `TAG_GEN_MAX` (`kcore/src/vmofam.rs:268-272`).
- These constants are also used in:
  - `klock/src/famtab.rs:27,154-161,193-200,329,574`;
  - `FamSlots`, `kcore/src/vmofam.rs:297-385`.
- The kernel's famtab directory is fixed at `TABLE_CHUNK 256 × TABLE_CHUNKS 4096` (`kernel/src/vmofam.rs:91-94`, made at `:326-331`).
- A VMO id is `tag << 32 | gen16 << 16 | index16` (`kcore/src/aspace.rs:1165-1178`).
  - `FAMILY_MAX_VMOS = 0xffff` (`:1544-1545`), refused at `:1884`.
  - The id is internal to the kernel: user code sees koids (`abi/src/lib.rs:876-878`).

**The CPU-clock tag (`u32`).**
- 20 bits of slot and 12 of generation (`kcore/src/cpuclock.rs:108-118`), with `MAX_PROC_CLOCKS = 2^20`.
- `ClockTable::new` clamps to it (`:194-196`).

**The process backstop:** `min(RAM/1 MiB, 1 << 20)`, in:
- `kcore/src/limits.rs:19,47-49`;
- `abi/src/lib.rs:1154` (doc);
- the KERNEL-V1-SPEC 2.5 table.

**Regions.**
- `abi::limits::MAX_REGIONS = 16384` (`abi/src/lib.rs:1175`).
- `AddressSpace.region_limit: u16` and `region_paid: u16` (`kcore/src/aspace.rs:7544, 7559, 7618, 7678, 7737-7750, 8214-8233`).
- Also used at:
  - `ksys/src/proc.rs:3399-3402`;
  - `ksys/src/info.rs:364`;
  - `abi/src/lib.rs:843` (doc);
  - `kcore/src/job.rs:116` (doc).

**Object cells.** `klock/src/objcells.rs:37-41` is `BLOCK 64 × MID 1024 × TOP 1024 = 2^26` live objects, fixed. The objects backstop
(RAM/4096) passes it above 256 GiB.

**Stale text.**
- `abi::limits` still calls `MAX_OBJECTS`, `MAX_USER_THREADS` and `MAX_IPC_BYTES` "a stand-in for per-job quotas (OS-ARCHITECTURE Q9)"
  (`abi/src/lib.rs:1143-1161`). Since PL8 they are only the floors of `Backstops::for_ram`.
- SYSCALLS.md `:1852` calls `MAX_PROC_CLOCKS` "1024"; the code has 2^20.

## The design

### 1. The family tag stays 32 bits; the split is chosen at boot from RAM

There is no ABI change.
- `Famtab::new` and `FamSlots::new` take `index_bits = clamp(ceil_log2(objects_backstop + 1), 20, 26)` and store it. `tag_of` and
  `index_of` read it in place of the constants.
- The generation's maximum is `2^(32 - index_bits) - 1`.
- The kernel's directory has `ceil(2^index_bits / 256)` chunks, sized in `vmofam::init` (`kernel/src/vmofam.rs:326`).
- At 4 GiB this is today's split (20/12); at 256 GiB it is 26/6, so the live ceiling of families follows the objects backstop. The top
  of 26 is the object cells' bound below, after both are sized from the same backstop.
- `kcore::vmofam::MAX_FAMILIES`, `TAG_INDEX_BITS` and `TAG_GEN_MAX` become functions of the table (`Famtab::max_families()`, …).
- The test hook `ff=vmotag:` (`kernel/src/vmofam.rs:333`) still sets the first generation.

Two things this does not change:
- **`FAMILY_MAX_VMOS`** (65,535 VMOs alive at once in one family) stays. It is the low half of an id internal to the kernel, and a
  family's VMOs are bounded by `MAX_FAMILY_DEPTH` and the job's quota. Say so in its doc comment, as an encoding figure.
- **The lifetime.** A boot can make about 2^32 families in all at every size, as today. Widening that is T360, outside this epic
  (OD407 (3)).

### 2. The CPU-clock tag: 22 bits of slot, 10 of generation

- `SLOT_BITS = 22`. A generation that wraps is safe by the module's own rule (`cpuclock.rs:108-112`: a slot is held while any record
  carries its tag).
- `MAX_PROC_CLOCKS = 2^22`. Fix the "1024" in SYSCALLS.md `:1852`.

### 3. The process backstop: at most 2^22

- `min(RAM / 1 MiB, 1 << 22)` at `limits.rs:47`, with its doc comments at `limits.rs:19` and `abi/src/lib.rs:1154`.
- Check that `AsPool::try_new(backstop)` (`ksys/src/state.rs:218`) and `ClockTable::new` stay HP1-sized at 2^22; both are `ChunkVec`s.

### 4. Regions

- `MAX_REGIONS` goes from 16384 to **65,530**.
- `region_limit` and `region_paid` become `u32`. Remove the `u16::try_from(...).unwrap_or(u16::MAX)` at `aspace.rs:7747, 8214, 8223`,
  and check every `as u16` and `u16::` in `kcore/src/aspace.rs` from line 7530 to 9500.
- Regions are already charged (`REGION_RECORD_BYTES`, `kcore/src/job.rs:46`), so the job's kernel bytes refuse first. 65,530 is the
  KW1 bound of the walks over a space's regions.

### 5. Object cells sized at boot

- `objcells::TOP` becomes a top array of `max(1, ceil(objects_backstop / (BLOCK·MID)))` words, made at boot with the store
  (`objcells.rs:119-125`).
- The check `n >= TOP * MID` (`:167`) reads the stored size.

### 6. Documents

- Rewrite the "stand-in for per-job quotas (Q9)" sentences in `abi::limits` as: "the floor of the RAM-derived backstop
  (`kcore::limits::Backstops::for_ram`, KERNEL-V1-SPEC 2.5); a job's quota is what a program meets first".
- Fix SYSCALLS `:1852`.

## Acceptance check (written first)

**Host, `klock/tests/famtab_*`:**
- `index_bits_follow_the_backstop`: a table made for 2^24 objects hands out more than 2^20 live families. Today `max_slots` is clamped
  by `MAX_FAMILIES`.
- Tags round-trip at 20/12 and at 26/6.
- The test of retirement at the generation's maximum runs for both splits.

**Host, `kcore/tests/limits.rs`:**
- `for_ram(8 TiB)` gives 2^22 processes; today it gives 2^20.
- `cpuclock` tags round-trip at slot 2^22-1.

**Host, `kcore/tests/region_ops_model.rs`** (`:411-665`):
- The ceiling tests run to 65,530, and the 65,531st map is TooMany. Today the 16,385th is.
- A space whose job limit is 40,000 answers QUOTA at the 40,001st. Today `u16` truncation clamps the limit to 16,384.

**Host, `klock/tests/objcells_*`:** a store made for 2^27 objects accepts an index above 2^26.

QEMU: nothing new; the existing suite on the default 256 MiB boot and the 2 GiB and 4 GiB boots covers it.

## Tests and documents to update in the same PR

- Tests (they use the constant and follow it):
  - `kcore/tests/region_ops_model.rs`
  - `ksys/tests/shootdown_model.rs:795`
  - `ksys/tests/info_calls.rs:825`
  - `ksys/tests/job_calls.rs:288-381`
  - suite `:23128` and `:50840`
- SYSCALLS.md:
  - "Limits" (`:213`)
  - the JOB topic (`:693`, "at most `MAX_REGIONS`")
  - `timer_set` (`:1852`)
- INVARIANTS: CNT1, the split chosen at boot.

## Review and gates

Default review: encodings and sizes, no lock changes. Lock census: no. May share one PR with KLIM8 and KLIM9. Size: 500-800 lines.
