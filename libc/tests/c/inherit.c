/* DSC2: a started program inherits every descriptor not marked close-on-exec, and `posix_spawn`'s file actions work on any descriptor. The transcript of
 * `inherit run` and `inherit actions` is a Linux host's (`inherit.expected`; `scripts/posix_tests.py --inherit-c`), and the OS's run must print the same;
 * the suite also holds the exit status to 0 (`a_started_program_uses_every_descriptor_it_inherits`).
 *
 *   inherit run <dir>      the parent opens one of each kind at scattered numbers (a file with its offset, both ends of a pipe and a dup of one end, a
 *                          socketpair, an eventfd, a timerfd, a signalfd, an epoll set, the working directory) and 5,000 numbers in all, starts itself as `child`
 *   inherit actions <dir>  file actions: addopen, adddup2 from a close-on-exec descriptor, addclose, addchdir_np, order, and a failing one
 *   inherit nomem <dir>    (the OS's only: the job's IPC quota is too small for the bundle) a start refused after the handles were made leaves none of them behind
 *   inherit nativefd <dir> (the OS's only: posix_spawn of the native `probe` with a file at 3)
 *   inherit report         (the OS's only: prints the descriptors it was given, then waits for a byte on 60: the suite's hostile bundles)
 *   inherit nocwd <dir>    (the OS's only, OT7: `PWD` but no working directory in the bundle)
 *   inherit rocwd <dir>    (the OS's only, OT7: a read-only working directory, and a program started from there)
 *   inherit child <dir>    (the program `run` starts: checks what it was given and says so)
 *   inherit achild <dir>   (the program `actions` starts) */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <spawn.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/resource.h>
#include <sys/signalfd.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/timerfd.h>
#include <sys/wait.h>

extern char **environ;

static int failures;
static const char *self_path;
static const char *prefix = "";

#define CHECK(cond, what)                                                                                             \
    do {                                                                                                              \
        if (cond)                                                                                                     \
            printf("%sok: %s\n", prefix, what);                                                                       \
        else {                                                                                                        \
            printf("%sFAIL: %s (errno %d)\n", prefix, what, errno);                                                   \
            failures++;                                                                                               \
        }                                                                                                             \
        fflush(stdout);                                                                                               \
    } while (0)

/* the scattered numbers of `run` (all above the low numbers the objects are first made at, which the moves would otherwise overwrite) */
enum { FILE_FD = 70, PIPE_R = 20, PIPE_W = 21, SOCK_A = 30, SOCK_B = 31, EVENT_FD = 40, TIMER_FD = 41, SIGNAL_FD = 42, EPOLL_FD = 43, PIPE_W2 = 60, CX_FD = 50, DIR_FD = 80,
       ALIAS_BASE = 100, ALIASES = 4100, FILES_BASE = 4300, FILES = 900 };

static void path_in(char *out, size_t n, const char *dir, const char *name) { snprintf(out, n, "%s/%s", dir, name); }

static int spawn_self(pid_t *p, const char *mode, const char *dir, const posix_spawn_file_actions_t *fa) {
    char *av[] = {(char *)self_path, "inherit", (char *)mode, (char *)dir, NULL};
    fflush(stdout);
    return posix_spawn(p, self_path, fa, NULL, av, environ);
}

static int wait_ok(pid_t p) {
    int st = 0;
    return waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0;
}

static const char *base_of(const char *p) {
    const char *s = strrchr(p, '/');
    return s ? s + 1 : p;
}

/* ---- the child of `run` ---- */

