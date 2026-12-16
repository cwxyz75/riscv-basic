/* LSC1: `malloc` and its kin under threads. Eight threads allocate and free mixed sizes (a few bytes to some hundred KiB, with
 * `malloc`, `calloc`, `aligned_alloc`, `posix_memalign` and `realloc`), keep some and pass the rest to their neighbour, which checks
 * and frees them; then a second eight do the same and free what the first left behind, whose threads have ended. The same program is
 * built and run on the host (STANDALONE, `scripts/posix_tests.py --malloc-c`) and on the OS (`ctest malloc`): both print the lines
 * of `malloc.expected`. Every number is fixed by the seeds: nothing depends on how the threads are scheduled. */
#include <errno.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>

enum { THREADS = 8, WAVES = 2, ROUNDS = 800, SLOTS = 24 };

struct block {
    unsigned char *p;
    size_t n;
    unsigned char fill;
};

struct box {
    pthread_mutex_t m;
    struct block *items; /* room for every block one neighbour can send in a wave */
    int put, got;
};

struct tally {
    unsigned long blocks, bytes, sent, sent_bytes, freed, freed_bytes, corrupt, misaligned, refused;
};

struct worker {
    int wave, me;
    struct tally t;
    struct block kept[SLOTS];
};

static struct box boxes[THREADS];
static struct worker workers[WAVES][THREADS];

static uint64_t rnd(uint64_t *s) {
    *s ^= *s << 13;
    *s ^= *s >> 7;
    *s ^= *s << 17;
    return *s;
}

static size_t pick_size(uint64_t *s) {
    uint64_t k = rnd(s) % 1000;
    if (k < 500) return 1 + rnd(s) % 64;
    if (k < 850) return 1 + rnd(s) % 2048;
    if (k < 970) return 1 + rnd(s) % 9000;
    if (k < 996) return 1 + rnd(s) % 60000;
    return 150000 + rnd(s) % 100000;
}

/* the bytes checked: the ends and one in every 509 */
static int intact(const struct block *b) {
    for (size_t i = 0; i < b->n; i += 509)
        if (b->p[i] != b->fill) return 0;
    return b->p[b->n - 1] == b->fill;
}

static void check_and_free(struct tally *t, struct block *b) {
    if (!intact(b)) t->corrupt++;
    t->freed++;
    t->freed_bytes += b->n;
    free(b->p);
    b->p = NULL;
}

static void drain(struct worker *w) {
    struct box *box = &boxes[w->me];
    for (;;) {
        struct block b;
        pthread_mutex_lock(&box->m);
        if (box->got == box->put) {
            pthread_mutex_unlock(&box->m);
            return;
        }
        b = box->items[box->got++];
        pthread_mutex_unlock(&box->m);
        check_and_free(&w->t, &b);
    }
}

static struct block make(struct tally *t, uint64_t *s) {
    struct block b;
    b.n = pick_size(s);
    b.fill = (unsigned char)(1 + rnd(s) % 251);
    size_t align = 16;
    switch (rnd(s) % 8) {
    case 0:
        b.p = calloc(1, b.n);
        if (b.p && (b.p[0] || b.p[b.n - 1])) t->corrupt++;
        break;
    case 1:
        align = (size_t)32 << rnd(s) % 8; /* to 4096 */
        b.p = aligned_alloc(align, (b.n + align - 1) / align * align);
        break;
    case 2: {
        void *p = NULL;
        align = (size_t)64 << rnd(s) % 8; /* to 8192 */
        b.p = posix_memalign(&p, align, b.n) == 0 ? p : NULL;
        break;
    }
    default:
        b.p = malloc(b.n);
    }
    if (!b.p) {
        t->refused++;
        return b;
    }
    if ((uintptr_t)b.p % align) t->misaligned++;
    memset(b.p, b.fill, b.n);
    t->blocks++;
    t->bytes += b.n;
    return b;
}

