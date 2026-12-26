/* SKT3: TCP, listening and UDP sockets cross `fork`, `exec` and `posix_spawn` like any descriptor. The transcripts are a Linux host's (`prefork_<mode>.expected`;
 * `scripts/posix_tests.py --prefork-c MODE`), and the OS's runs must print the same; the suite holds each exit status to 0.
 *
 *   prefork finish    a child finishes its parent's connection: the parent forks a child, writes, lets go of the connection and waits; the child writes the rest and closes
 *                     (a forked child ends with its parent on this system: the parent cannot exit first)
 *   prefork leave     a child that closes or exits leaves its parent's connection alone, with SO_LINGER {1, 0} set (the last close alone is the RST), and inherits the option
 *   prefork serve     a program started by `posix_spawn` serves the listener it inherited (the starter has closed its own copy)
 *   prefork inetd     a program started with the connection as 0, 1 and 2 (the way `inetd` starts one): its reads, its writes, its stdio and its errors go over the connection;
 *                     the options (time-outs, a lingering close) came with it
 *   prefork echo      a pre-forked echo server: four workers accept from one listener, and every client is served by one of them
 *   prefork udp       two processes blocked in `recvfrom` on one datagram socket each take one datagram, and neither spins (the OS counts its system calls)
 *   prefork udppeer   a datagram socket another process connected elsewhere sends, with no address, to the peer it has now (not to the one this process remembers)
 *   prefork cost      a call that finds its data or its room on a socket two processes hold makes no more system calls than on one only this process holds (OS only: the host counts none)
 *   prefork shutrd    a receive blocked here ends with 0 when another process shuts the read half
 *   prefork udpexec   a connected datagram socket a started program holds sends with no address to its peer
 *   prefork child ... (the program the modes above start)
 *
 * Nothing is ordered by time but waits for events; every wait is a `poll` with a limit that only turns a hang into a failed check. */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <arpa/inet.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <sys/socket.h>
#include <sys/time.h>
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
#else
extern unsigned long long __os_syscall_count(void);
static unsigned long os_syscalls(void) { return (unsigned long)__os_syscall_count(); }
#endif

#define LIMIT 15000

static void nap(long ms) {
    struct timespec t = {ms / 1000, (ms % 1000) * 1000000L};
    nanosleep(&t, NULL);
}

/* wait until `fd` is readable (or hung up): 1, or 0 when the limit passes */
static int wait_readable(int fd, int ms) {
    struct pollfd p = {fd, POLLIN, 0};
    return poll(&p, 1, ms) == 1;
}

/* read exactly `n` bytes, or until the end of the stream: how many came (-1 on an error that is not the limit) */
static ssize_t read_n(int fd, char *buf, size_t n) {
    size_t got = 0;
    while (got < n) {
        if (!wait_readable(fd, LIMIT)) return -2;
        ssize_t r = read(fd, buf + got, n - got);
        if (r < 0) return -1;
        if (r == 0) break;
        got += (size_t)r;
    }
    return (ssize_t)got;
}

/* everything to the end of the stream, NUL-terminated in `buf` (`size` bytes): the count, -1 on an error (a reset), -2 when the limit passed */
static ssize_t read_all(int fd, char *buf, size_t size) {
    size_t got = 0;
    for (;;) {
        if (!wait_readable(fd, LIMIT)) return -2;
        ssize_t r = read(fd, buf + got, size - 1 - got);
        if (r < 0) return -1;
        if (r == 0) break;
        got += (size_t)r;
        if (got + 1 >= size) break;
    }
    buf[got] = 0;
    return (ssize_t)got;
}

static struct sockaddr_in loop(unsigned short port) {
    struct sockaddr_in a;
    memset(&a, 0, sizeof a);
    a.sin_family = AF_INET;
    a.sin_port = port;
    a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    return a;
}

