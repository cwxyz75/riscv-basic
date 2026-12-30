#ifndef _OS_SYS_TIMERFD_H
#define _OS_SYS_TIMERFD_H
/* Linux's timerfd (EPL2, OD280), with its numbers, over a kernel timer. CLOCK_MONOTONIC, CLOCK_BOOTTIME and CLOCK_REALTIME. An absolute
 * CLOCK_REALTIME time is turned again at each step of the wall clock by the process that armed it (SGN5); TFD_TIMER_CANCEL_ON_SET has the step
 * cancel it (the read is ECANCELED), in that process. */
#include <time.h>

#define TFD_NONBLOCK 04000
#define TFD_CLOEXEC 02000000
#define TFD_TIMER_ABSTIME 1
#define TFD_TIMER_CANCEL_ON_SET 2

int timerfd_create(int clockid, int flags);
int timerfd_settime(int fd, int flags, const struct itimerspec *value, struct itimerspec *old);
int timerfd_gettime(int fd, struct itimerspec *value);
#endif
