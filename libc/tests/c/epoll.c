/* `ctest epoll` (EPL1, OD280): Linux's epoll over pipes, socketpairs, TCP and UDP over loopback, the wait's own timer and a
 * signal. The same program is built for a Linux host (STANDALONE, `scripts/posix_tests.py --epoll-c`) and for the OS: both print the
 * lines of `epoll.expected`, so every line here is what Linux does.
 *
 * Nothing is ordered by time: a thread knows what another has done by a pipe or a join, and an event that travels through the network
 * stack is waited for until it is there. Two checks have no host counterpart (OD277: a port cannot bind a port, and EPOLLET waits for
 * EPL3); they print nothing unless they fail. */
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
#include <arpa/inet.h>
#include <netinet/in.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <sys/time.h>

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

static int ctl(int ep, int op, int fd, unsigned events, unsigned long long key) {
    struct epoll_event e;
    memset(&e, 0, sizeof e);
    e.events = events;
    e.data.u64 = key;
    return epoll_ctl(ep, op, fd, &e);
}

#define ADD(ep, fd, events, key) ctl(ep, EPOLL_CTL_ADD, fd, events, key)
#define MOD(ep, fd, events, key) ctl(ep, EPOLL_CTL_MOD, fd, events, key)
#define DEL(ep, fd) ctl(ep, EPOLL_CTL_DEL, fd, 0, 0)

/* One look, not waiting: how many are ready, and the events of `key` (0: not among them). */
static int look(int ep, unsigned long long key, unsigned *events) {
    struct epoll_event ev[16];
    int n = epoll_wait(ep, ev, 16, 0);
    *events = 0;
    for (int i = 0; i < n; i++)
        if (ev[i].data.u64 == key) *events = ev[i].events;
    return n;
}

/* Is exactly one ready, `key` with exactly `want`? (Prints what was seen when not.) */
static int only(int ep, unsigned long long key, unsigned want) {
    unsigned got;
    int n = look(ep, key, &got);
    if (n == 1 && got == want) return 1;
    printf("DEBUG ready %d, key %llu has %#x, wanted %#x\n", n, key, got, want);
    return 0;
}

static int none(int ep) {
    unsigned got;
    int n = look(ep, 0, &got);
    if (n != 0) printf("DEBUG ready %d, wanted none\n", n);
    return n == 0;
}

/* Wait until `key` has every bit of `want` (what crosses the stack is not there at once): then exactly `want`? */
static int until(int ep, unsigned long long key, unsigned want) {
    unsigned got = 0;
    for (int tries = 0; tries < 1000; tries++) {
        struct epoll_event ev[16];
        int n = epoll_wait(ep, ev, 16, 5000);
        if (n <= 0) break;
        for (int i = 0; i < n; i++)
            if (ev[i].data.u64 == key) got = ev[i].events;
        if ((got & want) == want) break;
        /* (ready with less than was asked: the rest is on its way) */
        usleep(1000);
    }
    if (got == want) return 1;
    printf("DEBUG key %llu has %#x, wanted %#x\n", key, got, want);
    return 0;
}

