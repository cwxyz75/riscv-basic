# One-queue AF_UNIX sockets: the plan (2026-12-26)

**Record.** Written by a Fable planner for the owner's decision of 2026-12-26 (rights in the socket, no side channel); kept here because the OQ tickets point to it. **The owner's answers (OD466) override the plan where they differ:**

1. A read that does not ask for rights drops (closes) them, as Linux's `read()`. (plan 8.1 accepted)
2. **`MSG_PEEK` returns duplicates, as Linux, where the rights allow.** The plan's "a peek returns no descriptors" is **replaced**: `socket_readv` with PEEK and RIGHTS returns a **duplicate** of the record's handle (needs DUPLICATE on it; a bundle libc sends has it) and moves nothing; a bundle shares its queue, so libc then makes an independent bundle with a new kernel facility, **`channel_read` with PEEK and the new flag DUP**, which duplicates each handle of the front message into the caller's table (a handle without DUPLICATE is skipped: `MSG_CTRUNC`; the original message stays queued). That facility is also what `unixd` uses to read the handles parked in its record channel (OQ7), which removes the take-and-park claim and the "killed between take and park" cost of plan 2.7. Both are in OQ2.
3. The cap is 64 records for each end. (accepted)
4. **ABI: one bump for the whole sockets epic, 41.0, with the final surface** (as ipc-kernel did with 40.0): the 41.x numbers on the epic so far (41.1 to 41.5: D33, D32, D34, D35, D32 follow-up) never reached `main` and are folded into 41.0 at the epic's merge; the removals in OQ6 are part of it, not a separate 42.0. Where the plan says 41.6 or 42.0, read 'the epic's ABI' and keep the in-tree number moving only as each PR needs (renumber on merge).
5. A holder killed inside `unixd`'s take-and-park loses the record for the others: accepted in the plan; with `channel_read` DUP in OQ7 there is no take-and-park and the cost goes.
6. The owner also accepted: `unixd` stays; the cycle through `unixd` is FIXED (the record holds no handles); a stalled holder holding the claim is accepted. Scope: stream, datagram and sequenced-packet AF_UNIX (datagram and sequenced packet already carry the bundle in their channel message and do not change), and the libc and the networking implementation change as the plan says.

---

# One-queue AF_UNIX sockets: plan (2026-12-26)

Read against `origin/epic/sockets` at `c4622c5d`. Nothing in the repo was changed. Nothing was built, booted or tested for this plan.
The `sockets` epic is **not in `main`** (43 commits ahead), so the side channel, D31 to D36 and ABI 41.1 to 41.5 exist only on the epic; this work continues on `epic/sockets`.

## 0. The decisions in one page

1. **A stream socket end carries rights records in its own queue.** A record is `{position, span, one handle}`. `socket_writev` with a handle queues the bytes and the record in one take of the pair's locks. `socket_readv` with the flag `RIGHTS` returns the handle with the read that takes the record's first byte.
2. **A read takes at most one record and ends at the end of that record's span** (the bytes written by the same call). This is Linux's rule (`unix_stream_read_generic` breaks after an skb that had descriptors), and it is closer to Linux than today's code, which stops *before* the offset.
3. **A pair opts in at creation** (`socket_create(job, flags)` with `RIGHTS`). Pipes, TCP stream pairs and the kernel's own sockets never hold a record, their hot paths are untouched, and `netd` cannot be handed handles it did not ask for.
4. **One handle per record.** libc already sends up to 253 descriptors as one bundle handle, so one register returns it and no user write is needed.
5. **Datagram and sequenced-packet sockets do not change.** They are already one queue: the bundle handle rides in the record's own channel message.
6. **Deleted:** the side channel, `channel_read` PARTIAL with its token, PREFIX_FREE, `part_busy`, `socket_readv` UPTO, the merge loop, the send lock, the stream scratch pair, the D36 window. **Kept:** D32 (byte-count waits), PEEK, ATOMIC, D31's record and claim.
7. **`unixd` stays, and its record stops holding handles.** The handles a state change made are parked in the queue of the record's own channel end `R`, which only holders reach, so the collector sees the cycle. This fixes open question (a). Question (b) is unchanged.
8. **ABI:** 41.6 for the additions, then 42.0 when the old flags are removed.

## 1. Current state, verified

### 1.1 What is there

