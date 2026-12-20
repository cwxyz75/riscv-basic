# Draft spec amendments for the descriptors, ipc-kernel, sockets and signals epics, and the running-program rule, 2026-12-20 (for the owner's review)

On 2026-12-20 the owner approved the amendments each epic's umbrella lists (DSC0, IPK0, SKT0, SGN0) and the running-program rule of DL4 (OD426), answering "i am OK with all the spec changes and your recommendations".
Drafting them showed that building these epics also makes sentences false in specs, or sections, that the lists did not name. Those are marked **beyond the list** below, and the details settled while drafting are OD439 to OD442.
**None of this is in any spec yet.** Once the owner approves this text, each amendment is appended to its spec as a dated, user-approved amendment with its approval paragraph, in one docs PR, in the order given here (the ordinals in the headings assume it).
The reference documents (SYSCALLS.md, INVARIANTS.md) change with the code in each ticket, as usual.

## FS-SPEC

### Amendment 2026-12-20 (second): the wall clock is a page every program reads, and an event at each step (OD265, OD432) — **user-approved**

*Epic `signals`; **beyond the list**.*

*(The approval paragraph is written when the owner approves.)*

It changes section 7.

1. **The clock's page.** `clockd` keeps one page: `{ generation, offset, frequency correction }`. It writes the page under a sequence count, so a reader never mixes two generations. The wall time is the monotonic clock, corrected by the frequency, plus the offset.

2. **The step event.** `clockd` raises an event at each step of the clock, a `Set` among them. Between steps the time moves only by the frequency correction.

3. **Every program holds both.** A program gets a read-only view of the page and the step event with its startup, from the launcher, like the other system services (S4-SPEC, as amended today).
   - The C library's `clock_gettime(CLOCK_REALTIME)` reads the page and makes no call.
   - `clock_settime` goes to `clockd`'s `Set`, for a session that may set the clock.
   - A timer or a timed wait on `CLOCK_REALTIME` turns the absolute time into a monotonic one and binds the step event to turn it again. `TFD_TIMER_CANCEL_ON_SET` is that event.

4. **Sentences replaced.**
   - "**Protocol.** `Now` returns UTC nanoseconds and a **quality** (`Synced`, `FromRtc`, `Unset`)" stands. "A program holds only the connection its namespace grants" now covers `Now` and `Set` only: the page and the step event are every program's.
   - "re-reading never moves the answer backwards for a client that already saw a later time (it slews ...)" is replaced by item 2: the time goes backwards only at a step, and every step raises the event. The `clockmodel` crate's properties hold between steps.

5. **Checked by:** the page under the schedule explorers (a reader never mixes two generations); the turning of an absolute time over a step, as a pure function with tests on the host.

## KERNEL-V1-SPEC

### Amendment 2026-12-20 (second): a VMO's four seals, so a receiver can trust shared memory (OD428) — **user-approved**

*Epic `descriptors`; in the list the owner approved.*

*(The approval paragraph is written when the owner approves.)*

It adds to sections 3.5 and 4.3, and replaces the sentence of the amendment of 2026-12-17 (third) that it names.

1. **`vmo_seal` takes the seals to add (3.5).** The call is `vmo_seal(vmo, seals)`. It needs WRITE, as on Linux; no new right is made.
   - "`vmo_seal` makes a PRIVATE child read-only for the rest of its life: every write, commit, decommit and resize is refused, and its writable mappings become read-only." in the amendment of 2026-12-17 (third) becomes: "`vmo_seal` with `SEAL_PRIVATE` makes a PRIVATE child read-only for the rest of its life: every write, commit, decommit and resize is refused, and its writable mappings become read-only." Its charge, its exemption from V1 and its errors are unchanged.
   - Four more seals, Linux's: `SHRINK`, `GROW`, `WRITE` and `SEAL`. They may be set on any ordinary VMO. A pager's, a device's or a DMA VMO is refused, NOT_SUPPORTED.
   - Seals add up and never come off. A bit past those known is INVALID_ARGS. Once `SEAL` is set, every further `vmo_seal` of the VMO is ACCESS_DENIED.
   - A seal is a state of the VMO, not of a handle. It binds every holder, the one that set it included.

2. **What each seal refuses.**
   - `SHRINK`: a `vmo_set_size` or `vmo_set_content_size` that makes the VMO smaller.
   - `GROW`: a `vmo_set_size` or `vmo_set_content_size` that makes it larger, and a stream write that would grow it.
   - `WRITE`: every change to its bytes, whatever handle asks: `vmo_write`, `vmo_commit`, `vmo_decommit` (which counts as a write), a stream write, a new writable mapping (`process_map`, `process_clone_region` with SHARE), and a `process_protect` that raises a mapping to writable. A mapping made read-only before the seal cannot be raised, whatever its `max_perms` allow.
   - `WRITE` also refuses the VMO as the source of a `pager_supply`, since a supply takes the source's pages and would leave zeros where the sealed bytes were.
   - A writable PRIVATE child of a VMO sealed against writes is still allowed: its writes are its own and change nothing another holder sees.

3. **When `WRITE` can be set.** `WRITE` is refused with BAD_STATE while the VMO has a writable mapping anywhere, as Linux answers EBUSY; this is known in constant time, since the VMO counts its writable mappings, and nothing changes on a refusal. A write, a range call or a supply that holds the VMO when the seal is asked for is not a refusal: the seal waits for it to end, lending it the caller's priority, and no later one starts first.

4. **A seal against writes is not read-only (4.3).** A VMO sealed with `SHRINK`, `GROW` or `WRITE` is charged, swapped, faulted and exempted exactly as before. Only `SEAL_PRIVATE` makes a child read-only in the sense of the amendment of 2026-12-17 (third).

5. **Reading the seals.** `object_get_info`'s VMO topic reports the VMO's seals.

6. **Invariant.** After `WRITE` is set, no byte of the VMO seen through any handle or mapping changes, and its size moves only as the seals allow.

7. **Checked by** (section 8): a reference model of the VMO's operations with random seals; a seal racing a writable mapping under the schedule explorer, which ends either refused or sealed with no writable mapping; a suite test for each way in listed in item 2.

### Amendment 2026-12-20 (third): signals to the peer, sockets in pages their maker pays for, no system-wide cap on queued bytes, and a call that times out takes back its unread request (OD397, OD429, OD430, OD431) — **user-approved**

*Epic `ipc-kernel`; in the list the owner approved.*

*(The approval paragraph is written when the owner approves.)*

It changes sections 2.5, 3.6 and 4.7. It replaces the sentences it names in the amendments of 2026-12-05 (second), 2026-12-15 and 2026-12-17 (second). OD429 replaces OD388.

1. **No system-wide cap on queued bytes (2.5, OD430).** The table row "Queued IPC bytes, whole system | RAM / 32" goes.
   - No kernel path reads or writes a count of queued bytes for the whole system.
   - Queued data is charged to the job that pays for it, at its true size: what the kernel's allocator gives out for it, not an estimate. The job's limit and the machine's memory are the only bounds. When the machine's memory is out, the call answers NO_MEMORY.
   - In the amendment of 2026-12-05 (second), "a channel's queue meter" (item 1) and "a `channel_write` against the queue meter" (item 2) now mean a channel end's capacity and the paying job's quota. There is no meter for the whole system.

