/* The Open POSIX Test Suite's `mmap` and `munmap` conformance tests (S11-MMAP): an independent oracle for the C library's mappings. Each test
 * is a program of its own that prints a line and returns PTS_PASS (0), PTS_FAIL (1), PTS_UNRESOLVED (2), PTS_UNSUPPORTED (4) or PTS_UNTESTED (5).
 * The sources are fetched by `make fetch-third-party` (pinned by sha256) and built by `init/build.rs` (for the OS) and `scripts/posix_tests.py`
 * (for the host) with `main` renamed, into a table of cases; which cases run is `pts.list`, and why the others do not is in `pts.skipped`.
 *
 * `ctest pts` starts each test as a process (`ctest pts one NAME`), reads what it printed and prints `NAME: exit CODE` and the output; the same
 * program built for the host prints the same transcript, which is compared (the method of `signals.c`, OD119). Without the sources the cases are
 * missing and the program says so and exits 99. */
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <fcntl.h>
#include <spawn.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;

struct pts_case {
    const char *name;
    int (*fn)(void);
};
/* weak, so the program links without the fetched sources (a table of no cases is a missing one) */
extern const struct pts_case pts_cases[] __attribute__((weak));
extern const int pts_ncases __attribute__((weak));

/* The case `name`, as a program's `main`: it is given the path of this program (a case that `exec`s itself uses it), and says its name in the
 * environment, which is how the program it `exec`s knows which case it still is. */
/* The stack a case's `main` will have is zeroed first: `sem_unlink/4-1` unlinks a name it never wrote, and what the runner left there is not to
 * decide its verdict (zeroes are no name: ENOENT, here as in glibc). */
static __attribute__((noinline)) void clear_stack(void) {
    volatile char below[8192];
    for (unsigned i = 0; i < sizeof below; i++) below[i] = 0;
}

static int call_case(const struct pts_case *c, int argc, char **argv) {
    static char self[] = "/bin/ctest";
    static char *alone[] = {self, NULL};
    setenv("PTS_CASE", c->name, 1);
    clear_stack();
    /* (not a tail call: the case's frame is to lie below this one, in what was zeroed) */
    volatile int rc = ((int (*)(int, char **))c->fn)(argc ? argc : 1, argc ? argv : alone);
    return rc;
}

static int run_one(const char *self, const char *name) {
    /* the test writes to our standard output itself (a spawn cannot redirect a stream to a pipe): what it says comes before the verdict */
    fflush(stdout);
    char *argv[] = {(char *)self, "pts", "one", (char *)name, NULL};
    pid_t pid;
    if (posix_spawn(&pid, self, NULL, NULL, argv, environ) != 0) {
        printf("%s: spawn failed\n", name);
        return -1;
    }
    int st = 0;
    if (waitpid(pid, &st, 0) != pid) {
        printf("%s: wait failed\n", name);
        return -1;
    }
    int code = WIFEXITED(st) ? WEXITSTATUS(st) : 100;
    printf("%s: %s %d\n", name, WIFEXITED(st) ? "exit" : "ended", WIFEXITED(st) ? WEXITSTATUS(st) : WTERMSIG(st));
    fflush(stdout);
    return code;
}

/* The cases of `fork` and `pthread_atfork` run in the suite (a program the launcher starts has a job of one process, so it cannot fork: S4-SPEC 4.5b),
 * with `ctest pts fork`; the shell test runs the others with `ctest pts`, and the process-shared group (OF5: the `pthread_*` and `sem_*` directories named by
 * `pts.pshared.list`) with `ctest pts pshared`. The signal and cancellation group (SGN4, SGN12: the directories `pts.signals.list` names) runs in the suite too,
 * with `ctest pts signals I N` (part I of N); its oracle is each case's own verdict, what a case prints being in part a time. The cases that `exec`
 * another program run in the shell test, which has programs to run, with `ctest pts programs`. The scheduling group (`pts.sched.list`) runs in the
 * suite, in a job that may set any priority, with `ctest pts sched`; its oracle too is each case's own verdict. */
