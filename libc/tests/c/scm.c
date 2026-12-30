/* SKT8: `SCM_RIGHTS` over AF_UNIX. A file, a pipe, a socket, a memfd and a listener passed over a stream and used by the receiver; 253 descriptors in one message and 254 refused; the
 * bytes before the rights read short (a buffer that ends where the rights begin), the rights arriving with the byte they were sent with, `MSG_PEEK` leaving them pending, `FIONREAD`
 * and `poll` counting the message, `MSG_CMSG_CLOEXEC`, a control buffer too small (`MSG_CTRUNC`), datagrams and sequenced packets, a receive that does not ask for the rights (they are
 * closed), and rights never received (closed with the socket). The same program is built for a Linux host (STANDALONE, `scripts/posix_tests.py --scm-c`) and for the OS (`ctest scm run
 * [DIR]`): both print the lines of `scm.expected`. The checks that only the OS makes (what differs from Linux: an epoll set is refused, rights with no byte) are under `#ifndef STANDALONE` and print nothing unless they fail. `scm.expected` was written from the program and the man pages and is held to
 * a Linux host by the epic gate's `--wait-self-test`. */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/eventfd.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>
#ifndef STANDALONE
#include <sys/epoll.h>
#include <sys/mman.h>
#else
#ifdef __linux__
#include <sys/syscall.h>
#endif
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

/* (a bound on a wait for a peer that may have died: the test's own, so that a failure is a failed check and not a stall) */
static int ready(int fd) {
    struct pollfd p = {fd, POLLIN, 0};
    return poll(&p, 1, 20000) == 1;
}

/* Send `len` bytes of `data` with the `n` descriptors of `fds` (none: no control message) in one `sendmsg`. */
static ssize_t send_fds(int s, const int *fds, int n, const void *data, size_t len, int flags) {
    struct iovec iov = {(void *)data, len};
    char ctl[CMSG_SPACE(sizeof(int) * 256)];
    struct msghdr m;
    memset(&m, 0, sizeof m);
    m.msg_iov = &iov;
    m.msg_iovlen = 1;
    if (n > 0) {
        memset(ctl, 0, sizeof ctl);
        m.msg_control = ctl;
        m.msg_controllen = CMSG_SPACE(sizeof(int) * (size_t)n);
        struct cmsghdr *c = CMSG_FIRSTHDR(&m);
        c->cmsg_level = SOL_SOCKET;
        c->cmsg_type = SCM_RIGHTS;
        c->cmsg_len = CMSG_LEN(sizeof(int) * (size_t)n);
        memcpy(CMSG_DATA(c), fds, sizeof(int) * (size_t)n);
    }
    return sendmsg(s, &m, flags);
}

/* What a `recvmsg` gave: the count of bytes (or -1), the descriptors, and the flags. */
struct got {
    ssize_t n;
    int nfds;
    int fds[256];
    int flags;
};

/* Receive up to `len` bytes into `buf`, with a control buffer of `ctllen` bytes (0: none given). */
static void recv_fds(int s, void *buf, size_t len, size_t ctllen, int flags, struct got *g) {
    struct iovec iov = {buf, len};
    char ctl[CMSG_SPACE(sizeof(int) * 256)];
    struct msghdr m;
    memset(&m, 0, sizeof m);
    memset(g, 0, sizeof *g);
    m.msg_iov = &iov;
    m.msg_iovlen = 1;
    if (ctllen > sizeof ctl) ctllen = sizeof ctl;
    if (ctllen) {
        m.msg_control = ctl;
        m.msg_controllen = ctllen;
    }
    g->n = recvmsg(s, &m, flags);
    g->flags = m.msg_flags;
    if (g->n < 0) return;
    for (struct cmsghdr *c = ctllen ? CMSG_FIRSTHDR(&m) : NULL; c; c = CMSG_NXTHDR(&m, c)) {
        if (c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_RIGHTS) {
            int k = (int)((c->cmsg_len - CMSG_LEN(0)) / sizeof(int));
            memcpy(g->fds + g->nfds, CMSG_DATA(c), sizeof(int) * (size_t)k);
            g->nfds += k;
        }
    }
}

static int pair(int type, int sv[2]) { return socketpair(AF_UNIX, type, 0, sv); }

static void close_all(struct got *g) {
    for (int i = 0; i < g->nfds; i++) close(g->fds[i]);
    g->nfds = 0;
}

/* What `fd` reads, as at most `n` bytes in `out` (NUL-ended): the count. */
static int slurp(int fd, char *out, int n) {
    int got = 0;
    while (got < n - 1) {
        ssize_t r = read(fd, out + got, (size_t)(n - 1 - got));
        if (r <= 0) break;
        got += (int)r;
    }
    out[got] = 0;
    return got;
}

static int is_cloexec(int fd) { return (fcntl(fd, F_GETFD) & FD_CLOEXEC) != 0; }

/* ---- a file, a pipe, a socket, a memfd and a listener ---- */

