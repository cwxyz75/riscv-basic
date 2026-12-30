/* DSC5: `pidfd_open`, `pidfd_send_signal` and `waitid` (P_PID, P_ALL, P_PIDFD, WNOWAIT, WNOHANG, WSTOPPED, WCONTINUED), and a pidfd in an epoll set and in a started program.
 * The transcript of `pidfd run` is a Linux host's (`pidfd.expected`; `scripts/posix_tests.py --pidfd-c`): this machine has no `pidfd_open` (macOS), so it was written from the
 * program and the man pages and is held to the host by the epic gate's `--wait-self-test` on a Linux runner, which builds this program there and requires the same lines. The OS's run
 * must print them too.
 *
 * Nothing is ordered by time: a child waits for a byte on a pipe (so what is true of a running child is true until the byte), and the waits that a lost wakeup would hang have the
 * program's own 30-second alarm.
 *
 *   pidfd run              the transcript
 *   pidfd epoll            a pidfd in an epoll set reports the child's end (the suite's `an_epoll_set_hears_a_child_end_through_its_pidfd`); ends 0 or the number of the step
 *   pidfd spawn            a pidfd passed to a started program works there (`a_pidfd_passed_to_a_started_program_works_there`; a fourth argument `registered` is the suite's for the run with a process server); ends 0 or the number of the step
 *   pidfd holder           (the program `spawn` starts) */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <spawn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/epoll.h>
#include <sys/syscall.h>
#include <sys/stat.h>
#include <sys/wait.h>
#ifndef STANDALONE
#include <sys/pidfd.h>
#endif

#ifndef P_PIDFD
#define P_PIDFD 3
#endif
#ifndef PIDFD_NONBLOCK
#define PIDFD_NONBLOCK O_NONBLOCK
#endif
#ifndef WEXITED
#define WEXITED 4
#endif

extern char **environ;

static int failures;

#define CHECK(cond, what)                                                                                             \
    do {                                                                                                              \
        if (cond)                                                                                                     \
            printf("ok: %s\n", what);                                                                                 \
        else {                                                                                                        \
            printf("FAIL: %s (errno %d)\n", what, errno);                                                             \
            failures++;                                                                                               \
        }                                                                                                             \
        fflush(stdout);                                                                                               \
    } while (0)

#ifdef STANDALONE
static int pfd_open(pid_t pid, unsigned flags) { return (int)syscall(SYS_pidfd_open, pid, flags); }
static int pfd_signal(int fd, int sig, const siginfo_t *info, unsigned flags) {
    return (int)syscall(SYS_pidfd_send_signal, fd, sig, info, flags);
}
#else
static int pfd_open(pid_t pid, unsigned flags) { return pidfd_open(pid, flags); }
static int pfd_signal(int fd, int sig, const siginfo_t *info, unsigned flags) { return pidfd_send_signal(fd, sig, info, flags); }
#endif

static char *self_path;

/* A child that waits for a byte on `gate` and ends with `code`. */
static pid_t child_waiting(int gate[2], int code) {
    pid_t p = fork();
    if (p == 0) {
        char c;
        close(gate[1]);
        if (read(gate[0], &c, 1) < 0) _exit(120);
        _exit(code);
    }
    close(gate[0]);
    return p;
}

static int ready(int fd, int timeout) {
    struct pollfd p = {fd, POLLIN, 0};
    int n = poll(&p, 1, timeout);
    return n == 1 && (p.revents & POLLIN) ? 1 : n == 0 ? 0 : -1;
}

static siginfo_t info;

static int wait_pid(idtype_t t, id_t id, int options) {
    memset(&info, 0, sizeof info);
    return waitid(t, id, &info, options);
}

