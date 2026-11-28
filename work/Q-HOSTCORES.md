---
id: Q-HOSTCORES
kind: decision
title: Boots with more harts than the host has cores: change the runs, or the big lock
area: testing
horizon: near
epic: stability
refs: [T266, T212, OD95, STAB0]
---

**The question.** The owner's checkpoint of 2026-11-28 ran the eight-hart release-checked boot and the chaos pieces on hosted runners
(four cores) for the first time. Both stalled. The cause is in T266 ("Fixer (2026-11-28)"): with more harts than host cores, each
hand-over of the big lock waits until the host runs the hart whose turn it is, so lock-heavy tests run up to a thousand times slower.
The most likely mechanism is waiter preemption of the FIFO ticket lock (OD95). PR 625 bounded the exclusion test and made
`smp_churn_stress` report its progress. Even so, an eight-hart kernel-only boot on a four-core runner takes many minutes, and its
timing tests fail. Which way should it go?

1. **Change the runs.**
   - Run eight-hart boots only on runners with eight cores or more (a larger runner, or the owner's own machine).
   - Run the chaos pieces one boot at a time, or with no more harts in flight than the runner has cores (today: three boots of two,
     four and eight harts at once on four cores).
   - Optionally, the harness refuses or skips a boot with more harts than cores, instead of only noting it on failure.
2. **Change the lock.** A big lock that tolerates a waiter the host is not running: spin for a while, then wait for an interrupt and
   be woken by the release, as paravirtual spinlocks do. Or a test-and-set fallback, as Linux uses as a guest without them. This
   changes OD95's ticket lock and SCHED-SMP-SPEC, and it costs an IPI on a contended release.
3. **Both.**

**What would settle option 2 first.** Measure the exclusion test with a test-and-set lock beside the ticket lock, under the same host
load: sixteen CPU hogs on the laptop, eight harts. That shows whether the FIFO order is what multiplies the cost.

## Answer (2026-11-28)

The owner, in chat: "I think we just change the tests for now to not use more harts than cores." Option 1 only; the lock does not
change (OD95 and SCHED-SMP-SPEC stand). Recorded as **OD183**. What was built:

- **The rule in the harness** (`scripts/host_cores.py`): a boot whose harts, added to those of every `qemu-system-riscv64` already
  running on the machine, would exceed the host's cores is refused before its QEMU starts, with exit status 3 and a message naming
  the rule, the harts asked for, the boots in flight (pid and harts) and the cores. The count, the decision and the exec are under one
  machine-wide lock, so two boots that start at once cannot both miss the other. Every OS-track boot passes it:
  `os_boot_test.py` (and `chaos.py`, `os_repeat.py`, `entropy_boot_test.py` through it), `s4a_serial_test.py` and the serial tests
  built on it, `kaslr_check.py`, `bench_release.py`, `make os-run` and `make os-release-run` (only what runs no hart does not: `entropy_boot_test.py`'s
  `dumpdtb` and the `-machine none` slirp of the network probes and the lossy relay). `OS_ALLOW_OVERCOMMIT=1` overrides it for an experiment; the run then says, at the
  boot's start and at its end, that it is overcommitted and its timing results are not evidence.
- **The runs that broke it**: `chaos.py` packs its boots so the harts in flight never exceed the cores, and leaves out the eight-hart
  boots on a host with fewer than eight cores (saying so first and last; an explicit `--smp 8` there is refused).
  `os-boot-test-checked` runs its eight-hart kernel-only boot at `min(8, cores)`: four on a hosted runner, eight on the owner's laptop,
  and says so. Every other target boots at four harts or fewer, one boot at a time.
- **The self-test**: `host_cores.py --self-test`, in the docs check and the feature gate.

The eight-hart runs are now the owner's machine's (or a runner with eight cores or more). Not marked done here: the manager closes it.
