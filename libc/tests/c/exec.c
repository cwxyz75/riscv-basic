/* SGN9: `exec` keeps the process: its PID, parent and group, its children, its mask and ignored signals, what is pending, its file-creation mask
 * and its record locks. Run as `ctest exec <case>` (the suite) and, with -DSTANDALONE, on the host, where every case but `rust` runs and prints
 * what `exec.expected` holds. Each line begins with its case. */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE /* (`struct ucred` on Linux) */
#endif
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>
#ifndef STANDALONE
long syscall(long, ...);
/* (the next `exec` of the process sets `*entered` and waits for `*go` before it starts the program) */
void __os_exec_hold(int *entered, const int *go);
#endif

extern char **environ;

static const char *self;

static void say(const char *line, int ok) {
    printf("%s: %d\n", line, ok);
    fflush(stdout);
}

static volatile sig_atomic_t heard;
static void on_signal(int s) { (void)s; heard++; }

static void handle(int sig, void (*f)(int)) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = f;
    sigemptyset(&sa.sa_mask);
    sigaction(sig, &sa, NULL);
}

static void (*disposition(int sig))(int) {
    struct sigaction sa;
    sigaction(sig, NULL, &sa);
    return sa.sa_handler;
}

static sigset_t only(int sig) {
    sigset_t s;
    sigemptyset(&s);
    sigaddset(&s, sig);
    return s;
}

/* `exec` of this program as `ctest exec <mode> <numbers>`; returns only if it failed */
static void again(const char *mode, int n, const int *nums) {
    char text[6][24], *av[10];
    int a = 0;
    av[a++] = (char *)self;
    av[a++] = "exec";
    av[a++] = (char *)mode;
    for (int i = 0; i < n && i < 6; i++) {
        snprintf(text[i], sizeof text[i], "%d", nums[i]);
        av[a++] = text[i];
    }
    av[a] = NULL;
    fflush(stdout);
    execv(self, av);
}

/* the status of child `p`, ended with a code (-1: anything else) */
static int code_of(pid_t p) {
    int st = 0;
    if (waitpid(p, &st, 0) != p || !WIFEXITED(st)) return -1;
    return WEXITSTATUS(st);
}

static void keeps(void) {
    pid_t c = fork();
    if (c == 0) {
        int fd[2];
        if (setpgid(0, 0) || pipe(fd)) _exit(1);
        umask(027);
        pid_t gc = fork();
        if (gc == 0) {
            char b;
            close(fd[1]);
            _exit(read(fd[0], &b, 1) == 0 ? 9 : 1);
        }
        close(fd[0]);
        int nums[] = {getpid(), getppid(), getpgrp(), gc, fd[1]};
        again("report", 5, nums);
        _exit(127);
    }
    int code = code_of(c);
    say("keeps: the parent sees one end, the new program's", code == 7 && waitpid(-1, NULL, WNOHANG) == -1 && errno == ECHILD);
}

static int report(int argc, char **argv) {
    if (argc < 8) return 2;
    say("keeps: the same pid, parent and group", getpid() == atoi(argv[3]) && getppid() == atoi(argv[4]) && getpgrp() == atoi(argv[5]));
    say("keeps: the file-creation mask", umask(022) == 027);
    close(atoi(argv[7])); /* (the child from before ends) */
    say("keeps: a child from before is still waited for", code_of(atoi(argv[6])) == 9);
    return 7;
}

static char big[100001];

