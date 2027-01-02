# KERNEL-V1: the kernel that is frozen (specification, v1, 2026-11-18)

Version: v1, 2026-11-18.

This document states what the OS-track kernel is when it is declared finished for a while ("v1"): its targets, its
contract with user programs, its memory model, its scaling, power and hardening properties, and how it is tested. It is
the result of the owner's kernel review of 2026-11-18 and the decisions OD126 to OD143 (`docs/records/decisions.md`).

It **amends** `OS-ARCHITECTURE.md` (sections 1, 4, 5, 6, 7, 9, 11), `SCHED-SMP-SPEC.md` (sections 1.3, 3, 4.4, 4.11,
4.12, 5.1) and `T-SPEC.md` (section 3); each of those carries a dated amendment that points here. Where this document
and an older spec differ, this one wins. What the kernel does today is in `docs/reference/SYSCALLS.md` and
`docs/reference/INVARIANTS.md`; what is left to do is in `work/`.

"Decided" below means the owner said so on 2026-11-18. Everything else is the design chosen here to meet those
decisions; a change to it is a dated amendment at the end.

---

## 1. Targets (Decided)

| Subject | Target |
|---|---|
| Processor | The RVA23 profile (RVA23S64 kernel, RVA23U64 user), **enforced**: the kernel refuses to boot on a hart that lacks a required extension (section 2.1). Also required beyond the profile: AIA (APLIC and IMSIC, message-signalled mode) and Sstc |
| Machine | QEMU `virt` is the only machine tested. Every machine fact comes from the device tree (section 2.3), so a second machine is a matter of drivers, not kernel constants |
| Scale | Up to 64 harts; up to 128 GiB of RAM (Sv39). Hundreds of processes, tens of thousands of threads. Nothing may preclude more harts later |
| Power | No periodic tick. Harts can be taken offline and brought back. Deeper idle states and suspend-to-RAM through firmware. Timer slack. Heterogeneous harts stay out, but hart placement is a replaceable policy |
| Contract | The stable interface for programs is the **system library** the kernel provides, not the syscall instruction or its numbers (section 3.1) |
| Hardening | Address randomisation for programs and for the kernel; a kernel entropy pool; no ambient debug calls. Shadow stacks, landing pads, pointer masking and speculation mitigations have reserved ABI space only (section 7.5) |
| Architectures | RISC-V is the only one implemented. The kernel is organised so that a second one (AArch64 is the one in mind) is an added directory, not a rewrite (section 2.6) |
| Scope of the work | The kernel, plus whatever must change in `rt`, the C library and the servers to keep the system green at every step |

Non-goals of v1: heterogeneous harts, NUMA, physical hotplug, Sv48, large pages for user mappings, an IOMMU, implementing a second
architecture (its place is prepared: section 2.6), a fair scheduling class (SCHED-SMP-SPEC 4.7 stays deferred), splitting the object lock (SCHED-SMP-SPEC
3.13 keeps its trigger), bring-up on a physical board.

---

## 2. Platform

### 2.1 The profile is checked, not assumed

* At boot every hart checks the extensions the kernel relies on and stops with a structured `##PANIC missing
  extension <name>` line if one is absent. The list is one table in the kernel (`REQUIRED_EXTENSIONS`): the RVA23S64
  mandatory set as the kernel uses it (Sv39, Svade, Sstc, Zicbom, Zicboz, Zba, Zbb, Zbs, V, Zicntr), plus AIA. Each
  entry is confirmed against the profile text when it is added (OD47). The source of truth is the device tree's ISA strings, cross-checked by a probe
  where the privileged architecture allows one (`stimecmp` writable, `senvcfg` bits stick, `vlenb` non-zero).
* There are no fallbacks for a required extension: no SBI timer, no polling mode without an interrupt controller, no
  flush-on-every-switch mode for a short ASID field (section 5.4 covers short ASIDs by generations instead).
* The kernel is compiled for the profile's scalar extensions (never F, D or V: FP3 and its vector twin). User
  programs, `rt` and C are compiled for RVA23U64, vector included.
* The test machine is `-cpu rva23s64` everywhere. No test boots another CPU.

### 2.2 Per-thread machine state

* **Floating point** as today (FP1 to FP3).
* **Vector**: the same lazy scheme. A thread starts with `sstatus.VS` Off; its first vector instruction traps, the
  kernel allocates a state buffer of `32 * vlenb` bytes plus the vector CSRs, zeroed, and retries. Dirty state is
  saved on every trap from user mode and restored by token on return, exactly as FP2 says for floating point.
  `vlenb` is read once at boot; harts that disagree are a boot failure. The buffer is kernel memory charged to the
  thread's job (section 4.7).
* **Environment configuration**: `senvcfg` enables `cbo.zero`, `cbo.clean`, `cbo.flush` and `cbo.inval` for user
  mode on every hart (drivers with DMA need the cache-block calls; C libraries built for the profile use
  `cbo.zero`).
* **Instruction cache**: when a frame is first mapped executable in an address space, the kernel executes `fence.i`
  locally and SBI `remote_fence_i` on every other online hart before the mapping is used. (Once per code page;
  QEMU does not need it, hardware does.)

### 2.3 Discovery: what comes from the device tree

The kernel parses the device tree firmware passes in `a1` (the pointer, not an assumed place in RAM) with
`kcore::fdt`. Nothing in this table is a constant in the kernel or in `abi`:

| Fact | Source | Replaces |
|---|---|---|
| RAM ranges, reserved ranges | `/memory`, `/reserved-memory`, the memory reservation block | `RAM_BASE`, `RAM_SIZE`, "the top 2 MiB holds the tree" |
| Where the kernel was loaded | computed by position-independent early boot code | `KERNEL_PHYS` |
| Timer frequency | `/cpus/timebase-frequency` | `TICK_CYCLES`, the 10 MHz assumption in the latency trace |
| Harts: count, hart ids (any values, need not be dense), ISA strings | `/cpus/cpu@*` | `MAX_HARTS` 8 and the scan of ids 0 to 7 |
| Interrupt controller: APLIC base, number of sources, each hart's IMSIC file | `riscv,aplic`, `riscv,imsics` | `APLIC_BASE`, `MAX_IRQ` |
| Console | the `/chosen/stdout-path` UART (NS16550A); the SBI debug console when there is none | the address `0x1000_0000` |
| Power off and reset | SBI system reset; the test finisher node when present (test builds) | the address `0x10_0000` |
| Device memory a physical VMO may name | every `reg` range of a device node that is not RAM and not a device the kernel drives | `DEVICE_WINDOWS` |
| Cache block size | `riscv,cbom-block-size`, `riscv,cboz-block-size` (exported to user mode in the system library's data page) | none today |
| Entropy | `/chosen/rng-seed`, `/chosen/kaslr-seed` | none today |

A hart has a dense **index** (0 to n-1, in device-tree order, the boot hart first) and a firmware **id**; every
kernel structure uses the index and only the SBI and AIA layers use the id. The limit is 64 harts (masks are one
`u64`); per-hart records, boot stacks and emergency stacks are allocated at boot for the harts found.

### 2.4 Interrupts and timers

* AIA in message-signalled mode is the only interrupt model. Inter-hart interrupts are sent by writing the target
  hart's IMSIC file directly (one reserved interrupt identity), not through SBI.
* Remote TLB flushes stay SBI RFENCE (SCHED-SMP-SPEC X5).
* The timer is `stimecmp`. There is **no tick**: section 5.1.

### 2.5 Limits are derived, not tuned

The constants of `abi::limits` that exist to protect kernel memory become values computed at boot from RAM, and act
only as backstops behind the job quotas (section 4.7):

| Backstop | Value |
|---|---|
| Live kernel objects | RAM bytes / 4096 |
| Queued IPC bytes, whole system | RAM / 32 |
| Processes | RAM / 1 MiB, at most 2^20 |
| User threads | RAM / 64 KiB, at most the kernel-stack window |
| DMA pages, whole system | RAM / 16 |
| Kernel heap | bounded by RAM, not by a fixed window |

Per-object limits that are part of the contract stay constants: 64 KiB and 64 handles per message, 128 messages and
256 KiB queued per channel end, 64 KiB per socket buffer. Per-process ceilings (handles, regions, threads) are the
job's quota, with no constant below it.

### 2.6 The architecture boundary (Decided, OD143)

Everything that depends on the processor architecture lives behind one boundary, so that AArch64 can be added later
without touching the rest of the kernel. Nothing below is an AArch64 implementation; it is how the RISC-V code is
arranged.

* **Where the code lives.** `kernel/src/arch/riscv64/` holds all of it: boot entry and early paging, the trap entry
  and exit assembly, the trap frame, the context switch, the per-hart register (`tp`), control-register access,
  firmware calls (SBI), the timer, inter-hart interrupts, TLB and cache maintenance, FP and vector state save and
  restore, the interrupt controller driver (AIA), idle and suspend entry, and the extension check of 2.1.
  `kernel/src/arch/mod.rs` re-exports the selected architecture as `arch::*`.
* **The interface.** The rest of the kernel uses only the items `arch/mod.rs` documents: a `TrapFrame` type with
  accessors (syscall number and arguments, return values, program counter, the stack pointer, "came from user
  mode"); `Context` and `switch`; `this_cpu()`; `irq_save` and `irq_restore`; `timer_set` and `clock_read`;
  `ipi_send`; `tlb_flush_page`, `tlb_flush_asid`, `tlb_shootdown`, `icache_sync`; `MachineState` save and restore
  for each lazily switched unit; `trait IrqChip` (enable, mask, unmask, claim, route) with the AIA as its one
  implementation; `cpu_idle`, `cpu_suspend`, `cpu_start`, `cpu_stop`, `system_suspend`, `system_reset`; a
  `Fault` decoded from the trap (kind, address, access) so no code outside `arch` reads a cause register.
* **Page tables.** `kcore::pagetable` is generic over a `PageTableFormat` (entry encoding, levels, large-page
  levels, the software bits, how an address-space identifier is installed); Sv39 is its one implementation. The
  address-space code above it names no bit of an entry.
* **Constants that differ by architecture** are in `abi::arch`: the user address range, the stack arena, the layout
  of each `thread_read_state` kind, the raw cause value carried in an exception message. Everything else in `abi`
  is the same on every architecture, including handles, rights, statuses, limits and the call set.
* **Names.** Kernel code outside `arch` says "hart" for a processor as today; nothing outside `arch` names a
  RISC-V register, control register, instruction or firmware call. Exit codes for unhandled faults use the
  exception kind of section 3.6 (`-1000 - kind`), not a RISC-V cause number.
* **What is already shared.** The device tree (section 2.3) is what AArch64 firmware provides too; the pure crates
  have no architecture in them apart from the page-table format; the system library is built per architecture
  from the same call table.
* **The check.** The docs check refuses `asm!`, `global_asm!`, a control-register name or an SBI call outside
  `kernel/src/arch/` and `libsys`. The kernel crate compiles (`cargo check`) for `aarch64-unknown-none` against a
  stub `arch/aarch64/` whose every function is `unimplemented!()`: that proves the boundary is complete without
  implementing anything. The stub carries no behaviour and is never booted.
* A second architecture needs its own profile-floor decision beside OD127 before it is implemented.

---

## 3. The contract with programs

### 3.1 The system library is the boundary (Decided, OD128)

* The kernel image contains a shared object, `libsys.so` (ELF64, position independent, built from `abi`), and maps
  it into every process at `process_start`: text read-execute, one read-only data page (ABI version, timer
  multiplier and shift, page size, cache block sizes, hart count). Its base is passed to the first thread in `a2`.
* Its exported functions (`sys_<name>`, C calling convention) are the whole contract. The syscall instruction, the
  numbers in `a7` and the register convention behind them are private to the kernel and the library and may change
  in any build.
* **Enforced**: an `ecall` from user mode whose address is not inside the calling process's system-library text is
  an illegal-instruction exception (section 3.6). A soak configuration shuffles the syscall numbers at build time to
  prove nothing else depends on them.
* The library is additive: a function is never removed or changed; a call the kernel no longer provides stays as a
  stub returning NOT_SUPPORTED. `sys_abi_version()` returns a number that only grows.
* `sys_clock_get` runs in user mode: it reads the `time` counter and scales it with the data page. It makes no
  kernel entry.
* Programs find the functions by the library's dynamic symbol table. `rt` and the C library do this once at startup;
  a dynamic loader, when one exists, does it the ordinary way. Statically linked programs remain valid: only the
  system library is ever loaded dynamically by the kernel.
* The definition of the contract is a conformance program (`abi-conformance`) that exercises every function, every
  error in the reference and every limit, built only against the library. A kernel is conformant when it passes.

The server protocols (`proto`) are not part of the kernel's contract. They are private between the C library, `rt`
and the servers for as long as programs link those libraries dynamically; that is the follow-on work after v1.

### 3.2 Handles (Decided, OD129)

* A handle is a 64-bit value. Bits 0 to 23 are the table slot plus 1; bits 24 to 63 are the slot's generation. 0 is
  never valid. `BOOTSTRAP_HANDLE` stays 1.
* A process may hold up to 2^24 - 1 handles, bounded in practice by its job's object quota. The table grows on
  demand; it is not sized for the worst case.
* A slot's generation is 40 bits and a slot that exhausts it is retired (H2 unchanged). At a million reuses of one
  slot per second that is 34 years.
* Handle arrays in channel messages and syscall buffers are 8 bytes per handle, little endian. Rights stay 32 bits.

### 3.3 Identifiers and counters never wrap (OD130)

* Every identifier the kernel hands out that is never reused is 64 bits: the object id a program may compare
  (**koid**: a counter from 1, assigned at creation, independent of the registry slot), the thread id, the process
  id (the koid of the process object).
* **CNT1** (invariant): no kernel counter wraps. A counter narrower than 64 bits either retires what it counts (a
  handle slot, a registry slot) or refuses with NO_MEMORY at its limit; none uses wrapping arithmetic. Test builds
  accept a `ff=` boot argument that starts named counters a few steps below their limit, so the refusal path is
  tested in milliseconds.
* ASIDs are not derived from a process id (section 5.4).

### 3.4 Time

* All times are nanoseconds on the monotonic clock since boot; deadlines are absolute; `u64::MAX` means never
  (SCHED-SMP-SPEC 4.11, restated). The word "tick" names nothing in the contract.
* Timer slack is per thread, as SCHED-SMP-SPEC 4.11 defines it.
* CPU time is readable for a thread, a process and a job (`thread_info`, `process_info` and `job_info` selectors),
  in nanoseconds.

### 3.5 Memory calls

All sizes and offsets are bytes and multiples of the page size unless said otherwise.

| Call | Meaning |
|---|---|
| `vmo_create(bytes, job, flags)` | As today, by size in bytes, with no size cap below the user half of the address space. `flags`: RESIZABLE |
| `vmo_set_size(vmo, bytes)` | WRITE, and the VMO was created RESIZABLE. Shrinking frees the pages beyond the new size and removes them from every mapping; a later touch of such a mapping is a fault. Refused for DMA and device VMOs and for a VMO with children |
| `vmo_decommit(vmo, offset, length)` | WRITE. Frees the VMO's own committed pages in the range, removes them from every mapping, credits the job. The range reads as zeros afterwards. Refused for DMA and device VMOs |
| `vmo_create_child(vmo, offset, length, job, flags) -> handle` | READ on the source. `flags` is exactly one of SNAPSHOT or PRIVATE (section 4.3) |
| `process_map(process, vmo, vaddr, vmo_offset, length, flags) -> address` | Adds the flag ANYWHERE: the kernel picks a random free address (`vaddr` must be 0). Returns the address. A region has no size cap. The region remembers the most permissions the VMO handle allowed (`max_perms`) |
| `process_unmap(process, vaddr, length)` | Unmaps every page of the range, splitting regions; holes in the range are not an error |
| `process_protect(process, vaddr, length, flags)` | The range must be fully mapped. New permissions must be within each region's `max_perms` and never both writable and executable (M2 stays absolute). Splits regions. This is how a JIT turns a page from writable to executable (OD133) |
| `process_map_info(process, vaddr, buffer) -> next` | INSPECT. Describes the first region at or after `vaddr`: base, length, permissions, `max_perms`, VMO koid, VMO offset, flags |
| `process_clone_region(source, target, vaddr, mode)` | MANAGE on both. Maps the source's region at `vaddr` into the target at the same address: `mode` SHARE maps the same VMO, SNAPSHOT maps a SNAPSHOT child. The primitive a `fork` shim loops over; no VMO handle is exposed |
| `pager_create() -> pager, channel` and `pager_create_vmo`, `pager_supply`, `pager_fail` | Section 4.4 |

### 3.6 Threads, exceptions and waits

| Call | Meaning |
|---|---|
| `thread_spawn` | The only way to make a thread (`thread_create` is removed). New flag SUSPENDED: the thread exists but does not run until `thread_resume` |
| `thread_suspend(thread)`, `thread_resume(thread)` | MANAGE. A suspend count. A suspended thread stops at its next return to user mode; a thread blocked in a call counts as stopped where it is. The thread object raises the signal SUSPENDED when it has stopped |
| `thread_read_state(thread, kind, buffer, length)`, `thread_write_state(...)` | MANAGE. `kind`: GENERAL (on RISC-V x1 to x31 and pc), FP, VECTOR; the layouts are per architecture (`abi::arch`). Only for a thread that is stopped (suspended, never started, or in an exception); BAD_STATE otherwise. Writing is refused while the thread is inside a blocking call; the pc must be a user address |
| `process_exception_channel(process) -> channel`, `job_exception_channel(job) -> channel` | MANAGE. At most one each. When a thread takes a fault or an illegal instruction the kernel stops it and writes a message to the process's channel: kind, tid, pc, address, and two handles (the thread, and an **exception** object) |
| `exception_resume(exception, how)` | `how`: RETRY (the thread continues from its state, which the handler may have changed), NEXT (offer it to the job's channel, then to each ancestor job's; with none left the process ends as today), KILL. Closing the exception handle is NEXT |
| `port_wait_many(port, buffer, capacity, deadline) -> count` | Up to 64 packets in one call; `port_wait` is the library's wrapper for one |

A process with no exception channel anywhere above it ends as today, with exit code `-1000 - kind` (section 2.6). A
process may serve its own channel from a dedicated thread; that, with suspend and state access, is everything a C
library needs for asynchronous signals and fault handlers, and everything a debugger needs. The kernel has no notion
of signals.

### 3.7 Process start

A program image is a static executable, position independent (`ET_DYN` with relative relocations only, applied by its
own startup code) or fixed (`ET_EXEC`, accepted but placed without randomisation). The first thread starts with `a0`
and `a1` as today and `a2` holding the system library's base. `exec` is composed in user space as spawn-and-replace
(OD134); the kernel has no call that resets a process.

### 3.8 Debug calls

`debug_write` and `debug_stat` need a handle to a **debug resource** that only the kernel-started process holds and
may pass on. A release kernel has no test-only code paths: no self-tests, no fault-injection features, no hook that
steps over a kernel fault.

---

## 4. Memory

### 4.1 Frames

* A buddy allocator over the RAM the device tree describes, orders 0 (4 KiB) to 18 (1 GiB). Its per-frame
  metadata (reference count, order, list links) is an array sized from RAM and taken from boot memory before the
  allocator exists, never from the kernel heap.
* Per-hart caches of free order-0 frames, as SCHED-SMP-SPEC 3.10 specifies; an offline hart holds none.
* Contiguous allocation (DMA) is an ordinary higher-order allocation.
* The frame database's reference-count interface and its invariants (M1, M3) are unchanged.

### 4.2 The kernel's own mappings and allocator

* The direct map uses the largest pages that fit (1 GiB, then 2 MiB, then 4 KiB at the edges). The kernel image
  keeps 4 KiB pages and its section permissions.
* The kernel allocator is a size-class slab allocator over frames (classes 16 bytes to 2 KiB, one frame per slab;
  larger requests are whole frame runs from the buddy allocator, addressed through the direct map), with a per-hart
  magazine per class so the common allocation takes no shared lock. Empty slabs return to the frame allocator. It
  has no fixed window and no boot region beyond what early boot needs before frames exist.
  `linked_list_allocator` is no longer used.
* Allocation failure on a path a process can drive returns NO_MEMORY and never panics (T-SPEC decision 5, kept).

### 4.3 Memory objects

* A VMO's pages are found through a per-VMO page index. Each **family** (a VMO and everything created from it by
  `vmo_create_child`) has one lock; unrelated families do not contend. This replaces the single `VMO` lock class of
  SCHED-SMP-SPEC 3.3 with a class of one instance per family, same position in the order, never two held.
* A VMO knows its mappings (address space, range), so decommit, shrink and copy-on-write can remove or
  write-protect its pages wherever they are mapped, followed by a shootdown (TLB2).
* **SNAPSHOT child** (for `fork`): after the call the source and the child each see the source's contents as they
  were, and each one's later writes are private to it. The child's job must be the source's job, so pages never
  change payer. Implementation: the source's committed pages move to a hidden, immutable node; source and child
  become its leaves; a write copies the page into the writing leaf (or moves it, when no other leaf can see it);
  when a leaf dies and its parent has one leaf left, the two are merged.
* **PRIVATE child** (for a private file mapping): the child sees the parent's pages, including later changes to
  pages the child has not written; the child's writes copy into the child and are charged to the child's job; the
  parent never sees them. Allowed across jobs and on pager-backed parents. The parent's node lives until its last
  child is gone.
* A chain of children is at most 64 deep; deeper is BAD_STATE.
* A copy-on-write page is mapped read-only (a software PTE bit marks it); a write fault on it is resolved by the
  fault path, never seen by the program.
* **COW1** (invariant): a write through one member of a family is never visible through another member that was
  entitled to the old contents. **COW2**: every page of a family is charged to exactly one job, and the charge
  moves only together with the page, within one job.

### 4.4 Pager-backed memory objects (Decided, OD133)

* `pager_create()` returns a pager handle and one end of a channel on which the kernel writes page requests.
  `pager_create_vmo(pager, key, bytes)` makes a VMO whose pages are absent until supplied.
* A fault, a `vmo_read`, a `vmo_commit` or a kernel user-copy that needs an absent page queues a request
  `{key, offset, length}` (one per page range, not one per waiting thread) and **blocks the thread, holding no lock**,
  through the one park protocol. The wait ends when the range is supplied, failed, the pager dies, the thread's
  process is killed or the thread is interrupted.
* `pager_supply(pager, vmo, offset, length, source, source_offset)` moves committed pages out of an anonymous
  source VMO into the pager's VMO (no copy; the charge moves with them to the pager VMO's job) and wakes the
  waiters. `pager_fail(pager, vmo, offset, length, status)` fails the waiters: a fault becomes an exception of kind
  PAGER, a kernel copy returns the status.
