// SGN8: queued real-time signals and `sigqueue`, as on Linux. It prints a transcript that a Linux host prints too
// (`scripts/posix_tests.py --sigrt-c`, `sigrt.expected`).
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/signalfd.h>
#include <sys/wait.h>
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

#define R(n) (SIGRTMIN + (n))

static const char *self;
static int seen[16], nseen;

static sigset_t the_set(void) {
    sigset_t s;
    sigemptyset(&s);
    for (int i = 0; i < 4; i++)
        sigaddset(&s, R(i));
    sigaddset(&s, SIGUSR1);
    return s;
}

static void nap(int ms) {
    struct timespec t = {ms / 1000, (ms % 1000) * 1000000L};
    while (nanosleep(&t, &t) != 0 && errno == EINTR) {
    }
}

static void queue(int sig, int value) {
    union sigval v;
    v.sival_int = value;
    CHECK(sigqueue(getpid(), sig, v) == 0);
}

static const char *name(int sig) {
    static char b[16];
    if (sig == SIGUSR1)
        return "USR1";
    snprintf(b, sizeof b, "RT+%d", sig - SIGRTMIN);
    return b;
}

// Take `n` with `sigwaitinfo` and say each; `value` 0: not told.
static void take(const char *what, int n, int value) {
    sigset_t s = the_set();
    for (int i = 0; i < n; i++) {
        siginfo_t si;
        memset(&si, 0, sizeof si);
        int sig = sigwaitinfo(&s, &si);
        CHECK(sig > 0 && si.si_signo == sig);
        printf("%s: %s code %d self %d", what, name(sig), si.si_code, si.si_pid == getpid());
        if (value)
            printf(" value %d", si.si_value.sival_int);
        printf("\n");
    }
}

static void none_left(const char *what) {
    sigset_t s = the_set();
    struct timespec zero = {0, 0};
    errno = 0;
    int sig = sigtimedwait(&s, 0, &zero);
    printf("%s: left %d errno %d\n", what, sig, errno == EAGAIN);
}

static void order(void) {
    queue(R(1), 1);
    queue(R(0), 10);
    queue(R(1), 2);
    queue(SIGUSR1, 100);
    queue(R(0), 11);
    queue(R(1), 3);
    queue(SIGUSR1, 101);
    take("order", 6, 1);
    none_left("order");
}

static void handler(int sig, siginfo_t *si, void *uc) {
    (void)sig;
    (void)uc;
    if (nseen < 16)
        seen[nseen++] = si->si_value.sival_int;
}

static void handled(void) {
    struct sigaction a, was;
    memset(&a, 0, sizeof a);
    a.sa_sigaction = handler;
    a.sa_flags = SA_SIGINFO;
    sigfillset(&a.sa_mask);
    CHECK(sigaction(R(0), &a, &was) == 0);
    for (int i = 1; i <= 5; i++)
        queue(R(0), i);
    sigset_t one;
    sigemptyset(&one);
    sigaddset(&one, R(0));
    CHECK(sigprocmask(SIG_UNBLOCK, &one, 0) == 0);
    CHECK(sigprocmask(SIG_BLOCK, &one, 0) == 0);
    printf("handler: ran %d:", nseen);
    for (int i = 0; i < nseen; i++)
        printf(" %d", seen[i]);
    printf("\n");
    CHECK(sigaction(R(0), &was, 0) == 0);
}

static void through_a_signalfd(void) {
    sigset_t s = the_set();
    int fd = signalfd(-1, &s, SFD_NONBLOCK);
    CHECK(fd >= 0);
    queue(R(2), 21);
    queue(R(2), 22);
    struct signalfd_siginfo si[4];
    ssize_t n = read(fd, si, sizeof si);
    CHECK(n > 0);
    for (int i = 0; i < n / (ssize_t)sizeof si[0]; i++)
        printf("signalfd: %s code %d self %d value %d\n", name(si[i].ssi_signo), si[i].ssi_code,
               si[i].ssi_pid == (unsigned)getpid(), si[i].ssi_int);
    CHECK(close(fd) == 0);
}

