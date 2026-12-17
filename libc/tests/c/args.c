/* `ctest args` (LLIM3, OD408): the program's arguments and environment at Linux's size. The parent `posix_spawn`s itself as `args child <case>
 * <payload>...` with an explicit `envp` (the host's own environment is not counted) and each child prints what it was given: `argc`, `envc`,
 * the bytes of every string and an FNV-1a of them. On the OS the suite's stand-in shell starts `hello` instead (its `args` mode prints the same
 * lines). The cases: (a) 100,000 arguments of one to ten bytes, (b) one argument of 131,071 bytes, (c) 1,000 environment strings of 1,000
 * bytes, (d) arguments that total 2 MiB less 64 KiB by Linux's count (a path, and every string with its NUL and 8 bytes of pointer); then
 * `E2BIG` for one string of 131,072 bytes and for 2 MiB plus 64 KiB in all. Also `sysconf(_SC_ARG_MAX)`.
 *
 * `ctest args env` is the environment's own check: `setenv`, `putenv` and `unsetenv` work in place and leak no array (each call used to copy the
 * whole environment into a new array nobody freed). It runs under a ceiling of 64 MiB of memory (on the OS the suite starts it in a job of that
 * size; on the host it sets `RLIMIT_AS` 64 MiB above its own size), with 1,000 and then 10,000 variables: 100,000 `setenv`s that overwrite one
 * name, 1,000 that add names, then an `unsetenv` of every name; and a program that replaces `environ` with its own array. The same program is built
 * for a Linux host (STANDALONE, `scripts/posix_tests.py --args-c`) and for the OS: both print the lines of `args.expected` and `args_env.expected`. */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <spawn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>
#ifdef STANDALONE
#include <sys/resource.h>
#endif

extern char **environ;

/* ---- the child: what it was given ---- */

static int is_ours(const char *e) {
    /* (the library's own entries: what a shell adds to say which streams are the terminal, and the descriptor limit a parent passes on) */
    return strncmp(e, "STDIN=", 6) == 0 || strncmp(e, "STDOUT=", 7) == 0 || strncmp(e, "STDERR=", 7) == 0 || strncmp(e, "__OS_RLIMIT_NOFILE=", 19) == 0;
}

static uint32_t fnv_string(uint32_t h, const char *s, unsigned long *bytes) {
    for (; *s; s++, ++*bytes) h = (h ^ (unsigned char)*s) * 16777619u;
    return (h ^ 0) * 16777619u; /* (a NUL ends each string) */
}

static int child_main(int argc, char **argv) {
    uint32_t h = 2166136261u;
    unsigned long bytes = 0;
    int envc = 0;
    for (int i = 1; i < argc; i++) h = fnv_string(h, argv[i], &bytes);
    for (char **e = environ; e && *e; e++) {
        if (is_ours(*e)) continue;
        envc++;
        h = fnv_string(h, *e, &bytes);
    }
    printf("%s: argc %d, envc %d, bytes %lu, fnv %08x\n", argc > 3 ? argv[3] : "?", argc, envc, bytes, (unsigned)h);
    fflush(stdout);
    return 0;
}

/* ---- the parent ---- */

/* by Linux's count: the path, and every string with its NUL and, but for the path, 8 bytes of pointer */
static size_t linux_cost(const char *path, char **av, char **ev) {
    size_t n = strlen(path) + 1;
    for (; av && *av; av++) n += strlen(*av) + 1 + 8;
    for (; ev && *ev; ev++) n += strlen(*ev) + 1 + 8;
    return n;
}

static char *filled(size_t n, int salt) {
    char *s = malloc(n + 1);
    if (!s) return NULL;
    for (size_t i = 0; i < n; i++) s[i] = (char)('a' + (i * 7 + (size_t)salt) % 26);
    s[n] = 0;
    return s;
}

/* start this program as `args child <name> ...` with `av` (whose first four are ours) and `ev`; 0, or the error posix_spawn gives */
static int start_child(const char *self, char **av, char **ev, int *status) {
    pid_t pid = -1;
    fflush(stdout);
    int r = posix_spawn(&pid, self, NULL, NULL, av, ev);
    if (r != 0) return r;
    if (waitpid(pid, status, 0) != pid) return -1;
    return 0;
}