enum { G_MAIN, G_FORK, G_PSHARED, G_SIGNALS, G_TIMERS, G_PROGRAMS, G_SCHED };

static int group_of(const char *name) {
    /* (the scheduling group, `pts.sched.list`, some of whose cases are of directories of other groups) */
    if (strncmp(name, "sched_", 6) == 0 || strstr(name, "schedp") != NULL || strncmp(name, "pthread_attr_", 13) == 0 || strcmp(name, "fork/17-1") == 0
        || strcmp(name, "pthread_rwlock_rdlock/2-1") == 0 || strcmp(name, "pthread_rwlock_rdlock/2-2") == 0)
        return G_SCHED;
    if (strcmp(name, "sigaltstack/9-1") == 0 || strcmp(name, "timer_create/9-1") == 0) return G_PROGRAMS;
    /* (`sig*`: `signal`, `sigaction`, `sigaltstack`, `sigpending`, `sigprocmask`, `sigqueue`, `sigsuspend`, `sigtimedwait`, `sigwait`, `sigwaitinfo`) */
    if (strncmp(name, "sig", 3) == 0 || strncmp(name, "kill", 4) == 0 || strncmp(name, "pthread_kill/", 13) == 0
        || strncmp(name, "pthread_cancel/", 15) == 0 || strncmp(name, "pthread_sigmask/", 16) == 0)
        return G_SIGNALS;
    if (strncmp(name, "timer_", 6) == 0 || strncmp(name, "clock", 5) == 0 || strncmp(name, "nanosleep/", 10) == 0 || strncmp(name, "time/", 5) == 0)
        return G_TIMERS;
    if (strncmp(name, "fork/", 5) == 0 || strncmp(name, "pthread_atfork/", 15) == 0) return G_FORK;
    if (strncmp(name, "pthread_", 8) == 0 || strncmp(name, "sem_", 4) == 0) return G_PSHARED;
    return G_MAIN;
}

/* The process-shared cases whose standard output cannot be compared with a Linux host's, though their verdict can (T334): their output goes nowhere,
 * on the host as here, and the transcript holds the verdict line alone. Why, by case:
 *  - `sem_unlink/2-2` `exec`s `ls`, whose listing is the host's own directory;
 *  - `sem_init/7-1` prints the path of its source file;
 *  - `pthread_cond_{broadcast/4-2,signal/4-2,timedwait/4-3,wait/4-1}` print how many signals were sent and waits ended, which differ per run;
 *  - the other `pthread_cond_*` ones below print what `sysconf` answers (`ctest limits` checks that) and then fork with it still in the stream's
 *    buffer, so every child prints it again: hundreds of lines, as many as there were children, which in `broadcast/2-3` and its kin is the
 *    machine's to say (a fork refused for memory ends the count);
 *  - `pthread_rwlock_destroy/3-1` notes what a destroy of a held lock answered, which POSIX leaves open (EBUSY here, 0 in glibc). */
static int verdict_only(const char *name) {
    static const char *const names[] = {
        "sem_unlink/2-2",             "sem_init/7-1",               "pthread_rwlock_destroy/3-1", "pthread_cond_broadcast/4-2",
        "pthread_cond_signal/4-2",    "pthread_cond_timedwait/4-3", "pthread_cond_wait/4-1",      "pthread_cond_broadcast/2-3",
        "pthread_cond_destroy/2-1",   "pthread_cond_signal/1-2",    "pthread_cond_timedwait/2-4",
        "pthread_cond_timedwait/2-7", "pthread_cond_wait/2-2",
    };
    for (unsigned i = 0; i < sizeof names / sizeof names[0]; i++)
        if (strcmp(name, names[i]) == 0) return 1;
    return 0;
}

