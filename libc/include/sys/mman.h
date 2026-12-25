#ifndef _OS_SYS_MMAN_H
#define _OS_SYS_MMAN_H
#include <sys/types.h>
#define PROT_NONE 0
#define PROT_READ 1
#define PROT_WRITE 2
#define PROT_EXEC 4
#define MAP_SHARED 1
#define MAP_PRIVATE 2
#define MAP_FIXED 0x10
#define MAP_ANONYMOUS 0x20
#define MAP_ANON MAP_ANONYMOUS
#define MS_ASYNC 1
#define MS_INVALIDATE 2
#define MS_SYNC 4
#define MAP_FAILED ((void *)-1)
void *mmap(void *addr, size_t len, int prot, int flags, int fd, off_t off);
int munmap(void *addr, size_t len);
int mprotect(void *addr, size_t len, int prot);
int msync(void *addr, size_t len, int flags);
/* POSIX shared memory: a file /tmp/shm.NAME; map the descriptor MAP_SHARED to share it between processes. */
int shm_open(const char *name, int oflag, mode_t mode);
int shm_unlink(const char *name);
/* memfd_create (DSC5): an anonymous file of memory, a descriptor to read, write, `lseek`, `ftruncate`, map (`MAP_SHARED` or `MAP_PRIVATE`) and pass to a program that is started (it is
 * in the descriptor bundle, with its size and its seals: they are the memory's own, whoever holds it). `name` is up to 249 bytes and is not kept. Seals: `fcntl(F_ADD_SEALS)` and
 * `F_GET_SEALS` (<fcntl.h>); without `MFD_ALLOW_SEALING` the memfd starts with `F_SEAL_SEAL`. It is charged to the caller's job as memory is.
 * What differs from Linux:
 *  - **`ftruncate` that shrinks a memfd is `EBUSY` while the kernel refuses it** (OD454): a process of another job maps a part of the memory that would go, or a private copy of it exists.
 *    Linux cuts a memfd that is not sealed whatever maps it; here a memfd is plain memory, and plain memory is not pulled out from under a program that was handed it. A growth, and a
 *    shrink nobody else maps, work as Linux's. The seals refuse with `EPERM`.
 *  - `MFD_HUGETLB` and `MFD_NOEXEC_SEAL` are `EINVAL` (`MFD_EXEC` is accepted and changes nothing); `F_SEAL_FUTURE_WRITE` and `F_SEAL_EXEC` are `EINVAL`. A memfd cannot be mapped `PROT_EXEC`.
 *  - A mapping reaches the pages the memfd's size covers when it is made; a memfd that grows later does not grow into it. A private mapping cannot be raised to write access by `mprotect`.
 *  - `F_SEAL_WRITE` is `EBUSY` while this memfd has a writable shared mapping, as Linux's; a writable shared mapping of a memfd sealed against writes is `EPERM`.
 *  - A memfd cannot be added to an epoll set (`EPERM`, as Linux's; `poll` reports it ready, as Linux's does), and `flock` and record locks grant and hold nothing.
 *  - With only `F_SEAL_WRITE`, `ftruncate` to a larger size is `EPERM` (Linux allows it): the kernel counts the content size's growth as a write. A refused `ftruncate` changes nothing.
 *  - A shrink that keeps the number of pages (3 pages down to 2.5) is never `EBUSY`, whatever maps the tail: only the pages are guarded. A growth of `ftruncate` that the job cannot pay for is `ENOMEM`. */
#define MFD_CLOEXEC 0x0001U
#define MFD_ALLOW_SEALING 0x0002U
#define MFD_HUGETLB 0x0004U
#define MFD_NOEXEC_SEAL 0x0008U
#define MFD_EXEC 0x0010U
int memfd_create(const char *name, unsigned int flags);
#endif
