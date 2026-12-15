/* EPL2 (OD280): `eventfd`, `timerfd` and `signalfd`, each alone and inside an epoll set. The transcript is a Linux host's
 * (`fdkinds.expected`; `scripts/posix_tests.py --fdkinds-c`), and the OS's run must print the same.
 *
 * Nothing is ordered by time: a timer's expiries are counted, a thread's progress is known from what it wrote or from a join, and a
 * wait with a limit is only how a lost wakeup would be seen. The parts that `fork` come before the parts that make threads. */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/select.h>
#include <sys/signalfd.h>
#include <sys/time.h>
#include <sys/timerfd.h>
#include <sys/wait.h>

static int failures;

#define CHECK(cond, what)                                                                                             \
    do {                                                                                                              \
        if (cond)                                                                                                     \
            printf("ok: %s\n", what);                                                                                 \
        else {                                                                                                        \
            printf("FAIL: %s (errno %d)\n", what, errno);                                                             \
            failures++;                                                                                               \
        }                                                                                                             \
        fflush(stdout);                                                                                               \
    } while (0)

#define MOST 0xfffffffffffffffeULL
#define ROUNDS 10000
#define LONG_WAIT 20000 /* ms: only a lost wakeup reaches it */

/* What `poll` says of `fd` now. */
static int ready(int fd) {
    struct pollfd p = {fd, POLLIN | POLLOUT, 0};
    if (poll(&p, 1, 0) < 0) return -1;
    return p.revents;
}

static int add(int ep, int fd, unsigned events) {
    struct epoll_event e;
    memset(&e, 0, sizeof e);
    e.events = events;
    e.data.fd = fd;
    return epoll_ctl(ep, EPOLL_CTL_ADD, fd, &e);
}

/* The events of the one descriptor of the set that is ready (0: none is). */
static unsigned waited(int ep, int timeout) {
    struct epoll_event e[4];
    int n;
    do {
        n = epoll_wait(ep, e, 4, timeout);
    } while (n < 0 && errno == EINTR);
    return n == 1 ? e[0].events : 0;
}

static int takes(int fd, uint64_t want) {
    uint64_t v = 0;
    ssize_t n = read(fd, &v, sizeof v);
    if (n == sizeof v && v == want) return 1;
    printf("DEBUG read %zd, value %llu, wanted %llu (errno %d)\n", n, (unsigned long long)v, (unsigned long long)want, errno);
    return 0;
}

static int empty(int fd) {
    uint64_t v;
    return read(fd, &v, sizeof v) < 0 && errno == EAGAIN;
}

static int puts64(int fd, uint64_t v) { return write(fd, &v, sizeof v) == sizeof v; }

/* ------------------------------------------------------------------------------------------------ eventfd */

static void *reads_one(void *arg) {
    static uint64_t got;
    got = 0;
    if (read(*(int *)arg, &got, sizeof got) != sizeof got) got = 0;
    return &got;
}

static void *writes_five(void *arg) {
    static int done;
    done = puts64(*(int *)arg, 5);
    return &done;
}

static void *writes_rounds(void *arg) {
    for (int i = 0; i < ROUNDS; i++)
        if (!puts64(*(int *)arg, 1)) return NULL;
    return arg;
}

/* Answer each value of `a` with one on `b`. */
static void *answers(void *arg) {
    int *fds = arg;
    for (int i = 0; i < ROUNDS; i++) {
        uint64_t v;
        if (read(fds[0], &v, sizeof v) != sizeof v || v != 1 || !puts64(fds[1], 1)) return NULL;
    }
    return arg;
}

static volatile sig_atomic_t alarms;
static void on_alarm(int s) {
    (void)s;
    alarms++;
}

