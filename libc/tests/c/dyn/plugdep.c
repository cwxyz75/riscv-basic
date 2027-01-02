/* `libplugdep.so` (DL7): what `libplug.so` needs. Its `who` is behind `libplug.so`'s own and `libglob.so`'s. */
#include <stdio.h>

#include "plug.h"

int who(void) { return 3; }
int dep_only(void) { return 30; }

__attribute__((constructor)) static void dep_init(void) { printf("plugdep init\n"); }
__attribute__((destructor)) static void dep_fini(void) { printf("plugdep fini\n"); }
