# Timed-out requests: the inventory of every request and its id (OD189, OD193)

A client that stops waiting for a reply (a timeout, a cancelled wait, a closed handle) does not know whether the server acted. The
rule of OD189, widened to every protocol by OD193 and written into OS-ARCHITECTURE, S4-SPEC, R-SPEC and SD-SPEC (amendments of
2026-11-29): **every request that changes state is idempotent or carries a request id that the server remembers; a request that only
reads is always safe to repeat.** This document is the inventory (every request of every protocol of the `proto` crate and which of
the three it is), the mechanism, and its bounds. `make docs-check` holds it to the code: every request constant of `proto` is a row
here, the class of each row is the one in the protocol module's `REQUESTS` table, and a row for a request that does not exist is an
error (`scripts/request_ids.py`).

## The mechanism

- **The id is the transaction id.** Every protocol that has replies starts a request with `txid: u32`, chosen by the client and
  unique among the requests it has outstanding on a connection (the client libraries count up from 1 per connection; a view that shares a connection, such as libc's, takes its own range, and so does a `fork` child (S11-FORK: its requests on every connection it shares with its parent start at `(prefix << 16) | 1`, the prefix 0x8000 plus the low 15 bits of its pid, taken by the parent too at its first fork, and `rt::fs` and the spawn channel use `channel_call`, which takes the reply of its own id and leaves the others for the one waiting for them), and a client must keep the ids it has outstanding distinct, which is all the table relies on). That is the
  request id; no protocol grew a field.
- **A retry is the same request again, byte for byte, with bit 15 of its operation field set** (`proto::retry::RETRY`: bytes 4 and 5
  of every request header; no operation number is above 0x7fff). The retry carries **no handles**: the handles of the first
  request went with it, a handle travels once. A client library sends the retry once, at the middle of the time it is willing to
  wait, and **only for a request that needs an id** (`rt::fs`, `rt::net`, `rt::launch`, `libc` spawn and signal requests, the
  shell's console control): repeating a read or an idempotent request would only make the server do it twice. On a runtime server a
  connection's requests are served in order and its replies are held rather than dropped, so the retry mostly guards the channels
  where a reply can be lost (the shell's and the console server's, whose replies are dropped if the client's channel is full).
- **The server's table** (`svc::IdTable`, one per connection; `rt::service::dispatch` for every server on the runtime, and
  `svc::Standalone` for the two servers outside it, the shell's spawn channels and the console server's channels). A request of a
  class `id` gets an entry when it arrives (pending) and its reply is recorded when the server sends it. A retry whose id the table
  holds, and whose hash (operation, arguments and length: `proto::retry::fingerprint`) is the first request's, is answered with the
  first reply and the server does nothing: while the first is still being served the retry is dropped, because the one reply will
  carry the same id. A retry the table does not hold is acted on as a new request (the retry bit is cleared before the protocol's
  decoder sees the message), and so is a request that reuses an id with a different hash.
- **The bound.** The table keeps a connection's **16 most recent requests that need an id** (`svc::ids::MAX_IDS`: pending and
  answered together); a new one that does not fit forgets the oldest. **A retry is safe while at most 15 other state-changing
  requests of the same connection have come since the one it repeats.** The client libraries send their retry at the middle of their wait. Where a
  client has one request outstanding it is far inside the bound; the threads of a process share `rt::net`'s connection (LSC4),
  so that client sends no retry once 8 or more other requests that need an id were under way when the one it would repeat started
  or have gone since (half the table is margin for the ones that go between that count and the retry), and reports the time-out
  at the middle of the wait. A reply above 2 KiB (`MAX_OUTCOME`) is not remembered; no request that needs an id has a
  reply that large.
- **The charge.** An entry costs its account `ENTRY_BYTES` (32) plus a reserve for its reply (`RESERVE`, 64 bytes), as **held bytes**
  of the connection's account (all or nothing along the chain of accounts, as every charge), **charged when the request arrives,
  before the server acts**; a reply larger than the reserve is charged the rest when it is sent; a forgotten or ended entry is
  credited. An account with no room first forgets its connection's oldest answered entry; if it still has none the request is
  refused without being acted on (the connection ends, and the client knows nothing was done). A reply too large to keep (the
  rest does not fit, or above `MAX_OUTCOME`) is sent and its entry is marked lost: a retry of it ends the connection rather than act
  twice. The usual 12 to 24 byte replies fit the reserve, so sixteen entries cost 1.5 KiB.
- **Handles in outcomes.** The outcome kept is the reply's bytes. A handle that travelled with the first reply travelled once: the
  replay carries none. A client that reads the first reply, which a retry by the libraries always does (a channel keeps its messages
  in order, and the first reply comes before the replay), has the handle. A replay without a handle after a reply that carried one
  means the client lost the first reply; the client libraries report it as a failed request. The object the first request made
  (a connection, a claim) is closed with the connection; a process the launcher or the shell started with the lost reply has no
  handle held by anyone, and ends with its job (the process is not leaked: it is the child of a job that bounds it).
- **Read-only and idempotent requests** are simply done again. A server wired to the table (`request_key`) clears the retry bit on
  every operation of its protocol before the decoder runs; `blkd`, `clockd` and `rngd` are not (their requests are read-only or
  idempotent and no library retries them), and answer a marked request as a malformed one.

What "idempotent" means in the tables: doing it twice, or doing it again after other clients have acted, leaves the state the first
one left. A request that sets a value in a shared object (a file's bytes or size, an attribute, the network's address) is not
idempotent by that measure: a late repeat would undo a newer write by someone else, so it needs an id. A request that sets state only
its one client uses (the terminal's mode, set by the shell that owns it) or that names everything it writes (a block write to named
sectors, on a channel with one client) is idempotent.

## The file protocol (S4-SPEC section 7, SD-SPEC, R-SPEC section 3): memfsd, fsd, registryd, devd, procd

| Request | Class | Why |
|---|---|---|
| `file::OPEN` | id | Makes a connection (and, with `CREATE`, a file; with `EXCLUSIVE` the second one fails): its endpoint travels once. |
| `file::CLONE` | id | Makes a connection; the endpoint travels once. |
| `file::ACCOUNT` | id | Makes an account and its root connection; charged once. |
| `file::PUBLISH` | id | Names a service; the second one is `EXISTS`. |
| `file::UNPUBLISH` | id | Removes a name; the second one is `NOT_FOUND`. |
| `file::VIEW` | id | Makes a connection with a narrower view; the endpoint travels once. |
| `file::READDIR` | read-only | Lists a directory. |
| `file::MKDIR` | id | The second one is `EXISTS`. |
| `file::UNLINK` | id | The second one is `NOT_FOUND`, and a late repeat would remove a file made since. |
| `file::RENAME` | id | The second one is `NOT_FOUND`, and a late repeat could replace something made since. |
| `file::STAT` | read-only | Reads attributes. |
| `file::READ` | read-only | Reads at an offset. |
| `file::WRITE` | id | Writes at an offset, but a late repeat would undo a newer write of another connection. |
| `file::GETSIZE` | read-only | Reads the size. |
| `file::SETSIZE` | id | Sets the size; a late repeat would cut or extend what another connection wrote since. |
| `file::FSTAT` | read-only | Reads attributes. |
| `file::GETVMO` | read-only | Hands out a handle to the file's own VMO: a boot-image file's pages (read-only), a file of `fsd`'s disk (T316, T317: a RESIZABLE pager VMO of fsd's that follows the file's length, the file's page cache, made at the first request; its handle has READ and MAP, and WRITE for a connection that may write (a store through a shared writable mapping makes a page dirty and `fsd` writes it back, `msync(MS_SYNC)`, `fsync` and its commit interval), never COMMIT or RESIZE; a directory is `IS_DIRECTORY`, the cache's file limit `QUOTA`), or a file of `/tmp`, which **is** its VMO (T16: memfsd makes it at the first request or the first byte, and keeps it for as long as the file lives); changes nothing else a client can see (the handle travels once; a repeat hands out another handle to the same VMO, WRITE on it only for a connection that may write). |
| `file::ATTR_SET` | id | Replaces an attribute; a late repeat would undo a newer value. |
| `file::ATTR_GET` | read-only | Reads an attribute. |
| `file::ATTR_REMOVE` | id | The second one is `NO_ATTR`, and a late repeat would remove a newer value. |
| `file::ATTR_LIST` | read-only | Lists attribute names. |
| `file::MAKE_INDEX` | id | The second one is `EXISTS`. |
| `file::QUERY` | read-only | Evaluates a query. |
| `file::SYMLINK` | id | The second one is `EXISTS`. |
| `file::READLINK` | read-only | Reads a target. |
| `file::SYNC` | idempotent | Makes what is written durable; doing it again makes the same (or more) durable, and nothing visible changes. At `fsd` it first writes the dirty pages of every file's mapped VMO back to the file (T317: the stores of shared writable mappings; the C library's `msync(MS_SYNC)` sends it on a connection the mapping keeps), then commits; writing a page back twice writes the same bytes. |
| `file::DATA_VMO` | read-only | Hands out a handle to the file's data or its state page. At `fsd` the first one on a connection counts it as a holder of the file's data (SIO4); a second one on the same connection counts nothing, so doing it again changes nothing. |
| `file::APPEND` | id | Writes at the file's end as it is then: a second one would append the bytes twice. |

