/* OF5: process-shared synchronisation in the C library: mutexes, condition variables, barriers, read-write locks and semaphores that two processes share (a `MAP_SHARED`
 * mapping inherited by a `fork` child, a named semaphore), robust mutexes (EOWNERDEAD, pthread_mutex_consistent, ENOTRECOVERABLE) and `pthread_cond_broadcast`. The same program
 * is built and run on the host (STANDALONE, `scripts/posix_tests.py --pshared`) and on the OS (`ctest pshared`): both print the lines of `pshared.expected`, which is what
 * a Linux host prints (the independent oracle; CI compares). Every check prints `ok: ...` or `FAIL: ...`; the last line counts the failures.
 * Nothing depends on timing: processes are ordered by pipes and by the shared words themselves. */
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <semaphore.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

/* the host this is checked on without barriers, robust mutexes or unnamed process-shared semaphores (Apple's) runs the rest */
#ifdef __APPLE__
#define PS_PARTIAL 1
#endif
#ifdef __APPLE__
/* (a stand-in so the rest runs there: Apple has no timed lock) */
static int pthread_mutex_timedlock(pthread_mutex_t *m, const struct timespec *abs) {
    for (;;) {
        int r = pthread_mutex_trylock(m);
        if (r != EBUSY) return r;
        struct timespec now;
        clock_gettime(CLOCK_REALTIME, &now);
        if (now.tv_sec > abs->tv_sec || (now.tv_sec == abs->tv_sec && now.tv_nsec >= abs->tv_nsec)) return ETIMEDOUT;
        usleep(1000);
    }
}
#endif

static int fails;
#define CHECK(c, text) do { if (c) printf("ok: %s\n", text); else { printf("FAIL: %s (line %d)\n", text, __LINE__); fails++; } } while (0)

#ifdef __riscv
/* the sizes of the OS's objects: the header's `sizeof` test (a program built against these headers keeps its layout) */
_Static_assert(sizeof(pthread_mutex_t) == 24, "pthread_mutex_t");
_Static_assert(sizeof(pthread_mutexattr_t) == 4, "pthread_mutexattr_t");
_Static_assert(sizeof(pthread_cond_t) == 16, "pthread_cond_t");
_Static_assert(sizeof(pthread_condattr_t) == 4, "pthread_condattr_t");
_Static_assert(sizeof(pthread_barrier_t) == 32, "pthread_barrier_t");
_Static_assert(sizeof(pthread_barrierattr_t) == 4, "pthread_barrierattr_t");
_Static_assert(sizeof(pthread_rwlock_t) == 16, "pthread_rwlock_t");
_Static_assert(sizeof(pthread_rwlockattr_t) == 4, "pthread_rwlockattr_t");
_Static_assert(sizeof(sem_t) == 32, "sem_t");
#endif

/* what the two processes share */
struct shared {
    pthread_mutex_t m;
    pthread_cond_t c;
#ifndef PS_PARTIAL
    pthread_barrier_t b;
#endif
    pthread_rwlock_t rw;
    sem_t sem;
    pthread_mutex_t robust;
    long counter;
    int flag;
    int waiting, woke, go;
    int phase[2];
    int serial;
    int state;
};
static struct shared *sh;

static void sleep_ms(int ms) {
    struct timespec t = {ms / 1000, (ms % 1000) * 1000000L};
    nanosleep(&t, NULL);
}

static void abs_in(struct timespec *t, int ms) {
    clock_gettime(CLOCK_REALTIME, t);
    t->tv_nsec += (long)ms * 1000000L;
    while (t->tv_nsec >= 1000000000L) { t->tv_nsec -= 1000000000L; t->tv_sec++; }
}

static int shared_attr(pthread_mutexattr_t *a) {
    pthread_mutexattr_init(a);
    return pthread_mutexattr_setpshared(a, PTHREAD_PROCESS_SHARED);
}

/* the exit status of a child (-1: it did not exit) */
static int reap(pid_t p) {
    int st = 0;
    if (waitpid(p, &st, 0) != p || !WIFEXITED(st)) return -1;
    return WEXITSTATUS(st);
}

