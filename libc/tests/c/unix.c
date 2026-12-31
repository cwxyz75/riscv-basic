/* SKT7: AF_UNIX sockets. Streams, datagrams and sequenced packets, as `socketpair`s, bound to a path and bound to an abstract name: the names `getsockname` and `getpeername` give,
 * `bind` then `chmod` then `listen`, a connect before the `listen` (refused), to a stale name (refused), to a name of another type (`EPROTOTYPE`), to a file that is no socket (refused), to
 * nothing (`ENOENT`; refused for an abstract name), a backlog of 0, 1 and 5 (a full listener's nonblocking `connect` is `EAGAIN`: the queue holds `backlog + 1`), half-close of a stream and of
 * a sequenced-packet socket, a datagram cut short (`MSG_TRUNC`), peeked, counted (`FIONREAD`), a sender with no name, a connected datagram socket, and two processes that `accept` from one
 * listener they both inherited. The same program is built for a Linux host (STANDALONE, `scripts/posix_tests.py --unix-c`) and for the OS (`ctest unix run [DIR]`): both print the lines of
 * `unix.expected`. The checks that only the OS makes (a datagram over 64 KiB less its header is `EMSGSIZE`: Linux takes up to the socket's send buffer) are under `#ifndef STANDALONE`
 * and print nothing unless they fail. `unix.expected` was written from the program and the man pages and is held to a Linux host by the epic gate's `--wait-self-test`. */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <setjmp.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <sys/types.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>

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

/* (a check only the OS makes: silent when it holds) */
#define CHECKQ(cond, what)                                                                                            \
    do {                                                                                                              \
        if (!(cond)) {                                                                                                \
            printf("FAIL: %s (errno %d)\n", what, errno);                                                             \
            failures++;                                                                                               \
        }                                                                                                             \
    } while (0)

static const char *dir = "/tmp";

static socklen_t path_addr(struct sockaddr_un *a, const char *leaf) {
    memset(a, 0, sizeof *a);
    a->sun_family = AF_UNIX;
    snprintf(a->sun_path, sizeof a->sun_path, "%s/%s", dir, leaf);
    return (socklen_t)(offsetof(struct sockaddr_un, sun_path) + strlen(a->sun_path) + 1);
}

static socklen_t abstract_addr(struct sockaddr_un *a, const char *name) {
    memset(a, 0, sizeof *a);
    a->sun_family = AF_UNIX;
    memcpy(a->sun_path + 1, name, strlen(name));
    return (socklen_t)(offsetof(struct sockaddr_un, sun_path) + 1 + strlen(name));
}

static void unlink_leaf(const char *leaf) {
    char p[160];
    snprintf(p, sizeof p, "%s/%s", dir, leaf);
    unlink(p);
}

/* Bind `s` to `leaf` (a stale node of an earlier run is removed first). */
static int bind_path(int s, const char *leaf) {
    struct sockaddr_un a;
    socklen_t n = path_addr(&a, leaf);
    unlink_leaf(leaf);
    return bind(s, (struct sockaddr *)&a, n);
}

static int connect_path(int s, const char *leaf) {
    struct sockaddr_un a;
    socklen_t n = path_addr(&a, leaf);
    return connect(s, (struct sockaddr *)&a, n);
}

/* (a bound on a wait for a peer that may have died: the test's own, so that a failure is a failed check and not a stall) */
static int ready(int fd) {
    struct pollfd p = {fd, POLLIN, 0};
    return poll(&p, 1, 20000) == 1;
}

static int read_exact(int s, char *buf, int n) {
    int got = 0;
    while (got < n) {
        ssize_t r = read(s, buf + got, (size_t)(n - got));
        if (r <= 0) return -1;
        got += (int)r;
    }
    return got;
}

static int sock_type(int s) {
    int t = -1;
    socklen_t l = sizeof t;
    if (getsockopt(s, SOL_SOCKET, SO_TYPE, &t, &l) != 0) return -1;
    return t;
}

static int accepting(int s) {
    int t = -1;
    socklen_t l = sizeof t;
    if (getsockopt(s, SOL_SOCKET, SO_ACCEPTCONN, &t, &l) != 0) return -1;
    return t;
}

static short poll_now(int s, short events) {
    struct pollfd p = {s, events, 0};
    if (poll(&p, 1, 0) < 0) return -1;
    return p.revents;
}

/* How many nonblocking connects to a listener with `backlog` succeed before one is `EAGAIN` (none are accepted). */
static int queue_depth(const char *leaf, int backlog, int *then_errno) {
    int l = socket(AF_UNIX, SOCK_STREAM, 0);
    int held[16];
    int n = 0;
    if (l < 0 || bind_path(l, leaf) != 0 || listen(l, backlog) != 0) return -1;
    for (;;) {
        int c = socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0);
        if (c < 0 || n == 16) return -1;
        if (connect_path(c, leaf) != 0) {
            *then_errno = errno;
            close(c);
            break;
        }
        held[n++] = c;
    }
    for (int i = 0; i < n; i++) close(held[i]);
    close(l);
    unlink_leaf(leaf);
    return n;
}

static void pairs(void) {
    int s[2];
    char b[16];
    struct sockaddr_un a;
    socklen_t l;

    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, s) == 0, "a stream pair");
    CHECK(write(s[0], "ping", 4) == 4 && read_exact(s[1], b, 4) == 4 && memcmp(b, "ping", 4) == 0, "bytes cross a stream pair");
    CHECK(sock_type(s[0]) == SOCK_STREAM, "SO_TYPE of a stream pair");
    l = sizeof a;
    memset(&a, 0xff, sizeof a);
    CHECK(getsockname(s[0], (struct sockaddr *)&a, &l) == 0 && l == sizeof(sa_family_t) && a.sun_family == AF_UNIX, "a pair's end has a name of the family alone");
    l = sizeof a;
    CHECK(getpeername(s[0], (struct sockaddr *)&a, &l) == 0 && l == sizeof(sa_family_t), "and so has its peer");
    close(s[0]);
    CHECK(read(s[1], b, sizeof b) == 0, "the peer's close is the end of the stream");
    close(s[1]);

    CHECK(socketpair(AF_UNIX, SOCK_DGRAM, 0, s) == 0, "a datagram pair");
    CHECK(send(s[0], "abc", 3, 0) == 3 && send(s[0], "defgh", 5, 0) == 5 && send(s[0], "", 0, 0) == 0, "three datagrams, the last empty");
    CHECK(sock_type(s[1]) == SOCK_DGRAM, "SO_TYPE of a datagram pair");
    int n = (int)recv(s[1], b, 4, 0);
    CHECK(n == 3 && memcmp(b, "abc", 3) == 0, "a datagram is one read");
    n = (int)recv(s[1], b, 2, MSG_TRUNC);
    CHECK(n == 5, "MSG_TRUNC says the whole length");
    CHECK(recv(s[1], b, sizeof b, 0) == 0, "an empty datagram reads as 0");
    CHECK(recv(s[1], b, sizeof b, MSG_DONTWAIT) == -1 && errno == EAGAIN, "nothing queued: EAGAIN");
    close(s[0]);
    close(s[1]);

    CHECK(socketpair(AF_UNIX, SOCK_SEQPACKET, 0, s) == 0, "a sequenced-packet pair");
    CHECK(send(s[0], "one", 3, 0) == 3 && send(s[0], "two!", 4, 0) == 4, "two packets");
    CHECK(sock_type(s[0]) == SOCK_SEQPACKET, "SO_TYPE of a sequenced-packet pair");
    CHECK(recv(s[1], b, sizeof b, 0) == 3 && recv(s[1], b, sizeof b, 0) == 4, "the boundaries stay");
    CHECK(send(s[0], "last", 4, 0) == 4 && shutdown(s[0], SHUT_WR) == 0, "a packet and a half-close");
    CHECK(recv(s[1], b, sizeof b, 0) == 4 && recv(s[1], b, sizeof b, 0) == 0, "the packet, then the end");
    CHECK(send(s[1], "back", 4, 0) == 4 && recv(s[0], b, sizeof b, 0) == 4, "the other way still goes");
    close(s[0]);
    CHECK(recv(s[1], b, sizeof b, 0) == 0, "a closed peer is the end");
    close(s[1]);
}