static void pipes(void) {
    int ep = epoll_create1(0);
    int p[2];
    char b[8];
    CHECK(ep >= 0 && pipe(p) == 0, "an epoll set and a pipe");
    CHECK(ADD(ep, p[0], EPOLLIN, 1) == 0 && none(ep), "add the read end: nothing is ready");
    CHECK(write(p[1], "ab", 2) == 2 && only(ep, 1, EPOLLIN), "a write makes it readable, with the caller's data");
    CHECK(only(ep, 1, EPOLLIN), "level: it is reported again while it is readable");
    CHECK(read(p[0], b, 1) == 1 && only(ep, 1, EPOLLIN), "level: and with one byte left");
    CHECK(read(p[0], b, 1) == 1 && none(ep), "drained: nothing");
    CHECK(ADD(ep, p[0], EPOLLIN, 1) < 0 && errno == EEXIST, "add twice is EEXIST");
    CHECK(MOD(ep, p[1], EPOLLOUT, 2) < 0 && errno == ENOENT, "modify what was not added is ENOENT");
    CHECK(DEL(ep, p[1]) < 0 && errno == ENOENT, "delete what was not added is ENOENT");
    CHECK(ADD(ep, p[1], EPOLLOUT, 2) == 0 && only(ep, 2, EPOLLOUT), "the write end has room");
    CHECK(DEL(ep, p[1]) == 0 && none(ep), "deleted: no more reports");

    /* ONESHOT */
    CHECK(MOD(ep, p[0], EPOLLIN | EPOLLONESHOT, 3) == 0 && write(p[1], "c", 1) == 1 && only(ep, 3, EPOLLIN), "oneshot reports once");
    CHECK(none(ep), "oneshot: then not again, though it is still readable");
    CHECK(write(p[1], "d", 1) == 1 && none(ep), "oneshot: not for another write either");
    CHECK(MOD(ep, p[0], EPOLLIN | EPOLLONESHOT, 4) == 0 && only(ep, 4, EPOLLIN) && none(ep), "oneshot: modify arms it once more");
    CHECK(MOD(ep, p[0], EPOLLIN, 5) == 0 && only(ep, 5, EPOLLIN), "and modify makes it level again");

    /* DEL */
    CHECK(DEL(ep, p[0]) == 0 && none(ep), "delete stops the reports of a readable pipe");
    CHECK(ADD(ep, p[0], EPOLLIN, 6) == 0 && only(ep, 6, EPOLLIN), "added when already readable: reported");
    CHECK(read(p[0], b, 8) == 2, "drain");

    /* a dup keeps the description in the set; the last close removes it */
    int d = dup(p[0]);
    CHECK(d >= 0 && close(p[0]) == 0 && write(p[1], "e", 1) == 1 && only(ep, 6, EPOLLIN), "closed but dup'ed: still reported");
    CHECK(DEL(ep, d) < 0 && errno == ENOENT, "the other descriptor is not the one that was added");
    CHECK(close(d) == 0 && none(ep), "the last close removes a ready descriptor");
    close(p[1]);

    /* the ends of a pipe */
    CHECK(pipe(p) == 0 && ADD(ep, p[0], EPOLLIN, 7) == 0, "a second pipe");
    CHECK(write(p[1], "f", 1) == 1 && close(p[1]) == 0 && only(ep, 7, EPOLLIN | EPOLLHUP), "writer gone with data left: in and hangup");
    CHECK(read(p[0], b, 8) == 1 && only(ep, 7, EPOLLHUP), "writer gone, drained: hangup alone");
    CHECK(close(p[0]) == 0 && none(ep), "closed");
    CHECK(pipe(p) == 0 && ADD(ep, p[1], EPOLLOUT, 8) == 0 && close(p[0]) == 0 && only(ep, 8, EPOLLOUT | EPOLLERR),
          "reader gone: out and error on the write end");
    CHECK(MOD(ep, p[1], 0, 9) == 0 && only(ep, 9, EPOLLERR), "an error is reported though nothing was asked");
    close(p[1]);

    /* refusals */
    CHECK(ADD(ep, p[0], EPOLLIN, 1) < 0 && errno == EBADF, "add of a closed descriptor is EBADF");
    CHECK(ADD(p[0], 0, EPOLLIN, 1) < 0 && errno == EBADF, "a closed epoll descriptor is EBADF");
    int q[2];
    CHECK(pipe(q) == 0 && ADD(q[0], q[1], EPOLLOUT, 1) < 0 && errno == EINVAL, "epoll_ctl on a pipe is EINVAL");
    struct epoll_event ev[4];
    CHECK(epoll_wait(q[0], ev, 4, 0) < 0 && errno == EINVAL, "epoll_wait on a pipe is EINVAL");
    CHECK(epoll_wait(ep, ev, 0, 0) < 0 && errno == EINVAL, "maxevents 0 is EINVAL");
    CHECK(epoll_create(0) < 0 && errno == EINVAL, "epoll_create(0) is EINVAL");
    CHECK(epoll_create1(1) < 0 && errno == EINVAL, "epoll_create1 with an unknown flag is EINVAL");
    CHECK(ADD(ep, ep, EPOLLIN, 1) < 0 && errno == EINVAL, "an epoll set cannot be added to itself");
    CHECK(MOD(ep, q[0], EPOLLIN | EPOLLEXCLUSIVE, 1) < 0 && errno == EINVAL, "modify cannot ask for exclusive");
    CHECK(ADD(ep, q[0], EPOLLIN | EPOLLEXCLUSIVE, 10) == 0 && write(q[1], "g", 1) == 1 && only(ep, 10, EPOLLIN),
          "an exclusive registration reports");
    CHECK(MOD(ep, q[0], EPOLLIN, 1) < 0 && errno == EINVAL, "an exclusive registration cannot be modified");
    CHECK(DEL(ep, q[0]) == 0, "but can be deleted");
    int f = open("epoll.tmp", O_CREAT | O_RDWR, 0600);
    CHECK(f >= 0 && ADD(ep, f, EPOLLIN, 1) < 0 && errno == EPERM, "a regular file is EPERM");
    close(f);
    unlink("epoll.tmp");
#ifndef STANDALONE
    /* (OS only, silent: another epoll set is refused, OD277; edge triggering is EPL3's) */
    int other = epoll_create1(0);
    if (!(ADD(ep, other, EPOLLIN, 1) < 0 && errno == EINVAL)) { printf("FAIL: an epoll fd added to a set is EINVAL\n"); failures++; }
    if (!(ADD(ep, q[0], EPOLLIN | EPOLLET, 1) < 0 && errno == EINVAL)) { printf("FAIL: EPOLLET is EINVAL\n"); failures++; }
    close(other);
#endif
    close(q[0]);
    close(q[1]);
    CHECK(close(ep) == 0, "close the set");
}