2. **Fixed figures (2.5, as amended 2026-12-15).** The list of "What may stay fixed" gains four bounds on the work of one call (OD406 (3)):
   - 64 KiB moved by one socket call, whatever the socket's capacity (`SOCKET_IO_MAX`);
   - `PIPE_BUF`, 4,096 bytes: the largest write that can be all or nothing (Linux's figure);
   - 1,024 segments in one vector (Linux's `UIO_MAXIOV`);
   - 65,536 bindings on one object, and 65,536 bindings on one port (item 6).

3. **A socket's data lives in pages its maker pays for (2.5, 4.7, OD429).** The bullet "**A socket's buffer** is its capacity, charged when the socket is made (OD388)." in the amendment of 2026-12-15 is replaced by this:
   - The data queued for a socket end is held in pages of 4,096 bytes.
   - Each page is charged to the job that made the socket (the job `socket_create` names) as kernel bytes, 4,096 a page, while it holds data. It is not charged to the reader's job, and it is not charged as IPC bytes.
   - **The reserve.** `socket_create` makes one page for each end, with the object, and charges both to the maker. A pair whose maker is at its limit is refused at creation with QUOTA, and nothing is made. The reserve is the last page an end gives back, and it is credited when the socket is destroyed.
   - **Capacity is a ceiling, not a reservation.** An end's capacity bounds the pages it holds for its inbound data. The default is 64 KiB (`SOCKET_CAPACITY_DEFAULT`). `socket_set_capacity(handle, bytes)` sets it for the end the handle names and needs READ on it. It is at least 4,096 bytes, is a whole number of pages, and has no maximum. A capacity below what is queued is allowed: nothing is lost, and WRITABLE stays low until the end drains below it.
   - The charge is for real pages. A run of small writes mixed with page-sized ones can hold up to about twice its bytes in pages.
   - The work a read or a write does under the pair's locks does not grow with the capacity. A socket's pages are freed in slices when it is destroyed.

4. **What a socket write answers (OD429; replaces OD425's rule).**
   - **An end with nothing unread always takes a write.** At least part of an ordinary write is queued, even when the maker is at its limit or the machine's heap is out. So QUOTA is never an answer of a socket write.
   - **With bytes unread, a refusal means "wait for the reader".** A write takes what fits. If nothing fits, whether for the capacity, for the maker's charge or for the heap, it answers SHOULD_WAIT and queues nothing. A read ends that wait.
   - **WRITABLE is exact.** It is up exactly while a write of `need` bytes would be taken whole. `need` is 1, or the size of the last all-or-nothing write that was refused; it returns to 1 once the room reaches it. The room is the free bytes of the last page, the reserve if it is free, and the pages still allowed by the capacity. After a write is refused for a charge or for the heap, the room counts no further pages until a read gives a page back.
   - **All or nothing.** A write with the flag ATOMIC of at most `PIPE_BUF` bytes queues all its bytes or answers SHOULD_WAIT and queues nothing, so it never interleaves with another writer's. ATOMIC with more than `PIPE_BUF` bytes is INVALID_ARGS.
   - **An empty end always takes up to `PIPE_BUF` bytes.** A writer that finds the end's reserve free may claim it, copy into it with no lock held, and then queue it; no reader sees those bytes before that, and no other writer can claim it meanwhile. So such a write never needs the heap. A write that needs more than the reserve and the pages already held may fail with NO_MEMORY when the machine's heap has no page to stage it in, as Linux's pipe write fails with ENOMEM.
   - The reads and writes of a socket stay the exception, with streams, to the rule that a call does all it says or nothing.

5. **Vectors, peeking, and what a socket reports.**
   - `socket_readv` and `socket_writev(socket, args, size)` take a versioned record: a pointer to the segments, their count, and flags. A vector has at most 1,024 segments; more is INVALID_ARGS before anything moves. One call moves at most 64 KiB in all. `socket_read` and `socket_write` are the one-segment form, and `socket_write` gains the flags.
   - **PEEK** on `socket_readv` copies bytes without taking them. A peek does not make a concurrent read start again.
   - **PEEK** on `channel_read` returns the front message's bytes, its size and its handle count. No handle moves and nothing is held. While another reader holds the front message, a peek answers as a read would.
   - The **SOCKET** topic of `object_get_info` reports, as of one moment: the bytes queued for this end, its capacity, the peer's free room, the shut-down state of both ways, and four 64-bit counts. These are the bytes ever queued to this end and ever taken from it, and the same two for the peer's end. A socket's default rights gain INSPECT.

6. **Bounds that the cap used to give (KW1, OD430).**
   - **One wake** tells every interested binding of an object in one hold, so the bindings on one object are bounded: at most 65,536. `port_bind` past that is QUOTA. A port's own bindings have the same bound.
   - **A port's destruction**, and the removal of a port's stale entries, free a bounded number of entries a step, with a preemption point between steps.
   - **The collector** reads a channel's queue in slices of at most 256 messages, and reads only the messages that carry handles. A message sent after a pass began, or taken out between two slices, is shaded by the send or by the read, so a queue that changes between slices loses nothing.

7. **Signals to the peer (3.6, OD397).** Eight user bits (24 to 31) are part of the signal word of every channel end and socket end, as they are of an event.
   - `object_signal_peer(handle, clear, set)` clears and sets user bits of the **other end** of a channel or socket. It needs the new right SIGNAL_PEER (bit 11), which is in the default rights of both kinds.
   - A bit outside the user bits is INVALID_ARGS. With no peer it is PEER_CLOSED. If the other end is the kernel's own (a pager's request channel or an exception channel), it is NOT_SUPPORTED.
   - **A set is an edge even when the bit is already up.** An EDGE binding reports each set.
   - The peer's bits stay after the end that set them is closed.
   - `event_signal` becomes `object_signal(handle, clear, set)`. It changes the user bits of the object the handle names: an event, or the caller's own channel end or socket end. It needs SIGNAL, which a socket's default rights gain. A reader clears its own bit with it.
   - **Order.** A bit set before a `socket_shutdown` or a close of the same end is seen no later than the WRITE_CLOSED or PEER_CLOSED that follows: a waiter never sees the close without the bit.
   - Both calls allocate nothing and take no lock beyond the pair's.

8. **A call that times out, or whose caller is killed, takes back an unread request (OD431).** This completes the bullet "**An interrupted call.**" in the amendment of 2026-12-17 (second), which stands.
   - When a `channel_call`'s deadline passes, or its thread is killed, and the server has not read the request, the kernel withdraws it: the request leaves the server's queue, and its handles go back to the caller's table in the slots they left.
   - A call that no longer holds a slot for each of its handles (one that was kept after an interrupt and resumed) is not withdrawn. It ends as a call the server has, and the handles go with the request.
   - If the server has read the request, the call ends. It is not kept. A reply that comes later is answered CALLER_GONE, as before.
   - If the reply arrived before the call ended, the call takes it and succeeds.
   - **The caller is told.** The status stays TIMED_OUT. Its second result is 1 when the request was withdrawn and its handles are back, and 0 when the server had it. Every TIMED_OUT of `channel_call` and of `channel_call_resume` carries it.
   - A killed caller's withdrawn handles go with its handle table, as every handle of a dying process does.
   - **A deadline of 0 is INVALID_ARGS** for `channel_call` and `channel_call_resume`: the call would never wait, so its request would always come back.
   - A request that came back unread was never seen by the server. Sending it again is a new call, with nothing to undo.
   - "If the call has already ended (it timed out, was abandoned, or its thread died), the reply is not kept" stands, for a call whose request the server read.

9. **In the syscall table:** `object_signal_peer`, `socket_set_capacity`, `socket_readv` and `socket_writev` are added. `event_signal` is renamed `object_signal` and accepts channel ends and socket ends. `socket_write` gains flags (ATOMIC). `channel_read` gains the flag PEEK. The SOCKET topic of `object_get_info` gains its fields. `channel_call` and `channel_call_resume` return the second result on TIMED_OUT. The defaults change: channels and sockets gain SIGNAL_PEER, and sockets gain SIGNAL and INSPECT. The ABI major is bumped, since WRITABLE's meaning, a timeout's effect and the default rights change.

10. **Invariants.** A socket end with nothing unread takes a write. A job's charge for a socket is its pages. WRITABLE is up exactly when a write of `need` bytes would be taken whole. A user bit set before a close is seen no later than the close. A request ends exactly once: withdrawn, read, or answered. No call waits for anything but a named event.

11. **Checked by** (section 8): a reference model of a socket's bytes, pages, charges and WRITABLE under random operations, including a refusal of each allocation in turn; counts of the work under the locks per call at capacities of 64 KiB and 16 MiB; counts of the work of a wake, a port's destruction and a collector pass at two sizes; reference models of user bits for level, ONESHOT and EDGE bindings; the schedule explorers over a set against a close, an ATOMIC refusal against a read, a peek against a read, and a deadline against the server's read and reply.

### Amendment 2026-12-20 (fourth): a thread can be stopped only at its return to user code, and a thread can name itself (OD432) — **user-approved**

*Epic `signals`; in the list the owner approved.*

*(The approval paragraph is written when the owner approves.)*

It changes section 3.6. OD432 corrects OD391: signals need this one kernel change.

1. **Two kinds of suspend.** `thread_suspend(thread, flags)` and `thread_resume(thread, flags)` need MANAGE. With `flags = 0` they are the suspend this section had. With the flag **AT_USER** the thread stops only at its return to user code.
   - A thread has two suspend counts: the plain count and the AT_USER count. Each call raises or lowers the count its flag names. `thread_resume` of a count that is 0 is BAD_STATE.
   - A thread blocked in a call stops inside it only while the plain count is above 0. With only the AT_USER count above 0 it goes on waiting as if it were not suspended, and it uses no CPU time.
   - `thread_interrupt` ends an interruptible wait as before: INTERRUPTED, or NOT_DELIVERED for a call its server never read. The thread then runs to its return and stops there.
   - A thread in a page fault finishes the fault, its wait for a pager included, and then stops at its return.
   - A thread never runs user code while either count is above 0.
   - A thread stopped inside a call by the plain count is released when that count reaches 0, whatever the AT_USER count. It then runs on to its return, and stops there if the AT_USER count is above 0. So a job-control stop and a stop for a signal never undo each other.
   - `process_suspend` stops threads as the plain count does.

2. **Two signals.** SUSPENDED keeps its meaning: the thread has stopped, wherever it is. A new level signal, **STOPPED_AT_USER**, is raised when the thread stops at its return to user code, whichever count stopped it, and falls when it leaves that stop. A holder binds STOPPED_AT_USER to a port, and the packet alone says that the thread's state can be written.

3. **Which stop allows writing state.** `thread_write_state` (GENERAL, FP and VECTOR) works on a thread stopped at its return to user code, never started, or in an exception, as before. A stop inside a call is not one of these.

4. **`thread_self() -> handle`** returns a handle to the calling thread with MANAGE, WAIT, INSPECT, DUPLICATE and TRANSFER. It is charged as any handle. A process can then name its first thread and its detached threads, which no handle named before.

5. **Sentences replaced.**
   - The table row "`thread_suspend(thread)`, `thread_resume(thread)` | MANAGE. A suspend count. A suspended thread stops at its next return to user mode; a thread blocked in a call counts as stopped where it is. The thread object raises the signal SUSPENDED when it has stopped" is replaced by items 1 and 2.
   - In the row of `thread_read_state`, "Writing is refused while the thread is inside a blocking call" stands, and item 3 says which stops allow it.
   - In the paragraph after the table, "that, with suspend and state access, is everything a C library needs for asynchronous signals and fault handlers" now means the AT_USER suspend of item 1. "The kernel has no notion of signals" stands.

6. **Invariants.** No thread runs user code while either count is above 0. A thread with only the AT_USER count above 0 is never parked inside a call. STOPPED_AT_USER is raised only while the thread is stopped at its return. No wait here has a deadline: a stop ends by `thread_resume`, an interrupt, the end of a fault, or the thread's end.

7. **Checked by** (section 8): a reference model of the two counts under random suspends, resumes, interrupts, waits and wakes; the schedule explorers on a suspend, an interrupt and a wake that race at the head of a wait.

## NET-DESIGN

### Amendment 2026-12-20: what a socket and a channel end give since the `ipc-kernel` epic: a settable capacity paid for by the maker, a fill level, an exact WRITABLE, user bits, and a timeout that says whether the server had the request (OD397, OD429, OD430, OD431) — **user-approved**

*Epic `ipc-kernel`; **beyond the list**.*

*(The approval paragraph is written when the owner approves.)*

It changes section 1. The kernel's rules are KERNEL-V1-SPEC's, as amended the same day.

1. **Section 1, the Socket bullet.** "a byte stream, 64 KiB inbound buffer per end, copies through the kernel. **No call reads a socket's fill level, and user signal bits exist only on events** (D4). Both ends are charged to the job that created the pair." now reads:
   - A socket is a byte stream that copies through the kernel. Each end's capacity is 64 KiB unless its reader sets another (`socket_set_capacity`); it is a ceiling, not a reservation.
   - Its data is held in pages charged to the job that created the pair, one page per end from the start. An end with nothing unread always takes a write.
   - The SOCKET topic of `object_get_info` reports the fill level, the capacity, the peer's free room, and the bytes ever queued and taken at each end.
   - Vectored reads and writes, a peek, and an all-or-nothing write of up to 4,096 bytes exist.
2. **Section 1, the Event bullet.** "This is our only cross-process *doorbell*" is replaced by: an event is one cross-process doorbell. A channel end and a socket end carry the same eight user bits, which the other end sets with `object_signal_peer` and the owner clears with `object_signal` (OD397). A bit set before a close is seen no later than the close.
3. **Section 1, "Things that do not exist".** Two bullets go:
   - "A way for a server to learn that a peer has read from a socket (no fill level; only `WRITABLE`)": the SOCKET topic counts the bytes the peer has taken.
   - "`WRITABLE` precise for a given size (T28)": a socket's WRITABLE is up exactly while a write of one byte, or of the size of the last all-or-nothing write that was refused, would be taken whole.
4. **Section 1, the Jobs bullet.** "Jobs charge objects and queued IPC bytes to the creator (OD59)" stands, at the true size of what is queued. There is no system-wide budget of queued bytes (OD430).
5. **The amendment of 2026-12-17 (second), the bullet "An interrupted call".** It stands, and a call that times out or whose caller is killed also takes back a request the server has not read, with its handles. TIMED_OUT then says, in a second result, whether the server had it (OD431).

### Amendment 2026-12-20 (second): a ring's doorbell is its channel's own signal bit, rung whenever the consumer waits (OD397) — **user-approved**

*Epic `sockets`; **beyond the list**. Its draft for a listed spec also changes sections the list did not name; the draft says which.*

*(The approval paragraph is written when the owner approves.)*

It changes section 5.3, which states the same doorbell rule as NET-SPEC 5.5.

1. **"Two events, one per direction (decided by the owner, 2026-11-14: events, not channels ...)" is replaced (OD397, which amends OD380).** A ring's doorbell is a user bit of the channel the two sides already share, set on the other side's end with `object_signal_peer`. The sleeper binds its own end for the bit and PEER_CLOSED with EDGE, so one binding hears both the doorbell and the peer's death, and no bit is cleared. A ring needs no event.

2. **"a producer signals only when the ring went from empty to non-empty and the consumer has set its `waiting` flag" is replaced.** A producer signals **whenever the consumer's `waiting` flag reads 1** after it published. The condition "went from empty to non-empty" loses a wake-up when the ring already held an entry the consumer had not seen (the S8 review of 2026-11-15, finding 4). The consumer's side stands: set the flag, re-check the ring, then sleep, with its binding made before the flag is set.

3. Where sections 1, 12, 13 and 15 say that doorbells are events (in section 1, "This is our only cross-process *doorbell*"), read: a doorbell is the ring channel's own signal bit.

## NET-SPEC

### Amendment 2026-12-20: `event_signal` is `object_signal` (OD397) — **user-approved**

*Epic `ipc-kernel`; **beyond the list**.*

*(The approval paragraph is written when the owner approves.)*

It changes the table of section 3.3.

1. **The row "Events (8 user bits, `event_signal`), ports with one-shot bindings and `port_rearm`"** names `object_signal` for `event_signal`. The call is the same for an event: it changes the event's user bits and needs SIGNAL. It also changes the user bits of the caller's own channel end or socket end.
2. The doorbells of section 5.5 are unchanged: they are events.

### Amendment 2026-12-20 (second): a ring's doorbell is its channel's own signal bit, rung whenever the consumer waits; connected UDP in the stack (OD378, OD380, OD397) — **user-approved**

*Epic `sockets`; in the list the owner approved. Its draft for a listed spec also changes sections the list did not name; the draft says which.*

*(The approval paragraph is written when the owner approves.)*

It changes sections 5.5 and 7.5. Items 4 to 7 change sections 4.1, 4.2, 6.5, 6.6, 7.1, 7.2, 8.1 and 10, which the same change touches. The signal bits are the kernel's (KERNEL-V1-SPEC, as amended on 2026-12-20: `object_signal_peer` sets user bits on the other end of a channel).

1. **Section 5.5, the doorbell (OD397).** "Two **events** created by `netsup`: `drv_to_net` and `net_to_drv`" and the sentence on the rights each side holds on them are replaced.
   - The doorbell is **a user bit of the driver control channel**, the channel `netd` and `netdrv` already share. To ring, a side calls `object_signal_peer` on its own end, which sets the bit on the other's end. Bit 0 is "a ring I consume became non-empty", bit 1 "state, generation or link changed", as before.
   - Each side holds WAIT and SIGNAL_PEER on its own end. Neither clears bits: each sleeps on an edge.
   - **One binding hears the doorbell and the peer's death.** The sleeper binds its own end for bits 0 and 1 and PEER_CLOSED, with EDGE. Every ring is an edge, even when the bit was already up.

2. **Section 5.5, the consumer's protocol.** Step 4, "sleep on the port (bound to my event, one-shot, re-armed by `port_rearm`)", reads: sleep on the port, where my channel end is bound with EDGE. The binding is made before the flag of step 2 is raised, and the ring is re-checked after it (step 3), so a ring between the two is an edge the sleep sees. Step 5, "on waking, clear the flag, clear the event bits I will service, go to 1", reads: on waking, clear the flag and go to 1. There are no bits to clear.

3. **Section 5.5, the producer (the correction).** "Producer: after publishing entries (release), if the consumer's flag reads 1 **and** the ring was empty before this publish, signal bit 0; otherwise count `doorbells_suppressed`" is replaced by: **after publishing entries (release), if the consumer's flag reads 1, signal bit 0; otherwise count `doorbells_suppressed`.** The second condition lost a wake-up: a ring that already held an entry the consumer had not seen, published before it raised its flag, stayed unannounced (the S8 review of 2026-11-15, finding 4). The safety poll's paragraph, as amended on 2026-12-14, is unchanged: `netdrv`'s 10 ms safety poll stays (OD386).

4. **Sections 4.1, 4.2 and 8.1: no doorbell events.** In the table of 4.1, "the doorbell events" goes from the rows of `netdrv` and `netd`. In 4.2, "the two doorbell events" goes from what `netsup` holds. In 8.1, "the `drv_to_net` event and the driver control channel" reads "the driver control channel, which also carries the doorbell".

5. **Section 6.5, ICMP.**
   - "Destination unreachable received: counted only (S8 has no connected UDP)" reads: a port unreachable for a **connected** UDP endpoint (6.6) sets that endpoint's error bit and its pending error, `ConnRefused` (7.2). Any other destination unreachable is counted only.
   - "We send **destination unreachable (port unreachable)** for a UDP datagram to a port with no endpoint, at most 10 per second in all" reads: for a UDP datagram to a closed port, loopback included, rate-limited per peer as Linux does (`icmp_ratelimit`): one a second to each peer after a burst of six. "never for broadcast destinations" stands. In section 10, the row "Echo replies sent, port unreachables sent | 100 per second, 10 per second" reads "100 per second; one a second per peer after a burst of six".

6. **Section 6.6, endpoints.** An endpoint may be **connected** to one remote address and port (`ConnectUdp`, 7.2).
   - A connected endpoint drops other senders' datagrams before they are queued or charged, and counts them. Datagrams already queued when it connects stay, as on Linux.
   - A `ConnectUdp` to `AF_UNSPEC` disconnects it.
   - The lookup of a datagram's endpoint is: exact (local, remote), then the wildcard, both by map. Its cost does not grow with the number of endpoints.

7. **Sections 7.1 and 7.2, the endpoint channel.**
   - **`ConnectUdp`** is a call on a UDP endpoint's channel: connect to `(addr, port)`, or disconnect. It is answered at once.
   - **`Query`** is a call on every endpoint channel (S9-SPEC 8.2, as amended on 2026-12-20). For a UDP endpoint it answers the binding, the connected peer if there is one, and the pending error, which it takes once.
   - **The error bit.** The stack sets a user bit on a connected UDP endpoint's channel with `object_signal_peer` when a port unreachable arrives for it, and lowers it when `Query` takes the error, as Linux clears `POLLERR` once `SO_ERROR` is read. `poll` gives it as `POLLERR`, and the next call on the socket answers `ECONNREFUSED`.
   - A received datagram is read straight into the caller's buffer: the header apart, the payload in place, with no copy in between. `MSG_PEEK` peeks the front message, and `MSG_TRUNC` gives its real length.
   - In 7.1, the reservation "notice codes 16 to 21" is retired with the notices of S9-SPEC 8.2 and 8.4: the codes are never reused.
   - The ops' numbers are `proto::net`'s, golden-tested.

8. **Section 7.5, the client library (`rt::net`).** The amendment of 2026-12-17 (second) stands: every call takes a deadline, which may be "none", and there is no default.
   - **A call that would wait tries once.** It answers at once, or says which object and which signals to wait on. A program that blocks waits on those signals itself, so it waits where its other waits are. `rt::net` gives Rust programs a thin waiting wrapper over `object_wait`, under the caller's deadline.
   - The API sketch gains `udp.connect(addr, port)`, `udp.disconnect()` and `query()` on every endpoint, and `udp.recv` reads into a buffer the caller gives.

## OS-ARCHITECTURE

### Amendment 2026-12-20: a call that times out says whether the server had the request, in every protocol (OD431) — **user-approved**

*Epic `ipc-kernel`; **beyond the list**.*

*(The approval paragraph is written when the owner approves.)*

It changes the amendment of 2026-12-17 (OD421). The kernel's rule is KERNEL-V1-SPEC's, as amended the same day.

1. "What stays is the warning: **a call that ends with TIMED_OUT has an unknown outcome**, since the server may have acted." is replaced by this:
   - **A call that ends with TIMED_OUT says whether the server had the request.** Its second result is 1 when the server had not read it: the kernel took it back, the server never sees it, and its handles are back in the caller's table. Nothing happened.
   - Its second result is 0 when the server had read it. Then the outcome is unknown, since the server may have acted.
   - "A program that needs to know asks the server about the state. It does not resend the request." stands, for the second case.
2. "withdraws a request the server has not read when the call is abandoned" also holds for a call whose deadline passes and for a caller that is killed.

### Amendment 2026-12-20 (second): the process server is one daemon for the machine, `exec` keeps the PID, and the console sends signals (OD392, OD432, OD435) — **user-approved**

*Epic `signals`; **beyond the list**.*

*(The approval paragraph is written when the owner approves.)*

It changes sections 9 and 14.

1. **The process server (section 9).** "PIDs, `wait` and signals live in a userspace **process server** mapping PIDs to handles" stands, made precise: the process server is `pidd`, one daemon for the machine. PIDs are global, and a program sees the PIDs of its own scope and of the scopes nested inside it (OD435, OD441). A program's scope is its session's, or a new one nested in its starter's when it was started with a new scope by a sandboxing command; the default confined namespace makes no new scope. Scopes nest as Linux's PID namespaces do: a starter sees into the scope it made, and the program inside cannot see out. The root scope, of `init`, contains every scope. If `pidd` dies, the sessions end. USER-VIEW-SPEC (as amended today) describes it.

2. **`exec` (section 9).** `exec` stays spawn-and-replace, with no kernel operation (OD134). The new program is a new process that takes the caller's PID, parent and process group, and the caller ends, so a PID names one process before and after.

3. **Signals (section 9).** The row of the amendment of 2026-11-18, "The kernel provides exception channels, thread suspend and thread state; signals are composed from them in user space", stands. The suspend it names includes the suspend that stops a thread only at its return to user code (KERNEL-V1-SPEC 3.6, as amended today; OD432).

4. **The console server (section 14).** "Ctrl-C simply terminates the foreground job; real signal semantics later." is replaced: Ctrl-C, Ctrl-\\ and Ctrl-Z send SIGINT, SIGQUIT and SIGTSTP to the terminal's foreground process group, and Ctrl-] always ends it (OD436).

## R-SPEC

### Amendment 2026-12-20: a call that times out says whether the server had the request (OD431) — **user-approved**

*Epic `ipc-kernel`; **beyond the list**.*

*(The approval paragraph is written when the owner approves.)*

It changes the amendment of 2026-12-17 (OD421). The kernel's rule is KERNEL-V1-SPEC's, as amended the same day.

1. "What stays is the warning: **a call that ends with TIMED_OUT has an unknown outcome**, since the server may have acted." is replaced by this:
   - **A call that ends with TIMED_OUT says whether the server had the request.** Its second result is 1 when the server had not read it: the kernel took it back, the server never sees it, and its handles are back in the caller's table. Nothing happened.
   - Its second result is 0 when the server had read it. Then the outcome is unknown, since the server may have acted.
   - "A program that needs to know asks the server about the state. It does not resend the request." stands, for the second case.
2. "withdraws a request the server has not read when the call is abandoned" also holds for a call whose deadline passes and for a caller that is killed.

## S4-SPEC

### Amendment 2026-12-20 (second): a started program's descriptors travel as one bundle, and the `Descriptors` role (OD389, OD399, OD428) — **user-approved**

*Epic `descriptors`; in the list the owner approved.*

*(The approval paragraph is written when the owner approves.)*

It changes sections 4, 5 and 6, and adds to the spawn grant's request (OD118).

1. **The bundle (OD428).** A C program that starts another passes its descriptors as **one handle**: a channel end, the **bundle**. Only the program that writes it and the program that reads it look inside. The shell and the launcher pass it on unread, so they need no new trust and no larger limits.
   - The bundle holds a header (a version and a count), then **one record per open description**, not per descriptor: its kind, its status flags, the descriptor numbers that share it, a body the kind needs, and the count of its handles.
   - Every kind of descriptor has a record. Those of the C library's own kinds:

     | Kind | Handles | Body |
     |---|---|---|
     | File | its connection, its stream | path, mode |
     | Pipe end, standard stream, `socketpair` end | the socket end | which way, whether it is the terminal |
     | eventfd | the event, the counter VMO | semaphore mode |
     | timerfd | the timer | the clock |
     | signalfd | none | the mask (the receiver hears its own signals) |
     | epoll | none | each registration: descriptor, events, data |
     | pidfd | the process handle | none |
     | memfd | the VMO, its stream | none |
     | Working directory | its connection | the path |

   - A description whose status flags are shared across processes also carries its description event (USER-VIEW-SPEC, the amendment of 2026-12-20).
   - The handles are duplicates with the rights the description has. A program gives away only handles it holds.

2. **Writing a bundle.** The sender makes a channel pair and sets the capacity of the end it will pass to what the records need (`channel_set_capacity`). It writes every record, in messages of at most 253 handles, closes its own end, and only then sends the start request.
   - So the bundle is whole before the new program runs, and no one waits for the new program to read it.
   - A bundle has no count of its own. It is as many messages as its records need.
   - The sender makes the bundle and pays for it.

3. **The spawn grant's request (OD118) carries it.** A flag bit of the request says that it carries a bundle, as another says that it carries a strings VMO. The bundle's place among the request's handles is `proto::spawn`'s golden. The request still carries the three standard-stream handles.
   - The shell neither reads nor opens the bundle. It passes it to the launcher as the role `Descriptors`.
   - The stages the shell starts for itself (section 8) carry no bundle.

4. **Section 5: the role `Descriptors`.** The startup message gains the role `Descriptors`, the bundle. Its number is `proto::startup`'s. Like every role it appears at most once.
   - The roles `STDIN`, `STDOUT` and `Stderr` stay, for programs without the C library.
   - The C library reads the bundle before `main`, to the end of the channel: the last message and then the closed end, which the sender left before the program began. It then closes the bundle.
   - **The reader trusts nothing.** An unknown kind, a number given twice, or handles missing refuse that record: its handles are closed and the program starts without it. A refused record never refuses the program.
   - A record for descriptor 0, 1 or 2 wins over the stream roles.
   - Epoll records are rebuilt last. A registration whose descriptor did not come is dropped, as a close would drop it.
   - A program that ends before it reads its bundle leaks nothing: the bundle closes with it, and the handles queued in it close with the channel.

5. **Section 6: the launcher forwards a bundle unread.** The launcher forwards the `Descriptors` handle as it forwards a strings VMO and every other handle: it never maps, opens or reads it.

6. **Section 4, the authority table.** The launcher's row, "(per request) the image VMO, STDIN/STDOUT sockets, directory connections", becomes "(per request) the image VMO, STDIN/STDOUT sockets, directory connections, a descriptor bundle". A bundle adds no authority to the table: what it holds is what the program that wrote it held, and USER-VIEW-SPEC (the amendment of 2026-12-20) says how this meets the shell's policy.

### Amendment 2026-12-20 (third): a call that times out says whether the server had the request; no system-wide IPC budget (OD430, OD431) — **user-approved**

*Epic `ipc-kernel`; **beyond the list**.*

*(The approval paragraph is written when the owner approves.)*

It changes the amendment of 2026-12-17 (OD421) and section 11. The kernel's rule is KERNEL-V1-SPEC's, as amended the same day.

1. "What stays is the warning: **a call that ends with TIMED_OUT has an unknown outcome**, since the server may have acted." is replaced by this:
   - **A call that ends with TIMED_OUT says whether the server had the request.** Its second result is 1 when the server had not read it: the kernel took it back, the server never sees it, and its handles are back in the caller's table. Nothing happened.
   - Its second result is 0 when the server had read it. Then the outcome is unknown, since the server may have acted.
   - "A program that needs to know asks the server about the state. It does not resend the request." stands, for the second case.
2. "withdraws a request the server has not read when the call is abandoned" also holds for a call whose deadline passes and for a caller that is killed.
3. **Section 11, the "Known limit"** (OD430). "the kernel's global IPC budget (2 MiB) is shared and ambient: a confined program can fill it with sockets and make writes fail system-wide until Q9; services treat `NO_MEMORY` as in sections 7 and 9" is replaced by: there is no system-wide budget of queued bytes. Queued data is charged to the job that pays for it, at its true size, and a socket's pages to the job that made it, so what a confined program queues refuses nobody else's writes. Services treat `NO_MEMORY` (the machine's memory is out) as in sections 7 and 9.

### Amendment 2026-12-20 (fourth): a bound local socket is a node, and two operations make and reach it (OD398, OD434) — **user-approved**

*Epic `sockets`; in the list the owner approved. Its draft for a listed spec also changes sections the list did not name; the draft says which.*

*(The approval paragraph is written when the owner approves.)*

It changes section 7.

1. **A node may be a socket.** A socket node has a name, a mode, an owner and times, as every node has, and holds one handle: the write end of the bound socket's channel. The server keeps that handle and never reads or writes through it. The account that made the node pays for it, the handle included, as for any node.

2. **`MkSock(name, mode, type, flags)`**, an operation of a directory connection, carries exactly one handle: the write end of the socket's channel.
   - It needs CREATE on the connection. A name that is taken is `EXISTS`.
   - `type` is stream, datagram or sequenced packet.
   - With the flag `WITH_OWNER`, the server binds the handle for PEER_CLOSED and removes the node when the socket's owner closes its end or dies. Without it, the node stays when the owner goes.

3. **`ConnSock(path)`**, an operation of a directory connection, reaches a socket node.
   - It needs WRITE on the connection, as an `Open` for writing does.
   - It answers the node's type and a duplicate of the node's handle with WRITE, WAIT, INSPECT, SIGNAL_PEER, TRANSFER and DUPLICATE.
   - **It never waits for the socket's owner.** An owner that is gone shows as the channel's peer closed, which the C library reports as `ECONNREFUSED`.

4. **The other operations on a socket node.** `Stat` and each `ReadDir` entry give the node's kind as a socket (`S_IFSOCK`). `Open` of a socket node is refused with a new status, `IS_SOCKET`, which the C library maps to `ENXIO`, as Linux answers an `open` of a socket. `Unlink`, `Rename` and the mode are as for any node. Removing a socket node closes its handle.

5. **`/run`.** The session's memfsd has a directory `/run`, made when the session starts and writable by the session's programs, beside `/tmp`. A program started with a new process scope (USER-VIEW-SPEC, as amended today) gets a `/run` of its own; every other program uses its session's. "`/tmp` is the only writable subtree" reads "`/tmp` and `/run` are the writable subtrees".

6. **A server that cannot hold a channel** answers `MkSock` with NOT_SUPPORTED (`EOPNOTSUPP`). The disk file system does: a disk cannot hold a channel.

7. The operations' numbers and the number of `IS_SOCKET` are `proto::file`'s, golden-tested. `IS_SOCKET` is listed in FILE-STATUS (the amendment of 2026-11-30), mapped to `ENXIO`.

### Amendment 2026-12-20 (fifth): the `Process` and clock roles, the launcher binds a PID, the console signals process groups, and `init` starts `pidd` (OD263, OD392, OD432, OD435, OD436) — **user-approved**

*Epic `signals`; in the list the owner approved.*

*(The approval paragraph is written when the owner approves.)*

It changes sections 4, 5, 6, 8, 10 and 11. The process server `pidd` and what it keeps are in USER-VIEW-SPEC (as amended today).

1. **The `Process` role (section 5).** A program's startup carries the role `Process`: its own connection to `pidd`.
   - The connection comes from `RESERVE`, which the starter sends on its own connection. For an exec's new image it comes from `EXEC_PREPARE` (item 3).
   - `pidd` knows the program by this connection and by nothing it says. No message carries a PID as proof.
   - `rt::startup` sends `HELLO` on it before `main`, in Rust programs too. The answer gives the PID, the parent's PID and the process group, which the C library keeps.

2. **The launcher binds the PID before the program runs (section 6).** `RESERVE` also gives the starter a **bind token**: a channel end that can be used once.
   - The launch request carries the token beside the descriptor bundle.
   - The launcher sends `BIND(process handle)` on the token **before `process_start`**. A launcher that cannot bind starts nothing and answers with the failure.
   - `pidd` refuses a bind of a process that already has an entry.
   - A reservation whose token closes unused is dropped. An asker that dies after the launcher has its request leaves a program with a PID, an orphan like any other.
   - The launcher tags the `/proc` connection it forwards with the program's PID, so that `/proc/self` names the program.

3. **Exec through the launcher (section 6).** An exec's new image is started by the launcher in the caller's job, not in a job of its own. Its request carries the connection `EXEC_PREPARE` gave and the caller's bundle. A refusal is answered before anything changes, with the status the C library turns into ENOENT, EACCES, ENOEXEC, E2BIG or ENOMEM.

4. **The clock roles (section 5).** The launcher gives every program two more roles: `Clock`, a read-only view of `clockd`'s page, and `ClockStep`, the event `clockd` raises at each step of the clock, with WAIT only (FS-SPEC 7, as amended today).

5. **The console holds no process handle (sections 4, 8 and 11).**
   - `consoled` keeps, for each terminal, its session and its foreground process group. It signals through a connection to `pidd` that may signal only that terminal's session.
   - INTR, QUIT and SUSP send SIGINT, SIGQUIT and SIGTSTP to the foreground group, every member of it (OD263).
   - **Ctrl-]** (0x1D) sends SIGKILL to the foreground group (OD436). `consoled` takes it before any mode of the terminal, so no program sees it or can turn it off. At the shell's own prompt it does nothing. The profile may name another control key, or none, and `sessiond` gives it to `consoled` with the terminal.
   - The shell gives the terminal to a pipeline's group with `tcsetpgrp`, through `pidd`, which checks that the group is in the terminal's session and tells `consoled`.
   - `consoled` publishes the foreground group in a read-only page that each of the terminal's clients maps.

6. **Sentences replaced by item 5.**
   - Section 4, the row of `consoled`: "`KILL|WAIT|TRANSFER`-only duplicates of foreground job handles" becomes "a connection to `pidd` that may signal only its terminal's session".
   - Section 8, Ctrl-C: "consoled (1) calls `process_kill(h, -130)` on every handle of the foreground set (no IPC needed, so it works when the IPC budget is exhausted; `BAD_STATE` from an already-dead job is fine)" becomes "consoled (1) sends SIGINT to the foreground group". Steps (2) to (4) stand.
   - Section 8: "The foreground set is registered by the shell on the control channel (`SetForeground(n <= 16 handles)`, `ClearForeground`; handles carry only `KILL|WAIT|TRANSFER`); a Ctrl-C between spawn and `SetForeground` is lost (documented race: the shell registers before releasing the children, see below)." is replaced by item 5's `tcsetpgrp`. Item 2 of the amendment of 2026-12-15 (programs, sessions and services have no job limits of their own), on `SetForeground` and `AddForeground`, goes with it.
   - Section 8, spawning: "Before releasing any stage the shell registers every stage's process handle with `consoled`" becomes "Before releasing any stage the shell puts every stage in the pipeline's process group and gives that group the terminal".
   - Section 8, pipelines: "After Ctrl-C a killed stage prints `[exit -130]`" becomes "A stage that SIGINT's default action ended prints `[exit -2002]`", the code of a program ended by a signal's default action, `-2000 - signal` (OD122).
   - Section 11: "consoled can only `KILL`" becomes "consoled holds no process handle, and may signal only its terminal's session".

7. **`init` starts `pidd` (section 10).** `pidd` is one daemon for the machine. `init` starts it before any session. If `pidd` dies, its state cannot be rebuilt: `init` ends every session, starts `pidd` again, and starts the sessions anew, as a Unix machine does when PID 1 dies.

### Amendment 2026-12-20 (sixth): a running program's file is not written (OD426) — **user-approved**

*Epic `dynlink`; in the list the owner approved.*

*(The approval paragraph is written when the owner approves.)*

It adds to section 7 and to the amendment of 2026-12-17 (second), executing a file.

1. **A file that is executing is not opened for writing, as on Linux.** While anything holds a file with EXECUTE (a view made by the exec form of `GetVmo`, or a region mapped from one), an `Open` of it with WRITE, and a `SetSize` of it, are refused with the status `TEXT_BUSY`. The C library answers `ETXTBSY`.
2. **A file that is open for writing is not executed.** While anything holds the file with WRITE (a stream, a view or a region), the exec form of `GetVmo` is refused with `TEXT_BUSY`.
3. **The server goes by the kernel's counts.** The kernel reports, for a file's VMO, how many holders can execute and how many can write, exactly as of the close that ended the last one (KERNEL-V1-SPEC, the amendment of 2026-12-20, item 7). The server keeps no count of its own, since it hears of a closed connection later and a stream may outlive its connection. The view the exec form answers is counted from the moment it is made, so a writer cannot slip in before the program is mapped.
4. **Renaming and removing are not refused.** An installer writes a new file and renames it over the old; programs that are running keep the file they started from.
5. **Shared libraries follow the same rule,** since they are mapped the same way.
6. **Statuses.** `TEXT_BUSY` is listed in FILE-STATUS (the amendment of 2026-11-30).

## S7-SPEC

### Amendment 2026-12-20: a C program's first three descriptors and the terminal mark come from its bundle (OD428) — **user-approved**

*Epic `descriptors`; **beyond the list**.*

*(The approval paragraph is written when the owner approves.)*

It changes sections 3 and 5.

1. **Section 5, "fds 0-2 from the startup roles (S7a)"**, becomes: "descriptors 0 to 2 from the bundle when it has records for them, and from the startup roles otherwise (S7a; S4-SPEC, the amendment of 2026-12-20 (second))". Every other inherited descriptor comes from the bundle, at its own number.

2. **Section 3, "`isatty(fd)` is therefore `STDIO=tty && fd < 3`"**, becomes: "`isatty(fd)` is true when `fd`'s description is the terminal: a standard stream the shell marked with `STDIN=tty` or `STDOUT=tty`, or an inherited description whose record says it is the terminal, at any number". A `dup` of the terminal is the terminal.

3. **The environment carries no description.** The `tty` marks the shell sets stay, for the programs the shell starts. No other environment variable says what a descriptor is: what a C program passes to a program it starts travels in the bundle.

### Amendment 2026-12-20 (second): one thread block, ELF TLS, a thread's signal state, and the wall clock (OD391, OD423, OD432) — **user-approved**

*Epic `signals`; in the list the owner approved.*

*(The approval paragraph is written when the owner approves.)*

It changes sections 1 and 5.

1. **ELF TLS (section 1).** "no `__thread` / `PT_TLS`" in the non-goals is replaced: C's `_Thread_local` and `__thread`, and Rust's `#[thread_local]`, are supported, in RISC-V's TLS variant I. errno and the other fields of the thread block keep their accessor functions (`__errno_location`), so the C ABI stays the boundary.

2. **One block per thread.** Each thread has one allocation laid out as `[thread block][static TLS block]`. `tp` points at the start of the static TLS block, and the thread block lies below it, at negative offsets.
   - The thread block is one structure, owned by `libos.so`. The runtime and the C library do not each have their own.
   - Its first field is the pointer to the thread's DTV, at a fixed offset that the loader and `__tls_get_addr` agree on. Its magic check moves with it.
   - It holds errno, the key values, the join state, and the thread's signal state (item 5).

3. **Static TLS.** Before `main`, the startup lays out the static TLS block: for a static program from its own PT_TLS, and for a dynamic one from the PT_TLS of the executable and its initial `DT_NEEDED` set, as the loader places them.
   - Each module has a fixed offset in the block. Its `.tdata` image is copied and its `.tbss` zeroed.
   - This serves the local-exec and initial-exec models.
   - The block's size is fixed when the process starts. A thread's block is made from that size when the thread is made. A refused allocation fails the thread's creation with NO_MEMORY, which `pthread_create` returns as EAGAIN.

4. **Dynamic TLS.** Each thread has a DTV: a generation and a pointer for each module. `__tls_get_addr(module, offset)` serves the general-dynamic and local-dynamic models.
   - TLS is never made lazily, as in musl (OD441). When `dlopen` loads a module with TLS, it makes the module's block, and room in the DTV, for every thread the process has. A thread made later gets blocks for every module loaded at that moment.
   - `__tls_get_addr` never allocates, so it cannot fail.
   - A refused allocation fails the call that asked for it, and ends no thread or process. `dlopen` returns NULL, `dlerror` says the memory ran out, and the module is not loaded. `pthread_create` fails with EAGAIN.
   - Making blocks for every thread at `dlopen` is a walk over the caller's own threads. Its cost is bounded by the threads the caller made, and it is done in the process, outside any kernel lock.
   - Daemons may `dlopen` modules with TLS like any program.

5. **A thread's signal state lives in its block.** The block has named room for: the signal mask; the pending set, an atomic word; the alternate signal stack; the library's depth; the restart mark (a handler without `SA_RESTART` ran); the ids of the calls it has parked, four at most; the count of its live signal frames; and the word its signal return sleeps on.
   - `pthread_sigmask` sets the caller's mask. A new thread starts with its creator's.
   - The process keeps the table of actions and a pending set of its own.

6. **`fork`.** The child's thread keeps the parent's thread's layout. Only the calling thread survives, as POSIX says.

7. **Sentences replaced (section 5).**
   - S7c-3b: "A thread's state (its `errno`, key values, join state) is a thread control block that `tp` points to: `run_main` sets it for the main thread, the thread trampoline for the others (the kernel starts threads with `tp` = 0 and keeps a thread's `tp` across traps)" is replaced by item 2. A thread's `tp` is the one its maker passes to `thread_spawn` (SCHED-SMP-SPEC 5.4, as amended today).
   - The same paragraph's "thread-specific keys (no destructors run)": key destructors run when a thread exits.
   - The list of the C library: "Thread state (errno, the key table) is a block addressed by `tp`: the kernel saves and restores a user `tp` per trap and zeroes it at thread start, so `_start` and the thread trampoline set it" is replaced by item 2.
   - The same list's "`signal.h` (`signal` records and returns `SIG_DFL`, `raise` aborts)": `signal.h` is the POSIX interface of USER-VIEW-SPEC section 4, as amended today. `setjmp.h` also has `sigsetjmp` and `siglongjmp`, which save and restore the mask.

8. **The wall clock (section 5).** "wall time is `clock_get` plus an offset of 0 (no RTC yet, documented)" and "`CLOCK_REALTIME`, which is time since boot" are replaced. `CLOCK_REALTIME` is the wall clock, read from `clockd`'s page with no system call (FS-SPEC 7, as amended today). A timed wait against it turns the absolute time into a monotonic one, and turns it again when the clock steps.

## S9-SPEC

### Amendment 2026-12-20 (second): a socket's close-on-exec mark, and its nonblocking and read-shut flags belong to the open description (OD389, OD399, OD428) — **user-approved**

*Epic `descriptors`; **beyond the list**.*

*(The approval paragraph is written when the owner approves.)*

It changes section 9.2.

1. **The `socket` row**, "with `SOCK_NONBLOCK`/`SOCK_CLOEXEC` accepted", becomes "with `SOCK_NONBLOCK` and `SOCK_CLOEXEC` honoured": `SOCK_CLOEXEC` marks the descriptor close-on-exec, as `accept4`'s flag does (USER-VIEW-SPEC, the amendment of 2026-12-20).

2. **The `shutdown` row**, "`SHUT_RD` only marks the descriptor", becomes "`SHUT_RD` marks the open description, for every descriptor and every process that holds it; a blocking read in any of them ends".

3. **The `fcntl` row**, "a flag on the descriptor", becomes "a flag of the open description, shared by every process that holds it; set by another process, it does not end a wait already under way".

4. Both flags are bits of the description's event once the description has crossed to another process (OD428). A description that never left its process keeps them in its own memory.

### Amendment 2026-12-20 (third): an empty client socket always takes the stack's write, so no stream is reset for the client's quota (OD429, OD430) — **user-approved**

*Epic `ipc-kernel`; **beyond the list**.*

*(The approval paragraph is written when the owner approves.)*

It changes the amendment of 2026-12-20 (OD425, the timer rule) and section 3.3. The kernel's socket rules are KERNEL-V1-SPEC's, as amended the same day (OD429): a socket's pages are charged to the job that made it, one page per end is made and paid for with the socket, and an end with nothing unread always takes a write.

1. **The opening paragraph of the amendment of 2026-12-20.** "with nothing unread at the reader no read can help, and the write answers QUOTA or NO_MEMORY with WRITABLE as it was" is replaced by: with nothing unread at the reader, the write is taken, at least in part, so QUOTA is never an answer of `socket_write`. "the writing end's WRITABLE goes low until the reader's next read that takes bytes" now reads: until a read gives a page back, so that the room reaches what the writer needs.
2. **Item 2 of that amendment.** SHOULD_WAIT keeps its meaning: keep the bytes in R and wait for WRITABLE. The case "QUOTA or NO_MEMORY means no read of this socket can make room" cannot arise for the stack's ordinary write, since the client's socket takes a write whenever it holds nothing unread. A status other than OK and SHOULD_WAIT from a data write is still an end of the stream: the stack resets it with reason 3, and the peer is sent an RST.
3. **Item 3 of that amendment.** "a client at quota with nothing unread is reset (item 2)" is replaced by: a client at quota with nothing unread takes the write.
4. **Item 4 of that amendment.** "(with nothing unread at the client it would return QUOTA, which is NR14's second test)" is replaced by: with nothing unread at the client, the write is taken.
5. **Item 6 of that amendment, Q27 (c).** "with nothing unread and the quota spent elsewhere, the stream is reset (reason 3) and `client_quota_wait` counts" is replaced by: with nothing unread and the quota spent elsewhere, the write is still taken and the transfer completes.
6. **Item 7 of that amendment.** `client_quota_wait` counts data writes refused with a status other than SHOULD_WAIT, each of which resets its stream. With the kernel's rule it stays at 0 for ordinary writes.
7. **The tests of that amendment.** `net_a_client_with_no_quota_left_is_reset_not_retried` checks instead that a client whose quota is spent elsewhere, with nothing unread, still receives the stream.
8. **Section 3.3, the rows on the kernel socket.** "A kernel socket end has a 64 KiB inbound buffer" now reads: a socket end's capacity is 64 KiB unless its reader sets another with `socket_set_capacity`. "both ends are charged to the job that created the pair" stands: the pages are charged to the maker as they hold data, and one page per end from the start. "No call returns a socket's fill level" is replaced by: the SOCKET topic of `object_get_info` reports the bytes queued, the capacity, the peer's free room, and the bytes ever queued and taken at each end. The 2 MiB system budget of the same table (the `MAX_IPC_BYTES` row), of section 4.6's last bullet and of risk 2 in section 16 is gone: there is no system-wide count of queued bytes (OD430).

### Amendment 2026-12-20 (fourth): a connection's state is signal bits and a record in `netd`; `accept` is a call; sockets are inherited; AF_UNIX (OD389, OD390, OD398, OD427, OD429, OD434) — **user-approved**

*Epic `sockets`; in the list the owner approved. Its draft for a listed spec also changes sections the list did not name; the draft says which.*

*(The approval paragraph is written when the owner approves.)*

It changes sections 4.4, 6, 8.2 to 8.5 and 9.2 to 9.4, and the amendment of 2026-11-30 on cookies (item 15). Items 16 and 17 list sentences elsewhere in this document that the change makes stale. The signal bits are the kernel's (KERNEL-V1-SPEC, as amended on 2026-12-20: `object_signal_peer` sets user bits on the other end of a channel or socket, and a bit set before a shutdown or a close is seen no later than it).

**The rule behind every item.** What a connection has been through is kept where every holder of its socket sees it: in signal bits on the client's objects, which `netd` sets, and in a record in `netd`, which any holder may query. Nothing is told once, to whichever process reads first. `netd` never holds a call open for something that may take long: such a wait is a signal bit the client waits on.

1. **Section 4.4, the stream (OD429).** "A stream is the endpoint channel (control) plus a kernel socket pair the client creates" stands.
   - The kernel socket's room is no longer a fixed 64 KiB. Each end's capacity (`socket_set_capacity`) is set by the holder of that end. A client's end has the capacity `SO_RCVBUF` and `SO_SNDBUF` give it: the C library sets the stack's buffer and its own end of the kernel socket to the same figure. The stack never sets the capacity of a client's end.
   - **Receive autotuning does not grow a client's end.** The stack may grow its own receive buffer. The window it advertises counts its own buffer's free room plus the free room of the client's end, which it reads from the SOCKET topic. So a large `SO_RCVBUF` opens a large window, and the kernel socket does not throttle it. **A difference from Linux**, whose autotuning grows the receive buffer the program reads from: here a program that wants a larger window than the default sets `SO_RCVBUF`.
   - Capacity is a ceiling, not a charge. The client's job pays for one page per end when it makes the pair, and for more pages as data queues.
   - In "Options 1 and 3 differ only in who calls `socket_create` and in how accepts are posted", read "and in how a connection is accepted" (item 7).

2. **Section 6, memory (OD427, OD429).**
   - The table's row "A posted accept" goes. There are no posted accepts. A connection that waits in a listener's accept queue, with what it has received, is charged to the listener's account.
   - An accepted connection's socket is made, and charged to the caller of `accept`, when that `Accept` is matched with a queued connection (item 7). The listener's charge for it ends then.
   - In the row "A and B", "up to 64 KiB each" reads: one page per end from the start, then pages as data queues, up to the capacity of item 1. The job that made the pair pays: the connecting program for a connection it made, the accepting program for one it accepted.
   - In section 6.2, "on `Connect`, or when a SYN takes a posted accept" reads "on `Connect`, or when a connection is established on a listener". "a dropped SYN and an `AcceptStarved` notice to the listener (at most one a second)" reads "a dropped SYN, counted (`tcp_listen_overflow`)". There is no notice.

3. **Section 8.2, the stream endpoint channel: the requests.**
   - **`Connect` is a call.** It carries one handle, the client's end of the socket pair, and is answered at once: started, or refused with a status (for example `BadHandle`, `NoRoute`, `NotConfigured` or `AlreadyConnected`). The outcome of a started connect is a signal bit (item 6). It has no cookie.
   - **`Query`** is a call on every endpoint channel: stream, listener and UDP. It answers the state, the local and remote address, the buffer sizes, the options, and the pending error. **The pending error is taken once, in `netd`**, so `SO_ERROR` gives it to one holder and then reads 0 for all. The stack keeps a connection's record, after the connection has ended too, until its endpoint channel closes.
   - **`SetOption`** sets `NODELAY`, the send and receive buffer sizes, and `LINGER_ABORT`. With `LINGER_ABORT` set, the close of the endpoint channel by its last holder aborts the connection (an RST) instead of draining it.
   - **`WatchDrain`** asks the stack to raise user bit 4 on the client's socket once the peer has acknowledged every byte written so far. Nothing is shut down by it.
   - `Abort` stays as it is.
   - The ops' numbers are `proto::net`'s, golden-tested.

4. **Section 8.2: the notices go.** The table of codes 16 to 19 (`Connected`, `ConnectFailed`, `PeerFin`, `Reset`), the revision that sends `Connected` and `Accepted` as `CONN_INFO` (op `0x84`), and "A refused `Connect` or `Accept` ... is answered with a `CONNECT_FAILED` notice" are replaced by item 6 and by the answers of item 3. Notice codes 16 to 21 and op `0x84` are retired: they are never reused. The reason of a reset (the peer, a retransmission that gave up, a local abort, the link going away) is the pending error that `Query` gives.

5. **Section 8.3, a passed socket.** The stack also checks that the socket end it is given has SIGNAL_PEER, since it sets the client's bits through it. The same checks apply to the channel and socket an `Accept` carries (item 7). Failure is `BadHandle`, and the handles are closed.

6. **Section 8.5, end-of-file and reset: the rule.** The section is replaced.
   - The stack sets user bits on the **client's socket end** with `object_signal_peer`:

     | Bit | Meaning |
     |---|---|
     | 0 | connected |
     | 1 | the connect failed; `Query` gives the reason |
     | 2 | clean end: the peer's FIN, after every byte before it was written into the socket |
     | 3 | reset; `Query` gives the reason |
     | 4 | drained (`WatchDrain`, item 3) |

   - Bits 0 to 3 are levels. They are never cleared, and every holder of the socket sees them.
   - **The stack sets the bit first, then shuts or closes its socket end.** The kernel's order rule means a holder that sees the shutdown or the close also sees the bit.
   - So end-of-stream on the data socket is a clean end-of-file if bit 2 is up. With bit 3 up, or the socket peer-closed with neither bit 2 nor bit 3, it is `ECONNRESET`.
   - A stack that dies closes its socket ends without setting either bit, so every connection it held reads as reset (N18).

7. **Section 8.4, the listener: `accept` is a call (OD390, OD427).** The section is replaced. The listener's `Open` still carries its backlog (the amendment of 2026-12-15, item 14).
   - **`Accept`** is a call on the listener's channel. It carries two handles, the stack's halves of a fresh channel pair and a fresh socket pair that the accepting program made. So the accepting program pays for them.
   - It takes the oldest established connection of the listener's accept queue and answers with its local and remote address. The connection is then served on the channel and socket it carried, as any stream.
   - With no connection waiting, it answers the new status `NoneWaiting` and closes both handles.
   - **The charge is made at the match.** When an `Accept` is matched with the connection at the head of the queue, the connection's socket is made and charged to the caller of `Accept`. If the charge is refused, the `Accept` answers `NoBuffers` (`ENOBUFS`, as Linux with no memory for a socket). The connection stays at the head of the queue, and the bit below stays up.
   - **A caller that has gone loses nothing.** An `Accept` that comes back unread, because its caller went before the stack read it, leaves the queue as it was. If the stack had matched it and its reply comes back `CALLER_GONE` (OD421), the stack closes the halves that call carried and puts the connection back at the head of the queue, with the bit up. The stack moves no data into the carried socket before its reply is delivered, so nothing is lost. The connection waits for the next `Accept`.
   - **User bit 0 on the listener's channel means a connection waits.** The stack sets it at every arrival, also when it is already up, so an edge-triggered binding (EPOLLET, EDGE) hears each arrival. It clears the bit **before** it answers the `Accept` that empties the queue.
   - A client looks at the bit first and makes the two pairs only when it is up. On `NoneWaiting`, another holder took the connection, and the client waits for the bit. That is a wait for an event: the bit was cleared before the answer was sent.
   - **A recorded exception to "wake only those who can proceed".** One arrival raises a level that every process blocked on this listener sees. Each looks; the first to call takes the connection, and a later one may be told `NoneWaiting`. The cost is bounded by the processes blocked on one listener. A pool that wants one wake per connection waits with one port for all its threads.
   - `Accepted` (code 20), `AcceptStarved` (code 21), posted accepts and their limit are gone. A SYN the listener cannot take is dropped and counted (`tcp_listen_overflow`).

8. **Section 9.2, the stream rows.**
   - `connect` (TCP): `Open{TcpStream}`, `socket_create`, then the `Connect` call with one end. A refusal is its errno. Then the client waits for bit 0 or bit 1 on its socket.
   - `connect` (UDP): the `ConnectUdp` call (NET-SPEC 7.2, as amended on 2026-12-20). The stack keeps the peer and drops other senders' datagrams. A `connect` to `AF_UNSPEC` clears it. libc filters nothing.
   - `listen`: `Open{TcpListener}` with the backlog. Nothing is posted.
   - `accept`, `accept4`: item 7. An accepted socket is a new descriptor.
   - `read`, `recv` on a stream: at end-of-stream, item 6's rule.
   - `sendmsg`, `recvmsg`, `readv`, `writev`: a vector of up to `IOV_MAX` (1,024) segments. A stream moves it with one `socket_writev` or `socket_readv`. A datagram gathers it into one message. `recvmmsg` and `sendmmsg` are loops over them.
   - `close`: closes the channel and the socket. With `SO_LINGER {1, 0}` the descriptor has set `LINGER_ABORT` beforehand, and the stack aborts at the last holder's close. libc sends no `Abort` at a close.
   - `close` with a positive linger time: libc sends `WatchDrain` and waits for bit 4, up to that time, then closes. Another holder of the socket goes on undisturbed. **A difference from Linux**, which does not wait at all when the closed descriptor was not the last: here the closer waits whether or not it was the last.
   - `getsockname`, `getpeername`, `getsockopt`: `Query`. libc may keep the two addresses of a connected socket, which cannot change.
   - `setsockopt`: `SetOption` for what the stack keeps; the time-outs and `SO_REUSEADDR` are libc's.

9. **Section 9.2: sockets cross `fork`, `exec` and `posix_spawn` (OD389).** TCP, listening and UDP sockets are inherited like every other descriptor (USER-VIEW-SPEC, the amendment of 2026-12-20).
   - A `fork` child uses its copies of the handles. It also keeps the `/svc/net` connection, which two processes may share, since each call gets its own reply.
   - A descriptor bundle's record of a socket holds its type, its channel, its socket end, its time-outs, `SO_REUSEADDR` as set, and its description event. Everything else comes from `Query` when first needed.
   - **A difference from Linux:** the time-outs are copied, not shared. A change in one process does not reach the other.
   - Two processes may wait in `recvfrom` on one UDP socket. READABLE counts only what can be taken, so neither spins.
   - An epoll set is not shared across `fork`: each side has its own (OD400 (7)), and an edge is told to both.
   - A process that receives a socket and has no network name in its view can use that socket, and cannot make a new one.

10. **Section 9.2: AF_UNIX (OD398, OD434).** These rows are added. A bound socket is **one channel**: its read end is in the owner's descriptor, and its write end is kept by the file-tree node of its name (S4-SPEC section 7, as amended on 2026-12-20). No server is in the data path.

    | C call | Native |
    |---|---|
    | `socket(AF_UNIX, type, 0)`, the type `SOCK_STREAM`, `SOCK_DGRAM` or `SOCK_SEQPACKET` | a descriptor; nothing made yet |
    | `bind` to a path | makes the channel, and the node with `MkSock`, which programs may `chmod` next. A name in use is `EADDRINUSE` |
    | `bind` to an abstract name (its first byte NUL) | the same, in a hidden directory of the session's `/run`, the name's bytes in hex, made so that the node goes when its owner does |
    | `listen` | raises the "listening" user bit for those who hold the write end, and keeps the backlog in the node |
    | `connect`, stream | `ConnSock` for the name's channel; then a socket pair and a side-channel pair, and one message `{hello, address}` with the listener's halves of both. The connector pays for both pairs |
    | `connect`, seqpacket | the same, with a channel pair in place of the socket pair |
    | `connect`, datagram | keeps the peer's channel |
    | `accept` | one `channel_read` of the listener's channel. READABLE means exactly "a connection waits", and any process that holds the listener can take it |
    | `sendto`, datagram | one message `{sender's name, bytes}` written to the name's channel |
    | `socketpair`, stream | a socket pair and a side-channel pair |
    | `socketpair`, datagram or seqpacket | a channel pair; one message is one record |
    | `getsockname`, `getpeername`, `SO_TYPE`, `SO_ACCEPTCONN` | from the descriptor and the hello |
    | `shutdown` | `socket_shutdown` for a stream; for a message socket, a zero-length end marker and a user bit |

    - `connect` checks the node's type (`EPROTOTYPE` for another type) and the "listening" bit (`ECONNREFUSED` without it, or with the listener's end closed). The node outlives its owner (S4-SPEC), so a `connect` to a dead owner's name is `ECONNREFUSED`.
    - **A full listener.** A channel holds far more than a backlog, so its room is not the backlog. `connect` reads the queue's length (the CHANNEL topic) and compares it with the backlog the node gave. Full: `EAGAIN` if nonblocking. Otherwise it waits for the "room" user bit on its handle, which **each `accept` sets** with `object_signal_peer`. Two connects at once may pass the check together: the backlog is exact to within the number of processes connecting at that moment.
    - **Datagrams.** A full receiver makes the sender wait for WRITABLE. A short read truncates and sets `MSG_TRUNC`. The largest message is the channel's largest less the header; past it is `EMSGSIZE`.
    - A process blocked on a listener wakes with every other process blocked on it, as item 7 records. Here a loser costs one `channel_read`.
    - `SHUT_RD` on a `socketpair` stream: the peer's `send` fails with `EPIPE`. libc sets a user bit on the peer end, which the peer's write path and `poll` read.
    - A `fork` needs nothing more: the bundle has a record for each kind.

11. **Section 9.2 and 9.4: `SCM_RIGHTS` (OD428).** `sendmsg` with `SCM_RIGHTS` passes any descriptor over an AF_UNIX socket.
    - **What is sent** is one descriptor bundle: one channel that holds a record and the handles of each descriptor. So up to Linux's `SCM_MAX_FD`, 253, ride as one handle. More is `EINVAL`.
    - **Message sockets:** the bundle's handle rides in the record's own message.
    - **Streams: the bytes sent with the rights travel with them, in the side channel.** A side message is `{offset, bytes (at most 32 KiB), bundle}`. `offset` is the peer's bytes ever written (the SOCKET topic), read under the description's send lock. Bytes past 32 KiB go to the socket after it, as a short or continued write.
    - So one `channel_write` sends both or neither. A full side channel is `EAGAIN`, or a wait for WRITABLE, with **nothing sent**; a program that tries again does not send the rights twice. `sendmsg` with rights and no byte of data is refused, as on Linux.
    - **The receiver**, for each read: reads its end's bytes ever written and read (the SOCKET topic); then peeks the side channel, which leaves the message queued so every holder sees it. A message whose offset is at or before what has been read is due: the reader takes it and gives its bytes, and its descriptors if the call has room for them; otherwise it closes them and sets `MSG_CTRUNC`. Else the reader reads at most up to the offset from the socket. Reading the counts before peeking means a message queued in between is never read past.
    - Two processes reading one stream may split bytes, as on Linux, and each side message goes to one of them. One that took bytes and lost the race for the message looks again.
    - Two processes writing one stream at once: another's bytes may come between reading `offset` and sending, so the rights may arrive a little late. **Never early, lost or doubled.**
    - `poll` watches READABLE of both channels. `FIONREAD` counts both. `MSG_PEEK` peeks both. `MSG_CMSG_CLOEXEC` marks the new descriptors close-on-exec.
    - **An epoll descriptor is refused** (`EINVAL`): a set cannot be rebuilt in a process whose numbers differ. A difference from Linux.
    - Handles never received are closed with their channel. A socket queued in its own channel is found by the collector (INVARIANTS IF1).
    - On a socket other than AF_UNIX, ancillary data stays `EOPNOTSUPP`.

12. **Section 9.3, blocking (OD420).**
    - "blocking is done in the library ... by waiting on the object's signals" stands. **libc blocks in one place**: the wait every blocking call uses, which hears signals. A handler that runs ends the call with `EINTR`. The program's `SO_RCVTIMEO` or `SO_SNDTIMEO` is the only deadline, and `EAGAIN` is the answer only when it passes. `rt::net` offers calls that try once and say what to wait for; Rust programs wait through its thin wrapper over `object_wait`.
    - "a blocking `connect` or `accept` for READABLE on the control channel" reads: a blocking `connect` waits for bit 0 or bit 1 on the data socket; a blocking `accept` waits for bit 0 on the listener's channel (an AF_UNIX listener: READABLE).
    - "A blocked call cannot be interrupted until `thread_interrupt` exists (task 26); `EINTR` is defined and never returned" is replaced by the first bullet.
    - The `poll` table changes so:

      | Descriptor | `POLLIN` | `POLLOUT` | `POLLHUP` / `POLLERR` |
      |---|---|---|---|
      | stream | data socket READABLE, PEER_CLOSED or WRITE_CLOSED | data socket WRITABLE | bit 3, or the data socket peer-closed with neither bit 2 nor bit 3 |
      | connecting stream | never | bit 0 or bit 1 on the data socket | bit 1 sets `POLLERR` too |
      | listener | bit 0 on the listener's channel | never | channel closed |
      | UDP | endpoint channel READABLE | always | the endpoint channel's error bit (NET-SPEC 7.2); channel closed |
      | AF_UNIX stream | as a stream, with the side channel's READABLE too | socket WRITABLE | socket peer-closed |
      | AF_UNIX listener, datagram, seqpacket | channel READABLE | channel WRITABLE (never for a listener) | channel peer-closed |

13. **Section 9.4, what is refused.**
    - `AF_UNIX` leaves the `EAFNOSUPPORT` row, and `SOCK_SEQPACKET` the `EPROTONOSUPPORT` row for AF_UNIX (it stays refused for `AF_INET`).
    - The `MSG_PEEK` row goes: `MSG_PEEK` peeks the socket, or a datagram channel's front message. `MSG_WAITALL` and `MSG_TRUNC` (the real length) are accepted, and `FIONREAD` and `SIOCOUTQ` answer from the SOCKET topic, or the front message's size for a datagram.
    - The ancillary-data row reads as item 11.
    - The `SO_LINGER` row goes: every `SO_LINGER` value is accepted (item 8).
    - `socketpair` leaves the "not provided" row (item 10).
    - The row "sockets across `fork` | there is no `fork` until S11 ..." goes (item 9).
    - `SO_RCVBUF` and `SO_SNDBUF` also set the kernel socket's capacity to the same figure (item 1).
    - **`SO_PEERCRED`** names the peer. The kernel does not vouch for a sender, and a handle proves nothing, so the process server does: `connect` and `socketpair` carry a one-use ticket that the caller got from its own process-server connection (`TICKET`), and the receiver asks `WHO(ticket)` at its first `SO_PEERCRED`. `SCM_CREDENTIALS` is checked the same way. The uid and gid are the session's, and the manual page says they are not authority.

14. **Section 9.5, the errno table** (one line per new outcome). `NoneWaiting` is never an errno: a blocking `accept` waits for the bit, and a nonblocking one answers `EAGAIN`. `NoBuffers` from `Accept` is `ENOBUFS`. "`EPIPE` (`ECONNRESET` if a `Reset` notice arrived)" reads "`EPIPE` (`ECONNRESET` if bit 3 is up)". A connect's or reset's reason is the pending error from `Query`, mapped as the table maps the status. `EPROTOTYPE` (91) is added for AF_UNIX.

15. **The amendment of 2026-11-30, "`Connect` and `Accept` are idempotent by their cookie" (OD207), is replaced.** `Connect` and `Accept` are calls, answered by reply id (OD421), and the stack remembers no cookies. A second `Connect` on a stream is `AlreadyConnected`. `Abort` and `SetOption` stay idempotent.

16. **Other sentences of this document that this makes stale** (beyond the sections named in the approval):
    - **4.5:** "Accepts must be posted ahead (8.4), so a listener's backlog is real memory accounting rather than a number, and the C library hides it" goes. "An honest gap: the stack cannot bound what the kernel socket holds below 64 KiB per direction ..." goes: the capacity is the connection's buffer size (item 1).
    - **5.8:** "the stack sends the notice `PeerFin` on the endpoint channel and **then** shuts down its socket end" reads "the stack sets bit 2 on the client's socket and **then** shuts down its socket end". "**Abort** (the `Abort` request, used for `SO_LINGER` with zero time)" reads "**Abort** (the `Abort` request, or the last holder's close with `LINGER_ABORT`)".
    - **5.9, as amended on 2026-12-15 (item 8):** "the connection has no buffers until the handshake completes, and the buffers are charged then (a refusal ignores the completing ACK, as Linux with `tcp_abort_on_overflow` off, and the half-open connection is dropped at 7 s unless the peer's retransmission finds room)" reads "until it is accepted, the connection and what it receives are charged to the listener's account; its socket is made, and charged to the caller of `accept`, when an `Accept` is matched with it, and a refused charge leaves it at the head of the queue (8.4)". "An established connection takes the oldest posted accept at once; with none it waits in the listener's accept queue" reads "An established connection waits in the listener's accept queue until an `Accept` takes it (8.4)". "A posted accept is one `accept` call: it takes the oldest queued connection at once, or the next to be established" goes. "(`tcp_listen_overflow`, `AcceptStarved` at most once a second)" reads "(`tcp_listen_overflow`)".
    - **5.11:** "a client sees its control channel peer-closed **without** a `PeerFin` or `Reset` notice having arrived" reads "a client sees its data socket peer-closed **without** bit 2 or bit 3".
    - **7.1:** in the core's sketch, `tcp_post_accept` becomes an accept that takes the oldest established connection, and the event `AcceptStarved` goes.
    - **7.3, as amended on 2026-12-15 (item 13):** "every endpoint, stream, listener and posted accept" reads "every endpoint, stream and listener".
    - **7.6:** "**task 26** would let a blocking C-library call be interrupted (until then `SO_RCVTIMEO` and `poll` timeouts are the only way out of a wait, 9.3)" goes: a handler interrupts a blocking socket call (item 12).
    - **8.6:** `listener.accept(deadline)` makes the pairs and calls `Accept` when the bit is up; `stream.read/write` apply item 6's rule. A call that would wait tries once and says what to wait for.
    - **12:** the row "Posted accepts per listener" reads "Accept queue per listener: the backlog, at most `SOMAXCONN` 4096".

17. **Sections 13 to 16.** Where they speak of posted accepts, `PeerFin`, `Reset` or `AcceptStarved` notices, read the accept queue, bit 2, bit 3 and the counter `tcp_listen_overflow`. Risk 7 ("Pre-posted accepts are unusual") and the two risk rows on posted accepts no longer apply. N18 is unchanged and now rests on item 6.

## SCHED-SMP-SPEC

### Amendment 2026-12-20: a call that times out, or whose caller is killed, takes back an unread request (OD431) — **user-approved**

*Epic `ipc-kernel`; **beyond the list**.*

*(The approval paragraph is written when the owner approves.)*

It changes section 5.6 and the `thread_interrupt` entry. The kernel's rule is KERNEL-V1-SPEC's, as amended the same day. The amendment of 2026-12-17 (second) already gives an interrupted call its own rule, which stands.

1. **Section 5.6**, "`channel_call` interrupted after its request was sent behaves like its timeout: the request is not withdrawn; the reply can still be read by transaction id." is replaced by: a `channel_call` interrupted, timed out or killed after its request was sent takes the request back with its handles if the server has not read it. An interrupted call whose request was read is kept, to be resumed. A timed-out one whose request was read ends, and its TIMED_OUT says, in a second result, whether the server had the request.
2. **The `thread_interrupt` entry**, "a `channel_call` interrupted after its request was sent leaves the request in flight, as a timeout does." is replaced by: a `channel_call` interrupted after its request was sent answers NOT_DELIVERED if the server had not read the request, which comes back with its handles, and INTERRUPTED if it had, and the call is kept.
3. **Section 4.8's donation** is unchanged: a call that ends for any reason, a timeout or a kill among them, ends its edge, as the amendment of 2026-12-17 (second) says.

### Amendment 2026-12-20 (second): the `tp` convention is RISC-V's TLS variant I (OD423, OD432) — **user-approved**

*Epic `signals`; **beyond the list**.*

*(The approval paragraph is written when the owner approves.)*

It changes section 5.4.

1. **The runtime's convention.** "The runtime convention: `tp` points at a thread control block that `rt` allocates at the top of the stack it asked for; the C library's TCB (errno, keys) is the same block. Compiler-generated TLS (`__thread`, `#[thread_local]`) stays unsupported (OD67) until a program needs it; the convention above is what it would build on." is replaced:
   - The convention is RISC-V's TLS variant I. `tp` points at the start of the thread's static TLS block, and the thread block lies just below it.
   - The two are one allocation, made when the thread is made. S7-SPEC (as amended today) gives the layout.
   - Compiler-generated TLS (`__thread`, `_Thread_local`, `#[thread_local]`) is supported.

2. **The kernel's part is unchanged.** A thread starts with the `tp` its maker gives `thread_spawn`. The kernel never reads or writes the user's `tp` afterwards except to save and restore it.

## SD-SPEC

### Amendment 2026-12-20: a call that times out says whether the server had the request (OD431) — **user-approved**

*Epic `ipc-kernel`; **beyond the list**.*

*(The approval paragraph is written when the owner approves.)*

It changes the amendment of 2026-12-17 (second) (OD421). The kernel's rule is KERNEL-V1-SPEC's, as amended the same day.

1. "What stays is the warning: **a call that ends with TIMED_OUT has an unknown outcome**, since the server may have acted." is replaced by this:
   - **A call that ends with TIMED_OUT says whether the server had the request.** Its second result is 1 when the server had not read it: the kernel took it back, the server never sees it, and its handles are back in the caller's table. Nothing happened.
   - Its second result is 0 when the server had read it. Then the outcome is unknown, since the server may have acted.
   - "A program that needs to know asks the server about the state. It does not resend the request." stands, for the second case.
2. "withdraws a request the server has not read when the call is abandoned" also holds for a call whose deadline passes and for a caller that is killed.

## SHELL-SPEC

### Amendment 2026-12-20: job control by process groups and signals (OD124, OD263, OD436) — **user-approved**

*Epic `signals`; **beyond the list**.*

*(The approval paragraph is written when the owner approves.)*

It changes section 9 (its paragraph "Terminal") and the amendment of 2026-11-18 (job control).

1. **The foreground is a process group.** "Control events (interrupt, suspend, hangup, resize) are protocol events the terminal delivers to its **foreground job**, which the shell sets by handing over a job handle with `KILL` (and later suspend). The libc maps events to signals for ported software." is replaced:
   - The shell puts each pipeline in a process group of its own and gives it the terminal with `tcsetpgrp`. It takes the terminal back when the group stops or ends.
   - Interrupt, quit, suspend and hang-up are signals to the terminal's foreground group, every member of it (USER-VIEW-SPEC 9, as amended today). Resize stays a protocol event.
   - The escape key, Ctrl-] unless the profile names another, ends the foreground group with SIGKILL. At the shell's own prompt it does nothing, since the shell's group is never its target.