static void streams_by_path(void) {
    struct sockaddr_un a, want;
    socklen_t l, wl;
    char b[32];
    struct stat st;

    int srv = socket(AF_UNIX, SOCK_STREAM, 0);
    int cli = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(srv >= 0 && cli >= 0, "two stream sockets");
    l = sizeof a;
    CHECK(getsockname(srv, (struct sockaddr *)&a, &l) == 0 && l == sizeof(sa_family_t), "a new socket has no name");
    CHECK(accepting(srv) == 0, "and does not accept");
    CHECK(listen(srv, 5) == -1 && errno == EINVAL, "listen before bind is refused");
    CHECK(bind_path(srv, "u_a.sock") == 0, "bind to a path");
    CHECK(bind_path(srv, "u_a2.sock") == -1 && errno == EINVAL, "a second bind of the socket is refused");
    wl = path_addr(&want, "u_a.sock");
    l = sizeof a;
    memset(&a, 0, sizeof a);
    CHECK(getsockname(srv, (struct sockaddr *)&a, &l) == 0 && l == wl && strcmp(a.sun_path, want.sun_path) == 0, "getsockname is the path, with its NUL");
    CHECK(stat(want.sun_path, &st) == 0 && S_ISSOCK(st.st_mode), "the path is a socket in the file tree");
    CHECK(chmod(want.sun_path, 0600) == 0 && stat(want.sun_path, &st) == 0 && (st.st_mode & 0777) == 0600, "chmod after bind");
    CHECK(connect_path(cli, "u_a.sock") == -1 && errno == ECONNREFUSED, "connect before listen is refused");
    CHECK(listen(srv, 5) == 0 && accepting(srv) == 1, "listen");
    CHECK((poll_now(srv, POLLIN) & POLLIN) == 0, "no connection waits: not readable");
    CHECK(connect_path(cli, "u_a.sock") == 0, "connect to the listener");
    CHECK((poll_now(srv, POLLIN) & POLLIN) != 0, "a connection waits: readable");
    CHECK(connect_path(cli, "u_a.sock") == -1 && errno == EISCONN, "a connected socket cannot connect again");
    l = sizeof a;
    int acc = accept(srv, (struct sockaddr *)&a, &l);
    CHECK(acc >= 0 && l == sizeof(sa_family_t), "accept: the client never had a name");
    CHECK((poll_now(srv, POLLIN) & POLLIN) == 0, "accepted: not readable again");
    l = sizeof a;
    memset(&a, 0, sizeof a);
    CHECK(getsockname(acc, (struct sockaddr *)&a, &l) == 0 && l == wl && strcmp(a.sun_path, want.sun_path) == 0, "the accepted socket has the listener's name");
    l = sizeof a;
    memset(&a, 0, sizeof a);
    CHECK(getpeername(cli, (struct sockaddr *)&a, &l) == 0 && l == wl && strcmp(a.sun_path, want.sun_path) == 0, "the client's peer is the path");
    l = sizeof a;
    CHECK(getsockname(cli, (struct sockaddr *)&a, &l) == 0 && l == sizeof(sa_family_t), "the client has no name of its own");
    CHECK(accepting(acc) == 0 && accepting(cli) == 0 && sock_type(acc) == SOCK_STREAM, "only the listener accepts");
    CHECK(write(cli, "hello", 5) == 5 && read_exact(acc, b, 5) == 5 && memcmp(b, "hello", 5) == 0, "bytes to the server");
    CHECK(write(acc, "world", 5) == 5 && read_exact(cli, b, 5) == 5 && memcmp(b, "world", 5) == 0, "bytes to the client");
    CHECK(write(cli, "tail", 4) == 4 && shutdown(cli, SHUT_WR) == 0, "the client writes and shuts its write half");
    CHECK(read_exact(acc, b, 4) == 4 && read(acc, b, sizeof b) == 0, "the server reads the bytes, then the end");
    CHECK(write(acc, "bye", 3) == 3 && read_exact(cli, b, 3) == 3, "the other half still goes");
    CHECK(write(cli, "x", 1) == -1 && errno == EPIPE, "a write after SHUT_WR is EPIPE");
    close(acc);
    CHECK(read(cli, b, sizeof b) == 0, "the server's close is the end for the client");
    close(cli);

    /* a peer that closed: a write is EPIPE */
    int c2 = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(connect_path(c2, "u_a.sock") == 0, "a second client");
    int a2 = accept(srv, NULL, NULL);
    CHECK(a2 >= 0, "accepted again");
    close(a2);
    CHECK(write(c2, "x", 1) == -1 && errno == EPIPE, "a write to a closed peer is EPIPE");
    close(c2);

    /* two clients wait; the first accept is the first connect */
    int c3 = socket(AF_UNIX, SOCK_STREAM, 0), c4 = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(connect_path(c3, "u_a.sock") == 0 && write(c3, "3", 1) == 1 && connect_path(c4, "u_a.sock") == 0 && write(c4, "4", 1) == 1, "two waiting clients, each wrote a byte");
    int a3 = accept(srv, NULL, NULL), a4 = accept(srv, NULL, NULL);
    CHECK(read_exact(a3, b, 1) == 1 && b[0] == '3' && read_exact(a4, b, 1) == 1 && b[0] == '4', "accepted in the order they connected");
    {
        int fl = fcntl(srv, F_GETFL);
        fcntl(srv, F_SETFL, fl | O_NONBLOCK);
        CHECK(accept(srv, NULL, NULL) == -1 && errno == EAGAIN, "a nonblocking accept with none waiting is EAGAIN");
        fcntl(srv, F_SETFL, fl);
    }
    close(a3);
    close(a4);
    close(c3);
    close(c4);

    /* refusals */
    int x = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(connect_path(x, "u_missing.sock") == -1 && errno == ENOENT, "connect to nothing is ENOENT");
    close(x);
    x = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(bind_path(x, "u_a2.sock") == 0, "bind another socket");
    {
        struct sockaddr_un t;
        socklen_t tl = path_addr(&t, "u_a.sock");
        int y = socket(AF_UNIX, SOCK_STREAM, 0);
        CHECK(bind(y, (struct sockaddr *)&t, tl) == -1 && errno == EADDRINUSE, "bind to a taken name is EADDRINUSE");
        close(y);
    }
    close(x);
    {
        char p[160];
        snprintf(p, sizeof p, "%s/u_plain", dir);
        int f = open(p, O_CREAT | O_WRONLY | O_TRUNC, 0600);
        close(f);
        x = socket(AF_UNIX, SOCK_STREAM, 0);
        CHECK(connect_path(x, "u_plain") == -1 && errno == ECONNREFUSED, "connect to a file that is no socket is refused");
        close(x);
        unlink(p);
        struct sockaddr_un d;
        memset(&d, 0, sizeof d);
        d.sun_family = AF_UNIX;
        snprintf(d.sun_path, sizeof d.sun_path, "%s", dir);
        x = socket(AF_UNIX, SOCK_STREAM, 0);
        CHECK(connect(x, (struct sockaddr *)&d, (socklen_t)(offsetof(struct sockaddr_un, sun_path) + strlen(d.sun_path) + 1)) == -1 && errno == ECONNREFUSED, "connect to a directory is refused");
        close(x);
    }
    /* a stream socket and a datagram name */
    int dg = socket(AF_UNIX, SOCK_DGRAM, 0);
    CHECK(bind_path(dg, "u_dg.sock") == 0, "a datagram socket bound");
    x = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(connect_path(x, "u_dg.sock") == -1 && errno == EPROTOTYPE, "a stream connect to a datagram name is EPROTOTYPE");
    close(x);
    x = socket(AF_UNIX, SOCK_SEQPACKET, 0);
    CHECK(connect_path(x, "u_a.sock") == -1 && errno == EPROTOTYPE, "a sequenced-packet connect to a stream name is EPROTOTYPE");
    close(x);
    close(dg);
    /* a stale name: the owner is gone, the node stays */
    {
        int old = socket(AF_UNIX, SOCK_STREAM, 0);
        CHECK(bind_path(old, "u_stale.sock") == 0 && listen(old, 1) == 0, "a listener that will go");
        close(old);
        x = socket(AF_UNIX, SOCK_STREAM, 0);
        CHECK(connect_path(x, "u_stale.sock") == -1 && errno == ECONNREFUSED, "a stale name is refused");
        close(x);
        x = socket(AF_UNIX, SOCK_STREAM, 0);
        CHECK(bind_path(x, "u_stale.sock") == 0, "and bind can have it once the node is unlinked");
        close(x);
        unlink_leaf("u_stale.sock");
    }
    close(srv);
    unlink_leaf("u_a.sock");
    unlink_leaf("u_a2.sock");
    unlink_leaf("u_dg.sock");
}

static void backlogs(void) {
    int e = 0;
    CHECK(queue_depth("u_q.sock", 0, &e) == 1 && e == EAGAIN, "backlog 0 holds one connection, then EAGAIN");
    CHECK(queue_depth("u_q.sock", 1, &e) == 2 && e == EAGAIN, "backlog 1 holds two, then EAGAIN");
    CHECK(queue_depth("u_q.sock", 5, &e) == 6 && e == EAGAIN, "backlog 5 holds six, then EAGAIN");
    /* a room made by an accept is used */
    int l = socket(AF_UNIX, SOCK_STREAM, 0);
    int c[3];
    CHECK(bind_path(l, "u_q.sock") == 0 && listen(l, 1) == 0, "a listener of backlog 1");
    for (int i = 0; i < 3; i++) c[i] = socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0);
    CHECK(connect_path(c[0], "u_q.sock") == 0 && connect_path(c[1], "u_q.sock") == 0 && connect_path(c[2], "u_q.sock") == -1 && errno == EAGAIN, "two fit, the third does not");
    int a = accept(l, NULL, NULL);
    CHECK(a >= 0 && connect_path(c[2], "u_q.sock") == 0, "an accept makes room for the third");
    close(a);
    for (int i = 0; i < 3; i++) close(c[i]);
    close(l);
    unlink_leaf("u_q.sock");
}

static void abstract_names(void) {
    struct sockaddr_un a, got;
    socklen_t al, l;
    char name[48], b[8];
    snprintf(name, sizeof name, "skt7-test-%d", (int)getpid());
    al = abstract_addr(&a, name);
    int srv = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(bind(srv, (struct sockaddr *)&a, al) == 0 && listen(srv, 2) == 0, "bind to an abstract name and listen");
    l = sizeof got;
    memset(&got, 0xff, sizeof got);
    CHECK(getsockname(srv, (struct sockaddr *)&got, &l) == 0 && l == al && got.sun_path[0] == 0 && memcmp(got.sun_path + 1, name, strlen(name)) == 0, "getsockname is the name, its length part of it");
    int cli = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(connect(cli, (struct sockaddr *)&a, al) == 0, "connect to the abstract name");
    int acc = accept(srv, NULL, NULL);
    CHECK(acc >= 0 && write(cli, "abs", 3) == 3 && read_exact(acc, b, 3) == 3 && memcmp(b, "abs", 3) == 0, "bytes cross");
    int y = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(bind(y, (struct sockaddr *)&a, al) == -1 && errno == EADDRINUSE, "the name is taken");
    close(y);
    struct sockaddr_un other;
    socklen_t ol = abstract_addr(&other, "skt7-no-such-name");
    y = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(connect(y, (struct sockaddr *)&other, ol) == -1 && errno == ECONNREFUSED, "an abstract name nobody holds is refused");
    close(y);
    /* the name is every byte: a shorter one is another name */
    ol = abstract_addr(&other, "skt7-test");
    y = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(connect(y, (struct sockaddr *)&other, ol) == -1 && errno == ECONNREFUSED, "a prefix of the name is another name");
    close(y);
    /* an autobind: the family alone */
    y = socket(AF_UNIX, SOCK_STREAM, 0);
    struct sockaddr_un none;
    memset(&none, 0, sizeof none);
    none.sun_family = AF_UNIX;
    CHECK(bind(y, (struct sockaddr *)&none, sizeof(sa_family_t)) == 0, "bind of the family alone chooses a name");
    l = sizeof got;
    CHECK(getsockname(y, (struct sockaddr *)&got, &l) == 0 && l == sizeof(sa_family_t) + 6 && got.sun_path[0] == 0, "an abstract name of five digits");
    close(y);
    close(acc);
    close(cli);
    close(srv);
}

/* A stream's read of a datagram socket with no name to read from waits as `recv` does, and ends at its `SO_RCVTIMEO` (checks alone). */
static void stream_of_an_unnamed_datagram(int connected) {
    int s = socket(AF_UNIX, SOCK_DGRAM, 0), server = socket(AF_UNIX, SOCK_DGRAM, 0);
    struct sockaddr_un a;
    socklen_t al = abstract_addr(&a, "skt7-unnamed");
    CHECKQ(s >= 0 && server >= 0 && bind(server, (struct sockaddr *)&a, al) == 0, "a server for the unnamed socket");
    if (connected) CHECKQ(connect(s, (struct sockaddr *)&a, al) == 0, "connect with no name of one's own");
    struct timeval soon = {0, 500000};
    CHECKQ(setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &soon, sizeof soon) == 0, "SO_RCVTIMEO");
    FILE *f = fdopen(s, "r");
    char line[16];
    struct timespec c0, c1;
    clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &c0);
    errno = 0;
    CHECKQ(f && fgets(line, sizeof line, f) == 0 && errno == EAGAIN && ferror(f), "a stream of an unnamed datagram socket times out");
    clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &c1);
    CHECKQ((c1.tv_sec - c0.tv_sec) * 1000 + (c1.tv_nsec - c0.tv_nsec) / 1000000 < 250, "and sleeps while it waits");
    if (f) fclose(f);
    close(server);
}

