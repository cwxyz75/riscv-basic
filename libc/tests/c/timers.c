// SGN5: alarm, the interval and POSIX timers, the CPU-time clocks, and the wall clock. Each case is the suite's (`suite.rs`), which
// reads what it prints. `step` sets the clock, so it runs with a clock service of the test's own.
#define _GNU_SOURCE
#include <errno.h>
#include <poll.h>
#include <pthread.h>
#include <semaphore.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/signalfd.h>
#include <sys/time.h>
#include <sys/timerfd.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

unsigned long __os_syscall_count(void);

#define CHECK(x)                                                                \
    do {                                                                        \
        if (!(x)) {                                                             \
            printf("FAIL line %d: %s (errno %d)\n", __LINE__, #x, errno);       \
            fflush(stdout);                                                     \
            _exit(1);                                                           \
        }                                                                       \
    } while (0)

#define MS 1000000LL
#define SEC 1000000000LL

static atomic_int alarms, profs, rts, calls, overrun_seen, counting;
static timer_t counted; /* while `counting`: the timer whose first signal's overrun the handler reads */
static volatile long spin;

static long long ns_on(clockid_t c) {
    struct timespec t;
    CHECK(clock_gettime(c, &t) == 0);
    return t.tv_sec * SEC + t.tv_nsec;
}
static struct timespec ts(long long ns) {
    struct timespec t = {ns / SEC, ns % SEC};
    return t;
}
static void nap(int ms) {
    struct timespec t = ts(ms * MS);
    while (nanosleep(&t, &t) != 0)
        CHECK(errno == EINTR);
}
/* (bounded: a signal that never comes fails the case, it does not hang it) */
static void until(atomic_int *v, int n) {
    long long end = ns_on(CLOCK_MONOTONIC) + 20 * SEC;
    while (atomic_load(v) < n) {
        CHECK(ns_on(CLOCK_MONOTONIC) < end);
        for (int i = 0; i < 1000; i++)
            spin++;
    }
}

static void handler(int sig, siginfo_t *si, void *uc) {
    (void)uc;
    if (sig == SIGALRM)
        atomic_fetch_add(&alarms, 1);
    else if (sig == SIGPROF)
        atomic_fetch_add(&profs, 1);
    else {
        if (si->si_code == SI_TIMER && si->si_value.sival_int == 77) {
            if (atomic_exchange(&counting, 0))
                atomic_store(&overrun_seen, timer_getoverrun(counted));
            atomic_fetch_add(&rts, 1);
        }
    }
}
static void catch(int sig) {
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_sigaction = handler;
    a.sa_flags = SA_SIGINFO;
    sigemptyset(&a.sa_mask);
    CHECK(sigaction(sig, &a, 0) == 0);
}

static void on_thread(union sigval v) {
    if (v.sival_int == 5)
        atomic_fetch_add(&calls, 1);
}

static timer_t make(clockid_t clock, int notify, int signo, int value) {
    struct sigevent e;
    memset(&e, 0, sizeof e);
    e.sigev_notify = notify;
    e.sigev_signo = signo;
    e.sigev_value.sival_int = value;
    if (notify == SIGEV_THREAD)
        e.sigev_notify_function = on_thread;
    timer_t t;
    CHECK(timer_create(clock, &e, &t) == 0);
    return t;
}
static void arm(timer_t t, int flags, long long value, long long every) {
    struct itimerspec s = {ts(every), ts(value)};
    CHECK(timer_settime(t, flags, &s, 0) == 0);
}

/* a thread arms a timer on its own processor time and ends long before it */
static void *arms_and_ends(void *out) {
    timer_t t = make(CLOCK_THREAD_CPUTIME_ID, SIGEV_SIGNAL, SIGALRM, 0);
    arm(t, 0, 10 * SEC, 0);
    *(timer_t *)out = t;
    return 0;
}

extern unsigned long __os_timer_reports(void);

static atomic_int target_tid, parked_heard;
static void parked_handler(int sig) {
    (void)sig;
    atomic_fetch_add(&parked_heard, 1);
}
static void *parked(void *arg) {
    (void)arg;
    atomic_store(&target_tid, gettid());
    while (atomic_load(&parked_heard) < 3) pause();
    return 0;
}

/* A thread's periodic timer that expired while ignored is heard again once another thread installs a handler, the thread itself asleep. */
static void ignored_then_caught(void) {
    pthread_t th;
    CHECK(signal(SIGRTMIN, SIG_IGN) != SIG_ERR);
    CHECK(pthread_create(&th, 0, parked, 0) == 0);
    while (!atomic_load(&target_tid)) nap(1);
    struct sigevent ev = {0};
    ev.sigev_notify = SIGEV_THREAD_ID;
    ev.sigev_signo = SIGRTMIN;
    ev.sigev_notify_thread_id = atomic_load(&target_tid);
    timer_t t;
    CHECK(timer_create(CLOCK_MONOTONIC, &ev, &t) == 0);
    arm(t, 0, 10 * MS, 10 * MS);
    nap(100);
    CHECK(signal(SIGRTMIN, parked_handler) != SIG_ERR);
    until(&parked_heard, 3); /* (the timer still runs, so a `pause` begun after the third is woken too) */
    CHECK(pthread_join(th, 0) == 0);
    CHECK(timer_delete(t) == 0);
    CHECK(signal(SIGRTMIN, SIG_IGN) != SIG_ERR);
    catch(SIGRTMIN);
}

/* A periodic timer whose signal is blocked, or ignored, costs no wake at each period, and is heard again once the signal is taken or caught. */
static void blocked_and_ignored(void) {
    timer_t t = make(CLOCK_MONOTONIC, SIGEV_SIGNAL, SIGRTMIN, 77);
    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, SIGRTMIN);
    CHECK(pthread_sigmask(SIG_BLOCK, &set, 0) == 0);
    unsigned long before = __os_timer_reports();
    arm(t, 0, 10 * MS, 10 * MS);
    nap(300);
    CHECK(__os_timer_reports() - before <= 2);
    siginfo_t si;
    struct timespec bound = {5, 0};
    CHECK(sigtimedwait(&set, &si, &bound) == SIGRTMIN && si.si_code == SI_TIMER);
    CHECK(timer_getoverrun(t) >= 10);
    CHECK(sigtimedwait(&set, &si, &bound) == SIGRTMIN && si.si_code == SI_TIMER);
    CHECK(signal(SIGRTMIN, SIG_IGN) != SIG_ERR);
    CHECK(pthread_sigmask(SIG_UNBLOCK, &set, 0) == 0);
    nap(50);
    before = __os_timer_reports();
    nap(200);
    CHECK(__os_timer_reports() - before <= 2);
    int heard = atomic_load(&rts);
    catch(SIGRTMIN);
    until(&rts, heard + 3);
    CHECK(timer_delete(t) == 0);

    /* a thread's own periodic timer, ignored while it expires, is heard once its signal is blocked and waited for */
    CHECK(signal(SIGRTMIN, SIG_IGN) != SIG_ERR);
    struct sigevent ev = {0};
    ev.sigev_notify = SIGEV_THREAD_ID;
    ev.sigev_signo = SIGRTMIN;
    ev.sigev_value.sival_int = 78;
    ev.sigev_notify_thread_id = gettid();
    CHECK(timer_create(CLOCK_MONOTONIC, &ev, &t) == 0);
    arm(t, 0, 10 * MS, 10 * MS);
    nap(100);
    CHECK(pthread_sigmask(SIG_BLOCK, &set, 0) == 0);
    CHECK(sigtimedwait(&set, &si, &bound) == SIGRTMIN && si.si_code == SI_TIMER && si.si_value.sival_int == 78);
    CHECK(timer_delete(t) == 0);
    CHECK(pthread_sigmask(SIG_UNBLOCK, &set, 0) == 0);
    catch(SIGRTMIN);
}