| Piece | Where | What it does |
|---|---|---|
| Stream data | `kcore/src/sockbuf.rs` (`SockBuf`, pages, `claim`/`commit`/`abort`), `kcore/src/ipc.rs` (`SocketEnd`, `socket_claim_take`, `socket_commit_in`, `socket_append_take`, `socket_peek_*`), `ksys/src/sockvec.rs`, `kernel/src/user/hot.rs` (`socket_read_hot`, `socket_write_hot`) | Bytes only. One reader at a time (`SockBuf::reading`); a second reader gets SHOULD_WAIT with READABLE low |
| Side channel | `libc/src/unixrights.rs` (`Side`, `recv`, `send_stream`), `unixshim/src/rights.rs` (`send`, `recv`, `classify`, `encode_side`) | A channel pair beside each stream pair. A side message is `{version, nbytes, offset}` + up to 32 KiB + the bundle handle |
| D33 PARTIAL + token | `Message::delivered`, `ipc_hot.rs` (`commit_part`, `part_out`, `read_begin_part`), `rt::sys::channel_peek_part`/`channel_read_part` | A prefix of a side message is taken, the rest stays queued |
| D34 PREFIX_FREE | `Queue::part_busy`/`part_used`, `signals::PREFIX_FREE` (bit 14), `refuse_if_busy` | Holds other readers off a partly taken message |
| D35 UPTO | `ipc.rs` `bounded()`, `socket_read_flags::UPTO` | Bounds a socket read by a stream position |
| D36 | `unixshim/tests/two_senders.rs`, OD463 | Two senders may interleave; judged harmless |
| D32 | `object_wait_bytes`, `port_bind` BYTES/CAPPED, `Object::fill` | A waiter's own byte count. Independent of rights |
| D31 `unixd` | `daemons/src/bin/unixd.rs`, `proto/src/unixrec.rs`, `libc/src/unixrec.rs`, `unixshim::record` | State of a shared description: version, body, up to 3 handles, a claim |
| Message sockets | `libc/src/unix.rs` (`MsgEnd`) | A channel end. One message is `{sender's name, bytes}` plus the bundle handle |

A receive of a stream today is 4 to 5 calls: `socket_record`, a side peek, a socket read UPTO, then a prefix take and sometimes a wait for PREFIX_FREE. `poll` binds two objects for each stream end (`fd::Stream::look`, `libc/src/fd.rs:170`).

### 1.2 What the brief had wrong or left out

- **PARTIAL, the token, PREFIX_FREE and UPTO have no user but the AF_UNIX side channel.** `netd`, `rt::net`, `consoled` and `init` use plain `socket_read`/`socket_write` (and PEEK in `rt::net`). `net/`, `netcore/` and `nettcp/` make no socket call. Nothing changes there.
- **KERNEL-V1-SPEC never specified PARTIAL, PREFIX_FREE or UPTO.** They are in SYSCALLS.md and INVARIANTS.md only. Deleting them needs no spec amendment; adding rights to sockets does.
- **The record already holds no handles when a description crosses** (`UnixObj::record_of_local(by_holders = true)`, `libc/src/unix.rs:525`). The cycle in question (a) is narrower than stated: it needs a state change *after* sharing (a `Commit` with handles), then the description sent into a queue only it reaches.
- **The collector is already generic.** `Object::held`, `held_count`, `held_slice`, `take_held` (`kcore/src/object.rs:282`) are trait methods; only `KObj::Channel` implements them. A socket implementing them is the whole collector change.
- **Today's receive differs from Linux.** With `"12"`, then `"3"` with a descriptor, then `"45"` queued, Linux's `recv` of 64 bytes returns `"123"` with the descriptor. Today's libc returns `"12"`, then `"3"` with it. `scm.c` (`placement`) is written loosely enough to pass both.
- **`MSG_PEEK` on Linux returns duplicates of the descriptors.** Here a peek reports them pending and delivers none (`Delivered::Pending`). A bundle is a channel, so a duplicate would share its queue. This stays a stated difference.
- **Commit `84037deb` says "ABI 41.4" in its title; the code is at 41.5** (`abi/src/version.rs`). SYSCALLS.md's own rule says a removal is a major bump, which 41.1 to 41.5 did not need and this work does.
- **D34 and D35 have no entry in `docs/records/done.md`** and no work file. D33 and D36 are still open files.
- The abandoned consume work (`d34-consume`, local, unpushed) leaves nothing on the epic to remove. Its notes were checked: the lock order, `entries_out` (count before shade) and the dying-list release are as described and are reused below.

## 2. Target design

### 2.1 The rule, for every AF_UNIX type

**Rights ride in the one kernel queue that carries their data.** For a message socket that queue is a channel and the unit is a message. For a stream it is a socket end and the unit is a rights record at a stream position.

| Type | Kernel object | Rights | Change |
|---|---|---|---|
| Stream | socket pair made with `RIGHTS` | a record at the position of the first byte sent with it | new |
| Datagram | channel (bound: one channel, write end in the node) | the bundle handle in the datagram's message | none |
| Sequenced packet | channel pair | the same | none |
| Listener | channel of hellos | the hello carries one handle (the socket end), not two | hello shrinks |

I considered moving message sockets to kernel sockets with record marks. Rejected: a channel already gives message boundaries, `MSG_TRUNC`, a sender's name per message and handles, and nothing is wrong with it.

### 2.2 The kernel ABI

