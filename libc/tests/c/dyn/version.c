/* `dynversion` (DL1): it wants `a_extra@VERS_2` of `libdyna.so`, which the shipped one lacks. Nothing of it may run. */
#include <stdio.h>

int a_bump(void);
void a_extra(void);

__attribute__((constructor)) static void never(void) { printf("constructor ran\n"); }

int main(void) {
    a_extra();
    return a_bump();
}