static void eventfds(void) {
    CHECK(eventfd(0, 12345) < 0 && errno == EINVAL, "an unknown flag is EINVAL");
    int fd = eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC);
    CHECK(fd >= 0 && (fcntl(fd, F_GETFL) & O_NONBLOCK) && (fcntl(fd, F_GETFL) & O_ACCMODE) == O_RDWR, "an eventfd that does not block");
    CHECK(empty(fd) && ready(fd) == POLLOUT, "a counter at 0 is writable only");
    CHECK(puts64(fd, 3) && puts64(fd, 4) && ready(fd) == (POLLIN | POLLOUT), "written: readable and writable");
    CHECK(takes(fd, 7) && empty(fd), "a read takes the whole sum");
    uint32_t small = 1;
    CHECK(read(fd, &small, sizeof small) < 0 && errno == EINVAL, "a read of 4 bytes is EINVAL");
    CHECK(read(fd, &small, 0) < 0 && errno == EINVAL, "and of none");
    CHECK(write(fd, &small, sizeof small) < 0 && errno == EINVAL, "a write of 4 bytes is EINVAL");
    uint64_t all = ~0ULL;
    CHECK(write(fd, &all, sizeof all) < 0 && errno == EINVAL, "the value of all ones is EINVAL");
    CHECK(puts64(fd, MOST) && ready(fd) == POLLIN, "a full counter is readable only");
    uint64_t one = 1;
    CHECK(write(fd, &one, sizeof one) < 0 && errno == EAGAIN && puts64(fd, 0), "no room for 1, room for 0");
    CHECK(takes(fd, MOST) && ready(fd) == POLLOUT, "and is taken whole");
    CHECK(eventfd_write(fd, 9) == 0, "eventfd_write");
    eventfd_t got = 0;
    CHECK(eventfd_read(fd, &got) == 0 && got == 9, "eventfd_read");
    int other = dup(fd);
    CHECK(other >= 0 && puts64(other, 2) && takes(fd, 2), "a dup is the same counter");
    close(other);
    fd_set r;
    struct timeval now = {0, 0};
    FD_ZERO(&r);
    FD_SET(fd, &r);
    CHECK(puts64(fd, 1) && select(fd + 1, &r, NULL, NULL, &now) == 1 && FD_ISSET(fd, &r), "select sees it readable");
    CHECK(takes(fd, 1), "read");

    int sem = eventfd(3, EFD_SEMAPHORE | EFD_NONBLOCK);
    CHECK(sem >= 0 && takes(sem, 1) && takes(sem, 1) && takes(sem, 1) && empty(sem), "a semaphore eventfd counts down by 1");
    CHECK(puts64(sem, 2) && takes(sem, 1) && ready(sem) == (POLLIN | POLLOUT) && takes(sem, 1) && ready(sem) == POLLOUT,
          "and is readable until it is 0");
    close(sem);

    int ep = epoll_create1(EPOLL_CLOEXEC);
    CHECK(add(ep, fd, EPOLLIN) == 0 && waited(ep, 0) == 0, "in an epoll set, not readable");
    CHECK(puts64(fd, 1) && waited(ep, 0) == EPOLLIN && waited(ep, 0) == EPOLLIN, "readable, as long as it is");
    CHECK(takes(fd, 1) && waited(ep, 0) == 0, "and not once it is read");

    /* across a fork: one counter */
    int blocking = eventfd(0, 0);
    fflush(stdout);
    pid_t child = fork();
    if (child == 0) _exit(puts64(blocking, 11) && puts64(fd, 13) ? 0 : 1);
    int status = -1;
    CHECK(child > 0 && takes(blocking, 11), "a fork child's write wakes the parent's read");
    CHECK(waited(ep, LONG_WAIT) == EPOLLIN && takes(fd, 13), "and the parent's epoll set");
    CHECK(waitpid(child, &status, 0) == child && status == 0, "the child is waited for");

    pthread_t t;
    void *res = NULL;
    pthread_create(&t, NULL, reads_one, &blocking);
    usleep(20000);
    CHECK(puts64(blocking, 6) && pthread_join(t, &res) == 0 && *(uint64_t *)res == 6, "a blocked read is woken by a write");

    CHECK(puts64(blocking, MOST - 2), "almost full");
    pthread_create(&t, NULL, writes_five, &blocking);
    usleep(20000);
    CHECK(takes(blocking, MOST - 2) && pthread_join(t, &res) == 0 && *(int *)res == 1 && takes(blocking, 5),
          "a write with no room waits for a read");

    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_alarm;
    sigaction(SIGALRM, &sa, NULL);
    struct itimerval it = {{0, 50000}, {0, 50000}}; /* (periodic: one that fired before the read does not leave it for ever) */
    setitimer(ITIMER_REAL, &it, NULL);
    uint64_t v;
    CHECK(read(blocking, &v, sizeof v) < 0 && errno == EINTR && alarms >= 1, "a signal interrupts a blocked read");
    memset(&it, 0, sizeof it);
    setitimer(ITIMER_REAL, &it, NULL);
    signal(SIGALRM, SIG_DFL);

    /* a writer and a reader racing: no readiness is lost and nothing is counted twice */
    uint64_t sum = 0;
    int stale = 0;
    pthread_create(&t, NULL, writes_rounds, &fd);
    while (sum < ROUNDS) {
        if (waited(ep, LONG_WAIT) != EPOLLIN) break;
        if (read(fd, &v, sizeof v) == sizeof v)
            sum += v;
        else
            stale++; /* told readable with nothing there */
    }
    CHECK(pthread_join(t, &res) == 0 && res != NULL && sum == ROUNDS, "10000 writes racing reads through epoll all arrive");
    CHECK(stale == 0, "and it was never readable with nothing to read");
    CHECK(waited(ep, 0) == 0 && ready(fd) == POLLOUT, "after which it is empty");

    int pair[2] = {eventfd(0, 0), eventfd(0, 0)};
    pthread_create(&t, NULL, answers, pair);
    int rounds = 0;
    for (; rounds < ROUNDS; rounds++)
        if (!puts64(pair[0], 1) || !takes(pair[1], 1)) break;
    CHECK(pthread_join(t, &res) == 0 && res != NULL && rounds == ROUNDS, "10000 blocking round trips between two threads");
    close(pair[0]);
    close(pair[1]);
    close(blocking);
    close(fd);
    close(ep);
}

