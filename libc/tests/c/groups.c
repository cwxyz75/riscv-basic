/* SGN7: process groups and sessions, `kill` of a group, `waitpid` of a group and from two threads, an orphan's new parent, and a signal blocked by
 * every thread. Run as `ctest groups` (the suite) and, with -DSTANDALONE, on the host: the two transcripts are the same (`groups.expected`).
 * Each case runs in a child of its own, which prints its line and ends. */
#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static volatile sig_atomic_t heard;
static void on_usr1(int s) { (void)s; heard++; }

static void handle(int sig, void (*f)(int)) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = f;
    sigemptyset(&sa.sa_mask);
    sigaction(sig, &sa, NULL);
}

/* a child that waits to be ended */
static pid_t sleeper(void) {
    pid_t p = fork();
    if (p == 0)
        for (;;) pause();
    return p;
}

static int killed_by(int st, int sig) { return WIFSIGNALED(st) && WTERMSIG(st) == sig; }

/* `kill(-g)` reaches every member and no one else; `waitpid(-g)` takes those of the group */
static void group(void) {
    pid_t a = sleeper(), b = sleeper(), c = sleeper(), other = sleeper();
    int ok = a > 0 && b > 0 && c > 0 && other > 0;
    ok = ok && setpgid(a, a) == 0 && setpgid(b, a) == 0 && setpgid(c, a) == 0;
    printf("three of the children are a group: %d\n", ok && getpgid(a) == a && getpgid(b) == a && getpgid(c) == a && getpgid(other) == getpgrp());
    int st = 0, n = 0;
    ok = kill(-a, SIGTERM) == 0;
    for (int i = 0; i < 3; i++) {
        pid_t p = waitpid(-a, &st, 0);
        n += (p == a || p == b || p == c) && killed_by(st, SIGTERM);
    }
    printf("a signal to the group ends the three: %d\n", ok && n == 3);
    printf("then the group has none to wait for: %d\n", waitpid(-a, &st, WNOHANG) == -1 && errno == ECHILD);
    printf("the other runs on: %d\n", waitpid(other, &st, WNOHANG) == 0 && waitpid(0, &st, WNOHANG) == 0);
    kill(other, SIGKILL);
    printf("and is taken by a wait for the caller's group: %d\n", waitpid(0, &st, 0) == other && killed_by(st, SIGKILL));
    printf("no such group, no such process: %d\n", kill(-a, 0) == -1 && errno == ESRCH && kill(a, 0) == -1 && errno == ESRCH);
}

/* `setsid`, and what `setpgid` refuses */
static void session(void) {
    pid_t mine = getsid(0);
    int fds[2], go[2], st = 0;
    if (pipe(fds) || pipe(go)) return;
    pid_t c = fork();
    if (c == 0) {
        char ok = setsid() == getpid() && getpgrp() == getpid() && getsid(0) == getpid() && setsid() == -1 && errno == EPERM;
        ok = ok && setpgid(0, 0) == -1 && errno == EPERM; /* (a session leader stays) */
        if (write(fds[1], &ok, 1) != 1 || read(go[0], &ok, 1) != 1) _exit(1);
        _exit(0);
    }
    char ok = 0;
    if (read(fds[0], &ok, 1) != 1) return;
    printf("a new session, led by the child: %d\n", ok && getsid(c) == c && c != mine);
    printf("a child in another session is not moved: %d\n", setpgid(c, getpgrp()) == -1 && errno == EPERM);
    printf("a process that is no child is not moved: %d\n", setpgid(getppid(), 0) == -1 && errno == ESRCH);
    printf("no group of another session is joined: %d\n", setpgid(0, c) == -1 && errno == EPERM);
    if (write(go[1], "g", 1) != 1) return;
    waitpid(c, &st, 0);
}

/* `kill(0, sig)` reaches the caller and its group, before the call returns for the caller */
static void own_group(void) {
    int up[2], st = 0;
    if (pipe(up)) return;
    setpgid(0, 0);
    handle(SIGUSR1, on_usr1);
    pid_t c[2];
    for (int i = 0; i < 2; i++) {
        c[i] = fork();
        if (c[i] == 0) {
            sigset_t block, old;
            sigemptyset(&block);
            sigaddset(&block, SIGUSR1);
            sigprocmask(SIG_BLOCK, &block, &old);
            if (write(up[1], "r", 1) != 1) _exit(1);
            while (!heard) sigsuspend(&old);
            _exit(0);
        }
    }
    char b;
    for (int i = 0; i < 2; i++)
        if (read(up[0], &b, 1) != 1) return;
    int ok = kill(0, SIGUSR1) == 0;
    printf("kill(0) runs the caller's own handler before it returns: %d\n", ok && heard == 1);
    int n = 0;
    for (int i = 0; i < 2; i++) n += waitpid(c[i], &st, 0) == c[i] && WIFEXITED(st) && WEXITSTATUS(st) == 0;
    printf("and reaches the group's other members: %d\n", n == 2);
}

