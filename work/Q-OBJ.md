---
id: Q-OBJ
kind: decision
title: The object-finish epic: three design questions and the spec amendments, to settle before it starts
area: kernel
horizon: long
epic: object-finish
refs: [OBJ0, OD265, OD151, KERNEL-V1-SPEC, SCHED-SMP-SPEC, OS-ARCHITECTURE, W-SPEC, SD-SPEC, USER-VIEW-SPEC]
---

The owner's answers of 2026-12-03 (OD265) settled the shape of the epic. What follows is what is left that only the owner can
answer before an engineer starts: **three design questions the tickets do not settle**, and **the spec amendments**, which are the
owner's to approve (CLAUDE.md). OF1 is `blocked_by` this item; the rest follow it in the chain. When answered: record the answers
in an OD entry, change the tickets as noted, append the approved amendments (each dated, marked user-approved, in one PR before
OF1), and close this item.

## Questions

**D1. Code written through one mapping and run through another (T208 item 6).** INVARIANTS M2 (W^X) holds per *mapping*; PL7 makes the
instruction stream coherent when a page *becomes* executable (`process_protect`). A VMO mapped writable at one address and executable
at another is not synchronised per frame. Options:
- (a) **An explicit call**, `process_sync_icache(process, vaddr, length)`: `fence.i` on every hart that ran the space. The caller's
  duty, as Linux's `riscv_flush_icache` and `__builtin___clear_cache`, ARM's `cacheflush`, and every JIT that dual-maps. M2 is restated
  as what it is (per mapping), and SYSCALLS says that code written through one mapping runs through another only after the call.
- (b) A per-frame rule: refuse to map a VMO executable while any mapping of it anywhere is writable (and the reverse). No new call, an
  exact kernel guarantee; stricter than Linux, NT, Android or the BSDs, and it forbids dual-mapped JITs.
- **Recommendation: (a).** It is what a real OS does, and the ticket is written that way.

