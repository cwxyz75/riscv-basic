#ifndef _OS_SYS_TIMERFD_H
#define _OS_SYS_TIMERFD_H
/* Linux's timerfd (EPL2, OD280), with its numbers, over a kernel timer. CLOCK_MONOTONIC, CLOCK_BOOTTIME and CLOCK_REALTIME are
 * accepted; the C library has no wall clock yet, so CLOCK_REALTIME reads as CLOCK_MONOTONIC does (as `clock_gettime` says).
 * TFD_TIMER_CANCEL_ON_SET is EINVAL: there is no notice of a step of the wall clock. A program started with `posix_spawn` or `exec`
 * does not get one. */
#include <time.h>

#define TFD_NONBLOCK 04000
#define TFD_CLOEXEC 02000000
#define TFD_TIMER_ABSTIME 1
#define TFD_TIMER_CANCEL_ON_SET 2

int timerfd_create(int clockid, int flags);
int timerfd_settime(int fd, int flags, const struct itimerspec *value, struct itimerspec *old);
int timerfd_gettime(int fd, struct itimerspec *value);
#endif