static void kinds(void) {
    int sv[2];
    struct got g;
    char buf[64], path[160];
    CHECK(pair(SOCK_STREAM, sv) == 0, "a stream pair to pass descriptors over");

    /* a file: the same description, so the offset is shared */
    snprintf(path, sizeof path, "%s/scm_file.txt", dir);
    int f = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    CHECK(f >= 0 && write(f, "hello", 5) == 5, "a file with five bytes");
    CHECK(send_fds(sv[0], &f, 1, "F", 1, 0) == 1, "a file is sent with a byte");
    CHECK(ready(sv[1]), "the byte is there");
    recv_fds(sv[1], buf, sizeof buf, CMSG_SPACE(sizeof(int)), 0, &g);
    CHECK(g.n == 1 && buf[0] == 'F' && g.nfds == 1, "the byte arrives with one descriptor");
    CHECK(g.nfds == 1 && g.fds[0] != f && !(g.flags & MSG_CTRUNC), "a new number, nothing cut");
    CHECK(g.nfds == 1 && !is_cloexec(g.fds[0]), "the received descriptor is not close-on-exec");
    if (g.nfds == 1) {
        int c = g.fds[0];
        struct stat st;
        CHECK(fstat(c, &st) == 0 && S_ISREG(st.st_mode) && st.st_size == 5, "it is the regular file of five bytes");
        CHECK(pread(c, buf, 5, 0) == 5 && memcmp(buf, "hello", 5) == 0, "its bytes are the file's");
        CHECK(write(c, "!", 1) == 1, "the receiver writes through it");
        CHECK(pread(f, buf, 6, 0) == 6 && memcmp(buf, "hello!", 6) == 0, "the sender reads what the receiver wrote");
        close(c);
    }
    close(f);
    unlink(path);

    /* a pipe's read end: bytes written to its write end are read through the received one */
    int p[2];
    CHECK(pipe(p) == 0, "a pipe");
    CHECK(send_fds(sv[0], &p[0], 1, "P", 1, 0) == 1, "the read end is sent");
    close(p[0]);
    CHECK(ready(sv[1]), "the byte is there (pipe)");
    recv_fds(sv[1], buf, sizeof buf, CMSG_SPACE(sizeof(int)), 0, &g);
    CHECK(g.n == 1 && g.nfds == 1, "the pipe's end arrives");
    if (g.nfds == 1) {
        CHECK(write(p[1], "through", 7) == 7, "a write to the pipe");
        close(p[1]);
        CHECK(slurp(g.fds[0], buf, sizeof buf) == 7 && strcmp(buf, "through") == 0, "it is read through the received end");
        close(g.fds[0]);
    }

    /* a socket: one end of another pair, and its peer talks to it */
    int q[2];
    CHECK(pair(SOCK_STREAM, q) == 0, "another stream pair");
    CHECK(send_fds(sv[0], &q[0], 1, "S", 1, 0) == 1, "one end is sent");
    close(q[0]);
    CHECK(ready(sv[1]), "the byte is there (socket)");
    recv_fds(sv[1], buf, sizeof buf, CMSG_SPACE(sizeof(int)), 0, &g);
    CHECK(g.n == 1 && g.nfds == 1, "the socket arrives");
    if (g.nfds == 1) {
        CHECK(write(q[1], "ping", 4) == 4, "its peer writes to it");
        CHECK(ready(g.fds[0]) && read(g.fds[0], buf, sizeof buf) == 4 && memcmp(buf, "ping", 4) == 0, "the received end reads it");
        CHECK(write(g.fds[0], "pong", 4) == 4 && ready(q[1]) && read(q[1], buf, sizeof buf) == 4 && memcmp(buf, "pong", 4) == 0,
              "and answers it");
        close(g.fds[0]);
    }
    close(q[1]);

    /* a listener: the receiver accepts a connection made to the name it was bound to */
    int l = socket(AF_UNIX, SOCK_STREAM, 0);
    struct sockaddr_un a;
    memset(&a, 0, sizeof a);
    a.sun_family = AF_UNIX;
    snprintf(a.sun_path, sizeof a.sun_path, "%s/scm_l.sock", dir);
    unlink(a.sun_path);
    CHECK(bind(l, (struct sockaddr *)&a, sizeof a) == 0 && listen(l, 2) == 0, "a listener bound to a path");
    CHECK(send_fds(sv[0], &l, 1, "L", 1, 0) == 1, "the listener is sent");
    close(l);
    CHECK(ready(sv[1]), "the byte is there (listener)");
    recv_fds(sv[1], buf, sizeof buf, CMSG_SPACE(sizeof(int)), 0, &g);
    CHECK(g.n == 1 && g.nfds == 1, "the listener arrives");
    if (g.nfds == 1) {
        int cl = socket(AF_UNIX, SOCK_STREAM, 0);
        CHECK(connect(cl, (struct sockaddr *)&a, sizeof a) == 0, "a client connects to its name");
        CHECK(ready(g.fds[0]), "the received listener is readable");
        int srv = accept(g.fds[0], NULL, NULL);
        CHECK(srv >= 0, "the receiver accepts");
        if (srv >= 0) {
            CHECK(write(cl, "hi", 2) == 2 && ready(srv) && read(srv, buf, sizeof buf) == 2, "and serves it");
            close(srv);
        }
        close(cl);
        close(g.fds[0]);
    }
    unlink(a.sun_path);

#if defined(__linux__) || !defined(STANDALONE)
    /* a memfd: its contents and its size are shared */
#ifdef STANDALONE
    int m = (int)syscall(SYS_memfd_create, "scm", 0);
#else
    int m = memfd_create("scm", 0);
#endif
    CHECK(m >= 0 && write(m, "memory", 6) == 6, "a memfd with six bytes");
    CHECK(send_fds(sv[0], &m, 1, "M", 1, 0) == 1, "the memfd is sent");
    close(m);
    CHECK(ready(sv[1]), "the byte is there (memfd)");
    recv_fds(sv[1], buf, sizeof buf, CMSG_SPACE(sizeof(int)), 0, &g);
    CHECK(g.n == 1 && g.nfds == 1, "the memfd arrives");
    if (g.nfds == 1) {
        struct stat st;
        CHECK(fstat(g.fds[0], &st) == 0 && st.st_size == 6, "its size is six");
        lseek(g.fds[0], 0, SEEK_SET);
        CHECK(slurp(g.fds[0], buf, sizeof buf) == 6 && strcmp(buf, "memory") == 0, "and its contents are the sender's");
        close(g.fds[0]);
    }
#endif
    close(sv[0]);
    close(sv[1]);
}

/* ---- 253 at once, and one more ---- */