static void datagrams(void) {
    stream_of_an_unnamed_datagram(0);
    stream_of_an_unnamed_datagram(1);
    struct sockaddr_un a1, a2, from;
    socklen_t l1, l2, fl;
    char b[64];
    int d1 = socket(AF_UNIX, SOCK_DGRAM, 0), d2 = socket(AF_UNIX, SOCK_DGRAM, 0), d3 = socket(AF_UNIX, SOCK_DGRAM, 0);
    CHECK(bind_path(d1, "u_d1.sock") == 0 && bind_path(d2, "u_d2.sock") == 0, "two datagram sockets bound");
    l1 = path_addr(&a1, "u_d1.sock");
    l2 = path_addr(&a2, "u_d2.sock");
    CHECK(listen(d1, 1) == -1 && errno == EOPNOTSUPP, "a datagram socket does not listen");
    CHECK(sendto(d2, "abc", 3, 0, (struct sockaddr *)&a1, l1) == 3, "sendto a name");
    fl = sizeof from;
    memset(&from, 0, sizeof from);
    CHECK(recvfrom(d1, b, sizeof b, 0, (struct sockaddr *)&from, &fl) == 3 && fl == l2 && strcmp(from.sun_path, a2.sun_path) == 0 && memcmp(b, "abc", 3) == 0, "recvfrom gives the sender's name");
    CHECK(sendto(d3, "hi", 2, 0, (struct sockaddr *)&a1, l1) == 2, "a sender with no name");
    fl = sizeof from;
    CHECK(recvfrom(d1, b, sizeof b, 0, (struct sockaddr *)&from, &fl) == 2 && fl == 0, "its datagram has no source");
    /* cut short */
    CHECK(sendto(d2, "0123456789", 10, 0, (struct sockaddr *)&a1, l1) == 10, "ten bytes");
    {
        struct iovec v = {b, 4};
        struct msghdr m;
        memset(&m, 0, sizeof m);
        m.msg_iov = &v;
        m.msg_iovlen = 1;
        CHECK(recvmsg(d1, &m, 0) == 4 && (m.msg_flags & MSG_TRUNC) && memcmp(b, "0123", 4) == 0, "four of ten, with MSG_TRUNC in msg_flags");
    }
    CHECK(recv(d1, b, sizeof b, MSG_DONTWAIT) == -1 && errno == EAGAIN, "the rest was discarded");
    /* peek, count */
    CHECK(sendto(d2, "peek!", 5, 0, (struct sockaddr *)&a1, l1) == 5 && sendto(d2, "second", 6, 0, (struct sockaddr *)&a1, l1) == 6, "two more");
    {
        int n = -1;
        CHECK(recv(d1, b, sizeof b, MSG_PEEK) == 5 && ioctl(d1, FIONREAD, &n) == 0 && n == 5, "peek and FIONREAD say five");
    }
    CHECK(recv(d1, b, sizeof b, 0) == 5 && recv(d1, b, sizeof b, 0) == 6, "read in order");
    /* connected */
    CHECK(send(d3, "x", 1, 0) == -1 && errno == ENOTCONN, "send with no peer");
    CHECK(connect(d3, (struct sockaddr *)&a1, l1) == 0 && send(d3, "c", 1, 0) == 1 && recv(d1, b, sizeof b, 0) == 1, "a connected datagram socket");
    fl = sizeof from;
    memset(&from, 0, sizeof from);
    CHECK(getpeername(d3, (struct sockaddr *)&from, &fl) == 0 && fl == l1 && strcmp(from.sun_path, a1.sun_path) == 0, "its peer is the name");
    /* types */
    {
        int st = socket(AF_UNIX, SOCK_STREAM, 0);
        CHECK(bind_path(st, "u_dst.sock") == 0 && listen(st, 1) == 0, "a stream listener");
        struct sockaddr_un sa;
        socklen_t sl = path_addr(&sa, "u_dst.sock");
        int x = socket(AF_UNIX, SOCK_DGRAM, 0);
        CHECK(connect(x, (struct sockaddr *)&sa, sl) == -1 && errno == EPROTOTYPE, "a datagram connect to a stream name is EPROTOTYPE");
        CHECK(sendto(x, "z", 1, 0, (struct sockaddr *)&sa, sl) == -1 && errno == EPROTOTYPE, "a datagram sendto a stream name is EPROTOTYPE");
        close(x);
        close(st);
        unlink_leaf("u_dst.sock");
    }
    {
        struct sockaddr_un gone;
        socklen_t gl = path_addr(&gone, "u_nothing.sock");
        CHECK(sendto(d2, "z", 1, 0, (struct sockaddr *)&gone, gl) == -1 && errno == ENOENT, "sendto nothing is ENOENT");
    }
    /* a name whose owner went */
    {
        int dead = socket(AF_UNIX, SOCK_DGRAM, 0);
        struct sockaddr_un da;
        socklen_t dl;
        CHECK(bind_path(dead, "u_dead.sock") == 0, "a datagram socket that will go");
        dl = path_addr(&da, "u_dead.sock");
        close(dead);
        CHECK(sendto(d2, "z", 1, 0, (struct sockaddr *)&da, dl) == -1 && errno == ECONNREFUSED, "its stale name is refused");
        unlink_leaf("u_dead.sock");
    }
#ifndef STANDALONE
    {
        /* (on the heap, not static: a buffer this size is not a thing every `ctest` process should carry in its data) */
        enum { BIG = 70000 };
        char *big = calloc(BIG, 1);
        CHECKQ(big != NULL, "a buffer for the big datagrams");
        CHECKQ(sendto(d2, big, 65536, 0, (struct sockaddr *)&a1, l1) == -1 && errno == EMSGSIZE, "a datagram of 64 KiB is EMSGSIZE (its header takes room)");
        CHECKQ(sendto(d2, big, 60000, 0, (struct sockaddr *)&a1, l1) == 60000 && recv(d1, big, BIG, 0) == 60000, "60,000 bytes go");
        free(big);
    }
#endif
    close(d1);
    close(d2);
    close(d3);
    unlink_leaf("u_d1.sock");
    unlink_leaf("u_d2.sock");
}

static void packets_by_path(void) {
    char b[16];
    struct sockaddr_un a;
    socklen_t l;
    int srv = socket(AF_UNIX, SOCK_SEQPACKET, 0), cli = socket(AF_UNIX, SOCK_SEQPACKET, 0);
    CHECK(bind_path(srv, "u_sp.sock") == 0 && listen(srv, 2) == 0, "a sequenced-packet listener");
    CHECK(connect_path(cli, "u_sp.sock") == 0, "connect");
    int acc = accept(srv, NULL, NULL);
    CHECK(acc >= 0 && sock_type(acc) == SOCK_SEQPACKET, "accept gives a sequenced-packet socket");
    l = sizeof a;
    CHECK(getpeername(cli, (struct sockaddr *)&a, &l) == 0 && l > sizeof(sa_family_t), "the client's peer is the path");
    CHECK(send(cli, "first", 5, 0) == 5 && send(cli, "second!", 7, 0) == 7, "two packets");
    CHECK(recv(acc, b, sizeof b, 0) == 5 && recv(acc, b, sizeof b, 0) == 7, "one read each");
    CHECK(send(cli, "0123456789", 10, 0) == 10, "ten bytes");
    {
        struct iovec v = {b, 4};
        struct msghdr m;
        memset(&m, 0, sizeof m);
        m.msg_iov = &v;
        m.msg_iovlen = 1;
        CHECK(recvmsg(acc, &m, 0) == 4 && (m.msg_flags & MSG_TRUNC), "a short read is cut, with MSG_TRUNC");
    }
    CHECK(recv(acc, b, sizeof b, MSG_DONTWAIT) == -1 && errno == EAGAIN, "the rest was discarded");
    CHECK(send(acc, "reply", 5, 0) == 5 && shutdown(acc, SHUT_WR) == 0, "a reply and a half-close");
    CHECK(recv(cli, b, sizeof b, 0) == 5 && recv(cli, b, sizeof b, 0) == 0, "the reply, then the end");
    CHECK(send(cli, "still", 5, 0) == 5 && recv(acc, b, sizeof b, 0) == 5, "the other half still goes");
    close(acc);
    CHECK(send(cli, "x", 1, MSG_NOSIGNAL) == -1 && errno == EPIPE, "a send to a closed peer is EPIPE");
    close(cli);
    close(srv);
    unlink_leaf("u_sp.sock");
}

static struct sockaddr_un late_addr;
static socklen_t late_len;
static int late_sock;

static void *late_binder(void *arg) {
    usleep(200000);
    bind(late_sock, (struct sockaddr *)&late_addr, late_len);
    int s = socket(AF_UNIX, SOCK_DGRAM, 0);
    sendto(s, "late", 4, 0, (struct sockaddr *)&late_addr, late_len);
    close(s);
    return arg;
}

/* The answers that differ between kinds of socket (af_unix.c): a stream that is not connected reads EINVAL, a connected sequenced-packet socket ignores the address it is given,
 * a datagram socket whose peer is gone is ECONNREFUSED where a stream's is EPIPE, a datagram socket connected before it is bound can be bound, a bad buffer is EFAULT. */
static void kinds_differ(void) {
    char b[8];
    struct sockaddr_un a;
    socklen_t al = path_addr(&a, "u_k.sock");
    int st = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(recv(st, b, sizeof b, MSG_DONTWAIT) == -1 && errno == EINVAL, "a stream socket that is not connected reads EINVAL");
    int sq = socket(AF_UNIX, SOCK_SEQPACKET, 0);
    CHECK(recv(sq, b, sizeof b, MSG_DONTWAIT) == -1 && errno == ENOTCONN, "a sequenced-packet socket that is not connected reads ENOTCONN");
    close(st);
    close(sq);
    int p[2];
    CHECK(socketpair(AF_UNIX, SOCK_SEQPACKET, 0, p) == 0 && sendto(p[0], "x", 1, 0, (struct sockaddr *)&a, al) == 1 && recv(p[1], b, sizeof b, 0) == 1, "a connected sequenced-packet socket ignores the address it is given");
    close(p[0]);
    close(p[1]);
    CHECK(socketpair(AF_UNIX, SOCK_DGRAM, 0, p) == 0, "a datagram pair");
    close(p[1]);
    CHECK(send(p[0], "x", 1, MSG_NOSIGNAL) == -1 && errno == ECONNREFUSED, "a send to a datagram peer that is gone is ECONNREFUSED");
    close(p[0]);
    int d1 = socket(AF_UNIX, SOCK_DGRAM, 0), d2 = socket(AF_UNIX, SOCK_DGRAM, 0);
    CHECK(bind_path(d1, "u_k.sock") == 0 && connect(d2, (struct sockaddr *)&a, al) == 0 && bind_path(d2, "u_k2.sock") == 0, "a datagram socket connected before it is bound can be bound");
    CHECK(send(d2, "to", 2, 0) == 2 && recv(d1, b, sizeof b, 0) == 2, "and still sends to its peer");
    CHECK(sendto(d2, (void *)1, 4, 0, (struct sockaddr *)&a, al) == -1 && errno == EFAULT, "a datagram from a bad address is EFAULT");
    CHECK(send(d2, "to", 2, 0) == 2 && recv(d1, (void *)1, 4, 0) == -1 && errno == EFAULT, "a datagram read into a bad address is EFAULT");
    close(d1);
    close(d2);
    unlink_leaf("u_k.sock");
    unlink_leaf("u_k2.sock");
    /* a receive that waits on a socket that has no name hears the socket bound and written to by another thread */
    {
        pthread_t t;
        late_sock = socket(AF_UNIX, SOCK_DGRAM, 0);
        late_len = path_addr(&late_addr, "u_late.sock");
        unlink_leaf("u_late.sock");
        pthread_create(&t, NULL, late_binder, NULL);
        int n = (int)recv(late_sock, b, sizeof b, 0);
        CHECK(n == 4 && memcmp(b, "late", 4) == 0, "a receive that waits on a socket with no name hears it bound and written to");
        pthread_join(t, NULL);
        close(late_sock);
        unlink_leaf("u_late.sock");
    }
#ifndef STANDALONE
    {
        int sp[2];
        char m[96];
        if (socketpair(AF_UNIX, SOCK_DGRAM, 0, sp) == 0) {
            send(sp[0], "warm", 4, 0);
            recv(sp[1], b, sizeof b, 0);
            unsigned long c0 = __os_syscall_count();
            send(sp[0], "0123456789", 10, 0);
            unsigned long c1 = __os_syscall_count();
            recv(sp[1], b, sizeof b, 0);
            unsigned long c2 = __os_syscall_count();
            snprintf(m, sizeof m, "a datagram send makes at most 6 system calls (made %lu)", c1 - c0);
            CHECKQ(c1 - c0 <= 6, m);
            snprintf(m, sizeof m, "a datagram receive makes at most 6 system calls (made %lu)", c2 - c1);
            CHECKQ(c2 - c1 <= 6, m);
            close(sp[0]);
            close(sp[1]);
        }
    }
#endif
    /* a socket that has no name yet may be bound, whatever else it is */
    {
        int q[2];
        CHECK(socketpair(AF_UNIX, SOCK_SEQPACKET, 0, q) == 0 && bind_path(q[0], "u_k3.sock") == 0, "an end of a sequenced-packet pair can be bound");
        struct sockaddr_un got;
        socklen_t gl = sizeof got;
        struct sockaddr_un want;
        socklen_t wl = path_addr(&want, "u_k3.sock");
        memset(&got, 0, sizeof got);
        CHECK(getsockname(q[0], (struct sockaddr *)&got, &gl) == 0 && gl == wl && strcmp(got.sun_path, want.sun_path) == 0, "and has the name");
        CHECK(send(q[0], "p", 1, 0) == 1 && recv(q[1], b, sizeof b, 0) == 1, "and still talks to its peer");
        close(q[0]);
        close(q[1]);
        unlink_leaf("u_k3.sock");
    }
    /* a connected stream that is bound keeps the connection across a fork */
    {
        int q[2];
        CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, q) == 0 && bind_path(q[0], "u_k4.sock") == 0, "an end of a stream pair can be bound");
        pid_t kid = fork();
        if (kid == 0) {
            _exit(write(q[0], "kid", 3) == 3 ? 0 : 1);
        }
        int wst = 0;
        char kb[8];
        CHECK(kid > 0 && waitpid(kid, &wst, 0) == kid && WIFEXITED(wst) && WEXITSTATUS(wst) == 0, "a forked child writes to it");
        CHECK(read(q[1], kb, sizeof kb) == 3 && memcmp(kb, "kid", 3) == 0, "and the peer reads it after the fork");
        close(q[0]);
        close(q[1]);
        unlink_leaf("u_k4.sock");
    }
    {
        struct timeval tv = {0, 100000};
        struct timeval got;
        socklen_t gl = sizeof got;
        CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, p) == 0 && setsockopt(p[0], SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv) == 0, "a receive timeout on a connected stream");
        CHECK(getsockopt(p[0], SOL_SOCKET, SO_RCVTIMEO, &got, &gl) == 0 && got.tv_sec == 0 && got.tv_usec == 100000, "is read back");
        CHECK(read(p[0], b, sizeof b) == -1 && errno == EAGAIN, "and ends a read that waits with EAGAIN");
        close(p[0]);
        close(p[1]);
    }
}

