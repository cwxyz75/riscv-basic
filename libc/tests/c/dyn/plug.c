/* `libplug.so` (DL7): a module `dltest` loads at run time: a function, a global (also through a relocated word of its RELRO), a thread-local. */
#include <stdio.h>

#include "plug.h"

int plug_value = 5;
int *const plug_ro[] = {&plug_value};
_Thread_local int plug_tls = 100;
static _Thread_local char plug_zeros[64];

int plug_add(int n) { return n + *plug_ro[0] + dep_only(); }

int plug_bump(void) {
    plug_zeros[plug_tls % 64] += 1;
    return ++plug_tls;
}

__attribute__((constructor)) static void plug_init(void) { printf("plug init\n"); }
__attribute__((destructor)) static void plug_fini(void) { printf("plug fini\n"); }
