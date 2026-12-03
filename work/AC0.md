---
id: AC0
kind: slice
title: The abi-coherence epic (umbrella): authority only through handles, generic and per-kind rights, versioned argument records, uniform job charging with creation policies, one introspection call, a stated bound on kernel work per call
area: kernel
horizon: long
complexity: H
change_risk: M
epic: abi-coherence
refs: [KERNEL-V1-SPEC, OS-ARCHITECTURE, OD128, OD159, T263, T310, FZ1, TESTING, docs/prompts/abi-coherence.md]
---

**Purpose.** A design review of the kernel ABI (2026-12-03) found it coherent, but found six places where it drifted
because no rule existed to check it against. This epic makes those rules explicit and makes the code follow them, before the freeze (FZ1 is
`blocked_by` this item, so that the ABI is settled first). The owner's answers to the planning questions (2026-12-03) are
in `docs/prompts/abi-coherence.md`, "The owner's answers"; every engineer reads that addendum with `engineer.md`.

**The ABI rule for this epic (owner, 2026-12-03).** The OS has no users, so there is no reason to preserve the ABI. A call
changes in place, and each PR that changes the ABI bumps the ABI version once. A removed call is deleted: no NOT_SUPPORTED stub,
no `RETIRED` entry. Call numbers may be reused or reclaimed, and the table may be renumbered. KERNEL-V1-SPEC 3.1's additive rule applies only
from the freeze; AC1 appends the owner-approved amendment that says so.

## The children, in order, and why

