/* `ctest rwlock` (LSC3, OD280): who gets a read-write lock next. The default prefers writers (a reader waits while a writer waits), an
 * attribute of `PTHREAD_RWLOCK_PREFER_READER_NP` keeps the other order, and every wake that the order needs is made (a lost one hangs here).
 * The same program is built for a Linux host (STANDALONE, `scripts/posix_tests.py --rwlock-c`) and for the OS: both print the lines of
 * `rwlock.expected`. glibc's default is reader preference, so on the host the writer-preferring cases ask for
 * `PTHREAD_RWLOCK_PREFER_WRITER_NONRECURSIVE_NP`; on the OS they use `PTHREAD_RWLOCK_INITIALIZER`, the default.
 *
 * Nothing is ordered by time. A thread knows another is waiting for the lock because the lock says so (`writers_waiting`,
 * `readers_waiting` below read the library's own words: there is no portable way to ask), and the order of who got it is a log the
 * threads append to while they hold it. The one deadline is the one the timed case is about. */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <semaphore.h>
#include <stdio.h>
#include <string.h>
#include <time.h>

static int failures;

#define CHECK(cond, what)                                                                                             \
    do {                                                                                                              \
        if (cond)                                                                                                     \
            printf("ok: %s\n", what);                                                                                 \
        else {                                                                                                        \
            printf("FAIL: %s\n", what);                                                                               \
            failures++;                                                                                               \
        }                                                                                                             \
        fflush(stdout);                                                                                               \
    } while (0)

/* ---- what the lock says about its sleepers (the library's words) ---- */

#ifdef STANDALONE
/* glibc: a writer that waits for readers to leave sets bit 1 of `__readers` (WRLOCKED); one that waits behind a writer is counted in
 * `__writers`; readers are counted in `__readers` from bit 3. */
static int writers_waiting(pthread_rwlock_t *l, int behind_a_writer) {
    if (behind_a_writer) return __atomic_load_n(&l->__data.__writers, __ATOMIC_SEQ_CST) != 0;
    return (__atomic_load_n(&l->__data.__readers, __ATOMIC_SEQ_CST) & 2) != 0;
}
static unsigned readers_waiting(pthread_rwlock_t *l) {
    return __atomic_load_n(&l->__data.__readers, __ATOMIC_SEQ_CST) >> 3;
}
#else
/* OD375: the waiting writers are bits 48 to 63 of the word, the waiting readers bits 32 to 47. */
static int writers_waiting(pthread_rwlock_t *l, int behind_a_writer) {
    (void)behind_a_writer;
    return (__atomic_load_n(&l->word, __ATOMIC_SEQ_CST) >> 48) != 0;
}
static unsigned readers_waiting(pthread_rwlock_t *l) {
    return (unsigned)(__atomic_load_n(&l->word, __ATOMIC_SEQ_CST) >> 32) & 0xffff;
}
#endif

/* The default lock: writer preference. */
static void init_default(pthread_rwlock_t *l) {
#ifdef STANDALONE
    pthread_rwlockattr_t a;
    pthread_rwlockattr_init(&a);
    pthread_rwlockattr_setkind_np(&a, PTHREAD_RWLOCK_PREFER_WRITER_NONRECURSIVE_NP);
    pthread_rwlock_init(l, &a);
    pthread_rwlockattr_destroy(&a);
#else
    static const pthread_rwlock_t fresh = PTHREAD_RWLOCK_INITIALIZER;
    *l = fresh;
#endif
}

/* ---- the log ---- */

static char order[64];
static int order_len;
static void note(char c) {
    int i = __atomic_fetch_add(&order_len, 1, __ATOMIC_SEQ_CST);
    if (i < (int)sizeof order - 1) order[i] = c;
}
static void log_clear(void) {
    memset(order, 0, sizeof order);
    order_len = 0;
}

static pthread_rwlock_t lock;

static void *writer(void *arg) {
    (void)arg;
    if (pthread_rwlock_wrlock(&lock) != 0) return (void *)1;
    note('W');
    pthread_rwlock_unlock(&lock);
    return NULL;
}

/* ---- a writer arrives while a reader holds the lock, then more readers ---- */

static sem_t arrived;
static int refused;