static void failed(void) {
    pid_t c = fork();
    if (c == 0) {
        sigset_t usr1 = only(SIGUSR1);
        handle(SIGUSR1, on_signal);
        int fd = open("exec.f", O_RDWR | O_CREAT, 0600);
        fcntl(fd, F_SETFD, FD_CLOEXEC);
        pid_t me = getpid();
        char *none[] = {"nothing", NULL};
        int ok = execv("/no/such/program", none) == -1 && errno == ENOENT;
        ok = ok && execv("/bin/nosuch", none) == -1 && errno == ENOENT;
        /* (6.4 MB in strings each under the limit of one: too much here, and on Linux under any stack limit: its bound is a quarter of RLIMIT_STACK
         * and never over 6 MB; 3 MB was within it on a CI host with a larger stack limit) */
        memset(big, 'x', sizeof big - 1);
        static char *huge[66];
        for (int i = 0; i < 64; i++) huge[i] = big;
        ok = ok && execv(self, huge) == -1 && errno == E2BIG;
        say("failed: ENOENT and E2BIG", ok);
        kill(me, SIGUSR1);
        say("failed: the pid, the handler and the descriptor are as before", getpid() == me && heard == 1 && (fcntl(fd, F_GETFD) & FD_CLOEXEC));
        sigprocmask(SIG_BLOCK, &usr1, NULL);
        pid_t k = fork();
        if (k == 0) _exit(kill(me, SIGUSR1) ? 1 : 0);
        int got = 0;
        say("failed: a signal from another still arrives", code_of(k) == 0 && sigwait(&usr1, &got) == 0 && got == SIGUSR1);
        unlink("exec.f");
        _exit(0);
    }
    say("failed: the program ran on to its own end", code_of(c) == 0);
}

static void vforked(void) {
    handle(SIGUSR1, on_signal);
    pid_t me = getpid();
    pid_t v = vfork();
    if (v == 0) {
        char *av[] = {(char *)self, "exec", "exit", "5", NULL};
        execv(self, av);
        _exit(127);
    }
    int code = code_of(v);
    heard = 0;
    kill(me, SIGUSR1);
    say("vfork: the program started is a child", code == 5 && v != me);
    say("vfork: the parent runs on under its own pid", getpid() == me && heard == 1);
    handle(SIGUSR1, SIG_DFL);
}

/* The parent signals while the child is somewhere in its `exec`: blocked, the signal is the new program's to take. */
static void signalled(void) {
    int good = 0;
    for (int i = 0; i < 8; i++) {
        int ready[2];
        if (pipe(ready)) return;
        pid_t c = fork();
        if (c == 0) {
            sigset_t usr1 = only(SIGUSR1);
            sigprocmask(SIG_BLOCK, &usr1, NULL);
            handle(SIGUSR2, SIG_IGN);
            handle(SIGHUP, on_signal);
            if (i & 1) raise(SIGUSR1); /* (one already pending, on the odd rounds) */
            if (write(ready[1], "r", 1) != 1) _exit(1);
            again("sig", 0, NULL);
            _exit(127);
        }
        char b;
        if (read(ready[0], &b, 1) != 1) return;
        kill(c, SIGUSR2);
        if (!(i & 1)) kill(c, SIGUSR1);
        good += code_of(c) == 0;
        close(ready[0]);
        close(ready[1]);
    }
    say("signal: the mask and the ignored signals are kept, caught ones are not, and what was pending or sent arrives", good == 8);
}

static int sig_stage(void) {
    sigset_t usr1 = only(SIGUSR1), now, pending;
    int got = 0;
    sigprocmask(SIG_BLOCK, NULL, &now);
    if (!sigismember(&now, SIGUSR1)) return 3;
    if (disposition(SIGUSR2) != SIG_IGN) return 4;
    if (disposition(SIGHUP) != SIG_DFL) return 5;
    alarm(20); /* (a signal that was lost ends the wait, and the program) */
    if (sigwait(&usr1, &got) || got != SIGUSR1) return 6;
    alarm(0);
    sigpending(&pending);
    return sigismember(&pending, SIGUSR1) ? 7 : 0;
}

static int lock(int fd, int cmd, struct flock *l) {
    memset(l, 0, sizeof *l);
    l->l_type = F_WRLCK;
    l->l_whence = SEEK_SET;
    return fcntl(fd, cmd, l);
}

