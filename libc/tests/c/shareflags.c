/* DSC3: the status flags of an open description (`O_NONBLOCK`, and the read half's `shutdown`) are shared by every process that holds it, over `fork` and
 * over a started program. The transcript of `shareflags run` is a Linux host's (`shareflags.expected`; `scripts/posix_tests.py --shareflags-c`), and the OS's run
 * must print the same; the suite also holds the exit status to 0 (`a_c_program_shares_status_flags_between_processes`).
 *
 *   shareflags run                  a child sets and clears `O_NONBLOCK` on a pipe, a socketpair and an eventfd and the parent sees it, over `fork` and over `posix_spawn`;
  *                                   a child's `shutdown(SHUT_RD)` ends the parent's blocked read; a read that finds bytes makes one system call (the OS's count)
 *   shareflags child <fd> <what>    (the program `run` starts: does `what` to `fd`: `set`, `clear` or `shut`) */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <spawn.h>
#include <poll.h>
#if defined(__linux__) || !defined(STANDALONE)
#include <sys/eventfd.h>
#include <sys/epoll.h>
#define HAVE_EVENTFD 1
#endif
#include <sys/socket.h>
#include <sys/wait.h>

extern char **environ;

static int failures;
static const char *self_path;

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

/* a check of the OS alone (a Linux host answers differently): it prints only when it fails */
#define SILENT(cond, what)                                                                                            \
    do {                                                                                                              \
        if (!(cond)) {                                                                                                \
            printf("FAIL: %s (errno %d)\n", what, errno);                                                             \
            failures++;                                                                                               \
            fflush(stdout);                                                                                           \
        }                                                                                                             \
    } while (0)

#ifdef STANDALONE
static unsigned long os_syscalls(void) { return 0; }
static unsigned long os_sleeps(void) { return 0; }
static unsigned long os_sleep_objects(void) { return 0; }
#define COUNTED 1
#else
extern unsigned long long __os_syscall_count(void);
extern unsigned long long __os_sleeps(void);
extern unsigned long long __os_sleep_objects(void);
static unsigned long os_syscalls(void) { return (unsigned long)__os_syscall_count(); }
static unsigned long os_sleeps(void) { return (unsigned long)__os_sleeps(); }
static unsigned long os_sleep_objects(void) { return (unsigned long)__os_sleep_objects(); }
#define COUNTED 0
#endif

static int nonblock(int fd) { return (fcntl(fd, F_GETFL) & O_NONBLOCK) != 0; }

static void set_nonblock(int fd, int on) {
    int fl = fcntl(fd, F_GETFL);
    fcntl(fd, F_SETFL, on ? fl | O_NONBLOCK : fl & ~O_NONBLOCK);
}

static void nap(long ms) {
    struct timespec t = {0, ms * 1000000L};
    nanosleep(&t, NULL);
}

/* what a forked child does to `fd` (`what`: 's' set, 'c' clear), then it ends: 0 if it saw what the parent had left */
static int forked_change(int fd, char what, int expect_before) {
    pid_t p = fork();
    if (p == 0) {
        if (nonblock(fd) != expect_before) _exit(1);
        set_nonblock(fd, what == 's');
        _exit(0);
    }
    int st = 0;
    waitpid(p, &st, 0);
    return WIFEXITED(st) && WEXITSTATUS(st) == 0;
}

static int spawned(int fd, const char *what) {
    char num[16];
    snprintf(num, sizeof num, "%d", fd);
    char *av[] = {(char *)self_path, "shareflags", "child", num, (char *)what, NULL};
    pid_t p;
    fflush(stdout);
    if (posix_spawn(&p, self_path, NULL, NULL, av, environ) != 0) return 0;
    int st = 0;
    waitpid(p, &st, 0);
    return WIFEXITED(st) && WEXITSTATUS(st) == 0;
}

/* a program started by `fork` and `exec` (the flag is the description's, not the process's) */
static int exec_change(int fd, const char *what) {
    char num[16];
    snprintf(num, sizeof num, "%d", fd);
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
        char *av[] = {(char *)self_path, "shareflags", "child", num, (char *)what, NULL};
        execv(self_path, av);
        _exit(127);
    }
    int st = 0;
    waitpid(p, &st, 0);
    return WIFEXITED(st) && WEXITSTATUS(st) == 0;
}

