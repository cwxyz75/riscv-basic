/* `ctest epoll` (EPL1, EPL3, OD280): Linux's epoll over pipes, socketpairs, TCP and UDP over loopback, the wait's own timer and a
 * signal, level- and edge-triggered (`EPOLLET` over `eventfd`, `timerfd` and `signalfd` too). The same program is built for a Linux host (STANDALONE, `scripts/posix_tests.py --epoll-c`) and for the OS: both print the
 * lines of `epoll.expected`, so every line here is what Linux does.
 *
 * Nothing is ordered by time: a thread knows what another has done by a pipe or a join, and an event that travels through the network
 * stack is waited for until it is there. One check has no host counterpart (OD277: a port cannot bind a port); it prints nothing
 * unless it fails. */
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
#include <sys/eventfd.h>
#include <sys/select.h>
#include <sys/signalfd.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/timerfd.h>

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
    /* (OS only, silent: another epoll set is refused, OD277) */
    int other = epoll_create1(0);
    if (!(ADD(ep, other, EPOLLIN, 1) < 0 && errno == EINVAL)) { printf("FAIL: an epoll fd added to a set is EINVAL\n"); failures++; }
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

/* ---- edge-triggered (EPL3): an event is told once, when it happens, with what is true then ---- */

#define ET EPOLLET

static void nonblock(int fd) { fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) | O_NONBLOCK); }