static void many(void) {
    int sv[2], fds[256], pr[130][2], n = 0;
    struct got g;
    char buf[8];
    CHECK(pair(SOCK_STREAM, sv) == 0, "a stream pair for many descriptors");
    for (int i = 0; i < 127; i++) {
        if (pipe(pr[i]) != 0) break;
        fds[n++] = pr[i][0];
        if (i < 126) fds[n++] = pr[i][1];
    }
    CHECK(n == 253, "253 descriptors of 253 different open descriptions");
    close(pr[126][1]);
    CHECK(send_fds(sv[0], fds, 253, "x", 1, 0) == 1, "all 253 are sent in one message");
    CHECK(send_fds(sv[0], fds, 253, "y", 1, 0) == 1, "and again, a second set");
    int too[254];
    for (int i = 0; i < 254; i++) too[i] = fds[0];
    /* (254 does not fit the control buffer of the helper: the call is made by hand) */
    {
        struct iovec iov = {"z", 1};
        char ctl[CMSG_SPACE(sizeof(int) * 254)];
        struct msghdr m;
        memset(&m, 0, sizeof m);
        m.msg_iov = &iov;
        m.msg_iovlen = 1;
        m.msg_control = ctl;
        m.msg_controllen = CMSG_SPACE(sizeof(int) * 254);
        struct cmsghdr *c = CMSG_FIRSTHDR(&m);
        c->cmsg_level = SOL_SOCKET;
        c->cmsg_type = SCM_RIGHTS;
        c->cmsg_len = CMSG_LEN(sizeof(int) * 254);
        memcpy(CMSG_DATA(c), too, sizeof too);
        CHECK(sendmsg(sv[0], &m, 0) < 0 && errno == EINVAL, "254 is EINVAL");
    }
    for (int i = 0; i < n; i++) close(fds[i]);
    CHECK(ready(sv[1]), "the first set is there");
    recv_fds(sv[1], buf, 1, CMSG_SPACE(sizeof(int) * 253), 0, &g);
    CHECK(g.n == 1 && g.nfds == 253 && !(g.flags & MSG_CTRUNC), "all 253 arrive, none cut");
    if (g.nfds == 253) {
        int used = 0;
        for (int i = 0; i < 126; i++) {
            char b[8];
            int r = g.fds[2 * i], w = g.fds[2 * i + 1];
            if (write(w, "k", 1) == 1 && read(r, b, 1) == 1 && b[0] == 'k') used++;
        }
        CHECK(used == 126, "each pair of received ends is a working pipe");
    }
    close_all(&g);
    recv_fds(sv[1], buf, 1, CMSG_SPACE(sizeof(int) * 253), 0, &g);
    CHECK(g.n == 1 && g.nfds == 253, "the second set arrives too");
    close_all(&g);
    close(sv[0]);
    close(sv[1]);
}

/* ---- many sets of rights queued at once ---- */

/* 65 one-byte messages, each with a descriptor, to a nonblocking socket, all received in order with their own bytes. Linux queues the 65 at once. This system holds 64 sets of rights for each end
 * and answers the next send `EAGAIN` (nothing sent, the descriptor still the sender's) until one is received, so the program sends on and receives when it is told to: the transcript is the same. */
static void many_sets(void) {
    int sv[2], p[2];
    struct got g;
    char buf[8];
    CHECK(pair(SOCK_STREAM, sv) == 0 && pipe(p) == 0, "a stream pair and a pipe for many sets of rights");
    fcntl(sv[0], F_SETFL, fcntl(sv[0], F_GETFL) | O_NONBLOCK);
    int sent = 0, got = 0, bad = 0;
    while (got < 65 && !bad) {
        if (sent < 65) {
            char c = (char)('A' + sent % 26);
            ssize_t r = send_fds(sv[0], &p[0], 1, &c, 1, 0);
            if (r == 1) {
                sent++;
                continue;
            }
            if (!(r < 0 && errno == EAGAIN)) {
                bad = 1;
                break;
            }
        }
        recv_fds(sv[1], buf, 1, CMSG_SPACE(sizeof(int)), MSG_DONTWAIT, &g);
        if (g.n != 1 || g.nfds != 1 || buf[0] != (char)('A' + got % 26)) {
            bad = 1;
            break;
        }
        got++;
        close_all(&g);
    }
    CHECK(!bad && sent == 65 && got == 65, "65 one-byte messages each with a descriptor are all received, each with its own byte");
    close(p[0]);
    close(p[1]);
    close(sv[0]);
    close(sv[1]);
}

/* ---- a peek of many descriptors ---- */

/* 130 eventfds sent in one message and peeked: Linux's peek gives all of them (the same open descriptions, so a write through a peeked one is read through the original), and the receive
 * after it gives them again. (Here an eventfd is two handles, so the 130 are more than one message of the descriptor bundle: the peek sees every message.) */
static void peek_many(void) {
    enum { N = 130 };
    int sv[2], efd[N];
    struct got g;
    char buf[4];
    CHECK(pair(SOCK_STREAM, sv) == 0, "a stream pair for a peek of many descriptors");
    int made = 0;
    for (int i = 0; i < N; i++) {
        efd[i] = eventfd(0, 0);
        made += efd[i] >= 0;
    }
    CHECK(made == N, "130 eventfds");
    CHECK(send_fds(sv[0], efd, N, "m", 1, 0) == 1, "sent in one message");
    CHECK(ready(sv[1]), "the byte is there");
    recv_fds(sv[1], buf, sizeof buf, CMSG_SPACE(sizeof(int) * N), MSG_PEEK, &g);
    CHECK(g.n == 1 && g.nfds == N && !(g.flags & MSG_CTRUNC), "a peek gives all 130, none cut");
    int same = 1;
    for (int i = 0; i < g.nfds && i < N; i++) {
        uint64_t v = (uint64_t)i + 1, back = 0;
        if (write(g.fds[i], &v, 8) != 8 || read(efd[i], &back, 8) != 8 || back != v) same = 0;
    }
    CHECK(same, "each peeked descriptor is the same open file as the one sent");
    close_all(&g);
    recv_fds(sv[1], buf, sizeof buf, CMSG_SPACE(sizeof(int) * N), 0, &g);
    CHECK(g.n == 1 && g.nfds == N && !(g.flags & MSG_CTRUNC), "the receive after it gives all 130 again");
    close_all(&g);
    for (int i = 0; i < N; i++) close(efd[i]);
    close(sv[0]);
    close(sv[1]);
}

/* ---- rights with more bytes than one kernel write takes ---- */

/* A send of 70,000 bytes with a descriptor, to a reader that reads it all (a child: the send blocks until the bytes have room): the call sends every byte, and the descriptor arrives once, in the
 * first read that has bytes. (Here a send over 64 KiB is more than one kernel write: the rights ride in the first.) */
