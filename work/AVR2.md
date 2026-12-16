---
id: AVR2
kind: slice
title: "async-vmo 2: the read request: vmo_read_async, vmo_read_result, cancel by close; the kernel runs the read in steps; charged to the job named; models of cancel against completion"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: async-vmo
blocked_by: [AVR1]
refs: [AVR0, OD416, OD406, OD161, OD192, OD259, OD284, OD415, KERNEL-V1-SPEC, CONCURRENCY, INVARIANTS, SYSCALLS, T324, T354]
---

**What.** The kernel object and the two calls of KERNEL-V1-SPEC's second amendment of 2026-12-16 (read it first; it is the contract,
and OD416 records why each alternative was rejected). This item is the kernel only; nothing in userspace uses it but the tests.

## Design

1. **The object.** `KObj::ReadRequest`. Its handle is made with WAIT and READ only: `handle_duplicate` and a transfer in a message are
   refused by the rights that exist (no new check). Its body, under its own `OBJ`: the signal READABLE and the outcome. Its record
   (allocated at the call, never moved): the `VmoRef`, offset, length, cursor, the buffer, the waiter node AVR1's index links (key and
   links written only under the pager's `OBJ`), the pager it is registered with, the job use it is charged to, and the **state word**.
2. **The state word** (one atomic; AR1): `REGISTERED` (linked in a pager's index; owned by that pager's lock), `STEPPING` (unlinked;
   owned by the one thread running a step), `COMPLETE`, each with a `CLOSED` bit. Moves, all compare-and-swap:
   - an ender, under the pager's `OBJ`, unlinks the node and moves `REGISTERED -> STEPPING`; outside the lock it runs the step;
   - a step that must wait links the node under the next pager's `OBJ` and moves `STEPPING -> REGISTERED` in that hold; a step that
     finishes stores the outcome, moves `STEPPING -> COMPLETE`, then raises READABLE under the request's `OBJ` and makes the wakes
     after it;
   - a close sets `CLOSED`. If it found `REGISTERED` it takes that pager's `OBJ`, and if the node is still linked unlinks it (passing
     the page's request on as a thread's cancel does) and frees; if an ender got there first the word is `STEPPING`. If it found
     `STEPPING` it returns: the stepper sees `CLOSED` at its next move and frees instead. If `COMPLETE` it frees.
   - "frees" is one function: credit the charge, drop the job use, free the buffer and the record, once.
   Nobody waits for the word and nobody spins on it: it hands ownership over, it is not a lock (CONCURRENCY rule 5; OD416 (4)). A
   stepper that finds `CLOSED` must not raise the signal: the object is gone.
