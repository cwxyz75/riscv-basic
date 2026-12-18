---
id: NR0
kind: slice
title: "The no-retry epic (umbrella): no system call returns RETRY; a call held off waits for the named call holding it off, lending it priority, and the kernel makes it again; status -16 is deleted"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: no-retry
blocked_by: []
refs: [OD419, OD420, OD421, CALL1, OD261, OD283, OD284, OD291, OD201, T354, T306, T335, T372, KERNEL-V1-SPEC, SCHED-SMP-SPEC, CONCURRENCY, INVARIANTS, SYSCALLS, KW1, AC6]
---

**Purpose.** The owner ruled on 2026-12-12 that no system call returns RETRY or anything like it (CONCURRENCY.md rule 1, T354). On
2026-12-17 the owner settled the questions this epic would otherwise raise (OD419):

- KERNEL-V1-SPEC and SCHED-SMP-SPEC are amended, both dated 2026-12-17, in the PR that filed this epic. Engineers do not touch either
  spec again.
- A call that overlaps a range a REPLACE is clearing waits for the REPLACE to end, then is judged against the result (Linux's order).
- **The status RETRY (-16) is deleted from `abi`.** -16 is never reused.
- SHOULD_WAIT stays "would block". The audit found two uses that really mean "call again", and NR7 and NR8 fix them.

Read `docs/reference/CONCURRENCY.md` before any ticket. Every ticket here adds a wait or changes one.

## The one pattern

Most RETRYs today are answers to "another call is in the middle of something on this object". Every such RETRY becomes the same
three steps. The model is the walks' fence (OD284: `kernel/src/user/fence.rs`, `kcore/src/fence.rs`, `ksys/src/fence.rs`,
`fence_restart` in `kernel/src/user/trap.rs`).

1. **The holder is named.** The call that holds an object or a range off records its thread in the object, in the same hold that
   puts the mark up. Today only walks do this (`Vmo::walker`). A range call on a VMO and an unmap or REPLACE on an address range
   record nothing.
2. **The refused call sleeps on that holder, lending it priority.** It joins an intrusive wait list kept in the held object itself
   (the VMO's family cell, or the target address space's cell), under the lock it already holds. In that same hold it checks the
   holder's end counter and calls `donate(me -> holder)`. Nothing is allocated and no list is scanned beyond the object's own.
3. **The holder's end wakes exactly its sleepers.** It bumps the end counter of the object it held, then wakes that object's
   sleepers in batches of 16 with no lock held, each sleeper taking back its own lend. The kernel then makes the refused call again
   from its saved arguments (`dispatch_and_retry`). The caller never sees the refusal.

This is not a retry loop. Each remake follows a named, bounded piece of work that ended. A remake that is refused again waits again,
for a call that is itself bounded (KW1). As the fence's restarts already are (OD284 (5)), remakes have no cap. A kill ends the wait
(the thread ends), and so does the object's destruction (the remade call then answers what a call on a destroyed object answers).

