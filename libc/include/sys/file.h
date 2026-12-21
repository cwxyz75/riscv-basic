#ifndef _OS_SYS_FILE_H
#define _OS_SYS_FILE_H
#include <fcntl.h>
#define LOCK_SH 1
#define LOCK_EX 2
#define LOCK_NB 4
#define LOCK_UN 8
/* Whole-file locks held by the open file description (a dup, a fork child and a started program share it); EWOULDBLOCK with LOCK_NB, EINTR from a signal. */
int flock(int fd, int operation);
#endif
