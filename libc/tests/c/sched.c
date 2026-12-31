/* `ctest sched full|capped` (SCHED-SMP-SPEC 5.9): the scheduling calls of the C library. `full` runs in a job with no limit on priority, `capped` in one
 * whose highest priority is 20, as every program the launcher starts is: there every real-time policy is EPERM. What the calls report is what
 * `object_get_info` reads of the thread, so a call that did not reach the kernel fails a line. The Open POSIX cases of the same calls run with
 * `ctest pts sched`; what is here is what they do not look at. */
#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <semaphore.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

int sched_test(int argc, char **argv);
int __os_test_sched_effective(void);
int __os_test_service_prio(void);

static int failures;
static void check(const char *what, int ok) {
    if (!ok) failures++;
    printf("%s: %s\n", ok ? "ok" : "FAIL", what);
    fflush(stdout);
}

/* The calling thread runs as `policy` at `priority`, by the thread's own call and by the process's. */
static int runs_as(pthread_t t, int policy, int priority) {
    int p = -1;
    struct sched_param sp = {-1};
    return pthread_getschedparam(t, &p, &sp) == 0 && p == policy && sp.sched_priority == priority;
}

static int set(pthread_t t, int policy, int priority) {
    struct sched_param sp = {priority};
    return pthread_setschedparam(t, policy, &sp);
}

static int fails_with(int r, int e) { return r == -1 && errno == e; }

static void arguments(void) {
    struct sched_param sp = {0};
    struct timespec ts;
    check("the ranges of the policies",
          sched_get_priority_min(SCHED_OTHER) == 0 && sched_get_priority_max(SCHED_OTHER) == 0 && sched_get_priority_min(SCHED_FIFO) == 1
              && sched_get_priority_max(SCHED_FIFO) == 32 && sched_get_priority_min(SCHED_RR) == 1 && sched_get_priority_max(SCHED_RR) == 32);
    check("no range for a policy that is not one", fails_with(sched_get_priority_min(99), EINVAL) && fails_with(sched_get_priority_max(-1), EINVAL));
    check("a program starts in the normal policy", runs_as(pthread_self(), SCHED_OTHER, 0) && sched_getscheduler(0) == SCHED_OTHER
              && sched_getscheduler(getpid()) == SCHED_OTHER && sched_getparam(0, &sp) == 0 && sp.sched_priority == 0);
    check("the normal policy can always be set", set(pthread_self(), SCHED_OTHER, 0) == 0 && pthread_setschedprio(pthread_self(), 0) == 0);
    check("a priority that is not the policy's is EINVAL",
          set(pthread_self(), SCHED_OTHER, 1) == EINVAL && set(pthread_self(), SCHED_FIFO, 0) == EINVAL && set(pthread_self(), SCHED_RR, 33) == EINVAL
              && set(pthread_self(), 99, 1) == EINVAL && pthread_setschedprio(pthread_self(), 1) == EINVAL);
    sp.sched_priority = 1;
    check("a negative pid is EINVAL", fails_with(sched_setscheduler(-1, SCHED_FIFO, &sp), EINVAL) && fails_with(sched_getscheduler(-1), EINVAL));
    check("a pid of no process is ESRCH", fails_with(sched_setscheduler(99999, SCHED_FIFO, &sp), ESRCH) && fails_with(sched_getparam(99999, &sp), ESRCH));
    check("the slice of a normal thread is 10 ms", sched_rr_get_interval(0, &ts) == 0 && ts.tv_sec == 0 && ts.tv_nsec == 10000000);
    check("sysconf has the options", sysconf(_SC_PRIORITY_SCHEDULING) == 200809L && sysconf(_SC_THREAD_PRIORITY_SCHEDULING) == 200809L);
}