**`socket_create(job, flags) -> status, handle0, handle1`.** `flags` is 0 or `abi::socket_create_flags::RIGHTS` (1). Other bits INVALID_ARGS. A `RIGHTS` pair charges its maker `SOCKET_RIGHTS_BYTES` more for each end (the ring below), at creation, refused with QUOTA there and never later.

**`socket_writev(socket, args, size, rights) -> status, written`.** `rights` (a3) is 0 or a handle.
- The handle needs TRANSFER. The socket needs WRITE and must be of a `RIGHTS` pair (NOT_SUPPORTED otherwise).
- The joined length must be at least 1 (INVALID_ARGS for 0).
- The call queues at least one byte and the record, or nothing. A short write is allowed; the record's span is the bytes this call wrote. With ATOMIC it is all or nothing as today.
- The handle leaves the caller's table only if the call succeeds, as `channel_write`.
- The peer's ring full: SHOULD_WAIT, nothing written, and this end's WRITABLE is low until a record leaves the ring.
- New errors, after the existing ones for the socket: BAD_HANDLE, ACCESS_DENIED (the carried handle), NOT_SUPPORTED. A socket may be sent over itself (the collector handles it), as a channel may.
- `socket_write` has no rights form.

**`socket_readv(socket, args, size) -> status, read, rights`.** New flag `abi::socket_read_flags::RIGHTS` (4).
- Every read of a `RIGHTS` end, with or without the flag, is bounded: if a record's position lies in the bytes the read would take, the read ends at `position + span`. So one read takes at most one record.
- With `RIGHTS`: the third result is the handle (never 0), or 0 for none. Room in the caller's table for one handle is reserved before anything is claimed (QUOTA, nothing taken).
- Without `RIGHTS`: the record's handle is closed, as Linux's `read()` drops descriptors. The release runs on the call's dying list, never under a lock.
- With `PEEK`: no handle moves. The third result is 1 if the peeked bytes include a record's first byte, else 0. The same bound applies.
- The handle moves at the commit, after the copy succeeded. A failed copy leaves bytes and record queued (H7).

**SOCKET topic** gains `rights` (records queued for this end) and a flag bit "the pair carries rights".

**Constants:** `abi::limits::SOCKET_RIGHTS_MAX` = 64 records for each end (a starting value); `SOCKET_RIGHTS_BYTES` = the ring's charged size.

**Signals:** none new. A record always has its first byte queued, so READABLE covers it. `signals::PREFIX_FREE` (bit 14) is retired and not reused.

**Removed at 42.0:** `channel_read_flags::PARTIAL`, the token and `DELIVERED_BITS`; `socket_read_flags::UPTO` and its position bits (bit 1 stays unused); `signals::PREFIX_FREE`; BAD_STATE from `channel_read` for a busy end.

### 2.3 Kernel data structures

