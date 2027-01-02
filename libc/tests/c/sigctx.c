// The `ucontext` of a handler that its own thread runs: at a library call's return and in a blocking call. It is never null, its sp is the
// interrupted call's, `uc_sigmask` is the mask to be put back and is honoured when changed. It prints a transcript that a Linux host prints too
// (`scripts/posix_tests.py --sigctx-c`, `sigctx.expected`); what is the OS's own says `1` there unchecked (`OS_ONLY`).
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <semaphore.h>
#include <setjmp.h>
#include <fcntl.h>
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
    // (the point the context is of is a return point in the library: `ra` says so too)
    got.record = u->uc_mcontext.__gregs[1] == u->uc_mcontext.__gregs[0];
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
    stack_t none = {.ss_flags = SS_DISABLE}; // (a parent's flags come through `exec` on Linux)
    CHECK(sigaltstack(&none, 0) == 0);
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
    pid_t got_it = 0;
    CHECK(p > 0);
    // (a child that hangs is ended and named: nothing here is to wait for ever)
    for (int i = 0; i < 10000 && !(got_it = waitpid(p, &status, WNOHANG)); i++)
        usleep(1000);
    if (!got_it) {
        printf("%s: hung\n", what);
        kill(p, SIGKILL);
        CHECK(waitpid(p, &status, 0) == p);
        return;
    }
    CHECK(got_it == p);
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
#ifdef OS_ONLY
    // (a `vfork` child has no signal thread to go there by: it ends, and it alone)
    p = vfork();
    if (p == 0) {
        struct sigaction a;
        memset(&a, 0, sizeof a);
        a.sa_sigaction = send_elsewhere;
        a.sa_flags = SA_SIGINFO;
        sigaction(SIGUSR1, &a, 0);
        raise(SIGUSR1);
        _exit(9);
    }
    jumped("a changed pc in a vfork child", p);
#else
    printf("a changed pc in a vfork child: ended -11\n");
#endif
    install(SIGUSR1, 0);
    got.context = 0;
    CHECK(raise(SIGUSR1) == 0);
    printf("after it the parent: context %d blocked %d\n", got.context, blocked(SIGUSR1));
}

// Registers changed with the pc left alone: those a call does not keep are dead where the signal was taken.
static void scribble(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
#ifdef OS_ONLY
    ucontext_t *u = p;
    static const int dead[] = {5, 6, 7, 12, 13, 14, 15, 16, 17, 28, 29, 30, 31};
    for (unsigned i = 0; i < sizeof dead / sizeof *dead; i++)
        u->uc_mcontext.__gregs[dead[i]] = 0x5151515151515150ul;
#endif
}

#ifdef __riscv
static volatile int saved_shown;
// (whether `s11` is the program's in the context is the library's build: an edit counts if it is)
static void edit_saved(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si;
    ucontext_t *u = p;
    if (u->uc_mcontext.__gregs[27] == 0x1111) { // (s11)
        saved_shown = 1;
        u->uc_mcontext.__gregs[27] = 0x2222;
    }
}
// `raise` with a value in `s11`: what is there when it returns.
__attribute__((noinline)) static long raise_over_s11(long v) {
    long out;
    __asm__ volatile("mv s11, %1\n li a0, 10\n call raise\n mv %0, s11"
                     : "=r"(out)
                     : "r"(v)
                     : "s11", "ra", "t0", "t1", "t2", "t3", "t4", "t5", "t6", "a0", "a1", "a2", "a3", "a4", "a5", "a6", "a7", "ft0",
                       "ft1", "ft2", "ft3", "ft4", "ft5", "ft6", "ft7", "ft8", "ft9", "ft10", "ft11", "fa0", "fa1", "fa2", "fa3",
                       "fa4", "fa5", "fa6", "fa7", "memory");
    return out;
}
#endif

static void set_handler(void (*f)(int, siginfo_t *, void *)) {
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_sigaction = f;
    a.sa_flags = SA_SIGINFO;
    CHECK(sigaction(SIGUSR1, &a, 0) == 0);
}

static void registers_alone(void) {
    set_handler(scribble);
    CHECK(raise(SIGUSR1) == 0);
    int took = 1;
#ifdef __riscv
    set_handler(edit_saved);
    long after = raise_over_s11(0x1111);
    took = after == (saved_shown ? 0x2222 : 0x1111);
#endif
    install(SIGUSR1, 0);
    got.context = 0;
    CHECK(raise(SIGUSR1) == 0);
    printf("registers changed without the pc: went on %d, a kept one is the program's %d\n", got.context, took);
}

// ---- a changed pc that comes back, at a call's end ----

#ifdef __riscv
// A runtime's injected call: the handler leaves the old `ra` and `pc` on the stack, and this puts them back.
void injected(void);
__asm__(".text\n .globl injected\n injected:\n ld ra, 0(sp)\n ld t6, 8(sp)\n addi sp, sp, 16\n jr t6\n");
static volatile int injections;
static void inject(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si;
    ucontext_t *u = p;
    unsigned long *g = u->uc_mcontext.__gregs, *sp = (unsigned long *)(g[2] - 16);
    sp[0] = g[1];
    sp[1] = g[0];
    g[2] = (unsigned long)sp;
    g[1] = g[0];
    g[0] = (unsigned long)injected;
    injections++;
}
#endif
#ifdef OS_ONLY
// (`ra` left alone: where the signal was taken is what it holds, so the function's return goes on from there)
static volatile int returned_from;
static void returns(void) { returned_from++; }
static void call_it(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si;
    UC_PC((ucontext_t *)p) = (uintptr_t)returns;
}
#endif
#ifdef __riscv
// Sent elsewhere with values in registers a call does not keep, `t5` and `t6` among them: each is as the context said.
__attribute__((used)) void registers_there(unsigned long a, unsigned long b, unsigned long c) {
    printf("sent elsewhere with registers: t5 %d t6 %d\n", a == 0x5555 && c == 1, b == 0x6666);
    fflush(stdout);
    _exit(0);
}
void read_registers(void);
__asm__(".text\n .globl read_registers\n read_registers:\n mv a0, t5\n mv a1, t6\n li a2, 1\n tail registers_there\n");
static void send_with_registers(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si;
    ucontext_t *u = p;
    u->uc_mcontext.__gregs[30] = 0x5555;
    u->uc_mcontext.__gregs[31] = 0x6666;
    UC_SP(u) &= ~15ull;
    UC_PC(u) = (uintptr_t)read_registers;
}
#endif

// Output for a pipe nobody reads, left for `exit` to flush: its `SIGPIPE` is acted on.
static void closed_at_exit(void) {
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
        int fds[2];
        CHECK(signal(SIGPIPE, SIG_DFL) != SIG_ERR);
        CHECK(pipe(fds) == 0 && close(fds[0]) == 0);
        FILE *f = fdopen(fds[1], "w");
        CHECK(f && fputc('x', f) == 'x');
        exit(0);
    }
    jumped("exit with output for a closed pipe", p);
}

static void comes_back(void) {
    int calls = 1, runs = 1;
#ifdef OS_ONLY
    set_handler(call_it);
    CHECK(raise(SIGUSR1) == 0);
    calls = returned_from == 1;
#endif
    printf("a function called and returned: the call went on %d\n", calls);
#ifdef __riscv
    set_handler(inject);
    for (int i = 0; i < 2000; i++)
        CHECK(raise(SIGUSR1) == 0);
    runs = injections == 2000;
#endif
    later = 0;
    struct itimerval in = {{0, 0}, {0, 30000}};
    CHECK(signal(SIGALRM, on_later) != SIG_ERR);
    CHECK(setitimer(ITIMER_REAL, &in, 0) == 0);
    while (!later) {
    }
    printf("an injected call 2000 times: ran %d, blocked %d, a later signal reached a loop 1\n", runs, blocked(SIGUSR1));
    // (and at the end of other calls: an unblocking `pthread_sigmask`, a write to a pipe nobody reads)
    int masked = 1, piped = 1;
#ifdef __riscv
    sigset_t one, none;
    sigemptyset(&none);
    sigemptyset(&one);
    sigaddset(&one, SIGUSR1);
    set_handler(inject);
    injections = 0;
    CHECK(pthread_sigmask(SIG_BLOCK, &one, 0) == 0);
    CHECK(raise(SIGUSR1) == 0);
    CHECK(pthread_sigmask(SIG_SETMASK, &none, 0) == 0);
    masked = injections == 1;
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_sigaction = inject;
    a.sa_flags = SA_SIGINFO;
    CHECK(sigaction(SIGPIPE, &a, 0) == 0);
    int fds[2];
    CHECK(pipe(fds) == 0 && close(fds[0]) == 0);
    errno = 0;
    piped = write(fds[1], "x", 1) == -1 && errno == EPIPE && injections == 2;
    close(fds[1]);
    CHECK(signal(SIGPIPE, SIG_DFL) != SIG_ERR);
#endif
    printf("an injected call at other calls' ends: pthread_sigmask %d, write %d\n", masked, piped);
    install(SIGUSR1, 0);
#ifdef __riscv
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
        set_handler(send_with_registers);
        raise(SIGUSR1);
        _exit(9);
    }
    jumped("registers", p);
