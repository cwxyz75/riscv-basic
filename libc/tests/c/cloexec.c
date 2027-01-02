/* DSC1: close-on-exec. The bit belongs to a descriptor (`dup` clears it), every call that makes a descriptor can set it, and an `exec` that
 * waits for its program has let go of its own descriptors, so that a pipe's reader hears the end. The transcript of `cloexec flags` is a
 * Linux host's (`cloexec.expected`; `scripts/posix_tests.py --cloexec-c`), and the OS's run must print the same. The exec cases print nothing on
 * success: they end with an exit status (the suite's `a_reader_sees_the_end_when_an_exec_ed_writer_exits` and `a_failed_exec_keeps_every_descriptor`).
 *
 *   cloexec flags <dir>   the flag of every call that makes a descriptor, read back with F_GETFD
 *   cloexec exec <dir>    a `fork` child's exec (the waiter) and a `vfork` child's; ends 0 or with the number of the step that failed
 *   cloexec failed <dir>  an exec that is refused changes nothing
 *   cloexec writer        (the program the exec cases start)
 *   cloexec waiter        (and another that only waits for a byte on its standard input) */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <spawn.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/signalfd.h>
#include <sys/socket.h>
#include <sys/timerfd.h>
#include <sys/wait.h>

extern char **environ;

static int failures;

#define CHECK(cond, what)                                                                                             \
    do {                                                                                                              \
        if (cond)                                                                                                     \
            printf("ok: %s\n", what);                                                                                 \
        else {                                                                                                        \
            printf("FAIL: %s (errno %d)\n", what, errno);                                                             \
            failures++;                                                                                               \
        }                                                                                                             \
        fflush(stdout);                                                                                               \
    } while (0)

static int bit(int fd) { return fd < 0 ? -2 : fcntl(fd, F_GETFD); }

/* the bit of `fd`, the descriptor closed after */
static int bit_of(int fd) {
    int b = bit(fd);
    if (fd >= 0) close(fd);
    return b;
}

