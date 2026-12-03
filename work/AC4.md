---
id: AC4
kind: slice
title: Every call that creates an object names the job it charges (0 = the caller's own), and jobs get creation policies (a DENY mask per kind, monotone down the tree)
area: kernel
horizon: near
complexity: H
change_risk: M
epic: abi-coherence
blocked_by: [AC3]
refs: [AC0, OS-ARCHITECTURE, OD162, J1, J3, J5, T263, docs/prompts/abi-coherence.md]
---

**What.** `vmo_create`, `vmo_create_child`, `vmo_create_dma_in`, `process_create` and `iodomain_create` take a `job` argument
(0: the caller's own). Every other call that creates an object charges the caller's job with no say. Those calls are
`channel_create`, `event_create`, `port_create`, `socket_create`, `pager_create`, `interrupt_create`, `memory_pressure_create`,
`resource_swap`, `vmo_create_physical` and `resource_dtb` (look for any other that reaches `ipc::Quota` with the caller's
job). A job also cannot forbid its descendants a whole kind of object: only quantity limits exist.

**Why.** One rule for every create call. A launcher can bill a child's channels and events to the child's job. A sandbox can be
told "no processes" or "no device domains" without counting.

**Proper fix (Q2 (a), Q3 (a), owner 2026-12-03).**
1. **Uniform charging.**
   - Every call that creates an object takes a `job` argument (a job handle with MANAGE, or 0 for the caller's own job), in
     the same position rule for every call: the last argument, unless the call's established order says otherwise (record the
     rule in SYSCALLS "ABI").
   - BAD_HANDLE, WRONG_TYPE and ACCESS_DENIED come from `job` as they do for `vmo_create`.
   - `thread_spawn` keeps charging the target process's job (the object's container), and `job_create` its parent.
   - The exception channels and `iodomain_grant_vector`'s interrupt are charged to the object they belong to, as now. Say so in their entries.
2. **Creation policies.**
   - The limits record (AC3) gains a `deny` word: one bit per kind that can be created. The kinds are process, job, thread, VMO
     (including children and pager VMOs), channel, socket, event, port, pager, interrupt, device domain and pressure object;
     the set is final in this PR, bits listed in `abi`.
   - A job's effective mask is its own OR every ancestor's. `job_create` may set bits; `job_set_limits` may add bits and never
     clear one (a cleared bit is ACCESS_DENIED, a widening, like rights).
   - A create call whose charged job (or, for `thread_spawn`, the process's job) has the kind denied is **ACCESS_DENIED** with
     nothing charged or made. It is checked at the same place as the quota charge (`ipc::Quota` / `kcore::job`), before any
     allocation.
   - DENY only: no exception or kill action (Zircon's other actions are not built).
   - The policy is reported by AC5's JOB topic.
3. **Users.** `rt::sys` wrappers pass 0, so most programs do not change. libc's raw calls, the servers that make objects for a
   child (the launcher, `devmgr`, `init`) and the suite and `ksys` tests change. Where a launcher builds a child's bootstrap channel,
   bill the child's job if the code makes that natural; it is not required.
4. **Docs, in place.** SYSCALLS: every create entry's signature and errors; the jobs section gets "Creation policies".
   INVARIANTS: J1 or J5 gains "an object is charged to the job its call named"; a new J-row says "a denied kind is never made
   in the job or below it; the mask only grows". `syscall-tests.tsv` regenerated, `abi_conformance.rs` updated, ABI version bumped.
5. **Decision log.** An OD entry: the argument position rule, the policy bits, and the error.

**Acceptance, written first.**
- Host:
  - `kcore/tests/job_policy.rs`, a random model: the effective mask is the union along the ancestors, `job_set_limits` never
    clears a bit, and a denied create charges nothing and makes nothing (J1, J5 hold).
  - `ksys/tests/create_calls.rs`, a table over **every** creating call: `job` = 0, the caller's own job handle, another job with MANAGE
    (that job is charged, the caller is not), without MANAGE (ACCESS_DENIED), of another kind (WRONG_TYPE), a stale value
    (BAD_HANDLE), and a denied kind (ACCESS_DENIED, nothing charged).
- Suite:
  - `every_creating_call_names_its_payer`: each call's object count moves on the named job, read with `job_info` (or AC5's
    topic once it lands);
  - `a_job_policy_denies_a_kind_to_the_job_and_below`: a grandchild job inherits the denial, and a clear is refused.
- **Mutation check, by hand:** drop the ancestor union; the model fails.
- **Approved spec amendment to append in this PR (owner-approved 2026-12-03), dated, at the end:** OS-ARCHITECTURE 5.1. Objects
  are charged to the job the creating call names (0: the caller's own), not always to the caller's job. A job's creation-policy
  mask can deny whole kinds of object to the job and every job below it.

**Spec text not yet approved (do not edit; the manager asks the owner before this PR, or the PR stops that part).**
- KERNEL-V1-SPEC 3.5 (the `pager_create() -> pager, channel` row) and 4.4 (line ~303, "`pager_create()` returns ...").
- S6-SPEC 3 (`interrupt_create(resource, irq) -> handle`, line ~63) and lines ~57 and ~193 ("charged to the *caller's job*").
- None of these is a contradiction in meaning: they name the old signatures and the caller's job. They need dated amendments
  saying "and a `job` argument, as every creating call".

**Risk.** It touches every create path's charge, which is why it gets the Fable review and a checkpoint smoke by hand after it merges. Invariants: J1, J3
(a job is named by a handle the caller holds; 0 means only its own), J5, H5.