static void attributes(void) {
    int v = -1;
    pthread_mutexattr_t ma;
    pthread_condattr_t ca;
    pthread_rwlockattr_t ra;
    pthread_mutexattr_init(&ma);
    pthread_condattr_init(&ca);
    pthread_rwlockattr_init(&ra);
    CHECK(pthread_mutexattr_getpshared(&ma, &v) == 0 && v == PTHREAD_PROCESS_PRIVATE, "a mutex attribute is private by default");
    CHECK(pthread_mutexattr_setpshared(&ma, PTHREAD_PROCESS_SHARED) == 0 && pthread_mutexattr_getpshared(&ma, &v) == 0 && v == PTHREAD_PROCESS_SHARED, "and shared when set");
    CHECK(pthread_mutexattr_setpshared(&ma, 7) == EINVAL, "a pshared value that is neither is EINVAL");
    CHECK(pthread_condattr_getpshared(&ca, &v) == 0 && v == PTHREAD_PROCESS_PRIVATE, "a condition attribute is private by default");
    CHECK(pthread_condattr_setpshared(&ca, PTHREAD_PROCESS_SHARED) == 0 && pthread_condattr_getpshared(&ca, &v) == 0 && v == PTHREAD_PROCESS_SHARED, "and shared when set");
    CHECK(pthread_condattr_setpshared(&ca, 7) == EINVAL, "a bad condition pshared value is EINVAL");
    CHECK(pthread_rwlockattr_getpshared(&ra, &v) == 0 && v == PTHREAD_PROCESS_PRIVATE, "a read-write lock attribute is private by default");
    CHECK(pthread_rwlockattr_setpshared(&ra, PTHREAD_PROCESS_SHARED) == 0 && pthread_rwlockattr_getpshared(&ra, &v) == 0 && v == PTHREAD_PROCESS_SHARED, "and shared when set");
    CHECK(pthread_rwlockattr_setpshared(&ra, 7) == EINVAL, "a bad read-write lock pshared value is EINVAL");
#ifndef PS_PARTIAL
    pthread_barrierattr_t ba;
    pthread_barrierattr_init(&ba);
    CHECK(pthread_barrierattr_getpshared(&ba, &v) == 0 && v == PTHREAD_PROCESS_PRIVATE, "a barrier attribute is private by default");
    CHECK(pthread_barrierattr_setpshared(&ba, PTHREAD_PROCESS_SHARED) == 0 && pthread_barrierattr_getpshared(&ba, &v) == 0 && v == PTHREAD_PROCESS_SHARED, "and shared when set");
    CHECK(pthread_barrierattr_setpshared(&ba, 7) == EINVAL, "a bad barrier pshared value is EINVAL");
    pthread_barrier_t b;
    CHECK(pthread_barrier_init(&b, NULL, 0) == EINVAL, "a barrier of no threads is EINVAL");
    pthread_mutexattr_t ra2;
    pthread_mutexattr_init(&ra2);
    CHECK(pthread_mutexattr_getrobust(&ra2, &v) == 0 && v == PTHREAD_MUTEX_STALLED, "a mutex is stalled (not robust) by default");
    CHECK(pthread_mutexattr_setrobust(&ra2, PTHREAD_MUTEX_ROBUST) == 0 && pthread_mutexattr_getrobust(&ra2, &v) == 0 && v == PTHREAD_MUTEX_ROBUST, "and robust when set");
    CHECK(pthread_mutexattr_setrobust(&ra2, 7) == EINVAL, "a bad robust value is EINVAL");
    CHECK(pthread_mutexattr_getprotocol(&ra2, &v) == 0 && v == PTHREAD_PRIO_NONE, "the protocol is none by default");
    CHECK(pthread_mutexattr_setprotocol(&ra2, PTHREAD_PRIO_INHERIT) == 0 && pthread_mutexattr_getprotocol(&ra2, &v) == 0 && v == PTHREAD_PRIO_INHERIT, "and priority inheritance when set");
#endif
}

/* a condition variable's clock (T334): a timed wait is against the clock its attribute names */
static void condition_clock(void) {
    pthread_condattr_t ca;
    pthread_cond_t c;
    pthread_mutex_t m = PTHREAD_MUTEX_INITIALIZER;
    clockid_t id = -1;
    struct timespec t, now;
    pthread_condattr_init(&ca);
    CHECK(pthread_condattr_getclock(&ca, &id) == 0 && id == CLOCK_REALTIME, "a condition attribute's clock is CLOCK_REALTIME by default");
    CHECK(pthread_condattr_setclock(&ca, CLOCK_PROCESS_CPUTIME_ID) == EINVAL, "a CPU-time clock is EINVAL");
    CHECK(pthread_condattr_setclock(&ca, CLOCK_MONOTONIC) == 0 && pthread_condattr_setpshared(&ca, PTHREAD_PROCESS_SHARED) == 0
          && pthread_condattr_getclock(&ca, &id) == 0 && id == CLOCK_MONOTONIC, "CLOCK_MONOTONIC is set, and stays when the attribute is shared");
    pthread_cond_init(&c, &ca);
    pthread_mutex_lock(&m);
    clock_gettime(CLOCK_MONOTONIC, &t);
    t.tv_nsec += 20 * 1000000;
    if (t.tv_nsec >= 1000000000) { t.tv_sec++; t.tv_nsec -= 1000000000; }
    int rc;
    while ((rc = pthread_cond_timedwait(&c, &m, &t)) == 0) {}
    clock_gettime(CLOCK_MONOTONIC, &now);
    CHECK(rc == ETIMEDOUT && (now.tv_sec > t.tv_sec || (now.tv_sec == t.tv_sec && now.tv_nsec >= t.tv_nsec)), "a timed wait ends at its monotonic time");
    t.tv_nsec = 1000000000;
    CHECK(pthread_cond_timedwait(&c, &m, &t) == EINVAL && pthread_mutex_unlock(&m) == 0, "a time of too many nanoseconds is EINVAL, with the mutex held");
    pthread_cond_destroy(&c);
    pthread_condattr_destroy(&ca);
}

