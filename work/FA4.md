---
id: FA4
kind: slice
title: "svc and proto (all but proto::net) on falloc: tables on FMap and FVec, encoders write into a reserved buffer, the heap probes (Room, tree_ask) go; names, console and the small shared crates follow"
area: ipc
horizon: long
complexity: H
change_risk: M
epic: falloc-core
blocked_by: [FA1, CALL4]
refs: [FA0, FA1, OD422, QDEF0, D20, NLIM2]
---

## Today (research of 2026-12-17)

- **`proto`** has 8,196 lines and links alloc. It has about 235 `Vec` uses and 79 public functions returning `Vec`, `String` or `Box`:
  every `encode_*`.
  - `try_encode_reply` exists for blk, memd and random (QDEF0, D20).
  - `proto::file::push_entry` (`file.rs:567`) already appends one entry into a buffer; procd and registryd use it.
  - `proto::tty` holds consoled's buffers. They go to FA8.
  - `file::split_path` returns `Vec<&[u8]>` (≤ 32 components, `file.rs:512`).
  - **The kernel uses proto** (startup, console, file, spawn, net), and so do oslibc, doofs, memfs and shell-core.
- **`svc`** has 2,338 lines.
  - Its tables are `BTreeMap` and `Vec`.
  - `Room`, `room_blocks` and `tree_ask` (`svc/src/room.rs`) ask the heap before an infallible insert. That is the probe FA0 removes.
  - It has its own `NoMemory`.
  - Its tests have `NoNodes` and `NthBlock` probe injection (`svc/tests/node_asks.rs`), a random-refusal model (`svc/tests/model.rs`)
    and a counting allocator (`svc/tests/conns.rs`).
  - The id tables (`ids.rs`, `IdTable`, `Standalone`) are deleted by CALL4 in the no-retry epic. Do not convert them: if CALL4 has not
    landed, leave `ids.rs` for it, and note it on the not-yet list.
- **Small crates in the daemons' closure that link alloc:** `names` (no: it is alloc-free), `console` (alloc-free), `mounts`,
  `shell-core`, `data`, `profile`, `supervise`, `pcicore`, `virtio`, `clockmodel` (alloc-free), `rngcore` (alloc-free), `iommucore`
  (through kcore until FA3).

## The change

1. **svc**:
   - `Accounts`, `Conns`, `Directory` (keyed by name: `FMap<FVec<u8>, _>`), `Pipeline`, `Posted`, `WaitQ` and `Watch` move onto falloc
     types. Each insert reserves first, and removal does not allocate.
   - Replace `NoMemory` with `falloc::NoMemory`.
   - **Delete `Room`, `room_blocks` and `tree_ask`** once no caller is left. Callers outside svc (netcore, netd, procd, memd,
     registryd) move in their own tickets. Until then keep the probe API with a `#[deprecated]` note, and list it on the not-yet list.
   - The tests that injected at the probe (`node_asks.rs`, `model.rs`) move to `failalloc`'s N-th-failure sweep, which tests the real
     allocations.
2. **proto** (every module except `net` and `netledger`, which are FA10's):
   - **Encoders write into a reserved buffer.** Each `encode_*` becomes `encode_*_into(&mut FVec<u8>, ..) -> Result<(), NoMemory>`.
     It reserves the message's exact size once, then writes. `push_entry` is the model.
   - Keep a thin `encode_*` returning `FVec<u8>` for callers that want a new buffer.
   - **Decoders** that return `Vec` (role lists, entry lists) become iterators over the borrowed message, or decode into a
     caller-reserved `FVec`.
   - `split_path` returns a fixed `[&[u8]; 32]` with a length, or an iterator.
   - The kernel's uses of proto (startup, console, file, spawn) move to the new forms. The kernel can use falloc types; check each
     kernel call site in the same PR.
   - `proto::tty` is left to FA8, and listed.
3. **The small crates:**
   - `mounts`, `shell-core`, `data`, `profile`, `supervise`, `pcicore` and `virtio` on falloc.
   - `virtio::VectorMap.queues` becomes a fixed array, sized by the device's queue count limit.
   - `profile` and `data` serve sessiond (FA9). If their conversion is large, it moves to FA9, with a line on the not-yet list.
4. **oslibc, doofs, memfs and shell-core**, as proto's consumers: adapt their calls, with no behaviour change. FA6 and FA7 convert
   memfs and doofs themselves.

## Acceptance

- `svc` and `proto` (except `net` and `netledger`) leave the not-yet list. The check confirms they link no alloc.
- **Host:** `failalloc` sweeps.
  - For every svc table operation: NO_MEMORY, and the table is unchanged.
  - For a sample of proto encoders (one per protocol): NO_MEMORY, and the buffer is unchanged.
  - `svc/tests/model.rs` runs on the real allocator with failure injected at random.
- The kernel builds, and its tests pass.
- `proto/tests/fallible_replies.rs` passes on the new forms.
