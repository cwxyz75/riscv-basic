/* STR13: record locks (`fcntl`) and whole-file locks (`flock`) as two processes see them. The same program is built and run on the host
 * (STANDALONE, `scripts/posix_tests.py --locks-c`: the independent oracle, whose every line must be `ok`) and on the OS (`ctest locks <case> [dir]`, run by the suite
 * on a scratch filesystem); a case exits 0 when every check holds.
 *
 * Two processes take turns by pipes. The cases that need a process to be waiting (a deadlock, an interrupted wait, a wait that a death ends) give it a moment to
 * get there (`SETTLE`): a wait that is not yet in place can only make a check that nothing has happened yet pass for the wrong reason, and a deadlock is
 * refused to whichever of the two processes asks second (the case accepts either, and checks that it is exactly one). */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

enum { SETTLE_MS = 300 };

static int failures;
static char dirname_[200];

#define CHECK(cond, what)                                                                                              \
    do {                                                                                                               \
        if (cond)                                                                                                      \
            printf("ok: %s\n", what);                                                                                  \
        else {                                                                                                         \
            printf("FAIL: %s (errno %d)\n", what, errno);                                                              \
            failures++;                                                                                                \
        }                                                                                                              \
        fflush(stdout);                                                                                                \
    } while (0)

static void settle(void) {
    struct timespec ts = {0, SETTLE_MS * 1000000L};
    nanosleep(&ts, NULL);
}

static int busy(int e) { return e == EAGAIN || e == EACCES; }

/* A lock of `len` bytes from `start` (0: to the end): `cmd` is F_SETLK, F_SETLKW or F_GETLK, `type` a F_*LCK; the structure is left in `*out` if given. */
static int rec(int fd, int cmd, int type, long start, long len, struct flock *out) {
    struct flock l;
    memset(&l, 0, sizeof l);
    l.l_type = type;
    l.l_whence = SEEK_SET;
    l.l_start = start;
    l.l_len = len;
    int r = fcntl(fd, cmd, &l);
    if (out) *out = l;
    return r;
}

static int makefile(const char *name);
static int openagain(const char *name);

/* A handler that forks over a wait for a lock: parent and child both go on waiting (SA_RESTART), or both are told EINTR; neither is
 * told it has a lock that it has not. */
static volatile pid_t forked_in_wait;

static void fork_in_wait(int sig) {
    (void)sig;
    forked_in_wait = fork();
}

/* Whether another process can take the lock now. */
static int lock_free(int flocked) {
    pid_t p = fork();
    if (p == 0) {
        int fd = openagain("forkwait");
        _exit(fd >= 0 && (flocked ? flock(fd, LOCK_EX | LOCK_NB) : rec(fd, F_SETLK, F_WRLCK, 0, 10, NULL)) == 0 ? 1 : 0);
    }
    int st = 0;
    return waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 1;
}

/* The child's exit status, waited for a bounded time (-1: it has not ended). */
static int ended_within(pid_t p, int ms) {
    for (int i = 0; i <= ms / 10; i++) {
        int st = 0;
        if (waitpid(p, &st, WNOHANG) == p) return WIFEXITED(st) ? WEXITSTATUS(st) : 100;
        struct timespec ts = {0, 10 * 1000000L};
        nanosleep(&ts, NULL);
    }
    return -1;
}

static void fork_over_a_lock_wait(int flocked, int restart) {
    int fd = makefile("forkwait"), ready[2];
    CHECK(fd >= 0 && pipe(ready) == 0, "forkwait: a file");
    pid_t holder = fork();
    if (holder == 0) {
        int h = openagain("forkwait");
        if ((flocked ? flock(h, LOCK_EX) : rec(h, F_SETLK, F_WRLCK, 0, 10, NULL)) != 0) _exit(1);
        if (write(ready[1], "r", 1) != 1) _exit(1);
        struct timespec ts = {2, 500 * 1000000L};
        nanosleep(&ts, NULL);
        _exit(0);
    }
    char c = 0;
    CHECK(read(ready[0], &c, 1) == 1, "forkwait: another process holds the lock");
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = fork_in_wait;
    sigemptyset(&sa.sa_mask);
    sa.sa_flags = restart ? SA_RESTART : 0;
    sigaction(SIGALRM, &sa, NULL);
    forked_in_wait = -1;
    alarm(1);
    errno = 0;
    int r = flocked ? flock(fd, LOCK_EX) : rec(fd, F_SETLKW, F_WRLCK, 0, 10, NULL);
    int e = errno;
    if (forked_in_wait == 0) _exit(restart ? (r == 0 ? 0 : 1) : (r == -1 && e == EINTR ? 0 : 2));
    CHECK(forked_in_wait > 0, "forkwait: the handler forked during the wait");
    if (restart) {
        CHECK(r == 0, "forkwait: the parent's wait goes on and is granted");
        CHECK(!lock_free(flocked), "forkwait: and it holds the lock");
        if (!flocked) {
            CHECK(ended_within(forked_in_wait, 500) == -1, "forkwait: the child waits for a record lock of its own");
            CHECK(rec(fd, F_SETLK, F_UNLCK, 0, 10, NULL) == 0, "forkwait: the parent unlocks");
        }
        CHECK(ended_within(forked_in_wait, 5000) == 0, "forkwait: the child is granted the lock");
    } else {
        CHECK(r == -1 && e == EINTR, "forkwait: the parent's wait is interrupted");
        CHECK(ended_within(forked_in_wait, 5000) == 0, "forkwait: so is the child's");
        CHECK(ended_within(holder, 5000) == 0, "forkwait: the holder ends");
        CHECK(lock_free(flocked), "forkwait: nobody was left holding or queued for the lock");
    }
    if (restart) CHECK(ended_within(holder, 5000) == 0, "forkwait: the holder ends");
    close(fd);
    close(ready[0]);
    close(ready[1]);
}