/* a socket of `type` bound to the loopback, listening if it is a stream; its port in network order: a datagram socket's is an ephemeral one, a stream socket's the next of a few fixed ones (the
 * stack gives a stream socket no port at `bind(0)`, but at `listen`, which is not the way Linux has it) */
static int bound(int type, unsigned short *port) {
    static unsigned short next_stream = 47310;
    int s = socket(AF_INET, type, 0);
    int one = 1;
    struct sockaddr_in a = loop(type == SOCK_STREAM ? htons(next_stream++) : 0);
    socklen_t n = sizeof a;
    if (s < 0 || setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one) != 0 || bind(s, (struct sockaddr *)&a, sizeof a) != 0) return -1;
    if (type == SOCK_STREAM && listen(s, 16) != 0) return -1;
    if (getsockname(s, (struct sockaddr *)&a, &n) != 0) return -1;
    *port = a.sin_port;
    return s;
}

static int dial(unsigned short port) {
    int s = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in a = loop(port);
    if (s < 0 || connect(s, (struct sockaddr *)&a, sizeof a) != 0) return -1;
    return s;
}

static int accepted(int listener) {
    if (!wait_readable(listener, LIMIT)) return -1;
    return accept(listener, NULL, NULL);
}

/* a connection: the client's end and the server's, over the loopback */
static int pair_of_tcp(int *client, int *server, int *listener_out) {
    unsigned short port;
    int l = bound(SOCK_STREAM, &port);
    if (l < 0) return -1;
    int c = dial(port);
    int s = c < 0 ? -1 : accepted(l);
    if (c < 0 || s < 0) return -1;
    *client = c;
    *server = s;
    if (listener_out) *listener_out = l;
    else close(l);
    return 0;
}

static int spawn_self(pid_t *p, const char *mode, const char *arg, const posix_spawn_file_actions_t *fa) {
    char *av[] = {(char *)self_path, "prefork", "child", (char *)mode, (char *)arg, NULL};
    return posix_spawn(p, self_path, fa, NULL, av, environ);
}

static int exit_of(pid_t p) {
    int st = 0;
    if (waitpid(p, &st, 0) != p) return -1;
    return WIFEXITED(st) ? WEXITSTATUS(st) : 100 + WTERMSIG(st);
}

/* ---------------------------------------------------------------------------------------------------- finish */

static void finish_test(void) {
    int c, s;
    CHECK(pair_of_tcp(&c, &s, NULL) == 0, "a connection over the loopback");
    int gate[2];
    CHECK(pipe(gate) == 0, "a pipe the first process tells the child through that it has let go");
    pid_t first = fork();
    if (first == 0) {
        close(c);
        pid_t second = fork();
        if (second == 0) {
            /* the child: waits to be told, and the connection is its alone then */
            close(gate[1]);
            char b;
            if (read(gate[0], &b, 1) != 1) _exit(2);
            if (write(s, "world", 5) != 5) _exit(1);
            close(s);
            _exit(0);
        }
        /* the parent: writes and lets go of the connection first (a forked child ends with its parent, so it stays until the child is done) */
        if (write(s, "hello ", 6) != 6) _exit(1);
        close(s);
        close(gate[0]);
        if (write(gate[1], "g", 1) != 1) _exit(1);
        _exit(exit_of(second));
    }
    close(gate[0]);
    close(gate[1]);
    close(s);
    char buf[64];
    ssize_t n = read_all(c, buf, sizeof buf);
    CHECK(n == 11 && strcmp(buf, "hello world") == 0, "the child finished the parent's connection: its bytes follow the parent's, which had let go");
    CHECK(read_n(c, buf, 1) == 0, "and its close ended the stream cleanly, not with a reset");
    CHECK(exit_of(first) == 0, "the parent saw the child end with success");
    close(c);
}

/* ---------------------------------------------------------------------------------------------------- leave */

static int linger_of(int fd, int *secs) {
    struct linger l;
    socklen_t n = sizeof l;
    if (getsockopt(fd, SOL_SOCKET, SO_LINGER, &l, &n) != 0) return -1;
    *secs = l.l_linger;
    return l.l_onoff;
}

