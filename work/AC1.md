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
   - The two existing library stubs (`vmo_create_dma`, `vmo_phys_addr`) and `RETIRED` itself go **only if** the owner approves
     the spec amendments listed below under "Spec text not yet approved". Until then they stay as they are, and this PR says so.
   - If the library can export a function that has no kernel number (as `abi_version` does), the `CLOCK_GET` and `PORT_WAIT`
     numbers leave the table too, and the suite's raw-number control in `the_library_clock_makes_no_kernel_entry` changes to "the
     library has no kernel entry for it".
4. **Users.** `init` (`init/src/bin/init.rs` lines 61, 721-722, 1120, 1195-1196) takes the roots from its environment. `suite`
   (34 `resource_root`, 6 `job_root` and 4 `debug_root` sites) uses one helper that reads the startup message once and
   duplicates on demand. `crash` (5 sites) does the same.
5. **`process_self` stays** (Q4 (a)): self-reference conveys no authority beyond the caller itself. H5 says so.
6. **Docs, in place.**
   - SYSCALLS.md: the three entries and their table rows go. The device-capabilities paragraph says where the root resource comes from.
     The ABI version text is fixed (line 272 says 10, line 1646 says 11) and bumped.
   - INVARIANTS: H5 becomes "no syscall consults identity, a path or ambient state to grant access; `process_self` names the
     caller's own process and grants nothing over anything else". J3 loses the `job_root` clause.
   - `syscall-tests.tsv` regenerated (`scripts/syscall_tests.py --write`); `abi_conformance.rs` updated.
7. **Decision log.** An OD entry: the roots by startup message, and the owner's ABI rule of 2026-12-03 (no stubs, numbers may be reused).

**Acceptance, written first.**
- Suite:
  - `the_kernel_started_process_gets_its_roots_in_its_startup_message`: three handles of kinds job, resource and debug, each with
    the documented rights, and the root job is the root (a child job made under it is visible in its `job_info`).
  - `a_launched_program_holds_no_root`: a program started by the launcher has none, and nothing it can call gives it one.
- `abi-conformance`: the library's `.dynsym` has no `sys_job_root`, `sys_resource_root` or `sys_debug_root`.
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

**Spec text not yet approved (do not edit; the manager asks the owner).**
- Removing the two existing stubs would need amendments to:
  - KERNEL-V1-SPEC, amendment 2026-11-25, item at line ~604 ("kept in the library as stubs that return NOT_SUPPORTED");
  - IOMMU-SPEC 4.8 (lines ~345-351, "Two functions are such stubs", "never reused") and line ~1001;
  - S6-SPEC, amendment 2026-11-25, line ~199;
  - NET-SPEC line ~790 ("`vmo_phys_addr` is a stub").
- KERNEL-V1-SPEC 3.8 ("a debug resource that only the kernel-started process holds") stays true as written. No change is needed.

**Risk.** The boot path of every kernel-started program changes; a missed `crash` case shows up as a red kernel-only boot.
That is why this PR gets a checkpoint smoke by hand after it merges into the epic. Invariants: H1, H3, H5, J3, HD4. No lock is added.
