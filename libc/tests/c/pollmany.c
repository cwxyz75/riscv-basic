/* `ctest pollmany` (EPL1, OD280): `poll` over 1000 pipes, of which 3 become ready in a known order, 100 times; and `poll` and `select`
 * as a program sees them while the set they watch changes. The same program is built for a Linux host (STANDALONE,
 * `scripts/posix_tests.py --pollmany-c`) and for the OS: both print the lines of `pollmany.expected`.
 *
 * On the OS it also counts the system calls of one `poll` (the C library's own counter): with nothing changed since the last, they are
 * the same for 1000 descriptors as for 10, and a wait past a second makes no more of them than a short one. And of one `epoll_wait`,
 * with the registrations it looks at: the same for the same number ready, whatever the number registered. */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <spawn.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
#include <sys/epoll.h>
#include <sys/resource.h>
#include <sys/select.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/wait.h>

#define PIPES 1000
#define ROUNDS 100
/* The system calls of a `poll` that finds nothing, at most: the signal check and the take from the port (and room for a clock). */
#define CALLS_AT_MOST 4

extern char **environ;

#ifdef STANDALONE
static unsigned long __os_syscall_count(void) { return 0; }
static unsigned long __os_epoll_looked(void) { return 0; }
#else
unsigned long __os_syscall_count(void);
unsigned long __os_epoll_looked(void);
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

/* What one `epoll_wait` of 4 that gives `want` costs, the second time it is asked. */
struct cost {
    unsigned long calls, looked;
};

static struct cost wait_cost(int ep, int want, int *right) {
    struct epoll_event ev[4];
    if (epoll_wait(ep, ev, 4, 0) != want) *right = 0;
    unsigned long calls = __os_syscall_count(), looked = __os_epoll_looked();
    if (epoll_wait(ep, ev, 4, 0) != want) *right = 0;
    struct cost c = {__os_syscall_count() - calls, __os_epoll_looked() - looked};
    return c;
}

static int same(const char *what, struct cost few, struct cost many) {
    if (few.calls == many.calls && few.looked == many.looked) return 1;
    printf("DEBUG %s: %lu calls and %lu looked at among few, %lu and %lu among many\n", what, few.calls, few.looked, many.calls,
           many.looked);
    return 0;
}

/* A set of the first `n` pipes, 3 of them readable. */
static int pipes_set(int n, unsigned events) {
    int ep = epoll_create1(0);
    struct epoll_event e = {.events = events};
    for (int i = 0; i < n; i++) {
        e.data.u32 = (unsigned)i;
        if (epoll_ctl(ep, EPOLL_CTL_ADD, rd[i], &e)) return -1;
    }
    return ep;
}

#define SHUT 500