static void leave_test(void) {
    int c, s;
    CHECK(pair_of_tcp(&c, &s, NULL) == 0, "a connection over the loopback");
    struct linger l = {1, 0};
    CHECK(setsockopt(s, SOL_SOCKET, SO_LINGER, &l, sizeof l) == 0, "SO_LINGER {1, 0} on the server's end: its last close is a reset");
    /* a child that closes the socket and ends */
    pid_t k = fork();
    if (k == 0) {
        int secs = -1;
        int on = linger_of(s, &secs);
        if (on != 1 || secs != 0) _exit(2);
        close(s);
        _exit(0);
    }
    CHECK(exit_of(k) == 0, "a child saw the option and closed its copy");
    CHECK(write(s, "alive", 5) == 5, "the parent still writes");
    char buf[16];
    CHECK(read_n(c, buf, 5) == 5 && memcmp(buf, "alive", 5) == 0, "and the client reads it: the child's close was no reset");
    /* a child that only exits */
    k = fork();
    if (k == 0) _exit(0);
    CHECK(exit_of(k) == 0, "a child that only exited");
    CHECK(write(s, "again", 5) == 5 && read_n(c, buf, 5) == 5 && memcmp(buf, "again", 5) == 0, "its exit was none either");
    /* the parent's own close is the last one: a reset */
    shutdown(s, SHUT_WR);
    CHECK(read_n(c, buf, 1) == 0, "the client sees the parent's FIN");
    close(s);
    close(c);
}

/* ---------------------------------------------------------------------------------------------------- serve */

static int serve_child(int fd) {
    for (int i = 0; i < 2; i++) {
        int a = accepted(fd);
        if (a < 0) return 1;
        char b[32];
        ssize_t n = read_n(a, b, 5);
        if (n != 5) return 2;
        char out[40];
        int m = snprintf(out, sizeof out, "served:%.5s", b);
        write(a, out, (size_t)m);
        close(a);
    }
    return 0;
}

static void serve_test(void) {
    unsigned short port;
    int l = bound(SOCK_STREAM, &port);
    CHECK(l >= 0, "a listener");
    char arg[16];
    snprintf(arg, sizeof arg, "%d", l);
    pid_t k;
    CHECK(spawn_self(&k, "serve", arg, NULL) == 0, "a program started by posix_spawn, with the listener's number");
    close(l);
    for (int i = 0; i < 2; i++) {
        int c = dial(port);
        char msg[8];
        snprintf(msg, sizeof msg, "msg-%d", i);
        CHECK(c >= 0 && write(c, msg, 5) == 5, i ? "a second client writes" : "a client writes");
        char buf[32];
        ssize_t n = read_all(c, buf, sizeof buf);
        char want[16];
        snprintf(want, sizeof want, "served:msg-%d", i);
        CHECK(n == (ssize_t)strlen(want) && strcmp(buf, want) == 0, i ? "the started program served the second connection" : "the started program accepted from the inherited listener and answered");
        close(c);
    }
    CHECK(exit_of(k) == 0, "and ended with success");
}

/* ---------------------------------------------------------------------------------------------------- inetd */

static int inetd_child(void) {
    char line[64];
    ssize_t n = read_n(0, line, 6);
    if (n != 6) return 1;
    char out[96];
    int m = snprintf(out, sizeof out, "out:%.5s\n", line);
    if (write(1, out, (size_t)m) != m) return 2;
    m = snprintf(out, sizeof out, "err:%.5s\n", line);
    if (write(2, out, (size_t)m) != m) return 3;
    /* the options came with the descriptor: the lingering close as the descriptor reports it, and the receive time-out as a read that finds nothing meets it */
    int secs = -1;
    int on = linger_of(0, &secs);
    char more[8];
    errno = 0;
    ssize_t r = read(0, more, sizeof more);
    m = snprintf(out, sizeof out, "linger:%d,%d rcvtimeo:%s\n", on, secs, r < 0 && (errno == EAGAIN || errno == EWOULDBLOCK) ? "EAGAIN" : "other");
    if (write(1, out, (size_t)m) != m) return 4;
    /* stdio over the connection */
    printf("stdio:%.5s\n", line);
    fflush(stdout);
    /* and the connection is a socket still: its peer, and the end of the stream */
    struct sockaddr_in a;
    socklen_t al = sizeof a;
    if (getpeername(0, (struct sockaddr *)&a, &al) != 0 || a.sin_addr.s_addr != htonl(INADDR_LOOPBACK)) return 5;
    return 0;
}

