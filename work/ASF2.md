---
id: ASF2
kind: slice
title: "as-scale-2 2: the kernel-stack window sized at boot; user threads up to RAM / 64 KiB"
area: kernel
horizon: near
complexity: M
change_risk: M
epic: as-scale-2
refs: [ASF0, OD289, OD287, KERNEL-V1-SPEC, SCHED-SMP-SPEC, HD3, CNT1]
---

**What.** The amendments of 2026-12-04 (KERNEL-V1-SPEC 2.5, SCHED-SMP-SPEC 3.6): the kernel-stack window holds one 32 KiB slot for every user
thread the backstop allows (RAM / 64 KiB), sized and placed at boot with the kernel's layout (KASLR places it), its page-table pages made as slots
are first used and kept. Today it is `abi::layout::KSTACK_WINDOW_BASE` / `KSTACK_WINDOW_SIZE` (1 GiB, 32,768 slots, `abi/src/lib.rs:1530`) and
`kernel/src/kstack.rs`, and the thread backstop is capped at 32,768 (OD287 (8), SYSCALLS.md's backstop text).
- The window's base and size become boot-time values; nothing outside the kernel depends on them (check `abi` users, the release-content and
  layout checks, `check_docs.py`).
- The slot allocator's structures grow with the window or are sized at boot; none is a fixed array of 32,768.
- The thread backstop is RAM / 64 KiB; SYSCALLS.md's backstop text and INVARIANTS change in place.
- KASLR's checks (HD3, `scripts/kaslr_check.py`) still pass with a variable-sized window.

**Acceptance, written first.**
- A host test of the window sizing (RAM sizes of 256 MiB, 4 GiB and 64 GiB give RAM / 64 KiB slots and fit the kernel half with the rest of the
  layout).
- A boot that creates more than 32,768 live threads on the real layout (the 4 GiB `os-ktest-big` allows 65,536), which fails today. Measure its
  time first (TESTING "Budgets"); if it does not fit its job's budget, it goes to that boot only, not to a new smoke job, and no test-only
  shrinking of the slot size stands in for it.
- HD3 (`kaslr_check.py`) green in CI.

**Review.** Fable. **PR.** One PR into `epic/as-scale-2`.
