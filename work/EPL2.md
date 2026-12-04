---
id: EPL2
kind: slice
title: "epoll 2: eventfd over an event and a shared counter page, timerfd over the kernel timer, signalfd over the signal port"
area: libc
horizon: long
complexity: M
change_risk: M
epic: epoll
blocked_by: [EPL1]
refs: [EPL0, OD280, OF1, LSC5, docs/prompts/sync-scale.md]
---

**What.** OD280. The three descriptor kinds, each an open-file object that epoll, `poll` and `select` can watch.

**1. eventfd** (`sys/eventfd.h`: `eventfd`, `eventfd_read`, `eventfd_write`; flags `EFD_SEMAPHORE`, `EFD_NONBLOCK`, `EFD_CLOEXEC`).
- **Objects.** A one-page VMO holds the 64-bit counter. An event object carries the user signals READABLE (counter > 0) and
  WRITABLE (counter < 2^64 - 1).
- **write** adds with a compare-and-swap loop, blocking (on the event's WRITABLE) when it would overflow. **read** takes the whole
  counter (or 1 with `EFD_SEMAPHORE`), blocking on READABLE when it is 0.
- **Signal maintenance with no lost readiness.** After every change, the changer sets or clears the event's bits to match the
  counter, and re-checks the counter after clearing (clear, then load, then set again if it is still non-zero). The ordering is
  written down in the code and tested.
- **Sharing.** It survives `fork` and passing: the handles move with the open-file object.

**2. timerfd** (`sys/timerfd.h`: `timerfd_create`, `timerfd_settime`, `timerfd_gettime`; `TFD_NONBLOCK`, `TFD_CLOEXEC`,
`TFD_TIMER_ABSTIME`).
- It is a kernel timer object (OF1); read returns the expiry count (`timer_take`).
- `CLOCK_MONOTONIC` and `CLOCK_BOOTTIME` map to the kernel's clock. `CLOCK_REALTIME` converts an absolute time through clockd's
  offset at set time.
- `TFD_TIMER_CANCEL_ON_SET` answers EINVAL (there is no notice of a wall-clock step). Document it in the header comment and the
  libc gaps record.

**3. signalfd** (`sys/signalfd.h`: `signalfd`, `struct signalfd_siginfo`).
- A descriptor that is readable while a signal in its mask is pending for the process, over the signal port (LSC5).
- read dequeues those signals as `signalfd_siginfo`, filling what the library knows (signo, pid, uid, status) and zero for the rest.
- As on Linux, the signals must be blocked for the caller to use it.

**Acceptance, written first.**
- `ctest fdkinds` (new): each kind alone and inside an epoll set:
  - eventfd counter and semaphore modes, a blocking read woken by another thread's write, and readiness after a racing read and
    write in 10,000 iterations between two threads, the count checked at the end;
  - timerfd one-shot and periodic expiry counts, measured by count not time, with `TFD_TIMER_ABSTIME`;
  - signalfd with SIGUSR1 from a child.

  The transcript is the host's.
- A host test of the eventfd signal-maintenance protocol under loom, if the logic is factored pure. If it is not, the 10,000-round
  race above is the check.

**Review.** Default. **PR.** One PR into `epic/epoll`.