static void inetd_test(void) {
    int c, s;
    CHECK(pair_of_tcp(&c, &s, NULL) == 0, "a connection over the loopback");
    struct linger l = {1, 5};
    struct timeval tv = {0, 200000};
    CHECK(setsockopt(s, SOL_SOCKET, SO_LINGER, &l, sizeof l) == 0 && setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv) == 0, "a lingering close of 5 s and a receive time-out of 0.2 s on the server's end");
    posix_spawn_file_actions_t fa;
    posix_spawn_file_actions_init(&fa);
    posix_spawn_file_actions_adddup2(&fa, s, 0);
    posix_spawn_file_actions_adddup2(&fa, s, 1);
    posix_spawn_file_actions_adddup2(&fa, s, 2);
    if (s > 2) posix_spawn_file_actions_addclose(&fa, s);
    pid_t k;
    CHECK(spawn_self(&k, "inetd", "", &fa) == 0, "a program started with the connection as 0, 1 and 2");
    posix_spawn_file_actions_destroy(&fa);
    close(s);
    CHECK(write(c, "hello\n", 6) == 6, "the client writes a line");
    char buf[256];
    ssize_t n = read_all(c, buf, sizeof buf);
    CHECK(n > 0 && strcmp(buf, "out:hello\nerr:hello\nlinger:1,5 rcvtimeo:EAGAIN\nstdio:hello\n") == 0, "the program's output, its error output, its options and its stdio came over the connection");
    CHECK(exit_of(k) == 0, "the program ended with success, having seen a socket at 0");
    close(c);
}

/* ---------------------------------------------------------------------------------------------------- echo */

static void echo_worker(int l, int served) {
    for (;;) {
        int a = accept(l, NULL, NULL);
        if (a < 0) _exit(1);
        char b[32];
        ssize_t n = read(a, b, sizeof b);
        if (n > 0) {
            write(a, "echo:", 5);
            write(a, b, (size_t)n);
        }
        close(a);
        if (n > 0) write(served, "x", 1);
    }
}

static void echo_test(void) {
    unsigned short port;
    int l = bound(SOCK_STREAM, &port);
    CHECK(l >= 0, "a listener");
    int served[2];
    CHECK(pipe(served) == 0, "a pipe the workers write a byte to for each connection they serve");
    pid_t w[4];
    for (int i = 0; i < 4; i++) {
        w[i] = fork();
        if (w[i] == 0) {
            close(served[0]);
            echo_worker(l, served[1]);
        }
    }
    close(l);
    int good = 0;
    for (int i = 0; i < 8; i++) {
        int c = dial(port);
        char msg[16], want[24], buf[32];
        int m = snprintf(msg, sizeof msg, "client-%d", i);
        snprintf(want, sizeof want, "echo:%s", msg);
        if (c >= 0 && write(c, msg, (size_t)m) == m) {
            ssize_t n = read_all(c, buf, sizeof buf);
            if (n == (ssize_t)strlen(want) && strcmp(buf, want) == 0) good++;
        }
        if (c >= 0) close(c);
    }
    CHECK(good == 8, "eight clients each got their own echo");
    /* each worker wrote its byte after it closed the connection: the count is complete once the eighth client has read to the end of the stream and the bytes are there */
    int bytes = 0;
    char b[16];
    while (bytes < 8 && wait_readable(served[0], 3000)) {
        ssize_t r = read(served[0], b, sizeof b);
        if (r <= 0) break;
        bytes += (int)r;
    }
    CHECK(bytes == 8, "the workers served eight connections between them, each once");
    for (int i = 0; i < 4; i++) kill(w[i], SIGKILL);
    int killed = 0;
    for (int i = 0; i < 4; i++) {
        int st;
        if (waitpid(w[i], &st, 0) == w[i] && WIFSIGNALED(st)) killed++;
    }
    CHECK(killed == 4, "the four workers were ended");
    close(served[0]);
    close(served[1]);
}