/* A case of the fork group is run in a forked child (no `posix_spawn`: the suite has no shell to ask), which is `fork`'s own use: it ends with the
 * case's verdict as its exit status, and what it printed is flushed at its exit as it would be from `main`. */
static pid_t start_forked(const struct pts_case *c) {
    fflush(stdout);
    pid_t pid = fork();
    if (pid < 0) {
        printf("%s: fork failed, errno %d\n", c->name, errno);
        fflush(stdout);
        return -1;
    }
    if (pid == 0) {
        /* (a group of its own: a case that signals its group reaches itself and its children, not the runner or the cases beside it) */
        setpgid(0, 0);
        exit(call_case(c, 0, NULL));
    }
    return pid;
}

static int report(const struct pts_case *c, pid_t pid, int st) {
    if (pid <= 0) {
        printf("%s: wait failed\n", c->name);
        fflush(stdout);
        return -1;
    }
    int code = WIFEXITED(st) ? WEXITSTATUS(st) : 100;
    printf("%s: %s %d\n", c->name, WIFEXITED(st) ? "exit" : "ended", WIFEXITED(st) ? WEXITSTATUS(st) : WTERMSIG(st));
    fflush(stdout);
    return code;
}

static int wait_forked(const struct pts_case *c, pid_t pid) {
    if (pid < 0) return -1;
    int st = 0;
    return report(c, waitpid(pid, &st, 0) == pid ? pid : -1, st);
}

static int run_forked(const struct pts_case *c) {
    return wait_forked(c, start_forked(c));
}

/* The process-shared group's cases that mostly sleep run first, up to `ASIDE` at once, each with its standard output in a file of its own in
 * `/tmp`; the group is then gone through in the list's order, where such a case's output and verdict are said and every other case runs alone.
 * Listed by name: a case belongs here if its second or more is a sleep or a timed wait and it shares nothing with another case. What is not here,
 * and runs in sequence: the `sem_*` directories (semaphores and shared memory by name, which a case unlinks and counts on being gone); the
 * `pthread_cond_*` cases that fork as many children as the machine allows (`broadcast/2-3`, `destroy/2-1`, `signal/1-2`, `timedwait/2-4`, `2-7`,
 * `4-2`, `wait/2-2`) or ask `sysconf` what to try (`timedwait/2-5`, `2-6`, `wait/2-3`); those that send signals as fast as they can, and need a
 * quiet machine (`broadcast/4-2`, `signal/4-1`, `4-2`, `timedwait/4-3`, `wait/4-1`); those that give their threads one second to have woken, no
 * more (`broadcast/1-1`, `2-1`, `2-2`, `4-1`, `signal/1-1`); and every case that takes under a second. None of the group reads the terminal.
 * Each case aside is a copy of this program, in the 512 MiB of the shell test's machine: `ASIDE` bounds them. */
#define ASIDE 6
#define ASIDE_SECONDS 30 /* (the longest takes about ten: one that does not end is killed, and said, inside the shell test's 90 s for a line) */
static int sleeps(const char *name) {
    static const char *const names[] = {
        "pthread_rwlock_init/1-1",        "pthread_rwlock_init/2-1",        "pthread_rwlock_rdlock/1-1",      "pthread_rwlock_rdlock/4-1",
        "pthread_rwlock_timedrdlock/1-1", "pthread_rwlock_timedrdlock/2-1", "pthread_rwlock_timedrdlock/3-1", "pthread_rwlock_timedrdlock/5-1",
        "pthread_rwlock_timedrdlock/6-1", "pthread_rwlock_timedwrlock/1-1", "pthread_rwlock_timedwrlock/2-1", "pthread_rwlock_timedwrlock/3-1",
        "pthread_rwlock_timedwrlock/5-1", "pthread_rwlock_timedwrlock/6-1", "pthread_rwlock_tryrdlock/1-1",   "pthread_rwlock_trywrlock/1-1",
        "pthread_rwlock_unlock/1-1",      "pthread_rwlock_unlock/2-1",      "pthread_rwlock_wrlock/1-1",      "pthread_rwlock_wrlock/2-1",
        "pthread_cond_signal/2-1",        "pthread_cond_signal/2-2",        "pthread_cond_timedwait/1-1",     "pthread_cond_timedwait/2-1",
        "pthread_cond_timedwait/2-2",     "pthread_cond_timedwait/3-1",     "pthread_cond_timedwait/4-1",     "pthread_cond_wait/1-1",
        "pthread_cond_wait/2-1",          "pthread_cond_wait/3-1",
    };
    for (unsigned i = 0; i < sizeof names / sizeof names[0]; i++)
        if (strcmp(name, names[i]) == 0) return 1;
    return 0;
}

