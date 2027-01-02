# OS Architecture

A capability-based microkernel and userland in Rust for QEMU's RISC-V `virt`
board: multicore, with a Fuchsia-style object model, Plan 9-style per-process
namespaces, our own network stack, and a POSIX-ish compatibility layer on top.
Built for amusement and as an experiment: **every line of code is written by AI;
the human is the product owner.**

Version: v0.1, 2026-11-10. Decisions since then are recorded in `docs/records/decisions.md` (OD numbers); a later
decision amends the sections of this document it touches (for example OD60 and OD72 amend the single-hart and 16 MiB
statements below). Where this document and a later decision, `docs/reference/SYSCALLS.md` or
`docs/reference/INVARIANTS.md` disagree, the later text wins. "Decided" means the product owner said so; "Proposed"
means a recommendation that has not been confirmed. Open questions are `kind: decision` items in `work/`: stop and ask
rather than guessing.

---

## 0. Read this first: relationship to the existing machine

This repository began as a finished BASIC/LOGO home computer. Its `kernel/` lists
**multitasking, processes, user mode, paging, SMP, networking and POSIX
compatibility as non-goals**. This document proposes the opposite on purpose, for
a different kernel, so the two cannot share a kernel binary.

**Settled (2026-11-10, OD25):** the OS lives in this repository as a **new track**
(the S-series). `CLAUDE.md`, `home/DESIGN.md` (D23, D24) and the roadmap of the time
have been amended accordingly.

- The home computer is finished and **keeps its non-goals**. Do not grow `kernel/`
  toward this design.
- New work goes in **new crates and a new kernel binary**. The existing kernel
  keeps booting BASIC and LOGO exactly as it does now.
- The existing pure crates are reused, not forked (see section 1).

### 0.1 Conventions we adopt unchanged from this repo

The repo already embodies the method this project needs. All of these carry over:

- Pure logic in `no_std`, `#![forbid(unsafe_code)]` crates, tested on the host.
  Hardware access only through traits. Every `unsafe` block has a `// SAFETY:`
  comment saying why it holds.
- Golden and scripted tests pin behaviour; write the test first, watch it fail.
- One milestone (or slice) per branch/PR. `main` always builds and boots.
- A roadmap with acceptance criteria; tick a box only when the criterion has been
  **verified** (for kernel work: booted in QEMU, not merely compiled).
- Real design choices go in a decision log. If something cannot be verified in the
  environment (no QEMU, say), say so plainly.
- `make check` is the gate before calling anything done.

---

## 1. Goals, non-goals, and what we reuse

### Goals

- A real (toy) operating system with the moving parts: virtual memory, preemptive
  multitasking on **multiple cores**, user/kernel separation, IPC, drivers,
  a filesystem, a network stack, a shell and userland, ported real software.
- A design in the Fuchsia/Zircon lineage (handles, rights, channels, userspace
  servers) because it is a good design and well represented in what the builders
  know, with a POSIX-ish layer for compatibility.
- **Verifiable by construction.** The primary artifact of the project is not the
  kernel; it is the harness that lets an AI build a kernel without a human reading
  every line (section 3).
- Demo-able milestones. Each stage ends in something you can run in QEMU and judge.

### Non-goals (for now)

- Running real workloads, real hardware, or anything business-critical.
- Self-hosting (compiling the OS on itself). "It will come, or it won't." Do not
  make choices that make it impossible, but do not pay for it.
- NUMA, heterogeneous cores, CPU hotplug, or more than a handful of identical harts.
- A novel research idea. The design is deliberately conventional-for-microkernels.
- Binary size (same as the existing project).

### What we reuse from the existing crates

| Existing crate | Reuse in the new OS |
|---|---|
| `basic` (`Io` trait) | Runs as a userland program: `Io` implemented over stdio handles. Golden transcripts become the userland test. |
| `logo`, `turtle`, `rv64` | LOGO as a userland program once a framebuffer service exists; `Canvas` over a framebuffer memory object. The JIT needs executable mappings (a VM feature to specify). |
| `console` | Line editor and ANSI helpers for the console server and shell. |
| `cartfs` (`BlockDevice` trait) | The block-device trait shape and the independent host-side disk tool pattern (`scripts/disk.py`). The floppy format itself is not the planned filesystem. |
| `kernel/src/virtio_blk.rs` | Reference for the modern virtio-mmio transport (QEMU needs `-global virtio-mmio.force-legacy=false`). The new driver is a userspace server. |
| `scripts/*_test.py` | The QEMU harness pattern: serial scripting, monitor over loopback TCP, `screendump`. |

---

## 2. Decision summary

The full log is in section 17. The shape of the system:

- **Kernel:** Rust microkernel, RV64, S-mode on OpenSBI, Sv39 paging, **multicore
  from the start** (boots on one hart first, with a big lock as a stepping stone).
- **Object model:** typed kernel objects accessed only through handles carrying
  rights. No ambient authority, no uids, no paths in the kernel.
- **Everything else is userspace servers** speaking protocols over channels:
  drivers, filesystems, the network stack, the console.
- **Namespaces:** per-process, a table of path prefix to directory handle,
  assembled by the launcher from a manifest and implemented in the libc.
- **Scheduler:** fixed-priority preemptive with a real-time band; policies are
  pluggable classes **selected at boot** (not live-swappable).
- **Network:** our own stack, written here. External tools and RFCs are fine as
  references and test oracles; third-party stack code is not.
- **Storage first step:** a memory-backed filesystem with BeOS-style indexed
  attributes. A real on-disk filesystem is a longer-term goal.
- **Compatibility:** `fork`, `mmap`, `posix_spawn`, signals are provided by the
  libc and a process server on top of kernel primitives. Room is left in the kernel
  design; they are not first-milestone work.

```text
 user mode   +---------+ +--------+ +--------+ +---------+ +-----------------+
             | shell & | | BASIC, | | memfs  | | net     | | console, driver |
             | programs| | Lua .. | | server | | stack   | | manager, launch |
             +----+----+ +---+----+ +---+----+ +----+----+ +--------+--------+
                  |  libc / native runtime (namespace table, fd table, POSIX shim)
                  +------------------ channels carrying bytes + handles --------+
 -----------------------------------------------------------------------------
 kernel      handles+rights | channels, sockets, ports | VMOs + address spaces
 (small)     processes, threads, jobs | scheduler classes | interrupt objects
             traps, timer, IPIs, TLB shootdown | debug console (panics)
 -----------------------------------------------------------------------------
 firmware    OpenSBI (M-mode): timer, IPI, remote fence, hart start, reset
 hardware    QEMU virt: RV64GC x N harts, AIA (APLIC + IMSIC), virtio-mmio, fw_cfg
```

---

## 3. How the project is built (the process is part of the design)

### 3.1 Roles

- **Product owner (human):** defines what "works" in terms observable by running
  the system; chooses milestones; runs demos; makes the calls recorded as open
  questions. Reads code out of curiosity but is not a required reviewer.
- **Builder (AI):** implements a milestone.
- **Reviewer/adversary (AI, fresh context):** attacks the builder's work against
  the specification, not against the builder's intent. Writes torture tests and
  fuzzers; hunts invariant violations. Has no stake in the code.
- **Referee (not an agent):** oracles that neither agent controls (section 15).

### 3.2 Rules

1. **Acceptance tests exist before the code.** A milestone's acceptance criterion
   is a runnable check, written first.