/* ---------------------------------------------------------------------------------------------------- udp */

/* one blocking receive: the system calls it made (the OS's count; the host's is 0) and the payload, in `out` */
static int receive_one(int u, char *out, size_t size, unsigned long *calls) {
    unsigned long before = os_syscalls();
    ssize_t n = recvfrom(u, out, size - 1, 0, NULL, NULL);
    *calls = os_syscalls() - before;
    if (n < 0) return -1;
    out[n] = 0;
    return (int)n;
}

/* at most this many system calls for a receive that waited for a datagram that was 300 ms away and took one (a few to look, to wait and to read, a few more to hand it to the buffer, and about as
 * many again for a wake that another process won): a receiver that spins, going round between the wait and the read, makes thousands in that time */
#define RECV_CALLS 80

static void udp_test(void) {
    unsigned short port;
    int u = bound(SOCK_DGRAM, &port);
    CHECK(u >= 0, "a datagram socket");
    int res[2];
    CHECK(pipe(res) == 0, "a pipe for the second receiver's answer");
    pid_t rx = fork();
    if (rx == 0) {
        close(res[0]);
        char b[32];
        unsigned long calls;
        int n = receive_one(u, b, sizeof b, &calls);
        char out[64];
        int m = snprintf(out, sizeof out, "%s %d", n < 0 ? "-" : b, calls <= RECV_CALLS);
        write(res[1], out, (size_t)m);
        _exit(0);
    }
    close(res[1]);
    pid_t tx = fork();
    if (tx == 0) {
        /* the sender: a third process, so that neither receiver takes both datagrams */
        nap(300);
        int t = socket(AF_INET, SOCK_DGRAM, 0);
        struct sockaddr_in a = loop(port);
        sendto(t, "one", 3, 0, (struct sockaddr *)&a, sizeof a);
        nap(200);
        sendto(t, "two", 3, 0, (struct sockaddr *)&a, sizeof a);
        _exit(0);
    }
    char mine[32];
    unsigned long calls;
    int n = receive_one(u, mine, sizeof mine, &calls);
    CHECK(n == 3, "the parent received one datagram");
    CHECK(calls <= RECV_CALLS, "and waited for it in a few system calls: a blocked receiver does not spin while another holds the socket");
    char theirs[64] = "";
    ssize_t r = wait_readable(res[0], LIMIT) ? read(res[0], theirs, sizeof theirs - 1) : -1;
    if (r > 0) theirs[r] = 0;
    char other[32];
    int fast = 0;
    CHECK(r > 0 && sscanf(theirs, "%31s %d", other, &fast) == 2 && n == 3 && ((strcmp(mine, "one") == 0 && strcmp(other, "two") == 0) || (strcmp(mine, "two") == 0 && strcmp(other, "one") == 0)),
          "the other process received the other datagram: each datagram went to one of them");
    CHECK(fast == 1, "the other receiver did not spin either");
    CHECK(exit_of(rx) == 0 && exit_of(tx) == 0, "both children ended");
    close(res[0]);
    close(u);
}

/* ---------------------------------------------------------------------------------------------------- udppeer */