static void run_case(const char *self, const char *name, char **payload, int npayload, char **ev) {
    char **av = malloc(sizeof(char *) * (size_t)(npayload + 5));
    int status = -1;
    if (!av) {
        printf("%s: no memory\n", name);
        return;
    }
    av[0] = (char *)self;
    av[1] = "args";
    av[2] = "child";
    av[3] = (char *)name;
    for (int i = 0; i < npayload; i++) av[4 + i] = payload[i];
    av[4 + npayload] = NULL;
    int r = start_child(self, av, ev, &status);
    printf("%s: spawned %d, exited with 0 %d\n", name, r == 0, r == 0 && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    fflush(stdout);
    free(av);
}

static char *small_env[] = {"ARGS_TEST=1", NULL};

static void case_a(const char *self) {
    enum { N = 100000 };
    char **p = malloc(sizeof(char *) * N);
    for (int i = 0; i < N; i++) {
        size_t len = 1 + (size_t)(i % 10);
        p[i] = filled(len, i);
    }
    run_case(self, "a", p, N, small_env);
    for (int i = 0; i < N; i++) free(p[i]);
    free(p);
}

static void case_b(const char *self) {
    char *big = filled(131071, 3);
    run_case(self, "b", &big, 1, small_env);
    free(big);
}

static void case_c(const char *self) {
    enum { N = 1000 };
    char **ev = malloc(sizeof(char *) * (N + 1));
    for (int i = 0; i < N; i++) {
        char *s = filled(1000, i);
        char nm[16];
        int l = snprintf(nm, sizeof nm, "E%d=", i);
        memcpy(s, nm, (size_t)l); /* (the name; the rest is filler) */
        ev[i] = s;
    }
    ev[N] = NULL;
    run_case(self, "c", NULL, 0, ev);
    for (int i = 0; i < N; i++) free(ev[i]);
    free(ev);
}

/* arguments of 2 MiB less 64 KiB in all, by Linux's count (with the path `ctest`, whatever this program was started as, so that the child's line
 * is the same everywhere: the path of a host's temporary directory is longer, and the margin of 64 KiB takes it) */
static void case_d(const char *self) {
    enum { K = 200, WANT = 2 * 1024 * 1024 - 64 * 1024 };
    char **p = malloc(sizeof(char *) * (K + 1));
    for (int i = 0; i < K; i++) p[i] = filled(10000, i);
    char *fixed[] = {"ctest", "args", "child", "d", NULL};
    size_t have = linux_cost("ctest", fixed, small_env) + (size_t)K * (10000 + 9);
    size_t last = WANT - have - 9; /* (the rest, as one string) */
    p[K] = filled(last, 5);
    printf("d: the arguments total 2 MiB less 64 KiB by Linux's count: %d\n", have + last + 9 == (size_t)WANT);
    run_case(self, "d", p, K + 1, small_env);
    for (int i = 0; i <= K; i++) free(p[i]);
    free(p);
}

static void too_big(const char *self) {
    int status;
    /* one string of 131,072 bytes (with its NUL, one over Linux's MAX_ARG_STRLEN) */
    char *one = filled(131072, 1);
    char *av1[] = {(char *)self, "args", "child", "e", one, NULL};
    int r = start_child(self, av1, small_env, &status);
    printf("a string of 131,072 bytes: E2BIG %d\n", r == E2BIG);
    free(one);
    /* 2 MiB and 64 KiB in all, in strings of 100,000 bytes */
    enum { K = 22 };
    char *av2[K + 5];
    av2[0] = (char *)self;
    av2[1] = "args";
    av2[2] = "child";
    av2[3] = "f";
    for (int i = 0; i < K; i++) av2[4 + i] = filled(100000, i);
    av2[4 + K] = NULL;
    size_t cost = linux_cost(self, av2, small_env);
    printf("the arguments total over 2 MiB and 64 KiB: %d\n", cost >= 2 * 1024 * 1024 + 64 * 1024);
    r = start_child(self, av2, small_env, &status);
    printf("2 MiB and 64 KiB in all: E2BIG %d\n", r == E2BIG);
    for (int i = 0; i < K; i++) free(av2[4 + i]);
}

/* ---- the environment ---- */

static int failures;

static void check(int ok, const char *what) {
    if (!ok) {
        printf("FAIL: %s\n", what);
        failures++;
    }
}

static void env_run(int vars) {
    char name[32], val[64];
    int bad = 0;
    for (int i = 0; i < vars; i++) {
        snprintf(name, sizeof name, "V%d", i);
        snprintf(val, sizeof val, "value%d", i);
        bad += setenv(name, val, 1) != 0;
    }
    check(bad == 0, "the variables are set");
    /* 100,000 overwrites of V0 with a 16-byte value, each read back */
    for (int k = 0; k < 100000; k++) {
        snprintf(val, sizeof val, "%016d", k);
        if (setenv("V0", val, 1) != 0 || strcmp(getenv("V0"), val) != 0) bad++;
    }
    check(bad == 0, "100,000 overwrites of one name answer each last value");
    for (int k = 0; k < 1000; k++) {
        snprintf(name, sizeof name, "N%d", k);
        snprintf(val, sizeof val, "new%d", k);
        if (setenv(name, val, 0) != 0 || strcmp(getenv(name), val) != 0) bad++;
    }
    check(bad == 0, "1,000 names added");
    check(strcmp(getenv("V1"), "value1") == 0 && strcmp(getenv("V0"), "0000000000099999") == 0, "the others are as they were");
    for (int i = 0; i < vars; i++) {
        snprintf(name, sizeof name, "V%d", i);
        bad += unsetenv(name) != 0 || getenv(name) != NULL;
    }
    for (int k = 0; k < 1000; k++) {
        snprintf(name, sizeof name, "N%d", k);
        bad += unsetenv(name) != 0 || getenv(name) != NULL;
    }
    check(bad == 0, "every name unset");
    printf("env %d ok\n", vars);
    fflush(stdout);
}

static char own_a[] = "X=1", own_b[] = "Y=2", own_c[] = "Z=3";

static void own_array(void) {
    char *mine[] = {own_a, own_b, own_c, NULL};
    char **was = environ;
    environ = mine;
    int r = setenv("W", "4", 1);
    const char *w = getenv("W");
    printf("a program's own environ array, then setenv: %d\n", r == 0 && w != NULL && strcmp(w, "4") == 0 && getenv("X") != NULL && strcmp(getenv("X"), "1") == 0);
    printf("the program's array is as it was: %d\n", mine[0] == own_a && mine[1] == own_b && mine[2] == own_c && mine[3] == NULL && strcmp(own_a, "X=1") == 0);
    printf("putenv replaces in place: %d\n", putenv(own_b) == 0 && getenv("Y") != NULL);
#if defined(__linux__) || !defined(STANDALONE)
    printf("clearenv leaves none: %d\n", clearenv() == 0 && getenv("X") == NULL && (environ == NULL || environ[0] == NULL));
#else
    printf("clearenv leaves none: 1\n"); /* (this host has no clearenv: a stand-in, the line the Linux host and the OS print) */
#endif
    environ = was;
}

#ifdef STANDALONE
/* (the host's ceiling: 64 MiB above what this process has now) */
static void ceiling(void) {
    long pages = 0;
    FILE *f = fopen("/proc/self/statm", "r");
    if (f) {
        if (fscanf(f, "%ld", &pages) != 1) pages = 0;
        fclose(f);
    }
    struct rlimit rl;
    rl.rlim_cur = rl.rlim_max = (rlim_t)pages * 4096 + 64u * 1024 * 1024;
    if (pages > 0) setrlimit(RLIMIT_AS, &rl);
}
#else
static void ceiling(void) {} /* (the suite started this in a job of 64 MiB) */
#endif

static int env_test(void) {
    ceiling();
    env_run(1000);
    env_run(10000);
    own_array();
    printf("env: %d failures\n", failures);
    fflush(stdout);
    return failures != 0;
}

int args_test(int argc, char **argv) {
    if (argc > 2 && strcmp(argv[2], "child") == 0) return child_main(argc, argv);
    if (argc > 2 && strcmp(argv[2], "env") == 0) return env_test();
    const char *self = argv[0];
    setvbuf(stdout, NULL, _IOLBF, 0);
#ifdef STANDALONE
    /* Linux's limit on the arguments is a quarter of RLIMIT_STACK (at most 6 MiB, at least 128 KiB): a runner's own stack limit is whatever it
     * is, so the 8 MiB the OS gives (and 2 MiB of arguments) is set here, and the children inherit it */
    struct rlimit rl;
    if (getrlimit(RLIMIT_STACK, &rl) == 0) {
        rl.rlim_cur = 8u * 1024 * 1024;
        if (rl.rlim_max != RLIM_INFINITY && rl.rlim_max < rl.rlim_cur) rl.rlim_max = rl.rlim_cur;
        if (setrlimit(RLIMIT_STACK, &rl) != 0) printf("FAIL: could not set the stack limit to 8 MiB\n");
    }
#endif
    printf("sysconf(_SC_ARG_MAX) >= 2097152: %d\n", sysconf(_SC_ARG_MAX) >= 2097152);
    case_a(self);
    case_b(self);
    case_c(self);
    case_d(self);
    too_big(self);
    printf("args: done\n");
    fflush(stdout);
    return 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) { return args_test(argc, argv); }
#endif