static int alarm_test(void) {
    catch(SIGALRM);
    CHECK(alarm(1) == 0);
    CHECK(alarm(100) == 1);
    CHECK(alarm(1) == 100);
    until(&alarms, 1);
    CHECK(alarm(0) == 0);
    printf("alarm: a loop with no call heard it\n");

    struct itimerval every = {{0, 20000}, {0, 20000}}, cur, off = {{0, 0}, {0, 0}};
    CHECK(setitimer(ITIMER_REAL, &every, 0) == 0);
    until(&alarms, 6);
    CHECK(getitimer(ITIMER_REAL, &cur) == 0 && cur.it_interval.tv_usec == 20000);
    CHECK(setitimer(ITIMER_REAL, &off, 0) == 0);
    printf("setitimer: it repeats\n");

    catch(SIGPROF);
    CHECK(setitimer(ITIMER_PROF, &every, 0) == 0);
    until(&profs, 3);
    CHECK(setitimer(ITIMER_PROF, &off, 0) == 0);
    printf("setitimer: ITIMER_PROF counts processor time\n");

    catch(SIGRTMIN);
    timer_t t = make(CLOCK_MONOTONIC, SIGEV_SIGNAL, SIGRTMIN, 77);
    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, SIGRTMIN);
    CHECK(pthread_sigmask(SIG_BLOCK, &set, 0) == 0);
    counted = t;
    atomic_store(&counting, 1);
    arm(t, 0, 10 * MS, 10 * MS);
    nap(105);
    CHECK(pthread_sigmask(SIG_UNBLOCK, &set, 0) == 0);
    until(&rts, 1);
    CHECK(timer_delete(t) == 0);
    CHECK(timer_delete(t) == -1 && errno == EINVAL);
    /* (read in the handler, where the signal is blocked: the overrun is the last signal's, and the next, a period later, replaces it) */
    CHECK(atomic_load(&overrun_seen) >= 8);
    printf("timer_create: one signal for many expirations, the rest counted\n");

    /* a blocked signal taken by sigwait: nothing interrupts the thread, the wait hears of the post */
    t = make(CLOCK_REALTIME, SIGEV_SIGNAL, SIGALRM, 0);
    sigemptyset(&set);
    sigaddset(&set, SIGALRM);
    CHECK(pthread_sigmask(SIG_BLOCK, &set, 0) == 0);
    for (int i = 0; i < 3; i++) {
        struct timespec bound = {5, 0};
        arm(t, 0, (i == 0 ? 30 : 200) * MS, 0);
        CHECK(sigtimedwait(&set, 0, &bound) == SIGALRM);
        printf("sigwait %d\n", i);
        fflush(stdout);
    }
    CHECK(pthread_sigmask(SIG_UNBLOCK, &set, 0) == 0);
    CHECK(timer_delete(t) == 0);
    printf("timer_create: sigwait takes it\n");

    t = make(CLOCK_THREAD_CPUTIME_ID, SIGEV_SIGNAL, SIGRTMIN, 77);
    int before = atomic_load(&rts);
    long long cpu = ns_on(CLOCK_THREAD_CPUTIME_ID);
    arm(t, 0, 30 * MS, 0);
    nap(60);
    CHECK(atomic_load(&rts) == before); /* a sleeping thread uses none */
    until(&rts, before + 1);
    CHECK(ns_on(CLOCK_THREAD_CPUTIME_ID) - cpu >= 30 * MS);
    CHECK(timer_delete(t) == 0);
    printf("timer_create: a CPU-time clock runs with the processor\n");

    t = make(CLOCK_REALTIME, SIGEV_THREAD, 0, 5);
    arm(t, TIMER_ABSTIME, ns_on(CLOCK_REALTIME) + 20 * MS, 0);
    until(&calls, 1);
    CHECK(timer_delete(t) == 0);
    printf("timer_create: SIGEV_THREAD runs the function\n");

    t = make(CLOCK_MONOTONIC, SIGEV_NONE, 0, 0);
    arm(t, 0, 5 * SEC, 0);
    struct itimerspec left;
    CHECK(timer_gettime(t, &left) == 0 && left.it_value.tv_sec >= 3 && left.it_value.tv_sec <= 5);
    CHECK(timer_delete(t) == 0);
    printf("timer_create: SIGEV_NONE counts down\n");

    int heard = atomic_load(&alarms);
    pthread_t th;
    CHECK(pthread_create(&th, 0, arms_and_ends, &t) == 0 && pthread_join(th, 0) == 0);
    nap(200);
    CHECK(atomic_load(&alarms) == heard);
    CHECK(timer_delete(t) == 0);
    printf("timer_create: a thread's end fires nothing\n");

    sigemptyset(&set);
    sigaddset(&set, SIGRTMIN);
    CHECK(pthread_sigmask(SIG_BLOCK, &set, 0) == 0);
    int fd = signalfd(-1, &set, 0);
    CHECK(fd >= 0);
    t = make(CLOCK_MONOTONIC, SIGEV_SIGNAL, SIGRTMIN, 9);
    arm(t, 0, 20 * MS, 0);
    struct signalfd_siginfo si;
    CHECK(read(fd, &si, sizeof si) == sizeof si);
    CHECK(si.ssi_code == SI_TIMER && si.ssi_int == 9 && si.ssi_ptr == 9 && si.ssi_overrun == 0);
    CHECK(close(fd) == 0 && timer_delete(t) == 0);
    CHECK(pthread_sigmask(SIG_UNBLOCK, &set, 0) == 0);
    printf("signalfd: a timer's signal and its value\n");
    blocked_and_ignored();
    ignored_then_caught();

    struct timespec soon = ts(MS);
    CHECK(clock_nanosleep(CLOCK_REALTIME_COARSE, TIMER_ABSTIME, &soon, 0) == ENOTSUP);
    return 0;
}