| # | Item | What | Size (lines of diff) | Review | Blocked by | Why here |
|---|---|---|---|---|---|---|
| 1 | AC1 | Root handles arrive in the startup message; `job_root`, `resource_root`, `debug_root` and the `privileged` flag go; the "numbers are never reused" rule goes | 900-1200 | **Fable**, own PR | none | It makes H5 ("authority is holding a handle") true and removes calls before the others reshape the ABI |
| 1b | AC1b | The ABI version becomes a major/minor pair: an ELF note in every program from one constant, refused by the kernel's loader, `rt::spawn` and `rt_start` when it does not fit; P10 | 700-900 | **Fable**, own PR (untrusted ELF notes); **smoke by hand after** (covers AC1 too) | AC1 | Owner-requested (2026-12-03, "add it to AC1"); a ticket of its own because AC1 with it would be about 2000 lines mixing two unrelated risks; before AC2 so every later ABI PR bumps the pair |
| 2 | AC2 | Rights: bits 0-15 generic, bits 16-30 per kind, typed per-kind constants; MANAGE split on processes (T5, OD159) | 1000-1500 | **Fable**, own PR; **smoke by hand after** | AC1b | AC4 and AC5 need its rights (INSPECT defaults, the job rights) |
| 3 | AC3 | Versioned argument records `(ptr, size)`: `thread_spawn`, `process_start`, `job_create`, `job_set_limits`; the region and I/O limits fold into the limits record | 700-1000 | default (Fable if the copy path changes beyond the new helper) | AC2 | AC4's policy and AC5's output use its convention |
| 4 | AC4 | Every call that creates an object names the job it charges (0: the caller's own); job creation policies (a DENY mask per kind, monotone down the tree) | 900-1300 | **Fable**, own PR; **smoke by hand after** | AC3 | The policy is the limits record's first real growth |
| 5 | AC5 | `object_get_info(handle, topic, buffer, size)`; `object_info`, `vmo_get_size`, `process_info`, `thread_info`, `job_info` and `thread_get_sched` go | 900-1200 | default | AC4 | Its JOB topic reports the policy and the folded limits |
| 6 | AC6 | INVARIANTS KW1 (bounded work per call), the audit as a work class per call, the docs check and the suite check, the status RETRY | 600-900 | **Fable** | AC5 | The audit covers the final ABI |
| 7 | AC7 | The fixes for the violators AC6's audit lists that are too large for AC6 | 300-1000 | **Fable** | AC6 | Fixed in this epic, not deferred |

The chain is linear: every child touches `abi/`, `rt::sys`, `init/src/bin/suite.rs`, `abi_conformance.rs`, `syscall-tests.tsv`
and SYSCALLS.md, so running them one after another avoids repeated conflicts. Each ABI PR bumps the version once. From AC1b on it is a
major/minor pair, and before the freeze every breaking PR bumps the major.

## How each is checked (TESTING rule 8)

| Item | Host (logic) | Suite (syscall behaviour) | QEMU only for the machine |
|---|---|---|---|
| AC1 | `ksys` tests: no dispatch arm for the removed calls; `Process` has no privilege | the kernel-started process holds the three roots from its startup message, with the documented kinds and rights; a launched program holds none; `abi-conformance`: the library exports none of the three names | the interactive boot (smoke) proves `init` starts with them |
| AC1b | `abi` predicate (every boundary, mutation-checked); `kcore/tests/elf_note.rs` (malformed notes, fuzz) | `programs_are_refused_unless_their_abi_fits` (patched `hello` copies: major off, minor too high, no note; the unpatched one runs) | `a_program_built_for_another_abi_is_not_started` in the existing kernel-only boot |
| AC2 | `kcore/tests/rights_kinds.rs` (per-kind default sets, the H3 subset model across kinds); `ksys/tests/rights_table.rs` (every call needs exactly its right) | `rights_are_generic_or_of_the_kind`; the process split (a handle with START but no THREADS, and so on) | none |
| AC3 | `kcore/tests/usercopy_versioned.rs` (every size and tail case, nothing changes on an error) | `versioned_records_*` for each converted call | none |
| AC4 | `kcore/tests/job_policy.rs` (model: monotone, inherited, a denied create charges nothing); `ksys/tests/create_calls.rs` (every create call: 0, own job, other job with and without MANAGE, wrong type) | `every_creating_call_names_its_payer`, `a_job_policy_denies_a_kind_to_the_job_and_below` | none |
| AC5 | `ksys/tests/info_calls.rs` (per topic: rights, WRONG_TYPE, unknown topic, prefix output, bad pointer) | `object_get_info_topics`; the old per-call tests move to it | none |
| AC6 | `check_docs.py` `check_work_classes` and its self-test | one test per sliced work class: the window count of a large call (a new `debug_stat` selector), mutation-checked by removing a window | none new (the latency-trace soak stays the owner's) |
| AC7 | as AC6 lists for each fix | as AC6 lists | none |

## What "done" means for the epic

1. Every child is merged into `epic/abi-coherence`, its acceptance is met, and each has had the review its row names. The checkpoint smokes after
   AC1b, AC2 and AC4 are green, and the closing smoke is green (the kernel-only boots at one, two and four harts, the release
   build, both suite shards at four harts, the instruction counts).
2. `SYSCALLS.md`, `INVARIANTS.md` (H3, H5, J3, the new KW1), `syscall-tests.tsv` and `abi-conformance` describe what was
   built. Each ABI change has its OD entry, and each owner-approved spec amendment has been appended in its carrying PR.
3. The manager closes AC1, AC1b, AC2 to AC7 and this umbrella in the closing commit (`work.py done`), then updates FZ1's `blocked_by`.

## Spec amendments (owner-approved 2026-12-03; appended, dated, in the carrying PR)

| Spec, section | Change | Carried by |
|---|---|---|
| KERNEL-V1-SPEC 3.1 | the additive rule applies only from the FZ1 freeze; until then calls change in place with an ABI-version bump | AC1 |
| KERNEL-V1-SPEC 3.1 (same approval) | "`sys_abi_version()` returns a number that only grows" becomes the major/minor rule | AC1b |
| KERNEL-V1-SPEC 3.1 (~158) and the AB7 amendment of 2026-11-23 (~553); approved 2026-12-03, "Yes, approve both" | the data page holds the ABI major and minor (a word more) | AC1b |
| S6-SPEC 3 (lines 38-40) | `resource_root()` is gone; the root resource arrives in `init`'s startup message | AC1 |
| KERNEL-V1-SPEC, SCHED-SMP-SPEC, IOMMU-SPEC, S6-SPEC, S4-SPEC line 39 | process MANAGE is split into per-kind process rights (T5, OD159), with the `process_self` wording | AC2 |
| SCHED-SMP-SPEC (`thread_spawn`) | the record becomes a versioned `(ptr, size)` record | AC3 |
| IOMMU-SPEC 5.3, KERNEL-V1-SPEC (amendment 2026-11-25) | `job_set_io_limits` and `job_set_region_limit` are folded into the job limits record | AC3 |
| OS-ARCHITECTURE 5.1 | creation is charged to the job the call names (0: the caller's own), and a creation-policy mask applies | AC4 |
| KERNEL-V1-SPEC 3.4 | `thread_info`, `process_info` and `job_info` are replaced by `object_get_info` | AC5 |
| S4-, S7-, S9-, IOMMU-, NET-SPEC, wherever SHOULD_WAIT is described as "try again" | RETRY means "nothing changed, call again now"; SHOULD_WAIT means only "would block" | AC6 |

**Also approved (owner, 2026-12-03, "All approved"), the same way:**

| Spec, section | Change | Carried by |
|---|---|---|
| KERNEL-V1-SPEC (2026-11-25 amendment, ~604), IOMMU-SPEC 4.8 (~345-351) and ~1001, S6-SPEC (2026-11-25 amendment, ~199), NET-SPEC ~790 | the stubs `vmo_create_dma` and `vmo_phys_addr` are gone, and their numbers are free | AC1 |
| KERNEL-V1-SPEC section 3 | the API design principles P1 to P10 (owner-requested); the same rules, each with its check and status, go into SYSCALLS.md "Design principles" | AC1 |
| S4-SPEC ~134 | process MANAGE, as line 39 | AC2 |
| KERNEL-V1-SPEC 3.5 and 4.4 (`pager_create`), S6-SPEC ~57, ~63, ~193 (`interrupt_create`, "caller's job") | a `job` argument, as every creating call | AC4 |
| SCHED-SMP-SPEC ~815, ~899, ~1019, ~1327; IOMMU-SPEC ~400; KERNEL-V1-SPEC 2026-11-25 amendment ~602; NET-SPEC ~617; S9-SPEC ~264-265, ~1075 | `job_info`, `thread_info` and `process_info` named as `object_get_info` topics | AC5 |
| KERNEL-V1-SPEC | the status RETRY and the rule KW1, recorded as the contract | AC6 |

Every amendment is appended, dated, at the end of the spec, never a rewrite of the body, in its carrying PR. Spec text a child
finds beyond these follows the addendum's rule for spec problems.

**The design principles** (P1 to P10, written by AC1 into SYSCALLS.md and KERNEL-V1-SPEC 3): the library is the contract;
authority only through handles; rights only shrink, generic or per kind; one call shape with one handle-check order and no partial
success; every creating call names its payer; growable records are versioned; one introspection call; bounded work with one
restart status; one readiness mechanism; versioned by major.minor, a minor additive (AC1b). AC1 states them as the end state with a status line each, and each child sets its
principle to "holds".

## Closed, merged or moved by this plan (2026-12-03)

- **T263 part T5** (split `MANAGE`, OD159) moved into **AC2**; it is struck in T263 with a dated note.
- **T310** cross-referenced from AC6 (T192's sweep is about how cost grows in the servers; AC6 bounds the work each syscall does between preemption points).
- **FZ1** is `blocked_by: [AC0]`.