## The network protocol (S8, NET-SPEC section 7): netd

The service connection (`/svc/net`, `/svc/net-priv`, `/svc/net-config`) has replies; the endpoint channels carry datagrams without
them.

| Request | Class | Why |
|---|---|---|
| `net::INFO` | read-only | Reads the configuration. |
| `net::OPEN` | id | Binds a port and makes an endpoint, the client's end of its channel travelling once; the second one is `ADDR_IN_USE`. |
| `net::SET_CONFIG` | id | Sets the address; a late repeat would undo a newer configuration. |
| `net::CLEAR_CONFIG` | id | Clears the address; a late repeat would remove a newer configuration. |
| `net::GET_ARP` | read-only | Reads the table. |
| `net::GET_STATS` | read-only | Reads the counters. |
| `net::ep::SEND_UDP` | no reply | A datagram: nothing waits for it and it has no answer to time out; a datagram may be lost or repeated by any network, and its sender's cookie names it in a `SEND_FAILED` notice. |
| `net::ep::SEND_ECHO` | no reply | The same, an echo request. |
| `net::ep::CONNECT` | id | Has no reply, but the client waits for its notice (`CONNECTED` or `CONNECT_FAILED`). **The cookie is the id** (OD207): the stack remembers the cookies of a channel's recent `Connect` and `Accept` requests (the last 16 requests: answered ones, and every pending one); a request with a remembered cookie is not acted on, its handle is closed, and the first notice is sent again (or, if it is still to come, answers both). Without it a repeat on an established stream would be `ALREADY_CONNECTED` and one on a fresh stream a second connection. |
| `net::ep::ABORT` | no reply | Ends the stream; done twice it is the same. |
| `net::ep::SET_OPTION` | no reply | Sets an option to a value; done twice it is the same. |
| `net::ep::ACCEPT` | id | The same, on a listener's channel: a repeated cookie posts no second accept, its two handles are closed, and the `ACCEPTED` notice of the first is sent again. A posted accept the client cancels (closes its channel) is forgotten, but a client must not reuse its cookie (a repeat that overtakes the close is taken for the first and gets no notice): a new accept uses a new cookie. |

