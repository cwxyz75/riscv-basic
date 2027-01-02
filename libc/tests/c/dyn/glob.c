/* `libglob.so` (DL7): loaded `RTLD_GLOBAL`; it asks what comes after it, and its constructor loads a module itself. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdio.h>

int who(void) { return 1; }

/* -1: nothing follows */
int next_who(void) {
    int (*next)(void) = (int (*)(void))dlsym(RTLD_NEXT, "who");
    if (!next) {
        dlerror();
        return -1;
    }
    return next();
}

__attribute__((constructor)) static void glob_init(void) {
    void *h = dlopen("libplugdep.so", RTLD_NOW);
    int (*f)(void) = h ? (int (*)(void))dlsym(h, "dep_only") : 0;
    printf("glob init: %d\n", f ? f() : -1);
}
