/* OT6 (S4-SPEC, the amendments of 2026-12-30 (sixth) and (seventh); S7-SPEC, the amendment of 2026-12-30): one descriptor table for every program, handed over as the
 * bundle. The suite runs these from a real shell.
 *
 *   onetable child <label>             says on descriptor 1 "<label> tty=<isatty(1)>"; exit 0 if descriptor 1 took all of it
 *   onetable start <program> <label>   starts <program> ("probe": a Rust program; "ctest": a C one) to say the same, with each of the terminal, a pipe, a file,
 *                                      /dev/null and a socket as its descriptor 1, and says its status and what arrived there
 *   onetable env                       starts `onetable marked` with the strings that once said "the terminal" in its environment and a pipe as its output
 *   onetable marked                    (what `env` starts) */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <fcntl.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;

static int child(const char *label) {
    char line[64];
    int n = snprintf(line, sizeof line, "%s tty=%d\n", label, isatty(1));
    return write(1, line, n) == n ? 0 : 3;
}

/* Start `av` with `to` as its descriptor 1 (-1: this program's own; -2: /dev/null): the exit status, or 100 and up for a step that failed. */
static int run(char *const av[], int to) {
    posix_spawn_file_actions_t fa;
    posix_spawn_file_actions_init(&fa);
    if (to >= 0)
        posix_spawn_file_actions_adddup2(&fa, to, 1);
    else if (to == -2)
        posix_spawn_file_actions_addopen(&fa, 1, "/dev/null", O_WRONLY, 0);
    fflush(stdout);
    pid_t pid;
    int st, e = posix_spawn(&pid, av[0], &fa, NULL, av, environ);
    posix_spawn_file_actions_destroy(&fa);
    if (e != 0) return 100;
    if (waitpid(pid, &st, 0) != pid || !WIFEXITED(st)) return 101;
    return WEXITSTATUS(st);
}

/* All of `fd` to its end (what arrived), as a string */
static const char *arrived(int fd) {
    static char got[128];
    ssize_t n;
    size_t at = 0;
    while (at < sizeof got - 1 && (n = read(fd, got + at, sizeof got - 1 - at)) > 0) at += n;
    got[at] = 0;
    return got;
}

static int start(const char *program, char *label) {
    char *probe[] = {"/bin/probe", "one", label, NULL};
    char *ctest[] = {"/bin/ctest", "onetable", "child", label, NULL};
    char *const *av = strcmp(program, "probe") == 0 ? probe : ctest;
    static const char *const names[] = {"terminal", "pipe", "file", "devnull", "socket"};
    for (int i = 0; i < 5; i++) {
        /* what the program gets, and what is read back */
        int to = -1, back = -1;
        if (i == 1 || i == 4) {
            int p[2];
            if (i == 1 ? pipe2(p, O_CLOEXEC) : socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, p)) return 10 + i;
            back = p[0];
            to = p[1];
        } else if (i == 2) {
            to = open("/tmp/onetable", O_CREAT | O_RDWR | O_TRUNC | O_CLOEXEC, 0600);
            if (to < 0) return 10 + i;
        } else if (i == 3) {
            to = -2;
        }
        int status = run(av, to);
        const char *got = "";
        if (i == 2) {
            if (lseek(to, 0, SEEK_SET) != 0) return 20 + i;
            got = arrived(to);
            close(to);
            unlink("/tmp/onetable");
        } else if (back >= 0) {
            close(to);
            got = arrived(back);
            close(back);
        }
        printf("%s: status %d%s%s", names[i], status, *got ? ", " : "\n", got);
    }
    return 0;
}

static int env(void) {
    static const char *const names[] = {"STDIN", "STDOUT", "STDERR"};
    for (int i = 0; i < 3; i++)
        if (setenv(names[i], "tty", 1)) return 1;
    char *av[] = {"/bin/ctest", "onetable", "marked", NULL};
    int p[2];
    if (pipe2(p, O_CLOEXEC)) return 2;
    int status = run(av, p[1]);
    close(p[1]);
    const char *got = arrived(p[0]);
    printf("env: status %d, %s", status, got);
    return 0;
}

static int marked(void) {
    static const char *const names[] = {"STDIN", "STDOUT", "STDERR"};
    /* the strings are ordinary environment: they arrive as they were set */
    for (int i = 0; i < 3; i++) {
        const char *v = getenv(names[i]);
        if (v == NULL || strcmp(v, "tty") != 0) return 10 + i;
    }
    return child("marked");
}

int onetable_test(int argc, char **argv) {
    const char *mode = argc > 2 ? argv[2] : "";
    if (strcmp(mode, "child") == 0 && argc > 3) return child(argv[3]);
    if (strcmp(mode, "start") == 0 && argc > 4) return start(argv[3], argv[4]);
    if (strcmp(mode, "env") == 0) return env();
    if (strcmp(mode, "marked") == 0) return marked();
    return 99;
}