/* The shutdown is made when the parent has been in its blocking call for a while: the parent's alarm handler, which runs in the call (a restarted one), writes the byte
 * the child waits for. (The child never sleeps for a time of its own.) */
static int go_fd[2];

static volatile int fired;

/* (a second alarm means the wait never ended: the test fails at once, not by the harness's bound) */
static void alarm_go(int sig) {
    (void)sig;
    if (fired++) {
        static const char m[] = "FAIL: a wait for the other process's shutdown(SHUT_RD) never ended\n";
        write(1, m, sizeof m - 1);
        _exit(1);
    }
    write(go_fd[1], "g", 1);
    alarm(8);
}

/* the wait ended: no second alarm */
static void waited(void) {
    alarm(0);
    fired = 0;
}

/* fork a child that shuts the read half of `fd` as soon as the byte arrives on `go_fd`; the parent asks for the byte (`alarm`) when it is about to block */
static pid_t shut_when_told(int fd) {
    pipe(go_fd);
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = alarm_go;
    sa.sa_flags = SA_RESTART;
    sigaction(SIGALRM, &sa, NULL);
    pid_t k = fork();
    if (k == 0) {
        char g;
        read(go_fd[0], &g, 1);
        shutdown(fd, SHUT_RD);
        _exit(0);
    }
    return k;
}

static int child_main(int argc, char **argv) {
    if (argc < 5) return 2;
    int fd = atoi(argv[3]);
    if (strcmp(argv[4], "set") == 0) {
        set_nonblock(fd, 1);
    } else if (strcmp(argv[4], "clear") == 0) {
        set_nonblock(fd, 0);
    } else if (strcmp(argv[4], "shut") == 0) {
        if (shutdown(fd, SHUT_RD) != 0) return 3;
    } else {
        return 2;
    }
    return 0;
}

/* SC3 (OD467): `shutdown(SHUT_WR)` by one holder of a socketpair end is the kernel socket's state, so every holder's next send is `EPIPE`; and (the OS) another holder's `poll(POLLOUT)` of an end
 * whose queue is full says what a write would now do, fail at once */
static void other_holders_see_the_shut_halves(void) {
    int sv[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0, "a socketpair for SHUT_WR");
#ifndef STANDALONE
    /* fill the end's queue: it is not writable now */
    set_nonblock(sv[0], 1);
    char junk[4096];
    memset(junk, 'j', sizeof junk);
    while (send(sv[0], junk, sizeof junk, 0) > 0) {}
    set_nonblock(sv[0], 0);
    struct pollfd full = {.fd = sv[0], .events = POLLOUT};
    if (poll(&full, 1, 0) != 0) {
        printf("FAIL: a full queue is not writable (setup)\n");
        failures++;
    }
#endif
    pid_t k = fork();
    if (k == 0) _exit(shutdown(sv[0], SHUT_WR) == 0 ? 0 : 1);
    int st = 0;
    waitpid(k, &st, 0);
    CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 0, "a child shuts the write half");
    errno = 0;
    CHECK(send(sv[0], "x", 1, MSG_NOSIGNAL) < 0 && errno == EPIPE, "the parent's send is EPIPE: the shut half is the socket's, not the child's");
#ifndef STANDALONE
    struct pollfd po = {.fd = sv[0], .events = POLLOUT};
    SILENT(poll(&po, 1, 0) == 1 && (po.revents & POLLOUT), "poll(POLLOUT) of another holder reports the write that now fails, though the queue is full");
#endif
    close(sv[0]);
    close(sv[1]);
}

/* SC3 (OD467): a shutter killed at any point leaves nothing half done. A child shuts the read half of ends one after the other and is killed after it has done some; whichever end the parent
 * finds at its end of stream, its peer's send fails with EPIPE (one act, in the socket: the old two writes, a flag and a bit on the peer, could be cut between them) */