The endpoint messages have no reply, so the rule, which is about a client that stops waiting for one, has nothing to attach to for
most of them. NET-SPEC section 7.2 says of the sends that they are "fire and forget", and they stay so: a datagram may be repeated or
lost by any network, a second `Connect` on a stream is refused `ALREADY_CONNECTED` (unless it repeats the cookie of the first, below),
and `Abort` and `SetOption` are idempotent. `Connect` and `Accept` are the two whose notices a client waits for; the owner settled
them (OD207, S9-SPEC amendment of 2026-11-30): **the cookie is their request id**. The memory is `svc::CookieTable`, one per endpoint
channel (`svc::ConnTable`, `rt::service::Core::begin_cookie`), with the bound and the charge of the table above: 16 requests
(answered, and every pending one), 96 bytes each (`ENTRY_BYTES` and `RESERVE`) held by the channel's account, taken when the request
arrives and credited when the entry goes or the channel ends. The cookie of a `Connect` that fails or an `Accept` that is refused is
remembered with its failure notice, and an account with no room refuses the request (`QUOTA`) before it acts. `rt::net`'s client
sends each of them once and never posts again after a timeout (the handles went with the first request), so nothing there reuses a
cookie; a client that does must.

## The block protocol (S6-SPEC section 5): blkd