**Antipatterns that are out of bounds in every ticket** (the owner's list of 2026-12-15; reviewers check each):
- no scan of a whole class of objects (every thread, every process, every VMO, every region of a space, every op in flight), and no
  scan of an unbounded list on a per-call path;
- no global atomic written on a per-call or per-event path (NR2 removes one, `WALKS_ENDED`);
- no single-instance lock on a per-call path;
- no sleep, poll, timeout or backoff as the end of a wait;
- no wake-all: a holder wakes only the threads it held off;
- no work under a lock that grows with a caller-chosen size.

## Tickets

| Ticket | What | Blocked by |
|---|---|---|
| NR1 | A page of a pager's VMO: the kernel waits for it and makes the call again (`pager_after_call` moves into the remake loop); `channel_call`'s and `channel_reply_wait`'s "RETRY with no need" holes are closed | AVR1 |
| NR2 | A VMO held by a range call (decommit, shrink, memory-pressure drop) names its holder; a refused call waits for it like the fence; one holder per VMO at a time; the global `WALKS_ENDED` becomes a per-VMO end counter | VID0 |
| NR3 | `pager_supply` whose destination is held after some pages moved waits inside the call and resumes from where it stopped | NR2 |
| NR4 | `vmo_create_child` SNAPSHOT: prepared for both choices, the attach picks the one that applies; the attach rechecks the source's holder | NR2 |
| NR5 | An address space names the calls in flight on its ranges (an unmap, a REPLACE); unmap, protect and REPLACE wait for the one holding their range; a killed unmapper ends its hold | — |
| NR6 | A REPLACE reserves its whole range: a map, a clone or a fault that meets it waits for the REPLACE's end; the refault ring, `REPLACE_RESTARTS` and `replace_reclear` are deleted | NR5 |
| NR7 | `futex_lock_pi` and `futex_unlock_pi`: the shared-owner recheck goes (writability is read from the VMO's mapping index), and the settle limit's SHOULD_WAIT becomes a retry inside the kernel | — |
| NR8 | A channel end's READABLE counts only messages a read can take, so a second reader never meets READABLE with SHOULD_WAIT; the SHOULD_WAIT audit is recorded | — |
| NR9 | `abi::Status::Retry` is deleted; the kernel's remake is keyed on the posted need; all user-space RETRY handling, libc's `again` and the suite's `retrying` go; reference docs and the ABI version follow | NR1-NR8 |
| NR10 | A futex sleeper is queued with no allocation (a node in the thread record, the key's queue in its waiters' nodes, PI waiters in a two-level priority list): no futex call answers NO_MEMORY, so no user-space lock spins | NR7 |
| NR11 | An open of a system service waits in the registry until the service publishes (Fuchsia's way); rt names the system services; every connect back-off in rt, libc and the system programs goes | — |
| NR12 | rt: a write refused for quota or memory fails at once; a held reply refused that way gets an error reply; local services get no backstop deadline; `rt::net` takes "no deadline"; `rt::direct` stops swallowing INTERRUPTED; libsys's shims are pinned by a test | CALL1, NR1 |
| NR13 | libc: `fork` waits for exiting threads instead of retrying; named semaphores are published whole; `waitpid` (a new RESUMED process signal) and `sigwait` wait for events; socket calls get no libc-made deadline or EAGAIN; `getrandom` follows Linux and rngd stops blocking its loop | NR11, CALL1 |
| CALL1-CALL4 | `channel_call` by out-of-band reply ids (OD421): the call record, `channel_reply`, CALLER_GONE, withdraw and resume of interrupted calls; local clients stop resending and the request-id machinery goes. CALL1 is their umbrella (FZ1 waits on it) | see CALL1 |

**Place in the sequence** (`docs/records/epic-sequence-2026-12-17.md`): third, after `vmo-ids` and `async-vmo`, which NR1-NR4 wait for. Its user-space deletions
(CALL4, NR9, NR11-NR13) must merge before `falloc-core` converts `rt`, `svc` and `proto`.

**Order.** NR5, NR7, NR8 and NR11 can start at once. NR1 waits for AVR1, which rewrites the pager wait it calls. NR2 waits for VID0
(VID1 changes `FenceSleeper` and `PagerNeed` to `VmoRef`). NR10 follows NR7, which edits the same PI code. NR12 and NR13 wait for CALL4,
which removes the halfway resends in the same client functions. CALL2 can start at once; CALL3 and CALL4 follow it. NR9 is last among the kernel tickets; NR12 and NR13 may land after it.

**User space (NR11-NR13), added 2026-12-17 after a survey of libc, rt and libsys** (OD420). The rule for deadlines there, in the
owner's words: "network communications are not reliable; timeouts are a fact of life. We are specifically trying to avoid retries just
to connect to the network service, but timeouts on network calls need to be allowed", and "These shouldn't require any special handling
behind the scenes in rt (or libc) because the general form of syscalls (like POSIX) will already be build around the possibility of
timeouts". So:
- a deadline is allowed where the result depends on something outside the machine (a network peer, DNS, a device's own answer);
- a call to a service on the machine has no backstop deadline: it waits for its reply or ends on PEER_CLOSED;
- a deadline the program passes is always honoured;
- rt and libc add no deadline and no retry of their own.
libsys was checked: its wrappers are plain `li a7, N; ecall; ret` shims, and NR12 adds the test that keeps them so.

**Kept in T354, not this epic.** These are the kernel's own retries and waits after a refusal for room. They return no RETRY, and T354
keeps them: `help_after_refusal`, `retry_after_reclaim`, `swap_make_room`, `room_restart`, `hart_change`, `wait_move`, the collector's
10 ms sleep, `wait_prepared`'s 1 ms poll, and the IOMMU's timed waits. The owner will plan them separately.

**Already gone, for the record** (T372, PR #1183): the eight-restart RETRY of a large map, a large clone and a large stack
(`ksys/src/rounds.rs`). SYSCALLS.md:427 and :1242 still describe it. NR9 corrects them, or whichever ticket edits those lines first.

## Rules for every ticket

- **Tests.** Write the acceptance test first and watch it fail (`make kquick` or the one host test). Put logic in host tests and
  syscall behaviour in the suite, as `TESTING.md` says. Each wait gets a host or loom model in which a sleeper that is never woken is
  the failure, and a suite test that makes the conflict happen and asserts that the refused call succeeds with no RETRY seen. Run no
  smoke and no soak. CI runs the epic gate.
- **Locking.** Every ticket here adds a lock take or a call path under one. So each runs one `make os-ktest-4` with
  `OS_CENSUS_OUT=<file>` and `scripts/lock_census.py check <file>` before its PR, and says so in the PR (CLAUDE.md, owner-approved
  2026-12-10). A new row in `docs/reference/LOCK-ALLOW.md` needs the reason in the PR.
- **Review.** NR2, NR3, NR5, NR6 and NR7 are kernel slices with a Fable review, each in its own feature PR. NR1, NR4 and NR8 have the
  default review. NR9 is mostly deletion and has the default review.
- **Docs.** Each ticket updates the `SYSCALLS.md` error lists and work classes, and the `INVARIANTS.md` rows, of the calls it changes,
  in the same PR. A call whose last RETRY goes drops RETRY from its error list.
- **Removing a RETRY.** When a ticket removes the last RETRY of a call, it deletes the RETRY assertions in that call's host tests and
  suite tests in the same PR. Tests that asserted RETRY now assert the wait (the call succeeds once the holder ends). User-space loops
  are left for NR9, because they are harmless until the constant goes.

**Done when** no path in the kernel can put -16 in a reply. NR9 adds a debug assertion in `reply` and an `abi_conformance` check. All
eighteen tickets must be merged into `epic/no-retry` and the epic's smoke green. `work.py done` for NR0-NR13 and CALL1-CALL4 runs in the epic's closing
commit, as CLAUDE.md says.
