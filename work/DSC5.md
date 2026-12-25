---
id: DSC5
kind: slice
title: "pidfd_open, waitid(P_PIDFD) and memfd_create with F_ADD_SEALS, as two new descriptor kinds"
area: libc
horizon: long
complexity: M
change_risk: L
epic: descriptors
blocked_by: [DSC2, DSC4]
refs: [DSC0, OD377, OD400, OD454]
---

## The change

1. **pidfd** (`libc/src/fdkinds.rs`): holds a duplicate of a child's process handle from `CHILDREN`, by PID. `poll` and epoll map TERMINATED to `POLLIN` through `sockshim`'s table. `pidfd_open` of a process that is not a child is ESRCH until the process server can give a handle (SGN7 extends it).
   `pidfd_send_signal` goes through `kill`. `waitid(P_PIDFD)` finds the child by the handle's koid in `CHILDREN`: add a map by koid, do not walk.
   `waitid` itself with P_PID and P_ALL, `WNOWAIT` included. P_PGID is EINVAL until there are groups: SGN7 adds it.
2. **memfd**: a resizable VMO and a stream (STR1). `ftruncate` sets the size and the content size, `mmap(MAP_SHARED)` maps it, `F_ADD_SEALS` and `F_GET_SEALS` use DSC4; without `MFD_ALLOW_SEALING` the VMO starts with `SEAL`. The VMO is charged to the maker.
   **A shrink is refused with EBUSY while the kernel refuses it** (OD454): a process of another job maps the part that would go (V4), or a private child exists (OD243). A memfd is plain memory, and plain memory is not pulled out from under a program that was handed it (OD449).
   Linux allows it unless the memfd is sealed: record the difference in the header's comment. Growing it, and shrinking what nobody else maps, work as on Linux.
3. Bundle records for both (DSC2): pidfd is its handle; memfd is the VMO and the stream.
4. Headers, `sys/pidfd.h`, `sys/memfd`'s constants, and `SYS_pidfd_open` in `syscall()` for programs that call it that way.

## Acceptance

- **C, against a Linux transcript** kept in the tree (macOS has neither call): `libc/tests/c/pidfd.c`, `memfd.c`. Record how the transcript was made.
- LTP's `pidfd_open`, `memfd_create` and `fcntl` seal cases from the fetched tarball, where they build; list the ones that do not, with the reason.
- **Suite:** `a_memfd_mapped_by_another_job_is_not_shrunk` (EBUSY, and every byte still there), `an_epoll_set_hears_a_child_end_through_its_pidfd`, `a_sealed_memfd_passed_to_a_child_cannot_be_changed_by_the_parent`. Default review.