| Request | Class | Why |
|---|---|---|
| `blk::OP_INFO` | read-only | Reads the geometry. |
| `blk::OP_READ` | read-only | Reads sectors. |
| `blk::OP_WRITE` | idempotent | Names its sectors and carries all their bytes; the channel has one client (the driver is opened afresh for each), so nothing can write between a request and its repeat. |
| `blk::OP_FLUSH` | idempotent | Makes what is written durable; again, the same. |
| `blk::OP_ATTACH` | idempotent | Puts the ring it carries in place of the connection's; again, the same. Its handles travel once, so a repeat carries new ones. |

## The device manager's protocol (S6c, IOMMU-SPEC section 9): devmgr

| Request | Class | Why |
|---|---|---|
| `devmgr::OP_OPEN_BLOCK` | id | Starts a driver for the disk; the second one is `Busy`. The channel end comes back with the first reply only. |
| `devmgr::OP_CONNECT` | id | Makes a connection (the endpoint, and with it a job, travel once). |
| `devmgr::OP_CLAIM_NET` | id | Claims the function for the job it carries; the second one is `Busy`. The handles come back with the first reply only. |
| `devmgr::OP_CLAIM_RNG` | id | Claims the function; the second one is `Busy`. |
| `devmgr::OP_CLAIM_RTC` | read-only | Hands out a read-only mapping of the clock's registers; any number of clients may hold one. |
| `devmgr::OP_LIST_PCI` | read-only | Lists the functions. |
| `devmgr::OP_CLAIM_PCI` | id | Claims the function for the job it carries; the second one is `Busy`. |
| `devmgr::OP_RECLAIM_NET` | id | Tears a claim down and makes it again; done twice it would tear down the new one. |

## The launcher protocol (S4-SPEC section 6): launcher

| Request | Class | Why |
|---|---|---|
| `launch::OP_SPAWN` | id | Starts a process. The process handle and the program's job (MANAGE and TRANSFER only, the reply's version 2: AVR4) come back with the first reply only; a retry is answered with the first status and no handle. |

## The spawn protocol (UV8, OD118): the shell, for the programs it started

| Request | Class | Why |
|---|---|---|
| `spawn::OP_SPAWN` | id | Starts a program; its three standard handles go with the request, and the process handle comes back with the first reply only. |
| `spawn::OP_SIGNAL` | id | Delivers a signal; twice would deliver two. |
| `spawn::OP_TERM` | id | `TERM_GET_MODE` and `TERM_GET_SIZE` read; `TERM_SET_MODE` sets the mode of the terminal the foreground job owns, which every program of a pipeline shares, so a late repeat of one program's set could undo another's newer one. The operation is tracked as a whole. |

## The console control protocol (S4-SPEC section 8): consoled, for the shell that owns the terminal

