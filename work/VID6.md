---
id: VID6
kind: slice
title: "Timer slack has no maximum (Linux's rule), and a thread can set its own slack: thread_set_sched's SLACK flag, the THREAD topic's timer_slack, and libc's PR_SET_TIMERSLACK"
area: sched
horizon: long
complexity: L
change_risk: L
epic: vmo-ids
blocked_by: []
refs: [VID0, T363, OD406, OD407, SCHED-SMP-SPEC, OF1, SYSCALLS]
---

## Today

- **The clamp.** `kcore/src/sched2.rs:30` `MAX_SLACK = 1 ms` (`MS`), re-exported as `kcore::timer::MAX_SLACK` (`kcore/src/timer.rs:52`).
  It clamps:
  - a thread's slack where it is set (`set_timer_slack`, `sched2.rs:1752-1756`) and where a sleep uses it (`:1495-1500`; a thread whose
    effective priority is in the real-time band gets 0 whatever it asked for, `:1495`, and that rule stays);
  - a timer object's slack when it is made (`Timer::new`, `timer.rs:137`) and when it is armed (`:249`, `:330`).
- **The documents.** SCHED-SMP-SPEC 4.11 (`docs/specs/SCHED-SMP-SPEC.md`, "clamped to at most 1 ms") and SYSCALLS `timer_set`
  (`docs/reference/SYSCALLS.md:1906`, "`slack` (ns, clamped to 1 ms; ...)") both state it.
- **A thread cannot set its own slack at all.** SCHED-SMP-SPEC 4.11 says it is "set through the reserved flags of `thread_set_sched`",
  but that was never built: `set_timer_slack` (`sched2.rs:1752`, `sched_smp.rs:1024`) has no caller outside `kcore/tests/timer_queue.rs`.
  `thread_set_sched` (SYSCALLS `:2086`) has only bit 0 (`abi::sched_flags::ROUND_ROBIN`, `abi/src/lib.rs:1605`), and the C library has
  no `PR_SET_TIMERSLACK`. So every thread sleeps with the 50 us default, and only a timer object can be given another slack. T363's
  case ("a program asks for 100 ms of slack to save power") cannot be expressed for a sleep today. Removing the clamp alone would fix
  nothing for sleeps, so this ticket wires the setter as well (the "no stand-ins" rule).

## Solution

1. **No maximum.**
   - Delete `MAX_SLACK` from both modules and every `.min(MAX_SLACK)` (five sites above, plus `kcore/tests/timer_model.rs:116`).
   - The one rule that stays: a hard expiry is `deadline.saturating_add(slack)`, which `sched2.rs:1500` and `timer.rs:148` already use.
     Check `program_timer` and the timer queue's soft and hard hint words for any arithmetic on a hard expiry that is not saturating:
     `grep -n "timer_hard\|hard" kcore/src/timer.rs kcore/src/sched2.rs kernel/src/timer*.rs`.
   - **Linux's semantics, with no cap of our own** (OD406: a figure that remains is Linux's, and Linux has none). A slack near `u64::MAX`
     means the timer fires at the next interrupt the hart takes for another reason, or effectively never. SYSCALLS says so in one
     sentence, so a program that asks for it is not surprised.
   - `abi::timer::SLACK_KEEP` (`u64::MAX`) stays the "keep" sentinel for `timer_set`, so the largest slack a timer can be given is
     `u64::MAX - 1`.
   - Coalescing stays per hart: timers homed on different harts do not share an interrupt however large their slack. Say so in the
     spec text.
