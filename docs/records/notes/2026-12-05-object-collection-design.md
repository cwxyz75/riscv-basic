# Collecting unreachable kernel objects at scale (Q-SWEEP's answer)

Written 2026-12-05 from a conversation between the owner and the `as-scale` manager, at the owner's request, for the engineers who build it
(KSC6 in `kernel-scans`, OSP6 in `obj-split`). The decision is OD297; the spec is KERNEL-V1-SPEC's amendment of 2026-12-05 to section 4.6. This
note is the background: what the kernel does today, what other kernels do, the design, and the mistakes other kernels made building the same
thing, so that ours can avoid them.

**A caution about sources.** The survey of other kernels below was written from memory, not checked against their sources. The mechanisms are
described at the level of "what they do and why"; the function names, CVE numbers and version numbers are pointers to look up, not citations.
Before relying on a detail, read the code or the advisory it points at (Linux `net/unix/garbage.c` and `net/unix/af_unix.c`, FreeBSD
`sys/kern/uipc_usrreq.c`, XNU `osfmk/ipc/ipc_port.c`).

## 1. The problem

Most kernel objects are freed by reference count: when the last handle (or other counted reference) goes, the object goes. That cannot free a
**cycle**. Handles travel inside channel messages, so an object can be referenced by a message queued on a channel that the object itself keeps
alive: channel A's endpoint sits in B's queue and B's endpoint sits in A's queue; when the programs close their own handles, nothing outside can
reach A or B again, but each still holds a reference to the other. Reference counting alone leaks them forever, and a program can make them in a
loop to exhaust kernel memory.

## 2. What the kernel does today

- **Reference counting** frees what has no references (layer 1 below).
- **`channel_write` refuses the direct cycles** (layer 2): a message may not carry either endpoint of the channel it is written to, by object
  identity (`NOT_SUPPORTED`; SYSCALLS.md, `channel_write`). `channel_call` has the same rule. Port packets carry plain data, not handles, so
  channels are the only way a handle is in flight.
- **A tracing mark-and-sweep** (OD44, MM10, KERNEL-V1-SPEC 4.6, INVARIANTS SW1) frees the rest. Its roots are every process's handle table
  and the kernel's own table (`ksys::state` `sweep_start`, `sweep_slice`; since ASC5 the roots are walked by a cursor on process id, #802,
  #804). It runs in slices (256 objects per locked section), with a barrier: while a sweep runs, every way a handle is made or moved marks its
  object (`HandleTable::insert`, `remove_for_transfer`, `take_back`, `install_clone`), and an object made during a sweep is born marked.
- **Where it runs, and who pays.** (1) Process teardown (`kernel/src/user/lifecycle.rs`): after a dying process's handles are drained, its
  teardown makes sure a sweep begun since then finishes, helping one that runs (T265, T278, `kcore::object::collect_step`). (2) Creating calls
  (`sweep_before_create`, `kernel/src/user/trap.rs`): a creating call starts a sweep when garbage may have piled up (threshold
  `max(live*2, SWEEP_MIN)`, OD39) and runs a few slices; **near the object cap it finishes a whole sweep before it answers**.
- **The cost.** A full pass visits every live process's table and every live object. `as-scale` lifted the process backstop from 64 to
  RAM / 1 MiB (up to 2^20), so a pass can be four orders of magnitude bigger than it was designed for. Process exit pays for it; a creating call
  near the cap pays for all of it.

## 3. What other kernels do

Every kernel that lets handles travel in messages has this problem. None that we know of traces the whole object graph from every process's
table, as ours does.

- **Linux, Unix-domain sockets with `SCM_RIGHTS`.** Passing file descriptors through Unix sockets creates exactly our cycles (a socket queued in
  itself, or two in each other). Linux has a collector for it (`net/unix/garbage.c`), and the key idea is that **it only looks at sockets in
  flight**: it counts, per socket, how many of its file's references come from queued messages (`unix_inflight`, `unix_notinflight`). A socket
  whose every reference is in flight is a *candidate*; only candidates can be in a garbage cycle, because anything a file table holds is alive.
  The classic algorithm is trial deletion over the candidates: subtract the references candidates hold on each other; a candidate with a
  reference left is reachable from outside (a root); restore everything reachable from roots; the rest is garbage. It was triggered on close
  and when the in-flight count passed a fixed threshold (16,000 in the versions we recall), and older versions made `sendmsg` wait for a
  running collection (`wait_for_unix_gc`), which put a collector-sized wait on a send path. Linux 6.10 (2024) replaced it with a collector that
  keeps the in-flight graph as vertices and edges and finds strongly connected components (Tarjan), so that its work follows the in-flight graph
  and its changes, and moved collection to background work.
- **FreeBSD, the same feature.** `unp_gc` (`sys/kern/uipc_usrreq.c`) also collects only sockets with rights in flight, and it runs from a task
  queue, in the background, not on the caller's path.
