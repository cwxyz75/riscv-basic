---
id: STR8
kind: slice
title: "fsd and memfsd share one request handler: a fileserver crate owns the file protocol, and each server supplies a backend"
area: fs
horizon: long
complexity: M
change_risk: M
epic: streams
blocked_by: [FA5]
refs: [STR0, T114, FA6, FA7, S4-SPEC]
---

## Today

`open`, `stat_reply`, `send`, `encode_reply`, `send_status`, `add_conn`, `link_on_path` and most arms of `handle_request` are near copies in
`init/src/bin/fsd.rs` and `init/src/bin/memfsd.rs` (T114 (1)). STR9, STR10, STR13 and SKT6 each change those arms.

Real differences: fsd suspends a request on a cache miss and runs it again; it stamps times from its clock, reads ahead and forwards opens.
memfsd has owners and boot-image files. ATTR_LIST, QUERY and MAKE_INDEX exist in fsd only.

## The change

1. A crate `fileserver/` (`no_std`, `forbid(unsafe_code)`, allocation only through `falloc`) with `Server<B: Backend>` holding the connection
   table and the whole request match: decode, rights check, dispatch, reply by reply id.
2. `trait Backend`: `lookup`, `create`, `unlink`, `rename`, `mkdir`, `symlink`, `readlink`, `read_dir` (a visitor), attributes, `stat`, `set_size`,
   `sync`, `open_data(node, mode)` (what OPEN hands out), and two hooks: `before_reply() -> Outcome` and `changed(node)`.
3. **Suspension.** `Outcome::Suspend(token)` parks the request in the server's table under the connection; `Server::resume(token)` runs it again
   when the backend's event comes. The backend looks parked requests up by token. Replace `Suspended::any_ready`'s walk over all of them (`doofs/src/bcache.rs`) with a ready list filled by the completion that makes one ready.
4. Optional operations have default bodies that answer NOT_SUPPORTED.
5. Replace `file_vmo`'s linear search of image files (`memfsd.rs:803`) with a map by node.
6. Move memfsd first, then fsd. No wire change and no behaviour change in this ticket.

## Acceptance

- **Host:** `fileserver/tests/protocol.rs` runs every operation, right and error against an in-memory backend, from one table. The table is
  written from S4-SPEC 7 and `FILE-STATUS.md`, not from the code, and run against both servers' old behaviour first.
- **Host:** 1,000 parked requests: one completion examines one request.
- Both servers' `handle_request` bodies are gone: no file-protocol `op::` match outside the crate but procd's and devd's.
- The existing memfsd, fsd and differential tests pass unchanged. Default review.
