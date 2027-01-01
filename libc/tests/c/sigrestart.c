/* `ctest sigrestart <case>` (SGN2): a signal lands at an exact point of a blocking call. This system only: `pthread_kill` is not here yet, and the
 * program is the server of its own calls, both through the library's test hooks (`libc/src/testhooks.rs`). Each case is a test of the suite; a
 * case exits 0, or with the line of the check that failed (which it also prints). */
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <semaphore.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/random.h>
#include <sys/signalfd.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

int __os_signal_thread(pthread_t t, int sig);
void __os_post_thread(pthread_t t, int sig);
int __os_test_depth(void);
int __os_test_channel(uint64_t ends[2]);
long long __os_test_call(uint64_t ch);
long long __os_test_write(uint64_t ch, const void *buf, size_t len);
long long __os_test_room(uint64_t ch);
int __os_test_accept(uint64_t ch);
uint64_t __os_test_read(uint64_t ch, uint64_t ms, uint32_t *txid);
int __os_test_reply(uint64_t ch, uint64_t id, uint32_t txid, uint64_t a);
int __os_test_waiting(uint64_t server);
int __os_test_reply_accept(uint64_t server, uint64_t id);
uint64_t __os_test_debug_stat(uint64_t which, uint64_t arg);
int __os_test_parked(void);

#define CHECK(x)                                                                                                                                       \
    do {                                                                                                                                               \
        if (!(x)) {                                                                                                                                    \
            printf("FAIL line %d: %s (errno %d, hits %d)\n", __LINE__, #x, errno, hits);                                                               \
            fflush(stdout);                                                                                                                            \
            exit(1);                                                                                                                                   \
        }                                                                                                                                              \
    } while (0)

static volatile int hits;
static uint64_t ends[2];

static void sleep_ms(long ms) {
    struct timespec ts = {ms / 1000, (ms % 1000) * 1000000L};
    nanosleep(&ts, NULL);
}

static void install(void (*h)(int), int flags) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = h;
    sigemptyset(&sa.sa_mask);
    sa.sa_flags = flags;
    sigaction(SIGUSR1, &sa, NULL);
}

static void count(int sig) {
    (void)sig;
    __atomic_add_fetch(&hits, 1, __ATOMIC_SEQ_CST);
}

/* Wait (bounded) for the handler to have run `n` times. */
static int heard(int n) {
    for (int i = 0; i < 1000 && __atomic_load_n(&hits, __ATOMIC_SEQ_CST) < n; i++) sleep_ms(5);
    return __atomic_load_n(&hits, __ATOMIC_SEQ_CST) == n;
}

/* One blocking call of another thread and what it answered. */
struct call {
    int what; /* 0 SYNC, 1 WRITE, 2 MAKE_ROOM, 3 ACCEPT */
    volatile int done;
    long long ret;
    int err;
};

static void *caller(void *p) {
    struct call *c = p;
    errno = 0;
    c->ret = c->what == 0   ? __os_test_call(ends[0])
             : c->what == 1 ? __os_test_write(ends[0], "w", 1)
             : c->what == 2 ? __os_test_room(ends[0])
                            : __os_test_accept(ends[0]);
    c->err = errno;
    c->done = 1;
    return NULL;
}

/* A signal before the server has read the request, and after: `whole` calls (MakeRoom) never fail; the others fail with EINTR only before, and
 * only without SA_RESTART. The server sees the request exactly once, or not at all when the call failed. */
static void interrupted(int what, int flags, int after) {
    struct call c = {what, 0, 0, 0};
    pthread_t t;
    uint32_t tx = 0;
    uint64_t id = 0;
    int fails = !after && !flags && what != 2;
    CHECK(__os_test_channel(ends) == 0);
    hits = 0;
    install(count, flags);
    CHECK(pthread_create(&t, NULL, caller, &c) == 0);
    if (after) {
        CHECK((id = __os_test_read(ends[1], 5000, &tx)) != 0);
    } else {
        sleep_ms(100); /* the request is in the queue, unread */
    }
    CHECK(__os_signal_thread(t, SIGUSR1) == 0);
    CHECK(heard(1)); /* the handler runs while the server still has not answered */
    CHECK(fails || !c.done);
    if (!after && !fails) CHECK((id = __os_test_read(ends[1], 5000, &tx)) != 0);
    if (id) CHECK(__os_test_reply(ends[1], id, tx, 1) == 0);
    CHECK(pthread_join(t, NULL) == 0);
    if (fails) {
        CHECK(c.ret == -1 && c.err == EINTR);
    } else {
        CHECK(c.ret == 1);
    }
    CHECK(__os_test_read(ends[1], 100, &tx) == 0); /* never sent twice */
    CHECK(hits == 1);
}