struct aside {
    pid_t pid; /* -1: not started; -2: started, and the wait for it failed */
    int st;
    time_t began;
    char out[40];
};

static pid_t start_aside(const char *self, const char *name, const char *out) {
    char *argv[] = {(char *)self, "pts", "one", (char *)name, NULL};
    posix_spawn_file_actions_t files;
    pid_t pid = -1;
    if (posix_spawn_file_actions_init(&files) != 0) return -1;
    if (posix_spawn_file_actions_addopen(&files, 1, out, O_WRONLY | O_CREAT | O_TRUNC | O_APPEND, 0600) != 0
        || posix_spawn_file_actions_adddup2(&files, 1, 2) != 0 /* (what a passing case says there is nothing) */
        || posix_spawn(&pid, self, &files, NULL, argv, environ) != 0)
        pid = -1;
    posix_spawn_file_actions_destroy(&files);
    return pid;
}

static void run_aside(const char *self, struct aside *a) {
    int running[ASIDE], n = 0, next = 0;
    for (;;) {
        for (; n < ASIDE && next < pts_ncases; next++) {
            const char *name = pts_cases[next].name;
            if (group_of(name) != G_PSHARED || !sleeps(name)) continue;
            snprintf(a[next].out, sizeof a[next].out, "/tmp/pts-%d-%d.out", (int)getpid(), next);
            a[next].pid = start_aside(self, name, a[next].out);
            a[next].began = time(NULL);
            if (a[next].pid > 0) running[n++] = next;
        }
        if (n == 0) return;
        int st = 0, ended = 0;
        pid_t pid = waitpid(-1, &st, WNOHANG);
        if (pid < 0 && errno != EINTR) {
            while (n > 0) a[running[--n]].pid = -2;
            continue;
        }
        for (int i = 0; i < n; i++) {
            struct aside *c = &a[running[i]];
            if (c->pid == pid) {
                c->st = st;
                running[i] = running[--n];
                ended = 1;
                break;
            }
            if (time(NULL) - c->began > ASIDE_SECONDS) kill(c->pid, SIGKILL);
        }
        if (!ended) {
            struct timespec t = {0, 20 * 1000 * 1000};
            nanosleep(&t, NULL);
        }
    }
}

/* What the case printed aside, then its verdict line, as `run_one` says them. */
static int say_aside(const struct pts_case *c, const struct aside *a) {
    if (a->pid <= 0) {
        unlink(a->out);
        printf("%s: %s failed\n", c->name, a->pid == -2 ? "wait" : "spawn");
        return -1;
    }
    FILE *f = fopen(a->out, "r");
    if (f) {
        char buf[512];
        size_t got;
        while ((got = fread(buf, 1, sizeof buf, f)) > 0) fwrite(buf, 1, got, stdout);
        fclose(f);
        unlink(a->out);
    } else {
        printf("%s: its output is lost, errno %d\n", c->name, errno);
    }
    return report(c, a->pid, a->st);
}

/* The timer and clock group (SGN5): its cases mostly sleep, so the suite runs it in four parts at once, each a program of its own.
 * `wide` is the cases that can run side by side, up to `TOGETHER` of them at once. `gettime` is those that hold a time left to tens of
 * milliseconds (`timer_gettime`), one at a time. `set-a` and `set-b` are those that set the clock (`clock_settime`), one at a time and every
 * other one: each of the two has a clock of its own, so that no case sees another's setting. A case's name is said as it starts, for a run
 * that stops there. */
