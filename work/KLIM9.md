---
id: KLIM9
kind: slice
title: "One machine reading: object_get_info's MACHINE topic (RAM, commit limit and room, harts) and the JOB topic's page limit in force, room and depth"
area: kernel
horizon: long
complexity: L
change_risk: L
epic: kernel-limits
blocked_by: []
refs: [KLIM0, OD406, OD407, OD260, AC5, OD192, KERNEL-V1-SPEC, USER-VIEW-SPEC, UVI3, T131]
---

**What.** OD407 (9). User code learns the machine's size and a job's effective memory limit from one kernel reading. It replaces the readings quota-defaults, net-limits and io-limits planned. They depend on it:
- quota-defaults (procd's `meminfo`, memd's `stat_for`);
- net-limits (netd's budget from RAM);
- io-limits (fsd's block cache, IOL3, and memfsd sized from RAM).

## Today

**The JOB record.** `abi::info::JobInfo` (`abi/src/lib.rs:805-860`) has only the job's **own** page limit (`pages_limit`, `u64::MAX`
for none). `ksys/src/info.rs:350-374` (`job_words`) pushes `jobs.limits(id).pages`. A job with no limit of its own under a limited
ancestor reads `u64::MAX`.

**No user-visible machine size.**
- The commit limit (`kcore/src/machine.rs:107` `commit_limit`) and its room (`:129` `commit_room`) are internal to the kernel.
- The RAM the backstops are derived from is computed in `set_commit_limit` (`kernel/src/ledger.rs:438-455`, `total = in_use + free`
  frames) and not kept.
- `debug_stat` 124 (`dma_total_pages`, RAM/16) needs a debug resource.

**What users do instead.**
- procd's `meminfo` (`init/src/bin/procd.rs:266-293`) prints the session job's own limit.
- memd's `stat_for` (`init/src/bin/memd.rs:323-330`) gives `(0, u64::MAX)` for the machine.
- `free` (`init/src/bin/free.rs:36-43`) reads `meminfo`.
- `scripts/s4e_shell_test.py:915-919` pins `196608` kB.

**`object_get_info`'s rules.**
- Handle 0 names the calling thread for THREAD and NAME only, and is BAD_HANDLE for any other topic (SYSCALLS.md `:682`,
  `ksys/src/info.rs:123-131`).
- `info::TOPICS = 7` (`abi/src/lib.rs:661`).

## The design

### 1. Keep the machine's figures

`kernel/src/ledger.rs::set_commit_limit` stores `total` (the RAM frames the kernel manages) in a write-once
`kcore::machine::Machine::ram_pages: AtomicU64`, written with `Release` beside `set_commit_limit` and read with no lock.
`ksys`'s `Machine` trait (`ksys/src/proc.rs`, beside `harts_online` at `:127`) gains:
- `fn ram_pages(&self) -> u64` (0 where there is no machine);
- `fn commit_limit(&self) -> u64` (UNLIMITED where there is none);
- `fn commit_room(&self) -> u64` (UNLIMITED where there is none).

The kernel implements them from `kmem::machine()`, and the host test worlds from their `kcore::machine::Machine`.

### 2. The MACHINE topic (`info::MACHINE = 7`; `TOPICS` becomes 8)

The record is `MachineInfo`, 4 words:
- `ram_pages`: the RAM pages the kernel manages, the figure the backstops are derived from;
- `commit_limit`: pages, RAM less the kernel's reserve, plus the slots of live swap areas;
- `commit_room`: pages of the commit limit not yet promised;
- `harts_online`.

**Handle 0 only.** Any other handle is INVALID_ARGS. No right is needed: these are machine-wide figures, as Linux's world-readable
`/proc/meminfo` and `sysconf(_SC_PHYS_PAGES)`.

**In the code.** In `build` (`ksys/src/info.rs:115`), next to the THREAD case: `if topic == info::MACHINE`, check `h.0 == 0`, then
push the four words. It reads only atomics and takes no lock.

### 3. Three words at the end of `JobInfo`

A record only grows at its end, so this is a minor ABI bump.
- `pages_in_force`: `min(Jobs::pages_in_force(id), commit_limit())`. The new `Jobs::pages_in_force(id)` is the smallest `limits.pages`
  along the job's chain. It is written like `region_limit` (`kcore/src/job.rs:1711`): the same walk up the ancestors, no lock, no
  allocation, and after KLIM1 bounded by depth 16.
- `pages_room`: `min(Jobs::pages_room(id), commit_room())`. The new `Jobs::pages_room(id)` is the smallest `limit - usage` along the
  chain, saturating, and UNLIMITED where no ancestor has a limit.

- `depth`: the job's level in the tree, where the root is level 1. It comes from KLIM1's `Hot::depth`. Until KLIM1 lands it is computed
  by walking the parents (`Jobs::parent`). KLIM1 then reads the stored word, and its suite test uses this one to start from any job.

All three are pushed in `job_words` after `deny_effective`, in that order.

### 4. The readings in `rt`

In `rt::sys::Reading` (`rt/src/lib.rs:355`):
- `PagesInForce` gives `(pages_in_force, pages_room)` of the job named: `rt::sys::job_usage(job, Reading::PagesInForce)`, like every reading;
- a new `rt::sys::machine()` gives `MachineInfo`.

The user code that moves to these readings belongs to the other epics (quota-defaults: procd, memd and `free`; net-limits: netd;
io-limits: fsd's block cache (IOL3) and memfsd). This ticket only gives the readings.

No new lock is taken: the walk and the commit reads run inside the `jobs.at` that `job` already takes (`info.rs:340-347`).

## Acceptance check (written first)

**Host, `ksys/tests/info_calls.rs`:**
- In a tree of three jobs (the root with no limit, A with 1000 pages, B with none under A), B's record reads `pages_in_force == 1000`
  and `pages_room == 1000 - usage(A)`. The `depth` of the root, A and B reads 1, 2 and 3.
- A tree with no limits reads the test machine's commit limit and room.
- `object_get_info(0, MACHINE)` reads the test machine's four figures.
- `object_get_info(some handle, MACHINE)` is INVALID_ARGS.

Today none of this compiles: the words and the topic do not exist.

**Host, `kcore`:** `pages_in_force` and `pages_room` against a naive recomputation over random trees, in `kcore/tests/ledger_model.rs`.

**Suite:**
- `the_machine_topic_reads_ram_and_the_commit`:
  - `ram_pages` is non-zero and at most the `-m` size of the boot in pages;
  - `ram_pages / 16 == debug_stat(124)` (the DMA backstop is RAM/16);
  - `commit_limit <= ram_pages` on a boot with no swap;
  - `harts_online` equals the JOB topic's `processors`.
- `a_job_without_a_page_limit_reads_the_machines_commit`:
  - a child of the root with no limits reads `pages_in_force` equal to the MACHINE topic's `commit_limit`;
  - `pages_room` falls by at least 256 after a 1 MiB `vmo_commit`, and comes back after the VMO's handle is closed.

## Tests and documents to update in the same PR

- **SYSCALLS.md:**
  - the topic table: a MACHINE row, and the JOB row's three new words;
  - the handle-0 rule at `:682`: "for MACHINE, handle 0 is the only handle";
  - the Versioning note (minor bump).
- **INVARIANTS:** H8 (MACHINE needs no right, like HANDLE_BASIC).
- **Conformance:** `init/src/bin/abi_conformance.rs` covers the new topic.
- **The step the readers change:** the s4e step at `scripts/s4e_shell_test.py:915-919` is rewritten by quota-defaults (QDEF1) when the
  session job loses its limit, not here.

## Review and gates

Default review: a reading with no authority and no lock. Lock census: no. It may share one PR with KLIM8 and KLIM3. Size: 200-300 lines.
