#ifndef _OS_PTHREAD_H
#define _OS_PTHREAD_H
#include <stddef.h>
#include <time.h>
#include <sched.h>
typedef unsigned long pthread_t;
typedef struct { unsigned long stacksize; int detached; int inheritsched, schedpolicy, schedpriority; void *stackaddr; } pthread_attr_t;
/* `state`: a plain mutex's 0/1/2 word is its low 32 bits; a priority-inheritance mutex's is the 64-bit PI lock word (owner tid in bits 0-61, owner-died bit 62, waiters bit 63) */
typedef struct { unsigned long state; unsigned kind, count; unsigned long owner; } pthread_mutex_t;
typedef struct { unsigned kind; } pthread_mutexattr_t;
/* seq, state (bit 0 process-shared, bit 1 a broadcast may requeue onto the mutex, bit 2 a destroy waits, bit 3 timed waits are on CLOCK_MONOTONIC, the waiters counted from
 * bit 8), the mutex's lock word */
typedef struct { unsigned seq, state; unsigned long mutex; } pthread_cond_t;
typedef int pthread_condattr_t;
typedef struct { unsigned in_use, lock, arrived, count, gen, flags; unsigned long reserved; } pthread_barrier_t;
typedef struct { unsigned pshared; } pthread_barrierattr_t;
/* the state (low 32 bits: bit 31 a writer holds, bit 30 a writer waits, the rest readers) and the sleepers counted (readers from bit 32, writers from
 * bit 48) in one word, flags (bit 0 process-shared, bits 1-2 the kind), the thread id of the writer */
typedef struct { unsigned long word; unsigned flags, writer; } pthread_rwlock_t;
typedef struct { unsigned pshared; } pthread_rwlockattr_t;
typedef unsigned pthread_once_t;
typedef unsigned pthread_key_t;
#define PTHREAD_MUTEX_INITIALIZER {0, 0, 0, 0}
#define PTHREAD_COND_INITIALIZER {0, 0, 0}
#define PTHREAD_RWLOCK_INITIALIZER {0, 0, 0}
#define PTHREAD_ONCE_INIT 0
#define PTHREAD_MUTEX_NORMAL 0
#define PTHREAD_MUTEX_RECURSIVE 1
#define PTHREAD_MUTEX_ERRORCHECK 2
#define PTHREAD_MUTEX_DEFAULT 0
/* Process-shared objects (OF5): `pthread_mutexattr_setpshared` and the like put the object's futex on the VMO and offset of its word, so that processes that map the
 * memory (MAP_SHARED, a file's mapping, what a fork child inherits) lock, wait and wake on one object. PTHREAD_PROCESS_PRIVATE is the default and the process's own futex. */
#define PTHREAD_PROCESS_PRIVATE 0
#define PTHREAD_PROCESS_SHARED 1
/* A robust mutex (OF5) is a priority-inheritance futex: the thread that locks one whose owner died holding it gets EOWNERDEAD, holds it, and either calls
 * pthread_mutex_consistent after repairing what it protects or unlocks it, which makes it unusable (ENOTRECOVERABLE). */
