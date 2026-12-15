#ifndef _OS_SYS_EVENTFD_H
#define _OS_SYS_EVENTFD_H
/* Linux's eventfd (EPL2, OD280), with its numbers. The counter is shared by every descriptor of it in this process and in its fork
 * children. A program started with `posix_spawn` or `exec` does not get one. */
#include <stdint.h>

#define EFD_SEMAPHORE 1
#define EFD_NONBLOCK 04000
#define EFD_CLOEXEC 02000000

typedef uint64_t eventfd_t;

int eventfd(unsigned int initval, int flags);
int eventfd_read(int fd, eventfd_t *value);
int eventfd_write(int fd, eventfd_t value);
#endif