/* ------------------------------------------------------------------------------------------------ timerfd */

#define NS 1000000000L

static struct itimerspec spec(long value_ns, long every_ns) {
    struct itimerspec s;
    s.it_value.tv_sec = value_ns / NS;
    s.it_value.tv_nsec = value_ns % NS;
    s.it_interval.tv_sec = every_ns / NS;
    s.it_interval.tv_nsec = every_ns % NS;
    return s;
}

static long ns_of(struct timespec t) { return (long)t.tv_sec * NS + t.tv_nsec; }

static int set(int fd, int flags, long value_ns, long every_ns) {
    struct itimerspec s = spec(value_ns, every_ns);
    return timerfd_settime(fd, flags, &s, NULL);
}

/* An absolute time on `clock`, `from_now` nanoseconds from now. */
static long at(int clock, long from_now) {
    struct timespec t;
    clock_gettime(clock, &t);
    return ns_of(t) + from_now;
}

static void timerfds(void) {
    CHECK(timerfd_create(12345, 0) < 0 && errno == EINVAL, "an unknown clock is EINVAL");
    CHECK(timerfd_create(CLOCK_MONOTONIC, 12345) < 0 && errno == EINVAL, "an unknown flag is EINVAL");
    int fd = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK | TFD_CLOEXEC);
    CHECK(fd >= 0 && empty(fd) && ready(fd) == 0, "a timer that is not set has nothing");
    struct itimerspec s, old;
    CHECK(timerfd_gettime(fd, &s) == 0 && ns_of(s.it_value) == 0 && ns_of(s.it_interval) == 0, "and no time left");
    uint32_t small;
    CHECK(read(fd, &small, sizeof small) < 0 && errno == EINVAL, "a read of 4 bytes is EINVAL");
    CHECK(read(fd, &small, 0) < 0 && errno == EINVAL, "and of none");
    s = spec(1, 0);
    s.it_value.tv_nsec = NS;
    CHECK(timerfd_settime(fd, 0, &s, NULL) < 0 && errno == EINVAL, "a nanosecond count of a second is EINVAL");

    int ep = epoll_create1(0);
    CHECK(add(ep, fd, EPOLLIN) == 0 && waited(ep, 0) == 0, "in an epoll set, not readable");
    CHECK(set(fd, 0, 10000000, 0) == 0 && waited(ep, LONG_WAIT) == EPOLLIN, "a one-shot expires");
    CHECK(takes(fd, 1) && empty(fd) && waited(ep, 0) == 0, "once");
    CHECK(timerfd_gettime(fd, &s) == 0 && ns_of(s.it_value) == 0 && ns_of(s.it_interval) == 0, "and is disarmed");

    CHECK(set(fd, 0, 100 * NS, 0) == 0 && timerfd_gettime(fd, &s) == 0 && ns_of(s.it_value) > 90 * NS && ns_of(s.it_value) <= 100 * NS,
          "a far timer says how long is left");
    struct itimerspec next = spec(50 * NS, 7 * NS);
    CHECK(timerfd_settime(fd, 0, &next, &old) == 0 && ns_of(old.it_value) > 90 * NS && ns_of(old.it_interval) == 0,
          "setting it again gives the old setting");
    CHECK(set(fd, 0, 0, 0) == 0 && timerfd_gettime(fd, &s) == 0 && ns_of(s.it_value) == 0 && ready(fd) == 0, "a zero disarms it");

    CHECK(set(fd, TFD_TIMER_ABSTIME, at(CLOCK_MONOTONIC, -5 * NS / 2), NS) == 0 && waited(ep, LONG_WAIT) == EPOLLIN,
          "an absolute time in the past expires at once");
    CHECK(takes(fd, 3), "and a periodic timer counts the periods that passed");
    CHECK(timerfd_gettime(fd, &s) == 0 && ns_of(s.it_interval) == NS && ns_of(s.it_value) > 0 && ns_of(s.it_value) <= NS / 2,
          "the next is on the same grid");
    CHECK(set(fd, TFD_TIMER_ABSTIME, at(CLOCK_MONOTONIC, -NS), 0) == 0 && waited(ep, LONG_WAIT) == EPOLLIN && set(fd, 0, 100 * NS, 0) == 0 &&
              ready(fd) == 0 && empty(fd),
          "setting a timer forgets what had expired");

    uint64_t total = 0, v;
    CHECK(set(fd, 0, 5000000, 5000000) == 0, "a periodic timer of 5 ms");
    while (total < 20) {
        if (waited(ep, LONG_WAIT) != EPOLLIN || read(fd, &v, sizeof v) != sizeof v) break;
        total += v;
    }
    CHECK(total >= 20, "goes on expiring");
    CHECK(set(fd, 0, 0, 0) == 0 && ready(fd) == 0, "until it is disarmed");

    int b = timerfd_create(CLOCK_MONOTONIC, 0);
    CHECK(set(b, 0, 10000000, 0) == 0 && takes(b, 1), "a blocking read waits for the expiry");
    fflush(stdout);
    pid_t child = fork();
    if (child == 0) _exit(set(b, 0, 10000000, 0) == 0 ? 0 : 1);
    int status = -1;
    CHECK(child > 0 && waitpid(child, &status, 0) == child && status == 0 && takes(b, 1), "a timer set by a fork child is the parent's too");
    close(b);

    int wall = timerfd_create(CLOCK_REALTIME, TFD_NONBLOCK);
    CHECK(wall >= 0 && add(ep, wall, EPOLLIN) == 0 && set(wall, TFD_TIMER_ABSTIME, at(CLOCK_REALTIME, 10000000), 0) == 0 &&
              waited(ep, LONG_WAIT) == EPOLLIN && takes(wall, 1),
          "a time of day in the future");
    CHECK(set(wall, TFD_TIMER_ABSTIME, at(CLOCK_REALTIME, -NS), 0) == 0 && waited(ep, LONG_WAIT) == EPOLLIN && takes(wall, 1),
          "and one in the past");
    close(wall);
    int boot = timerfd_create(CLOCK_BOOTTIME, 0);
    CHECK(boot >= 0 && set(boot, TFD_TIMER_ABSTIME, at(CLOCK_BOOTTIME, 10000000), 0) == 0 && takes(boot, 1), "the time since boot");
    close(boot);
