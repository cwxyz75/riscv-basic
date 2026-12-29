/* `ctest udp` (SKT5, NET-SPEC 6.6 and 7.2): connected UDP over loopback. A connected socket takes only its peer's datagrams (the stack drops the others), `connect` again
 * changes the peer and `connect` to `AF_UNSPEC` ends it, datagrams queued before a `connect` stay, `MSG_PEEK` leaves the datagram, a short buffer truncates (and `MSG_TRUNC`
 * says how long it was), and a port unreachable that comes back is `ECONNREFUSED` at the next call, `POLLERR`, and read once with `SO_ERROR`. The same program is built for a Linux
 * host (STANDALONE, `scripts/posix_tests.py --udp-c`) and for the OS: both print the lines of `udp.expected`, so every line here is what Linux does.
 *
 * Nothing is ordered by time. On the OS a datagram goes through the network stack and arrives a moment later, so a check that something did NOT arrive sends a marker behind it
 * from the peer that is allowed and waits for the marker: the datagrams of one sender that reach a socket do so in the order they were sent, so what is not in front of the marker
 * never came. The waits are `poll` with a limit that only turns a hang into a failed check. */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <poll.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
#include <arpa/inet.h>
#include <netinet/in.h>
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

/* What only Linux (and the OS, which follows it) does: a macOS host, where the file is written and tried first, prints the same line without trying it (the host the transcript
 * is compared with in CI is Linux). */
#ifdef __APPLE__
#define LINUX(cond, what) CHECK(1, what)
#else
#define LINUX(cond, what) CHECK(cond, what)
#endif

#define LIMIT 10000

static struct sockaddr_in loop(unsigned short port) {
    struct sockaddr_in a;
    memset(&a, 0, sizeof a);
    a.sin_family = AF_INET;
    a.sin_port = port;
    a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    return a;
}

/* a datagram socket bound to a port of the loopback that it keeps; its port in network order. The port is chosen first (a socket bound to port 0 and then disconnected gives its
 * port up on Linux, which only keeps a port that `bind` was asked for by number: `connect` to `AF_UNSPEC` would unbind it) and then bound by number. */
static int udp(unsigned short *port) {
    for (int tries = 0; tries < 50; tries++) {
        int probe = socket(AF_INET, SOCK_DGRAM, 0);
        struct sockaddr_in a = loop(0);
        socklen_t n = sizeof a;
        if (probe < 0 || bind(probe, (struct sockaddr *)&a, sizeof a) != 0 || getsockname(probe, (struct sockaddr *)&a, &n) != 0) return -1;
        close(probe);
        int s = socket(AF_INET, SOCK_DGRAM, 0);
        if (s >= 0 && bind(s, (struct sockaddr *)&a, sizeof a) == 0) {
            *port = a.sin_port;
            return s;
        }
        if (s >= 0) close(s);
    }
    return -1;
}

/* connect to AF_UNSPEC: Linux's disconnect */
static int disconnect_udp(int s) {
#ifdef __APPLE__
    return disconnectx(s, SAE_ASSOCID_ANY, SAE_CONNID_ANY);
#else
    struct sockaddr un;
    memset(&un, 0, sizeof un);
    un.sa_family = AF_UNSPEC;
    return connect(s, &un, sizeof un);
#endif
}

static int send_to(int s, unsigned short port, const char *what) {
    struct sockaddr_in a = loop(port);
    return (int)sendto(s, what, strlen(what), 0, (struct sockaddr *)&a, sizeof a);
}

/* waits (up to LIMIT ms) until `s` has `ev` (0: nothing but an error), and what it has */
static int await(int s, short ev) {
    struct pollfd p = {s, ev, 0};
    if (poll(&p, 1, LIMIT) != 1) return 0;
    return p.revents;
}

/* the next datagram of `s` as a string (waiting for one); an empty string if none came */
static const char *next(int s, unsigned short *from) {
    static char buf[64];
    struct sockaddr_in a;
    socklen_t n = sizeof a;
    memset(buf, 0, sizeof buf);
    await(s, POLLIN);
    ssize_t r = recvfrom(s, buf, sizeof buf - 1, MSG_DONTWAIT, (struct sockaddr *)&a, &n); /* (never blocks: a datagram that did not come is a failed check, not a hang) */
    if (r < 0) return "";
    buf[r] = 0;
    if (from) *from = a.sin_port;
    return buf;
}