/* a shared mutex between a process and its child */
static void shared_mutex(void) {
    pthread_mutexattr_t a;
    CHECK(shared_attr(&a) == 0 && pthread_mutex_init(&sh->m, &a) == 0, "a shared mutex is made");
    sh->counter = 0;
    pid_t p = fork();
    if (p == 0) {
        for (int i = 0; i < 2000; i++) {
            pthread_mutex_lock(&sh->m);
            long c = sh->counter;
            sh->counter = c + 1;
            pthread_mutex_unlock(&sh->m);
        }
        _exit(0);
    }
    for (int i = 0; i < 2000; i++) {
        pthread_mutex_lock(&sh->m);
        long c = sh->counter;
        sh->counter = c + 1;
        pthread_mutex_unlock(&sh->m);
    }
    CHECK(reap(p) == 0 && sh->counter == 4000, "a shared mutex keeps two processes' increments exact");

    /* the child holds it: a try fails, a timed lock times out, and a lock waits for it to be let go */
    int up[2], down[2];
    if (pipe(up) || pipe(down)) { CHECK(0, "pipes"); return; }
    sh->flag = 0;
    p = fork();
    if (p == 0) {
        char c;
        pthread_mutex_lock(&sh->m);
        write(up[1], "a", 1);
        read(down[0], &c, 1); /* the parent has seen the try and the timeout */
        sleep_ms(50);
        sh->flag = 1;
        pthread_mutex_unlock(&sh->m);
        _exit(0);
    }
    char c;
    read(up[0], &c, 1);
    CHECK(pthread_mutex_trylock(&sh->m) == EBUSY, "trylock of a shared mutex another process holds is EBUSY");
    struct timespec t;
    abs_in(&t, 30);
    CHECK(pthread_mutex_timedlock(&sh->m, &t) == ETIMEDOUT, "a timed lock of it times out");
    write(down[1], "b", 1);
    CHECK(pthread_mutex_lock(&sh->m) == 0 && sh->flag == 1, "a lock waits until the other process lets go");
    pthread_mutex_unlock(&sh->m);
    CHECK(reap(p) == 0, "and that process ends cleanly");
    close(up[0]); close(up[1]); close(down[0]); close(down[1]);
}

/* a shared condition variable: one process signals, the other waits */
static void shared_condition(void) {
    pthread_mutexattr_t ma;
    pthread_condattr_t ca;
    shared_attr(&ma);
    pthread_condattr_init(&ca);
    pthread_condattr_setpshared(&ca, PTHREAD_PROCESS_SHARED);
    pthread_mutex_init(&sh->m, &ma);
    pthread_cond_init(&sh->c, &ca);
    sh->flag = 0;
    pid_t p = fork();
    if (p == 0) {
        sleep_ms(30);
        pthread_mutex_lock(&sh->m);
        sh->flag = 1;
        pthread_cond_signal(&sh->c);
        pthread_mutex_unlock(&sh->m);
        _exit(0);
    }
    pthread_mutex_lock(&sh->m);
    while (!sh->flag) pthread_cond_wait(&sh->c, &sh->m);
    pthread_mutex_unlock(&sh->m);
    CHECK(sh->flag == 1 && reap(p) == 0, "a signal in one process wakes a wait in another");
    struct timespec t;
    pthread_mutex_lock(&sh->m);
    abs_in(&t, 30);
    int r = pthread_cond_timedwait(&sh->c, &sh->m, &t);
    pthread_mutex_unlock(&sh->m);
    CHECK(r == ETIMEDOUT, "a timed wait on a shared condition variable times out");
}

static void *waiter(void *arg) {
    (void)arg;
    pthread_mutex_lock(&sh->m);
    sh->waiting++;
    while (!sh->go) pthread_cond_wait(&sh->c, &sh->m);
    sh->woke++;
    pthread_mutex_unlock(&sh->m);
    return NULL;
}

/* a broadcast from one process wakes the threads of another: the woken wake one after another as the mutex is let go (the requeue). `hold`: the broadcaster
 * holds the mutex while it broadcasts (the sleepers are moved onto a word that says "locked"), or has let it go (onto a free one). Returns whether all three ran. */