static int child_main(const char *dir) {
    prefix = "child ";
    char b[64];
    (void)dir;
    /* the file: its offset is the description's (the parent had read 3 bytes of "abcdefgh") */
    CHECK(lseek(FILE_FD, 0, SEEK_CUR) == 3, "the file is where the parent left it");
    CHECK(read(FILE_FD, b, 3) == 3 && memcmp(b, "def", 3) == 0, "and reads on from there");
    /* a pipe: both ends, and a dup of the writer that shares the description (O_NONBLOCK was set through one number) */
    CHECK(fcntl(PIPE_W2, F_GETFL) >= 0 && (fcntl(PIPE_W2, F_GETFL) & O_NONBLOCK) && (fcntl(PIPE_W, F_GETFL) & O_NONBLOCK), "a pipe end at two numbers is one description");
    CHECK(fcntl(PIPE_R, F_GETFD) == 0, "a pipe's reader, close-on-exec clear");
    CHECK(write(PIPE_R, "x", 1) == -1 && read(PIPE_W, b, 1) == -1, "a pipe's ends keep their way: the reader cannot be written, the writer not read");
    CHECK(write(PIPE_W2, "p", 1) == 1 && read(PIPE_R, b, 1) == 1 && b[0] == 'p', "a byte goes through the pipe by either number of its writer");
    /* a socketpair */
    CHECK(write(SOCK_A, "s", 1) == 1 && read(SOCK_B, b, 1) == 1 && b[0] == 's', "a socketpair's ends talk");
    /* the eventfd: the parent's count is here, and what this side adds is the parent's after */
    uint64_t v = 0;
    CHECK(read(EVENT_FD, &v, 8) == 8 && v == 5, "an eventfd holds the parent's count");
    v = 7;
    CHECK(write(EVENT_FD, &v, 8) == 8, "and adds to the one counter");
    /* the timerfd: armed by the parent for 20 ms */
    CHECK(read(TIMER_FD, &v, 8) == 8 && v == 1, "a timerfd armed by the parent expires here");
    /* the signalfd */
    sigset_t m;
    sigemptyset(&m);
    sigaddset(&m, SIGUSR1);
    sigprocmask(SIG_BLOCK, &m, NULL);
    raise(SIGUSR1);
    struct signalfd_siginfo si;
    CHECK(read(SIGNAL_FD, &si, sizeof si) == (ssize_t)sizeof si && si.ssi_signo == SIGUSR1, "a signalfd reads this program's own signal");
    /* the epoll set: its registration is there, with the parent's data */
    struct epoll_event ev;
    CHECK(write(PIPE_W, "q", 1) == 1 && epoll_wait(EPOLL_FD, &ev, 1, 5000) == 1 && ev.data.u64 == 0x1111 && (ev.events & EPOLLIN), "an epoll set keeps its registrations");
    CHECK(read(PIPE_R, b, 1) == 1, "and the pipe is drained");
    /* the descriptor that was close-on-exec did not come */
    CHECK(fcntl(CX_FD, F_GETFD) == -1 && errno == EBADF, "a close-on-exec descriptor is not here");
    /* the working directory: the parent's, by name and by handle */
    char cwd[512];
    CHECK(getcwd(cwd, sizeof cwd) && strcmp(base_of(cwd), "inherit.sub") == 0, "the working directory is the parent's");
    int mk = open("marker", O_RDONLY);
    CHECK(mk >= 0, "and a relative name opens in it");
    if (mk >= 0) close(mk);
    /* a directory description comes too (its right to enumerate has no call by descriptor to show it; the record's flag is pinned on the host) */
    CHECK(fcntl(DIR_FD, F_GETFD) == 0, "a directory descriptor is there");
    /* five thousand numbers: 4,100 of one pipe end (more than one record's numbers) and 900 files of their own */
    int bad = 0;
    for (int i = 0; i < ALIASES; i++) {
        int fl = fcntl(ALIAS_BASE + i, F_GETFL);
        if (fl < 0 || !(fl & O_NONBLOCK)) bad++;
    }
    CHECK(bad == 0, "4,100 numbers of one description are all there, as one description");
    bad = 0;
    for (int i = 0; i < FILES; i++) {
        char c;
        if (pread(FILES_BASE + i, &c, 1, 0) != 1 || c != (char)('A' + i % 26)) bad++;
    }
    CHECK(bad == 0, "900 files of their own are all there, each its own bytes");
    CHECK(fcntl(ALIAS_BASE - 1, F_GETFD) == -1 && fcntl(FILES_BASE + FILES, F_GETFD) == -1, "and no number beside them");
    return failures != 0;
}