static void big_with_rights(void) {
    enum { N = 70000 };
    int sv[2], p[2];
    CHECK(pair(SOCK_STREAM, sv) == 0 && pipe(p) == 0, "a pair and a pipe for a big send with a descriptor");
    pid_t pid = fork();
    if (pid == 0) {
        close(sv[0]);
        static char buf[N];
        size_t total = 0;
        int fds = 0, first = -1;
        while (total < N) {
            struct got g;
            recv_fds(sv[1], buf, N - total, CMSG_SPACE(sizeof(int)), 0, &g);
            if (g.n <= 0) _exit(10);
            if (first < 0) first = g.nfds;
            fds += g.nfds;
            total += (size_t)g.n;
            close_all(&g);
        }
        _exit(total == N && fds == 1 && first == 1 ? 0 : 11);
    }
    close(sv[1]);
    static char data[N];
    memset(data, 'z', N);
    ssize_t r = send_fds(sv[0], &p[0], 1, data, N, 0);
    CHECK(r == N, "the whole send is one call's answer");
    int st = 0;
    CHECK(waitpid(pid, &st, 0) == pid && WIFEXITED(st) && WEXITSTATUS(st) == 0, "the reader had every byte and the descriptor once, with the first bytes");
    close(p[0]);
    close(p[1]);
    close(sv[0]);
}

/* ---- where the rights are in the stream ---- */

static void placement(void) {
    int sv[2], p[2];
    struct got g;
    char buf[64];
    CHECK(pair(SOCK_STREAM, sv) == 0, "a stream pair for the placement of rights");
    CHECK(pipe(p) == 0, "a pipe to send");
    CHECK(write(sv[0], "ab", 2) == 2, "two plain bytes");
    CHECK(send_fds(sv[0], &p[1], 1, "c", 1, 0) == 1, "a byte with a descriptor");
    CHECK(write(sv[0], "de", 2) == 2, "two plain bytes more");
    CHECK(ready(sv[1]), "bytes are there");
    int avail = -1;
    CHECK(ioctl(sv[1], FIONREAD, &avail) == 0 && avail == 5, "FIONREAD counts all five bytes");
    recv_fds(sv[1], buf, 2, CMSG_SPACE(sizeof(int)), 0, &g);
    CHECK(g.n == 2 && memcmp(buf, "ab", 2) == 0 && g.nfds == 0, "a buffer that ends where the rights begin reads the bytes before them, with no rights");
    recv_fds(sv[1], buf, 1, CMSG_SPACE(sizeof(int)), MSG_PEEK, &g);
    CHECK(g.n == 1 && buf[0] == 'c' && g.nfds == 1, "a peek of the byte with the rights sees the byte and a descriptor");
    CHECK(g.nfds == 1 && write(g.fds[0], "w", 1) == 1, "the peeked descriptor is the pipe's write end");
    close_all(&g);
    recv_fds(sv[1], buf, 1, CMSG_SPACE(sizeof(int)), 0, &g);
    CHECK(g.n == 1 && buf[0] == 'c' && g.nfds == 1, "the rights are still pending after the peek: the byte arrives with them");
    CHECK(g.nfds == 1 && write(g.fds[0], "w", 1) == 1, "the descriptor is the pipe's write end");
    close_all(&g);
    recv_fds(sv[1], buf, sizeof buf, CMSG_SPACE(sizeof(int)), 0, &g);
    CHECK(g.n == 2 && memcmp(buf, "de", 2) == 0 && g.nfds == 0, "the bytes after the rights come after them, with none");
    CHECK(read(p[0], buf, 1) == 1 && buf[0] == 'w', "the byte was written through the received end");
    close(p[0]);
    close(p[1]);

    /* a buffer that spans them: Linux's read takes the bytes before the rights and goes on to the message that has them, and ends there (it never glues the next message to a message that
     * carried descriptors): "12" and "3" with the descriptor in one call, then "45" with none */
    CHECK(pipe(p) == 0, "another pipe");
    CHECK(write(sv[0], "12", 2) == 2 && send_fds(sv[0], &p[1], 1, "3", 1, 0) == 1 && write(sv[0], "45", 2) == 2, "bytes, a byte with a descriptor, bytes");
    CHECK(ready(sv[1]), "the bytes are there");
    recv_fds(sv[1], buf, sizeof buf, CMSG_SPACE(sizeof(int)), 0, &g);
    CHECK(g.n == 3 && memcmp(buf, "123", 3) == 0 && g.nfds == 1, "one call has the bytes before the rights and the byte with them, and the rights");
    close_all(&g);
    recv_fds(sv[1], buf, sizeof buf, CMSG_SPACE(sizeof(int)), 0, &g);
    CHECK(g.n == 2 && memcmp(buf, "45", 2) == 0 && g.nfds == 0, "the bytes after them come in the next call, with none");
    close(p[0]);
    close(p[1]);

    /* more bytes with the rights than a buffer holds: the rights come with the first of them, and the rest follow */
    CHECK(pipe(p) == 0, "a third pipe");
    CHECK(send_fds(sv[0], &p[1], 1, "wxyz", 4, 0) == 4, "four bytes with a descriptor");
    recv_fds(sv[1], buf, 2, CMSG_SPACE(sizeof(int)), 0, &g);
    CHECK(g.n == 2 && memcmp(buf, "wx", 2) == 0 && g.nfds == 1, "a buffer of two reads the first two with the rights");
    close_all(&g);
    recv_fds(sv[1], buf, sizeof buf, CMSG_SPACE(sizeof(int)), 0, &g);
    CHECK(g.n == 2 && memcmp(buf, "yz", 2) == 0 && g.nfds == 0, "the rest follows with none");
    close(p[0]);
    close(p[1]);

    /* MSG_WAITALL ends at a read that delivered rights (Linux breaks after a message that carried them): "ab" + "c" with a descriptor + "de" asked for 5 gives "abc" and the descriptor */
    CHECK(pipe(p) == 0, "a pipe for a waiting receive");
    CHECK(write(sv[0], "ab", 2) == 2 && send_fds(sv[0], &p[1], 1, "c", 1, 0) == 1 && write(sv[0], "de", 2) == 2, "bytes, a byte with a descriptor, bytes");
    recv_fds(sv[1], buf, 5, CMSG_SPACE(sizeof(int)), MSG_WAITALL, &g);
    CHECK(g.n == 3 && memcmp(buf, "abc", 3) == 0 && g.nfds == 1, "a receive that waits for all ends at the call that delivered rights");
    close_all(&g);
    recv_fds(sv[1], buf, 2, 0, MSG_WAITALL, &g);
    CHECK(g.n == 2 && memcmp(buf, "de", 2) == 0, "and the rest follows");
    close(p[0]);
    close(p[1]);

    /* close-on-exec on request, and a control buffer too small */
    CHECK(pipe(p) == 0, "a fourth pipe");
    CHECK(send_fds(sv[0], p, 2, "q", 1, 0) == 1, "two descriptors with a byte");
    recv_fds(sv[1], buf, 1, CMSG_LEN(sizeof(int)), 0, &g);
    CHECK(g.n == 1 && g.nfds == 1 && (g.flags & MSG_CTRUNC), "room for one of two: one arrives and the call says the control was cut");
    close_all(&g);
    CHECK(send_fds(sv[0], p, 1, "r", 1, 0) == 1, "a descriptor with a byte");
    recv_fds(sv[1], buf, 1, 0, 0, &g);
    CHECK(g.n == 1 && g.nfds == 0 && (g.flags & MSG_CTRUNC), "no control buffer: the call says it was cut");
    CHECK(send_fds(sv[0], p, 1, "s", 1, 0) == 1, "another with a byte");
    recv_fds(sv[1], buf, 1, CMSG_LEN(0), 0, &g);
    CHECK(g.n == 1 && g.nfds == 0 && (g.flags & MSG_CTRUNC), "a control buffer with no room for a descriptor: cut");
#if defined(__linux__) || !defined(STANDALONE)
    CHECK(send_fds(sv[0], p, 1, "t", 1, 0) == 1, "and one for close-on-exec");
    recv_fds(sv[1], buf, 1, CMSG_SPACE(sizeof(int)), MSG_CMSG_CLOEXEC, &g);
    CHECK(g.n == 1 && g.nfds == 1 && is_cloexec(g.fds[0]), "MSG_CMSG_CLOEXEC sets the bit on the received descriptor");
    close_all(&g);
#endif
    close(p[0]);
    close(p[1]);
    close(sv[0]);
    close(sv[1]);
}

