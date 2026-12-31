/* Signals (S11): the subset the C library delivers. The same program is built and run on the host (as `signals_host`, below) and its
 * output must equal what the OS prints: the host is the oracle for the semantics, the OS for delivery between processes.
 * Signals are delivered where a program waits or calls the library (not asynchronously into a running loop). */
#include <errno.h>
#include <poll.h>
#include <signal.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/ioctl.h>
#include <termios.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;

static volatile sig_atomic_t got;
static volatile sig_atomic_t order[8];
static volatile int norder;

static void note_int(int s) {
    (void)s;
}

static void on_sig(int s) {
    got = s;
    if (norder < 8) order[norder++] = s;
}
static void on_info(int s, siginfo_t *info, void *ctx) {
    (void)ctx;
    got = info->si_signo == s ? s : -1;
}
static void on_term_exit7(int s) {
    (void)s;
    _exit(7);
}

static int self_tests(void) {
    struct sigaction sa, old;
    sigset_t set, pend;

    /* signal() and raise(): the handler runs, and the previous disposition is returned */
    void (*prev)(int) = signal(SIGUSR1, on_sig);
    printf("signal returned SIG_DFL: %d\n", prev == SIG_DFL);
    raise(SIGUSR1);
    printf("raise ran the handler: %d\n", got == SIGUSR1);

    /* sigaction: the old action comes back; SIG_IGN drops the signal */
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = SIG_IGN;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGUSR2, &sa, &old);
    printf("old SIGUSR2 action was default: %d\n", old.sa_handler == SIG_DFL);
    got = 0;
    raise(SIGUSR2);
    printf("an ignored signal does nothing: %d\n", got == 0);
    sigaction(SIGUSR2, NULL, &old);
    printf("sigaction reads the action: %d\n", old.sa_handler == SIG_IGN);

    /* a blocked signal stays pending until it is unblocked, then runs once even if raised twice */
    sa.sa_handler = on_sig;
    sigaction(SIGUSR2, &sa, NULL);
    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    sigaddset(&set, SIGUSR2);
    got = 0;
    norder = 0;
    sigprocmask(SIG_BLOCK, &set, NULL);
    raise(SIGUSR1);
    raise(SIGUSR1);
    raise(SIGUSR2);
    printf("blocked: handler has not run: %d\n", got == 0);
    sigpending(&pend);
    printf("pending: USR1 %d USR2 %d ALRM %d\n", sigismember(&pend, SIGUSR1), sigismember(&pend, SIGUSR2),
           sigismember(&pend, SIGALRM));
    sigprocmask(SIG_UNBLOCK, &set, NULL);
    printf("unblocked: ran %d handlers, one for each signal: %d\n", norder,
           (order[0] == SIGUSR1 && order[1] == SIGUSR2) || (order[0] == SIGUSR2 && order[1] == SIGUSR1));
    sigpending(&pend);
    printf("nothing pending now: %d\n", !sigismember(&pend, SIGUSR1) && !sigismember(&pend, SIGUSR2));

    /* sigprocmask returns the previous mask */
    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    sigprocmask(SIG_SETMASK, &set, NULL);
    sigset_t was;
    sigprocmask(SIG_SETMASK, NULL, &was);
    printf("mask set and read: %d %d\n", sigismember(&was, SIGUSR1), sigismember(&was, SIGUSR2));
    sigemptyset(&set);
    sigprocmask(SIG_SETMASK, &set, NULL);

    /* alarm interrupts sleep: the handler runs and sleep reports the time left (the time left is 9 when sleep starts right after alarm; a stall between the two calls makes it 10, which the host libc does too, so 1 to 10 is correct) */
    signal(SIGALRM, on_sig);
    got = 0;
    alarm(1);
    unsigned left = sleep(10);
    if (left < 1 || left > 10) printf("DEBUG sleep left %u, handler %d\n", left, got == SIGALRM);
    printf("alarm interrupted sleep: handler %d, time left %s\n", got == SIGALRM, left >= 1 && left <= 10 ? "about 9" : "wrong");
    printf("alarm(0) with nothing set returns %u\n", alarm(0));

    /* pause() returns -1 with EINTR once a handler has run */
    got = 0;
    alarm(1);
    int r = pause();
    printf("pause: %d errno EINTR %d handler %d\n", r, errno == EINTR, got == SIGALRM);

    /* poll() is interrupted too */
    got = 0;
    alarm(1);
    r = poll(NULL, 0, 5000);
    printf("poll: %d errno EINTR %d handler %d\n", r, errno == EINTR, got == SIGALRM);

    /* sigsuspend: swap the mask, wait, restore */
    sigemptyset(&set);
    sigaddset(&set, SIGALRM);
    sigprocmask(SIG_BLOCK, &set, NULL);
    sigemptyset(&pend);
    got = 0;
    alarm(1);
    r = sigsuspend(&pend);
    printf("sigsuspend: %d errno EINTR %d handler %d\n", r, errno == EINTR, got == SIGALRM);
    sigprocmask(SIG_SETMASK, &pend, NULL);

    /* a vfork child's changes to dispositions and the mask are its own */
    signal(SIGUSR1, on_sig);
    sigemptyset(&set);
    sigprocmask(SIG_SETMASK, &set, NULL);
    pid_t vp = vfork();
    if (vp == 0) {
        signal(SIGUSR1, SIG_IGN);
        sigemptyset(&pend);
        sigaddset(&pend, SIGUSR2);
        sigprocmask(SIG_BLOCK, &pend, NULL);
        _exit(0);
    }
    waitpid(vp, NULL, 0);
    sigaction(SIGUSR1, NULL, &old);
    sigprocmask(SIG_SETMASK, NULL, &was);
    printf("vfork child's signal changes stay in the child: %d\n", old.sa_handler == on_sig && !sigismember(&was, SIGUSR2));

    /* SA_SIGINFO: the handler gets the signal number in a siginfo_t */
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_info;
    sa.sa_flags = SA_SIGINFO;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGUSR1, &sa, NULL);
    got = 0;
    raise(SIGUSR1);
    printf("SA_SIGINFO handler saw si_signo: %d\n", got == SIGUSR1);
    signal(SIGUSR1, SIG_DFL);

    /* the signals whose default action is to do nothing */
    got = 0;
    raise(SIGURG);
    raise(SIGCONT);
    raise(SIGWINCH);
    raise(SIGCHLD);
    printf("URG, CONT, WINCH and CHLD are ignored by default: %d\n", got == 0);

    /* SIGPIPE: a write to a pipe nobody reads raises it; caught or ignored, the write fails with EPIPE */
    int pp[2];
    if (pipe(pp) == 0) {
        close(pp[0]);
        signal(SIGPIPE, on_sig);
        got = 0;
        r = write(pp[1], "x", 1);
        printf("write to a closed pipe: %d errno EPIPE %d handler SIGPIPE %d\n", (int)r, errno == EPIPE, got == SIGPIPE);
        signal(SIGPIPE, SIG_IGN);
        got = 0;
        r = write(pp[1], "x", 1);
        printf("ignored SIGPIPE: %d errno EPIPE %d handler ran %d\n", (int)r, errno == EPIPE, got != 0);
        signal(SIGPIPE, SIG_DFL);
        close(pp[1]);
    }

    /* alarm returns what was left of the previous one */
    alarm(5);
    unsigned prev_left = alarm(0);
    printf("alarm returns the time left: %s\n", prev_left >= 1 && prev_left <= 5 ? "about 5" : "wrong");
    return 0;
}