static void attributes(void) {
    pthread_attr_t a;
    int inherit = -1, policy = -1, scope = -1;
    struct sched_param sp = {-1};
    pthread_attr_init(&a);
    check("an attribute object inherits, in the normal policy",
          pthread_attr_getinheritsched(&a, &inherit) == 0 && inherit == PTHREAD_INHERIT_SCHED && pthread_attr_getschedpolicy(&a, &policy) == 0
              && policy == SCHED_OTHER && pthread_attr_getschedparam(&a, &sp) == 0 && sp.sched_priority == 0
              && pthread_attr_getscope(&a, &scope) == 0 && scope == PTHREAD_SCOPE_SYSTEM);
    sp.sched_priority = 3;
    check("a priority is checked against the object's policy", pthread_attr_setschedparam(&a, &sp) == EINVAL);
    check("policy, priority and inheritance are kept",
          pthread_attr_setschedpolicy(&a, SCHED_RR) == 0 && pthread_attr_setschedparam(&a, &sp) == 0
              && pthread_attr_setinheritsched(&a, PTHREAD_EXPLICIT_SCHED) == 0 && pthread_attr_getschedpolicy(&a, &policy) == 0 && policy == SCHED_RR
              && (sp.sched_priority = 0, pthread_attr_getschedparam(&a, &sp) == 0) && sp.sched_priority == 3
              && pthread_attr_getinheritsched(&a, &inherit) == 0 && inherit == PTHREAD_EXPLICIT_SCHED);
    check("what is not a policy, an inheritance or a scope is refused",
          pthread_attr_setschedpolicy(&a, 99) == EINVAL && pthread_attr_setinheritsched(&a, 99) == EINVAL && pthread_attr_setscope(&a, 99) == EINVAL
              && pthread_attr_setscope(&a, PTHREAD_SCOPE_PROCESS) == ENOTSUP && pthread_attr_setscope(&a, PTHREAD_SCOPE_SYSTEM) == 0);
    pthread_attr_destroy(&a);
}

static volatile int ran;
static void *mark(void *arg) {
    (void)arg;
    ran = 1;
    return NULL;
}

/* A thread made with `policy` at `priority` (explicit), or inheriting (`policy` -1): what it says it runs as is `want_policy`, `want_priority`. */
struct report {
    int policy, priority;
    sem_t done;
};
static void *report(void *arg) {
    struct report *r = arg;
    struct sched_param sp = {-1};
    pthread_getschedparam(pthread_self(), &r->policy, &sp);
    r->priority = sp.sched_priority;
    sem_post(&r->done);
    return NULL;
}

static int made(int policy, int priority, int want_policy, int want_priority) {
    pthread_attr_t a;
    pthread_t t;
    struct report r = {.policy = -1};
    pthread_attr_init(&a);
    if (policy >= 0) {
        struct sched_param sp = {priority};
        pthread_attr_setinheritsched(&a, PTHREAD_EXPLICIT_SCHED);
        pthread_attr_setschedpolicy(&a, policy);
        pthread_attr_setschedparam(&a, &sp);
    }
    sem_init(&r.done, 0, 0);
    if (pthread_create(&t, &a, report, &r) != 0) return 0;
    sem_wait(&r.done);
    pthread_join(t, NULL);
    return r.policy == want_policy && r.priority == want_priority;
}

/* What a forked child runs as, and that it cannot set its parent's. */
static int forked(int want_policy, int want_priority) {
    fflush(stdout);
    pid_t parent = getpid();
    pid_t pid = fork();
    if (pid == 0) {
        struct sched_param sp = {1};
        int ok = runs_as(pthread_self(), want_policy, want_priority) && fails_with(sched_setscheduler(parent, SCHED_OTHER, &sp), EINVAL)
                 && (sp.sched_priority = 0, fails_with(sched_setscheduler(parent, SCHED_OTHER, &sp), EPERM))
                 && fails_with(sched_getscheduler(parent), EPERM);
        _exit(ok ? 0 : 1);
    }
    int st = 0;
    return pid > 0 && waitpid(pid, &st, 0) == pid && WIFEXITED(st) && WEXITSTATUS(st) == 0;
}