static void udppeer_test(void) {
    unsigned short pa, pb;
    int a = bound(SOCK_DGRAM, &pa), b = bound(SOCK_DGRAM, &pb);
    CHECK(a >= 0 && b >= 0, "two datagram sockets, A and B");
    int s = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in to = loop(pa);
    CHECK(connect(s, (struct sockaddr *)&to, sizeof to) == 0, "a datagram socket connected to A");
    pid_t k = fork();
    if (k == 0) {
        struct sockaddr_in tb = loop(pb);
        _exit(connect(s, (struct sockaddr *)&tb, sizeof tb) == 0 ? 0 : 1);
    }
    CHECK(exit_of(k) == 0, "a child connected the same socket to B");
    CHECK(send(s, "x", 1, 0) == 1, "the parent sends with no address");
    char buf[8];
    CHECK(wait_readable(b, LIMIT) && recv(b, buf, sizeof buf, 0) == 1, "it went to B, the peer the socket has now");
    CHECK(!wait_readable(a, 200), "and not to A, the peer this process remembers");
    struct sockaddr_in got;
    socklen_t gl = sizeof got;
    CHECK(getpeername(s, (struct sockaddr *)&got, &gl) == 0 && got.sin_port == pb, "getpeername says B");
    /* and the other way round: the parent connects again, the child's send follows */
    CHECK(connect(s, (struct sockaddr *)&to, sizeof to) == 0, "the parent connects it to A again");
    k = fork();
    if (k == 0) _exit(send(s, "y", 1, 0) == 1 ? 0 : 1);
    CHECK(exit_of(k) == 0, "a child sends with no address");
    CHECK(wait_readable(a, LIMIT) && recv(a, buf, sizeof buf, 0) == 1, "it went to A");
    close(a);
    close(b);
    close(s);
}

/* ---------------------------------------------------------------------------------------------------- cost, shutrd, udpexec */

/* the system calls of `n` receives of `len` (at most 4) bytes that find them at once, and of `n` sends of one byte */
static unsigned long recv_calls_flags(int c, int peer, int n, int len, int flags);

static unsigned long recv_calls_of(int c, int peer, int n, int len) {
    return recv_calls_flags(c, peer, n, len, 0);
}

static unsigned long recv_calls_flags(int c, int peer, int n, int len, int flags) {
    char b[4];
    unsigned long total = 0;
    for (int i = 0; i < n; i++) {
        if (send(peer, "xxxx", len, 0) != len || !wait_readable(c, LIMIT)) return (unsigned long)-1;
        unsigned long before = os_syscalls();
        if (recv(c, b, len, flags) != len) return (unsigned long)-1;
        total += os_syscalls() - before;
    }
    return total;
}

static unsigned long recv_calls(int c, int peer, int n) {
    return recv_calls_of(c, peer, n, 1);
}

static unsigned long send_calls(int c, int n) {
    unsigned long before = os_syscalls();
    for (int i = 0; i < n; i++)
        if (send(c, "y", 1, MSG_DONTWAIT) != 1) return (unsigned long)-1;
    return os_syscalls() - before;
}

/* a call that finds its data (a receive) or its room (a send) asks for no flag: a socket two processes hold costs the system calls of one only this process holds. The numbers
 * are not printed (the host makes none the OS counts): the checks compare the two */