| Request | Class | Why |
|---|---|---|
| `console::OP_SET_FOREGROUND` | id | Takes the job handles it carries (they travel once) as the foreground set, replacing the last. |
| `console::OP_CLEAR_FOREGROUND` | idempotent | Empties the set. |
| `console::OP_SET_MODE` | idempotent | Sets the mode to a value; the one owner is the only one who sets it. |
| `console::OP_GET_MODE` | read-only | Reads the mode. |
| `console::OP_SET_SIZE` | id | Sets the size to a value; the console server may learn a newer size from the host terminal between the request and its repeat, which a late repeat would undo. |
| `console::OP_GET_SIZE` | read-only | Reads the size. |
| `console::OP_QUERY_SIZE` | idempotent | Asks the host terminal for its size; a second query while one is pending is the same query. |
| `console::OP_HOLD_FOREGROUND` | idempotent | Declares a foreground job with an empty kill list. |
| `console::OP_ADD_FOREGROUND` | id | Adds the job handles it carries (they travel once) to the foreground set; a repeat that ran again would add them twice. |
| `console::term::OP_ATTACH` | id | Takes the socket it carries (it travels once) as the terminal's backend, closing the last. |
| `console::term::OP_DETACH` | idempotent | Lets go of the backend; done twice, the same. |
| `console::term::OP_HANGUP` | idempotent | The user hung up; ends the session once, and the second one finds it ended. |

## The clock and random protocols (FS-SPEC section 7, S9 step 5): clockd, rngd

| Request | Class | Why |
|---|---|---|
| `clock::OP_NOW` | read-only | Reads the time. |
| `random::OP_READ` | read-only | Reads bytes; a repeat returns other bytes, and any bytes are as good as these. |

## The memory policy protocol (T322, OD252): memd

| Request | Class | Why |
|---|---|---|
| `memd::OP_MARK` | id | Marks a job `oom: kill` and carries its handle, which a retry does not: the outcome is remembered. Only on `init`'s control connection. |
| `memd::OP_POLICY` | idempotent | Sets the manifest's flags; the same flags again leave the same state. Control connection only. |
| `memd::OP_SCOPE` | id | Opens a session's scope and carries two or three handles; a repeat would open a second scope. Attach connection only. |
| `memd::OP_PAGER` | idempotent | Registers the connection as a pager with its resident pages; again is the same registration. |
| `memd::OP_REPORT` | idempotent | Sets what the pager holds; a late repeat is overwritten by the next report (the value only this connection writes). |
| `memd::OP_STAT` | read-only | Reads the scope's memory figures. |

## Parts of `proto` that are not request protocols

`startup` (the one message a program is started with), `bootimg` (the layout of the boot image) and `tty` (the line discipline, a
state machine in the console server) have no requests and no replies.

## Protocols outside `proto`

### authd's text protocol (USER-VIEW-SPEC 10.1, OD208)

Covered. Every request that changes state carries a client-chosen id as its first argument: `set <id> <name> <password>`. `authd`
(`auth::service::Authd`, run by `init/src/bin/authd.rs`) keeps the replies to its client's **last 16 ids** in a `svc::Standalone`
(the bound and the charge of this document) and answers a repeated id with the first reply without acting. A `set` without an id
(or whose first argument is not a number) is `refused`. `check`, `reset-allowed` and `count` read, carry no id and are always safe to
repeat. The session manager (`Authd::set` in `init/src/session.rs`) takes a fresh id for each `set`; it waits for a reply without
a timeout (a dead `authd` closes the channel and is `gone`), so it has no retry today; the id is what a client that retries must
send again. Tested on the host by `auth/tests/service.rs` (a `set` whose reply is dropped and which is sent again is one credential
and the first `ok`, not `refused`; a fresh id after it is `refused`; no id is `refused`; the bound) and end to end by
`scripts/uv5a_auth_test.py` (the setup session and the recovery reset go through `Authd::set`).

### Internal control channels (OD208)

The channels between a supervisor and what it supervises. The rule here is not an id: **a side that waits for a reply and times
out treats its peer as failed, so the supervisor's restart rule applies; it does not send again**. What each channel does:

| Channel | Messages | Who waits | Result |
|---|---|---|---|
| procd's control channel (`ServiceProc`: `A<pid>` with a process handle, `D<pid>`) | shell to `procd`; no reply | Nobody: the shell writes and goes on (`proc_announce`, `proc_forget`); `procd` reads without blocking | No retry exists. A repeated `A` for a pid it holds is ignored and its handle closed; a repeated `D` finds nothing. Both are idempotent, so a duplicate would be harmless. |
| `netsup` to the device manager (the claim: `ClaimPci`, `ReclaimNet`): not a control channel but a client of the `devmgr` protocol (class `id`, above) | request and reply | `netsup` (`claim_request`), 5 s per reply | A timeout is exit code 11 (12 for an unreadable reply) at startup; after a driver death a failed reclaim or respawn leaves `netsup` running with the network marked `down` (`reason=reclaim` or `reason=spawn`). No retry. |
| `netsup` to `netd` (`sup_end`: the new driver control channel, as `ctl` with a handle) | one message, no reply | Nobody | No retry. `netd` takes the handle (`poll_sup`); a lost one is a stack that stays detached until `netsup` restarts the driver. |
| `netsup`'s status channel (`Status`, `Restart`) | request and reply, for the test suite and operators (the suite's helpers, `sup_call`, take a fresh txid per call and discard a reply that carries another, so a late reply is never read as the next call's) | The caller (`sup_status`, 3 s) | `Status` reads. `Restart` kills a child once; **no caller resends it after a timeout** (the suite's helper `sup_restart` returns `false` on a timeout and the test fails), because a second one would kill the restarted child. A client that does retry a `Restart` must treat its timeout as a failed supervisor, not send it again. |
| `netsup` to its parent, in the driver-fault relay (`fault` messages) | one way | Nobody | No retry; the next fault is sent when it happens. |
| `netdrv` and `netd` (`NetCtl`: `READY`, `ATTACH`, `DETACH`, `LINK`) | the driver sends `READY`; the stack answers `ATTACH` (or `DETACH` when it finds a violation) | The driver waits for `ATTACH` **without a deadline** (it does not transmit until attached); the stack never waits for the driver, it polls | A second `READY` (a repeated one, or from an old generation) is a violation: the stack answers `DETACH` and the driver ends, so the supervisor starts a new one with a new channel and a newer generation. Nothing resends. |

No channel in this table retries after a timeout, so none was changed for OD208: the check was a read of each waiting side (where
a side waits forever, the table says so), and a test per channel is owed only where a retry is found.

Not covered, and not control channels: the file server's ready byte and the signal channel's bytes (one-way, nobody waits).

## What is tested

- `svc/tests/ids.rs` (host): a retry after a dropped reply acts once and returns the first outcome; a server that ignores the table
  acts twice and fails the same test; an id belongs to a connection; a request that reuses an id is new; a retry of a request
  still being served waits; the bound; the charge to the account and its release; the account with no room.
- `proto` (host): every request of every protocol is classified, and the retry mark round-trips.
- `scripts/request_ids.py`, in `make docs-check`: this inventory is complete and says what the code says.
- `auth/tests/service.rs` (host): `authd`'s ids (see above).
- The suite (`init/src/bin/suite.rs`, `request_ids_*`): for the requests that need an id, on the live server, the reply is dropped,
  the request is sent again with the same id, and the one effect and the first outcome are seen. Servers share the one runtime path
  (`rt::service::dispatch`) and each protocol's table is checked on the host, so the live tests take each distinct kind of effect (a
  made object, a value changed under another client, a handle that travels once, a refusal) on each server rather than every
  operation on every server; the claims of `devmgr` (`CLAIM_*`, `RECLAIM_NET`) and a retry that arrives while the first request is
  still being served are checked by the host tests of the table only.
  `request_ids_memfsd`, `request_ids_registry`, `request_ids_fsd` (needs the scratch disk), `request_ids_are_charged_to_the_account`
  (the file protocol), `request_ids_launcher`, `request_ids_devmgr`, `request_ids_consoled` (control and terminal channels) and
  `net_request_ids` (the stack's configuration and `Open`; in shard b) and `net_stream_cookies` (a repeated `Accept` and `Connect` cookie; in shard b), with `svc/tests/cookies.rs` on the host for the table. The shell's spawn and signal are driven by `probe retry` from
  `scripts/s4e_shell_test.py`. Each test also sends the request afresh as a control, which the server does again and answers
  differently: that is what a server ignoring the id would have answered to the retry.