static void kill_and_raise(void) {
    CHECK(kill(getpid(), R(0)) == 0);
    CHECK(kill(getpid(), R(0)) == 0);
    take("kill", 2, 0);
    CHECK(raise(R(1)) == 0);
    CHECK(raise(R(1)) == 0);
    // (glibc's `sigwaitinfo` gives a raised signal's SI_TKILL as SI_USER, so what it took is not told; a `signalfd` gives the code as it is)
    sigset_t s = the_set();
    siginfo_t info;
    int sig = sigwaitinfo(&s, &info);
    CHECK(sig > 0 && info.si_signo == sig);
    CHECK(info.si_code == SI_TKILL || info.si_code == SI_USER);
    printf("raise: %s self %d\n", name(sig), info.si_pid == getpid());
    int fd = signalfd(-1, &s, SFD_NONBLOCK);
    CHECK(fd >= 0);
    struct signalfd_siginfo si[2];
    CHECK(read(fd, si, sizeof si) == (ssize_t)sizeof si[0]);
    printf("raise: %s code %d self %d\n", name(si[0].ssi_signo), si[0].ssi_code, si[0].ssi_pid == (unsigned)getpid());
    CHECK(close(fd) == 0);
    none_left("raise");
}

static pthread_t made(void *(*f)(void *)) {
    pthread_t t;
    CHECK(pthread_create(&t, 0, f, 0) == 0);
    return t;
}

static void *waiter(void *arg) {
    (void)arg;
    take("thread", 3, 1);
    return 0;
}

static void to_a_thread(void) {
    pthread_t t = made(waiter);
    for (int i = 0; i < 3; i++) {
        union sigval v;
        v.sival_int = 30 + i;
        CHECK(pthread_sigqueue(t, R(3), v) == 0);
    }
    CHECK(pthread_join(t, 0) == 0);
    none_left("thread");
}

static void from_a_child(void) {
    fflush(stdout);
    pid_t p = fork();
    CHECK(p >= 0);
    if (p == 0) {
        for (int i = 0; i < 100; i++) {
            union sigval v;
            v.sival_int = i;
            CHECK(sigqueue(getppid(), R(0), v) == 0);
        }
        _exit(0);
    }
    int st;
    CHECK(waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0);
    sigset_t s = the_set();
    int in_order = 0;
    for (int i = 0; i < 100; i++) {
        siginfo_t si;
        CHECK(sigwaitinfo(&s, &si) == R(0));
        in_order += si.si_value.sival_int == i && si.si_code == SI_QUEUE && si.si_pid == p;
    }
    printf("child: %d of 100 in order\n", in_order);
    none_left("child");
}

// More of one signal than come at once, and one of a higher number behind them: taken without waiting, the lower number is still
// all taken first.
static void batches(void) {
    fflush(stdout);
    pid_t p = fork();
    CHECK(p >= 0);
    if (p == 0) {
        for (int i = 0; i <= 40; i++) {
            union sigval v;
            v.sival_int = i;
            CHECK(sigqueue(getppid(), R(i == 40), v) == 0);
        }
        _exit(0);
    }
    int st;
    CHECK(waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0);
    sigset_t s = the_set();
    struct timespec zero = {0, 0};
    int in_order = 0;
    for (int i = 0; i <= 40; i++) {
        siginfo_t si;
        int sig = sigtimedwait(&s, &si, &zero);
        in_order += sig == R(i == 40) && si.si_value.sival_int == i;
    }
    printf("batches: %d of 41 in order\n", in_order);
    none_left("batches");
}

// What a `vfork` child ignores is its own affair: the parent still has its queue.
static void across_vfork(void) {
    for (int i = 0; i < 3; i++)
        queue(R(0), 50 + i);
    pid_t p = vfork();
    if (p == 0) {
        signal(R(0), SIG_IGN);
        _exit(0);
    }
    CHECK(p > 0);
    int st;
    CHECK(waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0);
    take("vfork", 3, 1);
    none_left("vfork");
}

// Ignored is discarded, though blocked.
static void ignoring(void) {
    queue(R(1), 60);
    queue(SIGUSR1, 61);
    CHECK(signal(R(1), SIG_IGN) != SIG_ERR);
    CHECK(signal(SIGUSR1, SIG_IGN) != SIG_ERR);
    none_left("ignored");
    CHECK(signal(R(1), SIG_DFL) != SIG_ERR);
    CHECK(signal(SIGUSR1, SIG_DFL) != SIG_ERR);
    // (more than come at once, and from another process)
    fflush(stdout);
    pid_t p = fork();
    CHECK(p >= 0);
    if (p == 0) {
        for (int i = 0; i < 40; i++) {
            union sigval v;
            v.sival_int = i;
            CHECK(sigqueue(getppid(), R(1), v) == 0);
        }
        _exit(0);
    }
    int st;
    CHECK(waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0);
    CHECK(signal(R(1), SIG_IGN) != SIG_ERR);
    none_left("ignored forty");
    CHECK(signal(R(1), SIG_DFL) != SIG_ERR);
    none_left("ignored forty");
}