static void locks(void) {
    int ready[2], go[2];
    if (pipe(ready) || pipe(go)) return;
    pid_t c = fork();
    if (c == 0) {
        struct flock l;
        close(ready[0]);
        close(go[1]);
        int a = open("exec.a", O_RDWR | O_CREAT, 0600), b = open("exec.b", O_RDWR | O_CREAT, 0600);
        fcntl(b, F_SETFD, FD_CLOEXEC);
        if (lock(a, F_SETLK, &l) || lock(b, F_SETLK, &l)) _exit(1);
        int nums[] = {ready[1], go[0]};
        again("holds", 2, nums);
        _exit(127);
    }
    close(ready[1]);
    close(go[0]);
    char x;
    if (read(ready[0], &x, 1) != 1) return;
    int a = open("exec.a", O_RDWR), b = open("exec.b", O_RDWR);
    struct flock l;
    say("locks: the lock of a descriptor that crossed is still the process's", lock(a, F_GETLK, &l) == 0 && l.l_type == F_WRLCK && l.l_pid == c);
    say("locks: that of a close-on-exec one is released", lock(b, F_GETLK, &l) == 0 && l.l_type == F_UNLCK);
    close(go[1]);
    say("locks: and it goes with the process", code_of(c) == 0 && lock(a, F_GETLK, &l) == 0 && l.l_type == F_UNLCK);
    close(ready[0]);
    unlink("exec.a");
    unlink("exec.b");
}

static int holds(int argc, char **argv) {
    char b;
    if (argc < 5 || write(atoi(argv[3]), "r", 1) != 1) return 1;
    if (read(atoi(argv[4]), &b, 1) != 0) return 1;
    if (argc > 5) { /* (and then execs again) */
        int nums[] = {1, getpid(), 1};
        again("hop", 3, nums);
        return 127;
    }
    return 0;
}

/* Two forked children that exec, the first of them again after the second has: each has what the program they came from had. */
static void twice(void) {
    int ready[2], go[2];
    if (pipe(ready) || pipe(go)) return;
    pid_t a = fork();
    if (a == 0) {
        close(ready[0]);
        close(go[1]);
        int nums[] = {ready[1], go[0], 1};
        again("holds", 3, nums);
        _exit(127);
    }
    close(ready[1]);
    close(go[0]);
    char x;
    if (read(ready[0], &x, 1) != 1) return;
    pid_t b = fork();
    if (b == 0) {
        close(go[1]);
        int nums[] = {1, getpid(), 1};
        again("hop", 3, nums);
        _exit(127);
    }
    int second = code_of(b);
    close(go[1]);
    say("twice: two forked children exec, and the first again", second == 0 && code_of(a) == 0);
    close(ready[0]);
}

static void *exec_six(void *arg) {
    int nums[] = {6};
    (void)arg;
    again("exit", 1, nums);
    _exit(127); /* (an `exec` that fails takes the process with it) */
}

/* Both threads of the pair exist before either execs: Linux refuses a `pthread_create` (EAGAIN) while a thread of the process is in `execve`. */
static pthread_barrier_t both;

static void *exec_six_together(void *arg) {
    pthread_barrier_wait(&both);
    return exec_six(arg);
}

static void *start_and_wait(void *arg) {
    char *av[] = {(char *)self, "exec", "exit", "0", NULL};
    (void)arg;
    for (int i = 0; i < 3; i++) { /* (the other thread's `exec` ends this one, wherever it has got to) */
        pid_t k;
        if (posix_spawn(&k, self, NULL, NULL, av, environ) == 0) waitpid(k, NULL, 0);
    }
    pause();
    return NULL;
}

static void threads(void) {
    int good = 0;
    for (int i = 0; i < 4; i++) {
        pid_t c = fork();
        if (c == 0) {
            pthread_t t[2];
            if (pthread_barrier_init(&both, NULL, 2)) _exit(1);
            if (pthread_create(&t[0], NULL, exec_six_together, NULL) || pthread_create(&t[1], NULL, exec_six_together, NULL)) _exit(1);
            pthread_join(t[0], NULL);
            _exit(2);
        }
        good += code_of(c) == 6;
    }
    say("threads: two that exec at once make one program", good == 4);
    good = 0;
    for (int i = 0; i < 4; i++) {
        pid_t c = fork();
        if (c == 0) {
            pthread_t t[2];
            if (pthread_create(&t[0], NULL, start_and_wait, NULL) || pthread_create(&t[1], NULL, exec_six, NULL)) _exit(1);
            pthread_join(t[1], NULL);
            _exit(2);
        }
        good += code_of(c) == 6;
    }
    say("threads: one that execs while another starts and waits for programs", good == 4);
}

