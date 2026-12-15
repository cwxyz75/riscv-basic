---
id: KLIM6
kind: slice
title: "A channel end's queue has a byte capacity its reader sets (channel_set_capacity, the CHANNEL topic), the queue in maps with a txid index; 253 handles per message"
area: ipc
horizon: long
complexity: H
change_risk: H
epic: kernel-limits
blocked_by: [KLIM9]
refs: [KLIM0, OD406, OD407, OF3, OD266, OD269, OD388, WOB1, CALL1, T257, KERNEL-V1-SPEC, NET-DESIGN, docs/reference/CONCURRENCY.md]
---

**What.** OD407 (6).
- **The count goes.** A channel end no longer holds at most 128 messages and 256 KiB. Its inbound queue has a byte capacity, counted in
  the per-message cost the job is already charged.
- **The capacity is settable.** The default is Linux's `net.core.rmem_default` (212,992 bytes), and the end's reader may set it
  (`channel_set_capacity`, SO_RCVBUF's meaning).
- **The charge stays per message**, to the receiving end's job (`IpcBytes`), as today: setting a capacity charges nothing. This differs
  from K2's sockets (OD388), whose capacity is charged up front. A channel's queue holds messages with handles that are charged at the
  write already, so an up-front charge would count them twice.
- **The queue scales.** It moves into maps, and a txid read finds its message by an index.
- **253 handles per message**, Linux's `SCM_MAX_FD`. libc's LLIM3 caps a startup message at 252, because the launch request carries the
  image VMO too.

**Blocked by KLIM9** only for the topic number: MACHINE is topic 7 and CHANNEL is topic 8.

## Today

**The limits.** `MAX_QUEUED_MSGS = 128` and `MAX_QUEUED_BYTES = 256 KiB` (`abi/src/lib.rs:1140-1142`) are used only in
`kcore/src/ipc.rs`:
- `has_room_for` (`:100-103`);
- `writable()`, which is room for one `MAX_MSG_BYTES` message (`:108-116`);
- the exception channel's reserved room (`:1677-1716`, `queue_room_bytes(MAX_QUEUED_MSGS)`, T257);
- `admit_message` (`:2509-2543`), SHOULD_WAIT at `:2517`;
- the WRITABLE signal (`:3158-3169`).

**The charge.** `Message::cost()` is the bytes, plus `MSG_OVERHEAD` of 64, plus the handles (`:45`, `:80`). It is charged as `IpcBytes`
to the **receiving** end's job (`:2419`, `:2531`), and to the system meter (`:2528`).

**The queue** is a `VecDeque<Message>` (`:122`), one contiguous block, so a large queue would break HP1's 64 KiB blocks.
- `pick` scans it linearly for a txid (`:2604-2616`).
- `pick_at` searches by serial only when a call waits (`:2619-2629`).
- `channel_has_txid` scans (`:3084-3089`).

**Handles per message.** `MAX_MSG_HANDLES = 64` (`abi/src/lib.rs:1139`), used in:
- `kcore/src/ipc_hot.rs:149,194,840-843`;
- `kcore/src/observe.rs:43,505-507`;
- as the size of service read buffers: `devmgr.rs:1512`, `blkd.rs:671`, `rngd.rs:359`, `clockd.rs:217`, `netd.rs:2084`.

**A count that the queue size does not bound.** `kcore/src/object.rs:526-530`: `LENT_BITS 24`. It counts the messages lent out per
end to **reads in progress** (`ipc::hot::OnceRead`, at most one per reading thread, `object.rs:484`), not the messages queued. A larger
queue therefore leaves it unchanged.

**The call shape.** There is no property or option syscall. `channel_create(job)` reads only `a0` (`kernel/src/user/hot.rs:1978`,
`rt/src/lib.rs:485`).

**Documents.**
- KERNEL-V1-SPEC 2.5 (`:111-112`) and NET-DESIGN `:20`.
- SYSCALLS.md: `:210-212`, `:276-277`, `:1751-1758`.

**Tests.**
- `kcore/tests/channel_model.rs:21-24, 96, 105-135`.
- `kcore/tests/ipc_model.rs:93, 188, 516, 609, 680, 878, 1094-1098, 1407-1476`.
- `ksys/tests/pager_calls.rs:460-469, 548-551`.
- Suite:
  - `a_writable_channel_takes_a_maximum_message` (`:25429`: literals 65536 three times, and `0..128`);
  - `user_memory_is_refused_before_the_kernel_runs_dry` (`:51430-51432`, "256 KiB a channel");
  - the `0..128` loops at `:26003` and `:26211`.

`SOCKET_BUFFER` (64 KiB) belongs to K2 (OD387, OD388; T364), not to this ticket.

## The design

### 1. A capacity per end

- `Channel` gains `capacity: usize`: the inbound queue's limit in **cost bytes**, the same `Message::cost` the job is charged.
- The default is `abi::limits::CHANNEL_CAPACITY_DEFAULT = 212_992`. The figure now includes the 64-byte overhead and the handles.
- Delete `MAX_QUEUED_MSGS` and `MAX_QUEUED_BYTES`. The overhead in `cost` bounds the count: at most `capacity / 64` messages.

### 2. The room rule and WRITABLE

- `has_room_for(len)` is `queued_cost + held_cost + cost(len) <= capacity`.
- **WRITABLE** (OF3, OD269) is "room for a message of `min(MAX_MSG_BYTES, capacity - MSG_OVERHEAD)` bytes with no handles", so a small
  capacity still raises it.
- A message with `cost(len) > capacity` can never be queued: the write answers TOO_BIG. When only the current queue is in the way,
  the answer stays SHOULD_WAIT.

### 3. A new call: `channel_set_capacity(channel, bytes) -> status`

This is a minor ABI bump.
- It sets **this end's inbound** capacity, the meaning of SO_RCVBUF.
- **Right:** READ on the end. The reader owns the queue it pays for.
- **Range:** `bytes` at least `MSG_OVERHEAD + 1`; below that is INVALID_ARGS.
  - There is **no maximum of its own**, as with T364's sockets. What bounds a queue is the job's IPC bytes: a write past the receiving
    job's `IpcBytes` limit is QUOTA, and past the system meter (RAM/32) NO_MEMORY.
  - A capacity is not charged when it is set, so `channel_set_capacity` itself never answers QUOTA. The QUOTA comes at the write that
    would pass the job's allowance. A socket's capacity is charged when set (OD388), so for T364 the QUOTA comes at
    `socket_set_capacity`. That is the one difference between the two shapes, and it follows from the two charging models.
  - No figure needs representing: `capacity` is a `usize`, and `LENT_BITS` counts reads in progress, not queued messages.
- Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (no READ); INVALID_ARGS.
- **Lowering below what is queued** is allowed. Writes then see SHOULD_WAIT until the queue drains, and WRITABLE is evaluated again in
  the same take. This differs from K2's BAD_STATE, because a channel's capacity charges nothing up front.
- **Shape and placement.**
  - The shape mirrors K2's `socket_set_capacity(handle, bytes)` (T364): the same arguments, READ on the end, INVALID_ARGS below the
    minimum, and no maximum of its own. The two must keep that shape.
  - `channel_create` is unchanged: its `a1` to `a5` are not checked today, so reusing them would silently change callers that pass
    garbage.
  - Not a creating call. It is classified in `ksys/tests/create_calls.rs` as one that creates nothing.

### 4. `object_get_info`'s CHANNEL topic (topic 8)

- **Record:** `queued_cost`, `queued_messages`, `capacity` (3 words).
- **Rights:** INSPECT on the end, which a channel's default rights already include (`abi/src/lib.rs:332-340`).
- This is what `FIONREAD` and `getsockopt(SO_RCVBUF)` read for a channel socket in libc. It mirrors K3's planned SOCKET topic.

### 5. The queue scales

- `queue: VecDeque<Message>` becomes `queue: fmap::FMap<u64 /*serial*/, Message>`. Serials rise along the queue, so the oldest message
  is the first key, and `pick_at` is a lookup. `FMap`'s blocks are HP1-sized and its removal never allocates.
- Add `by_txid: fmap::FMap<(u32, u64), ()>` (txid, serial) for every message of at least 4 bytes.
- `admit_message` reserves one entry in each map before the charge. If it cannot, it answers NO_MEMORY with nothing changed.
- `pick(Some(txid))` is the first `(txid, *)` whose message is not held. Held messages are at most the readers in progress, so the skip
  is bounded by the harts.
- `pick(None)` is the first key that is not held, with the same bound.
- `channel_has_txid` is a range lookup.
- `MSG_OVERHEAD` (`ipc.rs:45`) is derived again to include the two `fmap::entry_bytes`; `kcore/tests/record_bytes.rs` holds the
  bound. If it rises above 64, the default capacity stays 212,992 and the arithmetic follows the new overhead.

### 6. Exception channels

`:1677-1716` reserve room for `EXC_QUEUE_MSGS = 128` exception messages, named as such. This is room the kernel promises for its own
messages (T257): a kernel design figure, not a limit on users.

### 7. `MAX_MSG_HANDLES` goes from 64 to 253

- It is a bound on one call's work (KW1: the handles moved by one write) and a wire figure.
- The services' read buffers that it sizes grow to 2 KiB of `u64` on the stack. Check each service's stack bound (KT13); a service whose
  bound is exceeded keeps the buffer in a `static` or its heap.
- `observe.rs` and `ipc_hot.rs` follow the constant.
- `MAX_MSG_BYTES` stays 64 KiB. Linux has no figure for a framed channel message, and 64 KiB is the run cache's top order
  (`kcore/src/runcache.rs:16`).

## Acceptance check (written first)

**Host, `kcore/tests/channel_model.rs`:**
- `capacity_bounds_queued_cost`: set 1 MiB, queue 16 messages of 64 KiB, and the 17th is SHOULD_WAIT. Today there is no such call.
- `small_capacity_still_raises_writable`: at a capacity of 4,096.
- `a_message_larger_than_the_capacity_is_too_big`.
- `thousands_of_small_messages_queue`: 10,000 messages of 8 bytes at a capacity of 1 MiB. Today the 129th is SHOULD_WAIT.

**Host, `kcore/tests/ipc_model.rs`:**
- The random model gains `set_capacity`.
- `read_txid_finds_its_message_without_a_scan`: with 100,000 messages queued, a txid read touches at most `2·log2(n)` entries. Today it is
  linear.
- `a_message_of_253_handles_moves`: today it is TOO_BIG at 65.

**Suite:**
- `a_channel_capacity_is_set_and_charged_per_message`: set 4 MiB in a job whose `IpcBytes` limit is 1 MiB. The writes answer QUOTA
  near 1 MiB queued, not SHOULD_WAIT, and the CHANNEL topic reports the capacity and the queue.
- `channel_set_capacity_checks_its_arguments`: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED without READ, and INVALID_ARGS.
- `a_writable_channel_takes_a_maximum_message`: rewritten for the default capacity.

**Goldens and conformance:**
- `init/src/bin/abi_conformance.rs` covers the new call and topic.
- The `libsys/symbols-v1.txt` golden.
- `kfuzz-gen/src/lib.rs` (`:128, 215, 227, 414, 445`).

## Tests and documents to update in the same PR

- Every test listed under Today.
- **SYSCALLS.md:**
  - "Limits" (`:210-212`).
  - The work column for `channel_read`/`channel_read_txid` (`:276-277`): `capped(MAX_QUEUED_MSGS)` becomes `capped(harts)` for the
    skip, plus a logarithm of the queue.
  - `channel_write` (`:1751-1758`).
  - A new `### channel_set_capacity` section, its table row and Index row, and the Versioning note (a minor bump).
  - The CHANNEL topic's row.
- **INVARIANTS:** the IPC rows on WRITABLE (OD269).
- **The places a new call touches:**
  - `abi`'s `syscalls!` (`abi/src/lib.rs:1279-1490`);
  - `ksys/src/lib.rs:344, 438, 464`;
  - `kernel/src/user/trap.rs`'s classification lists (`:2418, 2512, 2592, 2635, 2944, 2973`);
  - the `rt/src/lib.rs` wrapper.

## Review and gates

Fable review, in its own PR. Lock census: **yes**, for a new call path under the end's `OBJ`. Size: 1,100-1,600 lines.