* If the pager object is destroyed every absent page of its VMOs fails.
* Requests are kernel messages charged to the pager's job. A full request channel does not lose a request: the
  faulting thread waits for room.
* Dirty-page tracking and writeback are **not part of v1**. Their place is reserved (a request kind and two call
  names) so adding them changes nothing that exists.
* **PG1** (invariant): a thread waiting for a pager holds no kernel lock and can always be killed.

### 4.5 Address spaces and the fault path

* Regions split and merge (unmap and protect of sub-ranges). A region carries a generation counter.
* A fault: under the address-space lock, find the region and take a reference to its VMO, remember the region's
  generation, release the lock; ask the family for the page (which may copy, zero, or wait for a pager); take the
  address-space lock again, and if the generation still matches, map the page. No lock is held while waiting, and
  the address-space lock is never held across the family lock's slow path. This replaces "a fault holds `AS`
  throughout" in SCHED-SMP-SPEC 3.3 and 3.10.
* After resolving a fault the kernel flushes that one page's translation, not the whole TLB.
* **Fault-around**: when a fault is resolved, up to 15 neighbouring pages of the same region that are already
  committed in the VMO (and need no copy) are mapped in the same pass.
* `process_map` with ANYWHERE chooses uniformly among free gaps of the user half using the kernel entropy pool
  (section 7.1).

### 4.6 The reachability sweep

The cycle sweep of the object registry runs in bounded slices (SCHED-SMP-SPEC 3.12): 256 objects per locked section,
with a sweep epoch that makes a handle transfer during a sweep mark its object. No single section is proportional to
the number of live objects.

### 4.7 Who pays (Decided, OD135)

* Every byte of kernel memory a job causes is charged to it: kernel stacks, page-table pages (exactly, not
  estimated), object bodies, handle-table growth, FP and vector state, queued messages, pager requests, and the
  slabs backing them by size class.
* The job ledger is not consulted on every page fault: an address space holds a small prepaid reservation of pages
  from its job (64), refilled and returned in batches, so the ledger lock is taken once per batch. J1 holds with
  reservations counted as usage.
* When a job is at its limit the calls it makes fail with NO_MEMORY; other jobs are unaffected. When RAM itself is
  exhausted the allocation fails the same way; there is no kernel out-of-memory killer in v1.
* DMA frames follow the policy of S6-SPEC (the supervisor keeps the handle); the kernel does not enforce device
  quiescence until an IOMMU exists (OD136).

---

## 5. Harts, time and scheduling

SCHED-SMP-SPEC remains the design; this section lists what v1 changes or adds.

### 5.1 No tick (OD131)

* There is no periodic interrupt on any hart, busy or idle. Each hart has one timer queue (SCHED-SMP-SPEC 4.11) and
  programs `stimecmp` to its earliest hard expiry, or to never.
* A time slice is a duration: when a hart has a second runnable thread at the running thread's level, the slice end
  is an entry in the queue; otherwise there is none.
* The scheduler's clock is the `time` counter scaled by the device tree's frequency.
* Tasks 13 and 28 of SCHED-SMP-SPEC are one design and are built together.

### 5.2 Sixty-four harts

* No path is proportional to the number of harts while holding a lock, and no periodic path visits every hart.
* Placement uses published per-hart hints and three global masks (`online`, `idle`, `overloaded`: a hart with a
  queued thread it is not running). A wake picks the thread's last hart if it would run there, else an idle hart
  from the mask, else the hart with the lowest published running priority. A hart pulls only when its own queue
  empties or when `overloaded` is non-zero, and then only from the harts in that mask. GP1 is unchanged.
* The scaling checks of SCHED-SMP-SPEC 6.1 are run at 16 and 32 harts as well as 4.

### 5.3 Harts go offline and come back (OD132)

* A hart is Offline, Starting, Online or Draining. `hart_set_online(resource, index, online)` (the root resource)
  changes it; `hart_info(resource, index)` reads the state. The last online hart cannot go offline.
* Going offline: the hart leaves the `online` mask (no wake, push or interrupt is routed to it from then on); the
  records of every thread homed there, blocked ones and their timer entries included, move to other harts; device
  interrupts targeted at it are retargeted; its frame and allocator caches are returned; it flushes its TLB, drains
  its dead list and stops through SBI HSM. A thread pinned to the hart makes the call fail with BAD_STATE.
* Coming online is the secondary-hart start path. A hart that returns starts with an empty TLB, so address-space
  `ran_on` masks have its bit cleared when it goes offline.
* Every per-hart loop and mask in the kernel is over online harts.
* **HT1** (invariant): no thread is homed on, no interrupt is routed to and no shootdown waits for a hart that is not
  Online. **HT2**: a thread that could run is never stranded by a hart going offline (ID1 across the transition).

### 5.4 Address-space identifiers

Unique ASIDs while they last, with generations when they run out: an allocator hands out ASIDs from the width the
hart implements (probed); when the space is exhausted the generation advances, every hart flushes at its next
address-space switch, and ASIDs are handed out afresh. TLB1 is restated per generation. There is no mode that
flushes on every switch.

### 5.5 Idle states and suspend

* An idle hart whose next deadline is further away than a threshold (1 ms) suspends through SBI HSM (retentive)
  instead of `wfi`; it resumes on any interrupt as `wfi` does.
* `system_suspend(resource)`: takes every other hart offline, quiesces the interrupt controller, calls SBI system
  suspend, and on resume restores trap, timer, interrupt-controller and address-space state and brings the harts
  back. NOT_SUPPORTED when the firmware has no system-suspend extension. Telling drivers to quiesce their devices
  first is the caller's job.

### 5.6 Placement policy

The choice of hart for a wake is behind one trait in `kcore` with two implementations: **spread** (the default,
section 5.2) and **pack** (prefer the lowest-indexed online hart that is not overloaded, so load consolidates and
other harts stay idle). `system_set_placement(resource, policy)` selects it at run time. A capacity-aware policy for
heterogeneous harts would be a third implementation.

---

## 6. Locking after v1

The order of SCHED-SMP-SPEC 3.3 stands, with these changes: `VMO` is one instance per family (section 4.3); the
address-space lock is not held across a family's slow path (section 4.5); the job ledger is reached through
reservations (section 4.7). The object domain stays one lock, with the trigger of SCHED-SMP-SPEC 3.13 evaluated at
16 harts.

When the legacy lock is gone, the accessors that hand out `&'static mut` to shared state (`kmem::get`,
`user::state`, `thread::kernel`) are gone with it: shared state is reachable only through a lock guard. That is a
condition of the last locking task, not a later clean-up.

---

## 7. Hardening

### 7.1 Kernel entropy

A ChaCha20 generator (`rngcore`) keyed at boot from the device tree's seeds, mixed with the `seed` CSR on harts
that have Zkr and with the `time` counter. It serves address choices inside the kernel only. Without any seed the
kernel boots, does not randomise, and says so in the system library's data page.

### 7.2 Address randomisation for programs (Decided, OD139)

Position-independent images are placed at a random base; the first stack's top, the stack arena's starting hint and
every ANYWHERE mapping are random (section 4.5); the system library's base is random per process. Fixed addresses
remain available to a program that asks for them. Test builds accept `aslr=off`.

### 7.3 Address randomisation for the kernel

The kernel image is position independent and relocates itself at boot to a base chosen at random in 2 MiB steps
within its top-level slots; the direct map's base is chosen at random in 1 GiB steps among the free slots. The
entropy is small (about 9 and 7 bits) and is stated, not hidden.

### 7.4 No panic from user input

Kernel code reachable from a syscall or a user fault contains no `unwrap`, `expect`, unchecked index or unchecked
arithmetic whose failure a program can cause; the release kernel is built with overflow checks. A syscall fuzzer and
an allocation-failure sweep (section 8) are the standing checks.

### 7.5 Reserved, with nothing behind it in v1

* Shadow stacks and landing pads: two `process_map` flag bits, a `thread_read_state` kind and a per-process
  feature word in the start arguments are reserved.
* Pointer masking: user pointers with non-zero upper bits are refused, as today; a per-process flag is reserved to
  turn masking on.
* Speculation: no mitigation. The exposure (every address space maps the direct map) is recorded.

---

## 8. How the kernel is tested

The tiers of `docs/reference/TESTING.md` stand: the gate is tiers 0 and 1. **The soak tier and tier 3 below run only when
the owner asks for them** (OD142): no schedule, no label, nobody else starts them. For the
kernel (`kernel/`, `kcore`, `klock`, `abi`) the regime is:

**Tier 0, host.** The syscall and thread layer builds on the host behind a `Machine` trait and is tested there
against the real code: every argument error, right, quota and accounting rule, under Miri, with coverage measured.
Panic-finding lints (`unwrap_used`, `expect_used`, `indexing_slicing`, `arithmetic_side_effects`,
`undocumented_unsafe_blocks`) are errors in the kernel crates. A grep gate keeps atomics inside the audited layer
(C5). The docs check enforces that every error listed in the syscall reference names a test.

**Tier 1, the gate.** A **kernel-only boot**: the kernel, `init` and the kernel-facing tests of the suite, with no
servers, at one, two and four harts, in the test build and the release build. Counter fast-forward tests (CNT1).
Instruction-count checks: at one hart under icount, the instruction count of the main syscall paths is compared
with a recorded value within 5%.

**Tier 2, soak** (only when the owner asks): as today.

**Tier 3, long runs** (hours not minutes; only when the owner asks; never required to merge; its make targets and
workflow are named `overnight`, since that is when it is meant to be started):

| Check | What it does |
|---|---|
| Schedule perturbation | A kernel feature inserts seeded random delays at lock acquire, release and inter-hart interrupt send; the kernel-only boot runs across at least 200 seeds at 2, 4 and 8 harts |
| Syscall fuzzing | A structure-aware, seeded generator of syscall sequences: on the host against the syscall layer, and in the guest with every audit function run between batches |
| Allocation failure | Fail the Nth kernel allocation, for every N a kernel-only boot reaches; every result is NO_MEMORY or success, never a panic or a leak |
| Mutation testing | Automated mutation of `kcore` and `klock`; every surviving mutant is listed |
| Checked release | The release kernel with debug assertions on, through the whole suite at 4 harts |
| Wide SMP | The kernel-only boot and the scaling benchmarks at 16 and 32 harts |
| Shuffled syscall numbers | The whole suite with the numbers permuted |
| Repeats | Every SMP soak target 20 times; pass rates recorded per target |

**Rules.**

* An intermittent failure of a kernel test is a defect until its cause is known. It gets a work item at once, a
  failing run is captured with QEMU record and replay, and it is not waved through by re-running.
* A change that needs evidence from tier 2 or tier 3 is listed as a run owed to the owner; it is not held back, and
  nobody but the owner starts the run.
* The kernel stack: every boot reports each thread's stack high-water mark and fails above half the stack;
  recursion in kernel code is bounded by a stated depth.
* Every `unsafe` block in the kernel binary is covered by an audit recorded in `docs/records/reviews/`, renewed
  when the block changes.

---

## 9. What "frozen" means

The kernel is declared v1 and left alone when all of these hold:

1. `abi-conformance` passes, and `docs/reference/SYSCALLS.md` describes the system library, not syscall numbers.
2. The legacy lock is gone and the `&'static mut` accessors with it.
3. Every item of section 8 runs, and the soak tier and tier 3 have each been green on three consecutive runs that the
   owner started.
4. An independent review, fresh context, has attacked the whole kernel against this document, `INVARIANTS.md` and
   `SYSCALLS.md`, and every finding is fixed or is a work item.
5. No open work item of risk H names the kernel.

After that a kernel change needs a reason recorded as a decision, and may only add to the system library.

## Amendment 2026-11-20 (PL5a): the device windows fail closed

Section 2.3 lists, as the source of "device memory a physical VMO may name", "every `reg` range of a device node that is not RAM and not a
device the kernel drives". The rule is narrower: the windows come from the device tree, but a node contributes a window only if its
`compatible` is on a list of the devices the system drives (`virtio,mmio` and `google,goldfish-rtc` today), its `status` is not disabled and
every bus above it has an empty `ranges` property; RAM, everything reserved, the console and the ranges of every interrupt controller, timer,
test finisher and power or reset node are cut from every window. A device not on the list is unmappable until someone adds it
(`kcore::devwin::ALLOWED`). The interrupt sources an interrupt object may name follow the same list (PL5c): only the `interrupts` of the
admitted devices whose interrupt parent is the supervisor-domain APLIC (`kcore::aiatree`); an unknown source is refused. Reason: a denylist fails open for any device nobody thought of, and on QEMU `virt` it would have made fw-cfg
(whose DMA interface writes guest RAM), the writable flash banks and the PCI ECAM window mappable by the holder of the resource handle.