#define TOGETHER 10 /* (each is a copy of this program: the machine's memory holds a score or so) */
/* 0: `wide`; 1: `gettime`; 2: `set-a` and `set-b`. */
static int kind_of(const char *name) {
    if (strncmp(name, "clock_settime/", 14) == 0) return 2;
    return strncmp(name, "timer_gettime/", 14) == 0;
}

/* The signal group (SGN4, SGN12): part `part` of `parts` (every `parts`th case), up to `TOGETHER` at once: its cases signal themselves and
 * their own children, and mostly sleep. */
static void wait_one(const struct pts_case **cases, pid_t *pids, int *n, int *passed);
static void run_signals(int group, int part, int parts, int *passed, int *ran) {
    const struct pts_case *cases[TOGETHER];
    pid_t pids[TOGETHER];
    int n = 0, at = 0;
    for (int i = 0; i < pts_ncases; i++) {
        const struct pts_case *c = &pts_cases[i];
        if (group_of(c->name) != group || at++ % parts != part) continue;
        /* (these fork a spinning real-time child for every hart: nothing else of the group runs beside them) */
        int alone = strcmp(c->name, "sched_setparam/2-1") == 0 || strcmp(c->name, "sched_setparam/2-2") == 0;
        while (n == TOGETHER || (alone && n > 0)) wait_one(cases, pids, &n, passed);
        printf("%s: start\n", c->name);
        (*ran)++;
        pid_t pid = start_forked(c);
        if (pid < 0) continue;
        cases[n] = c;
        pids[n++] = pid;
        while (alone && n > 0) wait_one(cases, pids, &n, passed);
    }
    while (n > 0) wait_one(cases, pids, &n, passed);
}

/* One of the `n` running cases, whichever ends first, is reported and leaves the list (the output keeps coming while others sleep). */
static void wait_one(const struct pts_case **cases, pid_t *pids, int *n, int *passed) {
    int st = 0;
    pid_t pid = waitpid(-1, &st, 0);
    for (int i = 0; i < *n; i++) {
        if (pids[i] != pid && pid > 0) continue;
        if (report(cases[i], pid, st) == 0) (*passed)++;
        cases[i] = cases[*n - 1];
        pids[i] = pids[*n - 1];
        (*n)--;
        return;
    }
}

static void run_timers(const char *part, int *passed, int *ran) {
    int kind = strcmp(part, "wide") == 0 ? 0 : strcmp(part, "gettime") == 0 ? 1 : 2;
    int half = strcmp(part, "set-b") == 0, sets = 0;
    const struct pts_case *cases[TOGETHER];
    pid_t pids[TOGETHER];
    int n = 0, width = kind == 0 ? TOGETHER : 1;
    for (int i = 0; i < pts_ncases; i++) {
        const struct pts_case *c = &pts_cases[i];
        if (group_of(c->name) != G_TIMERS || kind_of(c->name) != kind) continue;
        if (kind == 2 && sets++ % 2 != half) continue;
        while (n == width) wait_one(cases, pids, &n, passed); /* (a wait may find none of them) */
        printf("%s: start\n", c->name);
        (*ran)++;
        pid_t pid = start_forked(c);
        if (pid < 0) continue;
        cases[n] = c;
        pids[n++] = pid;
    }
    while (n > 0) wait_one(cases, pids, &n, passed);
}