static int shared_broadcast_run(int hold) {
    pthread_mutexattr_t ma;
    pthread_condattr_t ca;
    shared_attr(&ma);
    pthread_condattr_init(&ca);
    pthread_condattr_setpshared(&ca, PTHREAD_PROCESS_SHARED);
    pthread_mutex_init(&sh->m, &ma);
    pthread_cond_init(&sh->c, &ca);
    sh->waiting = sh->woke = sh->go = 0;
    pid_t p = fork();
    if (p == 0) {
        pthread_t t[3];
        for (int i = 0; i < 3; i++) pthread_create(&t[i], NULL, waiter, NULL);
        for (int i = 0; i < 3; i++) pthread_join(t[i], NULL);
        _exit(sh->woke == 3 ? 0 : 1);
    }
    for (;;) {
        pthread_mutex_lock(&sh->m);
        int n = sh->waiting;
        pthread_mutex_unlock(&sh->m);
        if (n == 3) break;
        sleep_ms(5);
    }
    /* (all three are in the wait once the mutex can be had with the count at three) */
    pthread_mutex_lock(&sh->m);
    sh->go = 1;
    if (hold) {
        pthread_cond_broadcast(&sh->c);
        sleep_ms(20);
        pthread_mutex_unlock(&sh->m);
    } else {
        pthread_mutex_unlock(&sh->m);
        pthread_cond_broadcast(&sh->c);
    }
    int code = reap(p);
    return code == 0 && sh->woke == 3;
}

static void shared_broadcast(void) {
    CHECK(shared_broadcast_run(1), "a broadcast from one process, mutex held, wakes three waiting threads of another");
    CHECK(shared_broadcast_run(0), "and so does one that has let the mutex go");
}

/* a private condition variable and mutex: a broadcast wakes every waiter, with the mutex held or let go first */
static pthread_mutex_t pm = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t pc = PTHREAD_COND_INITIALIZER;
static int p_waiting, p_woke, p_go;

static void *private_waiter(void *arg) {
    (void)arg;
    pthread_mutex_lock(&pm);
    p_waiting++;
    while (!p_go) pthread_cond_wait(&pc, &pm);
    p_woke++;
    pthread_mutex_unlock(&pm);
    return NULL;
}

static int private_broadcast_run(int hold) {
    pthread_t t[4];
    p_waiting = p_woke = p_go = 0;
    for (int i = 0; i < 4; i++) pthread_create(&t[i], NULL, private_waiter, NULL);
    for (;;) {
        pthread_mutex_lock(&pm);
        int n = p_waiting;
        pthread_mutex_unlock(&pm);
        if (n == 4) break;
        sleep_ms(5);
    }
    pthread_mutex_lock(&pm);
    p_go = 1;
    if (hold) {
        pthread_cond_broadcast(&pc);
        pthread_mutex_unlock(&pm);
    } else {
        pthread_mutex_unlock(&pm);
        pthread_cond_broadcast(&pc);
    }
    for (int i = 0; i < 4; i++) pthread_join(t[i], NULL);
    return p_woke == 4;
}

static void private_broadcast(void) {
    CHECK(private_broadcast_run(1), "a private broadcast under the mutex wakes four waiting threads");
    CHECK(private_broadcast_run(0), "and so does one after the mutex is let go");
    /* a broadcast and a signal with no waiter do nothing */
    CHECK(pthread_cond_broadcast(&pc) == 0 && pthread_cond_signal(&pc) == 0, "a broadcast and a signal with no waiter succeed");
}

#ifndef PS_PARTIAL
static void shared_barrier(void) {
    pthread_barrierattr_t ba;
    pthread_barrierattr_init(&ba);
    pthread_barrierattr_setpshared(&ba, PTHREAD_PROCESS_SHARED);
    CHECK(pthread_barrier_init(&sh->b, &ba, 2) == 0, "a shared barrier of two is made");
    sh->phase[0] = sh->phase[1] = -1;
    sh->serial = 0;
    pid_t p = fork();
    int me = p == 0;
    int bad = 0;
    for (int round = 0; round < 3; round++) {
        sh->phase[me] = round;
        int r = pthread_barrier_wait(&sh->b);
        if (r == PTHREAD_BARRIER_SERIAL_THREAD) __atomic_fetch_add(&sh->serial, 1, __ATOMIC_SEQ_CST);
        else if (r != 0) bad++;
        if (sh->phase[1 - me] != round) bad++;
        r = pthread_barrier_wait(&sh->b); /* (neither goes on to the next round's store before both have looked) */
        if (r == PTHREAD_BARRIER_SERIAL_THREAD) __atomic_fetch_add(&sh->serial, 1, __ATOMIC_SEQ_CST);
        else if (r != 0) bad++;
    }
    if (p == 0) _exit(bad);
    CHECK(reap(p) == 0 && bad == 0, "a shared barrier holds two processes in step for three rounds");
    CHECK(sh->serial == 6, "and one of the two gets the serial thread value at each wait");
    CHECK(pthread_barrier_destroy(&sh->b) == 0, "the barrier is destroyed once both have left it");
}
#endif

