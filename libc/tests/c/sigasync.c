// SGN4: a signal reaches a thread wherever it is. `run` prints a transcript that a Linux host prints too (`scripts/posix_tests.py
// --sigasync-c`, `sigasync.expected`); `spin`, `two` and `gap` are the suite's (`gap` widens, with a hook of this library's, the time between a
// thread's look for signals and its sleep).
#define _GNU_SOURCE
#include <search.h>
#include <setjmp.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/select.h>
#include <sys/signalfd.h>
#include <time.h>
#include <unistd.h>
#include <sys/wait.h>
#include <sys/resource.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/timerfd.h>
#include <sys/eventfd.h>
#include <sys/un.h>
#include <stddef.h>

#ifndef STANDALONE
extern void __os_sleep_gap(volatile int *entered, int ms);
extern void __os_word_gap(volatile int *entered, int ms);
extern void __os_leave_gap(volatile int *entered, int ms, int sig);
extern void __os_pend_quietly(int sig);
extern void __os_timer_hold(unsigned long long ms);
extern void tdestroy(void *root, void (*free_node)(void *));
extern uint64_t __os_test_debug_stat(uint64_t which, uint64_t arg);
extern int __os_test_refuse_library_thread(int watchdog);
#endif

#define CHECK(x)                                                                \
    do {                                                                        \
        if (!(x)) {                                                             \
            printf("FAIL line %d: %s (errno %d)\n", __LINE__, #x, errno);       \
            fflush(stdout);                                                     \
            _exit(1);                                                           \
        }                                                                       \
    } while (0)

static atomic_int runs, usr1s, usr2s, ready, stop_spinning;
static pthread_t ran_on;

static void handler(int sig) {
    ran_on = pthread_self();
    if (sig == SIGUSR1)
        atomic_fetch_add(&usr1s, 1);
    if (sig == SIGUSR2)
        atomic_fetch_add(&usr2s, 1);
    atomic_fetch_add(&runs, 1);
}

static void catch(int sig, int flags) {
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_handler = handler;
    a.sa_flags = flags;
    sigemptyset(&a.sa_mask);
    CHECK(sigaction(sig, &a, 0) == 0);
}

static void block(int how, int sig) {
    sigset_t s;
    sigemptyset(&s);
    sigaddset(&s, sig);
    CHECK(pthread_sigmask(how, &s, 0) == 0);
}

static void nap(int ms) {
    struct timespec t = {ms / 1000, (ms % 1000) * 1000000L};
    while (nanosleep(&t, &t) != 0 && errno == EINTR) {
    }
}

// A thread that computes and calls nothing until it is told.
static void *spinner(void *arg) {
    (void)arg;
    atomic_store(&ready, 1);
    while (!atomic_load(&stop_spinning)) {
    }
    return 0;
}

static pthread_t start(void *(*f)(void *), void *arg) {
    pthread_t t;
    atomic_store(&ready, 0);
    CHECK(pthread_create(&t, 0, f, arg) == 0);
    while (!atomic_load(&ready))
        sched_yield();
    return t;
}

static void spin(void) {
    catch(SIGUSR1, 0);
    atomic_store(&stop_spinning, 0);
    int before = atomic_load(&usr1s);
    pthread_t t = start(spinner, 0);
    nap(20);
    CHECK(pthread_kill(t, SIGUSR1) == 0);
    while (atomic_load(&usr1s) == before)
        nap(1);
    int on_it = pthread_equal(ran_on, t);
    atomic_store(&stop_spinning, 1);
    CHECK(pthread_join(t, 0) == 0);
    printf("a spinning thread runs a handler: on it %d, once %d\n", on_it, atomic_load(&usr1s) == before + 1);
}

#define ROUNDS 200
static pthread_t target;
static atomic_int seen1, seen2;

static void counting(int sig) {
    if (sig == SIGUSR1)
        atomic_fetch_add(&seen1, 1);
    else
        atomic_fetch_add(&seen2, 1);
}

// Each sender sends its own signal and waits for the handler of it: nothing may be lost.
static void *sender(void *arg) {
    int sig = (int)(long)arg;
    atomic_int *seen = sig == SIGUSR1 ? &seen1 : &seen2;
    for (int i = 0; i < ROUNDS; i++) {
        CHECK(pthread_kill(target, sig) == 0);
        while (atomic_load(seen) <= i)
            sched_yield();
    }
    return 0;
}

static atomic_long work;
static void *worker(void *arg) {
    (void)arg;
    static pthread_mutex_t m = PTHREAD_MUTEX_INITIALIZER;
    atomic_store(&ready, 1);
    while (!atomic_load(&stop_spinning)) {
        // (in and out of the library, and for stretches in the program's own code alone, where only a stop reaches it)
        if (atomic_load(&seen1) % 2) {
            continue;
        }
        pthread_mutex_lock(&m);
        atomic_fetch_add(&work, 1);
        pthread_mutex_unlock(&m);
        void *p = malloc(64);
        free(p);
        for (volatile int i = 0; i < 100; i++) {
        }
    }
    return 0;
}

static void two(void) {
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_handler = counting;
    sigemptyset(&a.sa_mask);
    CHECK(sigaction(SIGUSR1, &a, 0) == 0 && sigaction(SIGUSR2, &a, 0) == 0);
    atomic_store(&stop_spinning, 0);
    atomic_store(&seen1, 0);
    atomic_store(&seen2, 0);
    target = start(worker, 0);
    pthread_t s1, s2;
    CHECK(pthread_create(&s1, 0, sender, (void *)(long)SIGUSR1) == 0);
    CHECK(pthread_create(&s2, 0, sender, (void *)(long)SIGUSR2) == 0);
    CHECK(pthread_join(s1, 0) == 0 && pthread_join(s2, 0) == 0);
    atomic_store(&stop_spinning, 1);
    CHECK(pthread_join(target, 0) == 0);
    printf("two threads signalling a third lose nothing: %d %d\n", atomic_load(&seen1), atomic_load(&seen2));
}

static atomic_int result, err, tid_of;
static void *unblocked_waiter(void *arg) {
    (void)arg;
    block(SIG_UNBLOCK, SIGUSR1);
    atomic_store(&tid_of, (int)gettid());
    atomic_store(&ready, 1);
    while (!atomic_load(&stop_spinning)) {
    }
    return 0;
}

static void process_signal(void) {
    catch(SIGUSR1, 0);
    block(SIG_BLOCK, SIGUSR1);
    atomic_store(&stop_spinning, 0);
    int before = atomic_load(&usr1s);
    pthread_t t = start(unblocked_waiter, 0);
    CHECK(kill(getpid(), SIGUSR1) == 0);
    while (atomic_load(&usr1s) == before)
        nap(1);
    printf("a process signal goes to the thread that has it unblocked: %d\n", pthread_equal(ran_on, t) != 0);
    before = atomic_load(&usr1s);
    CHECK(tgkill(getpid(), atomic_load(&tid_of), SIGUSR1) == 0);
    while (atomic_load(&usr1s) == before)
        nap(1);
    printf("tgkill reaches it: %d\n", pthread_equal(ran_on, t) != 0);
    atomic_store(&stop_spinning, 1);
    CHECK(pthread_join(t, 0) == 0);
    // with every thread blocking it the signal stays pending, and the call that unblocks it takes it
    before = atomic_load(&usr1s);
    CHECK(kill(getpid(), SIGUSR1) == 0);
    nap(10);
    sigset_t p;
    CHECK(sigpending(&p) == 0);
    int pending = sigismember(&p, SIGUSR1);
    int held = atomic_load(&usr1s) == before;
    block(SIG_UNBLOCK, SIGUSR1);
    printf("blocked by all it is pending %d %d, and unblocking delivers it %d\n", pending, held, atomic_load(&usr1s) == before + 1);
}

static void *suspender(void *arg) {
    (void)arg;
    sigset_t none;
    sigemptyset(&none);
    block(SIG_BLOCK, SIGUSR1);
    atomic_store(&ready, 1);
    int r = sigsuspend(&none);
    atomic_store(&err, errno);
    atomic_store(&result, r);
    sigset_t now;
    CHECK(pthread_sigmask(SIG_BLOCK, 0, &now) == 0);
    return (void *)(long)sigismember(&now, SIGUSR1);
}

static pthread_t sleeper;
static void *later(void *arg) {
    (void)arg;
    atomic_store(&ready, 1);
    nap(30);
    CHECK(pthread_kill(sleeper, SIGUSR1) == 0);
    return 0;
}

static void masks(void) {
    catch(SIGUSR1, 0);
    int before = atomic_load(&usr1s);
    pthread_t t = start(suspender, 0);
    CHECK(pthread_kill(t, SIGUSR1) == 0);
    void *back;
    CHECK(pthread_join(t, &back) == 0);
    printf("sigsuspend: %d EINTR %d, ran %d, the mask is back %d\n", atomic_load(&result), atomic_load(&err) == EINTR,
           atomic_load(&usr1s) == before + 1, (int)(long)back);
    block(SIG_BLOCK, SIGUSR1);
    CHECK(raise(SIGUSR1) == 0);
    sigset_t none;
    sigemptyset(&none);
    struct timespec ts = {5, 0};
    before = atomic_load(&usr1s);
    int r = ppoll(0, 0, &ts, &none);
    printf("ppoll: %d EINTR %d, ran %d\n", r, errno == EINTR, atomic_load(&usr1s) == before + 1);
    CHECK(raise(SIGUSR1) == 0);
    before = atomic_load(&usr1s);
    r = pselect(0, 0, 0, 0, &ts, &none);
    printf("pselect: %d EINTR %d, ran %d\n", r, errno == EINTR, atomic_load(&usr1s) == before + 1);
    // and one that is sent while the call sleeps
    sleeper = pthread_self();
    before = atomic_load(&usr1s);
    t = start(later, 0);
    r = ppoll(0, 0, &ts, &none);
    printf("ppoll asleep: %d EINTR %d, ran %d\n", r, errno == EINTR, atomic_load(&usr1s) == before + 1);
    CHECK(pthread_join(t, 0) == 0);
    block(SIG_UNBLOCK, SIGUSR1);
}

static void own_and_alarm(void) {
    catch(SIGUSR1, 0);
    int before = atomic_load(&usr1s);
    CHECK(pthread_kill(pthread_self(), 0) == 0);
    CHECK(pthread_kill(pthread_self(), SIGUSR1) == 0);
    printf("pthread_kill of the caller runs before it returns: %d\n", atomic_load(&usr1s) == before + 1);
    printf("an unknown signal is EINVAL: %d\n", pthread_kill(pthread_self(), 200) == EINVAL);
    catch(SIGALRM, 0);
    int r0 = atomic_load(&runs);
    alarm(1);
    while (atomic_load(&runs) == r0) {
    }
    printf("an alarm reaches a spinning thread: 1\n");
}

static int sfd;
static void *signalfd_reader(void *arg) {
    (void)arg;
    struct signalfd_siginfo si;
    atomic_store(&ready, 1);
    ssize_t n = read(sfd, &si, sizeof si);
    atomic_store(&result, n == sizeof si ? (int)si.ssi_signo : -1);
    return 0;
}

static void widened(void) {
    block(SIG_BLOCK, SIGUSR1);
    block(SIG_BLOCK, SIGUSR2);
    sigset_t one;
    sigemptyset(&one);
    sigaddset(&one, SIGUSR2);
    sfd = signalfd(-1, &one, 0);
    CHECK(sfd >= 0);
    pthread_t t = start(signalfd_reader, 0);
    CHECK(pthread_kill(t, SIGUSR1) == 0);
    nap(30);
    sigaddset(&one, SIGUSR1);
    CHECK(signalfd(sfd, &one, 0) == sfd);
    CHECK(pthread_join(t, 0) == 0);
    printf("a wider signalfd mask wakes its reader: %d\n", atomic_load(&result) == SIGUSR1);
    CHECK(close(sfd) == 0);
}

#ifndef STANDALONE
static volatile int in_gap;
static atomic_int left_done_asked;
static int fds[2];
static void *gapped(void *arg) {
    long how = (long)arg;
    sigset_t none;
    sigemptyset(&none);
    char c;
    atomic_store(&ready, 1);
    __os_sleep_gap(&in_gap, 100);
    int r = how == 0 ? pause() : how == 1 ? (int)read(fds[0], &c, 1) : sigsuspend(&none);
    atomic_store(&result, r);
    atomic_store(&err, errno);
    return 0;
}

extern unsigned long __os_sleeps(void);
static pthread_mutex_t held = PTHREAD_MUTEX_INITIALIZER;
static void *pipe_reader(void *arg) {
    (void)arg;
    char c;
    atomic_store(&ready, 1);
    CHECK(read(fds[0], &c, 1) == 1);
    return 0;
}
static void *locker(void *arg) {
    (void)arg;
    atomic_store(&ready, 1);
    CHECK(pthread_mutex_lock(&held) == 0);
    CHECK(pthread_mutex_unlock(&held) == 0);
    return 0;
}

// A sleeping `read` and a contended `pthread_mutex_lock` sleep on their own objects (the library keeps no list of its sleepers, SGN7).
static void count(void) {
    catch(SIGUSR1, 0);
    CHECK(pipe(fds) == 0);
    CHECK(pthread_mutex_lock(&held) == 0);
    unsigned long sleeps = __os_sleeps();
    pthread_t a = start(pipe_reader, 0), b = start(locker, 0);
    nap(30);
    CHECK(write(fds[1], "x", 1) == 1);
    CHECK(pthread_mutex_unlock(&held) == 0);
    CHECK(pthread_join(a, 0) == 0 && pthread_join(b, 0) == 0);
    printf("a sleeping read and a contended lock slept: %d\n", __os_sleeps() > sleeps);
}

#ifndef STANDALONE
extern void __os_test_refuse_signal_thread(int on);
extern int __os_sig_thread_running(void);
static atomic_int deaf_returned, deaf_in_gap[3];

// A `sigwait` with no signal thread (its start refused) sleeps on the server's connection, and a `kill` of the process by another thread of its own
// must be heard all the same: one waiter is asleep when it is sent, the other between its look and its sleep.
static void *deaf_waiter(void *arg) {
    long who = (long)arg;
    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    struct timespec limit = {10, 0}, t0, t1;
    CHECK(clock_gettime(CLOCK_MONOTONIC, &t0) == 0);
    atomic_store(&ready, 1);
    // (the flag says the wait has looked and is on its way to sleep; the second waiter is held there while the signal is sent)
    __os_sleep_gap((int *)&deaf_in_gap[who], who == 1 ? 100 : 1);
    int got = sigtimedwait(&set, 0, &limit);
    CHECK(clock_gettime(CLOCK_MONOTONIC, &t1) == 0);
    atomic_store(&deaf_returned, 1);
    // (a wait that heard nothing still finds the signal when its own time is up: the time says which)
    return (void *)(long)(got == SIGUSR1 && t1.tv_sec - t0.tv_sec < 5);
}

static volatile int deaf_leaver_go;
static void *deaf_leaver(void *arg) {
    (void)arg;
    while (!deaf_leaver_go)
        sched_yield();
    CHECK(kill(getpid(), SIGUSR1) == 0);
    return 0;
}

// A `poll` of a signalfd with no signal thread hears the same `kill`: its set holds the signalfd's event, which the library raises itself.
static void *deaf_poller(void *arg) {
    struct pollfd p = {(int)(long)arg, POLLIN, 0};
    struct timespec t0, t1;
    CHECK(clock_gettime(CLOCK_MONOTONIC, &t0) == 0);
    atomic_store(&ready, 1);
    int n = poll(&p, 1, 10000);
    CHECK(clock_gettime(CLOCK_MONOTONIC, &t1) == 0);
    return (void *)(long)(n == 1 && t1.tv_sec - t0.tv_sec < 5);
}

static void deaf(void) {
    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    CHECK(pthread_sigmask(SIG_BLOCK, &set, 0) == 0);
    __os_test_refuse_signal_thread(1);
    // (the third wait comes after the bell has rung: it sleeps, and does not spin)
    for (long who = 0; who < 3; who++) {
        atomic_store(&deaf_returned, 0);
        pthread_t t = start(deaf_waiter, (void *)who);
        // (bounded: a waiter that never gets there is a failure that says so, not a hang)
        for (int i = 0; i < 5000 && !atomic_load(&deaf_in_gap[who]); i++)
            nap(1);
        CHECK(atomic_load(&deaf_in_gap[who]));
        if (who != 1)
            nap(30);
        if (who == 2) {
            unsigned long before = __os_sleeps();
            nap(100);
            // (the nap is one of them)
            printf("a second sigwait with no signal thread stays asleep: %d\n", __os_sleeps() - before < 5);
        }
        CHECK(!__os_sig_thread_running());
        CHECK(kill(getpid(), SIGUSR1) == 0);
        void *heard = 0;
        CHECK(pthread_join(t, &heard) == 0);
        printf("a sigwait with no signal thread heard a kill of its own process, %s: %d\n", who == 1 ? "before it slept" : "asleep", heard != 0);
    }
    // (the sender is the last other thread, and ends between the waiter's look and its sleep)
    pthread_t leaver;
    CHECK(pthread_create(&leaver, 0, deaf_leaver, 0) == 0);
    CHECK(pthread_detach(leaver) == 0);
    struct timespec limit = {10, 0}, t0, t1;
    CHECK(clock_gettime(CLOCK_MONOTONIC, &t0) == 0);
    __os_sleep_gap((int *)&deaf_leaver_go, 100);
    int got = sigtimedwait(&set, 0, &limit);
    CHECK(clock_gettime(CLOCK_MONOTONIC, &t1) == 0);
    printf("a sigwait heard the last thread's kill as it ended: %d\n", got == SIGUSR1 && t1.tv_sec - t0.tv_sec < 5);
    int sfd = signalfd(-1, &set, 0);
    CHECK(sfd >= 0);
    pthread_t poller = start(deaf_poller, (void *)(long)sfd);
    nap(100);
    CHECK(!__os_sig_thread_running());
    CHECK(kill(getpid(), SIGUSR1) == 0);
    void *polled = 0;
    CHECK(pthread_join(poller, &polled) == 0);
    printf("a poll of a signalfd with no signal thread heard a kill of its own process: %d\n", polled != 0);
    // (what else ends `poll`, `ppoll`, `pselect`, `epoll_pwait`, `pause` and `sigsuspend` is a handler, which pokes its own thread; and none is
    // caught with no signal thread)
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = SIG_DFL + 2;
    int r = sigaction(SIGUSR2, &sa, 0);
    printf("no handler is caught with the signal thread refused: %d\n", r == -1 && errno == EAGAIN);
    __os_test_refuse_signal_thread(0);
}
#endif

static void gap(void) {
    catch(SIGUSR1, 0);
    CHECK(pipe(fds) == 0);
    for (long how = 0; how < 3; how++) {
        in_gap = 0;
        int before = atomic_load(&usr1s);
        pthread_t t = start(gapped, (void *)how);
        while (!in_gap)
            sched_yield();
        CHECK(pthread_kill(t, SIGUSR1) == 0);
        CHECK(pthread_join(t, 0) == 0);
        printf("sent between the check and the sleep, wait %ld: %d EINTR %d, ran %d\n", how, atomic_load(&result),
               atomic_load(&err) == EINTR, atomic_load(&usr1s) == before + 1);
    }
}

// A signal or a cancellation that comes while a wait asks the process server again, after a refusal, before it sleeps: the ask uses up the
// wake-up, which must be said again. `how`: a `poll` with a caught signal; a `poll` of a signalfd and a `read` of one, with the signal
// blocked and sent to this thread; a `poll` that is cancelled.
static int asked_fd;
static void *asked(void *arg) {
    long how = (long)arg;
    struct pollfd p = {how == 1 ? asked_fd : fds[0], POLLIN, 0};
    struct signalfd_siginfo si;
    atomic_store(&ready, 1);
    __os_word_gap(&in_gap, 100);
    int r = how == 2 ? read(asked_fd, &si, sizeof si) == (ssize_t)sizeof si : poll(&p, 1, 4000);
    atomic_store(&err, errno);
    atomic_store(&result, r);
    atomic_store(&left_done_asked, 1);
    return 0;
}

static long since_ms(const struct timespec *from) {
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return (now.tv_sec - from->tv_sec) * 1000 + (now.tv_nsec - from->tv_nsec) / 1000000;
}

static void ask_gap(void) {
    catch(SIGUSR1, 0);
    CHECK(pipe(fds) == 0);
    sigset_t one;
    sigemptyset(&one);
    sigaddset(&one, SIGUSR1);
    for (long how = 0; how < 4; how++) {
        block(how == 1 || how == 2 ? SIG_BLOCK : SIG_UNBLOCK, SIGUSR1);
        asked_fd = signalfd(-1, &one, 0);
        CHECK(asked_fd >= 0);
        in_gap = 0;
        atomic_store(&left_done_asked, 0);
        atomic_store(&result, -2);
        int before = atomic_load(&usr1s);
        struct timespec from;
        clock_gettime(CLOCK_MONOTONIC, &from);
        pthread_t t = start(asked, (void *)how);
        while (!in_gap && since_ms(&from) < 5000)
            sched_yield();
        CHECK(in_gap);
        clock_gettime(CLOCK_MONOTONIC, &from);
        CHECK(how == 3 ? pthread_cancel(t) == 0 : pthread_kill(t, SIGUSR1) == 0);
        while (how == 2 && !atomic_load(&left_done_asked) && since_ms(&from) < 2000)
            nap(10);
        int woken = how != 2 || atomic_load(&left_done_asked);
        if (!woken) // (the reader is slept past: end it)
            CHECK(pthread_cancel(t) == 0);
        void *back = 0;
        CHECK(pthread_join(t, &back) == 0);
        int soon = since_ms(&from) < 2000;
        if (how == 0)
            printf("sent as a refused ask was made again, poll: %d EINTR %d, ran %d, at once %d\n", atomic_load(&result),
                   atomic_load(&err) == EINTR, atomic_load(&usr1s) == before + 1, soon);
        else if (how == 1)
            printf("and a blocked one, poll of a signalfd: %d, at once %d\n", atomic_load(&result), soon);
        else if (how == 2)
            printf("and a blocked one, read of a signalfd: %d, at once %d\n", woken && atomic_load(&result) == 1, woken);
        else
            printf("and a cancellation: cancelled %d, at once %d\n", back == PTHREAD_CANCELED, soon);
        CHECK(close(asked_fd) == 0);
    }
    block(SIG_UNBLOCK, SIGUSR1);
    CHECK(close(fds[0]) == 0 && close(fds[1]) == 0);
}

static atomic_int left_done, left_given_up, left_saw;

// Has SIGUSR1 delivered as the library is left, and then calls nothing: a signal sent during that delivery must still come.
static void *leaver(void *arg) {
    (void)arg;
    int before = atomic_load(&usr2s);
    atomic_store(&ready, 1);
    __os_leave_gap(&in_gap, 200, SIGUSR1);
    while (atomic_load(&usr2s) == before && !atomic_load(&left_given_up)) {
    }
    atomic_store(&left_saw, atomic_load(&usr2s) != before);
    atomic_store(&left_done, 1);
    return 0;
}

static void leaving_gap(void) {
    catch(SIGUSR1, 0);
    catch(SIGUSR2, 0);
    in_gap = 0;
    pthread_t t = start(leaver, 0);
    while (!in_gap)
        sched_yield();
    CHECK(pthread_kill(t, SIGUSR2) == 0);
    for (int i = 0; i < 500 && !atomic_load(&left_done); i++)
        nap(10);
    atomic_store(&left_given_up, 1);
    CHECK(pthread_join(t, 0) == 0);
    printf("sent as the library was left: ran %d\n", atomic_load(&left_saw));
}

static int node_before;
static volatile int node_saw;

static int node_cmp(const void *a, const void *b) {
    return a < b ? -1 : a > b;
}

static void node_free(void *key) {
    (void)key;
    node_saw = atomic_load(&usr2s) != node_before;
}

// A signal left pending with no look to come is delivered when the program's code runs again: after a jump, and in a callback.
static void unlooked(void) {
    jmp_buf env;
    int before = atomic_load(&usr2s);
    if (!setjmp(env)) {
        __os_pend_quietly(SIGUSR2);
        longjmp(env, 1);
    }
    int jumped = atomic_load(&usr2s) != before;
    void *root = 0;
    CHECK(tsearch((void *)1, &root, node_cmp) != 0);
    node_before = atomic_load(&usr2s);
    __os_pend_quietly(SIGUSR2);
    tdestroy(root, node_free);
    printf("left pending: after a jump ran %d, in a callback ran %d\n", jumped, node_saw);
}

static timer_t short_timer;

// (a one-shot of 2 ms, slept past)
static void expire_one(void) {
    struct itimerspec its = {{0, 0}, {0, 2000000}};
    CHECK(timer_settime(short_timer, 0, &its, 0) == 0);
    nap(3);
}

// A due timer's signal must not hide what is ready from a `poll` that does not wait: one the program catches, and a blocked one for this thread.
static void due_beside_a_ready_pipe(void) {
    int p[2], answered[2];
    CHECK(pipe(p) == 0 && write(p[1], "x", 1) == 1);
    for (int i = 0; i < 2; i++) {
        catch(SIGUSR2, 0);
        block(i ? SIG_BLOCK : SIG_UNBLOCK, SIGUSR2);
        struct sigevent ev = {0};
        ev.sigev_notify = i ? SIGEV_THREAD_ID : SIGEV_SIGNAL;
        ev.sigev_signo = SIGUSR2;
        ev.sigev_notify_thread_id = gettid();
        CHECK(timer_create(CLOCK_MONOTONIC, &ev, &short_timer) == 0);
        __os_timer_hold(500);
        struct pollfd f = {p[0], POLLIN, 0};
        CHECK(poll(&f, 1, 0) == 1);
        expire_one();
        answered[i] = poll(&f, 1, 0) == 1;
        CHECK(timer_delete(short_timer) == 0);
        __os_timer_hold(0);
    }
    block(SIG_UNBLOCK, SIGUSR2);
    CHECK(close(p[0]) == 0 && close(p[1]) == 0);
    printf("beside a ready pipe: with a caught one %d, with a blocked one of this thread %d\n", answered[0], answered[1]);
}

// The same to a `poll` and an `epoll_wait` of a signalfd, and before the signal is ignored.
static void due_elsewhere(void) {
    catch(SIGUSR2, 0);
    block(SIG_BLOCK, SIGUSR2);
    struct sigevent ev = {0};
    ev.sigev_notify = SIGEV_SIGNAL;
    ev.sigev_signo = SIGUSR2;
    CHECK(timer_create(CLOCK_MONOTONIC, &ev, &short_timer) == 0);
    __os_timer_hold(500);
    sigset_t one;
    sigemptyset(&one);
    sigaddset(&one, SIGUSR2);
    int fd = signalfd(-1, &one, 0);
    CHECK(fd >= 0);
    int ep = epoll_create1(0);
    struct epoll_event ev_in = {.events = EPOLLIN}, got;
    CHECK(ep >= 0 && epoll_ctl(ep, EPOLL_CTL_ADD, fd, &ev_in) == 0);
    // (each asks once before the expiry: it is the second look that must hear of it)
    struct pollfd p = {fd, POLLIN, 0};
    struct signalfd_siginfo si;
    CHECK(poll(&p, 1, 0) == 0);
    expire_one();
    int polled = poll(&p, 1, 0) == 1;
    if (polled)
        CHECK(read(fd, &si, sizeof si) == sizeof si);
    CHECK(epoll_wait(ep, &got, 1, 0) == 0);
    expire_one();
    int epolled = epoll_wait(ep, &got, 1, 0) == 1;
    if (epolled)
        CHECK(read(fd, &si, sizeof si) == sizeof si);
    CHECK(close(ep) == 0);
    CHECK(close(fd) == 0);

    expire_one();
    CHECK(signal(SIGUSR2, SIG_IGN) != SIG_ERR);
    catch(SIGUSR2, 0);
    int before = atomic_load(&usr2s);
    block(SIG_UNBLOCK, SIGUSR2);
    int discarded = atomic_load(&usr2s) == before;

    CHECK(timer_delete(short_timer) == 0);
    __os_timer_hold(0);
    printf("and: to a poll of a signalfd %d, to an epoll_wait %d, an ignored one is discarded %d\n", polled, epolled, discarded);
    due_beside_a_ready_pipe();
}

// An expired timer's signal is pending although the signal thread has not heard of it (a hook holds it): to `sigpending`, to an unblocking, and to a
// `sigtimedwait` that does not wait. The first two are open_posix `timer_getoverrun/2-2`'s shape.
static void due_timer(void) {
    catch(SIGUSR2, 0);
    block(SIG_BLOCK, SIGUSR2);
    struct sigevent ev = {0};
    ev.sigev_notify = SIGEV_SIGNAL;
    ev.sigev_signo = SIGUSR2;
    timer_t tid;
    CHECK(timer_create(CLOCK_MONOTONIC, &ev, &tid) == 0);
    struct itimerspec its = {{0, 1}, {0, 2000000}};
    __os_timer_hold(500);
    int before = atomic_load(&usr2s);
    CHECK(timer_settime(tid, 0, &its, 0) == 0);
    nap(3);
    sigset_t set;
    CHECK(sigpending(&set) == 0);
    int pending = sigismember(&set, SIGUSR2);
    block(SIG_UNBLOCK, SIGUSR2);
    int ran = atomic_load(&usr2s) != before;
    int overran = timer_getoverrun(tid) > 0;
    block(SIG_BLOCK, SIGUSR2);
    its.it_interval.tv_nsec = 0;
    CHECK(timer_settime(tid, 0, &its, 0) == 0);
    nap(3);
    sigemptyset(&set);
    sigaddset(&set, SIGUSR2);
    struct timespec none = {0, 0};
    int waited = sigtimedwait(&set, 0, &none) == SIGUSR2;
    CHECK(timer_delete(tid) == 0);
    __os_timer_hold(0);
    block(SIG_UNBLOCK, SIGUSR2);
    printf("a timer that is due: sigpending %d, ran %d, overran %d, sigtimedwait %d\n", pending, ran, overran, waited);
    due_elsewhere();
}

// A `fork` child's and a `vfork` parent's signals left pending with no look to come, `setrlimit` with one, and a `fork` from an atfork parent handler.
static int in_fork_child, forked_again;

static void child_pends(void) {
    if (in_fork_child)
        __os_pend_quietly(SIGUSR2);
}

static void parent_forks(void) {
    if (forked_again++ == 0) {
        pid_t p = fork();
        if (p == 0)
            _exit(0);
        forked_again = 1 + (p > 0 && waitpid(p, 0, 0) == p);
    }
}

static void unlooked_more(void) {
    int before = atomic_load(&usr2s);
    CHECK(pthread_atfork(0, 0, child_pends) == 0);
    in_fork_child = 1;
    pid_t p = fork();
    if (p == 0)
        _exit(atomic_load(&usr2s) != before ? 0 : 1);
    in_fork_child = 0;
    int status = -1;
    CHECK(p > 0 && waitpid(p, &status, 0) == p);
    int child = WIFEXITED(status) && WEXITSTATUS(status) == 0;

    before = atomic_load(&usr2s);
    pid_t v = vfork();
    if (v == 0) {
        __os_pend_quietly(SIGUSR2);
        _exit(0);
    }
    int parent = atomic_load(&usr2s) != before;
    CHECK(v > 0 && waitpid(v, 0, 0) == v);

    struct rlimit cpu;
    CHECK(getrlimit(RLIMIT_CPU, &cpu) == 0);
    before = atomic_load(&usr2s);
    __os_pend_quietly(SIGUSR2);
    CHECK(setrlimit(RLIMIT_CPU, &cpu) == 0);
    int limit = atomic_load(&usr2s) != before;

    CHECK(pthread_atfork(0, parent_forks, 0) == 0);
    pid_t q = fork();
    if (q == 0)
        _exit(0);
    CHECK(q > 0 && waitpid(q, 0, 0) == q);
    printf("also: a fork child ran %d, a vfork parent ran %d, setrlimit ran %d, fork from an atfork handler %d\n", child, parent, limit,
           forked_again == 2);
}

static void *armed_spinner(void *arg) {
    if (arg) {
        __os_test_debug_stat(447, 1);
        __os_test_debug_stat(208, 1);
    }
    return spinner(0);
}

// WN8: `pthread_kill` of a thread that only computes runs its handler with every allocation the kernel makes for one of the delivery's threads
// refused (a `fault-alloc` kernel; on any other the same three deliveries run with memory): the signal thread, the watchdog, then the target
// itself, whose handler must also return, then the sender (T417): 200 deliveries each, the first of them a thread's first (what it needs was made
// with it).
static void refused(void) {
    static const char *const who[] = {"the signal thread", "the watchdog", "the target", "the sender"};
    int faults = __os_test_debug_stat(203, 0) != 0;
    catch(SIGUSR1, 0);
    if (faults)
        __os_test_debug_stat(444, 1);
    for (int actor = 0; actor < 4; actor++) {
        atomic_store(&stop_spinning, 0);
        int before = atomic_load(&usr1s);
        pthread_t t = start(armed_spinner, (void *)(long)(faults && actor == 2));
        nap(20);
        if (faults && actor < 2)
            CHECK(__os_test_refuse_library_thread(actor) == 0);
        /* (the sender is this thread: its own calls find nothing until it disarms) */
        if (faults && actor == 3) {
            __os_test_debug_stat(447, 1);
            __os_test_debug_stat(208, 1);
        }
        /* 200 deliveries to the one thread, each handler run and returned from before the next (a signal not yet taken would merge) */
        int ran = 0;
        for (int round = 0; round < 200 && ran == round; round++) {
            CHECK(pthread_kill(t, SIGUSR1) == 0);
            for (int i = 0; i < 2000 && atomic_load(&usr1s) == before + round; i++)
                nap(1);
            ran = atomic_load(&usr1s) - before;
        }
        // (back in its loop: the last handler has returned)
        nap(20);
        __os_test_debug_stat(201, 0);
        if (faults && actor == 3)
            __os_test_debug_stat(447, 0);
        atomic_store(&stop_spinning, 1);
        printf("refused %s: ran %d\n", who[actor], ran);
        CHECK(ran == 200);
        CHECK(pthread_join(t, 0) == 0);
    }
    if (faults)
        printf("with the heap refusing\n");
}
#endif

// `fflush(NULL)` and `exit` waiting on a stream whose pipe is full (`sigfflush.expected`): a handler runs all the same, and no lock of the
// stream list is held meanwhile.
static int full_pipe(int p[2]) {
    CHECK(pipe(p) == 0);
    CHECK(fcntl(p[1], F_SETFL, O_NONBLOCK) == 0);
    static char zeros[4096];
    int filled = 0;
    for (ssize_t n; (n = write(p[1], zeros, sizeof zeros)) > 0;)
        filled += (int)n;
    while (write(p[1], zeros, 1) == 1)
        filled++;
    CHECK(fcntl(p[1], F_SETFL, 0) == 0);
    return filled;
}

#define PAYLOAD 1000
static char payload_byte(int i) {
    return (char)('a' + i % 26);
}

static FILE *full_stream(int p[2], int *filled) {
    *filled = full_pipe(p);
    FILE *f = fdopen(p[1], "w");
    CHECK(f != 0);
    for (int i = 0; i < PAYLOAD; i++)
        CHECK(fputc(payload_byte(i), f) == payload_byte(i));
    return f;
}

// Reads `fd` to its end: the bytes after the `filled` zeros, and whether they are the payload's in order.
static char drain_tail[4];
static int drain_payload(int fd, int filled, int *whole) {
    char in[4096];
    int got = 0, after = 0;
    *whole = 1;
    for (ssize_t n; (n = read(fd, in, sizeof in)) > 0;)
        for (ssize_t i = 0; i < n; i++, got++) {
            if (got < filled)
                continue;
            memmove(drain_tail, drain_tail + 1, 2);
            drain_tail[2] = in[i];
            if (in[i] != payload_byte(got - filled))
                *whole = 0;
            after++;
        }
    return after;
}

static atomic_int heard;
static void on_heard(int sig) {
    (void)sig;
    atomic_store(&heard, 1);
}

static pthread_t flusher;
static int drain_fd, drain_filled, drain_after, drain_whole, ran_blocked;
static void (*meanwhile)(void);

// Signals the thread that flushes once it is (by every sign: it has had 100 ms) blocked, waits up to two seconds for the handler, then
// drains the pipe.
static void *signal_then_drain(void *arg) {
    (void)arg;
    nap(100);
    CHECK(pthread_kill(flusher, SIGUSR1) == 0);
    for (int i = 0; i < 200 && !atomic_load(&heard); i++)
        nap(10);
    ran_blocked = atomic_load(&heard);
    if (meanwhile)
        meanwhile();
    drain_after = drain_payload(drain_fd, drain_filled, &drain_whole);
    return 0;
}

static void catch_heard(int flags) {
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_handler = on_heard;
    a.sa_flags = flags;
    CHECK(sigaction(SIGUSR1, &a, 0) == 0);
}

static void flush_blocked(int flags) {
    int p[2], filled;
    catch_heard(flags);
    FILE *f = full_stream(p, &filled);
    atomic_store(&heard, 0);
    flusher = pthread_self();
    drain_fd = p[0];
    drain_filled = filled;
    pthread_t t;
    CHECK(pthread_create(&t, 0, signal_then_drain, 0) == 0);
    errno = 0;
    int r = fflush(0);
    int e = errno;
    CHECK(fclose(f) == 0);
    CHECK(pthread_join(t, 0) == 0);
    CHECK(close(p[0]) == 0);
    printf("fflush(NULL) on a full pipe, a handler %s SA_RESTART: ran while blocked %d, answered %d, EINTR %d, in order %d\n",
           flags ? "with" : "without", ran_blocked, r, r != 0 && e == EINTR, drain_whole);
    if (flags)
        printf("and all of it arrived: %d\n", drain_after);
#ifndef STANDALONE
    // (glibc drops what an interrupted write did not take; this library keeps it, and `fclose` writes it)
    CHECK(flags || drain_after == PAYLOAD);
#endif
}

static int heard_fd;
static void on_heard_telling(int sig) {
    (void)sig;
    CHECK(write(heard_fd, "h", 1) == 1);
}

static void exit_blocked(void) {
    int p[2], told[2];
    int filled = full_pipe(p);
    CHECK(pipe(told) == 0);
    pid_t child = fork();
    CHECK(child >= 0);
    if (child == 0) {
        close(p[0]);
        close(told[0]);
        heard_fd = told[1];
        struct sigaction a;
        memset(&a, 0, sizeof a);
        a.sa_handler = on_heard_telling;
        a.sa_flags = SA_RESTART;
        CHECK(sigaction(SIGUSR1, &a, 0) == 0);
        FILE *f = fdopen(p[1], "w");
        CHECK(f != 0);
        for (int i = 0; i < PAYLOAD; i++)
            fputc(payload_byte(i), f);
        CHECK(write(told[1], "r", 1) == 1);
        exit(0);
    }
    CHECK(close(p[1]) == 0 && close(told[1]) == 0);
    char c = 0;
    CHECK(read(told[0], &c, 1) == 1 && c == 'r');
    nap(100);
    CHECK(kill(child, SIGUSR1) == 0);
    struct pollfd w = {told[0], POLLIN, 0};
    int ran = poll(&w, 1, 2000) == 1 && read(told[0], &c, 1) == 1 && c == 'h';
    int whole, after = drain_payload(p[0], filled, &whole), status = -1;
    CHECK(waitpid(child, &status, 0) == child);
    CHECK(close(p[0]) == 0 && close(told[0]) == 0);
    printf("exit on a full pipe, a handler with SA_RESTART: ran while blocked %d, ended %d, arrived %d, in order %d\n", ran,
           WIFEXITED(status) && WEXITSTATUS(status) == 0, after, whole);
}

#ifndef STANDALONE
// (OS only, silent. glibc holds its stream list's lock through `fflush(NULL)`, and so does not say what follows)
static FILE *gone, *stuck;
static int gone_pipe[2], made_pipe[2], stuck_drain;

// While the walk is out writing the stream in the middle: the stream it would take next is closed, and another is opened and closed.
static void close_the_next_one(void) {
    CHECK(fclose(gone) == 0);
    CHECK(pipe(made_pipe) == 0);
    FILE *m = fdopen(made_pipe[1], "w");
    CHECK(m != 0 && fputc('m', m) == 'm' && fclose(m) == 0);
    CHECK(close(made_pipe[0]) == 0);
}

static void walk_changes(void) {
    int p[2], older[2], filled;
    catch_heard(SA_RESTART);
    // (the walk goes from the newest: the stuck one, then `gone`, then `last`, which is open throughout and must be flushed)
    CHECK(pipe(older) == 0 && pipe(gone_pipe) == 0);
    FILE *last = fdopen(older[1], "w");
    CHECK(last != 0 && fputc('L', last) == 'L');
    gone = fdopen(gone_pipe[1], "w");
    CHECK(gone != 0 && fputc('G', gone) == 'G');
    stuck = full_stream(p, &filled);
    atomic_store(&heard, 0);
    flusher = pthread_self();
    drain_fd = p[0];
    drain_filled = filled;
    meanwhile = close_the_next_one;
    pthread_t t;
    CHECK(pthread_create(&t, 0, signal_then_drain, 0) == 0);
    int r = fflush(0);
    char c = 0;
    CHECK(fcntl(older[0], F_SETFL, O_NONBLOCK) == 0);
    int got = (int)read(older[0], &c, 1);
    CHECK(fclose(stuck) == 0);
    CHECK(pthread_join(t, 0) == 0);
    meanwhile = 0;
    CHECK(r == 0 && ran_blocked && drain_after == PAYLOAD && drain_whole);
    CHECK(got == 1 && c == 'L');
    CHECK(fclose(last) == 0 && fclose(last) == EOF && errno == EBADF);
    CHECK(close(p[0]) == 0 && close(older[0]) == 0 && close(gone_pipe[0]) == 0);
}

// A handler writes the stream out itself, and adds to it, while the walk is writing a copy of it: the walk takes nothing out of what is new.
static FILE *refilled;
static void on_refill(int sig) {
    (void)sig;
    atomic_store(&heard, 1);
    CHECK(fflush(refilled) == 0);
    CHECK(fputs("xyz", refilled) >= 0);
}

static void walk_refilled(void) {
    int p[2], filled;
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_handler = on_refill;
    a.sa_flags = SA_RESTART;
    CHECK(sigaction(SIGUSR1, &a, 0) == 0);
    refilled = full_stream(p, &filled);
    atomic_store(&heard, 0);
    flusher = pthread_self();
    drain_fd = p[0];
    drain_filled = filled;
    pthread_t t;
    CHECK(pthread_create(&t, 0, signal_then_drain, 0) == 0);
    CHECK(fflush(0) == 0);
    CHECK(fclose(refilled) == 0);
    CHECK(pthread_join(t, 0) == 0);
    // (the payload once, then what the handler added: the handler's own flush took the payload, and the walk found it written)
    CHECK(drain_after == PAYLOAD + 3 && drain_whole == 0 && strcmp(drain_tail, "xyz") == 0);
    CHECK(close(p[0]) == 0);
}

// A writer of more than the buffer holds to a reader that takes a few bytes at a time, the handler writing the same stream: every byte of
// the writer's arrives once and in order, and the handler's once. Each byte of the writer's says where it belongs.
enum { LONG = 20000 };
static FILE *busy;
static int busy_fd, busy_filled;
static char busy_got[LONG + 64];
static int busy_n;

static void on_add(int sig) {
    (void)sig;
    atomic_store(&heard, 1);
    CHECK(fputs("XYZ", busy) >= 0);
}

static void *take_slowly(void *arg) {
    (void)arg;
    nap(100);
    CHECK(pthread_kill(flusher, SIGUSR1) == 0);
    for (int i = 0; i < 200 && !atomic_load(&heard); i++)
        nap(10);
    char in[1000];
    int got = 0;
    for (ssize_t n; (n = read(busy_fd, in, sizeof in)) > 0;)
        for (ssize_t i = 0; i < n; i++, got++)
            if (got >= busy_filled && busy_n < (int)sizeof busy_got)
                busy_got[busy_n++] = in[i];
    return 0;
}

static void write_under_a_writing_handler(int flags) {
    static char out[LONG];
    int p[2];
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_handler = on_add;
    a.sa_flags = flags;
    CHECK(sigaction(SIGUSR1, &a, 0) == 0);
    busy_filled = full_pipe(p);
    busy = fdopen(p[1], "w");
    CHECK(busy != 0);
    for (int i = 0; i < LONG; i++)
        out[i] = (char)('a' + (i * 7 + i / 26) % 26);
    atomic_store(&heard, 0);
    flusher = pthread_self();
    busy_fd = p[0];
    busy_n = 0;
    pthread_t t;
    CHECK(pthread_create(&t, 0, take_slowly, 0) == 0);
    size_t done = 0;
    for (int tries = 0; done < LONG && tries < 8; tries++) {
        done += fwrite(out + done, 1, LONG - done, busy);
        if (done < LONG)
            clearerr(busy);
    }
    CHECK(done == LONG);
    CHECK(fclose(busy) == 0);
    CHECK(pthread_join(t, 0) == 0);
    CHECK(close(p[0]) == 0);
    int at = 0, added = 0;
    for (int i = 0; i < busy_n; i++) {
        if (i + 3 <= busy_n && memcmp(busy_got + i, "XYZ", 3) == 0) {
            added++;
            i += 2;
            continue;
        }
        CHECK(at < LONG && busy_got[i] == out[at]);
        at++;
    }
    CHECK(at == LONG && added == 1);
}

static sigjmp_buf out_of_flush;
static void on_jump(int sig) {
    (void)sig;
    siglongjmp(out_of_flush, 1);
}

static void *signal_once(void *arg) {
    (void)arg;
    nap(100);
    CHECK(pthread_kill(flusher, SIGUSR1) == 0);
    return 0;
}

// A handler leaves the walk by `siglongjmp`: the stream keeps what was not written, and the list is free.
static void walk_jumped_out_of(void) {
    int p[2], filled;
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_handler = on_jump;
    CHECK(sigaction(SIGUSR1, &a, 0) == 0);
    FILE *f = full_stream(p, &filled);
    flusher = pthread_self();
    pthread_t t;
    CHECK(pthread_create(&t, 0, signal_once, 0) == 0);
    if (!sigsetjmp(out_of_flush, 1)) {
        fflush(0);
        CHECK(!"returned");
    }
    CHECK(pthread_join(t, 0) == 0);
    int made[2];
    CHECK(pipe(made) == 0);
    FILE *m = fdopen(made[1], "w");
    CHECK(m != 0 && fclose(m) == 0 && close(made[0]) == 0);
    atomic_store(&heard, 1);
    drain_fd = p[0];
    drain_filled = filled;
    flusher = pthread_self();
    catch_heard(SA_RESTART);
    CHECK(pthread_create(&t, 0, signal_then_drain, 0) == 0);
    CHECK(fflush(f) == 0 && fclose(f) == 0);
    CHECK(pthread_join(t, 0) == 0);
    CHECK(drain_after == PAYLOAD && drain_whole);
    CHECK(close(p[0]) == 0);
}
#endif

// The message of `getopt` to a standard error whose pipe is full: the same, under the parser's own lock.
static void getopt_blocked(void) {
    int p[2], filled = full_pipe(p), was = dup(2);
    CHECK(was >= 0 && dup2(p[1], 2) == 2 && close(p[1]) == 0);
    catch_heard(SA_RESTART);
    atomic_store(&heard, 0);
    flusher = pthread_self();
    drain_fd = p[0];
    drain_filled = filled;
    pthread_t t;
    CHECK(pthread_create(&t, 0, signal_then_drain, 0) == 0);
    char a0[] = "prog", a1[] = "-q", *argv[] = {a0, a1, 0};
    int got = getopt(2, argv, "a");
    CHECK(dup2(was, 2) == 2 && close(was) == 0);
    CHECK(pthread_join(t, 0) == 0);
    CHECK(close(p[0]) == 0);
    printf("getopt's message to a full standard error, a handler with SA_RESTART: ran while blocked %d, answered %c, said %d\n",
           ran_blocked, got, drain_after > 0);
}

static void *signal_then_datagram(void *arg) {
    nap(100);
    CHECK(pthread_kill(flusher, SIGUSR1) == 0);
    nap(100);
    CHECK(write(*(int *)arg, "hi\n", 3) == 3);
    return 0;
}

static void *read_later(void *arg) {
    uint64_t v;
    nap(200);
    CHECK(read(*(int *)arg, &v, sizeof v) == (ssize_t)sizeof v);
    return 0;
}

// A stream's write to a full eventfd waits for a read: with no writer ever stuck on it before, and after one has been.
static void eventfd_full(void) {
    int e = eventfd(0, 0);
    CHECK(e >= 0);
    uint64_t full = UINT64_MAX - 1, one = 1, v = 0;
    FILE *f = fdopen(dup(e), "w");
    CHECK(f != 0);
    pthread_t t;
    for (int again = 0; again < 2; again++) {
        CHECK(write(e, &full, sizeof full) == (ssize_t)sizeof full);
        CHECK(pthread_create(&t, 0, read_later, &e) == 0);
        CHECK(fwrite(&one, 1, sizeof one, f) == sizeof one && fflush(f) == 0);
        CHECK(pthread_join(t, 0) == 0);
        CHECK(read(e, &v, sizeof v) == (ssize_t)sizeof v && v == 1);
    }
    CHECK(fclose(f) == 0 && close(e) == 0);
}

// A stream's read of a datagram socket with no name to read from waits as `recv` does, and ends at its `SO_RCVTIMEO`.
static void unnamed_datagram(int connected) {
    int s = socket(AF_UNIX, SOCK_DGRAM, 0), server = socket(AF_UNIX, SOCK_DGRAM, 0);
    CHECK(s >= 0 && server >= 0);
    struct sockaddr_un a;
    memset(&a, 0, sizeof a);
    a.sun_family = AF_UNIX;
    strcpy(a.sun_path + 1, "sigasync-unnamed");
    socklen_t len = offsetof(struct sockaddr_un, sun_path) + 1 + strlen(a.sun_path + 1);
    CHECK(bind(server, (struct sockaddr *)&a, len) == 0);
    if (connected)
        CHECK(connect(s, (struct sockaddr *)&a, len) == 0);
    struct timeval soon = {0, 100000};
    CHECK(setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &soon, sizeof soon) == 0);
    FILE *f = fdopen(s, "r");
    char line[16];
    CHECK(f != 0);
    errno = 0;
    CHECK(fgets(line, sizeof line, f) == 0 && errno == EAGAIN && ferror(f));
    CHECK(fclose(f) == 0 && close(server) == 0);
}

