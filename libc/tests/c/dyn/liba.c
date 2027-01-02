/* `libdyna.so` (DL1): see `dyn.h`. */
#include <stdio.h>

#include "dyn.h"

int a_data = 7;
int *a_self = &a_data;
_Thread_local int a_tls = 40;
static _Thread_local char a_zeros[128]; /* .tbss */
static char order[8];
static int marks;

void a_note(char c) {
    if (marks < (int)sizeof order - 1) order[marks++] = c;
}

const char *a_order(void) { return order; }

int a_bump(void) {
    a_zeros[a_tls % (int)sizeof a_zeros] += 1;
    return ++a_tls;
}

/* (each constructor prints, so the compiler cannot run it at build time and leave no `DT_INIT_ARRAY`) */
__attribute__((constructor)) static void a_init(void) {
    printf("liba init\n");
    fflush(stdout);
    a_note('a');
}
__attribute__((destructor)) static void a_fini(void) {
    printf("liba fini\n");
    fflush(stdout);
}