#ifndef STANDALONE
    /* (OS only, silent: there is no notice of a step of the wall clock) */
    s = spec(at(CLOCK_REALTIME, NS), 0);
    if (!(timerfd_settime(fd, TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET, &s, NULL) < 0 && errno == EINVAL)) {
        printf("FAIL: TFD_TIMER_CANCEL_ON_SET is EINVAL\n");
        failures++;
    }
#endif
    close(fd);
    close(ep);
}

/* ------------------------------------------------------------------------------------------------ signalfd */

static int signalled(int fd, int sig, struct signalfd_siginfo *out) {
    struct signalfd_siginfo s;
    memset(&s, 0xaa, sizeof s);
    ssize_t n = read(fd, &s, sizeof s);
    if (out) *out = s;
    if (n == sizeof s && s.ssi_signo == (uint32_t)sig) return 1;
    printf("DEBUG read %zd, signal %u, wanted %d (errno %d)\n", n, s.ssi_signo, sig, errno);
    return 0;
}

static void signalfds(void) {
    sigset_t block, mask;
    sigemptyset(&block);
    sigaddset(&block, SIGUSR1);
    sigaddset(&block, SIGUSR2);
    sigprocmask(SIG_BLOCK, &block, NULL);
    sigemptyset(&mask);
    sigaddset(&mask, SIGUSR1);
    CHECK(signalfd(-1, &mask, 12345) < 0 && errno == EINVAL, "an unknown flag is EINVAL");
    raise(SIGUSR1);
    int fd = signalfd(-1, &mask, SFD_NONBLOCK | SFD_CLOEXEC);
    struct signalfd_siginfo s;
    CHECK(fd >= 0 && ready(fd) == POLLIN, "a signal that was pending already is readable");
    CHECK(signalled(fd, SIGUSR1, &s) && s.ssi_pid == (uint32_t)getpid() && s.ssi_uid == getuid() && s.ssi_status == 0 &&
              s.ssi_code == -6 /* SI_TKILL */,
          "and read, with who sent it");
    CHECK(read(fd, &s, sizeof s) < 0 && errno == EAGAIN && ready(fd) == 0, "once");
    char half[64];
    CHECK(read(fd, half, sizeof half) < 0 && errno == EINVAL, "a read of 64 bytes is EINVAL");
    CHECK(read(fd, half, 0) < 0 && errno == EINVAL, "and of none");

    int ep = epoll_create1(0);
    CHECK(add(ep, fd, EPOLLIN) == 0 && waited(ep, 0) == 0, "in an epoll set, nothing pending");
    raise(SIGUSR1);
    raise(SIGUSR1);
    CHECK(waited(ep, 0) == EPOLLIN && signalled(fd, SIGUSR1, NULL) && waited(ep, 0) == 0, "raised twice, pending once");
    raise(SIGUSR2);
    CHECK(waited(ep, 0) == 0 && ready(fd) == 0, "a signal outside the mask is not told");
    sigaddset(&mask, SIGUSR2);
    CHECK(signalfd(fd, &mask, 0) == fd && waited(ep, 0) == EPOLLIN, "until the mask is widened");
    raise(SIGUSR1);
    struct signalfd_siginfo two[2];
    CHECK(read(fd, two, sizeof two) == sizeof two && two[0].ssi_signo == SIGUSR1 && two[1].ssi_signo == SIGUSR2,
          "one read takes both, the lower number first");

    fflush(stdout);
    pid_t parent = getpid();
    pid_t child = fork();
    if (child == 0) _exit(kill(parent == 1 ? getppid() : parent, SIGUSR1) == 0 ? 0 : 1);
    int status = -1;
    CHECK(child > 0 && waited(ep, LONG_WAIT) == EPOLLIN && signalled(fd, SIGUSR1, NULL), "a child's signal wakes the set");
    CHECK(waitpid(child, &status, 0) == child && status == 0, "and the child is waited for");

    int b = signalfd(-1, &mask, 0);
    fflush(stdout);
    child = fork();
    if (child == 0) {
        usleep(20000);
        _exit(kill(getppid(), SIGUSR2) == 0 ? 0 : 1);
    }
    CHECK(child > 0 && signalled(b, SIGUSR2, NULL), "a blocking read waits for a child's signal");
    CHECK(waitpid(child, &status, 0) == child && status == 0, "and the child is waited for");

    fflush(stdout);
    child = fork();
    if (child == 0) {
        /* what is pending is each process's own */
        int ok = ready(fd) == 0 && raise(SIGUSR1) == 0 && ready(fd) == POLLIN && signalled(fd, SIGUSR1, NULL);
        ok = ok && raise(SIGUSR2) == 0;
        _exit(ok ? 0 : 1);
    }
    CHECK(child > 0 && waitpid(child, &status, 0) == child && status == 0 && ready(fd) == 0, "a fork child has its own pending signals");
    close(b);

    sigemptyset(&mask);
    sigaddset(&mask, SIGCHLD);
    sigprocmask(SIG_BLOCK, &mask, NULL);
    CHECK(signalfd(fd, &mask, 0) == fd && ready(fd) == 0, "a signalfd for SIGCHLD");
    fflush(stdout);
    child = fork();
    if (child == 0) _exit(7);
    CHECK(child > 0 && waited(ep, LONG_WAIT) == EPOLLIN && signalled(fd, SIGCHLD, &s) && s.ssi_pid == (uint32_t)child &&
              s.ssi_status == 7 && s.ssi_code == 1 /* CLD_EXITED */,
          "tells which child ended and how");
    CHECK(waitpid(child, &status, 0) == child && WEXITSTATUS(status) == 7, "and it is waited for");
    sigprocmask(SIG_UNBLOCK, &mask, NULL);
    sigprocmask(SIG_UNBLOCK, &block, NULL);
    close(fd);
    close(ep);
}

int fdkinds_test(int argc, char **argv) {
    (void)argc;
    (void)argv;
    failures = 0;
    signalfds();
    timerfds();
    eventfds();
    printf("fdkinds: %d failures\n", failures);
    return failures != 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) { return fdkinds_test(argc, argv); }
#endif