static void *work(void *arg) {
    struct worker *w = arg;
    uint64_t s = 0x9e3779b97f4a7c15ull * (uint64_t)(1 + w->me + THREADS * w->wave);
    struct box *to = &boxes[(w->me + 1) % THREADS];
    for (int r = 0; r < ROUNDS; r++) {
        drain(w);
        struct block b = make(&w->t, &s);
        if (!b.p) continue;
        uint64_t what = rnd(&s) % 4;
        if (what == 0) { /* to the neighbour */
            w->t.sent++;
            w->t.sent_bytes += b.n;
            pthread_mutex_lock(&to->m);
            to->items[to->put++] = b;
            pthread_mutex_unlock(&to->m);
            continue;
        }
        struct block *slot = &w->kept[rnd(&s) % SLOTS];
        if (slot->p && what == 1) { /* grow or shrink what is there: its contents come along */
            size_t n = pick_size(&s);
            if (!intact(slot)) w->t.corrupt++;
            unsigned char *p = realloc(slot->p, n);
            if (!p) {
                w->t.refused++;
            } else {
                size_t had = slot->n < n ? slot->n : n;
                if (p[0] != slot->fill || p[had - 1] != slot->fill) w->t.corrupt++;
                slot->p = p;
                slot->n = n;
                memset(p, slot->fill, n);
                w->t.bytes += n;
            }
            check_and_free(&w->t, &b);
            continue;
        }
        if (slot->p) check_and_free(&w->t, slot);
        *slot = b;
    }
    return NULL;
}

/* (through a volatile, so that the compiler makes every call and cannot decide what it returns) */
static void *volatile seen;
#define CALL(x) (seen = (x), seen)

/* the calls' edges; the number is the first check that failed, 0 if none */
static int edges(void) {
    void *a = CALL(malloc(0)), *b = CALL(malloc(0));
    if (!a || !b || a == b) return 1;
    free(a);
    free(b);
    free(NULL);
    volatile size_t huge = (size_t)-1 / 2;
    errno = 0;
    if (CALL(malloc(huge)) != NULL || errno != ENOMEM) return 2;
    errno = 0;
    if (CALL(calloc(huge, 4)) != NULL || errno != ENOMEM) return 3;
    void *p = &a;
    if (posix_memalign(&p, 24, 8) != EINVAL || p != &a) return 4;
    if (posix_memalign(&p, sizeof(void *) / 2, 8) != EINVAL) return 5;
    if (posix_memalign(&p, 65536, 100) != 0 || (uintptr_t)p % 65536) return 6;
    free(p);
    unsigned char *q = realloc(NULL, 10);
    if (!q) return 7;
    memset(q, 7, 10);
    for (size_t n = 10; n <= (1 << 21); n *= 3) {
        q = realloc(q, n);
        if (!q || q[0] != 7 || q[9] != 7) return 8;
    }
    errno = 0;
    if (CALL(realloc(q, huge)) != NULL || errno != ENOMEM || q[9] != 7) return 9;
    q = realloc(q, 9);
    if (!q || q[8] != 7) return 10;
    free(q);
    return 0;
}

#ifndef STANDALONE
/* T376: a mapping of the program's own inside the heap's chunk range (a MAP_FIXED of 64 MiB, 256 slots, a few chunks past the first block) is
 * no reason for `malloc` to fail: 100,000 small blocks are all served, some from beyond the mapping, and are all distinct. The number
 * is the first check that failed, 0 if none. It runs first, while the heap holds a chunk or two, so that the mapping (a MAP_FIXED
 * replaces what is there) lands on nothing of the heap's. */