#else
    printf("sent elsewhere with registers: t5 1 t6 1\nregisters: ended 0\n");
#endif
}

// ---- handlers that never come back out of a blocked call ----

#define AWAY 5
static volatile int away_left, away_in, spinning, reached;
static pthread_t away_target;
static void (*volatile blocked_call)(void);
static void on_reach(int sig) {
    (void)sig;
    reached = 1;
}
static void ignore_it(int sig) { (void)sig; }
// Two signals that are pending together as a handler returns: the first gets a frame, and the second is found while that frame's handler
// has not started.
static void hold(int sig) {
    (void)sig;
    usleep(100000);
}
static void handlers_for_two_queued(void) {
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_handler = ignore_it;
    a.sa_flags = SA_NODEFER | SA_RESTART;
    CHECK(sigaction(SIGHUP, &a, 0) == 0);
    a.sa_handler = hold;
    a.sa_flags = SA_RESTART;
    sigaddset(&a.sa_mask, SIGHUP);
    sigaddset(&a.sa_mask, SIGUSR1);
    CHECK(sigaction(SIGALRM, &a, 0) == 0);
}
static void queue_behind(void) {
    CHECK(pthread_kill(away_target, SIGALRM) == 0);
    usleep(20000);
    CHECK(pthread_kill(away_target, SIGHUP) == 0);
}
static void again(long left) {
    if (left) {
        away_in++;
        blocked_call();
        _exit(9);
    }
    away_in++;
    while (!reached) {
    }
    pthread_setcanceltype(PTHREAD_CANCEL_ASYNCHRONOUS, 0);
    spinning = 1;
    for (;;) {
    }
}
static void go_away(int sig, siginfo_t *si, void *p) {
    send_elsewhere(sig, si, p);
    UC_PC((ucontext_t *)p) = (uintptr_t)again;
    UC_ARG((ucontext_t *)p) = --away_left;
}
static void *away_thread(void *a) {
    again(AWAY);
    return a;
}
static int until(volatile int *word, int value) {
    for (int i = 0; i < 5000 && *word < value; i++)
        usleep(1000);
    return *word >= value;
}
// `at_server`: wait until the call the thread is to be interrupted in is where it blocks.
static void left_for_good(const char *what, void (*setup)(void), void (*call)(void), void (*at_server)(void)) {
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
        pthread_t t;
        setup();
        set_handler(go_away);
        CHECK(signal(SIGUSR2, on_reach) != SIG_ERR);
        away_left = AWAY;
        blocked_call = call;
        CHECK(pthread_create(&t, 0, away_thread, 0) == 0);
        away_target = t;
        int n = 0;
        while (n < AWAY && until(&away_in, n + 1)) {
            at_server();
            CHECK(pthread_kill(t, SIGUSR1) == 0);
            n++;
        }
        int there = until(&away_in, AWAY + 1);
        CHECK(pthread_kill(t, SIGUSR2) == 0);
        int loop = until(&reached, 1);
        printf("%s: left %d times %d, a signal reached a loop %d\n", what, n, there, loop);
        fflush(stdout);
        if (!loop || !until(&spinning, 1))
            _exit(1);
        usleep(20000);
        void *end = 0;
        CHECK(pthread_cancel(t) == 0);
        CHECK(pthread_join(t, &end) == 0);
        printf("%s: cancelled at once %d\n", what, end == PTHREAD_CANCELED);
        fflush(stdout);
        _exit(0);
    }
    jumped(what, p);
}
static void nothing(void) {}
static void in_pause(void) { pause(); }
static void asleep(void) { usleep(30000); }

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

// ---- the OS's own: a wait's code that was sent elsewhere and comes back, and calls a server has ----

#ifdef OS_ONLY
int __os_test_channel(uint64_t ends[2]);
long long __os_test_call(uint64_t ch);
uint64_t __os_test_read(uint64_t ch, uint64_t ms, uint32_t *txid);
static uint64_t ends[2];
static void server_call(void) { __os_test_call(ends[0]); }
static void has_the_call(void) {
    uint32_t tx;
    CHECK(__os_test_read(ends[1], 5000, &tx) != 0);
    usleep(20000);
}
static void *call_the_server(void *a) {
    server_call();
    return a;
}
static void detour(void) {}
// An injected call (`inject`), and one that leaves `ra` alone, whose function returns where that points.
static void call_with_ra_alone(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si;
    UC_PC((ucontext_t *)p) = (uintptr_t)detour;
}
// Two contexts switched by signals, one taken at a call's end and one in a wait: both of one `pc`.
static mcontext_t at_end_of_a_call, in_a_pause;
static char other_stack[65536] __attribute__((aligned(16)));
static volatile int step;
static void second(void) {
    struct itimerval in = {{0, 0}, {0, 30000}};
    CHECK(setitimer(ITIMER_REAL, &in, 0) == 0);
    pause();
    _exit(8);
}
static void switcher(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si;
    ucontext_t *u = p;
    switch (step++) {
    case 0:
        at_end_of_a_call = u->uc_mcontext;
        UC_PC(u) = (uintptr_t)second;
        UC_SP(u) = (uintptr_t)(other_stack + sizeof other_stack);
        break;
    case 1:
        in_a_pause = u->uc_mcontext;
        u->uc_mcontext = at_end_of_a_call;
        break;
    default:
        u->uc_mcontext = in_a_pause;
    }
}
static void switched(void) {
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
        struct sigaction a;
        memset(&a, 0, sizeof a);
        a.sa_sigaction = switcher;
        a.sa_flags = SA_SIGINFO;
        CHECK(sigaction(SIGUSR1, &a, 0) == 0);
        CHECK(sigaction(SIGALRM, &a, 0) == 0);
        CHECK(raise(SIGUSR1) == 0);
        later = 0;
        struct itimerval in = {{0, 0}, {0, 30000}};
        CHECK(signal(SIGALRM, on_later) != SIG_ERR);
        CHECK(setitimer(ITIMER_REAL, &in, 0) == 0);
        while (!later) {
        }
        printf("switched out of a wait, and a signal reached a loop\n");
        fflush(stdout);
        raise(SIGUSR1);
        _exit(0);
    }
    jumped("came back to a wait switched out of", p);
}

