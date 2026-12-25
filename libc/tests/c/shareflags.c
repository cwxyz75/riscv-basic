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
#if defined(__linux__) || !defined(STANDALONE)
#include <sys/eventfd.h>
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

#ifdef STANDALONE
static unsigned long os_syscalls(void) { return 0; }
#define COUNTED 1
#else
extern unsigned long long __os_syscall_count(void);
static unsigned long os_syscalls(void) { return (unsigned long)__os_syscall_count(); }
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

    /* SHUT_RD in the other process ends a blocked read: the child shuts after the parent has had time to sleep in read */
    pid_t k = fork();
    if (k == 0) {
        nap(100);
        shutdown(sv[0], SHUT_RD);
        _exit(0);
    }
    ssize_t r = read(sv[0], &c, 1);
    CHECK(r == 0, "a child's shutdown(SHUT_RD) ends the parent's blocked read with 0");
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
