/* SGN2: every blocking call that a handler can end, with and without SA_RESTART: what it answers, `errno`, and that a write to a file happened once.
 *
 * The signal is SIGALRM from `setitimer`, 100 ms into a call that a child (`fork`: it has no timer of its own) would complete after 500 ms. The host's run
 * of this file is the oracle of the transcript (`eintr.expected`; `scripts/posix_tests.py --eintr-c`), and `ctest eintr <tmp>` must print it too.
 * `sem_wait` is left out: this system fails it with EINTR after any handler, as its specification says, where Linux restarts it. */
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/file.h>
#include <sys/socket.h>
#include <sys/select.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static volatile sig_atomic_t hits;

static void on_alarm(int sig) {
    (void)sig;
    hits++;
}

static void sleep_ms(long ms) {
    struct timespec ts = {ms / 1000, (ms % 1000) * 1000000L};
    while (nanosleep(&ts, &ts) == -1 && errno == EINTR) {
    }
}

/* The handler, with or without SA_RESTART, and the alarm 100 ms from now. */
static void arm(int flags) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_alarm;
    sigemptyset(&sa.sa_mask);
    sa.sa_flags = flags;
    sigaction(SIGALRM, &sa, NULL);
    struct itimerval it = {{0, 0}, {0, 100000}};
    hits = 0;
    setitimer(ITIMER_REAL, &it, NULL);
}

static void say(const char *call, int flags, long ret, int err) {
    printf("%s %s: ret=%ld errno=%s handled=%d\n", call, flags ? "restart" : "plain", ret, ret >= 0 ? "-" : err == EINTR ? "EINTR" : "other", (int)hits);
    fflush(stdout);
}

static void reap(pid_t p) {
    while (waitpid(p, NULL, 0) == -1 && errno == EINTR) {
    }
}

static void reads(int flags) {
    int fd[2];
    char c;
    if (pipe(fd)) return;
    pid_t p = fork();
    if (p == 0) {
        sleep_ms(500);
        _exit(write(fd[1], "x", 1) == 1 ? 0 : 1);
    }
    arm(flags);
    long n = read(fd[0], &c, 1);
    say("read", flags, n, errno);
    reap(p);
    close(fd[0]);
    close(fd[1]);
}

static void writes(int flags) {
    int fd[2];
    char buf[4096];
    memset(buf, 'w', sizeof buf);
    if (pipe(fd)) return;
    fcntl(fd[1], F_SETFL, O_NONBLOCK);
    long queued = 0, n;
    while ((n = write(fd[1], buf, sizeof buf)) > 0) queued += n;
    while ((n = write(fd[1], buf, 1)) > 0) queued += n;
    fcntl(fd[1], F_SETFL, 0);
    pid_t p = fork();
    if (p == 0) {
        sleep_ms(500);
        close(fd[1]);
        long total = 0, got;
        while ((got = read(fd[0], buf, sizeof buf)) > 0) total += got;
        /* every byte the pipe took, once */
        _exit(total >= queued && total <= queued + (long)sizeof buf ? (int)(total - queued != 0) : 2);
    }
    arm(flags);
    n = write(fd[1], buf, sizeof buf);
    say("write", flags, n, errno);
    close(fd[0]);
    close(fd[1]);
    int status = 0;
    while (waitpid(p, &status, 0) == -1 && errno == EINTR) {
    }
    printf("write %s: the reader got %s\n", flags ? "restart" : "plain", WEXITSTATUS(status) == (n > 0) ? "what was written" : "something else");
}

static void waits(int flags) {
    pid_t p = fork();
    if (p == 0) {
        sleep_ms(500);
        _exit(0);
    }
    arm(flags);
    pid_t r = waitpid(p, NULL, 0);
    say("waitpid", flags, r == p ? 0 : (long)r, errno);
    if (r != p) reap(p);
}

/* The calls no handler restarts. */
static void never(int flags) {
    int fd[2];
    if (pipe(fd)) return;
    struct pollfd pfd = {fd[0], POLLIN, 0};
    arm(flags);
    long n = poll(&pfd, 1, 500);
    say("poll", flags, n, errno);

    fd_set set;
    FD_ZERO(&set);
    FD_SET(fd[0], &set);
    struct timeval tv = {0, 500000};
    arm(flags);
    n = select(fd[0] + 1, &set, NULL, NULL, &tv);
    say("select", flags, n, errno);

    struct timespec ts = {0, 500000000}, rem = {0, 0};
    arm(flags);
    n = nanosleep(&ts, &rem);
    say("nanosleep", flags, n, errno);
    printf("nanosleep %s: time is left %d\n", flags ? "restart" : "plain", rem.tv_nsec > 0 && rem.tv_nsec < 500000000);

    arm(flags);
    n = pause();
    say("pause", flags, n, errno);

    sigset_t none;
    sigemptyset(&none);
    arm(flags);
    n = sigsuspend(&none);
    say("sigsuspend", flags, n, errno);
    close(fd[0]);
    close(fd[1]);
}