static int alarmexec_test(const char *self) {
    int status;
    /* (a wait for any child that sleeps with two of them running: with no process server it watches both at once) */
    for (int i = 0; i < 2; i++) {
        pid_t c = fork();
        CHECK(c >= 0);
        if (c == 0) {
            struct timespec d = ts(50 * MS);
            nanosleep(&d, 0);
            _exit(0);
        }
    }
    for (int i = 0; i < 2; i++)
        CHECK(waitpid(-1, &status, 0) > 0 && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(alarm(30) == 0);
    pid_t p = fork();
    CHECK(p >= 0);
    if (p == 0)
        _exit(alarm(0) == 0 ? 0 : 1);
    CHECK(waitpid(p, &status, 0) == p && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    printf("fork: the child has no alarm\n");
    fflush(stdout);
    char *av[] = {(char *)"ctest", (char *)"timers", (char *)"execed", 0};
    execv(self, av);
    CHECK(0);
    return 1;
}
static int execed_test(void) {
    unsigned left = alarm(0);
    CHECK(left >= 1 && left <= 30);
    printf("exec: the program has the time left\n");
    return 0;
}

static atomic_int woke;
static long long deadline_real;
static int sleeper_kind;
static sem_t sem;
static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cv = PTHREAD_COND_INITIALIZER;

static void *sleeper(void *arg) {
    (void)arg;
    struct timespec at = ts(deadline_real);
    if (sleeper_kind == 0) {
        CHECK(clock_nanosleep(CLOCK_REALTIME, TIMER_ABSTIME, &at, 0) == 0);
    } else if (sleeper_kind == 1) {
        CHECK(sem_timedwait(&sem, &at) == -1 && errno == ETIMEDOUT);
    } else if (sleeper_kind == 2) {
        CHECK(pthread_mutex_lock(&mu) == 0);
        int r;
        while ((r = pthread_cond_timedwait(&cv, &mu, &at)) == 0)
            ;
        CHECK(r == ETIMEDOUT);
        CHECK(pthread_mutex_unlock(&mu) == 0);
    } else {
        int fd = timerfd_create(CLOCK_REALTIME, 0);
        struct itimerspec s = {{0, 0}, at};
        uint64_t n;
        CHECK(fd >= 0 && timerfd_settime(fd, TFD_TIMER_ABSTIME, &s, 0) == 0);
        CHECK(read(fd, &n, sizeof n) == sizeof n && n == 1);
        CHECK(close(fd) == 0);
    }
    CHECK(ns_on(CLOCK_REALTIME) >= deadline_real);
    atomic_store(&woke, 1);
    return 0;
}

static void set_clock(long long ns) {
    struct timespec t = ts(ns);
    CHECK(clock_settime(CLOCK_REALTIME, &t) == 0);
}

static int step_test(void) {
    static const char *names[] = {"clock_nanosleep", "sem_timedwait", "pthread_cond_timedwait", "timerfd"};
    CHECK(sem_init(&sem, 0, 0) == 0);
    for (sleeper_kind = 0; sleeper_kind < 4; sleeper_kind++) {
        atomic_store(&woke, 0);
        long long start = ns_on(CLOCK_MONOTONIC);
        deadline_real = ns_on(CLOCK_REALTIME) + 600 * SEC;
        pthread_t th;
        CHECK(pthread_create(&th, 0, sleeper, 0) == 0);
        nap(100);
        CHECK(!atomic_load(&woke));
        set_clock(deadline_real - 200 * MS);
        CHECK(pthread_join(th, 0) == 0);
        /* (ten minutes off before the step: the bound only tells a wake at the step from no wake) */
        CHECK(ns_on(CLOCK_MONOTONIC) - start < 60 * SEC);
        printf("a step forwards wakes %s\n", names[sleeper_kind]);
    }
    /* back: the sleeper stays until the new clock reaches the time */
    sleeper_kind = 0;
    atomic_store(&woke, 0);
    deadline_real = ns_on(CLOCK_REALTIME) + 300 * MS;
    long long start = ns_on(CLOCK_MONOTONIC);
    pthread_t th;
    CHECK(pthread_create(&th, 0, sleeper, 0) == 0);
    nap(50);
    set_clock(ns_on(CLOCK_REALTIME) - SEC);
    CHECK(pthread_join(th, 0) == 0);
    CHECK(ns_on(CLOCK_MONOTONIC) - start >= 1200 * MS);
    printf("a step backwards holds an absolute sleeper\n");

    catch(SIGRTMIN);
    timer_t t = make(CLOCK_REALTIME, SIGEV_SIGNAL, SIGRTMIN, 77);
    long long at = ns_on(CLOCK_REALTIME) + 600 * SEC;
    arm(t, TIMER_ABSTIME, at, 0);
    set_clock(at);
    until(&rts, 1);
    CHECK(timer_delete(t) == 0);
    printf("a step forwards fires a realtime timer\n");

    int fd = timerfd_create(CLOCK_REALTIME, 0);
    struct itimerspec s = {{0, 0}, ts(ns_on(CLOCK_REALTIME) + 600 * SEC)};
    CHECK(fd >= 0 && timerfd_settime(fd, TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET, &s, 0) == 0);
    set_clock(ns_on(CLOCK_REALTIME) + 5 * SEC);
    uint64_t n;
    CHECK(read(fd, &n, sizeof n) == -1 && errno == ECANCELED);
    CHECK(close(fd) == 0);
    /* (a one-shot that has expired and been read does not expire again after a cancel) */
    fd = timerfd_create(CLOCK_REALTIME, TFD_NONBLOCK);
    struct itimerspec due = {{0, 0}, ts(ns_on(CLOCK_REALTIME))};
    CHECK(fd >= 0 && timerfd_settime(fd, TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET, &due, 0) == 0);
    nap(20);
    CHECK(read(fd, &n, sizeof n) == sizeof n && n == 1);
    set_clock(ns_on(CLOCK_REALTIME) + 5 * SEC);
    nap(100);
    CHECK(read(fd, &n, sizeof n) == -1 && errno == ECANCELED);
    CHECK(read(fd, &n, sizeof n) == -1 && errno == EAGAIN);
    CHECK(close(fd) == 0);
    printf("a step cancels a timerfd that asked\n");
    return 0;
}

/* Two absolute wall-clock timerfds live through a failed `exec` and then one that succeeds; then the clock is stepped, by a child forked before. As Linux: the
 * one fires at its time by the new clock, and the one that asked is cancelled. */
static int stepexec_test(const char *self) {
    int go[2];
    CHECK(pipe(go) == 0);
    long long at = ns_on(CLOCK_REALTIME) + 600 * SEC;
    pid_t p = fork();
    CHECK(p >= 0);
    if (p == 0) {
        char c;
        close(go[1]);
        CHECK(read(go[0], &c, 1) == 1);
        set_clock(at - 200 * MS);
        _exit(0);
    }
    struct itimerspec s = {{0, 0}, ts(at)};
    int a = timerfd_create(CLOCK_REALTIME, TFD_NONBLOCK), b = timerfd_create(CLOCK_REALTIME, TFD_NONBLOCK);
    CHECK(a >= 0 && timerfd_settime(a, TFD_TIMER_ABSTIME, &s, 0) == 0);
    CHECK(b >= 0 && timerfd_settime(b, TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET, &s, 0) == 0);
    CHECK(dup2(a, 20) == 20 && dup2(b, 21) == 21 && dup2(go[1], 22) == 22);
    CHECK(close(a) == 0 && close(b) == 0 && close(go[0]) == 0 && close(go[1]) == 0);
    char when[32], child[16];
    snprintf(when, sizeof when, "%lld", at);
    snprintf(child, sizeof child, "%d", (int)p);
    char *none[] = {(char *)"nothing", 0};
    execv("/bin/nosuch", none);
    /* (the alarm goes to the program too: with it and the timerfds, the program still hears the process server, as its `waitpid` shows) */
    alarm(50);
    char *av[] = {(char *)"ctest", (char *)"timers", (char *)"stepexeced", when, child, 0};
    execv(self, av);
    CHECK(0);
    return 1;
}
static int stepexeced_test(long long at, pid_t setter) {
    uint64_t n;
    int status;
    struct pollfd a = {20, POLLIN, 0}, b = {21, POLLIN, 0};
    CHECK(read(20, &n, sizeof n) == -1 && errno == EAGAIN);
    CHECK(write(22, "g", 1) == 1);
    CHECK(waitpid(setter, &status, 0) == setter && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    /* (ten minutes off before the step: the bound only tells a wake at the step from no wake) */
    CHECK(poll(&a, 1, 20000) == 1);
    CHECK(read(20, &n, sizeof n) == sizeof n && n == 1);
    CHECK(ns_on(CLOCK_REALTIME) >= at);
    printf("a step after exec fires the inherited realtime timerfd\n");
    CHECK(poll(&b, 1, 20000) == 1);
    CHECK(read(21, &n, sizeof n) == -1 && errno == ECANCELED);
    printf("a step after exec cancels the inherited timerfd that asked\n");
    return 0;
}

static int nocall_test(void) {
    struct timespec a;
    struct timeval v;
    CHECK(clock_gettime(CLOCK_REALTIME, &a) == 0);
    unsigned long before = __os_syscall_count();
    long long last = 0;
    for (int i = 0; i < 1000; i++) {
        long long now = ns_on(CLOCK_REALTIME);
        CHECK(now >= last);
        last = now;
        CHECK(gettimeofday(&v, 0) == 0);
        CHECK(time(0) >= v.tv_sec);
    }
    unsigned long made = __os_syscall_count() - before;
    CHECK(made == 0);
    printf("the wall clock costs no system call: year %lld\n", 1970 + last / SEC / 31556952);
    return 0;
}

static int date_test(void) {
    time_t now = time(0);
    char day[32];
    CHECK(strftime(day, sizeof day, "%F", gmtime(&now)) > 0);
    printf("%s\n", day);
    struct timespec t = {now, 0};
    CHECK(clock_settime(CLOCK_REALTIME, &t) == -1 && errno == EPERM);
    printf("and it may not be set\n");
    return 0;
}

int timers_test(int argc, char **argv) {
    const char *what = argc > 2 ? argv[2] : "";
    if (strcmp(what, "alarmloop") == 0) {
        alarm(1);
        for (;;)
            spin++;
    }
    if (strcmp(what, "alarm") == 0)
        return alarm_test();
    if (strcmp(what, "exec") == 0)
        return alarmexec_test(argv[0]);
    if (strcmp(what, "execed") == 0)
        return execed_test();
    if (strcmp(what, "step") == 0)
        return step_test();
    if (strcmp(what, "stepexec") == 0)
        return stepexec_test(argv[0]);
    if (strcmp(what, "stepexeced") == 0 && argc > 4)
        return stepexeced_test(atol(argv[3]), (pid_t)atoi(argv[4]));
    if (strcmp(what, "nocall") == 0)
        return nocall_test();
    if (strcmp(what, "date") == 0)
        return date_test();
    return 2;
}