static int flags_test(const char *dir) {
    char path[256];
    snprintf(path, sizeof path, "%s/cloexec.%d", dir, (int)getpid());
    int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(fd >= 0 && bit(fd) == 0, "open without O_CLOEXEC leaves the bit clear");
    close(fd);
    CHECK(bit_of(open(path, O_RDWR | O_CLOEXEC)) == FD_CLOEXEC, "open with O_CLOEXEC sets it");
    CHECK(bit_of(openat(AT_FDCWD, path, O_RDONLY | O_CLOEXEC)) == FD_CLOEXEC, "openat with O_CLOEXEC sets it");
    CHECK(bit_of(openat(AT_FDCWD, path, O_RDONLY)) == 0, "openat without it does not");
    FILE *f = fopen(path, "re");
    CHECK(f && bit(fileno(f)) == FD_CLOEXEC, "fopen with \"e\" sets it");
    if (f) fclose(f);
    f = fopen(path, "r");
    CHECK(f && bit(fileno(f)) == 0, "fopen without it does not");
    if (f) fclose(f);
#ifndef STANDALONE
    /* (OS only, silent: glibc's `fdopen` ignores the "e", musl's honours it) */
    int plain = open(path, O_RDONLY);
    f = fdopen(plain, "re");
    if (!(f && bit(fileno(f)) == FD_CLOEXEC)) {
        printf("FAIL: fdopen with \"e\" sets it\n");
        failures++;
    }
    if (f) fclose(f);
#endif
    unlink(path);

    char tmpl[256];
    snprintf(tmpl, sizeof tmpl, "%s/cxXXXXXX", dir);
    int t = mkostemp(tmpl, O_CLOEXEC);
    CHECK(t >= 0 && bit(t) == FD_CLOEXEC, "mkostemp with O_CLOEXEC sets it");
    if (t >= 0) close(t);
    unlink(tmpl);
    snprintf(tmpl, sizeof tmpl, "%s/cxXXXXXX", dir);
    t = mkostemp(tmpl, 0);
    CHECK(t >= 0 && bit(t) == 0, "mkostemp without it does not");
    if (t >= 0) close(t);
    unlink(tmpl);

    int p[2];
    CHECK(pipe(p) == 0 && bit(p[0]) == 0 && bit(p[1]) == 0, "pipe leaves both clear");
    close(p[0]);
    close(p[1]);
    CHECK(pipe2(p, O_CLOEXEC) == 0 && bit(p[0]) == FD_CLOEXEC && bit(p[1]) == FD_CLOEXEC, "pipe2 with O_CLOEXEC sets both");
    close(p[0]);
    close(p[1]);
    CHECK(pipe2(p, 0) == 0 && bit(p[0]) == 0 && bit(p[1]) == 0, "pipe2 without flags leaves both clear");
    close(p[0]);
    close(p[1]);
    CHECK(pipe2(p, O_NONBLOCK) == 0 && (fcntl(p[0], F_GETFL) & O_NONBLOCK) && (fcntl(p[1], F_GETFL) & O_NONBLOCK), "pipe2 with O_NONBLOCK makes both ends non-blocking");
    close(p[0]);
    close(p[1]);
    CHECK(pipe2(p, 0x40000000) < 0 && errno == EINVAL, "pipe2 refuses a flag it does not know");

    /* dup, dup2, dup3 and F_DUPFD: the copy never has the original's bit */
    int c = open(path, O_RDWR | O_CREAT | O_CLOEXEC, 0600);
    CHECK(c >= 0 && bit(c) == FD_CLOEXEC, "a close-on-exec descriptor");
    CHECK(bit_of(dup(c)) == 0, "dup clears it");
    CHECK(bit_of(fcntl(c, F_DUPFD, 0)) == 0, "F_DUPFD clears it");
    CHECK(bit_of(fcntl(c, F_DUPFD_CLOEXEC, 0)) == FD_CLOEXEC, "F_DUPFD_CLOEXEC sets it");
    int n = fcntl(c, F_DUPFD, 40);
    CHECK(n >= 40 && bit_of(n) == 0, "F_DUPFD takes the lowest from its minimum");
    CHECK(bit_of(dup2(c, 50)) == 0, "dup2 clears it");
    CHECK(dup3(c, 51, O_CLOEXEC) == 51 && bit(51) == FD_CLOEXEC, "dup3 with O_CLOEXEC sets it");
    close(51);
    CHECK(dup3(c, 51, 0) == 51 && bit(51) == 0, "dup3 without it clears it");
    CHECK(dup3(c, 51, O_CLOEXEC) == 51 && dup3(c, 51, 0) == 51 && bit(51) == 0, "dup3 onto an open descriptor says what the new bit is");
    close(51);
    CHECK(dup3(c, c, O_CLOEXEC) < 0 && errno == EINVAL, "dup3 onto itself is EINVAL");
    CHECK(dup3(c, 52, 0x40000000) < 0 && errno == EINVAL, "dup3 refuses a flag it does not know");
    CHECK(dup2(c, c) == c && bit(c) == FD_CLOEXEC, "dup2 onto itself changes nothing, the bit included");
    CHECK(dup3(-1, 52, 0) < 0 && errno == EBADF, "dup3 of a closed descriptor is EBADF");
    /* F_SETFD and F_GETFD */
    CHECK(fcntl(c, F_SETFD, 0) == 0 && bit(c) == 0, "F_SETFD clears it");
    CHECK(fcntl(c, F_SETFD, FD_CLOEXEC) == 0 && bit(c) == FD_CLOEXEC, "and sets it");
    int d = dup(c);
    CHECK(d >= 0 && bit(d) == 0 && fcntl(d, F_SETFD, FD_CLOEXEC) == 0 && bit(c) == FD_CLOEXEC && bit(d) == FD_CLOEXEC, "two descriptors of one description have a bit each");
    CHECK(fcntl(d, F_SETFD, 0) == 0 && bit(c) == FD_CLOEXEC && bit(d) == 0, "and setting one leaves the other");
    close(d);
    close(c);
    unlink(path);
    CHECK(fcntl(c, F_GETFD) < 0 && errno == EBADF, "F_GETFD of a closed descriptor is EBADF");
    CHECK(fcntl(-1, F_SETFD, 0) < 0 && errno == EBADF, "F_SETFD of -1 is EBADF");

    /* the kinds that are not files */
    int sv[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, sv) == 0 && bit(sv[0]) == FD_CLOEXEC && bit(sv[1]) == FD_CLOEXEC, "socketpair with SOCK_CLOEXEC sets both");
    close(sv[0]);
    close(sv[1]);
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0 && bit(sv[0]) == 0 && bit(sv[1]) == 0, "socketpair without it leaves both clear");
    close(sv[0]);
    close(sv[1]);
    CHECK(bit_of(eventfd(0, EFD_CLOEXEC)) == FD_CLOEXEC, "eventfd with EFD_CLOEXEC sets it");
    CHECK(bit_of(eventfd(0, 0)) == 0, "eventfd without it does not");
    CHECK(bit_of(timerfd_create(CLOCK_MONOTONIC, TFD_CLOEXEC)) == FD_CLOEXEC, "timerfd_create with TFD_CLOEXEC sets it");
    CHECK(bit_of(timerfd_create(CLOCK_MONOTONIC, 0)) == 0, "timerfd_create without it does not");
    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGUSR1);
    CHECK(bit_of(signalfd(-1, &mask, SFD_CLOEXEC)) == FD_CLOEXEC, "signalfd with SFD_CLOEXEC sets it");
    CHECK(bit_of(signalfd(-1, &mask, 0)) == 0, "signalfd without it does not");
    CHECK(bit_of(epoll_create1(EPOLL_CLOEXEC)) == FD_CLOEXEC, "epoll_create1 with EPOLL_CLOEXEC sets it");
    CHECK(bit_of(epoll_create1(0)) == 0, "epoll_create1 without it does not");

    /* the parent's end of a popen: ours alone */
    FILE *pf = popen("true", "we");
    CHECK(pf && bit(fileno(pf)) == FD_CLOEXEC, "popen's parent end is close-on-exec");
    if (pf) pclose(pf);
    pf = popen("true", "re");
    CHECK(pf && bit(fileno(pf)) == FD_CLOEXEC, "in either direction");
    if (pf) pclose(pf);
