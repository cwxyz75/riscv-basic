#ifndef _OS_SYS_WAIT_H
#define _OS_SYS_WAIT_H
#include <sys/types.h>
#include <signal.h>
#define WNOHANG 1
#define WUNTRACED 2
#define WSTOPPED 2
#define WEXITED 4
#define WCONTINUED 8
#define WNOWAIT 0x01000000
#define WEXITSTATUS(s) (((s) >> 8) & 0xff)
#define WTERMSIG(s) ((s) & 0x7f)
#define WIFEXITED(s) (WTERMSIG(s) == 0)
#define WIFSIGNALED(s) (((signed char)(((s) & 0x7f) + 1) >> 1) > 0)
#define WIFSTOPPED(s) (((s) & 0xff) == 0x7f)
#define WSTOPSIG(s) WEXITSTATUS(s)
#define WIFCONTINUED(s) ((s) == 0xffff)
#define WCOREDUMP(s) ((s) & 0x80)
/* waitid (DSC5): P_ALL, P_PID and P_PIDFD (a descriptor of `pidfd_open`, <sys/pidfd.h>) of the children of this process, with WEXITED, WSTOPPED, WCONTINUED, WNOHANG and WNOWAIT.
 * P_PGID is EINVAL (there are no process groups yet). The result is in `*info`: si_signo SIGCHLD, si_code CLD_*, si_pid, si_uid, si_status; all zero when WNOHANG found nothing. */
typedef enum { P_ALL = 0, P_PID = 1, P_PGID = 2, P_PIDFD = 3 } idtype_t;
int waitid(idtype_t idtype, id_t id, siginfo_t *info, int options);
pid_t wait(int *status);
pid_t waitpid(pid_t pid, int *status, int options);
struct rusage;
pid_t wait3(int *status, int options, struct rusage *ru);
pid_t wait4(pid_t pid, int *status, int options, struct rusage *ru);
#endif