/* A listening socket crosses: whoever connects afterwards still learns the PID that listens. */
static void listens(void) {
    int ready[2];
    struct sockaddr_un a;
    memset(&a, 0, sizeof a);
    a.sun_family = AF_UNIX;
    strcpy(a.sun_path, "exec.sock");
    unlink(a.sun_path);
    if (pipe(ready)) return;
    pid_t c = fork();
    if (c == 0) {
        int l = socket(AF_UNIX, SOCK_STREAM, 0);
        if (bind(l, (struct sockaddr *)&a, sizeof a) || listen(l, 1)) _exit(1);
        int nums[] = {ready[1], l};
        again("accepts", 2, nums);
        _exit(127);
    }
    close(ready[1]);
    char x;
    int s = socket(AF_UNIX, SOCK_STREAM, 0);
    int ok = read(ready[0], &x, 1) == 1 && connect(s, (struct sockaddr *)&a, sizeof a) == 0;
#ifdef SO_PEERCRED
    struct ucred u;
    socklen_t n = sizeof u;
    ok = ok && getsockopt(s, SOL_SOCKET, SO_PEERCRED, &u, &n) == 0 && u.pid == c;
#endif
    say("listener: its peers learn the same pid after two execs", ok && code_of(c) == 0);
    close(s);
    close(ready[0]);
    unlink(a.sun_path);
}

static int accepts(int argc, char **argv) {
    if (argc < 5) return 1;
    if (argc == 5) { /* (and execs once more first: two in a row) */
        int nums[] = {atoi(argv[3]), atoi(argv[4]), 1};
        again("accepts", 3, nums);
        return 127;
    }
    if (write(atoi(argv[3]), "r", 1) != 1) return 1;
    return accept(atoi(argv[4]), NULL, NULL) >= 0 ? 0 : 1;
}

/* Every kind of child there is, over an `exec`: the new program waits for each as the old one would have. */
static void children(void) {
    pid_t c = fork();
    if (c == 0) {
        int go[2];
        siginfo_t si;
        if (pipe(go)) _exit(1);
        pid_t k[5];
        for (int i = 0; i < 4; i++) {
            k[i] = fork();
            if (k[i] == 0) {
                char b;
                close(go[1]);
                if (i == 1) _exit(3);
                if (i >= 2) raise(SIGSTOP);
                _exit(read(go[0], &b, 1) == 0 ? 5 : 1);
            }
        }
        k[4] = vfork();
        if (k[4] == 0) _exit(4);
        /* (the ended one is known to have ended and the stopped ones to have stopped; the last one's stop is taken) */
        if (waitid(P_PID, k[1], &si, WEXITED | WNOWAIT) || waitid(P_PID, k[2], &si, WSTOPPED | WNOWAIT)) _exit(1);
        int st = 0;
        if (waitpid(k[3], &st, WUNTRACED) != k[3] || !WIFSTOPPED(st)) _exit(1);
        close(go[0]);
        /* (and four that end while the `exec` is under way, or about it) */
        for (int i = 0; i < 4; i++) {
            if (fork() == 0) {
                usleep(i * 20000);
                _exit(6);
            }
        }
        int nums[] = {k[0], k[1], k[2], k[3], k[4], go[1]};
        again("kids", 6, nums);
        _exit(127);
    }
    say("children: the new program ran to its own end", code_of(c) == 0);
}

