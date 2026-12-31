// The `ucontext` of a handler that its own thread runs: at a library call's return and in a blocking call. It is never null, its sp is the
// interrupted call's, `uc_sigmask` is the mask to be put back and is honoured when changed. It prints a transcript that a Linux host prints too
// (`scripts/posix_tests.py --sigctx-c`, `sigctx.expected`); what is the OS's own says `1` there unchecked (`OS_ONLY`).
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/select.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <time.h>
#include <ucontext.h>
#include <unistd.h>

#if defined(__riscv)
#define UC_PC(u) ((u)->uc_mcontext.__gregs[0])
#define UC_SP(u) ((u)->uc_mcontext.__gregs[2])
#define UC_ARG(u) ((u)->uc_mcontext.__gregs[10])
#elif defined(__x86_64__)
#define UC_PC(u) ((u)->uc_mcontext.gregs[REG_RIP])
#define UC_SP(u) ((u)->uc_mcontext.gregs[REG_RSP])
#define UC_ARG(u) ((u)->uc_mcontext.gregs[REG_RDI])
#elif defined(__aarch64__)
#define UC_PC(u) ((u)->uc_mcontext.pc)
#define UC_SP(u) ((u)->uc_mcontext.sp)
#define UC_ARG(u) ((u)->uc_mcontext.regs[0])
#endif
#if defined(__riscv) && !defined(__linux__)
#define OS_ONLY 1
#endif