2. **Ctrl-Z is SIGTSTP.** In the amendment of 2026-11-18, "Ctrl-Z stops the foreground job (the command ends with status 148 and is not a failure)" now means: Ctrl-Z sends SIGTSTP to the foreground group. A program's SIGTSTP handler runs, so an editor can restore the screen before it stops. A command that a stop ends has the status 128 plus the signal that stopped it, 148 for SIGTSTP, and is not a failure.

3. **The builtins work on groups.** `jobs`, `fg`, `bg`, `wait` and `disown` act on a job's process group. `fg` gives the group the terminal and sends SIGCONT; `bg` sends SIGCONT and keeps the terminal.

4. **The shell follows its jobs by events.** A job's end, stop and continue come to the shell as the process server's child events. A background job that finished is told once, at the next prompt.

5. **A background job that touches the terminal stops.** A read from the terminal by a background job, and a write under `TOSTOP`, stops the job with SIGTTIN or SIGTTOU (USER-VIEW-SPEC 9, as amended today). `jobs` shows it as stopped.

## USER-VIEW-SPEC

### Amendment 2026-12-20: what a started program inherits: descriptors, close-on-exec, shared flags, pidfd and memfd (OD389, OD399, OD428) — **user-approved**

*Epic `descriptors`; in the list the owner approved.*

