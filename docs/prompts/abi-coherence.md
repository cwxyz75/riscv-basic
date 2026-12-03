# The abi-coherence epic: an addendum for its manager and engineers

Read this **in addition to** `docs/prompts/manager.md` or `docs/prompts/engineer.md`, after them. It applies to the
abi-coherence epic (`epic/abi-coherence`, umbrella `work/AC0.md`) and to nothing else. Everything in `CLAUDE.md`,
`docs/reference/TESTING.md` and those prompts still holds:
- feature PRs into the epic;
- no routine local tests; CI is the check;
- soak and long runs only when the owner asks (OD142);
- no shortcuts or stand-ins.

The reviewer rule of `engineer.md` stands too; the umbrella's table names each child's reviewer.

## Goal

A design review of the kernel ABI (2026-12-03) found six places where the ABI drifted because no explicit rule existed to
check against. This epic writes each rule down and makes the code follow it, before the freeze (FZ1 waits for it):

1. authority only through handles (AC1);
2. generic and per-kind rights (AC2);
3. versioned argument records (AC3);
4. uniform job charging with creation policies (AC4);
5. one introspection call (AC5);
6. a stated bound on kernel work per call (AC6, AC7).

## The owner's answers (2026-12-03)

- **The ABI may change freely.** The owner: "we can reuse numbers or just overhaul the ABI however we wish; this is an
  experimental OS with zero users, no compelling reason to preserve the ABI at this time." So:
  - a call changes in place, and each PR that changes the ABI bumps the ABI version once;
  - a removed call is deleted, with no NOT_SUPPORTED stub and no `RETIRED` entry;
  - numbers may be reused, and the table renumbered.
  - KERNEL-V1-SPEC 3.1's additive rule binds only from the freeze (AC1 appends the approved amendment).
  - The two existing stubs (`vmo_create_dma`, `vmo_phys_addr`) go too, in AC1 (approved).
- **Charging (Q2 (a)).** Every call that creates an object takes `job`, where 0 means the caller's own job (AC4).
- **Policies (Q3 (a)).** A per-kind DENY mask in the limits record, monotone down the tree, refused with ACCESS_DENIED (AC4).
- **`process_self` stays (Q4 (a)).** It is the stated self-reference exception to H5 (AC1).
- **Rights (Q5 (a)).**
  - Bits 0-15 are generic, keeping today's numbers for DUPLICATE, TRANSFER, READ, WRITE, SIGNAL, WAIT, MANAGE and INSPECT.
  - Bits 16-30 are per kind. Bit 31 stays SAME. The constants are typed per kind.
  - Process MANAGE is split (T5, OD159) (AC2).
- **Records (Q6 (a)).** `(ptr, size)` with the size in a register. A shorter record is zero-extended. A non-zero unknown tail is
  NOT_SUPPORTED. A size below the minimum or above 4096 is INVALID_ARGS (AC3).
- **Introspection (Q7, changed).** `object_get_info` replaces the per-kind calls, and their numbers go. The engineer chose how
  callers migrate (AC5: typed helpers in `rt` and libc, no library wrappers). HANDLE_BASIC needs no right; every other topic
  needs INSPECT.
- **Restart status (Q8 (a)).** RETRY (-16) means "nothing changed, call again now"; SHOULD_WAIT means only "would block" (AC6).
- **Enforcement (Q9 (a)).** A work class for every call, checked by `check_docs.py`. One suite test per sliced class counts the
  preemption points (a new `debug_stat` selector) and is mutation-checked. The latency-trace soak stays the owner's (AC6).
