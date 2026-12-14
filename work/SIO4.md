---
id: SIO4
kind: slice
title: "server-io 4: file data through the file's pager VMO: read is vmo_read, a write inside the size is vmo_write; size, append and truncate through fsd"
area: fs
horizon: long
complexity: H
change_risk: H
epic: server-io
blocked_by: [SIO3]
refs: [SIO0, OD280, FS-SPEC, S4-SPEC, OD212, PG2, docs/prompts/sync-scale.md]
---

**What.** OD280 D8, Fuchsia's streams over this system's pagers. fsd's cache is one pager VMO per file, and `GetVmo` exists
(FS-SPEC's amendments; mmap uses it).
- **open.** libc's open-file object for a file holds a VMO handle from fsd (`GetVmo`). The rights follow the open mode: read-only
  for `O_RDONLY`, read and write for `O_RDWR` and `O_WRONLY`. A handle without WRITE is never upgraded.
- **read.** `read` and `pread` are `vmo_read` at the position, clipped to the file's size. The size is read from fsd at open and
  kept current as described next.
- **write.** `write` and `pwrite` inside the current size are `vmo_write`. A write that extends the file, `O_APPEND`,
  `ftruncate` and `fallocate` go to fsd, which resizes the VMO (pager VMOs may be RESIZABLE, OD248) and answers the new size.
- **Appends.** `O_APPEND` writes are serialised by fsd (POSIX atomicity across processes).
- **Size across processes.** A process sees another's size change: the size is published in a word of the file's shared state
  that fsd maps read-only to openers, or asked for at each read past the cached size. The engineer picks and records it in an OD
  entry; the second is simpler.
- **mtime and ctime.** Set by fsd when the pager is told the file's first page went dirty (the dirty notice), and at `close` and
  `fsync` of a description that wrote (one message).
- **Integrity.** Data integrity on read from disk is unchanged: it happens at page-in (FS-SPEC).
- **Errors.** EIO from a pager failure surfaces as the call's error.

**Acceptance, written first.**
- `ctest files` (new): two processes open one file. A `pwrite` by one is seen by the other's `read` at once. An append from each
  interleaves whole writes. `ftruncate` shrinks, and a read past it returns 0. `stat` after a write shows a newer mtime. The
  transcript is the host's.
- Suite `a_read_only_open_cannot_write`: the VMO handle of an `O_RDONLY` open has no WRITE right, checked with
  `object_get_info`, and `vmo_write` on it is ACCESS_DENIED. This is the authority check.
- A system-call count per 4 KiB `read` of a cached file: one, where today it is a round trip to fsd.
- The SQLite port's tests with the host's answers, the mmap disk tests and the crash harness stay green.

**Review.** **Fable** (authority: rights on file VMOs), in this PR. **PR.** One PR into `epic/server-io`.

**Spec note (2026-12-14, for the owner; the spec is not changed).** S4-SPEC section 7 lists the file protocol's operations. SIO4 adds two it does
not name, `DATA_VMO` (29) and `APPEND` (30) (OD383; `proto::file::op`, REQUEST-IDS.md). An amendment there needs the owner's permission.