/* A handler without SA_RESTART, then one with it that asks a server itself, both due for one unread call: it is EINTR, whatever the second one did. */
static void asks(int sig) {
    struct stat st;
    (void)sig;
    unsigned char r[8];
    stat("/tmp", &st);
    getrandom(r, sizeof r, 0); /* a wait of the library's own, which starts its marks afresh */
    __atomic_add_fetch(&hits, 1, __ATOMIC_SEQ_CST);
}

static void two(void) {
    struct call c = {0, 0, 0, 0};
    struct sigaction sa;
    pthread_t t;
    uint32_t tx;
    CHECK(__os_test_channel(ends) == 0);
    hits = 0;
    install(count, 0);
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = asks;
    sa.sa_flags = SA_RESTART;
    CHECK(sigaction(SIGUSR2, &sa, NULL) == 0);
    CHECK(pthread_create(&t, NULL, caller, &c) == 0);
    sleep_ms(100);
    __os_post_thread(t, SIGUSR2);
    CHECK(__os_signal_thread(t, SIGUSR1) == 0);
    CHECK(heard(2));
    for (int i = 0; i < 1000 && !c.done; i++) sleep_ms(5);
    CHECK(c.done && c.ret == -1 && c.err == EINTR);
    CHECK(pthread_join(t, NULL) == 0);
    CHECK(__os_test_read(ends[1], 100, &tx) == 0);
}

/* The waits on a futex: a handler runs in each, then the mutex is still waited for, the condition wait returns with the mutex held, and `sem_wait`
 * is EINTR whatever the handler's flags. */
static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cv = PTHREAD_COND_INITIALIZER;
static sem_t sem;
static volatile int stage, woke;

static void *futexes(void *a) {
    stage = 1;
    CHECK(pthread_mutex_lock(&mu) == 0);
    stage = 2;
    while (!woke) CHECK(pthread_cond_wait(&cv, &mu) == 0);
    CHECK(pthread_mutex_unlock(&mu) == 0);
    stage = 3;
    errno = 0;
    CHECK(sem_wait(&sem) == -1 && errno == EINTR);
    return a;
}

static void futex_waits(void) {
    pthread_t t;
    void *r = NULL;
    for (int flags = 0; flags <= SA_RESTART; flags += SA_RESTART) {
        hits = 0;
        stage = 0;
        woke = 0;
        CHECK(sem_init(&sem, 0, 0) == 0);
        install(count, flags);
        CHECK(pthread_mutex_lock(&mu) == 0);
        CHECK(pthread_create(&t, NULL, futexes, &t) == 0);
        sleep_ms(50);
        CHECK(__os_signal_thread(t, SIGUSR1) == 0);
        CHECK(heard(1));
        CHECK(stage == 1); /* still waiting for the mutex */
        CHECK(pthread_mutex_unlock(&mu) == 0);
        sleep_ms(50);
        CHECK(__os_signal_thread(t, SIGUSR1) == 0);
        CHECK(heard(2));
        CHECK(pthread_mutex_lock(&mu) == 0);
        woke = 1;
        CHECK(pthread_cond_signal(&cv) == 0);
        CHECK(pthread_mutex_unlock(&mu) == 0);
        sleep_ms(50);
        CHECK(stage == 3);
        CHECK(__os_signal_thread(t, SIGUSR1) == 0);
        CHECK(pthread_join(t, &r) == 0);
        CHECK(r == &t && hits == 3);
    }
}

/* A signal sent to one thread makes its signalfd readable to that thread, in `poll` and in an epoll set, whatever another thread looked at between. */
static int sfd;

static void *looks(void *a) {
    struct pollfd p = {sfd, POLLIN, 0};
    CHECK(poll(&p, 1, 0) == 0);
    return a;
}

static void sends(int sig) {
    (void)sig;
    raise(SIGUSR1);
}

