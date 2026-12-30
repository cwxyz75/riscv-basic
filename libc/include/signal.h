#ifndef _OS_SIGNAL_H
#define _OS_SIGNAL_H
#include <stddef.h>
#include <sys/types.h>
/* Signal numbers follow Linux (riscv64) so ported software finds what it expects. A fault's signal (SIGSEGV, SIGBUS, SIGILL, SIGTRAP) runs its
 * handler on the faulting thread, on a frame of Linux's layout (<ucontext.h>, SGN3); other signals are delivered where a program waits or calls
 * the library, not asynchronously into a loop (S11, OD119, sig.rs): a blocking call a handler interrupted returns EINTR. */
typedef int sig_atomic_t;
typedef void (*sighandler_t)(int);
typedef unsigned long sigset_t;
#define SIG_DFL ((sighandler_t)0)
#define SIG_IGN ((sighandler_t)1)
#define SIG_ERR ((sighandler_t)-1)
#define SIGHUP 1
#define SIGINT 2
#define SIGQUIT 3
#define SIGILL 4
#define SIGTRAP 5
#define SIGABRT 6
#define SIGBUS 7
#define SIGFPE 8
#define SIGKILL 9
#define SIGUSR1 10
#define SIGSEGV 11
#define SIGUSR2 12
#define SIGPIPE 13
#define SIGALRM 14
#define SIGTERM 15
#define SIGCHLD 17
#define SIGCONT 18
#define SIGSTOP 19
#define SIGTSTP 20
#define SIGTTIN 21
#define SIGTTOU 22
#define SIGURG 23
#define SIGXCPU 24
#define SIGXFSZ 25
#define SIGPROF 27
#define SIGVTALRM 26
#define SIGWINCH 28
#define SIGPOLL 29
#define SIGIO SIGPOLL
#define SIGSYS 31
#define SIGRTMIN 34
#define SIGRTMAX 64
#define NSIG 65
#define SA_NOCLDSTOP 1
#define SA_NOCLDWAIT 2
#define SA_ONSTACK 0x08000000
#define SA_SIGINFO 4
#define SA_RESTART 0x10000000
#define SA_NODEFER 0x40000000
#define SA_RESETHAND 0x80000000
#define SIG_BLOCK 0
#define SIG_UNBLOCK 1
#define SIG_SETMASK 2
#define SI_USER 0
#define SI_QUEUE (-1)
#define SI_TIMER (-2)
#define SI_TKILL (-6)
#define SIGEV_SIGNAL 0
#define SIGEV_NONE 1
#define SIGEV_THREAD 2
#define SIGEV_THREAD_ID 4
union sigval { int sival_int; void *sival_ptr; };
/* (Linux's layout; `sigev_notify_attributes` is a `pthread_attr_t *`) */
struct sigevent {
    union sigval sigev_value;
    int sigev_signo;
    int sigev_notify;
    union {
        int sigev_notify_thread_id;
        struct {
            void (*sigev_notify_function)(union sigval);
            void *sigev_notify_attributes;
        };
        char _pad[48];
    };
};
#define SEGV_MAPERR 1
#define SEGV_ACCERR 2
#define BUS_ADRALN 1
#define BUS_ADRERR 2
#define ILL_ILLOPC 1
#define TRAP_BRKPT 1
/* The alternate signal stack. */
#define SS_ONSTACK 1
#define SS_DISABLE 2
#define MINSIGSTKSZ 4096
#define SIGSTKSZ 16384
typedef struct {
    void *ss_sp;
    int ss_flags;
    size_t ss_size;
} stack_t;
typedef struct {
int si_signo;
int si_errno;
int si_code;
int _pad;
union {
    struct {
        int si_pid;
        unsigned si_uid;
    };
    void *si_addr; /* a fault's address */
};
union {
union sigval si_value;
int si_status; /* SIGCHLD: the exit status, or the signal */
};
char _rest[96];
} siginfo_t;
#define CLD_EXITED 1
#define CLD_KILLED 2
#define CLD_DUMPED 3
#define CLD_TRAPPED 4
#define CLD_STOPPED 5
#define CLD_CONTINUED 6
struct sigaction {
    union {
    sighandler_t sa_handler;
    void (*sa_sigaction)(int, siginfo_t *, void *);
    };
    sigset_t sa_mask;
    int sa_flags;
};
sighandler_t signal(int sig, sighandler_t h);
int raise(int sig);
int kill(pid_t pid, int sig);
int killpg(pid_t pgrp, int sig);
int sigaction(int sig, const struct sigaction *act, struct sigaction *old);
int sigprocmask(int how, const sigset_t *set, sigset_t *old);
int sigwait(const sigset_t *set, int *sig);
struct timespec;
int sigwaitinfo(const sigset_t *set, siginfo_t *info);
int sigtimedwait(const sigset_t *set, siginfo_t *info, const struct timespec *timeout);
int pthread_sigmask(int how, const sigset_t *set, sigset_t *old);
int sigsuspend(const sigset_t *mask);
typedef unsigned long pthread_t;
int pthread_kill(pthread_t thread, int sig);
int sigqueue(pid_t pid, int sig, const union sigval value);
int pthread_sigqueue(pthread_t thread, int sig, const union sigval value);
int tgkill(pid_t tgid, pid_t tid, int sig);
int sigaltstack(const stack_t *ss, stack_t *old);
int sigemptyset(sigset_t *set);
int sigfillset(sigset_t *set);
int sigaddset(sigset_t *set, int sig);
int sigdelset(sigset_t *set, int sig);
int sigismember(const sigset_t *set, int sig);
unsigned alarm(unsigned seconds);
int sigisemptyset(const sigset_t *set);
int sigpending(sigset_t *set);
int pause(void);
/* (XSI, obsolescent: the Open POSIX cases use them) */
static inline int sighold(int sig) {
    sigset_t s;
    sigemptyset(&s);
    return sigaddset(&s, sig) ? -1 : sigprocmask(SIG_BLOCK, &s, 0);
}
static inline int sigrelse(int sig) {
    sigset_t s;
    sigemptyset(&s);
    return sigaddset(&s, sig) ? -1 : sigprocmask(SIG_UNBLOCK, &s, 0);
}
static inline int sigignore(int sig) {
    struct sigaction act = {0};
    act.sa_handler = SIG_IGN;
    return sigaction(sig, &act, 0);
}
/* (XSI's: the calling thread's mask with `sig` taken out, for the wait) */
static inline int sigpause(int sig) {
    sigset_t s;
    if (pthread_sigmask(SIG_BLOCK, 0, &s) || sigdelset(&s, sig)) return -1;
    return sigsuspend(&s);
}
#endif
