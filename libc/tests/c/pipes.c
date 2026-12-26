/* SKT4: pipes. A write of at most `PIPE_BUF` is never interleaved with another's (two writers of 4096-byte records into one pipe, one of them with `writev`), a nonblocking
 * write of at most `PIPE_BUF` is all or `EAGAIN`, `readv` returns what is there, `FIONREAD`, and `F_SETPIPE_SZ` and `F_GETPIPE_SZ`. The same program is built for a Linux host
 * (STANDALONE, `scripts/posix_tests.py --pipes-c`) and for the OS (`ctest pipes run`): both print the lines of `pipes.expected`. The checks that only the OS can make are under `#ifndef STANDALONE` and print
 * nothing unless they fail. `pipes.expected` was written from the program and the man pages and is held to a Linux host by the epic gate's `--wait-self-test`. */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/types.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

#define REC 4096
#define EACH 150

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

#define SILENT(cond, what)                                                                                            \
    do {                                                                                                              \
        if (!(cond)) {                                                                                                \
            printf("FAIL: %s (errno %d)\n", what, errno);                                                             \
            failures++;                                                                                               \
            fflush(stdout);                                                                                           \
        }                                                                                                             \
    } while (0)

/* A writer of `EACH` records of `REC` bytes, every byte `tag`; with `vec` each record is three segments of one `writev`. */
static void writer(int fd, char tag, int vec) {
    static char rec[REC];
    memset(rec, tag, REC);
    for (int i = 0; i < EACH; i++) {
        if (vec) {
            struct iovec v[3] = {{rec, 1000}, {rec + 1000, 0}, {rec + 1000, REC - 1000}};
            if (writev(fd, v, 3) != REC) _exit(2);
        } else if (write(fd, rec, REC) != REC) {
            _exit(3);
        }
    }
    _exit(0);
}

static void two_writers(void) {
    int p[2];
    CHECK(pipe(p) == 0, "a pipe");
    pid_t a = fork();
    if (a == 0) {
        close(p[0]);
        writer(p[1], 'A', 0);
    }
    pid_t b = fork();
    if (b == 0) {
        close(p[0]);
        writer(p[1], 'B', 1);
    }
    close(p[1]);
    static char rec[REC];
    int records = 0, mixed = 0, na = 0, nb = 0;
    for (;;) {
        size_t got = 0;
        while (got < REC) {
            ssize_t n = read(p[0], rec + got, REC - got);
            if (n <= 0) break;
            got += (size_t)n;
        }
        if (got == 0) break;
        if (got != REC) {
            mixed++;
            break;
        }
        records++;
        char c = rec[0];
        for (int i = 1; i < REC; i++)
            if (rec[i] != c) {
                mixed++;
                break;
            }
        if (c == 'A') na++;
        if (c == 'B') nb++;
    }
    int sa = 0, sb = 0;
    waitpid(a, &sa, 0);
    waitpid(b, &sb, 0);
    CHECK(sa == 0 && sb == 0, "both writers finished");
    CHECK(records == 2 * EACH && na == EACH && nb == EACH, "every record arrived");
    CHECK(mixed == 0, "no record has bytes of another's: writes of PIPE_BUF are never interleaved, a writev too");
    close(p[0]);
}

static void nonblocking_all_or_eagain(void) {
    int p[2];
    CHECK(pipe2(p, O_NONBLOCK) == 0, "a nonblocking pipe");
    static char rec[REC], back[REC];
    memset(rec, 'q', REC);
    long written = 0;
    int full = 0;
    for (int i = 0; i < 1000 && !full; i++) {
        ssize_t n = write(p[1], rec, REC);
        if (n == REC) written += n;
        else if (n < 0 && errno == EAGAIN) full = 1;
        else {
            written = -1;
            break;
        }
    }
    CHECK(full && written > 0 && written % REC == 0, "writes of 4096 bytes are taken whole until the pipe is full, then EAGAIN");
    /* a few bytes of room (a read of 100) is not room for a record: the write is all or nothing */
    CHECK(read(p[0], back, 100) == 100, "read 100 bytes");
    ssize_t n = write(p[1], rec, REC);
    int whole_or_none = n == REC || (n < 0 && errno == EAGAIN);
    if (n == REC) written += n;
    CHECK(whole_or_none, "a write of 4096 with room for less is whole or EAGAIN, never short");
    /* and a write of a vector of at most PIPE_BUF too */
    struct iovec v[2] = {{rec, 2000}, {rec, 2096}};
    n = writev(p[1], v, 2);
    whole_or_none = n == REC || (n < 0 && errno == EAGAIN);
    if (n == REC) written += n;
    CHECK(whole_or_none, "so is a writev of 4096");
    /* what is in the pipe is every byte that was written, less the 100 read */
    long total = 100;
    ssize_t k;
    while ((k = read(p[0], back, REC)) > 0) total += k;
    CHECK(total == written, "every byte that was accepted is there, and no other");
    close(p[0]);
    close(p[1]);
}