**D2. ANYWHERE's guard gap (T208 item 3).** An ANYWHERE mapping can land flush against the main stack. Options:
- (a) **A gap against the main stack only**: an ANYWHERE mapping stays at least a stated number of pages from it on both sides (Linux's
  `stack_guard_gap` is 1 MiB; I'd take 256 pages and record it). Other mappings may be adjacent, so adjacent regions still merge.
- (b) A gap on each side of every ANYWHERE mapping (a hardening measure; costs address space and stops adjacent mappings merging;
  neither Linux nor Fuchsia nor NT does it).
- **Recommendation: (a).** (My first draft of T208's plan said (b); (a) is what real systems do and I will change the ticket.)

**D3. Does WRITABLE look at the peer's job quota? (OF3.)** WRITABLE becomes "the peer exists, its queue has room for a maximum-size
message (65,536 bytes and its handles) and a free message slot". A channel write can also answer QUOTA when the peer's job is at its
queued-data limit (SYSCALLS, `channel_write`). Options:
- (a) **WRITABLE reflects the queue only.** QUOTA stays an error that means "a limit", distinct from SHOULD_WAIT, "would block"
  (OD188); a sender at the peer's job limit sees WRITABLE and gets QUOTA, and handles it as it does today.
- (b) WRITABLE also needs room under the peer job's queued-data quota, so that it is up only when a maximum-size write would succeed.
  It makes "WRITABLE means a write would succeed" exact, at the price of every queue operation re-evaluating a job counter and
  raising signals on a channel when a different channel's traffic frees the job's quota.
- **Recommendation: (a).** Waiting on a limit another job controls is not backpressure, and (b) couples unrelated channels.

## Spec amendments to approve

One dated amendment per spec file, appended at the end, marked user-approved; no body text changes. The wording is mine; the substance
is OD265, OD151 and the answers above. INVARIANTS and SYSCALLS (reference documents) change in place in the PRs that build each thing
and need no approval.

**A1. KERNEL-V1-SPEC**, *Amendment 2026-12-03: the object-finish epic (OD265, OD151)*.
1. **Timers.** A timer is a kernel object: `timer_create`, `timer_set`, `timer_cancel` and a call that takes the expiry count. A
   deadline is absolute nanoseconds on the monotonic clock, or on the CPU clock of a thread or process. A timer may be periodic; it
   counts its expirations exactly (saturating, CNT1). Its signal SIGNALED is a level: up from the first expiry until the count is
   taken, or the timer is set or cancelled. Expiry allocates nothing and does bounded work per interrupt. The wall clock is not a
   kernel clock: a program that wants a wall-clock deadline arms a monotonic timer and re-arms it when `clockd`'s clock steps.
2. **Ports.** `port_queue` posts a fixed-size user packet (32 bytes and a key); user packets and ready bindings are reported in one
   first-come order. A packet is charged to the port's job when queued, as a channel message is charged to the peer's job, and the
   right to queue is the right to spend that job's queued-data quota.
3. **WRITABLE.** A channel's WRITABLE signal is up exactly while the peer exists and the peer's queue has room for a message of
   `MAX_MSG_BYTES` and its handles and a free message slot (D3). It replaces "room for some message". Another writer may take the room
   first.
4. **Display names.** Process, thread, VMO, job, channel, port and timer have a name of at most 32 bytes (`object_set_name`, the NAME
   topic). **Names are for usability only and are not to be relied on as a kernel or OS mechanism for any other purpose** (INVARIANTS
   NM1).
5. **Mappings.** A region records its VMO object. `process_map_info` is a versioned record with the VMO's koid, a flags word and the
   committed pages. An ANYWHERE mapping keeps a gap from the main stack (D2).
6. **Instruction cache** (D1). M2 holds per mapping. Code written through one mapping and executed through another becomes visible
   only after `process_sync_icache`.
7. The ABI major is bumped (WRITABLE changes meaning); until the freeze every ABI-changing PR bumps once (OD255).

**A2. SCHED-SMP-SPEC**, *Amendment 2026-12-03: shared futexes and timer slack (OD151, OD265)*. Section 5.7: shared futexes are built.
The flag selects the key (VMO, byte offset); a copy-on-write (snapshot or private) child mapping refuses it; only a process with a
writable mapping of the VMO may wake a shared futex (OD151); `futex_requeue`, a bitset on wait and wake, and shared PI futexes with
owner-died are added; any other flag bit is INVALID_ARGS. This replaces "shared futexes are reserved" and OD68's "process-private".
Section 4.11: a timer has its own slack, defaulting to the creating thread's, and coalescing applies to it.

**A3. OS-ARCHITECTURE**, *Amendment 2026-12-03*. Section 5.2: the "Event / timer" row is built as an event and a timer object, with
the timer as A1 describes. Sections 5.3 and 5.4: ports take user packets and a channel's WRITABLE means room for a maximum-size
message. Section 18: **Q10 is answered (OD264): capability revocation is by proxy**, with no kernel revoke call.

**A4. W-SPEC**, *Amendment 2026-12-03*. Sections 2 and 3: a port reports user packets and ready bindings first-come, in O(1); the wait
paths do not allocate for a packet.

**A5. SD-SPEC** and **A6. USER-VIEW-SPEC** (section 15, item 10, and line 199), *Amendment 2026-12-03*: **Q10 is answered (OD264): by
proxy.** A program that must keep the power to cut a connection off passes a proxy connection, not the service's own. (Q-SIGINT's
answer, OD263, belongs to the userland signals and goes into the specs with SIG4.)

## Changes to the tickets once answered

- D1 or D2 not as recommended: rewrite T208's plan items 3 and 4.
- D3 (b): add the job-quota condition to OF3's section 3 and its model.
- Approved amendments: appended in one docs-only PR before OF1; OF1 to OF6, T208 and T310 lose their "not yet approved" lines.