*(The approval paragraph is written when the owner approves.)*

It adds to section 4 and changes section 5.

1. **Every descriptor is inherited (section 4; OD389).** A descriptor not marked close-on-exec crosses `fork`, `exec` and `posix_spawn`, whatever its kind, sockets included. A started program receives its descriptors at the same numbers, in one bundle (S4-SPEC, the amendment of 2026-12-20 (second)).

2. **Close-on-exec (OD399 (4)).** Close-on-exec is a mark of the descriptor, not of the open description, so two descriptors of one description may differ.
   - It is set from the flags of every call that makes a descriptor: `open`, `openat`, `pipe2`, `dup3`, `accept4`, `socket`, `socketpair`, `eventfd`, `timerfd_create`, `signalfd`, `epoll_create1`, `mkostemp`, `fopen`'s `e` mode, and `popen`'s own end.
   - `dup`, `dup2` and `F_DUPFD` clear it. `dup3` and `F_DUPFD_CLOEXEC` set it from their argument. `F_GETFD` and `F_SETFD` read and write it.
   - A descriptor marked close-on-exec is not passed, a standard stream included.

3. **`exec` lets go.** Once the new program has started, the process that called `exec` holds none of its descriptors, its network connection, its epoll sets or its buffers. It keeps only what it needs to wait and to pass on signals. A failed `exec` changes nothing. A `vfork` child is its parent's process, and its `exec` lets go of nothing.

