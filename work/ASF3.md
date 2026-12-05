---
id: ASF3
kind: slice
title: "as-scale-2 3: the 64-bit PI lock word; thread ids refuse at 2^62 - 1"
area: kernel
horizon: near
complexity: M
change_risk: H
epic: as-scale-2
refs: [ASF0, OD289, T216, OD270, OD283, OD284, F5, CNT1, KERNEL-V1-SPEC, SCHED-SMP-SPEC]
---

**What.** The amendments of 2026-12-04 (SCHED-SMP-SPEC 4.8 and 8.4; KERNEL-V1-SPEC 3.3): the PI lock word is 64 bits, 8-byte aligned, owner tid
in bits 0-61, `OWNER_DIED` bit 62, `WAITERS` bit 63; a misaligned address answers INVALID_ARGS; NOT_SUPPORTED for a tid that does not fit is
gone (`kcore/src/pifutex.rs` `fits`, SYSCALLS T216). Thread ids refuse at 2^62 - 1 (`thread_spawn` NO_MEMORY), with an `ff=` fast-forward of the
thread-id counter. Plain futex words stay 32 bits; a call that would treat a word as both answers INVALID_ARGS.
- The kernel: `kcore::pifutex`, the PI paths in `kernel/src/user/waits.rs` and `ksys` (the shared-PI owner lookup of OD270 / OD283, owner death
  F5, the fence's lend of OD284 if it touches the word), the futex key (an 8-byte word at its address).
- The ABI (OD255; bump the ABI version once): `abi/`, `rt::sys`, `abi_conformance.rs`, `syscall-tests.tsv`, SYSCALLS.md, INVARIANTS.
- Userspace: `rt`'s and libc's PI mutexes (layout and the compare-and-swap width), and every suite test that builds a PI word.
- The `idle_processes` row of the cost-growth harness drops the `shared_pi` guard #808 added (every tid fits now).

**Acceptance, written first.**
- `kcore` host tests: the word codec at tids near 2^62 - 1; `pifutex_model` with 64-bit words; the tid counter refuses at 2^62 - 1.
- The suite: a PI lock and unlock in the `ff=tid` boot (tids above 2^32), which answers NOT_SUPPORTED today; a misaligned PI word answers
  INVALID_ARGS; `shared_pi_owner_death` and the existing PI rows stay green.
- The `ff=` boot of `os-ktest-small` passes the cost-growth row with `shared_pi` unguarded.

**Review.** Fable. **PR.** One PR into `epic/as-scale-2`.
