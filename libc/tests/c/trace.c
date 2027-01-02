/* Walks of frame records (`rt/src/trace.rs`): user programs are built with frame pointers. Each check names the callers by the return
 * addresses they saw for themselves. */
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <ucontext.h>
#include <unistd.h>

int __os_test_walk(uintptr_t ra, uintptr_t s0, uintptr_t *out, int max);
int trace_test(void);

#define MAX 64
static int failures;
static void check(const char *what, int ok) {
    if (!ok) {
        failures++;
        printf("FAIL: %s\n", what);
    } else {
        printf("ok: %s\n", what);
    }
}

/* the return addresses into `outer` (in the test), `middle` (in outer) and `inner` (in middle) */
static uintptr_t into_test, into_outer, into_middle;
static uintptr_t of_context[MAX], of_handler[MAX];
static volatile sig_atomic_t n_context, n_handler, handled;
static int spin;

/* are the three there, innermost first? */
static int reaches(const uintptr_t *walk, int n) {
    int i = 0;
    while (i < n && walk[i] != into_middle) i++;
    while (i < n && walk[i] != into_outer) i++;
    while (i < n && walk[i] != into_test) i++;
    return i < n;
}

static void handler(int sig, siginfo_t *info, void *context) {
    ucontext_t *uc = context;
    (void)sig;
    (void)info;
    of_context[0] = uc->uc_mcontext.__gregs[0];
    n_context = 1 + __os_test_walk(uc->uc_mcontext.__gregs[1], uc->uc_mcontext.__gregs[8], of_context + 1, MAX - 1);
    n_handler = __os_test_walk(0, (uintptr_t)__builtin_frame_address(0), of_handler, MAX);
    handled = 1;
}

__attribute__((noinline)) static void inner(void) {
    into_middle = (uintptr_t)__builtin_return_address(0);
    if (spin) {
        /* (no call in the loop: the signal thread's delivery, to code the handler's walk must cross the signal frame to reach) */
        while (!handled) __asm__ volatile("" ::: "memory");
    } else {
        raise(SIGUSR1);
    }
    __asm__ volatile("" ::: "memory");
}
__attribute__((noinline)) static void middle(void) {
    into_outer = (uintptr_t)__builtin_return_address(0);
    inner();
    __asm__ volatile("" ::: "memory");
}
__attribute__((noinline)) static void outer(void) {
    into_test = (uintptr_t)__builtin_return_address(0);
    middle();
    __asm__ volatile("" ::: "memory");
}

static void delivered(const char *how, int looping) {
    char what[96];
    handled = 0;
    spin = looping;
    n_context = n_handler = 0;
    if (looping) alarm(1);
    outer();
    snprintf(what, sizeof what, "%s: a walk from the handler's context reaches the three callers", how);
    check(what, handled && reaches(of_context, n_context));
    snprintf(what, sizeof what, "%s: a walk from the handler reaches them", how);
    check(what, handled && reaches(of_handler, n_handler));
    check("and ends", n_context < MAX && n_handler < MAX);
}

static void *in_a_thread(void *arg) {
    uintptr_t walk[MAX];
    int n = __os_test_walk(0, (uintptr_t)__builtin_frame_address(0), walk, MAX);
    *(int *)arg = n;
    return NULL;
}

/* Chains that lead nowhere, or round: each walk stops, and none faults. */
static void broken(void) {
    uintptr_t walk[MAX];
    static uintptr_t record[4] __attribute__((aligned(16)));
    uintptr_t fp = (uintptr_t)&record[2];
    check("no record at zero", __os_test_walk(0, 0, walk, MAX) == 0);
    check("nor at an address not 16-aligned", __os_test_walk(0, fp + 8, walk, MAX) == 0);
    check("nor at one nothing is mapped at", __os_test_walk(0, 0x2000000000ul, walk, MAX) == 0);
    check("nor at one that is no user address", __os_test_walk(0, 0xffffffff80200000ul, walk, MAX) == 0);
    record[0] = 0x2000000000ul;
    record[1] = 111;
    check("a record that leads to nothing mapped is one frame", __os_test_walk(0, fp, walk, MAX) == 1 && walk[0] == 111);
    record[0] = fp;
    check("one that leads to itself is walked a bounded way", __os_test_walk(0, fp, walk, MAX) == MAX);
    record[1] = 0;
    check("a return address of zero ends a walk", __os_test_walk(0, fp, walk, MAX) == 0);
}

int trace_test(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = handler;
    sa.sa_flags = SA_SIGINFO;
    sigaction(SIGUSR1, &sa, NULL);
    sigaction(SIGALRM, &sa, NULL);
    delivered("raised", 0);
    delivered("interrupting a loop", 1);
    int n = 0;
    pthread_t t;
    pthread_create(&t, NULL, in_a_thread, &n);
    pthread_join(t, NULL);
    check("a thread's walk ends at its start", n >= 1 && n <= 4);
    uintptr_t walk[MAX];
    n = __os_test_walk(0, (uintptr_t)__builtin_frame_address(0), walk, MAX);
    check("and the first thread's at the program's", n >= 2 && n <= 8);
    broken();
    printf("trace: %d failures\n", failures);
    return failures != 0;
}
