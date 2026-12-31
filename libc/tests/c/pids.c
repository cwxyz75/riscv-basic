/* SGN6: the PIDs a C program sees, against the process server. The suite starts it as a registered process (a `Role::Process` connection, and `/proc` of a
 * `procd` that reads the server). Each case ends 0, or the number of the step that did not hold. Waits are on pipes and `waitpid`.
 *
 *   ctest pids same <pid>     getpid() is the pid the starter was given, a fork child's getppid() is it, and the child's getpid() is what fork answered
 *   ctest pids proc <pid>     a forked child's child is listed in /proc with the right parent, and /proc/self is each process's own
 *   ctest pids sigterm <pid>  a forked child with its parent's SIGTERM handler survives kill(child, SIGTERM); one that set the default does not. What a
 *                             handler or a vfork child said of its own mask is not the process's afterwards */
#include <dirent.h>
#include <fcntl.h>
#include <setjmp.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(step, ok)                                                                                                                                    \
    do {                                                                                                                                                   \
        if (!(ok)) {                                                                                                                                       \
            printf("pids: step %d does not hold\n", step);                                                                                                 \
            return step;                                                                                                                                   \
        }                                                                                                                                                  \
    } while (0)

static int put(int fd, int v) { return write(fd, &v, sizeof v) == sizeof v; }
static int get(int fd) {
    int v = -1;
    return read(fd, &v, sizeof v) == sizeof v ? v : -1;
}

