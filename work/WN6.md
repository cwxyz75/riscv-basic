---
id: WN6
kind: slice
title: "channel_call after its request is sent: the wake makes its room once and never waits; a refusal keeps the call"
area: ipc
horizon: long
complexity: H
change_risk: H
epic: signals
blocked_by: [WN3]
refs: [Q-FA9, Q-WN6, SGN0, SGN2, CALL2, CALL3, OD421, OD451, T354]
---

**Q-WN6 is answered (a)** (OD474).

## Today

`channel_call` and `channel_call_resume` make a message or install handles, so their entry may refuse (before anything is sent):
that stays. After the request is sent the caller sleeps with its section's rooms given back, and on waking makes them again in a
loop that waits for memory (`awake`, `waits.rs:27-41`, at `1641` in `call_sleep`). The rooms are needed: taking a reply can note up
to 253 references and 253 removed handles (`kcore/src/ipc.rs:3265`, `3455`, `3558`). Since WN2, keeping a call cannot fail.

## The change

1. **`awake` becomes `refit_once(objs) -> Result<(), NoMem>`**: `Ok` for an own section; otherwise one `obs_awake()`, no collector
   kick, no window, no sleep. The loop and its counters go.
2. **`call_sleep`** (`waits.rs:1622-1642`) returns that result. In `call_reply` (`1577-1617`), on `Err`:
   - a killed caller: as today (the call ends in the thread's teardown);
   - otherwise the call is **kept**: `ksys::channel_call_park(&mut cx.objs(), call)` (as at `waits.rs:1606`), then the reply is
     `Err((Status::NoMemory, None, None))`. `call_finish` (`1464-1492`) then parks it in the thread's set and the call's id is
     answered in `a3`, exactly as for INTERRUPTED after the server read the request.
   The request is not withdrawn and nothing of the reply is taken, so no note is made on this path. The engineer confirms that
   `channel_call_park` and `call_finish`'s kept arm make no reference or removed-handle note; if either does, stop and report.
3. **`channel_call_resume`** (`waits.rs:1380-1405`) is unchanged in shape: its entry may refuse (nothing changes, the call stays
   kept), and its wake uses the same `refit_once`.
4. **`forget_wait`** (`waits.rs:44-50`) and **`port_block`** (`1000-1034`) call `refit_once` and ignore `Ok`. They run only on own
   sections since WN3; debug-assert it.
5. **The hot path's cold end of a call** (`Out::CallCold`, the `new_patient` there): `CallCx::new()`; on NO_MEMORY the same keeping
   as step 2, through `finish_without_cx`'s existing route for a call that cannot get a section, extended to park instead of end.
6. Delete `Section::idle`'s callers that are now dead, and `obs_idle` if `kobjects.rs:159` is its only caller left (it is not a
   system call; keep it there).

## ABI and documents, same PR

`SYSCALLS.md`, `channel_call`: "NO_MEMORY with a call id in `a3`: the request was delivered and the call is kept; the kernel had no
room to take the reply. `channel_call_resume` takes it." This is a new meaning of an existing status with an existing register:
**ABI minor, 41.2**, added to the version paragraph. libc's caller of `channel_call` (SGN2's restart path) treats it as it treats
INTERRUPTED with a kept id and resumes; a daemon's `falloc` path reports NO_MEMORY upward and resumes or abandons at its choice.
CONCURRENCY rule 4's "not met yet" clause and KERNEL-V1-SPEC change by the owner-approved text only (Q-FA9's draft).

## Not to do

Do not hold reply rooms across the sleep. Do not retry the refit. Do not end a call whose request was read for want of memory.

## Acceptance

- **Host, `ksys/tests/wait_calls.rs`:** `a_call_whose_wake_is_refused_is_kept_and_resumes` (the reply, with two handles, is taken
  whole by the resume; nothing leaked; the server sees one request).
- **Host, `ksys/tests/allocfail.rs`:** the `channel_call` scenarios: at every N the reply is OK, NO_MEMORY before the send (server
  saw nothing), or NO_MEMORY with a kept id (server saw one request, resume succeeds once the arm is off). Never a lost request, never
  a second request.
- **Suite, `fault-alloc`, `-smp 2` and `-smp 4`:** `a_call_never_waits_for_memory_after_its_reply_came`: the caller is armed
  persistent at its wake; it returns within the test's bound with a kept id (before: it does not return while armed).
  `five_kept_calls_end_the_oldest` still passes.
- **Negative control:** feature `fault-wake-waits-for-room` (the old loop) fails the first suite test by timeout.
- One lock-census boot. **Fable review, own PR.**

The spec text for the owner's approval is `docs/records/spec-draft-2026-12-29-wait-guarantee.md`.

## Blocker (2026-12-30): the stop condition is met; no code is written

Found by reading `epic/signals` at d22796e9.

1. **`call_finish`'s kept arm makes references.** A fifth kept call ends the oldest (`waits.rs`, `call_finish`: `thread::park_call`, then
   `ipc::call_end`). `ipc::call_end` puts each handle of the oldest call's unread reply (up to `MAX_MSG_HANDLES`) on `Answer::release`
   (`ipc.rs`, `call_end`), then `release_noted` gives them up. After a refused refit the section has no room for them (`Section::idle`
   freed it), so the references would be lost. `channel_call_park` itself makes none.
   *Proposed:* end the evicted call with a `call_end` over `Kobjs` that uses `release_each` (`ipc.rs`, as `abandon_through` does):
   `release_later` for each entry, on the call's dying list, with no note room.
2. **`channel_call_park` keeps only a call whose reply is staged** (`call_keep`: state `Replied`, not held). Step 2 assumes the wake is the
   reply's. It may also be an interrupt, the deadline, the peer closing, or another read holding the reply. Step 5 is the same, and more so:
   `call_cold` takes its context before the wait (`CallCold` is reached on an interrupt, a mark or the deadline, with no reply), so a
   refusal there has nothing `channel_call_park` can keep.
   *Proposed:* refit only when there is a reply to take. Ends with no reply (PEER_CLOSED, NOT_DELIVERED, INTERRUPTED with the id,
   TIMED_OUT) make no note and need no refit, except the end of a timed-out call that a reply reaches late (`call_end` frees it:
   the route of 1). `call_cold` waits on the thread's own section (`CallCx::own`), which nothing refuses, and takes a section with rooms
   only for the take; refused, it keeps the call as in step 2.
3. Smaller: `awake` has a third caller the ticket does not name, the kernel end's wait (`kobjects.rs`, a kernel thread on
   `CallCx::kernel`). It takes no reply; it can ignore the result.