static void two_acceptors(void) {
    int srv = socket(AF_UNIX, SOCK_STREAM, 0);
    pid_t kid[2];
    CHECK(bind_path(srv, "u_fork.sock") == 0 && listen(srv, 4) == 0, "a listener two processes will share");
    for (int i = 0; i < 2; i++) {
        kid[i] = fork();
        if (kid[i] == 0) {
            int c = accept(srv, NULL, NULL);
            if (c < 0 || write(c, "k", 1) != 1) _exit(2);
            _exit(0);
        }
    }
    int c[2], got = 0;
    for (int i = 0; i < 2; i++) {
        char b[2];
        c[i] = socket(AF_UNIX, SOCK_STREAM, 0);
        if (connect_path(c[i], "u_fork.sock") == 0 && ready(c[i]) && read_exact(c[i], b, 1) == 1 && b[0] == 'k') got++;
    }
    CHECK(got == 2, "each of two clients is served by one of the two");
    int st, ok = 0;
    for (int i = 0; i < 2; i++)
        if (waitpid(kid[i], &st, 0) == kid[i] && WIFEXITED(st) && WEXITSTATUS(st) == 0) ok++;
    CHECK(ok == 2, "both acceptors exit 0");
    close(c[0]);
    close(c[1]);
    close(srv);
    unlink_leaf("u_fork.sock");
}

/* `ctest unix mebibyte`: a mebibyte through a connected AF_UNIX stream socket, 32 KiB written and read back at a time, with this process waiting for the suite on both sides of the transfer
 * (`a_unix_stream_moves_a_mebibyte_with_no_message_to_a_server` counts the machine's `channel_call` and `channel_write` entries between its two turns: the bytes go through the kernel's
 * socket pair, and no server is asked for any of them). Prints nothing. */
static int mebibyte(void) {
    enum { N = 32768 };
    /* (on the heap, made before the first round, so that nothing is made for the first time inside the window) */
    char *out = malloc(N), *in = malloc(N);
    char turn;
    if (out == NULL || in == NULL) return 9;
    int srv = socket(AF_UNIX, SOCK_STREAM, 0), cli = socket(AF_UNIX, SOCK_STREAM, 0);
    if (srv < 0 || cli < 0) return 10;
    if (bind_path(srv, "u_mib.sock") != 0) return 11;
    if (listen(srv, 1) != 0) return 12;
    if (connect_path(cli, "u_mib.sock") != 0) return 13;
    int acc = accept(srv, NULL, NULL);
    if (acc < 0) return 3;
    /* (the first round, so that nothing is made for the first time inside the window) */
    if (write(cli, "w", 1) != 1 || read_exact(acc, in, 1) != 1) return 4;
    if (write(1, "r", 1) != 1 || read(0, &turn, 1) != 1) return 5;
    for (int i = 0; i < 32; i++) {
        memset(out, 'a' + i % 26, N);
        out[i] = 'z';
        if (write(cli, out, N) != (ssize_t)N) return 6;
        if (read_exact(acc, in, N) != (int)N || memcmp(in, out, N) != 0) return 7;
    }
    if (write(1, "d", 1) != 1 || read(0, &turn, 1) != 1) return 8;
    close(acc);
    close(cli);
    close(srv);
    unlink_leaf("u_mib.sock");
    free(out);
    free(in);
    return 0;
}

/* `ctest unix fullwait`: a connect to a full listener waits for an accept. The listener holds one connection (backlog 0); a nonblocking connect is EAGAIN; one with a send timeout
 * is EAGAIN after it; a blocking connect in a child does not return until the parent accepts the first, and then does. */
static int fullwait(void) {
    int srv = socket(AF_UNIX, SOCK_STREAM, 0), first = socket(AF_UNIX, SOCK_STREAM, 0), p[2];
    char b[4];
    CHECK(bind_path(srv, "u_full.sock") == 0 && listen(srv, 0) == 0, "a listener of backlog 0");
    CHECK(connect_path(first, "u_full.sock") == 0, "its one place is taken");
    int nb = socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0);
    CHECK(connect_path(nb, "u_full.sock") == -1 && errno == EAGAIN, "a nonblocking connect to the full listener is EAGAIN");
    {
        struct timeval tv = {0, 100000};
        int t = socket(AF_UNIX, SOCK_STREAM, 0);
        CHECK(setsockopt(t, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof tv) == 0 && connect_path(t, "u_full.sock") == -1 && errno == EAGAIN, "a connect with a send timeout is EAGAIN when it runs out");
        close(t);
    }
    CHECK(pipe(p) == 0, "a pipe");
    pid_t kid = fork();
    if (kid == 0) {
        int c = socket(AF_UNIX, SOCK_STREAM, 0);
        if (connect_path(c, "u_full.sock") != 0) {
            char e = (char)errno; /* (told to the parent: a child that fails must not leave it waiting) */
            if (write(p[1], &e, 1) != 1) _exit(5);
            _exit(2);
        }
        if (write(p[1], "c", 1) != 1) _exit(3);
        if (write(c, "late", 4) != 4) _exit(4);
        _exit(0);
    }
    close(p[1]); /* (so that a child that ends without its byte is an end of file here, not a wait for ever) */
    struct pollfd pf = {p[0], POLLIN, 0};
    CHECK(poll(&pf, 1, 300) == 0, "the blocking connect has not returned in 300 ms");
    int a1 = accept(srv, NULL, NULL);
    CHECK(a1 >= 0, "the first connection is accepted");
    int got = (int)read(p[0], b, 1);
    if (got != 1 || b[0] != 'c') printf("note: the child's connect said %d (errno), read gave %d\n", got == 1 ? b[0] : -1, got);
    CHECK(got == 1 && b[0] == 'c', "and the child's connect returns");
    struct pollfd sp = {srv, POLLIN, 0};
    int a2 = (got == 1 && b[0] == 'c' && poll(&sp, 1, 20000) == 1) ? accept(srv, NULL, NULL) : -1;
    CHECK(a2 >= 0 && read_exact(a2, b, 4) == 4 && memcmp(b, "late", 4) == 0, "its connection is the second, and carries its bytes");
    int st;
    CHECK(waitpid(kid, &st, 0) == kid && WIFEXITED(st) && WEXITSTATUS(st) == 0, "the child ended well");
    CHECK(connect_path(nb, "u_full.sock") == 0, "a place was made by each accept");
    close(a1);
    close(a2);
    close(first);
    close(nb);
    close(srv);
    unlink_leaf("u_full.sock");
    printf(failures ? "FAILED: %d\n" : "all ok\n", failures);
    return failures ? 1 : 0;
}

/* `ctest unix fouraccept`: four processes `accept` from one listener they inherited, each once; four clients are each served by one of them, and every acceptor served one. */
static int fouraccept(void) {
    int srv = socket(AF_UNIX, SOCK_STREAM, 0);
    pid_t kid[4];
    CHECK(bind_path(srv, "u_four.sock") == 0 && listen(srv, 4) == 0, "a listener four processes share");
    for (int i = 0; i < 4; i++) {
        kid[i] = fork();
        if (kid[i] == 0) {
            int c = accept(srv, NULL, NULL);
            char id = (char)('a' + i);
            if (c < 0 || write(c, &id, 1) != 1) _exit(2);
            _exit(0);
        }
    }
    int c[4], seen[4] = {0, 0, 0, 0}, served = 0;
    for (int i = 0; i < 4; i++) {
        c[i] = socket(AF_UNIX, SOCK_STREAM, 0);
        if (connect_path(c[i], "u_four.sock") != 0) break;
    }
    for (int i = 0; i < 4; i++) {
        char b;
        if (ready(c[i]) && read(c[i], &b, 1) == 1 && b >= 'a' && b <= 'd' && !seen[b - 'a']) {
            seen[b - 'a'] = 1;
            served++;
        }
    }
    CHECK(served == 4, "each of four clients was served by a different one of the four");
    int st, ok = 0;
    for (int i = 0; i < 4; i++)
        if (waitpid(kid[i], &st, 0) == kid[i] && WIFEXITED(st) && WEXITSTATUS(st) == 0) ok++;
    CHECK(ok == 4, "all four acceptors exit 0");
    for (int i = 0; i < 4; i++) close(c[i]);
    close(srv);
    unlink_leaf("u_four.sock");
    printf(failures ? "FAILED: %d\n" : "all ok\n", failures);
    return failures ? 1 : 0;
}


/* `ctest unix afterfork` (D31, D33): what one holder of a description does after `fork` is seen by the other. The description is the one open file description both processes hold, as on Linux
 * (the host's program is checked against a Linux host). Every wait is bounded, so that a failure is a failed check. */
#ifdef STANDALONE
static unsigned long wakes_stub;
static long detaches_stub;
static unsigned long __os_unix_name_wakes(void) { return wakes_stub; }
static int __os_unix_detach(int fd) {
    (void)fd;
    detaches_stub++;
    wakes_stub++; /* (the host: a receive that waits for a name has no record to lose; the check is the OS's) */
    return 0;
}
#else
unsigned long __os_unix_name_wakes(void); /* (how often a receive that waits for a name came out of its wait) */
int __os_unix_detach(int fd);             /* (end the description's record, as a service that failed does) */
#endif

#ifdef STANDALONE
static void __os_unix_fail_looks(int on) { (void)on; }
static int __os_unix_test_record(int fd) { (void)fd; return 0; }
static void __os_unix_test_record_gone(void) { wakes_stub++; /* (the host has no record: the check is the OS's) */ }
#else
void __os_unix_fail_looks(int on);    /* (while on, every look at a record fails with ENOMEM) */
int __os_unix_test_record(int fd);    /* (give the description a record whose server end the test holds) */
void __os_unix_test_record_gone(void); /* (close that end: the server died) */
#endif

#ifdef STANDALONE
static long __os_unix_retired_records(int fd) {
    (void)fd;
    return detaches_stub; /* (the host has no record: one retired for each detach, which is what the OS keeps) */
}
#else
long __os_unix_retired_records(int fd); /* (the record handles the description keeps after detaches: one for each) */
#endif

#ifdef STANDALONE
static long __os_unix_record_queue(int fd) {
    (void)fd;
    return 0; /* (the host has no record) */
}
#else
long __os_unix_record_queue(int fd); /* (the messages the description's record channel holds: -1 for none) */
#endif

static int child_done(pid_t kid) {
    int st = 0;
    int ok = waitpid(kid, &st, 0) == kid && WIFEXITED(st) && WEXITSTATUS(st) == 0;
    if (!ok) printf("note: the child's status was %d\n", WIFEXITED(st) ? WEXITSTATUS(st) : -1);
    return ok;
}

/* (the byte a child says a step is done with: a bounded wait) */
static int told(int fd, char want) {
    char b = 0;
    return ready(fd) && read(fd, &b, 1) == 1 && b == want;
}