static void shared_rwlock(void) {
    pthread_rwlockattr_t ra;
    pthread_rwlockattr_init(&ra);
    pthread_rwlockattr_setpshared(&ra, PTHREAD_PROCESS_SHARED);
    CHECK(pthread_rwlock_init(&sh->rw, &ra) == 0, "a shared read-write lock is made");
    int up[2], down[2];
    if (pipe(up) || pipe(down)) { CHECK(0, "pipes"); return; }
    pid_t p = fork();
    if (p == 0) {
        char c;
        int bad = 0;
        pthread_rwlock_rdlock(&sh->rw);
        write(up[1], "a", 1);
        read(down[0], &c, 1); /* the parent has read-locked it too and failed to write-lock it */
        pthread_rwlock_unlock(&sh->rw);
        write(up[1], "b", 1);
        read(down[0], &c, 1); /* the parent holds it for writing */
        if (pthread_rwlock_tryrdlock(&sh->rw) != EBUSY) bad++;
        if (pthread_rwlock_trywrlock(&sh->rw) != EBUSY) bad++;
        write(up[1], "c", 1);
        read(down[0], &c, 1);
        if (pthread_rwlock_rdlock(&sh->rw) != 0) bad++; /* waits for the writer to let go */
        pthread_rwlock_unlock(&sh->rw);
        _exit(bad);
    }
    char c;
    read(up[0], &c, 1);
    CHECK(pthread_rwlock_tryrdlock(&sh->rw) == 0, "two processes hold a shared read lock together");
    CHECK(pthread_rwlock_trywrlock(&sh->rw) == EBUSY, "and a writer is refused while they do");
    pthread_rwlock_unlock(&sh->rw);
    write(down[1], "x", 1);
    read(up[0], &c, 1); /* the child has let go */
    CHECK(pthread_rwlock_wrlock(&sh->rw) == 0, "a write lock is had once the readers are gone");
    write(down[1], "y", 1);
    read(up[0], &c, 1); /* the child has been refused */
    write(down[1], "z", 1); /* the child waits for the write lock */
    sleep_ms(30);
    pthread_rwlock_unlock(&sh->rw);
    CHECK(reap(p) == 0, "the other process was refused while it was written and read once it was let go");
    close(up[0]); close(up[1]); close(down[0]); close(down[1]);
}

#ifndef PS_PARTIAL
static void shared_semaphore(void) {
    CHECK(sem_init(&sh->sem, 1, 0) == 0, "sem_init with pshared set succeeds");
    pid_t p = fork();
    if (p == 0) {
        for (int i = 0; i < 5; i++) {
            sleep_ms(5);
            sem_post(&sh->sem);
        }
        _exit(0);
    }
    int ok = 1;
    for (int i = 0; i < 5; i++) ok &= sem_wait(&sh->sem) == 0;
    int v = -1;
    CHECK(ok && reap(p) == 0 && sem_getvalue(&sh->sem, &v) == 0 && v == 0, "five posts in the child are five waits in the parent");
    CHECK(sem_trywait(&sh->sem) == -1 && errno == EAGAIN, "a semaphore at zero is EAGAIN to trywait");
    struct timespec t;
    abs_in(&t, 20);
    CHECK(sem_timedwait(&sh->sem, &t) == -1 && errno == ETIMEDOUT, "and times out");
    /* the parent posts and the child waits */
    p = fork();
    if (p == 0) {
        _exit(sem_wait(&sh->sem) == 0 && sem_wait(&sh->sem) == 0 ? 0 : 1);
    }
    sleep_ms(20);
    sem_post(&sh->sem);
    sem_post(&sh->sem);
    CHECK(reap(p) == 0, "two posts in the parent are two waits in the child");
}