// Streams on the kinds that are not a pipe or a file fail, wait and restart as `read` and `write` of the kind do (checks alone: no line).
static void other_kinds(void) {
    int m = memfd_create("sealed", MFD_ALLOW_SEALING);
    CHECK(m >= 0 && ftruncate(m, 4096) == 0 && fcntl(m, F_ADD_SEALS, F_SEAL_WRITE) == 0);
    FILE *f = fdopen(m, "w");
    CHECK(f != 0 && fputs("x", f) != EOF);
    errno = 0;
    CHECK(fflush(f) == EOF && errno == EPERM);
    fclose(f);
    int t = timerfd_create(CLOCK_MONOTONIC, 0);
    f = fdopen(t, "w");
    CHECK(f != 0 && fputs("12345678", f) != EOF);
    errno = 0;
    CHECK(fflush(f) == EOF && errno == EINVAL);
    fclose(f);
    int d[2];
    char line[16];
    CHECK(socketpair(AF_UNIX, SOCK_DGRAM, 0, d) == 0);
    f = fdopen(d[0], "r");
    CHECK(f != 0);
    catch(SIGUSR1, SA_RESTART);
    int before = atomic_load(&usr1s);
    flusher = pthread_self();
    pthread_t th;
    CHECK(pthread_create(&th, 0, signal_then_datagram, &d[1]) == 0);
    CHECK(fgets(line, sizeof line, f) == line && strcmp(line, "hi\n") == 0);
    CHECK(atomic_load(&usr1s) == before + 1);
    CHECK(pthread_join(th, 0) == 0);
    struct timeval soon = {0, 100000};
    CHECK(setsockopt(d[0], SOL_SOCKET, SO_RCVTIMEO, &soon, sizeof soon) == 0);
    errno = 0;
    CHECK(fgets(line, sizeof line, f) == 0 && errno == EAGAIN && ferror(f));
    CHECK(fclose(f) == 0 && close(d[1]) == 0);
}

