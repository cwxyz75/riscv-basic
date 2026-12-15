/* `ctest pollmany` (EPL1, OD280): `poll` over 1000 pipes, of which 3 become ready in a known order, 100 times; and `poll` and `select`
 * as a program sees them while the set they watch changes. The same program is built for a Linux host (STANDALONE,
 * `scripts/posix_tests.py --pollmany-c`) and for the OS: both print the lines of `pollmany.expected`.
 *
 * On the OS it also counts the system calls of one `poll` (the C library's own counter): with nothing changed since the last, they are
 * the same for 1000 descriptors as for 10, and a wait past a second makes no more of them than a short one. */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
#include <sys/resource.h>
#include <sys/select.h>
#include <sys/time.h>
#include <sys/wait.h>

#define PIPES 1000
#define ROUNDS 100
/* The system calls of a `poll` that finds nothing, at most: the signal check and the take from the port (and room for a clock). */
#define CALLS_AT_MOST 4

#ifdef STANDALONE
static unsigned long __os_syscall_count(void) { return 0; }
#else
unsigned long __os_syscall_count(void);
#endif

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

static int rd[PIPES], wr[PIPES];
static struct pollfd fds[PIPES];
static long polls;

static int counted_poll(struct pollfd *f, nfds_t n, int timeout) {
    polls++;
    return poll(f, n, timeout);
}

/* Are exactly the pipes of `set` readable in `fds`? */
static int exactly(const int *set, int n) {
    for (int i = 0; i < PIPES; i++) {
        int want = 0;
        for (int k = 0; k < n; k++)
            if (set[k] == i) want = POLLIN;
        if (fds[i].revents != want) {
            printf("DEBUG pipe %d has %#x, wanted %#x\n", i, fds[i].revents, want);
            return 0;
        }
    }
    return 1;
}

static void thousand(void) {
    int made = 0;
    for (; made < PIPES; made++) {
        int p[2];
        if (pipe(p)) break;
        rd[made] = p[0];
        wr[made] = p[1];
        fds[made].fd = p[0];
        fds[made].events = POLLIN;
    }
    CHECK(made == PIPES, "1000 pipes");
    CHECK(counted_poll(fds, PIPES, 0) == 0, "nothing is ready");
    int right = 1;
    for (int round = 0; round < ROUNDS; round++) {
        /* three of them, a different three each round, one after the other */
        int set[3] = {(round * 7) % PIPES, (round * 131 + 500) % PIPES, PIPES - 1 - round};
        for (int k = 0; k < 3; k++) {
            if (write(wr[set[k]], "x", 1) != 1) right = 0;
            if (counted_poll(fds, PIPES, -1) != k + 1 || !exactly(set, k + 1)) right = 0;
        }
        for (int k = 0; k < 3; k++) {
            char c;
            if (read(rd[set[k]], &c, 1) != 1) right = 0;
        }
        if (counted_poll(fds, PIPES, 0) != 0) right = 0;
    }
    CHECK(right, "100 rounds: each poll told exactly the pipes written so far");
    printf("polls: %ld\n", polls);

    /* the cost of a poll that finds nothing changed */
    counted_poll(fds, 10, 0);
    counted_poll(fds, 10, 0);
    unsigned long before = __os_syscall_count();
    counted_poll(fds, 10, 0);
    unsigned long small = __os_syscall_count() - before;
    counted_poll(fds, PIPES, 0);
    counted_poll(fds, PIPES, 0);
    before = __os_syscall_count();
    int n = counted_poll(fds, PIPES, 0);
    unsigned long big = __os_syscall_count() - before;
    if (big != small || big > CALLS_AT_MOST) printf("DEBUG a poll makes %lu calls with 10 and %lu with 1000\n", small, big);
    CHECK(n == 0 && big == small && big <= CALLS_AT_MOST, "a poll with nothing changed makes the same few system calls for 1000 pipes as for 10");
    before = __os_syscall_count();
    int a = counted_poll(fds, PIPES, 20);
    unsigned long quick = __os_syscall_count() - before;
    before = __os_syscall_count();
    int b = counted_poll(fds, PIPES, 1500);
    unsigned long slow = __os_syscall_count() - before;
    if (quick != slow) printf("DEBUG a wait of 20 ms makes %lu calls and of 1500 ms %lu\n", quick, slow);
    CHECK(a == 0 && b == 0 && quick == slow, "a wait past a second makes no more system calls than a short one");
}

static void *write_one(void *arg) {
    usleep(20000);
    if (write(*(int *)arg, "t", 1) != 1) return (void *)1;
    return NULL;
}

static volatile sig_atomic_t alarms, chlds;
static int self[2];
static void on_alarm(int s) { (void)s; alarms++; }
static void on_chld(int s) {
    (void)s;
    chlds++;
    if (write(self[1], "c", 1) != 1) chlds += 100;
}

static int catch(int sig, void (*f)(int)) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = f;
    sigemptyset(&sa.sa_mask);
    return sigaction(sig, &sa, NULL);
}