static void locks(int flags, const char *path) {
    int fd = open(path, O_RDWR | O_CREAT, 0600);
    int told[2];
    if (fd < 0 || pipe(told)) {
        printf("FAIL lock file\n");
        return;
    }
    struct flock lk;
    memset(&lk, 0, sizeof lk);
    lk.l_type = F_WRLCK;
    lk.l_whence = SEEK_SET;
    pid_t p = fork();
    if (p == 0) {
        if (fcntl(fd, F_SETLK, &lk) != 0 || write(told[1], "l", 1) != 1) _exit(1);
        sleep_ms(500);
        _exit(0);
    }
    char c;
    if (read(told[0], &c, 1) != 1) printf("FAIL the child has no lock\n");
    arm(flags);
    long n = fcntl(fd, F_SETLKW, &lk);
    say("setlkw", flags, n, errno);
    reap(p);
    close(fd);
    close(told[0]);
    close(told[1]);
}

static void sleeps(int flags) {
    arm(flags);
    unsigned left = sleep(2);
    printf("sleep %s: time is left %d handled=%d\n", flags ? "restart" : "plain", left > 0, (int)hits);
    arm(flags);
    long n = usleep(500000);
    say("usleep", flags, n, errno);
}

static void receives(int flags) {
    int fd[2];
    char c;
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, fd)) return;
    pid_t p = fork();
    if (p == 0) {
        sleep_ms(500);
        _exit(send(fd[1], "x", 1, 0) == 1 ? 0 : 1);
    }
    arm(flags);
    long n = recv(fd[0], &c, 1, 0);
    say("recv", flags, n, errno);
    reap(p);
    close(fd[0]);
    close(fd[1]);
}

static void flocks(int flags, const char *path) {
    int fd = open(path, O_RDWR | O_CREAT, 0600);
    int told[2];
    char c;
    if (fd < 0 || pipe(told)) return;
    pid_t p = fork();
    if (p == 0) {
        int own = open(path, O_RDWR);
        if (flock(own, LOCK_EX) != 0 || write(told[1], "l", 1) != 1) _exit(1);
        sleep_ms(500);
        _exit(0);
    }
    if (read(told[0], &c, 1) != 1) printf("FAIL the child has no lock\n");
    arm(flags);
    long n = flock(fd, LOCK_EX);
    say("flock", flags, n, errno);
    reap(p);
    close(fd);
    close(told[0]);
    close(told[1]);
}

/* A write to a file, with a signal for each one, due at a time that moves across the call: each byte lands once. The timer is one-shot, armed before the write
 * and not again until its signal has been handled, so every arming is delivered and at most one is under way. It is never periodic: where a delivery takes
 * longer than the period, a periodic one can leave the next signal pending at every handler's return, and the program then runs handlers for ever without
 * another instruction of its own (as it would on Linux, with a period short enough). */
static void once(int flags, const char *path) {
    unlink(path);
    int fd = open(path, O_WRONLY | O_CREAT | O_APPEND, 0600);
    arm(flags);
    struct itimerval it = {{0, 0}, {0, 0}};
    setitimer(ITIMER_REAL, &it, NULL);
    hits = 0;
    long wrote = 0;
    for (int i = 0; i < 300; i++) {
        it.it_value.tv_usec = 1 + i * 7 % 1000;
        setitimer(ITIMER_REAL, &it, NULL);
        long n = write(fd, "x", 1);
        if (n == 1) wrote++;
        while (hits == i) {
        }
    }
    struct itimerval off = {{0, 0}, {0, 0}};
    setitimer(ITIMER_REAL, &off, NULL);
    struct stat st;
    fstat(fd, &st);
    printf("file %s: %ld writes, %ld bytes\n", flags ? "restart" : "plain", wrote, (long)st.st_size);
    close(fd);
}

int eintr_test(int argc, char **argv) {
    const char *dir = argc > 2 ? argv[2] : ".";
    char lock_path[256], once_path[256];
    snprintf(lock_path, sizeof lock_path, "%s/eintr.lock", dir);
    snprintf(once_path, sizeof once_path, "%s/eintr.once", dir);
    int both[2] = {0, SA_RESTART};
    for (int i = 0; i < 2; i++) {
        reads(both[i]);
        writes(both[i]);
        waits(both[i]);
        never(both[i]);
        locks(both[i], lock_path);
        flocks(both[i], lock_path);
        sleeps(both[i]);
        receives(both[i]);
        once(both[i], once_path);
    }
    printf("eintr: done\n");
    return 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) {
    /* (as `ctest eintr <dir>` calls it) */
    char *av[] = {argv[0], "eintr", argc > 1 ? argv[1] : "."};
    return eintr_test(3, av);
}
#endif