/* ---- rights nobody asked for are closed ---- */

static void unwanted(void) {
    int sv[2], p[2], dg[2];
    char buf[16];
    CHECK(pair(SOCK_STREAM, sv) == 0 && pipe(p) == 0, "a stream pair and a pipe");
    CHECK(send_fds(sv[0], &p[1], 1, "u", 1, 0) == 1, "the write end is sent");
    close(p[1]);
    CHECK(ready(sv[1]) && read(sv[1], buf, sizeof buf) == 1, "a plain read takes the byte");
    CHECK(ready(p[0]) && read(p[0], buf, sizeof buf) == 0, "and the rights it did not ask for were closed: the pipe has no writer");
    close(p[0]);

    /* never received: closed with the socket */
    CHECK(pipe(p) == 0, "a pipe again");
    CHECK(send_fds(sv[0], &p[1], 1, "v", 1, 0) == 1, "the write end is sent, and never received");
    close(p[1]);
    CHECK(fcntl(p[0], F_GETFD) >= 0, "the pipe's read end is still open");
    close(sv[1]);
    CHECK(ready(p[0]) && read(p[0], buf, sizeof buf) == 0, "the receiver's close closed the rights queued for it");
    close(p[0]);
    close(sv[0]);

    /* a datagram and a sequenced packet carry them as well, in the message */
    int types[2] = {SOCK_DGRAM, SOCK_SEQPACKET};
    const char *names[2] = {"a datagram", "a sequenced packet"};
    for (int i = 0; i < 2; i++) {
        struct got g;
        char what[96];
        CHECK(pair(types[i], dg) == 0 && pipe(p) == 0, i ? "a sequenced-packet pair and a pipe" : "a datagram pair and a pipe");
        CHECK(send_fds(dg[0], &p[0], 1, "d", 1, 0) == 1, i ? "a sequenced packet carries a descriptor" : "a datagram carries a descriptor");
        recv_fds(dg[1], buf, sizeof buf, CMSG_SPACE(sizeof(int)), 0, &g);
        CHECK(g.n == 1 && g.nfds == 1, i ? "it arrives with the packet" : "it arrives with the datagram");
        if (g.nfds == 1) {
            CHECK(write(p[1], "m", 1) == 1 && read(g.fds[0], buf, 1) == 1 && buf[0] == 'm', "and works");
            close(g.fds[0]);
        }
        snprintf(what, sizeof what, "%s read with no control buffer closes them", names[i]);
        CHECK(send_fds(dg[0], &p[1], 1, "e", 1, 0) == 1, "another is sent");
        close(p[1]);
        CHECK(ready(dg[1]) && recv(dg[1], buf, sizeof buf, 0) == 1, "and read by `recv`");
        CHECK(ready(p[0]) && read(p[0], buf, sizeof buf) == 0, what);
        close(p[0]);
        close(dg[0]);
        close(dg[1]);
    }
}

/* ---- who is at the other end (SGN7): the same on Linux and on the OS ---- */

#if defined(__linux__) || !defined(STANDALONE)
static int peer_is(int fd, pid_t who) {
    struct ucred u = {-7, 7, 7};
    socklen_t l = sizeof u;
    return getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &u, &l) == 0 && l == sizeof u && u.pid == who && u.uid == getuid() && u.gid == getgid();
}

/* one byte with `SCM_CREDENTIALS` naming `pid` */
static ssize_t send_as(int fd, pid_t pid) {
    struct iovec iov = {"c", 1};
    char ctl[CMSG_SPACE(sizeof(struct ucred))];
    struct msghdr m;
    struct ucred u = {pid, getuid(), getgid()};
    memset(&m, 0, sizeof m);
    memset(ctl, 0, sizeof ctl);
    m.msg_iov = &iov;
    m.msg_iovlen = 1;
    m.msg_control = ctl;
    m.msg_controllen = sizeof ctl;
    struct cmsghdr *c = CMSG_FIRSTHDR(&m);
    c->cmsg_level = SOL_SOCKET;
    c->cmsg_type = SCM_CREDENTIALS;
    c->cmsg_len = CMSG_LEN(sizeof u);
    memcpy(CMSG_DATA(c), &u, sizeof u);
    return sendmsg(fd, &m, 0);
}