static int run_test(void) {
    int gate[2];
    char c = 'g';

    /* ---- a child that ends with 7 ---- */
    if (pipe(gate)) return 10;
    pid_t p = child_waiting(gate, 7);
    int fd = pfd_open(p, 0);
    CHECK(fd >= 0, "pidfd_open of a child");
    CHECK((fcntl(fd, F_GETFD) & FD_CLOEXEC) == FD_CLOEXEC, "the pidfd is close-on-exec");
    CHECK(ready(fd, 0) == 0, "the pidfd of a running child is not readable");
    CHECK(wait_pid(P_PID, p, WEXITED | WNOHANG) == 0 && info.si_pid == 0 && info.si_signo == 0,
          "WNOHANG with nothing to report returns 0 and leaves the siginfo zero");
    CHECK(pfd_signal(fd, 0, NULL, 0) == 0, "signal 0 finds the process");
    CHECK(write(gate[1], &c, 1) == 1, "the child is let go");
    CHECK(ready(fd, 20000) == 1, "the pidfd becomes readable when the child ends");
    CHECK(wait_pid(P_PIDFD, fd, WEXITED | WNOWAIT) == 0 && info.si_signo == SIGCHLD && info.si_pid == p &&
              info.si_code == CLD_EXITED && info.si_status == 7,
          "waitid(P_PIDFD, WNOWAIT) reports the exit");
    CHECK(wait_pid(P_PIDFD, fd, WEXITED | WNOWAIT) == 0 && info.si_pid == p, "and the child is still there to be waited for");
    CHECK(wait_pid(P_ALL, 0, WEXITED | WNOHANG | WNOWAIT) == 0 && info.si_pid == p && info.si_status == 7, "P_ALL sees it too");
    CHECK(wait_pid(P_PID, p, WEXITED | WNOHANG | WNOWAIT) == 0 && info.si_pid == p, "and so does P_PID");
    CHECK(wait_pid(P_PIDFD, fd, WEXITED) == 0 && info.si_pid == p && info.si_code == CLD_EXITED && info.si_status == 7,
          "waitid(P_PIDFD) reaps it");
    CHECK(wait_pid(P_PIDFD, fd, WEXITED | WNOHANG) == -1 && errno == ECHILD, "after the reap there is nothing to wait for: ECHILD");
    CHECK(ready(fd, 0) == 1, "a reaped child's pidfd stays readable");
    CHECK(waitpid(p, NULL, WNOHANG) == -1 && errno == ECHILD, "waitpid finds nothing either");
    CHECK(pfd_signal(fd, 0, NULL, 0) == -1 && errno == ESRCH, "a signal to the reaped process is ESRCH");
    CHECK(pfd_open(p, 0) == -1 && errno == ESRCH, "pidfd_open of a process that is gone is ESRCH");
    close(fd);
    close(gate[1]);

    /* ---- a child that is killed through its pidfd ---- */
    if (pipe(gate)) return 11;
    p = child_waiting(gate, 0);
    fd = pfd_open(p, 0);
    CHECK(fd >= 0 && pfd_signal(fd, SIGKILL, NULL, 0) == 0, "pidfd_send_signal(SIGKILL)");
    CHECK(wait_pid(P_PIDFD, fd, WEXITED) == 0 && info.si_pid == p && info.si_code == CLD_KILLED && info.si_status == SIGKILL,
          "the child was killed by SIGKILL");
    close(fd);
    close(gate[1]);

    /* ---- stop and continue, seen with WNOWAIT first ---- */
    if (pipe(gate)) return 12;
    p = child_waiting(gate, 3);
    fd = pfd_open(p, 0);
    CHECK(fd >= 0 && pfd_signal(fd, SIGSTOP, NULL, 0) == 0, "SIGSTOP through the pidfd");
    CHECK(wait_pid(P_PID, p, WSTOPPED | WNOWAIT) == 0 && info.si_pid == p && info.si_code == CLD_STOPPED && info.si_status == SIGSTOP,
          "WSTOPPED | WNOWAIT reports the stop");
    CHECK(wait_pid(P_PID, p, WSTOPPED | WNOHANG | WNOWAIT) == 0 && info.si_pid == p && info.si_code == CLD_STOPPED, "and again");
    CHECK(wait_pid(P_PID, p, WSTOPPED) == 0 && info.si_pid == p && info.si_code == CLD_STOPPED, "WSTOPPED reports it once");
    CHECK(wait_pid(P_PID, p, WSTOPPED | WNOHANG) == 0 && info.si_pid == 0, "and not a second time");
    CHECK(pfd_signal(fd, SIGCONT, NULL, 0) == 0, "SIGCONT through the pidfd");
    CHECK(wait_pid(P_PID, p, WCONTINUED) == 0 && info.si_pid == p && info.si_code == CLD_CONTINUED && info.si_status == SIGCONT,
          "WCONTINUED reports the continue");
    CHECK(write(gate[1], &c, 1) == 1, "the child is let go again");
    CHECK(wait_pid(P_PIDFD, fd, WEXITED) == 0 && info.si_pid == p && info.si_code == CLD_EXITED && info.si_status == 3,
          "and ends with its own status");
    close(fd);
    close(gate[1]);

    /* ---- PIDFD_NONBLOCK ---- */
    if (pipe(gate)) return 13;
    p = child_waiting(gate, 0);
    fd = pfd_open(p, PIDFD_NONBLOCK);
    CHECK(fd >= 0, "pidfd_open(PIDFD_NONBLOCK)");
    CHECK(wait_pid(P_PIDFD, fd, WEXITED) == -1 && errno == EAGAIN, "waitid on a nonblocking pidfd of a running child is EAGAIN");
    CHECK(wait_pid(P_PIDFD, fd, WEXITED | WNOHANG) == 0 && info.si_pid == 0, "and with WNOHANG it is 0");
    CHECK(write(gate[1], &c, 1) == 1 && ready(fd, 20000) == 1, "the child ends");
    CHECK(wait_pid(P_PIDFD, fd, WEXITED) == 0 && info.si_pid == p, "and the wait finds it");
    close(fd);
    close(gate[1]);

    /* ---- the same through syscall() ---- */
    if (pipe(gate)) return 14;
    p = child_waiting(gate, 0);
    fd = (int)syscall(SYS_pidfd_open, p, 0);
    CHECK(fd >= 0 && (int)syscall(SYS_pidfd_send_signal, fd, 0, NULL, 0) == 0, "syscall(SYS_pidfd_open) and syscall(SYS_pidfd_send_signal)");
    CHECK(write(gate[1], &c, 1) == 1 && wait_pid(P_PIDFD, fd, WEXITED) == 0 && info.si_pid == p, "and the child is reaped");
    close(fd);
    close(gate[1]);

    /* ---- refusals ---- */
    CHECK(pfd_open(-1, 0) == -1 && errno == EINVAL, "pidfd_open of a pid below 1 is EINVAL");
    CHECK(pfd_open(getpid(), 0x10000) == -1 && errno == EINVAL, "pidfd_open with an unknown flag is EINVAL");
    int pp[2];
    if (pipe(pp)) return 15;
    CHECK(pfd_signal(pp[0], 0, NULL, 0) == -1 && errno == EBADF, "pidfd_send_signal of a pipe is EBADF");
    CHECK(pfd_signal(1000, 0, NULL, 0) == -1 && errno == EBADF, "pidfd_send_signal of a closed descriptor is EBADF");
    CHECK(wait_pid(P_PIDFD, pp[0], WEXITED) == -1 && errno == EBADF, "waitid(P_PIDFD) of a pipe is EBADF");
    CHECK(wait_pid(P_ALL, 0, 0) == -1 && errno == EINVAL, "waitid with none of WEXITED, WSTOPPED and WCONTINUED is EINVAL");
    CHECK(wait_pid(P_ALL, 0, WEXITED | 0x00010000) == -1 && errno == EINVAL, "waitid with an unknown option is EINVAL");
    CHECK(wait_pid((idtype_t)99, 0, WEXITED) == -1 && errno == EINVAL, "waitid with an unknown idtype is EINVAL");
    CHECK(wait_pid(P_ALL, 0, WEXITED | WNOHANG) == -1 && errno == ECHILD, "waitid(P_ALL) with no child is ECHILD");
    close(pp[0]);
    close(pp[1]);
    printf("pidfd run: %d failures\n", failures);
    return failures ? 1 : 0;
}