static void socketpairs(void) {
    int ep = epoll_create1(EPOLL_CLOEXEC);
    int s[2];
    char b[8];
    CHECK(ep >= 0 && socketpair(AF_UNIX, SOCK_STREAM, 0, s) == 0, "a socketpair");
    CHECK(ADD(ep, s[0], EPOLLIN | EPOLLRDHUP, 1) == 0 && none(ep), "nothing to read");
    CHECK(MOD(ep, s[0], EPOLLIN | EPOLLOUT | EPOLLRDHUP, 1) == 0 && only(ep, 1, EPOLLOUT), "writable");
    CHECK(MOD(ep, s[0], EPOLLIN | EPOLLRDHUP, 1) == 0 && send(s[1], "hi", 2, 0) == 2 && only(ep, 1, EPOLLIN), "readable");
    CHECK(recv(s[0], b, 8, 0) == 2 && none(ep), "read");
    CHECK(shutdown(s[1], SHUT_WR) == 0 && only(ep, 1, EPOLLIN | EPOLLRDHUP), "the peer shut down writing: rdhup, no hangup");
    CHECK(MOD(ep, s[0], EPOLLIN, 1) == 0 && only(ep, 1, EPOLLIN), "rdhup is reported only when asked for");
    CHECK(MOD(ep, s[0], EPOLLIN | EPOLLRDHUP, 1) == 0 && close(s[1]) == 0 && only(ep, 1, EPOLLIN | EPOLLRDHUP | EPOLLHUP),
          "the peer closed: in, rdhup and hangup");
    CHECK(send(s[0], "x", 1, MSG_NOSIGNAL) < 0 && errno == EPIPE, "a send to a closed peer is EPIPE, with no signal");
    close(s[0]);

    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, s) == 0 && send(s[1], "q", 1, 0) == 1, "another, with a byte queued");
    CHECK(shutdown(s[0], SHUT_RD) == 0 && read(s[0], b, 8) == 1 && read(s[0], b, 8) == 0, "what was queued is read after SHUT_RD, then the end");
    CHECK(shutdown(s[0], SHUT_WR) == 0 && send(s[0], "x", 1, MSG_NOSIGNAL) < 0 && errno == EPIPE, "a send after SHUT_WR is EPIPE, with no signal");
    CHECK(shutdown(s[0], 3) < 0 && errno == EINVAL, "shutdown with an unknown how is EINVAL");
    struct sockaddr_in to;
    memset(&to, 0, sizeof to);
    to.sin_family = AF_INET;
    CHECK(sendto(s[1], "x", 1, MSG_NOSIGNAL, (struct sockaddr *)&to, sizeof to) < 0 && errno == EISCONN, "a send with an address is EISCONN");
    close(s[0]);
    close(s[1]);

    /* maxevents: what did not fit is reported by the next call */
    int a[2], c[2], d[2];
    CHECK(pipe(a) == 0 && pipe(c) == 0 && pipe(d) == 0, "three pipes");
    CHECK(write(a[1], "x", 1) == 1 && write(c[1], "x", 1) == 1 && write(d[1], "x", 1) == 1, "all readable");
    CHECK(ADD(ep, a[0], EPOLLIN, 0) == 0 && ADD(ep, c[0], EPOLLIN, 1) == 0 && ADD(ep, d[0], EPOLLIN, 2) == 0, "all added");
    struct epoll_event ev[2];
    unsigned seen = 0;
    int n = epoll_wait(ep, ev, 2, 0);
    for (int i = 0; i < n; i++) seen |= 1u << ev[i].data.u32;
    CHECK(n == 2, "maxevents 2 gives 2");
    n = epoll_wait(ep, ev, 2, 0);
    for (int i = 0; i < n; i++) seen |= 1u << ev[i].data.u32;
    CHECK(seen == 7, "and the next call gives the third");
    close(a[0]); close(a[1]); close(c[0]); close(c[1]); close(d[0]); close(d[1]);
    close(ep);
}

