---
id: KLIM2
kind: slice
title: "CPU-clock timers: buckets indexed by subject and deadline, each timer charged to its job, no system-wide MAX_CPU_TIMERS"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: kernel-limits
blocked_by: []
refs: [KLIM0, OD406, OD407, OF2, K19, OD265, SIG4, KW1, docs/reference/CONCURRENCY.md]
---

**What.** Timers armed on a CPU clock are no longer capped at 256 for the whole system (OD407 (2)). Each timer pays for its places in
the CPU list when it is made, as `KernelBytes` of its job. The work an expiry does is logarithmic in the number of timers, with batch
bounds as fixed as today's. SIG4 part 5 (per-process `ITIMER_PROF` and `ITIMER_VIRTUAL`, `CLOCK_*_CPUTIME_ID`) needs this.

## Today

- `MAX_CPU_TIMERS = 256` (`kcore/src/timer.rs:52-54`). Its doc calls it "a stand-in for a per-job quota" and the bound on an expiry's
  work.
- The buckets are pre-sized: `CpuBucket::with_room` makes `Vec::with_capacity` (`:1061-1076`) of `CPU_BUCKET_ROOM = MAX_CPU_TIMERS/64`
  (`:1081`), in 64 buckets (`:1078`).
- `admit` refuses past 256, which is QUOTA (`:1130-1160`); `audit` checks the cap (`:1428`).
- Work linear in a bucket's size:
  - `rearm` (`:1180-1193`) takes the minimum over every entry filtered by subject;
  - `scan` (`:1316-1344`) visits every entry;
  - `gone` (`:1347-1388`), `leave` (`:1196-1211`) and `sync`'s `find` (`:1240`) are linear too;
  - a `scan_all` hit visits every bucket (`:1290-1298`).
- SYSCALLS.md `timer_set` (`:1852`) says "QUOTA (more than 256 timers already wait on CPU clocks, `kcore::timer::MAX_CPU_TIMERS`…)".
- Tests: `kcore/tests/cpu_clock_model.rs:25,682-735` pins 256.

## The design

### 1. Buckets indexed by subject and deadline

Replace `CpuBucket.ents: Vec<CpuEnt>` with three maps. `kcore::fmap::FMap` allocates only in `reserve`, and its removal never
allocates (`kcore/src/fmap.rs:1-10`).

**The three maps.**
- `by_due: FMap<(Subject, u64 /*wait*/, ObjId), u64 /*gen*/>`: armed records, ordered by subject and then deadline. Derive `Ord` for
  `Subject` and `ObjId` where missing.
- `popped: FMap<ObjId, (Subject, u64 /*gen*/)>`: records an expiry has taken and the raise has not yet synced. Today such a record
  waits in place with `wait = NEVER`.
- `where_: FMap<ObjId, (Subject, u64 /*wait*/)>`: where each listed timer is, for `leave` and `sync`.

**Operations.**
- `rearm(subject)`: the first key at or after `(subject, 0, ObjId::MIN)`, O(log n).
- `scan` for a subject the hit names: take the keys in `(subject, 0, MIN)..=(subject, now, MAX)` in order, at most `out.len()`. Move
  each from `by_due` to `popped`, and update `where_`.
- The raise's `sync`:
  - takes the record out of `popped`;
  - if the timer is armed again, puts it back in `by_due`;
  - if it is disarmed, removes it from `where_`.
- `gone(subject)`: removes the subject's key range from `by_due` (and `popped`, through `where_`), at most `out.len()` a call, as
  batched today.
- `leave` and `sync`: find the record through `where_` in O(log n).

**Room.** `promise`, at `timer_set` on a CPU clock (allocation is allowed there), reserves one entry in each of the three maps
(`FMap::reserve`). The room stays reserved while the timer is listed. A move between `by_due` and `popped` therefore never allocates.
If the room cannot be made, the answer is NO_MEMORY with nothing changed, as today.

**`scan_all`** is a hit with no subject: a full batch, an alarm already passed, a hart going offline.
- It becomes a cursor walk. The CPU list keeps `scan_cursor: AtomicU64` (bucket in the top 8 bits, then the last subject visited).
- One interrupt visits the first keys of at most `SCAN_SUBJECTS = 64` subjects (each O(log n)) and pops what is due.
- If the walk is not finished, the hit stays `all` and the interrupt arms again at once. Today's "the batch was full" path already
  does this.

The work of one interrupt is O((BATCH + 64) · log n): constants times a logarithm. KW1's class for the timer interrupt stays
`capped(BATCH)`.

### 2. No count cap

- Delete `MAX_CPU_TIMERS` and `CPU_BUCKET_ROOM`, and the comparison against the cap in `admit`/`unadmit`.
- `count` stays, as a statistic and for the audit.
- `with_room` goes; buckets start empty.
- `audit` checks that:
  - the three maps agree;
  - each record is in the bucket its subject hashes to;
  - `count` equals the entries plus the promised places.

### 3. The charge

`timer::record_bytes()` (`kcore/src/timer.rs:1010`) adds `fmap::entry_bytes` for one entry of each of the three maps, from their key
and value sizes: a few hundred bytes.
- Every timer object pays it from its creation, armed or not, as it pays its room in each hart's queue today.
- It is charged as `KernelBytes` to the timer object's job through the existing `record_bytes` path (`kcore/src/ipc.rs:1105`).

So the CPU timers a job can arm are bounded by its kernel bytes, and the machine's by the objects backstop. The QUOTA at `timer_set`
goes; a QUOTA at `timer_create` comes from kernel bytes, as for any object.

## Acceptance check (written first)

**Host, `kcore/tests/cpu_clock_model.rs`:**
- `ten_thousand_cpu_timers_arm_and_fire`: 10,000 timers over 100 threads and 10 processes arm and fire as the model expects. Today the
  257th `set_cpu` answers QUOTA.
- `expiry_work_does_not_grow_with_timers`: count the map operations of one subject's expiry with 100, and then with 10,000, timers armed
  on other subjects. The count is at most `BATCH + 2·log2(n)`. Today `scan` is linear and the count grows with n.
- `scan_all_is_bounded`: with 1,000 subjects, one `all` hit visits at most 64 subjects and leaves the cursor where it stopped.
- The cap test at `:682-735` is rewritten as `timer_create_is_quota_at_the_jobs_kernel_bytes`.

**Suite:** `cpu_timers_are_limited_by_the_jobs_memory`.
- A child job with a small kernel-bytes limit creates CPU timers until QUOTA.
- In the suite's own job, 1,000 CPU timers arm and fire. Today the 257th fails.

## Tests and documents to update in the same PR

- `kcore/tests/cpu_clock_model.rs`.
- SYSCALLS.md:
  - `timer_set` (`:1852`): the QUOTA clause goes; NO_MEMORY stays;
  - `timer_create`: the record bytes it pays.
- INVARIANTS: the OF2 and K19 rows say a bucket's work is logarithmic and an expiry is batched.
- TEST-TOOLS.md: the rows for the model tests.

## Review and gates

Fable review, in its own PR. Lock census: **yes**. There is no new class, but `promise` now reserves in three maps under the bucket's
`CPUTIMERS`, and the interrupt's takes change shape. Size: 700-1,000 lines.
