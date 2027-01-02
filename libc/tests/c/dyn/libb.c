/* `libdynb.so` (DL1): see `dyn.h`. Its constructor runs after `libdyna.so`'s, which it needs. */
#include <stdio.h>
#include <string.h>

#include "dyn.h"

size_t (*b_len)(const char *) = strlen;

int b_sum(void) {
    int bumped = a_bump();
    return a_data + bumped;
}

int *b_tls_address(void) { return &a_tls; }

__attribute__((constructor)) static void b_init(void) {
    printf("libb init\n");
    fflush(stdout);
    a_note('b');
}
__attribute__((destructor)) static void b_fini(void) {
    printf("libb fini\n");
    fflush(stdout);
}