/* ---- run ---- */

static int run_test(const char *dir) {
    char path[512], sub[512], b[16];
    path_in(sub, sizeof sub, dir, "inherit.sub");
    mkdir(sub, 0700);
    path_in(path, sizeof path, sub, "marker");
    int mk = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0600);
    if (mk >= 0) close(mk);
    /* the numbers: raise the limit first (the default soft limit is 1,024) */
    struct rlimit rl = {10000, 10000};
    struct rlimit have;
    if (getrlimit(RLIMIT_NOFILE, &have) == 0 && have.rlim_max < 10000) rl.rlim_cur = rl.rlim_max = have.rlim_max;
    setrlimit(RLIMIT_NOFILE, &rl);
    path_in(path, sizeof path, dir, "inherit.file");
    int f = open(path, O_CREAT | O_RDWR | O_TRUNC, 0600);
    CHECK(f >= 0 && write(f, "abcdefgh", 8) == 8 && lseek(f, 0, SEEK_SET) == 0 && read(f, b, 3) == 3, "a file with its offset at 3");
    int pr[2], sp[2];
    CHECK(pipe(pr) == 0 && socketpair(AF_UNIX, SOCK_STREAM, 0, sp) == 0, "a pipe and a socketpair");
    int ev = eventfd(0, 0), tf = timerfd_create(CLOCK_MONOTONIC, 0);
    sigset_t m;
    sigemptyset(&m);
    sigaddset(&m, SIGUSR1);
    int sf = signalfd(-1, &m, 0), ep = epoll_create1(0);
    CHECK(ev >= 0 && tf >= 0 && sf >= 0 && ep >= 0, "an eventfd, a timerfd, a signalfd and an epoll set");
    int cx = open(path, O_RDONLY | O_CLOEXEC);
    int ok = dup2(f, FILE_FD) == FILE_FD && dup2(pr[0], PIPE_R) == PIPE_R && dup2(pr[1], PIPE_W) == PIPE_W && dup2(sp[0], SOCK_A) == SOCK_A &&
             dup2(sp[1], SOCK_B) == SOCK_B && dup2(ev, EVENT_FD) == EVENT_FD && dup2(tf, TIMER_FD) == TIMER_FD && dup2(sf, SIGNAL_FD) == SIGNAL_FD &&
             dup2(ep, EPOLL_FD) == EPOLL_FD && dup2(pr[1], PIPE_W2) == PIPE_W2 && dup2(cx, CX_FD) == CX_FD;
    close(f); close(pr[0]); close(pr[1]); close(sp[0]); close(sp[1]); close(ev); close(tf); close(sf); close(ep); close(cx);
    CHECK(ok, "all of them at scattered numbers");
    fcntl(CX_FD, F_SETFD, FD_CLOEXEC);
    fcntl(PIPE_W, F_SETFL, O_NONBLOCK);
    struct epoll_event e = {.events = EPOLLIN, .data = {.u64 = 0x1111}};
    CHECK(epoll_ctl(EPOLL_FD, EPOLL_CTL_ADD, PIPE_R, &e) == 0, "the pipe is in the epoll set");
    uint64_t five = 5;
    CHECK(write(EVENT_FD, &five, 8) == 8, "the eventfd counts 5");
    struct itimerspec its = {.it_value = {.tv_sec = 0, .tv_nsec = 20 * 1000 * 1000}};
    CHECK(timerfd_settime(TIMER_FD, 0, &its, NULL) == 0, "the timerfd is armed for 20 ms");
    /* 4,100 numbers of one description (the pipe's writer, non-blocking), and 900 files of their own */
    int made = 0;
    for (int i = 0; i < ALIASES; i++) made += dup2(PIPE_W, ALIAS_BASE + i) == ALIAS_BASE + i;
    path_in(path, sizeof path, dir, "inherit.letters");
    int lf = open(path, O_CREAT | O_RDWR | O_TRUNC, 0600);
    char letters[26];
    for (int i = 0; i < 26; i++) letters[i] = 'A' + i;
    ok = lf >= 0 && write(lf, letters, 26) == 26;
    close(lf);
    int files = 0;
    for (int i = 0; ok && i < FILES; i++) {
        char one[2] = {(char)('A' + i % 26), 0};
        char nm[600];
        snprintf(nm, sizeof nm, "%s/inherit.f%d", dir, i);
        int g = open(nm, O_CREAT | O_RDWR | O_TRUNC, 0600);
        if (g >= 0 && write(g, one, 1) == 1 && dup2(g, FILES_BASE + i) == FILES_BASE + i) files++;
        if (g >= 0) close(g);
    }
    CHECK(made == ALIASES && files == FILES, "5,000 numbers in all");
    int dd = open(sub, O_RDONLY | O_DIRECTORY);
    CHECK(dd >= 0 && dup2(dd, DIR_FD) == DIR_FD, "a directory at its own number");
    if (dd >= 0) close(dd);
    CHECK(chdir(sub) == 0, "the working directory is a subdirectory");
    pid_t p = -1;
    int r = spawn_self(&p, "child", dir, NULL);
    int ended = r == 0 && wait_ok(p); /* (nothing is printed between the start and the end: the program's lines come first, whichever side runs first) */
    CHECK(r == 0, "the program is started with no file actions");
    CHECK(ended, "and ends 0");
    uint64_t v = 0;
    CHECK(read(EVENT_FD, &v, 8) == 8 && v == 7, "what the program added to the eventfd is the one counter's");
    CHECK(lseek(FILE_FD, 0, SEEK_CUR) == 6, "the file's offset moved with the program's reads");
    chdir("/");
    for (int i = 0; i < 900; i++) {
        char nm[600];
        snprintf(nm, sizeof nm, "%s/inherit.f%d", dir, i);
        unlink(nm);
    }
    path_in(path, sizeof path, dir, "inherit.file");
    unlink(path);
    path_in(path, sizeof path, dir, "inherit.letters");
    unlink(path);
    path_in(path, sizeof path, sub, "marker");
    unlink(path);
    rmdir(sub);
    return failures != 0;
}

