---
id: AC1
kind: slice
title: Authority only through handles: the root job, root resource and debug resource arrive in the startup message; job_root, resource_root, debug_root and the privileged flag go
area: security
horizon: near
complexity: M
change_risk: M
epic: abi-coherence
refs: [AC0, OS-ARCHITECTURE, KERNEL-V1-SPEC, S6-SPEC, OD128, HD4, H5, J3, docs/prompts/abi-coherence.md]
---

**What.** `job_root()`, `resource_root()` and `debug_root()` (`ksys/src/proc.rs`, the `nr::JOB_ROOT`, `RESOURCE_ROOT` and
`DEBUG_ROOT` arms) grant authority by identity: `Process::privileged`, set only by the kernel loader
(`kernel/src/user/loader.rs`). `resource_root` and `debug_root` also mint a **new** object on every call (the suite calls
`resource_root` 34 times). INVARIANTS H5 says no syscall consults identity, and J3 writes the exception in. OS-ARCHITECTURE 9
already says `init` *receives* the root handles.

**Why.** It makes "authority is holding a handle" literally true, and removes three calls before AC2 to AC5 reshape the ABI.

**Proper fix.**
1. **Kernel.**
   - `kernel/src/interactive.rs` already writes `init` an `rt` startup message (roles BootImage and Serial). It adds the root job,
     the root resource and the debug resource: `proto::startup::Role::Job` (10), `Role::Resource` (15) and `Role::Debug` (43), or a new
     `RootJob` role if `Job`'s meaning ("the job the launcher makes jobs under") would mislead. Each is one object made once, with
     the rights `job_root`, `resource_root` and `debug_root` give today.
   - The test harness (`kernel/src/user_tests.rs`, `smp_tests.rs`) sends the same three handles as the first message on the
     bootstrap channel to `suite`, and to every `crash` start whose case needs them (a helper such as
     `user::start_with_roots`), before the helper protocol's 5-byte messages begin.
   - `Process::privileged` and every reference to it go, including the leak report's field in `kernel/src/user/mod.rs`.
2. **Calls.** `JOB_ROOT`, `RESOURCE_ROOT` and `DEBUG_ROOT` leave `abi::syscall` with no stub and no `RETIRED` entry (owner,
   2026-12-03); their numbers are free. The `ksys` arms, `rt::sys` wrappers and `debug::init_privileged` go, and `rt_start` no longer
   calls `debug_root` (a program gets `Role::Debug` from its startup message, as trusted services do now).
3. **The "never reused" rule goes** (owner, 2026-12-03), in place:
   - SYSCALLS.md "ABI": "no number is ever reused" and the `RETIRED` sentence go.
   - `abi/src/lib.rs`: the comments at the `syscalls!` table ("45 was ...", "60 was ...", "35: ... no number is reused") go, and so
     does the test that a retired number is never in `TABLE`.
   - The two existing library stubs (`vmo_create_dma`, `vmo_phys_addr`), their `RETIRED` entries and `RETIRED` itself go
     (owner-approved 2026-12-03), with the suite and `abi-conformance` checks that called them; their numbers are free.
   - If the library can export a function that has no kernel number (as `abi_version` does), the `CLOCK_GET` and `PORT_WAIT`
     numbers leave the table too, and the suite's raw-number control in `the_library_clock_makes_no_kernel_entry` changes to "the
     library has no kernel entry for it".
4. **Users.** `init` (`init/src/bin/init.rs` lines 61, 721-722, 1120, 1195-1196) takes the roots from its environment. `suite`
   (34 `resource_root`, 6 `job_root` and 4 `debug_root` sites) uses one helper that reads the startup message once and
   duplicates on demand. `crash` (5 sites) does the same.
5. **`process_self` stays** (Q4 (a)): self-reference conveys no authority beyond the caller itself. H5 says so.
6. **Docs, in place.**
   - SYSCALLS.md: the three entries and their table rows go. The device-capabilities paragraph says where the root resource comes from.
     The ABI version text is fixed (line 272 says 10, line 1646 says 11) and bumped. The major/minor pair is AC1b, the next PR.
   - INVARIANTS: H5 becomes "no syscall consults identity, a path or ambient state to grant access; `process_self` names the
     caller's own process and grants nothing over anything else". J3 loses the `job_root` clause.
   - `syscall-tests.tsv` regenerated (`scripts/syscall_tests.py --write`); `abi_conformance.rs` updated.
