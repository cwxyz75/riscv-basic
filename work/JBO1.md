---
id: JBO1
kind: slice
title: "ledger-scale J1: a job is one kernel object: one job object per job (the root's made once), its lifetime held by its processes and child jobs, the job heads table, NO_PROCESSES through the heads"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: ledger-scale
blocked_by: []
refs: [LGS0, LGS3, JBO2, Q-JOBEXC, OD316, OD323, OD326, OD313, T308, T335, J1, J8, IF1, OW1, SCHED-SMP-SPEC, OS-ARCHITECTURE, docs/records/notes/2026-12-08-obj0-inventory-registry.md, docs/records/notes/2026-12-08-obj0-inventory-lifecycle.md]
---

**What.** The owner's decision of 2026-12-08 on Q-JOBEXC, option (b): **a job is one kernel object**, as in Zircon. Every handle to a job
(the one `job_create` returns, its duplicates, handles moved to other processes, the root job's handles the kernel gives each program it starts)
names the same object. JBO2 then moves the job's exception channel end into that object.

## What is true today (read from the code)

- **The ledger record** (`kcore::job::Jobs`, `kcore/src/job.rs:411`) is keyed by `JobId` (a reused slot index, `MAX_JOBS` 256). It lives while it has
  *uses* (`Rec::uses`, `retain` `:1099`, `release` `:1110`): the job object, each process, each object and VMO charged to it, each child record, a
  swap area's scope, a device domain (`kcore/src/iodomain.rs:3010`). The last release frees the record and releases the parent's use.
- **The job object** (`KObj::Job(JobObj { id, no_processes, name })`, `kcore/src/ipc.rs:247`, `:676`) holds one use of its record and is an
  ordinary reference-counted object: it dies with its last handle. A job with processes and no handles has a record and **no object**.
- **Who makes job objects:** `ipc::job_object_create` (`kcore/src/ipc.rs:4490`) is called by `job_create` (`ksys/src/job.rs:117`, one object per job)
  and by `Roots::make` (`kernel/src/user/kobjects.rs:312`), which makes **a new root job object for every program the kernel starts**
  (`start_with_roots` `:406`, `interactive.rs:96`). Duplication and transfer reuse the object (`kcore/src/handle.rs:479`, `:558`: `reg.retain`). So
  the root job is the only job with several objects in the running system; nothing makes a job object implicitly on process creation or transfer.
  The host tests make `JobObj`s directly (`ksys/tests/proc_calls.rs:2233`, `:2271`).
- **NO_PROCESSES** is kept by `sync_job_signals` (`kcore/src/ipc.rs:4519`): for the job and each ancestor, the ledger is read under `JOBS`, then every
  job object of that job is found in the registry's tracked list (`track_key` = job index, `:826`; `Registry::tracked`, K18) and settled under its
  `OBJ`. Callers: `process_create_publish` (`ksys/src/create.rs:119`), the loader (`kernel/src/user/loader.rs:306`) and `teardown_end`
  (`kernel/src/user/lifecycle.rs:246`), each in one `OBJ0` section.
- **The JOB topic** (`ksys/src/info.rs:335`), `job_set_limits`, `job_set_nonpaged`, `job_set_sched`, `job_kill` (`kernel/src/user/calls.rs:2613`,
  `:2665`) resolve the handle to a `JobId` (`ipc::job_of`, `kcore/src/ipc.rs:5116`) and work on the ledger. They do not change here.

## The design

**1. One object per job.** `job_create` makes the job's only object. The root job's object is made once, at boot, in `fresh_state`
(`kernel/src/user/mod.rs:387`), and kept in `user::ROOT_JOB_OBJ` (a `OnceCell<ObjId>`) with one counted reference the kernel never releases (as
`JobId::ROOT`'s use is permanent). `Roots::make` gives each program a new handle to it: `reg.retain(root)` and an insert into the kernel table with
`Rights::JOB`; it no longer calls `job_object_create`. The policy-free charge of a root job object per program goes (one object charged to root at
boot instead). To make this host-testable, the handle-giving part of `Roots::make` moves into `ksys` (`ksys::roots::give_root_job`).

**2. The job heads (new, `kcore::jobhead::JobHeads`).** A table of `MAX_JOBS` heads, made at boot beside the ledger, outside `Jobs` and outside any
lock, indexed by `JobId::index()`; reached as `kmem::job_heads()` (a `&'static`; the host tests own one). One head:

| Field | Type | Written | Read |
|---|---|---|---|
| `obj` | `(AtomicU32 index + 1, AtomicU64 gen)`; index word 0 is "none" (generation 0 is a valid generation, `object.rs:832`) | set by `job_object_create`, cleared by the object's destruction, **both under the ledger lock** (`JOBS`; LGS3's per-job lock later), `Release` | lock-free (`Acquire`) by a holder that keeps the object alive (below); under the ledger lock by the scans |
| `parent` | `AtomicU32` (index + 1, 0 none) | `Jobs::create`, under the ledger lock, before the record is reachable | lock-free by any holder of a use of the record or of a descendant's |
| `direct` | `AtomicU64` | the structure count (3) | lock-free |

A head is reset when its record is freed (`Jobs::release`, under the ledger lock). **Reader rule:** a lock-free reader of `obj` holds the object
alive at the time: a resolved handle to it, a process in the job or below it (its `direct` chain), or a live child job object. So no lock-free read
ever races the write (the write precedes the first handle; the clear follows the last holder). The scans that hold no such thing (JBO2's channel
scan, the stall report) read under the ledger lock, which every write holds.

**3. The job's lifetime: the object is the job (Zircon's rule).** The object lives while a handle names it **or the job has a live process or a live
child job object**. `direct` counts the job's own processes (admitted ones included) and its child jobs' live objects. While `direct > 0` the object
holds **one counted reference on itself, the structure reference** (OS-ARCHITECTURE 5.1: "destroyed when the last handle and the last kernel
reference are gone"); the collector counts it as an outside reference (a root), which is right: a job with processes is live.
- **Up (0 -> 1), on a creation in the job** (`process_create` in the job, `job_create` with the job as parent, the loader's processes in root):
  1. `direct.fetch_update(|d| (d > 0).then(|| d + 1))` (`AcqRel`): success means the structure reference exists, **no lock taken**. This is every
     creation in a job that already has a process (the root job always: no take of the root object's lock on any process create).
  2. Otherwise, in one hold of the **caller's `HT`** (as `ipc_hot::payer_take`, OD323 (5)): look the handle up again and `reg.retain(obj)` (it cannot
     fail: the handle is in the table and a close takes the same `HT`); let `HT` go; then `direct.fetch_add(1)`: if it was 0 the retained reference
     *is* the structure reference, else release it (a racing creation made it). A creation by "0, the caller's own job" never reaches step 2
     (the caller's process is in `direct`).
  The step is taken **at the admission**, in the same section as the handle's resolution (`charge_create`, `ksys/src/create.rs`; `job_create`
  after `job_of`, `ksys/src/job.rs:91`), and given back on every refusal after it (`give_back`, `job_make`'s error arm). So a racing close of the
  last handle after the resolution cannot strand the creation (owner answer 12's rule: linearized at the lookup).
- **Down (1 -> 0):** a process's `teardown_end`, after its signal sync (5); a child job object's destruction (4). `if direct.fetch_sub(1) == 1 {
  reg.release(obj) }`: the release may destroy the object, through the registry's bounded release work (`release_step`, T206), never inline in a
  nested chain.
- **The race** of a 1 -> 0 against a 0 -> 1 is safe: the 0 -> 1 holds its own counted reference from a live handle before it adds, so a release that
  reaches 0 references meanwhile cannot happen; references are counts, so their order does not matter.
- **The ledger record** keeps its uses as today (processes, charged objects, child records ...); the job object holds one. A record can outlive its
  object (a VMO charged to a job with no handle, process or child object left): it is then an account nobody can name, as today.

**4. The job object's destruction** (the registry's `Job` arm, today `kernel/src/user/wake.rs:348` and the host harnesses' copies), in order, each
step its own take, nothing held between: (a) JBO2's exception end; (b) under the ledger lock clear `head.obj` and release the object's use of its
record (one take: `Jobs::object_gone(id)`); (c) the parent's `direct` down (3), which may release the parent's structure reference. Allocates nothing
(KT9). Stays on the full path (`hot_destroyable` false, as now).

**5. NO_PROCESSES through the heads.** `JobObj` keeps `no_processes`; `track_key` returns `None` for jobs. `sync_job_signals(reg, jobs, job)`: for
the job and each ancestor (`head.parent`, no lock): read `processes == 0` under the ledger lock (as today, `JOBS` for that read alone), let it go,
then the object `head.obj` (no lock; alive by the reader rule: the process being made or ended is in `direct` until after its sync) under its
`OBJ`, flag compared and set in one take (`obj_settled`). One `OBJ` at a time, one ledger take at a time. `reserve_tracked` is no longer called by
`job_object_create` or `Roots::make`. (LGS3 replaces the ledger read with the atomic counter and adds the lock-free skip: see LGS3.)

**6. `teardown_end`** (`kernel/src/user/lifecycle.rs:238`), still in its `OBJ0` section: credit the process count; release the process's record
use (the record lives: the object holds a use while `direct > 0`); sync the signals (5); TERMINATED; then `direct` down for the job (3). "The signal
never rises before what the process was charged is back or while a job record it held lives on" (`ipc.rs:4512`) holds: the credit and the use go
first.

## Locks

- **No new class, no new lock.** The job object's `OBJ` guards `JobObj` (`no_processes`, `name`; JBO2's channel end). The head is atomics. The
  ledger record stays under `JOBS` (this ticket) and LGS3's per-job lock (after).
- **Order:** `OBJ` of a job object before the ledger lock (OSP4 part 2, unchanged); nothing takes `OBJ` under the ledger lock. **Never two job
  objects' `OBJ` at once:** every walk (signals, JBO2's delivery) takes one level at a time. Two would not be orderable anyway: locks are ordered by
  `ObjId` (slot index then generation, `kcore/src/object.rs:38`), and slot indices are reused from per-hart caches, so a child's `ObjId` is **not**
  above its parent's. (Koids are ascending in creation, so a parent's koid is below its child's, but no lock is ordered by koid.)
- **Paths and counts.** Process create: one CAS on `direct` (step 2's extra `HT` hold and the `OBJ` take of `retain` only for a job's first live
  process); one ledger read and at most one `OBJ` per level for the signal (as today). Process end: the same plus one `fetch_sub`. `job_create`:
  the parent's `direct` as above, the head's writes inside the ledger take it already makes. Roots: one `retain` per program start (boot only).
  Nothing in IRQ context.
- **Two-step pairs.** LA6 **P36** (`teardown_end`'s credit, signal, release): the order in 6 replaces "one hold" by "credit and use first, then the
  signal" (b: the facts a reader can see appear in that order). LA3 **K18** (`tracked` for jobs): gone for jobs; pressure objects stay ORG2's. The new
  up/down pair on `direct`: closed by the counted references (3). LA6 **P12** (`job_kill`'s re-resolution each step): unchanged and still right
  (a closed handle ends the kill); the `JobId` can no longer be reused while the caller's handle lives, since the object holds the record.

**Allow-list.** No row leaves here alone: the paths that lose a `JOBS` take (none) or a tracked-list walk keep their other takes until LGS3 and the
obj0 epics. Nothing is added: no single-instance lock, and the root job object's `OBJ` is not taken by a steady-state process create or end
(step 1, and 5's set is taken only when the flag changes, which for root never happens after boot; LGS3 makes the compare lock-free too).

## Docs in place

- `docs/reference/SYSCALLS.md`, "Jobs and limits": "A job record lives while any process, VMO, job object or child job holds it." becomes: "Every
  handle to a job names the job's one object (`job_create` makes it; the root job's is made at boot), so the koids of two handles to one job are
  equal. The object lives while a handle names it, a process is in the job, or a job below it has its object (a kernel reference). The job's
  account (its record) lives while its object, a process, a VMO or another object charged to it, or a child job's account holds it." And "A new job,
  and a job object made for a job with no process, has it at once." becomes "A new job has it at once."
- `docs/reference/INVARIANTS.md`: IF1's holder inventory gains "a job object's structure reference on itself, held while its job has a live process
  or a live child job object, and the kernel's permanent reference on the root job's object"; a new row **J11**: "A job is one object: every handle
  to a job names it, and it lives while a handle, a process of the job or a live child job object holds it (Q-JOBEXC (b), OD336)".

## Acceptance, written first

- Host, `kcore/tests/job_head_concurrency.rs` (loom and shuttle): three threads doing up and down on one head with a model registry count. Never a
  destroyed object while `direct > 0`, never a structure reference leaked when all are done, at most one structure reference at a time.
  Negative control: step 2 as `load == 0 then fetch_add` without the retained reference first (a release reaches 0 between).
- Host, `ksys/tests/job_calls.rs`:
  - `every_handle_to_a_job_is_one_object`: `job_create`, `handle_duplicate`, a transfer to a second process: the koids (BASIC topic) are equal; and
    `ksys::roots::give_root_job` twice gives two handles to one object. Fails today for the roots.
  - `a_job_with_a_process_and_no_handle_keeps_its_object`: make J and a process in it, close every handle to J; the object is alive
    (`Registry::refs` 1, the structure reference); end the process: the object is destroyed, its record freed when its last use goes, the parent's
    `direct` back. Negative control: no structure reference (the object dies at the last close).
  - `a_child_job_object_keeps_its_parent_object`: grandparent G, parent P, child C, a process in C; close the handles of P: P's object lives until
    C's object goes.
  - `a_creation_racing_the_last_close_of_its_job_succeeds` (shuttle over the ksys world: `process_create(J)` against `handle_close(J)` on another
    thread; the create either succeeds with the job alive until its process ends, or is BAD_HANDLE when the close came first; nothing leaks).
- Host: the existing NO_PROCESSES tests (`job_calls.rs`, T308) unchanged, plus `no_processes_is_kept_on_the_one_object_through_the_heads` with the
  tracked list deleted (the test builds no tracked registry).
- Suite: `job_and_pressure_signals_follow` and the job, quota, `bomb`, `hog` and exception tests stay green (the lifetime's observable effect,
  a job channel that outlives the handles, is JBO2's suite test). The boot tests at one, two and four harts (the epic gate). The root-object
  identity is a host check (`give_root_job`): the machine shows nothing more.

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/ledger-scale`.

(blocks: JBO2)
