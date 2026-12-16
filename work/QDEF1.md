---
id: QDEF1
kind: slice
title: "Job limits: programs, the session and the root services have none of their own; the profile quota bounds `apps`; no spawn depth or live count; `/proc/meminfo` from the limit in force"
area: session
horizon: long
complexity: M
change_risk: M
epic: quota-defaults
blocked_by: [LLIM1]
refs: [QDEF0, IOL7, OD406, OD409, OD414, OD247, OD118, OD213, OD92, S4-SPEC, SCHED-SMP-SPEC, USER-VIEW-SPEC, T328, T136, T131, T15]
---

**What.** A program's job, the session job, `memfsd`'s job and the root services' job set no limit of their own (OD406, OD409).

What remains:
- the priority policy (SCHED-SMP-SPEC 4.9);
- creation prohibitions (`abi::deny`, or `memfsd`'s 1 process, 0 jobs);
- what a profile **quota** sets on the session's `apps` job.

Also in this ticket:
- the shell's spawn chain loses its depth (4) and live (32) caps;
- `memfsd`'s pool has no file-bytes limit of its own (memfs's own limits, tmpfs's size: IOL7);
- `/proc/meminfo` reports the limit in force (KLIM9's reading) instead of the session job's own limit.

A session with no quota is unbounded, and `memd` refuses commits and never kills an unmarked job (owner, 2026-12-15).

## Today

**(a) The launcher, for each program's job** (`init/src/bin/launcher.rs`):

| Constant | Line | Value |
|---|---|---|
| `PROGRAM_THREADS` | `:24` | 128 |
| `PROGRAM_PAGES` | `:27` | 34816 (136 MiB, tied to `rt`'s 128 MiB heap cap) |
| `PROGRAM_OBJECTS` | `:30` | 256 |
| `PROGRAM_REGIONS` | `:32` | 1024 |
| `PROGRAM_MAX_PRIO` | `:34`, `:185` | 20 (kept: policy) |
| `PROGRAM_IPC_BYTES` | `:35` | 192 KiB |

- The job record is built at `:163-175`: jobs 0, kernel bytes derived, `.with_regions(PROGRAM_REGIONS)`.
- Processes: `launch::clamp_processes(req.processes)` (`:166`).

**The process allowance** (`proto/src/launch.rs`):
- `MAX_PROCESSES: u16 = 256` (`:29`).
- `allowance` (`:33-36`) and `clamp_processes` (`:39-45`).
- The `Spawn.processes: u16` wire field at offset 6 (`:54`, encode `:84`, decode `:111`).
- The doc at `rt/src/launch.rs:22`.

**The profile** (`profile/src/lib.rs`):
- `Grant.processes: Option<u16>` (`:58-60`), parsed at `:288-296` with the ceiling `MAX_PROCESSES`. The module doc (`:13-25`) says 256.
- `Quota { memory_mib: u64, processes: u64 }` with `Default` (64 MiB, 32) filling a missing key (`:63-76`). The parse bounds are
  `memory_mib <= 1 << 20` and `processes <= 4096` (`:344-368`).
- `MAX_PROFILE_BYTES` 16 KiB (`:36`).
- `valid_name`, 32 bytes (`:120-128`), is used for the user name (`:207`), the shell (`:233`), program entries (`:268`) and volume names
  (`:314`).

**(b) The session** (`init/src/session.rs`):
- The session job is `[32, 64, 49152, 40, 4000, 1536 KiB, 0, MAX]` (`:263`). The comment at `:253-257` is stale: it says 64 MiB, and the
  limit is 192 MiB.
- The `apps` job (`:273-291`):
  - processes `min(q.processes, 16)`, or 16;
  - threads 32;
  - pages `min(q.memory_mib * 256, 40960)`, or 40960;
  - jobs 20, objects 1000, IPC 768 KiB;
  - kernel bytes `app_procs << 20`.
- `memfsd`'s job is `[1, 8, 8192, 0, MAX, MAX, 16 MiB, MAX]` (`:301-304`).
- The `drivers` and `devmgr` jobs (`:576`, `:582`) are already `NO_LIMITS`.

**(c) The root services.** `SERVICES_LIMITS` `[8, 64, 16384, 64, 4000, 1536 KiB, derived, MAX]` (`init/src/bin/init.rs:1093-1105`, used at
`:1218`) holds `sessiond`, `authd` and `memd`. The `programs` job at `:68` is already `NO_LIMITS`.

**(d) The shell's spawn broker** (`init/src/bin/sh.rs`):
- `SPAWN_DEPTH` 4 (`:178`), checked at `:1933-1939`.
- `SPAWN_LIVE` 32 (`:179`), checked at `:1180` and answered `QUOTA`.
- Both come from OD118.
- `BROKER_IDS_BYTES` (`:181`) is **kept**: it is the held-bytes budget of the 16-entry request-id window (`svc::ids`), a protocol figure.

**(e) `memfsd`'s pool:** `POOL.file_bytes` is 8 MiB (`init/src/bin/memfsd.rs:26-33`), the root account's file-bytes limit (J7). memfs's own
limits (`memfs::Limits`: nodes, bytes, file size, names) and its owner table are **IOL7**'s (io-limits), which sizes them as tmpfs does
(half of RAM). IOL7 is blocked by this ticket.

**(f) `/proc/meminfo`.** `procd.rs:266-293` reports the session job's **own** page limit, and `0 0 0` when the job has none. `memd.rs:323-330`
`stat_for` reports `(0, u64::MAX)` machine-wide.

**(g) `init/src/stream_proto.rs:894-952`.** `stream_budgets_with_the_launcher_defaults` is a suite measurement with explicit limits
(256 objects, 192 KiB). Only its name and doc refer to "launcher defaults".

**Tests that pin the old figures:**

| Where | What it pins |
|---|---|
| `init/src/bin/suite.rs:48940-48975` `a_fork_bomb_stops_at_the_allowance` | the default bomb stops "by the object quota before 256"; a request above 256 is clamped |
| `profile/tests/profile.rs:278-306` | `MAX_PROCESSES == 256`, `allowance`, `clamp_processes` |
| `profile/tests/profile.rs:7-26`, `:140-172` | `Quota`'s `Default` filling a missing key |
| `scripts/s4e_shell_test.py:348-349` | `bomb` in the unlimited `user` session: "more processes: refused with -15", "threads: 31 then -15" |
| `scripts/s4e_shell_test.py:350-376` | `hog` refused at about 128 MiB, "of a 128 MiB heap", the same twice |
| `scripts/s4e_shell_test.py:378-391` | `ipchog`: "queued 192 KiB", events "of a 256-object job" |
| `scripts/s4e_shell_test.py:829-833` | "four deep": the fifth program has no grant |
| `scripts/s4e_shell_test.py:915-919` | `free` and `meminfo` read 196608 kB (the session job's 49152 pages) |

## Solution, in order

1. **`proto::launch`.**
   - Delete `MAX_PROCESSES` and `clamp_processes`.
   - `pub fn allowance(own: Option<u16>, asker: Option<u16>) -> Option<u16>` returns the smaller of the given ones, or `None` when neither is
     given.
   - The wire is unchanged. The u16 at offset 6 is a wire figure (OD406 allows it): 0 is none of its own (the parent's limits apply), and 1
     to 65535 is a limit.
   - Fix the doc at `:53` and `rt/src/launch.rs:22`.
2. **The launcher.**
   - Delete every `PROGRAM_*` constant except `PROGRAM_MAX_PRIO`.
   - Build the job with
     `sys::JobLimits::new([p, MAX, MAX, MAX, MAX, MAX, sys::KERNEL_BYTES_DERIVED, MAX]).with_deny(abi::deny::JOB)`, where `p` is `u64::MAX`
     for request 0 and `u64::from(n)` otherwise. With no `.with_regions`, the region limit is the kernel's ceiling.
   - Kernel bytes are derived, which is none without a page limit (OD213 (8)). The parent's limits and the commit bound them.
   - The old "0 jobs" is a prohibition, so it becomes `deny::JOB`. A deny binds calls that name the job or one below it (SYSCALLS.md
     "Creation policies"). The launcher names `self.jobs`, so its own `job_create` is unaffected.
   - A program's own `job_create` becomes `ACCESS_DENIED` where it was `QUOTA`. Nothing in `libc` or `rt` calls it for a program (check
     with `grep -rn job_create libc/src rt/src`).
   - Rewrite the doc at `:21-35`.
3. **The shell (`sh.rs`).**
   - Delete `SPAWN_DEPTH`, `SPAWN_LIVE` and their checks (`:1180-1184`, and the `depth <= SPAWN_DEPTH` term at `:1939`).
   - `Broker.processes` becomes `Option<u16>`.
   - The grant is withheld only when the session turned it off or the allowance is `Some(1)` (OD247's "1 keeps a program from starting
     another").
   - Keep `Broker.depth` only if something reads it (`grep -n "\.depth" init/src/bin/sh.rs`); otherwise delete it.
   - What bounds a chain: every start is a process in `apps`, so the profile quota or the kernel's process backstop bounds how many
     (Linux: `RLIMIT_NPROC`, `pid_max`). How deep is bounded by the file servers' account depth (OD414, 16 with the root as 1; QDEF2
     step 2a): a program's memfs account is minted under its starter's, so a start about 13 deep below the shell is refused `QUOTA` by
     the mint and reported "quota (memory filesystem: ...)" like any refused mint. The eight-deep check below is well inside it. The
     shell's per-descendant record is the shell's own memory.
   - **No walk of every descendant per wakeup.** Today each `serve_wait` (`sh.rs:996-1008`, at most 20 ms apart while a job runs)
     makes a new port and binds every broker channel, signal channel, descendant and pump to it (`bind_served`, `:975-993`), and `serve`
     (`:953-969`) then polls every broker twice (`service_signal_notes` `:574`, `service_brokers` `:915-950`), every descendant
     (`reap_desc` `:893-902`) and, for each process, every descendant again for its root. Brokers are a `Vec` searched by pid
     (`drop_broker` `:868`, the signal target `:1104-1109`, `sigint_foreground` `:481`, `register_foreground` `:556`, `hangup_foreground`
     `:543`), and each spawn does `brokers.remove(i)`/`insert(i, ..)` (`:1201`, `:1213`). With 32 live a chain that was small; without
     the cap it is O(descendants) system calls a wakeup and quadratic for `xargs -P` or `make -j`. Replace it:
     - **One port for the shell's life** (`Shell.port`, made in `main` beside the other handles). Each object is bound once, when it is
       made, under a stable key: `KEY_BROKER | pid` for a spawn channel (READABLE, PEER_CLOSED), `KEY_SIG | pid` for a signal channel
       (READABLE), `KEY_DESC | pid` for a descendant (TERMINATED), `KEY_PUMP | n` for a pump, where the tags are the top bits of the key
       and `pid`/`n` the low 32. The binds are in `attach_broker`, the `desc` insert (`:1243`) and pump creation; the unbinds in
       `drop_broker`, `forget_desc` and pump removal. `bind_served` is deleted.
     - **`serve_wait(h, mask)`** binds `h` under `KEY_WAIT` (one-shot), waits on `Shell.port` with the same 20 ms deadline, unbinds `h`,
       and hands each returned packet to `dispatch(key, observed)`: a broker key serves that broker (`serve_broker(pid)`, the body of
       today's loop for one broker, still at most four requests); a signal key reads that broker's notes; a descendant key with
       TERMINATED runs `forget_desc(pid)`, and, if the pid is a root, `end_chain(pid)`; a pump key services that pump. `serve()` keeps
       only the work that has no object to wait on (none today; delete it if empty). A packet left over from a closed object (a key no
       table has) is ignored.
     - **`brokers: BTreeMap<u32, Broker>`** keyed by pid. `answer_spawn`/`serve_spawn` take the asker's pid, not an index; where the
       broker must be lent to `start_with` it is `remove`d by key and reinserted by key. `sigint_foreground`, `register_foreground` and
       `hangup_foreground` iterate `fg_pids` and look each one up (`brokers.get(&pid)`, and for hangup `brokers.get(&root)` too).
     - **`desc_by_root: BTreeMap<u32, BTreeSet<u32>>`** beside `desc`, kept by the `desc` insert and `forget_desc`. `end_chain(root)`
       takes `desc_by_root.remove(&root)`; the "dead root" test in `serve` becomes the TERMINATED packet of the root's own process
       (`KEY_DESC` for a descendant root, and the shell's existing wait for a process the shell started), checked with
       `desc_by_root.contains_key`.
     - These tables move into a pure `shell_core::chains::Chains` (brokers keyed by pid with a generic payload, `desc` and
       `desc_by_root`), so they are host-tested; `sh.rs` keeps the handles and system calls.
4. **The profile.**
   - Quota and grant fields:
     - `Quota { memory_mib: Option<u64>, processes: Option<u64> }`, with the `Default` impl deleted: a missing key is no limit.
     - Parse bounds: `memory_mib` from 1 to `u64::MAX >> 20` (so the pages fit), `processes` from 1 to `u64::MAX`.
     - `Grant.processes`: 1 to 65535 (the wire field).
   - Delete `MAX_PROFILE_BYTES`. The `data::Limits` byte cap for a profile becomes the text's own length; its depth limit stays (it bounds
     the recursion).
   - Split `valid_name` into three rules:
     - `valid_user_name`: 32 bytes, Linux's `useradd` and `UT_NAMESIZE`. Used for the `name` key (`:207`).
     - Program and shell names: `names::validate` (255 bytes, a file name). Used at `:233` and `:268`.
     - Volume names: `mounts::valid_name` (`:314`). QDEF3 lifts its length to 251.
   - Add `pub fn apps_limits(q: Option<&Quota>) -> [u64; 8]`, pure. It is the `apps` job's first-version record
     `[processes, threads, pages, jobs, objects, ipc_bytes, kernel_bytes, large_pages]`. Threads, jobs, objects and large pages are always
     `MAX`. With `M` = `memory_mib` and `P` = `processes`, each quota shape gives:

     | Quota | processes | pages | IPC bytes | kernel bytes |
     |---|---|---|---|---|
     | none, or `{}` | `MAX` | `MAX` | `MAX` | 0 (derived; none without a page limit) |
     | `M` only | `MAX` | `M * 256` | `M MiB / 8` | `M MiB / 8` |
     | `P` only | `P` | `MAX` | `MAX` | `P MiB` (1 MiB a process: a start's kernel stack, tables and records, T254) |
     | `M` and `P` | `P` | `M * 256` | `M MiB / 8` | `max(M MiB / 8, P MiB)` |

     - The eighth is OD213 (8)'s rule, applied to queued data as well, because it is kernel memory.
     - Products saturate at `u64::MAX - 1`, so a huge quota is a finite limit, never "none".
   - Add `pub fn program_account(q: Option<&Quota>) -> svc::Limits` (QDEF2 uses it):
     - `svc::Limits::NONE` without a quota (QDEF2 adds `NONE`; until then this ticket uses a local all-`u32::MAX` value);
     - with a quota that sets `memory_mib`, `held_bytes = min(memory_mib MiB / 8, u32::MAX - 1)` and
       `file_bytes = min(memory_mib MiB, u32::MAX - 1)`, the rest none;
     - with a quota of `processes` only, `NONE`.
   - `profile` gains a dependency on `svc`, a pure `no_std` crate; add it to `profile/Cargo.toml`.
5. **`session.rs`.**
   - The session job becomes `sys::NO_LIMITS`. `job_set_sched(session, 31, 0, 1024)` stays.
   - `apps` becomes `profile::apps_limits(who.profile.quota.as_ref())`, with no clamps.
   - `memfsd`'s job becomes `[1, MAX, MAX, 0, MAX, MAX, KERNEL_BYTES_DERIVED, MAX]`. Processes 1 and jobs 0 say "it makes no process and no
     job". A deny mask cannot say "no process but the one its parent made": it would bind `sessiond`'s own `process_create_in` (SYSCALLS.md
     "Creation policies").
   - Rewrite the comments at `:253-310`.
6. **`init.rs`.** Delete `SERVICES_LIMITS`; `services` becomes `NO_LIMITS`. Say why in the comment at `:1214-1217`: the root services are
   bounded by the machine, like every service.
7. **`memfsd`'s pool.** `POOL.file_bytes` becomes `u32::MAX`: the root account has no file-bytes limit of its own, so
   `memfs::Limits::max_bytes` (IOL7: half of RAM) is the one ceiling on all files together. Per-program limits remain only through a
   quota-derived account (QDEF2). The rest of `POOL` becomes `NONE` in QDEF2. memfs's own limits are IOL7's: this ticket does not touch
   `memfs::Limits`.
8. **`/proc/meminfo`.** `procd` reads the session job's limit in force and the room under it, KLIM9's two new JOB-topic words: `pages_in_force`
   (the smallest page limit of the job and its ancestors, or the machine's commit limit when none has one) and `pages_room` (the smallest
   `limit - usage` along the chain, and the machine's commit room), through `sys::job_usage(job, sys::Reading::PagesInForce)`, which returns
   `(pages_in_force, pages_room)` (KLIM9 section 4):
   - `MemTotal` and `CommitLimit` are the limit in force;
   - `MemFree` and `MemAvailable` are the room;
   - `Committed_AS` stays the job's usage.

   `memd::stat_for` uses the same reading: for `init`'s connection on `memd`'s own job (which then shows the machine), and for a scope whose
   job has no limit.
9. **`stream_proto.rs`.** Rename the test to `stream_budgets_with_256_objects_and_192_kib`, in its doc and in the suite's test list.

## Acceptance (written first; each fails today)

Host, `profile/tests/profile.rs` (the engineer runs it once, targeted):
- `allowance(None, None) == None`, `allowance(Some(8), None) == Some(8)`, `allowance(Some(4), Some(8)) == Some(4)`. Today it is a `u16`, so
  the test does not compile.
- A grant with `"processes": 300` parses. Today it is refused above 256.
- `"quota": {"processes": 8}` has `memory_mib == None`. Today it is 64.
- `apps_limits`, one assertion per row of step 4's table:
  - `apps_limits(None)` and `apps_limits(Some(&Quota { memory_mib: None, processes: None }))` are `[MAX, MAX, MAX, MAX, MAX, MAX, 0, MAX]`;
  - memory 32 only gives `[MAX, MAX, 8192, MAX, MAX, 4 << 20, 4 << 20, MAX]`;
  - processes 16 only gives `[16, MAX, MAX, MAX, MAX, MAX, 16 << 20, MAX]`;
  - both (32, 16) give `[16, MAX, 8192, MAX, MAX, 4 << 20, 16 << 20, MAX]`;
  - both (1024, 16) give `[16, MAX, 262144, MAX, MAX, 128 << 20, 128 << 20, MAX]`, where the eighth is the larger.
- `program_account`:
  - `None` and processes-only give `NONE`;
  - memory 32 (with or without processes) gives held 4 MiB, file bytes 32 MiB, the rest none.
- A 40-byte program name is valid, and a 33-byte user name is not. The 251-byte volume name is QDEF3's test.

Host, `shell-core` (`shell-core/tests/chains.rs`; written first, it does not compile today):
- `chains_find_and_forget_in_constant_steps`: `Chains` gains `pub fn steps(&self) -> u64`, a count of entries visited, always compiled.
  With 10 and then 5,000 descendants spread over 5 roots, looking up a broker by pid, forgetting one descendant and ending one root's
  chain of 3 each add the same number of steps at both sizes (the map's own work is not counted; a scan would be).
- `end_chain_takes_exactly_the_roots_descendants`: against a plain-list reference, random inserts and forgets (seeded), then
  `end_chain(r)` returns exactly the descendants whose root is `r`, and none remain in `desc_by_root`.

QEMU suite (behaviour that needs the kernel's job). Add `start_launcher_with_jobs_limited(processes, threads, pages)`, a variant of
`start_launcher_with_jobs` (`suite.rs:27129`) whose `programs` job has those limits. Then:
- **`a_launched_program_inherits_its_parents_limits`:**
  - Under 64 processes, `ctest fork bomb` with request 0 prints `forks 63 errno 11`. Today it stops between 16 and 255 at the 256-object
    quota.
  - Under 300 threads, the thread-spawn behaviour `job_limits_stop_a_thread_bomb` uses (`suite.rs:47859`) makes threads until `QUOTA` at
    exactly 299 beside its main thread. Today it stops at 128.
  - Under 40960 pages, `hog` (rt) is refused above 136 MiB. Today it is refused at about 128 MiB (the `rt` heap cap) or 136 MiB; it needs
    LLIM1.
- **`a_launched_program_may_not_make_a_job`:** a launched `crash` behaviour's `job_create(0, ..)` is `ACCESS_DENIED`. Today it is `QUOTA`.
  Add the behaviour to `crash.rs` if none fits: grep `job_create` there first.
- **`a_fork_bomb_stops_at_the_allowance`**, reworked to run under `start_launcher_with_jobs_limited(64, MAX, MAX)`:
  - request 3 prints `(2, 11)`;
  - request 40 prints `(39, 11)`;
  - request 0 prints `(63, 11)`: the parent's 64, inherited;
  - request `u16::MAX` prints `(63, 11)`: an allowance above the parent's is the parent's.
  - Update its doc.

QEMU shell tests:
- `scripts/uv5_sessions_test.py`: in `alice`'s session (`bootfs/etc/profiles/alice.json` and the seed copy, quota 32 MiB, 16 processes),
  run the steps moved out of s4e:
  - **`bomb`**: the process bomb is refused with `-15` at the quota, and the thread line matches `threads: \d+ then -15`.
  - **`hog`**: it is refused at no more than 32 MiB, the same figure on a second run, and `echo survived` works afterwards.
  - **`ipchog`**: it is refused, the same `queued` and `made N events` figures on a second run, and a pipeline (`echo a | cat`) works right
    after. The IPC refusal at 4 MiB (an eighth of 32) is new; today it stops at 192 KiB.
- `scripts/s4e_shell_test.py`:
  - Delete the `bomb`, `hog` and `ipchog` steps (`:348-391`); they moved.
  - Replace "four deep" (`:829-833`) with `busybox env` eight times then `busybox echo eight`, which prints `eight`. Today it fails at depth
    five with ENOSYS.
  - **Many descendants do not slow the shell.** Add `ctest spawnmany N SECS` (`libc/tests/c/`, beside the fork bomb): it
    `posix_spawn`s `N` copies of `busybox sleep SECS`, prints `spawned N`, and waits for them. The step runs `ctest spawnmany 100 30 &`,
    waits for `spawned 100`, times `busybox true` ten times at the prompt and asserts the slowest is under 1 s, then `kill %1` and asserts
    that `ps` shows none of the 100 within 3 s (the chain ends with its root). 100 stays under the 256 MiB machine's process backstop.
    Today the 33rd spawn is `QUOTA` (`SPAWN_LIVE`); without the cap and with today's polling, each of the shell's wakeups binds and polls
    all 100.
  - The `free` and `meminfo` step (`:915-919`) now asserts that `MemTotal` equals `CommitLimit`, that both are between 131072 and 262144 kB
    on the 256 MiB machine, and that `free`'s first figure equals them. Today they are 196608 kB, the session job's own limit.

## Tests and docs to update in the same PR

- The tests above.
- `profile` doc comments.
- `INVARIANTS.md` J7 (`:74`): "the root's is the server's 8 MiB pool" becomes "the root has no file-bytes limit of its own; memfs's
  `max_bytes` (IOL7) bounds all files together". If IOL7 merges first, keep its wording and change only the pool's part.
- `docs/reference/TEST-TOOLS.md`: the rows for `uv5_sessions_test.py` and `s4e_shell_test.py`, if they list the steps.
- `SYSCALLS.md`: nothing (no syscall changes; KLIM9 documents its words).
- Existing items:
  - T136 (10): strike the "multiplies the per-program job caps" clause.
  - T131 (4): add the dated note planned with this epic, if not already there.
  - T15 section 5: the note on the session job's object limit is already in place.

## Review and gates

Default review. No kernel code, so no lock census. About 800 to 1000 lines, half of it tests and the moved shell steps (the shell's port,
its keyed tables and `shell_core::chains` add about 300).