/* ---- threads ---- */

static int shared_ep;
static int data_events, quit_events;
static int woke[2];

static void *one_shot_waiter(void *arg) {
    (void)arg;
    struct epoll_event ev[2];
    int n = epoll_wait(shared_ep, ev, 2, -1);
    for (int i = 0; i < n; i++) {
        if (ev[i].data.u32 == 1) __atomic_fetch_add(&data_events, 1, __ATOMIC_SEQ_CST);
        if (ev[i].data.u32 == 2) __atomic_fetch_add(&quit_events, 1, __ATOMIC_SEQ_CST);
    }
    if (write(woke[1], "w", 1) != 1) return (void *)1;
    return NULL;
}

static void *blocked_waiter(void *arg) {
    struct epoll_event ev;
    int n = epoll_wait(shared_ep, &ev, 1, -1);
    *(int *)arg = n == 1 && ev.data.u32 == 9 && ev.events == EPOLLIN;
    return NULL;
}

static void threads(void) {
    int data[2], quit[2], late[2];
    char b;
    shared_ep = epoll_create1(0);
    CHECK(shared_ep >= 0 && pipe(data) == 0 && pipe(quit) == 0 && pipe(woke) == 0, "a set for two threads");
    CHECK(ADD(shared_ep, data[0], EPOLLIN | EPOLLONESHOT, 1) == 0 && ADD(shared_ep, quit[0], EPOLLIN, 2) == 0, "added");
    pthread_t t[2];
    pthread_create(&t[0], NULL, one_shot_waiter, NULL);
    pthread_create(&t[1], NULL, one_shot_waiter, NULL);
    CHECK(write(data[1], "d", 1) == 1 && read(woke[0], &b, 1) == 1, "one event, one thread returns");
    CHECK(write(quit[1], "q", 1) == 1 && read(woke[0], &b, 1) == 1, "the other returns when told to");
    pthread_join(t[0], NULL);
    pthread_join(t[1], NULL);
    CHECK(data_events == 1 && quit_events == 1, "two threads and one event: one woke for it");
    close(shared_ep);

    /* a descriptor added while another thread is already in epoll_wait */
    shared_ep = epoll_create1(0);
    int got = 0;
    pthread_t w;
    CHECK(shared_ep >= 0 && pipe(late) == 0 && write(late[1], "l", 1) == 1, "a readable pipe not yet added");
    pthread_create(&w, NULL, blocked_waiter, &got);
    CHECK(ADD(shared_ep, late[0], EPOLLIN, 9) == 0, "added while a thread waits");
    pthread_join(w, NULL);
    CHECK(got, "and the waiting thread is told");
    close(shared_ep);
    close(data[0]); close(data[1]); close(quit[0]); close(quit[1]); close(woke[0]); close(woke[1]); close(late[0]); close(late[1]);
}