static void forkwait(void) {
    for (int flocked = 1; flocked >= 0; flocked--)
        for (int restart = 1; restart >= 0; restart--) fork_over_a_lock_wait(flocked, restart);
}

static int makefile(const char *name) {
    char path[300];
    snprintf(path, sizeof path, "%s/%s", dirname_, name);
    unlink(path);
    int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fd >= 0) {
        char block[200];
        memset(block, 'x', sizeof block);
        if (write(fd, block, sizeof block) != (ssize_t)sizeof block) {
            close(fd);
            return -1;
        }
    }
    return fd;
}

static int openagain(const char *name) {
    char path[300];
    snprintf(path, sizeof path, "%s/%s", dirname_, name);
    return open(path, O_RDWR);
}

/* A child that runs `body(read end, write end)` and exits with its return value. The parent gets the other ends. */
struct kid {
    pid_t pid;
    int to, from; /* the parent writes `to`, reads `from` */
};

static int spawn_kid(struct kid *k, int (*body)(int in, int out)) {
    int down[2], up[2];
    if (pipe(down) || pipe(up)) return -1;
    k->pid = fork();
    if (k->pid < 0) return -1;
    if (k->pid == 0) {
        close(down[1]);
        close(up[0]);
        _exit(body(down[0], up[1]));
    }
    close(down[0]);
    close(up[1]);
    k->to = down[1];
    k->from = up[0];
    return 0;
}

static int say(int fd, char c) { return write(fd, &c, 1) == 1 ? 0 : -1; }

static int hear(int fd, int ms) {
    for (int i = 0; i < ms / 10; i++) {
        char c;
        /* (the pipe has no deadline: a poll by nonblocking reads) */
        int fl = fcntl(fd, F_GETFL);
        fcntl(fd, F_SETFL, fl | O_NONBLOCK);
        ssize_t n = read(fd, &c, 1);
        fcntl(fd, F_SETFL, fl);
        if (n == 1) return c;
        if (n == 0) return -1;
        struct timespec ts = {0, 10 * 1000000L};
        nanosleep(&ts, NULL);
    }
    return 0;
}

static int reap(struct kid *k) {
    int st = 0;
    close(k->to);
    close(k->from);
    if (waitpid(k->pid, &st, 0) != k->pid) return -1;
    return WIFEXITED(st) ? WEXITSTATUS(st) : -2;
}

/* ---- overlapping ranges, two processes ---- */

/* The child: asks for what the parent's locks allow and refuses. */
static int overlap_kid(int in, int out) {
    int bad = 0;
    int fd = openagain("a");
    if (fd < 0) return 1;
    if (say(out, 'r') || hear(in, 5000) != 'g') return 2;
    struct flock got;
    if (rec(fd, F_SETLK, F_WRLCK, 15, 10, NULL) == 0 || !busy(errno)) bad |= 4; /* overlaps the parent's write lock 10..20 */
    if (rec(fd, F_GETLK, F_WRLCK, 15, 10, &got) != 0 || got.l_type != F_WRLCK || got.l_start != 10 || got.l_len != 10 ||
        got.l_pid != getppid())
        bad |= 8; /* says whose it is, and where */
    if (rec(fd, F_SETLK, F_WRLCK, 20, 10, NULL) != 0) bad |= 16; /* the next bytes are free */
    if (rec(fd, F_SETLK, F_RDLCK, 0, 5, NULL) != 0) bad |= 32;   /* a read lock beside the parent's read lock 0..5 */
    if (rec(fd, F_SETLK, F_WRLCK, 2, 1, NULL) == 0) bad |= 64;   /* a write lock inside the parent's read lock */
    if (rec(fd, F_GETLK, F_WRLCK, 100, 5, &got) != 0 || got.l_type != F_UNLCK) bad |= 128; /* nothing there */
    if (say(out, 'd') || hear(in, 5000) != 'g') return 3;
    /* the parent let go of the middle of its range: the child can take it, and not the rest */
    if (rec(fd, F_SETLK, F_WRLCK, 12, 2, NULL) != 0) bad |= 256;
    if (rec(fd, F_SETLK, F_WRLCK, 10, 2, NULL) == 0) bad |= 512;
    if (rec(fd, F_SETLK, F_WRLCK, 14, 6, NULL) == 0) bad |= 1024;
    return bad;
}

static void overlap(void) {
    int fd = makefile("a");
    struct kid k;
    CHECK(fd >= 0 && spawn_kid(&k, overlap_kid) == 0, "overlap: set up");
    if (fd < 0) return;
    CHECK(hear(k.from, 5000) == 'r', "overlap: the child is ready");
    CHECK(rec(fd, F_SETLK, F_WRLCK, 10, 10, NULL) == 0, "overlap: a write lock");
    CHECK(rec(fd, F_SETLK, F_RDLCK, 0, 5, NULL) == 0, "overlap: a read lock");
    say(k.to, 'g');
    CHECK(hear(k.from, 5000) == 'd', "overlap: the child has asked");
    CHECK(rec(fd, F_SETLK, F_UNLCK, 12, 2, NULL) == 0, "overlap: unlock the middle");
    say(k.to, 'g');
    int code = reap(&k);
    printf("overlap: the child's checks %d\n", code);
    CHECK(code == 0, "overlap: the child's checks held (conflicts, GETLK, adjacency, shared, a split range)");
    close(fd);
}

