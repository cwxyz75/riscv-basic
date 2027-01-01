/* SGN3: fault signals run a handler on the faulting thread, on the alternate stack if asked, and the handler can repair the cause and return.
 *
 * `ctest faults run` prints the transcript that the same program built on a Linux host prints (`faults.expected`, `scripts/posix_tests.py
 * --faults-c`): the host is the oracle. The other cases are this system's own (the vector registers, a stack whose pager is silent, the signal
 * thread itself); each exits 0 when every check held. */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <setjmp.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#ifndef STANDALONE
#include <ucontext.h>
int __os_sig_thread_running(void);
int __os_sig_thread_crash(int locked);
int __os_sig_areas(void);
int __os_test_in_library(uintptr_t pc);
int __os_handler_path(void);
uint64_t __os_test_library(void);
uint64_t __os_test_hold(uint64_t value, const int *go);
int __os_thread_frames(pthread_t t);
void *__os_silent_pager(size_t bytes);
#endif

#define PG 4096

static void say(const char *what, int ok) {
    printf("%s: %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
}

/* a page that faults until the handler maps it */
static char *hole(void) {
    static char *arena;
    static int next;
    if (!arena) arena = mmap(NULL, 256 * PG, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (arena == MAP_FAILED || next >= 128) exit(90);
    char *p = arena + 2 * PG * next++; /* (no two holes are one, or touch) */
    munmap(p, PG);
    return p;
}

static int fill(void *at) {
    char *p = mmap(at, PG, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    if (p != at) return 0;
    p[0] = 42;
    return 1;
}

static int on(int sig, void (*h)(int, siginfo_t *, void *), int flags) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = h;
    sigemptyset(&sa.sa_mask);
    sa.sa_flags = SA_SIGINFO | flags;
    return sigaction(sig, &sa, NULL);
}

static void def(int sig) { signal(sig, SIG_DFL); }

static volatile sig_atomic_t hits, seen_sig, seen_code, seen_blocked, nest;
static void *volatile seen_addr;
static char *volatile second_hole;

static void map_it(int sig, siginfo_t *si, void *uc) {
    (void)uc;
    sigset_t now;
    sigprocmask(SIG_BLOCK, NULL, &now);
    hits++;
    seen_sig = sig;
    seen_code = si->si_code;
    seen_addr = si->si_addr;
    seen_blocked = sigismember(&now, sig);
    if (!fill((void *)((uintptr_t)si->si_addr & ~(uintptr_t)(PG - 1)))) _exit(91);
}

/* a handler that faults itself once */
static void nested(int sig, siginfo_t *si, void *uc) {
    if (nest++ == 0) {
        volatile char *p = second_hole;
        if (p[0] != 42) _exit(92);
    }
    map_it(sig, si, uc);
}

/* how a child ended: its exit code, or 100 plus the signal that ended it */
static int in_child(void (*f)(void)) {
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
#ifdef STANDALONE
        /* a child must not outlive a run that is killed: macOS takes an ignored fault again for ever, where Linux ends the
         * process with SIGSEGV */
        alarm(10);
#endif
        f();
        _exit(0);
    }
    int st = 0;
#ifdef STANDALONE
    if (p < 0) return -1;
    /* (a second longer than the child's own alarm: then it is ended here, and reaped either way) */
    for (int i = 0; waitpid(p, &st, WNOHANG) != p; i++) {
        if (i == 1100) {
            kill(p, SIGKILL);
            if (waitpid(p, &st, 0) != p) return -1;
            break;
        }
        struct timespec t = {0, 10 * 1000 * 1000};
        nanosleep(&t, NULL);
    }
#else
    if (p < 0 || waitpid(p, &st, 0) != p) return -1;
#endif
    return WIFSIGNALED(st) ? 100 + WTERMSIG(st) : WEXITSTATUS(st);
}

static void touch_a_hole(void) {
    volatile char *p = hole();
    (void)p[0];
}

static void child_default(void) {
    def(SIGSEGV);
    touch_a_hole();
}
static void child_ignored(void) {
    signal(SIGSEGV, SIG_IGN);
    touch_a_hole();
}
static void child_blocked(void) {
    on(SIGSEGV, map_it, 0);
    sigset_t s;
    sigemptyset(&s);
    sigaddset(&s, SIGSEGV);
    sigprocmask(SIG_BLOCK, &s, NULL);
    touch_a_hole();
}
/* without SA_NODEFER the signal is blocked in its handler: a fault there ends the process */
static void child_nested(void) {
    on(SIGSEGV, nested, 0);
    second_hole = hole();
    touch_a_hole();
}

/* (not `4 * SIGSTKSZ`: glibc's is no constant under `_GNU_SOURCE`, and this is at file scope; ours is 16 KiB, so the same size) */
#define ALT_BYTES (64 * 1024)
static char altstack[ALT_BYTES];
static sigjmp_buf back;
static volatile sig_atomic_t on_alt, alt_flags, change_refused;

static int in_alt(const void *p) {
    return (const char *)p >= altstack && (const char *)p < altstack + sizeof altstack;
}

static void jump_out(int sig, siginfo_t *si, void *uc) {
    (void)uc;
    char here;
    stack_t now, other = {.ss_sp = altstack, .ss_flags = 0, .ss_size = sizeof altstack};
    hits++;
    seen_sig = sig;
    seen_code = si->si_code;
    seen_addr = si->si_addr;
    on_alt = in_alt(&here);
    sigaltstack(NULL, &now);
    alt_flags = now.ss_flags;
    change_refused = sigaltstack(&other, NULL) == -1 && errno == EPERM;
    siglongjmp(back, 1);
}

static int set_alt(void) {
    stack_t ss = {.ss_sp = altstack, .ss_flags = 0, .ss_size = sizeof altstack};
    return sigaltstack(&ss, NULL);
}

static volatile int deep_sink;
static int deeper(int n) {
    volatile char frame[2000];
    frame[0] = (char)n;
    frame[sizeof frame - 1] = 1;
    if (n != 0x7fffffff) deep_sink += deeper(n + 1);
    return frame[0] + frame[sizeof frame - 1];
}

static void child_overflow_no_alt(void) {
    on(SIGSEGV, jump_out, 0); /* (no SA_ONSTACK: the frame cannot be written) */
    deeper(0);
}

static void on_usr1(int sig, siginfo_t *si, void *uc) {
    (void)si;
    (void)uc;
    char here;
    seen_sig = sig;
    on_alt = in_alt(&here);
}

static const char *filepath = "/tmp/sgn3faults";

static void child_bus(void) {
    def(SIGBUS);
    int fd = open(filepath, O_RDWR);
    volatile char *m = mmap(NULL, 2 * PG, PROT_READ, MAP_SHARED, fd, 0);
    if (fd < 0 || m == MAP_FAILED) _exit(93);
    (void)m[PG];
}

static int run(void) {
    stack_t old;
    say("altstack: none at first", sigaltstack(NULL, &old) == 0 && old.ss_flags == SS_DISABLE);

    say("default: a fault ends the process with SIGSEGV", in_child(child_default) == 100 + SIGSEGV);
    say("ignored: a fault ends the process with SIGSEGV", in_child(child_ignored) == 100 + SIGSEGV);
    say("blocked: a fault ends the process with SIGSEGV", in_child(child_blocked) == 100 + SIGSEGV);

    say("map: sigaction", on(SIGSEGV, map_it, 0) == 0);
    char *h = hole();
    volatile char *v = h;
    char got = v[5];
    sigset_t now;
    sigprocmask(SIG_BLOCK, NULL, &now);
    say("map: the handler maps the page and the load goes on", got == 0 && v[0] == 42 && hits == 1);
    say("map: si_signo, si_code, si_addr", seen_sig == SIGSEGV && seen_code == SEGV_MAPERR && seen_addr == (void *)(h + 5));
    say("map: the signal is blocked in the handler and not after", seen_blocked == 1 && sigismember(&now, SIGSEGV) == 0);

    say("nested: without SA_NODEFER a fault in the handler ends the process", in_child(child_nested) == 100 + SIGSEGV);
    on(SIGSEGV, nested, SA_NODEFER);
    hits = nest = 0;
    second_hole = hole();
    h = hole();
    v = h;
    got = v[0];
    say("nested: with SA_NODEFER the handler runs inside itself", got == 42 && hits == 2 && nest == 2);

    on(SIGSEGV, map_it, SA_RESETHAND);
    h = hole();
    v = h;
    got = v[0];
    struct sigaction sa;
    sigaction(SIGSEGV, NULL, &sa);
    say("resethand: the disposition is the default after", got == 42 && sa.sa_handler == SIG_DFL);

    say("overflow: without an alternate stack the process ends with SIGSEGV", in_child(child_overflow_no_alt) == 100 + SIGSEGV);
    stack_t tiny = {.ss_sp = altstack, .ss_flags = 0, .ss_size = 64};
    say("altstack: too small is ENOMEM", sigaltstack(&tiny, NULL) == -1 && errno == ENOMEM);
    say("altstack: set", set_alt() == 0);
    stack_t echo = {.ss_sp = altstack, .ss_flags = SS_ONSTACK, .ss_size = sizeof altstack};
    say("altstack: SS_ONSTACK in what is given is taken", sigaltstack(&echo, NULL) == 0);
    on(SIGSEGV, jump_out, SA_ONSTACK);
    hits = 0;
    for (int i = 0; i < 2; i++) {
        if (sigsetjmp(back, 1) == 0) deeper(0);
    }
    say("overflow: caught twice on the alternate stack", hits == 2 && seen_sig == SIGSEGV && on_alt == 1);
    say("overflow: SS_ONSTACK there, and no change is allowed", alt_flags == SS_ONSTACK && change_refused == 1);
    sigprocmask(SIG_BLOCK, NULL, &now);
    say("jump: siglongjmp put the mask back", sigismember(&now, SIGSEGV) == 0);
    if (sigsetjmp(back, 0) == 0) touch_a_hole();
    sigprocmask(SIG_BLOCK, NULL, &now);
    say("jump: with no mask saved the handler's stays", sigismember(&now, SIGSEGV) == 1);
    sigemptyset(&now);
    sigaddset(&now, SIGSEGV);
    sigprocmask(SIG_UNBLOCK, &now, NULL);
    if (sigsetjmp(back, 1) == 0) {
        sigprocmask(SIG_BLOCK, &now, NULL);
        longjmp(back, 1);
    }
    sigprocmask(SIG_BLOCK, NULL, &now);
    say("jump: longjmp puts back a mask that sigsetjmp saved", sigismember(&now, SIGSEGV) == 0);

    on(SIGUSR1, on_usr1, SA_ONSTACK);
    on_alt = 0;
    raise(SIGUSR1);
    say("raise: SA_ONSTACK runs on the alternate stack", seen_sig == SIGUSR1 && on_alt == 1);

    unlink(filepath);
    int fd = open(filepath, O_RDWR | O_CREAT, 0600);
    if (fd < 0 || write(fd, "x", 1) != 1) return 94;
    say("bus: uncaught, a touch past the end of a file ends the process with SIGBUS", in_child(child_bus) == 100 + SIGBUS);
    on(SIGBUS, jump_out, 0);
    hits = 0;
    char *m = mmap(NULL, 2 * PG, PROT_READ, MAP_SHARED, fd, 0);
    if (m == MAP_FAILED) return 95;
    if (sigsetjmp(back, 1) == 0) {
        v = m;
        (void)v[PG + 3];
    }
    say("bus: caught, with si_code and si_addr", hits == 1 && seen_sig == SIGBUS && seen_code == BUS_ADRERR && seen_addr == (void *)(m + PG + 3));
    close(fd);
    unlink(filepath);
    return 0;
}

#ifndef STANDALONE

#define CHECK(c) do { if (!(c)) { printf("faults: check failed at line %d\n", __LINE__); fflush(stdout); _exit(__LINE__ % 200 + 1); } } while (0)

/* ---- registers ---- */

static volatile unsigned long ill_pc, trap_pc;

static void skip(int sig, siginfo_t *si, void *ucv) {
    ucontext_t *uc = ucv;
    hits++;
    seen_sig = sig;
    seen_code = si->si_code;
    seen_addr = si->si_addr;
    unsigned long pc = uc->uc_mcontext.__gregs[REG_PC];
    if (sig == SIGILL) ill_pc = pc;
    if (sig == SIGTRAP) trap_pc = pc;
    uc->uc_mcontext.__gregs[REG_PC] = pc + 4;
    uc->uc_mcontext.__gregs[REG_A0] = 1234;
}

/* maps the page it faulted on, after it has spoiled the floating-point and vector registers */
static void spoil(int sig, siginfo_t *si, void *uc) {
    unsigned long junk[8] = {0};
    __asm__ volatile(
        ".option push\n.option arch, +v\n"
        "vsetivli zero, 2, e64, m1, ta, ma\n"
        "vmv.v.i v1, 7\n"
        "vmv.v.i v31, 9\n"
        "vse64.v v31, (%0)\n"
        ".option pop\n"
        "fmv.d.x f8, zero\n"
        "fmv.d.x f31, zero\n"
        "fsrm zero\n"
        : : "r"(junk) : "memory", "f8", "f31");
    map_it(sig, si, uc);
}

/* changes what comes back: the mask and a floating-point register */
static void change(int sig, siginfo_t *si, void *ucv) {
    ucontext_t *uc = ucv;
    skip(sig, si, ucv);
    sigaddset(&uc->uc_sigmask, SIGUSR2);
    uc->uc_mcontext.__fpregs.__d.__f[8] = 0x4141;
}

static int regs(void) {
    stack_t wraps = {.ss_sp = (void *)~(uintptr_t)0xfff, .ss_flags = 0, .ss_size = ALT_BYTES};
    CHECK(sigaltstack(&wraps, NULL) == -1 && errno == ENOMEM);
    CHECK(on(SIGILL, change, 0) == 0);
    unsigned long f8;
    sigset_t mask;
    __asm__ volatile("fmv.d.x f8, zero\n.option push\n.option norvc\nunimp\n.option pop\nfmv.x.d %0, f8\n" : "=r"(f8) : : "a0", "f8");
    sigprocmask(SIG_BLOCK, NULL, &mask);
    CHECK(f8 == 0x4141 && sigismember(&mask, SIGUSR2));
    hits = 0;
    CHECK(on(SIGILL, skip, 0) == 0 && on(SIGTRAP, skip, 0) == 0 && on(SIGSEGV, spoil, 0) == 0);
    register unsigned long a0 __asm__("a0") = 0;
    __asm__ volatile(".option push\n.option norvc\nunimp\n.option pop\n" : "+r"(a0));
    CHECK(a0 == 1234 && hits == 1 && seen_sig == SIGILL && seen_code == ILL_ILLOPC && seen_addr == (void *)ill_pc);
    a0 = 0;
    __asm__ volatile(".option push\n.option norvc\nebreak\n.option pop\n" : "+r"(a0));
    CHECK(a0 == 1234 && hits == 2 && seen_sig == SIGTRAP && seen_code == TRAP_BRKPT && seen_addr == (void *)trap_pc);

    for (int round = 0; round < 3; round++) {
        char *h = hole();
        unsigned long in[4] = {0x1111 + round, 0x2222, 0x3333, 0x4444 + round}, out[4] = {0}, f8, f31, frm, vl;
        __asm__ volatile(
            ".option push\n.option arch, +v\n"
            "vsetivli zero, 2, e64, m1, ta, ma\n"
            "vle64.v v1, (%[in])\n"
            "addi t0, %[in], 16\n"
            "vle64.v v31, (t0)\n"
            "fld f8, 0(%[in])\n"
            "fld f31, 8(%[in])\n"
            "fsrmi 3\n"
            "ld t1, 0(%[hole])\n" /* faults */
            "csrr %[vl], vl\n"
            "vse64.v v1, (%[out])\n"
            "addi t0, %[out], 16\n"
            "vse64.v v31, (t0)\n"
            "fmv.x.d %[f8], f8\n"
            "fmv.x.d %[f31], f31\n"
            "frrm %[frm]\n"
            "fsrmi 0\n"
            ".option pop\n"
            : [f8] "=&r"(f8), [f31] "=&r"(f31), [frm] "=&r"(frm), [vl] "=&r"(vl)
            : [in] "r"(in), [out] "r"(out), [hole] "r"(h)
            : "t0", "t1", "f8", "f31", "memory");
        CHECK(memcmp(in, out, sizeof in) == 0 && vl == 2);
        CHECK(f8 == in[0] && f31 == in[1] && frm == 3);
    }

    /* what one delivery and return costs */
    enum { N = 500 };
    struct timespec a, b;
    clock_gettime(CLOCK_MONOTONIC, &a);
    for (int i = 0; i < N; i++)
        __asm__ volatile(".option push\n.option norvc\nunimp\n.option pop\n" : : : "a0");
    clock_gettime(CLOCK_MONOTONIC, &b);
    long ns = (b.tv_sec - a.tv_sec) * 1000000000L + (b.tv_nsec - a.tv_nsec);
    printf("faults: one fault delivered and returned from: %ld ns (mean of %d)\n", ns / N, N);
    return 0;
}

/* ---- a stack whose pager is silent ---- */

static void never(int sig, siginfo_t *si, void *uc) {
    (void)sig;
    (void)si;
    (void)uc;
    _exit(96);
}

static void *stuck(void *arg) {
    stack_t ss = {.ss_sp = arg, .ss_flags = 0, .ss_size = 4 * PG};
    CHECK(sigaltstack(&ss, NULL) == 0);
    touch_a_hole();
    _exit(97);
}

static int silent(void) {
    void *s = __os_silent_pager(4 * PG);
    CHECK(s != NULL);
    CHECK(on(SIGSEGV, never, SA_ONSTACK) == 0 && on(SIGILL, skip, 0) == 0);
    pthread_t t;
    CHECK(pthread_create(&t, NULL, stuck, s) == 0);
    while (__os_thread_frames(t) == 0) sched_yield();
    /* the other thread's frame is on its way to memory that will never come: this one's faults are still delivered */
    for (int i = 0; i < 20; i++) {
        register unsigned long a0 __asm__("a0") = 0;
        __asm__ volatile(".option push\n.option norvc\nunimp\n.option pop\n" : "+r"(a0));
        CHECK(a0 == 1234);
    }
    CHECK(hits == 20 && __os_thread_frames(t) == 1);
    return 0;
}

/* ---- a fault in one thread leaves the others running ---- */

static volatile long beats;
static volatile int stop_beating, a_in_handler;
static __thread int mine;

static void wait_beats(int sig, siginfo_t *si, void *uc) {
    mine++;
    a_in_handler = 1;
    long from = beats;
    while (beats < from + 50) sched_yield();
    map_it(sig, si, uc);
}

static void count(int sig, siginfo_t *si, void *ucv) {
    mine++;
    skip(sig, si, ucv);
}

static void *beat(void *arg) {
    (void)arg;
    while (!a_in_handler) sched_yield();
    while (!stop_beating) {
        register unsigned long a0 __asm__("a0") = 0;
        __asm__ volatile(".option push\n.option norvc\nunimp\n.option pop\n" : "+r"(a0));
        CHECK(a0 == 1234);
        beats++;
    }
    CHECK(mine == beats);
    return NULL;
}

static int threads(void) {
    CHECK(on(SIGSEGV, wait_beats, 0) == 0 && on(SIGILL, count, 0) == 0);
    pthread_t t;
    CHECK(pthread_create(&t, NULL, beat, NULL) == 0);
    volatile char *h = hole();
    CHECK(h[0] == 42 && mine == 1);
    stop_beating = 1;
    CHECK(pthread_join(t, NULL) == 0);
    /* this thread's area stays; the ended thread's is gone */
    CHECK(__os_sig_areas() == 1);
    return 0;
}

/* ---- fork ---- */

static void handled_fault(void) {
    volatile char *h = hole();
    int before = hits;
    CHECK(h[0] == 42 && hits == before + 1);
}

static void child_faults(void) {
    CHECK(__os_sig_thread_running());
    handled_fault();
    handled_fault();
}

static int forks(void) {
    CHECK(on(SIGSEGV, map_it, 0) == 0);
    handled_fault();
    for (int i = 0; i < 3; i++) {
        CHECK(in_child(child_faults) == 0);
        handled_fault();
    }
    return 0;
}

static volatile pid_t forked = -1;

static void fork_in_handler(int sig, siginfo_t *si, void *uc) {
    map_it(sig, si, uc);
    if (forked == -1) forked = fork();
}

/* ---- fork in a handler over a wait: the child returns into the library it has, which is not where its parent's was ---- */

#define FCHECK(x)                                                                                                                  \
    do {                                                                                                                           \
        if (!(x)) {                                                                                                                \
            printf("FAIL line %d (%s): %s (errno %d)\n", __LINE__, forked == 0 ? "child" : "parent", #x, errno);                  \
            fflush(stdout);                                                                                                        \
            _exit(1);                                                                                                              \
        }                                                                                                                          \
    } while (0)

static pthread_mutex_t fm;
static pthread_t fholder, fmain;
static atomic_int holding, let_go;
static FILE *fstream;
static int fpipe[2];
static volatile sig_atomic_t again;

static void nap(void) {
    struct timespec t = {0, 10 * 1000 * 1000};
    nanosleep(&t, NULL);
}

static void block(int sig) {
    sigset_t s;
    sigemptyset(&s);
    sigaddset(&s, sig);
    pthread_sigmask(SIG_BLOCK, &s, NULL);
}

static void catch_with(int sig, void (*h)(int), int flags) {
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_handler = h;
    a.sa_flags = flags;
    sigemptyset(&a.sa_mask);
    FCHECK(sigaction(sig, &a, NULL) == 0);
}

/* The end of a case: the child of the handler's `fork` exits 0, and its parent waits (a bounded time) for that. */
static void both(void) {
    FCHECK(forked >= 0);
    if (forked == 0) _exit(0);
    int st = 0;
    for (int i = 0; i < 1000; i++) {
        if (waitpid(forked, &st, WNOHANG) == forked) {
            if (!WIFEXITED(st) || WEXITSTATUS(st)) {
                printf("FAIL: the child ended %#x\n", st);
                fflush(stdout);
                _exit(1);
            }
            return;
        }
        nap();
    }
    kill(forked, SIGKILL);
    FCHECK(!"the child ends");
}

static void *hold_mutex(void *arg) {
    block(SIGALRM);
    block(SIGUSR1);
    pthread_mutex_lock(&fm);
    atomic_store(&holding, 1);
    for (int i = 0; i < 1000 && !atomic_load(&let_go); i++) nap();
    pthread_mutex_unlock(&fm);
    return arg;
}

static void *hold_stream(void *arg) {
    block(SIGALRM);
    flockfile(fstream);
    atomic_store(&holding, 1);
    for (int i = 0; i < 1000 && !atomic_load(&let_go); i++) nap();
    funlockfile(fstream);
    return arg;
}

static void hold(void *(*f)(void *)) {
    atomic_store(&holding, 0);
    atomic_store(&let_go, 0);
    FCHECK(pthread_create(&fholder, NULL, f, NULL) == 0);
    for (int i = 0; i < 1000 && !atomic_load(&holding); i++) nap();
}

/* (the holder lets go and ends, so that the process is one thread when it forks) */
static void end_holder(void) {
    atomic_store(&let_go, 1);
    pthread_join(fholder, NULL);
}

static void fork_after_holder(int sig) {
    (void)sig;
    end_holder();
    forked = fork();
    /* a fork of a fork (and so on, `again` times), the same frames under it */
    while (again > 0 && forked == 0) {
        again--;
        forked = fork();
    }
}

static void fork_only(int sig) {
    (void)sig;
    forked = fork();
}

static void mutex_case(int protocol, int twice) {
    pthread_mutexattr_t a;
    pthread_mutexattr_init(&a);
    if (protocol) pthread_mutexattr_setprotocol(&a, PTHREAD_PRIO_INHERIT);
    pthread_mutex_init(&fm, &a);
    forked = -1;
    again = twice;
    catch_with(SIGALRM, fork_after_holder, SA_RESTART);
    hold(hold_mutex);
    alarm(1);
    FCHECK(pthread_mutex_lock(&fm) == 0);
    FCHECK(pthread_mutex_unlock(&fm) == 0);
    both();
}

static void over_mutex(void) { mutex_case(0, 0); }
static void over_pi_mutex(void) { mutex_case(1, 0); }
static void over_mutex_twice(void) { mutex_case(0, 1); }
static void over_pi_mutex_twice(void) { mutex_case(1, 1); }
static void over_mutex_deep(void) { mutex_case(0, 12); }

static void over_stream(void) {
    FCHECK(pipe(fpipe) == 0 && (fstream = fdopen(fpipe[1], "w")) != NULL);
    forked = -1;
    catch_with(SIGALRM, fork_after_holder, SA_RESTART);
    hold(hold_stream);
    alarm(1);
    FCHECK(fputs("x", fstream) >= 0);
    both();
}

static void drain_and_fork(int sig) {
    (void)sig;
    char b[512];
    fcntl(fpipe[0], F_SETFL, O_NONBLOCK);
    for (int i = 0; i < 100000 && read(fpipe[0], b, sizeof b) > 0; i++) {
    }
    forked = fork();
}

static void over_write(void) {
    FCHECK(pipe(fpipe) == 0);
    fcntl(fpipe[1], F_SETFL, O_NONBLOCK);
    char b[512];
    memset(b, '.', sizeof b);
    for (int i = 0; i < 100000 && write(fpipe[1], b, sizeof b) > 0; i++) {
    }
    for (int i = 0; i < 4096 && write(fpipe[1], b, 1) > 0; i++) {
    }
    fcntl(fpipe[1], F_SETFL, 0);
    forked = -1;
    catch_with(SIGALRM, drain_and_fork, SA_RESTART);
    alarm(1);
    FCHECK(write(fpipe[1], "x", 1) == 1);
    both();
}

static void feed_and_fork(int sig) {
    (void)sig;
    if (write(fpipe[1], "ab", 2) != 2) _exit(2);
    forked = fork();
}

/* A blocked read that the handler gives two bytes: with SA_RESTART it goes on in both and each takes one of them; without, both
 * are EINTR and the bytes stay. None is lost and none read twice. */
static void over_read_with(int flags) {
    FCHECK(pipe(fpipe) == 0);
    int got[2];
    FCHECK(pipe(got) == 0);
    forked = -1;
    catch_with(SIGALRM, feed_and_fork, flags);
    alarm(1);
    char c = 0;
    ssize_t n = read(fpipe[0], &c, 1);
    if (flags) {
        FCHECK(n == 1 && (c == 'a' || c == 'b'));
    } else {
        FCHECK(n == -1 && errno == EINTR);
    }
    if (forked == 0) {
        if (flags) FCHECK(write(got[1], &c, 1) == 1);
        _exit(0);
    }
    both();
    if (flags) {
        char other = 0;
        FCHECK(read(got[0], &other, 1) == 1);
        FCHECK((c == 'a' && other == 'b') || (c == 'b' && other == 'a'));
    } else {
        char two[3] = {0};
        FCHECK(read(fpipe[0], two, 2) == 2 && !strcmp(two, "ab"));
    }
}

static void over_read(void) { over_read_with(SA_RESTART); }
static void over_read_interrupted(void) { over_read_with(0); }

static void over_sigsuspend(void) {
    forked = -1;
    block(SIGALRM);
    catch_with(SIGALRM, fork_only, SA_RESTART);
    sigset_t none;
    sigemptyset(&none);
    alarm(1);
    FCHECK(sigsuspend(&none) == -1 && errno == EINTR);
    both();
}

static void over_sleep(void) {
    forked = -1;
    catch_with(SIGALRM, fork_only, SA_RESTART);
    alarm(1);
    struct timespec t = {2, 0};
    FCHECK(nanosleep(&t, NULL) == -1 && errno == EINTR);
    both();
}

/* A handler over a wait in a handler over program code. */
static void outer_waits(int sig) {
    (void)sig;
    alarm(1);
    FCHECK(pthread_mutex_lock(&fm) == 0);
    FCHECK(pthread_mutex_unlock(&fm) == 0);
}

static void *send_usr1(void *arg) {
    block(SIGALRM);
    block(SIGUSR1);
    for (int i = 0; i < 20; i++) nap();
    pthread_mutex_lock(&fm);
    atomic_store(&holding, 1);
    pthread_kill(fmain, SIGUSR1);
    for (int i = 0; i < 1000 && !atomic_load(&let_go); i++) nap();
    pthread_mutex_unlock(&fm);
    return arg;
}

static void nested_case(int twice) {
    pthread_mutex_init(&fm, NULL);
    forked = -1;
    again = twice;
    fmain = pthread_self();
    catch_with(SIGUSR1, outer_waits, SA_RESTART);
    catch_with(SIGALRM, fork_after_holder, SA_RESTART);
    atomic_store(&holding, 0);
    atomic_store(&let_go, 0);
    FCHECK(pthread_create(&fholder, NULL, send_usr1, NULL) == 0);
    for (int i = 0; i < 1000 && forked == -1; i++) nap();
    both();
}

static void nested_waits(void) { nested_case(0); }
static void nested_twice(void) { nested_case(1); }

/* A thread that is not the main one: the process has two, so `fork` is refused and the wait goes on. */
static void fork_refused(int sig) {
    (void)sig;
    pid_t p = fork();
    if (p != -1 || errno != ENOSYS) _exit(3);
    again = 1;
    atomic_store(&let_go, 1);
}

static void *other_waits(void *arg) {
    FCHECK(pthread_mutex_lock(&fm) == 0);
    FCHECK(pthread_mutex_unlock(&fm) == 0);
    return arg;
}

static void on_another_thread(void) {
    pthread_mutex_init(&fm, NULL);
    again = 0;
    catch_with(SIGUSR1, fork_refused, SA_RESTART);
    hold(hold_mutex);
    pthread_t t;
    FCHECK(pthread_create(&t, NULL, other_waits, NULL) == 0);
    for (int i = 0; i < 20; i++) nap();
    FCHECK(pthread_kill(t, SIGUSR1) == 0);
    FCHECK(pthread_join(t, NULL) == 0);
    FCHECK(pthread_join(fholder, NULL) == 0);
    FCHECK(again == 1);
}

/* A frame taken inside `clock_gettime`, which holds the data page's address in a register: the handler forks when the signal
 * found the thread in the library. */
static void fork_in_library(int sig, siginfo_t *si, void *uc) {
    (void)sig;
    (void)si;
    uintptr_t *pc = (uintptr_t *)((ucontext_t *)uc)->uc_mcontext.__gregs;
    if (forked != -1 || !__os_test_in_library(*pc)) return;
    /* (the frame is one the signal thread made) */
    if (!(__os_handler_path() >> 8)) _exit(4);
    forked = fork();
}

static void in_clock_gettime(void) {
    forked = -1;
    FCHECK(on(SIGALRM, fork_in_library, SA_RESTART) == 0);
    struct itimerval every = {{0, 3000}, {0, 3000}}, off = {{0, 0}, {0, 0}};
    FCHECK(setitimer(ITIMER_REAL, &every, NULL) == 0);
    struct timespec first, now;
    FCHECK(clock_gettime(CLOCK_MONOTONIC, &first) == 0);
    now = first;
    while (forked == -1 && now.tv_sec - first.tv_sec < 20) clock_gettime(CLOCK_MONOTONIC, &now);
    setitimer(ITIMER_REAL, &off, NULL);
    FCHECK(forked >= 0);
    time_t was = now.tv_sec;
    for (int i = 0; i < 1000; i++) FCHECK(clock_gettime(CLOCK_MONOTONIC, &now) == 0 && now.tv_sec >= was);
    both();
}

/* A frame taken in the program's own code while a register holds an address of the library's (a stub's, about to call). */
static volatile int hold_go;

static void fork_and_go(int sig) {
    (void)sig;
    forked = fork();
    hold_go = 1;
}

static void holding_an_address(void) {
    forked = -1;
    hold_go = 0;
    catch_with(SIGALRM, fork_and_go, SA_RESTART);
    alarm(1);
    uint64_t after = __os_test_hold(__os_test_library(), (const int *)&hold_go);
    FCHECK(__os_test_in_library(after));
    both();
}

static void go_only(int sig) {
    (void)sig;
    hold_go = 1;
}

/* A frame made after the `fork` is left alone: in the child, a mapping where the parent's library was, and a register that points
 * into it as a signal comes. */
static void a_mapping_where_the_library_was(void) {
    uint64_t was = __os_test_library();
    forked = fork();
    if (forked != 0) {
        both();
        return;
    }
    char *p = mmap((void *)was, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    FCHECK(p == (char *)was);
    p[64] = 42;
    hold_go = 0;
    catch_with(SIGALRM, go_only, SA_RESTART);
    alarm(1);
    uint64_t after = __os_test_hold((uint64_t)(p + 64), (const int *)&hold_go);
    FCHECK(after == (uint64_t)(p + 64) && *(char *)after == 42);
    _exit(0);
}

static int fork_over_waits(void) {
    static const struct {
        const char *what;
        void (*run)(void);
    } cases[] = {
        {"a mutex wait", over_mutex},
        {"a priority-inheritance mutex wait", over_pi_mutex},
        {"a mutex wait, a fork of a fork", over_mutex_twice},
        {"a priority-inheritance mutex wait, a fork of a fork", over_pi_mutex_twice},
        {"a stream's lock", over_stream},
        {"a blocked write", over_write},
        {"a blocked read", over_read},
        {"a blocked read without SA_RESTART", over_read_interrupted},
        {"sigsuspend", over_sigsuspend},
        {"nanosleep", over_sleep},
        {"a handler over a wait in a handler", nested_waits},
        {"the same, a fork of a fork", nested_twice},
        {"a thread that is not the main one", on_another_thread},
        {"clock_gettime", in_clock_gettime},
        {"a register that holds a library address", holding_an_address},
        {"nothing: a mapping where the parent's library was", a_mapping_where_the_library_was},
        {"a mutex wait, twelve forks deep", over_mutex_deep},
    };
    for (unsigned i = 0; i < sizeof cases / sizeof cases[0]; i++) {
        int s = in_child(cases[i].run);
        if (s != 0) {
            printf("FAIL: fork in a handler over %s: ended %d\n", cases[i].what, s);
            fflush(stdout);
            return 1;
        }
    }
    return 0;
}

static int fork_inside(void) {
    if (fork_over_waits()) return 1;
    CHECK(on(SIGSEGV, fork_in_handler, 0) == 0);
    volatile char *h = hole();
    char got = h[0];
    CHECK(got == 42 && forked >= 0);
    sigset_t now;
    sigprocmask(SIG_BLOCK, NULL, &now);
    CHECK(!sigismember(&now, SIGSEGV));
    CHECK(__os_sig_thread_running());
    handled_fault();
    if (forked == 0) _exit(7);
    int st = 0;
    CHECK(waitpid(forked, &st, 0) == forked);
    CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 7);
    return 0;
}

/* ---- a second signal during the return ---- */

static volatile sig_atomic_t usr1s, usr1_saw_segv_blocked;

static void note_usr1(int sig) {
    (void)sig;
    sigset_t now;
    sigprocmask(SIG_BLOCK, NULL, &now);
    usr1_saw_segv_blocked = sigismember(&now, SIGSEGV);
    usr1s++;
}

static void raise_usr1(int sig, siginfo_t *si, void *uc) {
    int before = usr1s;
    raise(SIGUSR1); /* blocked here: pending until the return */
    CHECK(usr1s == before);
    map_it(sig, si, uc);
}

static int second(void) {
    CHECK(signal(SIGUSR1, note_usr1) != SIG_ERR);
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = raise_usr1;
    sa.sa_flags = SA_SIGINFO;
    sigemptyset(&sa.sa_mask);
    sigaddset(&sa.sa_mask, SIGUSR1);
    CHECK(sigaction(SIGSEGV, &sa, NULL) == 0);
    for (int i = 1; i <= 20; i++) {
        volatile char *h = hole();
        char got = h[0];
        /* (no library call between the return and this look) */
        CHECK(usr1s == i);
        CHECK(got == 42 && !usr1_saw_segv_blocked);
    }
    sigset_t now;
    sigprocmask(SIG_BLOCK, NULL, &now);
    CHECK(!sigismember(&now, SIGUSR1) && !sigismember(&now, SIGSEGV));
    return 0;
}

/* ---- who pays ---- */

static int nothing(void) {
    CHECK(!__os_sig_thread_running());
    CHECK(signal(SIGINT, SIG_IGN) != SIG_ERR && signal(SIGUSR2, SIG_DFL) != SIG_ERR);
    sigset_t s;
    sigemptyset(&s);
    sigaddset(&s, SIGUSR1);
    CHECK(sigprocmask(SIG_BLOCK, &s, NULL) == 0 && raise(SIGUSR1) == 0);
    CHECK(!__os_sig_thread_running());
    CHECK(signal(SIGUSR2, note_usr1) != SIG_ERR);
    CHECK(__os_sig_thread_running());
    return 0;
}

static int crash(int locked) {
    CHECK(on(SIGSEGV, map_it, 0) == 0);
    handled_fault();
    __os_sig_thread_crash(locked);
    for (;;) pause();
}

/* ---- a caught fault with the signal thread refused (T417) ---- */

extern uint64_t __os_test_debug_stat(uint64_t which, uint64_t arg);
extern int __os_test_refuse_library_thread(int watchdog);
extern void __os_test_refuse_fork_child(int on);

static atomic_int usr1_ran, spin_stop;

static void count_usr1(int sig) { (void)sig; atomic_fetch_add(&usr1_ran, 1); }
static atomic_int chld_ran;
static void count_chld(int sig) { (void)sig; atomic_fetch_add(&chld_ran, 1); }

static void *spin_until_told(void *arg) {
    while (!atomic_load(&spin_stop))
        ;
    return arg;
}

static atomic_int in_handler_failed, in_handler_errno, in_handler_done;
static void fork_from_alarm(int sig) {
    (void)sig;
    int was = errno;
    pid_t q = fork();
    if (q == 0) _exit(0);
    atomic_store(&in_handler_failed, q < 0);
    atomic_store(&in_handler_errno, q < 0 ? errno : 0);
    atomic_store(&in_handler_done, 1);
    errno = was;
}

// A child that is stopped, or ends, before it has told its parent whether it has its signal thread: in a process of its own, so that a `fork`
// that never returns fails the test and no more.
static int unheard_child(const char *name, int mode) {
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
        __os_test_refuse_fork_child(mode);
        pid_t q = fork();
        if (q == 0) _exit(41);
        __os_test_refuse_fork_child(0);
        __os_test_debug_stat(201, 0);
        int st = 0, stopped = 0;
        if (q > 0 && (mode & 4)) {
            stopped = waitpid(q, &st, WUNTRACED) == q && WIFSTOPPED(st);
            kill(q, SIGCONT);
        }
        int got = q > 0 && waitpid(q, &st, 0) == q;
        printf("%s: made %d, stopped %d, exited %d, by signal %d\n", name, q > 0, stopped,
               got && WIFEXITED(st) ? WEXITSTATUS(st) : -1, got && WIFSIGNALED(st) ? WTERMSIG(st) : 0);
        fflush(stdout);
        _exit(0);
    }
    CHECK(p > 0);
    int done = 0;
    for (int i = 0; i < 10000 && !done; i++) {
        done = waitpid(p, 0, WNOHANG) == p;
        if (!done) usleep(1000);
    }
    if (!done) {
        printf("%s: hung\n", name);
        kill(p, SIGKILL);
        waitpid(p, 0, 0);
    }
    return 0;
}

// A child that a signal ends before it has run was made (OD493), however far its making had got: with a handler caught, so that the child
// would need a signal thread and the parent has one, and with none.
static int killed_in_fork(void) {
    CHECK(signal(SIGCHLD, count_chld) != SIG_ERR);
    CHECK(unheard_child("killed with its PID, a handler", 16) == 0);
    CHECK(unheard_child("killed before its start, a handler", 32) == 0);
    CHECK(signal(SIGCHLD, SIG_DFL) != SIG_ERR);
    CHECK(unheard_child("killed with its PID", 16) == 0);
    CHECK(unheard_child("killed before its start", 32) == 0);
    return 0;
}

// A `fault-alloc` kernel only. An ordinary delivery with the signal thread refused leaves fault handling in place (no message waits, so
// nothing is lost). A fault whose message it cannot read (its handles need memory) reaches no handler and ends the process by its signal, as
// Linux does when it cannot set up a handler's frame: an illegal instruction here, so that the signal thread's own death would not pass.
static int refused_fault(void) {
    // a `fork` whose child cannot start the signal thread its handlers need fails in the parent, and leaves no child
    CHECK(signal(SIGUSR1, count_usr1) != SIG_ERR);
    CHECK(signal(SIGCHLD, count_chld) != SIG_ERR);
    fflush(stdout);
    __os_test_debug_stat(444, 1);
    __os_test_refuse_fork_child(1);
    pid_t q = fork();
    if (q == 0) _exit(0);
    int e = q < 0 ? errno : 0;
    __os_test_refuse_fork_child(0);
    __os_test_debug_stat(201, 0);
    if (q > 0) waitpid(q, 0, 0);
    int left = !(waitpid(-1, 0, WNOHANG) == -1 && errno == ECHILD);
    usleep(50000);
    printf("refused fork: failed %d, ENOMEM %d, children left %d, SIGCHLD %d\n", q < 0, e == ENOMEM, left, atomic_load(&chld_ran));
    // the same from inside a handler, whose child must have its first thread's handle before it can return from it
    // (delivered to a thread that only computes, so that there is a signal frame to return from)
    CHECK(signal(SIGALRM, fork_from_alarm) != SIG_ERR);
    __os_test_refuse_fork_child(2);
    alarm(1);
    for (long i = 0; i < 4000000000L && !atomic_load(&in_handler_done); i++) {
    }
    CHECK(atomic_load(&in_handler_done) == 1);
    __os_test_refuse_fork_child(0);
    __os_test_debug_stat(201, 0);
    left = !(waitpid(-1, 0, WNOHANG) == -1 && errno == ECHILD);
    usleep(50000);
    printf("refused fork in a handler: failed %d, ENOMEM %d, children left %d, SIGCHLD %d\n", atomic_load(&in_handler_failed),
           atomic_load(&in_handler_errno) == ENOMEM, left, atomic_load(&chld_ran));
    CHECK(signal(SIGALRM, SIG_DFL) != SIG_ERR);
    CHECK(unheard_child("stopped in fork", 4) == 0);
    CHECK(unheard_child("stopped and refused in fork", 5) == 0);
    CHECK(unheard_child("dead in fork", 8) == 0);
    CHECK(signal(SIGCHLD, SIG_DFL) != SIG_ERR);
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
        CHECK(on(SIGSEGV, map_it, 0) == 0);
        CHECK(on(SIGILL, skip, 0) == 0);
        CHECK(signal(SIGUSR1, count_usr1) != SIG_ERR);
        handled_fault();
        pthread_t t;
        CHECK(pthread_create(&t, 0, spin_until_told, 0) == 0);
        __os_test_debug_stat(444, 1);
        CHECK(__os_test_refuse_library_thread(0) == 0);
        CHECK(pthread_kill(t, SIGUSR1) == 0);
        for (int i = 0; i < 5000 && !atomic_load(&usr1_ran); i++)
            usleep(1000);
        CHECK(atomic_load(&usr1_ran) == 1);
        CHECK(__os_test_refuse_library_thread(2) == 0);
        handled_fault();
        CHECK(__os_test_refuse_library_thread(0) == 0);
        __asm__ volatile("unimp");
        _exit(93);
    }
    CHECK(p > 0);
    // (bounded: a signal thread that goes round on the message would keep the child for ever)
    int st = 0, done = 0;
    for (int i = 0; i < 10000 && !done; i++) {
        done = waitpid(p, &st, WNOHANG) == p;
        if (!done) usleep(1000);
    }
    if (!done) kill(p, SIGKILL);
    __os_test_debug_stat(201, 0);
    printf("refused fault: ended %d, by signal %d, exit %d\n", done, done && WIFSIGNALED(st) ? WTERMSIG(st) : 0,
           done && WIFEXITED(st) ? WEXITSTATUS(st) : 0);
    return 0;
}