/* whether the next message carries the credentials of `who` */
static int came_from(int fd, pid_t who) {
    char b, ctl[CMSG_SPACE(sizeof(struct ucred))];
    struct iovec iov = {&b, 1};
    struct msghdr m;
    struct ucred u;
    memset(&m, 0, sizeof m);
    m.msg_iov = &iov;
    m.msg_iovlen = 1;
    m.msg_control = ctl;
    m.msg_controllen = sizeof ctl;
    if (recvmsg(fd, &m, 0) != 1) return 0;
    struct cmsghdr *c = CMSG_FIRSTHDR(&m);
    if (!c || c->cmsg_level != SOL_SOCKET || c->cmsg_type != SCM_CREDENTIALS) return 0;
    memcpy(&u, CMSG_DATA(c), sizeof u);
    return u.pid == who && u.uid == getuid() && u.gid == getgid();
}

static void credentials(void) {
    int sv[2], one = 1;
    char b;
    for (int type = 0; type < 2; type++) {
        pair(type ? SOCK_DGRAM : SOCK_STREAM, sv);
        CHECKQ(peer_is(sv[0], getpid()) && peer_is(sv[1], getpid()), "a socketpair's peer is the caller");
        CHECKQ(setsockopt(sv[1], SOL_SOCKET, SO_PASSCRED, &one, sizeof one) == 0, "SO_PASSCRED is set");
        CHECKQ(send_as(sv[0], getpid()) == 1 && came_from(sv[1], getpid()), "SCM_CREDENTIALS says who sent");
        CHECKQ(send_as(sv[0], 1) < 0 && errno == EPERM, "another's number is EPERM");
        close(sv[0]);
        close(sv[1]);
    }
    struct sockaddr_un a;
    memset(&a, 0, sizeof a);
    a.sun_family = AF_UNIX;
    snprintf(a.sun_path + 1, sizeof a.sun_path - 1, "skt8-creds-%d", (int)getpid());
    socklen_t al = offsetof(struct sockaddr_un, sun_path) + 1 + strlen(a.sun_path + 1);
    int l = socket(AF_UNIX, SOCK_STREAM, 0), go[2];
    CHECKQ(l >= 0 && bind(l, (struct sockaddr *)&a, al) == 0 && listen(l, 1) == 0 && pipe(go) == 0, "a listener");
    pid_t parent = getpid(), child = fork();
    if (child == 0) {
        int c = socket(AF_UNIX, SOCK_STREAM, 0);
        if (connect(c, (struct sockaddr *)&a, al) != 0 || read(go[0], &b, 1) != 1) _exit(1);
        _exit(peer_is(c, parent) ? 0 : 2);
    }
    int s = accept(l, NULL, NULL), st = -1;
    CHECKQ(s >= 0 && peer_is(s, child), "an accepted socket's peer is the process that connected");
    /* the other way round: the connector's peer is whoever listened, before the accept and after the listener is closed, whoever accepts */
    int c = socket(AF_UNIX, SOCK_STREAM, 0), st2 = -1;
    CHECKQ(c >= 0 && connect(c, (struct sockaddr *)&a, al) == 0 && peer_is(c, parent), "a connector's peer is the listener from connect on");
    pid_t acceptor = fork();
    if (acceptor == 0) _exit(accept(l, NULL, NULL) >= 0 ? 0 : 1);
    CHECKQ(waitpid(acceptor, &st2, 0) == acceptor && st2 == 0 && peer_is(c, parent), "and still is when another process has accepted");
    close(c);
    CHECKQ(write(go[1], "g", 1) == 1 && waitpid(child, &st, 0) == child && st == 0, "the connecting socket's peer is the process that listened");
    close(s);
    close(l);
    close(go[0]);
    close(go[1]);
}
#else
static void credentials(void) {}
#endif

/* ---- what only the OS says ---- */

