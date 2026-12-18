---
id: DL3
kind: slice
title: "Kernel: the job's code-creation policy (on by default, opt-out, monotonic), a VMO child gets EXECUTE only if its source had it, the boot-image VMO carries EXECUTE, vmo_seal makes a private child read-only for good and charges it exactly what it owns"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: dynlink-base
blocked_by: [NR7]
refs: [DL0, OD423, OD242, OD192, OD213, OD234, P5, H3, M2, M9, J5, J10, V1, COW2, KERNEL-V1-SPEC, SYSCALLS, INVARIANTS, CONCURRENCY]
---

**The owner's rulings (2026-12-17, OD423).**
- A process may always **receive and map** a handle that carries EXECUTE.
- **Making** executable memory needs its job's policy, which is **on by default**. A job can turn it **off** for itself and below, and it is **monotonic**.
- EXECUTE is given at creation by an authority, never added later.
- A sealed child is charged exactly what it owns.

The specs change only after the owner approves the drafted text (DL0).

## Today (research of 2026-12-17)

**How EXECUTE is checked:**
- `process_map` with X needs EXECUTE (`ksys/src/proc.rs:2550-2552`).
- The mapping's ceiling is fixed at map time: `max = {read, write: WRITE, exec: EXECUTE}` (:2557-2563), stored as `max_perms` (`kcore/src/aspace.rs:7563`).
- `process_protect` raises up to the ceiling (`aspace.rs:8968`; KERNEL-V1-SPEC 3.5: "this is how a JIT turns a page from writable to executable").
- W^X is per mapping (INVARIANTS M2). So a VMO with WRITE and EXECUTE can be mapped W at one address and X at another.

**Which creating calls give EXECUTE:** `vmo_create` (all forms) and `pager_create_vmo` (`Rights::PAGER_VMO = Self::VMO`, `abi/src/lib.rs:394`) give it.

**The security gap.** `vmo_create_child` **always gives EXECUTE**, whatever the source handle had (`ksys/src/proc.rs:3054-3064`: it starts from `Rights::VMO` and removes only WRITE, COMMIT and RESIZE). So any process holding READ on any VMO can get a handle it can map executable. OD242 (11) has libc narrow its children by hand because of it.

**The boot-image VMO** the kernel gives `init` has no EXECUTE (`kernel/src/user/kobjects.rs:210-239`).

**Job policy** is word 12 (`DENY_WORD`) of the limits record (`ksys/src/job.rs:35-56`):
- bits in `abi::deny` (PROCESS 1 … TIMER 4096; bit 13 and up are free);
- `effective_deny` is the OR along the path to the root (`kcore/src/job.rs:2471`);
- `set_limits` refuses to clear a bit (`JobError::Widened`, :2457);
- checked by `Jobs::admit`/`policy` (:2482-2505), with a lock-free copy in `hot.deny` (:557).

**Seal.** `Vmo::read_only` (`aspace.rs:635`) already refuses writes, commits, decommits and resizes, and denies write faults. It is set only at creation, for read-only children, which are charged only their record (`aspace.rs:4668-4674`). A writable child is charged its whole size at creation (OD192).

## The change

1. **The policy bit.** `abi::deny::MAKE_EXEC = 1 << 13`: "this job and those below may not make executable memory".
   - It is stored, ORed up the tree and kept from being cleared exactly as the other deny bits are (`effective_deny`, `Widened`).
   - It is checked by a separate function, **not** `admit`: `Jobs::may_make_exec(job)`, a read of the lock-free `hot.deny`.
2. **Where "making" happens, and what each place does when the bit is set.** "The bit is set" always means the bit in the effective policy of the process's own job, or of the payer job named, whichever owns the new object.
   - `vmo_create` (every form) and `pager_create_vmo`: the new handle **lacks EXECUTE**. This is not a refusal: the VMO is made, it just can't be executed.
   - `vmo_create_child`: the child has EXECUTE **only if the source handle had it**, whatever the policy. That is the fix for the gap, and it applies **always**.
     - A **writable** child (COW, which can hold new code) additionally drops EXECUTE when the bit is set.
     - A read-only child of an executable VMO keeps EXECUTE. That is "receiving": it can hold only the source's bytes.
   - `process_map`: when the bit is set, a mapping whose handle has **both WRITE and EXECUTE** gets a ceiling of W **or** X, never both over its life. The flags at map time choose which, and a later `process_protect` may not switch it.
     - Otherwise, a W+X handle mapped W in one place and X in another would make code (M2's per-mapping W^X).
     - Also refuse X on a handle with WRITE while **another live mapping of the same VMO** in a job with the bit set is writable. Find that through the VMO's mapping index (`MapRef`) with a per-entry writable bit: NR7 (no-retry epic) adds that bit; if NR7 has not landed, add it here. One lookup, no scan.
   - `process_protect`: when the bit is set, raising a mapping to X is refused (ACCESS_DENIED) if the mapping was ever writable. Record `was_writable` in the region; keep the 56-byte assertion.
   - **Receiving is never affected.** A handle that arrives with EXECUTE (transfer, duplicate) maps as it always did. Rights still only shrink (H3).
3. **The boot-image VMO carries EXECUTE.** The kernel is the authority for its own image. memfsd's per-file read-only children then inherit it (step 2's rule).
4. **`vmo_seal(vmo)`**, a new call. It needs WRITE on a PRIVATE child.
   - It sets `read_only` on the child for good.
   - In the same hold, it credits the part of the whole-size charge the child does not own: `charge − owned frames` and the leaf floor (OD192). From then on it is charged exactly as a read-only child is.
   - Existing **writable mappings of it are downgraded** to read-only with the usual shootdown (the unmap batch's machinery, one walk over the VMO's own mappings), and their ceilings drop W.
   - After the seal, every write path refuses as for a read-only child. A sealed child may still be mapped by strangers under V1's exemption for read-only children (OD234): add sealed children to that exemption.
5. **Locks.** All of this runs under the locks these calls already take: the family's `VMO` lock for the child, rights and seal, and the target's `AS` for map and protect. The policy read is lock-free. No new lock class.

## Acceptance

- **Host:** `ksys/tests/`.
  - A child of a handle without EXECUTE has none, under either policy. This is the regression test for the gap.
  - Under the bit:
    - `vmo_create` gives no EXECUTE;
    - a writable child gives none;
    - a read-only child of an executable VMO keeps it;
    - map W then protect to X is refused;
    - two mappings W and X of one W+X VMO are refused;
    - a received executable handle maps X.
  - The bit can't be cleared, and a child job inherits it.
  - `vmo_seal`: writes refused afterwards, the charge credited to exactly the owned frames, and writable mappings downgraded.
  - Mutation checks: inherit EXECUTE unconditionally again; seal without the credit.
- **Suite:**
  - `a_job_that_may_not_make_code_cannot_make_code`: a process under the bit tries every route above, and each is refused or gives no EXECUTE, while an executable from a file still runs.
  - `a_sealed_child_is_charged_what_it_owns`.
- **Docs:**
  - SYSCALLS.md: rights, default sets, `vmo_create_child`'s rights, `process_map`, `process_protect`, `vmo_seal`, the creation policies.
  - INVARIANTS: H3 (children too), M2 under the policy, J10, V1.
- **Lock census and Fable review.**
