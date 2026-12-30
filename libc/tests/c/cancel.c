// SGN4 (T56): `pthread_cancel` and what runs as a thread ends. A Linux host prints the same transcript (`scripts/posix_tests.py --cancel-c`,
// `cancel.expected`).
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <semaphore.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#define CHECK(x)                                                                \
    do {                                                                        \
        if (!(x)) {                                                             \
            printf("FAIL line %d: %s (errno %d)\n", __LINE__, #x, errno);       \
            fflush(stdout);                                                     \
            _exit(1);                                                           \
        }                                                                       \
    } while (0)

static char order[64];
static atomic_int ready, go;

static void note(void *c) {
    size_t n = strlen(order);
    order[n] = *(const char *)c;
    order[n + 1] = 0;
}

static void nap(int ms) {
    struct timespec t = {ms / 1000, (ms % 1000) * 1000000L};
    nanosleep(&t, 0);
}

static pthread_t start(void *(*f)(void *), void *arg) {
    pthread_t t;
    atomic_store(&ready, 0);
    order[0] = 0;
    CHECK(pthread_create(&t, 0, f, arg) == 0);
    while (!atomic_load(&ready))
        sched_yield();
    return t;
}

// Cancel `t`, join it and say what ran.
static void end(const char *what, pthread_t t) {
    nap(30);
    CHECK(pthread_cancel(t) == 0);
    void *r = 0;
    CHECK(pthread_join(t, &r) == 0);
    printf("%s: canceled %d, ran %s\n", what, r == PTHREAD_CANCELED, order);
}

static pthread_key_t key;
static void destroy(void *v) { note(v); }

static int fds[2];
static sem_t sem;
static pthread_mutex_t mutex = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cond = PTHREAD_COND_INITIALIZER;

static void unlock(void *m) {
    note("u");
    CHECK(pthread_mutex_unlock(m) == 0);
}

static void *blocked(void *arg) {
    long how = (long)arg;
    char c;
    CHECK(pthread_setspecific(key, "d") == 0);
    pthread_cleanup_push(note, "a");
    pthread_cleanup_push(note, "b");
    atomic_store(&ready, 1);
    if (how == 0)
        sleep(100);
    else if (how == 1)
        read(fds[0], &c, 1);
    else if (how == 2)
        sem_wait(&sem);
    else if (how == 3)
        pause();
    else if (how == 4) {
        CHECK(pthread_mutex_lock(&mutex) == 0);
        pthread_cleanup_push(unlock, &mutex);
        for (;;)
            pthread_cond_wait(&cond, &mutex);
        pthread_cleanup_pop(1);
    } else {
        for (;;)
            pthread_testcancel();
    }
    note("x");
    pthread_cleanup_pop(0);
    pthread_cleanup_pop(0);
    return 0;
}

static void *other(void *arg) {
    (void)arg;
    atomic_store(&ready, 1);
    while (!atomic_load(&go))
        nap(1);
    return (void *)7;
}

static pthread_t joined;
static void *joiner(void *arg) {
    (void)arg;
    atomic_store(&ready, 1);
    pthread_join(joined, 0);
    note("x");
    return 0;
}

static void *disabled(void *arg) {
    (void)arg;
    int old;
    CHECK(pthread_setcancelstate(PTHREAD_CANCEL_DISABLE, &old) == 0 && old == PTHREAD_CANCEL_ENABLE);
    atomic_store(&ready, 1);
    while (!atomic_load(&go))
        nap(1);
    nap(10);
    note("s");
    CHECK(pthread_setcancelstate(PTHREAD_CANCEL_ENABLE, 0) == 0);
    note("e");
    pthread_testcancel();
    note("x");
    return 0;
}

static void *asynchronous(void *arg) {
    (void)arg;
    pthread_cleanup_push(note, "a");
    CHECK(pthread_setcanceltype(PTHREAD_CANCEL_ASYNCHRONOUS, 0) == 0);
    atomic_store(&ready, 1);
    while (!atomic_load(&go)) {
    }
    pthread_cleanup_pop(0);
    return 0;
}

// Asynchronous while inside the library, in a `read` that never ends.
static void *asynchronous_read(void *arg) {
    (void)arg;
    char c;
    pthread_cleanup_push(note, "a");
    CHECK(pthread_setcanceltype(PTHREAD_CANCEL_ASYNCHRONOUS, 0) == 0);
    atomic_store(&ready, 1);
    CHECK(read(fds[0], &c, 1) == 1);
    pthread_cleanup_pop(0);
    return 0;
}

static void *self(void *arg) {
    (void)arg;
    atomic_store(&ready, 1);
    CHECK(pthread_cancel(pthread_self()) == 0);
    note("s");
    pthread_testcancel();
    note("x");
    return 0;
}

static void *exits(void *arg) {
    (void)arg;
    CHECK(pthread_setspecific(key, "d") == 0);
    pthread_cleanup_push(note, "a");
    pthread_cleanup_push(note, "b");
    pthread_cleanup_push(note, "c");
    atomic_store(&ready, 1);
    pthread_cleanup_pop(1);
    pthread_exit((void *)3);
    pthread_cleanup_pop(0);
    pthread_cleanup_pop(0);
    return 0;
}

static atomic_int rounds;
static pthread_key_t again;
static void keep(void *v) {
    atomic_fetch_add(&rounds, 1);
    pthread_setspecific(again, v);
}
static void *sets_again(void *arg) {
    (void)arg;
    CHECK(pthread_setspecific(again, "k") == 0);
    atomic_store(&ready, 1);
    return 0;
}

int cancel_test(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    CHECK(pthread_key_create(&key, destroy) == 0 && pthread_key_create(&again, keep) == 0);
    CHECK(pipe(fds) == 0 && sem_init(&sem, 0, 0) == 0);
    static const char *const names[] = {"sleep", "read", "sem_wait", "pause", "cond_wait", "testcancel"};
    for (long how = 0; how < 6; how++)
        end(names[how], start(blocked, (void *)how));
    CHECK(pthread_mutex_trylock(&mutex) == 0 && pthread_mutex_unlock(&mutex) == 0);
    printf("the mutex of a cancelled wait is free: 1\n");

    atomic_store(&go, 0);
    CHECK(pthread_create(&joined, 0, other, 0) == 0);
    pthread_t j = start(joiner, 0);
    end("join", j);
    atomic_store(&go, 1);
    void *r;
    CHECK(pthread_join(joined, &r) == 0);
    printf("its target is still joinable: %d\n", r == (void *)7);

    atomic_store(&go, 0);
    pthread_t t = start(disabled, 0);
    CHECK(pthread_cancel(t) == 0);
    atomic_store(&go, 1);
    CHECK(pthread_join(t, &r) == 0);
    printf("disabled: canceled %d, ran %s\n", r == PTHREAD_CANCELED, order);

    atomic_store(&go, 0);
    end("asynchronous, spinning", start(asynchronous, 0));
    end("asynchronous, in a read", start(asynchronous_read, 0));

    t = start(self, 0);
    CHECK(pthread_join(t, &r) == 0);
    printf("self: canceled %d, ran %s\n", r == PTHREAD_CANCELED, order);

    t = start(exits, 0);
    CHECK(pthread_join(t, &r) == 0);
    printf("pthread_exit: %d, ran %s\n", r == (void *)3, order);

    t = start(sets_again, 0);
    CHECK(pthread_join(t, &r) == 0);
    printf("a destructor that leaves a value is run 4 times: %d\n", atomic_load(&rounds) == 4);
    return 0;
}

#ifdef STANDALONE
int main(void) {
    return cancel_test();
}
#endif