static void signalfds(void) {
    sigset_t set, old;
    struct signalfd_siginfo info;
    struct epoll_event ev = {EPOLLIN, {0}}, got;
    struct pollfd p;
    pthread_t t;
    int ep;
    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    CHECK(pthread_sigmask(SIG_BLOCK, &set, &old) == 0);
    CHECK((sfd = signalfd(-1, &set, 0)) >= 0);
    CHECK((ep = epoll_create1(0)) >= 0);
    CHECK(epoll_ctl(ep, EPOLL_CTL_ADD, sfd, &ev) == 0);
    p.fd = sfd;
    p.events = POLLIN;
    CHECK(poll(&p, 1, 0) == 0 && epoll_wait(ep, &got, 1, 0) == 0);
    CHECK(raise(SIGUSR1) == 0);
    CHECK(pthread_create(&t, NULL, looks, NULL) == 0);
    CHECK(pthread_join(t, NULL) == 0);
    CHECK(poll(&p, 1, 2000) == 1);
    CHECK(epoll_wait(ep, &got, 1, 2000) == 1);
    CHECK(read(sfd, &info, sizeof info) == sizeof info && info.ssi_signo == SIGUSR1);
    CHECK(poll(&p, 1, 0) == 0 && epoll_wait(ep, &got, 1, 0) == 0);
    close(ep);
    /* edge-triggered: each sending is told, one read and sent again with no wait between too, and one that did not fit is told at the next */
    {
        sigset_t two;
        int other, edge;
        struct epoll_event et = {EPOLLIN | EPOLLET, {0}};
        sigemptyset(&two);
        sigaddset(&two, SIGUSR2);
        CHECK(pthread_sigmask(SIG_BLOCK, &two, NULL) == 0);
        CHECK((other = signalfd(-1, &two, 0)) >= 0);
        CHECK((edge = epoll_create1(0)) >= 0);
        CHECK(epoll_ctl(edge, EPOLL_CTL_ADD, sfd, &et) == 0);
        CHECK(epoll_ctl(edge, EPOLL_CTL_ADD, other, &et) == 0);
        CHECK(epoll_wait(edge, &got, 1, 0) == 0);
        for (int i = 0; i < 2; i++) {
            CHECK(raise(SIGUSR1) == 0);
            CHECK(epoll_wait(edge, &got, 1, 2000) == 1);
            CHECK(read(sfd, &info, sizeof info) == sizeof info);
        }
        CHECK(raise(SIGUSR1) == 0 && raise(SIGUSR2) == 0);
        CHECK(epoll_wait(edge, &got, 1, 2000) == 1);
        CHECK(epoll_wait(edge, &got, 1, 2000) == 1);
        CHECK(epoll_wait(edge, &got, 1, 0) == 0);
        CHECK(read(sfd, &info, sizeof info) == sizeof info && read(other, &info, sizeof info) == sizeof info);
        close(edge);
        close(other);
        /* a widened mask tells of the older signal it now covers */
        CHECK((edge = epoll_create1(0)) >= 0);
        CHECK(epoll_ctl(edge, EPOLL_CTL_ADD, sfd, &et) == 0);
        CHECK(raise(SIGUSR2) == 0 && raise(SIGUSR1) == 0);
        CHECK(epoll_wait(edge, &got, 1, 2000) == 1);
        CHECK(read(sfd, &info, sizeof info) == sizeof info && info.ssi_signo == SIGUSR1);
        sigaddset(&two, SIGUSR1);
        CHECK(signalfd(sfd, &two, 0) == sfd);
        CHECK(epoll_wait(edge, &got, 1, 2000) == 1);
        CHECK(read(sfd, &info, sizeof info) == sizeof info && info.ssi_signo == SIGUSR2);
        CHECK(signalfd(sfd, &set, 0) == sfd);
        close(edge);
    }
    /* a blocking read is woken by what a handler that ran in it sent to the thread */
    {
        struct sigaction sa;
        memset(&sa, 0, sizeof sa);
        sa.sa_handler = sends;
        sa.sa_flags = SA_RESTART;
        CHECK(sigaction(SIGALRM, &sa, NULL) == 0);
        alarm(1);
        CHECK(read(sfd, &info, sizeof info) == sizeof info && info.ssi_signo == SIGUSR1);
    }
    close(sfd);
    CHECK(pthread_sigmask(SIG_SETMASK, &old, NULL) == 0);
}