static void bound_by_the_child(void) {
    int s = socket(AF_UNIX, SOCK_STREAM, 0), up[2], down[2];
    CHECK(pipe(up) == 0 && pipe(down) == 0, "two pipes");
    pid_t kid = fork();
    if (kid == 0) {
        char b;
        if (bind_path(s, "u_af1.sock") != 0 || listen(s, 4) != 0) _exit(2);
        if (write(up[1], "b", 1) != 1) _exit(3);
        _exit(read(down[0], &b, 1) == 1 ? 0 : 4);
    }
    CHECK(told(up[0], 'b'), "a child binds and listens a socket both hold");
    struct sockaddr_un want, got;
    socklen_t wl = path_addr(&want, "u_af1.sock"), gl = sizeof got;
    CHECK(getsockname(s, (struct sockaddr *)&got, &gl) == 0 && gl == wl && strcmp(got.sun_path, want.sun_path) == 0, "the parent sees its name");
    int c = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(connect_path(c, "u_af1.sock") == 0, "a client connects to it");
    int a = accept(s, NULL, NULL);
    CHECK(a >= 0 && write(c, "x", 1) == 1 && read_exact(a, (char[2]){0}, 1) == 1, "and the parent accepts it, on the listener the child made");
    CHECK(bind_path(s, "u_af1b.sock") == -1 && errno == EINVAL, "a bind of what is bound already is EINVAL, whichever holder bound it");
    CHECK(write(down[1], "d", 1) == 1 && child_done(kid), "the child ends well");
    close(a);
    close(c);
    close(s);
    unlink_leaf("u_af1.sock");
    close(up[0]);
    close(up[1]);
    close(down[0]);
    close(down[1]);
}

static void connected_by_the_child(void) {
    int l = socket(AF_UNIX, SOCK_STREAM, 0), s = socket(AF_UNIX, SOCK_STREAM, 0), up[2], down[2];
    CHECK(bind_path(l, "u_af2.sock") == 0 && listen(l, 4) == 0 && pipe(up) == 0 && pipe(down) == 0, "a listener, and a stream socket not connected");
    pid_t kid = fork();
    if (kid == 0) {
        char b;
        if (connect_path(s, "u_af2.sock") != 0) _exit(2);
        if (write(up[1], "c", 1) != 1) _exit(3);
        _exit(read(down[0], &b, 1) == 1 ? 0 : 4);
    }
    CHECK(told(up[0], 'c'), "a child connects the socket both hold");
    struct sockaddr_un got, want;
    socklen_t wl = path_addr(&want, "u_af2.sock"), gl = sizeof got;
    CHECK(getpeername(s, (struct sockaddr *)&got, &gl) == 0 && gl == wl && strcmp(got.sun_path, want.sun_path) == 0, "the parent sees its peer");
    int a = accept(l, NULL, NULL);
    char b[4];
    CHECK(a >= 0 && write(s, "hi", 2) == 2 && read_exact(a, b, 2) == 2 && memcmp(b, "hi", 2) == 0, "and writes to it");
    CHECK(connect_path(s, "u_af2.sock") == -1 && errno == EISCONN, "a second connect is EISCONN, whichever holder connected");
    CHECK(write(down[1], "d", 1) == 1 && child_done(kid), "the child ends well");
    close(a);
    close(s);
    close(l);
    unlink_leaf("u_af2.sock");
}

static void shut_by_the_child(void) {
    int q[2], up[2], down[2];
    CHECK(socketpair(AF_UNIX, SOCK_SEQPACKET, 0, q) == 0 && pipe(up) == 0 && pipe(down) == 0, "a sequenced-packet pair");
    pid_t kid = fork();
    if (kid == 0) {
        char b;
        if (shutdown(q[0], SHUT_WR) != 0 || write(up[1], "s", 1) != 1) _exit(2);
        _exit(read(down[0], &b, 1) == 1 ? 0 : 3);
    }
    CHECK(told(up[0], 's'), "a child shuts the write half");
    CHECK(send(q[0], "p", 1, 0) == -1 && errno == EPIPE, "the parent's send is EPIPE");
    char b[2];
    CHECK(recv(q[1], b, sizeof b, 0) == 0, "and the peer reads the end");
    CHECK(write(down[1], "d", 1) == 1 && child_done(kid), "the child ends well");
    close(q[0]);
    close(q[1]);
}

static void bound_while_it_waits(void) {
    int s = socket(AF_UNIX, SOCK_DGRAM, 0), up[2];
    struct timeval tv = {20, 0};
    CHECK(setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv) == 0 && pipe(up) == 0, "a datagram socket, not bound, with a bounded receive");
    pid_t kid = fork();
    if (kid == 0) {
        struct pollfd none = {-1, 0, 0};
        poll(&none, 0, 300); /* (the parent is waiting by now) */
        if (bind_path(s, "u_af4.sock") != 0) _exit(2);
        int c = socket(AF_UNIX, SOCK_DGRAM, 0);
        if (c < 0 || sendto(c, "go", 2, 0, NULL, 0) >= 0) _exit(3);
        struct sockaddr_un a;
        socklen_t n = path_addr(&a, "u_af4.sock");
        _exit(sendto(c, "go", 2, 0, (struct sockaddr *)&a, n) == 2 ? 0 : 4);
    }
    char b[4];
    CHECK(recv(s, b, sizeof b, 0) == 2 && memcmp(b, "go", 2) == 0, "a receive that waits for a name is ended by the child's bind, and gets what was sent to it");
    CHECK(child_done(kid), "the child ends well");
    close(s);
    unlink_leaf("u_af4.sock");
    close(up[0]);
    close(up[1]);
}

static void dgram_connected_by_the_child(void) {
    int s = socket(AF_UNIX, SOCK_DGRAM, 0), r = socket(AF_UNIX, SOCK_DGRAM, 0), up[2], down[2];
    CHECK(bind_path(r, "u_af5.sock") == 0 && pipe(up) == 0 && pipe(down) == 0, "a receiver, and a datagram socket not connected");
    pid_t kid = fork();
    if (kid == 0) {
        char b;
        if (connect_path(s, "u_af5.sock") != 0 || write(up[1], "c", 1) != 1) _exit(2);
        _exit(read(down[0], &b, 1) == 1 ? 0 : 3);
    }
    CHECK(told(up[0], 'c'), "a child connects the datagram socket both hold");
    char b[4];
    CHECK(send(s, "zz", 2, 0) == 2 && ready(r) && recv(r, b, sizeof b, 0) == 2, "the parent's send with no address goes to the peer the child set");
    CHECK(write(down[1], "d", 1) == 1 && child_done(kid), "the child ends well");
    close(s);
    close(r);
    unlink_leaf("u_af5.sock");
}

/* OQ7 (review of #1537, finding 3): a receive that waits for a name is ended by the record's going, not only by a bind. A datagram socket both hold (so it has a record) is received on by
   a thread that waits for a name; the record is detached (what a service that failed a call does), and the waiter must come out of its wait (to look again and bind again: it finds no name
   and waits on), however many times the record came or went before. Then a bind (with no record, a bind of this description alone) ends it, with the datagram sent to the name. */
static int wait_s;
static void *name_waiter(void *arg) {
    char b[4];
    long n = recv(wait_s, b, sizeof b, 0);
    return (void *)(n == 2 && memcmp(b, "go", 2) == 0 ? 1L : 0L);
}

static void detach_wakes_a_receive_that_waits_for_a_name(void) {
    int s = socket(AF_UNIX, SOCK_DGRAM, 0), up[2];
    struct timeval tv = {20, 0};
    CHECK(setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv) == 0 && pipe(up) == 0, "a datagram socket, not bound, with a bounded receive");
    pid_t kid = fork();
    if (kid == 0) _exit(read(up[0], &tv, 1) == 1 ? 0 : 2); /* (the record is made as the socket crosses, and the child holds it) */
    wait_s = s;
    pthread_t t;
    CHECK(pthread_create(&t, NULL, name_waiter, NULL) == 0, "a thread receives on it");
    struct pollfd none = {-1, 0, 0};
    poll(&none, 0, 300); /* (the waiter waits by now) */
    unsigned long before = __os_unix_name_wakes();
    CHECK(__os_unix_detach(s) == 0, "the record is detached");
    int woke = 0;
    for (int i = 0; i < 200 && !woke; i++) {
        woke = __os_unix_name_wakes() > before;
        if (!woke) poll(&none, 0, 10);
    }
    CHECK(woke, "the waiter came out of its wait when the record went");
    struct sockaddr_un a;
    socklen_t n = path_addr(&a, "u_af8.sock");
    CHECK(bind(s, (struct sockaddr *)&a, n) == 0, "a bind of the description with no record");
    int c = socket(AF_UNIX, SOCK_DGRAM, 0);
    CHECK(sendto(c, "go", 2, 0, (struct sockaddr *)&a, n) == 2, "a datagram is sent to the name");
    void *r = NULL;
    CHECK(pthread_join(t, &r) == 0 && r == (void *)1L, "and the waiter gets it");
    CHECK(write(up[1], "x", 1) == 1 && child_done(kid), "the child ends well");
    close(c);
    close(s);
    unlink_leaf("u_af8.sock");
    close(up[0]);
    close(up[1]);
}

/* OQ7 (review of #1537, findings 1 and 2). (2) A receive that waits for a name hears the end of the record's server: a record of the test's own (the test holds the server's end),
   a thread that waits on it, the server's end closed: the waiter must come out of its wait (a server that died after parking a commit and before flipping the change bit leaves
   PEER_CLOSED alone to say so). (1) A receive whose look at the record fails (the handle table is full, here made to happen) fails with that error and does not sleep: the packet that
   woke it is taken. */
static void server_end_gone_wakes_a_receive_that_waits_for_a_name(void) {
    int s = socket(AF_UNIX, SOCK_DGRAM, 0);
    struct timeval tv = {20, 0};
    CHECK(setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv) == 0 && __os_unix_test_record(s) == 0, "a datagram socket with a record of the test's own, and a bounded receive");
    wait_s = s;
    pthread_t t;
    CHECK(pthread_create(&t, NULL, name_waiter, NULL) == 0, "a thread receives on it");
    struct pollfd none = {-1, 0, 0};
    poll(&none, 0, 300);
    unsigned long before = __os_unix_name_wakes();
    __os_unix_test_record_gone();
    int woke = 0;
    for (int i = 0; i < 200 && !woke; i++) {
        woke = __os_unix_name_wakes() > before;
        if (!woke) poll(&none, 0, 10);
    }
    CHECK(woke, "the waiter came out of its wait when the server's end went");
    CHECK(__os_unix_detach(s) == 0, "the record is let go");
    struct sockaddr_un a;
    socklen_t n = path_addr(&a, "u_af9.sock");
    CHECK(bind(s, (struct sockaddr *)&a, n) == 0, "a bind of the description with no record");
    int c = socket(AF_UNIX, SOCK_DGRAM, 0);
    CHECK(sendto(c, "go", 2, 0, (struct sockaddr *)&a, n) == 2, "a datagram is sent to the name");
    void *r = NULL;
    CHECK(pthread_join(t, &r) == 0 && r == (void *)1L, "and the waiter gets it");
    close(c);
    close(s);
    unlink_leaf("u_af9.sock");
}

static void *name_waiter_errno(void *arg) {
    char b[4];
    errno = 0;
    long n = recv(wait_s, b, sizeof b, 0);
    return (void *)(long)(n < 0 ? errno : -1);
}

static void a_failed_look_fails_a_receive_that_waits_for_a_name(void) {
#ifndef STANDALONE
    int s = socket(AF_UNIX, SOCK_DGRAM, 0), up[2], down[2];
    struct timeval tv = {20, 0};
    CHECK(setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv) == 0 && pipe(up) == 0 && pipe(down) == 0, "a datagram socket, not bound, with a bounded receive");
    pid_t kid = fork();
    if (kid == 0) {
        char b;
        struct sockaddr_un a;
        socklen_t n = path_addr(&a, "u_af10.sock");
        if (read(up[0], &b, 1) != 1 || bind(s, (struct sockaddr *)&a, n) != 0) _exit(2);
        _exit(read(down[0], &b, 1) == 1 ? 0 : 3);
    }
    wait_s = s;
    pthread_t t;
    CHECK(pthread_create(&t, NULL, name_waiter_errno, NULL) == 0, "a thread receives on it");
    struct pollfd none = {-1, 0, 0};
    poll(&none, 0, 300);
    __os_unix_fail_looks(1);
    CHECK(write(up[1], "b", 1) == 1, "the child binds it (a commit that wakes the waiter)");
    void *r = NULL;
    CHECK(pthread_join(t, &r) == 0 && (long)r == ENOMEM, "the receive fails with the look's error and does not sleep");
    __os_unix_fail_looks(0);
    CHECK(write(down[1], "d", 1) == 1 && child_done(kid), "the child ends well");
    close(s);
    unlink_leaf("u_af10.sock");
