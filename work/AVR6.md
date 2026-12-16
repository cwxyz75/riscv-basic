---
id: AVR6
kind: slice
title: "async-vmo 6 (runs second): every state of a swap read and of a room wait ends by an event or is NO_MEMORY at once; the pager wait's tick is deleted"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: async-vmo
blocked_by: [AVR1]
refs: [AVR0, AVR1, AVR2, OD417, OD254, OD192, T324, T354, T370, KERNEL-V1-SPEC, CONCURRENCY, INVARIANTS]
---

**What.** The third thing the pager wait's 10 ms tick polls for (AVR1 has the other two): a read of a page out on swap that cannot
start. Today (`kernel/src/user/pagers.rs`, `pager_wait_page`): a waiter of a swap area's page whose tick finds something unsent
(`pager_wait_tick` returns true) runs `swap_pass(IDLE_BATCH, IDLE_STEPS, ..)` and `pager_flush`, every 10 ms, for as long as it waits.
After this item no pager wait has a deadline, and `TICK_NS`, `ksys::pager::pager_wait_tick` and that `swap_pass` call are deleted
(OD417; KERNEL-V1-SPEC's third amendment of 2026-12-16, item 3). Names are as on `epic/libc-limits` at 4886fd20.

## The states and their events

A waiter (a thread; from AVR2 on, a read request too) of page P of VMO V, out on swap in area A. `kcore::swap::in_begin` says which
state it is in (`Fetch`); the room wait is `swap_make_room`'s (`ROOM_VMO`).

| # | State | The event that ends it | Runs in | Exists today? |
|---|---|---|---|---|
| S1 | The read is in A's window, its request not written: the swap pager's channel was full (`Started`, write refused) | The swap pager reads its channel: AVR1's mark, then `pager_flush` writes it | the swap pager's thread, after its read | AVR1 |
| S2 | The read is in flight (`Started` and written, or `Joined`) | `swap_done`: `swap_answer` ends the page's waiters (brought or gone: look again; failed: the status) | the swap pager's thread | yes |
| S3 | No window page of A is free (`NoWindow`): each holds a read or a write | Any answer on A frees one: `swap_answer`'s flush begins the oldest read not begun (the index's unsent list). If none of the window's requests is written, that is S1 | the swap pager's thread | yes |
| S4 | No frame (`NoFrame`), and a write-out is in flight in some area (queued before, or by the pass run at entry) | That write's answer (`out_done` frees its frame). **The answer flushes every area marked starved**, not only the one it came on | the swap pager's thread | part: today it flushes its own area and ends the room waits; another area's read waits for its tick |
| S5 | No frame, no write in flight in any area, and the pass at entry queued none | None: the machine is out of memory now. **The waiters of the page are ended NO_MEMORY at once** (a fault takes its exception, a call returns it, a request's outcome is it) | whoever found it | no: today the tick runs the pass again for ever |
| S6 | A room wait (`ROOM_VMO`, `swap_make_room`): a thread found no frame and queued write-outs | A write's answer, or an area's death (`wake_room`); with nothing in flight, NO_MEMORY at its begin | the swap pager's thread | yes |
| S7 | Any of these, and A's pager dies or is destroyed | The close of its channel's last reader (AVR1): PEER_CLOSED; `swap_died` undoes the I/O and ends the room waits | the closer | AVR1 |
| S8 | Any of S1, S3, S4, and the page stops being out on swap or its VMO goes (decommit, shrink, destroy, a read another waiter's flush began) | The call that takes the page's slot away ends that page's waiters through the index's range (AVR1) with "look again", as a pager VMO's shrink does (`pager_shrunk`) | that call | **verify**: `Fetch::Gone` is found today only at the next flush |

**Entry to S4 or S5** (a waiter's begin, or a flush, finds `NoFrame`):
1. set A's **starved** mark (an atomic in the areas' table, `SeqCst`) under A's pager's `OBJ`;
2. queue write-outs: a thread beginning its own wait, and a creating call's first step (AVR2), run one `swap_pass(IDLE_BATCH,
   IDLE_STEPS, ..)` themselves, as the tick did; any other finder (a flush in the swap pager's thread, a later step of a request)
   queues the memory worker's once-only unit `SWAP_STARVED`, which runs the pass and then flushes the starved areas, lifted to the best
   starved waiter's priority by `deferred`'s `Lift` (CONCURRENCY rule 3: one known thread does it, so it inherits);
3. then load the count of write-outs in flight in all areas: non-zero is S4; zero, with the pass having staged none, is S5.
An answer to a write lowers that count (`out_done`), **then** loads the starved marks and flushes each marked area (the areas' table
is `AREAS` entries, a fixed handful: `capped(AREAS)`); a flush that begins the last starved read of an area clears its mark. Store
then load on one side, change then load on the other: one of the two sees the other, so a starved read is never left with its event
past. A flush that finds `NoFrame` again (another thread took the frame) is a new entry.

The room wait's `SWAP_RETRIES` and `retry_after_reclaim` are T354's and are not touched.

## What is deleted

`TICK_NS`; the deadline of `pager_wait_page`'s sleep for swap pages and room waits (AVR1 took it off the others); the loop body after
the sleep (`pager_wait_tick`, the collector kick it made for KLIM7, which moves to the death in AVR1's close, and the `swap_pass` and
flush); `ksys::pager::pager_wait_tick`; `has_unsent` if nothing else reads it. The wait is: register, flush, sleep until the node has a
result, the process is ending, or (in a call) the thread is interrupted.

## Work classes and locks

`swap_done`: `const` + `capped(window)` (the flush of its area) + `capped(AREAS)` (the starved areas); the `SWAP_STARVED` unit:
`sliced(pages, IDLE_BATCH)` with a preemption point a pass; a wait's entry: one pass, as the tick's. Locks: a pager's `OBJ`, the
page's family `VMO` under it, and what `swap_pass` takes today; the starved marks and the in-flight count are atomics (the docs check's
table). **No lock with one instance is taken on any wake path; no new lock class.**

## Acceptance check (written first)

**The first step is to verify the table**: one test per state, written against today's kernel with the tick disabled by a test
feature (`TICK_NS` infinite), each showing either that the event already ends the state (S2, S3, S6) or that the wait stalls (S1
before AVR1, S4 across areas, S5, S8). A state found that is not in the table, or a state whose event cannot be made (nothing in the
kernel changes when it should end), is **not** given a timer: stop that part, write a `kind: decision` item for the owner with the
state and the options, and finish the rest.

1. Host, `kcore/tests/swap_events.rs`: a reference machine (frames, a window, areas, writes and reads in flight, waiters) driven by
   seeded events in every order (answer, death, decommit, frame taken by a stranger, channel read); the real rules agree on who is
   ended, with what, and **no waiter is left that no pending event will end** (checked after every step: each waiter is in a state
   of the table whose event is pending, or ended).
2. Host, `kcore/tests/swap_starved_loom.rs` (loom): the entry's mark-then-load against the answer's lower-then-load;
   `ksys/tests/swap_events.rs` (shuttle): waiters, a swap pager answering, a stranger taking frames, an area dying; waits have no
   deadline, and a schedule where one never ends is the failure.
3. Suite (the test is the swap pager, as the swap tests are; none sleeps):
   - `a_swap_read_waits_for_its_window_page`, `a_swap_read_waits_for_a_frame_a_write_frees` (two areas: the write is answered on the
     other one), `a_swap_read_with_no_frame_and_nothing_in_flight_is_no_memory` (a fault takes the exception with NO_MEMORY; a
     `vmo_read` returns it; nothing is left registered: the READ_REQUEST and pager diagnostics show no waiter),
     `a_decommit_ends_the_wait_for_a_swapped_page`;
   - `committed_memory_beyond_ram_survives_on_swap` and the other swap tests unchanged, at 256 MiB.
4. `grep -rn "TICK_NS\|pager_wait_tick" kernel ksys kcore` finds nothing.
5. Mutation checks (PR description): flush only the answering area (the two-area test stalls and the shuttle model fails); load the
   in-flight count before setting the mark (loom); keep a waiter in S5 (the model's "no pending event" check).

## Documents in the same PR

SYSCALLS (the user-copy status table's `NoMemory` row gains this state; `swap_done` and `swap_attach`'s text; the work classes),
INVARIANTS (PG1 and the swap rules: no wait on a pager has a deadline), TEST-TOOLS, the docs check's atomics table.

## Review and gates

Fable, own PR, 700 to 900 lines. Lock census and the one-hart kernel-shard boot before the PR is opened (wake paths move), said in the
PR. At most two targeted boots besides. If the starved state shows in T370's loop (AVR1), say so in T370.