/* A child of `fork` is in the program's code, outside the library, as its parent was. */
static void forked(void) {
    int status = -1;
    pid_t p = fork();
    CHECK(p >= 0);
    if (p == 0) _exit(__os_test_depth() == 0 ? 0 : 1);
    CHECK(waitpid(p, &status, 0) == p && WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

static void write_once(void) {
    for (int flags = 0; flags <= SA_RESTART; flags += SA_RESTART)
        for (int after = 0; after < 2; after++) interrupted(1, flags, after);
}

/* A handler that forks over a call the server has read: the parent takes the reply; the child, which has not got the kept call,
 * is EINTR whatever the flags and sends nothing, and has no place taken for one. The server is a process of its own, so that
 * the caller has one thread and may fork. */
static volatile pid_t forked_child = -1;

/* The interruption of the call at which `forks` forks (the ones before it only return). */
static int fork_at = 1;

static void forks(int sig) {
    (void)sig;
    if (__atomic_add_fetch(&hits, 1, __ATOMIC_SEQ_CST) < fork_at) {
        alarm(1);
        return;
    }
    forked_child = fork();
}

static void fork_over_kept(int flags) {
    int status = -1;
    uint32_t tx = 0;
    CHECK(__os_test_channel(ends) == 0);
    hits = 0;
    forked_child = -1;
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = forks;
    sigemptyset(&sa.sa_mask);
    sa.sa_flags = flags;
    CHECK(sigaction(SIGALRM, &sa, NULL) == 0);
    pid_t server = fork();
    CHECK(server >= 0);
    if (server == 0) {
        uint64_t id = __os_test_read(ends[1], 5000, &tx);
        CHECK(id != 0);
        sleep_ms(1500 + 1000 * fork_at); /* past the caller's alarms */
        CHECK(__os_test_reply(ends[1], id, tx, 1) == 0);
        CHECK(__os_test_read(ends[1], 500, &tx) == 0); /* never sent twice */
        _exit(0);
    }
    alarm(1);
    errno = 0;
    long long r = __os_test_call(ends[0]);
    CHECK(hits == fork_at && forked_child >= 0);
    CHECK(__os_test_parked() == 0 && __os_test_depth() == 0);
    if (forked_child == 0) {
        CHECK(r == -1 && errno == EINTR);
        _exit(0);
    }
    CHECK(r == 1);
    CHECK(waitpid(forked_child, &status, 0) == forked_child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(waitpid(server, &status, 0) == server && WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

/* The same over an accept, which its caller resumes by itself: the child is EINTR there too. */
static void fork_over_accept(void) {
    int status = -1;
    uint32_t tx = 0;
    CHECK(__os_test_channel(ends) == 0);
    CHECK(__os_test_waiting(ends[1]) == 0);
    hits = 0;
    forked_child = -1;
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = forks;
    sigemptyset(&sa.sa_mask);
    CHECK(sigaction(SIGALRM, &sa, NULL) == 0);
    pid_t server = fork();
    CHECK(server >= 0);
    if (server == 0) {
        uint64_t id = __os_test_read(ends[1], 5000, &tx);
        CHECK(id != 0);
        sleep_ms(2500);
        CHECK(__os_test_reply_accept(ends[1], id) == 0);
        CHECK(__os_test_read(ends[1], 500, &tx) == 0);
        _exit(0);
    }
    alarm(1);
    errno = 0;
    int r = __os_test_accept(ends[0]);
    CHECK(hits == 1 && forked_child >= 0);
    if (forked_child == 0) {
        CHECK(r == -1 && errno == EINTR);
        _exit(0);
    }
    CHECK(r == 0);
    CHECK(waitpid(forked_child, &status, 0) == forked_child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(waitpid(server, &status, 0) == server && WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

/* A kept call inside a handler over a kept call, and the fork in the inner handler: in the child both are EINTR, and it has no
 * place taken for a call of its parent's, inside the outer handler either. */
static uint64_t inner_ends[2];

static void calls_then_forks(int sig) {
    (void)sig;
    if (__atomic_add_fetch(&hits, 1, __ATOMIC_SEQ_CST) == 2) {
        forked_child = fork();
        return;
    }
    alarm(1);
    errno = 0;
    long long r = __os_test_call(inner_ends[0]);
    if (forked_child == 0) {
        CHECK(r == -1 && errno == EINTR);
        CHECK(__os_test_parked() == 0); /* nor the outer call's */
    } else {
        CHECK(r == 1);
    }
}

static void fork_over_two_kept(void) {
    int status = -1;
    uint32_t tx = 0, tx2 = 0;
    CHECK(__os_test_channel(ends) == 0);
    CHECK(__os_test_channel(inner_ends) == 0);
    hits = 0;
    forked_child = -1;
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = calls_then_forks;
    sa.sa_flags = SA_RESTART | SA_NODEFER;
    sigemptyset(&sa.sa_mask);
    CHECK(sigaction(SIGALRM, &sa, NULL) == 0);
    pid_t server = fork();
    CHECK(server >= 0);
    if (server == 0) {
        uint64_t outer = __os_test_read(ends[1], 5000, &tx);
        uint64_t inner = __os_test_read(inner_ends[1], 5000, &tx2);
        CHECK(outer != 0 && inner != 0);
        sleep_ms(2500);
        CHECK(__os_test_reply(inner_ends[1], inner, tx2, 1) == 0);
        CHECK(__os_test_reply(ends[1], outer, tx, 1) == 0);
        CHECK(__os_test_read(ends[1], 500, &tx) == 0 && __os_test_read(inner_ends[1], 100, &tx2) == 0);
        _exit(0);
    }
    alarm(1);
    errno = 0;
    long long r = __os_test_call(ends[0]);
    CHECK(hits == 2 && forked_child >= 0);
    CHECK(__os_test_parked() == 0 && __os_test_depth() == 0);
    if (forked_child == 0) {
        CHECK(r == -1 && errno == EINTR);
        _exit(0);
    }
    CHECK(r == 1);
    CHECK(waitpid(forked_child, &status, 0) == forked_child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(waitpid(server, &status, 0) == server && WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

static void room(void) {
    for (int flags = 0; flags <= SA_RESTART; flags += SA_RESTART)
        for (int after = 0; after < 2; after++) interrupted(2, flags, after);
}

/* The real write, on a server that has a budget of unwritten data (`DIRTY_PAGES`): signals all the time, every byte written once, no EINTR. */
/* (past the server's limit of 128 dirty pages twice over, and past what one request is granted, 256 pages) */
#define BIG (260 * 4096 + 77)
static char big[BIG], back[BIG];
static volatile long wrote;
static volatile int wrote_err, wrote_done;
static int file_fd;

static void *big_writer(void *a) {
    errno = 0;
    wrote = write(file_fd, big, BIG);
    wrote_err = errno;
    wrote_done = 1;
    return a;
}

static void real_room(const char *dir) {
    char path[256];
    snprintf(path, sizeof path, "%s/room", dir);
    for (int i = 0; i < BIG; i++) big[i] = (char)(i * 7 + i / 4096);
    for (int flags = 0; flags <= SA_RESTART; flags += SA_RESTART) {
        pthread_t t;
        unlink(path);
        CHECK((file_fd = open(path, O_RDWR | O_CREAT, 0600)) >= 0);
        hits = 0;
        wrote_done = 0;
        install(count, flags);
        CHECK(pthread_create(&t, NULL, big_writer, NULL) == 0);
        while (!wrote_done) {
            __os_signal_thread(t, SIGUSR1);
            sleep_ms(2);
        }
        CHECK(pthread_join(t, NULL) == 0);
        errno = wrote_err;
        if (wrote != BIG) printf("flags %d: write of %d answered %ld after %d handlers\n", flags, BIG, wrote, hits);
        CHECK(wrote == BIG);
        CHECK(hits > 0);
        CHECK(pread(file_fd, back, BIG, 0) == BIG && !memcmp(back, big, BIG));
        close(file_fd);
    }
}

/* Four file calls, each made by a handler that interrupted the one before; a fifth signal waits until one of them ends. */
static long long nested_ret[5];
static volatile int entered;

static void nest(int sig) {
    (void)sig;
    int n = ++entered;
    __atomic_add_fetch(&hits, 1, __ATOMIC_SEQ_CST);
    if (n <= 4) nested_ret[n] = __os_test_call(ends[0]);
}

static void *nest_caller(void *a) {
    nested_ret[0] = __os_test_call(ends[0]);
    return a;
}

static void nested(void) {
    pthread_t t;
    uint32_t tx[5];
    uint64_t id[5];
    CHECK(__os_test_channel(ends) == 0);
    hits = 0;
    install(nest, SA_RESTART | SA_NODEFER);
    CHECK(pthread_create(&t, NULL, nest_caller, NULL) == 0);
    for (int i = 0; i < 3; i++) {
        CHECK((id[i] = __os_test_read(ends[1], 5000, &tx[i])) != 0);
        CHECK(__os_signal_thread(t, SIGUSR1) == 0);
        CHECK(heard(i + 1));
    }
    CHECK((id[3] = __os_test_read(ends[1], 5000, &tx[3])) != 0);
    CHECK(__os_signal_thread(t, SIGUSR1) == 0); /* four calls kept: this one waits */
    sleep_ms(200);
    CHECK(hits == 3);
    CHECK(__os_test_reply(ends[1], id[3], tx[3], 13) == 0);
    CHECK(heard(4)); /* delivered as the fourth ended */
    CHECK((id[4] = __os_test_read(ends[1], 5000, &tx[4])) != 0);
    CHECK(__os_test_reply(ends[1], id[4], tx[4], 14) == 0);
    for (int i = 2; i >= 0; i--) CHECK(__os_test_reply(ends[1], id[i], tx[i], 10 + i) == 0);
    CHECK(pthread_join(t, NULL) == 0);
    for (int i = 0; i < 4; i++) CHECK(nested_ret[i] == 10 + i);
    CHECK(nested_ret[4] == 14);
}

/* Handlers that leave by `longjmp`, out of a read and out of a call the server has. */
static jmp_buf out_of;
static volatile int rounds, in_read;
static int pipe_fd[2];

static void leave(int sig) {
    (void)sig;
    __atomic_add_fetch(&hits, 1, __ATOMIC_SEQ_CST);
    longjmp(out_of, 1);
}

static void *jumper(void *a) {
    char c;
    for (rounds = 0; rounds < 10;) {
        if (setjmp(out_of) == 0) {
            in_read = 1;
            read(pipe_fd[0], &c, 1);
            return NULL; /* (nothing is ever written: not reached) */
        }
        rounds++;
    }
    for (rounds = 10; rounds < 20;) {
        if (setjmp(out_of) == 0) {
            __os_test_call(ends[0]);
            return NULL;
        }
        rounds++;
    }
    install(count, 0);
    in_read = 2;
    errno = 0;
    CHECK(read(pipe_fd[0], &c, 1) == -1 && errno == EINTR);
    return a;
}

static void jumps(void) {
    pthread_t t;
    void *r = NULL;
    uint32_t tx;
    CHECK(__os_test_channel(ends) == 0);
    CHECK(pipe(pipe_fd) == 0);
    hits = 0;
    install(leave, SA_NODEFER);
    CHECK(pthread_create(&t, NULL, jumper, &t) == 0);
    for (int i = 0; i < 10; i++) {
        sleep_ms(20);
        CHECK(__os_signal_thread(t, SIGUSR1) == 0);
        CHECK(heard(i + 1));
    }
    for (int i = 10; i < 20; i++) {
        CHECK(__os_test_read(ends[1], 5000, &tx) != 0); /* kept from here, and left to the kernel */
        CHECK(__os_signal_thread(t, SIGUSR1) == 0);
        CHECK(heard(i + 1));
    }
    for (int i = 0; i < 1000 && in_read != 2; i++) sleep_ms(5);
    sleep_ms(50);
    CHECK(__os_signal_thread(t, SIGUSR1) == 0);
    CHECK(pthread_join(t, &r) == 0);
    CHECK(r == &t && hits == 21);
}

/* A signal between the stack's read of an `Accept` and its answer: the connection matched to the call is the caller's. */
static void accepted(void) {
    struct call c = {3, 0, 0, 0};
    pthread_t t;
    uint32_t tx;
    uint64_t id;
    CHECK(__os_test_channel(ends) == 0);
    CHECK(__os_test_waiting(ends[1]) == 0);
    hits = 0;
    install(count, 0);
    CHECK(pthread_create(&t, NULL, caller, &c) == 0);
    CHECK((id = __os_test_read(ends[1], 5000, &tx)) != 0);
    CHECK(__os_signal_thread(t, SIGUSR1) == 0);
    CHECK(heard(1));
    CHECK(!c.done);
    CHECK(__os_test_reply_accept(ends[1], id) == 0);
    CHECK(pthread_join(t, NULL) == 0);
    errno = c.err;
    CHECK(c.ret == 0);
    CHECK(__os_test_read(ends[1], 100, &tx) == 0);
}

/* A handler that allocates, delivered to a thread that does nothing but. */
static volatile int stop;

static void allocate(int sig) {
    (void)sig;
    char *p = malloc(3000);
    if (p) memset(p, 1, 3000);
    free(p);
    __atomic_add_fetch(&hits, 1, __ATOMIC_SEQ_CST);
}

static void *churn(void *a) {
    void *keep[16] = {0};
    for (unsigned i = 0; !stop; i++) {
        free(keep[i % 16]);
        keep[i % 16] = malloc(1 + i * 37 % 5000);
        if (!keep[i % 16]) return NULL;
    }
    for (int i = 0; i < 16; i++) free(keep[i]);
    return a;
}

static void heap(void) {
    pthread_t t;
    void *r = NULL;
    hits = 0;
    stop = 0;
    install(allocate, 0);
    CHECK(pthread_create(&t, NULL, churn, &t) == 0);
    for (int i = 0; i < 500 && hits < 100; i++) {
        CHECK(__os_signal_thread(t, SIGUSR1) == 0);
        sleep_ms(2);
    }
    stop = 1;
    CHECK(pthread_join(t, &r) == 0);
    CHECK(r == &t && hits > 10);
}

/* WN8: a call ended by a handler is resumed with every allocation the kernel makes for the caller refused from the wake that ends it on (a
 * `fault-alloc` kernel; on any other the same call runs with memory): the server sees one request, and the resume takes the reply. On the hot path
 * and on the full one. */
/* (and, from the handler, no section at entry: the handler's return and the resume run with none, WN5) */
static void count_refused(int sig) {
    count(sig);
    __os_test_debug_stat(447, 1);
}

static void *armed_caller(void *p) {
    __os_test_debug_stat(449, 0);
    return caller(p);
}

static void refused(void) {
    int faults = __os_test_debug_stat(203, 0) != 0;
    for (int full = 0; full < 2; full++) {
        struct call c = {0, 0, 0, 0};
        pthread_t t;
        uint32_t tx = 0;
        uint64_t id = 0;
        CHECK(__os_test_channel(ends) == 0);
        hits = 0;
        install(faults ? count_refused : count, 0);
        if (faults) __os_test_debug_stat(444, full);
        CHECK(pthread_create(&t, NULL, faults ? armed_caller : caller, &c) == 0);
        CHECK((id = __os_test_read(ends[1], 5000, &tx)) != 0);
        sleep_ms(20); /* (the caller sleeps) */
        CHECK(__os_signal_thread(t, SIGUSR1) == 0);
        CHECK(heard(1));
        sleep_ms(20); /* (and has resumed) */
        CHECK(!c.done);
        CHECK(__os_test_reply(ends[1], id, tx, 1) == 0);
        for (int i = 0; i < 1000 && !c.done; i++) sleep_ms(2);
        __os_test_debug_stat(201, 0);
        CHECK(c.done && c.ret == 1);
        CHECK(pthread_join(t, NULL) == 0);
        CHECK(__os_test_read(ends[1], 100, &tx) == 0); /* one request */
    }
    if (faults) printf("with the heap refusing\n");
}

int sigrestart_test(const char *which, const char *dir) {
    if (!strcmp(which, "forkkept")) {
        fork_over_kept(0);
        fork_over_kept(SA_RESTART);
        /* (a call that is already kept, resumed, and interrupted again) */
        fork_at = 2;
        fork_over_kept(SA_RESTART);
        fork_at = 1;
        fork_over_accept();
        fork_over_two_kept();
    } else if (!strcmp(which, "room")) {
        room();
        real_room(dir);
    } else if (!strcmp(which, "writeonce")) {
        write_once();
        two();
        futex_waits();
        signalfds();
    } else if (!strcmp(which, "nested")) {
        nested();
    } else if (!strcmp(which, "jumps")) {
        jumps();
    } else if (!strcmp(which, "accept")) {
        accepted();
    } else if (!strcmp(which, "refused")) {
        refused();
    } else if (!strcmp(which, "heap")) {
        forked();
        heap();
    } else {
        return 2;
    }
    return 0;
}