#endif
}


/* OQ7 (review of #1537, the sleep port): a wait that is not a `poll` (a receive that waits for a name, an eventfd write that waits for room) sleeps on a port of its own, which holds
   nothing of `poll`'s registrations. (a) A `poll` that registered a writable descriptor does not make the waits that follow spin (a level packet of the registration, taken and
   not slept on); (b) a registration of a shared socket keeps its edges through such a wait (the packet of a holder's commit is not thrown away); (c) a handler that runs in an eventfd
   write's sleep and waits for a name of its own does not take the outer wait's binding; (d) a `siglongjmp` out of a name wait leaves nothing that makes a later `poll` spin;
   (e) a `fork` from a handler in a name wait: the child does not crash, and the parent's wait goes on. Every wait has an end of its own (a `fork` is refused in a process with a second thread, so there is no watchdog thread: the suite's own deadline ends a hang). */
#ifndef STANDALONE
#include <sys/eventfd.h>
static unsigned long long calls_now(void) { return __os_syscall_count(); }

static int drain_fd;
static void *drain_later(void *arg) {
    struct pollfd none = {-1, 0, 0};
    long ms = (long)arg;
    poll(&none, 0, (int)ms);
    unsigned long long v;
    (void)!read(drain_fd, &v, sizeof v);
    return NULL;
}

static long elapsed_ms(struct timeval *from) {
    struct timeval now;
    gettimeofday(&now, NULL);
    return (now.tv_sec - from->tv_sec) * 1000 + (now.tv_usec - from->tv_usec) / 1000;
}

static void a_wait_does_not_share_a_port_with_poll(void) {
    struct timeval t0;
    struct pollfd none = {-1, 0, 0};
    int s = socket(AF_UNIX, SOCK_DGRAM, 0), p[2];
    struct timeval tv = {0, 600000};
    CHECK(setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv) == 0 && pipe(p) == 0, "a datagram socket with a short receive timeout, and a pipe");
    /* (a) a registration that stays on the thread's set, writable all the time */
    struct pollfd w = {p[1], POLLOUT, 0};
    CHECK(poll(&w, 1, 0) == 1 && (w.revents & POLLOUT), "a poll of a writable pipe end registers it");
    char b[4];
    unsigned long long c0 = calls_now();
    gettimeofday(&t0, NULL);
    CHECK(recv(s, b, sizeof b, 0) < 0 && errno == EAGAIN, "a receive that waits for a name times out");
    long took = elapsed_ms(&t0);
    unsigned long long used = calls_now() - c0;
    int slept = took >= 500 && used < 300;
    CHECK(slept, "and it slept (few system calls) while the registration stood");
    if (!slept) { /* (the eventfd wait below has no deadline: on a port that spins it would not end) */
        close(s);
        close(p[0]);
        close(p[1]);
        return;
    }
    /* an eventfd write that waits for room, drained later */
    int efd = eventfd(0, 0);
    unsigned long long full = 0xfffffffffffffffeULL, one = 1;
    CHECK(efd >= 0 && write(efd, &full, sizeof full) == sizeof full, "an eventfd that is full");
    drain_fd = efd;
    pthread_t d;
    CHECK(pthread_create(&d, NULL, drain_later, (void *)600L) == 0, "a thread that reads it in 600 ms");
    c0 = calls_now();
    gettimeofday(&t0, NULL);
    CHECK(write(efd, &one, sizeof one) == sizeof one, "a write that waits for room is let through by the read");
    took = elapsed_ms(&t0);
    used = calls_now() - c0;
    CHECK(took >= 400 && used < 300, "and slept while the registration stood");
    pthread_join(d, NULL);
    CHECK(poll(&w, 1, 0) == 1, "the registration still reports");
    close(efd);
    close(s);
    close(p[0]);
    close(p[1]);
    (void)none;
}

static void a_registration_of_a_shared_socket_keeps_its_edges_through_another_wait(void) {
    int s = socket(AF_UNIX, SOCK_DGRAM, 0), up[2], dn[2];
    CHECK(pipe(up) == 0 && pipe(dn) == 0, "a datagram socket, and two pipes");
    pid_t kid = fork();
    if (kid == 0) {
        char x;
        struct sockaddr_un a;
        socklen_t n = path_addr(&a, "u_af11.sock");
        if (read(up[0], &x, 1) != 1 || bind(s, (struct sockaddr *)&a, n) != 0 || write(dn[1], "b", 1) != 1) _exit(2);
        _exit(read(up[0], &x, 1) == 1 ? 0 : 3);
    }
    struct pollfd r = {s, POLLIN, 0};
    CHECK(poll(&r, 1, 0) == 0, "a poll of the socket registers it: nothing to read");
    int efd = eventfd(0, 0);
    unsigned long long full = 0xfffffffffffffffeULL, one = 1;
    CHECK(efd >= 0 && write(efd, &full, sizeof full) == sizeof full, "an eventfd that is full");
    drain_fd = efd;
    pthread_t d;
    CHECK(pthread_create(&d, NULL, drain_later, (void *)2500L) == 0, "a thread that reads it in 2.5 s (long after the other holder has bound)");
    CHECK(write(up[1], "g", 1) == 1, "the other holder is told to bind (a commit) while this one blocks");
    CHECK(write(efd, &one, sizeof one) == sizeof one, "a write that waits for room");
    pthread_join(d, NULL);
    CHECK(told(dn[0], 'b'), "the other holder has bound the socket");
    int c = socket(AF_UNIX, SOCK_DGRAM, 0);
    struct sockaddr_un a;
    socklen_t n = path_addr(&a, "u_af11.sock");
    CHECK(sendto(c, "zz", 2, 0, (struct sockaddr *)&a, n) == 2, "a datagram is sent to its name");
    r.revents = 0;
    CHECK(poll(&r, 1, 3000) == 1 && (r.revents & POLLIN), "the poll reports it: the registration did not lose the change");
    CHECK(write(up[1], "e", 1) == 1 && child_done(kid), "the other holder ends well");
    close(c);
    close(efd);
    close(s);
    unlink_leaf("u_af11.sock");
}

static volatile int nested_runs, nested_done;
static int nested_s;
static jmp_buf nested_jb;
static void nested_handler(int sig) {
    char b[2];
    (void)sig;
    if (++nested_runs > 1) {
        /* the guard: the outer wait was not woken by the read (a lost wake), so the test fails here and not at the suite's deadline */
        longjmp(nested_jb, 1);
    }
    errno = 0;
    long n = recv(nested_s, b, sizeof b, 0);
    nested_done = (n < 0 && errno == EAGAIN) ? 1 : -1;
    alarm(5);
}

/* (c) One thread only (a signal's mask and alarm are the process's, so a second thread could run the handler and the outer wait would never be disturbed): the reader is a forked
   child, which shares the eventfd's counter. */
static void a_nested_wait_in_a_handler_does_not_take_the_outer_wait(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = nested_handler;
    sa.sa_flags = SA_RESTART;
    CHECK(sigaction(SIGALRM, &sa, NULL) == 0, "a handler that restarts");
    nested_s = socket(AF_UNIX, SOCK_DGRAM, 0);
    struct timeval tv = {0, 200000};
    CHECK(setsockopt(nested_s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv) == 0, "a socket whose receive times out, for the handler");
    int efd = eventfd(0, 0);
    unsigned long long full = 0xfffffffffffffffeULL, one = 1, v;
    CHECK(efd >= 0 && write(efd, &full, sizeof full) == sizeof full, "an eventfd that is full");
    pid_t kid = fork();
    if (kid == 0) {
        struct pollfd none = {-1, 0, 0};
        poll(&none, 0, 3000);
        _exit(read(efd, &v, sizeof v) == sizeof v ? 0 : 2);
    }
    CHECK(kid > 0, "a child that reads it in 3 s (the alarm is at 1 s)");
    int woke = 0;
    nested_runs = 0;
    nested_done = 0;
    if (setjmp(nested_jb) == 0) {
        alarm(1);
        woke = write(efd, &one, sizeof one) == sizeof one;
    }
    alarm(0);
    sigset_t unblock;
    sigemptyset(&unblock);
    sigaddset(&unblock, SIGALRM);
    sigprocmask(SIG_UNBLOCK, &unblock, NULL);
    CHECK(nested_done == 1, "the handler's own wait ended by its timeout");
    CHECK(woke, "a write that waits for room, and a handler that waited for a name in its sleep, is let through by the later read (the guard did not fire)");
    CHECK(child_done(kid), "the reader ends well");
    signal(SIGALRM, SIG_DFL);
    close(efd);
    close(nested_s);
}

static jmp_buf out_buf;
static void out_handler(int sig) {
    (void)sig;
    longjmp(out_buf, 1);
}

static void a_longjmp_out_of_a_name_wait_leaves_nothing_that_spins_a_poll(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = out_handler;
    CHECK(sigaction(SIGALRM, &sa, NULL) == 0, "a handler that leaves by longjmp");
    int s = socket(AF_UNIX, SOCK_DGRAM, 0), p[2];
    CHECK(pipe(p) == 0, "a datagram socket, and a pipe");
    char b[2];
    if (setjmp(out_buf) == 0) {
        alarm(1);
        (void)!recv(s, b, sizeof b, 0);
        CHECK(0, "the receive that waits for a name was left");
    } else {
        CHECK(1, "the receive that waits for a name was left by the longjmp");
    }
    /* (a handler that is left by `longjmp` leaves its signal blocked, as `setjmp` does not keep the mask) */
    sigset_t unblock;
    sigemptyset(&unblock);
    sigaddset(&unblock, SIGALRM);
    sigprocmask(SIG_UNBLOCK, &unblock, NULL);
    /* the wait's slots stay bound if the port was shared with `poll`: raise their levels now (another holder binds the socket: the BOUND bit and the MOVED edge), and a `poll` that spins on a
       packet that no registration owns shows it. (`poll` also unbinds a stray slot key it finds, so this guards the two defences together: a mutation must take away both the sleep port
       and that unbind.) A `shutdown` would not do: it is a no-op on a socket that is not connected. */
    pid_t binder = fork();
    if (binder == 0) {
        struct sockaddr_un a;
        socklen_t al = path_addr(&a, "u_af14.sock");
        _exit(bind(s, (struct sockaddr *)&a, al) == 0 ? 0 : 2);
    }
    CHECK(binder > 0 && child_done(binder), "another holder binds the socket (the levels the left wait bound are up)");
    unlink_leaf("u_af14.sock");
    struct pollfd r = {p[0], POLLIN, 0};
    struct timeval t0;
    unsigned long long c0 = calls_now();
    gettimeofday(&t0, NULL);
    CHECK(poll(&r, 1, 400) == 0, "a poll of a pipe with nothing in it times out");
    long took = elapsed_ms(&t0);
    unsigned long long used = calls_now() - c0;
    CHECK(took >= 350 && took < 2000 && used < 300, "at its deadline, asleep (few system calls)");
    /* a socket may wait again */
    int s2 = socket(AF_UNIX, SOCK_DGRAM, 0);
    struct timeval tv = {0, 200000};
    CHECK(setsockopt(s2, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv) == 0 && recv(s2, b, sizeof b, 0) < 0 && errno == EAGAIN, "and a receive that waits for a name works again");
    signal(SIGALRM, SIG_DFL);
    close(s);
    close(s2);
    close(p[0]);
    close(p[1]);
}

static volatile pid_t forked_kid;
static volatile int in_child;
static volatile int fork_runs;
static jmp_buf fork_jb;
static void fork_handler(int sig) {
    (void)sig;
    if (++fork_runs > 1) longjmp(fork_jb, 1); /* the guard (set below): a wait that did not end fails here, in bounded time */
    pid_t k = fork();
    if (k == 0) in_child = 1;
    else forked_kid = k;
    alarm(8);
}

/* (e) A `fork` from a handler during a name wait. A socket with a receive timeout answers a handler with EINTR whatever `SA_RESTART` says (as on Linux): the parent's and the child's
   receive are both EINTR, strictly (a child that went on waiting silently, or used the freed set, shows here). Without a timeout and with `SA_RESTART` the wait goes on: a helper
   binds the shared socket later and sends it two datagrams, and the parent's receive and the child's (on the set it made for itself) each get one. (On the code before the sleep
   port the first case failed by luck, by a bad handle in the child; the point is that nothing of the old set is used after the fork.) */