static void capped(void) {
    struct sched_param sp = {1};
    check("a real-time policy the job does not allow is EPERM", set(pthread_self(), SCHED_FIFO, 1) == EPERM && set(pthread_self(), SCHED_RR, 32) == EPERM);
    check("by the process's calls too", fails_with(sched_setscheduler(0, SCHED_FIFO, &sp), EPERM) && fails_with(sched_setscheduler(getpid(), SCHED_RR, &sp), EPERM));
    check("and the thread is as it was", runs_as(pthread_self(), SCHED_OTHER, 0));
    pthread_attr_t a;
    pthread_t t = 1;
    pthread_attr_init(&a);
    pthread_attr_setinheritsched(&a, PTHREAD_EXPLICIT_SCHED);
    pthread_attr_setschedpolicy(&a, SCHED_FIFO);
    pthread_attr_setschedparam(&a, &sp);
    check("a thread asked for at a real-time priority is not made", pthread_create(&t, &a, mark, NULL) == EPERM);
    /* (at once: the refused thread is gone when the call returns, so the process has one thread and may fork) */
    check("and leaves the process able to fork", forked(SCHED_OTHER, 0));
    check("and never ran a line", ran == 0);
    pthread_attr_setschedpolicy(&a, SCHED_OTHER);
    check("a priority that is not the attribute's policy's is EINVAL", pthread_create(&t, &a, mark, NULL) == EINVAL);
    check("a thread of the normal policy is made", made(SCHED_OTHER, 0, SCHED_OTHER, 0));
}

static sem_t go, back;
static pthread_t first;
static void *changes_the_first(void *arg) {
    struct sched_param sp = {0};
    int *ok = arg;
    *ok = set(first, SCHED_FIFO, 6) == 0 && runs_as(first, SCHED_FIFO, 6) && sched_getparam(getpid(), &sp) == 0 && sp.sched_priority == 6
          && (sp.sched_priority = 7, sched_setparam(getpid(), &sp) == 0) && runs_as(first, SCHED_FIFO, 7);
    return NULL;
}

static void *waits_to_be_told(void *arg) {
    int *ok = arg;
    sem_wait(&go);
    *ok = runs_as(pthread_self(), SCHED_RR, 4);
    sem_post(&back);
    return NULL;
}

static pthread_mutex_t lent;
static void *borrows_its_way_in(void *arg) {
    (void)arg;
    sem_post(&back);
    pthread_mutex_lock(&lent);
    pthread_mutex_unlock(&lent);
    return NULL;
}

/* A thread's scheduling does not report what a waiter on its lock lends it. */
static int not_the_lent_priority(int policy, int priority) {
    pthread_attr_t a;
    pthread_t t;
    struct sched_param sp = {20};
    pthread_attr_init(&a);
    pthread_attr_setinheritsched(&a, PTHREAD_EXPLICIT_SCHED);
    pthread_attr_setschedpolicy(&a, SCHED_FIFO);
    pthread_attr_setschedparam(&a, &sp);
    pthread_mutexattr_t ma;
    pthread_mutexattr_init(&ma);
    pthread_mutexattr_setprotocol(&ma, PTHREAD_PRIO_INHERIT);
    pthread_mutex_init(&lent, &ma);
    pthread_mutex_lock(&lent);
    if (pthread_create(&t, &a, borrows_its_way_in, NULL) != 0) return 0;
    sem_wait(&back);
    /* (the waiter is above this thread, so it has reached the lock and lent its priority before this thread goes on; the sleep is for the other harts) */
    struct timespec nap = {0, 20000000};
    for (int i = 0; i < 250 && __os_test_sched_effective() != 31 + 20; i++) nanosleep(&nap, NULL);
    /* (the waiter's FIFO 20 is lent, and is not what is reported) */
    int ok = __os_test_sched_effective() == 31 + 20 && runs_as(pthread_self(), policy, priority);
    pthread_mutex_unlock(&lent);
    pthread_join(t, NULL);
    return ok;
}

static volatile sig_atomic_t rang, expired_too, in_time, go_spin, refused;
static time_t spin_until;
static void on_alarm(int s) { (void)s; rang = 1; }
static void on_heard(union sigval v) { (void)v; expired_too = 1; }
/* Waits at the normal priority, then raises itself and computes: it takes the signal, which its starter blocks. */
static void *spins(void *arg) {
    struct timespec now, nap = {0, 1000000};
    sigset_t alrm;
    sigemptyset(&alrm);
    sigaddset(&alrm, SIGALRM);
    pthread_sigmask(SIG_UNBLOCK, &alrm, NULL);
    while (!go_spin) nanosleep(&nap, NULL);
    if (set(pthread_self(), SCHED_FIFO, *(int *)arg) != 0) refused = 1;
    do clock_gettime(CLOCK_MONOTONIC, &now);
    while (!(rang && expired_too) && now.tv_sec < spin_until);
    if (rang && expired_too) in_time = 1;
    return NULL;
}