/* A late reader: it tries first (which says whether it would have been let in), says it is here, and then waits. */
static void *late_reader(void *arg) {
    (void)arg;
    int r = pthread_rwlock_tryrdlock(&lock);
    if (r == EBUSY) {
        __atomic_fetch_add(&refused, 1, __ATOMIC_SEQ_CST);
        sem_post(&arrived);
        if (pthread_rwlock_rdlock(&lock) != 0) return (void *)1;
        note('r');
        pthread_rwlock_unlock(&lock);
    } else if (r == 0) {
        note('r');
        pthread_rwlock_unlock(&lock);
        sem_post(&arrived);
    }
    return NULL;
}

/* The first reader (this thread) holds the lock, a writer waits, three readers arrive, the first reader lets go. */
static void arrivals(void) {
    pthread_t w, r[3];
    log_clear();
    refused = 0;
    pthread_rwlock_rdlock(&lock);
    pthread_create(&w, NULL, writer, NULL);
    while (!writers_waiting(&lock, 0)) sched_yield();
    for (int i = 0; i < 3; i++) pthread_create(&r[i], NULL, late_reader, NULL);
    for (int i = 0; i < 3; i++) sem_wait(&arrived);
    note('0');
    pthread_rwlock_unlock(&lock);
    pthread_join(w, NULL);
    for (int i = 0; i < 3; i++) pthread_join(r[i], NULL);
}

static void writer_first(void) {
    init_default(&lock);
    arrivals();
    CHECK(refused == 3, "while a writer waits, a reader that arrives is refused (EBUSY), though readers hold the lock");
    CHECK(strcmp(order, "0Wrrr") == 0, "the writer has the lock before the readers that arrived after it");
    CHECK(pthread_rwlock_destroy(&lock) == 0, "and the lock is destroyed");
}

static void reader_first(void) {
    pthread_rwlockattr_t a;
    int kind = -1;
    pthread_rwlockattr_init(&a);
    CHECK(pthread_rwlockattr_setkind_np(&a, PTHREAD_RWLOCK_PREFER_READER_NP) == 0 &&
              pthread_rwlockattr_getkind_np(&a, &kind) == 0 && kind == PTHREAD_RWLOCK_PREFER_READER_NP,
          "an attribute says it prefers readers");
    CHECK(pthread_rwlockattr_setkind_np(&a, 99) == EINVAL, "a kind that is not one is EINVAL");
    pthread_rwlock_init(&lock, &a);
    pthread_rwlockattr_destroy(&a);
    arrivals();
    CHECK(refused == 0, "with that kind a reader is let in while a writer waits");
    CHECK(strcmp(order, "rrr0W") == 0, "the late readers go first and the writer last");
    pthread_rwlock_destroy(&lock);
}

/* ---- a stream of overlapping readers ---- */

#define LINKS 20
struct link {
    sem_t tried, release;
    int got;
    pthread_t thread;
};
static struct link links[LINKS];

static void *link_thread(void *arg) {
    struct link *k = arg;
    k->got = pthread_rwlock_tryrdlock(&lock) == 0;
    sem_post(&k->tried);
    if (k->got) {
        sem_wait(&k->release);
        pthread_rwlock_unlock(&lock);
    }
    return NULL;
}

static void start_link(int i) {
    sem_init(&links[i].tried, 0, 0);
    sem_init(&links[i].release, 0, 0);
    pthread_create(&links[i].thread, NULL, link_thread, &links[i]);
    sem_wait(&links[i].tried);
}

/* Each link takes the read lock before the one before it lets go, so the lock stays read-held for as long as links are let in. */
static void stream(void) {
    pthread_t w;
    init_default(&lock);
    log_clear();
    start_link(0);
    pthread_create(&w, NULL, writer, NULL);
    while (!writers_waiting(&lock, 0)) sched_yield();
    int last = 0, started = 1;
    for (int i = 1; i < LINKS; i++) {
        start_link(i);
        started = i + 1;
        if (!links[i].got) break;
        sem_post(&links[last].release);
        last = i;
    }
    sem_post(&links[last].release);
    pthread_join(w, NULL);
    for (int i = 0; i < started; i++) pthread_join(links[i].thread, NULL);
    CHECK(links[0].got && last == 0 && started == 2, "a stream of overlapping readers ends when a writer waits, and the writer has the lock");
    pthread_rwlock_destroy(&lock);
}

/* ---- a writer lets go: a waiting writer first, then every waiting reader together ---- */

static pthread_barrier_t inside;

static void *gathering_reader(void *arg) {
    (void)arg;
    if (pthread_rwlock_rdlock(&lock) != 0) return (void *)1;
    note('r');
    pthread_barrier_wait(&inside); /* all of them must be in at once */
    pthread_rwlock_unlock(&lock);
    return NULL;
}