static void fork_from_a_handler_in_a_name_wait(int flags, int timed) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = fork_handler;
    sa.sa_flags = flags;
    forked_kid = 0;
    in_child = 0;
    CHECK(sigaction(SIGALRM, &sa, NULL) == 0, "a handler that forks");
    int s = socket(AF_UNIX, SOCK_DGRAM, 0);
    struct timeval tv = {5, 0};
    CHECK(!timed || setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv) == 0, "a datagram socket, not bound");
    pid_t helper = -1;
    if (!timed) {
        CHECK(s >= 0 && (helper = fork()) >= 0, "a helper that will bind the socket and send it two datagrams");
        if (helper == 0) {
            struct pollfd none = {-1, 0, 0};
            poll(&none, 0, 2500);
            int c = socket(AF_UNIX, SOCK_DGRAM, 0);
            struct sockaddr_un a;
            socklen_t al = path_addr(&a, "u_af13.sock");
            if (bind(s, (struct sockaddr *)&a, al) != 0) _exit(2);
            if (sendto(c, "zz", 2, 0, (struct sockaddr *)&a, al) != 2 || sendto(c, "zz", 2, 0, (struct sockaddr *)&a, al) != 2) _exit(3);
            _exit(0);
        }
    }
    char b[2];
    long n;
    int e;
    fork_runs = 0;
    if (setjmp(fork_jb) == 0) {
        alarm(1);
        errno = 0;
        n = recv(s, b, sizeof b, 0);
        e = errno;
    } else {
        n = -2; /* the guard fired */
        e = 0;
        alarm(0);
        sigset_t unblock;
        sigemptyset(&unblock);
        sigaddset(&unblock, SIGALRM);
        sigprocmask(SIG_UNBLOCK, &unblock, NULL);
    }
    alarm(0);
    if (timed) {
        if (in_child) _exit(n < 0 && e == EINTR ? 0 : 3);
        CHECK(n < 0 && e == EINTR, "the parent's wait is EINTR");
    } else {
        if (in_child) _exit(n == 2 ? 0 : 3);
        printf("note: the restart leg's receive gave %ld, errno %d, handler runs %d\n", n, e, (int)fork_runs);
        CHECK(n == 2, "the parent's wait goes on past the handler and ends when a holder binds the socket and sends to it");
        CHECK(child_done(helper), "the helper ends well");
        unlink_leaf("u_af13.sock");
    }
    CHECK(forked_kid > 0 && child_done(forked_kid), "the child's wait ended too, as the parent's did");
    signal(SIGALRM, SIG_DFL);
    close(s);
}

static void a_fork_from_a_handler_in_a_name_wait_is_safe(void) {
    fork_from_a_handler_in_a_name_wait(SA_RESTART, 1);
    fork_from_a_handler_in_a_name_wait(0, 1);
    fork_from_a_handler_in_a_name_wait(SA_RESTART, 0);
}

static void waits_have_a_port_of_their_own(void) {
    a_wait_does_not_share_a_port_with_poll();
    a_registration_of_a_shared_socket_keeps_its_edges_through_another_wait();
    a_nested_wait_in_a_handler_does_not_take_the_outer_wait();
    a_longjmp_out_of_a_name_wait_leaves_nothing_that_spins_a_poll();
    a_fork_from_a_handler_in_a_name_wait_is_safe();
}
#endif /* (OS only: the host's eventfd and system-call count differ) */

/* OQ7: a description that is detached, given a record again (it crosses again) and detached again keeps the handle of each record until it goes (the second detach does not
   overwrite, and so leak, the first). */
static void a_second_detach_keeps_the_first_record(void) {
    int s = socket(AF_UNIX, SOCK_DGRAM, 0), up[2];
    char cb[2];
    long base = __os_unix_retired_records(s); /* (0 for a new socket; the host's stub counts every detach of the program) */
    CHECK(pipe(up) == 0, "a datagram socket, and a pipe");
    pid_t k1 = fork();
    if (k1 == 0) _exit(read(up[0], cb, 1) == 1 ? 0 : 2);
    CHECK(__os_unix_detach(s) == 0 && __os_unix_retired_records(s) == base + 1, "the first detach keeps its record");
    pid_t k2 = fork();
    if (k2 == 0) _exit(read(up[0], cb, 1) == 1 ? 0 : 2);
    CHECK(__os_unix_detach(s) == 0 && __os_unix_retired_records(s) == base + 2, "the second keeps its own as well, and the first is not let go under a call that has it");
    CHECK(write(up[1], "xx", 2) == 2 && child_done(k1) && child_done(k2), "the children end well");
    close(s);
    close(up[0]);
    close(up[1]);
}

/* OQ7: a few hundred commits of one shared description by one holder (a datagram socket both hold, connected again and again), and the other sees the last state. Each commit parks a
   message in the record's channel and the next claim takes the older out, so the queue holds at most the newest state and one before it, however many commits there were. */
static void many_commits_keep_the_queue_short(void) {
    int s = socket(AF_UNIX, SOCK_DGRAM, 0), a = socket(AF_UNIX, SOCK_DGRAM, 0), b = socket(AF_UNIX, SOCK_DGRAM, 0), up[2];
    CHECK(bind_path(a, "u_af7a.sock") == 0 && bind_path(b, "u_af7b.sock") == 0 && pipe(up) == 0, "two receivers, and a datagram socket");
    pid_t kid = fork();
    if (kid == 0) {
        for (int i = 0; i < 300; i++) {
            if (connect_path(s, i % 2 ? "u_af7b.sock" : "u_af7a.sock") != 0) _exit(2);
            if (__os_unix_record_queue(s) > 2) _exit(3);
        }
        _exit(write(up[1], "c", 1) == 1 ? 0 : 4);
    }
    CHECK(told(up[0], 'c'), "a child connects the socket three hundred times");
    CHECK(child_done(kid), "and the queue of the record never held more than two states");
    struct sockaddr_un want, got;
    socklen_t wn = path_addr(&want, "u_af7b.sock"), gn = sizeof got;
    CHECK(getpeername(s, (struct sockaddr *)&got, &gn) == 0 && gn == wn && memcmp(&got, &want, wn) == 0, "the other holder sees the last peer");
    CHECK(__os_unix_record_queue(s) <= 2, "and the queue is short in the parent");
    char x[4];
    CHECK(send(s, "yy", 2, 0) == 2 && ready(b) && recv(b, x, sizeof x, 0) == 2, "a send with no address goes to it");
    close(s);
    close(a);
    close(b);
    unlink_leaf("u_af7a.sock");
    unlink_leaf("u_af7b.sock");
    close(up[0]);
    close(up[1]);
}

/* A read that took part of a message with a descriptor leaves the rest queued in the stream, for every holder: the parent takes 3 of 6 bytes and the descriptor, and the child reads the other 3. */
static void remnant_of_a_message(void) {
    int q[2], up[2], f[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, q) == 0 && pipe(up) == 0 && pipe(f) == 0, "a stream pair, and a pipe to send");
    char data[] = "abcdef", ctl[CMSG_SPACE(sizeof(int))];
    struct iovec iov = {data, 6};
    struct msghdr m;
    memset(&m, 0, sizeof m);
    memset(ctl, 0, sizeof ctl);
    m.msg_iov = &iov;
    m.msg_iovlen = 1;
    m.msg_control = ctl;
    m.msg_controllen = sizeof ctl;
    struct cmsghdr *c = CMSG_FIRSTHDR(&m);
    c->cmsg_level = SOL_SOCKET;
    c->cmsg_type = SCM_RIGHTS;
    c->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(c), &f[0], sizeof(int));
    CHECK(sendmsg(q[1], &m, 0) == 6, "six bytes and a descriptor are sent");
    pid_t kid = fork();
    if (kid == 0) {
        char b[4];
        if (!told(up[0], 'r')) _exit(2);
        _exit(ready(q[0]) && read_exact(q[0], b, 3) == 3 && memcmp(b, "def", 3) == 0 ? 0 : 3);
    }
    char b[4], rc[CMSG_SPACE(sizeof(int))];
    struct iovec riov = {b, 3};
    struct msghdr r;
    memset(&r, 0, sizeof r);
    r.msg_iov = &riov;
    r.msg_iovlen = 1;
    r.msg_control = rc;
    r.msg_controllen = sizeof rc;
    CHECK(recvmsg(q[0], &r, 0) == 3 && memcmp(b, "abc", 3) == 0 && CMSG_FIRSTHDR(&r) != NULL, "the parent reads three bytes, and gets the descriptor");
    CHECK(write(up[1], "r", 1) == 1 && child_done(kid), "the child reads the other three, the parent's remnant");
    close(q[0]);
    close(q[1]);
}

/* A message with a descriptor, read a byte or a few at a time by two holders in turn (the parent, the child, the parent...): every byte arrives once and in order, the descriptor with the
 * first. The same with or without `unixd` (the rest of the stream is in the kernel's queue, not in a process or a record). */
static void partly_read_in_turn(void) {
    int q[2], up[2], dn[2], f[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, q) == 0 && pipe(up) == 0 && pipe(dn) == 0 && pipe(f) == 0, "a stream pair, and pipes");
    char data[24], ctl[CMSG_SPACE(sizeof(int))];
    for (int i = 0; i < 24; i++) data[i] = (char)('a' + i);
    struct iovec iov = {data, 24};
    struct msghdr m;
    memset(&m, 0, sizeof m);
    memset(ctl, 0, sizeof ctl);
    m.msg_iov = &iov;
    m.msg_iovlen = 1;
    m.msg_control = ctl;
    m.msg_controllen = sizeof ctl;
    struct cmsghdr *c = CMSG_FIRSTHDR(&m);
    c->cmsg_level = SOL_SOCKET;
    c->cmsg_type = SCM_RIGHTS;
    c->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(c), &f[0], sizeof(int));
    CHECK(sendmsg(q[1], &m, 0) == 24, "24 bytes and a descriptor are sent");
    CHECK(write(q[1], "XYZ", 3) == 3, "and three more, with none");
    pid_t kid = fork();
    if (kid == 0) {
        char b[8];
        /* (the child reads 5, then 1 at a time for 4, after the parent's 1) */
        if (!told(up[0], '1')) _exit(2);
        if (read_exact(q[0], b, 5) != 5 || memcmp(b, "bcdef", 5) != 0) _exit(3);
        for (int i = 0; i < 4; i++)
            if (read_exact(q[0], b, 1) != 1 || b[0] != 'g' + i) _exit(4);
        if (write(dn[1], "2", 1) != 1 || !told(up[0], '3')) _exit(5);
        if (read_exact(q[0], b, 3) != 3 || memcmp(b, "stu", 3) != 0) _exit(6);
        _exit(write(dn[1], "4", 1) == 1 ? 0 : 7);
    }
    char b[16], rc[CMSG_SPACE(sizeof(int))];
    struct iovec riov = {b, 1};
    struct msghdr r;
    memset(&r, 0, sizeof r);
    r.msg_iov = &riov;
    r.msg_iovlen = 1;
    r.msg_control = rc;
    r.msg_controllen = sizeof rc;
    CHECK(recvmsg(q[0], &r, 0) == 1 && b[0] == 'a' && CMSG_FIRSTHDR(&r) != NULL, "the parent reads one byte, and gets the descriptor");
    CHECK(write(up[1], "1", 1) == 1 && told(dn[0], '2'), "the child reads nine of the rest");
    CHECK(read_exact(q[0], b, 8) == 8 && memcmp(b, "klmnopqr", 8) == 0 && write(up[1], "3", 1) == 1, "the parent reads the next eight, one call");
    CHECK(told(dn[0], '4') && read_exact(q[0], b, 6) == 6 && memcmp(b, "vwxXYZ", 6) == 0, "the parent reads what is left of the message, and the bytes after it follow in order");
    CHECK(child_done(kid), "the child ends well");
    close(q[0]);
    close(q[1]);
}

/* Two holders of one stream read it at once, a few bytes a call, while it holds rights records with descriptors: the rest of a partly read message is read by whoever is next and no byte
 * is lost or doubled, and each reader's own view of the stream only goes forward. (The order *between* the readers is the model's to check: no program of one process can see it.) */
