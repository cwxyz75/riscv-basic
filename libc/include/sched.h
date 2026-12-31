#ifndef _OS_SCHED_H
#define _OS_SCHED_H
#include <sys/types.h>
int sched_yield(void);

/* Scheduling (SCHED-SMP-SPEC 5.9). SCHED_FIFO and SCHED_RR are the real-time band, priorities 1 to 32; SCHED_OTHER is the normal band,
 * priority 0. A priority the program's job does not allow is EPERM. A `pid` is the calling process's own, or 0: another process's is EPERM. */
struct sched_param { int sched_priority; };
struct timespec;
#define SCHED_OTHER 0
#define SCHED_FIFO 1
#define SCHED_RR 2
int sched_setscheduler(pid_t pid, int policy, const struct sched_param *param);
int sched_getscheduler(pid_t pid);
int sched_setparam(pid_t pid, const struct sched_param *param);
int sched_getparam(pid_t pid, struct sched_param *param);
int sched_get_priority_max(int policy);
int sched_get_priority_min(int policy);
int sched_rr_get_interval(pid_t pid, struct timespec *interval);
/* One word of CPUs is enough for the machines this runs on. */
typedef struct { unsigned long __bits[16]; } cpu_set_t;
#define CPU_COUNT(set) __cpu_count(set)
int __cpu_count(const cpu_set_t *set);
int sched_getaffinity(pid_t pid, size_t size, cpu_set_t *set);
#endif