/* A FIFO thread computing on every hart, raised from a normal one after the library's threads were made, holds off neither a signal nor a
 * `SIGEV_THREAD` expiry. */
static void heard_over_fifo_threads(int priority) {
    long harts = sysconf(_SC_NPROCESSORS_ONLN);
    int n = harts > 8 ? 8 : (int)harts, made = 0;
    pthread_t t[8];
    struct timespec now;
    struct sigevent ev = {0};
    struct itimerspec in = {{0, 0}, {1, 0}};
    timer_t timer;
    sigset_t alrm, old;
    pthread_attr_t a;
    struct sched_param sp = {priority};
    /* (the function's thread is above the spinning ones; where there is no level below 1, the job has no real-time budget and all of them take turns) */
    int spinning = priority > 1 ? priority - 1 : priority;
    pthread_attr_init(&a);
    pthread_attr_setinheritsched(&a, PTHREAD_EXPLICIT_SCHED);
    pthread_attr_setschedpolicy(&a, SCHED_FIFO);
    pthread_attr_setschedparam(&a, &sp);
    ev.sigev_notify_attributes = &a;
    ev.sigev_notify = SIGEV_THREAD;
    ev.sigev_notify_function = on_heard;
    rang = expired_too = in_time = go_spin = refused = 0;
    signal(SIGALRM, on_alarm);
    check("a timer that calls a function is made", timer_create(CLOCK_MONOTONIC, &ev, &timer) == 0);
    while (made < n && pthread_create(&t[made], NULL, spins, &spinning) == 0) made++;
    check("a thread is made for every hart", made == n);
    sigemptyset(&alrm);
    sigaddset(&alrm, SIGALRM);
    pthread_sigmask(SIG_BLOCK, &alrm, &old);
    clock_gettime(CLOCK_MONOTONIC, &now);
    spin_until = now.tv_sec + 8;
    alarm(1);
    timer_settime(timer, 0, &in, NULL);
    go_spin = 1;
    for (int i = 0; i < made; i++) pthread_join(t[i], NULL);
    pthread_sigmask(SIG_SETMASK, &old, NULL);
    check("every spinning thread was raised", !refused);
    check("a signal and a timer's function come while FIFO threads compute on every hart", in_time == 1);
    timer_delete(timer);
}

static volatile sig_atomic_t alarmed, killed;
static void on_alrm2(int sig) { (void)sig; alarmed = 1; }
static void on_usr2(int sig) { (void)sig; killed = 1; }
static long ms_since(const struct timespec *from) {
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return (now.tv_sec - from->tv_sec) * 1000 + (now.tv_nsec - from->tv_nsec) / 1000000;
}

/* A FIFO thread that never sleeps, in a process of its own, hears its `alarm` and then a `kill` from outside. On one hart the library's signal
 * thread runs in the normal band's share of it (NM1), so each comes within some 100 ms; the bounds here are far above that. */
static void a_looping_thread_is_signalled(void) {
    int ready[2], st = 0;
    char c = 0;
    if (pipe(ready) != 0) return;
    pid_t child = fork();
    if (child == 0) {
        struct timespec from;
        signal(SIGALRM, on_alrm2);
        signal(SIGUSR2, on_usr2);
        clock_gettime(CLOCK_MONOTONIC, &from);
        alarm(1);
        if (set(pthread_self(), SCHED_FIFO, 5) != 0 || write(ready[1], "r", 1) != 1) _exit(2);
        while (!alarmed && ms_since(&from) < 8000);
        long late = ms_since(&from) - 1000;
        while (!killed && ms_since(&from) < 8000);
        _exit(!alarmed || late > 1000 ? 3 : !killed ? 4 : 0);
    }
    /* (closed first: a child that fails before it writes is an end of file) */
    close(ready[1]);
    check("the looping child starts", child > 0 && read(ready[0], &c, 1) == 1);
    if (child <= 0) return; /* (`kill(-1)` would signal every process) */
    struct timespec nap = {1, 500000000}, sent;
    nanosleep(&nap, NULL);
    clock_gettime(CLOCK_MONOTONIC, &sent);
    int posted = kill(child, SIGUSR2) == 0;
    int ended = waitpid(child, &st, 0) == child;
    long took = ms_since(&sent);
    printf("sched: a looping FIFO thread ended %ld ms after the kill (status %d)\n", took, WIFEXITED(st) ? WEXITSTATUS(st) : -1);
    check("alarm and another process's kill reach it", posted && ended && WIFEXITED(st) && WEXITSTATUS(st) == 0 && took < 2000);
    close(ready[0]);
}