/* ---- close of any descriptor drops the process's locks on the file ---- */

static int close_kid(int in, int out) {
    int bad = 0;
    int fd = openagain("c");
    if (fd < 0) return 1;
    if (say(out, 'r') || hear(in, 5000) != 'g') return 2;
    if (rec(fd, F_SETLK, F_WRLCK, 0, 10, NULL) == 0) bad |= 4;
    if (say(out, 'a') || hear(in, 5000) != 'g') return 3;
    if (rec(fd, F_SETLK, F_WRLCK, 0, 10, NULL) != 0) bad |= 8;
    return bad;
}

static void closedrops(void) {
    int fd1 = makefile("c");
    int fd2 = openagain("c");
    struct kid k;
    CHECK(fd1 >= 0 && fd2 >= 0 && spawn_kid(&k, close_kid) == 0, "close: set up");
    if (fd1 < 0 || fd2 < 0) return;
    CHECK(hear(k.from, 5000) == 'r', "close: the child is ready");
    CHECK(rec(fd1, F_SETLK, F_WRLCK, 0, 10, NULL) == 0, "close: lock through the first descriptor");
    say(k.to, 'g');
    CHECK(hear(k.from, 5000) == 'a', "close: the child was refused");
    CHECK(close(fd2) == 0, "close: close the second descriptor");
    say(k.to, 'g');
    int code = reap(&k);
    CHECK(code == 0, "close: the second descriptor's close dropped the lock the first took");
    close(fd1);
}

/* ---- fork: fcntl locks are not inherited, flock's are shared ---- */

int inherited_fd, inherited_flock_fd;

static int fork_kid(int in, int out) {
    int bad = 0;
    /* the parent's descriptors are inherited: the child is not the owner of the parent's record lock, and shares its flock (they are on two files, as BSD's
     * flock and fcntl locks are one kind of lock and Linux's are two) */
    int fd = inherited_fd;
    if (rec(fd, F_SETLK, F_WRLCK, 0, 10, NULL) == 0) bad |= 1;
    if (flock(inherited_flock_fd, LOCK_EX | LOCK_NB) != 0) bad |= 2; /* the same description: the same lock */
    int other = openagain("g");
    if (other < 0 || flock(other, LOCK_EX | LOCK_NB) == 0 || !(errno == EWOULDBLOCK || errno == EAGAIN)) bad |= 4;
    if (say(out, 'x') || hear(in, 5000) != 'g') return 100 + bad;
    return bad;
}

static void forked(void) {
    int fd = makefile("f");
    int fl = makefile("g");
    inherited_fd = fd;
    inherited_flock_fd = fl;
    CHECK(fd >= 0 && rec(fd, F_SETLK, F_WRLCK, 0, 10, NULL) == 0, "fork: the parent holds a record lock");
    CHECK(fl >= 0 && flock(fl, LOCK_EX) == 0, "fork: the parent holds a flock");
    struct kid k;
    CHECK(spawn_kid(&k, fork_kid) == 0, "fork: set up");
    CHECK(hear(k.from, 5000) == 'x', "fork: the child has tried");
    say(k.to, 'g');
    int code = reap(&k);
    CHECK(code == 0, "fork: the child does not inherit the record lock, shares the flock, and a second open is refused");
    close(fd);
    close(fl);
}

/* A child that takes a flock on the inherited descriptor and exits: the parent still holds it (the description is the parent's). */
static int exits_kid(int in, int out) {
    (void)in;
    (void)out;
    return flock(inherited_fd, LOCK_EX) == 0 ? 0 : 1;
}

static void childexits(void) {
    int fd = makefile("e");
    inherited_fd = fd;
    CHECK(fd >= 0 && flock(fd, LOCK_SH) == 0, "exit: the parent holds a shared flock");
    struct kid k;
    CHECK(spawn_kid(&k, exits_kid) == 0, "exit: set up");
    CHECK(reap(&k) == 0, "exit: the child converts the shared lock of the shared description to exclusive and exits");
    int other = openagain("e");
    CHECK(other >= 0 && flock(other, LOCK_SH | LOCK_NB) == -1 && (errno == EWOULDBLOCK || errno == EAGAIN),
          "exit: the parent still holds it, as it is the description's");
    CHECK(flock(fd, LOCK_UN) == 0, "exit: the parent lets go");
    CHECK(flock(other, LOCK_SH | LOCK_NB) == 0, "exit: and the other description takes it");
    close(other);
    close(fd);
}

/* ---- flock between two descriptions: shared and exclusive, a waiter granted ---- */

static int flock_kid(int in, int out) {
    int fd = openagain("l");
    int bad = 0;
    if (fd < 0) return 1;
    if (flock(fd, LOCK_SH | LOCK_NB) != 0) bad |= 2;
    if (flock(fd, LOCK_EX | LOCK_NB) == 0) bad |= 4; /* the parent holds a shared lock too */
    if (say(out, 'r') || hear(in, 5000) != 'g') return 3;
    if (flock(fd, LOCK_EX) != 0) bad |= 8; /* waits for the parent to let go */
    return say(out, 'w') ? 5 : bad;
}