static int come_back(void) {
    switched();
    void (*handlers[2])(int, siginfo_t *, void *) = {inject, call_with_ra_alone};
    for (int i = 0; i < 2; i++) {
        fflush(stdout);
        pid_t p = fork();
        if (p == 0) {
            struct sigaction a;
            memset(&a, 0, sizeof a);
            a.sa_sigaction = handlers[i];
            a.sa_flags = SA_SIGINFO;
            CHECK(sigaction(SIGALRM, &a, 0) == 0);
            struct itimerval in = {{0, 0}, {0, 30000}};
            CHECK(setitimer(ITIMER_REAL, &in, 0) == 0);
            pause();
            _exit(0);
        }
        jumped("came back into a wait", p);
    }
    // (and into a wait of the library's own, where the signal thread's frame is what the handler was given)
    fflush(stdout);
    pid_t w = fork();
    if (w == 0) {
        static pthread_mutex_t m = PTHREAD_MUTEX_INITIALIZER;
        static pthread_cond_t c = PTHREAD_COND_INITIALIZER;
        struct sigaction a;
        memset(&a, 0, sizeof a);
        a.sa_sigaction = inject;
        a.sa_flags = SA_SIGINFO;
        CHECK(sigaction(SIGALRM, &a, 0) == 0);
        struct itimerval in = {{0, 0}, {0, 30000}};
        CHECK(setitimer(ITIMER_REAL, &in, 0) == 0);
        CHECK(pthread_mutex_lock(&m) == 0);
        pthread_cond_wait(&c, &m);
        _exit(0);
    }
    jumped("came back into a condition wait", w);
    // (and into a call a server has, where the signal thread's frame may be what the handler was given)
    for (int i = 0; i < 2; i++) {
        fflush(stdout);
        pid_t p = fork();
        if (p == 0) {
            struct sigaction a;
            memset(&a, 0, sizeof a);
            a.sa_sigaction = handlers[i];
            a.sa_flags = SA_SIGINFO;
            CHECK(sigaction(SIGUSR1, &a, 0) == 0);
            CHECK(__os_test_channel(ends) == 0);
            pthread_t t;
            CHECK(pthread_create(&t, 0, call_the_server, 0) == 0);
            has_the_call();
            CHECK(pthread_kill(t, SIGUSR1) == 0);
            pthread_join(t, 0);
            _exit(0);
        }
        jumped("came back into a server call", p);
    }
    return 0;
}

// The library's own waits, which no server has: a condition variable's and a semaphore's.
static pthread_mutex_t held_across;
static pthread_cond_t never_signalled = PTHREAD_COND_INITIALIZER;
static sem_t never_posted;
static void make_waits(void) {
    pthread_mutexattr_t a;
    CHECK(pthread_mutexattr_init(&a) == 0);
    CHECK(pthread_mutexattr_settype(&a, PTHREAD_MUTEX_ERRORCHECK) == 0);
    CHECK(pthread_mutex_init(&held_across, &a) == 0);
    CHECK(sem_init(&never_posted, 0, 0) == 0);
    handlers_for_two_queued();
}
static void in_cond_wait(void) {
    pthread_mutex_lock(&held_across); // (held still if the signal came after the wait)
    for (;;)
        pthread_cond_wait(&never_signalled, &held_across);
}
static void in_sem_wait(void) {
    for (;;)
        sem_wait(&never_posted);
}
static void queued_asleep(void) {
    usleep(30000);
    queue_behind();
}

static void make_channel(void) { CHECK(__os_test_channel(ends) == 0); }
static void make_queued_channel(void) {
    make_channel();
    handlers_for_two_queued();
}
static void queued_in_call(void) {
    has_the_call();
    queue_behind();
}
static int away(void) {
    left_for_good("out of a server call", make_channel, server_call, has_the_call);
    left_for_good("out of a condition wait", make_waits, in_cond_wait, asleep);
    left_for_good("out of a semaphore wait", make_waits, in_sem_wait, asleep);
    left_for_good("out of a condition wait, another signal first", make_waits, in_cond_wait, queued_asleep);
    left_for_good("out of a server call, another signal first", make_queued_channel, server_call, queued_in_call);
    return 0;
}
// ---- a second signal at the points of a delivery, and a nested handler's exits ----