static void *wait_any(void *arg) {
    int st = 0;
    (void)arg;
    pid_t p = waitpid(-1, &st, 0);
    return (void *)(long)(WIFEXITED(st) ? p : -1);
}

/* two threads in `waitpid(-1)` take one child each */
static void two_waiters(void) {
    int go[2];
    if (pipe(go)) return;
    pid_t c[2];
    for (int i = 0; i < 2; i++) {
        c[i] = fork();
        if (c[i] == 0) {
            char b;
            _exit(read(go[0], &b, 1) == 1 ? 0 : 1);
        }
    }
    pthread_t t[2];
    void *r[2] = {0, 0};
    for (int i = 0; i < 2; i++) pthread_create(&t[i], NULL, wait_any, NULL);
    for (int i = 0; i < 20; i++) sched_yield();
    if (write(go[1], "gg", 2) != 2) return;
    for (int i = 0; i < 2; i++) pthread_join(t[i], &r[i]);
    pid_t a = (pid_t)(long)r[0], b = (pid_t)(long)r[1];
    printf("two threads in waitpid get one child each: %d\n", (a == c[0] && b == c[1]) || (a == c[1] && b == c[0]));
    int st = 0;
    printf("then ECHILD: %d\n", waitpid(-1, &st, 0) == -1 && errno == ECHILD);
}

/* a thread that is in a handler when a child ends does not hold up another that waits for one (the handler waits for that other) */
static volatile sig_atomic_t taken, in_handler;
static void until_taken(int s) {
    (void)s;
    in_handler = 1;
    struct timespec ms = {0, 1000000};
    for (int i = 0; i < 5000 && !taken; i++) nanosleep(&ms, NULL);
    in_handler = taken ? 2 : 3;
}

static void *wait_and_say(void *arg) {
    void *r = wait_any(arg);
    taken = 1;
    return r;
}

static void in_a_handler(void) {
    int go[2][2];
    pid_t c[2];
    struct timespec pause = {0, 100000000};
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = until_taken;
    sa.sa_flags = SA_RESTART;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGUSR1, &sa, NULL);
    for (int i = 0; i < 2; i++) {
        if (pipe(go[i])) return;
        c[i] = fork();
        if (c[i] == 0) {
            char b;
            _exit(read(go[i][0], &b, 1) == 1 ? 0 : 1);
        }
    }
    pthread_t a, b;
    void *ra = 0, *rb = 0;
    /* (`a` waits first: it is the one a wake would choose) */
    pthread_create(&a, NULL, wait_any, NULL);
    nanosleep(&pause, NULL);
    pthread_create(&b, NULL, wait_and_say, NULL);
    nanosleep(&pause, NULL);
    pthread_kill(a, SIGUSR1);
    while (!in_handler) nanosleep(&pause, NULL);
    if (write(go[0][1], "g", 1) != 1) return;
    pthread_join(b, &rb);
    printf("a waiter in a handler holds up no other: %d\n", in_handler != 3 && (pid_t)(long)rb == c[0]);
    if (write(go[1][1], "g", 1) != 1) return;
    pthread_join(a, &ra);
    printf("and takes the next child itself: %d\n", (pid_t)(long)ra == c[1]);
}

/* `sigsuspend` under a mask of its own: a signal it lets in whose default ends the program does, and one it blocks waits until it is
 * over, though the mask before let it in */
static int said_to;
static void say_heard(int sig) {
    (void)sig;
    if (write(said_to, "h", 1) != 1) _exit(1);
}