- **`kcore::sockbuf::RightsQ<E>`** (new, pure, `forbid(unsafe_code)`): a fixed ring of `SOCKET_RIGHTS_MAX` entries `{pos: u64, span: u32, e: E}`, made with the end, never grown. Records are in stream order, so the first is always the next one a read meets. Operations: `push`, `bound(front_pos, max) -> (n, hit)`, `take_front_if_before(new_front_pos) -> Option<E>`, `is_full`, `iter`, `pop` (teardown).
- **`SocketEnd`** gains `rights: Option<FBox<RightsQ<Entry>>>` (`None` for a plain pair, so a pipe's body keeps its size class, KT13) and `rights_wait: bool` (a rights write was refused for a full ring).
- Positions are `SockBuf::written` at the write and `front_pos()` at the claim. They are plain `u64` counts; the modulo-2^56 comparison of UPTO goes.
- **`ReadClaim`** gains `rights: bool` (this read reaches the front record) and `want: bool`.

### 2.4 The paths

**Write** (`ksys` `socket_write_staged` → `ipc::socket_append_take`): the caller holds its handle table and an epoch section, looks the handle up (TRANSFER), stages pages before any lock, then in the one `with_pair_settled`: checks the ring, appends the bytes, and pushes the record with the in-flight count raised and the barrier run **count first, then shade** (the order `put_message` uses). After the locks it removes the handle from the table. Any refusal changes no count.

**Read** (`socket_claim_take` → copy with no lock → `socket_commit_in`): `bounded()` is replaced by `RightsQ::bound`. The commit pops the record when the committed bytes pass its position, lowers the in-flight count and shades under the end's lock (as `hot::entries_out`), and returns the entry. The caller inserts it in the reserved slot with no object lock held, or pushes it on the dying list (`v.answer().push_release`). An abort touches no record.

**Peek** (`socket_peek_first`): the bound is applied at the first slice, under the lock, as UPTO's was.

**Hot paths** (`kernel/src/user/hot.rs`): `socket_read_hot` already falls back on any flag; it also falls back when the end's ring is not empty (one branch on a field read under the lock it holds). `socket_write_hot` falls back when a3 is not 0. A plain pair pays one `Option` test.

**Lock order:** unchanged. HT, then the pair's `OBJ` locks in `with_pair_settled`; nothing allocates and no handle table is touched under an object lock (K6); releases are deferred. No new lock class. The census is still run (a new call path takes HT before a socket pair).

**CONCURRENCY.md:** no new wait, retry or lock. A full ring is a refusal for room answered at once (rule 4), with WRITABLE as the thing to wait for. The wait for PREFIX_FREE, which a non-blocking descriptor also made, is deleted.

### 2.5 Readiness and POSIX behaviour

| Case | Behaviour |
|---|---|
| READABLE | Bytes, as today. Unchanged by a pending record |
| EDGE bindings, epoll | One object for each stream end |
| D32 byte-count waits | Unchanged. A read that meets a record may return fewer bytes than the wait asked for, as on Linux |
| `MSG_WAITALL` | Ends at a read that delivered rights (today's rule, Linux's rule) |
| WRITABLE | `room >= need`, and not (`rights_wait` and the ring is full) |
| `SHUT_WR` | `socket_shutdown`. Queued records stay and are read. A rights write after it is BAD_STATE |
| `SHUT_RD` | libc's flag, unchanged |
| EOF / peer closed | The reader drains bytes and records, then PEER_CLOSED |
| Close with rights unread | The destroyed end's `take_held` pays its handles a few at a time on the dying list (ORG1). Each bundle then closes its descriptors |
| `MSG_PEEK` | Bytes, and "rights pending" (no descriptors; a difference from Linux, as today) |
| `MSG_CTRUNC` | No control room or a full descriptor table: libc reads without `RIGHTS` (the kernel drops the handle) or closes the bundle, and sets the flag |
| `MSG_TRUNC` | Message sockets only, unchanged |
| `SCM_MAX_FD` | 253 in one bundle, `EINVAL` above, unchanged |
| `read()` / `recv()` with no control | Plain read, hot path while no record is queued; rights that arrive are dropped |
| Rights with no data byte | Refused in libc as today |
| Ring full | Blocking: wait for WRITABLE. Non-blocking: `EAGAIN`, nothing sent, the descriptors stay the sender's |
| Junk | There is none to parse. A record is the kernel's; a handle that is no bundle is closed by libc. The hostile-offset and partly-read cases are gone |
| `FIONREAD` | The socket's queued bytes; `extra_queued` goes |
| Two readers | The kernel's read claim orders them. Each byte and each record goes to one |
| Two senders | Bytes and record are queued in one take: the D36 window is closed |

### 2.6 Collector, teardown, charging

- **Collector:** `KObj::Socket` implements `held`, `held_count` (the ring's length), `held_slice` (whole, at most 64) and `take_held`. A record's entry is an in-flight reference (IF1). The barrier is the channel's: put under the end's lock, take-out lowers the count before the shade (SW1). A socket queued in itself, or two ends holding each other, has every reference in flight and is a candidate like a channel.
- **Charging:** the ring is the maker's, paid at creation (the client pays, as for the pages). The carried object stays charged to whoever made it. The bound on what a sender can park in another job's socket is 64 handles for each end.
- **`netd`:** refuses a `RIGHTS` pair in its check of a passed socket (S9 8.3), so it never meets a record.
- **fork / exec / bundle:** a stream end is one handle (the socket), plus the flags event and `R` when shared. `fdbundle::unix_role_handles(STREAM)` goes from 2 to 1 and `VERSION` rises. `HelloKind::Stream.handles()` goes from 2 to 1 and `WIRE_VERSION` rises.

### 2.7 `unixd`

**It stays.** No kernel object stands for an open description, so what `bind`, `listen` and `connect` change after a `fork` still needs one place. One-queue does not change that.

**What it holds:** version, body, the claim order. **No handles.** On `Commit` with handles the server writes them as one message to its end of the record's channel, so they sit in the queue of `R`, and keeps none in its table. `R` is reached only by holders and by bundles in flight, so every link of the cycle is a queue entry and the collector frees it; `R` closes, the server hears PEER_CLOSED and drops the record.

**How a holder reads them:** only under the claim. It reads the parked message from `R`, duplicates each handle, and gives the originals back on the claim channel (new op `PARK`, or its own `Commit`), which the server writes to `R` again. `Get` answers version and body; a holder whose copy is stale and whose state names handles takes the claim.

**The claim is still needed:** it orders state changes, and now it also makes the take-and-park exclusive.

**A holder that dies between the take and the park** loses the record's handles. The server sees the claim end with `R`'s queue empty (the CHANNEL topic), marks the record lost and answers GONE; holders detach, which is the fallback S9 already specifies (amendment 2026-12-26 (fourth), item 4).

**(b)** A holder stopped while it holds a claim still holds up the others. Unchanged, and the take-and-park sits inside the same window.

Rejected for (a):
- A `channel_read` flag that duplicates handles on a peek: a new feature in the code this epic is shrinking.
- "Parked" table entries the collector does not treat as roots: changes the collector's candidate rule (`refs == infl`) and leaves a table entry naming a doomed object.
- Making the kernel objects before the share: a datagram `connect` takes someone else's channel, so it cannot be made ahead.

### 2.8 Alternatives rejected for the main design

| Alternative | Why not |
|---|---|
| Keep the side channel, add an atomic consume | Still two queues, two bindings for each poll, 3 to 4 calls for each receive, and D36 stays. It adds a third special read to `ipc_hot.rs` |
| Streams over channel messages only | A channel has no byte-stream read, no short write, no PIPE_BUF atomicity, no page charging. It would rebuild `SockBuf` inside `Channel` |
| Rights (or all of AF_UNIX) in a server | The Starnix and Redox shape. Puts a server in the data path, which S9 9.2 rules out, and moves the charge off the client |
| Record keyed by page, entry stored in `Page` | Grows every page of every socket and changes `SOCKET_PAGE_COST` for pipes |
| A growing map of records charged at the write | Needs an allocation path and a charge refusal at write time. A fixed ring paid at creation has neither |
| Several handles for each record | Needs a user write on the read path. One bundle handle already carries 253 descriptors |
| A plain read that stops or fails at a record | A reader that never asks for rights would stall. Linux drops them |
| Lazy ring on the first rights write | A refusal for memory after creation, and `netd` and pipes could be made carriers |

## 3. Deleted, kept, changed

**Deleted**
- `libc/src/unixrights.rs`: `Side`, `peek_front`, `RecvW`, `SendW`, `consume`, `discard`, `extra_queued`, the PREFIX_FREE wait, the stream scratch pair (734 lines to about 300: control messages and `bundle_of` stay).
- `unixshim/src/rights.rs`: `encode_side`, `decode_side*`, `SendWire`, `RecvWire`, `classify`, `send`, `recv`, `SIDE_*` (434 to about 150). `unixshim/tests/rights.rs` is rewritten small; `two_senders.rs` goes.
- `kcore`: `Message::delivered`, `Queue::part_busy`/`part_used`, `commit_part`, `part_out`, `read_begin_part`, `keep_rest`, `mark_busy`, `refuse_if_busy`, the token check, `bounded()`; features `fault-prefix-keeps-charge`, `fault-prefix-no-token-check`, `fault-prefix-busy-ignored`, `fault-socket-upto-ignored`.
- Tests: `kcore/tests/channel_prefix.rs`, `ksys/tests/channel_prefix.rs`, the prefix and UPTO parts of `read_commit_concurrency.rs`, `job_ipc_quota.rs:416`, `ksys/tests/socket_vec.rs:256`, `allocfail.rs:103-110`, suite `channel_read_prefix_keeps_the_rest_queued` and the UPTO rows of `the_vectored_socket_calls_answer_in_the_documented_order`.
- `rt`: `channel_peek_part`, `channel_read_part`. `kfuzz-gen`: the PARTIAL, token and UPTO variants.
- `fd::Stream::side`, the second watch in `Stream::look`, `make_stream_halves`'s `channel_create`.

**Kept:** `SockBuf` pages, ATOMIC, PEEK, the SOCKET topic counts, D32 whole, D31's record and claim, the bundle, message sockets, `parse_control`/`plan_control`/`write_control`.

**Net:** about 1,400 lines added (kernel 650, models and tests 500, libc 250) and about 3,300 removed. Roughly 1,900 fewer lines. These are estimates from file sizes, not a count.

## 4. Tickets

All on `epic/sockets`. Every engineer brief points to `CONCURRENCY.md`. Real parallelism is 3 at most; the chain is too tight for 8.

| Id | What | Blocked by | Review | Risk |
|---|---|---|---|---|
| OQ0 | Specs amended (section 5), OD entry, work items, D33 and D36 closed as superseded | none | none (manager) | L |
| OQ1 | `RightsQ` in `kcore::sockbuf`, the ABI constants and flags (41.6), `rt` wrappers' signatures | OQ0 | Opus | M |
| OQ2 | The kernel carries rights: create flag, write, read, peek, hot gates, collector, SOCKET topic, kfuzz, SYSCALLS and INVARIANTS | OQ1 | **Fable**, census | H |
| OQ3 | `unixshim`: the stream rights rule as a pure model, hello and bundle handle counts | OQ1 | Opus | M |
| OQ4 | libc moves over; `fdbundle` version; `scm.c` tightened | OQ2, OQ3 | Opus | H |
| OQ5 | `netd` refuses a `RIGHTS` pair | OQ2 | Opus | L |
| OQ6 | Kernel deletions, ABI 42.0 | OQ4 | **Fable**, census | M |
| OQ7 | `unixd` holds no handles (2.7) | OQ4 | Opus | M |
| OQ8 | TEST-TOOLS, TESTING rows, shard lists, the closing commit | all | none (manager) | L |

In parallel: OQ2 with OQ3; then OQ4 with OQ5; then OQ6 with OQ7.

### Acceptance checks, written first

**OQ1** (host)
- `kcore/tests/sockrights_model.rs`: a random walk of writes with and without rights, reads of random sizes, peeks, aborts, against a reference list of `(position, span, id)`. Asserts: every record is delivered once, with the read that takes its first byte; no read crosses a span's end after taking a record; no read takes two; the ring refuses at 64 and `rights_wait` clears when a record leaves.
- Mutation: a `bound` that returns `max` fails it.

**OQ2**
- Host, `ksys/tests/socket_rights.rs`: the error order of both calls; a refused write leaves the handle in the table; a failed copy leaves the record; QUOTA with a full table takes nothing; a read without `RIGHTS` closes the object (its peer sees PEER_CLOSED).
- `kcore/tests/inflight_oracle.rs` gains the socket operations (IF1 after every step).
- `ksys/tests/collector_model.rs`: a socket queued in itself, and a pair whose ends hold each other, are freed; a socket a table still names is not.
- Shuttle and loom, in `read_commit_concurrency.rs`: two readers and a writer, each record once and never before its byte; a collector pass against a take-out.
- Negative controls (features, added to `os-models-host-controls-rest`): `fault-socket-rights-unbounded` (the bound ignored), `fault-socket-rights-no-shade` (the take-out's barrier skipped), `fault-socket-rights-on-abort` (an abort pops the record).
- `ksys/tests/allocfail.rs`: every allocation refused in turn.
- Suite (one boot to fail, one to pass): `a_socket_carries_a_handle_at_its_place_in_the_stream`. Also added: `a_plain_pair_refuses_rights`, `a_socket_queued_in_itself_through_its_own_rights_is_collected`, `rights_never_read_are_closed_with_the_end`, and rows in `the_vectored_socket_calls_answer_in_the_documented_order`.
- A work count: a plain pair's read and write take the same locks and the same number of takes as before (`sockbuf_work.rs`).

**OQ3** (host): `unixshim/tests/rights.rs` rewritten against a model socket with records: one reader, two readers, a short control buffer, a peek, a full ring. Mutation: rights delivered before their byte.

**OQ4**
- `libc/tests/c/scm.c`, on a Linux host first: `placement` asserts Linux's exact answers (`"123"` with the descriptor in one call, then `"45"`), and a new case sends 65 one-byte messages with a descriptor to a non-blocking socket and reads them all. Regenerate `scm.expected` on Linux; the engineer needs a Linux host or container, and says so if none is available.
- Suite: `a_c_program_passes_descriptors_over_unix_sockets_as_linux_does` and `a_c_program_uses_unix_sockets_as_linux_does` pass with no side channel; a new check that a stream receive is one kernel call (`debug_stat` call count, as the D32 cost checks do).
- `ctest epoll`, `pollmany`, `prefork`, `inherit`, `shareflags`, `msgs` unchanged and green.

**OQ5:** suite `netd_refuses_a_socket_pair_that_carries_rights`.

**OQ6:** the build is the check for the removals; the kfuzz generator and `abi-conformance` no longer name the flags; `os_boot_test.py:82` REQUIRED loses `channel_read_prefix_keeps_the_rest_queued`.

**OQ7**
- Suite `a_shared_description_sent_into_its_own_queue_is_collected`: a fresh socket shared by `fork`, connected by one holder (a `Commit` with a handle), sent into a queue only it reaches, every descriptor closed; `unixd_counts` reads zero records after a collector pass. Must fail before the change.
- `unixd_keeps_handles_and_refuses_what_is_not_theirs` is rewritten: the server's handle count does not rise on a `Commit`.
- A holder killed between take and park: the others get GONE and go on detached.

### What could go wrong at the epic gate

- **Smoke a** holds every AF_UNIX suite test. It gains about six. Measure it at the first checkpoint smoke and move the `ctest` ones to shard f if it nears 10 minutes; the lists are in `scripts/os_boot_test.py` and mirrored in `suite.rs:78424`.
- **Lists that name deleted things:** the REQUIRED list (`os_boot_test.py:82`), `os-models-host-controls-rest` (Makefile:638), the shuttle list (Makefile:786), `MIRI_KSYS_2` (Makefile:831), and `check_docs.py`'s test-name check of SYSCALLS.md. Each fails red, not silently.
- **The Linux oracle** runs only at the gate (`posix_tests.py --wait-self-test`, job host-rest-2). A wrong `scm.expected` shows there, not at the feature gate.
- **The census** is checked only at smoke; OQ2 and OQ6 run it before their PRs.
- **T411** (an intermittent `ctest epoll` failure in smoke b) is open and unrelated; it may show up and be blamed on this work.
- One checkpoint smoke after OQ4 is worth its cost: it is the first point where the whole path runs.

## 5. Draft amendments (not applied)

Each is appended, dated, with the usual permission paragraph naming the owner's words of 2026-12-26.

### S9-SPEC — "Amendment 2026-12-26 (fifth): a stream's rights travel in its socket; no side channel (OD464)"

> It changes items 10, 11, 12 and 13 of the amendment of 2026-12-20 (fourth).
>
> 1. **Item 10, the table.** "`connect`, stream" reads: `ConnSock` for the name's channel; then a socket pair made to carry rights, and one message `{hello, address}` with the listener's end. The connector pays for the pair. "`socketpair`, stream" reads: a socket pair made to carry rights.
> 2. **Item 11, streams.** The four bullets from "Streams: the bytes sent with the rights travel with them, in the side channel" to "Two processes writing one stream at once" are replaced by these.
>    - **The rights are queued in the socket, at the place of the first byte sent with them.** One `socket_writev` queues the bytes and the bundle's handle, or neither. A short write queues the rights with the bytes it took, and the rest follows as a write with none.
>    - **The receiver** makes one `socket_readv`. The call that takes the first byte sent with the rights returns them, and it ends at the last byte sent with them: it may begin with earlier bytes, and it never goes on into later ones. No call returns the rights of two sends. This is Linux's rule.
>    - A call with no room for the descriptors, or one that did not ask (`read`, `recv`), closes them; `recvmsg` sets `MSG_CTRUNC`.
>    - Two processes reading one stream may split its bytes, as on Linux; each byte and each bundle goes to one of them. Two processes writing at once each have their bytes and their rights queued together: rights are never early, late, lost or doubled.
>    - An end holds at most 64 bundles not yet received. A sender past that waits for WRITABLE, or gets `EAGAIN` with nothing sent.
>    - "`poll` watches READABLE of both channels. `FIONREAD` counts both. `MSG_PEEK` peeks both" reads: `poll` watches the socket. `FIONREAD` is the socket's count. `MSG_PEEK` returns the bytes and no descriptors; the rights stay for the read that takes their byte. A difference from Linux, which returns duplicates.
> 3. **Item 12, the `poll` table.** The row "AF_UNIX stream" reads: as a stream.
> 4. **Message sockets are unchanged:** the bundle's handle rides in the record's own message. The rule for every type is one: rights ride in the queue that carries their data.
> 5. **Section 8.3.** The stack also refuses a socket pair made to carry rights (`BadHandle`, the handle closed).

### S9-SPEC — "Amendment 2026-12-26 (sixth): `unixd`'s record holds no handles (OD465)"

> It changes items 1 and 5 of the amendment of 2026-12-26 (fourth).
>
> 1. Item 1's "The record holds the description's state and the handles that state made" reads: the record holds the description's state. **The handles that state made are kept in the queue of the record's own channel**, the end every holder holds, and nowhere in the daemon.
> 2. A holder reads them only while it holds the claim: it takes them, duplicates them, and gives them back before the claim ends.
> 3. So a description that is queued in a socket only it reaches is held by queues alone, and the kernel's collector frees it and its record.
> 4. A holder that dies between taking and giving back loses them: the record is then gone for every holder, which goes on as item 4 says.
> 5. Item 5's second limit ("a record that holds a socket's ends closes after the last holder, so a peer's end-of-file may come late") is deleted. The first limit stands.

### KERNEL-V1-SPEC — "Amendment 2026-12-26: a socket made for it carries handles in its stream (OD464)"

> It adds to sections 3.6 and 4.7 and to item 5 of the amendment of 2026-12-20 (third).
>
> 1. `socket_create(job, flags)`: with the flag RIGHTS both ends can hold **rights records**. The maker is charged for each end's room for them when the pair is made. A pair made without the flag never holds one, and a write that names a handle to it is NOT_SUPPORTED.
> 2. `socket_writev(socket, args, size, rights)`: with a handle, the call queues at least one byte and a record of the handle at that byte's position, or nothing. The handle needs TRANSFER and leaves the caller's table only if the call succeeds. An end holds at most 64 records; past that the write is SHOULD_WAIT and WRITABLE is low until one is read.
> 3. `socket_readv` with the flag RIGHTS returns the handle of the record whose first byte the read takes. Every read of such an end ends at the last byte written with the record it takes, so a read takes at most one. A read without the flag closes the handle. A peek moves none and reports that one is pending.
> 4. A record's handle is taken only after the copy to the caller succeeded. A destroyed end's records are closed with it.
> 5. **The collector** follows a socket end's records as it follows a channel's messages. A socket queued in itself is freed.
> 6. **In the syscall table:** `socket_create` gains flags, `socket_writev` a fourth argument, `socket_readv` a third result. The ABI major is raised.
> 7. **Invariants.** A record is delivered once, with its first byte, never before it. A record in a queue is an in-flight reference.

### S4-SPEC — "Amendment 2026-12-26 (third): a connected stream's bundle record carries one handle (OD464)"

> It changes the amendment of 2026-12-20 (second) and that of 2026-12-26 (second).
> The record of a connected AF_UNIX stream (role 3) carries **one** handle, its socket, where it carried two. The record's handle `R`, when bit 7 is set, is still the last. `fdbundle`'s `VERSION` is raised.

### USER-VIEW-SPEC and FS-SPEC

> USER-VIEW-SPEC, "Amendment 2026-12-26 (second)": `/svc/unix` keeps the state of a shared local socket and none of its handles (S9-SPEC, amendment 2026-12-26 (sixth)).
>
> FS-SPEC, "Amendment 2026-12-26 (second)": in section 7's list, `unixd` "keeps a record for each AF_UNIX description that two processes hold" gains: the record is state only; the handles are in the record's channel.

### SYSCALLS.md (changed in place, with the code)

- Header: 41.6 "rights records on socket ends"; 42.0 "PARTIAL, the token, PREFIX_FREE and UPTO removed".
- "Sockets": a paragraph on rights records (2.2 above); Rights line unchanged.
- `socket_create`: the flag, the charge, INVALID_ARGS.
- `socket_writev`: the fourth argument, its errors in order, the span.
- `socket_readv`: RIGHTS, the bound, the third result, PEEK's answer; the UPTO paragraph removed.
- `channel_read`: the PARTIAL, token and busy paragraphs removed (lines 2136 to 2170).
- The wake table (1964): the PREFIX_FREE row removed.

### INVARIANTS.md

- **H4** gains: "a rights record in a socket end owns its handle in the same way."
- **H7**: the D35 sentence is replaced by: "a socket read takes the rights record whose first byte it commits, in that commit; a read never takes a record before its byte, never two, and a failed copy leaves it."
- **IF1**: "the only references an object holds are its queue's entries" gains "(a channel's messages, a socket end's rights records)"; the list of steps that move the in-flight count gains the socket write's put and the socket commit's take-out.
- **SW1**: the barrier sentence names the socket's put and take-out.
- New **SR1**: "A plain socket pair never holds a rights record." Tests as in OQ2.

## 6. Migration order

1. OQ0: specs, OD, items.
2. OQ1: additive constants and the pure ring. Nothing uses them. ABI 41.6.
3. OQ2: the kernel accepts the new calls. The old path still works; libc is untouched. Both designs exist in the kernel, only one in use.
4. OQ3: the pure model beside the old one (new module, old tests still pass).
5. OQ4: libc, `fdbundle` and the hello move in one PR. They cannot move apart: two processes must agree on the bundle and the hello. Old `unixshim` side code and its tests go here.
6. OQ5: `netd`.
7. OQ6: the kernel's old flags go. ABI 42.0. Every binary is built from the tree, so no old binary meets the new kernel.
8. OQ7: `unixd`.
9. OQ8, then the epic gate.

Each step builds with warnings as errors and leaves its host tests green.

## 7. Risks, ranked

1. **The collector barrier on the new take-out and put.** A missed shade frees a live object. Mitigation: the in-flight oracle, the shuttle model with its negative control, a Fable review. I read the collector's design and the trait, not every line of `entries_out`.
2. **`ksys` full path.** I read `kcore` and `hot.rs`; I did not read `ksys/src/sockvec.rs`, `ksys/src/lib.rs` or `trap.rs` line by line. The table reserve and the deferred insert may need more helpers than estimated (KT13 forces `#[inline(never)]` steps).
3. **OQ4 is large** (libc, bundle, hello, C tests in one PR) because the wire formats must change together.
4. **`socket_create`'s second register and `socket_writev`'s fourth.** I assumed callers pass 0 there today. If any wrapper leaves a register unset, it shows as INVALID_ARGS; OQ1 checks `rt` and the suite's raw calls.
5. **The take-and-park in `unixd`.** It adds a claim to a read that today takes none, for a stale copy only. I did not verify that the CHANNEL topic lets the server read `R`'s queue length from its own end; if not, the holder reports the take on the claim channel.
6. **64 records.** A program that queues more than 64 single-descriptor messages before reading any blocks here and would not on Linux until roughly 300.
7. **Smoke a's time.**
8. **`WRITABLE` and `rights_wait`:** a plain writer may see WRITABLE low between a refused rights write and the next record read. It is exact for the refused writer.

## 8. Questions for the owner

1. **A read that does not ask for rights drops them** (Linux's `read()`), instead of failing. Recommended: drop. This is the one place the kernel closes a handle nobody asked it to.
2. **`MSG_PEEK` returns no descriptors** (Linux returns duplicates). Recommended: keep the difference; a bundle cannot be duplicated without sharing its queue.
3. **The cap of 64 unread bundles for each end.** Recommended: 64; 256 costs about 8 KiB for each end.
4. **ABI 42.0 at the removal**, although 41.1 to 41.5 never reached `main`. Recommended: 42.0, by the written rule.
5. **`unixd`: a holder killed inside the take-and-park loses the record for the other holders** (they go on detached). Recommended: accept, as (b) was accepted.