4. **An open description is shared, as on Linux (OD428).** Every process that holds an open description shares its state:
   - A file's offset and append flag are in its stream, which every holder shares.
   - `O_NONBLOCK` and the read half's shut state (`SHUT_RD`) are bits of one kernel event, made when the description first crosses to another process. A change made by one holder is seen by all.
   - A `SHUT_RD` in one process ends a blocking read in another. An `O_NONBLOCK` set by another process does not end a wait already under way, as on Linux.
   - A description that never left its process keeps these flags in its own memory, and a read that finds data makes one system call in either case.

5. **`posix_spawn`.** The file actions run in order on a copy of the caller's table, and the result is what the program inherits: `addopen`, `addclose`, `adddup2` on any descriptor number, and `addchdir_np`. A failing action fails the call with its errno before anything starts. `POSIX_SPAWN_CLOEXEC_DEFAULT` is not provided.

6. **The working directory (section 5).** "inherited through the startup message" in the sentence "**The cwd is a root-relative path string plus its handle**, inherited through the startup message" becomes: "inherited: a program started by a C program gets its starter's current directory, after any `chdir`, in the bundle; any other program gets the startup message's `.`".

7. **What this does to authority.** A program gives away only handles it holds. The shell's policy for a program (OD118: the shell's own policy intersected with what the asking program holds) bounds what the program's namespace can open. It does not bound what it inherits: an open description passes as it is, whatever the shell's mounts say, as an open file crosses `exec` on Unix.