- **The ABI version pair (owner, 2026-12-03, "Let's add it to AC1").**
  - A program runs only on the exact major and a kernel minor at least its built minor. A minor is additive; anything else is a major.
  - The pair is in an ELF note from one constant. The kernel's loader, `rt::spawn` and `rt_start` refuse a mismatch or a missing note.
  - Planned as **AC1b**, AC1's second PR. Together they would be about 2000 lines mixing start-up authority with untrusted ELF
    parsing. Its spec amendments (KERNEL-V1-SPEC 3.1, its line ~158, and the AB7 amendment's page description, ~553) are
    approved.
- **The planner's assumptions were accepted:**
  - the roots travel in the kernel's `rt` startup message;
  - one ABI bump per PR;
  - docs change with their code;
  - `thread_spawn` charges the process's job;
  - the epic runs before FZ1;
  - `debug_stat` stays separate;
  - T310 is cross-referenced, not merged.

## Order, branches and pull requests

`epic/abi-coherence` is cut from `main`. Each child is a feature branch cut from the epic, with its own PR into the epic, squash-merged
on the feature gate. The order is linear: AC1, AC1b, AC2, AC3, AC4, AC5, AC6, AC7. Every child touches `abi/`, `rt::sys`, the suite,
`abi_conformance.rs`, `syscall-tests.tsv` and SYSCALLS.md, so they do not run side by side.

**Checkpoint smokes**, started by the manager by hand (`gh workflow run ci.yml --ref epic/abi-coherence`) after **AC1b** (the boot
path of every kernel-started program, AC1, and every program's load, AC1b), **AC2** (the renumbered rights) and **AC4** (every create path's charge). Wait for each
before the next child.

The epic closes on its green smoke (TESTING rule 7). The manager runs `work.py done` for AC1, AC1b, AC2 to AC7 and AC0 in the closing
commit, then the epic merges into `main` with a merge commit.

## Rules every child follows

- **The ABI version moves once per PR**, in `abi`, the data page and SYSCALLS.md's two mentions (AC1 fixes their drift: one
  said 10, the other 11). From AC1b it is a major/minor pair from one constant (`abi::version`), carried by every program in an ELF
  note. Before the freeze every breaking PR bumps the **major**; a minor bump is strictly additive.
- **The contract docs change with the code, in place:** SYSCALLS.md, INVARIANTS.md, `syscall-tests.tsv` (regenerate with
  `scripts/syscall_tests.py --write`; every error listed has a test, or `UNTESTED` is a finding to fix) and `abi_conformance.rs`.
- **One OD entry per child**, in `docs/records/decisions.md`, recording the owner's answer it builds and the engineer's choices
  within it (OD239: where the design is silent outside memory management, weigh Linux, the BSDs, NT, Mach and Zircon and say what
  was weighed).
- **Spec amendments:** every amendment the children carry is owner-approved (2026-12-03, "All approved"). Each child names
  its amendments as acceptance items and appends them, dated, at the end of the spec, never in the body. Never edit `docs/specs/`
  otherwise.
- **The design principles** (P1 to P10, AC1; P10 is AC1b's): SYSCALLS.md "Design principles" and the KERNEL-V1-SPEC section 3 amendment. Read
  them before any change. Each child sets its principle's status line to "holds" in its own PR.
- **Where tests go** (TESTING rule 8): logic on the host (`kcore`, `ksys`), syscall behaviour in the suite and `abi-conformance`,
  nothing new in QEMU beyond the suite tests the children name. Each new test gets a mutation check once, by hand.

## Risks

- **The boots of kernel-started programs** (AC1): `init`, `suite` and the many `crash` starts in `kernel/src/user_tests.rs` and
  `smp_tests.rs`. A missed one shows only in a boot, hence the checkpoint smoke.
- **The rights renumbering** (AC2) touches every server that narrows rights. Symbolic constants carry it; a numeric literal in a test
  or a protocol would not. Search for them.
- **RETRY** (AC6) changes statuses on paths `rt` and libc loop on.
- **The audit** (AC6) is reading: it can miss a path. Its check catches a lost window on the classes it tests, not an unaudited call.
  The independent review of the freeze (FZ1) reads it again.
- **Instruction counts** (`bench/counts.tsv`): AC3 and AC4 change argument handling on paths that are counted. Re-record from
  CI's figures and say by how much (T267).

## Spec problems found while building

If a child meets spec text that does not fit, stop that part and write a `kind: decision` item with the text, the options and a
recommendation. Finish the parts it does not block, and say so in the report.
