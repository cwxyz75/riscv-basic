/* `libbigtls.so` (DL7): more thread-local storage than a small job can pay for. */
#include <stdio.h>

_Thread_local char big[32 << 20];
char *big_at(void) { return big; }

__attribute__((constructor)) static void big_init(void) { printf("bigtls init\n"); }