8. **New descriptor kinds.**
   - **pidfd.** `pidfd_open` gives a descriptor that holds a process handle. `poll` and epoll report it readable when the process has ended. `pidfd_send_signal` sends as `kill` does. `waitid` takes `P_PID`, `P_ALL` and `P_PIDFD`, with `WNOWAIT`.
   - **memfd.** `memfd_create` gives a descriptor over a resizable VMO and its stream. `ftruncate` sets its size and `mmap(MAP_SHARED)` maps it. `F_ADD_SEALS` and `F_GET_SEALS` use Linux's four seals, which the kernel holds (KERNEL-V1-SPEC, the amendment of 2026-12-20 (second)): a receiver can trust them whatever the sender holds. Without `MFD_ALLOW_SEALING` the memfd starts sealed against further seals. The VMO is charged to the job of the program that made it.
   - Both are inherited like every other descriptor.

### Amendment 2026-12-20 (second): a bound local socket is a node in the file tree, and `/run` is a directory of the session (OD398, OD434) — **user-approved**

*Epic `sockets`; in the list the owner approved. Its draft for a listed spec also changes sections the list did not name; the draft says which.*

*(The approval paragraph is written when the owner approves.)*

It changes sections 8 and 15. Item 5 changes the row of section 7's layout that names `/run`, which the same change makes wrong.

