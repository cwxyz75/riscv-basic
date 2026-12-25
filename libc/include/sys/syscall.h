#ifndef _OS_SYS_SYSCALL_H
#define _OS_SYS_SYSCALL_H
/* Linux's riscv64 numbers of the calls `syscall()` (<unistd.h>) answers: nothing else is, it is ENOSYS. */
#define SYS_waitid 95
#define SYS_memfd_create 279
#define SYS_pidfd_send_signal 424
#define SYS_pidfd_open 434
#endif