/* In a job whose highest priority is `max`: FIFO up to `max - 31` and no higher, which holds the policy's priorities to the kernel's levels. */
static void on_usr1(int s) { (void)s; }

static void edge(int max) {
    int top = max - 31;
    if (top >= 1) heard_over_fifo_threads(top);
    if (top >= 1)
        check("the highest real-time priority of the job is had", set(pthread_self(), SCHED_FIFO, top) == 0 && runs_as(pthread_self(), SCHED_FIFO, top));
    check("and the next is EPERM", set(pthread_self(), SCHED_FIFO, top < 0 ? 1 : top + 1) == EPERM);
    if (top >= 1) {
        signal(SIGUSR1, SIG_IGN);
        signal(SIGUSR1, on_usr1); /* (starts them) */
        check("with real time in use the signal threads run at the top of the normal band", __os_test_service_prio() == 31);
    }
}

static sem_t expired;
static volatile int expired_policy, expired_priority, expired_level;
static void on_expiry(union sigval v) {
    (void)v;
    struct sched_param sp;
    int policy = -1;
    pthread_getschedparam(pthread_self(), &policy, &sp);
    expired_policy = policy;
    expired_priority = sp.sched_priority;
    expired_level = __os_test_sched_effective();
    sem_post(&expired);
}

/* A `SIGEV_THREAD` timer made by the calling thread, with `attr` (NULL: none), runs its function at `level`, in `policy` at `priority`. */
static int function_runs_as(pthread_attr_t *attr, int level, int policy, int priority) {
    struct sigevent ev;
    timer_t tm;
    struct itimerspec it = {{0, 0}, {0, 1000000}};
    struct timespec limit;
    memset(&ev, 0, sizeof ev);
    ev.sigev_notify = SIGEV_THREAD;
    ev.sigev_notify_function = on_expiry;
    ev.sigev_notify_attributes = attr;
    sem_init(&expired, 0, 0);
    int armed = timer_create(CLOCK_MONOTONIC, &ev, &tm) == 0 && timer_settime(tm, 0, &it, NULL) == 0;
    clock_gettime(CLOCK_REALTIME, &limit);
    limit.tv_sec += 5;
    int ran = armed && sem_timedwait(&expired, &limit) == 0;
    timer_delete(tm);
    return ran && expired_level == level && expired_policy == policy && expired_priority == priority;
}

static void library_threads(void) {
    signal(SIGUSR1, on_usr1); /* (starts them) */
    set(pthread_self(), SCHED_FIFO, 9);
    check("with real time in use the signal threads run at the top of the normal band", __os_test_service_prio() == 31);
    pid_t c = fork();
    if (c == 0) _exit(__os_test_service_prio() == 31 ? 0 : 1);
    int st = 0;
    check("in its fork child too", c > 0 && waitpid(c, &st, 0) == c && WIFEXITED(st) && WEXITSTATUS(st) == 0);
    pthread_attr_t a;
    struct sched_param sp = {3};
    check("a timer's function runs as the thread that made the timer: FIFO", function_runs_as(NULL, 31 + 9, SCHED_FIFO, 9));
    set(pthread_self(), SCHED_OTHER, 0);
    check("and a normal thread's at its own priority, not the library's", function_runs_as(NULL, 10, SCHED_OTHER, 0));
    pthread_attr_init(&a);
    pthread_attr_setinheritsched(&a, PTHREAD_EXPLICIT_SCHED);
    pthread_attr_setschedpolicy(&a, SCHED_FIFO);
    pthread_attr_setschedparam(&a, &sp);
    check("or as the timer's attributes say", function_runs_as(&a, 31 + 3, SCHED_FIFO, 3));
}