#define PTHREAD_MUTEX_STALLED 0
#define PTHREAD_MUTEX_ROBUST 1
/* PTHREAD_PRIO_INHERIT is supported; PTHREAD_PRIO_PROTECT (a ceiling) is ENOTSUP from pthread_mutexattr_setprotocol. */
#define PTHREAD_PRIO_NONE 0
#define PTHREAD_PRIO_INHERIT 1
#define PTHREAD_PRIO_PROTECT 2
#define PTHREAD_BARRIER_SERIAL_THREAD (-1)
#define PTHREAD_CREATE_JOINABLE 0
#define PTHREAD_CREATE_DETACHED 1
#define PTHREAD_INHERIT_SCHED 0
#define PTHREAD_EXPLICIT_SCHED 1
/* Every thread competes with every other: PTHREAD_SCOPE_PROCESS is ENOTSUP. */
#define PTHREAD_SCOPE_SYSTEM 0
#define PTHREAD_SCOPE_PROCESS 1
int pthread_create(pthread_t *t, const pthread_attr_t *attr, void *(*start)(void *), void *arg);
int pthread_join(pthread_t t, void **retval);
int pthread_detach(pthread_t t);
void pthread_exit(void *retval) __attribute__((noreturn));
pthread_t pthread_self(void);
int pthread_equal(pthread_t a, pthread_t b);
/* Display names (OF6): a label for a dump or a debugger, at most 32 bytes. Never compare, look up or rely on one (INVARIANTS NM1). ERANGE: name too long / buffer too small; ESRCH: no handle to that thread. */
int pthread_setname_np(pthread_t thread, const char *name);
int pthread_getname_np(pthread_t thread, char *buf, size_t len);
int pthread_attr_init(pthread_attr_t *a);
int pthread_attr_destroy(pthread_attr_t *a);
int pthread_attr_setstacksize(pthread_attr_t *a, size_t size);
int pthread_attr_setstack(pthread_attr_t *a, void *addr, size_t size);
int pthread_attr_getstack(const pthread_attr_t *a, void **addr, size_t *size);
int pthread_attr_setdetachstate(pthread_attr_t *a, int state);
int pthread_attr_setinheritsched(pthread_attr_t *a, int inherit);
int pthread_attr_getinheritsched(const pthread_attr_t *a, int *inherit);
int pthread_attr_setschedpolicy(pthread_attr_t *a, int policy);
int pthread_attr_getschedpolicy(const pthread_attr_t *a, int *policy);
int pthread_attr_setschedparam(pthread_attr_t *a, const struct sched_param *param);
int pthread_attr_getschedparam(const pthread_attr_t *a, struct sched_param *param);
int pthread_attr_setscope(pthread_attr_t *a, int scope);
int pthread_attr_getscope(const pthread_attr_t *a, int *scope);
/* The thread's scheduling (sched.h's policies). What is read is what was set, not a priority lent to it while it holds a lock. */
int pthread_setschedparam(pthread_t thread, int policy, const struct sched_param *param);
int pthread_getschedparam(pthread_t thread, int *policy, struct sched_param *param);
int pthread_setschedprio(pthread_t thread, int priority);
int pthread_mutexattr_init(pthread_mutexattr_t *a);
int pthread_mutexattr_destroy(pthread_mutexattr_t *a);
int pthread_mutexattr_settype(pthread_mutexattr_t *a, int kind);
int pthread_mutexattr_gettype(const pthread_mutexattr_t *a, int *kind);
int pthread_mutexattr_setpshared(pthread_mutexattr_t *a, int pshared);
int pthread_mutexattr_getpshared(const pthread_mutexattr_t *a, int *pshared);
int pthread_mutexattr_setrobust(pthread_mutexattr_t *a, int robust);
int pthread_mutexattr_getrobust(const pthread_mutexattr_t *a, int *robust);
int pthread_mutexattr_setprotocol(pthread_mutexattr_t *a, int protocol);
int pthread_mutexattr_getprotocol(const pthread_mutexattr_t *a, int *protocol);
int pthread_mutex_init(pthread_mutex_t *m, const pthread_mutexattr_t *a);
int pthread_mutex_destroy(pthread_mutex_t *m);
int pthread_mutex_lock(pthread_mutex_t *m);
int pthread_mutex_trylock(pthread_mutex_t *m);
int pthread_mutex_unlock(pthread_mutex_t *m);
int pthread_mutex_timedlock(pthread_mutex_t *m, const struct timespec *abs);
int pthread_mutex_consistent(pthread_mutex_t *m);
int pthread_condattr_init(pthread_condattr_t *a);
int pthread_condattr_destroy(pthread_condattr_t *a);
int pthread_condattr_setpshared(pthread_condattr_t *a, int pshared);
int pthread_condattr_getpshared(const pthread_condattr_t *a, int *pshared);
int pthread_condattr_setclock(pthread_condattr_t *a, clockid_t clock);
int pthread_condattr_getclock(const pthread_condattr_t *a, clockid_t *clock);
int pthread_cond_init(pthread_cond_t *c, const pthread_condattr_t *a);
int pthread_cond_destroy(pthread_cond_t *c);
int pthread_cond_wait(pthread_cond_t *c, pthread_mutex_t *m);
int pthread_cond_timedwait(pthread_cond_t *c, pthread_mutex_t *m, const struct timespec *abs);
int pthread_cond_signal(pthread_cond_t *c);
int pthread_cond_broadcast(pthread_cond_t *c);
/* A broadcast wakes one waiter and requeues the others onto the mutex (private and shared, a plain mutex of the same sharing; else it wakes them all). */
int pthread_barrierattr_init(pthread_barrierattr_t *a);
int pthread_barrierattr_destroy(pthread_barrierattr_t *a);
int pthread_barrierattr_setpshared(pthread_barrierattr_t *a, int pshared);
int pthread_barrierattr_getpshared(const pthread_barrierattr_t *a, int *pshared);
int pthread_barrier_init(pthread_barrier_t *b, const pthread_barrierattr_t *a, unsigned count);
int pthread_barrier_wait(pthread_barrier_t *b);
int pthread_barrier_destroy(pthread_barrier_t *b);
int pthread_rwlockattr_init(pthread_rwlockattr_t *a);
int pthread_rwlockattr_destroy(pthread_rwlockattr_t *a);
int pthread_rwlockattr_setpshared(pthread_rwlockattr_t *a, int pshared);
int pthread_rwlockattr_getpshared(const pthread_rwlockattr_t *a, int *pshared);
/* Who has the lock next (LSC3, OD375). The default here prefers writers: a reader waits while a writer waits, so a thread must not take a read
 * lock it already holds while another may be waiting to write. PREFER_READER_NP keeps glibc's default: readers get in while no writer holds it.
 * The two writer kinds are the same. */
