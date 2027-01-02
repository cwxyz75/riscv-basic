/* `libdyna.so` (DL1): see `dyn.h`. */
#include <stdio.h>
#include <string.h>
#include <stdlib.h>

#include "dyn.h"

int a_data = 7;
int *a_self = &a_data;
_Thread_local int a_tls = 40;
static _Thread_local char a_zeros[128]; /* .tbss */
/* (a relocated word of this library's RELRO: `dyntest relro`) */
int *const a_ro[] = {&a_data};
static char order[8];
static int marks;

void a_note(char c) {
    if (marks < (int)sizeof order - 1) order[marks++] = c;
}

const char *a_order(void) { return order; }

static volatile int a_calls;
void a_call(void (*f)(void)) {
    f();
    a_calls++; /* (so that the call above is not the last thing done: its frame is in a backtrace) */
}

int a_bump(void) {
    a_zeros[a_tls % (int)sizeof a_zeros] += 1;
    return ++a_tls;
}

/* (each constructor prints, so the compiler cannot run it at build time and leave no `DT_INIT_ARRAY`) */
__attribute__((constructor)) static void a_init(int argc, char **argv) {
    printf("liba init\n");
    fflush(stdout);
    a_note('a');
    /* (`dyntest early`: an `exit` from a constructor) */
    if (argc > 1 && strcmp(argv[1], "early") == 0) exit(3);
}
__attribute__((destructor)) static void a_fini(void) {
    printf("liba fini\n");
    fflush(stdout);
}