static void fflush_cases(void) {
    other_kinds();
    eventfd_full();
    unnamed_datagram(0);
    unnamed_datagram(1);
    flush_blocked(SA_RESTART);
    flush_blocked(0);
    exit_blocked();
    getopt_blocked();
#ifndef STANDALONE
    walk_changes();
    walk_jumped_out_of();
    walk_refilled();
    write_under_a_writing_handler(SA_RESTART);
    write_under_a_writing_handler(0);
#endif
}

int sigasync_test(const char *what) {
    setvbuf(stdout, 0, _IONBF, 0);
    if (!strcmp(what, "spin")) {
        spin();
    } else if (!strcmp(what, "two")) {
        two();
    } else if (!strcmp(what, "fflush")) {
        fflush_cases();
#ifndef STANDALONE
    } else if (!strcmp(what, "askgap")) { // (with a process server: the ask that is made again is a call to it)
        ask_gap();
    } else if (!strcmp(what, "gap")) {
        gap();
        leaving_gap();
        unlooked();
        due_timer();
        unlooked_more();
    } else if (!strcmp(what, "count")) {
        count();
    } else if (!strcmp(what, "deaf")) {
        deaf();
    } else if (!strcmp(what, "refused")) {
        refused();
#endif
    } else {
        spin();
        two();
        process_signal();
        masks();
        own_and_alarm();
        widened();
    }
    return 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) {
    return sigasync_test(argc > 1 ? argv[1] : "run");
}
#endif
