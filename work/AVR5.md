---
id: AVR5
kind: slice
title: "async-vmo 5: the shell reads a program's strings with a read request charged to that program; rt::offload and cancel-by-interrupt are deleted; T377's tests say no thread"
area: shell
horizon: long
complexity: M
change_risk: M
epic: async-vmo
blocked_by: [AVR4]
refs: [AVR0, OD416, S4-SPEC, T377, QDEF1, LLIM3]
---

**What.** S4-SPEC's amendment of 2026-12-16, items 3 and 4, and the end of T377's stand-in. On `epic/libc-limits` (b3f52c60)
`init/src/bin/sh.rs` reads a spawn request's strings VMO in a worker (`PendingSpawn` holds an `rt::offload::Task`; `read_strings_vmo`;
`finish_pending` polls `is_done()`; `bind_served` binds the task's event), one per broker, charged to the session job: D18's 16 threads.

## Design

1. **`PendingSpawn` holds an `rt::aread::Reader::ToVec`** in place of the task. It is started in `serve_spawn`'s `Strings::Unread`
   branch with **the asking program's job** as payer: the handle AVR4's launcher answer gave the shell when that program was started,
   kept in its `Broker` (for a program a program started, the handle from that start's answer). The shell names no job of its own for
   a client's read.
2. **Binding.** The reader's handle is bound for READABLE on the brokers' port under the broker's key (QDEF1's long-lived port and keyed
   tables; a broker is found by key, never by a pass over the brokers). On the packet, `advance()`; when it is done the request is
   served as `finish_pending` serves it now. A broker's channel is still not read while its request is pending.
3. **Cancel.** The broker's channel shows PEER_CLOSED, or the program is reaped: the `PendingSpawn` is dropped, which closes the
   request. The program's death also ends its pager, so the kernel would complete the request PEER_CLOSED anyway; whichever comes
   first, the drop is the only thing the shell does.
4. **Deleted**: `rt/src/offload.rs` whole (`Task`, `Token`, `DONE`), `read_strings_vmo`'s token, whatever of `spawn_exact_cancel` and
   `VmoSource::with_cancel` AVR4 left for `hello`, `hello`'s `offload` modes (replaced by a mode that makes a read request and exits,
   for the caller's-death case), and `rt/src/lib.rs`'s stale "Reserved (T56): always NOT_SUPPORTED" comment on `thread_interrupt` is
   corrected to what the call does (the call stays: `SIG4` and libc use it). After this item `grep -r offload rt init libc` finds
   nothing.
5. **No count.** One pending request a broker as now (the protocol's own shape); nothing else bounds them, and each costs its program
   one record and one buffer of at most 64 KiB.

## Acceptance check (written first)

1. Suite (`init/src/bin/suite.rs`, `init/ktests.txt`), T377's four tests rewritten to the new claim:
   - `a_strings_vmo_is_legal_tender_whatever_backs_it`: unchanged in what it shows;
   - `a_stalled_strings_pager_ends_with_its_client`: while stalled, **the shell's thread count is unchanged**, the session job's
     kernel bytes and queued data are unchanged, and the asking program's job holds the request; another program's spawn is served
     meanwhile; the client exits and its job's ledger drains;
   - `a_cancelled_request_thread_is_gone_and_its_memory_returned` becomes `a_cancelled_read_request_returns_its_memory` (no thread ever
     existed: it counts threads before, during and after, and the paying job's ledger);
   - `a_swapped_out_strings_vmo_is_taken`: unchanged (slow).
2. s4e (`scripts/s4e_shell_test.py`): `hello shellpager` and its `gone` repeats pass with the same output; one new step: 16 programs
   stalled at once, then a 17th command runs and `ps` shows the shell with the thread count it started with. Each step under the s4e
   budget; none waits on time (the stalled programs are released by the test's own pager peer).
3. Mutation checks: charge the shell's own job (the ledger assertions of the stalled test fail); keep a dropped `PendingSpawn`'s reader
   alive (the cancel test's ledger).

## Documents in the same PR

TEST-TOOLS (line 315's T377 entry rewritten), the shell's and `rt`'s module docs. `docs/reference/SYSCALLS.md` only if a comment there
names `rt::offload`.

## Review and gates

Default review. No kernel code. May share a feature PR with AVR3 and AVR4 (after AVR4's launcher).