static void suspended(void) {
    int fds[2], st = 0;
    struct timespec pause = {0, 100000000};
    sigset_t term, none, usr1;
    sigemptyset(&term);
    sigaddset(&term, SIGTERM);
    sigemptyset(&none);
    sigemptyset(&usr1);
    sigaddset(&usr1, SIGUSR1);
    pid_t c = fork();
    if (c == 0) {
        sigprocmask(SIG_BLOCK, &term, NULL);
        sigsuspend(&none);
        _exit(0);
    }
    nanosleep(&pause, NULL);
    kill(c, SIGTERM);
    printf("a default signal let in by sigsuspend ends the program: %d\n", waitpid(c, &st, 0) == c && killed_by(st, SIGTERM));
    if (pipe(fds)) return;
    c = fork();
    if (c == 0) {
        said_to = fds[1];
        handle(SIGUSR1, say_heard);
        sigprocmask(SIG_BLOCK, &usr1, NULL);
        if (write(fds[1], "r", 1) != 1) _exit(1);
        sigsuspend(&term); /* (lets SIGUSR1 in and keeps SIGTERM out; the mask put back lets SIGTERM end the program) */
        for (;;) pause.tv_sec = 0, nanosleep(&pause, NULL);
    }
    char b = 0;
    if (read(fds[0], &b, 1) != 1) return;
    nanosleep(&pause, NULL);
    kill(c, SIGTERM);
    nanosleep(&pause, NULL);
    int alive = waitpid(c, &st, WNOHANG) == 0;
    kill(c, SIGUSR1);
    int ended = waitpid(c, &st, 0) == c && killed_by(st, SIGTERM);
    close(fds[1]);
    b = 0;
    printf("one blocked by sigsuspend waits until it is over: %d\n", alive && ended && read(fds[0], &b, 1) == 1 && b == 'h');
}

/* a process whose parent ends is given another, which `getppid` says */
static void orphan(void) {
    int fds[2], st = 0;
    if (pipe(fds)) return;
    pid_t c = fork();
    if (c == 0) {
        pid_t me = getpid();
        if (fork() == 0) {
            while (getppid() == me) sched_yield();
            char ok = getppid() != me;
            _exit(write(fds[1], &ok, 1) == 1 ? 0 : 1);
        }
        _exit(0);
    }
    char ok = 0;
    int done = waitpid(c, &st, 0) == c && read(fds[0], &ok, 1) == 1;
    printf("an orphan is adopted: %d\n", done && ok);
    printf("and is not its grandparent's to wait for: %d\n", waitpid(-1, &st, 0) == -1 && errno == ECHILD);
}

/* a signal every thread blocks stays pending, whoever sent it and whatever its default */
static void blocked(void) {
    sigset_t block, pend;
    sigemptyset(&block);
    sigaddset(&block, SIGTERM);
    pthread_sigmask(SIG_BLOCK, &block, NULL);
    pid_t me = getpid();
    pid_t c = fork();
    if (c == 0) _exit(kill(me, SIGTERM) == 0 ? 0 : 1);
    int st = 0, sig = 0;
    int ok = waitpid(c, &st, 0) == c && WIFEXITED(st) && WEXITSTATUS(st) == 0;
    ok = ok && sigpending(&pend) == 0 && sigismember(&pend, SIGTERM);
    printf("a blocked SIGTERM from another process stays pending: %d\n", ok);
    printf("and sigwait takes it: %d\n", sigwait(&block, &sig) == 0 && sig == SIGTERM);
}

/* a default signal ends a program that never made a thread or handler */
static void defaults(void) {
    pid_t a = sleeper();
    int st = 0;
    kill(a, SIGSTOP);
    int ok = waitpid(a, &st, WUNTRACED) == a && WIFSTOPPED(st) && WSTOPSIG(st) == SIGSTOP;
    ok = ok && kill(a, SIGCONT) == 0 && waitpid(a, &st, WCONTINUED) == a && WIFCONTINUED(st);
    printf("a stop and a going on are reported: %d\n", ok);
    kill(a, SIGHUP);
    printf("a default signal ends a program that does nothing about it: %d\n", waitpid(a, &st, 0) == a && killed_by(st, SIGHUP));
}

int
#ifdef STANDALONE
main(int argc, char **argv)
#else
groups_test(int argc, char **argv)
#endif
{
    void (*const cases[])(void) = {group, session, own_group, two_waiters, orphan, blocked, defaults, in_a_handler, suspended};
    /* (`two`: the two waiters alone) */
    unsigned first = argc > 1 && strcmp(argv[argc - 1], "two") == 0 ? 3 : 0, last = first ? 4 : sizeof cases / sizeof *cases;
    for (unsigned i = first; i < last; i++) {
        fflush(stdout);
        pid_t p = fork();
        if (p == 0) {
            alarm(30); /* (a case that hangs ends, and says so) */
            cases[i]();
            fflush(stdout);
            _exit(0);
        }
        int st = 0;
        if (waitpid(p, &st, 0) != p || !WIFEXITED(st) || WEXITSTATUS(st)) printf("case %u did not end: %d\n", i, st);
    }
    return 0;
}