/* ---- the wait's timer, and a signal ---- */

static volatile sig_atomic_t alarms;
static void on_alarm(int s) { (void)s; alarms++; }

static void alarm_in_ms(int ms) {
    struct itimerval it;
    memset(&it, 0, sizeof it);
    it.it_value.tv_usec = ms * 1000;
    setitimer(ITIMER_REAL, &it, NULL);
}

static void timers(void) {
    int ep = epoll_create1(0);
    int p[2];
    struct epoll_event ev;
    CHECK(ep >= 0 && pipe(p) == 0 && ADD(ep, p[0], EPOLLIN, 1) == 0, "a quiet pipe");
    CHECK(epoll_wait(ep, &ev, 1, 50) == 0, "a wait with a timeout ends with nothing");
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_alarm;
    sigemptyset(&sa.sa_mask);
    CHECK(sigaction(SIGALRM, &sa, NULL) == 0, "a handler for SIGALRM");
    alarm_in_ms(100);
    CHECK(epoll_wait(ep, &ev, 1, -1) < 0 && errno == EINTR && alarms == 1, "a signal interrupts a wait with no timeout");
    sigset_t block, old, open_mask;
    sigemptyset(&block);
    sigaddset(&block, SIGALRM);
    sigprocmask(SIG_BLOCK, &block, &old);
    alarm_in_ms(20);
    CHECK(epoll_wait(ep, &ev, 1, 200) == 0 && alarms == 1, "a blocked signal does not interrupt");
    sigemptyset(&open_mask);
    CHECK(epoll_pwait(ep, &ev, 1, -1, &open_mask) < 0 && errno == EINTR && alarms == 2, "epoll_pwait lets it in");
    sigset_t now;
    sigprocmask(SIG_BLOCK, NULL, &now);
    CHECK(sigismember(&now, SIGALRM) == 1, "and puts the mask back");
    sigprocmask(SIG_SETMASK, &old, NULL);
    signal(SIGALRM, SIG_DFL);
    close(p[0]);
    close(p[1]);
    close(ep);
}

/* ---- the network, over loopback ---- */

#define PORT 7420

static struct sockaddr_in loopback(int port) {
    struct sockaddr_in a;
    memset(&a, 0, sizeof a);
    a.sin_family = AF_INET;
    a.sin_port = htons((uint16_t)port);
    inet_pton(AF_INET, "127.0.0.1", &a.sin_addr);
    return a;
}