/* a pidfd in an epoll set */
static int epoll_test(void) {
    int gate[2];
    char c = 'g';
    struct epoll_event e, out[4];
    if (pipe(gate)) return 10;
    pid_t p = child_waiting(gate, 5);
    int fd = pfd_open(p, 0);
    if (fd < 0) return 11;
    int ep = epoll_create1(0);
    if (ep < 0) return 12;
    memset(&e, 0, sizeof e);
    e.events = EPOLLIN;
    e.data.u64 = 0x1234567800000000ULL | (unsigned)fd;
    if (epoll_ctl(ep, EPOLL_CTL_ADD, fd, &e)) return 13;
    if (epoll_wait(ep, out, 4, 0) != 0) return 14; /* (the child runs: nothing to hear) */
    if (write(gate[1], &c, 1) != 1) return 15;
    int n = epoll_wait(ep, out, 4, 20000);
    if (n != 1 || !(out[0].events & EPOLLIN) || out[0].data.u64 != e.data.u64) return 16;
    /* (level-triggered, and the child is not reaped yet) */
    if (epoll_wait(ep, out, 4, 0) != 1) return 17;
    if (wait_pid(P_PIDFD, fd, WEXITED) != 0 || info.si_pid != p || info.si_status != 5) return 18;
    /* (the pidfd is readable still once the child is reaped) */
    if (epoll_wait(ep, out, 4, 0) != 1 || !(out[0].events & EPOLLIN)) return 19;
    close(ep);
    close(fd);
    close(gate[1]);
    return 0;
}