#ifndef STANDALONE
    /* (OS only, silent: glibc leaves the end of a plain-mode popen inheritable) */
    pf = popen("true", "w");
    if (!(pf && bit(fileno(pf)) == FD_CLOEXEC)) {
        printf("FAIL: popen's parent end without \"e\" is close-on-exec\n");
        failures++;
    }
    if (pf) pclose(pf);
#endif
    printf("cloexec flags: %d failures\n", failures);
    return failures != 0;
}

/* ---- exec ---- */

static const char *self_path;

static void on_alarm(int sig) {
    (void)sig;
    static const char m[] = "FAIL: the bound ended a wait that should not have lasted\n";
    write(1, m, sizeof m - 1);
    _exit(3);
}

/* a program for the cases: `writer` says hi on its standard output; both then read their standard input to its end, and end 0 if it was one `x` */
static int writer_main(int say) {
    if (say && write(1, "hi", 2) != 2) return 5;
    char c[4];
    int n = 0, r;
    while ((r = (int)read(0, c + n, (size_t)(sizeof c - n))) > 0) n += r;
    return r == 0 && n == 1 && c[0] == 'x' ? 0 : 4;
}

/* read until the end: the number of bytes, -1 if a read failed */
static int read_to_end(int fd, char *buf, int cap) {
    int n = 0;
    for (;;) {
        int r = (int)read(fd, buf + n, (size_t)(cap - n));
        if (r < 0) return -1;
        if (r == 0) return n;
        n += r;
    }
}

/* (the cases move descriptors onto 0 to 2: any of them that is empty is filled with a pipe end first. The library puts a dead end there at start, so none is) */
static void fill_standard_streams(void) {
    for (int i = 0; i < 3; i++) {
        int p[2];
        if (fcntl(i, F_GETFD) < 0 && pipe(p) != 0) return;
    }
}

