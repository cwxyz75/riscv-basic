/* What a byte through a stream costs, and that nothing can find one half moved.
 *
 * `ctest stdiocost getc` and `... putc` exit with the retired instructions of one `getc_unlocked` or `putc_unlocked` whose byte the buffer
 * has or has room for (the loop around it included): the suite's `instruction_counts_report` reports them, and `make os-count` compares them
 * with bench/counts.tsv. `lgetc`, `lputc` and `fputs` (of one byte) are the locking calls; each with `+t` after it is measured once the
 * process has had a second thread (T52: the stream's lock is then taken). The counter is exact only under `-icount`; elsewhere the figure is
 * printed and means nothing.
 *
 * `ctest stdiocost handlers` exits 1 if a handler that writes to the stream its thread is writing to (not async-signal-safe in POSIX; this
 * library runs it between two calls, never inside one) loses no byte of either and doubles none, and an asynchronous cancellation of a thread
 * that only puts bytes ends it with its stream whole; any other code names the step that failed. Both hold for a byte and a flush that does
 * not wait: a flush that waits for room runs handlers and is cancellable, as any write, so neither half ever lets its pipe fill. */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

int stdiocost_test(const char *what);

#define BYTES 4000 /* less than a stream's buffer: no call into the system inside the window */
#define WINDOWS 8

static uint64_t instret(void) {
    uint64_t n = 0;
#ifdef __riscv
    /* (the kernel opens the counter to user mode in test builds only) */
    __asm__ volatile("rdinstret %0" : "=r"(n));
#endif
    return n;
}

/* A pipe holds 64 KiB: the most that is put into one before it is read. */
#define BATCH 16384

struct drain {
    int fd;
    volatile long a, b, other;
};

static void *drain(void *p) {
    struct drain *d = p;
    char buf[4096];
    ssize_t n;
    while ((n = read(d->fd, buf, sizeof buf)) > 0)
        for (ssize_t i = 0; i < n; i++) {
            if (buf[i] == 'a') d->a++;
            else if (buf[i] == 'b') d->b++;
            else d->other++;
        }
    return 0;
}

static FILE *volatile shared;
static volatile sig_atomic_t hits, stop;
static pthread_t writer;
/* The bytes the writing thread has put itself, so far. */
static volatile long put_by_writer;

static void on_usr1(int sig) {
    (void)sig;
    if (putc_unlocked('b', shared) == 'b') hits++;
}

/* One signal at a time: the next when the handler has run and the thread it interrupted has put a byte of its own since. Waiting for the
 * handler alone is not enough: a signal that is pending as a handler returns is delivered before the interrupted code goes on (here and on
 * Linux), so a sender on another processor that is faster than a delivery keeps the writer in handlers, with no byte put, for minutes. */
static void *send(void *p) {
    (void)p;
    while (!stop) {
        int seen = hits;
        if (pthread_kill(writer, SIGUSR1) != 0) break;
        while (!stop && hits == seen) sched_yield();
        long put = put_by_writer;
        while (!stop && put_by_writer == put) sched_yield();
    }
    return 0;
}

static volatile long put_by_cancelled;

/* Puts bytes until it is cancelled, but never more than the pipe holds with no reader. */
static void *put_until_cancelled(void *p) {
    pthread_setcanceltype(PTHREAD_CANCEL_ASYNCHRONOUS, 0);
    while (put_by_cancelled < 3 * BATCH)
        if (putc_unlocked('a', p) == 'a') put_by_cancelled++;
    for (;;) sched_yield();
    return 0;
}

/* Everything put so far is read, with the handler held off: no flush of the stream waits while a signal can reach it. */
static int catch_up(FILE *f, const struct drain *d, long puts) {
    sigset_t usr1, old;
    sigemptyset(&usr1);
    sigaddset(&usr1, SIGUSR1);
    if (pthread_sigmask(SIG_BLOCK, &usr1, &old) != 0 || fflush(f) != 0) return 0;
    /* (bounded: a stream that lost a byte never gets there) */
    struct timespec from, now;
    clock_gettime(CLOCK_MONOTONIC, &from);
    while (d->a + d->b + d->other < puts + hits) {
        clock_gettime(CLOCK_MONOTONIC, &now);
        if (now.tv_sec - from.tv_sec > 10) return 0;
        sched_yield();
    }
    return pthread_sigmask(SIG_SETMASK, &old, 0) == 0;
}

