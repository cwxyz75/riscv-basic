# The file protocol's statuses (OD206)

Every status of `proto::file::status`: its number (a negative `i32` in a reply's `status` field; zero is success, and the kernel's own
negative statuses of SYSCALLS.md are a separate range, -1 to -99), its name, what it says, the errno the C library gives for it
(`libc/src/fd.rs`, `errno_of`) and which servers return it. S4-SPEC section 7's list stops at -108; this document is the list, and
where the two differ this one is right (S4-SPEC, amendment of 2026-11-30). `make docs-check` holds it to the code
(`scripts/file_status.py`): every constant of `proto::file::status` is a row, a row's number is the constant's, a row for a constant
the crate does not have is an error, the errno of a row is the one `errno_of` gives (`EIO` for a status it has no arm for), and the
servers of a row are exactly the servers of `daemons/src/bin` that speak the file protocol and name the constant.

The "Returned by" column lists the servers of the file protocol; `consoled` and the shell's spawn channel also send some of these values on their own protocols and are deliberately not listed.

A status a library produces for itself (libc's `LOOP`, a path that climbs above its root) is not a status of the protocol and is not
listed. `rt::fs` passes a server's status through unchanged; the shell maps a few of them for its own messages.

| Number | Status | Meaning | Errno (libc) | Returned by |
|---|---|---|---|---|
| -100 | `NOT_FOUND` | The name or path does not exist. | `ENOENT` 2 | devd, fsd, memfsd, procd, registryd |
| -101 | `EXISTS` | The name already exists (an exclusive create, a link, a publish). | `EEXIST` 17 | fsd, memfsd, registryd |
| -102 | `NOT_EMPTY` | A directory to remove has entries. | `ENOTEMPTY` 39 | fsd, memfsd |
| -103 | `IS_DIRECTORY` | The operation needs a file and the name is a directory. | `EISDIR` 21 | devd, fsd, memfsd, procd |
| -104 | `NOT_DIRECTORY` | The operation needs a directory and the name is not one. | `ENOTDIR` 20 | devd, fsd, memfsd, procd |
| -105 | `NAME_TOO_LONG` | A component is longer than `MAX_COMPONENT`, or a path (or a pair of paths) does not fit a request (`MAX_IO`, 32 KiB; IOL1). | `ENAMETOOLONG` 36 | fsd, memfsd |
| -106 | `QUOTA` | An account's or a job's limit is reached (OD188). | `EDQUOT` 122 | devd, fsd, launcher, memfsd, procd, registryd |
| -107 | `BAD_ELF` | The file to start is not a loadable program (launcher). | `EIO` 5 | launcher |
| -108 | `BAD_REQUEST` | A malformed request, argument or path the server refuses. | `EINVAL` 22 | devd, fsd, launcher, memfsd, procd, registryd |
| -109 | `UNAVAILABLE` | The service behind a published name is gone, and the open did not ask to wait (`registry::OPEN_WAIT`, OD420): an open that waits is answered OK and held until the service publishes, so a client does not retry on this status. | `EIO` 5 | registryd |
| -110 | `NO_ATTR` | No attribute of that name (FS-SPEC 9.1). | `EIO` 5 | fsd, memfsd |
| -111 | `NO_INDEX` | No index of that name. | `EIO` 5 | fsd, memfsd |
| -112 | `BAD_VALUE` | An attribute value or query term that does not fit its type, or is too long. | `EIO` 5 | fsd, memfsd |
| -113 | `BAD_TARGET` | A symlink target that is malformed, absolute, or could climb above the connection root. | `EINVAL` 22 | fsd, memfsd |
| -114 | `IO_ERROR` | The storage under the server failed or a block did not verify; the server never retries it. | `EIO` 5 | devd, fsd |
| -115 | `SYMLINK` | A walk met a symlink: `a` is the components consumed, the payload the target; the client resolves and retries. | `ELOOP` 40 | fsd, memfsd |
| -116 | `BAD_NAME` | A name that is not UTF-8 or has a control character (FS-SPEC F6). | `EILSEQ` 84 | fsd, memfsd |
| -117 | `NO_SPACE` | The volume has no room left (memfsd's full store is `QUOTA`); `QUOTA` stays for an account's or a job's limit. | `ENOSPC` 28 | fsd |
| -118 | `ABI_MISMATCH` | The program to start was built for another ABI than the running kernel's (a different major, or a higher minor), or carries no ABI note (AC1b, P10). | `ENOEXEC` 8 | launcher |
| -119 | `ARG_TOO_BIG` | The arguments of a program to start are over `ARG_MAX` (2 MiB, counted as Linux's `execve` counts: `proto::startup::arg_size`), or a string is 131,072 bytes (`MAX_ARG_STRLEN`, with its NUL) or more (LLIM3, OD408). Answered by the shell's spawn service (not a file-protocol server: no server is listed). | `E2BIG` 7 | |
| -120 | `DEADLOCK` | A lock request that waits would close a circle of waiting owners within this server (STR13): only record locks (`fcntl`) are checked, and a circle that runs through two servers is not found. | `EDEADLK` 35 | fsd, memfsd |
| -121 | `LOCK_BUSY` | A lock request that does not wait (`LOCK`) meets a conflicting lock another owner holds (STR13); a request that may wait (`LOCK_WAIT`) is queued instead and answered with a ticket. | `EAGAIN` 11 | fsd, memfsd |
| -122 | `LOCK_LIMIT` | One lock owner (or file connection) holds, or waits for, as many lock ranges as it may (`lock::OWNER_LIMIT`, a queued request counting three; an `UNLOCK` that would cut a range in two past it too), so the server's memory for locks stays bounded by what its clients can pay for (STR13). | `ENOLCK` 37 | fsd, memfsd |
| -123 | `IS_SOCKET` | `OPEN` (or `CLONE`) of a socket node (SKT6, OD434, OD442 (8)): a socket is reached with `CONNSOCK`, not opened, so an open that names one is refused whatever its flags say (an `OPEN` whose `b` word is `OPEN_NODE` is the one exception: it opens the node itself, and the connection answers the attribute and stat operations only, for `chmod` and `chown`), `CREATE` and `CREATE`+`EXCLUSIVE` aside (the second finds the name taken: `EXISTS`). Linux answers an `open` of a socket `ENXIO`. | `ENXIO` 6 | fsd, memfsd |

## Notes

- **A socket node (SKT6, OD434).** A bound local socket is a node of the tree: its kind byte (in `STAT` and in each `READDIR` entry) is 4, which the C library shows as `S_IFSOCK` and `DT_SOCK`. `MKSOCK` (a directory connection with `CREATE`; one handle, the write end of the socket's channel) answers `EXISTS` for a taken name, `BAD_REQUEST` for a type, flag or mode no one defines, `QUOTA` when the account that makes the node has no room for it and its handle, and `NOT_SUPPORTED` from a server that cannot hold a channel (`fsd`: `EOPNOTSUPP`), `BAD_REQUEST` for a handle that is neither a channel nor a socket end, and the kernel's `ACCESS_DENIED` for one that lacks the rights a connect would hand out. `CONNSOCK` (a directory connection with `WRITE`; the path of the node) answers `NOT_FOUND`, `SYMLINK` for a link on the path (as `STAT`), `IS_DIRECTORY` for a directory and `BAD_REQUEST` for any other node that is not a socket; it never waits for the socket's owner. `UNLINK`, `RENAME` and the mode are those of any node, and a node that goes closes its handle.

- **A truncate is never refused for a mapping (STR24, ABI 36.0).** memfsd keeps a file in a VMO, and `SetSize` cuts it with the content size alone (`vmo_set_content_size`): a process that has the file mapped through a File (or a private copy of one) keeps its mapping, and a touch of a page past the new end is a PAGER exception (cause `INVALID_ARGS`), as for a file on a disk. Only a mapping of the VMO itself by a stranger holds a cut off, and nobody is handed one for a file. There is no `Busy` status of the file system, and the C library has no `EBUSY` for a truncate.

- **An open that cannot make its stream is a plain failure (STR17).** The reply of `OPEN` and `CLONE` of a regular file carries a File, and the client makes its stream from it in its own job (`rt::fs::stream_from_reply`); a refusal of that is the kernel's `Quota` (-15) or `NoMemory` (-5), the client closes the connection and the handle, and `rt` answers the open with that status. The C library says `ENOMEM` (`errno_of`: an open's status is a message's). The server has done its part when it answered: a file `O_CREAT` made or `O_TRUNC` cut stays made or cut, as when a client dies after the reply, and the connection's close lowers the count of its lender.
- **`MAKE_ROOM` (STR10, OD451) answers OK with the bytes allowed in `a` and the bytes written back in its payload (8 bytes, little endian), or one of this list's statuses** (`ACCESS_DENIED` without WRITE, `BAD_REQUEST` for a `why` that is neither BUDGET (1) nor QUOTA (2), and the disk's own error, `NO_SPACE` or `IO_ERROR`, when write-back failed); it adds no status. A server with nothing to write back (memfsd) answers all allowed, nothing written.
- **A file's stream answers in the kernel's statuses (STR9).** A read, write, seek or flag change on the stream a client made from what a file server gave with `OPEN` (`fd.rs`, `rt::fs`) ends with the kernel's status, which `fd.rs` maps with the same table: `Quota` (-15: `pager_fail_grant` takes only the kernel's codes, so a server fails a grant it refuses for want of an account's room, or its own job's, with this one; the file protocol's `QUOTA` cannot be sent) is `EDQUOT` on a stream (the C library's `stream_err`; on a message it is still `ENOMEM`, OD188), the kernel's `NoSpace` (-19, a full volume) is `ENOSPC` and `Budget` (-20, the server's own budget of unwritten data, STR10) is `ENOBUFS` (the library asks for `MakeRoom` and tries again before a program sees it), `NoMemory` (-5) is `ENOMEM`, `TooBig` (-9) is `EFBIG`, `Interrupted` (-14) is `EINTR` (nothing had moved; the call is not made again, the caller's), `InvalidArgs` (-4, a seek before the start) is `EINVAL`; after a partial success the call answers OK with the short count and the status comes with the next call. A server that gave a stream answers `READ`, `WRITE` and `APPEND` of that file with `NOT_SUPPORTED`.
- **`SYMLINK` reaches the C library only as a loop.** `pathres` follows a link on the client's side; `ELOOP` is what a path that
  never ends gives, and `fd.rs` maps `SYMLINK` to it for a caller that did not follow.
- **The spawn channel's own mapping** (`libc/src/spawn.rs`, `status_errno`) is narrower: `NOT_FOUND` is `ENOENT`, `QUOTA` is `EAGAIN`
  (a process limit rather than a disk quota: the launcher answers it when the program's job holds as many processes as it may) and `BAD_REQUEST` is `EINVAL`, `ARG_TOO_BIG` is `E2BIG`, `ABI_MISMATCH` is `ENOEXEC` (the shell relays the launcher's refusal of a program built for another ABI); the kernel's `NO_MEMORY` and `QUOTA` (-5, -15) are `ENOMEM` (the shell passes a start refused for want of memory or at a job's memory limit on as `NO_MEMORY`, and a failed request call is the same errno; the status is a field of the shell's refusal, `ish::HostError::Refused(status, text)` and `shell_core::refusal_status`, the same whoever refused: the launcher, a file server or the shell's own calls, so a refused connection or directory the program is owed (`/dev`, `/proc`, `/tmp`, the working directory, a grant, the spawn channel) refuses the start and is never dropped silently; the reply's wire form is unchanged, a status in the existing reply field); the rest is `EIO`.
- **`EIO` for the last group** (`BAD_ELF`, `UNAVAILABLE`, the attribute and index statuses, `IO_ERROR`) is the library's fall-through:
  libc has no attribute or index interface, and `rt::fs` callers see the status itself.