1. **Section 8, "`/run` and Unix sockets", is replaced (OD434).** The paragraph from "the registry already has `Publish`" to "Open Q6 asks whether to build it now or wait for a port that needs it" no longer holds. It reads so:
   - **A bound local socket is a node in the file tree**, as on Unix. The node holds the socket's channel. It has a name, a mode, an owner and times, like any node (S4-SPEC section 7, as amended on 2026-12-20).
   - `bind` makes the node in the directory of its path, which needs the right to create there. `connect` asks the node's server once for the channel, which needs the right to write, as an open for writing does. The data then goes between the two programs, with no server in between.
   - So directories decide who may bind and who may connect, and `stat`, `chmod`, `rename` and `unlink` work on a socket's path as on any file. `ls -l` shows `s`, and `find -type s` finds it.
   - **The node outlives its owner**, as on Unix. A `connect` to it then fails with `ECONNREFUSED`, and a `bind` to the same name with `EADDRINUSE` until someone unlinks it.
   - Programs bind under `/tmp`, under `/run`, and in directories of their own. A file system that cannot hold a channel refuses a bind with `EOPNOTSUPP`: the disk file system does.
   - **An abstract name** (its first byte NUL) is a node in a hidden directory of the session's `/run`, named by the name's bytes in hex, since they may hold `/` and NUL. That node goes when its owner does.
   - **The registry stays for system services.** It has no directories, modes or owners of names, and local sockets do not use it.
   - **Passing descriptors.** `SCM_RIGHTS` passes any descriptor, as one descriptor bundle (S9-SPEC 9.4, as amended on 2026-12-20). `SO_PEERCRED` names the peer as the process server knows it. The uid and gid it gives are the session's and are not authority.