/* (what step of a program that ends without a transcript failed: on the standard error, which the suite shows) */
#define STEP(n) do { fprintf(stderr, "pidfd: step %d (errno %d)\n", (n), errno); return (n); } while (0)

/* the program a pidfd is passed to: descriptor 10 is its parent's pidfd of a child that is not its own */
static int holder_test(void) {
    char c;
    alarm(30);
    if (fcntl(10, F_GETFD) < 0) STEP(2);
    if (wait_pid(P_PIDFD, 10, WEXITED | WNOHANG) != -1 || errno != ECHILD) STEP(3); /* (not our child) */
    if (pfd_signal(10, 0, NULL, 0) != 0) STEP(4);
    if (ready(10, 0) != 0) STEP(5); /* (the child is held at the gate) */
    if (pfd_signal(10, SIGSTOP, NULL, 0) != 0 || pfd_signal(10, SIGCONT, NULL, 0) != 0) STEP(9); /* (the handle carries more than a look) */
    if (write(1, "r", 1) != 1) STEP(6); /* (the parent lets the child go) */
    if (read(0, &c, 1) != 1) STEP(7); /* (and says that it did) */
    if (ready(10, 20000) != 1) STEP(8);
    return 0;
}

static int spawn_test(void) {
    int gate[2], in[2], out[2];
    char c = 'g';
    alarm(30);
    if (pipe(gate) || pipe(in) || pipe(out)) STEP(10);
    pid_t p = child_waiting(gate, 0);
    int fd = pfd_open(p, 0);
    if (fd < 0) STEP(11);
    posix_spawn_file_actions_t fa;
    posix_spawn_file_actions_init(&fa);
    posix_spawn_file_actions_adddup2(&fa, in[0], 0);
    posix_spawn_file_actions_adddup2(&fa, out[1], 1);
    /* (the actions run in order, and `fd` may be 0 where the standard input is closed: it is copied out of the way first) */
    int high = dup2(fd, 40);
    if (high != 40) STEP(19);
    posix_spawn_file_actions_adddup2(&fa, high, 10); /* (adddup2 clears the close-on-exec bit of the copy) */
    char *av[] = {self_path, "pidfd", "holder", NULL};
    pid_t h;
    if (posix_spawn(&h, self_path, &fa, NULL, av, environ)) STEP(12);
    close(in[0]);
    close(out[1]);
    if (read(out[0], &c, 1) != 1) STEP(13); /* the holder looked at the pidfd and is ready for the child to go */
    c = 'g';
    if (write(gate[1], &c, 1) != 1) STEP(14);
    if (wait_pid(P_PIDFD, fd, WEXITED | WNOWAIT) != 0 || info.si_pid != p) STEP(15); /* (our own: it ended, and stays to be waited for) */
    if (write(in[1], &c, 1) != 1) STEP(16);
    int st = 0;
    if (waitpid(h, &st, 0) != h) STEP(17);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) STEP(20 + (WIFEXITED(st) ? WEXITSTATUS(st) : 50));
    if (wait_pid(P_PIDFD, fd, WEXITED) != 0 || info.si_pid != p) STEP(18);
    return 0;
}

int pidfd_test(int argc, char **argv) {
    self_path = argv[0];
    const char *mode = argc > 2 ? argv[2] : "run";
    alarm(30);
    if (strcmp(mode, "epoll") == 0) return epoll_test();
    if (strcmp(mode, "spawn") == 0) return spawn_test();
    if (strcmp(mode, "holder") == 0) return holder_test();
    return run_test();
}

#ifdef STANDALONE
int main(int argc, char **argv) {
    char *a[8] = {argv[0], "pidfd", NULL};
    int n = 2;
    for (int i = 1; i < argc && n < 7; i++) a[n++] = argv[i];
    a[n] = NULL;
    return pidfd_test(n, a);
}
#endif