#ifndef STANDALONE
static void os_only(void) {
    int sv[2], p[2];
    struct got g;
    char buf[16];
    pair(SOCK_STREAM, sv);
    pipe(p);
    /* an epoll set cannot be passed: another process's numbers are not this one's */
    int ep = epoll_create1(0);
    CHECKQ(ep >= 0 && send_fds(sv[0], &ep, 1, "E", 1, 0) < 0 && errno == EINVAL, "an epoll set is EINVAL");
    close(ep);
    /* rights with no byte */
    CHECKQ(send_fds(sv[0], &p[0], 1, "", 0, 0) < 0 && errno == EINVAL, "rights with no byte on a stream are refused");
    /* a descriptor that is not open */
    int bad = 999;
    CHECKQ(send_fds(sv[0], &bad, 1, "B", 1, 0) < 0 && errno == EBADF, "a descriptor that is not open is EBADF");
    /* a full ring of rights records (64 for each end): a nonblocking send with rights is EAGAIN and sends nothing, the descriptor stays the sender's, and a send goes once one was received */
    int fl = fcntl(sv[0], F_GETFL);
    fcntl(sv[0], F_SETFL, fl | O_NONBLOCK);
    int sent = 0, refused = 0;
    for (int i = 0; i < 70; i++) {
        ssize_t r = send_fds(sv[0], &p[0], 1, "r", 1, 0);
        if (r == 1) sent++;
        else if (r < 0 && errno == EAGAIN) {
            refused = 1;
            break;
        } else break;
    }
    CHECKQ(refused && sent == 64, "the ring of rights records holds 64: the next send is EAGAIN");
    CHECKQ(fcntl(p[0], F_GETFD) >= 0, "a refused send leaves the descriptor with the sender");
    int got = 0;
    recv_fds(sv[1], buf, 1, CMSG_SPACE(sizeof(int)), MSG_DONTWAIT, &g);
    got += g.nfds;
    close_all(&g);
    CHECKQ(send_fds(sv[0], &p[0], 1, "r", 1, 0) == 1, "a send goes once a record was received");
    sent++;
    for (;;) {
        recv_fds(sv[1], buf, 1, CMSG_SPACE(sizeof(int)), MSG_DONTWAIT, &g);
        if (g.n <= 0) break;
        got += g.nfds;
        close_all(&g);
    }
    CHECKQ(got == sent, "every set sent was received once, none for the refused send");
    /* a stream receive is one kernel call (OD464: no side channel to look at): a `recvmsg` that asks for rights and finds bytes only is one `socket_readv` (the first call of the process's count
     * starts it; the one before it makes the description's flags event, which the call shares) */
    {
        extern unsigned long long __os_syscall_count(void);
        char c;
        CHECKQ(write(sv[0], "x", 1) == 1, "a byte for the count of calls");
        recv_fds(sv[1], &c, 1, CMSG_SPACE(sizeof(int)), MSG_DONTWAIT, &g);
        CHECKQ(write(sv[0], "y", 1) == 1, "another byte");
        (void)__os_syscall_count();
        unsigned long long before = __os_syscall_count();
        recv_fds(sv[1], &c, 1, CMSG_SPACE(sizeof(int)), MSG_DONTWAIT, &g);
        unsigned long long used = __os_syscall_count() - before;
        CHECKQ(g.n == 1 && c == 'y' && used == 1, "a stream receive of bytes is one system call");
        CHECKQ(send_fds(sv[0], &p[0], 1, "z", 1, 0) == 1, "a byte with a descriptor");
        before = __os_syscall_count();
        recv_fds(sv[1], &c, 1, CMSG_SPACE(sizeof(int)), MSG_DONTWAIT, &g);
        used = __os_syscall_count() - before;
        CHECKQ(g.n == 1 && g.nfds == 1 && used <= 6, "a stream receive with a descriptor is the socket's read and the bundle's reads");
        close_all(&g);
    }
    (void)buf;
    close(p[0]);
    close(p[1]);
    close(sv[0]);
    close(sv[1]);
}
#endif

/* A listener passed to a worker: the parent binds and listens, forks a worker, passes it the listener over a stream and closes its own; a client then connects to the path, and
 * the worker (which got the listener from the message, not from the fork) accepts and serves it. */
static int worker_mode(void) {
    char path[160];
    snprintf(path, sizeof path, "%s/scm-worker-%d", dir, (int)getpid());
    unlink(path);
    int sv[2];
    int l = socket(AF_UNIX, SOCK_STREAM, 0);
    struct sockaddr_un a;
    memset(&a, 0, sizeof a);
    a.sun_family = AF_UNIX;
    strcpy(a.sun_path, path);
    CHECK(pair(SOCK_STREAM, sv) == 0 && l >= 0 && bind(l, (struct sockaddr *)&a, sizeof a) == 0 && listen(l, 4) == 0, "a listener and a pair to pass it over");
    pid_t pid = fork();
    if (pid == 0) {
        close(sv[0]);
        close(l);
        struct got g;
        char b[4];
        recv_fds(sv[1], b, sizeof b, CMSG_SPACE(sizeof(int)), 0, &g);
        if (g.n != 1 || g.nfds != 1) _exit(10);
        int c = accept(g.fds[0], NULL, NULL);
        if (c < 0) _exit(11);
        char buf[8];
        if (read(c, buf, 4) != 4) _exit(12);
        for (int i = 0; i < 4; i++) buf[i] = (char)(buf[i] + 1);
        if (write(c, buf, 4) != 4) _exit(13);
        _exit(0);
    }
    close(sv[1]);
    CHECK(pid > 0 && send_fds(sv[0], &l, 1, "L", 1, 0) == 1, "the listener is sent to the worker");
    close(l);
    int c = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(connect(c, (struct sockaddr *)&a, sizeof a) == 0, "a client connects to the listener's name");
    CHECK(write(c, "abcd", 4) == 4, "and writes");
    char buf[8] = {0};
    CHECK(ready(c) && read(c, buf, 4) == 4 && memcmp(buf, "bcde", 4) == 0, "the worker accepted and served it");
    int status = 0;
    CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0, "the worker ended well");
    unlink(path);
    printf(failures ? "FAILED: %d\n" : "all ok\n", failures);
    return failures ? 1 : 0;
}

/* Rights sent and never received: a pipe's write end, a listener, and one end of a socket pair travel over a stream, a datagram pair and a sequenced-packet pair, and the receivers
 * are closed with the messages unread. Every descriptor the program had is then closed, and the suite checks that the job holds nothing (a queue that kept a handle would). Nothing
 * of the sort is read from the pipe either: its read end sees the end of the stream when the writers are gone. */
static int never_mode(void) {
    static const int types[3] = {SOCK_STREAM, SOCK_DGRAM, SOCK_SEQPACKET};
    for (int i = 0; i < 3; i++) {
        int sv[2], p[2], x[2];
        char path[160];
        snprintf(path, sizeof path, "%s/scm-never-%d-%d", dir, (int)getpid(), i);
        unlink(path);
        struct sockaddr_un a;
        memset(&a, 0, sizeof a);
        a.sun_family = AF_UNIX;
        strcpy(a.sun_path, path);
        int l = socket(AF_UNIX, SOCK_STREAM, 0);
        CHECK(pair(types[i], sv) == 0 && pipe(p) == 0 && pair(SOCK_STREAM, x) == 0 && l >= 0 && bind(l, (struct sockaddr *)&a, sizeof a) == 0 && listen(l, 2) == 0, "the rights to send and a pair to send them over");
        int fds[3] = {p[1], l, x[0]};
        CHECK(send_fds(sv[0], fds, 3, "n", 1, 0) == 1, "three descriptors are sent and never received");
        close(p[1]);
        close(l);
        close(x[0]);
        close(x[1]);
        close(sv[1]);
        close(sv[0]);
        char b[2];
        CHECK(ready(p[0]) && read(p[0], b, sizeof b) == 0, "the queued rights were closed with the socket: the pipe has no writer");
        close(p[0]);
        unlink(path);
    }
    printf(failures ? "FAILED: %d\n" : "all ok\n", failures);
    return failures ? 1 : 0;
}