static void named_semaphore(void) {
    sem_unlink("/of5_pshared");
    errno = 0;
    CHECK(sem_open("/of5_pshared", 0) == SEM_FAILED && errno == ENOENT, "a name nobody made is ENOENT");
    sem_t *s = sem_open("/of5_pshared", O_CREAT | O_EXCL, 0600, 0);
    CHECK(s != SEM_FAILED, "a named semaphore is made");
    errno = 0;
    CHECK(sem_open("/of5_pshared", O_CREAT | O_EXCL, 0600, 0) == SEM_FAILED && errno == EEXIST, "O_EXCL on a name that exists is EEXIST");
    sem_t *again = sem_open("/of5_pshared", 0);
    CHECK(again == s, "the same name in one process is the same semaphore");
    pid_t p = fork();
    if (p == 0) {
        sem_t *c = sem_open("/of5_pshared", 0);
        if (c == SEM_FAILED) _exit(2);
        for (int i = 0; i < 3; i++) sem_post(c);
        sem_close(c);
        _exit(0);
    }
    int ok = 1;
    for (int i = 0; i < 3; i++) ok &= sem_wait(s) == 0;
    CHECK(ok && reap(p) == 0, "posts through the name in the child are waits in the parent");
    CHECK(sem_close(again) == 0 && sem_close(s) == 0, "both opens are closed");
    CHECK(sem_unlink("/of5_pshared") == 0, "the name is removed");
    errno = 0;
    CHECK(sem_open("/of5_pshared", 0) == SEM_FAILED && errno == ENOENT, "and no longer found");
    errno = 0;
    CHECK(sem_unlink("/of5_pshared") == -1 && errno == ENOENT, "removing it again is ENOENT");
    /* a name made by one open and found by another after the first is closed keeps its count */
    s = sem_open("/of5_pshared", O_CREAT, 0600, 2);
    sem_post(s);
    sem_close(s);
    s = sem_open("/of5_pshared", 0);
    int v = -1;
    CHECK(s != SEM_FAILED && sem_getvalue(s, &v) == 0 && v == 3, "a semaphore keeps its count while it has a name");
    sem_close(s);
    sem_unlink("/of5_pshared");
}

/* robust mutexes */
static void *dies_holding(void *arg) {
    pthread_mutex_lock((pthread_mutex_t *)arg);
    sh->state = 7;
    return NULL; /* (the thread ends holding it) */
}

static void robust(void) {
    pthread_mutexattr_t a;
    shared_attr(&a);
    pthread_mutexattr_setrobust(&a, PTHREAD_MUTEX_ROBUST);
    CHECK(pthread_mutex_init(&sh->robust, &a) == 0, "a robust shared mutex is made");
    CHECK(pthread_mutex_consistent(&sh->robust) == EINVAL, "consistent on a mutex nobody died holding is EINVAL");
    /* a process dies holding it: the next lock says so, and the state is repaired */
    pid_t p = fork();
    if (p == 0) {
        pthread_mutex_lock(&sh->robust);
        sh->state = 1;
        _exit(0);
    }
    reap(p);
    int r = pthread_mutex_lock(&sh->robust);
    CHECK(r == EOWNERDEAD && sh->state == 1, "the lock of a mutex whose owner died is EOWNERDEAD, and the lock is held");
    CHECK(pthread_mutex_consistent(&sh->robust) == 0, "it is made consistent");
    sh->state = 2;
    CHECK(pthread_mutex_unlock(&sh->robust) == 0 && pthread_mutex_lock(&sh->robust) == 0 && sh->state == 2, "and then works as any mutex");
    CHECK(pthread_mutex_unlock(&sh->robust) == 0, "it is let go");
    /* an owner dies and another process is already waiting for it */
    int up[2];
    if (pipe(up)) { CHECK(0, "a pipe"); return; }
    p = fork();
    if (p == 0) {
        pthread_mutex_lock(&sh->robust);
        write(up[1], "a", 1);
        sleep_ms(60);
        _exit(0);
    }
    char c;
    read(up[0], &c, 1);
    r = pthread_mutex_lock(&sh->robust); /* waits for it, and is woken by its death */
    CHECK(r == EOWNERDEAD, "a waiter is woken with EOWNERDEAD when the owner dies");
    reap(p);
    pthread_mutex_consistent(&sh->robust);
    pthread_mutex_unlock(&sh->robust);
    close(up[0]); close(up[1]);
    /* unlocked while inconsistent: no one gets it again */
    p = fork();
    if (p == 0) {
        pthread_mutex_lock(&sh->robust);
        _exit(0);
    }
    reap(p);
    r = pthread_mutex_lock(&sh->robust);
    CHECK(r == EOWNERDEAD, "an owner died holding it again");
    CHECK(pthread_mutex_unlock(&sh->robust) == 0, "it is unlocked without being made consistent");
    CHECK(pthread_mutex_lock(&sh->robust) == ENOTRECOVERABLE, "and a lock of it is ENOTRECOVERABLE");
    CHECK(pthread_mutex_trylock(&sh->robust) == ENOTRECOVERABLE, "as is a trylock");
    /* a thread of one process that ends holding a private robust mutex, and a trylock that finds the owner dead */
    pthread_mutex_t m;
    pthread_mutexattr_t pa;
    pthread_mutexattr_init(&pa);
    pthread_mutexattr_setrobust(&pa, PTHREAD_MUTEX_ROBUST);
    pthread_mutex_init(&m, &pa);
    pthread_t t;
    sh->state = 0;
    pthread_create(&t, NULL, dies_holding, &m);
    pthread_join(t, NULL);
    CHECK(sh->state == 7 && pthread_mutex_trylock(&m) == EOWNERDEAD, "a trylock of a robust mutex whose owning thread ended is EOWNERDEAD");
    CHECK(pthread_mutex_consistent(&m) == 0 && pthread_mutex_unlock(&m) == 0 && pthread_mutex_trylock(&m) == 0 && pthread_mutex_unlock(&m) == 0, "and the mutex works again once it is made consistent");
    pthread_mutexattr_t ea;
    pthread_mutexattr_init(&ea);
    pthread_mutexattr_setrobust(&ea, PTHREAD_MUTEX_ROBUST);
    pthread_mutexattr_settype(&ea, PTHREAD_MUTEX_ERRORCHECK);
    pthread_mutex_t e;
    pthread_mutex_init(&e, &ea);
    CHECK(pthread_mutex_unlock(&e) == EPERM, "unlocking a robust mutex that is not held is EPERM");
    pthread_mutex_lock(&e);
    CHECK(pthread_mutex_lock(&e) == EDEADLK, "an error-checking robust mutex locked twice is EDEADLK");
    pthread_mutex_unlock(&e);
}