2. **Independent oracles beat self-written tests.** If the same model writes code
   and tests, they can share a misunderstanding. Prefer tests whose expected
   output comes from outside: upstream suites, host tools, real clients, other
   implementations, an independent reference model.
3. **Core logic lives in host-testable `no_std` crates** behind narrow traits, so
   it can be tested with model-based/property tests, concurrency model checkers
   and Miri without an emulator.
4. **Always green.** A milestone is committed only when bootable and passing.
   No big-bang rewrites; every step is revertable to a working system.
5. **Decision log.** Every design fork the builder resolves is logged with
   alternatives rejected, so the product owner can skim, veto and redirect.
6. **Written invariants.** `INVARIANTS.md` (to be created in S0) states the rules
   every change must preserve: handle unforgeability, rights monotonicity, lock
   ordering, ownership of memory. Reviewers check against it.
7. **A readable syscall table.** `SYSCALLS.md` (S0) lists every syscall with
   preconditions, required rights, and error cases. It is both the contract and
   the one kernel artifact the product owner might actually read. Target about 50
   syscalls.
8. **Observable without a debugger.** Everything must be diagnosable from the
   serial console: structured panic output, structured test lines, QEMU's exit
   device for pass/fail. A fully headless boot-test loop, seconds per change.
9. **Say what could not be verified** (no QEMU, flaky, ran only in one mode).

### 3.2.1 Structured test output

Every OS-track kernel and test program reports through the serial port in lines that
start at column 0 with `##`; anything else on the port is free-form noise and is
ignored. The format (S0, OD28):

```text
##BOOT <name> <version>
##TEST <name> PASS
##TEST <name> FAIL <detail>
##PANIC <message>
##DONE pass=<n> fail=<n>
```

The verdict is QEMU's exit status, from the test finisher device at `0x100000`
(write `0x5555` to pass; `(code << 16) | 0x3333` to fail with status `code`), and the
lines must agree with it. The kernel formats the lines with the pure `kcore::testlog`;
`scripts/os_boot_test.py` parses them with its own independent code, and a
`fail-demo` build proves the harness really sees a failure.

### 3.3 Anticipated failure modes

- Shared blind spots between code and tests (rule 2).
- Heisenbugs: races, interrupt-masking errors, memory-ordering errors. Counter
  with deterministic replay, loom/shuttle on extracted logic, a lock-order
  checker, and stress under `-smp N` in both modes.
- Context drift on a codebase larger than any window. Counter with the docs above,
  small modules behind narrow interfaces, and a decision log.
- Environment stalls (QEMU virtio quirks, nondeterminism) eating days.

---

## 4. Platform

- QEMU `virt`, RV64GC, **N harts** (`-smp N`). OpenSBI (`-bios default`) boots the
  kernel in S-mode. Secondary harts are started through the SBI HSM extension.
- **Sv39** paging (512 GiB virtual, three levels). Kernel in the upper half. Use
  the two software (RSW) PTE bits for kernel bookkeeping such as COW. Use ASIDs.
- Interrupts: **AIA** (APLIC + IMSIC; QEMU `-machine virt,aia=aplic-imsic`, OD35), not the
  PLIC the home computer's memory map describes. Timer and IPIs through SBI first
  (OpenSBI already routes IPIs through the IMSIC); Sstc later if wanted. External device
  interrupts first matter in S6.
- Remote TLB flushes through the SBI RFENCE extension at first.
- Devices: **virtio-mmio** first (no PCI enumeration). PCI/virtio-pci later if
  realism is wanted.
- Discovery: the device tree OpenSBI hands over (`a1`). A small parser in a
  userspace device manager; the kernel needs only what it must (memory, harts,
  interrupt controller).
- Memory model: RVWMO is weak. Atomics and fences are confined to a small audited
  layer (section 7).

---

## 5. Kernel object model

### 5.1 Handles and rights

- A process owns a **handle table**: opaque handle value to (object reference,
  rights mask). Handle values include a generation counter so a stale or reused
  value fails instead of pointing at something new. Value 0 is invalid.
- Operations: close; duplicate (needs the duplicate right; rights can only
  shrink); replace with fewer rights; transfer through a channel.
- Objects are reference-counted with a type tag and destroyed when the last handle
  and the last kernel reference are gone. Each carries a signal mask threads can
  wait on.
- **No ambient authority.** Authority is holding a handle. Syscalls that touch
  hardware or other processes require a handle. Object-creating syscalls are
  permitted but charged to the caller's job (quota, policy). (Proposed; see Q9 on
  quotas.)

### 5.2 Object set (minimal, deliberately small)

| Object | Purpose |
|---|---|
| Channel | Bidirectional message pipe carrying bytes and handles. The one IPC primitive. |
| Socket | Byte-stream pipe (pipes, stdio, network socket endpoints). |
| VMO (memory object) | A chunk of memory that can be mapped, shared, snapshotted. The central memory abstraction. |
| Address space (VMAR) | A process's mappings of VMOs. |
| Process, Thread, Job | Containers; jobs form a tree for cleanup and limits. |
| Port | Wait set (epoll-like): register (object, signals, key), wait for packets. |
| Event / timer | Signalling and time. |
| Interrupt | A device interrupt line as an object (section 11). |
| Resource (root) | Privileged minting authority for device memory and interrupts; held only by early boot code. |

Plus a futex-style user wait/wake primitive so userspace locks avoid a syscall on
the fast path.

### 5.3 Channels

- Message-based (not a stream), bounded in size and queue depth, so one process
  cannot exhaust kernel memory. A message is bytes plus handles; the sender gives
  up the handles and they appear in the receiver's table.
- Closing one endpoint raises **peer-closed** on the other.
- **Bulk data does not go through channel messages.** It goes through shared VMOs;
  channels carry small requests and pass handles to larger buffers.
- A distinct **call** operation (write, then wait for the matching reply) exists
  from the start. It is the hook for priority donation to servers (section 8).

### 5.4 Signals and waiting

Each object exposes signals (readable, writable, peer-closed, plus user bits).
Waiting on one object is layered on the same mechanism as ports, so there is **one
carefully written block/wake path** and one place to get lost wakeups right.

### 5.5 Edge cases that need explicit tests

- Handles inside queued messages when a channel is destroyed (must be closed, not
  leaked).
- A channel endpoint sent over its own channel.
- A process dying with handles open: every object it held is released (leak check
  against allocator counts).
- Stale handle values after close/reuse (generation check).
- Rights escalation attempts through duplicate, replace, transfer and open.

---

## 6. Memory management

**Rule: every memory operation goes through the memory-object (VMO) interface,
never directly to frames.** That one rule keeps `fork`, `mmap` and pagers possible.

### 6.1 Layers

1. **Physical frames.** Frame allocator (buddy or free lists, per-hart caches) plus
   a **frame database** with per-frame ownership and reference counts. Refcounts
   exist from day one so sharing and COW are not a redesign.
2. **Kernel heap.** Slab-style allocator over frames, plugged in as Rust's global
   allocator. (The existing project uses the `linked_list_allocator` crate; see Q2.)
3. **Address spaces.** Sv39; a tree of regions mapping VMOs; enumerable and
   clonable.
4. **VMOs.** Lazily committed (allocate on first touch). Kinds via a **page-source
   slot**: anonymous, physical (device memory), and later pager-backed.

### 6.2 Fault path