#define CHECK(x)                                                          \
    do {                                                                  \
        if (!(x)) {                                                       \
            printf("FAIL line %d: %s (errno %d)\n", __LINE__, #x, errno); \
            fflush(stdout);                                               \
            _exit(1);                                                     \
        }                                                                 \
    } while (0)

// What the last handler with a context found.
static struct {
    volatile int runs, context, pc, onstack, stack_flags, record;
    volatile uintptr_t sp, local, ss_sp;
    volatile size_t ss_size;
    sigset_t mask;
    siginfo_t info;
} got;
static volatile int edit_mask, nest_once;
static uintptr_t nested_sp;

static void take(int sig, siginfo_t *si, void *p) {
    char here = 0;
    ucontext_t *u = p;
    got.runs++;
    got.local = (uintptr_t)&here;
    got.context = u != 0;
    if (!u)
        return;
    got.info = *si;
    got.pc = UC_PC(u) != 0;
    got.sp = UC_SP(u);
    got.mask = u->uc_sigmask;
    got.stack_flags = u->uc_stack.ss_flags;
    got.ss_sp = (uintptr_t)u->uc_stack.ss_sp;
    got.ss_size = u->uc_stack.ss_size;
    got.record = 1;
#ifdef OS_ONLY
    // (s0 is a frame record at the point the context is of: the return address below it is the context's `ra`)
    uintptr_t s0 = u->uc_mcontext.__gregs[8];
    got.record = s0 > got.sp && s0 - got.sp < 65536 && ((uintptr_t *)s0)[-1] == u->uc_mcontext.__gregs[1];
#endif
    if (edit_mask) {
        edit_mask = 0;
        sigdelset(&u->uc_sigmask, SIGUSR2);
        sigaddset(&u->uc_sigmask, SIGHUP);
    }
    if (nest_once) {
        nest_once = 0;
        uintptr_t outer = got.sp;
        raise(sig == SIGUSR1 ? SIGUSR2 : SIGUSR1);
        nested_sp = got.sp;
        got.sp = outer;
    }
}

static void install(int sig, int flags) {
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_sigaction = take;
    a.sa_flags = SA_SIGINFO | flags;
    CHECK(sigaction(sig, &a, 0) == 0);
}

static int blocked(int sig) {
    sigset_t now;
    CHECK(sigprocmask(SIG_BLOCK, 0, &now) == 0);
    return sigismember(&now, sig);
}

// Whether the context's sp is the stack of the function whose local is at `mine`, below that frame and above the handler's.
static int in_call(uintptr_t mine) {
    return got.sp != 0 && got.sp < mine && mine - got.sp < 65536 && got.local < got.sp;
}

__attribute__((noinline)) static void at_return(void) {
    volatile char mine = 0;
    got.context = 0;
    CHECK(raise(SIGUSR1) == 0);
    printf("raise: context %d pc %d sp in the call %d record %d signo %d\n", got.context, got.pc, in_call((uintptr_t)&mine), got.record,
           got.info.si_signo == SIGUSR1);
}

__attribute__((noinline)) static void in_a_wait(void) {
    volatile char mine = 0;
    struct itimerval in = {{0, 0}, {0, 30000}};
    got.context = 0;
    install(SIGALRM, 0);
    CHECK(setitimer(ITIMER_REAL, &in, 0) == 0);
    errno = 0;
    int r = pause();
    printf("pause: %d EINTR %d context %d sp in the call %d\n", r, errno == EINTR, got.context, in_call((uintptr_t)&mine));
    struct timespec t = {5, 0};
    got.context = 0;
    CHECK(setitimer(ITIMER_REAL, &in, 0) == 0);
    r = nanosleep(&t, &t);
    printf("nanosleep: %d context %d sp in the call %d\n", r, got.context, in_call((uintptr_t)&mine));
}

static void masks(void) {
    sigset_t two, none;
    sigemptyset(&none);
    sigemptyset(&two);
    sigaddset(&two, SIGUSR2);
    CHECK(sigprocmask(SIG_SETMASK, &two, 0) == 0);
    edit_mask = 1;
    CHECK(raise(SIGUSR1) == 0);
    printf("mask in the context: usr2 %d usr1 %d hup %d\n", sigismember(&got.mask, SIGUSR2), sigismember(&got.mask, SIGUSR1),
           sigismember(&got.mask, SIGHUP));
    printf("mask after it was changed: usr2 %d usr1 %d hup %d\n", blocked(SIGUSR2), blocked(SIGUSR1), blocked(SIGHUP));
    CHECK(sigprocmask(SIG_SETMASK, &none, 0) == 0);
}

// `sigsuspend` and `pselect`: the context has the caller's mask, not the one waited under, and a change to it holds after the call.
static void under_a_wait(void) {
    sigset_t own, under, none;
    sigemptyset(&none);
    sigemptyset(&own);
    sigaddset(&own, SIGUSR1);
    sigemptyset(&under);
    sigaddset(&under, SIGTERM);
    CHECK(sigprocmask(SIG_SETMASK, &own, 0) == 0);
    CHECK(raise(SIGUSR1) == 0);
    edit_mask = 1;
    got.context = 0;
    CHECK(sigsuspend(&under) == -1 && errno == EINTR);
    printf("sigsuspend: context %d usr1 %d term %d; after: usr1 %d hup %d term %d\n", got.context, sigismember(&got.mask, SIGUSR1),
           sigismember(&got.mask, SIGTERM), blocked(SIGUSR1), blocked(SIGHUP), blocked(SIGTERM));
    // (a caller that blocks nothing: the context's mask is empty, though the call waits under one that is not)
    CHECK(sigprocmask(SIG_SETMASK, &none, 0) == 0);
    struct itimerval in = {{0, 0}, {0, 30000}};
    CHECK(setitimer(ITIMER_REAL, &in, 0) == 0);
    struct timespec t = {5, 0};
    got.context = 0;
    int r = pselect(0, 0, 0, 0, &t, &under);
    printf("pselect: %d context %d term %d; after: term %d\n", r, got.context, sigismember(&got.mask, SIGTERM), blocked(SIGTERM));
}

static char alt[16384 + 64];

static void stacks(void) {
    CHECK(raise(SIGUSR1) == 0);
    printf("no alternate stack: disabled %d\n", got.stack_flags == SS_DISABLE);
    char *stack = alt + 64;
    size_t size = 8192;
    memset(alt, 0x5a, 64);
    stack_t s = {.ss_sp = stack, .ss_flags = 0, .ss_size = size}, off = {.ss_flags = SS_DISABLE};
    CHECK(sigaltstack(&s, 0) == 0);
    install(SIGUSR1, SA_ONSTACK);
    volatile char mine = 0;
    CHECK(raise(SIGUSR1) == 0);
    int handler_on = got.local > (uintptr_t)stack && got.local <= (uintptr_t)stack + size;
    int sp_off = !(got.sp > (uintptr_t)stack && got.sp <= (uintptr_t)stack + size);
    int guard = 1;
    for (int i = 0; i < 64; i++)
        guard &= alt[i] == 0x5a;
    printf("alternate stack: said %d handler on it %d sp off it %d sp below the caller %d below it untouched %d\n",
           got.ss_sp == (uintptr_t)stack && got.ss_size == size && got.stack_flags == 0, handler_on, sp_off,
           got.sp < (uintptr_t)&mine && (uintptr_t)&mine - got.sp < 65536, guard);
    install(SIGUSR1, 0);
    CHECK(sigaltstack(&off, 0) == 0);
}

static void more(void) {
    install(SIGUSR2, 0);
    got.runs = 0;
    nest_once = 1;
    CHECK(raise(SIGUSR1) == 0);
    printf("nested: runs %d inner below outer %d\n", got.runs, nested_sp != 0 && nested_sp < got.sp);
    install(SIGRTMIN, 0);
    union sigval v;
    v.sival_int = 77;
    got.context = 0;
    CHECK(sigqueue(getpid(), SIGRTMIN, v) == 0);
    printf("queued: context %d value %d\n", got.context, got.info.si_value.sival_int);
}

#ifdef __riscv
static unsigned long rounding(void) {
    unsigned long r;
    __asm__ volatile("frrm %0" : "=r"(r));
    return r;
}
static void set_rounding(unsigned long r) { __asm__ volatile("fsrm %0" : : "r"(r)); }
#endif

static volatile int edit_rounding;
static void rounds(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
#ifdef __riscv
    set_rounding(2);
    if (edit_rounding)
        ((ucontext_t *)p)->uc_mcontext.__fpregs.__d.__fcsr = 1 << 5;
#endif
}
static void plain_rounds(int sig) {
    (void)sig;
#ifdef __riscv
    set_rounding(3);
#endif
}

static void floating(void) {
    int plain = 1, kept = 1, edited = 1;
#ifdef __riscv
    CHECK(signal(SIGUSR2, plain_rounds) != SIG_ERR);
    CHECK(raise(SIGUSR2) == 0);
    plain = rounding() == 0;
    set_rounding(0);
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_sigaction = rounds;
    a.sa_flags = SA_SIGINFO;
    CHECK(sigaction(SIGUSR2, &a, 0) == 0);
    CHECK(raise(SIGUSR2) == 0);
    kept = rounding() == 0;
    set_rounding(0);
    edit_rounding = 1;
    CHECK(raise(SIGUSR2) == 0);
    edited = rounding() == 1;
    set_rounding(0);
    edit_rounding = 0;
#endif
    printf("rounding: put back after a plain handler %d, after one with a context %d, changed in the context %d\n", plain, kept, edited);
}

// ---- a handler that changes the pc ----

static volatile sig_atomic_t later;
static void on_later(int sig) {
    (void)sig;
    later = 1;
}

// Where the handler sends the thread: nothing of the library's is left raised, so a signal reaches a loop that calls nothing.
static void elsewhere(long arg) {
    struct itimerval in = {{0, 0}, {0, 30000}};
    CHECK(signal(SIGALRM, on_later) != SIG_ERR);
    CHECK(setitimer(ITIMER_REAL, &in, 0) == 0);
    while (!later) {
    }
    printf("sent elsewhere: argument %d, a later signal reached a loop 1\n", arg == 42);
    fflush(stdout);
    _exit(0);
}

static void send_elsewhere(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si;
    ucontext_t *u = p;
    UC_PC(u) = (uintptr_t)elsewhere;
    UC_ARG(u) = 42;
#ifdef __x86_64__
    UC_SP(u) = (UC_SP(u) & ~15ull) - 8;
#else
    UC_SP(u) &= ~15ull;
#endif
}

// The same out of a wait under a mask of its own: what the context says (the caller's mask) is in force where the handler sent the thread.
static void after_the_wait(long arg) {
    printf("sent elsewhere out of a wait: argument %d, usr1 %d term %d\n", arg == 42, blocked(SIGUSR1), blocked(SIGTERM));
    fflush(stdout);
    _exit(0);
}

static void send_out_of_the_wait(int sig, siginfo_t *si, void *p) {
    send_elsewhere(sig, si, p);
    UC_PC((ucontext_t *)p) = (uintptr_t)after_the_wait;
}

static void jumped(const char *what, pid_t p) {
    int status = 0;
    CHECK(p > 0 && waitpid(p, &status, 0) == p);
    printf("%s: ended %d\n", what, WIFEXITED(status) ? WEXITSTATUS(status) : -WTERMSIG(status));
}

static void changed_pc(void) {
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
        struct sigaction a;
        memset(&a, 0, sizeof a);
        a.sa_sigaction = send_elsewhere;
        a.sa_flags = SA_SIGINFO;
        CHECK(sigaction(SIGUSR1, &a, 0) == 0);
        raise(SIGUSR1);
        _exit(9);
    }
    jumped("a changed pc", p);
    p = fork();
    if (p == 0) {
        struct sigaction a;
        memset(&a, 0, sizeof a);
        a.sa_sigaction = send_out_of_the_wait;
        a.sa_flags = SA_SIGINFO;
        CHECK(sigaction(SIGUSR1, &a, 0) == 0);
        sigset_t own, under;
        sigemptyset(&own);
        sigaddset(&own, SIGUSR1);
        sigemptyset(&under);
        sigaddset(&under, SIGTERM);
        CHECK(sigprocmask(SIG_SETMASK, &own, 0) == 0);
        raise(SIGUSR1);
        sigsuspend(&under);
        _exit(9);
    }
    jumped("a changed pc out of a wait", p);
}