/* Write until there is no room: did it end with EAGAIN? How much went in: `*sent`. */
static int fill(int fd, long *sent) {
    static char block[4096];
    long total = 0;
    for (int i = 0; i < 20000; i++) {
        ssize_t w = write(fd, block, sizeof block);
        if (w < 0) {
            if (sent) *sent = total;
            return errno == EAGAIN;
        }
        total += w;
    }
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

static void edge_pipes(void) {
    int ep = epoll_create1(0);
    int other = epoll_create1(0);
    int p[2], q[2];
    char b[8];
    CHECK(ep >= 0 && other >= 0 && pipe(p) == 0 && pipe(q) == 0, "edge: two pipes and two sets");
    nonblock(p[0]);
    nonblock(q[0]);
    nonblock(q[1]);
    CHECK(ADD(ep, p[0], EPOLLIN | ET, 1) == 0 && ADD(other, p[0], EPOLLIN | ET, 1) == 0 && none(ep), "edge: add, nothing is ready");
    CHECK(write(p[1], "a", 1) == 1 && write(p[1], "b", 1) == 1 && only(ep, 1, EPOLLIN), "edge: two writes before a wait give one report");
    CHECK(none(ep), "edge: not again while it stays readable");
    CHECK(only(other, 1, EPOLLIN) && none(other), "edge: another set is told on its own");
    CHECK(write(p[1], "c", 1) == 1 && only(ep, 1, EPOLLIN) && none(ep), "edge: a third write gives another, though the pipe never emptied");
    CHECK(read(p[0], b, 1) == 1 && none(ep), "edge: a partial read is no event");
    CHECK(drain(p[0]) && none(ep), "edge: drained to EAGAIN");
    CHECK(write(p[1], "d", 1) == 1 && only(ep, 1, EPOLLIN) && none(ep), "edge: and then the next write is told");
    CHECK(MOD(ep, p[0], EPOLLIN | ET, 2) == 0 && only(ep, 2, EPOLLIN) && none(ep), "edge: modify tells what is true again, once");
    CHECK(DEL(ep, p[0]) == 0 && ADD(ep, p[0], EPOLLIN | ET, 3) == 0 && only(ep, 3, EPOLLIN) && none(ep),
          "edge: added when already readable: once");
    CHECK(MOD(ep, p[0], EPOLLIN, 4) == 0 && only(ep, 4, EPOLLIN) && only(ep, 4, EPOLLIN), "edge: modified to level: every time");
    CHECK(MOD(ep, p[0], EPOLLIN | ET | EPOLLONESHOT, 5) == 0 && only(ep, 5, EPOLLIN) && none(ep), "edge oneshot: once");
    CHECK(write(p[1], "e", 1) == 1 && none(ep), "edge oneshot: not for another write");
    CHECK(MOD(ep, p[0], EPOLLIN | ET | EPOLLONESHOT, 6) == 0 && only(ep, 6, EPOLLIN) && none(ep),
          "edge oneshot: modify arms it, and tells what is there");
    CHECK(MOD(ep, p[0], EPOLLIN | ET, 7) == 0 && only(ep, 7, EPOLLIN), "edge: armed");
    CHECK(drain(p[0]) && close(p[1]) == 0 && only(ep, 7, EPOLLHUP) && none(ep), "edge: the writer gone: one hangup");
    CHECK(close(p[0]) == 0 && close(other) == 0, "edge: closed");

    /* the write end */
    CHECK(ADD(ep, q[1], EPOLLOUT | ET, 8) == 0 && only(ep, 8, EPOLLOUT) && none(ep), "edge: a write end has room, told once");
    CHECK(write(q[1], "x", 1) == 1 && read(q[0], b, 1) == 1 && none(ep), "edge: room that was never gone is no event");
    CHECK(fill(q[1], NULL) && none(ep), "edge: filled to EAGAIN");
    CHECK(drain(q[0]) && only(ep, 8, EPOLLOUT) && none(ep), "edge: and drained: room again, told once");
    CHECK(close(q[0]) == 0 && only(ep, 8, EPOLLOUT | EPOLLERR) && none(ep), "edge: the reader gone: told once");
    CHECK(close(q[1]) == 0, "edge: closed");

    /* what does not fit in one call is not lost */
    int a[3][2];
    int made = 1;
    for (int i = 0; i < 3; i++)
        made &= pipe(a[i]) == 0 && ADD(ep, a[i][0], EPOLLIN | ET, (unsigned)i) == 0 && write(a[i][1], "x", 1) == 1;
    CHECK(made, "edge: three readable pipes");
    struct epoll_event ev;
    unsigned seen = 0;
    int told = 0;
    for (int i = 0; i < 3; i++)
        if (epoll_wait(ep, &ev, 1, 0) == 1) {
            told++;
            seen |= 1u << ev.data.u32;
        }
    CHECK(told == 3 && seen == 7 && none(ep), "edge: one at a time, each once");
    for (int i = 0; i < 3; i++) {
        close(a[i][0]);
        close(a[i][1]);
    }
    close(ep);
}

struct edge_wait {
    int ep;
    int n;
    unsigned events;
};

static void *edge_waiter(void *arg) {
    struct edge_wait *w = arg;
    struct epoll_event ev;
    w->n = epoll_wait(w->ep, &ev, 1, -1);
    w->events = w->n == 1 ? ev.events : 0;
    return NULL;
}

static void edge_socketpairs(void) {
    int ep = epoll_create1(0);
    int s[2], t[2], u[2], v[2], w[2];
    char b[8];
    CHECK(ep >= 0 && socketpair(AF_UNIX, SOCK_STREAM, 0, s) == 0 && socketpair(AF_UNIX, SOCK_STREAM, 0, t) == 0, "edge: socketpairs");
    CHECK(ADD(ep, s[0], EPOLLIN | EPOLLOUT | ET, 1) == 0 && only(ep, 1, EPOLLOUT) && none(ep), "edge: writable, told once");
    CHECK(send(s[1], "ab", 2, 0) == 2 && only(ep, 1, EPOLLIN | EPOLLOUT) && none(ep), "edge: bytes arrive: what is true, once");
    CHECK(send(s[1], "c", 1, 0) == 1 && only(ep, 1, EPOLLIN | EPOLLOUT) && none(ep), "edge: more bytes, never drained: once more");
    CHECK(recv(s[0], b, 1, 0) == 1 && send(s[0], "d", 1, 0) == 1 && none(ep), "edge: a read and a send of its own are no event");
    CHECK(DEL(ep, s[0]) == 0, "edge: deleted");

    nonblock(t[0]);
    nonblock(t[1]);
    CHECK(ADD(ep, t[0], EPOLLOUT | ET, 2) == 0 && only(ep, 2, EPOLLOUT) && none(ep), "edge: asked for room alone");
    CHECK(send(t[1], "x", 1, 0) == 1 && none(ep), "edge: bytes that arrive are not told to who asked for room");
    CHECK(fill(t[0], NULL) && none(ep), "edge: filled to EAGAIN");
    CHECK(drain(t[1]) && only(ep, 2, EPOLLOUT), "edge: the peer drained it: room again");
    CHECK(DEL(ep, t[0]) == 0, "edge: deleted");

    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, u) == 0 && ADD(ep, u[0], EPOLLIN | EPOLLRDHUP | ET, 3) == 0 && none(ep), "edge: a quiet end");
    CHECK(shutdown(u[1], SHUT_WR) == 0 && only(ep, 3, EPOLLIN | EPOLLRDHUP) && none(ep), "edge: the peer shut down writing: once");
    CHECK(DEL(ep, u[0]) == 0, "edge: deleted");

    /* what the library alone knows */
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, v) == 0 && ADD(ep, v[0], EPOLLIN | EPOLLRDHUP | ET, 4) == 0 && none(ep), "edge: another");
    CHECK(shutdown(v[0], SHUT_RD) == 0 && only(ep, 4, EPOLLIN | EPOLLRDHUP) && none(ep), "edge: its own SHUT_RD, told once");
    CHECK(shutdown(v[0], SHUT_WR) == 0 && only(ep, 4, EPOLLIN | EPOLLRDHUP | EPOLLHUP) && none(ep), "edge: and SHUT_WR: hangup, once");
    CHECK(MOD(ep, v[0], EPOLLIN | EPOLLRDHUP | ET, 5) == 0 && only(ep, 5, EPOLLIN | EPOLLRDHUP | EPOLLHUP) && none(ep),
          "edge: modify tells it again, once");
    CHECK(DEL(ep, v[0]) == 0, "edge: deleted");
    struct edge_wait waiting = {epoll_create1(0), 0, 0};
    pthread_t th;
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, w) == 0 && ADD(waiting.ep, w[0], EPOLLIN | ET, 6) == 0, "edge: a set for a thread");
    pthread_create(&th, NULL, edge_waiter, &waiting);
    usleep(10000);
    CHECK(shutdown(w[0], SHUT_RD) == 0, "edge: SHUT_RD while it waits");
    pthread_join(th, NULL);
    CHECK(waiting.n == 1 && waiting.events == EPOLLIN && none(waiting.ep), "edge: the waiting thread is told, once");
    close(waiting.ep);
    close(w[0]);
    close(w[1]);

    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, w) == 0 && ADD(ep, w[0], EPOLLIN | EPOLLRDHUP | ET, 7) == 0 && none(ep), "edge: another pair");
    CHECK(send(w[1], "q", 1, 0) == 1 && only(ep, 7, EPOLLIN), "edge: a byte");
    CHECK(close(w[1]) == 0 && only(ep, 7, EPOLLIN | EPOLLRDHUP | EPOLLHUP) && none(ep), "edge: and the peer closed: once");
    close(w[0]);
    close(s[0]); close(s[1]); close(t[0]); close(t[1]); close(u[0]); close(u[1]); close(v[0]); close(v[1]);
    close(ep);
}