static int child_tests(const char *self) {
    int status;
    pid_t pid;
    /* a child that handles SIGTERM by exiting 7 */
    char *argv1[] = {(char *)self, "signals", "child-handled", NULL};
    if (posix_spawn(&pid, self, NULL, NULL, argv1, environ) != 0) { printf("spawn failed\n"); return 1; }
    sleep(1);
    printf("kill 0 finds the child: %d\n", kill(pid, 0));
    kill(pid, SIGTERM);
    waitpid(pid, &status, 0);
    printf("handled SIGTERM: exited %d status %d\n", WIFEXITED(status), WIFEXITED(status) ? WEXITSTATUS(status) : -1);
    /* a child with the default action dies of it */
    char *argv2[] = {(char *)self, "signals", "child-default", NULL};
    if (posix_spawn(&pid, self, NULL, NULL, argv2, environ) != 0) { printf("spawn failed\n"); return 1; }
    sleep(1);
    kill(pid, SIGTERM);
    waitpid(pid, &status, 0);
    printf("default SIGTERM: signaled %d signal %d\n", WIFSIGNALED(status), WIFSIGNALED(status) ? WTERMSIG(status) : -1);
    /* the other default actions end a program as killed by the signal: abort, a write to a closed pipe */
    char *argv5[] = {(char *)self, "signals", "child-abort", NULL};
    if (posix_spawn(&pid, self, NULL, NULL, argv5, environ) != 0) { printf("spawn failed\n"); return 1; }
    waitpid(pid, &status, 0);
    printf("abort: signaled %d signal %d\n", WIFSIGNALED(status), WIFSIGNALED(status) ? WTERMSIG(status) : -1);
    char *argv6[] = {(char *)self, "signals", "child-pipe", NULL};
    if (posix_spawn(&pid, self, NULL, NULL, argv6, environ) != 0) { printf("spawn failed\n"); return 1; }
    waitpid(pid, &status, 0);
    printf("default SIGPIPE: signaled %d signal %d\n", WIFSIGNALED(status), WIFSIGNALED(status) ? WTERMSIG(status) : -1);
    /* an ignored signal does not end it; SIGKILL cannot be ignored */
    char *argv3[] = {(char *)self, "signals", "child-ignores", NULL};
    if (posix_spawn(&pid, self, NULL, NULL, argv3, environ) != 0) { printf("spawn failed\n"); return 1; }
    sleep(1);
    kill(pid, SIGTERM);
    sleep(1);
    printf("ignored SIGTERM: still there: %d\n", kill(pid, 0));
    kill(pid, SIGKILL);
    waitpid(pid, &status, 0);
    printf("SIGKILL: signaled %d signal %d\n", WIFSIGNALED(status), WIFSIGNALED(status) ? WTERMSIG(status) : -1);
    /* stop and continue: a child that stops itself, and one stopped from outside (and killed while it is stopped) */
    char *argv7[] = {(char *)self, "signals", "child-stops-itself", NULL};
    if (posix_spawn(&pid, self, NULL, NULL, argv7, environ) != 0) { printf("spawn failed\n"); return 1; }
    waitpid(pid, &status, WUNTRACED);
    printf("a child that stops itself: stopped %d by SIGSTOP %d\n", WIFSTOPPED(status), WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP);
    kill(pid, SIGCONT);
    waitpid(pid, &status, WCONTINUED);
    printf("SIGCONT: continued %d\n", WIFCONTINUED(status));
    waitpid(pid, &status, 0);
    printf("then it ends: exited %d status %d\n", WIFEXITED(status), WIFEXITED(status) ? WEXITSTATUS(status) : -1);
    char *argv8[] = {(char *)self, "signals", "child-default", NULL};
    if (posix_spawn(&pid, self, NULL, NULL, argv8, environ) != 0) { printf("spawn failed\n"); return 1; }
    sleep(1);
    kill(pid, SIGSTOP);
    waitpid(pid, &status, WUNTRACED);
    printf("SIGSTOP from outside: stopped %d by SIGSTOP %d\n", WIFSTOPPED(status), WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP);
    kill(pid, SIGKILL);
    waitpid(pid, &status, 0);
    printf("killed while stopped: signaled %d signal %d\n", WIFSIGNALED(status), WIFSIGNALED(status) ? WTERMSIG(status) : -1);
    /* a child's end is a SIGCHLD: it wakes pause() */
    got = 0;
    signal(SIGCHLD, on_sig);
    char *argv4[] = {(char *)self, "signals", "child-quick", NULL};
    if (posix_spawn(&pid, self, NULL, NULL, argv4, environ) != 0) { printf("spawn failed\n"); return 1; }
    int pr = pause();
    waitpid(pid, &status, 0);
    printf("a child's end: pause %d errno EINTR %d handler SIGCHLD %d\n", pr, errno == EINTR, got == SIGCHLD);
    signal(SIGCHLD, SIG_DFL);
    /* system() and popen() run the command with the shell */
    fflush(stdout);
    int rc = system("echo from system");
    printf("system: %d\n", WEXITSTATUS(rc));
    rc = system("exit 3");
    printf("system exit: %d\n", WIFEXITED(rc) ? WEXITSTATUS(rc) : -1);
    FILE *pf = popen("echo popen output", "r");
    char pline[64] = "";
    if (pf) fgets(pline, sizeof pline, pf);
    printf("popen read: %s", pline);
    int pst = pf ? pclose(pf) : -1;
    printf("pclose: %d\n", WEXITSTATUS(pst));
    fflush(stdout);
    pf = popen("cat", "w");
    if (pf) {
        fputs("to cat\n", pf);
        pst = pclose(pf);
        printf("pclose after writing: %d\n", WEXITSTATUS(pst));
    }
    /* a signal to nobody */
    printf("kill of a pid that is not ours: %d errno ESRCH %d\n", kill(99999, SIGTERM), errno == ESRCH);
    return 0;
}