/* ---- file actions ---- */

static int achild_main(const char *dir) {
    prefix = "child ";
    (void)dir;
    char b[16];
    CHECK(read(7, b, 5) == 5 && memcmp(b, "hello", 5) == 0, "addopen: the file is descriptor 7");
    CHECK(write(9, "w", 1) == 1 && read(8, b, 1) == 1 && b[0] == 'w', "adddup2: the pipe's writer is 9 and its reader 8 (the reader was opened close-on-exec)");
    CHECK(fcntl(11, F_GETFD) == 0, "adddup2 from a close-on-exec descriptor makes one that is not");
    CHECK(fcntl(12, F_GETFD) == -1 && errno == EBADF, "addclose: closed after it was copied");
    CHECK(fcntl(13, F_GETFD) == 0 && fcntl(14, F_GETFD) == 0, "order: a copy of a copy");
    CHECK(fcntl(15, F_GETFD) == 0, "adddup2 onto itself keeps a close-on-exec descriptor");
    CHECK(fcntl(16, F_GETFD) == -1 && errno == EBADF, "and one that was only close-on-exec is not passed");
    char cwd[512];
    CHECK(getcwd(cwd, sizeof cwd) && strcmp(base_of(cwd), "inherit.sub") == 0, "addchdir_np: the working directory");
    CHECK(read(17, b, 3) == 3 && memcmp(b, "rel", 3) == 0, "addopen after addchdir_np: a relative name is opened in the new directory");
    CHECK(fcntl(18, F_GETFD) == -1 && errno == EBADF, "addclose of a descriptor that was never open is no error");
    return failures != 0;
}