The fault handler asks one question: *"memory object, give me a page for this
offset, for read or write."* Lazy commit, COW and (later) userspace pagers all
plug in behind that interface. Invariants checked in tests: no frame mapped by two
unrelated owners; W^X never both; refcounts conserved.

### 6.3 Room left for `fork` and `mmap` (not first-milestone work)

For `fork`: refcounted frames; COW snapshot children of VMOs (shared pages until
one side writes); a software PTE bit for COW; enumerate-and-clone address spaces;
create a process from a cloned space; thread creation with arbitrary initial
registers (so the child returns 0); handle-table duplication with rights masking.
Note: write-protecting the parent's pages for COW needs a **remote TLB shootdown**,
tying it to the SMP design.

For `mmap`: file-backed mappings come from the filesystem server as a VMO.
`MAP_PRIVATE` maps a COW child; `MAP_SHARED` maps it directly. The server's cache
is that same VMO so `read`/`write`/`mmap` are coherent. Early: read-only private
mappings (executables). Later: a pager protocol with dirty-page tracking and
writeback (`msync`).

There is no kernel `fork` and no kernel `exec` initially. Native programs use
explicit spawn; the libc shim composes `fork` from primitives for POSIX programs
(section 14).

---

## 7. SMP and concurrency rules

Multicore is a **firm goal**. Commitments made now because retrofitting them is
painful:

- **Per-hart everything:** run queues, timers, current-thread pointer, scratch
  state, reached through a register. Global state takes explicit locks.
- **A written lock discipline** in `INVARIANTS.md`: a global lock ordering,
  interrupts disabled while a spinlock is held, and a **debug-build lock-order
  checker** (lockdep-style).
- **IPIs and TLB shootdowns from the start** (SBI IPI and RFENCE).
- **One wait/wake primitive**, written once and tested hard (lost wakeups).
- Atomics and fences in a small audited layer; elsewhere Rust's `Send`/`Sync`
  rule out many data races at compile time.