/* as a full-screen editor does it: put the screen back, stop as if there were no handler, draw again when it goes on */
static void on_tstp_restore(int s) {
    sigset_t one;
    (void)s;
    write(1, "screen restored\n", 16);
    signal(SIGTSTP, SIG_DFL);
    sigemptyset(&one);
    sigaddset(&one, SIGTSTP);
    sigprocmask(SIG_UNBLOCK, &one, NULL);
    raise(SIGTSTP);
    signal(SIGTSTP, on_tstp_restore);
    write(1, "screen redrawn\n", 15);
}

static void on_int_report(int s) {
    (void)s;
    got = SIGINT;
    write(1, "got SIGINT\n", 11);
}

int signals_test(int argc, char **argv) {
    /* the terminal for a program (T124): the shell test types the key */
    if (argc > 2 && strcmp(argv[2], "tty") == 0) {
        struct termios orig, t, now;
        struct winsize w;
        printf("isatty %d\n", isatty(0));
        if (tcgetattr(0, &orig) != 0) { printf("tcgetattr failed\n"); return 1; }
        printf("mode: canon=%d echo=%d isig=%d\n", !!(orig.c_lflag & ICANON), !!(orig.c_lflag & ECHO), !!(orig.c_lflag & ISIG));
        if (ioctl(0, TIOCGWINSZ, &w) != 0) { printf("winsize failed\n"); return 1; }
        printf("size %dx%d\n", w.ws_col, w.ws_row);
        t = orig;
        t.c_lflag &= ~(ICANON | ECHO);
        t.c_cc[VMIN] = 1;
        tcsetattr(0, TCSANOW, &t);
        printf("raw, press a key\n");
        fflush(stdout);
        char c = 0;
        read(0, &c, 1);
        printf("got %c\n", c);
        tcgetattr(0, &now);
        printf("mode now: canon=%d echo=%d\n", !!(now.c_lflag & ICANON), !!(now.c_lflag & ECHO));
        t.c_cc[VMIN] = 0;
        t.c_cc[VTIME] = 2;
        tcsetattr(0, TCSANOW, &t);
        ssize_t n = read(0, &c, 1);
        printf("timeout read %zd\n", n);
        tcsetattr(0, TCSANOW, &orig);
        return 0;
    }
    /* a vi-like program (SGN11): Ctrl-Z runs its handler before the stop (the shell test types the keys) */
    if (argc > 2 && strcmp(argv[2], "vi") == 0) {
        char line[64];
        ssize_t n;
        signal(SIGTSTP, on_tstp_restore);
        write(1, "screen up\n", 10);
        do {
            n = read(0, line, sizeof line);
        } while (n < 0 && errno == EINTR);
        printf("vi read %c\n", n > 0 ? line[0] : '-');
        return 0;
    }
    /* a read of the terminal (SGN11): from the background it stops with SIGTTIN, in the foreground it gets the line */
    if (argc > 2 && strcmp(argv[2], "reader") == 0) {
        char line[64];
        /* a group of its own, as a shell gives a job; the suite says whether it is the foreground one */
        setpgid(0, 0);
        printf("reading\n");
        fflush(stdout);
        /* held: the suite gives it the terminal while it is stopped, and continues it */
        if (argc > 3 && strcmp(argv[3], "held") == 0) raise(SIGSTOP);
        ssize_t n = read(0, line, sizeof line);
        printf("read %c errno %d\n", n > 0 ? line[0] : '-', n < 0 ? errno : 0);
        return n > 0 && line[0] == 'x' ? 0 : 1;
    }
    /* a write under TOSTOP (set by the suite) from a group of its own, which the suite leaves in the background (SGN11): it stops with SIGTTOU */
    if (argc > 2 && strcmp(argv[2], "writer") == 0) {
        setpgid(0, 0);
        return write(1, "written\n", 8) == 8 ? 0 : 1;
    }
    /* a writer of the output is left behind, by `fork` alone: what was written before must not wait for it (SGN11) */
    if (argc > 2 && strcmp(argv[2], "leaves-writer") == 0) {
        if (write(1, "early\n", 6) != 6) return 1;
        pid_t k = fork();
        if (k == 0) {
            sleep(20);
            _exit(0);
        }
        return k > 0 ? 0 : 1;
    }
    /* TOSTOP on or off (SGN11) */
    if (argc > 3 && strcmp(argv[2], "tostop") == 0) {
        struct termios t;
        if (tcgetattr(0, &t) != 0) return 1;
        if (strcmp(argv[3], "on") == 0) t.c_lflag |= TOSTOP;
        else t.c_lflag &= ~TOSTOP;
        if (tcsetattr(0, TCSANOW, &t) != 0 || tcgetattr(0, &t) != 0) return 1;
        printf("tostop %d\n", !!(t.c_lflag & TOSTOP));
        return 0;
    }
    /* Ctrl-C reaches a program that handles SIGINT as the signal, and the program decides (the shell test types it) */
    if (argc > 2 && strcmp(argv[2], "int-handler") == 0) {
        signal(SIGINT, on_int_report);
        write(1, "ready\n", 6);
        while (!got) pause();
        return 5;
    }
    if (argc > 2 && strcmp(argv[2], "int-ignore") == 0) {
        signal(SIGINT, SIG_IGN);
        write(1, "ready\n", 6);
        sleep(2);
        write(1, "survived\n", 9);
        return 0;
    }
    /* the foreground group is this program's (SGN10): tcsetpgrp by the shell, read back through tcgetpgrp */
    if (argc > 2 && strcmp(argv[2], "foreground") == 0) {
        int g = -1;
        printf("foreground %d %d\n", tcgetpgrp(0) == getpgrp(), ioctl(0, TIOCGPGRP, &g) == 0 && g == getpgrp());
        printf("own group %d\n", tcsetpgrp(0, getpgrp()));
        printf("no such group %d\n", tcsetpgrp(0, 999999) == -1 && errno == EPERM);
        return 0;
    }
    /* a program in raw mode that blocks every signal: only the escape key ends it (SGN10, OD436) */
    if (argc > 2 && strcmp(argv[2], "deaf") == 0) {
        struct termios t;
        sigset_t all;
        sigfillset(&all);
        sigprocmask(SIG_BLOCK, &all, NULL);
        tcgetattr(0, &t);
        t.c_lflag &= ~(ICANON | ECHO | ISIG);
        t.c_cc[VMIN] = 1;
        tcsetattr(0, TCSANOW, &t);
        write(1, "deaf\n", 5);
        for (;;) {
            char c;
            if (read(0, &c, 1) == 1) printf("byte %d\n", c);
            fflush(stdout);
        }
    }
    /* a process whose parent has ended, in a group of its own with nobody else left (the suite types at its terminal) */
    if (argc > 3 && strcmp(argv[2], "orphan") == 0) {
        signal(SIGTTOU, SIG_IGN);
        if (setpgid(0, 0) != 0) return 1;
        pid_t middle = fork();
        if (middle == 0) {
            pid_t parent = getpid();
            if (fork() == 0) {
                sigset_t blocked, old;
                sigemptyset(&blocked);
                sigaddset(&blocked, SIGINT);
                sigprocmask(SIG_BLOCK, &blocked, &old);
                struct sigaction sa;
                memset(&sa, 0, sizeof sa);
                sa.sa_handler = note_int;
                sigaction(SIGINT, &sa, NULL);
                while (getppid() == parent) usleep(1000);
                printf("%s orphan %d ready\n", argv[3], (int)getpid());
                fflush(stdout);
                for (;;) {
                    sigsuspend(&old);
                    printf("%s orphan got INT\n", argv[3]);
                    fflush(stdout);
                }
            }
            _exit(0);
        }
        waitpid(middle, NULL, 0);
        _exit(0);
    }
    /* a program and its child, both in the job's group: Ctrl-C ends both */
    if (argc > 2 && strcmp(argv[2], "with-child") == 0) {
        pid_t c = fork();
        if (c < 0) return 1;
        if (c > 0) write(2, "ready\n", 6);
        for (;;) pause();
    }
    /* a program that leaves the job's group for one of its own and takes the terminal with it (SGN10): `fg` still finds it */
    if (argc > 2 && strcmp(argv[2], "own-group") == 0) {
        signal(SIGTTOU, SIG_IGN);
        if (setpgid(0, 0) != 0) { fprintf(stderr, "setpgid %d\n", errno); return 1; }
        if (tcsetpgrp(2, getpgrp()) != 0) { fprintf(stderr, "tcsetpgrp %d\n", errno); return 1; }
        write(2, "own\n", 4);
        for (;;) pause();
    }
    /* a program that ignores SIGINT and never waits: Ctrl-C cannot end it, Ctrl-\\ does (T149) */
    if (argc > 2 && strcmp(argv[2], "int-hold") == 0) {
        signal(SIGINT, SIG_IGN);
        write(1, "ready\n", 6);
        for (;;) {
        }
    }
    /* a program kills the program that started it (SIGKILL goes through the shell: the parent is not the caller's child) */
    if (argc > 2 && strcmp(argv[2], "killparent") == 0) {
        char *a[] = {argv[0], "signals", "killparent-child", NULL};
        pid_t pid;
        if (posix_spawn(&pid, argv[0], NULL, NULL, a, environ) != 0) return 1;
        int status;
        waitpid(pid, &status, 0);
        sleep(30);
        printf("the parent survived\n");
        return 0;
    }
    if (argc > 2 && strcmp(argv[2], "killparent-child") == 0) {
        kill(getppid(), SIGKILL);
        return 0;
    }
    if (argc > 2 && strcmp(argv[2], "child-handled") == 0) {
        signal(SIGTERM, on_term_exit7);
        for (;;) sleep(10);
    }
    if (argc > 2 && strcmp(argv[2], "child-abort") == 0) {
        abort();
    }
    if (argc > 2 && strcmp(argv[2], "child-pipe") == 0) {
        int fds[2];
        if (pipe(fds) != 0) return 1;
        close(fds[0]);
        write(fds[1], "x", 1);
        return 0; /* not reached: SIGPIPE ends the program */
    }
    if (argc > 2 && strcmp(argv[2], "child-stops-itself") == 0) {
        raise(SIGSTOP);
        sleep(1); /* (so that the parent sees the continue before the end) */
        return 7;
    }
    if (argc > 2 && strcmp(argv[2], "child-quick") == 0) {
        return 0;
    }
    if (argc > 2 && strcmp(argv[2], "child-default") == 0) {
        for (;;) sleep(10);
    }
    if (argc > 2 && strcmp(argv[2], "child-ignores") == 0) {
        signal(SIGTERM, SIG_IGN);
        for (;;) sleep(10);
    }
    int rc = self_tests();
    if (rc == 0) rc = child_tests(argv[0]);
    printf("signals: done\n");
    return rc;
}

#ifdef STANDALONE
int main(int argc, char **argv) {
    return signals_test(argc, argv);
}
#endif