static int actions_test(const char *dir) {
    char path[512], sub[512], rel[600];
    path_in(sub, sizeof sub, dir, "inherit.sub");
    mkdir(sub, 0700);
    path_in(path, sizeof path, dir, "inherit.hello");
    int f = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0600);
    CHECK(f >= 0 && write(f, "hello", 5) == 5, "a file to open");
    close(f);
    int cx[2];
    CHECK(pipe2(cx, O_CLOEXEC) == 0, "a pipe made close-on-exec");
    int spare = open(path, O_RDONLY | O_CLOEXEC);
    int spare2 = open(path, O_RDONLY);
    fcntl(spare2, F_SETFD, FD_CLOEXEC);
    /* 15: close-on-exec, and an action that dup2s it onto itself keeps it for the program; 16: close-on-exec and left alone */
    dup2(spare2, 15);
    close(spare2);
    spare2 = 15;
    fcntl(15, F_SETFD, FD_CLOEXEC);
    int s16 = open(path, O_RDONLY | O_CLOEXEC);
    dup2(s16, 16);
    close(s16);
    fcntl(16, F_SETFD, FD_CLOEXEC);
    posix_spawn_file_actions_t fa;
    posix_spawn_file_actions_init(&fa);
    CHECK(posix_spawn_file_actions_addopen(&fa, 7, path, O_RDONLY, 0) == 0, "addopen");
    CHECK(posix_spawn_file_actions_adddup2(&fa, cx[1], 9) == 0 && posix_spawn_file_actions_adddup2(&fa, cx[0], 8) == 0, "adddup2 of both ends");
    CHECK(posix_spawn_file_actions_adddup2(&fa, cx[0], 12) == 0 && posix_spawn_file_actions_adddup2(&fa, 12, 13) == 0 &&
              posix_spawn_file_actions_adddup2(&fa, 13, 14) == 0 && posix_spawn_file_actions_addclose(&fa, 12) == 0,
          "adddup2 of a copy, a copy of that, and addclose of the first");
    CHECK(posix_spawn_file_actions_adddup2(&fa, spare, 11) == 0 && posix_spawn_file_actions_adddup2(&fa, 15, 15) == 0, "adddup2 from a close-on-exec descriptor, and onto itself");
    CHECK(posix_spawn_file_actions_addchdir_np(&fa, sub) == 0, "addchdir_np");
    path_in(rel, sizeof rel, sub, "inherit.rel");
    int rf = open(rel, O_CREAT | O_WRONLY | O_TRUNC, 0600);
    CHECK(rf >= 0 && write(rf, "rel", 3) == 3, "a file in the new directory");
    close(rf);
    CHECK(posix_spawn_file_actions_addopen(&fa, 17, "inherit.rel", O_RDONLY, 0) == 0 && posix_spawn_file_actions_addclose(&fa, 18) == 0, "addopen of a relative name, and addclose of a descriptor not open");
    pid_t p = -1;
    int r = spawn_self(&p, "achild", dir, &fa);
    int ended = r == 0 && wait_ok(p);
    CHECK(r == 0, "the program is started with the actions");
    CHECK(ended, "and ends 0");
    posix_spawn_file_actions_destroy(&fa);
    /* the caller's own table and directory are as they were */
    char cwd[512];
    CHECK(fcntl(7, F_GETFD) == -1, "the caller has no descriptor 7: the action's open was the program's");
    CHECK(fcntl(cx[0], F_GETFD) == FD_CLOEXEC, "the caller's close-on-exec pipe is as it was");
    CHECK(!(getcwd(cwd, sizeof cwd) && strcmp(base_of(cwd), "inherit.sub") == 0), "and so is its working directory");
    /* a failing action fails the call with its errno and nothing is started */
    posix_spawn_file_actions_init(&fa);
    posix_spawn_file_actions_addopen(&fa, 7, path, O_RDONLY, 0);
    path_in(sub, sizeof sub, dir, "inherit.missing");
    posix_spawn_file_actions_addopen(&fa, 8, sub, O_RDONLY, 0);
    p = -1;
    r = spawn_self(&p, "achild", dir, &fa);
    CHECK(r == ENOENT && p == -1, "addopen of a file that is not there fails the call with ENOENT");
    posix_spawn_file_actions_destroy(&fa);
    posix_spawn_file_actions_init(&fa);
    posix_spawn_file_actions_adddup2(&fa, 900, 9);
    r = spawn_self(&p, "achild", dir, &fa);
    CHECK(r == EBADF && p == -1, "adddup2 of a descriptor that is not open fails with EBADF");
    posix_spawn_file_actions_destroy(&fa);
    int any = 0;
    CHECK(waitpid(-1, &any, WNOHANG) == -1 && errno == ECHILD, "and no program was started");
    close(cx[0]); close(cx[1]); close(spare); close(spare2); close(16);
    path_in(sub, sizeof sub, dir, "inherit.sub");
    unlink(rel);
    rmdir(sub);
    unlink(path);
    return failures != 0;
}