- **Bring-up ladder:** (1) correct locking on one hart; (2) secondary harts with
  **one big kernel lock** (S5); (3) per-object locks on hot paths (scheduler,
  channels) (**superseded**: the roadmap's slice L keeps one lock for object state and carves out only what
  measurement justifies, after the design review's finding D2); (4) finer only where measurements justify it. Each rung leaves the
  system green. A microkernel's small kernel makes a coarse lock viable for long.
- **Skip:** NUMA, hotplug, heterogeneous cores.

### Testing concurrency

Structure core logic (scheduler queues, channel implementation, handle tables,
wait queues) as `no_std` crates that also build on the host, where they are
explored with **loom/shuttle** (exhaustive or randomised interleavings) and
**Miri**. In QEMU, run `-smp 4` under stress in **both** normal mode and
deterministic **icount** mode. Icount serialises vCPUs in a fixed interleaving,
which reproduces bugs but can hide truly parallel races, so run both.

---

## 8. Threads and scheduling

> **Specified in detail, and partly superseded, by `SCHED-SMP-SPEC.md`** (OD85 to OD96): the SMP execution model, the
> scheduler structure (per-hart queues, RT and normal bands, donation), time and the threading model. Where this section and
> that document differ about the *target*, that document wins; this section describes what the first slices built.

- **Thread object:** user register context, **its own kernel stack** (so kernel
  code can simply block mid-function; easier to write and review than
  continuation-passing), state, priority, owning process. A context switch is a
  few dozen lines of assembly (save callee-saved registers, swap stacks).
- **Policy (decided):** fixed-priority preemptive, round-robin within a level,
  with a **real-time band** above the normal band. This is predictable, easy to
  test, and gives a BeOS-like responsive feel.
- **Pluggable, selected at boot (decided):** the kernel keeps mechanism (context
  switch, locking, IPIs, migration, timers, block/wake); policy is a **scheduling
  class** behind a narrow interface (enqueue, dequeue, pick next for this hart,
  tick, choose a hart for a waking thread, yield, priority change, exit). Classes
  have strict precedence (real-time, then normal, then idle). The class is
  chosen at boot via the command line or a build feature. **Live swapping is
  explicitly out of scope.** A userspace policy service gated by a privileged
  scheduler handle is a possible later extension; leave room, do not build it.
- **Guardrails:** each runnable thread is in exactly one place (debug assertions);
  the kernel validates that the policy's choice is a thread it actually holds; a
  watchdog falls back to the default policy if a runnable thread is starved.
- **SMP shape** (as proposed; S5 built one global run queue per priority under the big lock, per-hart queues are slice L): per-hart run queues each with their own lock; wakeups pick a hart
  by affinity and load and poke idle harts with an IPI; migration locks two queues
  in a fixed order; idle harts `wfi`; periodic tick first, tickless later if wanted.
- **Priority inversion:** a high-priority client blocked on a low-priority server.
  The `call` primitive (section 5.3) is where priority donation will attach.
  Not implemented at first; the hook is.
- **Easy to get wrong:** killing a thread running on another hart (needs an IPI);
  thread-object lifetime (reference counting); lost wakeups.
- **Verification:** the scheduler core is a host-testable crate driven by a
  simulated clock. Properties: the highest-priority runnable thread runs (single
  hart); no starvation within a level; threads are never lost across random
  wake/sleep/priority sequences. A **conformance suite** that every policy must
  pass lets an alternative policy be dropped in safely.
- **Demo:** a high-priority thread stays responsive while low-priority CPU hogs run.

---

## 9. Processes and program loading

A process is a container: address space + handle table + threads. Creation is
**explicit construction**:

1. Create an empty process (get handles to the process and its address space).
2. Create VMOs, fill them with the program image, map them.
3. Create a thread with an entry point and stack.
4. Start it, passing exactly **one** handle: a **bootstrap channel**. Everything
   else arrives as a message.

- **The kernel does not parse executables** except for a minimal built-in loader
  for the first process. A userspace launcher parses ELF and builds processes, so
  the executable format stays out of the kernel. Static binaries first; dynamic
  linking later.
- **Boot:** the bootloader/firmware path provides a boot image (an initial
  ramdisk) as a VMO. The kernel starts `init` from it. `init` receives root-level
  handles (boot image, root job, debug console, the root resource for device memory
  and interrupts) and starts the first services: a ramdisk filesystem, then the
  launcher, then the rest.
- **Startup message** (the "process args"): arguments, environment, a namespace
  table (path prefix to directory handle), and other handles each tagged with a
  role (stdout, main thread, ...). The libc consumes it at startup. This is where
  least privilege becomes real: a child gets exactly what its launcher chose.
- **Jobs:** a tree of processes for killing subtrees and applying limits. A minimal
  version early, mostly for cleanup.
- **Death:** all handles close, the address space is torn down, a **terminated**
  signal fires on the process object with the exit code.
- **Rights on a process handle:** start, kill, and read/write memory are separate
  rights. Debugger-level access to another process's memory is a distinct capability.
- **POSIX compatibility (later; see section 14):** `fork` is composed in the libc
  (create a process, snapshot the parent's mappings, duplicate chosen handles,
  start a thread with the parent's registers); `exec` is either spawn-and-replace
  or a kernel operation that clears a process's mappings and threads but keeps the
  process object (keep this open); PIDs, `wait` and signals live in a userspace
  **process server** mapping PIDs to handles. POSIX signals are the ugly part
  (interrupting a thread arbitrarily); defer them.

---

## 10. Namespaces

Plan 9-like per-process namespaces, but capability-based.

- Each process has a **namespace table**: prefix to directory handle (or, later,
  an ordered list of handles; see unions below). It lives in the **userspace libc**,
  not the kernel. The kernel has no notion of paths. Authority is the handles, so a
  holder of a handle can use it whether or not it appears in the table.
- The libc implements POSIX `open()` by longest-prefix match, then sending
  `Open(relative-path, flags/rights)` to that directory's server. The server walks
  the components. Crossing a mount forwards the remainder to the other server. The
  client supplies a fresh channel endpoint with the request; the final server binds
  it, so data flows directly between client and owner. Requests can be issued on the
  new endpoint before the open completes (pipelining).
- The new handle can have at most the rights of the directory handle used. **`..` is
  forbidden** in paths, so a directory handle is a true sandbox boundary.
- **Differences from Plan 9:** the namespace is not kernel state; authority is
  handles, not identity and permission bits; a process can only build namespaces
  from handles it holds; the protocol is channel-based and can carry handles (9P
  cannot).
- **Union directories (decided: later, wanted):** several directories presented as
  one (so `/bin` can combine system, personal and project tools). Implement as an
  ordinary **union server** that fronts several directory handles, so it composes
  with rights attenuation and the powerbox shell and needs no kernel or libc
  special case. Semantics: lookups try layers in order and only "not found" falls
  through; listings merge with the first occurrence winning; creates go to a
  designated writable layer; deleting a name that exists in a lower layer is
  unsupported (as in Plan 9). Requirement on the core design now: the file protocol
  treats directories as first-class forwardable objects.
- **9P is an adapter, not the native protocol.** It assumes identity-based attach
  and cannot pass handles. A 9P bridge is still valuable: QEMU can share a host
  directory into the guest over virtio-9p (to be verified on the RISC-V `virt`
  board), and Linux's 9P client can test our file server.
- **Optional extra:** a synthesized `/net` file server on top of the stack, so shell
  scripts can use TCP with plain redirection.

---

## 11. Interrupts and the driver model

- **In the kernel:** the trap handler, timer, IPIs and interrupt routing. Plus a
  minimal in-kernel debug console that works even if every userspace driver is dead.
- **Interrupt objects:** each interrupt line is an object. When it fires, the kernel
  masks it at the APLIC and raises a signal; a userspace driver thread wakes,
  services the device, then acknowledges (which unmasks). Masking until
  acknowledgement prevents interrupt storms from level-triggered devices. Driver
  interrupt threads run in the real-time band for low latency.
- **Device memory objects:** the root resource can mint a VMO backed by a specific
  physical range (a device's MMIO registers). A driver's whole authority is its MMIO
  VMO, its interrupt object and its DMA buffers.
- **DMA is the honest weak spot.** QEMU's virtio devices access guest physical
  memory directly and there is no IOMMU by default. Userspace drivers contain
  crashes (a stray pointer cannot corrupt the kernel) but not malice. DMA buffers are
  **pinned VMOs** that expose physical addresses only to holders of a specific
  handle. A virtual IOMMU is a possible later tightening.
- **Driver manager** (userspace): parses the device tree, creates device nodes,
  launches the matching driver with only its handles. Drivers publish services over
  channels (a block protocol, a network protocol). Killing and restarting a block
  driver makes a good demo of why the architecture exists.
- **Moving data:** control over channels; bulk data through shared buffers and
  queues registered with the driver, not copied through messages.
- **Cost accepted:** extra context switches per I/O compared with in-kernel drivers.
- **Verification:** the interrupt object's state machine is host-testable. Devices:
  write a pattern to the virtual disk, read it back, compare checksums; ping for
  networking. Milestones: userspace serial echo, block round trip, ping reply.

---

## 12. Filesystem and storage

- **A userspace server** speaking a file protocol over channels: open, read, write,
  attributes, directory listing, link, unlink, rename, sync, and "give me the
  backing memory object". Internally three layers: block cache, on-disk format,
  protocol front end. The format logic is a host-testable crate against a
  block-device trait.
- **Decided for now: a memory-backed filesystem.** It serves the boot image, `/tmp`
  and everything else until a disk filesystem exists. No persistence initially.
- **BeOS-style indexed attributes (decided: wanted).** Extended attributes on files
  plus indexes that support database-style queries, a `query` command, and
  attribute-aware tools. Built in the memory filesystem first and format-independent;
  a later disk format must persist them.
- **Symlinks (decided; amended 2026-11-15):** stored as the format allows, but the server
  **never follows them itself**. It returns the target text and the libc resolves it. The
  target is **relative only**, with no `..` that climbs above the root of the directory
  connection the link was reached through, and it is resolved **against that same
  connection**, so following a link can reach nothing the reader could not already reach by
  that route (no new authority, no confused deputy: a writer cannot make a more privileged
  reader open something the writer could not). Absolute targets are refused at creation.
  Crossing subtrees is done by the namespace (bind, union), not by links. There are no hard
  links (F3): aliasing is the namespace's job.
- **Longer-term: a real on-disk filesystem.** Candidate ladder: an ext2-compatible
  format first (oracles: `mke2fs -d` to build images, `e2fsck` to verify, Linux can
  mount the image; weaker as a journal, strong on semantics), and possibly a
  copy-on-write or log-structured design of our own later. Even then, test **crash
  consistency** by simulating power loss at every write boundary in the host
  harness and running the checker on what is left.
- **File cache and `mmap`:** the server's cache is made of VMOs, handed out through
  the backing-memory request (section 6.3).
- **Concurrency:** a single-threaded event loop per mount first; locking inside a
  multithreaded server is added later and tested hard.

---

## 13. Networking

- **Our own stack, written here (decided).** RFCs, packet captures, Wireshark,
  packetdrill-style tools and real clients are welcome references and oracles.
  Copying or vendoring a third-party stack is not. (smoltcp may be used as a test
  peer on the host.)
- **Shape:** virtio-net driver (userspace) to a network stack server (Ethernet,
  ARP, IPv4, ICMP, UDP, TCP, a DHCP client, a DNS resolver) to applications through
  a sockets interface in the libc. Network access is a **handle to the stack's
  socket service**; a process without it cannot name the network at all.
- **Sockets are handles.** Each socket is an object you talk to. Byte streams use
  the kernel socket object. Start with data copied through it; move to shared ring
  buffers when throughput matters.
- **QEMU networking caveat:** user-mode networking provides DHCP and DNS and NAT out
  and `hostfwd` for inbound TCP/UDP. **Inbound ping from the host does not work in
  user mode** (guest-to-gateway ping does). Capture traffic with
  `-object filter-dump` for inspection in Wireshark.
- **TCP is the hard part:** the state machine, retransmission timers, congestion
  control (start with slow start and AIMD), window scaling, delayed ACKs. Tests in
  layers: fuzzed parsers; scripted packet tests (inject exact segments, assert exact
  responses); a **simulated lossy/reordering/duplicating link** with the property
  "bytes in equals bytes out, no stalls"; interop through QEMU with `curl`
  transfers and checksums.
- **Milestones:** frame echo; ARP and guest pings its gateway; UDP echo, then DHCP;
  TCP client fetches a file from a host `python3 -m http.server` and the hash
  matches; TCP server answers `curl localhost:8080` from the host through `hostfwd`,
  ideally serving files from the memory filesystem; the same under a lossy link;
  DNS.

---

## 14. Userland

- **Two runtime layers.** A **native runtime** in Rust (`no_std` plus an allocator)
  wrapping syscalls, channel protocols and the startup message, used by services
  and tools. A **C libc** (stdio, strings, malloc, a file-descriptor table over the
  file protocol, sockets, pthreads on futexes, the `fork`/`exec` shim) for porting
  existing software. A Rust `std` port is possible but fiddly: defer.
- **The shell:** POSIX-ish syntax with a few builtins, acting as a **powerbox**.
  Running a program grants it stdio and a working directory plus whatever you pass
  explicitly (e.g. `cmd --with /data/project`). **Confined by default** (decided, Q8); trusted programs listed in a
  config file get broader namespaces.
- **Console server:** line editing, echo and key input (reusing the `console`
  crate). Ctrl-C simply terminates the foreground job; real signal semantics later.
- **Component manifest:** `init` reads a plain-text manifest declaring what each
  service uses and offers and builds each process's namespace from it. The Fuchsia
  component idea at toy scale.
- **Introspection:** a `/proc`-like service of synthesized files so `ps` and `top`
  are plain file reads.
- **Utilities:** `ls`, `cat`, `cp`, `mv`, `rm`, `mkdir`, `ps`, a tiny editor and
  pager, a network fetch tool, `query` for attribute indexes.
- **The BASIC machine** returns as an ordinary userland program (the `basic` crate
  over stdio-backed `Io`); LOGO when a framebuffer service exists.
- **Graphics** (virtio-gpu and input devices, a compositor): a separate later topic.
- **Ported software as oracles**, in rising difficulty: Lua (tiny, plain C, a good
  libc test), a small HTTP server, SQLite (a brutal test of file semantics and
  `mmap`), one day a small C compiler.

---

## 15. Verification strategy

| Layer | What | Notes |
|---|---|---|
| 1. Host unit and property tests | Pure `no_std` crates: frame allocator, VM bookkeeping, handle table, channel state machine, scheduler core, filesystem format, TCP state machine, parsers | Model-based: random operation sequences compared against a trivially simple reference model |
| 2. Concurrency checking | loom/shuttle, Miri, on extracted core logic | Interleaving exploration |
| 3. Golden and scripted tests | Shell sessions (expect-style), protocol transcripts, BASIC goldens running as a userland program | Reuses the repo's golden-test habits |
| 4. QEMU boot tests | Serial scripting, structured test lines, QEMU exit device for pass/fail | Extend `scripts/*_test.py` |
| 5. Stress | Random channel/VMO/process churn, TCP under a hostile link, `-smp 4` in normal and icount modes | Debug lock-order checker on |
| 6. External oracles | `curl`, packet captures, upstream test suites, ported software, host tools (`e2fsck` later) | Not written by the builder |
| 7. Fuzzing | ELF loader, packet parsers, device-tree parser, message decoding | Parsers must not panic on hostile input |

Invariants worth encoding directly as property tests: handles cannot be forged;
rights never increase through duplicate, replace, transfer or open; `..` cannot
escape a directory handle; no frame mapped by two unrelated owners; W^X; refcounts
conserved; killing a process leaves no leaked objects.

---

## 16. Milestone ladder

Crate names: `kcore` (pure kernel logic), `abi` (syscall numbers shared by kernel and userland),
`proto` (wire formats), `memfs` (the pure tree), `rt` (native runtime), `libc` and `cfmt` (the C library and its
printf core), `shell-core`, `init` (the user programs and servers, one binary each: `memfsd`, `consoled`,
`launcher`, `blkd`, `devmgr`, `sh`, ...) and the kernel binary `kernel/`. (The first proposal listed one crate per server
and provisional names; S0 fixed the names above.) The OS kernel gets its own directory with its own `.cargo/config.toml`, like `kernel/` (proposed; S0 confirms). Milestones are prefixed **S** to avoid colliding with the existing
M and L series. Each milestone ends in a demo and has a runnable acceptance check.

- **S0: Foundation.** Workspace for the new crates; host test setup including
  loom/shuttle/Miri; a stub kernel in QEMU that prints structured test lines and
  exits through the test finisher with a pass/fail code; `INVARIANTS.md` and
  `SYSCALLS.md` skeletons. *Acceptance:* a host test run and a headless boot test
  both gate `make` targets.
- **S1: Memory.** Sv39 on, frame allocator with refcounts, kernel heap, page-fault
  handler. *Acceptance:* model-based tests agree with the reference on the host;
  in QEMU, map/unmap/fault sequences return allocation counts to baseline.
- **S2: Threads and scheduling (one hart).** Context switch, timer preemption,
  fixed-priority plus real-time band, the single block/wake path. *Acceptance:* a
  high-priority thread stays within a latency bound while CPU hogs run; the
  scheduler conformance suite passes.
- **S3: User mode, syscalls, handles, channels, VMOs.** Minimal kernel ELF loader
  starts `init` from the boot image. *Acceptance:* a user test suite passes; each
  syscall's error cases are covered per `SYSCALLS.md`; killing a process leaks no
  objects.
- **S4: First interactive system.** Launcher, startup message, memory filesystem
  server, console server, shell with builtins and external commands, pipes via the
  socket object. *Acceptance:* a scripted shell session passes (`ls`, `cat`, `echo`,
  a pipeline); Ctrl-C kills the foreground job.
- **S5: SMP.** Secondary harts via SBI HSM, per-hart queues, IPIs, TLB shootdown;
  big lock, then fine-grained on hot paths. *Acceptance:* every earlier suite passes
  with `-smp 4` in normal and icount modes; a long stress run reports no lock-order
  violations and no leaks.
- **S6: Storage drivers.** Driver manager, userspace virtio-blk driver, block
  protocol. *Acceptance:* write/read/compare pattern; killing and restarting the
  driver is survivable.
- **S7: libc and ported software.** C libc subset, threads on futexes, BASIC as a
  program, Lua port. *Acceptance:* BASIC goldens pass as a userland program; a Lua
  test script passes.
- **S8: Network, lower layers.** virtio-net, ARP, ICMP, UDP, DHCP. *Acceptance:*
  guest pings its gateway; UDP echo through `hostfwd`.
- **S9: TCP and HTTP.** *Acceptance:* hash-verified fetch from a host HTTP server;
  host `curl` against an in-OS HTTP server serving memory-filesystem files; the
  lossy-link suite passes.
- **S10: Namespaces and attributes.** Indexed attributes and `query` in the memory
  filesystem; union server; manifest-driven confined-by-default shell. *Acceptance:*
  scripted attribute queries; a union-backed `/bin` demo.
- **S11: Compatibility.** `fork` shim with COW snapshot VMOs, `mmap` private and
  shared, `posix_spawn`, a signals subset, pager-backed VMOs. *Acceptance:* ported
  software that needs `fork` runs.

**Longer-term backlog:** a real on-disk filesystem (ext2-compatible, crash-injection
tested), graphics and input, DNS, scheduler alternatives against the
conformance suite, capability revocation, quotas, live-image niceties, self-hosting.

If you give up early, each rung is still a finished artifact: rung 4 is a working
shell on a preemptive kernel; rung 9 is a machine that serves a web page.

---

## 17. Decision log

Moved to `docs/records/decisions.md` (2026-11-18), an append-only record. Later decisions there amend the
sections of this document.

---

## 18. Open questions

Moved to the work queue as `kind: decision` items (2026-11-18): `scripts/work.py decisions`. The questions of
this section that were open then are `Q-OS4`, `Q-OS5`, `Q-OS6`, `Q-OS9`, `Q-OS10`, `Q-OS11` and `Q-OS12`; the resolved
ones are OD26 (Q1), OD27 (Q2), OD35 (Q3), FS-SPEC (Q7) and OD20 (Q8).

---

## 19. Risks

- Nondeterministic SMP bugs consuming disproportionate time. Mitigations in
  sections 3 and 7.
- Shared blind spots between code and tests. Mitigation: oracles and an independent
  reviewer.
- Scope: this is a large project; the milestone ladder is built so that stopping at
  any rung leaves a finished artifact.
- Userspace drivers under DMA without an IOMMU do not contain malicious drivers
  (documented, accepted).
- Context drift across long builds. Mitigation: the docs in section 3.2, small
  modules and the decision log.

---

## Amendment 2026-11-18: the v1 kernel (OD126 to OD143)

`KERNEL-V1-SPEC.md` states the kernel that is frozen. It replaces the following statements of this document; the rest
stands.

| Section | Statement here | Replaced by |
|---|---|---|
| 1, non-goals | "more than a handful of identical harts", no hotplug | Up to 64 harts; harts go offline and come back; heterogeneous harts, NUMA and physical hotplug stay out (KERNEL-V1-SPEC 1, 5.2, 5.3; OD126, OD132) |
| 1, non-goals | Self-hosting is not paid for | Unchanged, but the memory model a compiler needs is part of v1 (KERNEL-V1-SPEC 3.5, 4) |
| 4 | RV64GC; timer and inter-hart interrupts through SBI; "Sstc later if wanted" | RVA23, enforced at boot; AIA and Sstc required; inter-hart interrupts through the IMSIC; no SBI timer (KERNEL-V1-SPEC 2; OD127) |
| 4 | "the kernel needs only what it must" from the device tree | Every machine fact comes from the device tree (KERNEL-V1-SPEC 2.3) |
| 5.1 | A handle value with a generation counter | 64 bits: 24 slot bits, 40 generation bits (KERNEL-V1-SPEC 3.2; OD129) |
| 3.2 rule 7 | "A readable syscall table ... about 50 syscalls" | The contract is the system library; syscall numbers are private (KERNEL-V1-SPEC 3.1; OD128) |
| 6.1 | "Frame allocator (buddy or free lists ...)", "Slab-style allocator" as proposals | A buddy allocator and a slab allocator, specified (KERNEL-V1-SPEC 4.1, 4.2; OD138) |
| 6.3 | `fork` and `mmap` are "not first-milestone work"; pagers "later" | Copy-on-write children, protect, partial unmap, decommit, resize and pager-backed objects are kernel v1 (KERNEL-V1-SPEC 3.5, 4.3, 4.4; OD133). The `fork` shim and `mmap` in the C library remain user-space work |
| 8 | "periodic tick first, tickless later if wanted" | No tick (KERNEL-V1-SPEC 5.1; OD131) |
| 9 | "`exec` is either spawn-and-replace or a kernel operation ... (keep this open)" | Spawn-and-replace; no kernel operation (OD134) |
| 9 | "POSIX signals are the ugly part ...; defer them" | The kernel provides exception channels, thread suspend and thread state; signals are composed from them in user space (KERNEL-V1-SPEC 3.6; OD137) |
| 14 | "Static binaries first; dynamic linking later" | Dynamic linking is required by the system-library boundary; the loader is user-space work after v1 (OD128) |
| 18 | Q4, Q5, Q6, Q9 | Decided: OD133, OD134, OD133, OD135 |
| 4, 16 | One architecture, with its code spread through the kernel binary | Still one architecture implemented, but behind a boundary (`kernel/src/arch/`, a page-table format, `abi::arch`) so a second is an addition (KERNEL-V1-SPEC 2.6; OD143) |
| 3.2, 7 | Soak under `-smp N` as part of every milestone's acceptance | The soak tier and the long-run tier run only when the owner asks (OD142); what a change needs at one, two and four harts is in the gate |

## Amendment 2026-11-20: inter-hart interrupts (PL6)

Section "IPIs and TLB shootdowns" (SBI IPI and RFENCE): the inter-hart interrupt is a message to the target hart's IMSIC supervisor file (message id 1), not the SBI IPI extension; the AIA is required. Remote fences stay SBI RFENCE.

## Amendment 2026-11-25 (IOMMU): DMA and device interrupts are isolated by an IOMMU

Decided by OD148 and the owner's answers of 2026-11-25 (Q-IOMMU-ABI, Q-IOMMU-IRQ, Q-IOMMU-MODEL, Q-IOMMU-MSI). The contract is `IOMMU-SPEC.md`.
Line numbers are those of this file as it stood on 2026-11-25.

1. **Lines 212 and 213.** "Devices: **virtio-mmio** first (no PCI enumeration). PCI/virtio-pci later if realism is wanted." Superseded: the OS
   track's devices are **virtio-pci** functions behind the platform RISC-V IOMMU, which the profile requires. virtio-mmio slots are not behind
   that IOMMU and are not reachable from user mode. PCI enumeration lives in the device manager; the kernel has no PCI code (IOMMU-SPEC 2 and 9).
2. **Section 11, the interrupt-objects bullet (lines 485 to 489).** "each interrupt line is an object. When it fires, the kernel masks it at the
   APLIC and raises a signal; a userspace driver thread wakes, services the device, then acknowledges (which unmasks)." This stands for a wired
   source. There is a second kind of interrupt object, the **vector** of a device domain: a device's MSI-X vector, translated by the IOMMU in MRIF
   mode, masked by the enable bit of the vector's own interrupt file and unmasked by the acknowledgement. A vector is granted on a domain by its
   supervisor; the driver's handle can wait and acknowledge and names nothing else (IOMMU-SPEC 8). PCI INTx is never an interrupt object.
3. **Section 11, lines 493 to 497.** "**DMA is the honest weak spot.** QEMU's virtio devices access guest physical memory directly and there is no
   IOMMU by default. Userspace drivers contain crashes (a stray pointer cannot corrupt the kernel) but not malice. DMA buffers are **pinned VMOs**
   that expose physical addresses only to holders of a specific handle. A virtual IOMMU is a possible later tightening." Superseded: a device
   reaches exactly the frames mapped into its **device domain**, with the access granted, and causes exactly the interrupts of the vectors granted
   on it. DMA buffers are pinned VMOs mapped into the domain at I/O addresses the kernel chooses; no physical address is learnable from user mode;
   a frame is freed only after the device's translation to it was invalidated and fenced. A driver holds, for DMA, its buffers and the map and
   unmap rights on its own device's domain. Userspace drivers contain malice as far as IOMMU-SPEC 1 and 15 state, and no further.
4. **Section 19, lines 708 and 709.** "Userspace drivers under DMA without an IOMMU do not contain malicious drivers (documented, accepted)."
   Withdrawn. The risk that replaces it is IOMMU-SPEC 15.1: the isolation is proven on one emulated IOMMU, QEMU's virtio devices opt in to it, and
   interrupt isolation rests on one optional capability (MRIF).
5. **Section 11, the device-memory bullet (lines 490 to 492).** "the root resource can mint a VMO backed by a specific physical range (a device's
   MMIO registers). A driver's whole authority is its MMIO VMO, its interrupt object and its DMA buffers." The first sentence stands, for the
   ranges IOMMU-SPEC 2.6 admits. The second is superseded: a driver's whole authority over its device is the VMO of its register BAR, one
   interrupt handle per granted vector, its DMA VMOs, and a handle to its device's domain with the map and unmap rights only (IOMMU-SPEC 9). It
   holds no control right on the domain and nothing that names a physical address, an interrupt identity or configuration space.

## Amendment 2026-11-29: a request that timed out may still have taken effect, in every protocol (OD189, OD193) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-11-29: "5b yes" and "i will accept all your recommendations ... on T296"); an agent may not amend a spec without it.**

Every IPC protocol of the system follows one rule, whichever document defines it (the file, service-directory and runtime protocols of S4, SD and R, and equally the network, block, device-manager, launch, spawn, console and terminal protocols). A client that stops waiting for a reply (a timeout, a cancelled wait, a closed handle) does not know whether the server acted: the request may or may not have taken effect. Every request that changes state is therefore either idempotent (doing it twice leaves the same state as doing it once) or carries a request id chosen by the client; the server remembers the outcome of a connection's recent request ids, and a retry with an id it remembers returns the first outcome without acting again. Requests that only read are always safe to retry. Each request's description says which of the two it is.

## Amendment 2026-11-30: which channels the timed-out request rule covers (OD208) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-11-30, agreeing to the manager's recommendations on T298, T300 and T301: "Agreed to all three"); an agent may not amend a spec without it.**

The amendment of 2026-11-29 (OD189, OD193) applies the timed-out request rule to every IPC protocol. It is made precise: the rule covers every **request protocol**, which is every protocol a client uses to ask a server to act, including text protocols such as `authd`'s (USER-VIEW-SPEC amendment of 2026-11-30). It does not cover an **internal control channel**, which links a supervisor to the one trusted peer it started, and whose two ends fail and restart together: procd's control channel (`A<pid>`, `D<pid>`) and the supervisor and driver channels of `netsup`, `netd` and `netdrv`. On such a channel a side that stops waiting for a reply does not retry: it treats its peer as failed, and the supervisor's restart rule applies. One-way notifications that have no reply (a file server's ready byte, the bytes of a signal channel) are outside the rule, which is about a client waiting for a reply.

## Amendment 2026-12-01: the swap pager and `memd` (Q-RCL 2, 4; OD236) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-01, answering Q-PXM and Q-RCL one question at a time: "Yes, (a)" and the like, and "that's all fine for now" to Q-RCL Q3, after the owner's statement that "we should be able to use swap, although it should not be required"); an agent may not amend a spec without it.**

Section 6.1 (the memory layers) gains the **swap pager**, a user-mode server that owns a swap area and answers the kernel's write and read requests; the kernel's page index keeps where each page went. Section 14 (the system services) gains **`memd`**, the memory policy: it holds the pressure object and the root job, asks pagers to trim on LOW, and ends only jobs marked `oom: kill` on CRITICAL. A swap area on a file of the file system is allowed only with its disk extents resolved when it is attached, so that paging never calls the file server. The mount table's `swap` kind (FS-SPEC 6) is the later way to name an area.

## Amendment 2026-12-03: objects are charged to the job the creating call names; creation policies (abi-coherence AC4, OD259) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-03, approving the abi-coherence epic's spec amendments with "All approved"); an agent may not amend a spec without it.**

Section 5.1 (jobs): **an object is charged to the job its creating call names** (a `job` argument, a job handle with MANAGE, or 0 for the caller's own job), for every call that makes an object; `thread_spawn` charges the target process's job and `job_create` its parent. A job also has a **creation-policy mask** (a field of its limits record) that denies whole kinds of object to the job and to every job below it; a denied create is ACCESS_DENIED and charges nothing, and a job's mask only grows (SYSCALLS.md, "Creation policies").

## Amendment 2026-12-03: the timer object, user packets and WRITABLE; Q10 answered: revocation is by proxy (OD264, OD265, OD266) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-03, answering Q-OBJ with D1 (a), D2 (a), D3 (a) and "Approve all six"); an agent may not amend a spec without it.**

Section 5.2: the row "Event / timer" is built as two objects, the event and a timer object that KERNEL-V1-SPEC's amendment of this date describes. Sections 5.3 and 5.4: a port takes user packets (`port_queue`), and a channel's WRITABLE signal means room for a message of the maximum size. **Section 18, Q10: answered (OD264, the owner, 2026-12-03): capability revocation is by proxy.** The kernel has no revoke call and no handle-derivation tree; a holder that may need to take a right back gives the other party a handle to a proxy it serves, and the proxy closing its end, or refusing, is the revocation. Passing a service connection on is an ordinary handle transfer; a passer that must keep the power to cut it off passes a proxy connection instead.

## Amendment 2026-12-04: the object domain is split (OD275, OD276) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-04); an agent may not amend a spec without it.**

Section 7, the bring-up ladder: the note on rung (3), "**superseded**: the roadmap's slice L keeps one lock for object state and carves out only what measurement justifies", is itself superseded. The object domain moves to per-object locks as SCHED-SMP-SPEC's amendment of 2026-12-04 (b) describes:
- each process's handle table has its own lock;
- each object has its own lock;
- each port's ready list has a leaf lock;
- a residual global lock keeps only what has no owner;
- handle and process lookups take no lock (epoch-based reclamation, OD276).

The split is accepted structurally, not by a measured trigger (OD275). Section 5.4's "one carefully written block/wake path" still holds: the path is now an observer list on each object (W-SPEC's amendment of 2026-12-04), still one mechanism for single waits and ports.

## Amendment 2026-12-16: the read request, and a server never lends a thread to a client's pager (D18 option 3, OD416) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-16, with the choice of D18's option 3: "This counts as approval for all relevant spec changes"); an agent may not amend a spec without it.**

1. **Section 5 (the kernel object model) gains one object kind, the read request**: an asynchronous read of a range of a VMO, made with `vmo_read_async`, complete when it raises READABLE, read with `vmo_read_result`, cancelled by closing its one handle, charged to the job its creator names. Its contract is KERNEL-V1-SPEC's second amendment of 2026-12-16.
2. **Section 6 (memory management): a VMO is legal tender.** A VMO is good wherever a VMO is accepted, whatever backs it; no receiver refuses one for its backing, and no sender is responsible for knowing how its memory is backed.
3. **Sections 9 and 14 (program loading, userland): how a server reads memory a client gave it.** A server that reads a VMO supplied by a party it does not trust reads it with read requests bound to the port its loop waits on, charged to that client's job. It does not read it with `vmo_read`, map it and touch it, or give the read a thread: any of those lets the client's pager hold a thread of the server. A program reading a VMO from a server it depends on (a file's pages from the file server, its own startup strings from its parent) blocks its own thread as before; that wait is its own.

## Amendment 2026-12-17: local clients do not resend; a timeout still means the outcome is unknown, in every protocol (OD421) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-17.** Asked "May I add dated amendments to all eight?" (SCHED-SMP-SPEC, W-SPEC, R-SPEC, NET-DESIGN, S4-SPEC, SD-SPEC, OS-ARCHITECTURE, KERNEL-V1-SPEC), the owner answered "Amend all eight". The design is the owner's choice the same day, "Out-of-band reply ids", over keeping OD379's reserved id bit. An agent may not amend a spec without such approval.

**Local clients do not resend, and servers keep no table of request ids.** This replaces the rule of the amendment of 2026-11-29 (OD189, OD193) that a state-changing request be idempotent or carry a client-chosen id, which the server remembers so that a retry gets the first outcome. A `channel_call` now has one outcome or none: the kernel delivers its reply to the caller alone (the reply id, OD421), withdraws a request the server has not read when the call is abandoned, and keeps an interrupted call so that it can be resumed rather than sent again. What stays is the warning: **a call that ends with TIMED_OUT has an unknown outcome**, since the server may have acted. A program that needs to know asks the server about the state. It does not resend the request. The request-id tables (`proto::retry`, `svc::IdTable`, `svc::Standalone`) are deleted, and so is `docs/reference/REQUEST-IDS.md`. The amendments of 2026-11-29 (OD189, OD193) and 2026-11-30 (OD208) are superseded in their resend and request-id parts. The protocols they cover are unchanged otherwise. A protocol that runs over the network, such as DNS over UDP, keeps the retransmission its own standard defines: that is the network's, not a local resend (OD420).

## Amendment 2026-12-17 (second): the launcher and the runtime layers under dynamic linking (OD423) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-17:** the owner answered "Approve as written" to the drafts in `docs/records/dynlink-spec-drafts-2026-12-17.md`, whose content they had agreed the same day (OD423). An agent may not amend a spec without such approval.

**Sections 9 and 14 (the launcher and the runtime layers).**
- The launcher maps static programs and starts dynamic ones through their interpreter `libos.so`, handing it the program's image and a loader-service channel.
- The two runtime layers of section 14 become one shared object for programs (`libos.so`) and the static server runtime for the system set (`rt::service`, `svc`, `proto`).

## Amendment 2026-12-20: a call that times out says whether the server had the request, in every protocol (OD431) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-20.** Told that the `ipc-kernel` epic needs amendments to KERNEL-V1-SPEC (section 2.5, where the queued-bytes row goes; section 4.7, what a socket charges; the call, for timeouts; and the list of calls), the owner answered "i am OK with all the spec changes and your recommendations". The drafted text, which also changes S9-SPEC, NET-DESIGN, NET-SPEC, OS-ARCHITECTURE, S4-SPEC, R-SPEC, SD-SPEC and SCHED-SMP-SPEC and settles the details in OD440, is in `docs/records/spec-drafts-2026-12-20.md`; the owner answered "Approve all drafts". The approval covers these amendments and no other. An agent may not amend a spec without it.

It changes the amendment of 2026-12-17 (OD421). The kernel's rule is KERNEL-V1-SPEC's, as amended the same day.

1. "What stays is the warning: **a call that ends with TIMED_OUT has an unknown outcome**, since the server may have acted." is replaced by this:
   - **A call that ends with TIMED_OUT says whether the server had the request.** Its second result is 1 when the server had not read it: the kernel took it back, the server never sees it, and its handles are back in the caller's table. Nothing happened.
   - Its second result is 0 when the server had read it. Then the outcome is unknown, since the server may have acted.
   - "A program that needs to know asks the server about the state. It does not resend the request." stands, for the second case.
2. "withdraws a request the server has not read when the call is abandoned" also holds for a call whose deadline passes and for a caller that is killed.

## Amendment 2026-12-20 (second): the process server is one daemon for the machine, `exec` keeps the PID, and the console sends signals (OD392, OD432, OD435) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-20.** Told that the `signals` epic needs amendments to KERNEL-V1-SPEC 3.6, USER-VIEW-SPEC, S4-SPEC and S7-SPEC, the owner answered "i am OK with all the spec changes and your recommendations". The drafted text, which also changes SCHED-SMP-SPEC, FS-SPEC, SHELL-SPEC and OS-ARCHITECTURE and settles the details in OD441, is in `docs/records/spec-drafts-2026-12-20.md`; the owner answered "Approve all drafts". The approval covers these amendments and no other. An agent may not amend a spec without it.

It changes sections 9 and 14.

1. **The process server (section 9).** "PIDs, `wait` and signals live in a userspace **process server** mapping PIDs to handles" stands, made precise: the process server is `pidd`, one daemon for the machine. PIDs are global, and a program sees the PIDs of its own scope and of the scopes nested inside it (OD435, OD441). A program's scope is its session's, or a new one nested in its starter's when it was started with a new scope by a sandboxing command; the default confined namespace makes no new scope. Scopes nest as Linux's PID namespaces do: a starter sees into the scope it made, and the program inside cannot see out. The root scope, of `init`, contains every scope. If `pidd` dies, the sessions end. USER-VIEW-SPEC (as amended today) describes it.

2. **`exec` (section 9).** `exec` stays spawn-and-replace, with no kernel operation (OD134). The new program is a new process that takes the caller's PID, parent and process group, and the caller ends, so a PID names one process before and after.

3. **Signals (section 9).** The row of the amendment of 2026-11-18, "The kernel provides exception channels, thread suspend and thread state; signals are composed from them in user space", stands. The suspend it names includes the suspend that stops a thread only at its return to user code (KERNEL-V1-SPEC 3.6, as amended today; OD432).

4. **The console server (section 14).** "Ctrl-C simply terminates the foreground job; real signal semantics later." is replaced: Ctrl-C, Ctrl-\\ and Ctrl-Z send SIGINT, SIGQUIT and SIGTSTP to the terminal's foreground process group, and Ctrl-] always ends it (OD436).

## Amendment 2026-12-26: a program that is given a socket needs no network name to use it (OD398, OD434) — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-26** ("Please update all those 'stale-specs' problems"). It makes the text say what the code does after the `ipc-kernel` and `sockets` epics; it changes no behaviour. The approval covers this amendment and no other. An agent may not amend a spec without it.

It makes the section on the network (the bullet "**Shape:**") agree with the amendment of USER-VIEW-SPEC of 2026-12-20 (second), item 3, which the owner approved with the drafts of that day. "A process without [the handle to the stack's socket service] cannot name the network at all" stays true of *making* a socket. A program that **receives** a network socket, by inheritance across `fork` or `exec` or passed with `SCM_RIGHTS`, can use that socket; it cannot make a new one, and `socket()` fails with `EACCES`.

## Amendment 2027-01-02: who links `libos.so`, and what the system set uses of it (OD423, OD527, OD528) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2027-01-02:** asked about the spec amendments that were waiting for review, the owner answered "all approved". It was written from the replacement proposed for the second bullet of the amendment of 2026-12-17 (second) and the plan of the `dynamic` work to what the code does, and where it differs from a draft it says what the code does; this final wording was not put to the owner before it was appended. An agent may not amend a spec without the owner's approval.

In the amendment of 2026-12-17 (second), "The two runtime layers of section 14 become one shared object for programs (`libos.so`) and the static server runtime for the system set (`rt::service`, `svc`, `proto`)." is replaced by this.

1. **Every program links `libos.so` dynamically,** but for those the kernel starts (`init`; in a test boot, the test suite) and the test programs that are written on `rt` and `proto` directly or exercise the kernel's ABI itself.
2. **The system set** links `rt`, `svc` and `proto` statically and uses the library's system surface (`LIBOS_SYSTEM`), which is version-locked to the boot image and is no interface.
3. **A daemon uses nothing else of the library** but the compiler's `mem*` names, and never enters its C layer.
4. **Where this lives (sections 14 and 16).** `libos` builds `libos.so`; `os` is what Rust programs are written on; `dynload` is the loader's pure half; `rtcore` defines the system surface; `apps/` holds the ordinary programs.
