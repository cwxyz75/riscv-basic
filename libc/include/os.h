/* Written by scripts/check_os.py --write from the library's definitions: do not edit. The calls libos.so has and POSIX does not
   (docs/reference/LIBOS-ABI.md). A call answers 0 or a negative kernel status. */
#ifndef _OS_H
#define _OS_H

#include <stddef.h>

_Noreturn void __libos_start_main(int (*main)(int, char **, char **));
int os_debug_print(const char *text, size_t len);
_Noreturn void os_panic(const char *text, size_t len);

#endif