/* a hostile bundle: the descriptors that came, then a wait for a byte on 60 (the suite looks at what the refused records' handles did meanwhile) */
static int report_main(void) {
    char line[1024];
    int n = snprintf(line, sizeof line, "open:");
    for (int fd = 0; fd < 200 && n < 1000; fd++)
        if (fcntl(fd, F_GETFD) != -1) n += snprintf(line + n, sizeof line - n, " %d", fd);
    line[n++] = '\n';
    if (write(1, line, n) != n) return 2;
    char b;
    return read(60, &b, 1) == 1 ? 0 : 3;
}

/* the start is refused (the job has no room for the bundle's queue): the duplicates made for it were all closed again, which a pipe shows: its reader hears the end once
 * this program closes its own writer, and a leaked duplicate of the writer would keep it from it */
static int nomem_test(const char *dir) {
    char path[512];
    path_in(path, sizeof path, dir, "inherit.nomem");
    /* The pipe comes first, so its duplicate is in the first message, which is already queued when the quota refuses a later one. */
    int p[2];
    CHECK(pipe(p) == 0, "a pipe");
    int f = open(path, O_CREAT | O_RDWR | O_TRUNC, 0600);
    CHECK(f >= 0, "a file");
    int made = 0;
    for (int i = 0; i < 900; i++) made += open(path, O_RDWR) >= 0;
    CHECK(made == 900, "900 more descriptions of it");
    pid_t pid = -1;
    int r = spawn_self(&pid, "child", dir, NULL);
    CHECK(r == ENOMEM && pid == -1, "the start is refused with ENOMEM");
    char b;
    close(p[1]);
    fcntl(p[0], F_SETFL, O_NONBLOCK);
    CHECK(read(p[0], &b, 1) == 0, "and no duplicate of the pipe's writer is left");
    int q[2];
    CHECK(pipe(q) == 0 && write(q[1], "x", 1) == 1 && read(q[0], &b, 1) == 1, "the descriptors still work");
    unlink(path);
    return failures != 0;
}

/* ---- OT2 (the OS's only): a native program, which links the C library, uses what it inherits ---- */

