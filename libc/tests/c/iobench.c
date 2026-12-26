/* SKT4: throughput of a pipe and of a TCP stream over loopback, with the default buffers and with large ones: SO_RCVBUF 64 KiB, 212,992 and 1 MiB (netd clamps what it keeps to 212,992; the program's own end is as large as the reported figure) (`ctest iobench`; not part of the suite: it prints figures, and
 * asserts nothing). A pipe is 64 KiB or, with `F_SETPIPE_SZ`, 1 MiB; a stream's receiver has the default or `SO_RCVBUF` at its largest (212,992, doubled by `getsockopt`).
 * The program is the same before and after SKT4 (`F_SETPIPE_SZ` is `n/a` where it is refused). Lines: `iobench: <what> <bytes per second>`. */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef F_SETPIPE_SZ
#define F_SETPIPE_SZ 1031
#endif

#define TOTAL (32L << 20)
#define TCP_TOTAL (4L << 20)
#define CHUNK (64 << 10)

static double now(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (double)t.tv_sec + (double)t.tv_nsec / 1e9;
}

static void pipe_bench(int size) {
    int p[2];
    if (pipe(p) < 0) return;
    if (size && fcntl(p[0], F_SETPIPE_SZ, size) < 0) {
        printf("iobench: pipe %d n/a\n", size);
        close(p[0]);
        close(p[1]);
        return;
    }
    static char buf[CHUNK];
    memset(buf, 'p', sizeof buf);
    double t0 = now();
    pid_t c = fork();
    if (c == 0) {
        close(p[0]);
        for (long done = 0; done < TOTAL; done += CHUNK)
            if (write(p[1], buf, CHUNK) != CHUNK) _exit(1);
        _exit(0);
    }
    close(p[1]);
    long got = 0;
    ssize_t n;
    while ((n = read(p[0], buf, sizeof buf)) > 0) got += n;
    waitpid(c, NULL, 0);
    double dt = now() - t0;
    printf("iobench: pipe %d bytes: %.0f bytes/s (%ld bytes in %.3f s)\n", size ? size : 65536, (double)got / dt, got, dt);
    fflush(stdout);
    close(p[0]);
}

static int port;

static void *sender(void *arg) {
    int s = *(int *)arg;
    static char buf[CHUNK];
    memset(buf, 't', sizeof buf);
    for (long done = 0; done < TCP_TOTAL; done += CHUNK)
        if (write(s, buf, CHUNK) != CHUNK) break;
    shutdown(s, SHUT_WR);
    return NULL;
}

static void tcp_bench(int rcvbuf) {
    int l = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in a;
    memset(&a, 0, sizeof a);
    a.sin_family = AF_INET;
    a.sin_port = htons((unsigned short)(7450 + port++));
    int one = 1;
    setsockopt(l, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    bind(l, (struct sockaddr *)&a, sizeof a);
    listen(l, 2);
    int c = socket(AF_INET, SOCK_STREAM, 0);
    if (rcvbuf) setsockopt(c, SOL_SOCKET, SO_RCVBUF, &rcvbuf, sizeof rcvbuf);
    a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    if (connect(c, (struct sockaddr *)&a, sizeof a) < 0) {
        printf("iobench: tcp connect failed (errno %d)\n", errno);
        return;
    }
    int s = accept(l, NULL, NULL);
    double t0 = now();
    pthread_t t;
    pthread_create(&t, NULL, sender, &s);
    static char buf[CHUNK];
    long got = 0;
    ssize_t n;
    while ((n = read(c, buf, sizeof buf)) > 0) got += n;
    pthread_join(t, NULL);
    double dt = now() - t0;
    printf("iobench: tcp receiver SO_RCVBUF %d: %.0f bytes/s (%ld bytes in %.3f s)\n", rcvbuf, (double)got / dt, got, dt);
    fflush(stdout);
    close(c);
    close(s);
    close(l);
}

int iobench_test(int argc, char **argv) {
    (void)argc;
    (void)argv;
    pipe_bench(0);
    pipe_bench(1 << 20);
    tcp_bench(0);
    tcp_bench(65536);
    tcp_bench(212992);
    tcp_bench(1 << 20);
    return 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) { return iobench_test(argc, argv); }
#endif