static void unlock_order(void) {
    pthread_t w, r[3];
    init_default(&lock);
    log_clear();
    pthread_barrier_init(&inside, NULL, 3);
    pthread_rwlock_wrlock(&lock);
    for (int i = 0; i < 3; i++) pthread_create(&r[i], NULL, gathering_reader, NULL);
    while (readers_waiting(&lock) != 3) sched_yield();
    pthread_create(&w, NULL, writer, NULL);
    while (!writers_waiting(&lock, 1)) sched_yield();
    note('0');
    pthread_rwlock_unlock(&lock);
    pthread_join(w, NULL);
    for (int i = 0; i < 3; i++) pthread_join(r[i], NULL);
    CHECK(strcmp(order, "0Wrrr") == 0, "a writer's unlock gives the lock to the waiting writer before the readers that waited longer");
    CHECK(order_len == 5, "and then every waiting reader has it, all at once");
    pthread_barrier_destroy(&inside);
    pthread_rwlock_destroy(&lock);
}

/* ---- a timed writer that gives up lets the readers it held back in ---- */

static int writer_done, writer_result;
static int writer_waited_when_the_reader_got_in;
static sem_t reader_in;

static void deadline_in(struct timespec *ts, long ms) {
    clock_gettime(CLOCK_REALTIME, ts);
    ts->tv_sec += ms / 1000;
    ts->tv_nsec += (ms % 1000) * 1000000L;
    if (ts->tv_nsec >= 1000000000L) {
        ts->tv_sec++;
        ts->tv_nsec -= 1000000000L;
    }
}

static void *timed_writer(void *arg) {
    struct timespec ts;
    deadline_in(&ts, *(long *)arg);
    writer_result = pthread_rwlock_timedwrlock(&lock, &ts);
    if (writer_result == 0) pthread_rwlock_unlock(&lock);
    __atomic_store_n(&writer_done, 1, __ATOMIC_SEQ_CST);
    return NULL;
}

static void *held_back_reader(void *arg) {
    (void)arg;
    if (pthread_rwlock_rdlock(&lock) != 0) return (void *)1;
    writer_waited_when_the_reader_got_in = writers_waiting(&lock, 0);
    pthread_rwlock_unlock(&lock);
    sem_post(&reader_in);
    return NULL;
}

static void timed_out_writer(void) {
    pthread_t w, r;
    init_default(&lock);
    sem_init(&reader_in, 0, 0);
    pthread_rwlock_rdlock(&lock);
    /* (the writer has to be seen waiting before its own deadline: if a slow machine is too slow for that, again with a longer one) */
    long ms = 1000;
    for (;;) {
        writer_done = 0;
        pthread_create(&w, NULL, timed_writer, &ms);
        int seen = 0;
        while (!(seen = writers_waiting(&lock, 0)) && !__atomic_load_n(&writer_done, __ATOMIC_SEQ_CST)) sched_yield();
        if (seen) break;
        pthread_join(w, NULL);
        ms *= 2;
    }
    pthread_create(&r, NULL, held_back_reader, NULL);
    sem_wait(&reader_in); /* (a reader that nobody wakes hangs here: this thread still holds its read lock) */
    pthread_join(r, NULL);
    pthread_join(w, NULL);
    CHECK(writer_result == ETIMEDOUT, "a timed write lock that the readers outlast is ETIMEDOUT");
    CHECK(!writer_waited_when_the_reader_got_in, "and the reader it held back has the lock once it gave up, though a reader held it all along");
    pthread_rwlock_unlock(&lock);
    pthread_rwlock_destroy(&lock);
}

/* ---- the refusals and the deadlines ---- */

static void *refusals_from_outside(void *arg) {
    struct timespec ts;
    int *out = arg;
    out[0] = pthread_rwlock_tryrdlock(&lock);
    out[1] = pthread_rwlock_trywrlock(&lock);
    deadline_in(&ts, 20);
    out[2] = pthread_rwlock_timedrdlock(&lock, &ts);
    deadline_in(&ts, 20);
    out[3] = pthread_rwlock_timedwrlock(&lock, &ts);
    return NULL;
}

