---
id: IPK2
kind: slice
title: "Kernel: socket data lives in pages paid for by the socket maker, one reserved per end, so an empty socket always takes a write and WRITABLE is exact; capacity is settable and a small write can be all or nothing"
area: ipc
horizon: long
complexity: H
change_risk: H
epic: ipc-kernel
blocked_by: [DSC0]
refs: [IPK0, OD388, OD406, OD425, OD429, T364, Q-PIPEWRITE, KERNEL-V1-SPEC, INVARIANTS, SYSCALLS, OD454]
---

## Today

- `SocketEnd.buf` is one `VecDeque<u8>` (`kcore/src/ipc.rs:470-483`). It doubles and copies **under the pair's locks** (`socket_put`), and a read copies up to 64 KiB under `OBJ` (`claimed_stream_in`).
- A write stages into the heap before any lock (`hot.rs:577`). Its charge is bytes of `IpcBytes` on the receiving end's job and on the system cap. `socket_room` (:4583) calls `Jobs::room`, which walks every hart's cells and is documented as not for a hot path.
- OD425: a refusal with unread bytes is SHOULD_WAIT and sets `room_refused`; with nothing unread it is QUOTA or NO_MEMORY.

## The change

1. **Pages.** The buffer is a deque of `Page { block, start, len }`, where a block is a 4,096-byte heap allocation: one frame from the hart's run cache, inside the machine's commit already. Charge the maker's job **4,096 kernel bytes a page** (`Resource::KernelBytes`, stocked per hart).
   Do not use `Jobs::charge_frames`: it writes a global counter. `IpcBytes` is no longer charged for sockets, and the system cap is not touched.
2. **The reserve.** `socket_create` makes and charges one page for each end, with the object. `record_bytes` returns it, so destruction credits it. It is the last page a read gives back.
3. **A write:**
   1. before locks: small writes stage on the stack or in a slab buffer; larger ones into pages, charging each page as it is taken and stopping at the first refusal;
   2. under the pair: fill the tail page, then link staged pages (at most 17 moves). With no charged page, an empty end uses its reserve;
   3. after: give back unused pages and their charge.
   - If staging gets nothing and the end's reserve is free, the writer claims the reserve under the pair (one bit, O(1)), copies up to 4,096 bytes into it with no lock held, and links it under the pair. A reader sees none of those bytes until then; a second writer finds the reserve claimed and stages or waits as usual; a writer that dies holding the claim gives it back in its unwind. **It never waits for a server with the claim** (CONCURRENCY rule 4): if a page of the caller's buffer has to be fetched, it gives the reserve back, waits, and begins again. So a write of up to `PIPE_BUF` bytes to an empty socket, ATOMIC or not, succeeds even when the heap is out (OD440).
4. **Refusals.** With unread bytes: SHOULD_WAIT. With none, the reserve takes it. So QUOTA is no longer an answer of `socket_write`.
5. **A read** claims pages, copies with no lock held, and commits by unlinking at most 17 pages, freed after the locks.
6. **WRITABLE** becomes "`room >= need`":
   - `room` is what a write can count on: the tail page's free bytes, the reserve if it is free, and, **unless `charge_refused` is set**, the pages not yet taken up to capacity;
   - a write refused for a charge or for the heap sets `charge_refused`; a read that gives back a page clears it. Without this flag a job at its limit with a half-full buffer would see WRITABLE up and SHOULD_WAIT in turn, and spin;
   - `need: u32` is 1, or the size of an all-or-nothing write that was refused; it returns to 1 **once `room` reaches it**, not on any read.
   The two replace `room_refused`.
7. **All or nothing:** `socket_write` gains flags; `ATOMIC` with at most 4,096 bytes queues all or answers SHOULD_WAIT and queues nothing; with more it is INVALID_ARGS. `PIPE_BUF` is 4,096. The one failure left is NO_MEMORY for a write that needs more than the reserve and the pages already held, when the machine's heap has no page to stage in, as Linux's pipe write fails with ENOMEM. Capacity rounds **up** to a whole page.
8. **`socket_set_capacity(handle, bytes)`**, for the end's own inbound data, READ on the end: at least 4,096, rounded to a page, no maximum. Below what is queued is allowed, as for channels: nothing is lost and WRITABLE stays low until it drains. `SOCKET_BUFFER` splits into `SOCKET_CAPACITY_DEFAULT` and `SOCKET_IO_MAX`, both 64 KiB.
9. **Destruction** frees pages in slices: `shell_units` and `shed` for sockets, as channels have (:1347-1370).

A run of mixed tiny and page-sized writes can hold about twice its bytes in pages. The charge is for real pages; say so in SYSCALLS.md.

## Acceptance

- **Host, model** (`socket_port_model.rs` rewritten): bytes and order against a reference; WRITABLE equals "a write of `need` would fit" after every step; charges equal pages; with the job at its limit and the buffer half full, a writer is told once and woken once per page read.
- **Host, work count** (written first, fails today): bytes copied and pages moved under the locks per call are the same at capacities of 64 KiB and 16 MiB with the queue nearly full.
- **Host, allocation failure:** refuse each allocation in turn: an empty socket always takes an ordinary write.
- **Suite:** `a_writer_whose_buffer_waits_for_a_pager_does_not_hold_the_reserve`: with the heap refused, another writer to the same empty socket finishes meanwhile.
- **Loom:** two writers and a reader around an `ATOMIC` refusal: no torn record and no lost raise. Negative control: clear `need` on any read.
- **Suite:** `an_empty_socket_takes_a_write_at_a_spent_quota`, `a_pipe_write_of_pipe_buf_never_interleaves`, `a_capacity_of_one_mebibyte_is_filled_and_drained`, `a_pair_at_the_jobs_limit_is_refused_at_creation`. Rewrite NR14's tests, `socket_memory_is_bounded` and NET14 and NET15's.
- Q-PIPEWRITE is answered by OD429: close it. Census boot. **Fable review**, Opus re-review of the write path.