/* A child `exec`s a program that reads its standard input to the end. Every other descriptor of the parent's is close-on-exec (as a careful program makes them), so the
 * program's input ends when the parent closes its write end: that is, only if the process that waits for the program (the `fork` child, here) has let go of the copy it
 * inherited. Without that, the program waits for the end of its input, the waiting process for the program, and the parent for its output to end. */
static int run_exec(int use_vfork) {
    int out[2], cmd[2], probe[2], sp[2];
    if (pipe2(out, O_CLOEXEC) || pipe2(cmd, O_CLOEXEC) || pipe2(probe, O_CLOEXEC) || socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, sp)) return 10;
    int ep = epoll_create1(EPOLL_CLOEXEC);
    int ev = eventfd(0, EFD_CLOEXEC);
    char *av[] = {(char *)self_path, "cloexec", "writer", NULL};
    fflush(stdout);
    pid_t p = use_vfork ? vfork() : fork();
    if (p == 0) {
        /* the child: the pipes are its standard input and output (dup2 clears the bit on those two; the rest it still holds are close-on-exec) */
        if (dup2(out[1], 1) != 1 || dup2(cmd[0], 0) != 0) _exit(11);
        execv(self_path, av);
        _exit(127);
    }
    if (p < 0) return 12;
    signal(SIGALRM, on_alarm);
    alarm(20);
    char buf[16];
    int got = 0;
    while (got < 2) {
        int r = (int)read(out[0], buf + got, (size_t)(2 - got));
        if (r <= 0) return 13;
        got += r;
    }
    if (memcmp(buf, "hi", 2) != 0) return 13;
    /* the program holds nothing of ours but its two streams, and the process that waits for it holds nothing at all: the far end of the socketpair is not in the child */
    close(sp[1]);
    if (read_to_end(sp[0], buf, sizeof buf) != 0) return 14;
    if (write(cmd[1], "x", 1) != 1) return 15;
    close(cmd[1]);
    close(cmd[0]);
    close(out[1]);
    /* the end of its input is the program's end; the end of its output is ours (it hangs here without the release) */
    if (read_to_end(out[0], buf, sizeof buf) != 0) return 16;
    int st = 0;
    if (waitpid(p, &st, 0) != p) return 17;
    alarm(0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) return 18;
    /* the parent's own descriptors are as they were (above all after a `vfork` child's exec, which is the parent: it lets go of nothing) */
    if (write(probe[1], "p", 1) != 1 || read(probe[0], buf, 1) != 1) return 19;
    if (bit(ep) != FD_CLOEXEC || bit(ev) != FD_CLOEXEC || bit(sp[0]) != FD_CLOEXEC) return 20;
    close(ep);
    close(ev);
    close(out[0]);
    close(sp[0]);
    close(probe[0]);
    close(probe[1]);
    return 0;
}

/* a standard stream marked close-on-exec is not passed (`posix_spawn` and `exec`): the program has a dead end there, and the pipe's reader hears the end at once,
 * with the program still running */
static int spawn_without_stdout(void) {
    int out[2], cmd[2];
    if (pipe2(out, O_CLOEXEC) || pipe2(cmd, O_CLOEXEC)) return 20;
    char *av[] = {(char *)self_path, "cloexec", "waiter", NULL};
    int was_in = dup(0), was_out = dup(1);
    if (dup2(out[1], 1) != 1 || dup2(cmd[0], 0) != 0) return 21;
    fcntl(1, F_SETFD, FD_CLOEXEC);
    pid_t p = -1;
    int r = posix_spawn(&p, self_path, NULL, NULL, av, environ);
    if (was_in >= 0) {
        dup2(was_in, 0);
        close(was_in);
    }
    dup2(was_out, 1);
    close(was_out);
    if (r != 0) return 22;
    close(out[1]);
    close(cmd[0]);
    signal(SIGALRM, on_alarm);
    alarm(20);
    char buf[4];
    if (read_to_end(out[0], buf, sizeof buf) != 0) return 23;
    if (write(cmd[1], "x", 1) != 1) return 24;
    close(cmd[1]);
    int st = 0;
    if (waitpid(p, &st, 0) != p) return 25;
    alarm(0);
    close(out[0]);
    return WIFEXITED(st) && WEXITSTATUS(st) == 0 ? 0 : 26;
}