static void cost_test(void) {
    int c, s;
    CHECK(pair_of_tcp(&c, &s, NULL) == 0, "a connection over the loopback");
    unsigned long own_recv = recv_calls(c, s, 20), own_send = send_calls(c, 20);
    /* a receive of more than one byte that finds them waits for its count first (D32): the same cost, shared or not, on a stream of the stack and on an AF_UNIX one */
    unsigned long own_recv4 = recv_calls_of(c, s, 20, 4);
    int sv[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0, "a pair of AF_UNIX streams");
    unsigned long own_nb1 = recv_calls_flags(sv[0], sv[1], 20, 1, MSG_DONTWAIT), own_nb4 = recv_calls_flags(sv[0], sv[1], 20, 4, MSG_DONTWAIT);
    unsigned long own_tnb1 = recv_calls_flags(c, s, 20, 1, MSG_DONTWAIT), own_tnb4 = recv_calls_flags(c, s, 20, 4, MSG_DONTWAIT);
    unsigned long own_unix1 = recv_calls_of(sv[0], sv[1], 20, 1), own_unix4 = recv_calls_of(sv[0], sv[1], 20, 4);
    int gate[2];
    CHECK(pipe(gate) == 0, "a pipe to hold a child");
    pid_t k = fork();
    if (k == 0) {
        char b;
        close(gate[1]);
        read(gate[0], &b, 1);
        _exit(0);
    }
    unsigned long shared_recv = recv_calls(c, s, 20), shared_send = send_calls(c, 20);
    unsigned long shared_recv4 = recv_calls_of(c, s, 20, 4);
    unsigned long shared_unix1 = recv_calls_of(sv[0], sv[1], 20, 1), shared_unix4 = recv_calls_of(sv[0], sv[1], 20, 4);
    CHECK(own_recv != (unsigned long)-1 && shared_recv != (unsigned long)-1, "receives that find their byte");
    CHECK(shared_recv <= own_recv, "a receive on a socket another process holds makes no more system calls than on one only this process holds");
    CHECK(own_recv4 != (unsigned long)-1 && shared_recv4 != (unsigned long)-1, "receives of 4 bytes that find them");
    CHECK(shared_recv4 <= own_recv4, "a receive of 4 bytes on a socket another process holds makes no more system calls than on one only this process holds");
    CHECK(own_unix1 != (unsigned long)-1 && shared_unix1 != (unsigned long)-1 && own_unix4 != (unsigned long)-1 && shared_unix4 != (unsigned long)-1, "AF_UNIX receives that find their bytes");
    CHECK(shared_unix1 <= own_unix1 && shared_unix4 <= own_unix4, "an AF_UNIX receive on a stream another process holds makes no more system calls than on one only this process holds");
    CHECK(own_unix4 <= own_unix1 + 20 && own_recv4 <= own_recv + 20, "a receive of 4 bytes that finds them costs at most one more system call than one of 1 byte (the probe of its count)");
    CHECK(own_nb4 <= own_nb1 && own_tnb4 <= own_tnb1, "a MSG_DONTWAIT receive of 4 bytes that finds them costs what one of 1 byte does (AF_UNIX and TCP): it asks nothing of the kernel before it reads");
    CHECK(own_send != (unsigned long)-1 && shared_send != (unsigned long)-1, "sends that find room");
    CHECK(shared_send <= own_send, "a send on a socket another process holds makes no more system calls");
    /* a datagram socket: connected, then shared: its address-less sends are one system call each, as before */
    unsigned short pa;
    int a = bound(SOCK_DGRAM, &pa);
    int u = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in to = loop(pa);
    CHECK(a >= 0 && connect(u, (struct sockaddr *)&to, sizeof to) == 0, "a connected datagram socket");
    unsigned long own_udp = send_calls(u, 20);
    pid_t k2 = fork();
    if (k2 == 0) {
        char b;
        close(gate[1]);
        read(gate[0], &b, 1);
        _exit(0);
    }
    unsigned long shared_udp = send_calls(u, 20);
    CHECK(own_udp != (unsigned long)-1 && shared_udp != (unsigned long)-1, "address-less sends");
    CHECK(shared_udp <= own_udp, "an address-less send on a socket another process holds asks the stack no question");
    close(gate[1]);
    CHECK(exit_of(k) == 0 && exit_of(k2) == 0, "the children ended");
    close(c);
    close(s);
    close(a);
    close(u);
    close(sv[0]);
    close(sv[1]);
}