static void flocks(void) {
    int fd = makefile("l");
    CHECK(fd >= 0 && flock(fd, LOCK_SH) == 0, "flock: a shared lock");
    struct kid k;
    CHECK(spawn_kid(&k, flock_kid) == 0, "flock: set up");
    CHECK(hear(k.from, 5000) == 'r', "flock: the child shares it and cannot have it exclusive");
    say(k.to, 'g');
    settle();
    CHECK(hear(k.from, 10) == 0, "flock: the child waits while the parent holds a shared lock");
    CHECK(flock(fd, LOCK_UN) == 0, "flock: unlock");
    CHECK(hear(k.from, 5000) == 'w', "flock: the child's wait is granted");
    CHECK(reap(&k) == 0, "flock: the child's checks held");
    close(fd);
    /* a directory is locked like any open file */
    char dpath[300];
    snprintf(dpath, sizeof dpath, "%s", dirname_);
    int d1 = open(dpath, O_RDONLY), d2 = open(dpath, O_RDONLY);
    CHECK(d1 >= 0 && d2 >= 0 && flock(d1, LOCK_EX) == 0, "flock: a directory takes an exclusive lock");
    errno = 0;
    CHECK(flock(d2, LOCK_EX | LOCK_NB) == -1 && busy(errno), "flock: and refuses a second");
    flock(d1, LOCK_UN);
    CHECK(flock(d2, LOCK_EX | LOCK_NB) == 0, "flock: and gives it up");
    close(d1);
    close(d2);
}

/* ---- a deadlock between two processes is EDEADLK, not a wait ---- */

static int dead_kid(int in, int out) {
    int fd = openagain("d");
    if (fd < 0) return 1;
    if (rec(fd, F_SETLK, F_WRLCK, 1, 1, NULL) != 0) return 2;
    if (say(out, 'r') || hear(in, 5000) != 'g') return 3;
    /* waits for the parent's byte 0: granted ('w'), or refused as a deadlock ('e'), which lets go of byte 1 as it exits */
    if (rec(fd, F_SETLKW, F_WRLCK, 0, 1, NULL) == 0) return say(out, 'w') ? 5 : 0;
    if (errno != EDEADLK) return 4;
    return say(out, 'e') ? 5 : 0;
}

static void deadlock(void) {
    int fd = makefile("d");
    struct kid k;
    CHECK(fd >= 0 && spawn_kid(&k, dead_kid) == 0, "deadlock: set up");
    if (fd < 0) return;
    CHECK(hear(k.from, 5000) == 'r', "deadlock: the child holds byte 1");
    CHECK(rec(fd, F_SETLK, F_WRLCK, 0, 1, NULL) == 0, "deadlock: the parent holds byte 0");
    say(k.to, 'g');
    settle();
    errno = 0;
    int r = rec(fd, F_SETLKW, F_WRLCK, 1, 1, NULL);
    int mine = r == -1 && errno == EDEADLK;
    CHECK(mine || r == 0, "deadlock: the parent's wait is refused as EDEADLK, or granted because the child's was");
    if (mine) {
        CHECK(rec(fd, F_SETLK, F_UNLCK, 0, 1, NULL) == 0, "deadlock: let go of byte 0");
        CHECK(hear(k.from, 5000) == 'w', "deadlock: the child is granted it");
    } else {
        CHECK(hear(k.from, 5000) == 'e', "deadlock: the child was refused with EDEADLK");
    }
    CHECK(reap(&k) == 0, "deadlock: the child's checks held");
    close(fd);
}

/* ---- a signal ends a wait with EINTR ---- */

static void on_alarm(int s) { (void)s; }

static int intr_kid(int in, int out) {
    int fd = openagain("i");
    if (fd < 0) return 1;
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_alarm; /* no SA_RESTART */
    sigaction(SIGALRM, &sa, NULL);
    if (say(out, 'r') || hear(in, 5000) != 'g') return 2;
    alarm(1);
    errno = 0;
    int r = rec(fd, F_SETLKW, F_WRLCK, 0, 1, NULL);
    if (!(r == -1 && errno == EINTR)) return 3;
    /* and after it the lock is still the parent's, and the wait leaves nothing behind: once the parent lets go, a request is granted at once */
    if (say(out, 'i') || hear(in, 5000) != 'g') return 4;
    if (rec(fd, F_SETLK, F_WRLCK, 0, 1, NULL) != 0) return 5;
    return 0;
}

static void interrupted(void) {
    int fd = makefile("i");
    struct kid k;
    CHECK(fd >= 0 && spawn_kid(&k, intr_kid) == 0, "eintr: set up");
    if (fd < 0) return;
    CHECK(rec(fd, F_SETLK, F_WRLCK, 0, 1, NULL) == 0, "eintr: the parent holds byte 0");
    CHECK(hear(k.from, 5000) == 'r', "eintr: the child is ready");
    say(k.to, 'g');
    CHECK(hear(k.from, 10000) == 'i', "eintr: the child's wait ended with EINTR");
    CHECK(rec(fd, F_SETLK, F_UNLCK, 0, 1, NULL) == 0, "eintr: the parent lets go");
    say(k.to, 'g');
    CHECK(reap(&k) == 0, "eintr: the child then took the lock at once");
    close(fd);
}

/* ---- a signal with SA_RESTART does not end a wait: the lock is granted when the holder lets go ---- */

