---
id: AC2
kind: slice
title: Rights: a generic range (bits 0-15) and a per-kind range (bits 16-30), typed per-kind constants, and MANAGE split on processes (T5, OD159)
area: security
horizon: near
complexity: H
change_risk: M
epic: abi-coherence
blocked_by: [AC1]
refs: [AC0, OD159, T263, H3, OS-ARCHITECTURE, KERNEL-V1-SPEC, S4-SPEC, SCHED-SMP-SPEC, IOMMU-SPEC, S6-SPEC, docs/prompts/abi-coherence.md]
---

**What.** Rights are one flat 32-bit space (`abi::rights::Rights`, `ALL = 0x7_ffff`), and each kind-specific right takes a global
bit. EXECUTE 4, MAP 5, KILL 10, SET_LIMITS 11, DMA 12, COMMIT 13, IO_MAP 14, IO_UNMAP 15, IO_GRANT 16, IO_DESTROY 17 and RESIZE 18 each
mean something for one or two kinds only. Separately, process `MANAGE` covers map, start, threads and the exception
channel. OD159 decided to split it (T5, held in T263 until now).

**Why.** Following NT: a generic range shared by every kind, and a per-kind range whose bits mean different things per kind. New
per-kind rights then cost no global bits, and a check cannot test a right of the wrong kind.

**Proper fix (Q5 (a), owner 2026-12-03).**
1. **Layout.**
   - Bits 0-15 are **generic**, keeping today's numbers: DUPLICATE 0, TRANSFER 1, READ 2, WRITE 3, SIGNAL 6, WAIT 7, MANAGE 8,
     INSPECT 9. Bits 4, 5 and 10 to 15 become free generic bits.
   - Bits 16-30 are **per kind**: a bit's meaning is given by the object's kind, and two kinds may use the same bit.
     - VMO: EXECUTE, MAP, RESIZE, COMMIT, DMA.
     - Process: START, MAP_INTO, THREADS, KILL, SUSPEND, EXCEPTION, and CLONE_FROM for the source of `process_clone_region` and
       `process_clone_handles` (or the narrowest right the engineer finds fits; say which in the OD).
     - Job: KILL, SET_LIMITS.
     - Device domain: IO_MAP, IO_UNMAP, IO_GRANT, IO_DESTROY.
   - Bit 31 stays `SAME`.
   - **MANAGE is no longer a process right**: every call that wanted MANAGE on a process takes its new right. MANAGE stays the generic
     control right for the kinds with one (thread, job, port, pager, interrupt, resource, exception).
2. **Code.**
   - Per-kind constants become typed (`VmoRights::COMMIT`, `ProcessRights::THREADS`, ...), and the kernel's lookup takes the
     kind and the right together (`resolve(handle, Kind::Vmo, VmoRights::COMMIT)` or the existing equivalent). A per-kind right is
     then tested only after the kind check and cannot be tested against the wrong kind (WRONG_TYPE still comes before ACCESS_DENIED).
   - `Rights::is_valid` becomes per kind (generic mask | kind mask). `handle_duplicate` and `handle_replace` keep the H3 subset
     check unchanged: a source holds only bits valid for its kind, so any other bit is a widening (ACCESS_DENIED). `SAME`
     is unchanged.
3. **INSPECT** joins the default rights of every kind that AC5's `object_get_info` gives a topic: VMO (a file server's `GetVmo`
   handle may keep or drop it, as the server chooses), process, thread and job (which have it already), and channel, socket,
   event and port if AC5 gives them a topic. Decide this with AC5's topic list in mind, and state it in SYSCALLS.
4. **Users.** `abi`, `kcore` (the handle checks), `ksys`, `kernel`, `rt`, libc (`libc/src/spawn.rs`, `fd.rs`, `compat.rs`) and the
   servers that narrow rights (`init/src/bin/fsd.rs`, `memfsd.rs`, `devmgr.rs`, `memd.rs`, `netsup.rs`, `init.rs`, `sh.rs`, `rt/src/spawn.rs`,
   `rt/src/launch.rs`). They all use symbolic constants; check the suite and the `ksys` tests for numeric literals.
5. **Docs, in place.** SYSCALLS "Rights" becomes two tables (generic; per kind), and every entry's "Rights:" line names its
   right. INVARIANTS H3 adds that a per-kind right is checked only after its kind (and how that is checked). `syscall-tests.tsv`
   regenerated, `abi_conformance.rs` updated, ABI version bumped. T263's T5 part is struck with a dated note (done in the plan PR;
   check it).
6. **Decision log.** An OD entry: the layout, the process rights and which call takes each, and the INSPECT defaults.

**Acceptance, written first.**
- Host:
  - `kcore/tests/rights_kinds.rs`: every kind's default set is within generic | its mask; a random model of duplicate,
    replace and transfer across every kind never produces a right the source lacked (H3); a bit of another kind is refused.
  - `ksys/tests/rights_table.rs`: for every call, the right it needs, and a handle holding every other right of that kind
    gets ACCESS_DENIED. The table is written from SYSCALLS, not from the code.
- Suite: `rights_are_generic_or_of_the_kind`. A VMO handle duplicated with a process-kind bit is ACCESS_DENIED. A process handle
  with START only can start but not spawn threads, map or suspend, and the same for each process right.
- `abi-conformance` and `syscall-tests.tsv` cover every new ACCESS_DENIED row.
- **Mutation check, by hand:** make one per-kind check test the wrong bit; `rights_table` fails.
- **Approved spec amendments to append in this PR (owner-approved 2026-12-03), dated, at the end of each spec:** the process
  MANAGE split (T5, OD159) in every process-MANAGE reference, with the `process_self` wording:
  - KERNEL-V1-SPEC 3.5 (`process_clone_region`: "MANAGE on both"), 3.6 (`process_exception_channel`), and the 2026-12-01 amendment's
    `process_clone_handles` row ("MANAGE on both processes");
  - SCHED-SMP-SPEC `thread_spawn` ("Rights: MANAGE on `process`", around lines 1292-1293) and the table at line ~895;
  - IOMMU-SPEC and S6-SPEC wherever they name MANAGE on a process (thread, interrupt, resource and job MANAGE are unchanged);
  - S4-SPEC line 39 (the KILL and MANAGE text, and "`process_self` handles do not" have KILL).

**Spec text not yet approved (do not edit; the manager asks the owner).**
- S4-SPEC line ~134 ("`MANAGE`, so the caller cannot map into or add threads to the child") names process MANAGE too. The
  approval names line 39 only.
- OS-ARCHITECTURE 9 ("start, kill, and read/write memory are separate rights") already matches the split, so no change is needed.

**Risk.** It renumbers what every program uses; a missed literal shows up as an ACCESS_DENIED at run time, which is why this PR gets a checkpoint smoke by hand
after it merges. Invariants: H1, H3, H5, J3.