/* a priority-inheritance mutex excludes threads as any mutex does */
static pthread_mutex_t pi;
static long pi_counter;
static void *pi_adder(void *arg) {
    (void)arg;
    for (int i = 0; i < 500; i++) {
        pthread_mutex_lock(&pi);
        long c = pi_counter;
        pi_counter = c + 1;
        pthread_mutex_unlock(&pi);
    }
    return NULL;
}
static void inheritance(void) {
    pthread_mutexattr_t a;
    pthread_mutexattr_init(&a);
    pthread_mutexattr_setprotocol(&a, PTHREAD_PRIO_INHERIT);
    pthread_mutex_init(&pi, &a);
    pthread_t t[3];
    for (int i = 0; i < 3; i++) pthread_create(&t[i], NULL, pi_adder, NULL);
    for (int i = 0; i < 3; i++) pthread_join(t[i], NULL);
    CHECK(pi_counter == 1500, "a priority-inheritance mutex keeps three threads' increments exact");
}
#endif

/* a condition variable may be destroyed (and its memory reused) as soon as the threads a broadcast woke have been woken: they touch it no more once they leave the wait, so
 * what is left in it after the destroy stays what the caller put there. `hold`: broadcast under the mutex. */
struct cd {
    pthread_mutex_t m;
    pthread_cond_t c;
    int waiting, go, woke;
};

static void *cd_waiter(void *arg) {
    struct cd *d = arg;
    pthread_mutex_lock(&d->m);
    d->waiting++;
    while (!d->go) pthread_cond_wait(&d->c, &d->m);
    d->woke++;
    pthread_mutex_unlock(&d->m);
    return NULL;
}

static int cond_destroy_run(int shared, int hold) {
    struct cd *d = calloc(1, sizeof *d);
    pthread_condattr_t ca;
    pthread_mutexattr_t ma;
    pthread_condattr_init(&ca);
    pthread_mutexattr_init(&ma);
    if (shared) {
        pthread_condattr_setpshared(&ca, PTHREAD_PROCESS_SHARED);
        pthread_mutexattr_setpshared(&ma, PTHREAD_PROCESS_SHARED);
    }
    pthread_mutex_init(&d->m, &ma);
    pthread_cond_init(&d->c, &ca);
    pthread_t t[3];
    for (int i = 0; i < 3; i++) pthread_create(&t[i], NULL, cd_waiter, d);
    for (;;) {
        pthread_mutex_lock(&d->m);
        int n = d->waiting;
        pthread_mutex_unlock(&d->m);
        if (n == 3) break;
        sleep_ms(5);
    }
    pthread_mutex_lock(&d->m);
    d->go = 1;
    if (hold) {
        pthread_cond_broadcast(&d->c);
        pthread_mutex_unlock(&d->m);
    } else {
        pthread_mutex_unlock(&d->m);
        pthread_cond_broadcast(&d->c);
    }
    int rc = pthread_cond_destroy(&d->c);
    memset(&d->c, 0, sizeof d->c);
    for (int i = 0; i < 3; i++) pthread_join(t[i], NULL);
    char zero[sizeof d->c] = {0};
    int clean = memcmp(&d->c, zero, sizeof zero) == 0;
    int ok = rc == 0 && clean && d->woke == 3;
    free(d);
    return ok;
}

static void cond_destroy(void) {
    CHECK(cond_destroy_run(0, 1), "a private condition variable is destroyed right after a broadcast under the mutex");
    CHECK(cond_destroy_run(0, 0), "and right after one with the mutex let go");
    CHECK(cond_destroy_run(1, 1), "a shared one is destroyed right after a broadcast under the mutex");
    CHECK(cond_destroy_run(1, 0), "and right after one with the mutex let go");
}

