/* `dynmissing` (DL1): it needs `libgone.so`, which no loader service has. Nothing of it may run. */
#include <stdio.h>

void gone(void);

__attribute__((constructor)) static void never(void) { printf("constructor ran\n"); }

int main(void) {
    printf("main ran\n");
    gone();
    return 0;
}