static void refusals(void) {
    pthread_t t;
    int out[4] = {0};
    init_default(&lock);
    pthread_rwlock_wrlock(&lock);
    struct timespec ts;
    deadline_in(&ts, 20);
    CHECK(pthread_rwlock_wrlock(&lock) == EDEADLK && pthread_rwlock_rdlock(&lock) == EDEADLK && pthread_rwlock_timedwrlock(&lock, &ts) == EDEADLK,
          "the writer's own second lock of either kind is EDEADLK");
    CHECK(pthread_rwlock_trywrlock(&lock) == EBUSY && pthread_rwlock_tryrdlock(&lock) == EBUSY, "and its try is EBUSY");
    struct timespec bad = {0, 1000000000};
    CHECK(pthread_rwlock_timedwrlock(&lock, &bad) == EINVAL && pthread_rwlock_timedrdlock(&lock, &bad) == EINVAL,
          "a timed lock with too many nanoseconds is EINVAL");
    pthread_create(&t, NULL, refusals_from_outside, out);
    pthread_join(t, NULL);
    CHECK(out[0] == EBUSY && out[1] == EBUSY, "a written lock refuses a try of either kind");
    CHECK(out[2] == ETIMEDOUT && out[3] == ETIMEDOUT, "and a timed lock of either kind times out");
    CHECK(pthread_rwlock_unlock(&lock) == 0, "the writer lets go");
    CHECK(pthread_rwlock_tryrdlock(&lock) == 0 && pthread_rwlock_tryrdlock(&lock) == 0, "no writer waits: two read locks are had");
    CHECK(pthread_rwlock_trywrlock(&lock) == EBUSY, "and no write lock");
    pthread_rwlock_unlock(&lock);
    pthread_rwlock_unlock(&lock);
    CHECK(pthread_rwlock_trywrlock(&lock) == 0, "the readers gone, a write lock is had");
    pthread_rwlock_unlock(&lock);
    pthread_rwlock_destroy(&lock);
}

/* ---- many of both, so that a wake that is missing shows ---- */

#define ROUNDS 300
static long guarded_a, guarded_b;
static int torn;

static void *busy_reader(void *arg) {
    (void)arg;
    for (int i = 0; i < ROUNDS; i++) {
        pthread_rwlock_rdlock(&lock);
        if (guarded_a != guarded_b) __atomic_store_n(&torn, 1, __ATOMIC_SEQ_CST);
        pthread_rwlock_unlock(&lock);
    }
    return NULL;
}

static void *busy_writer(void *arg) {
    int timed = arg != NULL;
    for (int i = 0; i < ROUNDS; i++) {
        if (timed) {
            struct timespec ts;
            deadline_in(&ts, 1);
            if (pthread_rwlock_timedwrlock(&lock, &ts) != 0) pthread_rwlock_wrlock(&lock);
        } else {
            pthread_rwlock_wrlock(&lock);
        }
        guarded_a++;
        if ((i & 15) == 0) sched_yield();
        guarded_b++;
        pthread_rwlock_unlock(&lock);
    }
    return NULL;
}

static void mixed(int prefer_readers) {
    pthread_t r[4], w[3];
    pthread_rwlockattr_t a;
    pthread_rwlockattr_init(&a);
    pthread_rwlockattr_setkind_np(&a, prefer_readers ? PTHREAD_RWLOCK_PREFER_READER_NP : PTHREAD_RWLOCK_PREFER_WRITER_NONRECURSIVE_NP);
    pthread_rwlock_init(&lock, &a);
    guarded_a = guarded_b = 0;
    torn = 0;
    for (int i = 0; i < 4; i++) pthread_create(&r[i], NULL, busy_reader, NULL);
    for (int i = 0; i < 3; i++) pthread_create(&w[i], NULL, busy_writer, i == 0 ? (void *)1 : NULL);
    for (int i = 0; i < 4; i++) pthread_join(r[i], NULL);
    for (int i = 0; i < 3; i++) pthread_join(w[i], NULL);
    CHECK(!torn && guarded_a == 3 * ROUNDS && guarded_b == 3 * ROUNDS,
          prefer_readers ? "preferring readers: four readers and three writers all finish, and no reader sees half a write"
                         : "preferring writers: four readers and three writers all finish, and no reader sees half a write");
    pthread_rwlock_destroy(&lock);
}

int rwlock_test(void) {
    sem_init(&arrived, 0, 0);
    writer_first();
    reader_first();
    stream();
    unlock_order();
    timed_out_writer();
    refusals();
    mixed(0);
    mixed(1);
    printf("rwlock: %d failures\n", failures);
    return failures != 0;
}

#ifdef STANDALONE
int main(void) { return rwlock_test(); }
#endif