static void edge_eventfds(void) {
    int ep = epoll_create1(0);
    uint64_t one = 1, got = 0;
    int e = eventfd(0, EFD_NONBLOCK);
    CHECK(ep >= 0 && e >= 0 && ADD(ep, e, EPOLLIN | ET, 1) == 0 && none(ep), "edge: an eventfd at 0");
    CHECK(write(e, &one, 8) == 8 && only(ep, 1, EPOLLIN) && none(ep), "edge: a write, told once");
    CHECK(write(e, &one, 8) == 8 && only(ep, 1, EPOLLIN) && none(ep), "edge: another write, though never read");
    CHECK(read(e, &got, 8) == 8 && got == 2 && none(ep), "edge: a read is nothing to who asked for reading");
    CHECK(write(e, &one, 8) == 8 && MOD(ep, e, EPOLLIN | ET, 2) == 0 && only(ep, 2, EPOLLIN) && none(ep), "edge: modify, once");
    close(e);

    e = eventfd(0, EFD_NONBLOCK);
    CHECK(ADD(ep, e, EPOLLOUT | ET, 3) == 0 && only(ep, 3, EPOLLOUT) && none(ep), "edge: an eventfd with room, told once");
    CHECK(write(e, &one, 8) == 8 && none(ep), "edge: a write is nothing to who asked for room");
    CHECK(read(e, &got, 8) == 8 && only(ep, 3, EPOLLOUT) && none(ep), "edge: a read is");
    CHECK(read(e, &got, 8) < 0 && errno == EAGAIN && none(ep), "edge: a read that finds nothing is no event");
    close(e);

    e = eventfd(0, EFD_NONBLOCK | EFD_SEMAPHORE);
    uint64_t three = 3;
    CHECK(ADD(ep, e, EPOLLIN | EPOLLOUT | ET, 4) == 0 && only(ep, 4, EPOLLOUT), "edge: a semaphore eventfd, both asked");
    CHECK(write(e, &three, 8) == 8 && only(ep, 4, EPOLLIN | EPOLLOUT) && none(ep), "edge: a write: what is true, once");
    CHECK(read(e, &got, 8) == 8 && got == 1 && only(ep, 4, EPOLLIN | EPOLLOUT) && none(ep), "edge: one taken: room was made");
    close(e);
    close(ep);
}