3. **A step** (`ksys::aread::step`, no lock held between sections, at most the request's 16 pages of work, KW1): from the cursor, for
   each page: present, copy the covered bytes into the buffer (under the locks `vmo_read`'s kernel copy holds today, a page a section);
   absent with a pager (the client's, or the swap area's for a page out on swap): take that pager's `OBJ`, look again under the family's
   `VMO`, and link (AVR1's `link`; the request is written by `pager_flush` after the hold) or, if it came meanwhile, go on; a state that
   ends the read (item 8 of the amendment): finish with that outcome. A page a mapping walk holds off (`Fenced`) is waited for as
   `vmo_read` waits (bounded, lending priority, OD284), in whichever thread runs the step.
4. **Who runs steps.** `vmo_read_async` runs the first. Every ender of AVR1's index (`pager_supply`'s finish, `pager_fail`, the swap
   answer, `pager_shrunk`, `pager_destroyed`, `pager_died`) gets, beside the threads to wake, the requests it unlinked (already
   `STEPPING`), and steps each after letting go, a batch of `BATCH` with a preemption point between batches. The supplier of a page is
   the client's pager or `memd`: the copy is charged to who made the read wait.
5. **Swap.** A read of a swapped-out page that cannot start for want of a frame or a window page is driven today by the waiting
   thread's tick (`swap_pass`, T324). A request has no tick: the step that registers runs the one pass a thread's wait runs, and after
   that the request advances on the swap path's own events (an answer, a write-out that frees room: `pager_flush` at each, as the
   answer path does now). **The PR lists, for each state in which a swap read is unsent, the event that ends it**; a state with nothing
   in flight and no frame is real exhaustion and ends the request NO_MEMORY. If a state has neither an event nor that meaning, stop
   that part and write it up as a spec problem (engineer.md); do not add a timer.
6. **The calls.**
   - `vmo_read_async(vmo, offset, length, job) -> status, request`. Errors in order: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED (READ on the
     VMO; then `job`: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED for no MANAGE or a creation policy that denies read requests, a new
     `abi::deny` bit); INVALID_ARGS (`length` 0, or the range outside the VMO); TOO_BIG (over `MAX_MSG_BYTES`); QUOTA (the handle
     table, the job's objects, kernel bytes or queued data); NO_MEMORY. Nothing made on an error. Work class `capped(MAX_MSG_BYTES)`;
     it has no blocking point but the `Fenced` wait. Linearised at the handle lookup as `vmo_read` is (P1).
   - `vmo_read_result(request, buffer, capacity) -> status, outcome, actual`. BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED (READ);
     SHOULD_WAIT (not complete); BUFFER_TOO_SMALL (`capacity` below the length, when the outcome is OK); INVALID_ARGS (the buffer).
     Copies out with no lock held (OD161: nothing is taken, so a failed copy changes nothing). `outcome` is the read's; `actual` the
     length, or 0 for a failed read.
   - `handle_close` on a request is the cancel: the full path's destroy (the hot close hands it over, as any object that is not
     simple).
   - `object_get_info`: HANDLE_BASIC and a READ_REQUEST topic (state, offset, length, the page waited for) for diagnostics and tests.
   - Both calls are entries of `abi::syscall::TABLE` with work classes; the ABI version is bumped once (OD255); the system library and
     `libsys` gain the stubs.
7. **Charge** (`kcore`'s ledger, no lock): the record as kernel bytes and the buffer (the length rounded to the allocator's class) as
   queued data, both to the named job, charged before anything is linked and credited by the one free. No count anywhere. The buffer
   is kernel heap, never a VMO's page, so it is never swapped and a step never waits for it.
8. **Lookups.** A request is reached only by its handle (the caller), by its own node (an ender) or by the record pointer the object
   holds: no table of requests exists, per VMO, per process or global. A VMO's destruction and shrink reach its requests through the
   pager index's key range (AVR1). A request on a VMO with no pager never waits, so it is never registered anywhere.

## Acceptance check (written first)

1. Host, `kcore/tests/aread_model.rs`: seeded runs of create, supply, fail, shrink, destroy VMO, pager death, close and result against
   a reference that holds a VMO as a byte array per page with a present bit: the bytes and outcomes agree; every request is freed
   exactly once; the ledger returns to its start.
2. Host, `kcore/tests/aread_loom.rs` (loom): the state word with a closer against an ender-and-stepper at every boundary (before the
   unlink, between unlink and step, during the step, at re-register, at complete): freed once, never used after free (the record is a
   checked cell), no signal after the close returns, never left linked. `ksys/tests/aread_concurrency.rs` (shuttle): two requests on
   one page, a supplier, a failer, a pager death and a closer, with the index and the page state real.
3. Host, `ksys/tests/aread_steps.rs`: 1,000 and 100,000 requests pending on distinct pages of one pager: one create, one close, one
   supply of one page each cost the same bound in nodes visited and locks taken at both sizes.
4. Host, `ksys` call tests: every error in its order with nothing made; QUOTA at each limit with the ledger exact; rights (no
   DUPLICATE, no TRANSFER; READ needed on the VMO; MANAGE on the job).
5. Suite (the test is the pager where one is needed; no test sleeps):
   - `a_read_request_reads_every_backing`: committed, never touched (zeros), forced out to swap (the swap tests' mechanism), a pager
     VMO, a PRIVATE child of a pager VMO with one page its own and swapped out (two pagers in one request);
   - `a_stalled_pager_holds_only_its_request`: a request on an unsupplied page stays pending while a second request, on another VMO,
     completes; the first completes when the test supplies; the calling thread made both and blocked in neither (`debug_stat` 300);
   - `closing_a_read_request_frees_it`: close while pending, while complete; the job's kernel bytes, queued data and objects are what
     they were; a later supply of that page ends cleanly;
   - `a_callers_death_cancels_its_requests`: a child process with pending requests is killed; the paying job's ledger is exact once
     TERMINATED is seen;
   - `a_read_request_ends_with_its_pager`, `..._with_a_failed_page`, `..._with_a_shrunk_vmo`: PEER_CLOSED, the pager's status,
     INVALID_ARGS;
   - `read_requests_are_bounded_by_quota_alone`: 10,000 pending requests in a job of its own, then QUOTA at the job's limit, then all
     closed;
   - `abi-conformance` rows for the two calls and the object's rights.
6. Mutation checks (PR description): skip the `CLOSED` test after a step (loom fails: a signal after close or a leak); free in the
   closer when the word is `STEPPING` (loom: use after free); complete without the re-look under the family's lock (shuttle: a lost
   wake, a request pending for ever); credit in both closer and stepper (the ledger test).

## Documents in the same PR

SYSCALLS (the two calls, the object and its rights and signal in "Objects", the table's rows and work classes, "Object lifetime", the
status table of user copies unchanged), INVARIANTS (**AR1**; the handle-rights rows; the `OBJ` row gains the read request; no order
change), LOCK-ALLOW if the census asks, TEST-TOOLS (the models and tests, how to replay each), the docs check's atomics table (the
state word), `docs/reference/CONCURRENCY.md` unchanged (the design follows it; the PR names each lock, wait and hand-over against its
rules, and says that no wait and no retry is added).

## Review and gates

Fable, own PR. Lock census (`make os-ktest-4` with `OS_CENSUS_OUT`, `scripts/lock_census.py check`, and the one-hart kernel-shard boot)
before the PR is opened, said in the PR. At most two targeted boots besides (one suite test seen to fail, then pass).