static int handlers(void) {
    int p[2];
    pthread_t reader, sender;
    struct drain d = {0};
    if (pipe(p) != 0) return 10;
    d.fd = p[0];
    FILE *f = fdopen(p[1], "w");
    if (!f || pthread_create(&reader, 0, drain, &d) != 0) return 11;
    shared = f;
    writer = pthread_self();
    struct sigaction sa = {0};
    sa.sa_handler = on_usr1;
    if (sigaction(SIGUSR1, &sa, 0) != 0 || pthread_create(&sender, 0, send, 0) != 0) return 12;
    long n = 0;
    while (hits < 100 && n < 256 * BATCH) {
        if (putc_unlocked('a', f) != 'a') return 13;
        put_by_writer++;
        if (++n % BATCH == 0 && !catch_up(f, &d, n)) return 18;
    }
    stop = 1;
    if (pthread_join(sender, 0) != 0 || fclose(f) != 0 || pthread_join(reader, 0) != 0) return 14;
    if (hits < 100) return 15;
    if (d.a != n) return 16;
    if (d.b != hits || d.other != 0) return 17;

    /* (the cancellation: no reader until the thread is gone, and it stops short of a full pipe) */
    struct drain e = {0};
    void *ended = 0;
    if (pipe(p) != 0) return 20;
    e.fd = p[0];
    f = fdopen(p[1], "w");
    if (!f || pthread_create(&sender, 0, put_until_cancelled, f) != 0) return 21;
    while (put_by_cancelled < 10000) sched_yield();
    if (pthread_cancel(sender) != 0 || pthread_join(sender, &ended) != 0 || ended != PTHREAD_CANCELED) return 22;
    if (fclose(f) != 0) return 23;
    drain(&e);
    /* (the count is raised after the byte is in: the cancellation may fall between) */
    if (e.a != put_by_cancelled && e.a != put_by_cancelled + 1) return 24;
    return e.b == 0 && e.other == 0 ? 1 : 25;
}

static void *nothing(void *p) { return p; }

/* The least of the windows: a timer interrupt inside one only adds to it. */
int stdiocost_test(const char *what) {
    if (strcmp(what, "handlers") == 0) return handlers();
    static char bytes[BYTES + 1], sink[BYTES + 2];
    int p[2];
    memset(bytes, 'x', sizeof bytes);
    if (pipe(p) != 0) return 0;
    /* (which call: the first letters of `what`, up to a `+t`) */
    size_t len = strcspn(what, "+");
    enum { GETC, PUTC, LGETC, LPUTC, FPUTS } call;
    if (len == 4 && memcmp(what, "getc", 4) == 0) call = GETC;
    else if (len == 4 && memcmp(what, "putc", 4) == 0) call = PUTC;
    else if (len == 5 && memcmp(what, "lgetc", 5) == 0) call = LGETC;
    else if (len == 5 && memcmp(what, "lputc", 5) == 0) call = LPUTC;
    else call = FPUTS;
    int put = call == PUTC || call == LPUTC || call == FPUTS;
    if (what[len] == '+') {
        pthread_t t;
        if (pthread_create(&t, 0, nothing, 0) != 0 || pthread_join(t, 0) != 0) return 0;
    }
    FILE *f = fdopen(p[put], put ? "w" : "r");
    if (!f) return 0;
    uint64_t least = UINT64_MAX;
    for (int w = 0; w < WINDOWS; w++) {
        /* (the first byte is the call that fills or takes the buffer) */
        if (put) {
            if (putc_unlocked('x', f) != 'x') return 0;
        } else {
            if (write(p[1], bytes, BYTES + 1) != BYTES + 1 || getc_unlocked(f) != 'x') return 0;
        }
        int ok = 1;
        uint64_t t0 = instret();
        switch (call) {
        case GETC:
            for (int i = 0; i < BYTES; i++) ok &= getc_unlocked(f) == 'x';
            break;
        case PUTC:
            for (int i = 0; i < BYTES; i++) ok &= putc_unlocked('x', f) == 'x';
            break;
        case LGETC:
            for (int i = 0; i < BYTES; i++) ok &= getc(f) == 'x';
            break;
        case LPUTC:
            for (int i = 0; i < BYTES; i++) ok &= putc('x', f) == 'x';
            break;
        case FPUTS:
            for (int i = 0; i < BYTES; i++) ok &= fputs("x", f) >= 0;
            break;
        }
        uint64_t t = instret() - t0;
        if (!ok) return 0;
        if (t < least) least = t;
        if (put && (fflush(f) != 0 || read(p[0], sink, sizeof sink) != BYTES + 1)) return 0;
    }
    return (int)(least / BYTES);
}