static int kids(int argc, char **argv) {
    if (argc < 9) return 1;
    pid_t k[5];
    for (int i = 0; i < 5; i++) k[i] = atoi(argv[3 + i]);
    int go = atoi(argv[8]), st = 0;
    say("children: an ended one and a vfork one that ended are waited for", code_of(k[1]) == 3 && code_of(k[4]) == 4);
    say("children: a stop not yet waited for is reported", waitpid(k[2], &st, WUNTRACED) == k[2] && WIFSTOPPED(st));
    say("children: one that was waited for is not reported again", waitpid(k[3], &st, WUNTRACED | WNOHANG) == 0);
    int ok = kill(k[2], SIGCONT) == 0 && kill(k[3], SIGCONT) == 0;
    close(go);
    /* (by group, which looks through all that have ended) */
    int running = 0, late = 0;
    for (int i = 0; i < 16; i++) {
        pid_t p = waitpid(0, &st, 0);
        if (p < 0) break;
        if (WIFEXITED(st) && WEXITSTATUS(st) == 5 && (p == k[0] || p == k[2] || p == k[3])) running++;
        if (WIFEXITED(st) && WEXITSTATUS(st) == 6) late++;
    }
    say("children: the running ones and those that ended meanwhile are waited for, each once", ok && running == 3 && late == 4);
    say("children: and there are no others", waitpid(-1, &st, 0) == -1 && errno == ECHILD);
    return 0;
}

static void reap_any(int s) {
    (void)s;
    int e = errno;
    while (waitpid(-1, NULL, WNOHANG) > 0) heard++;
    errno = e;
}

/* A plain check (no race is forced): a handler that reaps while programs are started, and an `exec` after. */
static void handlers(void) {
    pid_t c = fork();
    if (c == 0) {
        char *av[] = {(char *)self, "exec", "exit", "0", NULL};
        handle(SIGCHLD, reap_any);
        for (int i = 0; i < 2; i++) {
            pid_t k;
            if (posix_spawn(&k, self, NULL, NULL, av, environ)) _exit(1);
        }
        int nums[] = {6};
        again("exit", 1, nums);
        _exit(2);
    }
    say("handlers: programs are reaped by a handler while others start, and the exec after goes on", code_of(c) == 6);
}

static void alarms(void) {
    pid_t c = fork();
    if (c == 0) {
        sigset_t alrm = only(SIGALRM);
        char *none[] = {"nothing", NULL};
        sigprocmask(SIG_BLOCK, &alrm, NULL);
        alarm(30);
        execv("/bin/nosuch", none);
        int kept = alarm(1) > 0;
        again("alarmed", 1, &kept);
        _exit(127);
    }
    say("alarm: kept by a failed exec, and the new program's, once", code_of(c) == 0);
}

static int alarmed(int argc, char **argv) {
    sigset_t alrm = only(SIGALRM), pending;
    int got = 0;
    if (argc < 4 || atoi(argv[3]) != 1) return 1;
    if (sigwait(&alrm, &got) || got != SIGALRM) return 2;
    sigpending(&pending);
    return alarm(0) == 0 && !sigismember(&pending, SIGALRM) ? 0 : 3;
}

#ifndef STANDALONE
/* (the suite alone: a pidfd names the PID, whichever process has it) */
static void pidfds(void) {
    int ready[2], go[2];
    if (pipe(ready) || pipe(go)) return;
    pid_t c = fork();
    if (c == 0) {
        close(ready[0]);
        close(go[1]);
        int nums[] = {ready[1], go[0]};
        again("holds", 2, nums);
        _exit(127);
    }
    close(ready[1]);
    close(go[0]);
    struct pollfd p = {(int)syscall(434, c, 0), POLLIN, 0};
    char x;
    if (p.fd < 0 || read(ready[0], &x, 1) != 1) return;
    int running = poll(&p, 1, 200) == 0;
    /* (the descriptor goes on to a program, with the handle it has now) */
    pid_t k = fork();
    if (k == 0) {
        fcntl(p.fd, F_SETFD, 0);
        int nums[] = {0};
        again("exit", 1, nums);
        _exit(1);
    }
    running = running && code_of(k) == 0;
    int sent = syscall(424, p.fd, SIGTERM, NULL, 0) == 0;
    int st = 0;
    int ended = waitpid(c, &st, 0) == c && WIFSIGNALED(st) && WTERMSIG(st) == SIGTERM;
    say("pidfd: it follows the pid over an exec", running && sent && ended && poll(&p, 1, -1) == 1);
    close(p.fd);
    close(go[1]);
    close(ready[0]);
}
#endif