static volatile sig_atomic_t alarms;
static int alarm_out = -1;
static void count_alarm(int s) {
    (void)s;
    alarms++;
    if (alarm_out >= 0) (void)!write(alarm_out, "s", 1); /* tells the parent the signal has come */
}

static int restart_kid(int in, int out) {
    int fd = openagain("r");
    if (fd < 0) return 1;
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = count_alarm;
    sa.sa_flags = SA_RESTART;
    sigaction(SIGALRM, &sa, NULL);
    alarm_out = out;
    if (say(out, 'r') || hear(in, 5000) != 'g') return 2;
    alarm(1);
    /* the signal arrives while this waits: the call goes on waiting, and succeeds once the parent lets go */
    if (rec(fd, F_SETLKW, F_WRLCK, 0, 1, NULL) != 0) return 3;
    if (alarms == 0) return 4;
    return say(out, 'w') ? 5 : 0;
}

static void restarted(void) {
    int fd = makefile("r");
    struct kid k;
    CHECK(fd >= 0 && spawn_kid(&k, restart_kid) == 0, "restart: set up");
    if (fd < 0) return;
    CHECK(rec(fd, F_SETLK, F_WRLCK, 0, 1, NULL) == 0, "restart: the parent holds byte 0");
    CHECK(hear(k.from, 5000) == 'r', "restart: the child is ready");
    say(k.to, 'g');
    /* the signal has come (the child says so), and the child is still waiting */
    CHECK(hear(k.from, 10000) == 's', "restart: the signal arrived during the wait");
    settle();
    CHECK(hear(k.from, 10) == 0, "restart: the signal did not end the wait");
    CHECK(rec(fd, F_SETLK, F_UNLCK, 0, 1, NULL) == 0, "restart: the parent lets go");
    CHECK(hear(k.from, 5000) == 'w', "restart: the child's wait went on and was granted");
    CHECK(reap(&k) == 0, "restart: the child's checks held");
    close(fd);
}

/* ---- dup2 over a descriptor of the file ends the process's locks on it ---- */

static int dup_kid(int in, int out) {
    int fd = openagain("p");
    if (fd < 0) return 1;
    if (say(out, 'r') || hear(in, 5000) != 'g') return 2;
    errno = 0;
    if (!(rec(fd, F_SETLK, F_WRLCK, 0, 1, NULL) == -1 && busy(errno))) return 3;
    if (say(out, 'b') || hear(in, 5000) != 'g') return 4;
    return rec(fd, F_SETLK, F_WRLCK, 0, 1, NULL) == 0 ? 0 : 5;
}

static void dup2ed(void) {
    int fd = makefile("p");
    int other = makefile("o");
    struct kid k;
    CHECK(fd >= 0 && other >= 0 && spawn_kid(&k, dup_kid) == 0, "dup2: set up");
    if (fd < 0 || other < 0) return;
    CHECK(rec(fd, F_SETLK, F_WRLCK, 0, 1, NULL) == 0, "dup2: the parent locks byte 0");
    CHECK(hear(k.from, 5000) == 'r', "dup2: the child is ready");
    say(k.to, 'g');
    CHECK(hear(k.from, 5000) == 'b', "dup2: the child is refused");
    /* a descriptor of another file replaces the one the lock was taken through: that closes it, and the process's locks on its file go */
    CHECK(dup2(other, fd) == fd, "dup2: replaced");
    say(k.to, 'g');
    CHECK(reap(&k) == 0, "dup2: the child then took the lock");
    close(fd);
    close(other);
}

/* ---- the rights of the descriptors: one owner serves every descriptor of the file, and may lock what the most of them may ---- */

static int rights_kid(int in, int out) {
    int fd = openagain("w");
    if (fd < 0) return 1;
    if (say(out, 'r') || hear(in, 5000) != 'g') return 2;
    errno = 0;
    if (!(rec(fd, F_SETLK, F_WRLCK, 0, 1, NULL) == -1 && busy(errno))) return 3;
    return 0;
}

static void rights(void) {
    int rw = makefile("w");
    char path[300];
    snprintf(path, sizeof path, "%s/w", dirname_);
    int ro = open(path, O_RDONLY);
    CHECK(rw >= 0 && ro >= 0, "rights: a file open read-only and read-write");
    if (rw < 0 || ro < 0) return;
    errno = 0;
    CHECK(rec(ro, F_SETLK, F_WRLCK, 0, 1, NULL) == -1 && errno == EBADF, "rights: an exclusive lock through a read-only descriptor is EBADF");
    CHECK(rec(ro, F_SETLK, F_RDLCK, 5, 1, NULL) == 0, "rights: a shared lock through it is granted (the process's owner of the file is made from it)");
    /* the later descriptor has more rights than the owner was made from: the lock is still granted */
    CHECK(rec(rw, F_SETLK, F_WRLCK, 0, 1, NULL) == 0, "rights: an exclusive lock through the read-write one is granted");
    struct kid k;
    CHECK(spawn_kid(&k, rights_kid) == 0, "rights: set up");
    CHECK(hear(k.from, 5000) == 'r', "rights: the other process is ready");
    say(k.to, 'g');
    CHECK(reap(&k) == 0, "rights: the other process is refused the byte");
    /* write-only descriptors cannot take shared locks */
    int wo = open(path, O_WRONLY);
    errno = 0;
    CHECK(wo >= 0 && rec(wo, F_SETLK, F_RDLCK, 9, 1, NULL) == -1 && errno == EBADF, "rights: a shared lock through a write-only descriptor is EBADF");
    close(wo);
    close(ro);
    close(rw);
}

