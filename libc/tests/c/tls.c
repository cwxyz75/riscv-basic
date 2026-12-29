/* `ctest tls` (DL5): `_Thread_local` variables and `errno` in 8 threads, each with its own. The same program is built for a Linux or macOS host (STANDALONE,
 * `scripts/posix_tests.py --tls-c`) and for the OS: both print `tls.expected`. `ctest tls nomem` (OS only) makes a thread while the heap has nothing
 * left and says by its exit code what happened. Nothing is ordered by time: the threads meet at barriers. */
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define THREADS 8

static int target = 5;
static _Thread_local int counter = 42;
static _Thread_local int *relocated = &target; /* a pointer in .tdata */
static _Thread_local char zeros[300];          /* .tbss */
static _Thread_local long aligned64 __attribute__((aligned(64))) = 7;
_Thread_local int general = 1234; /* reached through `__tls_get_addr` too */

#ifdef __riscv
/* The general-dynamic sequence whatever the compiler would choose: the linker fills the pair, and `__tls_get_addr` must find `general`. */
int *general_addr(void);
__asm__(".text\n"
        ".globl general_addr\n"
        "general_addr:\n"
        "    addi sp, sp, -16\n"
        "    sd ra, 0(sp)\n"
        "    la.tls.gd a0, general\n"
        "    call __tls_get_addr\n"
        "    ld ra, 0(sp)\n"
        "    addi sp, sp, 16\n"
        "    ret\n");
#else
static int *general_addr(void) { return &general; }
#endif

/* (a barrier of our own: macOS has no `pthread_barrier_t`) */
static pthread_mutex_t meet_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t meet_all = PTHREAD_COND_INITIALIZER;
static int arrived, round_no;
static void meet(void) {
    pthread_mutex_lock(&meet_lock);
    int r = round_no;
    if (++arrived == THREADS) {
        arrived = 0;
        round_no++;
        pthread_cond_broadcast(&meet_all);
    }
    while (r == round_no) pthread_cond_wait(&meet_all, &meet_lock);
    pthread_mutex_unlock(&meet_lock);
}
static int *errno_at[THREADS];

/* 0, or the number of the first check that failed. */
static int fresh(void) {
    if (counter != 42) return 1;
    if (relocated != &target || *relocated != 5) return 2;
    for (unsigned i = 0; i < sizeof zeros; i++)
        if (zeros[i]) return 3;
    if (aligned64 != 7) return 4;
    /* (the address through a volatile: the compiler may not assume what the alignment promises) */
    volatile uintptr_t at = (uintptr_t)&aligned64;
#ifndef __APPLE__ /* (its loader does not align thread-local variables past 16) */
    if (at % 64) return 5;
#endif
    if (general != 1234 || general_addr() != &general) return 6;
    return 0;
}

static void *work(void *arg) {
    int id = (int)(intptr_t)arg;
    int bad = fresh();
    errno_at[id] = &errno;
    counter = 100 + id;
    memset(zeros, id + 1, sizeof zeros);
    aligned64 = 1000 + id;
    general = 2000 + id;
    relocated = 0;
    errno = 500 + id;
    meet(); /* every thread has written its own */
    if (!bad && errno != 500 + id) bad = 7;
    if (!bad && counter != 100 + id) bad = 8;
    for (unsigned i = 0; !bad && i < sizeof zeros; i++)
        if (zeros[i] != id + 1) bad = 9;
    if (!bad && (aligned64 != 1000 + id || relocated != 0)) bad = 10;
    if (!bad && (general != 2000 + id || *general_addr() != 2000 + id)) bad = 11;
    /* and the errno a failing call sets */
    int got = (id & 1) ? open("/no/such/file", O_RDONLY) : close(-1);
    meet();
    if (!bad && (got != -1 || errno != ((id & 1) ? ENOENT : EBADF))) bad = 12;
    return (void *)(intptr_t)bad;
}

static int threads_case(void) {
    pthread_t t[THREADS];
    int bad = fresh();
    printf("tls: main starts with the initial values: %d\n", bad == 0);
    counter = -1;
    errno = 77;
    for (int i = 0; i < THREADS; i++)
        if (pthread_create(&t[i], 0, work, (void *)(intptr_t)i)) return 1;
    for (int i = 0; i < THREADS; i++) {
        void *r;
        if (pthread_join(t[i], &r)) return 1;
        printf("tls: thread %d: check %d\n", i, (int)(intptr_t)r);
    }
    int distinct = 1;
    for (int i = 0; i < THREADS; i++) {
        if (errno_at[i] == &errno) distinct = 0;
        for (int j = 0; j < i; j++)
            if (errno_at[i] == errno_at[j]) distinct = 0;
    }
    printf("tls: errno is each thread's: %d\n", distinct);
    printf("tls: main keeps its own: %d\n", counter == -1 && *relocated == 5 && general == 1234);
    return 0;
}

#ifndef STANDALONE
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t go = PTHREAD_COND_INITIALIZER;
static int released;

static void *waits(void *arg) {
    counter = 9;
    pthread_mutex_lock(&lock);
    while (!released) pthread_cond_wait(&go, &lock);
    pthread_mutex_unlock(&lock);
    return (void *)(intptr_t)(counter == 9);
}

static void *returns_one(void *arg) { return (void *)(intptr_t)(fresh() == 0); }

/* The heap is filled (in a job with a page limit) until no block of any size is left; `pthread_create` cannot make the thread's block and says EAGAIN; the
 * thread made before lives on; with the memory back a thread is made again. 0, or which step failed. */
static int nomem_case(void) {
    pthread_t first, t;
    void *r;
    if (pthread_create(&first, 0, waits, 0)) return 2;
    void **held = 0;
    for (size_t s = 1 << 20; s >= 16; s = s > 8192 ? s / 2 : s - 16) {
        void **p;
        while ((p = malloc(s)) != 0) {
            *p = held;
            held = p;
        }
    }
    int rc = pthread_create(&t, 0, returns_one, 0);
    if (rc != EAGAIN) return 3;
    pthread_mutex_lock(&lock);
    released = 1;
    pthread_cond_broadcast(&go);
    pthread_mutex_unlock(&lock);
    if (pthread_join(first, &r) || r != (void *)1) return 4;
    while (held) {
        void **next = *held;
        free(held);
        held = next;
    }
    if (pthread_create(&t, 0, returns_one, 0)) return 5;
    if (pthread_join(t, &r) || r != (void *)1) return 6;
    return 0;
}
#endif

int tls_test(int argc, char **argv) {
#ifndef STANDALONE
    if (argc > 2 && strcmp(argv[2], "nomem") == 0) return nomem_case();
#endif
    return threads_case();
}

#ifdef STANDALONE
int main(void) { return tls_test(0, 0); }
#endif