static void arm_timer(int fd, long first_ns, long every_ns) {
    struct itimerspec t;
    memset(&t, 0, sizeof t);
    t.it_value.tv_nsec = first_ns;
    t.it_interval.tv_nsec = every_ns;
    timerfd_settime(fd, 0, &t, NULL);
}

/* The next report, waited for. */
static int next(int ep, unsigned long long key, unsigned want) {
    struct epoll_event ev;
    return epoll_wait(ep, &ev, 1, 5000) == 1 && ev.data.u64 == key && ev.events == want;
}

static void edge_timers(void) {
    int ep = epoll_create1(0);
    uint64_t got = 0;
    int t = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK);
    CHECK(ep >= 0 && t >= 0 && ADD(ep, t, EPOLLIN | ET, 1) == 0 && none(ep), "edge: a timer not set");
    arm_timer(t, 1000000, 0);
    CHECK(next(ep, 1, EPOLLIN) && none(ep), "edge: it expires: once");
    arm_timer(t, 1000000, 0);
    CHECK(next(ep, 1, EPOLLIN) && none(ep), "edge: set again and expired again, never read");
    arm_timer(t, 1000000, 1000000);
    CHECK(next(ep, 1, EPOLLIN), "edge: a periodic timer");
    usleep(20000);
    CHECK(none(ep), "edge: periods that pass unread are no event");
    CHECK(read(t, &got, 8) == 8 && got >= 2 && next(ep, 1, EPOLLIN), "edge: read, and the next period is told");
    close(t);
    close(ep);
}