static void a_shutter_that_is_killed_leaves_no_half_done_shutdown(void) {
    enum { PAIRS = 40, ROUNDS = 40 };
    int bad = 0, seen = 0;
    for (int round = 0; round < ROUNDS; round++) {
        int sv[PAIRS][2], sync[2];
        int ok = pipe(sync) == 0;
        for (int i = 0; i < PAIRS && ok; i++) ok = socketpair(AF_UNIX, SOCK_STREAM, 0, sv[i]) == 0;
        if (!ok) {
            bad++;
            break;
        }
        pid_t k = fork();
        if (k == 0) {
            for (int i = 0; i < PAIRS; i++) {
                shutdown(sv[i][0], SHUT_RD);
                if (write(sync[1], "s", 1) < 0) _exit(2);
            }
            _exit(0);
        }
        /* the child is killed after it has told of a few shutdowns, while it is making the next */
        int told = 1 + (round * 7) % 30;
        char b;
        for (int i = 0; i < told; i++) {
            if (read(sync[0], &b, 1) < 0) break;
        }
        kill(k, SIGKILL);
        int st = 0;
        waitpid(k, &st, 0);
        for (int i = 0; i < PAIRS; i++) {
            if (recv(sv[i][0], &b, 1, MSG_DONTWAIT) == 0) {
                seen++;
                errno = 0;
                if (!(send(sv[i][1], "x", 1, MSG_NOSIGNAL | MSG_DONTWAIT) < 0 && errno == EPIPE)) bad++;
            }
        }
        for (int i = 0; i < PAIRS; i++) {
            close(sv[i][0]);
            close(sv[i][1]);
        }
        close(sync[0]);
        close(sync[1]);
    }
    CHECK(bad == 0 && seen > 0, "a shutter killed at any point leaves the peer's write failing wherever the reader sees the end");
}

static int run_test(void) {
    int p[2], sv[2];
    char c;

    /* a pipe: the bytes of an unshared one are read in one call */
    CHECK(pipe(p) == 0, "a pipe");
    CHECK(write(p[1], "wxyz", 4) == 4, "four bytes written to a pipe of one process");
    unsigned long first = os_syscalls();
    char b0[8];
    ssize_t n0 = read(p[0], b0, sizeof b0);
    unsigned long used0 = os_syscalls() - first;
    CHECK(n0 == 4, "and read");
    CHECK(COUNTED || used0 == 1, "a read that finds bytes makes one system call, unshared");
    /* over fork */
    CHECK(!nonblock(p[0]), "it blocks");
    set_nonblock(p[0], 1);
    CHECK(forked_change(p[0], 'c', 1), "a fork child inherits the flag as the parent set it");
    CHECK(!nonblock(p[0]), "the parent sees what the child cleared");
    CHECK(forked_change(p[0], 's', 0), "the child sees that it is clear");
    CHECK(nonblock(p[0]), "the parent sees what the child set");
    CHECK(read(p[0], &c, 1) < 0 && errno == EAGAIN, "so a read of the empty pipe is EAGAIN");
    CHECK(!nonblock(p[1]), "the other end of the pipe is its own description");

    /* a started program, over the bundle (the child gets the same descriptors by number) */
    set_nonblock(p[0], 0);
    CHECK(exec_change(p[0], "set"), "a fork child that execs a program sets the flag");
    CHECK(nonblock(p[0]), "and the parent sees it");
    set_nonblock(p[0], 0);
    CHECK(spawned(p[0], "set"), "a started program sets the flag");
    CHECK(nonblock(p[0]), "and the parent sees it");
    CHECK(spawned(p[0], "clear"), "a started program clears it");
    CHECK(!nonblock(p[0]), "and the parent sees that");

    /* the bytes of a pipe are still read in one call */
    CHECK(write(p[1], "abcd", 4) == 4, "four bytes written");
    unsigned long before = os_syscalls();
    char buf[8];
    ssize_t n = read(p[0], buf, sizeof buf);
    unsigned long used = os_syscalls() - before;
    CHECK(n == 4, "and read");
    CHECK(COUNTED || used == 1, "a read that finds bytes makes one system call, shared");
    close(p[0]);
    close(p[1]);

#ifdef HAVE_EVENTFD
    /* an eventfd, over fork and a start */
    int e = eventfd(0, 0);
    CHECK(e >= 0 && !nonblock(e), "an eventfd blocks");
    CHECK(forked_change(e, 's', 0), "a fork child sets its flag");
    uint64_t v;
    CHECK(nonblock(e) && read(e, &v, 8) < 0 && errno == EAGAIN, "the parent sees it: EAGAIN");
    CHECK(spawned(e, "clear") && !nonblock(e), "a started program clears it, and the parent sees that");
    close(e);
#endif

    /* a socketpair: the flag, and the read half's shutdown */
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0, "a socketpair");
    CHECK(forked_change(sv[0], 's', 0) && nonblock(sv[0]), "a fork child sets its flag, the parent sees it");
    CHECK(read(sv[0], &c, 1) < 0 && errno == EAGAIN, "EAGAIN on the empty end");
    set_nonblock(sv[0], 0);
    CHECK(spawned(sv[0], "set") && nonblock(sv[0]), "a started program sets it, the parent sees it");
    set_nonblock(sv[0], 0);

    /* SHUT_RD in the other process ends a blocked read: the child shuts once the parent's alarm (which runs inside the blocked call) has told it to */
    pid_t k = shut_when_told(sv[0]);
    alarm(1);
    unsigned long sleeps0 = os_sleeps(), objects0 = os_sleep_objects();
    ssize_t r = read(sv[0], &c, 1);
    unsigned long sleeps = os_sleeps() - sleeps0, objects = os_sleep_objects() - objects0;
    waited();
    CHECK(r == 0, "a child's shutdown(SHUT_RD) ends the parent's blocked read with 0");
    CHECK(COUNTED || (sleeps >= 1 && objects == sleeps), "the blocked read of a shared socketpair end sleeps on one object (SC3: the end's own signals, no flag's event)");
    int st;
    waitpid(k, &st, 0);
    CHECK(read(sv[0], &c, 1) == 0, "and the end stays");
    close(sv[0]);
    close(sv[1]);

    /* the same over a started program, which shuts the read half before the parent reads */
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0, "another socketpair");
    CHECK(spawned(sv[1], "shut"), "a started program shuts the read half");
    CHECK(read(sv[1], &c, 1) == 0, "the parent's read of it is 0");
    close(sv[0]);
    close(sv[1]);

    /* poll: the call sleeps until a child's shutdown(SHUT_RD) makes a read ready */
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0, "a socketpair for poll");
    k = shut_when_told(sv[0]);
    alarm(1);
    struct pollfd pf = {.fd = sv[0], .events = POLLIN};
    int pr;
    while ((pr = poll(&pf, 1, -1)) < 0 && errno == EINTR) {} /* (the alarm's handler ended the first sleep: poll is never restarted) */
    waited();
    CHECK(pr == 1 && (pf.revents & POLLIN), "poll wakes for the other process's shutdown(SHUT_RD)");
    waitpid(k, &st, 0);
    close(sv[0]);
    close(sv[1]);