static void vector_and_count(void) {
    int p[2];
    CHECK(pipe(p) == 0, "a pipe");
    CHECK(write(p[1], "12345", 5) == 5, "write 5 bytes");
    int n = -1;
    CHECK(ioctl(p[0], FIONREAD, &n) == 0 && n == 5, "FIONREAD is 5");
    char a[4], b[4];
    struct iovec v[2] = {{a, 4}, {b, 4}};
    CHECK(readv(p[0], v, 2) == 5 && memcmp(a, "1234", 4) == 0 && b[0] == '5', "readv returns the 5 that were there and does not wait for more");
    n = -1;
    CHECK(ioctl(p[0], FIONREAD, &n) == 0 && n == 0, "FIONREAD is 0");
    close(p[0]);
    close(p[1]);
}

static void pipe_size(void) {
    int p[2];
    CHECK(pipe2(p, O_NONBLOCK) == 0, "a nonblocking pipe");
    CHECK(fcntl(p[0], F_GETPIPE_SZ) == 65536, "a pipe is 64 KiB at first");
    CHECK(fcntl(p[1], F_GETPIPE_SZ) == 65536, "and the write end says the same");
    CHECK(fcntl(p[0], F_SETPIPE_SZ, 100000) == 131072, "F_SETPIPE_SZ of 100000 gives 131072, the next power of two");
    CHECK(fcntl(p[0], F_GETPIPE_SZ) == 131072, "F_GETPIPE_SZ says so");
    CHECK(fcntl(p[0], F_SETPIPE_SZ, 1) == 4096, "a size below a page is one page");
    CHECK(fcntl(p[0], F_SETPIPE_SZ, 1 << 20) == 1 << 20, "F_SETPIPE_SZ of 1 MiB gives 1 MiB");
    CHECK(fcntl(p[1], F_GETPIPE_SZ) == 1 << 20, "the write end sees it");
    static char rec[REC];
    memset(rec, 'z', REC);
    int fits = 0;
    while (fits < 400 && write(p[1], rec, REC) == REC) fits++;
    CHECK(fits >= 255 && fits <= 257, "a megabyte of 4096-byte writes fits before EAGAIN");
    /* drain it */
    static char back[1 << 16];
    while (read(p[0], back, sizeof back) > 0) {
    }
    CHECK(write(p[1], rec, 10000) == 10000, "write 10000 bytes");
    errno = 0;
    CHECK(fcntl(p[0], F_SETPIPE_SZ, 4096) < 0 && errno == EBUSY, "a size below what is queued is EBUSY");
    CHECK(fcntl(p[0], F_SETPIPE_SZ, 16384) == 16384, "one that holds it is taken");
    /* T406: either end sizes the pipe */
    CHECK(fcntl(p[1], F_SETPIPE_SZ, 65536) == 65536, "the write end sizes the pipe too");
    CHECK(fcntl(p[0], F_GETPIPE_SZ) == 65536, "and the read end sees it");
    errno = 0;
    CHECK(fcntl(p[1], F_SETPIPE_SZ, 4096) < 0 && errno == EBUSY, "a size below what is queued is EBUSY from the write end too");
#ifndef STANDALONE
    /* (OS only, silent) a negative size is EINVAL; over 1 MiB is EPERM, as for a program without privilege */
    errno = 0;
    SILENT(fcntl(p[0], F_SETPIPE_SZ, -5) < 0 && errno == EINVAL, "a negative size is EINVAL");
    errno = 0;
    SILENT(fcntl(p[0], F_SETPIPE_SZ, (1 << 20) + 1) < 0 && errno == EPERM, "a size over 1 MiB is EPERM");
    errno = 0;
    SILENT(fcntl(p[1], F_SETPIPE_SZ, (1 << 20) + 1) < 0 && errno == EPERM, "and from the write end");
#endif
    close(p[0]);
    close(p[1]);
    /* a descriptor that is not a pipe */
    int s[2];
    errno = 0;
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, s) == 0 && fcntl(s[0], F_GETPIPE_SZ) < 0 && errno == EBADF, "a socket is not a pipe: EBADF");
    close(s[0]);
    close(s[1]);
}

int pipes_test(int argc, char **argv) {
    const char *mode = argc > 2 ? argv[2] : "run";
    if (strcmp(mode, "run") != 0) {
        printf("usage: ctest pipes run\n");
        return 2;
    }
    signal(SIGPIPE, SIG_IGN);
    two_writers();
    nonblocking_all_or_eagain();
    vector_and_count();
    pipe_size();
    printf(failures ? "FAILED: %d\n" : "all ok\n", failures);
    return failures ? 1 : 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) { return pipes_test(argc, argv); }
#endif