#define PTHREAD_RWLOCK_PREFER_READER_NP 0
#define PTHREAD_RWLOCK_PREFER_WRITER_NP 1
#define PTHREAD_RWLOCK_PREFER_WRITER_NONRECURSIVE_NP 2
#define PTHREAD_RWLOCK_DEFAULT_NP PTHREAD_RWLOCK_PREFER_WRITER_NONRECURSIVE_NP
int pthread_rwlockattr_setkind_np(pthread_rwlockattr_t *a, int kind);
int pthread_rwlockattr_getkind_np(const pthread_rwlockattr_t *a, int *kind);
int pthread_rwlock_init(pthread_rwlock_t *l, const pthread_rwlockattr_t *a);
int pthread_rwlock_destroy(pthread_rwlock_t *l);
int pthread_rwlock_rdlock(pthread_rwlock_t *l);
int pthread_rwlock_tryrdlock(pthread_rwlock_t *l);
int pthread_rwlock_timedrdlock(pthread_rwlock_t *l, const struct timespec *abs);
int pthread_rwlock_wrlock(pthread_rwlock_t *l);
int pthread_rwlock_trywrlock(pthread_rwlock_t *l);
int pthread_rwlock_timedwrlock(pthread_rwlock_t *l, const struct timespec *abs);
int pthread_rwlock_unlock(pthread_rwlock_t *l);
int pthread_once(pthread_once_t *once, void (*f)(void));
#define PTHREAD_CANCEL_ENABLE 0
#define PTHREAD_CANCEL_DISABLE 1
#define PTHREAD_CANCEL_DEFERRED 0
#define PTHREAD_CANCEL_ASYNCHRONOUS 1
int pthread_setcancelstate(int state, int *oldstate);
int pthread_setcanceltype(int type, int *oldtype);
#define PTHREAD_CANCELED ((void *)-1)
int pthread_cancel(pthread_t thread);
void pthread_testcancel(void);
/* The record a pushed handler lies in, on the thread's stack. */
struct __os_cleanup {
    struct __os_cleanup *__next;
    void (*__routine)(void *);
    void *__arg;
};
void __os_cleanup_push(struct __os_cleanup *record, void (*routine)(void *), void *arg);
void __os_cleanup_pop(struct __os_cleanup *record, int execute);
#define pthread_cleanup_push(routine, arg)                                      \
    do {                                                                        \
        struct __os_cleanup __cleanup;                                          \
        __os_cleanup_push(&__cleanup, (routine), (arg))
#define pthread_cleanup_pop(execute)                                            \
        __os_cleanup_pop(&__cleanup, (execute));                                \
    } while (0)
int pthread_atfork(void (*prepare)(void), void (*parent)(void), void (*child)(void));
int pthread_key_create(pthread_key_t *key, void (*destructor)(void *));
int pthread_key_delete(pthread_key_t key);
int pthread_setspecific(pthread_key_t key, const void *value);
void *pthread_getspecific(pthread_key_t key);
#endif