static int nativefd_main(const char *dir) {
    char path[256];
    path_in(path, sizeof path, dir, "nativefd");
    int f = open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    posix_spawn_file_actions_t fa;
    posix_spawn_file_actions_init(&fa);
    posix_spawn_file_actions_adddup2(&fa, f, 3);
    char *av[] = {"probe", "fd", "3", NULL};
    pid_t p;
    int ok = f >= 0 && posix_spawn(&p, "/bin/probe", &fa, NULL, av, environ) == 0 && wait_ok(p);
    char b[32] = {0};
    ok = ok && pread(f, b, sizeof b - 1, 0) > 0 && strcmp(b, "written to 3\n") == 0;
    CHECK(ok, "a native program writes to descriptor 3 (posix_spawn, adddup2)");
    posix_spawn_file_actions_destroy(&fa);
    close(f);
    unlink(path);
    return failures != 0;
}

/* ---- OT7 (the OS's only): the working directory is the bundle's record and nothing else ---- */

/* `nocwd`: started with `PWD` set and `/` and `/tmp` in its namespace, but no working directory in its bundle. */
static int nocwd_test(const char *dir) {
    const char *pwd = getenv("PWD");
    CHECK(pwd && strcmp(pwd, dir) == 0, "PWD is an ordinary variable");
    char cwd[256];
    errno = 0;
    CHECK(getcwd(cwd, sizeof cwd) == NULL && errno == ENOENT, "no working directory: getcwd is ENOENT");
    errno = 0;
    CHECK(open("nocwd.rel", O_CREAT | O_WRONLY, 0600) < 0 && errno == ENOENT, "a relative open is ENOENT");
    char path[256];
    path_in(path, sizeof path, dir, "nocwd.abs");
    int f = open(path, O_CREAT | O_WRONLY, 0600);
    CHECK(f >= 0, "an absolute one works");
    close(f);
    unlink(path);
    return failures != 0;
}

/* `rocwd`: a working directory the starter holds read-only; `rochild` is the program it starts itself, which holds no more. */
static int rocwd_test(const char *mode, const char *dir) {
    char cwd[256];
    CHECK(getcwd(cwd, sizeof cwd) && strcmp(cwd, dir) == 0, "getcwd says the bundle's path");
    struct stat st;
    CHECK(stat(".", &st) == 0 && S_ISDIR(st.st_mode), "the working directory is there to read");
    CHECK(open("rocwd.rel", O_CREAT | O_WRONLY, 0600) < 0, "and nothing can be made in it");
    if (strcmp(mode, "rocwd") == 0) {
        pid_t p = -1;
        CHECK(spawn_self(&p, "rochild", dir, NULL) == 0 && wait_ok(p), "nor by a program it starts");
    }
    return failures != 0;
}

int inherit_test(int argc, char **argv) {
    self_path = argv[0];
    const char *mode = argc > 2 ? argv[2] : "run";
    const char *dir = argc > 3 ? argv[3] : ".";
    if (strcmp(mode, "child") == 0) return child_main(dir);
    if (strcmp(mode, "achild") == 0) return achild_main(dir);
    if (strcmp(mode, "report") == 0) return report_main();
    if (strcmp(mode, "nomem") == 0) return nomem_test(dir);
    if (strcmp(mode, "nativefd") == 0) return nativefd_main(dir);
    if (strcmp(mode, "actions") == 0) return actions_test(dir);
    if (strcmp(mode, "nocwd") == 0) return nocwd_test(dir);
    if (strcmp(mode, "rocwd") == 0 || strcmp(mode, "rochild") == 0) return rocwd_test(mode, dir);
    return run_test(dir);
}

#ifdef STANDALONE
int main(int argc, char **argv) {
    /* (a program this one started names itself `inherit child DIR`: the dispatch name is first already. Without this the child ran `run` again, and each of those started
     * another, on Linux, until the job's time ended) */
    if (argc > 1 && strcmp(argv[1], "inherit") == 0) return inherit_test(argc, argv);
    char *a[8] = {argv[0], "inherit", NULL};
    int n = 2;
    for (int i = 1; i < argc && n < 7; i++) a[n++] = argv[i];
    a[n] = NULL;
    return inherit_test(n, a);
}
#endif