/* A socket queued in itself: one end of a sequenced-packet pair is sent over the other, so that the message holding it is in its own queue; the same with the two ends of a stream
 * (one end carried as a rights record of the other), and a listener queued with a connection's accepted end that was sent to itself. Every descriptor is then closed. The objects hold each other and nothing else
 * holds them: the kernel's collector must free them (INVARIANTS IF1; the suite checks that the job holds nothing, with the collector settled). `rounds` of each. */
static int self_mode(void) {
    for (int i = 0; i < 40; i++) {
        int sv[2], st[2];
        if (pair(SOCK_SEQPACKET, sv) != 0 || pair(SOCK_STREAM, st) != 0) {
            CHECK(0, "pairs for the cycles");
            break;
        }
        int one = sv[1];
        int two = st[1];
        CHECKQ(send_fds(sv[0], &one, 1, "s", 1, 0) == 1, "an end is sent over its peer: queued in itself");
        CHECKQ(send_fds(st[0], &two, 1, "s", 1, 0) == 1, "a stream end is sent over its peer: queued in itself");
        char path[160];
        snprintf(path, sizeof path, "%s/scm-self-%d-%d", dir, (int)getpid(), i);
        unlink(path);
        struct sockaddr_un a;
        memset(&a, 0, sizeof a);
        a.sun_family = AF_UNIX;
        strcpy(a.sun_path, path);
        int l = socket(AF_UNIX, SOCK_STREAM, 0);
        if (l >= 0 && bind(l, (struct sockaddr *)&a, sizeof a) == 0 && listen(l, 2) == 0) {
            int c = socket(AF_UNIX, SOCK_STREAM, 0);
            if (connect(c, (struct sockaddr *)&a, sizeof a) == 0) {
                int s = accept(l, NULL, NULL);
                int both[2] = {l, s};
                /* (the listener and the accepted end go into the connection's own queue; and the client's end goes to the accepted end) */
                CHECKQ(send_fds(s, both, 2, "t", 1, 0) == 1, "a listener and the connection's end are sent over the connection");
                int cc = c;
                CHECKQ(send_fds(c, &cc, 1, "u", 1, 0) == 1, "the client's end is sent over the connection to the server's end");
                close(s);
            }
            close(c);
        }
        close(l);
        unlink(path);
        close(sv[0]);
        close(sv[1]);
        close(st[0]);
        close(st[1]);
    }
    printf(failures ? "FAILED: %d\n" : "all ok\n", failures);
    return failures ? 1 : 0;
}

/* OQ7: a description that two processes share (a fresh stream socket, shared by `fork`), connected by one holder (a commit to the description's record that carries the connection's
 * handle), and then sent over the connection to the other end, so that it is queued in its own end's queue. Every descriptor is then closed. The record holds the connection's end in the
 * queue of its own channel (nothing in the record service holds it), the description is held by that queue alone, and the collector frees all of it, so that the record service has no record
 * left (the suite asks it when the program ends, with the collector settled). */
static int cycle_mode(void) {
    for (int i = 0; i < 12; i++) {
        char path[160];
        snprintf(path, sizeof path, "%s/scm-cycle-%d-%d", dir, (int)getpid(), i);
        unlink(path);
        struct sockaddr_un a;
        memset(&a, 0, sizeof a);
        a.sun_family = AF_UNIX;
        strcpy(a.sun_path, path);
        int l = socket(AF_UNIX, SOCK_STREAM, 0);
        int c = socket(AF_UNIX, SOCK_STREAM, 0);
        if (l < 0 || c < 0 || bind(l, (struct sockaddr *)&a, sizeof a) != 0 || listen(l, 2) != 0) {
            CHECK(0, "a listener and a fresh socket for the cycle");
            break;
        }
        pid_t pid = fork();
        if (pid == 0) {
            /* (the child is the holder that connects: the commit that carries the connection's end) */
            _exit(connect(c, (struct sockaddr *)&a, sizeof a) == 0 ? 0 : 1);
        }
        int status = -1;
        CHECKQ(pid > 0 && waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0, "the other holder connects the shared socket");
        int s = accept(l, NULL, NULL);
        CHECKQ(s >= 0, "the listener accepts it");
        /* (the connected description, whose state the other holder made, is sent over the connection to the end that is its own peer: it is queued in its own queue) */
        CHECKQ(s >= 0 && send_fds(s, &c, 1, "c", 1, 0) == 1, "the shared description is sent into its own queue");
        if (s >= 0)
            close(s);
        close(c);
        close(l);
        unlink(path);
    }
    printf(failures ? "FAILED: %d\n" : "all ok\n", failures);
    return failures ? 1 : 0;
}

int scm_test(int argc, char **argv) {
    const char *mode = argc > 2 ? argv[2] : "run";
    if (argc > 3) dir = argv[3];
    signal(SIGPIPE, SIG_IGN);
    umask(022);
    if (strcmp(mode, "worker") == 0) return worker_mode();
    if (strcmp(mode, "never") == 0) return never_mode();
    if (strcmp(mode, "self") == 0) return self_mode();
    if (strcmp(mode, "cycle") == 0) return cycle_mode();
    if (strcmp(mode, "run") != 0) {
        printf("usage: ctest scm run|worker|never|self|cycle [DIR]\n");
        return 2;
    }
    kinds();
    many();
    many_sets();
    big_with_rights();
    peek_many();
    placement();
    unwanted();
    credentials();
#ifndef STANDALONE
    os_only();
#endif
    printf(failures ? "FAILED: %d\n" : "all ok\n", failures);
    return failures ? 1 : 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) {
    /* (the host's program is run as `scm run [DIR]`: the dispatch name `ctest` gives is put first, so that the mode and the directory are where `scm_test` looks for them) */
    if (argc > 1 && strcmp(argv[1], "scm") == 0) return scm_test(argc, argv);
    char *a[8] = {argv[0], "scm", NULL};
    int n = 2;
    for (int i = 1; i < argc && n < 7; i++) a[n++] = argv[i];
    a[n] = NULL;
    return scm_test(n, a);
}
#endif