## Amendment 2026-11-23 (HD2): the loader relocates

Section 3.7 said a static-PIE's startup code relocates itself. The loader does it instead. A static-PIE's `R_RISCV_RELATIVE` relocations may name any 8-byte word inside the file bytes of any of its segments (not only the writable ones); the loader (the kernel's own, and `rt::spawn`, which share `kcore::elf`) writes `base + addend` into its copy of those bytes before it maps them, so the mappings keep their permissions (read-only data is never writable) and a program carries no relocation code. The dynamic section may hold `DT_TEXTREL` and `DT_DEBUG` beside the `DT_RELA` family. Reason: the prebuilt `core` library is not position independent (absolute words in read-only data), and a self-relocating startup would have to run before anything that reads those words. Placement is as in 3.7: the image's span is placed at a random base in the mapping arena, the first thread's stack at a random place in the stack arena (a guard page below and above), the heap (a runtime matter) at a random page of the 4 GiB window below the mapping arena, and `thread_spawn`'s stack search starts at a random page of the arena's lower half. `aslr=off` (test builds) makes every random placement the first fit.

## Amendment 2026-11-23 (HD3): what 7.3 became

The image is a static-PIE that `_start` relocates in place (the relocations are applied to the image where it stands in memory, with paging off, adding the slide). The slide is a multiple of 2 MiB below the 1 GiB slot of the image (the early table's `EARLY_L1`), so its entropy is 511 minus the image's size in 2 MiB pages choices (about 9 bits for today's image). The direct map is moved up by 0 to 64 whole gigabytes (65 positions: about 6 bits), not "among the free slots": the early table maps the 64 GiB of physical space the kernel supports before the device tree's memory is read, so its 64 slots must all fit between slot 256 and the kernel-stack window at slot 384; the self-test window moved to slot 448 to make the room. The choice is made in assembly by a scanner of the tree's own (`/chosen/kaslr-seed`, else `/chosen/rng-seed`), and `kcore::kaslr` is the model the boot self-test checks it against. The values are `kmem::direct_base()` and `arch::slide()`; `debug_stat` 129 and 130 report them (test builds and release alike: they are counters, not addresses). A fatal trap prints `sepc` minus the slide in a test build and only the cause in a release build.

## Amendment 2026-11-23 (AB7): how the system library is built and mapped

Section 3.1's library is built as follows. `libsys.so` is generated from `abi::syscall::TABLE` (one `sys_<name>` per call, the name the constant's in lower
case) and linked by the kernel's build script, which runs `rustc` for the user target with a linker script of its own: one read-and-execute segment holds the headers,
`.dynsym`, `.hash`, `.dynstr`, the code and `.dynamic`, and one read-only segment of one page with no file bytes is the data page. The object has no relocation of any
kind (the build checks the section types and the dynamic tags), and `sys_raw` takes the call number in `a6` for a number the table does not name (the boot-time
suite's bad-number tests). The kernel makes two shared VMOs of it (code and data page, charged to the root job) the first time a process starts, and maps both
into every process at `process_start` (and at load, for a kernel-started process) at a random place of the mapping arena, the page tables charged to the
process's job like a `process_map`'s; the process record keeps the base and the text range. Every thread of the process starts with the base in `a2`. The data
page holds nine words (`libsys::page`): the ABI version, the clock's multiplier and shift, the page size, the two cache-block sizes, the harts online, flags and the
counter's value at the clock's zero. `sys_clock_get` is code in the library that reads `time` and the page (the kernel sets `scounteren.TM`), so `clock_get`
no longer enters the kernel (`debug_stat` 131 counts the calls the kernel still answers). `rt` reads the library's `.dynsym` once in `_start`; every call goes
through the table that gives, so a program has no `ecall` of its own (`scripts/check_ecall.py`; `crash` and `suite` plant theirs on purpose). 

## Amendment 2026-11-23 (AB8): entry enforcement and private numbers

The trap handler admits a user `ecall` only when its `sepc` lies in the library's text range of the process the hart runs (INVARIANTS ABI1); any other is an
illegal-instruction exception at that pc. The check is two compares against per-hart words written where the hart's current process is, and it also guards the
calls handled with no big kernel lock. Programs no longer contain an `ecall` at all except `crash`'s deliberate one (`check_ecall.py`). The call numbers are
produced by `abi::syscall::number`, which is the identity unless `ABI_SHUFFLE_SEED` is set when the workspace is built, and then a seed-chosen bijection on
`0..LIMIT`: `libsys`, the kernel's dispatch and `rt` all take their numbers from it, and a program that wrote a literal number fails the suite.

## Amendment 2026-11-25 (IOMMU): the IOMMU is required; DMA and device interrupts follow IOMMU-SPEC

Decided by OD148 and the owner's answers of 2026-11-25 (Q-IOMMU-ABI, Q-IOMMU-IRQ, Q-IOMMU-MODEL, Q-IOMMU-MSI). The contract is `IOMMU-SPEC.md`;
this amendment says what it supersedes here. Section numbers and line numbers are those of this file as it stood on 2026-11-25.

1. **Section 1, the non-goals (line 32).** "Non-goals of v1: heterogeneous harts, NUMA, physical hotplug, Sv48, large pages for user mappings, an
   IOMMU, ..." The words "an IOMMU" are withdrawn: a kernel-managed IOMMU is part of v1 (OD148). The Targets table's Processor row ("Also required
   beyond the profile: AIA (APLIC and IMSIC, message-signalled mode) and Sstc") gains a third requirement, **enforced** in the same way: a platform
   RISC-V IOMMU with the capabilities of IOMMU-SPEC 2.3, among them `MSI_MRIF`. The kernel refuses to boot without it (IOMMU-SPEC 2.5).
2. **Section 2 and 2.3 (discovery).** The table "what comes from the device tree" gains three rows: the IOMMU's registers and interrupt sources
   (the `riscv,iommu` node); the device ids behind it (the PCI host's `iommu-map`); the number of interrupt identities in a hart's file (the
   supervisor IMSIC's `riscv,num-ids`). The row "Interrupt controller: APLIC base, number of sources, each hart's IMSIC file" stands.
3. **Section 2.4.** "AIA in message-signalled mode is the only interrupt model. Inter-hart interrupts are sent by writing the target hart's IMSIC
   file directly (one reserved interrupt identity), not through SBI." This stands, and is completed: every interrupt identity is allocated by the
   kernel, per hart, and has one route (IOMMU-SPEC 8.1); identity 1 on every hart is the inter-hart interrupt; no identity is derived from a source
   number. Device interrupts are MSI-X through the IOMMU's MSI translation in MRIF mode (IOMMU-SPEC 8); PCI INTx is never admitted.
4. **Section 2.5, the row "DMA pages, whole system | RAM / 16" (line 108).** The backstop stands as a backstop (Q-IOMMU-ABI 4). Behind the job
   quotas there are now two more per-job limits, I/O-mapped pages and interrupt vectors (IOMMU-SPEC 5.3), and a DMA VMO has no per-object page
   limit and no promise of physical contiguity (IOMMU-SPEC 4.7). The two per-job limits are hierarchical (the smallest set on a job and its
   ancestors applies) and have no default.
5. **Section 4.7 (lines 350 and 351).** "DMA frames follow the policy of S6-SPEC (the supervisor keeps the handle); the kernel does not enforce
   device quiescence until an IOMMU exists (OD136)." Replaced by: DMA frames follow IOMMU-SPEC. A device mapping holds its VMO; a frame is freed
   only after the device's translation to it was invalidated and fenced (IOMMU-SPEC 5 and 6); who pays is IOMMU-SPEC 5.3.
6. **The amendment of 2026-11-20 (PL5a), lines 528, 529 and 534.** "its `compatible` is on a list of the devices the system drives (`virtio,mmio` and
   `google,goldfish-rtc` today)" and "on QEMU `virt` it would have made fw-cfg (whose DMA interface writes guest RAM), the writable flash banks and
   the PCI ECAM window mappable by the holder of the resource handle." The rule (an allowlist that fails closed) stands; the list changes and the
   ECAM part is reversed: the PCI host's ECAM window and the memory windows of its `ranges` **are** device windows, because every PCI function is
   behind the IOMMU and is denied by default; `virtio,mmio` leaves the list, because those slots are not behind it; fw-cfg and the flash banks stay
   unmappable; the IOMMU's own register page is cut from every window. A DMA-capable device is reachable from user mode only if the tree puts it
   behind the IOMMU (IOMMU-SPEC 2.6). The interrupt sources an interrupt object may name follow the same list, and never include a source of a
   PCI host's `interrupt-map`.
7. **Section 9 (the freeze).** "After that a kernel change needs a reason recorded as a decision, and may only add to the system
   library." The system library takes these changes as one amendment, whenever the work lands, before or after the freeze (Q-IOMMU-ABI 2).
   **Added:** `sys_iodomain_create`, `sys_iodomain_map`, `sys_iodomain_unmap`, `sys_iodomain_destroy`, `sys_iodomain_grant_vector`,
   `sys_iodomain_fault_read`, `sys_interrupt_deliver_here`, `sys_job_set_io_limits`, `sys_vmo_create_dma_in` (a DMA VMO charged to a named
   job); the object kind *device domain*; a second kind of interrupt object (a vector of a domain); the rights IO_MAP, IO_UNMAP, IO_GRANT and
   IO_DESTROY; the signal DEVICE_FAULT; two `job_info` selectors. **Changed in meaning, not in signature:** the right DMA means "may be mapped
   into a device domain"; `sys_interrupt_create` chooses the identity itself and can fail for want of one. **No longer provided by the
   kernel**, and kept in the library as stubs that return NOT_SUPPORTED, as section 3.1 requires ("The library is additive: a function is never
   removed or changed; a call the kernel no longer provides stays as a stub returning NOT_SUPPORTED"): `sys_vmo_phys_addr` and the two-argument
   `sys_vmo_create_dma`. Nothing is removed from the library and no function changes its signature. Every signature, right and error is in
   IOMMU-SPEC 4, 5.3, 7.4 and 8.
8. **Section 6 (locking).** The order gains the class `IOMMU` (the amendment of the same date to `SCHED-SMP-SPEC.md`; IOMMU-SPEC 11).
9. **Section 4.1 (Frames).** "Contiguous allocation (DMA) is an ordinary higher-order allocation." Superseded for DMA: a DMA VMO's frames are
   not promised contiguous and are taken as ordinary single frames (IOMMU-SPEC 4.7); a device sees a contiguous range of I/O addresses whatever
   the frames are. Higher-order allocation stands for what the kernel itself needs contiguous (among them a device domain's 16 KiB root table).

## Amendment 2026-11-27 (Q-KONLY-SERVERS): the kernel-only boot may start the device servers its tests need

Amendment authorized by the owner, 2026-11-27 (answers Q-KONLY-SERVERS; OD176).

Section 8, tier 1: "a **kernel-only boot**: the kernel, `init` and the kernel-facing tests of the suite, with no servers". The
boot starts **no system servers** (no file system, no network stack, no session). A kernel-facing test **may start the device
servers it needs** (`devmgr` and the driver under test) and must tear them down itself before it ends. Such tests exercise kernel
paths (device domains, vector grants, the teardown order) that a real driver reaches only through its supervisor, and the
end-of-session leak oracles still find nothing live.

## Amendment 2026-11-29: a job limit is QUOTA, an exhausted machine is NO_MEMORY (OD188, Q-REVIEWLEFT 5) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-11-29, answering Q-REVIEWLEFT: "5a reopen and add a quota vs system limit error"); an agent may not amend a spec without it. The owner reopened this section of the frozen kernel's contract for this change.**

Section 4.7 (Who pays), the third bullet. A call refused because the caller's job, or a job above it, is at one of its limits (pages, kernel bytes, objects, threads, processes, IPC bytes, handles) fails with a new status, **QUOTA**; other jobs are unaffected. A call refused because the machine has no memory to give (RAM itself, or a system-wide backstop derived from it) fails with **NO_MEMORY**. There is still no kernel out-of-memory killer. A caller that sees QUOTA can free its own memory or ask for a larger limit; one that sees NO_MEMORY can only back off and retry. Every syscall's error list in `docs/reference/SYSCALLS.md` names which of the two each refusal is.

## Amendment 2026-11-29: commit accounting; no lazy touch fails for want of a frame (OD187, OD192) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-11-29: "4 b" and "i will accept all your recommendations on T294 questions"); an agent may not amend a spec without it.**

Section 4.7 (Who pays). Memory is **commit-accounted**. A job's page limit is a cap on the memory the job has committed. The machine's commit limit is its RAM frames less the kernel's own reserve; there is no swap. Memory is charged when it is committed, not when it is first touched, and the call that commits it fails with QUOTA (a job limit) or NO_MEMORY (the commit limit), changing nothing:

* An ordinary VMO is charged its whole size at `vmo_create`, and again for what it gains when it grows.
* A VMO made with the new flag **RESERVE** is charged nothing; its pages are committed by `vmo_commit` before they are used. Touching an uncommitted page of a RESERVE VMO is a fault that ends the process: a program bug, not an exhausted machine.
* A writable copy-on-write child (`vmo_create_child`, `process_clone_region`) is charged its whole size when it is made, since each of its pages may need a private copy.
* A pager-backed VMO is charged page by page as `pager_supply` delivers; a supply the VMO's job cannot pay fails, and the pager reports it with `pager_fail`. The kernel reclaims no pages.
* The page tables a committed mapping needs, the kernel stacks, object bodies, handle tables, FP and vector state, queued data and pager requests are charged when the call that needs them is made, as before.
* Every frame in use is charged to some job: the root services, the programs `init`'s launcher starts, and every kernel object.

A fault on committed memory always finds its frame, so no process ends because the machine ran out; the only touch that ends a process is one outside committed memory. In user space, the C library's anonymous `mmap` and `malloc` commit at once, and memfsd's file data is charged to memfsd's own job, each client held to a per-account file-bytes quota.

## Amendment 2026-11-30: the memory-finish answers (Q-MEMFINISH 1, 2, 3, 5, 7; OD213) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-11-30, answering Q-MEMFINISH: "I am good with all your recommendations, with the tweak to Q9"); an agent may not amend a spec without it.** Where the memory design is silent, the rule is OD209: follow Windows NT.

1. **Section 3.5, the `vmo_decommit` row** (Q1). "credits the job" becomes: credits the job for a **RESERVE** VMO; an ordinary VMO keeps its charge until it is destroyed (OD199 (2), OD211), as NT's `MEM_DECOMMIT` returns the commit of reserved private memory while a committed section keeps its commit until it is deleted.
2. **Section 4.7, the second bullet, and section 6** (Q2). The prepaid reservation of pages is withdrawn. Memory is charged when it is committed (the amendment of 2026-11-29), so the fault path never charges and the job ledger is not reached from a fault at all; there is no reservation to refill or return. Section 6's "the job ledger is reached through reservations (section 4.7)" is withdrawn with it.
3. **The amendment of 2026-11-29, its last bullet** (Q3). "Every frame in use is charged to some job" becomes: every frame in use is charged to some job, **or, for the kernel heap's own room, to the kernel's charge against the commit limit**. The kernel heap's growth (its grown pages, its slab pool, the free room in its slabs) is charged against the machine's commit limit as the kernel's own charge, an account of the ledger that is not a job, as NT charges its non-paged pool; a commit and a heap growth compete for the same limit, so neither can take a frame the other was promised. Objects in the heap stay charged to their jobs at their size class (4.7, first bullet). The fixed reserve below the commit limit serves only the paths that must not fail. A growth the commit limit refuses makes the call that needed it fail with NO_MEMORY.
4. **Section 3.5, the `process_map` row** (Q5). A second flag, **REPLACE**: the range may already be mapped; whatever is mapped there is unmapped and the new mapping made in one call, all or nothing (on any refusal the old mappings are untouched), with the shootdown done before any frame of the old mappings can be freed (TLB2). This is what the C library's `MAP_FIXED` uses (as NT's `MEM_REPLACE_PLACEHOLDER` replaces a range atomically).
5. **Section 4.3, the family lock, and section 6** (Q7). Each family keeps one lock, and never two family locks are held; the store's own state, which belongs to no family (the slot table and its free list, the dying list, the zero frame, the copy log, the pager-need slot, the DMA total), is guarded by a new lock class **`VMOSTORE`**: a leaf taken inside a family lock or alone, after `VMO` and before `JOBS`, held only for those structures. A family is reached through its VMO object, so a fault takes no store lock. `pager_supply`, which moves frames between two families, is done in two phases: the frames leave the source under the source family's lock, are held in transit (counted by the ledger audit), and enter the pager's VMO under its own family's lock. Section 6 reads: `VMO` is one instance per family, followed by the leaf `VMOSTORE` (SCHED-SMP-SPEC amendment of the same date).

Q6 (COMMIT is opt-in through RESERVE: the handle `vmo_create` returns carries COMMIT only for a RESERVE VMO) and Q9 (a child made from a handle without WRITE is not charged its own size, but a SNAPSHOT's hidden node is still charged for the frames it holds) needed no change to this text: they are recorded in OD213 and in `docs/reference/SYSCALLS.md`, which changes with the code.

## Amendment 2026-11-30: the allocator-leaf answers (Q-ALFTLB 1, 2; OD224) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-11-30, answering Q-ALFTLB: "Accept both"); an agent may not amend a spec without it.**

1. **Section 6, the first paragraph** (Q1). The changes to SCHED-SMP-SPEC 3.3's order gain one: a new leaf class **`PALLOC`** after `HEAP` guards the frame allocator's free lists and the refill and drain of the per-hart frame caches, and `FRAME` guards only the frame database's records (SCHED-SMP-SPEC amendment of the same date). The allocator takes no other lock and allocates nothing, so any code may take a frame under any lock, the heap included (OD154). Section 4.1's per-frame metadata may be more than one array carved from boot memory.
2. **The amendment of 2026-11-30 (Q-MEMFINISH), item 2** (Q2). "so the fault path never charges and the job ledger is not reached from a fault at all" becomes: so **a fault never charges**. A fault reaches the job ledger only to **credit** what a copy-on-write takeover or merge gives back (the charge moves with the frame, OD199 (3)), taking `JOBS` briefly on that path; a fault on an ordinary page takes no `JOBS`.

## Amendment 2026-12-01: posix memory and reclaim (Q-PXM 2–6, Q-RCL 1–4; OD235, OD236) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-01, answering Q-PXM and Q-RCL one question at a time: "Yes, (a)" and the like, and "that's all fine for now" to Q-RCL Q3, after the owner's statement that "we should be able to use swap, although it should not be required"); an agent may not amend a spec without it.** Where the design is silent the rule is OD209: follow Windows NT. The freeze (section 9) comes after both epics (OD235 (1)).

**Posix memory (Q-PXM).**

1. **Section 3.5, the `vmo_create_child` row** (Q2). "`flags` is exactly one of SNAPSHOT or PRIVATE" becomes: exactly one of SNAPSHOT or PRIVATE, and with PRIVATE optionally **WRITABLE**: a child writable whatever the source handle's WRITE, charged its whole size to its job when it is made (the amendment of 2026-11-29), its writes private to it (COW1). Without the flag, the amendment of 2026-11-30 (Q9) holds: a child from a handle without WRITE is not writable and not charged its own size. This is NT's `FILE_MAP_COPY`.
2. **Section 3.5, a new row `process_clone_handles(source, target)`** (Q5). MANAGE on both processes, both in the same job, the target's handle table empty: every handle of the source that has DUPLICATE is copied into the **same slot** of the target, with the same rights and generation; the others leave the slot empty. The `process_clone_region` row's "The primitive a `fork` shim loops over" gains "with `process_clone_handles`". A handle value therefore means the same object in the child as in the parent, as NT's inherited handles do.
3. **Section 4.4, the bullet "Dirty-page tracking and writeback are **not part of v1**…"** (Q4) is replaced by: a page of a pager's VMO is clean when it is supplied. A store through a mapping (the fault the hardware's Svade rule raises for a leaf with D clear) or a `vmo_write` makes it dirty. `pager_query_dirty` reports the dirty ranges; a writeback is begun by a call that write-protects the range and marks it clean in transit (the downgrade is shot down before the call returns, TLB2), and `pager_writeback_done` ends it; a page stored to meanwhile is dirty again. A request kind tells the pager that a VMO has dirty pages. The pager writes them back on its own interval, on `msync` and on `fsync`. The section 3.5 row for `pager_create` names the two calls.
4. **Section 4.3 and 3.5's `vmo_create` row, section 4.5 and section 1** (Q6). A new `vmo_create` flag **LARGE**: the VMO's size is a multiple of 2 MiB; it is committed at once in physically contiguous 2 MiB blocks and refused NO_MEMORY when none are free; a mapping of it at a 2 MiB-aligned address and offset uses 2 MiB leaves, and a fault in it maps the whole leaf. It is never reclaimed or swapped, a protect or unmap must cover whole 2 MiB blocks, children of it are refused with NOT_SUPPORTED, and a job makes them only within a new limit. A LARGE VMO is charged whole at `vmo_create` (the amendment of 2026-11-29). "Large pages for user mappings" leaves section 1's non-goals; transparent large pages remain one.
5. **A stranger may map a pager's VMO and a read-only child** (OD234): invariants V1 and V4 do not bind those two cases, because a pager's VMO is charged by `pager_supply` and a read-only child never takes a frame of its own.

**Reclaim and swap (Q-RCL).** The system can use swap and never requires it.

6. **The amendment of 2026-11-29, the pager bullet** (Q1). "The kernel reclaims no pages." becomes: under pressure the kernel may drop a clean page of a pager's VMO, oldest first, crediting the VMO's job; the next touch asks the pager again. A dirty page is never dropped. A page stays charged from its supply until it is dropped. Section 4.4 gains the same sentence.
7. **The amendment of 2026-11-29, the commit-limit sentence** (Q2). "The machine's commit limit is its RAM frames less the kernel's own reserve; there is no swap" becomes: the machine's commit limit is its RAM frames less the kernel's own reserve, **plus the slots of the swap areas attached**. With none attached it is as before. A swap area is registered by a user-mode **swap pager** through a new swap resource (a child of the root resource); the kernel writes anonymous pages out to it and reads them back on a fault, as a pager's VMO is filled, holding no lock while it waits (PG1). Where a page lives does not change what it is charged: a page out on swap stays charged to its job, and a fault on committed memory always finds its page. Compression in the kernel is not part of this contract.
8. **Section 4.1, 4.3** (Q2). The frame record has a **pin count**: a pinned frame is never reclaimed or written out (a frame under write-out is pinned). In section 4.3, an anonymous page of a family may be out on swap; its place is the slot in the family's page index, and a page goes out only after every mapping of it is removed. COW2 is unchanged: a hidden node's page may be on swap, and a takeover or copy reads it back first.
9. **Swap device, pinning and failure** (Q3). A swap area is a whole device, a partition with a swap signature, or a file whose disk extents were resolved when it was attached; once attached, paging never goes through a file server. It is not removed while the system runs. A job flag **NONPAGED**, set by a holder of the swap resource, makes every page of the job's processes unswappable; the swap pager, the block driver and the device manager run in such jobs. The write-out path takes nothing beyond the class-N reserve and holds a bounded number of pages in flight. If the swap pager dies, a page that is out on swap fails to fault in with a PAGER exception (as a pager's death does, 4.4), the commit limit falls by the area's slots (a commit that no longer fits is refused from then on; nothing already committed is taken away). Swapped pages are not encrypted (NT's page file is not either); encrypting them under a per-boot key is the recorded hardening step.
10. **Section 3.5 and 3.6, section 4.7's third bullet** (Q4). A kernel object made by `memory_pressure_create(resource)` (the root resource's line) carries the level signals NORMAL, LOW and CRITICAL, computed from the free commit and the free frames with hysteresis, its thresholds derived from RAM (2.5), as NT's memory resource notification. "There is still no kernel out-of-memory killer" stands: the kernel only reports the level. The policy is a user service, `memd`: on LOW it asks pagers to trim their caches; on CRITICAL it ends only a job its manifest marks `oom: kill`. By default nothing is killed.

## Amendment 2026-12-01: starting a process whose handles were cloned (Q-PXM-START; OD238) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-01, answering Q-PXM-START with "Let's go with Option 2" and then "You have my approval to amend the kernel-v1-spec"); an agent may not amend a spec without it.**

1. **Section 3.5, the `process_start` row.** The `features` word (HD5) gains a bit, **NO_BOOTSTRAP** (the bit's number is the implementation's and is named in `docs/reference/SYSCALLS.md`). With it set, the `bootstrap` handle argument must be 0, no bootstrap channel is made, and no handle is inserted into the new process's table: a process whose handles were cloned by `process_clone_handles` (the amendment of 2026-12-01, item 2) is started with it, and its handle 1, if it has one, is the clone's. Without the bit, `process_start` is as before, and a process whose handle table has ever held a handle is refused BAD_STATE, because handle 1 must be the bootstrap channel of a process that has one. The bit is accepted for a process with an empty table too (it then has no handles at all). Every other `features` bit is refused as before.
2. **The amendment of 2026-12-01, item 2, last sentence.** "A handle value therefore means the same object in the child as in the parent" holds for a child started with NO_BOOTSTRAP: that is the only way a clone is started. A fork child is a process that inherited its handles and has no bootstrap channel of its own.

## Amendment 2026-12-01: a RESIZE right for VMOs (Q-PXM-RESIZE; OD241) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-01, answering Q-PXM-RESIZE with "Let's follow the engineer's recs" and then "I approve the spec amendment"); an agent may not amend a spec without it.**

1. **Section 3.1 (rights) and section 3.5, the `vmo_set_size` and `vmo_decommit` rows.** A new handle right **RESIZE** (its bit is the implementation's, named in `docs/reference/SYSCALLS.md`; the all-rights value includes it). `vmo_set_size` needs RESIZE, and the VMO was created RESIZABLE; `vmo_decommit` needs RESIZE; WRITE alone no longer suffices for either. The handle `vmo_create` returns carries RESIZE (for a RESIZABLE VMO, and for `vmo_decommit` of a RESERVE VMO). Rights stay monotonic: a duplicate, a transferred handle or a child's handle has RESIZE only if the handle it came from had it and the call allows it.
2. **A file server's VMO handle.** The handle a server gives a client for a file's VMO (S4-SPEC 7 `GetVmo`) has READ and MAP always, WRITE only for a writable connection, and **never COMMIT or RESIZE**, so a client cannot change the size or the committed pages of the server's file behind its back; the server resizes on `SetSize` with its own handle.
3. **Not settled by this amendment:** the rule for a VMO that has children (the row says `vmo_set_size` is refused for it). Work item T326 settles it by the rule of OD239 and, if it changes this text, brings the amendment to the owner.

## Amendment 2026-12-01: a VMO with children may grow (T326; OD243) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-01: "yes, amendment approved"); an agent may not amend a spec without it.**

1. **Section 3.5, the `vmo_set_size` row.** "Refused for DMA and device VMOs and for a VMO with children" becomes: refused for DMA and device VMOs; and for a VMO with children **a growth is allowed and a shrink is refused** (BAD_STATE, nothing changed), because a child's window is fixed when the child is made, so growth adds nothing to what a child sees, while keeping the pages a shrink would free for a child is a larger change than this kernel makes. The amendment of 2026-12-01 (RESIZE right), item 3, is thereby settled.

## Amendment 2026-12-02: a pager's VMO may be RESIZABLE (Q-PXM-PAGERSIZE; OD248) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-02, answering Q-PXM-PAGERSIZE with "For 2, the engineer's recommendation is fine" and then "I approve the spec changes"); an agent may not amend a spec without it.**

1. **Section 4.4, `pager_create_vmo`.** The call takes a **flags** argument, `pager_create_vmo(pager, key, bytes, flags)`; flag **RESIZABLE** makes the VMO resizable, as `vmo_create`'s RESIZABLE does (the handle carries the RESIZE right). Flags other than RESIZABLE are refused (INVALID_ARGS). Without the flag the VMO cannot change size, as before.
2. **Section 3.5, the `vmo_set_size` row.** A resizable pager VMO may be resized by a holder of RESIZE. A shrink drops the pages past the new end, supplied or not, and unmaps them from every mapping; this is the pager's own act (the exemption of V4 for a pager's decommit extends to it). A pager request outstanding for a dropped page is cancelled. A growth adds absent pages.

## Amendment 2026-12-02: a pager's dirty tracking is by write protection (Q-PXM-DIRTYBIT; OD249) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-02, answering Q-PXM-DIRTYBIT with "I am fine with the engineer's rec"); an agent may not amend a spec without it.**

The amendment of 2026-12-02 ("a pager's VMO may be RESIZABLE") and section 4.4's reserved dirty-tracking extension say a page becomes dirty through the fault the hardware's Svade rule raises for a leaf with D clear. That parenthesis is replaced by: **the store page fault on a leaf with W clear.** A clean page of a pager's VMO is mapped read-only; the first store faults, and the kernel marks the page dirty and maps it writable; a `vmo_write` and the kernel's own copies mark it dirty too. A writeback begin write-protects the mappings again. The hardware D bit is not read. The observable states (clean at supply, dirty after a store or `vmo_write`, in transit during writeback) are unchanged.

## Amendment 2026-12-03: the additive rule binds from the freeze; the API design principles; the two stubs are gone (abi-coherence AC1; OD255) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-03, approving the abi-coherence epic's spec amendments with "All approved", and, for the additive rule and the stubs, "we can reuse numbers or just overhaul the ABI however we wish; this is an experimental OS with zero users, no compelling reason to preserve the ABI at this time"); an agent may not amend a spec without it.**

1. **Section 3.1 (the library is additive).** "A function is never removed or changed; a call the kernel no longer provides stays as a stub that returns
   NOT_SUPPORTED" applies **only from the FZ1 freeze**. Until then a call changes in place with an ABI-version bump (one bump per change), a removed call
   leaves no stub and no retired entry, and call numbers may be reused and the table renumbered.
2. **The two stubs are gone.** The 2026-11-25 amendment's item that keeps `vmo_create_dma` and `vmo_phys_addr` "in the library as stubs that return
   NOT_SUPPORTED" is superseded: neither has a library function, and their numbers (45 and 46) are free. No call returns a physical address (INVARIANTS D2).
3. **Section 3, the contract's end state: the API design principles.** The contract is held to ten rules (`docs/reference/SYSCALLS.md`, "Design principles",
   states each with the invariant or check that enforces it):
   - **P1** The contract is the system library: programs call `sys_*` functions and never enter the kernel otherwise; call numbers are private.
   - **P2** Authority only through handles, never by identity: no call consults who the caller is, a path or ambient state to grant access; `process_self`
     names only the caller itself; the root job, the root resource and the debug resource arrive as handles in the startup message of the processes the
     kernel starts.
   - **P3** Rights only shrink, and are generic (bits 0 to 15, one meaning for every kind) or per-kind (bits 16 to 30, checked only after the kind).
   - **P4** One call shape: `<object>_<verb>(handle, ...)`, the first argument the object acted on and the proof of authority (for a creating call, the object
     it is made from or in); the handle checks in the order BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED; a call does everything it says or changes nothing; the
     calls on no object (`futex_*`, `thread_yield`, `process_exit`, `clock_get`, `abi_version`) are the named exceptions.
   - **P5** Every creating call names the job it charges (0: the caller's own), and a job may forbid whole kinds of object to itself and below.
   - **P6** Records that may grow are versioned `(ptr, size)` records: shorter is zero-extended, an unknown non-zero tail is NOT_SUPPORTED.
   - **P7** One introspection call, `object_get_info`, with topics per kind and one rights rule: INSPECT, except the basic topic.
   - **P8** Bounded work per call: every call finishes in bounded work between preemption points or is restartable at defined points; RETRY is the one
     restart status and SHOULD_WAIT means only "would block".
   - **P9** One readiness mechanism: an object's signal word, waited on with `object_wait` or a port; the only other blocking calls are the futex calls and
     `channel_call`.
   - **P10** Versioned by major and minor, a minor additive: a program runs only on the same major and a kernel minor at least the one it was built against.

## Amendment 2026-12-03: the ABI version is a major and a minor; the data page holds both (abi-coherence AC1b; OD256) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-03: "Let's add it to AC1" for the major/minor pair and the ELF note, covered by the approval of section 3.1's amendment, and "Yes, approve both" for the two page-description amendments below); an agent may not make or change an amendment to this document without such approval.**

1. **Section 3.1, "`sys_abi_version()` returns a number that only grows."** is replaced by the major/minor rule: the ABI version is a pair. A program runs only if its
   major **equals** the kernel's and the kernel's minor is **at least** the minor the program was built against. A minor bump is strictly additive (new calls, new
   `object_get_info` topics, new trailing fields of `(ptr, size)` records, new flag bits); anything that changes or removes something is a major bump. A program carries the
   pair it was built against in an ELF note (`.note.sysabi`, owner `SYSABI`, type 1, a descriptor of two little-endian `u32`, the major and the minor), and the kernel's loader,
   the userspace launcher (`rt::spawn`) and the runtime's start-up refuse a program whose pair does not fit, and a program with no note. `sys_abi_version()` returns the major in
   `a1` and the minor in `a2`. The system library carries no note: it is not a program.
2. **Section 3.1, line "one read-only data page (ABI version, ...)":** the page holds the ABI **major and minor**.
3. **The amendment of 2026-11-23 (AB7), "the page holds nine words (`libsys::page`): the ABI version, ...":** the page holds **ten** words: it gains a word, the ABI minor, beside
   the ABI major (the word that was "the ABI version"), appended after the others (the layout belongs to the major).

## Amendment of 2026-12-03 (abi-coherence AC2, OD257): process MANAGE is split into per-kind process rights

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-03, answering the abi-coherence epic's questions: the rights layout of bits 0 to 15 generic and 16 to 30 per kind, and the split of process MANAGE, T5, OD159).** Rights are two ranges (bits 0 to 15 generic, 16 to 30 per kind: SYSCALLS.md "Rights"), and **`MANAGE` is no longer a process right.** A process handle's rights are START, MAP_INTO, THREADS, KILL, SUSPEND, EXCEPTION and CLONE_FROM (bits 16 to 22), with the generic DUPLICATE, TRANSFER, INSPECT and WAIT. The handle `process_self` returns has DUPLICATE, INSPECT, WAIT, MAP_INTO, THREADS, EXCEPTION and CLONE_FROM (not TRANSFER, KILL, SUSPEND or START).

1. **Section 3.5, `process_clone_region`:** "MANAGE on both" becomes **CLONE_FROM on the source and MAP_INTO on the target**.
2. **Section 3.5, `process_map`, `process_unmap`, `process_protect`:** MAP_INTO on the process (they took MANAGE). `process_start`: START. `thread_spawn`: THREADS. `process_kill`: KILL. `process_suspend` and `process_resume`: SUSPEND (they took KILL).
3. **Section 3.6, `process_exception_channel`:** "MANAGE" becomes **EXCEPTION on the process**. `job_exception_channel` is unchanged (MANAGE on the job).
4. **The amendment of 2026-12-01, the `process_clone_handles` row:** "MANAGE on both processes" becomes **CLONE_FROM on the source and START on the target** (the handles are installed into a process still being built).
5. The rights are checked after the kind (WRONG_TYPE before ACCESS_DENIED), and `handle_duplicate` and `handle_replace` refuse a per-kind bit that is not of the object's kind (ACCESS_DENIED).

## Amendment of 2026-12-03 (abi-coherence AC3, OD258): `sys_job_set_io_limits` and `sys_job_set_region_limit` are fields of the job limits record

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-03, approving the abi-coherence epic's spec amendments with "All approved").** The list of the amendment of 2026-11-25 that names `sys_job_set_io_limits` (line ~600) no longer includes it: **there is no such call.** The job's limits on I/O-mapped pages and on interrupt vectors, and its limit on the regions of one address space (`job_set_region_limit`, also gone), are **fields of the limits record** that `sys_job_create` and `sys_job_set_limits` take as a versioned `(ptr, size)` record (SYSCALLS.md, "Versioned records"). A call's record is versioned from this date: a shorter record is zero-extended, a longer one with a zero tail is accepted, and a size below the first version or above 4096 is INVALID_ARGS, a non-zero byte past the known record NOT_SUPPORTED.

## Amendment 2026-12-03: every creating call names the job it charges (abi-coherence AC4, OD259) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-03, approving the abi-coherence epic's spec amendments with "All approved"); an agent may not amend a spec without it.**

1. **Section 3.5, the `pager_create() -> pager, channel` row,** becomes **`pager_create(job) -> pager, channel`**: the pager and its request channel are charged to the named job (0: the caller's own), as every creating call.
2. **Section 4.4 (line ~303, "`pager_create()` returns ...")** reads "`pager_create(job)` returns ..." likewise, and `pager_create_vmo` gains the `job` argument, which is charged for the VMO.
3. Every other call that creates an object takes the same `job` argument (SYSCALLS.md, "ABI"), and a job may deny whole kinds of object to itself and the jobs below it (SYSCALLS.md, "Creation policies").

## Amendment 2026-12-03: one introspection call, `object_get_info` (abi-coherence AC5; OD260) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-03, approving the abi-coherence epic's spec amendments with "All approved", AC5's among them); an agent may not amend a spec without it.**

1. **Section 3.4 (Time), "CPU time is readable for a thread, a process and a job (`thread_info`, `process_info` and `job_info` selectors), in
   nanoseconds"** reads: CPU time is readable for a thread, a process and a job through `object_get_info(handle, topic, buffer, size)`, the
   topics THREAD, PROCESS and JOB (each record's `cpu_ns`; handle 0 names the calling thread for THREAD), in nanoseconds. `thread_info`,
   `process_info` and `job_info` are gone (no stub; their numbers are free), with `object_info`, `vmo_get_size` and `thread_get_sched`, whose
   readings are the topics HANDLE_BASIC, VMO and THREAD (SYSCALLS.md, `object_get_info`).
2. **The amendment of 2026-11-25 (line ~602), "two `job_info` selectors"**, reads: two fields each of the JOB topic of `object_get_info` (the
   I/O-mapped pages and the interrupt vectors, usage and effective limit).

## Amendment 2026-12-03: the status RETRY and the rule KW1, bounded work between preemption points (abi-coherence AC6 and AC7; OD261) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-03, approving the abi-coherence epic's spec amendments with "All approved": "KERNEL-V1-SPEC: the status RETRY and the rule KW1, recorded as the contract"); an agent may not amend a spec without it.**

1. **A new status, RETRY (-16): "nothing changed; call again now"**, recorded as the amendment of 2026-11-29 recorded QUOTA. A call that meets a conflict another bounded call will end (a decommit or a shrink of the VMO under way, a replacement under way on the range, a VMO that is the source of a supply in motion, a bounded number of restarts used up by the caller's own threads, a page of a pager's VMO that the kernel has waited for before the call returns) changes nothing and answers RETRY. **SHOULD_WAIT means only "would block"** (an empty channel or socket, a full queue, a futex word that differs, an empty fault ring). Every syscall's error list in `docs/reference/SYSCALLS.md` names which of the two each refusal is.
2. **The rule KW1** (INVARIANTS): every syscall does a bounded amount of work between two preemption points (an interrupts window inside the call, or the return to user mode), bounded by a kernel constant, not by an argument. Work proportional to an argument (a length, a count, a subtree, a table) is either capped by a documented limit that keeps it under the constant, or done in slices with a preemption point between slices. A slice that a concurrent call can invalidate either restarts inside the kernel a bounded number of times or returns RETRY with nothing changed. A blocking call blocks only at its documented points. `docs/reference/SYSCALLS.md` gives every call its work class (constant, capped, sliced or blocking) and the checks that hold it; the wall-clock bound remains SCHED-SMP-SPEC's B1 (the longest interrupts-off section).

## Amendment 2026-12-03: the object-finish epic: timers, user packets on ports, WRITABLE, display names, the mapping record, the instruction cache (OD265, OD266) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-03, answering Q-OBJ with D1 (a), D2 (a), D3 (a) and "Approve all six"); an agent may not amend a spec without it.**

1. **Section 3.6 gains timers.** A timer is a kernel object: `timer_create`, `timer_set`, `timer_cancel` and a call that takes the expiry count. A deadline is absolute nanoseconds on the monotonic clock, or on the CPU clock of a thread or of a process. A timer may be periodic and counts its expirations exactly (saturating; CNT1). Its signal SIGNALED is a level: it is up from the first expiry until the count is taken or the timer is set or cancelled. Expiry allocates nothing and does bounded work per interrupt. The wall clock is not a kernel clock: a program that wants a wall-clock deadline arms a monotonic timer and re-arms it when `clockd`'s clock steps.
2. **Ports.** `port_queue` posts a fixed-size user packet (a key and 32 bytes). User packets and ready bindings are reported in one first-come order. A packet is charged to the port's job when it is queued, as a channel message is charged to the peer's job, so the right to queue is the right to spend that job's queued-data quota.
3. **WRITABLE.** A channel's WRITABLE signal is up exactly while the peer exists and the peer's queue has room for a message of `MAX_MSG_BYTES` with its handles and a free message slot. It does not depend on the peer's job quota (QUOTA stays an error, distinct from SHOULD_WAIT). It replaces "room for some message"; another writer may take the room first.
4. **Display names.** A process, thread, VMO, job, channel, port and timer has a name of at most 32 bytes (`object_set_name`, the NAME topic of `object_get_info`). **Names are for usability only and are not to be relied on as a kernel or OS mechanism for any other purpose** (INVARIANTS NM1): not to identify, look up, authorise, order, deduplicate or route an object.
5. **Mappings.** A region records its VMO object. `process_map_info` is a versioned record carrying the VMO's koid, a flags word and the committed pages. An ANYWHERE mapping keeps a gap from the main stack on both sides (a number of pages that SYSCALLS states; Linux's `stack_guard_gap` is 1 MiB).
6. **The instruction cache.** INVARIANTS M2 (W^X) holds per mapping, not per frame. Code written through one mapping and executed through another becomes visible to execution only after `process_sync_icache`, the caller's duty, as with Linux's `riscv_flush_icache`; a page that becomes executable through `process_protect` is synchronised by the kernel as before.
7. The ABI major is bumped (WRITABLE changes meaning); until the freeze every ABI-changing PR bumps the version once (OD255).

## Amendment 2026-12-04: harts are a set sized at boot; the object domain is split (OD275, OD276, OD279) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-04, answering D1 (b) and D9 of the IPC and synchronisation review, OD275); an agent may not amend a spec without it.**

1. **Section 5.2 ("Sixty-four harts").** The kernel takes its hart count from the device tree and sizes every per-hart structure and every hart set from it, at most **4096** harts; a device tree with more is refused at boot with a message (never truncated). No hart set is a 64-bit mask and no per-hart table is a static array of 64. The other bullets of 5.2 stand.
2. **Section 6 ("Locking after v1").** "The object domain stays one lock, with the trigger of SCHED-SMP-SPEC 3.13 evaluated at 16 harts" is withdrawn. The object domain is split as SCHED-SMP-SPEC's amendment of 2026-12-04 (b) says: a lock per handle table, a lock per object, a leaf lock per port's ready list, a residual global lock for what has no owner, and handle lookups that take no lock (epoch-based reclamation). The rest of section 6 stands, including the condition that the accessors handing out `&'static mut` to shared state are gone when the legacy lock is.


## Amendment 2026-12-04: thread ids stop at 2^62; the thread backstop is RAM / 64 KiB (OD289, as-scale-2) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-04, choosing the 64-bit PI lock word ("64 bit word ... Sold.") and the kernel-stack window sized at boot, for the as-scale-2 epic); an agent may not amend a spec without it.**

1. **Section 3.3.** The thread id is a 64-bit counter that refuses at 2^62 - 1 (`thread_spawn` answers NO_MEMORY; CNT1, with an `ff=` fast-forward of
   the thread-id counter), so that every thread id fits the PI lock word (SCHED-SMP-SPEC's amendment of the same date). Thread ids are still never
   reused. Other 64-bit identifiers are unchanged.
2. **Section 2.5, the backstops table.** The row "User threads: RAM / 64 KiB, at most the kernel-stack window" becomes "User threads: RAM / 64 KiB". The
   kernel-stack window is sized at boot to hold that many slots and placed with the kernel's layout (the base and size are boot-time values, not ABI
   constants); KASLR places it like any other region.


## Amendment 2026-12-05: collecting unreachable objects at scale: the in-flight graph, in the background (OD297, Q-SWEEP) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-05, answering Q-SWEEP with the layered
design and "you have my approval on the spec amendment"); an agent may not amend a spec without it.** The background, the survey of other
kernels and the pitfalls are in `docs/records/notes/2026-12-05-object-collection-design.md`.

Section 4.6 ("The reachability sweep") is replaced by this:

1. **Reference counting.** An object is freed when its last counted reference goes. Every kernel structure that holds an object (a handle
   table entry, a queued message, a mapping, a binding, a timer, the kernel's own holds) is a counted reference, or is shown, in INVARIANTS,
   unable to be part of a cycle.
2. **Direct cycles are refused at send time**, as today: a message written by `channel_write` or `channel_call` never carries either endpoint
   of the channel it is written to (NOT_SUPPORTED). No other transfer is refused for cycles; the collector handles the rest.
3. **The collector looks only at the in-flight graph.** An object can be unreachable while still referenced only if every reference to it is
   held by a queued message. The collector considers only such objects (and the messages that hold them), so a pass costs in proportion to
   what is in flight, not to the number of live objects or processes. *(Built in `obj-split`, against its per-object locks; until then the
   pass keeps today's roots, every handle table and the kernel's.)*
4. **Collection runs in the background.** A kernel thread runs the passes, started when the objects in flight pass a threshold or when a
   creation is short of room. No system call and no process exit runs a pass. A creating call short of room advances a running pass by at
   most one bounded slice and is then made again by the kernel after a preemption point, so it answers QUOTA or NO_MEMORY only when a finished
   pass found nothing to free. The collector thread has a priority that a busy system cannot starve.
5. **A pass is sliced and never restarts.** Each slice is bounded (KW1). While a pass runs, every reference made or moved marks its object as
   alive (the barrier of SW1), and an object made during a pass is born marked; garbage made during a pass is freed by a later pass. A pass
   finishes in a number of slices bounded by its graph at the start plus what is added during it.

The figure of 256 objects per locked section and the sweep epoch of the old 4.6 remain implementation choices of the collector (OD entries),
not contract.

## Amendment 2026-12-05 (second): a refusal for want of room is honest, not omniscient (OD297, OD301, SFU7) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-05, after the kernel-scans epic: "I think we can
update the kernel spec ... the calls may find nothing to free, but due to GC/settling there may in fact be memory that will become freeable
momentarily; that is, the methods are honest, but unaware of background work", the wording left to the manager); an agent may not amend a spec without
it.** It clarifies item 4 of the amendment of 2026-12-05 above ("Collection runs in the background"); nothing else in that amendment changes.

1. **What the refusal says.** QUOTA or NO_MEMORY from a call that is short of room (an object count or a job's object quota that is full, the pages
   of a job or of the machine, a channel's queue meter) says: *at the moment of the refusal, the kernel found nothing it could free for this call.*
   It does not say that nothing is about to be freed. Collection, the payment of what a teardown or a pass's freeing left owed, and the release of
   memory that was in flight are work of the background (the collector thread, item 4, and the teardown payments), which a call does not wait for and
   cannot see; memory may become available a moment after a refusal. The refusal is **honest** about what the call could do, and **unaware** of the
   background work.
2. **Two kinds of call, one promise.** A creating call that is short of room because the *objects* are out (the object cap or the job's object quota)
   advances a running pass by at most one bounded slice, is made again by the kernel after a preemption point, and answers only when a pass that began
   after its shortage has finished and freed nothing (item 4, unchanged). The other calls that can be refused for want of room, `vmo_create`,
   `process_create`, `thread_spawn`, `job_create` and a `channel_write` against the queue meter, **answer at once** and wait for nothing: no lock is
   held across a wait, and no call waits for the collector. Both kinds are honest in the sense of item 1.
3. **A refusal helps its retry.** Every refusal for want of room asks the collector for a pass and lifts its priority (the trigger of item 4)
   before the call answers, so that a caller that retries meets the memory the pass freed. A caller therefore **may retry** after QUOTA or NO_MEMORY
   from these calls; it must not treat the status as permanent until a retry made after a collection has also been refused. SYSCALLS.md says so in
   each call's error list.
4. **The memory-pressure signal** (the levels `memd` reads) is also a trigger of the collector (the same request and the same lift), so that a
   shortage of pages reaches the collector although no object count has moved.

## Amendment 2026-12-05 (third): a refusal asks only when a pass could free something; the pressure level ignores the heap's own transfers (OD306, OD308, T343) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-05, after the scans-followup epic: "I think we're OK
with (a) here" on the collector's asks, and, of the pressure input, "I'll accept the recommendation ... accept the spec change", the wording left to the
manager); an agent may not amend a spec without it.** It refines item 3 of the amendment of 2026-12-05 (second) and the memory-pressure sentence of item 10
of the reclaim and swap amendment; nothing else in either changes.

1. **A refusal asks only when a pass could free something.** Item 3 of the amendment of 2026-12-05 (second) says every refusal for want of room asks the
   collector for a pass and lifts its priority. It is read as: a refusal asks for a pass when some event that can make garbage (a reference dropped while
   its object lives on, a handle moved into a message) came after the latest pass began, because otherwise a pass would free nothing; and the lift of the
   collector's priority is withheld while the last pass freed nothing or ended unfinished, so that a program that refuses itself in a loop cannot hold the
   collector above the ordinary threads (its asks still run a pass at the collector's own priority). A refusal still waits for nothing and holds no lock
   across anything; the retry rule of item 3 is unchanged.
2. **The pressure level ignores the kernel heap's own transfers.** The level of a memory-pressure object (item 10 of the reclaim and swap amendment) is
   computed from the free commit and the free frames. The free commit that enters it is the free commit **as it would stand with the kernel heap's
   charged headroom at its target** (the heap's headroom is commit it holds without frames behind it, and moves between the heap and the free commit as
   the heap rebalances). A transfer between the heap's headroom and the free commit therefore never moves the level; only memory that enters or leaves use
   (a commit, a credit, a frame taken or given back, the heap's own consumption) does. The hysteresis and the thresholds (derived from RAM, section 2.5)
   are unchanged.

## Amendment 2026-12-06: who pays without a ledger lock; per-hart caches for large allocations; no residual global lock (OD312 to OD316) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-06); an agent may not amend a spec without it.**

1. **Section 4.7 (who pays).** What is charged and to whom is unchanged.
   - **How charges are made.** A job's usage is atomic counters charged along its ancestors. Each hart keeps a small pre-charged stock per job for the resources that are charged often (IPC bytes, objects, kernel bytes, pages), so most charges touch no shared data. The address space's page reservation of this section is such a stock.
   - **Refusals are exact.** A charge is refused only after every hart's stock for the job has been taken back and the charge is still over a limit.
   - **Reported usage is exact.** It is the counters minus the stocks held.
   - **The ledger lock.** "The ledger lock is taken once per batch" no longer applies: there is no ledger lock.
2. **Section 4.2 (the kernel allocator).** Requests larger than 2 KiB and up to 64 KiB (runs of orders 0 to 4) are served from a per-hart cache of runs per order. The buddy allocator is reached only to refill or drain a cache.
3. **Section 6 (locking after v1).** The split of the amendment of 2026-12-04 item 2 has no residual global lock: SCHED-SMP-SPEC's amendment of 2026-12-06 (e). No lock with one instance is taken on a hot path.

## Amendment 2026-12-15: the kernel's limits are memory quotas, not counts (OD406, OD407) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-15: "Take it for granted that the spec changes are approved", for the limits plan); an agent may not amend a spec without it.**

1. **Section 2.5 (line ~106), the table row "Processes | RAM / 1 MiB, at most 2^20"**: the process backstop is RAM / 1 MiB, at most 2^22 (Linux's `PID_MAX_LIMIT`). The table also has these rows:
   - **Jobs:** no ceiling of their own. A job is a kernel object, and the job table grows in chunks up to the live-objects backstop; the job tree is at most 16 deep (SCHED-SMP-SPEC 3.11).
   - **Swap areas:** 32 (Linux's `MAX_SWAPFILES`), each of at most 2^34 slots. An area's slot map is charged to the job that attaches it.
   - **Live VMO families and live objects:** the directories that find them are sized at boot from the live-objects backstop. No fixed directory caps them below it.
2. **Section 2.5 (line ~111), "Per-object limits that are part of the contract stay constants: 64 KiB and 64 handles per message, 128 messages and 256 KiB queued per channel end, 64 KiB per socket buffer."** The section now says the following.
   - **What may stay fixed.** A fixed figure remains only where it is hardware, a wire or ABI format, or a bound on the work one call does, and it is then Linux's figure where Linux has one. The kernel's are:
     - 64 KiB and 253 handles per message (Linux's `SCM_MAX_FD`);
     - 65,530 regions per address space (Linux's `vm.max_map_count`);
     - 32 swap areas;
     - a job tree 16 deep;
     - a program header table of at most 64 KiB (Linux's ELF loader).
   - **A channel end's queue** is a byte capacity that the end's reader sets (`channel_set_capacity`). The default is 212,992 bytes (Linux's `net.core.rmem_default`), and the capacity counts each message's bytes, its handles and its fixed overhead. Every message is charged to the receiving end's job as IPC bytes while it is queued, so a channel end has no message count of its own.
   - **A socket's buffer** is its capacity, charged when the socket is made (OD388).
   - **CPU-clock timers** have no system-wide count. Each timer pays for its place in the kernel's lists, as kernel bytes of its job, from its creation.
   - **Images, stacks and handle tables** have no fixed size. A program image, a thread's stack, the main stack's growth and a table of handles that `process_clone_handles` copies are bounded by the job's quota and the address space alone.
   - Per-process ceilings (handles, regions, threads, CPU-clock timers) are the job's quota, with no constant below it beyond the figures listed above.
3. **The amendment of 2026-11-29 (commit accounting), the bullet "Touching an uncommitted page of a RESERVE VMO is a fault that ends the process"**: this rule has one exception, the **grow-down stack**.
   - A RESERVE VMO mapped with the GROWSDOWN mapping flag is a stack that grows. A program's main stack is one: 8 MiB reserved (Linux's default `RLIMIT_STACK`), with its top 256 KiB committed at start.
   - A fault on an uncommitted page of a GROWSDOWN region commits the 16 pages around it, aligned down to 16 pages and within the region, above its guard page. That commit charges the VMO's job, as `vmo_commit` does.
   - When the commit is refused (QUOTA or NO_MEMORY), the process ends with the stack-overflow exception kind, as Linux sends SIGSEGV when a stack cannot grow.
   - This is the one touch that charges. Every other touch charges nothing, and every other uncommitted touch of a RESERVE VMO ends the process as before.
4. **Section 3.5, the `process_clone_handles` row (as amended 2026-12-01 and 2026-12-03).** The call copies a source table of any size:
   - The room and the whole charge are taken first, all or nothing.
   - The slots are then copied in slices of 256, with a preemption point between slices.
   - Each slot is copied as it was at some instant during the call. Slots the source makes after the call began are not copied.
   - A target whose copy is under way can neither be started nor given handles; both are BAD_STATE.
   - There is no TOO_BIG for a large table.

## Amendment 2026-12-16: a VMO's place in the kernel's tables is reused; its identity is a 64-bit number that never is (T360, OD415) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-16: "Let's do #2", then "You have permission to update the kernel spec"); an agent may not amend a spec without it.**

1. **Section 3.3, "Identifiers and counters never wrap (OD130)".** The section gains this bullet after the first one:
   - **A VMO has an identity, its *uid*:** a 64-bit number assigned when the VMO is made, from a counter that is never reused. It is kept by the kernel and is not part of the system-call contract. A VMO's **place** in the kernel's tables is not an identifier: the tag of its family and its slot in the family are reused, and their generations wrap. **Every holder of a VMO holds its place and its uid together**, and every resolution of a place checks the uid. A place whose VMO has gone, or whose slot now holds another VMO, resolves as a VMO that has gone. So a holder that outlives its VMO (a futex sleeper, a swap write in flight, a pager wait) can never act on another VMO. A VMO's links to its parent and children inside its family are kept under the family's lock and need no uid.
2. **CNT1** (the second bullet of section 3.3) reads: "no kernel counter wraps, except the generations of a VMO's place (above). A counter narrower than 64 bits either retires what it counts (a handle slot, a registry slot) or refuses with NO_MEMORY at its limit; none uses wrapping arithmetic. ..." The rest of the bullet is unchanged.
3. **What this removes.** A boot no longer has a lifetime of about 2^32 VMO families, and a family's slots no longer retire after 2^16 uses. The only limit on how many VMOs a boot makes over its life is the uid counter, 2^64. A family holds at most 2^24 - 1 VMOs at once. This is an encoding figure: that many VMO records would take more than 60 GiB of kernel heap, so the job's quota and the live-objects backstop always bind first (section 2.5 as amended 2026-12-15).

## Amendment 2026-12-16 (second): the asynchronous read of a memory object (D18 option 3, OD416) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-16, with the choice of D18's option 3: "This counts as approval for all relevant spec changes"); an agent may not amend a spec without it.**

It adds to sections 3.5, 3.6, 4.4 and 4.7 and replaces nothing but the two sentences named in item 9.

1. **Section 3.5 gains the read request.** A **read request** is a kernel object: one read of a byte range of a VMO, carried out by the kernel with no thread of the caller waiting for it.
   - `vmo_read_async(vmo, offset, length, job) -> status, request`. READ on `vmo`; `length` is 1 to `MAX_MSG_BYTES`, inside the VMO; `job` is a job handle with MANAGE, or 0 for the caller's own job (section 4.7 as amended 2026-12-03: every creating call names the job it charges). The call does not block on a pager: it copies what is present, asks for the first page that is not, and returns.
   - `vmo_read_result(request, buffer, capacity) -> status, outcome, actual`. Once the request is complete, copies its bytes to the caller's buffer and gives the read's `outcome` (OK, or the status of what ended it). It takes nothing: it may be called again, and the bytes stay until the handle is closed. Before completion it answers SHOULD_WAIT, as a read of an empty channel does.
   - **Closing the request's handle cancels the read** and frees everything it held. There is no other cancel call. The handle has WAIT and READ and **neither DUPLICATE nor TRANSFER**: a request has one handle for its whole life, so its close is its end.
2. **Section 3.6: completion is a signal.** A request raises READABLE when it is complete, with success or with a failure, and never lowers it. It is waited for like any object: bound to a port under a key (`port_bind`), or with `object_wait`. No new wait kind and no new packet kind exist; a server that multiplexes on a port binds its requests there.
3. **What a read request reads.** Any VMO, whatever backs it: committed, lazily committed (zeros), swapped out, supplied by a pager, a child of any of these. No request is refused or failed for its VMO's backing. Each byte delivered is a value that byte of the VMO held at some moment between the call and the completion; the range is not a snapshot of one moment (neither is `vmo_read`'s under a concurrent writer).
4. **The destination is the kernel's.** The bytes are copied into a buffer that belongs to the request, made when the request is made, and copied from there to user memory by `vmo_read_result`, on the caller's own thread. So a completion never touches a user address space, the caller's buffer need not exist until the result is taken, and nothing about the caller's memory can stall or fail a completion.
5. **Who does the work.** The kernel finishes the read itself: the caller is never asked to call again for a condition the kernel can finish. The read advances in **steps**, each a bounded amount of work (at most the request's pages, KW1) with no lock held between its sections: copy the pages that are present, in order; at the first page that is absent, register the request as a waiter of that page with the page's pager (the client's pager, or the swap area's), in the same hold that looked at the page. The first step runs in `vmo_read_async`. Each later step is run by the thread whose act made the page present or ended the wait: `pager_supply`, `pager_fail`, the swap answer, a shrink, the pager's destruction, the kernel's worker for a pager's death. A request waits for **one page at a time**.
6. **Section 4.4: the pager's waiters are an index.** A pager's waiters (threads and read requests alike) are kept by page, keyed by the VMO's uid and the page number: registering, cancelling, finding the waiters of a supplied or failed range, and finding the oldest request not yet written each cost at most the logarithm of the number of pages waited for, plus the waiters ended. No act of a pager, a waiter or a canceller looks at a waiter of another page. A page is requested once however many threads and requests wait for it.
7. **Nothing in the facility waits on time.** A page request that finds the pager's channel full is written when the pager takes a message from it (the reader's call writes it after its own section); a pager's death is found when the last handle of its channel's user end goes. A swapped-out page whose read cannot start for want of a frame is started by the event that frees one. A request has no deadline and no tick.
8. **What ends a request, and its outcome.** Every page copied: OK. `pager_fail`: the pager's status. The pager destroyed or dead: PEER_CLOSED. The VMO destroyed, or shrunk below the range: the statuses `vmo_read` gives (BAD_HANDLE, INVALID_ARGS). A page of a RESERVE VMO never committed: INVALID_ARGS. A request is never ended by RETRY, by a timeout or by an interruption, and `thread_interrupt` has no effect on it. A request holds no reference that keeps its VMO or its pager alive.
9. **Section 4.7, who pays.** The request's record and its buffer are charged to the job `job` names when the request is made, the record as kernel bytes and the buffer as queued data (bytes the kernel holds in transit for a reader, as a channel message's), and credited when the handle is closed. **There is no count of outstanding requests**, per pager, per VMO, per process or system-wide: the job's limits and the machine's memory are the only bounds (section 2.5 as amended 2026-12-15), and a request that cannot be paid for is refused at the call with QUOTA or NO_MEMORY and nothing made. A server reading on a client's behalf names the client's job, so a pager that never answers costs its own client the request's memory and costs nobody a thread. In 4.4, "queues a request ... and **blocks the thread**" and PG1 describe a thread's wait and stand; a read request is the same wait with no thread in it.
10. **Cancel against completion (invariant AR1).** A request ends exactly once: it is complete and stays readable until closed, or it is closed and nothing of it remains. A close that races a step never frees memory the step still uses, never leaves the request registered with a pager, never credits its charge twice, and no signal or packet for it is delivered after the close returns. The request's state is one word moved by compare-and-swap between *registered*, *in a step* and *complete*, with a *closed* mark; whoever moves it out of *in a step* with the mark set frees the request. Nobody waits for that word, so it is not a lock. The death of the caller's process closes its handles and so cancels its requests; the death of the client ends its pager, which completes the request with PEER_CLOSED if the server has not closed it first.
11. **Locks.** No lock class is added. A request's signal and outcome are under its own object's lock; a pager's index is under the pager object's lock; a page's state under its VMO family's lock, taken inside the pager's for the look-and-register of item 5 (the order in force: object, then VMO). No hold covers two objects, and no lock with one instance is taken by any step (section 6).
12. **Checked by** (section 8): a model of items 5, 8 and 10 against a reference, run under the schedule explorers (close against every step boundary, supply against fail against death); step counts of item 6 at two sizes; suite tests of each backing in item 3, of a stalled pager with other requests served meanwhile, of cancel and of the caller's death with the job's ledger exact afterwards.

## Amendment 2026-12-16 (third): no wait for a pager has a deadline; what it polled for are events (OD417) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-16: the pager wait's 10 ms tick "must go", all three conditions it polls for event-driven, "this counts again as approval for all relevant spec changes"); an agent may not amend a spec without it.**

It adds to sections 4.4 and 4.5 and to the second amendment of 2026-12-16, whose item 7 said this of the read request alone; it holds for **every** wait for a page a pager owes: a page fault, a `vmo_read`, a `vmo_commit`, a kernel copy from or to user memory, and a read request.

1. **The wait (4.4, PG1).** A thread that waits for a pager's page sleeps until the page is supplied or failed, the pager dies or is destroyed, its VMO shrinks or goes, its process is killed, or (in a call) it is interrupted. The sleep has no deadline, and nothing about the wait is retried on a timer. In 4.4, "A full request channel does not lose a request: the faulting thread waits for room" stands, and the three items below say what ends that wait.
2. **A full request channel.** A request the pager's channel had no room for is written when the pager takes a message from the channel: the reader's own call writes the waiting requests, first come first, after its section. The kernel's write to a pager's channel is paid for by the room the channel keeps from `pager_create` on and is refused for nothing but that room being full, or the reader gone.
3. **A pager's death.** The close of the last handle to the reading end of a pager's channel (by the pager, or by its process's end) is the pager's death and answers every waiter of that pager then, as part of that close, in bounded batches. Its cost is that pager's waiters; it does not depend on how many other pagers or waiters exist. No worker looks for dead pagers.
4. **A page out on swap.** Each state of a read that cannot start has an event:
   - its request is not written (the swap pager's channel is full): item 2;
   - no window page is free: any answer on that area;
   - no frame is free and a write-out is in flight on any area: that write's answer, which starts the waiting reads of every area;
   - its page is no longer out on swap, or its VMO has gone: the call that made it so;
   - the area's pager dies: item 3.
   A read that finds **no frame, no write-out in flight and nothing to write out** is refused at once: its waiters end with NO_MEMORY (the machine's real exhaustion, section 4.7 as amended 2026-11-29; a fault takes its exception with that status). Whoever finds a read without a frame first queues write-outs, in its own thread when the wait is its own, otherwise in the kernel's memory worker at the waiter's priority.
5. **No lost wake (invariant PG2).** For each of items 2 to 4, the side that waits records that it waits and then looks again, and the side that makes the event makes it and then looks for the record: one of them sees the other. Checked (section 8) by a model that runs the events in every order with no deadline in it, in which a waiter that no pending event will end is the failure; by the schedule explorers over the two looks of each pair; and by one suite test for each condition.
6. **Every wake path is bounded** (KW1): the write after a pager's read by the channel's room, a death in batches of its own waiters, a swap answer by its window and the fixed number of areas. None takes a lock with one instance (section 6).

## Amendment 2026-12-16 (fourth): a copy-on-write chain has no depth limit (T361, OD399 (3), OD418) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-16: "You may amend the kernel spec", for T361); an agent may not amend a spec without it.**

1. **Section 4.3, the bullet "A chain of children is at most 64 deep; deeper is BAD_STATE."** It is replaced by this:
   - **A chain of children has no depth limit.** `vmo_create_child` is never refused for depth. A chain is bounded only by the job's quota and the live-objects backstop, because every node is a charged record.
   - **The work of a walk through a family is bounded per slice, not by the depth.** A lookup that climbs a chain, a walk of a subtree and a copy-on-write sync each do at most a fixed budget of links or nodes between two preemption points (KW1). Between slices the walk lets the family's lock go and passes a switch point.
   - **When a slice resumes and the family's shape or entries have changed since, the walk starts again from its start.** After two restarts, the walk finishes in one hold of the family's lock. That hold is bounded by the family's nodes, and so by the live-objects backstop, which KW1 accepts as a bound. No call returns RETRY for this, and nothing waits for it.
   - **A SNAPSHOT of a source that holds only a few pages of its own does not deepen the chain.** The child hangs under the source's existing hidden node and gets its own copies of those pages, made after the snapshot's protect walk as the pages are moved today. The figure is at most 16 pages, a bound on one call's work.
2. **Section 4.3's COW1 and COW2** are unchanged. A lookup's answer is the family's view at one instant, whether it took one slice or several: a resumed walk whose family changed starts again.

## Amendment 2026-12-17: no system call returns RETRY; the status -16 is deleted (T354, OD419) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-17.** The owner was asked
"May I add dated amendments to both specs saying no call returns RETRY and recording the new donating wait?" and chose "Amend both".
The rule itself is the owner's of 2026-12-12 (CONCURRENCY.md rule 1, T354). An agent may not amend a spec without such approval.

1. **P8 (the API design principles of the amendment of 2026-12-03, abi-coherence AC1) now reads:** "Bounded work per call: every call finishes in bounded work between preemption points. A call that
   meets another call in progress on the same object or range waits for that call to end, lending it its priority, and the kernel
   makes the call again. No call answers with a status that asks the caller to call again. SHOULD_WAIT means only 'would block'."
2. **Item 1 of the amendment of 2026-12-03 (the status RETRY, -16) is withdrawn.** -16 is no longer a status, and it is never given
   another meaning. Every conflict that amendment listed is now waited out inside the kernel:
   - a decommit or a shrink of the VMO under way;
   - a replacement under way on the range;
   - a VMO that is the source of a supply in motion;
   - a page of a pager's VMO, which the kernel waits for and then makes the call again.
   The waits name the call they wait for, as the walks' fence does (SCHED-SMP-SPEC, amendments of 2026-12-04 and 2026-12-17). The
   restart limits it mentions were removed by T372.
3. **Item 2 (KW1) changes in one sentence.** "A slice that a concurrent call can invalidate either restarts inside the kernel a
   bounded number of times or returns RETRY with nothing changed" becomes "A slice that a concurrent call can invalidate starts again
   inside the kernel. Where one call is named as the cause, it first waits for that call's end. A call never returns a status that
   asks the caller to try again." The rest of KW1 stands: bounded work between preemption points, and the work classes.
4. **Unchanged:** `exception_resume`'s disposition RETRY (section 3.6, `abi::exception::RETRY`) is not this status and stays.

## Amendment 2026-12-17 (second): a call's reply is addressed by a reply id; new calls and statuses (CALL1, OD421) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-17.** Asked "May I add dated amendments to all eight?" (SCHED-SMP-SPEC, W-SPEC, R-SPEC, NET-DESIGN, S4-SPEC, SD-SPEC, OS-ARCHITECTURE, KERNEL-V1-SPEC), the owner answered "Amend all eight". The design is the owner's choice the same day, "Out-of-band reply ids", over keeping OD379's reserved id bit. An agent may not amend a spec without such approval.

**A reply is addressed by a reply id the kernel issues, never matched by the message's bytes** (QNX's `rcvid`; OD421, which revises OD379):
- A request written by `channel_call` is a *call*. A read that takes it also returns a **reply id**: a 64-bit number the kernel issues per channel pair, never reused within it, which names that call. For any other message the reply id is 0.
- The server answers with `channel_reply(channel, reply_id, bytes, handles)`, or with `channel_reply_wait` naming the reply id. The kernel finds the live call and gives the reply to it. **A reply never enters the channel's queue**, so no other reader can take it and none is left behind.
- If the call has already ended (it timed out, was abandoned, or its thread died), the reply is not kept. The server is answered CALLER_GONE, and the handles the reply carried are closed, so state the server granted through them comes back to it as PEER_CLOSED.
- **The kernel never reads a message's bytes to match a call.** There is no transaction id the kernel interprets and no reserved bit. A plain `channel_write` is never a reply. Protocols may keep an id field in their headers for their own use, for example plain-write pipelining (SIO2), and the kernel ignores it. `channel_read_txid` is removed.
- **An interrupted call.** If the server has not read the request, the kernel withdraws it: the request leaves the server's queue, its handles go back to the caller, and the call answers NOT_DELIVERED. If the server has read it, the call answers INTERRUPTED and is kept, together with its reply when one comes. A thread keeps at most four such calls, and a fifth abandons the oldest. The thread resumes one with `channel_call_resume`, which does not send again. Thread exit, or closing the handle the call was made through, abandons them.
- **Two new statuses:** CALLER_GONE (-17) and NOT_DELIVERED (-18). -16 stays retired (OD419).

In the syscall table: `channel_read` also returns the reply id; `channel_reply` and `channel_call_resume` are added; `channel_read_txid` is removed; `channel_reply_wait`'s record gains the reply id of the message it writes.

## Amendment 2026-12-17 (third): executable memory, sealed children, image charging, relocations and dynamic programs (dynlink, OD423) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-17:** the owner answered "Approve as written" to the drafts in `docs/records/dynlink-spec-drafts-2026-12-17.md`, whose content they had agreed the same day (OD423). An agent may not amend a spec without such approval.

**Making executable memory is a job's policy; receiving it is not.**
- A process may always map executable a VMO through a handle that carries EXECUTE, whatever it received the handle from.
- Making executable memory is governed by its job's **code-creation policy**. Making means:
  - a VMO the process creates getting EXECUTE;
  - a writable copy-on-write child getting EXECUTE;
  - a mapping that was writable being raised to execute;
  - one VMO mapped writable in one place and executable in another.
- The policy is **on by default**. A job may turn it off for itself and every job below it, through its creation policy (P5). Once off, no job below can turn it on.
- EXECUTE is given only when an object is created, by the creating call or the authority that made the object, and is never added to a handle later.
- **A child of a VMO has EXECUTE only if the handle it was made from had it.**
- The kernel's boot-image VMO carries EXECUTE: the kernel is the authority for its own image.
- Section 3.5's "this is how a JIT turns a page from writable to executable" holds where the policy is on.

**A private child can be sealed.**
- `vmo_seal` makes a PRIVATE child read-only for the rest of its life: every write, commit, decommit and resize is refused, and its writable mappings become read-only.
- A sealed child is charged exactly the frames it owns, as a read-only child is. The rest of the whole-size charge a writable child pays at creation (the amendment of 2026-11-29, OD192) is returned.
- Sealed children are exempt from V1 as read-only children are (OD234).

**Image pages are charged to the image's owner.**
- A program's or library's read-only segments are mapped from its file's VMO and charged once, to that VMO's owner.
- Its relocated and writable segments are private children, charged to the process's job as they are made, and exactly once sealed.
- No program needs to know how its image is backed.

**Relocations belong in writable or RELRO segments (HD2 amended).**
- The amendment that let the loader relocate words "in any segment" is replaced: a relocation's target must lie in a writable segment or in the PT_GNU_RELRO range, and `DT_TEXTREL` is refused.
- Text and plain read-only data are never relocated, so they are the same at any base and can be shared.

**Dynamic programs (3.1 and AC1b amended).**
- The kernel still loads only static position-independent executables (`init`, and the system library's interpreter `libos.so`) and maps the system library itself.
- A dynamically linked program names `libos.so` as its interpreter. The spawner starts `libos.so`, which loads the program and its libraries in user space.
- Static programs and `libos.so` carry the `.note.sysabi` kernel ABI note, checked as before. A dynamic program instead depends on `libos.so`'s symbol versions, which the loader checks; it needs no ABI note.

## Amendment 2026-12-19: the code-creation policy is also the VMO's (T384) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-19** (the "proper fix" of T384, which the owner approved). An agent may not amend a spec without such approval.

The amendment of 2026-12-17 (third) makes the rule per mapping. Two ways round it are closed by a mark on the VMO. Under a job's code-creation policy:
- **A VMO is marked written** when a process of the job maps it writable, raises a mapping of it to writable, or writes it with `vmo_write`. The mark is set once and cleared by nothing, not by an unmap. A child made of a marked VMO is marked.
- **A marked VMO is never mapped or raised to execute by a process of the job.** Map writable, write, unmap, map executable is refused, as the two mappings at once are.
- **`vmo_write` by a process of the job is refused while the VMO has an executable mapping anywhere**: the bytes would be code the moment they land.
- The checks cost constant time, except the walk below. A job outside the policy is as before, and leaves no mark. Receiving is unchanged: a handle with EXECUTE maps a VMO nobody under the policy wrote, except that a child made of a VMO a mapping writes at that moment is marked, by whoever makes it, and a chain deeper than the walk's bound is not covered outside the policy.
- **A mapping made before the policy counts when it goes.** When a writable mapping in a space of a job under the policy is unmapped, replaced, protected away from writable or sealed, the VMO is marked written. Setting the policy on a running job still revokes nothing.
- **A child shows its ancestors' bytes.** An executable mapping, or a raise to execute, of a VMO under the policy is refused if the VMO or any ancestor is marked written or is mapped writable now, and a SNAPSHOT or PRIVATE child of a VMO that is marked written or mapped writable now is marked as it is. A VMO made executable, by a job under the policy or not, marks every ancestor as seen executing, and a process of the job does not write an ancestor so marked (`vmo_write`, a writable mapping). The walk is at most `WALK_BUDGET` (128) links; a VMO deeper than that is not made executable under the policy.

## Amendment 2026-12-20: streams, the content size of a file, grants, and the writer pays (OD394, OD396, OD426) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-20.** Told that the `streams` epic needs amendments to KERNEL-V1-SPEC (streams, content size, grants, who pays for a file's pages, partial writes), S4-SPEC section 7 (opening a file hands out a stream; lock operations) and FS-SPEC F5 (the writer pays), the owner answered "please go ahead and make the amendments". The approval covers these three and no other. An agent may not amend a spec without it.

It adds to sections 3.5, 4.3, 4.4 and 4.7, and replaces the sentences it names.

1. **A file's content size (3.5, 4.3).** A VMO may have a **content size**: a length in bytes, kept by the kernel beside its size in pages. A VMO without one behaves as before.
   - `vmo_set_content_size(vmo, bytes)` needs RESIZE. The size and the bytes it covers change together: no reader sees a length without its bytes.
   - Bytes between the old end and the new are zeros, in the last page too, whatever a mapping stored there. What a mapping stores past the end in the last page is kept or lost at the kernel's choice and is never part of the file.
   - The kernel records when the content last changed, on the monotonic clock. `object_get_info` reports both.

2. **The stream (3.5).** A **stream** is a kernel object: a VMO, a seek offset, read and write rights, and an append flag.
   - `stream_create(vmo, flags, seek, job) -> stream`. READ and WRITE on the stream need the same right on `vmo`. Every handle to a stream shares its offset and flag, in this process or another.
   - `stream_readv` and `stream_writev` move a vector of buffers at the seek offset or at a given one. `stream_seek` moves the offset, also relative to the end. `stream_set_flags` sets or clears the append flag, and nothing else.
   - A read past the content size is short. A write past it grows it, and zeros fill a gap.
   - **An append is one piece.** A write with the append flag starts at the content size and ends before any other write that grows the file begins, whichever stream or process makes it. Those that wait are served in order, and the one being served runs at the best priority among them. A write that stays inside the content size waits for none of this.
   - A program cannot hold up other programs' appends by never supplying the memory it writes from: the write ends short.

3. **A stream transfer may succeed in part.** Once a byte has moved, whatever stops the call (no room, an interrupt, the process's end) ends it with OK and the count moved; with none moved, the call answers the status and changes nothing. The call is never made again from its start. This is the one exception, with the reads and writes of a socket, to the rule that a call does all it says or nothing.

4. **A file server's VMO (4.4).** `pager_create_vmo` takes the flag **FILE**: the VMO has the largest size a VMO may have, for its whole life, and a content size. It grows and shrinks by its content size alone, and `vmo_set_size` of it is refused. This is how a file server makes its files. The RESIZABLE flag of the amendment of 2026-12-02 stays for other pagers.
   - A touch at or past the end of the last page that holds content, through a mapping or a kernel copy, fails at once and asks the pager for nothing: a fault is an exception of kind PAGER.
   - Pages a write adds past the end are the kernel's zeros. The pager is not asked for them.
   - **A cut is allowed while the VMO has children and mappings.** The new length holds from the first step; the pages past it are then dropped, dirty ones too, and the waits for them end. A child keeps the pages it owns. This is an exception to the amendment of 2026-12-01 (OD243), which refuses a shrink while there are children, and it is the pager's own act as regards V4.

5. **Grants (4.4).** A file server decides how far its files may grow and which of their pages may become dirty, ahead of time, so that a write needs no message while it stays inside what was allowed.
   - An ordinary VMO may name a pager for its growth: it then has a **limit**, in whole pages, at or above its content size. Its pages stay ordinary: they are reclaimed, swapped and charged as before.
   - A pager's VMO made with the flag **TRAP_DIRTY** needs a grant for a page to go from clean to dirty, or to come into being by growth. The grant is spent by that step. A page stored to while it is being written back needs a new one, since a file system that never overwrites needs a new place for it.
   - A stream write or a store that has no grant sends the pager one request, of a kind of its own, and waits. `pager_grant(pager, vmo, offset, length)` allows a range, which may be more than was asked. `pager_fail` refuses with a status: the write ends with it, or short, and a mapped store is an exception of kind PAGER. `pager_revoke` takes back what was not used, and never waits.
   - The wait is the wait of PG1, with every end listed there, and has no deadline. Waits for a page's contents and waits for a grant are kept apart, and neither ends the other.
   - The kernel may reclaim a clean page that has a grant; the grant stays.
   - **A server never waits for itself:** its own writes through the VMO handle it made need no grant and raise the limit with them. Handles it gives to clients are **views**, made by `vmo_create_view`, and those do.
   - `pager_writeback_fail(pager, vmo, offset, length)` says that a page being written back could not be: it is dirty again.

6. **Who pays for a file's pages (4.7).** A clean page of a pager's VMO is charged to the VMO's job. **A dirty page is charged to the job whose write made it dirty first**, from that moment until it is written back, cut away or dropped; a second writer pays nothing.
   - The charge moves in one step that counts no job twice, shared ancestors and the machine's commit limit included.
   - When a page has been written back its charge returns to the VMO's job. If that job has no room, the page stays charged to the writer and `pager_writeback_done` says how many did, so that the pager can drop them. No limit is passed and nothing waits.
   - A writer whose job, or a job above it, is at its limit waits for dirty pages charged below that limit to be written back, whichever file they belong to; one that has already written something ends short instead. With none, the write fails with QUOTA. The wait also ends when the last of them is gone by any path, and when they cannot be written back.
   - A job's charge for dirty file pages may outlast its processes.
   - This replaces, for a dirty page, "a pager-backed VMO is charged page by page as `pager_supply` delivers" in the amendment of 2026-11-29, and "a page stays charged from its supply until it is dropped" in the amendment of 2026-12-01 (item 6). An ordinary VMO's pages do not change payer.

7. **Letting a file go (4.4).** The kernel tells the maker of a file's VMO when nothing outside it holds the file any more: no view, stream, mapping, child or pending read made from one. It is a level signal on the maker's own handle, NO_HOLDERS. `object_get_info` also counts the holders that can write and those that can execute, exactly, as of the close that ended the last one.

8. **Invariants.** Content never passes the limit. No page of a trapped VMO is dirty without a grant that was spent on it. A job's charge for file pages equals the pages it is the payer of. No wait above holds a lock, and each is ended by a named event.

9. **Checked by** (section 8): reference models of the stream, the cut, the grants and the payer of each page under random operations; the append order, the grant and writeback races and the move of a charge under the schedule explorers; counts of the work per call at two sizes of file and two numbers of files.

## Amendment 2026-12-20 (second): a VMO's four seals, so a receiver can trust shared memory (OD428) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-20.** Told that the `descriptors` epic needs amendments to KERNEL-V1-SPEC (seals), S4-SPEC (the spawn request's bundle and the `Descriptors` startup role) and USER-VIEW-SPEC (what a started program inherits), the owner answered "i am OK with all the spec changes and your recommendations". The drafted text, which also changes S7-SPEC and S9-SPEC and settles the details in OD439, is in `docs/records/spec-drafts-2026-12-20.md`; the owner answered "Approve all drafts". The approval covers these amendments and no other. An agent may not amend a spec without it.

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

## Amendment 2026-12-20 (third): signals to the peer, sockets in pages their maker pays for, no system-wide cap on queued bytes, and a call that times out takes back its unread request (OD397, OD429, OD430, OD431) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-20.** Told that the `ipc-kernel` epic needs amendments to KERNEL-V1-SPEC (section 2.5, where the queued-bytes row goes; section 4.7, what a socket charges; the call, for timeouts; and the list of calls), the owner answered "i am OK with all the spec changes and your recommendations". The drafted text, which also changes S9-SPEC, NET-DESIGN, NET-SPEC, OS-ARCHITECTURE, S4-SPEC, R-SPEC, SD-SPEC and SCHED-SMP-SPEC and settles the details in OD440, is in `docs/records/spec-drafts-2026-12-20.md`; the owner answered "Approve all drafts". The approval covers these amendments and no other. An agent may not amend a spec without it.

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

## Amendment 2026-12-20 (fourth): a thread can be stopped only at its return to user code, and a thread can name itself (OD432) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-20.** Told that the `signals` epic needs amendments to KERNEL-V1-SPEC 3.6, USER-VIEW-SPEC, S4-SPEC and S7-SPEC, the owner answered "i am OK with all the spec changes and your recommendations". The drafted text, which also changes SCHED-SMP-SPEC, FS-SPEC, SHELL-SPEC and OS-ARCHITECTURE and settles the details in OD441, is in `docs/records/spec-drafts-2026-12-20.md`; the owner answered "Approve all drafts". The approval covers these amendments and no other. An agent may not amend a spec without it.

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

## Amendment 2026-12-21 (fifth): a call never waits for room (OD451) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-21** ("Approve the drafts"), on the text in `docs/records/spec-drafts-2026-12-21-waits.md` (OD452). The approval covers that text and no other. An agent may not amend a spec without it.

It changes the amendment of 2026-12-20 (streams).

1. **Item 6, third bullet**, "A writer whose job, or a job above it, is at its limit waits for dirty pages charged below that limit to be written back, whichever file they belong to; one that has already written something ends short instead. With none, the write fails
   with QUOTA. The wait also ends when the last of them is gone by any path, and when they cannot be written back.", becomes: "A writer whose job, or a job above it, is at its limit is refused with QUOTA at once; one that has already written something ends short. The answer
   says whether pages of files that are not written back yet are charged below that limit, so that the writer can ask for them to be written. The kernel waits for nothing."
2. **Item 5** gains: "A write gets leave for the whole of what it writes before it writes any of it, or for as much as the pager allows at once. A transfer holds nothing while it waits for a pager, for leave or for a page. A request says whether a fault or a call made it. A
   pager never makes a call wait for room: it answers a call's request for leave at once, with all of it, a part from the start or a refusal. It may leave a fault's while it makes room."
3. **Item 2**, "Those that wait are served in order", becomes: "Those that wait for their turn are served in order; a write that has to wait for the file server gives up its turn first". An append that is granted whole is still one piece. One that is granted in part
   ends short, and is one piece as far as it went.

## Amendment 2026-12-21: a File is an object of its own (OD445) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-21** ("Approve the drafts"), on the text in `docs/records/spec-drafts-2026-12-21.md` (OD447). The approval covers that text and no other. An agent may not amend a spec without it.

It adds to sections 3.5, 4.3 and 4.4, and replaces the sentences it names.

1. **A File** is a kernel object: what a file server lets others hold of a file's VMO. `file_create(vmo, rights, job) -> file` makes one from a VMO, never from a File. It never carries
   COMMIT, RESIZE or WAIT.
2. A File can be mapped, a stream can be made from it, a private copy can be made from it, and a read request can read it. **No other call moves its bytes**: every other call that takes a
   VMO answers WRONG_TYPE for a File.
3. **A private copy of a File is a File**, made by `file_copy(file, offset, bytes, job, flags)`. Its writes are its holder's own, and a page nobody has written is still the server's. It is written
   through a mapping only. `vmo_create_child` makes children of ordinary memory only.
4. A read request on a File ends at its content size.
5. **Grants bind what is written through a File.** A stream made from a VMO is on the server's side: it needs no grant and raises the limit, as item 5 of the amendment of 2026-12-20 (streams) says of the
   server's own writes.
6. `object_get_info` reports a File's content size, the time it last changed, its holders, and whether it is a private copy, in a topic of its own. A stream's topic says whether it was made from a File.
7. **What this changes in earlier text:**
   - Section 4.3, PRIVATE child: "Allowed across jobs and on pager-backed parents" becomes "Allowed across jobs. A private copy of a file is made with `file_copy`, and may have a pager's VMO as its
     parent". The rest of that bullet holds for both.
   - The amendment of 2026-12-20 (streams). Item 2: `stream_create` takes a VMO or a File. Item 4: in "while the VMO has children" and "A child keeps the pages it owns", the children are private copies. Item 5:
     "Handles it gives to clients are **views**, made by `vmo_create_view`, and those do" becomes "What it gives to clients are **Files**, made by `file_create`, and writes through those do". Item 7: "view"
     becomes "File".
   - The amendment of 2026-12-19 (the code-creation policy): "PRIVATE child" includes a private copy.

## Amendment 2026-12-21 (second): a wait on another program is asked for (OD445) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-21** ("Approve the drafts"), on the text in `docs/records/spec-drafts-2026-12-21.md` (OD447). The approval covers that text and no other. An agent may not amend a spec without it.

It adds to sections 3.5 and 4.4, and to item 5 of the amendment of 2026-12-01 that settled OD234 ("A stranger may map a pager's VMO and a read-only child").

1. `process_map` of a File, or of a VMO a user pager supplies, is refused with NOT_SUPPORTED unless the caller passes **MAY_WAIT**.
2. It is decided at the call. A mapping that was made stays, and its faults ask nothing. The system's own swap is not a user pager.
3. A stranger may map a File over a pager's VMO that is not fully supplied, with MAY_WAIT. A read-only child of ordinary memory is as before.
4. `object_get_info` says what a VMO is: whether a pager supplies it, and each property fixed when it was made that changes how a call on it answers.

## Amendment 2026-12-21 (fifth): a snapshot of a private copy of a file (OD446) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-21** ("Approve the drafts"), on the text in `docs/records/spec-drafts-2026-12-21.md` (OD447). The approval covers that text and no other. An agent may not amend a spec without it.

It adds to section 4.3's SNAPSHOT child.

1. A SNAPSHOT of a private copy of a file fixes the pages the copy has written. A page neither has written is still the file's, and follows it, for both. This holds whether or not a pager supplies the file.
2. It is made by `process_clone_region` only, for `fork`. A SNAPSHOT of a pager's own VMO is refused, as before.

## Amendment 2026-12-21 (seventh): a file can always be cut (OD449) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-21** ("Approve it"), on the text in `docs/records/spec-drafts-2026-12-21-cuts.md` (OD450). The approval covers that text and no other. An agent may not amend a spec without it.

It adds to sections 3.5 and 4.3, and extends the third bullet of item 4 of the amendment of 2026-12-20 (streams), "A cut is allowed while the VMO has children and mappings", from a pager's file to every file.

1. **A cut of a file's VMO by its content size is allowed whatever maps it through a File and whatever private copies it has.** It is the server's own act as regards V4, whether or not a pager supplies the file. The new length holds from the
   first step. A private copy keeps the pages it owns.
2. **A shrink of plain memory is as before:** it is refused while a process of another job maps the part that would go, or while the VMO has children. That holds for a file's VMO too, against a mapping of the VMO itself and not of a File.
3. **The end of a file is one thing.** A touch, through a mapping of a File or of a private copy of one, at or past the end of the last page that holds content is an exception of kind PAGER, whatever backs the file. A page a private copy owns is
   its own.

## Amendment 2026-12-21 (third): a pager's VMO is a file (OD445) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-21** ("Approve the drafts"), on the text in `docs/records/spec-drafts-2026-12-21.md` (OD447). The approval covers that text and no other. An agent may not amend a spec without it.

It withdraws the amendment of 2026-12-02 "a pager's VMO may be RESIZABLE" (OD248). In the amendment of 2026-12-20 (streams) it replaces, in item 4, "takes the flag **FILE**" and "The RESIZABLE flag of the
amendment of 2026-12-02 stays for other pagers", and in item 5, "made with the flag **TRAP_DIRTY**".

1. Every VMO `pager_create_vmo` makes is a file VMO: the largest size, a content size, and pages that need a grant to become dirty. The flags FILE, TRAP_DIRTY and RESIZABLE go.
2. Whether the writer pays stays the pager's choice, with a flag.
3. **No handle to a pager's VMO can be sent in a message:** the one `pager_create_vmo` returns has no TRANSFER, and a duplicate cannot add it. So no `vmo_` call on a VMO that arrived in a message, and no touch of
   a mapping of it, waits for another program to act. A File, a stream and a read request may.

## Amendment 2026-12-26: a socket made for it carries handles in its stream; a peek can duplicate a message's handles (OD464, OD466) — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-26** ("You may change the specs as you've described", on the one-queue plan whose amendment text is in `docs/records/onequeue-plan-2026-12-26.md`). The approval covers this amendment and no other. An agent may not amend a spec without it.

It adds to sections 3.6 and 4.7 and to item 5 of the amendment of 2026-12-20 (third).

1. `socket_create(job, flags)`: with the flag RIGHTS both ends can hold **rights records**. The maker is charged for each end's room for them when the pair is made. A pair made without the flag never holds one, and a write that names a handle to it is NOT_SUPPORTED.
2. `socket_writev(socket, args, size, rights)`: with a handle, the call queues at least one byte and a record of the handle at that byte's position, or nothing. The handle needs TRANSFER and leaves the caller's table only if the call succeeds. An end holds at most 64 records; past that the write is SHOULD_WAIT and WRITABLE is low until one is read.
3. `socket_readv` with the flag RIGHTS returns the handle of the record whose first byte the read takes. Every read of such an end ends at the last byte written with the record it takes, so a read takes at most one. A read without the flag closes the handle. **A peek with RIGHTS moves none and returns a duplicate of the record's handle** (it needs DUPLICATE on it).
4. A record's handle is taken only after the copy to the caller succeeded. A destroyed end's records are closed with it.
5. **`channel_read` with PEEK and the flag DUP** duplicates each handle of the front message into the caller's table and leaves the message queued; a handle without DUPLICATE is skipped and the call says so. The prefix read (PARTIAL, its token, the level PREFIX_FREE) and `socket_readv`'s UPTO, which the epic added during its build, are not part of the contract: they are removed before the epic merges.
6. **The collector** follows a socket end's records as it follows a channel's messages. A socket queued in itself is freed.
7. **In the syscall table:** `socket_create` gains flags, `socket_writev` a fourth argument, `socket_readv` a third result. The ABI major is raised once for the epic.
8. **Invariants.** A record is delivered once, with its first byte, never before it. A record in a queue is an in-flight reference.

## Amendment 2026-12-26 (second): a socket end can shut its read side (SC3, OD467) — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-26** ("yes", accepting the recommendations of the split-conduits audit, `docs/records/split-conduits-audit-2026-12-26.md`, including TCP `SHUT_RD` discarding what arrives and the change to the frozen kernel spec under the epic's one ABI bump). The approval covers this amendment and no other. An agent may not amend a spec without it.

It adds to sections 3.6 and 4.7.

1. `socket_shutdown(socket, how)`: `how` is WRITE (this end writes no more, as before), READ (the other end writes no more), or both. READ needs READ; WRITE needs WRITE. Each is irreversible and idempotent.
2. After READ, this end reads what is queued and then end of stream; the other end's writes are refused as after its own shutdown.
3. An end whose write side is shut, by either call, shows a signal for it to every holder.
4. The change and the pair's settle are one take of the pair's locks (K1-ORDER).

## Amendment 2026-12-29: a call that makes nothing is never refused for memory; a thread is made with what it needs to wait (Q-FA9, OD474) — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-29** (the text of `docs/records/spec-draft-2026-12-29-wait-guarantee.md`, approved as written; these are its items 1 to 3). The approval covers this amendment and no other. An agent may not amend a spec without it.

1. **Section 3.6** gains, after the table:

   "A thread is made with everything it needs to wait: its wait record, a section for the call it sleeps in, and room to keep four
   calls. These are charged to the job that pays for the thread, and `thread_spawn` and `process_start` answer NO_MEMORY or QUOTA
   when they cannot be had. A wait (`object_wait`, `object_wait_bytes`, `port_wait_many`, the wait of `channel_reply_wait`, the futex
   waits) is never refused for memory, needs none to be woken, and needs none to deliver what it waited for."

2. **Section 4.2, the last bullet**, "Allocation failure on a path a process can drive returns NO_MEMORY and never panics (T-SPEC
   decision 5, kept).", becomes:

   "Allocation failure on a path a process can drive returns NO_MEMORY and never panics (T-SPEC decision 5, kept). **A call that
   makes nothing never answers NO_MEMORY.** To make is to create an object, put a handle in a table, queue a message or a packet,
   make a binding or a mapping, or arm a timer. Closing, signalling, reading bytes, cancelling, suspending, resuming, interrupting
   and waiting make nothing. `SYSCALLS.md` names the calls; a call not named there may be refused."

3. **Section 3.1's API design principles** (the amendment of 2026-12-03) gain one line: "NO_MEMORY and QUOTA are answers to a
   request to make something. A program that is refused can always close, signal and wait."

## Amendment 2026-12-29 (second): a call woken from a wait does not wait for room (Q-WN6, OD474) — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-29** (the text of `docs/records/spec-draft-2026-12-29-wait-guarantee.md`, approved as written; this is its item 4, numbered as there). The approval covers this amendment and no other. An agent may not amend a spec without it.

4. **The amendment of 2026-12-21 (fifth), "a call never waits for room"**, gains item 4:

   "4. A call woken from a wait does not wait for room either. `channel_call`, refused the room to take a reply after its request
   was delivered, keeps the call and answers NO_MEMORY with the call's id; `channel_call_resume` takes the reply. A kept call is
   never lost for want of memory."

## Amendment 2026-12-30: a timer can be armed for a time of day, and the kernel turns it when the clock is set (D41) — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-30** ("The other spec drafts are all approved.", on the drafts in `docs/records/spec-drafts-2026-12-30-signals.md`, draft 1, with its recommended answers). The approval covers this amendment and no other. An agent may not amend a spec without it.

It changes section 3.6, as amended on 2026-12-03.

1. **The sentence replaced.** "The wall clock is not a kernel clock: a program that wants a wall-clock deadline arms a monotonic timer and re-arms
   it when `clockd`'s clock steps." becomes: "The kernel does not know the time of day and tells it to nobody. It keeps what a **clock** object says about
   how wall time follows from the monotonic clock, and uses it for one thing: to turn the timers armed on that clock."

2. **A clock is a kernel object.** `clock_create(job)` makes one, charged to the job, with a creation policy of its own. It holds an offset and a
   frequency correction, both 0 at first. Its handle has DUPLICATE, TRANSFER, WAIT, INSPECT and SET.
   - `clock_set(clock, record)` needs **SET**. The versioned record holds the offset, the frequency correction and flags. The flag `STEP` says that the time jumped.
   - With `STEP`, the clock's signal STEPPED is raised. Every step is an edge.
   - The holder of SET decides who may set the clock. The kernel adds no other rule.

3. **A timer can be armed on a clock.** `timer_set` takes the clock `CLOCK_WALL`, with the clock object as its subject (INSPECT). The deadline and the period are
   in wall time.
   - The timer keeps the wall deadline it was given. The time at which it fires is always worked out from that, never from an earlier result.
   - It holds no reference to the clock. If the clock object ends, the timer fires when the clock last said.
   - The TIMER topic shows the wall deadline.

4. **`clock_set` turns the timers.** When it returns, every timer armed on the clock fires by the new setting, whoever holds the timer.
   - A timer never fires before its wall deadline. One whose deadline has passed by the new setting fires at once.
   - An expiry that is already signalled stays signalled.
   - A timer set, taken or moved to another hart while a `clock_set` runs is placed by the new setting or turned by the call. None is missed.
   - The call allocates nothing. Its work is in bounded slices, with a preemption point between them, and it finishes even if its caller is killed.

5. **`CANCEL_ON_SET`** is a flag of `timer_set` for a timer on a clock. A step raises the timer's signal.
   - The next `timer_take`, by any holder, answers that the timer was cancelled. It says so once for a step, and the timer stays set for its time.
   - An expiry that was not yet taken is given by the `timer_take` after that.
   - A `timer_set` with the flag, on a timer that has such an answer outstanding, arms the timer and gives the answer.

6. **A timer's holders are equal.** What a timer is set for is kept in the timer. It crosses `process_clone_handles`, a channel and a started program with the
   handle, and nothing else has to be handed over. A new `timer_set` by any holder replaces all of it.

7. **Locks.** There is no new lock class, and the lock order is unchanged. A timer armed on a clock is in its hart's queue like any other. No call takes two harts'
   queues, or a clock's lock and a timer's, at once.

8. **Checked by:** a reference model of the timer with a clock; the schedule explorers, with `clock_set` against set, take, cancel, close, expiry
   and a hart going offline; and suite tests in which the arming process ends before the step.

## Amendment 2026-12-31: a thread is also charged for the section its own call runs with (HR2, OD499) — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-31** ("Yes, add it", to the sentence below as
shown). The approval covers this amendment and no other. An agent may not amend a spec without it.

**Section 3.6**: the paragraph added by the amendment of 2026-12-29 ("A thread is made with everything it needs to wait: ...") gains, at its end:

"A thread is also charged for the section a call of its own holds while it runs."

## Amendment 2026-12-21 (fourth): what `vmo_seal` does (OD445, OD446) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-21** ("Approve the drafts"), on the text in `docs/records/spec-drafts-2026-12-21.md` (OD447). The approval
covers that text and no other. An agent may not amend a spec without it.

1. In the amendment of 2026-12-17 (third), "**A private child can be sealed**" and its three bullets are withdrawn. In that of 2026-12-20 (second), so are `SEAL_PRIVATE`, the replacement sentence that brings it in, and
   item 4's last sentence. A child made from a handle without WRITE is read-only as before; after a VMO is made, only the seal `WRITE` stops its bytes from changing.
2. `vmo_seal(vmo, seals)` sets Linux's four seals, SHRINK, GROW, WRITE and SEAL, as the amendment of 2026-12-20 (second) says. A File, a private copy included, answers WRONG_TYPE.
3. `WRITE` on a PRIVATE child is refused with BAD_STATE while its parent is not itself sealed against writes. Otherwise a page the child has not written would change after the seal, and item 6 of that amendment
   would be false.

## Amendment 2027-01-02: how a program's image is loaded (OD446, OD447, OD524) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2027-01-02:** asked about the spec amendments that were waiting for review, the owner answered "all approved". It was written from the draft "how a program's image is loaded" (`docs/records/spec-drafts-2026-12-21.md`, approved on 2026-12-21, OD447) to what the code does, and where it differs from a draft it says what the code does; this final wording was not put to the owner before it was appended. An agent may not amend a spec without the owner's approval.

It replaces, in the amendment of 2026-12-17 (third), "Its relocated and writable segments are private children, charged to the process's job as they are made, and exactly once sealed." It limits the sentence before it, "A program's or library's read-only segments are mapped from its file's VMO and charged once, to that VMO's owner", to the cases of items 3 and 6.

1. **What is copied is ordinary memory.** Relocated and writable segments (RELRO and data) are copied into ordinary VMOs of the process's job, charged whole as they are made. A segment that ends neither writable nor executable (RELRO, and read-only data that had to be copied) is mapped from a handle with READ and MAP alone, and no handle that could write it is kept. Text that had to be copied is mapped from the memory's own handle, so that mapping's ceiling keeps write.
2. **Reading.** A loader of a client's image (the launcher's) reads it with read requests and never touches a mapping of it: a client's file cannot stop the loader. A one-shot start of a trusted image (`init`, the session manager, the supervisors and the test suite) reads it with `vmo_read`, which refuses a File. Its image is the sealed boot image or bytes the starter holds itself, so no client can stall the read.
3. **When a spawner maps from the image.** It maps text and plain read-only data from the image only if the image is a VMO sealed against writes and shrinking (the boot image), or a File with EXECUTE and no WRITE (what the file protocol's exec form hands out), held through a handle with MAP and DUPLICATE. Each such segment is not writable, has no relocation and nothing to zero, and lies on whole pages inside the image, which itself starts on a page of its VMO; text also needs EXECUTE. Every other segment is copied, and so is the whole of an image loaded from bytes in memory. **A File is mapped from only if all its text can be**; otherwise the whole image is copied, because a File's bytes are kept unchanged by its executable mappings alone.
4. **A File's bytes do not change while it runs on the file server's word** (`TEXT_BUSY`), not the kernel's. A client can make a File of the same shape over memory it still writes, or over its own pager's, and can then change its child's text after the start, or hold it back. That harms its own program only, which holds what that client forwarded and nothing more, in a job of that client's. No design may rely on the launcher's caller being unable to alter the program it started.
5. **Who may not run a file.** The launcher's loader refuses a File without EXECUTE with ACCESS_DENIED before anything is made, whoever made the File. This binds Files only: a holder of READ can copy bytes into memory of its own and run them.
6. **The dynamic loader.** A dynamic program's spawner loads `libos.so` in the program's place by the rules above and gives it the program. The loader in `libos.so` then maps the program and each library into its own process. A segment that is not writable and has nothing to zero is mapped from the image it was given, which its starter or its loader service vouches for: the loader asks for no seal. Every other segment is copied by read request into ordinary VMOs of the job, and code that cannot be mapped is refused. Every mapping of an image passes MAY_WAIT: the wait is the process's own. Each RELRO is mapped again through a handle without WRITE, which is then closed, before any code of that module runs.