static int same(int me) {
    int up[2], status = 0;
    CHECK(1, getpid() == me);
    CHECK(2, getppid() > 0 && getppid() != me);
    CHECK(3, pipe(up) == 0);
    pid_t c = fork();
    CHECK(4, c >= 0);
    if (c == 0)
        _exit(put(up[1], getpid()) && put(up[1], getppid()) ? 0 : 1);
    CHECK(5, c != me && get(up[0]) == c);
    CHECK(6, get(up[0]) == me);
    CHECK(7, waitpid(c, &status, 0) == c && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    return 0;
}

/* The number after `key` in /proc/<who>/status, or -1. */
static int field(const char *who, const char *key) {
    char path[64], text[512];
    snprintf(path, sizeof path, "/proc/%s/status", who);
    int fd = open(path, O_RDONLY);
    if (fd < 0)
        return -1;
    ssize_t n = read(fd, text, sizeof text - 1);
    close(fd);
    if (n <= 0)
        return -1;
    text[n] = 0;
    const char *at = strstr(text, key);
    return at ? atoi(at + strlen(key)) : -1;
}

static int listed(int pid) {
    DIR *d = opendir("/proc");
    int found = 0;
    for (struct dirent *e; d && (e = readdir(d));)
        found |= atoi(e->d_name) == pid;
    if (d)
        closedir(d);
    return found;
}

static int proc(int me) {
    int up[2], go[2], status = 0;
    char who[16];
    CHECK(1, field("self", "\nPid:\t") == me);
    CHECK(2, pipe(up) == 0 && pipe(go) == 0);
    pid_t c = fork();
    CHECK(3, c >= 0);
    if (c == 0) {
        pid_t g = fork();
        if (g == 0) {
            int ok = field("self", "\nPid:\t") == getpid() && field("self", "\nPPid:\t") == getppid();
            put(up[1], ok ? getpid() : -1);
            get(go[0]);
            _exit(0);
        }
        int s = 0;
        _exit(g > 0 && waitpid(g, &s, 0) == g && WIFEXITED(s) ? WEXITSTATUS(s) : 1);
    }
    int g = get(up[0]);
    CHECK(4, g > 0 && g != c && g != me);
    snprintf(who, sizeof who, "%d", g);
    CHECK(5, listed(g) && listed(c));
    CHECK(6, field(who, "\nPPid:\t") == c);
    snprintf(who, sizeof who, "%d", (int)c);
    CHECK(7, field(who, "\nPPid:\t") == me);
    CHECK(8, put(go[1], 1));
    CHECK(9, waitpid(c, &status, 0) == c && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(10, !listed(c));
    return 0;
}

static void on_term(int sig) { (void)sig; }

/* Fork a child that says it is ready, waits and exits 5; send it SIGTERM meanwhile. Its wait status, or -1. */
static int term_child(int reset) {
    int up[2], go[2], status = 0;
    if (pipe(up) || pipe(go))
        return -1;
    pid_t c = fork();
    if (c == 0) {
        if (reset)
            signal(SIGTERM, SIG_DFL);
        put(up[1], 1);
        get(go[0]);
        _exit(5);
    }
    if (c < 0 || get(up[0]) != 1 || kill(c, SIGTERM) != 0)
        return -1;
    if (!reset && !put(go[1], 1))
        return -1;
    return waitpid(c, &status, 0) == c ? status : -1;
}

/* A handler that runs with everything blocked, and sets its mask to what it was. */
static void masking(int sig) {
    sigset_t all, old;
    (void)sig;
    sigfillset(&all);
    sigprocmask(SIG_BLOCK, &all, &old);
    sigprocmask(SIG_SETMASK, &old, 0);
}

static void after_a_handler(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = masking;
    sigfillset(&sa.sa_mask);
    sigaction(SIGUSR1, &sa, 0);
    raise(SIGUSR1);
}

static void *volatile page;

/* As `masking`, for a fault: it gives the page its access back, so the load runs again. */
static void masking_fault(int sig, siginfo_t *info, void *uc) {
    (void)info;
    (void)uc;
    masking(sig);
    mprotect(page, 4096, PROT_READ | PROT_WRITE);
}

static void after_a_fault_handler(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = masking_fault;
    sa.sa_flags = SA_SIGINFO;
    sigfillset(&sa.sa_mask);
    sigaction(SIGSEGV, &sa, 0);
    page = mmap(0, 4096, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (page == MAP_FAILED || *(volatile char *)page != 0)
        _exit(6);
}

static jmp_buf out;

static void leaving(int sig) {
    (void)sig;
    longjmp(out, 1);
}

/* A plain longjmp out of a handler leaves the handler's mask, SIGTERM with it, in force. */
static void after_a_longjmp(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = leaving;
    sigfillset(&sa.sa_mask);
    sigaction(SIGUSR1, &sa, 0);
    if (!setjmp(out))
        raise(SIGUSR1);
}

static void ending(int sig) {
    (void)sig;
    _exit(0);
}

/* A vfork child that faults and ends in its handler leaves neither the handler's mask nor its reset behind. */
static void after_a_fault_in_a_vfork(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = ending;
    sa.sa_flags = SA_RESETHAND;
    sigfillset(&sa.sa_mask);
    sigaction(SIGSEGV, &sa, 0);
    pid_t v = vfork();
    if (v == 0) {
        *(volatile int *)0 = 1;
        _exit(1);
    }
    waitpid(v, 0, 0);
    struct sigaction now;
    sigset_t mask;
    sigaction(SIGSEGV, 0, &now);
    sigprocmask(SIG_BLOCK, 0, &mask);
    if (now.sa_handler != ending || sigismember(&mask, SIGTERM))
        _exit(7);
    signal(SIGUSR2, on_term);
}

/* SIGTERM blocked, then a vfork child that unblocks everything and ends; a disposition set afterwards makes the server be told again. */
static void after_a_vfork(void) {
    sigset_t term, none;
    sigemptyset(&term);
    sigaddset(&term, SIGTERM);
    sigemptyset(&none);
    sigprocmask(SIG_BLOCK, &term, 0);
    pid_t v = vfork();
    if (v == 0) {
        sigprocmask(SIG_SETMASK, &none, 0);
        _exit(0);
    }
    waitpid(v, 0, 0);
    signal(SIGUSR2, on_term);
}

/* Fork a child with SIGTERM at its default that does `setup`, send it SIGTERM and let it go on to exit 5. Its wait status, or -1. */
static int term_after(void (*setup)(void)) {
    int up[2], go[2], status = 0;
    if (pipe(up) || pipe(go))
        return -1;
    pid_t c = fork();
    if (c == 0) {
        signal(SIGTERM, SIG_DFL);
        setup();
        put(up[1], 1);
        get(go[0]);
        _exit(5);
    }
    if (c < 0 || get(up[0]) != 1 || kill(c, SIGTERM) != 0 || !put(go[1], 1))
        return -1;
    return waitpid(c, &status, 0) == c ? status : -1;
}

static int sigterm(void) {
    CHECK(1, signal(SIGTERM, on_term) != SIG_ERR);
    int s = term_child(0);
    CHECK(2, s >= 0 && WIFEXITED(s) && WEXITSTATUS(s) == 5);
    s = term_child(1);
    CHECK(3, s >= 0 && WIFSIGNALED(s));
    s = term_after(after_a_handler);
    CHECK(4, s >= 0 && WIFSIGNALED(s));
    s = term_after(after_a_vfork);
    CHECK(5, s >= 0 && WIFEXITED(s) && WEXITSTATUS(s) == 5);
    s = term_after(after_a_fault_handler);
    CHECK(6, s >= 0 && WIFSIGNALED(s));
    s = term_after(after_a_longjmp);
    CHECK(7, s >= 0 && WIFEXITED(s) && WEXITSTATUS(s) == 5);
    s = term_after(after_a_fault_in_a_vfork);
    CHECK(8, s >= 0 && WIFSIGNALED(s));
    return 0;
}

int pids_test(int argc, char **argv) {
    if (argc < 4)
        return 90;
    int me = atoi(argv[3]);
    if (strcmp(argv[2], "same") == 0)
        return same(me);
    if (strcmp(argv[2], "proc") == 0)
        return proc(me);
    if (strcmp(argv[2], "sigterm") == 0)
        return sigterm();
    return 91;
}