static int foreign(void) {
    enum { COUNT = 100000, CHUNKS_AHEAD = 4 << 20 };
    const size_t len = (size_t)64 << 20; /* (not 1 GiB: a program's job holds 136 MiB, and a mapping is charged whole) */
    unsigned char *first = CALL(malloc(100));
    if (!first) return 1;
    uintptr_t at = ((uintptr_t)first & ~(uintptr_t)4095) + CHUNKS_AHEAD;
    void *m = mmap((void *)at, len, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    if (m != (void *)at) return 2;
    unsigned char **blocks = calloc(COUNT, sizeof(void *));
    if (!blocks) return 3;
    int bad = 0;
    unsigned long beyond = 0, in_range = 0;
    for (int i = 0; i < COUNT && !bad; i++) {
        unsigned char *p = CALL(malloc(128));
        if (!p) {
            bad = 4;
            blocks[i] = NULL;
            break;
        }
        p[0] = (unsigned char)i;
        p[127] = (unsigned char)(i >> 8);
        if ((uintptr_t)p >= at + len) beyond++;
        /* a block in the chunk range just past the mapping: the machine named where the mapping ends, and the heap went on there */
        if ((uintptr_t)p >= at + len && (uintptr_t)p < at + len + ((uintptr_t)1 << 30)) in_range++;
        if ((uintptr_t)p + 128 > at && (uintptr_t)p < at + len) bad = 5; /* inside the program's own mapping */
        blocks[i] = p;
    }
    for (int i = 0; i < COUNT && blocks[i]; i++) {
        if (blocks[i][0] != (unsigned char)i || blocks[i][127] != (unsigned char)(i >> 8)) bad = bad ? bad : 6;
        free(blocks[i]);
    }
    free(blocks);
    free(first);
    munmap(m, len);
    return bad ? bad : !beyond ? 7 : !in_range ? 8 : 0;
}
#endif

#ifdef STANDALONE
int main(void) {
#else
int malloc_test(void) {
#endif
    struct tally all = {0};
#ifndef STANDALONE
    int f = foreign();
    if (f) printf("foreign mapping in the heap's range: check %d failed\n", f);
#else
    int f = 0;
#endif
    for (int i = 0; i < THREADS; i++) {
        pthread_mutex_init(&boxes[i].m, NULL);
        boxes[i].items = malloc(ROUNDS * sizeof(struct block));
        if (!boxes[i].items) return 1;
    }
    for (int wave = 0; wave < WAVES; wave++) {
        pthread_t th[THREADS];
        for (int i = 0; i < THREADS; i++) boxes[i].put = boxes[i].got = 0;
        for (int i = 0; i < THREADS; i++) {
            struct worker *w = &workers[wave][i];
            w->wave = wave;
            w->me = i;
            if (pthread_create(&th[i], NULL, work, w) != 0) return 2;
        }
        for (int i = 0; i < THREADS; i++) pthread_join(th[i], NULL);
        for (int i = 0; i < THREADS; i++) {
            struct worker *w = &workers[wave][i];
            drain(w); /* what arrived after the thread's last look */
            /* what a wave that has ended left behind is freed by this thread */
            for (int k = 0; k < SLOTS; k++)
                if (w->kept[k].p) check_and_free(&w->t, &w->kept[k]);
            struct tally *t = &w->t;
            printf("wave %d thread %d: %lu blocks, %lu bytes, %lu sent (%lu bytes)\n", wave, i, t->blocks, t->bytes, t->sent, t->sent_bytes);
            all.blocks += t->blocks;
            all.sent += t->sent;
            all.freed += t->freed;
            all.corrupt += t->corrupt;
            all.misaligned += t->misaligned;
            all.refused += t->refused;
        }
    }
    for (int i = 0; i < THREADS; i++) free(boxes[i].items);
    printf("total: %lu blocks, %lu passed to another thread, %lu freed\n", all.blocks, all.sent, all.freed);
    printf("corrupt %lu, misaligned %lu, refused %lu\n", all.corrupt, all.misaligned, all.refused);
    int e = edges();
    printf("edges: %d\n", e);
    int failures = f != 0 || e != 0 || all.corrupt || all.misaligned || all.refused || all.blocks != all.freed;
    printf("malloc: %d failures\n", failures);
    return failures;
}