static void epoll_costs(void) {
    char c;
    int right = 1;
    int few = pipes_set(10, EPOLLIN), many = pipes_set(PIPES, EPOLLIN);
    for (int i = 0; i < 3; i++)
        if (write(wr[i], "e", 1) != 1) right = 0;
    struct cost a = wait_cost(few, 3, &right), b = wait_cost(many, 3, &right);
    for (int i = 0; i < 3; i++)
        if (read(rd[i], &c, 1) != 1) right = 0;
    CHECK(few >= 0 && many >= 0 && right && same("level", a, b), "epoll_wait with 3 ready costs the same among 1000 as among 10");
    close(few);
    close(many);

    /* edge-triggered: the same, the writes made before each wait */
    few = pipes_set(10, EPOLLIN | EPOLLET);
    many = pipes_set(PIPES, EPOLLIN | EPOLLET);
    struct cost cost[2];
    int sets[2] = {few, many};
    for (int k = 0; k < 2; k++) {
        struct epoll_event ev[4];
        for (int i = 0; i < 3; i++)
            if (write(wr[i], "e", 1) != 1) right = 0;
        unsigned long calls = __os_syscall_count(), looked = __os_epoll_looked();
        if (epoll_wait(sets[k], ev, 4, 0) != 3) right = 0;
        cost[k].calls = __os_syscall_count() - calls;
        cost[k].looked = __os_epoll_looked() - looked;
        for (int i = 0; i < 3; i++)
            if (read(rd[i], &c, 1) != 1) right = 0;
    }
    CHECK(few >= 0 && many >= 0 && right && same("edge", cost[0], cost[1]), "and edge-triggered");
    close(few);
    close(many);

    /* registrations that are ready with no signal to say so (an end shut for writing is writable for good): no more of them are
     * taken than are reported, and each has its turn */
    static int ends[SHUT][2];
    static char seen[SHUT];
    few = epoll_create1(0);
    many = epoll_create1(0);
    struct epoll_event e = {.events = EPOLLOUT};
    for (int i = 0; i < SHUT; i++) {
        if (socketpair(AF_UNIX, SOCK_STREAM, 0, ends[i]) || shutdown(ends[i][0], SHUT_WR)) right = 0;
        e.data.u32 = (unsigned)i;
        if (i < 10 && epoll_ctl(few, EPOLL_CTL_ADD, ends[i][0], &e)) right = 0;
        if (epoll_ctl(many, EPOLL_CTL_ADD, ends[i][0], &e)) right = 0;
    }
    a = wait_cost(few, 4, &right);
    b = wait_cost(many, 4, &right);
    CHECK(right && same("always", a, b), "4 of 500 that are always ready cost what 4 of 10 do");
    int turns = 0;
    for (int k = 0; k < (SHUT + 3) / 4; k++) {
        struct epoll_event ev[4];
        int n = epoll_wait(many, ev, 4, 0);
        for (int i = 0; i < n; i++) {
            turns += !seen[ev[i].data.u32];
            seen[ev[i].data.u32] = 1;
        }
    }
    CHECK(turns == SHUT, "and each of the 500 has its turn");
    for (int i = 0; i < SHUT; i++) {
        close(ends[i][0]);
        close(ends[i][1]);
    }
    close(few);
    close(many);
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

/* Write until the other end holds no more: did it end with EAGAIN? */
static int fill(int fd) {
    static char block[4096];
    for (int i = 0; i < 100000; i++)
        if (write(fd, block, sizeof block) < 0) return errno == EAGAIN;
    return 0;
}

/* Read until there is no more: did it end with EAGAIN? */
static int drain(int fd) {
    static char block[4096];
    for (int i = 0; i < 100000; i++) {
        ssize_t r = read(fd, block, sizeof block);
        if (r <= 0) return r < 0 && errno == EAGAIN;
    }
    return 0;
}

static int writable(int fd) {
    struct pollfd p = {fd, POLLOUT, 0};
    return poll(&p, 1, 0) == 1 && p.revents == POLLOUT;
}

/* what an event loop asks of its descriptors: that no call waits */
static void nonblocking(void) {
    int s[2], p[2];
    char b[8];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0, s) == 0, "a socketpair that does not block");
    CHECK(read(s[0], b, 8) < 0 && errno == EAGAIN && recv(s[0], b, 8, 0) < 0 && errno == EAGAIN, "nothing to read is EAGAIN");
    CHECK(fcntl(s[0], F_GETFL) == (O_RDWR | O_NONBLOCK), "and says so");
    CHECK(send(s[1], "a", 1, 0) == 1 && recv(s[0], b, 8, 0) == 1 && b[0] == 'a', "a byte crosses");
    CHECK(writable(s[0]) && fill(s[0]) && !writable(s[0]), "a full socket is EAGAIN, and not writable");
    CHECK(drain(s[1]) && writable(s[0]), "drained: writable again");
    close(s[0]);
    close(s[1]);

    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, s) == 0 && fcntl(s[0], F_GETFL) == O_RDWR, "a socketpair that blocks");
    CHECK(recv(s[0], b, 8, MSG_DONTWAIT) < 0 && errno == EAGAIN, "MSG_DONTWAIT on a recv");
    CHECK(send(s[1], "b", 1, MSG_DONTWAIT | MSG_NOSIGNAL) == 1 && recv(s[0], b, 8, MSG_DONTWAIT) == 1, "and on a send and a recv");
    CHECK(fcntl(s[0], F_SETFL, O_RDWR | O_NONBLOCK) == 0 && read(s[0], b, 8) < 0 && errno == EAGAIN, "fcntl makes it not block");
    CHECK(fcntl(s[0], F_SETFL, O_RDWR) == 0 && fcntl(s[0], F_GETFL) == O_RDWR, "and block again");
    CHECK(close(s[1]) == 0 && fcntl(s[0], F_SETFL, O_NONBLOCK) == 0 && read(s[0], b, 8) == 0, "the peer closed: the end, not EAGAIN");
    close(s[0]);

    CHECK(pipe(p) == 0 && fcntl(p[0], F_GETFL) == O_RDONLY && fcntl(p[1], F_GETFL) == O_WRONLY, "a pipe's ends are one way each");
    CHECK(read(p[1], b, 8) < 0 && errno == EBADF && write(p[0], "x", 1) < 0 && errno == EBADF && read(p[1], b, 0) < 0 &&
              errno == EBADF && write(p[0], "x", 0) < 0 && errno == EBADF,
          "each the wrong way is EBADF");
    CHECK(fcntl(p[0], F_SETFL, O_NONBLOCK) == 0 && read(p[0], b, 8) < 0 && errno == EAGAIN, "an empty pipe that does not block");
    CHECK(fcntl(p[1], F_SETFL, O_NONBLOCK) == 0 && fill(p[1]) && !writable(p[1]), "a full one");
    CHECK(drain(p[0]) && writable(p[1]), "drained");
    CHECK(close(p[1]) == 0 && read(p[0], b, 8) == 0, "the writer gone: the end");
    close(p[0]);
}