static void peers(void) {
    unsigned short pa, pb, pc, from = 0;
    int a = udp(&pa), b = udp(&pb), c = udp(&pc);
    CHECK(a >= 0 && b >= 0 && c >= 0, "three datagram sockets");
    struct sockaddr_in to_b = loop(pb), to_c = loop(pc);
    CHECK(connect(a, (struct sockaddr *)&to_b, sizeof to_b) == 0, "connect to a peer");
    struct sockaddr_in who;
    socklen_t n = sizeof who;
    CHECK(getpeername(a, (struct sockaddr *)&who, &n) == 0 && who.sin_port == pb, "getpeername is the peer");
    /* a stranger sends first, then the peer: only the peer's datagram is there */
    CHECK(send_to(c, pa, "stranger") == 8 && send_to(b, pa, "peer") == 4, "a stranger and the peer send");
    CHECK(!strcmp(next(a, &from), "peer") && from == pb, "only the peer's datagram arrives");
    CHECK(recv(a, (char[8]){0}, 8, MSG_DONTWAIT) < 0 && errno == EAGAIN, "and nothing else is queued");
    /* the connected socket sends to its peer without an address */
    CHECK(send(a, "to-b", 4, 0) == 4 && !strcmp(next(b, &from), "to-b") && from == pa, "send goes to the peer");
    /* connect again: the other one is the peer */
    CHECK(connect(a, (struct sockaddr *)&to_c, sizeof to_c) == 0, "connect again");
    CHECK(send_to(b, pa, "old-peer") == 8 && send_to(c, pa, "new-peer") == 8, "the old and the new peer send");
    CHECK(!strcmp(next(a, &from), "new-peer") && from == pc, "only the new peer's datagram arrives");
    /* disconnect: everyone is heard again */
    CHECK(disconnect_udp(a) == 0, "connect to AF_UNSPEC disconnects");
    n = sizeof who;
    CHECK(getpeername(a, (struct sockaddr *)&who, &n) < 0 && errno == ENOTCONN, "no peer any more");
    /* a datagram that was already queued when the socket connected stays */
    CHECK(send_to(b, pa, "queued") == 6 && (await(a, POLLIN) & POLLIN), "a datagram is queued before the connect");
    CHECK(connect(a, (struct sockaddr *)&to_c, sizeof to_c) == 0, "connect to another peer");
    CHECK(!strcmp(next(a, &from), "queued") && from == pb, "the queued datagram is still read");
    CHECK(disconnect_udp(a) == 0, "disconnect again");
    CHECK(send_to(b, pa, "from-b") == 6 && !strcmp(next(a, &from), "from-b") && from == pb, "every sender is heard again");
    CHECK(send(a, "x", 1, 0) < 0 && errno == EDESTADDRREQ, "and a send needs an address");
    close(a);
    close(b);
    close(c);
}

static void peek_and_truncation(void) {
    unsigned short pa, pb, from = 0;
    int a = udp(&pa), b = udp(&pb);
    char buf[64];
    CHECK(send_to(b, pa, "peek-me") == 7 && (await(a, POLLIN) & POLLIN), "a datagram is queued");
    memset(buf, 0, sizeof buf);
    CHECK(recv(a, buf, sizeof buf, MSG_PEEK) == 7 && !strcmp(buf, "peek-me"), "MSG_PEEK reads it");
    memset(buf, 0, sizeof buf);
    CHECK(recv(a, buf, sizeof buf, MSG_PEEK) == 7 && !strcmp(buf, "peek-me"), "and it is still there");
    CHECK(!strcmp(next(a, &from), "peek-me") && from == pb, "a read takes it");
    CHECK(recv(a, buf, sizeof buf, MSG_DONTWAIT) < 0 && errno == EAGAIN, "and then it is gone");
    /* a short buffer gets the start; the rest of the datagram is lost */
    CHECK(send_to(b, pa, "0123456789abcdefghij") == 20 && (await(a, POLLIN) & POLLIN), "a datagram of 20 bytes");
    memset(buf, 0, sizeof buf);
    CHECK(recv(a, buf, 8, 0) == 8 && !memcmp(buf, "01234567", 8), "a buffer of 8 gets 8");
    CHECK(recv(a, buf, sizeof buf, MSG_DONTWAIT) < 0 && errno == EAGAIN, "and the rest is gone");
#ifndef __APPLE__
    /* MSG_TRUNC: the real length, however short the buffer (and a peek with none asks how big the datagram is) */
    CHECK(send_to(b, pa, "0123456789abcdefghij") == 20 && (await(a, POLLIN) & POLLIN), "another datagram of 20 bytes");
    CHECK(recv(a, buf, 0, MSG_PEEK | MSG_TRUNC) == 20, "a peek with MSG_TRUNC and no buffer says 20");
    CHECK(recv(a, buf, 8, MSG_TRUNC) == 20, "MSG_TRUNC says the real length of a datagram cut to 8");
    CHECK(recv(a, buf, sizeof buf, MSG_DONTWAIT) < 0 && errno == EAGAIN, "and it is taken");
#else
    printf("ok: another datagram of 20 bytes\nok: a peek with MSG_TRUNC and no buffer says 20\nok: MSG_TRUNC says the real length of a datagram cut to 8\nok: and it is taken\n");
#endif
    /* an empty datagram is a datagram */
    CHECK(send_to(b, pa, "") == 0 && (await(a, POLLIN) & POLLIN), "an empty datagram arrives");
    CHECK(recv(a, buf, sizeof buf, 0) == 0, "and is read as 0 bytes");
    close(a);
    close(b);
}