#define TWO_SETS 5
#define TWO_PER (40 + 8)
static int read_stream_bits(int s, unsigned char *log, int cap, int step, int *fds) {
    int n = 0;
    char ctl[CMSG_SPACE(4 * sizeof(int))];
    for (int i = 0;; i++) {
        unsigned char b[8];
        struct iovec iov = {b, (size_t)(1 + (i * step) % 7)};
        struct msghdr m;
        memset(&m, 0, sizeof m);
        m.msg_iov = &iov;
        m.msg_iovlen = 1;
        m.msg_control = ctl;
        m.msg_controllen = sizeof ctl;
        ssize_t r = recvmsg(s, &m, 0);
        if (r < 0) return -1;
        if (r == 0) return n;
        for (struct cmsghdr *c = CMSG_FIRSTHDR(&m); c; c = CMSG_NXTHDR(&m, c))
            if (c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_RIGHTS) {
                int k = (int)((c->cmsg_len - CMSG_LEN(0)) / sizeof(int)), fd;
                for (int j = 0; j < k; j++) {
                    memcpy(&fd, CMSG_DATA(c) + j * sizeof(int), sizeof fd);
                    close(fd);
                    (*fds)++;
                }
            }
        for (ssize_t j = 0; j < r; j++) {
            if (n >= cap) return -1;
            log[n++] = b[j];
        }
    }
}

static void two_readers_at_once(void) {
    int q[2], f[2], res[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, q) == 0 && pipe(f) == 0 && pipe(res) == 0, "a stream pair, and pipes");
    unsigned char all[TWO_SETS * TWO_PER];
    for (int i = 0; i < (int)sizeof all; i++) all[i] = (unsigned char)i;
    int ok = 1;
    for (int k = 0; k < TWO_SETS; k++) {
        char ctl[CMSG_SPACE(sizeof(int))];
        struct iovec iov = {all + k * TWO_PER, 40};
        struct msghdr m;
        memset(&m, 0, sizeof m);
        memset(ctl, 0, sizeof ctl);
        m.msg_iov = &iov;
        m.msg_iovlen = 1;
        m.msg_control = ctl;
        m.msg_controllen = sizeof ctl;
        struct cmsghdr *c = CMSG_FIRSTHDR(&m);
        c->cmsg_level = SOL_SOCKET;
        c->cmsg_type = SCM_RIGHTS;
        c->cmsg_len = CMSG_LEN(sizeof(int));
        int fd = dup(f[0]);
        memcpy(CMSG_DATA(c), &fd, sizeof fd);
        ok = ok && sendmsg(q[1], &m, 0) == 40 && write(q[1], all + k * TWO_PER + 40, 8) == 8;
        close(fd);
    }
    CHECK(ok, "five messages of forty bytes with a descriptor each, and eight plain bytes after each, are sent");
    close(q[1]);
    pid_t kid = fork();
    if (kid == 0) {
        unsigned char log[sizeof all];
        int fds = 0, n = read_stream_bits(q[0], log, (int)sizeof log, 5, &fds);
        if (n < 0) _exit(2);
        unsigned char out[sizeof all + 4];
        memcpy(out, &n, 4);
        memcpy(out + 4, log, (size_t)n);
        /* (the count of descriptors, then the log) */
        if (write(res[1], &fds, 4) != 4 || write(res[1], out, (size_t)n + 4) != n + 4) _exit(3);
        _exit(0);
    }
    unsigned char mine[sizeof all];
    int myfds = 0, mn = read_stream_bits(q[0], mine, (int)sizeof mine, 3, &myfds);
    CHECK(mn >= 0, "the parent reads to the end of the stream");
    int kfds = -1, kn = -1;
    unsigned char theirs[sizeof all];
    CHECK(ready(res[0]) && read_exact(res[0], (char *)&kfds, 4) == 4 && read_exact(res[0], (char *)&kn, 4) == 4 && kn >= 0 && kn <= (int)sizeof theirs &&
              read_exact(res[0], (char *)theirs, kn) == kn,
          "the child's log comes back");
    CHECK(child_done(kid), "the child ends well");
    CHECK(mn + kn == (int)sizeof all && myfds + kfds == TWO_SETS, "between them: every byte once and every descriptor once");
    unsigned char seen[sizeof all];
    memset(seen, 0, sizeof seen);
    int once = 1, forward = 1;
    for (int pass = 0; pass < 2; pass++) {
        unsigned char *l = pass ? theirs : mine;
        int n = pass ? kn : mn, last = -1;
        for (int i = 0; i < n; i++) {
            if (seen[l[i]]++) once = 0;
            if ((int)l[i] <= last) forward = 0;
            last = l[i];
        }
    }
    CHECK(once, "no byte was read twice");
    CHECK(forward, "each reader's own bytes go forward in the stream");
    close(q[0]);
}

/* A poll in one holder is ended by what another holder does to the socket: here a datagram socket, not bound, that the child binds and sends to. */
static void poll_hears_the_child(void) {
    int s = socket(AF_UNIX, SOCK_DGRAM, 0);
    CHECK(s >= 0, "a datagram socket, not bound");
    pid_t kid = fork();
    if (kid == 0) {
        struct pollfd none = {-1, 0, 0};
        poll(&none, 0, 300); /* (the parent is polling by now) */
        if (bind_path(s, "u_af7.sock") != 0) _exit(2);
        int c = socket(AF_UNIX, SOCK_DGRAM, 0);
        struct sockaddr_un a;
        socklen_t n = path_addr(&a, "u_af7.sock");
        _exit(c >= 0 && sendto(c, "go", 2, 0, (struct sockaddr *)&a, n) == 2 ? 0 : 3);
    }
    struct pollfd p = {s, POLLIN, 0};
    char b[4];
    CHECK(poll(&p, 1, 20000) == 1 && (p.revents & POLLIN), "a poll that waits on the socket is ended by the child's bind and send");
    CHECK(recv(s, b, sizeof b, MSG_DONTWAIT) == 2 && memcmp(b, "go", 2) == 0, "and the parent reads what was sent");
    CHECK(child_done(kid), "the child ends well");
    close(s);
    unlink_leaf("u_af7.sock");
}

/* A stream end that crossed to another process by SCM_RIGHTS is the same description there (D31, D33): the parent reads part of a message that came with a descriptor, and the process that was
 * sent the end reads the rest. */
static void remnant_after_scm(void) {
    int q[2], cp[2], up[2], dn[2], f[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, q) == 0 && socketpair(AF_UNIX, SOCK_STREAM, 0, cp) == 0 && pipe(up) == 0 && pipe(dn) == 0 && pipe(f) == 0,
          "a stream pair, a pair to send it over, and pipes");
    char data[] = "abcdef", ctl[CMSG_SPACE(sizeof(int))];
    struct iovec iov = {data, 6};
    struct msghdr m;
    memset(&m, 0, sizeof m);
    memset(ctl, 0, sizeof ctl);
    m.msg_iov = &iov;
    m.msg_iovlen = 1;
    m.msg_control = ctl;
    m.msg_controllen = sizeof ctl;
    struct cmsghdr *c = CMSG_FIRSTHDR(&m);
    c->cmsg_level = SOL_SOCKET;
    c->cmsg_type = SCM_RIGHTS;
    c->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(c), &f[0], sizeof(int));
    CHECK(sendmsg(q[1], &m, 0) == 6, "six bytes and a descriptor are sent");
    pid_t kid = fork();
    if (kid == 0) {
        char b[4], x, rc[CMSG_SPACE(sizeof(int))];
        close(q[0]); /* (what comes by the message is the way to the description) */
        close(q[1]);
        struct iovec riov = {&x, 1};
        struct msghdr r;
        memset(&r, 0, sizeof r);
        r.msg_iov = &riov;
        r.msg_iovlen = 1;
        r.msg_control = rc;
        r.msg_controllen = sizeof rc;
        if (!ready(cp[1]) || recvmsg(cp[1], &r, 0) != 1 || CMSG_FIRSTHDR(&r) == NULL) _exit(2);
        int e;
        memcpy(&e, CMSG_DATA(CMSG_FIRSTHDR(&r)), sizeof e);
        if (write(dn[1], "g", 1) != 1 || !told(up[0], 'r')) _exit(3);
        _exit(ready(e) && read_exact(e, b, 3) == 3 && memcmp(b, "def", 3) == 0 ? 0 : 4);
    }
    char one = 'x', cc[CMSG_SPACE(sizeof(int))];
    struct iovec oiov = {&one, 1};
    struct msghdr o;
    memset(&o, 0, sizeof o);
    memset(cc, 0, sizeof cc);
    o.msg_iov = &oiov;
    o.msg_iovlen = 1;
    o.msg_control = cc;
    o.msg_controllen = sizeof cc;
    struct cmsghdr *oc = CMSG_FIRSTHDR(&o);
    oc->cmsg_level = SOL_SOCKET;
    oc->cmsg_type = SCM_RIGHTS;
    oc->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(oc), &q[0], sizeof(int));
    CHECK(sendmsg(cp[0], &o, 0) == 1 && told(dn[0], 'g'), "the stream's read end is sent to the child");
    char b[4], rc[CMSG_SPACE(sizeof(int))];
    struct iovec riov = {b, 3};
    struct msghdr r;
    memset(&r, 0, sizeof r);
    r.msg_iov = &riov;
    r.msg_iovlen = 1;
    r.msg_control = rc;
    r.msg_controllen = sizeof rc;
    CHECK(recvmsg(q[0], &r, 0) == 3 && memcmp(b, "abc", 3) == 0 && CMSG_FIRSTHDR(&r) != NULL, "the parent reads three bytes, and gets the descriptor");
    CHECK(write(up[1], "r", 1) == 1 && child_done(kid), "the process that was sent the end reads the other three");
    close(q[0]);
    close(q[1]);
    close(cp[0]);
    close(cp[1]);
}

static int afterfork(void) {
    bound_by_the_child();
    connected_by_the_child();
    shut_by_the_child();
    bound_while_it_waits();
    dgram_connected_by_the_child();
    many_commits_keep_the_queue_short();
    detach_wakes_a_receive_that_waits_for_a_name();
    a_second_detach_keeps_the_first_record();
    server_end_gone_wakes_a_receive_that_waits_for_a_name();
    a_failed_look_fails_a_receive_that_waits_for_a_name();
#ifndef STANDALONE
    waits_have_a_port_of_their_own();
#endif
    remnant_of_a_message();
    partly_read_in_turn();
    two_readers_at_once();
    poll_hears_the_child();
    remnant_after_scm();
    printf(failures ? "FAILED: %d\n" : "all ok\n", failures);
    return failures ? 1 : 0;
}

int unix_test(int argc, char **argv) {
    const char *mode = argc > 2 ? argv[2] : "run";
    if (argc > 3) dir = argv[3];
    signal(SIGPIPE, SIG_IGN);
    umask(022);
    if (strcmp(mode, "mebibyte") == 0) return mebibyte();
    if (strcmp(mode, "fullwait") == 0) return fullwait();
    if (strcmp(mode, "fouraccept") == 0) return fouraccept();
    if (strcmp(mode, "afterfork") == 0) return afterfork();
    if (strcmp(mode, "run") != 0) {
        printf("usage: ctest unix run|mebibyte|fullwait|fouraccept|afterfork [DIR]\n");
        return 2;
    }
    pairs();
    streams_by_path();
    backlogs();
    abstract_names();
    datagrams();
    packets_by_path();
    two_acceptors();
    kinds_differ();
    partly_read_in_turn();
    two_readers_at_once();
    printf(failures ? "FAILED: %d\n" : "all ok\n", failures);
    return failures ? 1 : 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) {
    /* (the host's program is run as `unix run [DIR]`: the dispatch name `ctest` gives is put first, so that the mode and the directory are where `unix_test` looks for them) */
    if (argc > 1 && strcmp(argv[1], "unix") == 0) return unix_test(argc, argv);
    char *a[8] = {argv[0], "unix", NULL};
    int n = 2;
    for (int i = 1; i < argc && n < 7; i++) a[n++] = argv[i];
    a[n] = NULL;
    return unix_test(n, a);
}
#endif