static void tcp(void) {
    int ep = epoll_create1(0);
    int one = 1;
    char b[8];
    struct sockaddr_in a = loopback(PORT);
    int l = socket(AF_INET, SOCK_STREAM, 0);
    setsockopt(l, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    CHECK(bind(l, (struct sockaddr *)&a, sizeof a) == 0 && listen(l, 4) == 0, "a listener");
    CHECK(ADD(ep, l, EPOLLIN, 1) == 0 && none(ep), "no connection yet");
    int c = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0);
    CHECK(c >= 0, "a socket that does not block");
    /* (added before it is connected: the set must follow it to what it becomes) */
    int cep = epoll_create1(0);
    CHECK(ADD(cep, c, EPOLLIN | EPOLLRDHUP, 2) == 0, "added before connect");
    int r = connect(c, (struct sockaddr *)&a, sizeof a);
    CHECK(r == 0 || errno == EINPROGRESS, "connect");
    CHECK(MOD(cep, c, EPOLLOUT, 2) == 0 && until(cep, 2, EPOLLOUT), "connected: writable");
    CHECK(until(ep, 1, EPOLLIN), "the listener is readable");
    int s = accept(l, NULL, NULL);
    CHECK(s >= 0 && none(ep), "accepted: the listener is quiet");
    CHECK(ADD(ep, s, EPOLLIN | EPOLLRDHUP, 3) == 0 && none(ep), "the server's side has nothing to read");
    CHECK(send(c, "ping", 4, 0) == 4 && until(ep, 3, EPOLLIN), "data arrives");
    CHECK(until(ep, 3, EPOLLIN), "level over TCP");
    CHECK(recv(s, b, 8, 0) == 4 && none(ep), "drained");
    CHECK(MOD(cep, c, EPOLLIN | EPOLLRDHUP, 4) == 0 && none(cep), "nothing for the client yet");
    CHECK(shutdown(c, SHUT_WR) == 0 && until(ep, 3, EPOLLIN | EPOLLRDHUP), "the client shut down writing: rdhup at the server");
    CHECK(recv(s, b, 8, 0) == 0, "end of stream");
    CHECK(close(s) == 0 && until(cep, 4, EPOLLIN | EPOLLRDHUP | EPOLLHUP), "the server closed: in, rdhup, hangup at the client");
    CHECK(close(c) == 0 && none(cep), "a closed socket is gone from its set");
    close(cep);

    /* a look that does not wait, one event at a time, right after a connect changed what the socket is */
    int one_ep = epoll_create1(0);
    int c2 = socket(AF_INET, SOCK_STREAM, 0);
    struct epoll_event ev;
    CHECK(ADD(one_ep, c2, EPOLLOUT, 7) == 0 && connect(c2, (struct sockaddr *)&a, sizeof a) == 0, "added, then connected");
    CHECK(epoll_wait(one_ep, &ev, 1, 0) == 1 && ev.data.u64 == 7 && ev.events == EPOLLOUT, "writable at once");
    close(c2);
    close(one_ep);
    close(l);
    CHECK(none(ep), "and a closed listener from its");

    /* UDP */
    struct sockaddr_in u = loopback(PORT + 1);
    int rx = socket(AF_INET, SOCK_DGRAM, 0);
    int tx = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(bind(rx, (struct sockaddr *)&u, sizeof u) == 0, "a UDP socket");
    CHECK(ADD(ep, rx, EPOLLIN, 5) == 0 && none(ep), "no datagram yet");
    CHECK(sendto(tx, "d", 1, 0, (struct sockaddr *)&u, sizeof u) == 1 && until(ep, 5, EPOLLIN), "a datagram arrives");
    CHECK(recv(rx, b, 8, 0) == 1 && none(ep), "received");
    CHECK(ADD(ep, tx, EPOLLOUT, 6) == 0 && only(ep, 6, EPOLLOUT), "a UDP socket is writable");
    close(rx);
    close(tx);
    close(ep);
}

int epoll_test(int argc, char **argv) {
    (void)argc;
    (void)argv;
    failures = 0;
    pipes();
    socketpairs();
    threads();
    timers();
    tcp();
    printf("epoll: %d failures\n", failures);
    return failures != 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) { return epoll_test(argc, argv); }
#endif