/* ---- a full disk (STR10): the suite has filled it ---- */

static int disk_store(const char *dir, int catches) {
    char path[256];
    snprintf(path, sizeof path, "%s/small", dir);
    int fd = open(path, O_RDWR);
    CHECK(fd >= 0);
    char *m = mmap(NULL, PG, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    CHECK(m != MAP_FAILED);
    if (catches) CHECK(on(SIGBUS, jump_out, 0) == 0);
    if (sigsetjmp(back, 1) == 0) {
        *(volatile char *)(m + 5) = 0x42;
        CHECK(!"the store on a full disk went through");
    }
    CHECK(hits == 1 && seen_sig == SIGBUS && seen_code == BUS_ADRERR && seen_addr == (void *)(m + 5));
    return 0;
}

#endif

#ifdef STANDALONE
int main(int argc, char **argv) {
    (void)argc;
    (void)argv;
    return run();
}
#else
int faults_test(const char *which, const char *arg) {
    if (!strcmp(which, "run")) return run();
    if (!strcmp(which, "regs")) return regs();
    if (!strcmp(which, "silent")) return silent();
    if (!strcmp(which, "threads")) return threads();
    if (!strcmp(which, "fork")) return forks();
    if (!strcmp(which, "forkinside")) return fork_inside();
    if (!strcmp(which, "second")) return second();
    if (!strcmp(which, "nothing")) return nothing();
    if (!strcmp(which, "refused")) return refused_fault();
    if (!strcmp(which, "killed")) return killed_in_fork();
    if (!strcmp(which, "crash")) return crash(0);
    if (!strcmp(which, "crashlocked")) return crash(1);
    if (!strcmp(which, "diskcaught")) return disk_store(arg, 1);
    if (!strcmp(which, "diskuncaught")) return disk_store(arg, 0);
    return 90;
}
#endif
