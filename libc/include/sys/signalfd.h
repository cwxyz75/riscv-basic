#ifndef _OS_SYS_SIGNALFD_H
#define _OS_SYS_SIGNALFD_H
/* Linux's signalfd (EPL2, OD280), with its numbers and layout. A signal is read here only while it is pending, so block it first.
 * Of `struct signalfd_siginfo` the library knows the number, the sender (0 when the system sent it or passed it on), its user, a timer's value and overrun,
 * for SIGCHLD, the child, its status and why; the rest reads as zero. A program started with `posix_spawn` or `exec` does not get
 * one. */
#include <signal.h>
#include <stdint.h>

#define SFD_NONBLOCK 04000
#define SFD_CLOEXEC 02000000

struct signalfd_siginfo {
    uint32_t ssi_signo;
    int32_t ssi_errno;
    int32_t ssi_code;
    uint32_t ssi_pid;
    uint32_t ssi_uid;
    int32_t ssi_fd;
    uint32_t ssi_tid;
    uint32_t ssi_band;
    uint32_t ssi_overrun;
    uint32_t ssi_trapno;
    int32_t ssi_status;
    int32_t ssi_int;
    uint64_t ssi_ptr;
    uint64_t ssi_utime;
    uint64_t ssi_stime;
    uint64_t ssi_addr;
    uint16_t ssi_addr_lsb;
    uint8_t __pad[46];
};

int signalfd(int fd, const sigset_t *mask, int flags);
#endif