static void changes(void) {
    char c;
    /* another thread makes one of many ready while this one waits */
    pthread_t th;
    pthread_create(&th, NULL, write_one, &wr[500]);
    int n = poll(fds, PIPES, -1);
    pthread_join(th, NULL);
    int only = 500;
    CHECK(n == 1 && exactly(&only, 1) && read(rd[500], &c, 1) == 1, "a write from another thread ends a wait on 1000");

    /* descriptors closed, reused, listed twice and dup'ed */
    close(rd[3]);
    close(wr[3]);
    n = poll(fds, 10, 0);
    CHECK(n == 1 && fds[3].revents == POLLNVAL, "a closed descriptor is POLLNVAL");
    int p[2];
    CHECK(pipe(p) == 0 && p[0] == rd[3], "a new pipe takes the number");
    rd[3] = p[0];
    wr[3] = p[1];
    CHECK(poll(fds, 10, 0) == 0, "and is watched afresh: nothing to read");
    CHECK(write(wr[3], "n", 1) == 1 && poll(fds, 10, -1) == 1 && fds[3].revents == POLLIN && read(rd[3], &c, 1) == 1, "then readable");
    int d = dup(rd[4]);
    struct pollfd two[4] = {{rd[4], POLLIN, 0}, {d, POLLIN, 0}, {rd[4], 0, 0}, {-1, POLLIN, 0}};
    CHECK(write(wr[4], "d", 1) == 1 && poll(two, 4, -1) == 2 && two[0].revents == POLLIN && two[1].revents == POLLIN &&
              two[2].revents == 0 && two[3].revents == 0,
          "one pipe under two numbers, twice over: each entry hears what it asked for");
    close(d);
    CHECK(read(rd[4], &c, 1) == 1 && poll(two, 1, 0) == 0, "drained");
    struct pollfd ends[2] = {{rd[5], POLLIN, 0}, {wr[6], POLLOUT, 0}};
    close(wr[5]);
    close(rd[6]);
    CHECK(poll(ends, 2, -1) == 2 && ends[0].revents == POLLHUP && ends[1].revents == (POLLOUT | POLLERR),
          "the other end gone: hangup for a reader, error for a writer");
    int f = open("pollmany.tmp", O_CREAT | O_RDWR, 0600);
    struct pollfd file = {f, POLLIN | POLLOUT, 0};
    CHECK(f >= 0 && poll(&file, 1, -1) == 1 && file.revents == (POLLIN | POLLOUT), "a regular file is always ready");
    close(f);
    unlink("pollmany.tmp");

    /* select */
    fd_set r, w;
    FD_ZERO(&r);
    FD_ZERO(&w);
    FD_SET(rd[0], &r);
    FD_SET(rd[1], &r);
    FD_SET(wr[1], &w);
    int top = 64; /* (every pipe named below is under it) */
    struct timeval tv = {5, 0};
    CHECK(write(wr[1], "s", 1) == 1 && select(top, &r, &w, NULL, &tv) == 2 && !FD_ISSET(rd[0], &r) && FD_ISSET(rd[1], &r) &&
              FD_ISSET(wr[1], &w),
          "select: the readable pipe and the writable end");
    CHECK(read(rd[1], &c, 1) == 1, "drained");
    FD_ZERO(&r);
    FD_SET(rd[3], &r);
    close(rd[7]);
    FD_SET(rd[7], &r);
    tv.tv_sec = 0;
    tv.tv_usec = 0;
    CHECK(select(top, &r, NULL, NULL, &tv) < 0 && errno == EBADF, "select of a closed descriptor is EBADF");

    /* a signal ends the wait */
    catch(SIGALRM, on_alarm);
    struct itimerval it;
    memset(&it, 0, sizeof it);
    it.it_value.tv_usec = 100000;
    setitimer(ITIMER_REAL, &it, NULL);
    CHECK(poll(fds, 3, -1) < 0 && errno == EINTR && alarms == 1, "a signal interrupts a poll with no timeout");
    signal(SIGALRM, SIG_DFL);

    /* a child's end is heard by a poll: its handler writes to a pipe that is polled */
    CHECK(pipe(self) == 0, "a pipe for the handler");
    catch(SIGCHLD, on_chld);
    fflush(stdout);
    pid_t child = fork();
    if (child == 0) {
        usleep(50000);
        _exit(0);
    }
    struct pollfd s[2] = {{self[0], POLLIN, 0}, {rd[0], POLLIN, 0}};
    do {
        n = poll(s, 2, -1);
    } while (n < 0 && errno == EINTR);
    int status = -1;
    CHECK(child > 0 && n == 1 && s[0].revents == POLLIN && chlds == 1, "a child's end is heard while polling");
    CHECK(waitpid(child, &status, 0) == child && status == 0, "and it is waited for");
    signal(SIGCHLD, SIG_DFL);
}

int pollmany_test(int argc, char **argv) {
    (void)argc;
    (void)argv;
    failures = 0;
    struct rlimit lim;
    getrlimit(RLIMIT_NOFILE, &lim);
    lim.rlim_cur = 4096;
    setrlimit(RLIMIT_NOFILE, &lim);
    thousand();
    changes();
    printf("pollmany: %d failures\n", failures);
    return failures != 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) { return pollmany_test(argc, argv); }
#endif