7. **The API design principles** (owner-requested 2026-12-03; this is the earliest ticket, so future agents read them first).
   - **(a)** SYSCALLS.md gets a section "Design principles", near the top after "ABI". Each principle is one short rule (P1 to P9, below)
     with the invariant or check that enforces it and a **status line**: "holds", or "brought into line by ACn". Later tickets
     change their principle's status to "holds" in their own PR, so the reference doc always says what is true.
   - **(b)** KERNEL-V1-SPEC gets an appended, dated amendment to section 3 (the contract) naming the same principles as the end
     state.
   - The principles, as planned (refine the wording, keep the numbers):
     - **P1 The contract is the system library.** Programs call `sys_*` functions and never enter the kernel otherwise; call
       numbers are private. (ABI1, OD128; holds.)
     - **P2 Authority only through handles, never by identity.** No call consults who the caller is, a path or ambient state to
       grant access. `process_self` names only the caller itself. The roots arrive as handles in a startup message. (H5, J3; AC1.)
     - **P3 Rights only shrink, and are generic or per-kind.** Bits 0-15 mean the same for every kind; bits 16-30 mean something
       per kind and are checked only after the kind. (H3; AC2.)
     - **P4 One call shape.** A call is `<object>_<verb>(handle, ...)`: the first argument is the object acted on and the proof of
       authority (for a creating call, the object it is made from or in). The handle checks come in the order BAD_HANDLE,
       WRONG_TYPE, ACCESS_DENIED; every other check's place is stated in the entry. A call does everything it says or changes
       nothing. The calls on no object (`futex_*`, `thread_yield`, `process_exit`, `clock_get`, `abi_version`) are named as the
       exceptions. (`syscall-tests.tsv`, `abi-conformance`, M6, OD161; holds, with AC4's job argument as a stated rule.)
     - **P5 Every creating call names the job it charges** (0: the caller's own), and a job may forbid whole kinds of object to
       itself and below. (J1, J5, the policy row; AC4.)
     - **P6 Records that may grow are versioned** `(ptr, size)` records: shorter is zero-extended, an unknown non-zero tail is
       NOT_SUPPORTED. (AC3's host tests.)
     - **P7 One introspection call.** `object_get_info` with topics per kind, and one rights rule: INSPECT, except HANDLE_BASIC.
       (AC5.)
     - **P8 Bounded work per call.** Every call finishes in bounded work between preemption points or is restartable at defined
       points. RETRY is the one restart status; SHOULD_WAIT means only "would block". (KW1, `check_work_classes`; AC6, AC7.)
     - **P9 One readiness mechanism.** An object's readiness is its signal word, waited on with `object_wait` or a port. The only
       other blocking calls are the futex calls (a memory word, not an object) and `channel_call` (a request and its reply).
       (C3, C3b, PK1; holds.)
     - **P10 Versioned by major.minor; a minor is additive.** A program runs only on the same major and a kernel minor at least the
       one it was built against. It carries the pair in an ELF note, and the loaders refuse a mismatch. (AC1b; status "brought into
       line by AC1b".)
8. **Decision log.** An OD entry: the roots by startup message, and the owner's ABI rule of 2026-12-03 (no stubs, numbers may be reused).

**Acceptance, written first.**
- Suite:
  - `the_kernel_started_process_gets_its_roots_in_its_startup_message`: three handles of kinds job, resource and debug, each with
    the documented rights, and the root job is the root (a child job made under it is visible in its `job_info`).
  - `a_launched_program_holds_no_root`: a program started by the launcher has none, and nothing it can call gives it one.
- `abi-conformance`: the library's `.dynsym` has no `sys_job_root`, `sys_resource_root`, `sys_debug_root`, `sys_vmo_create_dma` or
  `sys_vmo_phys_addr`.
- Host: `ksys/tests/proc_calls.rs` `the_root_handles_are_for_privileged_processes_only` is replaced by a test that the call table
  has no root call and that `Process` carries no privilege.
- The interactive boot (smoke) passes: `init` starts its services with the handed roots.
- **Mutation check, by hand:** drop `Role::Resource` from the kernel's message; the suite test and `init`'s device start fail.
- **Approved spec amendments to append in this PR (owner-approved 2026-12-03), dated, at the end of each spec, never in the body:**
  - KERNEL-V1-SPEC: section 3.1's additive rule ("a function is never removed or changed; a call the kernel no longer provides
    stays as a stub") applies only from the FZ1 freeze. Until then calls change in place with an ABI-version bump, removed
    calls leave no stub, and numbers may be reused.
  - S6-SPEC: section 3's `resource_root()` (lines 38-40) is gone; `init` receives the root resource in its startup message
    from the kernel, as OS-ARCHITECTURE 9 says.
  - The two stubs are gone, with no library function and their numbers free. Amend: the KERNEL-V1-SPEC 2026-11-25 amendment's
    item (line ~604, "kept in the library as stubs that return NOT_SUPPORTED"); IOMMU-SPEC 4.8 (lines ~345-351, "Two functions are
    such stubs", "never reused") and line ~1001; the S6-SPEC 2026-11-25 amendment (line ~199); NET-SPEC line ~790
    ("`vmo_phys_addr` is a stub").
  - KERNEL-V1-SPEC section 3: the API design principles P1 to P10 (item 7 (b)), as the contract's end state.
- The SYSCALLS.md section "Design principles" (item 7 (a)) exists, with each principle's status line.
- KERNEL-V1-SPEC 3.8 ("a debug resource that only the kernel-started process holds") stays true as written; no change.

**Risk.** The boot path of every kernel-started program changes; a missed `crash` case shows up as a red kernel-only boot.
The checkpoint smoke by hand after AC1b covers it (the bisect finds which of the two, if it is red). Invariants: H1, H3, H5, J3, HD4. No lock is added.