int pts_test(int argc, char **argv) {
    if (&pts_ncases == NULL || &pts_cases == NULL || pts_ncases == 0) {
        printf("pts: the Open POSIX Test Suite is not fetched (make fetch-third-party)\n");
        return 99;
    }
    if (argc > 3 && strcmp(argv[2], "one") == 0) {
        /* (a test that forks has what it printed before the fork in the child's buffer too, and prints it again when the child ends: how often
         * depends on how the stream is buffered, so it is set here, the same on the host (a pipe) and on a terminal) */
        static char buf[1 << 14];
        setvbuf(stdout, buf, _IOFBF, sizeof buf);
        /* (the condition-variable cases narrate on standard error, in the order their threads happen to run: the host's transcript is standard
         * output alone, so their standard error goes nowhere here too) */
        int cond = strncmp(argv[3], "pthread_cond_", 13) == 0, quiet = verdict_only(argv[3]);
        if (cond || quiet) {
            int null = open("/dev/null", O_WRONLY);
            if (null >= 0) {
                if (cond) dup2(null, 2);
                if (quiet) dup2(null, 1);
                close(null);
            }
        }
        for (int i = 0; i < pts_ncases; i++)
            if (strcmp(pts_cases[i].name, argv[3]) == 0) return call_case(&pts_cases[i], 0, NULL);
        printf("no such case\n");
        return 3;
    }
    /* (a case that `exec`'d this program again, with an argument of its own: `sigaltstack/9-1`) */
    if (argc > 1 && strcmp(argv[1], "verify") == 0) {
        const char *name = getenv("PTS_CASE");
        for (int i = 0; name && i < pts_ncases; i++)
            if (strcmp(pts_cases[i].name, name) == 0) return call_case(&pts_cases[i], argc, argv);
        printf("no such case\n");
        return 3;
    }
    int forks = argc > 2 && strcmp(argv[2], "fork") == 0;
    /* (the signal group runs in forked children too: the suite has no shell to ask) */
    int signals = argc > 2 && strcmp(argv[2], "signals") == 0;
    int timers = argc > 2 && strcmp(argv[2], "timers") == 0;
    /* (the scheduling group runs as the signal group does: forked children, up to ten at once, one part) */
    int sched = argc > 2 && strcmp(argv[2], "sched") == 0;
    if (forks || signals || timers || sched) {
        /* (the cases of these groups run in children forked from this program and inherit its stream. Its buffering is set here, before anything
         * is written: `setvbuf` on a stream already written to is undefined, and after it glibc wrote a case's first line out early, so one
         * printed before its own `fork` came out once where the buffer's copy comes out twice. The runner flushes before every fork and after
         * every line of its own.) */
        static char buf[1 << 14];
        setvbuf(stdout, buf, _IOFBF, sizeof buf);
    }
    int want = forks ? G_FORK : argc > 2 && strcmp(argv[2], "pshared") == 0 ? G_PSHARED : argc > 2 && strcmp(argv[2], "programs") == 0 ? G_PROGRAMS : G_MAIN;
    int passed = 0, ran = 0;
    if (timers) run_timers(argc > 3 ? argv[3] : "wide", &passed, &ran);
    if (signals) run_signals(G_SIGNALS, argc > 4 ? atoi(argv[3]) : 0, argc > 4 ? atoi(argv[4]) : 1, &passed, &ran);
    if (sched) run_signals(G_SCHED, 0, 1, &passed, &ran);
    struct aside *aside = NULL;
    if (want == G_PSHARED && !timers && !signals && !sched) {
        aside = calloc((size_t)pts_ncases, sizeof *aside);
        if (aside) run_aside(argv[0], aside); /* (without the memory for the table they run in sequence) */
    }
    for (int i = 0; i < pts_ncases && !timers && !signals && !sched; i++) {
        const struct pts_case *c = &pts_cases[i];
        if (group_of(c->name) != want) continue;
        ran++;
        int code = forks ? run_forked(c) : aside && sleeps(c->name) ? say_aside(c, &aside[i]) : run_one(argv[0], c->name);
        if (code == 0) passed++;
    }
    free(aside);
    printf("pts: %d of %d passed\n", passed, ran);
    return 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) {
    return pts_test(argc, argv);
}
#endif
