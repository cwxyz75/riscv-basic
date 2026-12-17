---
id: AVR3
kind: slice
title: "async-vmo 3: rt's wrapper for read requests (rt::aread), a long read as a sequence of requests, and an ELF load that can be resumed"
area: libc
horizon: long
complexity: M
change_risk: M
epic: async-vmo
blocked_by: [AVR2]
refs: [AVR0, OD416, S4-SPEC, R-SPEC, LLIM3, T377]
---

**What.** The userspace half every server shares (S4-SPEC, amendment of 2026-12-16, item 4). It adds; AVR4 and AVR5 move the launcher
and the shell onto it and delete what it replaces. Paths below are as on `epic/libc-limits` at b3f52c60, which is on `main` by the time
this starts (AVR0).

## Design

1. **`rt::sys`**: `vmo_read_async`, `vmo_read_result` (the raw calls), beside `vmo_read`.
2. **`rt::aread::Request`**: owns the handle; `start(vmo, offset, len, job) -> Result<Request, i32>`; `handle()` for binding;
   `result(&mut [u8]) -> Poll` (`Pending`, `Ready(Ok(n))`, `Ready(Err(outcome))`); `Drop` closes the handle, which is the cancel. No
   `Clone`, no way to leak the handle.
3. **The sequencer, pure and host-tested** (in `svc`, which already holds the service runtime's pure core; `no_std`,
   `forbid(unsafe_code)`): `svc::aread::Plan` turns "read `[offset, offset + len)`" into requests of at most `MAX_MSG_BYTES`, **one
   outstanding at a time** (a request waits for one page at a time in the kernel, and one at a time bounds what a client is charged to
   one buffer), and says after each completion: issue the next, done, or failed with the outcome. It allocates nothing after `new`.
4. **`rt::aread::Reader`**: drives a `Plan` over `Request`s into a sink: `ToVec` (a `Vec` reserved fallibly up front) or `ToVmo`
   (a `vmo_write` to a VMO the caller made itself, at an offset). `start(...)`, `handle()` (the current request's, to bind under the
   caller's key), `advance() -> Poll<Result<(), i32>>` called when the bound key fires (it takes the result, feeds the sink, starts the
   next request and reports whether the handle to bind changed). Dropping it cancels.
5. **Binding.** With `rt::service`: `Core::port()` and a server key (top bit set, as today's `TASK` keys); the completion arrives in
   `Service::other_event(key, observed)`, which needs no change (the completion is a signal, not a payload). A request is bound
   ONESHOT for READABLE. A helper `Core::bind_read(&Reader, key)` does the bind and the re-bind after `advance`.
6. **A resumable ELF load.** `rt::spawn` loads through the synchronous `Source::read`. Split it into (a) the pure plan, which exists
   (header and program headers validated, the segments and their VMOs decided) and (b) a list of **reads** the plan asks for, each
   `(image offset, length, sink)`: first the header and the program header table `ToVec`, then per segment a `ToVmo` into the segment's
   VMO. `rt::spawn::Load` is the state machine: `Load::start(image, job, ...)`, `handle()`, `advance()`; between two reads it does what
   `spawn_exact` does today between two `Source::read`s (make the VMOs, map, build the stack), none of which waits on the image. The
   one-shot `spawn_*` functions that read a **trusted** image (the boot image, init's and the tests' starts) keep `Source` and
   `vmo_read_retrying`; they do not go through `Load`.
7. **Tables.** A server keeps its `Reader`s and `Load`s in a map by key (`BTreeMap`, or the slot table it already has for parked
   connections): found by the key the port reports, removed by key. No list of requests is walked.

## Acceptance check (written first)

1. Host, `svc/tests/aread_plan.rs`: for seeded offsets and lengths (0 to 9 MiB), the requests cover the range exactly once, in order,
   each at most `MAX_MSG_BYTES`, one outstanding; a failure at any request ends the plan with that outcome and no further request.
   Step count: the work of `advance` does not depend on the length (two lengths, 64 KiB and 8 MiB, same bound per call).
2. Host, the resumable load against the one-shot loader: for every test image the repo's loader tests use, `Load` driven by a fake
   that completes reads one at a time yields the same segments, protections, entry and stack as `spawn_exact`'s plan; a bad header
   fails with the same error; a failure of any read ends the load with nothing left mapped or allocated (the fake counts).
3. Suite, `a_long_read_is_a_sequence_of_requests`: a 1 MiB pager VMO the test supplies a page at a time out of order; a `Reader::ToVec`
   on a port yields the right bytes; the test thread never blocks in `vmo_read`; dropping a second `Reader` mid-way returns the job's
   ledger to where it was.
4. Mutation checks: let the plan issue two requests at once (the host test); skip the re-bind after `advance` (the suite test stalls:
   the harness's diagnostic names the unbound request through the READ_REQUEST topic).

## Documents in the same PR

TEST-TOOLS (the new tests). `rt`'s module docs. No kernel document.

## Review and gates

Default review. No kernel code, no lock census.