// Registers changed with the pc left alone. (Linux would load them into the program; here the point is inside the library and they are not loaded.)
static void scribble(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
#ifdef OS_ONLY
    ucontext_t *u = p;
    for (int i = 1; i < 32; i++)
        u->uc_mcontext.__gregs[i] = 0x5151515151515150ul;
#endif
}

static void registers_alone(void) {
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_sigaction = scribble;
    a.sa_flags = SA_SIGINFO;
    CHECK(sigaction(SIGUSR1, &a, 0) == 0);
    CHECK(raise(SIGUSR1) == 0);
    install(SIGUSR1, 0);
    got.context = 0;
    CHECK(raise(SIGUSR1) == 0);
    printf("registers changed without the pc: went on %d\n", got.context);
}

static sigjmp_buf back;
static void leave(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
    siglongjmp(back, 1);
}

static void jumped_out(void) {
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_sigaction = leave;
    a.sa_flags = SA_SIGINFO;
    CHECK(sigaction(SIGUSR1, &a, 0) == 0);
    volatile int n = 0;
    if (sigsetjmp(back, 1) != 0)
        n++;
    if (n < 2000) {
        raise(SIGUSR1);
        CHECK(0);
    }
    install(SIGUSR1, 0);
    got.context = 0;
    CHECK(raise(SIGUSR1) == 0);
    printf("siglongjmp out %d times: blocked %d, the next has a context %d\n", n, blocked(SIGUSR1), got.context);
}

