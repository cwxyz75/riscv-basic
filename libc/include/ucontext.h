#ifndef _OS_UCONTEXT_H
#define _OS_UCONTEXT_H
#include <signal.h>
/* The context a signal handler of three arguments is given (SGN3): Linux riscv64's layout, so that ported software finds its registers where it
 * expects them. `__gregs[0]` is the pc and `__gregs[n]` is xn. A vector record follows the context (Linux's `__riscv_extra_ext_header`).
 * For a signal that reaches the program's own code, or a fault, what a handler changes here is what its thread goes on with. For one delivered
 * while its thread is inside the library (`raise`, a blocking call, one that arrives as another is being delivered), the registers are those
 * of a point inside the library: `uc_sigmask`, `uc_stack` and `fcsr` are
 * applied, other registers only with a changed pc (a jump out of the handler; code that comes back to the old pc ends the process). */
#define REG_PC 0
#define REG_RA 1
#define REG_SP 2
#define REG_A0 10
union __riscv_mc_fp_state {
    struct {
        unsigned long long __f[32];
        unsigned int __fcsr;
    } __d;
    char __pad[528];
} __attribute__((aligned(16)));
typedef struct sigcontext {
    unsigned long __gregs[32];
    union __riscv_mc_fp_state __fpregs;
} mcontext_t;
typedef struct ucontext_t {
    unsigned long uc_flags;
    struct ucontext_t *uc_link;
    stack_t uc_stack;
    sigset_t uc_sigmask;
    unsigned long __unused[15];
    mcontext_t uc_mcontext;
} ucontext_t;
_Static_assert(__builtin_offsetof(ucontext_t, uc_mcontext) == 176 && sizeof(ucontext_t) == 960, "Linux's ucontext");
#endif