#ifdef HAVE_EVENTFD
    /* epoll: the end is registered before the child exists, so before the share (the fork shares it and rings the set, which must look again and bind the event) */
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0, "a socketpair for epoll");
    int ep = epoll_create1(0);
    struct epoll_event ee = {.events = EPOLLIN, .data.fd = sv[0]};
    CHECK(ep >= 0 && epoll_ctl(ep, EPOLL_CTL_ADD, sv[0], &ee) == 0, "an epoll set with the end registered");
    k = shut_when_told(sv[0]);
    alarm(1);
    struct epoll_event out;
    int er;
    while ((er = epoll_wait(ep, &out, 1, -1)) < 0 && errno == EINTR) {}
    waited();
    CHECK(er == 1 && (out.events & EPOLLIN), "epoll_wait wakes for the other process's shutdown(SHUT_RD)");
    waitpid(k, &st, 0);
    close(ep);
    close(sv[0]);
    close(sv[1]);
#endif

    other_holders_see_the_shut_halves();
    a_shutter_that_is_killed_leaves_no_half_done_shutdown();

    printf(failures ? "FAILED\n" : "done\n");
    return failures ? 1 : 0;
}

int shareflags_test(int argc, char **argv) {
    self_path = argv[0];
    if (argc > 2 && strcmp(argv[2], "child") == 0) return child_main(argc, argv);
    return run_test();
}

#ifdef STANDALONE
int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "shareflags") == 0) return shareflags_test(argc, argv); /* (a program this one started) */
    char *a[8] = {argv[0], "shareflags", NULL};
    int n = 2;
    for (int i = 1; i < argc && n < 7; i++) a[n++] = argv[i];
    a[n] = NULL;
    return shareflags_test(n, a);
}
#endif
