---
id: Q-PIPEWRITE
kind: decision
title: "A pipe write of at most PIPE_BUF is not atomic: the kernel's socket_write takes short writes"
area: libc
horizon: long
refs: [EPL1, OD388, docs/reference/SYSCALLS.md]
---
Raised by the review of the EPL1 follow-up. POSIX writes at most `PIPE_BUF` bytes to a pipe all at once: a nonblocking writer with less
room gets `EAGAIN` and writes nothing, and two writers' records never interleave. A pipe here is a kernel socket, `socket_write` writes
what fits, its WRITABLE means room for one byte, and no call says how much room there is, so the library cannot give either guarantee
(blocking writes have had the same gap since pipes were made). An event loop that writes fixed records to a self-pipe is safe while the
buffer (the socket's) is not full.

Choose:
- (a) keep it, a recorded difference from Linux;
- (b) an all-or-nothing form of `socket_write` (a kernel ABI addition), used by the library for pipe writes up to `PIPE_BUF`.