static void forked(void) {
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
        got.context = 0;
        raise(SIGUSR1);
        _exit(got.context && got.sp != 0 ? 0 : 1);
    }
    jumped("a fork child", p);
    got.context = 0;
    p = vfork();
    if (p == 0) {
        raise(SIGUSR1);
        _exit(got.context && got.sp != 0 ? 0 : 1);
    }
    jumped("a vfork child", p);
}

// ---- the OS's own: code that was sent elsewhere and comes back ----

#ifdef OS_ONLY
static void detour(void) {}
static void call_and_come_back(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si;
    ucontext_t *u = p;
    u->uc_mcontext.__gregs[1] = UC_PC(u); // (as a runtime that injects a call does: `detour` returns to where the signal was taken)
    UC_PC(u) = (uintptr_t)detour;
}
// (and one that leaves `ra` alone, whose function returns where that points)
static void call_with_ra_alone(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si;
    UC_PC((ucontext_t *)p) = (uintptr_t)detour;
}
static int come_back(void) {
    void (*handlers[2])(int, siginfo_t *, void *) = {call_and_come_back, call_with_ra_alone};
    for (int i = 0; i < 2; i++) {
        fflush(stdout);
        pid_t p = fork();
        if (p == 0) {
            struct sigaction a;
            memset(&a, 0, sizeof a);
            a.sa_sigaction = handlers[i];
            a.sa_flags = SA_SIGINFO;
            CHECK(sigaction(SIGUSR1, &a, 0) == 0);
            raise(SIGUSR1);
            _exit(0);
        }
        jumped("came back to the old pc", p);
    }
    return 0;
}
#else
static int come_back(void) { return 0; }
#endif

int sigctx_test(const char *what) {
    setvbuf(stdout, 0, _IONBF, 0);
    if (!strcmp(what, "comeback"))
        return come_back();
    install(SIGUSR1, 0);
    at_return();
    in_a_wait();
    masks();
    under_a_wait();
    stacks();
    more();
    floating();
    registers_alone();
    jumped_out();
    forked();
    changed_pc();
    return 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) {
    return sigctx_test(argc > 1 ? argv[1] : "run");
}
#endif