static void chain(void) {
    pid_t c = fork();
    if (c == 0) {
        int nums[] = {100, getpid()};
        again("hop", 2, nums);
        _exit(127);
    }
    say("chain: the parent waits once", code_of(c) == 0 && waitpid(-1, NULL, WNOHANG) == -1);
}

static int hop(int argc, char **argv) {
    if (argc < 5) return 1;
    int n = atoi(argv[3]), pid = atoi(argv[4]);
    if (n > 0) {
        int nums[] = {n - 1, pid, argc > 5};
        again("hop", argc > 5 ? 3 : 2, nums);
        return 127;
    }
    if (argc > 5) return getpid() == pid ? 0 : 1; /* (quiet) */
    say("chain: 100 execs, one pid", getpid() == pid);
    return 0;
}

/* (the suite alone: a Rust program in this one's place, which says its arguments, copies its input and ends with their count) */
static void rust(void) {
    pid_t c = fork();
    if (c == 0) {
        int fd[2];
        if (pipe(fd)) _exit(1);
        dup2(fd[0], 0);
        close(fd[0]);
        close(fd[1]);
        char *av[] = {"hello", "from-c", NULL};
        execv("/bin/hello", av);
        _exit(127);
    }
    say("rust: a Rust program takes the C program's place", code_of(c) == 2);
}
/* A child that ends while its parent is in an `exec` that fails is reported once: to a thread asleep in `waitpid`, which is woken, and as one
 * `SIGCHLD`. On the OS the `exec` is held until the child has ended; a Linux host's end comes about then. */
static int hold_entered, hold_go, given;
static pid_t ending_child;

static void *waits_for_it(void *arg) {
    (void)arg;
    int st = 0;
    pid_t p = waitpid(ending_child, &st, 0);
    __atomic_store_n(&given, p == ending_child && WIFEXITED(st) && WEXITSTATUS(st) == 3 ? 1 : 2, __ATOMIC_SEQ_CST);
    return NULL;
}

static void *fails_to_exec(void *arg) {
    char *none[] = {"nothing", NULL};
    execv("/bin/nosuch", none);
    *(int *)arg = errno == ENOENT;
    return NULL;
}

/* up to 5 s for `*what` to be set */
static int came(int *what) {
    for (int i = 0; i < 500 && !__atomic_load_n(what, __ATOMIC_SEQ_CST); i++) usleep(10000);
    return __atomic_load_n(what, __ATOMIC_SEQ_CST) != 0;
}

/* a child that ends when `end[0]` is closed; `end[1]` then reads the end of file. Both close-on-exec: the `exec` under way holds no copy */
static pid_t child_to_end(int *end) {
    int go[2], gone[2];
    if (pipe(go) || pipe(gone) || fcntl(go[1], F_SETFD, FD_CLOEXEC) || fcntl(gone[0], F_SETFD, FD_CLOEXEC)) _exit(9);
    pid_t k = fork();
    if (k == 0) {
        char b;
        close(go[1]);
        close(gone[0]);
        _exit(read(go[0], &b, 1) == 0 ? 3 : 1);
    }
    close(go[0]);
    close(gone[1]);
    end[0] = go[1];
    end[1] = gone[0];
    return k;
}

/* an `exec` in a thread of its own, during which the child ends: 1 if the `exec` failed as it should */
static int exec_while_it_ends(const int *end) {
    char b;
    pthread_t e;
    int failed = 0;
    hold_entered = hold_go = 0;
#ifndef STANDALONE
    __os_exec_hold(&hold_entered, &hold_go);
#endif
    if (pthread_create(&e, NULL, fails_to_exec, &failed)) _exit(9);
#ifndef STANDALONE
    if (!came(&hold_entered)) _exit(9);
#endif
    close(end[0]);
    if (read(end[1], &b, 1) != 0) _exit(9); /* (it has ended, the `exec` still held) */
    close(end[1]);
    usleep(100000);
    __atomic_store_n(&hold_go, 1, __ATOMIC_SEQ_CST);
    pthread_join(e, NULL);
    return failed && hold_entered != 2; /* (2: the hold lapsed, and the window was not held) */
}