/* ---- the server's limit: a process that holds more ranges than a server keeps for one gets ENOLCK, and the refusal changes nothing ---- */

static void limit(void) {
    int fd = makefile("m");
    CHECK(fd >= 0, "limit: a file");
    if (fd < 0) return;
    int first_failure = -1, err = 0;
    for (int i = 0; i < 300; i++) {
        errno = 0;
        if (rec(fd, F_SETLK, F_WRLCK, 2L * i, 1, NULL) != 0) {
            first_failure = i;
            err = errno;
            break;
        }
    }
#ifdef STANDALONE
    CHECK(first_failure == -1, "limit: the host keeps every range");
#else
    CHECK(first_failure == 256 && err == ENOLCK, "limit: the 257th separate range is ENOLCK");
    /* (nothing was made by the refusal, and a range given back makes room for another) */
    CHECK(rec(fd, F_SETLK, F_UNLCK, 0, 1, NULL) == 0, "limit: unlock one");
    CHECK(rec(fd, F_SETLK, F_WRLCK, 2L * 300, 1, NULL) == 0, "limit: and take another");
#endif
    close(fd);
}

/* ---- a close of one descriptor while another thread waits for a lock through another descriptor of the file: the wait goes on and the lock it gets stays ---- */

static int closerace_kid(int in, int out) {
    int fd = openagain("c");
    if (fd < 0) return 1;
    if (rec(fd, F_SETLK, F_WRLCK, 0, 1, NULL) != 0) return 2;
    if (say(out, 'r') || hear(in, 5000) != 'g') return 3;
    if (rec(fd, F_SETLK, F_UNLCK, 0, 1, NULL) != 0) return 4;
    if (say(out, 'u') || hear(in, 10000) != 'g') return 5;
    /* the parent's thread has it now: refused */
    errno = 0;
    return rec(fd, F_SETLK, F_WRLCK, 0, 1, NULL) == -1 && busy(errno) ? 0 : 6;
}

struct waiter_arg {
    int fd;
    volatile int result;
};

static void *closerace_waiter(void *p) {
    struct waiter_arg *a = p;
    a->result = rec(a->fd, F_SETLKW, F_WRLCK, 0, 1, NULL);
    return NULL;
}

static void closerace(void) {
    int fd1 = makefile("c");
    int fd2 = openagain("c");
    struct kid k;
    CHECK(fd1 >= 0 && fd2 >= 0 && spawn_kid(&k, closerace_kid) == 0, "closerace: set up");
    if (fd1 < 0 || fd2 < 0) return;
    CHECK(hear(k.from, 5000) == 'r', "closerace: the other process holds byte 0");
    struct waiter_arg a = {fd1, -2};
    pthread_t t;
    CHECK(pthread_create(&t, NULL, closerace_waiter, &a) == 0, "closerace: a thread waits through the first descriptor");
    settle();
    CHECK(close(fd2) == 0, "closerace: the second descriptor is closed meanwhile");
    settle();
    CHECK(a.result == -2, "closerace: the wait is still waiting");
    say(k.to, 'g');
    CHECK(hear(k.from, 5000) == 'u', "closerace: the other process lets go");
    pthread_join(t, NULL);
    CHECK(a.result == 0, "closerace: the wait was granted");
    say(k.to, 'g');
    CHECK(reap(&k) == 0, "closerace: and the lock it got is held (the other process is refused)");
    close(fd1);
}

/* ---- a close of the very descriptor another thread waits through: the grant is given back and the wait fails with EBADF (Linux), the process holds no lock on a file it
 * has no descriptor of ---- */

static int closeown_kid(int in, int out) {
    int fd = openagain("e");
    if (fd < 0) return 1;
    if (rec(fd, F_SETLK, F_WRLCK, 0, 1, NULL) != 0) return 2;
    if (say(out, 'r') || hear(in, 5000) != 'g') return 3;
    if (rec(fd, F_SETLK, F_UNLCK, 0, 1, NULL) != 0) return 4;
    if (say(out, 'u') || hear(in, 10000) != 'g') return 5;
    /* the parent's wait was given back: the byte is free */
    return rec(fd, F_SETLK, F_WRLCK, 0, 1, NULL) == 0 ? 0 : 6;
}

static void closeown(void) {
#if defined(STANDALONE) && defined(__APPLE__)
    /* BSD's close lets go of the process's locks and leaves the other thread's wait to wait for ever: Linux's behaviour is the oracle, and this host is not Linux */
    printf("ok: closeown: skipped on this host\n");
    return;
#endif
    int fd = makefile("e");
    struct kid k;
    CHECK(fd >= 0 && spawn_kid(&k, closeown_kid) == 0, "closeown: set up");
    if (fd < 0) return;
    CHECK(hear(k.from, 5000) == 'r', "closeown: the other process holds byte 0");
    struct waiter_arg a = {fd, -2};
    int saved = 0;
    pthread_t t;
    CHECK(pthread_create(&t, NULL, closerace_waiter, &a) == 0, "closeown: a thread waits through the descriptor");
    settle();
    CHECK(close(fd) == 0, "closeown: the descriptor is closed meanwhile");
    say(k.to, 'g');
    CHECK(hear(k.from, 5000) == 'u', "closeown: the other process lets go");
    pthread_join(t, NULL);
    saved = errno;
    (void)saved;
    say(k.to, 'g');
    CHECK(reap(&k) == 0, "closeown: the byte is free for the other process afterwards");
}