static void full(void) {
    struct sched_param sp = {0};
    struct timespec ts;
    check("FIFO is set and read back", set(pthread_self(), SCHED_FIFO, 1) == 0 && runs_as(pthread_self(), SCHED_FIFO, 1) && sched_getscheduler(0) == SCHED_FIFO);
    check("a FIFO thread has no slice", sched_rr_get_interval(0, &ts) == 0 && ts.tv_sec == 0 && ts.tv_nsec == 0);
    check("RR is set and read back", set(pthread_self(), SCHED_RR, 32) == 0 && runs_as(pthread_self(), SCHED_RR, 32) && sched_getscheduler(getpid()) == SCHED_RR);
    check("the priority alone keeps the policy", pthread_setschedprio(pthread_self(), 5) == 0 && runs_as(pthread_self(), SCHED_RR, 5));
    check("back to the normal policy", set(pthread_self(), SCHED_OTHER, 0) == 0 && runs_as(pthread_self(), SCHED_OTHER, 0));
    sp.sched_priority = 2;
    check("sched_setscheduler answers 0", sched_setscheduler(0, SCHED_FIFO, &sp) == 0 && runs_as(pthread_self(), SCHED_FIFO, 2));
    sp.sched_priority = 3;
    check("sched_setparam keeps the policy", sched_setparam(0, &sp) == 0 && runs_as(pthread_self(), SCHED_FIFO, 3));
    set(pthread_self(), SCHED_OTHER, 0);

    int ok = 0;
    pthread_t t;
    first = pthread_self();
    pthread_create(&t, NULL, changes_the_first, &ok);
    pthread_join(t, NULL);
    check("another thread sets the first thread's, by pthread_t and by pid", ok && runs_as(pthread_self(), SCHED_FIFO, 7));
    set(pthread_self(), SCHED_OTHER, 0);

    sem_init(&go, 0, 0);
    sem_init(&back, 0, 0);
    ok = 0;
    pthread_create(&t, NULL, waits_to_be_told, &ok);
    pthread_detach(t);
    int r = set(t, SCHED_RR, 4);
    int read = runs_as(t, SCHED_RR, 4);
    sem_post(&go);
    sem_wait(&back);
    check("a detached thread's is set and read by another", r == 0 && read && ok);

    check("a thread is made at the priority asked for", made(SCHED_FIFO, 7, SCHED_FIFO, 7) && made(SCHED_RR, 8, SCHED_RR, 8));
    set(pthread_self(), SCHED_RR, 9);
    check("a thread inherits its creator's policy and priority", made(-1, 0, SCHED_RR, 9));
    check("an explicit normal policy is not inherited from a real-time creator", made(SCHED_OTHER, 0, SCHED_OTHER, 0));
    check("a fork child is scheduled as its parent", forked(SCHED_RR, 9));
    set(pthread_self(), SCHED_FIFO, 9);
    check("a FIFO thread's child thread is FIFO", made(-1, 0, SCHED_FIFO, 9));
    check("a lent priority is not reported to a real-time thread", not_the_lent_priority(SCHED_FIFO, 9));
    set(pthread_self(), SCHED_OTHER, 0);
    check("nor to a normal one", not_the_lent_priority(SCHED_OTHER, 0));
    check("a normal parent's fork child is normal", forked(SCHED_OTHER, 0));
    library_threads();
    heard_over_fifo_threads(20);
    a_looping_thread_is_signalled();
}

int sched_test(int argc, char **argv) {
    const char *mode = argc > 2 ? argv[2] : "capped";
    if (strncmp(mode, "cap", 3) == 0 && mode[3] >= '0' && mode[3] <= '9') {
        edge(atoi(mode + 3));
    } else {
        arguments();
        attributes();
        if (strcmp(mode, "full") == 0)
            full();
        else
            capped();
    }
    printf("sched: %d failures\n", failures);
    return failures != 0;
}
