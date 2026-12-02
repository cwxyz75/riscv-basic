/* The Open POSIX Test Suite's `mmap` and `munmap` conformance tests (S11-MMAP): an independent oracle for the C library's mappings. Each test
 * is a program of its own that prints a line and returns PTS_PASS (0), PTS_FAIL (1), PTS_UNRESOLVED (2), PTS_UNSUPPORTED (4) or PTS_UNTESTED (5).
 * The sources are fetched by `make fetch-third-party` (pinned by sha256) and built by `init/build.rs` (for the OS) and `scripts/posix_tests.py`
 * (for the host) with `main` renamed, into a table of cases; which cases run is `pts.list`, and why the others do not is in `pts.skipped`.
 *
 * `ctest pts` starts each test as a process (`ctest pts one NAME`), reads what it printed and prints `NAME: exit CODE` and the output; the same
 * program built for the host prints the same transcript, which is compared (the method of `signals.c`, OD119). Without the sources the cases are
 * missing and the program says so and exits 99. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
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

int pts_test(int argc, char **argv) {
    if (&pts_ncases == NULL || &pts_cases == NULL || pts_ncases == 0) {
        printf("pts: the Open POSIX Test Suite is not fetched (make fetch-third-party)\n");
        return 99;
    }
    if (argc > 3 && strcmp(argv[2], "one") == 0) {
        for (int i = 0; i < pts_ncases; i++)
            if (strcmp(pts_cases[i].name, argv[3]) == 0) return pts_cases[i].fn();
        printf("no such case\n");
        return 3;
    }
    int passed = 0;
    for (int i = 0; i < pts_ncases; i++)
        if (run_one(argv[0], pts_cases[i].name) == 0) passed++;
    printf("pts: %d of %d passed\n", passed, pts_ncases);
    return 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) {
    return pts_test(argc, argv);
}
#endif
