---
id: WN2
kind: slice
title: "A user thread is made with its wait record, its own section and its set of kept calls, charged with the thread; a thread's first wait admits nothing"
area: kernel
horizon: long
complexity: M
change_risk: M
epic: signals
blocked_by: []
refs: [Q-FA9, SGN0, KT9, T177, T254, NR10, ORG4]
---

## Today

- A thread's observer record is taken at its **first blocking call** (`admit_caller`, `kernel/src/user/waits.rs:9-22`, called at
  `148`, `1006`, `1397`, `1451`), which also grows the section's room by one (`ObjsCx::obs_admit`, `kcore/src/observe.rs:3220-3238`).
  Either step can answer NO_MEMORY. The table itself is made at boot with a record for every kernel-stack slot
  (`kernel/src/user/mod.rs:373-378`).
- The thread's record is charged for a `Section` (`kernel/src/thread.rs:316-333`) that no thread holds.
- The set of kept calls is boxed at the first park (`thread.rs:2907-2922`); no memory drops the call (`waits.rs:1474-1481`).

The futex node is the precedent: made with the record so that no futex call allocates (`thread.rs:233-238`).

## The change

1. **`Prepared`** (`thread.rs:1647-1651`) gains three fields, made in `prepare_user_thread` (`1653-1659`), each failure answering
   `None` (the callers answer NO_MEMORY with nothing changed, `proccalls.rs:497-505` and the `process_start` path):
   - `obs: ObsHold`, a guard over a record index from `Shared::recs().pop_free()`; its `Drop` pushes the index back. `None` from the
     pop is NO_MEMORY (not reachable: one record per stack slot, and the stack was just admitted; debug-assert).
   - `sec: FBox<Section>` from a new `Section::new_own()`: `Section::new()` with `own_of_thread = true` (a new field), and room
     reserved once for `OWN_NOTES = 4` entries in `ans.gone` and in `ans.release`. No room for thread ids or ports.
   - `calls: FBox<ParkedSet>`.
2. **`spawn_prepared`** (`thread.rs:1662-1689`), before `register_kthread` publishes the record: the section goes into a new
   `ThreadRec` field `own_sec: UnsafeCell<Option<FBox<Section>>>` (touched only by the thread itself, as `dying_get`/`dying_put` are);
   the parked set into the user part beside the spares (`part.set_calls(..)`, next to `set_spares`, `1676-1679`); the record index into
   `ThreadRec::obs_rec` (`thread.rs:181`).
   The record is bound to the thread where its id is known and before the thread can run: `recs.set(rec, Rec::fresh(tid))`,
   `set_matched(rec, 0)` and `obs_counters().threads += 1`, which is the body of `Shared::obs_admit` (`observe.rs:630-636`) after
   its pop. Split that function into `obs_take() -> Option<u32>` and `obs_bind(rec, tid)`. Bind in `register_kthread`'s body, where the
   id is assigned, for a record whose `obs_rec` is set.
3. **Accessors** in `kernel/src/thread.rs`: `own_sec_take() -> Option<FBox<Section>>` and `own_sec_put(FBox<Section>)`, interrupts
   off, the calling thread's record only. WN3 is the first user.
4. **Retirement** is unchanged in place (`lifecycle.rs:1087-1094`): the record is retired at the thread's end. The own section and
   the parked set are dropped with the record and the user part.
5. **Delete `admit_caller`** and its four calls. `thread::obs_rec(me)` is then always `Some` for a user thread: the `None` arms in
   `register_wait_kind` (`waits.rs:63-66`), `register_port_wait` (`1079-1082`) and the three hot fallbacks (`hot.rs:1641`, `1956`,
   `2062`) become `debug_assert!` plus the fallback they have. Fix the module comment at `hot.rs:17`.
   `ObjsCx::obs_admit` stays for the host tests and for the kernel thread's own wait (`kobjects.rs:124-135`), which admits and
   retires around its wait as today.
6. **`park_call`** (`thread.rs:2907-2922`) returns `Option<ParkedRef>`, with no error; the no-memory arm at `waits.rs:1474-1481`
   goes.
7. **Charging.** Add to the compile-time sum at `thread.rs:323-333`: `charged_bytes` of the two rooms (4 x 32 and 4 x 16 bytes) and
   of `size_of::<ParkedSet>()`. If the sum passes `KERNEL_THREAD_BYTES`, raise it and `THREAD_RECORD_BYTES` (`job.rs:45`, `63`) by
   the same amount and update `ksys/tests/record_bytes.rs`. The charge is the creating job's, as the rest of the record is.

## Documents, same PR

`SYSCALLS.md` line 797: the sentence "NO_MEMORY (nothing changed) when the kernel cannot make the thread's wait record ... before
anything is sent" is replaced by "A thread is made with its wait record: no wait admits anything." (The entry's own refusal goes in
WN3.) `thread_spawn` and `process_start`: NO_MEMORY also covers the record, the section and the set. `INVARIANTS.md`: a user thread
has an observer record from before it first runs until it ends.

## Not to do

Do not index records by stack slot (a second identity for a record; not needed). Do not move kernel threads onto this path. Do not
use the own section yet (WN3).

## Acceptance

- **Host, `ksys/tests/spawn_calls.rs`:** `a_spawned_thread_has_its_wait_record_before_it_runs`;
  `a_refused_spawn_gives_its_wait_record_back` (free count equal before and after).
- **Host, `ksys/tests/allocfail.rs`:** the `thread_spawn` and `process_start` scenarios still end OK or NO_MEMORY with clean audits
  at every N.
- **Host, `ksys/tests/record_bytes.rs`** holds with the new sum.
- **Suite, `-smp 2` and `-smp 4`:** `a_threads_first_wait_admits_nothing` (under `fault-alloc`, arm at N = 1 persistent around a
  first `futex`-free `object_wait` with a 1 ms deadline: before this ticket NO_MEMORY, after it TIMED_OUT or the entry's refusal
  only; the test accepts exactly what WN3 will tighten and says so); `kernel_records_are_charged_for_what_they_hold` passes;
  `a_kept_call_is_kept_with_the_heap_refusing`.
- One lock-census boot. **Fable review, own PR.**
