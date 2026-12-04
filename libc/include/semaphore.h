#ifndef _OS_SEMAPHORE_H
#define _OS_SEMAPHORE_H
/* Semaphores on the kernel's futexes (OF5), in the C library (libc/src/psync.rs). `sem_init` with a non-zero `pshared` makes a semaphore that processes sharing the memory
 * (a MAP_SHARED mapping, a file's mapping, what a fork child inherits) wait and post on together. Named semaphores (`sem_open`) are a page of a file under /tmp
 * (`/tmp/sem.NAME`) mapped shared: the same name gives the same semaphore in every process, and the same address in one process until `sem_unlink`.
 * `sem_open(name, oflag)` takes `mode` and `value` after `oflag` only with O_CREAT. */
#include <errno.h>
#include <time.h>
/* the value (low 32 bits) and the waiters counted (high 32 bits) in one word, flags (1: process-shared), a mark for a named one */
typedef struct { unsigned long word; unsigned flags, magic; unsigned long reserved[2]; } sem_t;
#define SEM_FAILED ((sem_t *)0)
#define SEM_VALUE_MAX 2147483647
int sem_init(sem_t *s, int pshared, unsigned value);
int sem_destroy(sem_t *s);
int sem_post(sem_t *s);
int sem_wait(sem_t *s);
int sem_trywait(sem_t *s);
int sem_timedwait(sem_t *s, const struct timespec *abs);
int sem_getvalue(sem_t *s, int *out);
sem_t *sem_open(const char *name, int oflag, ...);
int sem_close(sem_t *s);
int sem_unlink(const char *name);
#endif