/* a `vfork` whose child only ends: the parent goes on with the mask it had */
static int vfork_keeps_the_mask(void) {
    sigset_t mine, after, was;
    sigemptyset(&mine);
    sigaddset(&mine, SIGHUP);
    sigaddset(&mine, SIGUSR2);
    if (sigprocmask(SIG_SETMASK, &mine, &was) != 0) return 1;
    pid_t p = vfork();
    if (p == 0) _exit(0);
    if (p < 0) return 2;
    if (sigprocmask(SIG_SETMASK, &was, &after) != 0) return 3;
    for (int s = 1; s <= 64; s++)
        if (sigismember(&after, s) != sigismember(&mine, s)) return 4;
    int st = 0;
    return waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0 ? 0 : 5;
}

static int exec_test(void) {
    fill_standard_streams();
    int r = run_exec(0);
    if (r) return r;
    r = run_exec(1);
    if (r) return 30 + r;
    r = vfork_keeps_the_mask();
    if (r) return 70 + r;
    r = spawn_without_stdout();
    return r ? 60 + r : 0;
}

/* an exec that is refused changes nothing: every descriptor is as it was */
static int failed_test(const char *dir) {
    char path[256], big[(1 << 17) + 1];
    fill_standard_streams();
    snprintf(path, sizeof path, "%s/cloexec.failed.%d", dir, (int)getpid());
    int f = open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    int p[2], sp[2];
    if (f < 0 || pipe(p) || socketpair(AF_UNIX, SOCK_STREAM, 0, sp)) return 10;
    int ep = epoll_create1(0), ev = eventfd(0, 0);
    int cx = dup(f);
    fcntl(cx, F_SETFD, FD_CLOEXEC);
    if (write(f, "abc", 3) != 3) return 11;
    char *none[] = {"nothing", NULL};
    execv("/no/such/program", none);
    if (errno != ENOENT) return 12;
    /* (MAX_ARG_STRLEN is 131,072 with the NUL: a string of 131,072 characters is E2BIG on Linux and here) */
    memset(big, 'x', sizeof big - 1);
    big[sizeof big - 1] = 0;
    char *huge[] = {"huge", big, NULL};
    execv(self_path, huge);
    if (errno != E2BIG) return 13;
    /* everything still works */
    char b[8];
    if (write(p[1], "pp", 2) != 2 || read(p[0], b, 2) != 2) return 14;
    if (write(sp[0], "ss", 2) != 2 || read(sp[1], b, 2) != 2) return 15;
    uint64_t one = 1, got = 0;
    if (write(ev, &one, 8) != 8 || read(ev, &got, 8) != 8 || got != 1) return 16;
    if (lseek(f, 0, SEEK_SET) != 0 || read(f, b, 3) != 3 || memcmp(b, "abc", 3) != 0) return 17;
    if (bit(cx) != FD_CLOEXEC || bit(f) != 0 || bit(ep) < 0) return 18;
    close(f);
    close(cx);
    close(p[0]);
    close(p[1]);
    close(sp[0]);
    close(sp[1]);
    close(ep);
    close(ev);
    unlink(path);
    return 0;
}

int cloexec_test(int argc, char **argv) {
    self_path = argv[0];
    const char *mode = argc > 2 ? argv[2] : "flags";
    const char *dir = argc > 3 ? argv[3] : ".";
    if (strcmp(mode, "writer") == 0) return writer_main(1);
    if (strcmp(mode, "waiter") == 0) return writer_main(0);
    if (strcmp(mode, "exec") == 0) return exec_test();
    if (strcmp(mode, "failed") == 0) return failed_test(dir);
    return flags_test(dir);
}

#ifdef STANDALONE
int main(int argc, char **argv) {
    char *a[8] = {argv[0], "cloexec", NULL};
    int n = 2;
    for (int i = 1; i < argc && n < 7; i++) a[n++] = argv[i];
    a[n] = NULL;
    return cloexec_test(n, a);
}
#endif