- **Mach / XNU.** Port receive rights can travel in messages, so cycles are possible. XNU checks at send time whether a receive right in the
  message would close a loop of ports in transit (`ipc_port_check_circularity`, following each port's destination chain) and handles the
  circular case instead of letting it leak. Prevention, no collector; the check's cost grows with how deep ports are nested in transit.
- **Zircon (Fuchsia).** Reference counting, no collector; a channel cannot be written into itself. (How longer cycles through several channels
  are treated is not something we are sure of; look it up before citing it.)
- **seL4.** No collector and no kernel allocation: user space manages memory explicitly, and revoking the untyped memory an object was made
  from destroys it, so a cycle keeps nothing alive.
- **Windows NT.** Reference-counted objects with no cycle collector, as far as we know.

The lesson: **collect, but only the in-flight graph, and off the caller's path** (Linux, FreeBSD); **prevent what is cheap to prevent** (Mach,
Zircon); **count everything else** (all of them).

## 4. The design (the owner's answer to Q-SWEEP)

Five layers that work together; the owner chose layers 1 to 4 and left layer 5 out unless 1 to 4 prove too slow.

1. **Reference counting** for everything a handle table or a kernel structure holds: freed at once, at no tracing cost. (Exists.)
2. **Refuse the direct cycles at send time**: a message never carries either endpoint of the channel it is written to. (Exists; no ABI
   change. Deeper prevention, Mach-style chain checks, is not planned: the collector covers the rest, so prevention need not be complete or
   costly.)
3. **Collect only the in-flight graph.** The objects that can be garbage despite a reference are those whose every reference comes from a
   queued message (no handle table and no other kernel holder holds them). The collector looks only at those, so a pass costs what is in
   flight, not what is alive. (OSP6, in `obj-split`.)