/* `shutdown(SHUT_RD)` by another process that holds the socket ends this process's blocked receive with the end of the stream, with no byte read */
static void shutrd_test(void) {
    int c, s;
    CHECK(pair_of_tcp(&c, &s, NULL) == 0, "a connection over the loopback");
    int up[2];
    CHECK(pipe(up) == 0, "a pipe to say the parent is about to block");
    pid_t k = fork();
    if (k == 0) {
        char b;
        if (read(up[0], &b, 1) != 1) _exit(2);
        nap(300);
        _exit(shutdown(s, SHUT_RD) == 0 ? 0 : 1);
    }
    char b[4];
    CHECK(write(up[1], "g", 1) == 1, "the child is told to go");
    ssize_t n = recv(s, b, sizeof b, 0);
    CHECK(n == 0, "a receive blocked in this process ends with 0 when a child shuts the read half");
    CHECK(exit_of(k) == 0, "the child's shutdown succeeded");
    CHECK(recv(s, b, sizeof b, 0) == 0, "and the next receive finds the end at once");
    CHECK(recv(s, b, sizeof b, MSG_DONTWAIT) == 0, "and so does one that must not wait, not EAGAIN");
    close(c);
    close(s);
}

static int udpsend_child(int fd) {
    return send(fd, "z", 1, 0) == 1 ? 0 : 1;
}

/* a connected datagram socket a started program holds sends with no address to the peer it was connected to */
static void udpexec_test(void) {
    unsigned short pa;
    int a = bound(SOCK_DGRAM, &pa);
    int u = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in to = loop(pa);
    CHECK(a >= 0 && connect(u, (struct sockaddr *)&to, sizeof to) == 0, "a datagram socket connected to A");
    char arg[16];
    snprintf(arg, sizeof arg, "%d", u);
    pid_t k;
    CHECK(spawn_self(&k, "udpsend", arg, NULL) == 0, "a program started with the socket");
    char buf[4];
    CHECK(wait_readable(a, LIMIT) && recv(a, buf, sizeof buf, 0) == 1 && buf[0] == 'z', "its address-less send reached the peer");
    CHECK(exit_of(k) == 0, "and ended with success");
    close(a);
    close(u);
}

/* ---------------------------------------------------------------------------------------------------- dispatch */

static int child_main(int argc, char **argv) {
    const char *mode = argc > 3 ? argv[3] : "";
    if (strcmp(mode, "serve") == 0) return serve_child(atoi(argc > 4 ? argv[4] : "3"));
    if (strcmp(mode, "inetd") == 0) return inetd_child();
    if (strcmp(mode, "udpsend") == 0) return udpsend_child(atoi(argc > 4 ? argv[4] : "3"));
    return 99;
}

int prefork_test(int argc, char **argv) {
    self_path = argv[0];
    signal(SIGPIPE, SIG_IGN);
    if (argc > 2 && strcmp(argv[2], "child") == 0) return child_main(argc, argv);
    const char *mode = argc > 2 ? argv[2] : "";
    if (strcmp(mode, "finish") == 0) finish_test();
    else if (strcmp(mode, "leave") == 0) leave_test();
    else if (strcmp(mode, "serve") == 0) serve_test();
    else if (strcmp(mode, "inetd") == 0) inetd_test();
    else if (strcmp(mode, "echo") == 0) echo_test();
    else if (strcmp(mode, "udp") == 0) udp_test();
    else if (strcmp(mode, "udppeer") == 0) udppeer_test();
    else if (strcmp(mode, "cost") == 0) cost_test();
    else if (strcmp(mode, "shutrd") == 0) shutrd_test();
    else if (strcmp(mode, "udpexec") == 0) udpexec_test();
    else {
        printf("FAIL: no such mode\n");
        return 2;
    }
    printf(failures ? "FAILED\n" : "done\n");
    return failures ? 1 : 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "prefork") == 0) return prefork_test(argc, argv); /* (a program this one started) */
    char *a[8] = {argv[0], "prefork", NULL};
    int n = 2;
    for (int i = 1; i < argc && n < 7; i++) a[n++] = argv[i];
    a[n] = NULL;
    return prefork_test(n, a);
}
#endif