2. **A thread sets its slack: `thread_set_sched`'s SLACK flag.** This is additive ABI and needs a minor version bump of the ABI version
   on the data page (KERNEL-V1-SPEC amendment of 2026-12-03, AC1b).
   - New `abi::sched_flags::SLACK = 2`. With it set, `a3` is the thread's new timer slack in nanoseconds, applied from its next sleep.
     `u64::MAX` is refused with INVALID_ARGS: it is the sentinel elsewhere, and a thread's slack has no "keep".
   - **Priority 0 means "keep the base priority"**, only with SLACK set, so a program can set its slack alone without reading its
     priority first. Priority 0 without SLACK stays INVALID_ARGS.
   - ROUND_ROBIN is taken from `flags` as now only when `priority` is not 0. With priority 0 the round-robin bit is also kept, and
     a set bit 0 with priority 0 is INVALID_ARGS. Rights and errors are otherwise unchanged.
   - Wire `ksys`'s `thread_set_sched` to `sched().set_timer_slack(tid, slack)` under the same locks it takes for the priority. This
     is no new lock take: `set_timer_slack` takes the thread's home queue lock, as the priority change does. Confirm that in the PR.
     If it turns out otherwise, the lock census rule applies.
   - **Reading it:** the THREAD topic of `object_get_info` (SYSCALLS `:719`) gains a word, `timer_slack`, appended to the record
     (the "Versioned records" rule): the thread's slack as set, not the 0 the real-time band uses.
3. **The C library.**
   - `prctl(PR_SET_TIMERSLACK, ns)` calls `thread_set_sched(0, 0, SLACK, ns)`. As on Linux, `ns == 0` resets the thread's slack to
     its default: the 50 us of `sched2::DEFAULT_SLACK`, or the value inherited at creation once item 4 is done.
   - `prctl(PR_GET_TIMERSLACK)` reads the THREAD topic's word.
   - Add the constants to the C headers with Linux's values (`PR_SET_TIMERSLACK` 29, `PR_GET_TIMERSLACK` 30).
4. **A new thread inherits its creator's slack**, as Linux's does. Today it gets `DEFAULT_SLACK` (`sched2.rs:1273`, `:1880`). Change
   both constructors to take the creating thread's slack. A thread made by the kernel keeps the default.
5. **References in the same PR.**
   - SYSCALLS: `timer_set`'s "clamped to 1 ms" goes, plus the sentence on huge slacks. `thread_set_sched` documents SLACK, priority 0
     and the new errors. The THREAD topic documents `timer_slack`. The syscall table's row (`:352`) documents `a3`.
   - `docs/reference/TEST-TOOLS.md` for the suite test below.
   - SCHED-SMP-SPEC 4.11's "clamped to at most 1 ms" is replaced by a dated amendment. **The owner's approval for that amendment is
     needed and was asked for on 2026-12-16.** If it has not been given when this ticket starts, stop and ask: do not build against
     an unamended spec.

## Acceptance check (written first)

- Host, `kcore/tests/timer_model.rs`: the model's random slacks range up to 10 s and up to `u64::MAX - 1`. A timer never fires before
  its deadline and always by deadline plus slack (saturating). Delete the model's clamp. Fails today: the model expects the clamp.
- Host, `kcore/tests/timer_queue.rs`: a thread given 5 s of slack and a deadline 1 s away has a hard expiry 6 s away. A child made by it
  inherits the 5 s. Fails today (clamped to 1 ms; the child has 50 us).
- Host, `ksys`'s thread call tests: `thread_set_sched(0, 0, SLACK, 2_000_000_000)` keeps the priority and sets the slack, and the THREAD
  topic reads it back. `u64::MAX` is INVALID_ARGS. Priority 0 without SLACK is INVALID_ARGS. Priority 0 with ROUND_ROBIN is
  INVALID_ARGS. Fails today (reserved flag).
- Suite (QEMU, at the epic gate), `timer_slack_is_not_capped` (new): a thread sets 1 s of slack with `prctl` and sleeps 100 ms on an
  otherwise idle hart. It wakes no earlier than 100 ms and no later than 1.1 s plus the timer-interrupt latency the existing slack test
  allows. `PR_GET_TIMERSLACK` returns 1 s. A thread in the real-time band with the same slack wakes within the existing real-time bound
  (its slack is 0).

## Review and gates

Default review: a small change to a hint, plus one additive flag, with no change to lock order. 150-300 lines with the tests. The
engineer runs the new host tests once, targeted. The suite runs at the epic gate.