4. **Collect in the background.** A kernel thread runs the passes, started when the in-flight count passes a threshold or when a creation is
   short of room. No system call and no process exit runs a pass; a creating call short of room helps by at most one bounded slice, and the
   kernel makes the call again after a preemption point (as the fence does, OD284), so a caller sees QUOTA or NO_MEMORY only when a finished
   pass found nothing to free. (KSC6, in `kernel-scans`, first on today's whole-graph sweep.)
5. *(Not planned.)* Incremental graph maintenance (Linux 6.10's SCC bookkeeping on every send and receive): faster, but the riskiest part (see
   6.6). Without it, garbage a pass misses is freed by a later pass (section 5).

**Why the split between the two epics.** Layer 4 is about who runs the pass and when; it works on today's collector and is what
`kernel-scans` is for (no caller pays for a scan of everything). Layer 3 changes what a pass looks at, and its correctness depends entirely on
the locking model: today the sweep runs under the one `OBJ` lock with a barrier on every handle move; `obj-split` replaces that with per-table
and per-object locks and lock-free handle lookups under an epoch (OD276). A layer-3 collector built before that would be redesigned there, so it
is built once, in `obj-split`, against the new model.

## 5. Why it is correct, and the two conditions it needs

- **Garbage stays garbage.** Once nothing outside the in-flight graph reaches an object, nothing can reach it again: there is no handle and no
  path left to reach it by. So an object a pass misses (because it became garbage during the pass, or the pass was cautious) is still garbage
  for the next pass. Skipping layer 5 costs promptness, never correctness.
- **Freeing something live is a different risk**, and it is about a single pass being wrong while the graph changes: a handle sent, received
  or copied during the pass, or a reference the collector does not know exists. The barrier (everything touched during a pass counts as alive)
  is what makes a non-incremental pass safe, and it is what today's sweep already has.
- **Condition 1: passes run.** The trigger must fire whenever garbage could matter: an in-flight threshold (so garbage is bounded) and "a
  creation is short of room" (so a refusal is never caused by uncollected garbage). Without a trigger, garbage waits forever.
- **Condition 2: a pass finishes.** A pass moves forward in slices and **never restarts** because the graph changed; what changes during it is
  treated as alive, and garbage made during it is left for the next pass. (A pass that restarts on change can be starved by a busy system: the
  same shape as the stranger-look starvation ASF1 fixed, OD292.)

## 6. The mistakes other kernels made, and how each would appear here

These are the bug classes in the history of Linux's Unix-socket collector (the best-documented case), with what each means for this kernel
and the guard against it. The CVE numbers are from memory: look each one up before quoting it.

### 6.1 A path that makes a reference without the collector seeing it (use-after-free)
- **Linux:** CVE-2021-0920, exploited in the wild on Android. `recvmsg` with `MSG_PEEK` copied the file descriptors of a queued message
  into the receiver's table without taking them out of flight, racing a collection that had judged them garbage; the collector freed files the
  receiver had just been given. The fix made peek and the collector exclude each other.
- **Here:** any path that **copies** handles rather than moving them, or that reads a message without removing it, is the analogue. Today:
  `process_clone_handles` copies a whole table (`install_clone`, which shades every object: checked in `as-scale`); a peek of a channel message
  with handles does not exist. **Guard:** the barrier rule stays absolute: every path that creates a reference while a pass runs marks the
  object, and each new path that creates a reference gets a test against a running pass. If a peek-with-handles is ever added, it must be
  designed with the collector, not after.

### 6.2 A holder the collector does not count (use-after-free)
- **Linux:** CVE-2022-2602. io_uring held registered files in a way the Unix-socket collector did not see, so a file io_uring still used could
  be judged garbage. Every new subsystem that holds a file without a file-table entry was a new chance for this.
- **Here:** this is **the main risk of layer 3**. Layer 3 decides "every reference is in flight" by counting; any kernel structure that holds an
  object without being counted makes a live object look like a candidate. This kernel has many holders that are not handle tables. A starting
  list (not complete: OSP6's first task is the full inventory, from the code): address-space mappings (a VMO), port bindings (the bound
  object), job exception channels, timers, pager links (a pager's VMOs and channel), the kernel's own handle table (bootstrap ends), the kernel's
  hold on a loader-started process (OD158 (5)), interrupt objects and IOMMU domains, the swap resource, and any wait or observer record that
  keeps a reference. **Guard:** an INVARIANTS row: every kernel holder of an object is a counted reference, or is shown unable to be part of a
  cycle; each is listed. The whole-graph sweep stays as a test oracle (6.8), which catches a forgotten holder mechanically.

### 6.3 A container the model forgets (use-after-free)
- **Linux:** the 6.10 collector needed fixes for "embryo" sockets: a connection not yet accepted, sitting in a listener's accept queue, can
  already carry descriptors in its own queue; the collector's graph was missing that edge (look up the fixes around CVE-2024-26923, a race of
  the collector with `connect()`).
- **Here:** any object that holds messages (and so handles) while itself being held somewhere unusual: a channel end inside a message inside a
  channel; a pager's channel; an exception channel's queued exception messages; a message parked in a reply slot of `channel_call`. **Guard:**
  the in-flight graph's edges are "message M, queued on object X, holds a reference to object Y"; every place a message with handles can sit is
  listed with its edge, beside the holder inventory of 6.2.

### 6.4 Counts that drift on error paths (leak or use-after-free)
- **Linux:** the in-flight counters had off-by-one bugs on paths that fail part-way (a send that counted its descriptors and then failed),
  leading either to leaks or to premature frees depending on the direction.
- **Here:** `channel_write` already moves handles "only if the whole call succeeds" (SYSCALLS.md). The in-flight count of each object must
  change in the same step as the move, never before a check that can still fail. **Guard:** a model test that runs every error of
  `channel_write`, `channel_call` (request and reply) and `channel_read` (including a read whose copy-out fails and leaves the message queued,
  the amendment of 2026-11-28) and checks the counts against the oracle after each.

### 6.5 The collector on a caller's path (latency, denial of service)
- **Linux:** older versions made `sendmsg` wait for a running collection when too much was in flight, so a send could wait for a whole pass;
  a program could also trigger collections repeatedly.
- **Here:** that is today's `sweep_before_create` near the cap, and process teardown helping a pass. **Guard:** layer 4 (KSC6): no call waits
  for a pass; a creating call helps by one bounded slice and is made again by the kernel; triggers are thresholds, so a program cannot force
  passes faster than it creates garbage. KW1 applies: bounded work between preemption points.

### 6.6 Incremental bookkeeping errors
- **Linux:** the 6.10 SCC collector updates its graph on every enqueue and dequeue, and needed follow-up fixes for edges missed on unusual
  paths. This is why layer 5 is not planned.

### 6.7 Lock order
- The collector looks inside message queues, so its lock meets every channel's lock. In Linux this was a recurring source of ordering bugs.
  **Here:** the collector's place in the lock order (SCHED-SMP-SPEC 3.3, INVARIANTS K-rows) is decided in OSP6 against `obj-split`'s per-object
  locks, and the collector takes one object's lock at a time, never two nested, with the barrier carrying the rest.

### 6.8 Testing that catches these
- **An oracle.** Keep today's whole-graph sweep as a reference model in host tests (and, if affordable, as a debug-kernel audit): after any
  sequence of operations, the layer-3 collector must free exactly the objects the whole-graph sweep would free. This catches 6.1 to 6.4
  mechanically.
- **Concurrency models.** loom and shuttle tests of send, receive, copy-in of a table, close and kill running against a pass, with negative
  controls (a path without its barrier must free a live object in the model). This is the CVE-2021-0920 class.
- **Liveness.** A model in which the graph churns during a pass: the pass finishes in a number of slices bounded by its starting size plus what
  is added (condition 2), and garbage made during it is freed by the next pass (condition 1).
- **Cost.** Cost-growth rows: process exit and a creating call near the cap cost the same with 16 and 192 processes and with many live objects
  outside the in-flight graph.

## 7. What is not settled here (for the engineers, recorded in their OD entries)

- The threshold and the trigger's exact form (a count of in-flight objects; a ratio to survivors of the last pass, as KSC4's old hysteresis
  item proposed).
- Whether one collector thread or per-hart idle work runs the passes, and its priority (it must not be starved: give it a priority, or lend it
  the priority of a creating call that waits on room, as the fence lends to a walker, OD284).
- Whether the whole-graph sweep stays in debug kernels as an audit, and at what cost.
