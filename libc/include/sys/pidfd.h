#ifndef _OS_SYS_PIDFD_H
#define _OS_SYS_PIDFD_H
/* pidfd_open and pidfd_send_signal (DSC5), with Linux's numbers.
 *
 * A pidfd holds a handle to a **child** of this process: `pidfd_open` of any other process is ESRCH (until the process server can give a handle to a process that is not a child).
 * It is readable (`poll`, `select`, epoll: POLLIN) once the process has ended, and is close-on-exec as Linux's is. It is a description like any other: `dup`, `fork` and a program started
 * with `posix_spawn` have it, and the started program's `pidfd_send_signal` and `poll` work on it; its `waitid(P_PIDFD)` is ECHILD there, as the process is not its child.
 * `waitid(P_PIDFD, fd, ...)` (<sys/wait.h>) waits for that child and, unless WNOWAIT, reaps it; the pidfd stays readable. `PIDFD_NONBLOCK` makes that wait WNOHANG.
 * `pidfd_send_signal` is `kill`: `info` must be NULL and `flags` 0. `read` of a pidfd is EINVAL. A number can also be had from `syscall(SYS_pidfd_open, pid, flags)` (<sys/syscall.h>). */
#include <sys/types.h>
#include <signal.h>

#define PIDFD_NONBLOCK 04000

int pidfd_open(pid_t pid, unsigned int flags);
int pidfd_send_signal(int pidfd, int sig, const siginfo_t *info, unsigned int flags);
#endif