2. **Section 8: `/run`.** `/run` is a directory of the session's memfsd, made when the session starts and writable by the session's programs. A program started with a new process scope (`NEW_SCOPE`, a sandboxing command's) gets a `/run` of its own, and does not see the session's. Every other program, a program in the default confined namespace of section 15 Q12 included, uses its session's `/run`.

3. **Section 8, "`/svc` versus `/dev`": a socket without a network name.** A program that receives a network socket, inherited or passed, can use it even when its view has no network name. Without one it cannot make a new socket: `socket()` then fails with `EACCES` at the first call that needs the stack, as before.

4. **Section 15, Q6 is answered.** "**Q6: `/run` and `AF_UNIX`**: build with the registry now, or wait for a port that needs it" is answered: built now (OD398), and not with the registry. A bound socket is a node in the file tree (OD434), and `/run` is the session's directory of item 2.

5. **Section 7, the layout.** The row "run  a WRITABLE registry area: bind() and connect() for AF_UNIX (section 8)" reads "run  the session's memfs directory for local sockets, writable by its programs (section 8)".

### Amendment 2026-12-20 (third): POSIX signals, one process server with PIDs scoped to the session, a true `exec`, and the terminal's process groups (OD263, OD391, OD392, OD432, OD435, OD436) — **user-approved**

*Epic `signals`; in the list the owner approved.*

*(The approval paragraph is written when the owner approves.)*

It changes sections 4, 8, 9, 10, 14, 15 and 16.

1. **Signals are POSIX's (section 4; OD391).** A signal can interrupt a thread at any moment, a loop that never waits included.
   - **Delivery is in user space.** A signal thread in the process stops the target at its return to user code (KERNEL-V1-SPEC 3.6, as amended today), writes a signal frame, points the thread at the handler and resumes it. The frame is Linux riscv64's `rt_sigframe`, written below `sp` or on the alternate stack with `SA_ONSTACK`. A handler's return goes back through the signal thread, and changes the handler made to its `ucontext` count.
   - **A program pays only if it catches.** The signal thread starts at the first caught handler, `sigwait`, `sigaltstack` or timer. A program that catches nothing has none. Default and ignored signals are applied by the process server (item 2), which the C library tells of its caught, ignored and blocked signals before `sigaction` returns.
   - **Faults.** SIGSEGV, SIGBUS, SIGILL, SIGFPE and SIGTRAP arrive on the process's exception channel, installed at the first handler for one of them. The handler runs on the faulting thread, and may repair the cause and return. A blocked or default fault ends the process as before, with its status. A frame that cannot be written ends the process with SIGSEGV. A fault in the signal thread ends the process with a named line.
   - **Which thread.** A signal to the process goes to a thread whose mask allows it, the first thread if it can, found with no walk over the threads. If none can take it, it stays pending for the process, and the call that unblocks it takes it.
   - **The library is never interrupted halfway.** While a thread is inside a C library entry that takes a lock or allocates, a signal for it is marked pending, and the thread delivers it on its way out. A signal that comes between a check and a sleep is not lost. `sigsuspend`, `pselect`, `ppoll` and `epoll_pwait` change the mask and sleep in one step.
   - **EINTR.** A handler ends a blocking call with EINTR only when the call was waiting, or when its server had not read the request. A request the server holds is always followed to its end, so its outcome is known. With `SA_RESTART`, a wait goes on to the same absolute deadline and an unread request is sent again. A mutex wait goes on after the handler, a condition wait may return, and `sem_wait` fails with EINTR. A handler left by `siglongjmp` never resumes the call it interrupted.
   - **Per thread.** Masks, pending sets and alternate stacks are per thread (S7-SPEC, as amended today). `pthread_kill`, `raise`, `tgkill`, `sigwait`, `sigwaitinfo`, `sigtimedwait` and `signalfd` are provided.
   - **Real-time signals** (34 to 64) queue for each target, in order of number and then of arrival, each with its value and its sender's PID. A queued signal is charged to the sender, as memory; at the sender's limit `sigqueue` fails with EAGAIN, and there is no fixed count (`_SC_SIGQUEUE_MAX` is -1). The lowest number is delivered first. A standard signal keeps one bit and the first `siginfo`.
   - **Timers.** `alarm`, `setitimer` and `timer_create` timers are kernel timers. `timer_getoverrun` is the expiry count less one. `SIGEV_SIGNAL`, `SIGEV_THREAD`, `SIGEV_THREAD_ID` and `SIGEV_NONE` work. `ITIMER_PROF`, `ITIMER_VIRTUAL`, the CPU-time clocks and SIGXCPU use the kernel's CPU clocks. `fork` copies no timer. `exec` keeps the time left on `alarm`.
   - **`pthread_cancel`** is built: deferred, acted on at the blocking calls, or asynchronous. Key destructors run when a thread exits.
   - **`fork`** works with a signal thread, and a `fork` inside a handler returns in both processes.
   - Replaced: the row "Signals | a subset in the libc over protocol events (interrupt, hangup, resize, child exit, pipe broken); no async signal-safe guarantees beyond what the corpus needs; masks and `pthread_cancel` stay unimplemented (OD73)". In the row "Threads", "ELF TLS (`__thread`) added before tier D, and pthreads wants it too (OD67 excluded it from S7)" becomes "ELF TLS is supported". In the amendment of 2026-11-18, "Section 4's "Signals" row stands as the policy for the C library" is replaced by this item; the rest of that sentence stands.

2. **One process server, `pidd` (sections 8 and 10; OD392, OD432).** `pidd` is one daemon for the machine, started by `init` before any session. It owns PIDs, parents, process groups, sessions and the controlling terminal. `procd` draws `/proc` from it.
   - **PIDs are global.** Every process started by `fork`, `posix_spawn` or the shell has one PID, the same to its parent, to itself, to the shell and in `/proc`. Numbers rise to 2^22 and then wrap, past the live ones.
   - **A caller is known by its connection** (S4-SPEC, as amended today), never by a number in a message.
   - **Registering** has two steps, reserve and bind, the same for `fork`, `posix_spawn` and the shell (S4-SPEC). Signals sent between the two are kept. A `fork` child starts with its parent's caught, ignored and blocked signals. A started program starts with its parent's ignored and blocked signals, and the caught ones back to the default.
   - **`kill`** takes a PID, a group, the caller's group, or everyone in the caller's scope and the scopes nested inside it. SIGKILL, SIGSTOP, SIGCONT and default actions are applied by `pidd`. A caught signal is added to the target's pending set and pushed on its connection. It leaves the set when the C library acknowledges it, and a push that does not fit is made when the connection has room. Nothing is dropped. A large group is sent to in turns, with other requests served between.
   - **Groups and sessions.** `setpgid`, `getpgid`, `setsid` and `getsid` make POSIX's checks. `getpid`, `getppid` and `getpgrp` are answered at start and kept by the C library. `getppid` changes when the process is adopted.
   - **Children.** `pidd` pushes each child's end, stop and continue to its parent. `waitpid` waits on the parent's own port for these events and then tells `pidd` the child is reaped; `waitpid` is never a call held open, so an interrupted one loses no status. An entry stays until it is reaped, or goes at once if the parent ignores SIGCHLD. Two threads in `waitpid(-1)` get one child each. `waitid` and `waitpid` take a group.
   - **Orphans** are adopted by the starter of their session's leader, `sessiond`, which reaps them. When an exit orphans a process group that has a stopped member, `pidd` sends SIGHUP and then SIGCONT to every member, as POSIX says.
   - `SO_PEERCRED` and `SCM_CREDENTIALS` give the peer's PID. `pidfd_open` takes any PID the caller's scope sees (item 3).
   - **If `pidd` dies**, its state cannot be rebuilt, and the sessions end (S4-SPEC, as amended today).
   - No request of `pidd` walks all processes: a parent's children, a group's members, a session's groups, a scope's members and the scopes nested in a scope are each a list.

3. **Scope (OD435, OD441).** A program sees, waits for and signals only the processes of its scope and of the scopes nested inside it.
   - A process's scope is recorded when it is registered: its parent's. A session's first programs are in the session's scope.
   - A program started with a new scope (`NEW_SCOPE`, as a sandboxing command asks) gets a scope of its own, nested in its starter's, and what it starts is in that scope. The default confined namespace of section 15 Q12 makes no new scope: the shell sees, waits for and signals its jobs.
   - Scopes nest as Linux's PID namespaces do. A lookup succeeds when the target's scope is the caller's or is nested inside it, never upward. So the starter of a new scope can see and signal into it, and the program inside cannot see out.
   - Each scope records its depth and a fixed array of its ancestors, so the check is one comparison: the target scope's ancestor at the caller scope's depth is the caller's scope. It looks at no job and climbs no chain. Depth is at most 32, Linux's limit for nested PID namespaces, and a `NEW_SCOPE` beyond it is refused.
   - A request about a process out of the caller's view fails with ESRCH.
   - The root scope, of `init` and what it starts outside sessions, contains every scope, so it sees every process. There is no other system-wide view.
   - A session is one scope, and one account. Seeing a process by scope therefore matches Linux's rule that a user sees their own processes.
   - This replaces OD392's "job subtree": the launcher puts each program in a job beside its starter's, so a subtree would leave out what a program started.

4. **A true `exec` (section 4).** `exec` keeps the PID, the parent and the process group, and leaves one process.
   - The new program gets the caller's descriptors, signal mask, ignored signals, time left on `alarm`, working directory and `fcntl` lock owners. Caught signals go back to the default. The caller's other threads end with it, and it runs no exit handlers.
   - A failed `exec` leaves the caller as it was, with ENOENT, EACCES, ENOEXEC, E2BIG or ENOMEM.
   - A signal sent during an `exec` is delivered once: to the caller if the `exec` fails, to the new program if it succeeds. The parent sees one end, the new program's.
   - The `exec` of a `vfork` child starts a process with a PID of its own and returns to the parent, which runs on.
   - `/proc/<pid>/cmdline` changes when the new program takes over.
   - The row "Process creation"'s "no kernel `fork` or `exec`" stands: the new program is a new process that takes the old one's PID. In the amendment of 2026-12-20 (what a started program inherits), "It keeps only what it needs to wait and to pass on signals" is replaced: the calling process ends when the new program takes its PID.

5. **`/proc` (section 8).**
   - "**`/proc`** is a synthesized server in front of the process server, scoped by the process handles the holder has" becomes "scoped by the reader's scope (item 3)".
   - "`self`, plus an entry per process the holder has a handle to (children, descendants, and the members of a job it holds); the system-wide view is what a handle to the **root job** shows, so there is no special-case privilege" becomes "`self`, plus an entry for each process in the reader's scope or a scope nested inside it, `fork` children included".
   - "Per process, with the rights on the handle deciding what appears" becomes "Per process, for any reader whose scope sees the process (item 3)"; "`environ` (only with the right)" becomes "`environ`"; and "`maps` (`self` only)" becomes "`maps`". The entries that show a process's command line, environment and memory are shown to any reader whose scope sees the process. No handle rights are involved: a scope is one session, which is one account, so this matches Linux's same-user rule.
   - The system-wide view is the root scope's (item 3): it contains every scope, so it sees every process. There is no separate view.
   - "**PIDs: local to a job or global** is Open Q5" is answered by items 2 and 3.

6. **The terminal (section 9; OD263, OD436).**
   - In the opening paragraph, "and on ^C kills the foreground job (it was given the `KILL` right, OD51) and tells the shell" is replaced: `consoled` holds no process handle.
   - Item 3, "**Control events are protocol events, not signals**: interrupt, suspend, hangup, resize, delivered to the terminal's **foreground job**. Native programs receive messages; the libc maps them to `SIGINT`, `SIGTSTP`, `SIGHUP`, `SIGWINCH` for ported software.", is replaced for interrupt, suspend and hang-up: INTR, QUIT and SUSP send SIGINT, SIGQUIT and SIGTSTP to every process of the terminal's foreground process group. They are catchable and ignorable, with POSIX's default actions. Resize stays as item 3 says.
   - Item 4, "**The foreground job is a handle** the shell gives the terminal (a job handle with `KILL`, later a suspend right). Job control then needs no process groups or sessions in the kernel; the libc **emulates** them for ported shells.", is replaced: a terminal has a session, set by `TIOCSCTTY`, and a foreground process group, set by `tcsetpgrp` and read by `tcgetpgrp`. `pidd` checks that the group is in the terminal's session. Process groups and sessions are `pidd`'s; the kernel has none.
   - **Hang-up** sends SIGHUP to the session's leader and its foreground group, and then SIGCONT to their stopped members.
   - **The escape key (OD436).** Ctrl-] (0x1D) always ends the foreground job: `consoled` takes it before any program or mode of the terminal sees it and sends SIGKILL to the foreground group. At the shell's own prompt it does nothing. The profile may name another control key (`"escape_key"`), or none. A program cannot change it.
   - **Background jobs and the terminal.** `consoled` publishes the terminal's foreground group in a read-only page each client maps. Before a terminal read, and a write under `TOSTOP`, the C library compares its own group and sends itself SIGTTIN or SIGTTOU. An ignored or blocked SIGTTIN, or an orphaned group, gets EIO. A reader already asleep when its group loses the terminal is woken and looks again. **This is an agreement, as job control is, not a lock:** the terminal is one stream, and a program that skips the check can read it.
   - A SIGTSTP handler runs before the stop. The status of a stop names the signal that stopped it.

7. **Sessions (section 10).** A session's programs are one POSIX session in `pidd`, and `sessiond`'s connection to `pidd` makes the session's scope. A profile may name the terminal's escape key (item 6), which `sessiond` gives `consoled` with the terminal.

8. **Section 14.** In OD-UV7's draft text, "control events are protocol events delivered to a foreground-job handle" becomes "INTR, QUIT, SUSP and a hang-up are signals to the terminal's foreground process group".

9. **Section 15.** Q5, "**Q5: PIDs**: local to a job, or global numbers from the process server", is answered: global numbers from `pidd` (OD392), seen within the caller's scope and the scopes nested inside it (OD435, OD441). The parenthesis of the amendment of 2026-12-03, "(Q-SIGINT's answer, OD263, goes into this specification with the userland signals, SIG4.)", is done by item 6.

10. **Section 16.**
    - UVI3, "`/proc` shows only processes the holder has handles to", becomes "`/proc` shows only the processes of the reader's scope and of the scopes nested inside it". The rest of UVI3, as amended on 2026-12-15, stands.
    - UVI4, "A terminal's foreground job is a handle the shell gave it, and an event reaches only that job", becomes: "A terminal's foreground is a process group of its session, set through `pidd`, and a key's signal reaches only that group. The escape key cannot be turned off by a program."
    - New, **UVI9**: a signal is delivered once or stays pending; none is dropped, by a full connection or by a race with a sleep.
    - New, **UVI10**: no program can name a process outside its scope and the scopes nested inside it; a program in a new scope cannot name its starter or anything else outside.

## Outcome

Approved by the owner on 2026-12-20 ("Approve all drafts") and appended to the specs, each with its approval paragraph (OD443).
