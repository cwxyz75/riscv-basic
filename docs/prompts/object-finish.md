# The object-finish epic: an addendum for its manager and engineers

Read this **in addition to** `docs/prompts/manager.md` or `docs/prompts/engineer.md`, after them. It applies to the
object-finish epic (`epic/object-finish`, umbrella `work/OBJ0.md`) and to nothing else. Everything in `CLAUDE.md`,
`docs/reference/TESTING.md` and those prompts still holds:
- feature PRs into the epic, squash-merged when the feature gate is green;
- no routine local tests; CI is the check;
- soak and long runs only when the owner asks (OD142);
- no shortcuts or stand-ins, and spec files are the owner's.

Your tickets: `scripts/work.py list --epic object-finish`; read `work/OBJ0.md` first (the order, the review each child gets,
how each is checked), then your child. Do not read the whole `work/` directory.

## Goal

A review of the object model against Linux, NT, Fuchsia, FreeBSD and QNX found the core sound and a short list of what a real OS
has and this kernel lacks. This epic builds it before the freeze (FZ1 waits for it):
1. a timer object, with periodic expiry counts and CPU-time clocks (OF1, OF2);
2. user packets on ports, an O(1) ready list, and a WRITABLE that means "room for a maximum-size message" (OF3);
3. shared futexes: a SHARED flag, requeue, a bitset, shared PI futexes, and the libc half (OF4, OF5);
4. display names, for usability only (OF6);
5. a complete mapping record, and an explicit instruction-cache call (T208);
6. a process's thread set and the scaling check (T310).

## The owner's answers (2026-12-03; OD265 has them in the decision log)

- **Real-OS practice decides, not what is convenient to build.** The owner asked for the recommendations to be reconsidered on that
  basis, and accepted the revised answers. Where a ticket says "the real-OS rule", that is the reason; if you find the real OS does
  something else than the ticket says, stop and say so, do not pick the easier path.
- **Timers are in the kernel**, one-shot and periodic with an exact count, CPU clocks included. REALTIME stays `clockd`'s.
- **Ports take user packets** (`port_queue`) and report ready bindings oldest first in O(1).
- **WRITABLE is the pipe's rule** (room for a maximum-size message); this is a major ABI bump; the services stop polling.
- **Shared futexes are keyed by (VMO, offset)**, never by frame; requeue, bitset and shared PI with owner-died are in; robust
  mutexes are PI futexes in libc.
- **Names are for usability only (the owner's proviso).** They are not to be relied on as a kernel or OS mechanism for any other
  purpose: not to identify, look up, authorise, order, deduplicate or route. It is written in the code (a `DisplayName` type that
  cannot be compared or used as a key, pinned by a `compile_fail` doctest), in INVARIANTS (NM1), in SYSCALLS, and in the spec
  amendment. Review every use of a name against it; a name appearing in a `==`, a map key or a permission check is a defect.
- **The userland signals are deferred** (SIG4). Do not start them; OF1 to OF3 are what they will stand on.

## The rules of this epic

- **The ABI** may change in place until the freeze (OD255): each PR that changes it bumps the ABI version once (a breaking change a
  major, per SYSCALLS "The ABI version is a pair"); a removed call is deleted, no stub. Every ABI PR updates `abi/`, `rt::sys`,
  `abi_conformance.rs`, `syscall-tests.tsv`, SYSCALLS.md and INVARIANTS in the same PR.
- **The spec amendments are approved and in** (OD266, 2026-12-03: KERNEL-V1-SPEC, SCHED-SMP-SPEC, OS-ARCHITECTURE, W-SPEC, SD-SPEC,
  USER-VIEW-SPEC). Read them before your child. If one is wrong, silent or in your way, stop and tell the owner; nothing under
  `docs/specs/` is edited without the owner's permission (CLAUDE.md). Engineers' own choices inside a ticket (names, registers, record
  layouts) go in an OD entry, as in earlier epics.
- **Three design answers (OD266):** code written through one mapping and run through another needs an explicit `process_sync_icache`
  (T208); an ANYWHERE mapping keeps its gap from the main stack only; a channel's WRITABLE reflects the peer's queue only, not its
  job's quota (OF3).
- **Tests (TESTING rule 8):** logic on the host (model tests against a reference, loom or shuttle for concurrency, each watched to fail
  and mutation-checked), syscall behaviour in the suite, only what the machine shows in QEMU. Write the acceptance check first.
  The wake paths, the scheduler hook and the futex table are concurrency code: the model and the loom test come before the kernel code.
- **CI economy (owner, 2026-12-03).** Run as few CI jobs and smokes as the work needs:
  - a feature PR runs the feature gate only (a build, no tests, no QEMU; OD405); do not start a smoke on a feature PR;
  - **one checkpoint smoke by hand**, after OF4 merges into the epic (`gh workflow run ci.yml --ref epic/object-finish`);
  - **no smoke by hand before the epic's pull request into `main`**: that pull request runs the epic gate, and the merge runs it
    again on `main`; a hand-started run right before either is a duplicate;
  - if the epic smoke is red, `make epic-bisect` finds the commit; the fix is a feature branch like any other;
  - soak and long-run tiers: never, unless the owner asks.
- **Review.** The reviewer rule of `engineer.md` stands; OBJ0 names each child's reviewer. OF1 to OF4 and T208 get a fresh-context
  Fable review in their own PR, because they are kernel concurrency or contract changes. If a review finds something, fix it in the
  same PR; do not defer it.
- **Finish the work.** No ambient authority, shortcut or "good enough for now" is left behind. A new work item is written only for
  the three reasons in `CLAUDE.md` (a fundamental spec problem, an intermittent failure after five attempts to reproduce it, a
  question only the owner can answer, which is a `kind: decision` item).
- **Closing.** The manager closes each child with `work.py done` when its acceptance is verified (for anything that needs a boot,
  that is the epic's green gate), updates FZ1's `blocked_by`, and **stops and reports to the owner** before the freeze starts.

## What is left out

One lock for the object domain (T70); a job's CPU clock; `futex_waitv`; REALTIME timers in the kernel; robust futexes for non-PI
mutexes; the userland signals (SIG4). OBJ0 says why for each.