static void timers(void) {
    timer_t t[2];
    for (int i = 0; i < 2; i++) {
        struct sigevent e;
        memset(&e, 0, sizeof e);
        e.sigev_notify = SIGEV_SIGNAL;
        e.sigev_signo = R(2);
        e.sigev_value.sival_int = 7 + 2 * i;
        CHECK(timer_create(CLOCK_MONOTONIC, &e, &t[i]) == 0);
        struct itimerspec at;
        memset(&at, 0, sizeof at);
        at.it_value.tv_nsec = (20 + 80 * i) * 1000000L;
        CHECK(timer_settime(t[i], 0, &at, 0) == 0);
    }
    nap(300);
    sigset_t s = the_set();
    for (int i = 0; i < 2; i++) {
        siginfo_t si;
        CHECK(sigwaitinfo(&s, &si) == R(2));
        printf("timer: code %d value %d\n", si.si_code, si.si_value.sival_int);
    }
    none_left("timer");
    for (int i = 0; i < 2; i++)
        CHECK(timer_delete(t[i]) == 0);
}

static void errors(void) {
    union sigval v;
    v.sival_int = 0;
    errno = 0;
    int r = sigqueue(getpid(), 65, v);
    printf("errors: %d %d\n", r, errno == EINVAL);
    errno = 0;
    r = sigqueue(999999, R(0), v);
    printf("errors: %d %d\n", r, errno == ESRCH);
    printf("errors: %d\n", sigqueue(getpid(), 0, v));
}

// Queued, blocked, and carried across an `exec`: from a child, one of them taken before, and one of this program's own behind.
static void across_exec(void) {
    fflush(stdout);
    pid_t p = fork();
    CHECK(p >= 0);
    if (p == 0) {
        for (int i = 40; i <= 42; i++) {
            union sigval v;
            v.sival_int = i;
            CHECK(sigqueue(getppid(), R(0), v) == 0);
        }
        _exit(0);
    }
    int st;
    CHECK(waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0);
    take("before exec", 1, 1);
    queue(R(0), 43);
    fflush(stdout);
    char *av[] = {(char *)self, "sigrt", "after", 0};
    execv(self, av);
    CHECK(!"exec");
}

// Ten thousand from a child, faster than they are taken: what the program has no room for waits, and each arrives once, in order.
static void many(void) {
    sigset_t s = the_set();
    CHECK(sigprocmask(SIG_BLOCK, &s, 0) == 0);
    pid_t p = fork();
    CHECK(p >= 0);
    if (p == 0) {
        for (int i = 0; i < 10000; i++) {
            union sigval v;
            v.sival_int = i;
            CHECK(sigqueue(getppid(), R(0), v) == 0);
        }
        _exit(0);
    }
    int st;
    CHECK(waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0);
    int in_order = 0;
    for (int i = 0; i < 10000; i++) {
        siginfo_t si;
        CHECK(sigwaitinfo(&s, &si) == R(0));
        in_order += si.si_value.sival_int == i && si.si_pid == p;
    }
    printf("ten thousand: %d of 10000 in order\n", in_order);
    none_left("ten thousand");
}

int sigrt_test(const char *what, const char *path) {
    self = path;
    if (!strcmp(what, "after")) {
        take("exec", 3, 1);
        none_left("exec");
        return 0;
    }
    if (!strcmp(what, "many")) {
        many();
        return 0;
    }
    sigset_t s = the_set();
    CHECK(sigprocmask(SIG_BLOCK, &s, 0) == 0);
    order();
    handled();
    through_a_signalfd();
    kill_and_raise();
    to_a_thread();
    from_a_child();
    batches();
    across_vfork();
    ignoring();
    timers();
    errors();
    across_exec();
    return 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) {
    if (argc > 2 && !strcmp(argv[2], "after"))
        return sigrt_test("after", argv[0]);
    return sigrt_test(argc > 1 && !strcmp(argv[1], "many") ? "many" : "run", argv[0]);
}
#endif