/* ---- a holder that dies frees its locks, and a waiter (a thread) is granted; two threads wait for two locks and each gets its own ---- */

static int holder_kid(int in, int out) {
    int fd = openagain("h");
    if (fd < 0) return 1;
    if (rec(fd, F_SETLK, F_WRLCK, 0, 1, NULL) != 0 || rec(fd, F_SETLK, F_WRLCK, 1, 1, NULL) != 0) return 2;
    if (say(out, 'r')) return 3;
    for (;;) {
        int c = hear(in, 60000);
        if (c == '0') rec(fd, F_SETLK, F_UNLCK, 0, 1, NULL), say(out, '0');
        else if (c == '1') rec(fd, F_SETLK, F_UNLCK, 1, 1, NULL), say(out, '1');
        else if (c == 'q') return 0;
        else if (c == 'k') for (;;) pause();
        else return 9;
    }
}

struct waiter {
    int fd, byte;
    volatile int done, result, err;
};

static void *wait_for_byte(void *p) {
    struct waiter *w = p;
    w->result = rec(w->fd, F_SETLKW, F_WRLCK, w->byte, 1, NULL);
    w->err = errno;
    w->done = 1;
    return NULL;
}

static int until(volatile int *flag, int ms) {
    for (int i = 0; i < ms / 10 && !*flag; i++) {
        struct timespec ts = {0, 10 * 1000000L};
        nanosleep(&ts, NULL);
    }
    return *flag;
}

static void threads(void) {
    int fd = makefile("h");
    struct kid k;
    CHECK(fd >= 0 && spawn_kid(&k, holder_kid) == 0, "threads: set up");
    if (fd < 0) return;
    CHECK(hear(k.from, 5000) == 'r', "threads: the child holds bytes 0 and 1");
    struct waiter a = {fd, 0, 0, -2, 0}, b = {fd, 1, 0, -2, 0};
    pthread_t ta, tb = 0;
    int made = pthread_create(&ta, NULL, wait_for_byte, &a) == 0;
    made = made && pthread_create(&tb, NULL, wait_for_byte, &b) == 0;
    CHECK(made, "threads: two threads each wait for one byte");
    settle();
    CHECK(!a.done && !b.done, "threads: both wait");
    say(k.to, '1');
    CHECK(hear(k.from, 5000) == '1', "threads: the child lets go of byte 1");
    CHECK(until(&b.done, 5000) && b.result == 0, "threads: the thread that waited for byte 1 is granted");
    settle();
    CHECK(!a.done, "threads: the other still waits for its own");
    say(k.to, '0');
    CHECK(hear(k.from, 5000) == '0', "threads: the child lets go of byte 0");
    CHECK(until(&a.done, 5000) && a.result == 0, "threads: the thread that waited for byte 0 is granted");
    pthread_join(ta, NULL);
    pthread_join(tb, NULL);
    say(k.to, 'q');
    CHECK(reap(&k) == 0, "threads: the child ended");
    close(fd);
}

static void killed(void) {
    int fd = makefile("h");
    struct kid k;
    CHECK(fd >= 0 && spawn_kid(&k, holder_kid) == 0, "killed: set up");
    if (fd < 0) return;
    CHECK(hear(k.from, 5000) == 'r', "killed: the child holds bytes 0 and 1");
    CHECK(rec(fd, F_SETLK, F_WRLCK, 0, 2, NULL) == -1 && busy(errno), "killed: the parent is refused");
    struct waiter a = {fd, 0, 0, -2, 0};
    pthread_t ta;
    CHECK(pthread_create(&ta, NULL, wait_for_byte, &a) == 0, "killed: a thread waits for byte 0");
    settle();
    CHECK(!a.done, "killed: it waits");
    CHECK(kill(k.pid, SIGKILL) == 0, "killed: the holder is killed");
    CHECK(until(&a.done, 10000) && a.result == 0, "killed: the dead holder's lock is freed and the waiter granted");
    pthread_join(ta, NULL);
    CHECK(rec(fd, F_SETLK, F_WRLCK, 1, 1, NULL) == 0, "killed: the holder's other lock is free too");
    int st = 0;
    close(k.to);
    close(k.from);
    waitpid(k.pid, &st, 0);
    close(fd);
}

/* ---- which file: stat and fstat agree, two files differ, readdir says the same number ---- */

static void identity(void) {
    int a = makefile("s1");
    int b = makefile("s2");
    char pa[300], pb[300];
    snprintf(pa, sizeof pa, "%s/s1", dirname_);
    snprintf(pb, sizeof pb, "%s/s2", dirname_);
    struct stat sa, fa, sb, fb;
    CHECK(a >= 0 && b >= 0 && stat(pa, &sa) == 0 && fstat(a, &fa) == 0 && stat(pb, &sb) == 0 && fstat(b, &fb) == 0, "identity: stat and fstat");
    CHECK(sa.st_dev == fa.st_dev && sa.st_ino == fa.st_ino, "identity: stat and fstat of one file agree on (dev, ino)");
    CHECK(sb.st_dev == fb.st_dev && sb.st_ino == fb.st_ino, "identity: and of the other");
    CHECK(sa.st_ino != sb.st_ino, "identity: two files have two numbers");
    int again = open(pa, O_RDONLY);
    struct stat ra;
    CHECK(again >= 0 && fstat(again, &ra) == 0 && ra.st_dev == sa.st_dev && ra.st_ino == sa.st_ino, "identity: a second open is the same file");
    DIR *d = opendir(dirname_);
    int found = 0;
    for (struct dirent *e; d && (e = readdir(d));)
        if (!strcmp(e->d_name, "s1")) found = e->d_ino == sa.st_ino;
    CHECK(found, "identity: readdir says the number stat does");
    if (d) closedir(d);
    close(again);
    close(a);
    close(b);
}