static void ending(void) {
    pid_t c = fork();
    if (c == 0) {
        int end[2], st;
        pthread_t w;
        /* (no handler: nothing but the sleep itself wakes the thread) */
        ending_child = child_to_end(end);
        if (pthread_create(&w, NULL, waits_for_it, NULL)) _exit(9);
        usleep(100000);
        int failed = exec_while_it_ends(end);
        say("ending: a thread asleep in waitpid is given the child of a failed exec", failed && came(&given) && given == 1);
        if (!given) _exit(1); /* (not joined: it sleeps for ever) */
        pthread_join(w, NULL);
        say("ending: and there is nothing more to wait for", waitpid(-1, &st, WNOHANG) == -1 && errno == ECHILD);

        heard = 0;
        handle(SIGCHLD, on_signal);
        ending_child = child_to_end(end);
        failed = exec_while_it_ends(end);
        for (int i = 0; i < 500 && !heard; i++) usleep(10000);
        usleep(100000);
        say("ending: SIGCHLD comes once", failed && heard == 1);
        say("ending: and waitpid gives the child once", code_of(ending_child) == 3 && waitpid(-1, &st, WNOHANG) == -1 && errno == ECHILD);
        _exit(0);
    }
    say("ending: the parent ran to its end", code_of(c) == 0);
}

/* (the suite alone: a shell's job itself execs. The program in its place speaks late, so a shell that took the old one's end for the job's
 * runs its next command first) */
static int late(void) {
    usleep(300000);
    printf("job: the new program ran to its end\n");
    return 0;
}

int
#ifdef STANDALONE
main(int argc, char **argv)
#else
exec_test(int argc, char **argv)
#endif
{
#ifdef STANDALONE
    self = argv[0];
    if (argc > 1 && strcmp(argv[1], "exec")) return 99;
#else
    self = "/bin/ctest";
#endif
    const char *mode = argc > 2 ? argv[2] : "all";
    if (!strcmp(mode, "report")) return report(argc, argv);
    if (!strcmp(mode, "exit")) return argc > 3 ? atoi(argv[3]) : 1;
    if (!strcmp(mode, "sig")) return sig_stage();
    if (!strcmp(mode, "holds")) return holds(argc, argv);
    if (!strcmp(mode, "hop")) return hop(argc, argv);
    if (!strcmp(mode, "late")) return late();
    if (!strcmp(mode, "alarmed")) return alarmed(argc, argv);
    if (!strcmp(mode, "accepts")) return accepts(argc, argv);
    if (!strcmp(mode, "kids")) return kids(argc, argv);
    if (!strcmp(mode, "job")) {
        again("job2", 0, NULL);
        return 1;
    }
    if (!strcmp(mode, "job2")) {
        again("late", 0, NULL);
        return 1;
    }
    alarm(120);
    static const struct {
        const char *name;
        void (*run)(void);
    } cases[] = {{"keeps", keeps}, {"failed", failed}, {"vfork", vforked}, {"signal", signalled}, {"locks", locks}, {"chain", chain},
                 {"twice", twice}, {"threads", threads}, {"alarm", alarms}, {"handlers", handlers}, {"listener", listens},
                 {"children", children}, {"ending", ending}};
    for (unsigned i = 0; i < sizeof cases / sizeof *cases; i++)
        if (!strcmp(mode, "all") || !strcmp(mode, cases[i].name)) cases[i].run();
    if (!strcmp(mode, "rust")) rust();
    if (!strcmp(mode, "ending-bare")) ending(); /* (the suite runs it with no process server) */
#ifndef STANDALONE
    if (!strcmp(mode, "pidfd")) pidfds();
#endif
    return 0;
}