#ifndef PS_PARTIAL
/* a robust mutex whose owner dies with two processes queued for it: one of them gets EOWNERDEAD, repairs it and lets go, and the other then gets it as any lock */
static void robust_two_waiters(void) {
    pthread_mutexattr_t a;
    shared_attr(&a);
    pthread_mutexattr_setrobust(&a, PTHREAD_MUTEX_ROBUST);
    pthread_mutex_init(&sh->robust, &a);
    int held[2], go[2], ready[2];
    if (pipe(held) || pipe(go) || pipe(ready)) { CHECK(0, "pipes"); return; }
    pid_t holder = fork();
    if (holder == 0) {
        pthread_mutex_lock(&sh->robust);
        write(held[1], "h", 1);
        char c;
        read(go[0], &c, 1);
        _exit(0); /* (dies holding it) */
    }
    char c;
    read(held[0], &c, 1);
    pid_t w[2];
    for (int i = 0; i < 2; i++) {
        w[i] = fork();
        if (w[i] == 0) {
            write(ready[1], "r", 1);
            int r = pthread_mutex_lock(&sh->robust);
            if (r == EOWNERDEAD) {
                pthread_mutex_consistent(&sh->robust);
                pthread_mutex_unlock(&sh->robust);
                _exit(10);
            }
            if (r == 0) {
                pthread_mutex_unlock(&sh->robust);
                _exit(11);
            }
            _exit(20);
        }
    }
    read(ready[0], &c, 1);
    read(ready[0], &c, 1);
    sleep_ms(60);
    write(go[1], "g", 1);
    int a0 = reap(w[0]), a1 = reap(w[1]);
    reap(holder);
    CHECK((a0 == 10 && a1 == 11) || (a0 == 11 && a1 == 10), "of two processes queued for a robust mutex whose owner dies, one gets EOWNERDEAD and the other the lock");
    CHECK(pthread_mutex_lock(&sh->robust) == 0 && pthread_mutex_unlock(&sh->robust) == 0, "and it is a working mutex afterwards");
    for (int i = 0; i < 2; i++) { close(held[i]); close(go[i]); close(ready[i]); }
}

/* a process-shared object in ordinary memory (a global, in a process that has forked: its pages are copies, not a shared mapping) works among the process's own threads,
 * and its timed waits time out */
static sem_t gsem;
static pthread_mutex_t gmutex;
static pthread_cond_t gcond;
static int gflag;

static void *global_poster(void *arg) {
    (void)arg;
    sleep_ms(20);
    sem_post(&gsem);
    pthread_mutex_lock(&gmutex);
    sleep_ms(20);
    gflag = 1;
    pthread_cond_signal(&gcond);
    pthread_mutex_unlock(&gmutex);
    return NULL;
}

static void shared_objects_in_private_memory(void) {
    pid_t p = fork();
    if (p == 0) _exit(0);
    reap(p);
    pthread_mutexattr_t ma;
    pthread_condattr_t ca;
    shared_attr(&ma);
    pthread_condattr_init(&ca);
    pthread_condattr_setpshared(&ca, PTHREAD_PROCESS_SHARED);
    pthread_mutex_init(&gmutex, &ma);
    pthread_cond_init(&gcond, &ca);
    sem_init(&gsem, 1, 0);
    struct timespec t;
    abs_in(&t, 30);
    CHECK(sem_timedwait(&gsem, &t) == -1 && errno == ETIMEDOUT, "a timed wait on a shared semaphore in ordinary memory times out");
    pthread_t th;
    pthread_create(&th, NULL, global_poster, NULL);
    CHECK(sem_wait(&gsem) == 0, "a post from another thread wakes a wait on it");
    pthread_mutex_lock(&gmutex);
    while (!gflag) pthread_cond_wait(&gcond, &gmutex);
    CHECK(gflag == 1, "and a signal wakes a wait on a shared condition variable in ordinary memory");
    abs_in(&t, 30);
    CHECK(pthread_cond_timedwait(&gcond, &gmutex, &t) == ETIMEDOUT, "whose timed wait times out");
    pthread_mutex_unlock(&gmutex);
    pthread_join(th, NULL);
}
#endif

int pshared_test(void) {
    sh = mmap(NULL, sizeof *sh, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (sh == MAP_FAILED) {
        printf("FAIL: no shared memory\n");
        return 1;
    }
    memset(sh, 0, sizeof *sh);
    attributes();
    condition_clock();
    shared_mutex();
    shared_condition();
    shared_broadcast();
    private_broadcast();
    cond_destroy();
    shared_rwlock();
#ifndef PS_PARTIAL
    shared_barrier();
    shared_semaphore();
    named_semaphore();
    robust();
    robust_two_waiters();
    shared_objects_in_private_memory();
    inheritance();
#endif
    printf("pshared: %d failures\n", fails);
    return fails != 0;
}

#ifdef STANDALONE
int main(void) {
    return pshared_test();
}
#endif