static void refusal(void) {
    unsigned short pg, px;
    int gone = udp(&pg);
    close(gone); /* nothing is bound there now */
    int x = udp(&px);
    struct sockaddr_in to_gone = loop(pg);
    int err = 0;
    socklen_t n = sizeof err;
    CHECK(connect(x, (struct sockaddr *)&to_gone, sizeof to_gone) == 0, "connect to a port nothing is bound to");
    /* (every case sends first, waits for the port unreachable to be there, and then makes its call) */
    CHECK(send(x, "knock", 5, 0) == 5, "the first send goes");
    LINUX(await(x, POLLIN) & POLLERR, "poll says POLLERR once the port unreachable is back");
    LINUX(send(x, "again", 5, 0) < 0 && errno == ECONNREFUSED, "the next send fails with ECONNREFUSED");
    struct pollfd p = {x, POLLIN, 0};
    LINUX(poll(&p, 1, 0) == 0, "and the error is gone with it");
    LINUX(send(x, "knock", 5, 0) == 5 && (await(x, POLLIN) & POLLERR), "a second port unreachable arrives");
    LINUX(recv(x, (char[8]){0}, 8, 0) < 0 && errno == ECONNREFUSED, "a receive fails with ECONNREFUSED");
    LINUX(send(x, "knock", 5, 0) == 5 && (await(x, POLLIN) & POLLERR), "a third port unreachable arrives");
    LINUX(getsockopt(x, SOL_SOCKET, SO_ERROR, &err, &n) == 0 && err == ECONNREFUSED, "SO_ERROR reads ECONNREFUSED");
    err = -1;
    n = sizeof err;
    LINUX(getsockopt(x, SOL_SOCKET, SO_ERROR, &err, &n) == 0 && err == 0, "and once");
    LINUX(poll(&p, 1, 0) == 0, "after which poll has no error to report");
    /* a socket that was never connected hears nothing of it: its datagram to the closed port is silently lost */
    unsigned short pu;
    int u = udp(&pu);
    CHECK(send_to(u, pg, "lost") == 4, "an unconnected socket sends to the closed port");
    unsigned short pm, from;
    int m = udp(&pm);
    CHECK(send_to(m, pu, "marker") == 6 && !strcmp(next(u, &from), "marker"), "and hears no error, only the next datagram");
    /* a client retrying against a dead local server is refused every time (the loopback is not limited), and a blocked receive ends with the error */
    struct timeval tv = {5, 0};
    setsockopt(x, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    int refused = 0;
    for (int i = 0; i < 20; i++) {
        char c[8];
        if (send(x, "knock", 5, 0) == 5 && recv(x, c, sizeof c, 0) < 0 && errno == ECONNREFUSED) refused++;
    }
    LINUX(refused == 20, "twenty sends to the closed port are refused twenty times");
    /* an error pending when the socket is disconnected ends the next call too (and a blocked one does not spin on it) */
    CHECK(send(x, "knock", 5, 0) == 5, "one more send");
    LINUX(await(x, POLLIN) & POLLERR, "the port unreachable is back");
    LINUX(disconnect_udp(x) == 0 && recv(x, (char[8]){0}, 8, 0) < 0 && (errno == ECONNREFUSED || errno == EAGAIN), "a receive after the disconnect ends, with an error");
    close(x);
    close(u);
    close(m);
}

int udp_test(int argc, char **argv) {
    (void)argc;
    (void)argv;
    failures = 0;
    peers();
    peek_and_truncation();
    refusal();
    printf("udp: %d failures\n", failures);
    return failures != 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) { return udp_test(argc, argv); }
#endif