static void edge_signals(void) {
    int ep = epoll_create1(0);
    sigset_t set, old;
    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    sigaddset(&set, SIGUSR2);
    sigprocmask(SIG_BLOCK, &set, &old);
    int s = signalfd(-1, &set, SFD_NONBLOCK);
    struct signalfd_siginfo info[2];
    CHECK(ep >= 0 && s >= 0 && ADD(ep, s, EPOLLIN | ET, 1) == 0 && none(ep), "edge: a signalfd with nothing pending");
    CHECK(raise(SIGUSR1) == 0 && only(ep, 1, EPOLLIN) && none(ep), "edge: a signal, told once");
    CHECK(raise(SIGUSR1) == 0 && none(ep), "edge: the same one again, still pending, is no event");
    CHECK(raise(SIGUSR2) == 0 && only(ep, 1, EPOLLIN) && none(ep), "edge: another signal, though never drained");
    CHECK(read(s, info, sizeof info) == (ssize_t)sizeof info && none(ep), "edge: both read");
    CHECK(raise(SIGUSR1) == 0 && only(ep, 1, EPOLLIN) && none(ep), "edge: and the next is told");
    CHECK(read(s, info, sizeof info) == (ssize_t)sizeof info[0], "edge: read");
    close(s);
    close(ep);
    sigprocmask(SIG_SETMASK, &old, NULL);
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

/* ---- a signal that only the call's mask lets in, with and without something ready ---- */

static volatile sig_atomic_t usr1s;
static void on_usr1(int s) { (void)s; usr1s++; }

static int usr1_pending(void) {
    sigset_t p;
    return sigpending(&p) == 0 && sigismember(&p, SIGUSR1) == 1;
}

/* Something ready is answered, and no handler runs: the old mask is back first and blocks the signal. */
static int kept(void) { return usr1s == 0 && usr1_pending(); }

static void ready_and_signalled(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_usr1;
    sigemptyset(&sa.sa_mask);
    sigset_t block, old, open_mask;
    sigemptyset(&block);
    sigaddset(&block, SIGUSR1);
    sigemptyset(&open_mask);
    int p[2], q[2];
    struct timespec five = {5, 0}, now = {0, 0};
    struct epoll_event ev;
    CHECK(sigaction(SIGUSR1, &sa, NULL) == 0 && sigprocmask(SIG_BLOCK, &block, &old) == 0 && pipe(p) == 0 && pipe(q) == 0 &&
              write(p[1], "x", 1) == 1,
          "a ready pipe, a quiet one, and SIGUSR1 blocked");
    CHECK(raise(SIGUSR1) == 0, "and pending");
    struct pollfd in = {p[0], POLLIN, 0};
    CHECK(ppoll(&in, 1, &five, &open_mask) == 1 && in.revents == POLLIN && kept(), "ppoll answers the ready pipe and runs no handler");
    in.revents = 0;
    CHECK(ppoll(&in, 1, &now, &open_mask) == 1 && kept(), "and with no time to wait");
    struct pollfd bad = {1000, POLLIN, 0};
    CHECK(ppoll(&bad, 1, &five, &open_mask) == 1 && bad.revents == POLLNVAL && kept(), "and a descriptor that is not open");
    struct pollfd both[2] = {{q[0], POLLIN, 0}, {1000, POLLIN, 0}};
    CHECK(ppoll(both, 2, &five, &open_mask) == 1 && kept(), "and the same beside a quiet pipe");
    fd_set set;
    FD_ZERO(&set);
    FD_SET(p[0], &set);
    CHECK(pselect(p[0] + 1, &set, NULL, NULL, &five, &open_mask) == 1 && FD_ISSET(p[0], &set) && kept(), "pselect answers it too");
    int level = epoll_create1(0), edge = epoll_create1(0), quiet = epoll_create1(0);
    CHECK(ADD(level, p[0], EPOLLIN, 1) == 0 && epoll_pwait(level, &ev, 1, 5000, &open_mask) == 1 && ev.events == EPOLLIN && kept(),
          "epoll_pwait answers it");
    CHECK(epoll_pwait(level, &ev, 1, -1, &open_mask) == 1 && kept(), "and again, with no timeout");
    CHECK(ADD(edge, p[0], EPOLLIN | EPOLLET, 2) == 0 && epoll_pwait(edge, &ev, 1, 5000, &open_mask) == 1 && ev.events == EPOLLIN && kept(),
          "edge: a new registration's event is answered");
    CHECK(write(p[1], "y", 1) == 1 && epoll_pwait(edge, &ev, 1, 5000, &open_mask) == 1 && kept(), "edge: and a new write's");
    CHECK(ADD(quiet, q[0], EPOLLIN, 3) == 0 && epoll_pwait(quiet, &ev, 1, 0, &open_mask) == 0 && kept(),
          "epoll_pwait that does not wait finds nothing and says so, the signal left pending");
    FD_ZERO(&set);
    FD_SET(q[0], &set);
    struct pollfd none_in = {q[0], POLLIN, 0};
    CHECK(ppoll(&none_in, 1, &now, &open_mask) < 0 && errno == EINTR && usr1s == 1 && !usr1_pending(),
          "ppoll that does not wait and finds nothing is EINTR");
    CHECK(raise(SIGUSR1) == 0 && pselect(q[0] + 1, &set, NULL, NULL, &five, &open_mask) < 0 && errno == EINTR && usr1s == 2,
          "pselect with nothing ready is EINTR");
    CHECK(raise(SIGUSR1) == 0 && epoll_pwait(quiet, &ev, 1, 5000, &open_mask) < 0 && errno == EINTR && usr1s == 3,
          "epoll_pwait with nothing ready is EINTR");
    CHECK(sigprocmask(SIG_SETMASK, &old, NULL) == 0 && signal(SIGUSR1, SIG_DFL) != SIG_ERR, "the mask and the action as they were");
    close(level);
    close(edge);
    close(quiet);
    close(p[0]);
    close(p[1]);
    close(q[0]);
    close(q[1]);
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

static int tcp_socket_to(const struct sockaddr_in *a) {
    int c = socket(AF_INET, SOCK_STREAM, 0);
    return connect(c, (const struct sockaddr *)a, sizeof *a) == 0 ? c : -1;
}

static void edge_network(void) {
    int ep = epoll_create1(0);
    int cep = epoll_create1(0);
    int one = 1;
    char b[16];
    struct sockaddr_in a = loopback(PORT + 10);
    int l = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0);
    setsockopt(l, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    CHECK(bind(l, (struct sockaddr *)&a, sizeof a) == 0 && listen(l, 4) == 0, "edge: a listener");
    CHECK(ADD(ep, l, EPOLLIN | ET, 1) == 0 && none(ep), "edge: no connection yet");
    int c1 = tcp_socket_to(&a);
    CHECK(c1 >= 0 && until(ep, 1, EPOLLIN) && none(ep), "edge: a connection, told once");
    int c2 = tcp_socket_to(&a);
    CHECK(c2 >= 0 && until(ep, 1, EPOLLIN) && none(ep), "edge: another, though the first was not accepted");
    /* a non-blocking accept does not wait: a connection that waited in the stack's queue is handed to the accept already posted, the stack
     * answers in a moment, and the listener says so (POLLIN) when it does */
    int s1 = -1, s2 = -1;
    for (int i = 0; i < 4 && (s1 < 0 || s2 < 0); i++) {
        int *s = s1 < 0 ? &s1 : &s2;
        *s = accept(l, NULL, NULL);
        if (*s < 0 && errno != EAGAIN) {
            printf("edge: accept failed, errno %d\n", errno);
            break;
        }
        if (*s < 0) {
            struct pollfd w = {l, POLLIN, 0};
            poll(&w, 1, 5000);
        }
    }
    CHECK(s1 >= 0 && s2 >= 0 && accept(l, NULL, NULL) < 0 && errno == EAGAIN && none(ep), "edge: both accepted, to EAGAIN");

    nonblock(s1);
    CHECK(ADD(ep, s1, EPOLLIN | EPOLLRDHUP | ET, 2) == 0 && none(ep), "edge: a connection with nothing to read");
    CHECK(send(c1, "ping", 4, 0) == 4 && until(ep, 2, EPOLLIN) && none(ep), "edge: data arrives, told once");
    CHECK(send(c1, "pong", 4, 0) == 4 && until(ep, 2, EPOLLIN) && none(ep), "edge: more data, never drained");
    CHECK(recv(s1, b, 16, 0) == 8 && recv(s1, b, 16, 0) < 0 && errno == EAGAIN && none(ep), "edge: drained to EAGAIN");
    CHECK(send(c1, "ping", 4, 0) == 4 && until(ep, 2, EPOLLIN), "edge: and the next data is told");
    CHECK(recv(s1, b, 16, 0) == 4, "edge: read");

    nonblock(c1);
    CHECK(ADD(cep, c1, EPOLLOUT | ET, 3) == 0 && until(cep, 3, EPOLLOUT) && none(cep), "edge: a connection with room, told once");
    long sent = 0, got = 0;
    CHECK(fill(c1, &sent) && sent > 0, "edge: sent until EAGAIN");
    static char block[4096];
    for (int i = 0; i < 100000 && got < sent; i++) {
        struct pollfd p = {s1, POLLIN, 0};
        if (poll(&p, 1, 5000) != 1) break;
        ssize_t r = recv(s1, block, sizeof block, 0);
        if (r > 0) got += r;
    }
    CHECK(got == sent && until(cep, 3, EPOLLOUT), "edge: the peer drained it: room again is told");

    CHECK(shutdown(c1, SHUT_WR) == 0 && until(ep, 2, EPOLLIN | EPOLLRDHUP), "edge: the peer shut down writing");
    close(c1);
    close(c2);
    close(s1);
    close(s2);
    close(l);
    close(cep);

    /* a refused connect is known to the library alone once its notice is read */
    struct sockaddr_in closed = loopback(PORT + 11);
    int c = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0);
    int r = connect(c, (struct sockaddr *)&closed, sizeof closed);
    CHECK(r < 0 && errno == EINPROGRESS, "edge: a connect to a closed port");
    struct pollfd p = {c, POLLOUT, 0};
    struct epoll_event ev;
    CHECK(poll(&p, 1, 5000) == 1 && (p.revents & POLLERR), "edge: refused");
    /* the refusal is a level of the connection (CONNECT_FAILED, never cleared): a poll that asks for something else now looks at a failed connect with nothing to wait for, and says so at once */
    struct pollfd pw = {c, POLLOUT | POLLIN, 0};
    CHECK(poll(&pw, 1, 5000) == 1 && (pw.revents & POLLERR), "edge: a poll that asks for more, after the refusal, is told at once");
    int rep = epoll_create1(0);
    CHECK(ADD(rep, c, EPOLLOUT | ET, 4) == 0 && epoll_wait(rep, &ev, 1, 0) == 1 && (ev.events & EPOLLERR) && none(rep),
          "edge: added after the refusal: told once");
    close(rep);
    close(c);

    /* UDP */
    struct sockaddr_in u = loopback(PORT + 12), o = loopback(PORT + 13);
    int rx = socket(AF_INET, SOCK_DGRAM, 0);
    int tx = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(bind(rx, (struct sockaddr *)&u, sizeof u) == 0 && ADD(ep, rx, EPOLLIN | ET, 5) == 0 && none(ep), "edge: a UDP socket");
    CHECK(sendto(tx, "d", 1, 0, (struct sockaddr *)&u, sizeof u) == 1 && until(ep, 5, EPOLLIN) && none(ep), "edge: a datagram, told once");
    CHECK(sendto(tx, "d", 1, 0, (struct sockaddr *)&u, sizeof u) == 1 && until(ep, 5, EPOLLIN) && none(ep), "edge: another, unread");
    CHECK(recv(rx, b, 8, MSG_DONTWAIT) == 1 && recv(rx, b, 8, MSG_DONTWAIT) == 1 && recv(rx, b, 8, MSG_DONTWAIT) < 0 && errno == EAGAIN &&
              none(ep),
          "edge: drained");
    CHECK(sendto(tx, "d", 1, 0, (struct sockaddr *)&u, sizeof u) == 1 && until(ep, 5, EPOLLIN), "edge: and the next is told");
    int w = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(bind(w, (struct sockaddr *)&o, sizeof o) == 0 && ADD(ep, w, EPOLLOUT | ET, 6) == 0 && only(ep, 6, EPOLLOUT) && none(ep),
          "edge: a UDP socket is always writable, told once");
    close(rx);
    close(tx);
    close(w);
    close(ep);
}

#ifndef STANDALONE
/* (OS only, silent) A lingering close that falls to a thread waiting in `epoll_wait` or `ppoll`, its socket's last reference dropped there:
 * a handler run in it ends the wait, a `ppoll` that does not wait included, and a cancellation heard in it discards no event that the call
 * then tells. The hook makes the drop fall there. */
extern void __os_linger_in_next_look(int fd, int *entered);
struct lingerer {
    int ep, c, how, fd;
    int entered;
    volatile int armed, go, n, err;
};
static volatile int linger_usr1s;
static void on_linger_usr1(int s) { (void)s; linger_usr1s++; }

static void *linger_waiter(void *arg) {
    struct lingerer *w = arg;
    __os_linger_in_next_look(w->c, &w->entered);
    w->armed = 1;
    while (!w->go)
        sched_yield();
    struct epoll_event e;
    struct pollfd p = {w->fd, POLLIN, 0};
    struct timespec none = {0, 0};
    sigset_t all_in;
    sigemptyset(&all_in);
    w->n = w->how == 2 ? ppoll(&p, 1, &none, &all_in) : epoll_wait(w->ep, &e, 1, 3000);
    w->err = errno;
    pthread_testcancel();
    return 0;
}

/* A connected socket with bytes its peer will not take, and a linger time: its last close waits. The peer's end is `*peer`. */
static int will_linger(int l, const struct sockaddr_in *a, int *peer) {
    int c = socket(AF_INET, SOCK_STREAM, 0);
    if (connect(c, (const struct sockaddr *)a, sizeof *a) != 0)
        return -1;
    *peer = accept(l, NULL, NULL);
    fcntl(c, F_SETFL, fcntl(c, F_GETFL) | O_NONBLOCK);
    static char out[4096];
    /* (until a whole nap makes no room: the peer's window is shut, and stays so) */
    int sent = 1;
    for (int i = 0; i < 100 && sent; i++) {
        sent = 0;
        while (sent < 4096 && send(c, out, sizeof out, 0) > 0)
            sent++;
        usleep(200000);
    }
    struct linger lg = {1, 2};
    setsockopt(c, SOL_SOCKET, SO_LINGER, &lg, sizeof lg);
    return c;
}

static void lingering_looks(void) {
    struct sockaddr_in a = loopback(PORT + 2);
    int one = 1;
    int l = socket(AF_INET, SOCK_STREAM, 0);
    setsockopt(l, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    if (bind(l, (struct sockaddr *)&a, sizeof a) != 0 || listen(l, 4) != 0) {
        printf("FAIL: a listener for the lingering looks\n");
        failures++;
        return;
    }
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_linger_usr1;
    sigaction(SIGUSR1, &sa, NULL);
    /* (0: a signal in `epoll_wait`; 1: a cancellation in it; 2: a signal in a `ppoll` that does not wait) */
    for (int how = 0; how < 3; how++) {
        int cancel = how == 1;
        int q[2], peer = -1;
        if (pipe(q) != 0)
            return;
        struct lingerer w = {epoll_create1(0), will_linger(l, &a, &peer), how, q[0], 0, 0, 0, -2, 0};
        linger_usr1s = 0;
        struct epoll_event ev = {EPOLLIN | EPOLLONESHOT, {.u64 = 1}};
        epoll_ctl(w.ep, EPOLL_CTL_ADD, q[0], &ev);
        /* (for the cancellation the pipe is ready before the call: what the call takes, it has to tell) */
        if (cancel && write(q[1], "x", 1) != 1)
            return;
        pthread_t t;
        pthread_create(&t, 0, linger_waiter, &w);
        while (!w.armed)
            sched_yield();
        close(w.c);
        w.go = 1;
        for (int i = 0; i < 500 && !*(volatile int *)&w.entered; i++)
            usleep(10000);
        usleep(100000);
        int sent = cancel ? pthread_cancel(t) : pthread_kill(t, SIGUSR1);
        void *back = 0;
        pthread_join(t, &back);
        if (!cancel && !(sent == 0 && w.n == -1 && w.err == EINTR && linger_usr1s == 1)) {
            printf("FAIL: a handler in a lingering close inside a wait (%d) ends it: %d errno %d, ran %d\n", how, w.n, w.err, linger_usr1s);
            failures++;
        }
        if (cancel && !(sent == 0 && w.n == 1 && back == PTHREAD_CANCELED)) {
            printf("FAIL: a cancellation heard in that close leaves the event told: %d, cancelled %d\n", w.n, back == PTHREAD_CANCELED);
            failures++;
        }
        close(peer);
        close(w.ep);
        close(q[0]);
        close(q[1]);
    }
    sa.sa_handler = SIG_DFL;
    sigaction(SIGUSR1, &sa, NULL);
    close(l);
}
#endif

int epoll_test(int argc, char **argv) {
    (void)argc;
    (void)argv;
    failures = 0;
    pipes();
    socketpairs();
    threads();
    timers();
    ready_and_signalled();
    tcp();
    edge_pipes();
    edge_socketpairs();
    edge_eventfds();
    edge_timers();
    edge_signals();
    edge_network();
#ifndef STANDALONE
    lingering_looks();
#endif
    printf("epoll: %d failures\n", failures);
    return failures != 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) { return epoll_test(argc, argv); }
#endif