/* standard input is a pipe holding "abc" whose writer is gone */
static void at_the_end_of_a_pipe(void) {
    struct pollfd p = {0, POLLIN | POLLOUT, 0};
    char b[8];
    CHECK(fcntl(0, F_GETFL) == O_RDONLY, "standard input is a pipe to read");
    CHECK(poll(&p, 1, -1) == 1 && p.revents == (POLLIN | POLLHUP), "bytes left and the writer gone: in and hangup");
    int edge = epoll_create1(0);
    struct epoll_event want = {.events = EPOLLIN | EPOLLET, .data.u32 = 8}, told;
    CHECK(epoll_ctl(edge, EPOLL_CTL_ADD, 0, &want) == 0 && epoll_wait(edge, &told, 1, -1) == 1 &&
              told.events == (EPOLLIN | EPOLLHUP) && epoll_wait(edge, &told, 1, 0) == 0,
          "and once to an edge-triggered set");
    CHECK(read(0, b, 8) == 3, "the bytes");
    CHECK(epoll_wait(edge, &told, 1, 0) == 0, "reading them is no event");
    close(edge);
    CHECK(poll(&p, 1, -1) == 1 && p.revents == POLLHUP, "at the end: hangup alone");
    int ep = epoll_create1(0);
    struct epoll_event e = {.events = EPOLLIN, .data.u32 = 7}, got;
    CHECK(epoll_ctl(ep, EPOLL_CTL_ADD, 0, &e) == 0 && epoll_wait(ep, &got, 1, -1) == 1 && got.events == EPOLLHUP,
          "and to epoll");
    CHECK(read(0, b, 8) == 0, "the end");
    close(ep);
}

/* this program again, its standard input the read end of a pipe (`pipein.expected`: on the OS the suite serves the start) */
static int spawnin(const char *self) {
    int p[2], st = -1;
    failures = 0;
    if (pipe(p) || write(p[1], "abc", 3) != 3) return 1;
    fcntl(p[1], F_SETFD, FD_CLOEXEC);
    close(p[1]);
    fflush(stdout);
    char *av[] = {(char *)self, "pollmany", "stdin", NULL};
    int was_in = dup(0);
    if (dup2(p[0], 0) != 0) return 1;
    pid_t child = -1;
    int r = posix_spawn(&child, self, NULL, NULL, av, environ);
    if (was_in >= 0) {
        dup2(was_in, 0);
        close(was_in);
    } else {
        close(0);
    }
    CHECK(r == 0 && waitpid(child, &st, 0) == child && st == 0, "a program started on a pipe's end");
    printf("pipein: %d failures\n", failures);
    return failures != 0;
}

int pollmany_test(int argc, char **argv) {
    /* (the OS's `ctest` hands on `ctest pollmany <mode>`, the host's build is `pollmany <mode>`: the mode is the last word) */
    const char *mode = argc > 1 ? argv[argc - 1] : "";
    if (strcmp(mode, "spawnin") == 0) return spawnin(argv[0]);
    failures = 0;
    if (strcmp(mode, "stdin") == 0) {
        setvbuf(stdout, NULL, _IOLBF, 0);
        at_the_end_of_a_pipe();
        return failures != 0;
    }
    struct rlimit lim;
    getrlimit(RLIMIT_NOFILE, &lim);
    lim.rlim_cur = 4096;
    setrlimit(RLIMIT_NOFILE, &lim);
    thousand();
    epoll_costs();
    changes();
    nonblocking();
    printf("pollmany: %d failures\n", failures);
    return failures != 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) { return pollmany_test(argc, argv); }
#endif
