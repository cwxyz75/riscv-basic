---
id: OF1
kind: slice
title: The timer object: absolute monotonic deadline, optional period, slack, an exact expiry count, a signal a port can bind
area: kernel
horizon: long
complexity: H
change_risk: M
epic: object-finish
refs: [OBJ0, OD265, OS-ARCHITECTURE, SCHED-SMP-SPEC, KERNEL-V1-SPEC, OD131, AC4, AC6, SIG4]
---

**What.** A kernel object **timer**: the deadline with no thread attached. OS-ARCHITECTURE 5.2 lists "Event / timer" and only the
event exists; libc's `alarm` and `setitimer` fake it with a helper thread, which costs a thread (the default job allows 128) and a
second wake. Every real OS has a kernel timer object (Linux `timerfd` and `timer_create`, NT waitable timers, Zircon `zx_timer`,
QNX timers), and Linux, NT and QNX have the periodic form.

**Owner's answers (OD265).** The timer lives in the kernel. It is one-shot **and periodic with an exact expiry count** (the way
Linux, NT and QNX do it: re-arming in user space drifts and cannot give an exact `timer_getoverrun`). It has a `clock` argument:
0 is the monotonic clock here; OF2 adds the CPU clocks. The wall clock (REALTIME) is `clockd`'s and stays outside the kernel.

**Shape** (the engineer chooses names and registers; the AC conventions bind: `timer_create` names the job it charges, 0 is the
caller's own; a record that grows is a versioned `(ptr, size)` record, OD258):

- `timer_create(job) -> handle`: charged as an object (quota, creation policy: add the TIMER kind to the DENY mask), `HANDLE_BASIC`
  kind number, a per-kind right SET (and the generic WAIT, INSPECT, DUPLICATE, TRANSFER), an INSPECT topic in `object_get_info`
  (clock, deadline, period, slack, armed, expirations not yet taken).
- `timer_set(timer, record)`: `clock`, `deadline` (absolute, nanoseconds; `u64::MAX` never), `period` (0 one-shot), `slack`
  (nanoseconds; the default is the calling thread's timer slack, SCHED-SMP-SPEC 4.11), flags. Setting clears the signal and the
  count and replaces any earlier arming in one step. A deadline in the past fires at once.
- `timer_cancel(timer)`: disarms; clears the signal and the count.
- **Taking the count:** a call that returns the expirations since the last set or take and clears them atomically (a `timerfd`
  read; a read-and-clear is a mutation, so it is a call, not an `object_get_info` topic).
- The signal **SIGNALED** (a kernel signal bit, level): up from an expiry until the next take, set or cancel. A port binds it
  like any other signal.

**Not in the kernel (and recorded).** REALTIME deadlines and "cancel on clock set" (libc over `clockd`), `timer_create`'s
`sigevent` and `timer_getoverrun` as POSIX names (libc, SIG4), relative deadlines (libc adds `clock_get`).

**The first step is a measurement, not code.** Expiry fires from the per-hart timer interrupt and has to raise a signal on an
object: a path into the object domain (`OBJ`, the commit-wake log, W1') that a thread's own deadline wait does not need. Before
building, read how deadline expiry reaches a blocked thread today (`kcore::sched_smp::sleep_until_on`, the per-hart timer
queues, `kcore::timebase`) and write down, in this item's PR description, how a timer's expiry does the same: no allocation at expiry
(the object's record and its queue entry are made at `timer_create`), bounded work per interrupt (KW1: a storm of expiries is
taken in batches; a periodic timer whose period passed several times counts them, it does not fire several times), the lock it
takes and where it sits in the order (INVARIANTS K5; add a class only if no existing one serves, and say why). If the answer is a
new lock class the owner is told before the code is written.

**Design requirements.**
- Cancel, expire, close (the last handle: the timer is destroyed and leaves its hart's queue) and a hart going offline (its
  timers move to online harts, as threads do) are race-free; the arming of the hardware timer (`stimecmp`) is the earliest
  deadline of the hart's threads and timers; coalescing by slack as for waits.
- The expiry count is exact: `count = floor((now - deadline) / period) + 1` at the time it is taken, saturating at `u64::MAX`
  without wrapping (CNT1).
- A process that dies with timers armed leaves nothing behind (frame and kernel-byte accounting back to zero; the stability
  epic's leak checks).
- No panic from user input and no allocation failure on the expiry path (KERNEL-V1-SPEC 4.2, 7.4).

**Acceptance.** The suite rows, the host model and the shuttle test in OBJ0's table; each new test watched to fail first
(mutation: expiry that does not clear on set; a count that wraps; a missed destroy on close). SYSCALLS entries for every call with
errors in order, INVARIANTS rows (a timer's destruction removes it from every queue; KW1 class of each call), `syscall-tests.tsv`,
`abi-conformance`, the ABI version bumped once. The spec amendments are in (OD266: KERNEL-V1-SPEC, SCHED-SMP-SPEC, OS-ARCHITECTURE of 2026-12-03); read them and build what they say.