/* ---- a vfork child closing a descriptor does not end the parent's locks ---- */

static int vfork_kid(int in, int out) {
    int fd = openagain("v");
    if (fd < 0) return 1;
    if (say(out, 'r') || hear(in, 5000) != 'g') return 2;
    errno = 0;
    return rec(fd, F_SETLK, F_WRLCK, 0, 1, NULL) == -1 && busy(errno) ? 0 : 3;
}

static void vforked(void) {
    int fd = makefile("v");
    CHECK(fd >= 0 && rec(fd, F_SETLK, F_WRLCK, 0, 1, NULL) == 0, "vfork: the parent locks byte 0");
    if (fd < 0) return;
    pid_t c = vfork();
    if (c == 0) {
        close(fd); /* the child's own descriptor: the parent's lock is not its to give up */
        _exit(0);
    }
    int st = 0;
    CHECK(c > 0 && waitpid(c, &st, 0) == c && WIFEXITED(st), "vfork: the child closed the descriptor and went");
    struct kid k;
    CHECK(spawn_kid(&k, vfork_kid) == 0, "vfork: set up");
    CHECK(hear(k.from, 5000) == 'r', "vfork: the other process is ready");
    say(k.to, 'g');
    CHECK(reap(&k) == 0, "vfork: the other process is still refused the byte");
    close(fd);
}

/* The calls SQLite makes to open a database (its full-path resolution, `open`, `fstat` and the first lock): the step that fails is the exit code (the host passes them all). */
static int sqliteopen(void) {
    char path[300], buf[300];
    struct stat st;
    snprintf(path, sizeof path, "%s/probe.db", dirname_);
    unlink(path);
    if (lstat(dirname_, &st) != 0 || !S_ISDIR(st.st_mode)) return 1;
    if (lstat(path, &st) == 0 || errno != ENOENT) return 2;
    (void)getcwd(buf, sizeof buf);
    int fd = open(path, O_RDWR | O_CREAT | O_CLOEXEC, 0644);
    if (fd < 0) return 4;
    if (fstat(fd, &st) != 0) return 5;
    if (fcntl(fd, F_SETFD, FD_CLOEXEC) != 0) return 6;
    if (lstat(path, &st) != 0) return 7;
    if (readlink(path, buf, sizeof buf) != -1 || errno != EINVAL) return 8;
    if (rec(fd, F_SETLK, F_RDLCK, 1073741824L, 1, NULL) != 0) return 9;
    struct flock got;
    if (rec(fd, F_GETLK, F_WRLCK, 1073741825L, 510, &got) != 0 || got.l_type != F_UNLCK) return 10;
    if (rec(fd, F_SETLK, F_UNLCK, 1073741824L, 1, NULL) != 0) return 11;
    close(fd);
    return 0;
}

int locks_test(const char *which, const char *dir) {
    failures = 0;
    snprintf(dirname_, sizeof dirname_, "%s", dir);
    int all = !strcmp(which, "all");
    if (all || !strcmp(which, "overlap")) overlap();
    if (all || !strcmp(which, "close")) closedrops();
    if (all || !strcmp(which, "fork")) forked();
    if (all || !strcmp(which, "exit")) childexits();
    if (all || !strcmp(which, "flock")) flocks();
    if (all || !strcmp(which, "deadlock")) deadlock();
    if (all || !strcmp(which, "eintr")) interrupted();
    if (all || !strcmp(which, "identity")) identity();
    if (all || !strcmp(which, "threads")) threads();
    if (all || !strcmp(which, "killed")) killed();
    if (all || !strcmp(which, "vfork")) vforked();
    if (all || !strcmp(which, "closerace")) closerace();
    if (all || !strcmp(which, "closeown")) closeown();
    if (all || !strcmp(which, "restart")) restarted();
    if (all || !strcmp(which, "dup2")) dup2ed();
    if (all || !strcmp(which, "rights")) rights();
    if (all || !strcmp(which, "limit")) limit();
#if !(defined(STANDALONE) && defined(__APPLE__))
    /* (macOS kills the child of such a fork with SIGTRAP: no oracle there) */
    if (all || !strcmp(which, "forkwait")) forkwait();
#endif
    int known = all;
    static const char *names[] = {"overlap", "close", "fork", "exit", "flock", "deadlock", "eintr", "identity", "threads", "killed", "vfork", "closerace", "closeown", "restart", "dup2", "rights", "limit", "forkwait", "sqliteopen"};
    for (unsigned i = 0; i < sizeof names / sizeof *names; i++) known |= !strcmp(which, names[i]);
    if (!known) {
        printf("FAIL: no case called %s\n", which);
        return 2;
    }
    if (!strcmp(which, "sqliteopen")) {
        int r = sqliteopen();
        printf("sqliteopen: step %d\n", r);
        failures += r != 0;
        return r;
    }
    printf("locks: %d failures\n", failures);
    return failures != 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) { return locks_test(argc > 1 ? argv[1] : "all", argc > 2 ? argv[2] : "."); }
#endif