void __os_trap_gap(int at);
int __os_thread_records(pthread_t t);
static volatile int gap_at, gap_hit, gap_leaves, first_runs;
static void (*volatile gap_wait)(void);
static void first_handler(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
    first_runs++;
}
// Near the top of the thread's stack: a jump to here is above every record a delivery left on it.
static volatile uintptr_t gap_base;
static void go_above(int sig, siginfo_t *si, void *p) {
    // (a point this thread never reached is not to be met later, in the loop)
    __os_trap_gap(0);
    go_away(sig, si, p);
    UC_SP((ucontext_t *)p) = gap_base;
}
// The breakpoint's handler: for good to the loop, or past the breakpoint.
static void at_the_point(int sig, siginfo_t *si, void *p) {
    gap_hit++;
    if (gap_leaves)
        go_above(sig, si, p);
    else
        UC_PC((ucontext_t *)p) += 4;
}
static void *gap_thread(void *a) {
    volatile char top = 0;
    gap_base = ((uintptr_t)&top - 64) & ~(uintptr_t)15;
    if (gap_at)
        __os_trap_gap(gap_at);
    for (;;)
        gap_wait();
    return a;
}
static void pause_again(void) { pause(); }
static void compute(void) {
    for (;;)
        __asm__ volatile("");
}
static void set_for(int sig, void (*f)(int, siginfo_t *, void *), int flags) {
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_sigaction = f;
    a.sa_flags = SA_SIGINFO | flags;
    CHECK(sigaction(sig, &a, 0) == 0);
}
// (At point 1 the second signal finds the first handler not begun, so its context counts as one taken in the wait: going past the
// breakpoint there changes its `pc`, which leaves the call, and the first handler's return into it ends the process.)
// A thread blocked by `call` is sent a signal; `at` is where a second one finds it (0: the first handler raises it itself), which
// leaves for good or goes on. Then it must still be left, signalled and cancelled as any thread.
static void second_at(const char *what, int at, int leaves, int flags, void (*setup)(void), void (*call)(void), void (*at_server)(void),
                      void (*first)(int, siginfo_t *, void *)) {
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
        pthread_t t;
        setup();
        set_for(SIGUSR1, first, flags);
        set_for(SIGTRAP, at_the_point, 0);
        set_for(SIGURG, go_above, 0);
        CHECK(signal(SIGUSR2, on_reach) != SIG_ERR);
        gap_at = at, gap_leaves = leaves, gap_wait = call, away_left = 1;
        CHECK(pthread_create(&t, 0, gap_thread, 0) == 0);
        away_target = t;
        at_server();
        CHECK(pthread_kill(t, SIGUSR1) == 0);
        for (int i = 0; i < 300 && !(leaves ? away_in : gap_hit); i++)
            usleep(1000);
        int hit = gap_hit, left = away_in;
        // (at point 1 going past the breakpoint ends the process once the first handler has returned, which takes as long as it
        // takes: nothing is sent meanwhile, since a signal that moved the thread first would keep it from the old `pc`)
        if (at == 1 && !leaves && setup != nothing)
            sleep(30);
        if (!left) {
            usleep(30000);
            CHECK(pthread_kill(t, SIGURG) == 0);
        }
        int there = until(&away_in, 1);
        CHECK(pthread_kill(t, SIGUSR2) == 0);
        int loop = until(&reached, 1);
        printf("%s at %d %s: point %d, there %d, a signal reached a loop %d", what, at, leaves ? "for good" : "and on", hit, there, loop);
        fflush(stdout);
        if (!loop || !until(&spinning, 1))
            _exit(1);
        usleep(20000);
        void *end = 0;
        CHECK(pthread_cancel(t) == 0);
        CHECK(pthread_join(t, &end) == 0);
        printf(", cancelled %d\n", end == PTHREAD_CANCELED);
        fflush(stdout);
        _exit(0);
    }
    int st = 0;
    // (a thread that a case leaves stuck is said, not waited for)
    pid_t ended = 0;
    for (int i = 0; i < 1000 && (ended = waitpid(p, &st, WNOHANG)) == 0; i++)
        usleep(10000);
    if (ended == 0) {
        CHECK(kill(p, SIGKILL) == 0 && waitpid(p, &st, 0) == p);
    }
    if (st != 0)
        printf("\n%s at %d: ended %d\n", what, at, WIFSIGNALED(st) ? -WTERMSIG(st) : WEXITSTATUS(st));
}
static void raise_again(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
    first_runs++;
    __asm__ volatile(".option push\n.option norvc\nebreak\n.option pop");
}
// A nested handler loads the context of the one under it, which was taken in `sigsuspend`.
static mcontext_t outer_context;
static sigset_t outer_mask;
static void under(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si;
    ucontext_t *u = p;
    outer_context = u->uc_mcontext;
    outer_mask = u->uc_sigmask;
    raise(SIGUSR2);
    _exit(7);
}
static void over(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si;
    ucontext_t *u = p;
    u->uc_mcontext = outer_context;
    u->uc_sigmask = outer_mask;
    sigaddset(&u->uc_sigmask, SIGHUP);
}
static void load_outer(void) {
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
        set_for(SIGUSR1, under, 0);
        set_for(SIGUSR2, over, 0);
        sigset_t one, none;
        sigemptyset(&none);
        sigemptyset(&one);
        sigaddset(&one, SIGUSR1);
        CHECK(pthread_sigmask(SIG_BLOCK, &one, 0) == 0);
        int good = 0;
        for (int i = 0; i < 1000; i++) {
            CHECK(raise(SIGUSR1) == 0);
            errno = 0;
            good += sigsuspend(&none) == -1 && errno == EINTR && blocked(SIGUSR1) && !blocked(SIGUSR2) && blocked(SIGHUP);
        }
        printf("a nested handler loads the context under it: %d of 1000, records %d\n", good, __os_thread_records(pthread_self()));
        _exit(0);
    }
    jumped("the outer context", p);
}
static FILE *held_stream;
static int quiet_pipe[2];
// The same switch with both frames the signal thread's and its own: the thread computes.
static volatile int counting, counted;
static void *count_up(void *a) {
    for (;;) {
        counting = 1;
        counted++;
    }
    return a;
}
static void load_outer_computing(void) {
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
        set_for(SIGUSR1, under, 0);
        set_for(SIGUSR2, over, 0);
        pthread_t t;
        CHECK(pthread_create(&t, 0, count_up, 0) == 0);
        CHECK(until(&counting, 1));
        CHECK(pthread_kill(t, SIGUSR1) == 0);
        usleep(30000);
        int before = counted;
        usleep(30000);
        printf("a nested handler loads a frame's context: goes on %d, records %d\n", counted != before, __os_thread_records(t));
        _exit(0);
    }
    jumped("a frame's context", p);
}
// A frame's handler run over `sigsuspend` returns: the wait puts back the mask from before it, and what the handler said of that.
static volatile int frame_ran, edit_how;
static void edits(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si;
    ucontext_t *u = p;
    if (edit_how == 1)
        sigfillset(&u->uc_sigmask);
    frame_ran = 1;
}
static volatile int masks_said = -1;
static void *suspends(void *a) {
    sigset_t one, none;
    sigemptyset(&none);
    sigemptyset(&one);
    sigaddset(&one, SIGHUP);
    CHECK(pthread_sigmask(SIG_SETMASK, &one, 0) == 0);
    sigsuspend(&none);
    masks_said = blocked(SIGHUP) | blocked(SIGUSR1) << 1 | blocked(SIGKILL) << 2 | blocked(SIGSTOP) << 3;
    return a;
}
static void frame_in_a_masked_wait(void) {
    for (int how = 0; how < 2; how++) {
        fflush(stdout);
        pid_t p = fork();
        if (p == 0) {
            edit_how = how;
            set_for(SIGUSR1, edits, 0);
            pthread_t t;
            CHECK(pthread_create(&t, 0, suspends, 0) == 0);
            usleep(30000);
            CHECK(pthread_kill(t, SIGUSR1) == 0);
            CHECK(pthread_join(t, 0) == 0);
            printf("a frame's handler over sigsuspend%s: blocked SIGHUP %d SIGUSR1 %d SIGKILL %d SIGSTOP %d\n",
                   how ? " fills the mask" : "", masks_said & 1, masks_said >> 1 & 1, masks_said >> 2 & 1, masks_said >> 3 & 1);
            _exit(0);
        }
        jumped("a frame over a masked wait", p);
    }
}
// A frame's handler unblocks a signal in its context and goes elsewhere: the signal, sent from outside, gets through.
static void stay(void) {
    for (;;)
        pause();
}
static void unblocks_and_goes(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si;
    ucontext_t *u = p;
    sigdelset(&u->uc_sigmask, SIGTERM);
    UC_PC(u) = (uintptr_t)stay;
    UC_SP(u) &= ~15ull;
}
static void *suspends_for_good(void *a) {
    sigset_t none;
    sigemptyset(&none);
    sigsuspend(&none);
    _exit(7);
    return a;
}
static void masked_wait_changed_pc(void) {
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
        sigset_t term;
        sigemptyset(&term);
        sigaddset(&term, SIGTERM);
        // (blocked in every thread: the signal to the process gets through only as the context said)
        CHECK(sigprocmask(SIG_BLOCK, &term, 0) == 0);
        set_for(SIGUSR1, unblocks_and_goes, 0);
        pthread_t t;
        CHECK(pthread_create(&t, 0, suspends_for_good, 0) == 0);
        usleep(30000);
        CHECK(pthread_kill(t, SIGUSR1) == 0);
        usleep(30000);
        CHECK(kill(getpid(), SIGTERM) == 0);
        usleep(1000000);
        _exit(3);
    }
    int st = 0;
    CHECK(waitpid(p, &st, 0) == p);
    printf("a signal unblocked by a context that goes elsewhere gets through: %d\n", WIFSIGNALED(st) && WTERMSIG(st) == SIGTERM);
}
// A plain handler over a wait is left by a nested one's jump, over and over: no call's place is used up.
static sigjmp_buf out_of_both;
static void jumps_out(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
    siglongjmp(out_of_both, 1);
}
static void plain_raises(int sig) {
    (void)sig;
    raise(SIGUSR2);
}
static volatile int left_times;
static void *reads_and_leaves(void *a) {
    char c;
    for (int i = 0; i < 40; i++) {
        if (!sigsetjmp(out_of_both, 1)) {
            read(quiet_pipe[0], &c, 1);
            _exit(7);
        }
        left_times++;
    }
    read(quiet_pipe[0], &c, 1);
    return a;
}
static void plain_handler_left(void) {
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
        CHECK(pipe(quiet_pipe) == 0);
        CHECK(signal(SIGUSR1, plain_raises) != SIG_ERR);
        set_for(SIGUSR2, jumps_out, 0);
        pthread_t t;
        CHECK(pthread_create(&t, 0, reads_and_leaves, 0) == 0);
        for (int i = 0; i < 40; i++) {
            usleep(5000);
            CHECK(pthread_kill(t, SIGUSR1) == 0);
            CHECK(until(&left_times, i + 1));
        }
        usleep(30000);
        void *end = 0;
        CHECK(pthread_cancel(t) == 0);
        CHECK(pthread_join(t, &end) == 0);
        printf("a plain handler over a read left %d times, then cancelled %d\n", left_times, end == PTHREAD_CANCELED);
        _exit(0);
    }
    jumped("a plain handler left", p);
}
// A jump of the program's own, which the library does not see.
typedef unsigned long quiet_buf[14];
__attribute__((naked, returns_twice)) static int quiet_set(quiet_buf b) {
    __asm__("sd ra, 0(a0)\n sd sp, 8(a0)\n sd s0, 16(a0)\n sd s1, 24(a0)\n sd s2, 32(a0)\n sd s3, 40(a0)\n"
            "sd s4, 48(a0)\n sd s5, 56(a0)\n sd s6, 64(a0)\n sd s7, 72(a0)\n sd s8, 80(a0)\n sd s9, 88(a0)\n"
            "sd s10, 96(a0)\n sd s11, 104(a0)\n li a0, 0\n ret\n");
}
__attribute__((naked, noreturn)) static void quiet_jump(quiet_buf b) {
    __asm__("ld ra, 0(a0)\n ld sp, 8(a0)\n ld s0, 16(a0)\n ld s1, 24(a0)\n ld s2, 32(a0)\n ld s3, 40(a0)\n"
            "ld s4, 48(a0)\n ld s5, 56(a0)\n ld s6, 64(a0)\n ld s7, 72(a0)\n ld s8, 80(a0)\n ld s9, 88(a0)\n"
            "ld s10, 96(a0)\n ld s11, 104(a0)\n li a0, 1\n ret\n");
}
static quiet_buf quiet_to;
static volatile int settled, held_after = -1;
static void jumps_quietly(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
    quiet_jump(quiet_to);
}
__attribute__((noinline)) static void deep(void) {
    volatile char fill[32 * 1024];
    for (unsigned i = 0; i < sizeof fill; i++)
        fill[i] = 1;
}
// An asynchronous thread leaves a handler over its read by such a jump, into computing: a cancellation still acts.
static void reads_from(int sig, siginfo_t *si, void *p) {
    jumps_quietly(sig, si, p);
}
static void *leaves_a_read(void *a) {
    char c;
    CHECK(pthread_setcanceltype(PTHREAD_CANCEL_ASYNCHRONOUS, 0) == 0);
    if (!quiet_set(quiet_to)) {
        read(quiet_pipe[0], &c, 1);
        _exit(7);
    }
    settled = 1;
    compute();
    return a;
}
static void unseen_then_async(void) {
    set_for(SIGUSR1, reads_from, 0);
    pthread_t t;
    CHECK(pthread_create(&t, 0, leaves_a_read, 0) == 0);
    usleep(30000);
    CHECK(pthread_kill(t, SIGUSR1) == 0);
    CHECK(until(&settled, 1));
    usleep(30000);
    void *end = 0;
    CHECK(pthread_cancel(t) == 0);
    CHECK(pthread_join(t, &end) == 0);
    printf(": cancelled %d\n", end == PTHREAD_CANCELED);
}
// A deferred thread leaves a handler over its read by such a jump, and its next call is a wait of the library's own: a
// cancellation still acts there.
static sem_t never;
static void *leaves_a_read_and_waits(void *a) {
    char c;
    if (!quiet_set(quiet_to)) {
        read(quiet_pipe[0], &c, 1);
        _exit(7);
    }
    settled = 1;
    sem_wait(&never);
    return a;
}
static void unseen_then_wait(void) {
    set_for(SIGUSR1, reads_from, 0);
    CHECK(sem_init(&never, 0, 0) == 0);
    pthread_t t;
    CHECK(pthread_create(&t, 0, leaves_a_read_and_waits, 0) == 0);
    usleep(30000);
    CHECK(pthread_kill(t, SIGUSR1) == 0);
    CHECK(until(&settled, 1));
    usleep(30000);
    void *end = 0;
    CHECK(pthread_cancel(t) == 0);
    CHECK(pthread_join(t, &end) == 0);
    printf(": cancelled %d\n", end == PTHREAD_CANCELED);
}
// A thread on a stack given by `pthread_attr_setstack` that lies inside a larger mapping: what a jump nobody saw leaves on it is
// judged by position, and nothing is on the rest of the mapping, where a stack of the program's own has a suspended call.
static char region[(64 + 256) * 1024] __attribute__((aligned(16)));
static quiet_buf on_the_other, back_on_the_given;
static volatile int kept_entry = -1;
static void comes_back_quietly(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
    quiet_jump(back_on_the_given);
}
static void reads_on_the_other_stack(void) {
    char c;
    read(quiet_pipe[0], &c, 1);
    _exit(7);
}
static void *switches_stacks(void *a) {
    if (!quiet_set(back_on_the_given)) {
        on_the_other[0] = (unsigned long)reads_on_the_other_stack;
        on_the_other[1] = (unsigned long)(region + 64 * 1024);
        quiet_jump(on_the_other);
    }
    getpid();
    fflush(stdout);
    kept_entry = __os_thread_records(pthread_self());
    return a;
}
static pthread_t on_given(void *(*run)(void *)) {
    pthread_attr_t attr;
    pthread_t t;
    CHECK(pthread_attr_init(&attr) == 0);
    CHECK(pthread_attr_setstack(&attr, region + 64 * 1024, 256 * 1024) == 0);
    CHECK(pthread_create(&t, &attr, run, 0) == 0);
    return t;
}
static void unseen_on_a_given_stack(void) {
    set_for(SIGUSR1, reads_from, 0);
    pthread_t t = on_given(leaves_a_read);
    usleep(30000);
    CHECK(pthread_kill(t, SIGUSR1) == 0);
    CHECK(until(&settled, 1));
    usleep(30000);
    void *end = 0;
    CHECK(pthread_cancel(t) == 0);
    CHECK(pthread_join(t, &end) == 0);
    set_for(SIGUSR2, comes_back_quietly, 0);
    t = on_given(switches_stacks);
    usleep(30000);
    CHECK(pthread_kill(t, SIGUSR2) == 0);
    CHECK(pthread_join(t, 0) == 0);
    printf(": cancelled %d, the other stack's entry kept %d\n", end == PTHREAD_CANCELED, kept_entry);
}
// Two handlers over a stream call: the upper one jumps back into the lower, which goes on to use much stack, or to be signalled,
// and calls the library. The stream stays held.
static volatile int back_signals, upper_runs;
static void upper(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
    if (upper_runs++ == 0)
        quiet_jump(quiet_to);
}
static void lower(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
    if (!quiet_set(quiet_to)) {
        raise(SIGUSR2);
        _exit(7);
    }
    if (back_signals) {
        settled = 1;
        while (upper_runs < 2)
            ;
    } else {
        deep();
    }
    getpid();
    fflush(stdout);
    settled = 2;
    for (;;)
        pause();
}
static void *reads_a_line_slowly(void *a) {
    char line[8];
    fgets(line, sizeof line, held_stream);
    return a;
}
static void unseen_back(int signalled) {
    int fds[2];
    CHECK(pipe(fds) == 0);
    held_stream = fdopen(fds[0], "r");
    CHECK(held_stream != 0);
    back_signals = signalled;
    set_for(SIGUSR1, lower, 0);
    // (the jump returns from no handler: a mask that blocked the signal would stay)
    set_for(SIGUSR2, upper, SA_NODEFER);
    pthread_t t;
    CHECK(pthread_create(&t, 0, reads_a_line_slowly, 0) == 0);
    usleep(30000);
    CHECK(pthread_kill(t, SIGUSR1) == 0);
    if (signalled) {
        CHECK(until(&settled, 1));
        usleep(30000);
        CHECK(pthread_kill(t, SIGUSR2) == 0);
    }
    CHECK(until(&settled, 2));
    held_after = ftrylockfile(held_stream) != 0;
    printf(": held %d\n", held_after);
}
static void unseen_back_deep(void) { unseen_back(0); }
static void unseen_back_signal(void) { unseen_back(1); }
// A handler over a server call is left by such a jump, and the next signal's handler sleeps: a cancellation ends the sleep.
static void sleeps(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
    settled = 2;
    for (;;)
        pause();
}
static void *leaves_then_computes(void *a) {
    char c;
    if (!quiet_set(quiet_to)) {
        read(quiet_pipe[0], &c, 1);
        _exit(7);
    }
    settled = 1;
    compute();
    return a;
}
static void unseen_then_handler(void) {
    set_for(SIGUSR1, reads_from, 0);
    set_for(SIGUSR2, sleeps, 0);
    pthread_t t;
    CHECK(pthread_create(&t, 0, leaves_then_computes, 0) == 0);
    usleep(30000);
    CHECK(pthread_kill(t, SIGUSR1) == 0);
    CHECK(until(&settled, 1));
    usleep(30000);
    CHECK(pthread_kill(t, SIGUSR2) == 0);
    CHECK(until(&settled, 2));
    usleep(30000);
    void *end = 0;
    CHECK(pthread_cancel(t) == 0);
    CHECK(pthread_join(t, &end) == 0);
    printf(": cancelled %d\n", end == PTHREAD_CANCELED);
}
// A stream call is left by such a jump, which nobody sees: the stream stays the thread's until the thread ends, which passes it on.
static volatile int with_flockfile;
static void *leaves_a_stream_call(void *a) {
    char line[8];
    if (with_flockfile)
        flockfile(held_stream);
    if (!quiet_set(quiet_to)) {
        fgets(line, sizeof line, held_stream);
        _exit(7);
    }
    getpid();
    fflush(stdout);
    settled = 2;
    for (;;)
        pause();
}
static void unseen_stream(int flocked) {
    int fds[2];
    CHECK(pipe(fds) == 0);
    held_stream = fdopen(fds[0], "r");
    CHECK(held_stream != 0);
    with_flockfile = flocked;
    set_for(SIGUSR1, reads_from, 0);
    pthread_t t;
    CHECK(pthread_create(&t, 0, leaves_a_stream_call, 0) == 0);
    usleep(30000);
    CHECK(pthread_kill(t, SIGUSR1) == 0);
    CHECK(until(&settled, 2));
    int held = ftrylockfile(held_stream) != 0;
    CHECK(pthread_cancel(t) == 0 && pthread_join(t, 0) == 0);
    printf(": held %d, after its end %d\n", held, ftrylockfile(held_stream) != 0);
}
static void unseen_stream_free(void) { unseen_stream(0); }
static void unseen_stream_flocked(void) { unseen_stream(1); }
// A `jmp_buf` made straight after such a jump, before any library call, says nothing of the call the jump left: a jump to it
// lets go of nothing that a call still under way holds.
static FILE *second_stream;
static jmp_buf after_unseen;
static void outer_over_a_read(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
    char line[8];
    if (!quiet_set(quiet_to)) {
        fgets(line, sizeof line, second_stream);
        _exit(7);
    }
    if (!setjmp(after_unseen))
        longjmp(after_unseen, 1);
    settled = 2;
    for (;;)
        pause();
}
static void unseen_then_setjmp(void) {
    int a[2], b[2];
    CHECK(pipe(a) == 0 && pipe(b) == 0);
    held_stream = fdopen(a[0], "r");
    second_stream = fdopen(b[0], "r");
    CHECK(held_stream != 0 && second_stream != 0);
    set_for(SIGUSR1, outer_over_a_read, 0);
    set_for(SIGUSR2, reads_from, 0);
    pthread_t t;
    CHECK(pthread_create(&t, 0, reads_a_line_slowly, 0) == 0);
    usleep(30000);
    CHECK(pthread_kill(t, SIGUSR1) == 0);
    usleep(30000);
    CHECK(pthread_kill(t, SIGUSR2) == 0);
    CHECK(until(&settled, 2));
    int under = ftrylockfile(held_stream) != 0;
    printf(": held %d, the left one %d\n", under, ftrylockfile(second_stream) != 0);
}
static volatile int read_on;
// What a jump nobody saw left is not in the way of a handler's own return, whose calls lie over it.
__attribute__((noinline)) static void scrawl(void) {
    volatile char fill[32 * 1024];
    for (unsigned i = 0; i < sizeof fill; i++)
        fill[i] = (char)0xa5;
}
static void returns_after_a_jump(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
    char line[8];
    if (!quiet_set(quiet_to)) {
        fgets(line, sizeof line, second_stream);
        _exit(7);
    }
    scrawl();
    settled = 2;
}
static int b_end[2];
static void *reads_then_looks(void *a) {
    char line[8];
    read_on = fgets(line, sizeof line, held_stream) != 0;
    return a;
}
static void unseen_then_returns(void) {
    int a[2];
    CHECK(pipe(a) == 0 && pipe(b_end) == 0);
    held_stream = fdopen(a[0], "r");
    second_stream = fdopen(b_end[0], "r");
    CHECK(held_stream != 0 && second_stream != 0);
    set_for(SIGUSR1, returns_after_a_jump, SA_RESTART);
    set_for(SIGUSR2, reads_from, 0);
    read_on = 0;
    pthread_t t;
    CHECK(pthread_create(&t, 0, reads_then_looks, 0) == 0);
    usleep(30000);
    CHECK(pthread_kill(t, SIGUSR1) == 0);
    usleep(30000);
    CHECK(pthread_kill(t, SIGUSR2) == 0);
    CHECK(until(&settled, 2));
    usleep(30000);
    CHECK(write(a[1], "x\n", 2) == 2);
    CHECK(pthread_join(t, 0) == 0);
    int first = ftrylockfile(held_stream) != 0;
    printf(": read %d, held %d, the left one %d\n", read_on, first, ftrylockfile(second_stream) != 0);
}
// Three handlers over two stream calls, the top one on a frame of the signal thread's: it jumps back into the one under it, which
// writes over its record and goes on. The call that one is in stays held.
static void on_the_frame(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
    quiet_jump(quiet_to);
}
static void computes_then_reads(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
    if (!quiet_set(quiet_to)) {
        settled = 1;
        for (;;)
            ;
    }
    scrawl();
    getpid();
    settled = 2;
    for (;;)
        pause();
}
static void reads_the_second(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
    char line[8];
    fgets(line, sizeof line, second_stream);
}
static void unseen_from_a_frame(void) {
    int a[2], b[2];
    CHECK(pipe(a) == 0 && pipe(b) == 0);
    held_stream = fdopen(a[0], "r");
    second_stream = fdopen(b[0], "r");
    CHECK(held_stream != 0 && second_stream != 0);
    set_for(SIGUSR1, reads_the_second, 0);
    set_for(SIGUSR2, computes_then_reads, 0);
    set_for(SIGHUP, on_the_frame, 0);
    pthread_t t;
    CHECK(pthread_create(&t, 0, reads_a_line_slowly, 0) == 0);
    usleep(30000);
    CHECK(pthread_kill(t, SIGUSR1) == 0);
    usleep(30000);
    CHECK(pthread_kill(t, SIGUSR2) == 0);
    CHECK(until(&settled, 1));
    usleep(30000);
    CHECK(pthread_kill(t, SIGHUP) == 0);
    CHECK(until(&settled, 2));
    int under = ftrylockfile(held_stream) != 0;
    printf(": held %d, %d\n", under, ftrylockfile(second_stream) != 0);
}
// A stream closed by a handler over its read, which is then left by such a jump: a thread waiting for it goes on once the holder ends.
static void closes_and_leaves(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
    CHECK(fclose(held_stream) == 0);
    quiet_jump(quiet_to);
}
static void *closes_under_a_read(void *a) {
    char line[8];
    if (!quiet_set(quiet_to)) {
        fgets(line, sizeof line, held_stream);
        _exit(7);
    }
    getpid();
    settled = 2;
    for (;;)
        pause();
}
static void *waits_for_it(void *a) {
    flockfile(held_stream);
    funlockfile(held_stream);
    read_on = 1;
    return a;
}
static void unseen_after_close(void) {
    int fds[2];
    CHECK(pipe(fds) == 0);
    held_stream = fdopen(fds[0], "r");
    CHECK(held_stream != 0);
    set_for(SIGUSR1, closes_and_leaves, 0);
    read_on = 0;
    pthread_t t, w;
    CHECK(pthread_create(&t, 0, closes_under_a_read, 0) == 0);
    usleep(30000);
    CHECK(pthread_create(&w, 0, waits_for_it, 0) == 0);
    usleep(30000);
    CHECK(pthread_kill(t, SIGUSR1) == 0);
    CHECK(until(&settled, 2));
    usleep(30000);
    int early = read_on;
    CHECK(pthread_cancel(t) == 0 && pthread_join(t, 0) == 0);
    printf(": the waiter went on %d, after the holder's end %d\n", early, until(&read_on, 1));
}
static void unseen(const char *what, void (*run)(void)) {
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
        CHECK(pipe(quiet_pipe) == 0);
        printf("%s", what);
        fflush(stdout);
        run();
        fflush(stdout);
        _exit(0);
    }
    int st = 0;
    pid_t ended = 0;
    for (int i = 0; i < 500 && (ended = waitpid(p, &st, WNOHANG)) == 0; i++)
        usleep(10000);
    if (ended == 0)
        CHECK(kill(p, SIGKILL) == 0 && waitpid(p, &st, 0) == p);
    if (st != 0)
        printf("\n%s: ended %d\n", what, WIFSIGNALED(st) ? -WTERMSIG(st) : WEXITSTATUS(st));
}
// What a jump nobody saw left, judged by position (OD513's open faults). Each scenario is run in eight children; all must be right.
static sigjmp_buf left_to;
static int left_kind, next_kind, fill_byte;
static FILE *busy;
static void leaves_info(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
    quiet_jump(quiet_to);
}
static void leaves_plain(int sig) {
    (void)sig;
    quiet_jump(quiet_to);
}
static void jumps_back_info(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
    siglongjmp(left_to, 1);
}
static void jumps_back_plain(int sig) {
    (void)sig;
    siglongjmp(left_to, 1);
}
static void set_kind(int sig, int with_info, void (*info)(int, siginfo_t *, void *), void (*plain)(int)) {
    struct sigaction a;
    memset(&a, 0, sizeof a);
    if (with_info) {
        a.sa_sigaction = info;
        a.sa_flags = SA_SIGINFO;
    } else {
        a.sa_handler = plain;
    }
    CHECK(sigaction(sig, &a, 0) == 0);
}
__attribute__((noinline)) static void fill_and_jump(void) {
    volatile char fill[32 * 1024];
    for (unsigned i = 0; i < sizeof fill; i++)
        fill[i] = (char)fill_byte;
    siglongjmp(left_to, 1);
}
__attribute__((noinline)) static void go_down(int n) {
    volatile long here[8];
    for (int i = 0; i < 8; i++)
        here[i] = n + i;
    if (n)
        go_down(n - 1);
    else
        siglongjmp(left_to, 1);
    here[0] = here[1];
}
// The thread reads; a handler leaves the read by the jump nobody sees; `then` says what the thread does before it jumps to where
// it holds nothing.
static void *leaves_then(void *then) {
    char line[8];
    CHECK(getc(busy) != EOF);
    if (sigsetjmp(left_to, 1)) {
        settled = 2;
        for (;;)
            pause();
    }
    if (!quiet_set(quiet_to)) {
        fgets(line, sizeof line, held_stream);
        _exit(7);
    }
    settled = 1;
    ((void (*)(void))then)();
    _exit(8);
}
// The byte calls are made further down than the read was: the frame that takes the thread there writes over the calls the jump
// left (their records of the stream), and, being no deeper than this, not over the left handler's own record. (The depth that
// shows the fault depends on the library's frames, so each round takes another.)
static int round_no;
__attribute__((noinline)) static void byte_loop(void) {
    for (;;)
        CHECK(ungetc(getc(busy), busy) != EOF);
}
__attribute__((noinline)) static void byte_calls(void) {
    volatile char pad[1500 + 400 * round_no];
    for (unsigned i = 0; i < sizeof pad; i++)
        pad[i] = (char)0xa5;
    // (nothing but calls on bytes the buffer has: no entry to the library)
    byte_loop();
    pad[0] = 0;
}
static void descends(void) { go_down(400); }
static int read_end_is_free(void (*then)(void), int signalled) {
    int fds[2], b[2];
    CHECK(pipe(fds) == 0 && pipe(b) == 0);
    held_stream = fdopen(fds[0], "r");
    busy = fdopen(b[0], "r");
    CHECK(held_stream != 0 && busy != 0);
    CHECK(write(b[1], "abcdefgh", 8) == 8);
    set_kind(SIGUSR1, left_kind, leaves_info, leaves_plain);
    set_kind(SIGUSR2, next_kind, jumps_back_info, jumps_back_plain);
    settled = 0;
    pthread_t t;
    CHECK(pthread_create(&t, 0, leaves_then, (void *)then) == 0);
    usleep(30000);
    CHECK(pthread_kill(t, SIGUSR1) == 0);
    CHECK(until(&settled, 1));
    if (signalled) {
        usleep(10000);
        CHECK(pthread_kill(t, SIGUSR2) == 0);
    }
    CHECK(until(&settled, 2));
    return ftrylockfile(held_stream) == 0;
}
static int byte_plain_plain(void) {
    left_kind = 0, next_kind = 0;
    return read_end_is_free(byte_calls, 1);
}
static int byte_info_info(void) {
    left_kind = 1, next_kind = 1;
    return read_end_is_free(byte_calls, 1);
}
static int byte_plain_info(void) {
    left_kind = 0, next_kind = 1;
    return read_end_is_free(byte_calls, 1);
}
static int goes_down(void) {
    left_kind = 1;
    return read_end_is_free(descends, 0);
}
static int zeros_over_it(void) {
    left_kind = 1, fill_byte = 0;
    return read_end_is_free(fill_and_jump, 0);
}
static int pattern_over_it(void) {
    left_kind = 1, fill_byte = 0xa5;
    return read_end_is_free(fill_and_jump, 0);
}
static FILE *full_stream;
// Three handlers over two reads. The third, on a frame of the signal thread's, jumps back into the second, which calls the
// library and is signalled again. Both reads are still under way, so both streams stay held.
static void third_of_three(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
    quiet_jump(quiet_to);
}
static void fourth(int sig, siginfo_t *si, void *p) { (void)sig, (void)si, (void)p; }
static void second_of_three(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
    if (!quiet_set(quiet_to)) {
        settled = 1;
        for (;;)
            __asm__ volatile("");
    }
    // (the first library call after the jump, and it waits: the fourth handler runs inside it)
    fprintf(full_stream, "x");
    settled = 2;
}
static void first_of_three(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
    char line[8];
    fgets(line, sizeof line, second_stream);
    _exit(7);
}
static int middle_is_kept(void) {
    int a[2], b[2];
    CHECK(pipe(a) == 0 && pipe(b) == 0);
    held_stream = fdopen(a[0], "r");
    second_stream = fdopen(b[0], "r");
    CHECK(held_stream != 0 && second_stream != 0);
    int full[2];
    char block[512];
    memset(block, 'f', sizeof block);
    CHECK(pipe(full) == 0 && fcntl(full[1], F_SETFL, O_NONBLOCK) == 0);
    while (write(full[1], block, sizeof block) > 0)
        ;
    while (write(full[1], block, 1) == 1)
        ;
    CHECK(fcntl(full[1], F_SETFL, 0) == 0);
    full_stream = fdopen(full[1], "w");
    CHECK(full_stream != 0 && setvbuf(full_stream, 0, _IONBF, 0) == 0);
    set_for(SIGUSR1, first_of_three, SA_RESTART);
    set_for(SIGUSR2, second_of_three, SA_RESTART);
    set_for(SIGHUP, third_of_three, SA_RESTART);
    set_for(SIGWINCH, fourth, SA_RESTART);
    settled = 0;
    pthread_t t;
    CHECK(pthread_create(&t, 0, reads_a_line_slowly, 0) == 0);
    usleep(30000);
    CHECK(pthread_kill(t, SIGUSR1) == 0);
    usleep(30000);
    CHECK(pthread_kill(t, SIGUSR2) == 0);
    CHECK(until(&settled, 1));
    usleep(30000);
    CHECK(pthread_kill(t, SIGHUP) == 0);
    usleep(30000);
    CHECK(pthread_kill(t, SIGWINCH) == 0);
    usleep(30000);
    CHECK(fcntl(full[0], F_SETFL, O_NONBLOCK) == 0);
    for (int i = 0; i < 300 && settled != 2; i++) {
        while (read(full[0], block, sizeof block) > 0)
            ;
        usleep(1000);
    }
    CHECK(until(&settled, 2));
    usleep(30000);
    int under = ftrylockfile(held_stream) != 0;
    return under && ftrylockfile(second_stream) != 0;
}
static void eight_rounds(const char *what, int (*run)(void)) {
    int right = 0, first = 0;
    for (int r = 0; r < 8; r++) {
        fflush(stdout);
        round_no = r;
        pid_t p = fork();
        if (p == 0) {
            CHECK(pipe(quiet_pipe) == 0);
            _exit(run() ? 0 : 1);
        }
        int st = 0;
        pid_t ended = 0;
        for (int i = 0; i < 300 && (ended = waitpid(p, &st, WNOHANG)) == 0; i++)
            usleep(10000);
        if (ended == 0)
            CHECK(kill(p, SIGKILL) == 0 && waitpid(p, &st, 0) == p);
        right += st == 0;
        if (st != 0 && first == 0)
            first = WIFSIGNALED(st) ? -WTERMSIG(st) : WEXITSTATUS(st);
    }
    printf("%s: right in %d of 8", what, right);
    // (a wrong answer is 1, a hang -9)
    if (first)
        printf(", the first wrong one ended %d", first);
    printf("\n");
}
// A stream call is under a handler that waits, and a second handler moves the `pc` within that handler's run: the call under the
// first is not left, and its stream stays held.
static volatile int read_on, stream_free = -1;
static void look_at_the_stream(void) {
    read_on = 1;
    for (;;)
        pause();
}
static void waits_in_a_handler(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
    char c;
    read(quiet_pipe[0], &c, 1);
    _exit(7);
}
static void moved_within(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si;
    UC_PC((ucontext_t *)p) = (uintptr_t)look_at_the_stream;
    UC_SP((ucontext_t *)p) &= ~15ull;
}
static void *reads_a_line(void *a) {
    char line[8];
    fgets(line, sizeof line, held_stream);
    return a;
}
static void held_under_a_handler(void) {
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
        int fds[2];
        CHECK(pipe(fds) == 0 && pipe(quiet_pipe) == 0);
        held_stream = fdopen(fds[0], "r");
        CHECK(held_stream != 0);
        set_for(SIGUSR1, waits_in_a_handler, 0);
        set_for(SIGUSR2, moved_within, 0);
        pthread_t t;
        CHECK(pthread_create(&t, 0, reads_a_line, 0) == 0);
        usleep(30000);
        CHECK(pthread_kill(t, SIGUSR1) == 0);
        usleep(30000);
        CHECK(pthread_kill(t, SIGUSR2) == 0);
        CHECK(until(&read_on, 1));
        stream_free = ftrylockfile(held_stream) == 0;
        printf("a stream call under a handler moved within its run: held %d\n", !stream_free);
        _exit(0);
    }
    jumped("a stream under a handler", p);
}
// A frame made for a blocked thread on the smallest alternate stack writes nothing under it.
static volatile int small_ran;
static char below_small[1024 + 4096] __attribute__((aligned(16)));
static void on_small(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
    small_ran = 1;
}
static void *waits_with_a_small_stack(void *a) {
    stack_t ss = {.ss_sp = below_small + 1024, .ss_flags = 0, .ss_size = 4096};
    CHECK(sigaltstack(&ss, 0) == 0);
    sem_wait(&never_posted);
    return a;
}
static void smallest_stack(void) {
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
        memset(below_small, 0x5a, 1024);
        CHECK(sem_init(&never_posted, 0, 0) == 0);
        set_for(SIGUSR1, on_small, SA_ONSTACK);
        pthread_t t;
        CHECK(pthread_create(&t, 0, waits_with_a_small_stack, 0) == 0);
        usleep(30000);
        CHECK(pthread_kill(t, SIGUSR1) == 0);
        CHECK(until(&small_ran, 1));
        usleep(30000);
        int intact = 1;
        for (int i = 0; i < 1024; i++)
            intact &= below_small[i] == 0x5a;
        printf("the smallest alternate stack: nothing written under it %d\n", intact);
        _exit(0);
    }
    jumped("the smallest alternate stack", p);
}
// The same, the thread being inside a handler on its own stack already.
static void stays_in(int sig, siginfo_t *si, void *p) {
    (void)sig, (void)si, (void)p;
    settled = 1;
    for (;;)
        __asm__ volatile("");
}
static void *computes_with_a_small_stack(void *a) {
    stack_t ss = {.ss_sp = below_small + 1024, .ss_flags = 0, .ss_size = 4096};
    CHECK(sigaltstack(&ss, 0) == 0);
    compute();
    return a;
}
static void smallest_stack_nested(void) {
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
        memset(below_small, 0x5a, 1024);
        set_for(SIGUSR1, on_small, SA_ONSTACK);
        set_for(SIGUSR2, stays_in, 0);
        pthread_t t;
        CHECK(pthread_create(&t, 0, computes_with_a_small_stack, 0) == 0);
        usleep(30000);
        CHECK(pthread_kill(t, SIGUSR2) == 0);
        CHECK(until(&settled, 1));
        CHECK(pthread_kill(t, SIGUSR1) == 0);
        CHECK(until(&small_ran, 1));
        usleep(30000);
        int intact = 1;
        for (int i = 0; i < 1024; i++)
            intact &= below_small[i] == 0x5a;
        printf("the smallest alternate stack, inside a handler: nothing written under it %d\n", intact);
        _exit(0);
    }
    jumped("the smallest alternate stack, nested", p);
}
static int gaps(void) {
    static const struct {
        const char *name;
        void (*setup)(void), (*call)(void), (*at_server)(void);
    } waits[] = {
        {"a server call", make_channel, server_call, has_the_call},
        {"a condition wait", make_waits, in_cond_wait, asleep},
        {"a semaphore wait", make_waits, in_sem_wait, asleep},
        {"pause", nothing, pause_again, asleep},
    };
    for (unsigned w = 0; w < sizeof waits / sizeof *waits; w++) {
        for (int at = 1; at <= 5; at++)
            for (int leaves = 1; leaves >= 0; leaves--)
                second_at(waits[w].name, at, leaves, 0, waits[w].setup, waits[w].call, waits[w].at_server, first_handler);
        // (in the handler itself: the second signal is its own breakpoint)
        for (int leaves = 1; leaves >= 0; leaves--)
            second_at(waits[w].name, 0, leaves, 0, waits[w].setup, waits[w].call, waits[w].at_server, raise_again);
    }
    // (the first signal finds the thread computing: its frame is the signal thread's, and points 3 and 4 are not on its way)
    for (int at = 1; at <= 5; at += at == 2 ? 3 : 1)
        for (int leaves = 1; leaves >= 0; leaves--)
            second_at("computing", at, leaves, 0, nothing, compute, asleep, first_handler);
    for (int leaves = 1; leaves >= 0; leaves--)
        second_at("computing", 0, leaves, 0, nothing, compute, asleep, raise_again);
    load_outer();
    load_outer_computing();
    frame_in_a_masked_wait();
    masked_wait_changed_pc();
    held_under_a_handler();
    smallest_stack();
    smallest_stack_nested();
    plain_handler_left();
    unseen("an unseen jump, then an asynchronous cancellation", unseen_then_async);
    unseen("an unseen jump, then a semaphore wait, cancelled", unseen_then_wait);
    unseen("an unseen jump on a stack from setstack", unseen_on_a_given_stack);
    unseen("an unseen jump back into the handler under it, then deep stack", unseen_back_deep);
    unseen("an unseen jump back into the handler under it, then a signal", unseen_back_signal);
    unseen("an unseen jump, a signal, and a cancellation in its handler", unseen_then_handler);
    unseen("an unseen jump out of a stream call", unseen_stream_free);
    unseen("an unseen jump out of a stream call under flockfile", unseen_stream_flocked);
    unseen("an unseen jump, then setjmp and longjmp", unseen_then_setjmp);
    unseen("an unseen jump, then the handler returns", unseen_then_returns);
    unseen("an unseen jump from a frame's handler, over two streams", unseen_from_a_frame);
    unseen("an unseen jump out of a read whose stream a handler closed", unseen_after_close);
    eight_rounds("byte calls after an unseen jump, plain then plain", byte_plain_plain);
    eight_rounds("byte calls after an unseen jump, siginfo then siginfo", byte_info_info);
    eight_rounds("byte calls after an unseen jump, plain then siginfo", byte_plain_info);
    eight_rounds("three handlers, a jump over one", middle_is_kept);
    eight_rounds("deep use after an unseen jump", goes_down);
    eight_rounds("zeros over what an unseen jump left", zeros_over_it);
    eight_rounds("a pattern over what an unseen jump left", pattern_over_it);
    return 0;
}

#else
static int come_back(void) { return 0; }
static int away(void) { return 0; }
static int gaps(void) { return 0; }
#endif

int sigctx_test(const char *what) {
    setvbuf(stdout, 0, _IONBF, 0);
    if (!strcmp(what, "comeback"))
        return come_back();
    if (!strcmp(what, "away"))
        return away();
    if (!strcmp(what, "gaps"))
        return gaps();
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
    comes_back();
    closed_at_exit();
    left_for_good("out of pause", nothing, in_pause, asleep);
    return 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) {
    return sigctx_test(argc > 1 ? argv[1] : "run");
}
#endif
