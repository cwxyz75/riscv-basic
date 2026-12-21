# Syscalls (OS track)

The contract between the kernel and userland, and the one kernel artifact meant to
be readable. Syscalls are specified here *before* they are implemented; the target is
about 50. Each entry has the form below, and every error listed has a test.

**What this file is (AB9).** The reference of the system library, `libsys.so`, which the kernel maps into every process: one function `sys_<name>` per call below,
plus `sys_abi_version`. A program calls those functions; it never writes a syscall instruction, and the numbers the kernel uses inside are private (a build can
renumber them, `ABI_SHUFFLE_SEED`). `abi-conformance` (`init/src/bin/abi_conformance.rs`, run by the boot-time suite as `abi_conformance_passes`) is a program
written against the library alone that checks this reference; `syscall-tests.tsv` names the test of every error listed here.

## ABI (decision OD36)

- A call is a function of the system library, named `sys_` and the call's name (`sys_vmo_create`). Arguments are in `a0` to `a5`; nothing else is read. On
  return `a0` is a **status** (0 or a negative code, below) and `a1`, `a2` (and `a3` for `channel_read`, which returns a call request's reply id there) carry results where an entry says so. Every other register is preserved except
  `ra` and `a7` (the function is called with `jalr`). A program finds the functions in the library's `.dynsym`, starting from the base the kernel passes in
  `a2` of every thread's first instruction; `sys_raw` takes a call number in `a6` and is for a number no function names. The `ecall` inside the library is the
  only place the kernel accepts one (INVARIANTS ABI1).
- A **handle** is a 64-bit value (AB1). 0 is never valid. The low 24 bits are the table slot
  plus 1 (at most 2^24 - 1 slots; the table grows on demand); the high 40 bits are a generation that changes every time the slot is freed,
  so a stale value fails (INVARIANTS H2). A slot that has used all 2^40 generations is retired. Values are meaningful only in the process
  that holds them.
- **Pointers** are user virtual addresses; the kernel validates them (inside the
  caller's own address space, mapped with the needed permission) and copies. It never
  reads user memory through `sstatus.SUM`. A bad pointer is `INVALID_ARGS`, never a
  fault in the kernel.
- There is **no errno** and no partial success: a call either does everything it says
  or changes nothing (the exceptions, `channel_read` with a too-small buffer and the
  byte transfers of a stream, `stream_readv` and `stream_writev`, which end with the count
  of the bytes they moved when something stops them after the first, are stated where
  they happen).
- **The ABI version is a pair, major and minor** (`abi::version::{MAJOR, MINOR}`, AC1b, P10; 27.5 since STR3 (OD394: `abi::vmo_flags::FILE` (8) of `pager_create_vmo` is new, a file VMO of the largest size whose content size is `bytes`; `pager_query_dirty` of such a VMO has a 16-byte header before its pairs; `vmo_set_content_size` may cut a file VMO a pager made, with children and mappings; a PAGER exception and a kernel copy can end at the end of a file with no request sent (`FaultError::PastEnd`, INVALID_ARGS). Every new behaviour is of a flag or of a VMO made with the new flag, and no register that was ignored is read: additive, a minor bump); 27.4 since STR7 (OD396: `vmo_create_view` (syscall 17) and the signal NO_HOLDERS (bit 13) on a file's maker's own object are new, and the VMO topic gains the trailing words `outside`, `exec_out` and `write_out`; additive, a minor bump); 27.3 since STR2 (OD394: grants: `pager_attach_grants` (56), `pager_grant` (124), `pager_revoke` (28) and `pager_fail_grant` (29) are new, and the request kind `abi::pager::GRANT` (3) is new; additive, a minor bump. `pager_fail` is unchanged and still ignores its sixth register: the failure of a grant wait is its own call, because reading `a5` in `pager_fail` would have been a major bump by the rule below (registers that were ignored are read: 24.0)); 27.2 since STR1 (OD394: the content size of a file VMO and the stream object: `vmo_set_content_size`, `stream_create`, `stream_readv`, `stream_writev`, `stream_seek` and `stream_set_flags` are new, the kind STREAM (19), the STREAM topic (10) and `deny::STREAM` (1 << 15) are new and the VMO topic gains the trailing words `content_size` and `modified_ns`; additive, a minor bump); 27.1 since NR14 (OD425: a socket write refused for the quota or the system's budget while the receiving end holds unread bytes answers SHOULD_WAIT, where it answered QUOTA or NO_MEMORY, and the writing end's WRITABLE is low until the reader's next read; a minor bump, as the owner ruled); 27.0 since NR9, the epic's one bump (OD419, OD421: no call answers RETRY and the status -16 is deleted and never reused, so any program that named it fails to build; `channel_read` returns the reply id of a request in `a3`, `channel_read_txid` is gone, `channel_reply` is new, and `channel_reply_wait`'s record has the V2 `reply_id` word: CALL2 to CALL4; a major bump because a status was removed and calls changed); 26.0 since DL3 (OD423: a VMO child's handle has EXECUTE only if its source handle had it, where it always had it: a major bump because a handle's rights shrank; `vmo_seal` (syscall 46) and the creation policy bit `deny::MAKE_EXEC` (1 << 14) are new); 25.7 since AVR2 (OD416: `vmo_read_async` and `vmo_read_result` (syscalls 43 and 45), the read request object (kind 18), the READ_REQUEST topic (9) and the creation policy bit `deny::READ_REQUEST` are new, additive, a minor bump); 25.6 since T363 (VID6, OD406: `thread_set_sched`'s `SLACK` flag, with the thread's timer slack in `a3`, and the THREAD topic's trailing `timer_slack` word are new, additive, a minor bump; a timer's and a thread's slack have no maximum, where they were clamped to 1 ms, and a priority of 0 is allowed with `SLACK`); 25.5 since IOL6 (OD410 (5): a device domain's I/O window is the top half of Sv39x4, 2^28 pages (1 TiB) from `IO_BASE`, not 2^18 (1 GiB): a program that mapped at most 1 GiB at once to a device may now map more, and the addresses `iodomain_map` returns may be above `IO_BASE` plus 1 GiB; additive, a minor bump); 25.4 since IOL5 (OD410 (4): a device has 2048 vectors, not 256: `iodomain_grant_vector` takes an index below 2048, the interrupt window at the bottom of a domain's I/O window is 2048 pages, and the DMA part of the window starts 8 MiB above its base; additive, a minor bump); 25.3 since KLIM4 (OD407 (4): the `GROWSDOWN` flag of `process_map` and the stack-overflow fault kind are new, additive, a minor bump; `abi::user::STACK_PAGES` and `abi::spawn::MAX_STACK` are gone: the main stack is `STACK_RESERVE_PAGES` (8 MiB) of which `STACK_COMMIT_INITIAL` pages are committed, and a thread's stack has no limit but the arena's size); 25.2 since KLIM6 (OD407 (6): `channel_set_capacity` and the CHANNEL topic are new, additive, a minor bump; `MAX_MSG_HANDLES` is 253 and `MAX_QUEUED_MSGS` and `MAX_QUEUED_BYTES` are gone: the limits are the capacity, which a program reads); 25.1 since KLIM9 and KLIM3 (OD407: the MACHINE topic and the JOB topic's three trailing words are additive, a minor bump; `MAX_REGIONS` is 65,530 and the process backstop at most 2^22); 25.0 since ODL2 (the lock-class numbers of `debug_stat` 310 to 315 and 351 to 353 went down by one with the old global lock's class, and `debug_stat` 348 went: a major bump); 24.0 was IPF2's (OD366: `port_create` takes a flags word and a concurrency limit, both checked now, and a port wakes its waiters by priority, most recent first; a major bump because registers that were ignored are read and the order of wakes changed); 23.1 since IPF1 (OD364: `channel_reply_wait` is new, additive, a minor bump); 23.0 since OLF1 (the lock-class numbers of `debug_stat` 310 to 315 changed: `PROC` and `PROCS` were put into the order, a major bump); 22.1 since WOB3 (OD311: the `EDGE` flag of `port_bind`, additive, a minor bump); 22.0 since ASF3 (OD289, OD295): the PI lock word is 64 bits and 8-byte aligned, a major bump because the layout of a word every PI mutex builds changed; 21.0 since T208: `process_map_info` takes the record's size and writes a versioned record (the VMO's koid, flags, committed pages) and `process_sync_icache` is new, a major bump because the arguments and the layout of a call changed (OD272); 20.1 was OF6: the NAME topic and `object_set_name`, additive, a minor bump (OD271); 20.0 since OF4 (the futex flags word, a major bump); 19.0 since OF3: 18.1 was the timer object (OF1) and 18.2 the CPU clocks of its record, both additive, minor bumps; 19 is `port_queue`, the port's wait record of 48 bytes with a size argument and the changed meaning of a channel's WRITABLE (OF3, OD269), a major bump; the major continues the count the single number had since AC6, so the version never goes back).
  - **The rule.** A program runs only if its major **equals** the kernel's major **and** the kernel's minor is **at least** the minor the program was built against
    (`abi::version::compatible(built, running)`). The build minor is conservative: the minor the program was built against, not the lowest it needs.
  - **A minor bump is strictly additive:** new calls, new `object_get_info` topics, new trailing fields of `(ptr, size)` records, new flag bits. **Anything that changes or removes
    something is a major bump** (and resets the minor to 0). Before the freeze (FZ1) every breaking PR bumps the major, so minors matter only after it.
  - **The kernel's pair** is in the data page (word `ABI_VERSION` the major, the new last word the minor: the page's layout belongs to the major) and `sys_abi_version` returns it: `a1` the major, `a2` the minor, two
    registers and no packing, computed in user mode with no trap.
  - **A program carries the pair it was built against in an ELF note.** Section `.note.sysabi`, a standard note (`PT_NOTE`, read-only, in the program's read-only segment): the owner `"SYSABI\0"` (`abi::version::NOTE_OWNER`, a vendor-style name
    as Linux's `.note.ABI-tag` uses "GNU"; the OS has no name yet), type 1, the descriptor two little-endian `u32`, the major then the minor, 4-byte aligned (28 bytes in all). `rt` emits it once, from the constants
    (`#[used]` and `#[link_section]`), so every program linked with `rt` carries it; a program with its own `_start` (`abi-conformance`) emits it itself; the link (lld's default layout, DL2: no linker script) gathers every `SHT_NOTE` section into the `PT_NOTE`, and `.note.sysabi` is the only note a program's link keeps (no build-id). The system library is not a program and has none. `kcore::elf::abi_note(bytes)` reads it: it wants exactly one note with this owner and type and an eight-byte descriptor in the `PT_NOTE` segments, each
    segment inside the file and each note (name, descriptor and the padding to 4 after each) inside its segment, all by checked arithmetic, and it never panics on any input (INVARIANTS M7); it is separate from `elf::parse`,
    so loading the system library asks for none.
  - **The refusals.** A program with **no** note, a malformed one, or a pair that does not fit is refused at every path that makes a process from an ELF: the kernel's loader (`user::start`: `LoadError::Abi`, before
    anything is allocated), `rt::spawn` (`spawn`, `spawn_exact`, `spawn_in`, `spawn_in_exact`: `SpawnError::AbiMismatch`, before any process is created, and `map_image` for a caller that builds the process itself;
    so `init`, the launcher, the shell's spawn service and thereby `posix_spawn`, `execve` and `vfork`, `devmgr`, `netsup` and the suite all check). The launcher's reply carries it as the file-protocol status
    `ABI_MISMATCH` (-118, `FILE-STATUS.md`), and libc maps it to `ENOEXEC`. `fork` clones a process and loads no ELF, so it has no check. **There is no new syscall status:** no syscall takes an ELF (the kernel parses one only
    at boot, OS-ARCHITECTURE 9), so the refusal is a loader error and a launcher reply code. `rt`'s start-up checks too, the second line for a launcher that skipped the first: `rt_start` compares `sys_abi_version()` with the
    pair compiled into the program by the same predicate, and on a mismatch ends the program with exit code `rt::EXIT_ABI_MISMATCH` (-3003) before `app_main` runs (it prints `##PANIC user program: built for ABI M.m, the kernel is M.m`
    only if the program already holds a debug resource, which comes with its startup message, so usually it says nothing and the exit code is the signal). Tests: `abi::version`'s host tests, `kshared/tests/elf_note.rs`,
    `programs_are_refused_unless_their_abi_fits` (suite), `a_program_built_for_another_abi_is_not_started` (kernel boot), `abi-conformance`, and the build check (`kernel/build.rs` fails a build in which any embedded program
    lacks the note with exactly the pair of `abi::version`).
- **Every call that makes an object names the job it charges** (AC4, P5, OD259): a job handle with MANAGE, or 0 for the caller's own job. **Where it stands in the argument list:** the **last argument**, unless the call's
  established order puts it elsewhere: `vmo_create(bytes, job, flags)` and `vmo_create_child(vmo, offset, bytes, job, flags)` keep `job` before `flags` (the established shape, and a flags word is the last
  argument of a call that has one); the channel, socket, event, port and pager calls, which have no other argument, take it first. The exceptions that need no argument: `thread_spawn` charges the object's container
  (the target process's job), `job_create` its parent, `process_start` the first thread's process's job, the exception channels and `iodomain_grant_vector`'s interrupt the job of the object they belong to.
  The checks come in the order of P4 (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED) with `job` after the handles that come before it in the argument list, then the entry's own order; a **creation policy**
  ("Creation policies" under `job_create`; `MAKE_EXEC` is no kind: it denies no call, it takes EXECUTE and the W-and-X mappings away, DL3) that denies the kind is ACCESS_DENIED **at the point of charge**: after the handle checks and the call's own argument checks (INVALID_ARGS, NOT_SUPPORTED, BAD_STATE and the like, so a malformed call is refused as malformed whether or not the kind is denied), and before the first charge or effect, so nothing is charged and nothing made. Each entry that has such checks says where the policy comes; where it says nothing, the policy is the last refusal before the charge.
- A number no call has returns `BAD_SYSCALL` (only through `sys_raw`). Numbers are private to the build (P1) and may be reused or the table renumbered
  (owner, 2026-12-03: the ABI is not frozen until FZ1): a call that goes is deleted, with no stub and no retired entry.

### Status codes

| Name | Code | Meaning |
|---|---|---|
| OK | 0 | success |
| BAD_HANDLE | -1 | the value is not a live handle in this process (0, never issued, closed, or stale) |
| WRONG_TYPE | -2 | the handle is live but names the wrong kind of object |
| ACCESS_DENIED | -3 | the handle lacks a right the call needs, or the call would widen rights |
| INVALID_ARGS | -4 | an argument is malformed (bad pointer, bad flag, duplicate handle in a list, ...) |
| NO_MEMORY | -5 | the machine has no memory to give: the kernel cannot allocate (no frame, no room for its bookkeeping), or a system-wide backstop is reached (the object cap, the queued-data budget, the process, thread and job counts, the DMA backstop) |
| QUOTA | -15 | the caller's job, or a job above it, is at one of its limits (pages, kernel bytes, objects, threads, processes, jobs, queued IPC bytes, regions), or this process's handle table is full (OD188); since T294 also because the kernel's record of what is made is charged as kernel bytes with it: `thread_spawn` 4096 bytes (`kcore::job::THREAD_RECORD_BYTES`), `process_create` 2688 (`PROCESS_RECORD_BYTES`), a VMO object 4032 (`VMO_RECORD_BYTES`; since T305 B it pays for the VMO's family too, as a VMO made is a family made), and each region of an address space 664 (`REGION_RECORD_BYTES`, T297, OD201: `process_map`, `process_clone_region`, a thread's stack, the library `process_start` maps, and the splits `process_unmap` and `process_protect` make, given back when the region goes), beside the object body and the handle; and since T254 because a thread's kernel stack (`abi::layout::KSTACK_BYTES`, four frames) and every page-table frame (4096 bytes each, the root at `process_create` and the tables a mapping needs) are kernel bytes too. Every kernel-bytes charge is what the kernel's allocator takes for the request (its size class, 16 bytes to 2 KiB, or its whole run of frames: `kcore::job::charged_bytes`, T254), and the record figures are held by host tests that build the records with a counting allocator. So a job whose kernel-byte allowance (its own limit, or 512 bytes per page of its page limit: `job_set_limits`) is spent refuses `thread_spawn`, `process_create`, `process_map` and `vmo_create` with QUOTA though it has pages left, and a job whose pages are spent can still make threads and map. The caller can free its own memory or ask for a larger limit; with NO_MEMORY it can only back off and retry |
| SHOULD_WAIT | -6 | the operation would block and was asked not to: an empty channel or socket, a full queue or buffer, a futex word that differs, an empty fault ring. **Only** "would block" (AC6, OD261): a conflict that ends by itself is waited out inside the kernel, which makes the call again (NR9, OD419) |
| (retired) | -16 | **No status.** -16 was RETRY ("nothing changed; call again now", AC6, KW1, OD261) until ABI major 27 (NR9, OD419): no call answers it, `abi::status::Status::from_code(-16)` is `None`, and -16 is never given another meaning. A call that another call holds off (a walk over a VMO's mappings, a decommit, shrink or memory-pressure drop of the VMO, an unmap or a REPLACE of the range, a supply's source in motion) **waits for the holder, lending it its priority, and is made again by the kernel**: OD284, NR2, NR5, NR6, OD419, "Copying from and to user memory"; a `pager_supply` held off part-way waits inside the call and goes on (NR3); a page of a pager's VMO a call needed is waited for and the call made again (NR1). The kernel's remake is keyed on the need the refusal posted in the thread's own record, never on a status. The holder is itself bounded (KW1) |
| PEER_CLOSED | -7 | the other end is gone |
| BUFFER_TOO_SMALL | -8 | the caller's buffer cannot hold the result (sizes are returned) |
| TOO_BIG | -9 | a message or list is over a limit |
| BAD_STATE | -10 | the object is not in a state that allows this |
| INTERRUPTED | -14 | a blocking call that `thread_interrupt` told to stop (`object_wait`, `port_wait`, `futex_wait`, `channel_call`, `channel_call_resume`; a `process_map` with REPLACE, `process_unmap` or `process_protect` waiting for the call that holds its range, NR5); for a `channel_call` whose server had begun to read the request, the call is **kept**: its id is in `a1`, and `channel_call_resume` waits for its reply again (CALL3) |
| NOT_DELIVERED | -18 | a `channel_call` that `thread_interrupt` ended **before its server read the request**: the request was withdrawn from the server's queue, its handles are back in the slots they left, and nothing happened, so the call may be made again (CALL3, OD421) |
| CALLER_GONE | -17 | `channel_reply` named a call that is not live: it ended (timed out, was interrupted and withdrawn, or abandoned by a fifth park, by its thread's exit or by a close of its handle; its caller was killed or exited), was never read, or has its reply already. The reply's handles are **closed** and nothing is queued anywhere (CALL2, OD421) |
| NOT_SUPPORTED | -11 | valid request the kernel will not do (e.g. a channel endpoint sent over itself) |
| TIMED_OUT | -12 | a wait reached its deadline |
| BAD_SYSCALL | -13 | no such call number (through `sys_raw`) |

### Rights

A right is a bit in a handle's rights mask. A handle can hold any subset of the rights its object kind defines; rights can only be removed, never added
(INVARIANTS H3). The 32 bits are in three ranges (AC2, OD257, P3): **bits 0 to 15 are generic** (the same meaning for every kind of object), **bits 16
to 30 are per kind** (their meaning is given by the object's kind, and two kinds may use the same bit for different things), and bit 31 is `SAME`, which
is no right. The kernel tests a per-kind right only after it has checked the handle's kind (WRONG_TYPE comes before ACCESS_DENIED), and the library's
constants are typed (`abi::rights::VmoRights::COMMIT`, `ProcessRights::THREADS`, `JobRights::SET_LIMITS`, `DomainRights::IO_MAP`), so a right of one kind
cannot be named where another kind's handle is looked up.

**The generic rights** (bits 0 to 15; bits 4, 5 and 11 to 15 are free):

| Right | Bit | Allows |
|---|---|---|
| DUPLICATE | 0 | `handle_duplicate` of this handle |
| TRANSFER | 1 | sending this handle through a channel |
| READ | 2 | reading (channel messages, VMO contents) |
| WRITE | 3 | writing |
| SIGNAL | 6 | changing user signals (event) |
| WAIT | 7 | waiting on the object |
| MANAGE | 8 | the control right of the kinds that have one: thread, job (create children, processes and VMOs in it), port, pager, interrupt, resource, exception. **Not a process right** (T5, OD159, AC2): every process call has a right of its own below |
| INSPECT | 9 | reading its properties (a VMO, a process, a thread, a job, a device domain's faults; `object_get_info` topics, AC5) |
| SET_NAME | 10 | `object_set_name`: giving the object a display name (OF6; a label for dumps and tools, INVARIANTS NM1) |

**The per-kind rights** (bits 16 to 30; a bit not in the kind's list is not valid for it, and `handle_duplicate` or `handle_replace` asking for it is
ACCESS_DENIED, as for any right the source lacks):

| Kind | Right | Bit | Allows |
|---|---|---|---|
| VMO | EXECUTE | 16 | mapping executable (`process_map` with X). A child made by `vmo_create_child` has it **only if the handle it was made from had it** (DL3; the child of a handle without EXECUTE never has it). Under the creation policy `MAKE_EXEC` the handle `vmo_create` (and `pager_create_vmo`, and a LARGE VMO's) returns has none, and neither has a **writable** child charged to such a job; a read-only child of an executable VMO keeps it (it holds only bytes that are already code) |
| VMO | MAP | 17 | mapping into an address space (`process_map`) |
| VMO | RESIZE | 18 | `vmo_set_size` and `vmo_decommit` (with WRITE; T326, OD241). The handle `vmo_create` returns has it; the handle a file server gives for a file's VMO (`GetVmo`) never does, so a client cannot change the size or the committed pages of the server's file; a DMA or device VMO's handle has none (its frames are fixed; their `vmo_decommit` is ACCESS_DENIED before it could be NOT_SUPPORTED) |
| VMO | COMMIT | 19 | committing a RESERVE VMO's pages now (`vmo_commit`); the pages are charged to the VMO's creating job. Only the handle `vmo_create` returns for a RESERVE VMO has it (OD213 (6)); an ordinary VMO is committed with WRITE |
| VMO | DMA | 20 | it may be mapped into a device domain (`iodomain_map`, IOMMU-SPEC 4.1); no call reveals a physical address (IOMMU12, AC1) |
| process | START | 16 | `process_start`, and the target of `process_clone_handles` (handles are installed into a process that has not started) |
| process | MAP_INTO | 17 | changing the process's address space from outside: `process_map`, `process_unmap`, `process_protect`, and the target of `process_clone_region` |
| process | THREADS | 18 | `thread_spawn` into the process |
| process | KILL | 19 | `process_kill` (so a service can be given the power to end a process without being able to map memory into it or add threads) |
| process | SUSPEND | 20 | `process_suspend` and `process_resume` (it was KILL's before AC2: the right to end a process is no longer the right to stop it) |
| process | EXCEPTION | 21 | `process_exception_channel` |
| process | CLONE_FROM | 22 | the source of `process_clone_region` and `process_clone_handles`: the holder may have a copy of the process's regions and of its handles |
| job | KILL | 16 | `job_kill` |
| job | SET_LIMITS | 17 | `job_set_limits` (which carries the region and I/O limits), `job_set_sched`, the job of `job_set_nonpaged` and the scope job of `swap_attach`; apart from MANAGE so that making things inside a job does not allow lifting its limits |
| device domain | IO_MAP | 16 | `iodomain_map` |
| device domain | IO_UNMAP | 17 | `iodomain_unmap` |
| device domain | IO_GRANT | 18 | `iodomain_grant_vector` (IOMMU7) |
| device domain | IO_DESTROY | 19 | `iodomain_destroy` |

Every other kind (channel, socket, event, port, pager, thread, exception, interrupt, resource, debug, pressure) has no per-kind right: it holds only
generic rights, and any bit of the per-kind range is ACCESS_DENIED for it.

**The default sets** (what the call that makes the object gives): a VMO, DUPLICATE, TRANSFER, READ, WRITE, INSPECT, SET_NAME, EXECUTE, MAP and RESIZE (and COMMIT for
a RESERVE VMO, DMA for a DMA VMO; EXECUTE is left out for a VMO a job under `MAKE_EXEC` makes, DL3); a process (`process_create`, `process_start`'s parent), DUPLICATE, TRANSFER, INSPECT, SET_NAME, WAIT and every process right, and
no MANAGE; the handle `process_self` returns, DUPLICATE, INSPECT, SET_NAME, WAIT, MAP_INTO, THREADS, EXCEPTION and CLONE_FROM (not TRANSFER, KILL, SUSPEND or START);
a job, DUPLICATE, TRANSFER, MANAGE, INSPECT, SET_NAME, WAIT, KILL and SET_LIMITS; a thread, a timer, a channel end and a port (each now with INSPECT, for the NAME topic), SET_NAME as well. A device-domain handle from `iodomain_create` carries IO_MAP, IO_UNMAP, IO_GRANT,
IO_DESTROY, DUPLICATE, TRANSFER, WAIT and INSPECT (the supervisor's); the driver is given a duplicate with IO_MAP and IO_UNMAP only (IOMMU-SPEC 4.1),
which cannot be duplicated again.

**INSPECT in the defaults (AC2, with AC5's topics in mind).** INSPECT is in the default rights of every kind that `object_get_info` (AC5) gives a topic besides
the basic one: VMO (new: a file server's `GetVmo` handle may keep it or drop it, as the server chooses), process, thread and job (they had it); since OF6, channel and port
too (the NAME topic). Socket and event have no topic of their own, so they have none (the basic topic needs no right).

`SAME_RIGHTS` (bit 31) is not a right: as the `rights` argument of `handle_duplicate` or
`handle_replace` it means "the same as the source handle".

### Versioned records

A call whose argument is a record that may grow takes it as **`(ptr, size)`**, with `size` in a register of its own (Linux's `clone3` and `openat2`; AC3, P6). The calls
that do: `job_create` and `job_set_limits` (the limits record), `thread_spawn` (the spawn record), `process_start` (the start record) and `timer_set` (the timer record, OF1). The calls that stay
register-only are those whose arguments are a few scalars with a meaning of their own (`job_set_sched`, whose three values clamp, `process_map`, the `pager_*`
calls) and `channel_call`, whose fixed 56-byte record is on a measured hot path (`bench/counts.tsv`).

- **A record has versions.** The first version is the smallest record a call accepts (`min`); each later version adds fields at the end. The kernel knows the record
  up to its current size (`known`).
- **The kernel copies `size` bytes and reads them as `known`:** the first `min(size, known)` bytes are the caller's and every field past them reads as zero. **Every
  field added later is defined so that zero is the behaviour from before it existed** (a flag mask that is zero sets nothing, a limit that is zero in a field with a mask of
  its own means "not set", a handle field that is zero is "none"), so an older program's shorter record keeps working.
- **Errors, in the order the kernel finds them:** `size` below `min` or above **4096**: INVALID_ARGS, before the pointer is looked at. A bad pointer anywhere in the `size`
  bytes (not mapped, not readable, outside the user half): the status of the copy (INVALID_ARGS; NO_MEMORY and QUOTA as "Copying from and to user memory"
  gives them, OD161). **A non-zero byte at or past `known`** (a field a newer program set that this kernel cannot honour): NOT_SUPPORTED. A longer record whose extra bytes are
  all zero is accepted.
- **The whole record is copied and checked before any effect.** There is no partial success: an error changes nothing. The handle checks keep the order of P4
  (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED); where the record comes among the other checks is stated in each entry (`process_start` reads the record after the process handle,
  because the record names the bootstrap handle, which is checked after it).
- **One helper does it** for every call: `kcore::usercopy::read_versioned(ptr, size, min, known)` (`forbid(unsafe_code)`, `kcore/tests/usercopy_versioned.rs`), so the rules above are in one place and the
  tests of the helper are the tests of the convention. A change to a record is a minor ABI bump when it only adds a field and a major bump otherwise (P10).

## Design principles

Ten rules every call of this reference follows (owner-requested, AC1, 2026-12-03; KERNEL-V1-SPEC section 3, amendment of the same date, names them as the
contract's end state). Read them before adding or changing a call. Each has the invariant or check that holds it and a **status line**: "holds", or "brought
into line by ACn" (the epic `abi-coherence`, `work/AC0.md`); the ticket that brings a principle into line sets its line to "holds" in its own PR, so this
section always says what is true now.

- **P1 The contract is the system library.** Programs call the `sys_*` functions and never enter the kernel otherwise; call numbers are private to a build
  and may change. Enforced by: INVARIANTS ABI1, OD128, the library's build check, `abi-conformance`. Status: holds.
- **P2 Authority only through handles, never by identity.** No call consults who the caller is, a path or ambient state to grant access; `process_self` names
  only the caller itself and grants nothing over anything else. The root job, the root resource and the debug resource are not returned by any call: the
  kernel sends them as handles in the startup message of the processes it starts (`init`, and the test harness's programs), and everything else holds
  only what one of those gave it. Enforced by: INVARIANTS H5 and J3, `the_kernel_started_process_gets_its_roots_in_its_startup_message`,
  `a_launched_program_holds_no_root`, `abi-conformance` (the library has no `sys_job_root`, `sys_resource_root` or `sys_debug_root`). Status: holds (AC1).
- **P3 Rights only shrink, and are generic or per-kind.** Bits 0 to 15 mean the same for every kind of object; bits 16 to 30 mean something per kind and are
  checked only after the kind (the typed per-kind constants and the kind-first lookups); bit 31 is SAME. Enforced by: INVARIANTS H3, `kcore/tests/rights_kinds.rs`,
  `ksys/tests/rights_table.rs`, `rights_are_generic_or_of_the_kind`. Status: holds (AC2).
- **P4 One call shape.** A call is `<object>_<verb>(handle, ...)`: the first argument is the object acted on and the proof of authority (for a creating call,
  the object it is made from or in). The handle checks come in the order BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED; every other check's place is stated in the
  entry. A call does everything it says or changes nothing. The calls on no object are the named exceptions: `futex_*`, `thread_yield`, `process_exit`,
  `clock_get`, `abi_version`. Enforced by: `syscall-tests.tsv`, `abi-conformance`, INVARIANTS M6, OD161. Status: holds (AC4 states the position of the `job` argument of a creating call: "ABI" above).
- **P5 Every creating call names the job it charges** (0: the caller's own), and a job may forbid whole kinds of object to itself and everything below it.
  Enforced by: INVARIANTS J1, J5 and J10 (the kind is carried by the charge, T329), `kcore/tests/job_policy.rs`, `every_creating_call_names_its_payer_and_a_denied_kind_charges_nothing` and `every_creating_call_is_refused_by_a_job_that_denies_its_kind` (`ksys/tests/create_calls.rs`), `every_creating_call_names_its_payer`, `a_job_policy_denies_a_kind_to_the_job_and_below` and `creating_calls_at_a_job_limit_are_quota` (suite). Status: holds (AC4, T329).
- **P6 Records that may grow are versioned `(ptr, size)` records**: a shorter record is zero-extended, a non-zero tail the kernel does not know is
  NOT_SUPPORTED, a size below the minimum or above 4096 is INVALID_ARGS. Enforced by: `kcore/tests/usercopy_versioned.rs` and the `ksys` tests of each converted call, `versioned_records_accept_short_and_refuse_unknown_tails` (suite), `abi-conformance`. Status: holds (AC3).
- **P7 One introspection call.** `object_get_info(handle, topic, ...)` with topics per kind and one rights rule: INSPECT, except the basic topic, which needs
  no right. Enforced by: INVARIANTS H8, `ksys/tests/info_calls.rs` (every kind and topic), `object_get_info_topics` (suite), `abi-conformance` (the loop over
  kinds and topics; the library has none of the six calls it replaced) and `syscall-tests.tsv`. Status: holds (AC5).
- **P8 Bounded work per call.** Every call finishes in bounded work between preemption points, or is restartable at defined points. A call that a concurrent call can invalidate waits for it inside the kernel and is
  made again (NR9, OD419: no status says "call again", -16 is retired); SHOULD_WAIT means only "would block". Enforced by: KW1, `scripts/check_docs.py` (`check_work_classes`: a work
  class for every call), the preemption-point count in the suite (`debug_stat` 300, one `<call>_takes_windows_in_slices` test per sliced class). Status:
  holds (AC6, AC7).
- **P9 One readiness mechanism.** An object's readiness is its signal word, waited on with `object_wait` or a port. The only other blocking calls are the
  futex calls (a memory word, not an object) and `channel_call` (a request and its reply). Enforced by: INVARIANTS C3, C3b and PK1. Status: holds.
- **P10 Versioned by major and minor; a minor is additive.** A program runs only on the same major and a kernel whose minor is at least the one it was built
  against; it carries the pair in an ELF note, and the loaders refuse a mismatch or a missing note. Until the freeze every breaking change bumps the major.
  Enforced by: `abi::version::compatible`'s host test (every combination around the boundaries), the build check (`kernel/build.rs`: every program carries the note with this build's pair),
  `kshared/tests/elf_note.rs`, and the suite's `programs_are_refused_unless_their_abi_fits`. Status: holds.

## Limits

A process holds as many handles as its job's object quota and memory allow (up to 2^24 - 1; there is no fixed `MAX_HANDLES`); `MAX_MSG_BYTES`
65536 and `MAX_MSG_HANDLES` 253 per message; a channel end's inbound queue holds `CHANNEL_CAPACITY_DEFAULT` 212,992 bytes of message cost (a message's bytes, a fixed overhead and 24 bytes a handle: what the receiving job is charged), which the reader sets with `channel_set_capacity` (no maximum of its own: the job's IPC bytes and the machine's backstop bound what is queued; there is no count of messages); `MAX_PHYSICAL_PAGES`
16,384 pages of one `vmo_create_physical` and `MAX_PAGER_RANGE_PAGES` 16,384 pages of one pager range call (KW1, AC7: each is walked in one section); `process_clone_handles` has no limit on the size of the table it copies (OD407 (5): the slots go over in slices of 256, a preemption point between two); `MAX_REGIONS` 65,530 regions per address space (Linux's `vm.max_map_count`; the records are charged to the job's kernel bytes, which refuse first) as the hard backstop, which a job's region quota (a field of the limits record: `job_create`, `job_set_limits`) lowers;
there is no per-process thread constant (the job's thread level and the system-wide user-thread backstop bound the threads). The system-wide **backstops** are derived from the RAM the machine has (PL8, KERNEL-V1-SPEC 2.5) and are
never below the figures these constants had (16384 objects, 2 MiB of queued IPC bytes, 64 processes, 4096 user threads, 1024 DMA pages):
kernel objects alive at once, RAM / 4096 (creating more is NO_MEMORY; the job slots, a table of chunks of 64 made on demand, are at most this too, KLIM1); the job tree's depth, 16 levels (the root is level 1; a deeper `job_create` is NO_MEMORY); queued channel and socket data (message bytes, headers, queued
handles, port bindings), RAM / 32; processes, RAM / 1 MiB, at most 2^22 (Linux's `PID_MAX_LIMIT`; KLIM3), never below 64 (256 at the suite's 256 MiB, 4096 at 4 GiB: no call takes every process's address space, so the figure is not held to what one hart may lock, T335); user threads, RAM / 64 KiB
(**no second ceiling since OD293: the window is sized at boot to hold a 32 KiB slot for every user thread the backstop allows, plus a part of its own for the kernel's threads (OD294: the boot hart's idle thread, the boot program, the serial bridge and the collector (KSC6), and in a test kernel the self-tests' threads), so the backstop is the limit: a user thread's stack counts against it until its thread is reaped, so the threads that live and those that ended and are not reaped yet never pass it (`thread_spawn` and `process_start` answer NO_MEMORY, nothing done), and no user pattern can take a kernel thread's slot; its base and size are boot-time values of the kernel, placed by KASLR, not constants of the ABI**); pages held by DMA VMOs, RAM / 16. A test reads them through `debug_stat` 120 to 124. They sit behind the job quotas,
which a program meets first.

These keep the kernel from panicking and from running out of heap (OD50; the heap's frames are charged against the commit, T255 and T271, so the caps also bound it); they are
not per-process limits. A real bound needs per-job quotas (work items Q-OS9
and T1). Per-job limits exist since S4.5 (processes, threads, memory pages, child jobs, objects and queued IPC
bytes, enforced through the job tree: OD54-OD59), and every program the launcher starts runs in a job of its own;
the system-wide caps above remain as the safety net for the kernel's own memory (kernel stacks, page tables and the kernel heap
the records of a job's threads, processes, VMOs, regions and objects hold are charged to the job as kernel bytes since T254; the
heap's own bookkeeping and the global structures are not). Stated plainly so nobody relies on more than this.

The syscall layer must reject `nbytes > MAX_MSG_BYTES` and `nhandles > MAX_MSG_HANDLES`
with TOO_BIG *before* copying anything from user memory, so a user-chosen length never
drives unbounded work.

## User address space and process start (S3b)

User addresses are the Sv39 lower half, `0x0000_0000_0000_1000` up to (not including)
`0x0000_0040_0000_0000`; page 0 is never mapped. A process starts with `sp` at
`0x0000_0020_0000_0000`, a main stack of 8 MiB (`abi::user::STACK_RESERVE_PAGES`) mapped below it as a
RESERVE VMO with `GROWSDOWN` (KLIM4, OD407 (4)): its top `STACK_COMMIT_INITIAL` (64) pages are committed and the rest is
committed by the fault that touches it, 16 pages at a time and charged to the VMO's job ("Copying from and to user memory"), an unmapped guard page under that, `a0 = 0`, and every other
register 0. The program image is a static ELF64 for RISC-V (`ET_EXEC`, little endian,
one `PT_LOAD` per segment): segments become lazily committed memory objects mapped with
their own permissions (R, RW or RX; a segment that is both writable and executable is
refused, INVARIANTS M2); `PT_GNU_STACK` asking for an executable stack is refused. The
kernel half of the address space is shared by every process and is not reachable from
user mode (no U bit).

The kernel half's top-level page-table slots are fixed once the first process exists (a
process copies them when it is created); the kernel never creates or frees one afterwards
(OD41), and refuses to start a process if one changed.

A user thread that faults on an address no region covers, on a permission its region
does not give, or that executes an illegal instruction, ends its process (exit code
`-1000 - kind`, where `kind` is one of `abi::arch::fault`: 1 PAGE_FAULT, 2 ILLEGAL, 3 BREAKPOINT, 4 MISALIGNED,
5 ACCESS, 6 PAGER, 7 STACK_OVERFLOW (KLIM4: the main stack's growth was refused, QUOTA or NO_MEMORY; no other fault is this kind); every page fault is kind 1 whatever the access); the kernel never trusts a user fault.

## The functions: arguments and results

`sys_<call>(a0..a5)`: results `a0` = status, `a1`, `a2` = values. The calls below the table that are not in it (`clock_get` and `abi_version` are computed in user mode, no kernel entry, and `port_wait` is the library's wrapper of `port_wait_many`) are in the library all the same: they have no kernel number.

**The kernel's own shapes of `clock_get` and `port_wait` are gone** (OD158 (3), T313): `sys_clock_get` reads the clock from the data page with no kernel
entry (the library's build refuses one with an `ecall`), and `sys_port_wait` is a wrapper that makes one `port_wait_many` call for a record of one and
returns its key and observed signals (the errors are `port_wait_many`'s; on an error both values are 0; it asks for the 16-byte record, so a user packet at the head of the port stays queued and it answers BUFFER_TOO_SMALL). The two have no number in `abi::syscall::TABLE` (AC1): the library exports them as functions of its own, as it does `sys_abi_version`, and the
kernel answers every number it does not know BAD_SYSCALL (`debug_stat` 131 counts those refusals, so a library clock that trapped would move it).

**The data page** (the library's read-only page, `libsys::page`): the ABI major (word 0) and minor (word 9, the last), the clock's conversion (`time_mult`, `time_shift`, `time_base`), the
page size, the cache-block sizes and `harts_online`. The block sizes are the device tree's `riscv,cbom-block-size` and `riscv,cboz-block-size`, which every
hart must have and agree on, or the boot stops (OD158 (4)). `harts_online` is live: the kernel stores it each time a hart goes offline or comes back
(`hart_set_online`), one aligned word, so a reader sees the old count or the new one (INVARIANTS HT1). Tests: `the_system_library_is_in_every_process`
(the block sizes against what one `cbo.zero` clears), `hart_calls_need_the_resource_and_take_harts_offline_and_back` (the word at each step),
`the_library_clock_makes_no_kernel_entry`.

| Call | Arguments | Results | Work (KW1) |
|---|---|---|---|
| channel_call | `a0` channel, `a1` args pointer | `a1` nbytes, `a2` nhandles | capped(MAX_MSG_BYTES, MAX_MSG_HANDLES) + sliced(bytes, 16384) + blocking(the reply, a page a pager owes) |
| channel_call_resume | `a0` channel, `a1` id, `a2` args pointer | `a1` nbytes, `a2` nhandles | capped(MAX_MSG_BYTES, MAX_MSG_HANDLES) + sliced(bytes, 16384) + blocking(the reply, a page a pager owes) |
| channel_create | `a0` job (0: the caller's) | `a1`, `a2` the two handles | capped(objects) + sliced(objects, 256) |
| channel_reply_wait | `a0` args pointer, `a1` args size | `a1` packets written, `a2` 1 if the message was sent (else 0) | capped(MAX_MSG_BYTES, MAX_MSG_HANDLES, PORT_PACKETS_MAX, queued bytes) + sliced(bytes, 16384) + blocking(the port, a page a pager owes) + capped(EXC_QUEUE_MSGS) + sliced(waiters, 16) |
| channel_set_capacity | `a0` channel, `a1` bytes |  | const |
| channel_read | `a0` channel, `a1` bytes buf, `a2` max_bytes, `a3` handles buf, `a4` max_handles | `a1` nbytes, `a2` nhandles (set on OK and on BUFFER_TOO_SMALL), `a3` reply id (OK only; 0 for a plain message) | capped(MAX_MSG_BYTES, MAX_MSG_HANDLES, harts, queued bytes) + sliced(bytes, 16384) + blocking(a page a pager owes) + capped(EXC_QUEUE_MSGS) + sliced(waiters, 16) |
| channel_reply | `a0` channel, `a1` reply id, `a2` bytes, `a3` nbytes, `a4` handles, `a5` nhandles |  | capped(MAX_MSG_BYTES, MAX_MSG_HANDLES, queued bytes) + sliced(bytes, 16384) + blocking(a page a pager owes) |
| channel_write | `a0` channel, `a1` bytes, `a2` nbytes, `a3` handles, `a4` nhandles |  | capped(MAX_MSG_BYTES, MAX_MSG_HANDLES, queued bytes) + sliced(bytes, 16384) + blocking(a page a pager owes) |
| clock_get |  | `a1` nanoseconds since boot (computed by the library; the kernel answers the number BAD_SYSCALL) | const |
| debug_stat | `a0` debug (INSPECT), `a1` which, `a2`/`a3` for some selectors | `a1` the kernel counter or the selector's answer | capped(objects, frames, processes, user threads) + sliced(readings, 1) |
| debug_write | `a0` debug (WRITE), `a1` ptr, `a2` len |  | capped(4096 bytes) + blocking(a page a pager owes) |
| event_create | `a0` job (0: the caller's) | `a1` handle | capped(objects) + sliced(objects, 256) |
| event_signal | `a0` event, `a1` clear, `a2` set |  | capped(user threads, queued bytes) |
| exception_resume | `a0` exception (MANAGE), `a1` how |  | capped(jobs, objects) + sliced(threads, 16) |
| futex_lock_pi | `a0` address, `a1` deadline, `a2` flags |  | capped(user threads) + sliced(swaps lost to other threads, 16) + blocking(the lock, a page a pager owes) |
| futex_requeue | `a0` address 1, `a1` address 2, `a2` wake, `a3` requeue, `a4` expected, `a5` flags | `a1` woken, `a2` requeued | capped(user threads) + blocking(a page a pager owes) |
| futex_unlock_pi | `a0` address, `a1` flags |  | capped(user threads) + sliced(swaps lost to other threads, 16) + blocking(a page a pager owes) |
| futex_wait | `a0` address, `a1` expected, `a2` deadline, `a3` flags, `a4` bitset |  | capped(user threads) + blocking(the word, a page a pager owes) |
| futex_wake | `a0` address, `a1` count, `a2` flags, `a3` bitset | `a1` woken | capped(user threads) |
| handle_close | `a0` handle |  | sliced(references, 256) + capped(objects, queued bytes) + sliced(vectors, 64) + sliced(waiters, 16) |
| handle_duplicate | `a0` handle, `a1` rights | `a1` new handle | const |
| handle_replace | `a0` handle, `a1` rights | `a1` new handle | capped(queued bytes) |
| hart_info | `a0` resource, `a1` hart index | `a1` state | const |
| hart_set_online | `a0` resource, `a1` hart index, `a2` 1 online or 0 offline |  | capped(user threads, IMSIC identities) + blocking(the hart's drain) |
| interrupt_ack | `a0` interrupt | `a1` claims so far | capped(IMSIC identities) + blocking(the IOMMU's fence) |
| interrupt_create | `a0` resource, `a1` source, `a2` job (0: the caller's) | `a1` handle | capped(objects, IMSIC identities) + sliced(objects, 256) |
| job_create | `a0` parent job (MANAGE; the job charged), `a1` pointer to the limits record, `a2` its size in bytes (64 to 4096) | `a1` handle | capped(jobs, objects) |
| job_exception_channel | `a0` job (MANAGE) | `a1` channel | capped(user threads, jobs) |
| job_kill | `a0` job, `a1` exit code |  | sliced(processes, 1) + sliced(threads, 16) + sliced(handles, 256) |
| job_set_limits | `a0` job (SET_LIMITS), `a1` pointer to the limits record, `a2` its size in bytes (64 to 4096) |  | const |
| job_set_sched | `a0` job, `a1` max_prio 1-63, `a2` rt_budget ns per 100 ms, `a3` cpu_weight 1-65536 |  | sliced(jobs, 256) + sliced(threads, 16) |
| memory_pressure_create | `a0` resource (MANAGE), `a1` job (0: the caller's) | `a1` handle | const |
| resource_swap | `a0` root resource (MANAGE), `a1` job (0: the caller's) | `a1` handle | const |
| job_set_nonpaged | `a0` swap resource (MANAGE), `a1` job (SET_LIMITS) |  | const |
| swap_attach | `a0` swap resource (MANAGE), `a1` pager (MANAGE), `a2` window VMO (READ, WRITE), `a3` window pages, `a4` slots, `a5` scope job or 0 |  | capped(WINDOW_MAX, objects) |
| swap_done | `a0` pager (MANAGE), `a1` window index, `a2` status |  | const + capped(window) + capped(AREAS) |
| object_get_info | `a0` handle (0: the calling thread, THREAD only), `a1` topic, `a2` buffer, `a3` its size in bytes | `a1` actual (bytes written), `a2` avail (the record's size) | capped(user threads, jobs, objects) |
| object_set_name | `a0` handle (0: the calling thread; SET_NAME), `a1` name pointer, `a2` its length in bytes (0 to 32) |  | const |
| object_signals | `a0` handle | `a1` the signal word | capped(queued bytes) |
| object_wait | `a0` handle, `a1` mask, `a2` deadline | `a1` observed signals | capped(queued bytes) + blocking(the signals) |
| pager_create | `a0` job (0: the caller's) | `a1` pager, `a2` the user end of its request channel | const |
| pager_create_vmo | `a0` pager (MANAGE), `a1` key, `a2` bytes, `a3` flags (RESIZABLE, FILE or 0), `a4` job (0: the caller's) | `a1` VMO | const |
| pager_fail | `a0` pager (MANAGE), `a1` VMO, `a2` offset, `a3` length, `a4` status |  | capped(MAX_PAGER_RANGE_PAGES, user threads) |
| pager_fail_grant | `a0` pager (MANAGE), `a1` file VMO, `a2` offset, `a3` length, `a4` status |  | capped(user threads) |
| pager_attach_grants | `a0` pager (MANAGE), `a1` file VMO (RESIZE), `a2` key |  | const |
| pager_grant | `a0` pager (MANAGE), `a1` file VMO, `a2` offset, `a3` length | `a1` the new limit | capped(waiters ended, user threads) |
| pager_revoke | `a0` pager (MANAGE), `a1` file VMO, `a2` offset | `a1` the new limit | const |
| pager_query_dirty | `a0` pager (MANAGE), `a1` VMO, `a2` offset, `a3` length, `a4` buffer, `a5` entries | `a1` actual, `a2` avail | capped(MAX_PAGER_RANGE_PAGES, MAX_DIRTY_RANGES) + blocking(a page a pager owes) |
| pager_supply | `a0` pager (MANAGE), `a1` VMO, `a2` offset, `a3` length, `a4` source VMO (WRITE), `a5` source offset |  | capped(MAX_PAGER_RANGE_PAGES, regions, FAMILY_MAX_VMOS) + sliced(mappings, 1) + blocking(a decommit, shrink, walk or drop holding the VMO: before the first page moves the kernel remakes the call, after it the call waits inside for the holder and goes on) |
| pager_writeback_begin | `a0` pager (MANAGE), `a1` VMO, `a2` offset, `a3` length | `a1` pages in transit | capped(MAX_PAGER_RANGE_PAGES, regions, FAMILY_MAX_VMOS) + sliced(mappings, 1) + blocking(a decommit or shrink holding the VMO) |
| pager_writeback_done | `a0` pager (MANAGE), `a1` VMO, `a2` offset, `a3` length | `a1` pages made clean | capped(MAX_PAGER_RANGE_PAGES) |
| port_bind | `a0` port, `a1` object, `a2` mask, `a3` key, `a4` flags |  | capped(queued bytes, objects) |
| port_create | `a0` job (0: the caller's), `a1` flags, `a2` limit | `a1` handle | capped(objects) + sliced(objects, 256) |
| port_queue | `a0` port, `a1` key, `a2` to `a5` payload (four words, 32 bytes) |  | capped(queued bytes) |
| port_rearm | `a0` port, `a1` key |  | capped(queued bytes) |
| port_unbind | `a0` port, `a1` key |  | capped(queued bytes) |
| port_wait | `a0` port, `a1` deadline | `a1` key, `a2` observed (a library wrapper of `port_wait_many`; the kernel answers the number BAD_SYSCALL) | capped(queued bytes) + blocking(the port) |
| port_wait_many | `a0` port, `a1` buffer, `a2` capacity, `a3` deadline, `a4` record size | `a1` count | capped(PORT_PACKETS_MAX, queued bytes) + blocking(the port, a page a pager owes) |
| process_clone_region | `a0` source process (CLONE_FROM), `a1` target process (MAP_INTO), `a2` vaddr, `a3` mode |  | sliced(pages, 32768) + capped(regions, frames, FAMILY_MAX_VMOS) + sliced(mappings, 1) + blocking(a decommit or shrink holding the VMO; a SNAPSHOT whose source changes during the call is attached the way that applies; one that meets a holder waits for it and is made again; a range in the target that a REPLACE reserves, NR6) |
| process_clone_handles | `a0` source process (CLONE_FROM), `a1` target process (START) |  | sliced(slots, 16384) + sliced(slots, 256) |
| process_create |  | `a1` handle | capped(processes, jobs, objects) |
| process_exception_channel | `a0` process (EXCEPTION) | `a1` channel | capped(user threads, jobs) |
| process_exit | `a0` code | does not return | sliced(threads, 16) + sliced(handles, 256) + sliced(pages, 64) |
| process_kill | `a0` process (KILL), `a1` code |  | sliced(handles, 256) + sliced(pages, 64) + sliced(threads, 16) |
| process_map | `a0` process (MAP_INTO), `a1` vmo (MAP, READ; WRITE, EXECUTE), `a2` vaddr (0 with ANYWHERE), `a3` vmo_offset, `a4` length, `a5` flags (R 1, W 2, X 4, ANYWHERE 8, REPLACE 16, GROWSDOWN 32) | `a1` the address, for ANYWHERE | sliced(pages, 32768) + sliced(entries, 2048) + capped(regions, frames, REPLACE_MAX_OLD) + blocking(an unmap or a REPLACE holding the range, a REPLACE reserving it, a decommit or shrink holding the VMO) |
| process_map_info | `a0` process (INSPECT), `a1` vaddr, `a2` buffer, `a3` its size in bytes (8 to 4096) | `a1` the next mapping's base, or 0; `a2` bytes written | const + sliced(leaves, 64) |
| process_protect | `a0` process (MAP_INTO), `a1` vaddr, `a2` length, `a3` flags |  | sliced(entries, 2048) + capped(regions) + blocking(a REPLACE holding the range) |
| process_resume | `a0` process (SUSPEND) |  | sliced(threads, 16) |
| process_self |  | `a1` handle | const |
| process_start | `a0` process (START), `a1` pointer to the start record (`entry`, `sp`, `bootstrap` channel (0 with NO_BOOTSTRAP), `arg`, `features`), `a2` its size in bytes (40 to 4096) |  | capped(processes, jobs) |
| process_suspend | `a0` process (SUSPEND) |  | capped(harts) |
| process_sync_icache | `a0` process (MAP_INTO), `a1` vaddr, `a2` length |  | const |
| process_unmap | `a0` process (MAP_INTO), `a1` vaddr, `a2` length |  | sliced(entries, 2048) + sliced(pages, 32768) + capped(regions) + blocking(an unmap or a REPLACE holding the range) |
| resource_dtb | `a0` resource, `a1` job (0: the caller's) | `a1` handle, `a2` length | capped(objects) |
| socket_create | `a0` job (0: the caller's) | `a1`, `a2` the two handles | capped(objects) + sliced(objects, 256) |
| socket_read | `a0` socket, `a1` buffer, `a2` max | `a1` read | capped(SOCKET_BUFFER) + sliced(bytes, 16384) + blocking(a page a pager owes) |
| socket_shutdown | `a0` socket |  | capped(user threads, queued bytes) |
| socket_write | `a0` socket, `a1` bytes, `a2` length | `a1` written | capped(SOCKET_BUFFER, queued bytes) + sliced(bytes, 16384) + blocking(a page a pager owes) |
| system_set_placement | `a0` resource, `a1` policy |  | const |
| system_suspend | `a0` resource |  | const |
| thread_exit | `a0` code | does not return | sliced(handles, 256) + sliced(pages, 64) + sliced(stack tables, 64) + sliced(stack pages, 64) |
| thread_interrupt | `a0` thread (MANAGE) |  | const |
| thread_read_state | `a0` thread (MANAGE), `a1` kind, `a2` buffer, `a3` length |  | capped(the register file) |
| thread_resume | `a0` thread (MANAGE) |  | const |
| thread_set_sched | `a0` thread (0: the caller), `a1` priority 1-63 (0 with SLACK: keep it), `a2` flags (1 round robin, 2 SLACK), `a3` the timer slack in ns (read only with SLACK; `u64::MAX` refused, 0 the slack it was made with) |  | capped(user threads) |
| thread_spawn | `a0` process (THREADS), `a1` pointer to the spawn record, `a2` its size in bytes (56 to 4096) | `a1` handle (0 if detached), `a2` tid | capped(regions, user threads, processes, jobs) + sliced(stack tables, 64) |
| thread_suspend | `a0` thread (MANAGE) |  | const |
| thread_write_state | `a0` thread (MANAGE), `a1` kind, `a2` buffer, `a3` length |  | capped(the register file) |
| thread_yield |  |  | const |
| timer_cancel | `a0` timer (SET) |  | const |
| timer_create | `a0` job (0: the caller's) | `a1` handle | capped(objects) + sliced(objects, 256) |
| timer_set | `a0` timer (SET), `a1` record pointer, `a2` its size in bytes (40 to 4096) |  | capped(4096 record bytes) + blocking(a page a pager owes) |
| timer_take | `a0` timer (SET) | `a1` expirations | const |
| vmo_commit | `a0` vmo, `a1` offset, `a2` length |  | capped(MAX_COMMIT_PAGES) + blocking(a page a pager owes) |
| vmo_create | `a0` bytes, `a1` job (0: the caller's), `a2` flags | `a1` handle | capped(objects) + sliced(blocks, 1) |
| vmo_create_child | `a0` vmo, `a1` offset, `a2` bytes, `a3` job (0: the caller's), `a4` flags | `a1` handle | capped(frames, regions, FAMILY_MAX_VMOS) + sliced(mappings, 1) + blocking(a decommit or shrink holding the VMO; a SNAPSHOT whose source changes during the call is attached the way that applies; one that meets a holder waits for it and is made again) |
| vmo_create_dma_in | `a0` resource, `a1` pages, `a2` job (0: the caller's) | `a1` handle | capped(DMA pages) + sliced(pages, 64) |
| iodomain_create | `a0` resource, `a1` device id, `a2` job (0: the caller's) | `a1` handle | sliced(records, 64) + blocking(the IOMMU's fence; the device worker's completion when a destruction on the device, or any destruction when memory is short, is unfinished) |
| iodomain_map | `a0` domain, `a1` vmo, `a2` vmo offset, `a3` pages, `a4` access (1 READ, 2 WRITE) | `a1` I/O address | capped(DMA pages) + sliced(pages, 64) + blocking(the IOMMU's fence) |
| iodomain_unmap | `a0` domain, `a1` I/O address, `a2` pages |  | capped(DMA pages) + sliced(pages, 64) + blocking(the IOMMU's fence) |
| iodomain_destroy | `a0` domain |  | sliced(vectors, 64) + sliced(pages, 64) + blocking(the IOMMU's fence) |
| iodomain_fault_read | `a0` domain | `a1` cause \| direction << 16 \| dropped << 32, `a2` I/O address | const |
| iodomain_grant_vector | `a0` domain, `a1` vector index | `a1` interrupt handle, `a2` MSI-X address (the data word is `abi::iodomain::MSI_DATA`, 1) | blocking(the IOMMU's fence; the device worker's completion when a refusal waits for vectors being given back) |
| interrupt_deliver_here | `a0` interrupt |  | blocking(the IOMMU's fence) |
| vmo_create_physical | `a0` resource, `a1` physical address, `a2` bytes, `a3` job (0: the caller's) | `a1` handle | capped(MAX_PHYSICAL_PAGES) |
| vmo_decommit | `a0` vmo, `a1` offset, `a2` length |  | sliced(pages, 64) + capped(processes, regions, FAMILY_MAX_VMOS) + capped(AREAS, window pages) + sliced(waiters, 64) + blocking(a decommit or shrink holding the VMO) |
| vmo_read | `a0` vmo, `a1` offset, `a2` buffer, `a3` length |  | capped(MAX_MSG_BYTES) + blocking(a page a pager owes) |
| vmo_read_async | `a0` vmo, `a1` offset, `a2` length, `a3` job (0: the caller's) | `a1` handle (a read request) | capped(MAX_MSG_BYTES) + sliced(pages, 64) |
| vmo_read_result | `a0` request, `a1` buffer, `a2` capacity | `a1` outcome, `a2` bytes copied | capped(MAX_MSG_BYTES) |
| stream_create | `a0` vmo, `a1` flags, `a2` seek offset, `a3` job (0: the caller's) | `a1` handle (a stream) | const |
| stream_readv | `a0` stream (READ), `a1` record, `a2` record size (32) | `a1` bytes read | capped(64 KiB a section, 1,024 buffers) + sliced(pages, 17) + blocking(the stream's seek hold; a page a pager owes of the buffers' or the file's) |
| stream_seek | `a0` stream, `a1` whence, `a2` offset (signed) | `a1` position | const |
| stream_set_flags | `a0` stream, `a1` flags (APPEND or 0) |  | const |
| stream_writev | `a0` stream (WRITE), `a1` record, `a2` record size (32) | `a1` bytes written | capped(64 KiB a section, 1,024 buffers) + sliced(pages, 17) + blocking(the stream's seek hold, the file's append hold; a page a pager owes of the buffers' or the file's) |
| vmo_seal | `a0` vmo (WRITE) |  | sliced(mappings, 1) + capped(processes, regions, FAMILY_MAX_VMOS) + blocking(a decommit or shrink holding the VMO) |
| vmo_create_view | `a0` vmo (DUPLICATE), `a1` rights (`Rights::SAME` or a subset of the handle's), `a2` job | `a1` the view | const |
| vmo_set_content_size | `a0` vmo (RESIZE), `a1` bytes |  | sliced(pages, 17) + capped(processes, regions, FAMILY_MAX_VMOS) + blocking(a page of the old end out on swap) |
| vmo_set_size | `a0` vmo, `a1` bytes |  | sliced(pages, 64) + capped(processes, regions, FAMILY_MAX_VMOS) + capped(AREAS, window pages) + sliced(waiters, 64) + blocking(a decommit or shrink holding the VMO) |
| vmo_write | `a0` vmo, `a1` offset, `a2` buffer, `a3` length |  | capped(MAX_MSG_BYTES) + blocking(a page a pager owes) |
| abi_version | | `a1` the ABI major (18), `a2` the ABI minor (0), read from the data page | const |

A handles array is `nhandles` 64-bit values (8 bytes each, little endian); a handles buffer receives that many.

### Execution model of a syscall (KW1)

A syscall runs on the calling thread's kernel stack with interrupts off. **There is no global lock** (ODL1, ODL2): no call, trap, interrupt or kernel thread is
serialised with all others. A call's work is a series of **critical sections**, each under the locks of the structures it touches (a handle table's `HT`, an
object's `OBJ`, an address space's `AS`, the memory locks: INVARIANTS, the lock order), with **no lock held between two of them**. A section takes the answer of
what it changed (the threads whose waits it satisfied, from the objects' observer lists, C3b) and, with its locks let go, wakes them as one batch, and is a
switch point for the switch the wakes asked for (X7). It takes no interrupt: it is not a preemption point.

**Administrative calls** (OD330 (2), exception 4 of SCHED-SMP-SPEC's amendment of 2026-12-06 (e): they may take a lock with one instance, listed row by row in
`docs/reference/LOCK-ALLOW.md`): `job_create`, `job_set_limits`, `job_set_sched`, `job_kill`, `system_set_placement`, `hart_set_online`, `hart_info`,
`system_suspend`, the two exception-channel calls, `thread_read_state` and `thread_write_state`, `debug_write` and `debug_stat`, and a driver's DMA setup
(`vmo_create_dma_in` and `iodomain_create`, whose contiguous allocations may keep the leaf frame allocator's lock). Every other call is steady state: it takes
locks with one instance only in a per-hart cache's refill or drain, or where LOCK-ALLOW.md has a row saying why.

**Preemption points.** There are two: `irq::window()` (T206: between two sections, with no lock held, interrupts are taken for a moment; a trap taken
there only records `need_resched`, and the window's own switch point makes the switch, X7) and the return to user mode. `debug_stat` 300 reads how many
windows the calling thread's last call passed (AC6).

**The hot calls (OSP4 part 3, OD321, INVARIANTS HOT1).** `channel_write`, `channel_read`, `channel_reply`, `channel_call`, `channel_reply_wait`, `socket_write`,
`socket_read`, `socket_shutdown`, `event_signal`, `port_queue`, `port_wait_many` and `object_wait` are taken by the trap's quiet path with no lock over the whole kernel: the caller's handle table under its own `HT`, each object under its own `OBJ` (and a port's `PORTQ`), the bytes copied in before and out
after those locks, the wakes made after them, a wait registered under its object's lock and slept with no lock. Whenever the quiet path cannot finish a
call as the full path would (the return is not quiet, the thread is not yet an observer, a copy fails, an allocation would be needed under a lock), it
changes nothing and the full path makes the call from the start, so the results, the order of errors and the blocking points are the same either way; a
`channel_call` whose request was queued is finished by the full path's reply half, and a `channel_reply_wait` whose message was queued by the full path's wait alone (neither is sent twice). The quiet path's own return switches threads
with no lock when a wake asked for it. On the quiet path a read's bytes and a `port_wait_many`'s records are copied out with no lock held (a read's
handle numbers under the caller's table alone); on the full path a big read's bytes are, and a poll's records are written holding no handle table. A
process marked, or a thread interrupted, during a hot read's copy sends the read to the full path with the message put back. Since OSP5 item 5,
`channel_create`, `event_create`, `port_create`, `timer_create`, `vmo_create` (not LARGE, not physical) and `handle_close` are hot too: a creation the
quiet path cannot make exactly as the full path would (memory pressure, the table, the job's policy or quota, the registry's room, the collector's
trigger) changes nothing and is made by the full path, so its errors and their order are the full path's; a close under memory pressure (a level
other than NORMAL) is the full path's too, whose section runs the collector's pressure trigger for it as for any call; otherwise a close removes the handle and destroys a
simple object (the last reference, no handles queued in it, no close watch, no observer registration, not a CPU-clock timer) itself, and hands any
other last release to the full path in the same call. Since OSP7 `timer_set` on the monotonic clock is hot too (its record copied in before any lock;
a record the full path would refuse, a CPU clock, a subject, or a timer on a CPU clock now, is the full path's, with its errors in its order).

**The way in and out of every call (OSP7, OD325, INVARIANTS K6).** No call, hot or full, takes a lock to enter or to leave the kernel in the steady
state: the trap entry saves the user's FP and vector state in place, and the return to user mode switches if a wake asked for it and reinstalls the
thread's space from its own record, comparing its process's attention word. Each call takes the locks of the structures it touches. Timer expiries and device interrupts wake their waiters under the timer's or the interrupt object's own
`OBJ`.

**KW1 (INVARIANTS, AC6, OD261): every call does a bounded amount of work between two preemption points, bounded by a kernel constant, not by an
argument.** A kernel constant is a fixed limit (an `abi::limits` constant or a kernel one, such as `MAX_MSG_BYTES`, `RANGE_STEP` or `TABLE_CHUNK_PAGES`)
or a system-wide figure the boot fixes from the machine and no caller chooses: the backstops of "Limits" (objects, user threads, processes, jobs,
queued bytes, regions per address space), the job slots a tree may hold (at most the objects backstop; **no call, fault path or worker looks at every job slot but the collector's sweep**, and that one has a preemption point every 256 slots: "Walks over the job table" below says what each walk costs) and the job depth (16 levels, the root being level 1; KLIM1), the harts, the IMSIC identities, and the machine's frames (a walk of
what a VMO's index **holds**, or of what is **mapped**, is bounded by the frames there are, never by the length an argument names). Work proportional to
an argument (a length, a count, a range) is capped by a documented limit that keeps it under the constant, or done in slices with a preemption point
between slices. A slice that a concurrent call can invalidate waits for the call that invalidated it (the refusal posts a need, and the kernel makes the call again once it is met: NR9, OD419), with nothing changed meanwhile, and never returns a status for it. The page tables of a large mapping or of a large thread stack have no count of rounds either (T372): the space keeps the ranges of its latest 8 frees of tables, the call's check reads at most those 8 records, only the slices a free in the range touched are built again (all of them if more than 8 frees came), and each further round follows a table another thread of the process freed in the range, so the work of a round is a slice and the rounds are other threads' progress. A blocking call blocks only at its documented points.

**The work column** of the table above gives every call its class, made of these forms joined by ` + ` (`scripts/check_docs.py`, `check_work_classes`,
refuses a call of `abi::syscall::TABLE` without one, or a class of another form):

- `const`: constant work;
- `capped(<limit>)`: bounded by the named limits (a capped argument, or a backstop the call walks at most once: `capped(user threads)` is a walk of at
  most every live thread, one section);
- `sliced(<unit>, <N>)`: a preemption point after every `N` units at most (`sliced(pages, 64)`: a batch of 64 pages a section);
- `blocking(<points>)`: the places the call may sleep (a wait on signals, a futex word, a reply, a page a pager owes, an IOMMU fence); the time asleep
  is not work.

**Checked by** one suite test per sliced class, `<call>_takes_windows_in_slices` (a call with a large argument, and at least `units / N - 1` windows
read with `debug_stat` 300; each mutation-checked by removing its path's window): `vmo_decommit`, `process_map`, `process_map` with REPLACE,
`process_protect`, `process_unmap`, `vmo_create` (LARGE), `vmo_create_child` and `process_clone_region` (a SNAPSHOT's walk over the source's mappers), `pager_supply` and `pager_writeback_begin` (one test for the two), `channel_write`, `channel_read`, `handle_close`, `process_kill`, `process_clone_handles`, `process_resume`, `job_kill`, `job_set_sched`
and `iodomain_map` (with `vmo_create_dma_in` and `iodomain_unmap`). The wall-clock bound is B1's, held by the owner's latency-trace soak
(`make os-latency`), not by these counts. A capped call whose cap is an argument limit has a `ksys` test that the cap's error comes before any effect
(`vmo_create_physical`, the pager range calls, `port_bind`'s system-wide budget).

**Loops that go round again.** Two loops of a call can go round for as long as other threads keep winning, with a preemption point every pass: a read
whose claimed message (or bytes) another reader took reads again (OD161), and the payment of the releases a close left owed (`release_step`) pays the
registry's whole owed list, which other closes add to. Each pass is bounded, and each pass the call loses is another call's progress (a message taken, a
release paid), as in a lock-free retry; neither returns RETRY, since nothing about the call itself is in the way.

**Walks over a VMO's mappings** (T335, OD281, OD283, OD284). A call that changes what every mapping of a VMO's pages may show (`vmo_decommit` and a shrink, a
SNAPSHOT of `vmo_create_child` or `process_clone_region`, `pager_supply`, `pager_writeback_begin`; the kernel's reclaim and swap-out) makes the change in
one section and then visits the spaces that map the pages **one at a time**, found by the VMO's list of mappings (`kcore::mapwalk`): each step finds
the next space under the family's lock alone (**at most `mapwalk::WALK_BUDGET` units of work**, 128: a move of the pre-order subtree cursor (a node entered, a sibling moved to, a link climbed: VID3, no scan of the family's slots), an entry looked at; a step
that spends it answers `NotYet` with its cursor kept, and the caller lets go and passes a preemption point, or in a page fault's tail a switch point, before it asks again: ASF1, OD290), then changes that space's mappings holding its `AS` lock alone
and shoots its harts down (bounded by its regions), with a preemption point between two spaces: `sliced(mappings, 1)`. Meanwhile the VMO is marked:
another call that would change its pages, its family or its writeback state, and for a SNAPSHOT a write that would copy a page of the source or the
child (a user store faults, a kernel copy is refused), waits for the walk's last section (the thread sleeps, and the store or the call is made again), lending the walker its effective priority meanwhile (OD284: the donation graph, as a PI futex's waiter; a walker of low priority is not kept off its hart by a busier thread while it holds off a better one), which
takes the mark down before the call answers (COW1). **A shallow SNAPSHOT** (VID5: the source holds at most 16 pages of its own, and the child gets copies of them) holds off one more thing, because the copies are made after the protect walk: **every write to the source** (its own pages are mapped read-only until the copy is made, so a user store to any page of it faults and waits, and a kernel copy into it is refused) and **every access to a page staged in the child** (a user fault, a `vmo_read`, a `vmo_write`). Each is the fence's existing hold-off and no more: the call is refused inside the kernel with the fence's need posted and changes nothing, the thread sleeps on the fence, lending the walker its priority, until a walk has ended, and the call or store is made again (`need_restart`), so a caller never sees a refusal from it (the suite's and `proc_calls`' tests of the held-off `vmo_write`, `vmo_read` and stores: `a_read_of_a_staged_page_and_a_write_to_the_source_are_held_off_by_the_fence_and_then_complete`). The wait is as long as the walk, which is bounded by the source's mappings (`sliced(mappings, 1)`), with no timer; the walk's last section takes the mark down, and a kill ends the sleep. A write the source takes after the fence upgrades its read-only mapping in place (no copy). A supply's source is held off whole (no page of it is mapped again before its frames move).

**A kill's wakes.** A kill (and a resume) marks the process in one section, then wakes its threads 16 at a time with a preemption point between batches
(KW1): a thread that sleeps between two batches sees the mark first, so none is missed, but the killer's own priority decides how soon the last batch
is woken (`process_kill`, `job_kill`).

**Walks over the job table (KLIM12, the owner's ruling of 2026-12-15).** A scan of every job slot, however it is chopped into steps, costs time in proportion to the number of jobs, which only RAM bounds; so where a
lookup or an index can say which jobs matter, it replaces the scan. Every walk over the job slots, with where it runs and what it costs (`ksys/tests/job_walk_cost.rs` runs each over 10 jobs and over 10,000 and holds the
cost, in slots looked at (`JobHeads::slot_looks`) and job locks taken, to one bound for both):

| Walk | Runs in | Looks for | Cost |
|---|---|---|---|
| the JOB topic's `cpu_ns` | `object_get_info` | the CPU time of the job's subtree | the record's total plus every hart's pending cells: `harts x 8` loads, and a climb of at most 16 for each cell in use; none of the jobs (KLIM12; before, one pass over every slot) |
| `job_set_sched`'s clamp of the limits below (`Jobs::sched_walk_step`, the kernel's `clamp_and_cap`; `clamp_below_step` is the host form) and the mirror of the RT budgets | `job_set_sched` | the descendants of the job | the subtree the caller holds SET_LIMITS over, **256 jobs a step with a preemption point between steps** (KLIM12: one walk does both, and T375 adds the cap of the threads to it: a job is clamped when the walk enters it, before any of its processes is given, so a thread is never held to a figure its job does not have yet (PR1); each job under its own lock alone; the walk holds a use of the job it stands on between steps); a job with nothing below it costs one lookup |
| the cap of the threads' priorities (`clamp_and_cap`, with the clamp above) | `job_set_sched` | the threads of the subtree | the threads of the subtree, found through its processes' thread sets (`Process::live_tids`, `PROC` alone), 16 a batch with a preemption point between batches; none of the other threads (T375) |
| `job_kill`'s walk (`Jobs::walk`) | `job_kill` | the processes of the subtree | the subtree, one victim a step with a preemption point (KW1) |
| the ancestor climbs (`is_within`, `chain`, `walk_up`, `killed_since`, the exception lookup of a fault, the ledger's charge) | calls and the fault path | a job's ancestors | at most 16 levels |
| the pressure and pager walks (`pressure_next`, `pager_next`) | the memory worker, the pager reap | the jobs that list such an object | an index of exact counts (KLIM11): `published / 4096` words, the chunks that hold one and one take for each job that does, 256 looks a step |
| a swap area's flush (`pager_flush_as`: the flush of a channel read, of a write's answer on any area, of a call's own wait and of the memory worker's unit `SWAP_STARVED`) | the swap tests' pagers' calls and the memory worker | the waiters of the area and of every area marked starved | **bounded by its work, one step for each request written, read begun or page ended, with a preemption point every 4096 steps (`FLUSH_STEPS`); a page ended NO_MEMORY costs none, since each ends a waiter. Under sustained pressure (a frame freed as soon as another read takes it) one flush can run long: it is bounded by the waiters and the 4096-step preemption point, not by a count of its own (AVR6 accepts it: the alternative is a waiter that waits for an event that does not come)** |
| the reap of closed exception channels | the collector's worker | the jobs whose channel's user end closed | one job a close, off a stack (KLIM10); none with no close |
| the unlink of dead jobs' slots | a creating call that was refused, the collector | dead slots | a counted pop of a stack (KLIM13): the calls' budget, one slot a pop |
| the collector's roots (`held_objects_step`) | the collector, in the background | the jobs whose object holds its structure reference | **every slot, 256 a slice, with a preemption point between slices (kept: the sweep is a walk of the whole graph, OD406 accepts it): `published / 256` slices a sweep, nothing else waits for it** |
| `for_each_live_whole_table`, `live_ids_whole_table`, `with_channels_whole_table`, `held_objects_whole_table`, `job_channels_whole_table`, `roots_whole_table` | the host tests and the audits (`dump_state`, in a debug build) | everything | the table, and their names say so: no call, fault path or worker makes them |

**What a charge costs (KLIM12).** `JobSchedTable::charge_on` (every switch and tick, no lock) is one compare-and-swap on a word of **the hart's own** cache line: each hart keeps 8 cells
(64 bytes a hart, boot memory, `kcore::jobsched::CpuCells`), each naming a job slot, its generation and the nanoseconds not yet in the records. The climb up the job's
ancestors (at most 16 adds on shared words) happens only when a cell is evicted (more than 8 jobs run on the hart between two of a job's charges: then every charge climbs, as
before), is full (2^30 ns) or its job ends, so the root's word is not written on every charge. A read (the JOB topic) costs `harts x 8` loads and a climb of at most 16 for each cell in use.
A job's `cpu_ns` counts the jobs that have ended below it (OD412: the owner is to confirm it); a charge that arrives after its job's record was freed is dropped by its
tag's generation; the job's end hands what the harts hold for it up its chain, and the slot used again starts from nothing. A reader's figure is exact (and never decreases) when nothing charges; while charges run it may be up to about a second per cell in flight out (a cell is emptied before its time is added to the records), and a charge that passes its tag's check just as its job ends is dropped.

**What stays atomic on purpose.** Some walks bounded by a backstop are one section because slicing them would let another thread see a half-made
state an invariant forbids: the reachability sweep's start (one section, SW1: the collector's unit) and a teardown's final section (the wakes a section made are taken at its end, C3b).

The kernel does not touch the user's `sp`, `gp` or `tp` (it has its own stack and uses no thread pointer). Handles are full 64-bit registers (a value
that names nothing is BAD_HANDLE from the table). Arguments declared 32-bit (rights, signal masks) must fit in 32 bits: a value with higher bits
set is ACCESS_DENIED (rights) or INVALID_ARGS (a signal mask), never silently truncated.

### Copying from and to user memory

For every pointer argument the kernel (1) checks `ptr + len` does not wrap and stays in
the user half, (2) walks the process's page tables page by page, committing a lazily
backed page through the fault path if it is not yet mapped, (3) requires the page to be
user-accessible and to allow the access (read for a source, write for a destination),
and copies through the direct map. Anything else is `INVALID_ARGS`; a zero length never
touches memory, whatever the pointer. A call that fails on a pointer changes nothing.

What a copy reports when the walk cannot make a page available (OD161; `kcore::usercopy::fault_status`, checked against this table by
`kcore/tests/usercopy_status.rs`). A bad address reports the status the caller would have met touching the memory itself; NO_MEMORY is only
real exhaustion of the machine, QUOTA only a job at its limit (OD188); no status for a refusal that waits (NR1, NR9): a page a pager owed or a page a walk over its VMO's mappings held off (`Fenced`, T335 C), for which the kernel waits (for the pager's supply or failure, or for the walk's end) and then **makes the call again** from its saved arguments, so the caller never sees it:

| What the walk found | Status |
|---|---|
| `NoRegion`: no region at the address | INVALID_ARGS |
| `Denied`: the region does not allow the access | INVALID_ARGS |
| `VmoGone`: the region's VMO was destroyed and the page never mapped | INVALID_ARGS |
| `MapFailed`: the page table refused the mapping for a reason other than memory | INVALID_ARGS |
| `NoMemory`: no frame for a commit or a copy-on-write copy, or for a page-table frame (committed memory always has its frame: OD192, so only a kernel allocation outside the commit, or a test machine below its commit limit, meets this); **or (AVR6, PG4) a page out on swap whose read found no frame with no write in flight and nothing for a pass to write out**: the machine is out of memory now, and the waiters of the page are ended NO_MEMORY at once (a fault takes a pager exception whose cause is NO_MEMORY, `vmo_read` and `vmo_write` return it), the page staying out on swap | NO_MEMORY |
| `Quota`: the job of the VMO (or a job above it) is at its page or kernel-byte limit (OD188) | QUOTA |
| `NeedPager`: a page of a pager's VMO that nobody has supplied. The kernel waits for the page with no lock held (the pager's supply ends the wait, its failure answers the call with the status it failed the page with, its death PEER_CLOSED, an interrupt of the waiter INTERRUPTED, a kill ends the thread) and **makes the call again**, so the caller never sees it (NR1). A call that cannot be made again because its request was sent (`channel_call`'s reply, `channel_reply_wait`'s wait half) waits for the page inside the call | none (waited for) |
| `Uncommitted`: a page of a RESERVE VMO that `vmo_commit` has not committed (OD192) | INVALID_ARGS |
| `StackQuota`: a page of a grow-down mapping (`GROWSDOWN`) that was never committed, whose batch of 16 pages the job of the VMO (or a job above it) would not pay for (KLIM4, OD407 (4)); refused at once, with no reclaim and no wait | QUOTA |
| `StackNoMemory`: the same, for want of a frame or of room for the commit's bookkeeping | NO_MEMORY |
| `Fenced`: a walk over the mappings of the page's VMO holds the access off (T335 C, OD283): a write to a page the VMO does not own while a SNAPSHOT of it (or of its source) is under way, or any access to the source of a `pager_supply` under way; nothing changed. The thread sleeps until that walk has ended, **lending the walker its priority** (OD284), and the kernel **makes the call again**, so the caller never sees it (an interrupt does not end the sleep: the walk is bounded; a kill does, and the thread ends; a `channel_call` takes its reply again, as for a pager's page) | none (waited for) |
| `PastEnd`: the page is at or past the end of the last page that holds content of a file VMO a pager made with `FILE` (STR3), whatever the family shows there; the pager is asked for nothing. A fault on it is an exception of kind PAGER with cause INVALID_ARGS | INVALID_ARGS |

**Reads take nothing until the copy has succeeded** (OD161: peek, copy, commit). `channel_read`, `socket_read` and the
reply of `channel_call` find what they would deliver, check the destinations against it, copy it out, and only then remove it from the
queue (a channel read holds the message from the moment it finds it, so no other read takes it meanwhile; a message's handles are put in the
caller's table and their numbers written as part of that last step, and taken out of the table again if the write fails). A copy that fails for any reason (a bad pointer, a sibling thread that unmapped or decommitted the buffer during
the call, no memory, a page a pager owes) reports its status and leaves the message, or the bytes, queued, in place, for the next read. The
destination's contents after a failed read are unspecified (the copy may have written part of it).
`debug_write` is limited to 4096 bytes per call (TOO_BIG beyond). It is a debugging aid for
the trusted boot-time suite: nothing ties a `##TEST` line to the program that wrote it.

### debug_stat(debug, which) -> value

A measuring aid for the boot-time suite (like `debug_write`; needs a **debug resource** handle with INSPECT, HD4: BAD_HANDLE, WRONG_TYPE for a handle of another kind, ACCESS_DENIED without the right; no effect on the system): `a1` is
a kernel counter, `which` 0 the number of times a thread blocked in a wait, 1 how many of those blocks
were by a thread that had been woken without being satisfied (a *spurious wake*), 2 how many threads
were woken; 3 device interrupts taken on the AIA, 4 how many of those on a hart other than the boot hart, 5 how many on a hart they were not aimed at (always 0). 6 the `time` counter (10 MHz on QEMU `virt`: the benchmarks' clock), 7 whether the kernel command line has `bench=full` (1) or not (0), 13 which part of the suite the kernel line asks for (0 all, 1 `shard=a`, 2 `shard=b`; the smoke tier runs the two as parallel boots, OD121). 15 the host ports of the harness's test fixtures for this boot (`hostports=<tcp>,<dns>,<http>,<refused>` on the kernel line, T195; `refused` is a port the harness holds bound but not listening), packed as `tcp | dns << 16 | http << 32 | refused << 48`, or 0 when the line names none (`kcore::testlog::host_ports`). Any other index reads 0. The counters only grow. They exist to measure the wake path
(roadmap slice W): today a bystander blocked on an unrelated object is woken and goes back to sleep after
nearly every syscall.

`which` 300 (AC6, KW1): the `irq::window()` passes (preemption points) of the calling thread's **last system call before this one**: the count is the
thread's own, reset as each call enters and kept as it ends, and carried across a switch, so another thread's calls and a move to another hart do not
change it. The quiet `futex_wait`, `futex_wake` and `thread_yield` (the quiet paths) leave it as it was; they make none. The suite's
`<call>_takes_windows_in_slices` tests read it straight after the call they measure ("Execution model of a syscall").

`which` 396 (VID5): the parent links above the VMO of the caller's handle `a2`, counted to 16 at most (all ones for a handle that is not a VMO's): a test's reading of how deep a forking parent's chain is (the suite's `fork_while_writing_sees_one_instant`: at most 2 after 50 forks). A section of the VMO's family; it changes nothing.

`which` 373 and 374 (OMM2, every build, since boot, over every hart): 373 the threads asleep on a walk's fence and linked in a VMO family's list of
fence sleepers now (a SNAPSHOT's, a `pager_supply`'s or a `pager_writeback_begin`'s walk; 0 at rest: a sleeper leaves the list when the walk's end
collects it or, killed, by itself), and 374 the joins of a walk's fence since boot (a fault, a kernel copy or a call a walk held off, its thread linked and asleep),
so a test can see that the threads it meant to hold off were held off (the suite's `fenced_writers_wake_at_the_walks_end_on_four_harts` and
`killed_fence_sleeper_leaves_the_family_list`).

`which` 371 and 372 (ODV2, admin): 371 the vector placements the device worker made, 372 the ones it could not make (no free identity on the waiter's file, or a move that stayed busy past its bound: the route is asked again at its next first wait or acknowledgement. A fence that timed out is not asked again: the vector is leaked, as IO8 says, and counts in neither). 148 is the route's place, `debug_stat` 145 the wired source's.

`which` 360 to 365 (ODV1, admin, device worker; 364 the lifts of the starvation bound, 365 a diagnostic word, its bits not an interface): 360 the items newly queued to the device worker (a queue of an item already queued counts nothing), 361 the items it has run, 362 the
completion waits made for it (an `iodomain_create` refused for a destruction in progress, and an `iodomain_grant_vector` refused while vectors are being given back, sleep until the worker's next completion, lending it the caller's priority), and 363 one
while its queue is not empty or an item is running, or a destruction is unfinished, or a vector route waits for a hart's retire or for its charge, else 0. A test that reads a charge, the leak oracle or `debug_stat` 141, 146, 159 or 160 right after a close, a destroy or a refused
grant first waits (bounded, napping between looks: the worker runs below a user thread, so a poll that only yields keeps it off its hart) for 363 to read 0. (The numbers 354 to 357 of the work item were taken by LGS2, LGS3 and TTB3 meanwhile.)

`which` 351 to 353 (LA1, OD326): one cell of the lock census, which is on only when the kernel line has `census=on` (the harness gives it to every boot that runs user
code, TEST-TOOLS.md). `a2` is a path id (`0..=255`: a system call's number below `abi::syscall::LIMIT`, then the traps, the return to user mode's tail, boot, the idle loop and
the kernel threads, `kernel/src/census.rs`), `a3` a class number (`klock::Class` as a number, `abi::lock_class`, 1 to 29). 351 reads the takes of that class on that path outside a refill of a
per-hart cache, summed over the harts; 352 the same in a refill (the column of takes a cache's refill or drain made); 353 the entries of the path (the traps or calls that set
its tag; `a3` is ignored). A path above 255, a class out of range, or a kernel without the census answers `u64::MAX`. The suite's `lock_census_counts_by_path` reads them.

`which` 140 to 144 (IOMMU4, IOMMU-SPEC 8): 140 the device messages taken on an interrupt identity with no route (always 0: IO12; the kernel
prints the first one), 141 the free identities of every hart's IMSIC file together, 142 the highest identity a device message has been taken on,
143 the identities retired after their route moved (an `interrupt_ack` on another hart, or a hart going offline), 144 the identities of one file
(the device tree's `riscv,num-ids`; 0 on a machine without an IMSIC).

`which` 145 (IOMMU5) takes the wired source number in `a2` and returns where that source is delivered: its live identity as
(interrupt file << 16) | identity, or all ones when the source has no live route (read from the route table). The suite uses it to aim
a device's message at an identity the kernel gave an interrupt object, to see that the IOMMU refuses it.

`which` 164 (IOMMU12, test builds only) takes a user virtual address of the caller's own space in `a2` and returns the physical address it
is mapped to, or all ones when nothing is mapped there (read under the address-space lock). It is the suite's oracle for the frames a
device must not reach (the hostile-driver matrix and `iodomain_maps_exactly_what_was_granted` aim a hand-driven virtio-pci function
at them, and show the refusal by the fault record and the frame left intact: no device of a test machine reads memory back by
physical address, IOMMU-SPEC amendment 2026-11-27 part 2);
a release kernel answers all ones (the translate path is not compiled into it), so no frame's physical address is learnable through a call on a release build (INVARIANTS D2). Like every
selector it needs the debug resource with INSPECT.

`which` 216 to 218 (T284) are the **pause detector**, answered by test kernels and the release-suite kernel (a release kernel answers 0
and does nothing; the recording itself runs in every kernel: a `time` read and a few relaxed atomics per arm of the timer). Each hart
records how late it took its own timer interrupt against what it programmed into `stimecmp` (`kcore::pause::rearm`: a value already
past is due from the moment it was written, unless an interrupt still pending was due earlier; a re-arm that cancels an interrupt
already due counts as that interrupt, late by as much), keeping the newest 128 that were at least 200 us late; after taking a timer
interrupt it arms a sentinel 1 ms ahead until the handler arms its next event.

- 216: `a2` is the start of a window in nanoseconds on the clock `clock_ns` reads (the window ends now) and `a3` a test's bound in
  microseconds. It returns whether a **pause of the host** covered the window: at least two harts (the one hart, on a one-hart machine)
  took a timer interrupt more than `a3` late whose late span (from its due time to when it was taken) meets the window, as (hart << 48) |
  microseconds late of the worst, or 0. One hart late alone is not a pause: a hart that ran with interrupts off or waited for a lock in
  its timer handler looks the same, and a pause of the emulator stops every vCPU at once. A hart that is late **now** counts too (T287):
  an online hart other than the caller's whose armed interrupt fell due more than `a3` ago and has not been taken (the window ends now,
  so its span meets it), since a hart the host still has stopped when the window is judged has taken nothing that would record it. Like a
  late sample, an overdue hart may instead be one running with interrupts off (a lock holder and a hart spinning for it): two such
  harts are counted as a pause, the blind spot of the two-hart rule, which only the three-in-a-row rule catches.
- 217: `a2` as for 216; how long the harts were not taking their timer interrupts inside the window, summed over the harts, counting
  only samples at least 2 ms late (microseconds).
- 218 is the one selector with an effect, kept small and bounded (the debug resource is the trusted boot-time suite's, HD4; its handle
  carries INSPECT only). For the next `a2` milliseconds (at most 60 s, so a test that dies with it on leaves it on for at most that; 0
  stops it) every hart keeps its timer deadline at most 1 ms ahead (the other harts are told at once by a reschedule
  interrupt), so that a hart the host stops is late for an interrupt whatever it was running. A timing test turns it on while it
  measures, and off after.

- 219 is not part of the detector but sits beside it (T226, OD160; the same kernels as 216 to 218, a release kernel answers 0 and does nothing): a **test-only pin**. The next user
  thread the calling thread creates (`thread_spawn`, `process_start`) is placed only on the hart it is created on, instead of anywhere;
  the slot is one, consumed by the caller's next `thread_spawn` or `process_start` whatever its outcome. Answers 1. With a priority below its creator's, such a thread cannot run before its creator
  blocks, which makes "a thread killed before it ran" deterministic at any hart count. It is not a CPU-affinity call (a user-visible one
  is a candidate for the scheduler overhaul, T268): the suite is its only caller.

- 220 (T160; the same kernels as 219, a release kernel answers 0): the kernel stack slots that are free, made with their frames and not
  in use. A test that has used them all up knows the next thread needs a slot made from fresh frames (`threads_until_the_commit_runs_out_get_no_memory`).
  221 (the same kernels): how many times a slot could not be made (or mapped again) for want of memory, or a user thread's slot was refused by the machine's commit (T255), so that test sees its refusal came from there.
  Free slots past the kernel's mark (64, or a quarter of the stacks in use) are trimmed by the idle loop (T303, OD210): unmapped, every hart
  flushed, their frames freed; the slot is mapped again with fresh frames before a new one is made. 244 (the same kernels) is the frames the
  kernel-stack window holds (the mapped slots' pages and the tables of every slot made: the leak oracle's term), 245 the slots trimmed since boot,
  and 246 the stack window's walk oracle (T227's, with holes since T303): 0 when the frames the kernel's table holds under the window are what the formula says, else 1,
  with both printed (`kernel_stack_slots_are_trimmed_when_idle`).

The timing tests take a window that a pause later than their bound covered again (three in a row fail them), so a wake the scheduler
delayed after an interrupt taken on time, and a hart held with interrupts off, still fail them. Read after the handle check, like every
selector; the detector itself is lock-free (one word per sample).

`which` 150 to 157 (IOMMU5, IOMMU-SPEC 7.3): 150 the fault records taken from the IOMMU's fault queue, 151 the fault lines not printed
(over the console limit of 16 a second) and, since ODV4, the records dropped because their domain went or began its destruction between the
fault handler's two holds (`IOMMU` for the record, then the domain's `IODOM` for its ring: P19), 152 the fault-queue overflows, 153 the device id of the last fault record, 154 its I/O address,
155 its cause | (transaction type << 32), 156 the commands submitted to the command queue, 157 the fences that did not complete within
their bound or could not be submitted (always 0 on a healthy machine: the boot script fails a run that prints one). `which` 158 to 161
(IOMMU6): 158 the frames leaked by fence timeouts (mapped pages and table frames, IO8), 159 the live device domains (attached or being
destroyed), 160 the I/O-mapped pages of live and pending mappings, 161 the mapping records leaked with their holds. The end-of-run
check `no_process_or_vmo_survives_init` wants 159, 160 and 161 at zero. Since ODV4, 147 and 156 to 161 are counters shared by the IOMMU
unit and the domains (`kcore::iodomain::IoShared`) and are read with no lock; only the directory's frame count takes `IOMMU`.

`which` 146 to 149 and 162, 163 (IOMMU7, IOMMU-SPEC 7.3 and 8): 146 the live vectors (granted and not yet given back: their identities
not all free), 147 the stray bits found in vector files (a data word other than 1: at acknowledgement, at revoke and when a domain's
files are freed), 148 takes the caller's interrupt handle in `a2` and returns where its vector sends its notices, as (interrupt file
<< 16) | identity of the entry's fenced target, or all ones for anything else (read from the route table), 149 the vectors leaked by
a fence that did not complete (IO8), 162 the notices taken on vector identities, 163 those that fired their object. The end-of-run
check wants 146 and 149 at zero.

`which` 110 and 111 (PL7) are the executable pages mapped by faults so far and the times the instruction caches were synchronised for them (once per fault that mapped any: `fence.i` here and SBI `remote_fence_i` on every other online hart); a page that was already mapped adds nothing.

`which` 109 is the kernel heap's leak oracle (a wrapping figure: taken before and after something, the difference is the heap bytes it kept; MM5's acceptance test uses it).

`which` 100 to 105 (PL4) are not counters (they need the same INSPECT right as every selector): the lowest byte address of RAM, the address after the highest, the frames of RAM the device tree describes, the frames the frame allocator manages, the physical address where the kernel image starts, and the frequency of the `time` counter (selector 6) in hertz. They come from the device tree and the kernel's layout and are fixed after boot; the suite uses them for the physical-VMO refusals and to aim a hostile device at the kernel image. They say where RAM and the kernel are, never where a VMO's or a mapping's frame is (D2), and are answered in every build to a holder of the debug resource. `which` 106 (PL6) counts the calls the kernel made to the SBI inter-processor-interrupt extension: always 0, since inter-hart interrupts are messages to the harts' IMSIC files (message id 1; the identities of device sources are the kernel's choice, per hart, IOMMU-SPEC 8.1).

### debug_write(debug, ptr, len) -> status

Sends bytes to the serial console. Rights: WRITE on a **debug resource** handle (HD4: the kernel gives `init` and its test harness one in their startup message (`Role::Debug`, AC1: no call makes one), and `init` hands a duplicate on in the startup message (`Role::Debug`) to the trusted services it starts; the launcher does not pass one to the programs it starts for clients. A program without one is refused (BAD_HANDLE, WRONG_TYPE for another kind, ACCESS_DENIED without WRITE) and prints nothing, so it can no longer forge a `##TEST` line; real processes have a console channel). Output is shown a line at a time: every call is flushed when it ends (a call that does not finish with a newline gets one), lines are cut at 512 bytes, and non-printable bytes are shown as `.`. A line that starts with `##` is prefixed `user: ` unless it is a well-formed `##TEST name PASS|FAIL` result (which the boot-time suite uses), so user code cannot forge the kernel's verdict lines.
Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED; TOO_BIG (len over 4096); INVALID_ARGS (bad pointer). Tests: `debug_calls_need_a_debug_resource`, `debug_write_pointer_rules`.

### memory_pressure_create(resource, job) -> status, pressure

A **memory-pressure object** (T320, KERNEL-V1-SPEC 3.5, 3.6 and 4.7 as amended 2026-12-01, OD236 (4): NT's memory resource notification, whose precedent
OD239 keeps for the memory subsystem). `resource` is a root resource handle with MANAGE (the holder of the root resource's line); `job` is a job handle with MANAGE, or 0 for the caller's own job: the job whose limits the object is charged to (AC4, P5). the handle returned carries
**WAIT, DUPLICATE and TRANSFER** and nothing else (it cannot signal, inspect or manage anything: the level is the kernel's). The object has one signal word:
**exactly one** of `PRESSURE_NORMAL` (bit 9), `PRESSURE_LOW` (10), `PRESSURE_CRITICAL` (11), the level the machine's free memory is at. It is a *level*, never
an edge: a waiter that wants to be told of a change waits for the levels other than the one it saw (`object_wait` returns the observed word), and a level that
changes once wakes each such waiter once. Any number of objects may exist (each is an ordinary object of the caller's job and counts against its object limit);
every one shows the same level.

*The level* is computed by the ledger from the **available memory**: the smaller of the free commit (the commit limit less what is committed,
`Jobs::commit_room`, **taken with the kernel heap's charged headroom at its target of 1024 frames**: `room + headroom - 1024`, saturating, T343, OD308: the
heap's own rebalancing, which moves up to a thousand frames between its headroom and the free commit, does not move the level) and the free frames the leaf allocator holds above the kernel's reserve. Its marks are derived from the machine's RAM (KERNEL-V1-SPEC 2.5:
no tuned constant): LOW is entered below a sixteenth of the RAM and CRITICAL below a sixty-fourth of it; **hysteresis**: LOW is left when the available memory
reaches the mark and a quarter of it more, CRITICAL likewise (at least one page of band), so a charge and a credit of one page at a mark cannot make the level flap
(`kcore::pressure`, property-tested and mutation-checked in `kcore/tests/pressure_model.rs`). The level is a word in a cell the ledger writes at every charge,
credit and change of the limit (`Jobs`, under the lock the change holds) and the leaf allocator at every change of its free count: one store, and no lock beyond the
ones those paths already hold (INVARIANTS LN1). The object's signals follow at the **end of the next section** that sees the level move (`call_end`, at the end of every outermost section, wherever a signal can
change), which takes no lock of the memory and reads the cell: a change moves every object once, and a level that came and went between two commits is not seen. A
new object starts at the level the other objects show (the cell's `shown` word, set by the commit), so the next comparison is exact. `debug_stat` 280 to 286 read the level, its four marks, the available memory and the number of changes. `debug_stat` 332 (T343) reads the memory a commit can still be given as it is refused (the smaller of the commit room and the free frames, with no allowance for the heap's headroom: 285 is the level's input, which takes the headroom at its target), and a reclaim pass is sized from it. **Reclaim of a pager's clean pages (T321, OD251, INVARIANTS PG3).** The kernel drops clean pages of pagers' VMOs (not dirty, not in transit, not LARGE) to give the machine its memory back, NT's standby list: every mapping of a page is removed and every hart drops it before the frame is freed, the pager VMO's job is credited, and the next touch of the page asks the pager as for a page that was never supplied (`vmo_decommit`'s path for a pager's VMO, V4 not applying). A mapped page is **aged** first: the accessed flag of its leaves is cleared (a downgrade, one shootdown for each space that changed), a later use takes a page fault that only sets the flag again (nothing is fetched or mapped; the page counts as used), and a page whose flag is set when the sweep comes to take it stays. **When:** a `vmo_create` (not LARGE), `vmo_commit`, `vmo_create_child` or `vmo_set_size` that the machine refuses (NO_MEMORY; QUOTA never reclaims) runs one reclaim pass, sized from the request less the memory available, bounded at 4096 pages, and **is tried once more** if the pass dropped a page, so a machine whose memory is held by cache does not answer NO_MEMORY while the cache could have been given back; a page fault that found no memory does the same; and an idle hart takes a batch (up to 16 leaves of a page index looked at, eight pages wanted, a run of up to 64 pages dropped at a time) while the pressure level is LOW or worse, and **backs off** when a batch dropped nothing (the pages were aged or are in use): no idle hart takes another until 20 ms have passed, the wait doubling with each such batch up to a second, and a batch that drops a page clears it; a refused commit's pass is never delayed by it. A drop makes the VMO busy while it runs (as `vmo_decommit` does, but with no caller: it is not preempted in the middle), so a `pager_supply`, `vmo_create_child` or `process_map` that meets it waits for that moment. **Pinned frames and NONPAGED jobs are never victims** (T323, OD253, INVARIANTS PIN1 and PIN3): the sweep skips every VMO charged to a NONPAGED job (`job_set_nonpaged`), and the drop's take step keeps a page whose frame is pinned. **A page out on swap** (T323, T324: the page index holds "out on swap at slot n" in place of a frame, `kcore::pagemap`) is committed and is not a frame, so an access never maps or reads a zero page in its place: it is a page of a pager, the **swap area**'s (`swap_attach`), that nobody has supplied. A page fault or a kernel copy through a user pointer, and `vmo_read`, `vmo_write` and `vmo_commit` of it, post the same need a pager's VMO does (`NeedPager`: the kernel waits for the page to be back and makes the call again, NR1) and wait for the read-back; if the area is gone (its swap service died) the page's read fails like a page whose pager has died (PEER_CLOSED for a read or a write through `vmo_read` and `vmo_write`, a fatal fault for a mapping), and nothing else fails. A decommit of it gives the page back as zeros with its charge and its slot. `debug_stat` 287 to 291 read, since boot, the pages dropped, the refaults of aged pages (the Svade fault above), the pages aged, the reclaim passes begun and the victims kept for a flag set. `debug_stat` 292 to 299 (T324) read, since boot, the pages written out to swap and acknowledged, the pages read back, the write-outs given up (the page was used, written or moved while it was written, or the write failed), the reads that failed, the slots in use (the pages on swap and the writes in flight), the pages on swap by a count of every page index, the writes in flight, and J6's swap identity (the slots in use less the pages on swap and the writes in flight: 0 **at rest**, and off by the pages in motion in a reading made while pages move).
The kernel only reports: there is no killer, and what is done about LOW and CRITICAL is a user service's, `memd` (T322, OD252, INVARIANTS MD1): it holds the one pressure object, sends a trim notice to the pagers that registered with it (`fsd` trims its page cache to what the notice allows) at LOW and CRITICAL, and at CRITICAL, after a grace time, ends one **marked** job (`job_kill`) and waits for the level to leave CRITICAL (or a settle time) before the next. Nothing is marked unless `init`'s manifest says so (`oom=kill:programs`). `free` and `/proc/meminfo` show a session's commit (the JOB topic's `pages_used`), its cache (what its pagers reported) and swap (0 until T325).

Errors, in order: BAD_HANDLE; WRONG_TYPE (not the root resource; then `job`); ACCESS_DENIED (no MANAGE; then `job` without MANAGE, or a creation policy that denies pressure objects); QUOTA (the named job's objects or the handle table); NO_MEMORY (the registry
or the table is out of room). A refused call changes nothing. Tests: `pressure_rises_and_falls_with_the_commit`, `pressure_needs_the_resource`
(`init`), `memory_pressure_create_needs_the_resource_and_the_object_shows_the_level` (`ksys/tests/proc_calls.rs`), `kcore/tests/pressure_model.rs`.

### resource_swap(resource, job) -> status, swap

The **swap resource** (T323, KERNEL-V1-SPEC 3.5 as amended 2026-12-01, OD253): a new object of kind swap, derived from the root resource the way a narrower grant is derived from a wider one, so that the right to mark a job NONPAGED (`job_set_nonpaged`) and to be the swap service is not the whole of the root resource. `resource` is a root resource handle with MANAGE; `job` is a job handle with MANAGE, or 0 for the caller's own job: the job whose limits the object is charged to (AC4, P5). The handle returned carries the resource rights (DUPLICATE, TRANSFER, MANAGE). The swap resource derives nothing and is no root resource: `resource_swap`, `memory_pressure_create` and every other call that wants the root resource refuse it as WRONG_TYPE. Any number may be made (each is an ordinary object of the named job and counts against its object limit; a creation policy has no bit for a resource, so none denies it). Errors, in order: BAD_HANDLE; WRONG_TYPE (not the root resource, the swap resource included; then `job`); ACCESS_DENIED (no MANAGE; then `job` without MANAGE); QUOTA (the job's objects or the handle table); NO_MEMORY. A refused call changes nothing. Tests: `a_nonpaged_job_needs_the_swap_resource` (`init`), `resource_swap_needs_the_root_resource_and_makes_a_narrower_one` (`ksys/tests/proc_calls.rs`).

### process_exit(code) -> does not return

Ends the calling process: its threads stop, its handle table is closed (INVARIANTS H6),
its address space is torn down. A device domain whose last handle was the process's is quarantined (in the holds of `iodomain_destroy`) and destroyed in the background (`handle_close`).

### thread_yield() -> status, clock_get() -> status, nanoseconds, object_signals(handle) -> status, signals

`thread_yield` gives up the rest of the time slice. `clock_get` (the system library's, with no kernel entry) returns the **nanoseconds since boot**, from the `time` counter and its
frequency (AB2: one flag-day change from 1 ms ticks; every deadline below is an absolute time on this clock, in nanoseconds; the system
library `rt` offers millisecond conveniences, `clock_get()` and deadlines in ms, and converts at the boundary). `object_signals` reads the signal word of the object a handle names
(BAD_HANDLE for a bad handle; no right needed, the signals are not secret to a holder).

## Waiting, calling and the bootstrap handle (S3c-1)

### object_get_info(handle, topic, buffer, size) -> status, actual, avail

The one introspection call (AC5, P7, OD260; Zircon's `zx_object_get_info`): what the kernel knows of the object a handle names, as the record of a
**topic**. Each record is a list of little-endian 64-bit words (`abi::info`, one struct per topic). The kernel builds the record whole, then writes its
first `min(size, record)` bytes at `buffer`; `actual` (`a1`) is the bytes written and `avail` (`a2`) the record's size. **A shorter buffer gets a
prefix**: the convention of the versioned input records ("Versioned records", AC3) in the other direction, so a program built against an older, shorter
record reads the fields it knows, and a topic's record only grows at its end (a minor bump: new fields, new topics). A size of 0 writes nothing and never
looks at the pointer: it asks for `avail`. Reading charges nothing (J1).

**Rights: HANDLE_BASIC needs no right; every other topic needs INSPECT** (INVARIANTS H8). INSPECT is in the default rights of every kind that has a topic
of its own (AC2). **Handle 0 names the calling thread, for the THREAD and NAME topics** (no right: the caller's own; libc's `CLOCK_THREAD_CPUTIME_ID`), **and is the only handle the MACHINE topic takes** (no right: the machine's size, not an object's; any other handle is INVALID_ARGS); for
any other topic 0 is no handle (BAD_HANDLE), as everywhere (H5).

The topics (`abi::info`; the word order is the record's):

| Topic | Kind | Record (words, in order) | Bytes |
|---|---|---|---|
| HANDLE_BASIC (0) | any | `koid` (the object's kernel id: unique among live objects, never reused); `peer_koid` (the other end of a channel or socket; 0 for an object with no peer, or whose peer is gone); `kind` (`abi::info::kind`: 1 channel, 2 event, 3 VMO, 4 process, 5 thread, 6 exception, 7 pager, 8 socket, 9 port, 10 job, 11 interrupt, 12 resource, 13 device domain, 14 debug, 15 pressure, 16 swap, 17 timer, 18 read request, 19 stream); `rights` (the handle's) | 32 |
| VMO (1) | VMO | `size` (bytes, whole pages); `flags` (the `vmo_create` flags it has: RESIZABLE 1, RESERVE 2, LARGE 4); `committed_pages` (the pages committed in the VMO itself, not those a child sees through an ancestor: a count the store keeps, so reading it walks nothing); `content_size` (STR1: the content size in bytes, or the size for a VMO that has none); `modified_ns` (STR1: the time the content last changed, nanoseconds on the monotonic clock; 0 for a VMO with no content size); `outside` (STR7: the holders outside the file's maker, see `vmo_create_view`; 0 for a VMO with no content size); `exec_out` (STR7: how many of them can execute); `write_out` (STR7: how many can write) | 64 |
| PROCESS (2) | process | `state` (`abi::info::state`: 0 NEW, made and not started; 1 RUNNING; 2 SUSPENDED, stopped by `process_suspend`; 3 ENDED, TERMINATED); `exit_code` (sign-extended, `-1000 - kind` after a fault; 0 until ENDED); `cpu_ns` (the CPU nanoseconds its threads have run, the ended ones and the live ones; the total once it has ended) | 24 |
| THREAD (3) | thread | `state` (1 RUNNING, 2 SUSPENDED by `thread_suspend`, 3 ENDED); `exit_code` (sign-extended; 0 until ENDED; a fault ends the process, and the thread's code is the process's); `cpu_ns` (works while it runs; the total once it has ended); `tid` (the kernel thread id, what a PI futex word holds); `base_priority`, `effective_priority` (the base raised by what is donated to it, L23), `sched_flags` (`thread_set_sched`'s; bit 0 round robin) and `timer_slack` (ns, as `thread_set_sched`'s SLACK set it, the 50 us default or its creator's otherwise, **not** the 0 a thread in the real-time band sleeps with; ABI 25.6), each 0 once it has ended | 64 |
| JOB (4) | job | for each of processes, threads, pages, jobs (below it, at any depth), objects, IPC bytes, kernel bytes and large pages, the usage (the job and everything below it) then the limit (the job's own; for kernel bytes the one in force, its own or the derived default; `u64::MAX` none): 16 words; then `max_prio`, `rt_budget` (ns per 100 ms window) and `cpu_weight` (`job_set_sched`); `processors` (the online harts: there is no affinity, UV6); `rt_used` (the nanoseconds its own threads ran at a real-time base priority in the current 100 ms window, SCHED-SMP-SPEC 4.5; the windows are aligned to multiples of 100 ms since boot); `cpu_ns` (the nanoseconds run by the threads of the job and of the jobs below it, including those that have since ended (KLIM12, OD412: kept as the threads are charged, so it does not decrease when nothing charges); the root job also holds the kernel's own threads); `regions_limit` (the regions one address space of its processes may hold: effective, at most `MAX_REGIONS`, PL8); `io_pages_used`, `io_pages_limit`, `io_vectors_used`, `io_vectors_limit` (the I/O-mapped pages and the interrupt vectors of the device domains of the job and of those below it, and the effective limit, the smallest along the ancestors, IOMMU-SPEC 5.3); `nonpaged` (1 if it or an ancestor has the NONPAGED flag, T323) and `nonpaged_own` (1 if the flag is its own); `deny_own` and `deny_effective` (the creation policy, `abi::deny`, AC4: its own mask, and its own OR every ancestor's); `pages_in_force` (KLIM9: the smallest page limit along the job and its ancestors, at most the machine's `commit_limit`, so a job with no limit anywhere reads the machine's), `pages_room` (the smallest `limit - usage` along the same chain, at most the machine's `commit_room`: the pages the job may still commit) and `depth` (its level in the tree: the root is 1); the chain walks take no lock | 272 |
| TIMER (5) | timer | `clock` (`abi::timer::CLOCK_MONOTONIC`, 0); `deadline` (the next expiry not yet counted, nanoseconds on the clock: for a periodic timer the first period `timer_take` has not counted, for a one-shot that has fired the deadline it was set with; `u64::MAX` for a timer never armed or set to never; a cancel keeps the deadline it had, with `armed` 0); `period` (ns; 0 one-shot); `slack` (ns); `armed` (1 while the deadline is waiting to pass: a one-shot is 0 from the moment it fires, a periodic timer stays 1); `expirations` (what `timer_take` would return now) | 48 |
| NAME (6) | process, thread, VMO, job, channel, port, timer | **A display name is a label for a person or a tool to read; the kernel and the OS never compare, hash, order, look up or authorise by it (INVARIANTS NM1).** `bytes`: the name's length in bytes (0 to 32); then the name itself, 32 bytes, zero-filled after `bytes` (an object with no name reads `bytes` 0). An object that cannot be named (an event, a socket, ...) is WRONG_TYPE. Handle 0 is the calling thread, as for THREAD (no right: the caller's own) | 40 |
| MACHINE (7) | none: handle 0 only, no right (KLIM9, OD407 (9)) | `ram_pages` (the RAM pages the kernel manages: the figure the backstops are derived from); `commit_limit` (pages: RAM less the kernel's reserve, plus the slots of the swap areas attached and alive); `commit_room` (the pages of the commit limit not yet promised; `u64::MAX` with no limit); `harts_online` (the JOB topic's `processors`). Read from atomics, no lock; the other topics' readers (netd, fsd, procd, memd) take the machine's size from this one reading | 32 |
| CHANNEL (8) | channel | `queued_cost` (the cost of the messages queued at this end, in bytes: what the receiving job is charged for them; a message a read holds in place counts, one a read has taken out whole and not yet finished does not); `queued_messages` (their count, on the same terms); `capacity` (`channel_set_capacity`'s, or `CHANNEL_CAPACITY_DEFAULT`). Kept with the queue: reading walks nothing (KLIM6) | 24 |
| STREAM (10) | stream | `flags` (`abi::stream::READ`, `WRITE`, `APPEND`); `seek` (the stream's offset); `content_size` (its VMO's content size, read in the same hold as the others). Needs INSPECT, which the stream's handle carries | 24 |

**The JOB topic settles first:** the credits of objects destroyed since the last charge are applied before it is read (`settle`, T308), so a reading taken
after the event a credit follows (a process's TERMINATED, a job's NO_PROCESSES, the return of the call that closed the last handle) is exact, except the
pages of a VMO of more than 64 committed pages, whose charge falls as the memory worker drains them after the close has returned (OMM4: `handle_close`); and the
calling hart's running time is charged before any CPU figure is read (THREAD, PROCESS and JOB), so the caller's own time is up to date. Gathering it is
bounded: the ledger's counters, walks of the job's ancestors (the depth of the tree), and one pass over the live jobs for the subtree's CPU time (AC6
names it).

A process's CPU time is the sum of its threads' at slightly different moments; each thread's own value is exact (a call that reads it takes no global lock, ORG4).

Errors, in order: INVALID_ARGS for the MACHINE topic with any handle but 0 (it names no object, so it comes before any lookup); BAD_HANDLE (the handle; 0 for any topic but THREAD, NAME and MACHINE); INVALID_ARGS (a topic the kernel does not know: `topic` at or above
`abi::info::TOPICS`); WRONG_TYPE (a topic of another kind: VMO, PROCESS, THREAD, JOB or TIMER on a handle of another kind; NAME on an object that has no name; HANDLE_BASIC fits every kind);
ACCESS_DENIED (no INSPECT, for every topic but HANDLE_BASIC); NO_MEMORY (the PROCESS topic, or THREAD on a handle: no memory for the kernel's list of the live
threads' times); then the copy: a bad pointer anywhere in the `actual` bytes is INVALID_ARGS with **nothing written** (every page is checked before the first
byte is written), and a copy that cannot make a page available reports the status of "Copying from and to user memory" (OD161). The record is built
before the copy, and a refused call writes nothing. Tests: `ksys/tests/info_calls.rs` (every kind and topic: the fields against the object's state,
the rights, WRONG_TYPE, an unknown topic, every prefix, a bad pointer, handle 0; mutation-checked), `ksys/tests/allocfail.rs` (`object_get_info`),
`object_get_info_topics` (suite; the koids of HANDLE_BASIC, the CPU time of THREAD and PROCESS and the JOB topic's real-time and CPU figures moved
there from the tests of the calls it replaced), `abi-conformance` (the same checks for each kind and topic).

### object_set_name(handle, name, length) -> status

**A name is for display only. It is not to be relied on as a kernel or OS mechanism for any other purpose** (INVARIANTS NM1): not to identify, look up, authorise, rate-limit, order, deduplicate, route or filter a log by an object. A name is not unique, any holder of the right sets any name, a program can name its objects what it likes (another program's name included), and a name can be empty. The kernel never compares two names, hashes one or uses one as a key; the type that holds a name (`kcore::name::DisplayName`) has no `PartialEq`, `Eq`, `Hash`, `Ord` or `Borrow`, with `compile_fail` doctests as the proof, and this is the only call that takes a name (`abi::name::NAME_ARGUMENT`: `abi-conformance` and the docs check hold it to that list).

Gives the object a **display name** of at most 32 bytes, for what shows objects to a person: the kernel's panic and stability dumps, `ps` and `/proc`, a debugger. `handle` names a process, thread, VMO, job, channel (an end), port or timer, or is 0 for the calling thread (a thread made by `thread_spawn` is named from outside with its handle). The name is `length` bytes at `name`: valid UTF-8 with **no control character** (C0 and C1 controls, DEL, and the line and paragraph separators and bidirectional controls, so that a name cannot forge a line of a dump); the empty name is valid and clears the name. The replacement is atomic: a reader sees the old name or the new, never a mix, and a refused call leaves the old name. The name is stored in the object's own record (a thread's in the scheduler's record of it; a VMO's in a cell of its own, allocated by the call, so only a VMO that is named costs kernel memory beyond its record); it is charged to nobody (the object's record size constants take the 32 bytes into account where the record holds it) and an object's name dies with it. The object's handles share the name (it is the object's, not the handle's); naming an object names none of the objects made with it (the other end of a channel, a child VMO, a process's threads). A process has one name, whichever handle to it names it (the creator's or `process_self`'s). The NAME topic of `object_get_info` reads it (INSPECT).
Rights: SET_NAME (generic, bit 10; in the default rights of every kind it names). Errors, in order: BAD_HANDLE; WRONG_TYPE (an object with no name: an event, a socket, ...); ACCESS_DENIED (no SET_NAME); INVALID_ARGS (`length` over 32, a control character or other unsafe character, bytes that are not UTF-8, or a bad pointer); BAD_STATE (a thread that has ended, or whose object is gone, has no name to set; a read of its name is empty); NO_MEMORY (the copy of the name, or a VMO's name cell, could not be allocated; nothing changed). Tests: `ksys/tests/info_calls.rs` (every kind, the check order, the limits, atomic replacement, no other record changes; mutation-checked), `kcore/src/name.rs` (the `compile_fail` doctests; mutation: derive `PartialEq` and watch the doctest fail), `names_are_set_and_read`, `a_name_with_control_characters_is_refused` and `a_threads_name_is_its_own_and_ends_with_it` (suite), `ksys/tests/allocfail.rs` (`object_set_name`: each allocation failed in turn is NO_MEMORY and the old name stays), `abi-conformance` (`names`).

### object_wait(handle, mask, deadline) -> status, observed

Blocks the calling thread until `signals(handle) & mask != 0` or the clock reaches
`deadline` (absolute nanoseconds, as `clock_get` counts; `0` means "do not wait", `u64::MAX`
"forever"). The result `observed` is the signal word when the call returned (also on
TIMED_OUT), but for a wait that a signal ended while the thread slept, which answers the word that ended it (below). NO_MEMORY (nothing changed) when the kernel cannot make the thread's wait record (its admission as an observer: the room of the record and of an answer for it), which it needs before the thread can sleep; `port_wait`, `port_wait_many` and `channel_call` can report it for the same reason, before anything is sent.
Rights: WAIT on `handle`. Blocking: until a signal in `mask` is set, the deadline, or the
process is killed.
Effects: none (waiting changes no signal).
Errors, in order: BAD_HANDLE (also if the handle stops naming anything while waiting);
ACCESS_DENIED (no WAIT right); INVALID_ARGS (`mask` is 0 or has
a bit that is not a signal); TIMED_OUT (the deadline arrived first, or `deadline` was 0 and
nothing in `mask` was set). A wait that a signal ended is OK, with the word that ended it as `observed`, even if another thread cleared the
signal before this one returned (an `interrupt_ack` by a second waiter, say, or an `event_signal` that raises a bit and clears it at once): the
change that sets a signal in `mask` takes every thread then waiting for it off the object's list and records for each the word it saw, in one
step. **Whatever takes a waiter off the list first decides**: a signal first, then the handle closed or replaced, the deadline passing or a
`thread_interrupt` before the thread runs, is OK (the interrupt stays pending for the next blocking call); a handle removed first is BAD_HANDLE,
and a signal raised after that is not this wait's. A wake of any other kind records nothing: the thread looks at the signal as it is then, and
goes back to sleep if nothing in `mask` is set. A thread that `thread_suspend` stops during the wait may be off the list while it is stopped: a
signal raised and cleared entirely within the stop may or may not end the wait. A condition that already holds returns OK at once, even with
`deadline` 0. Only the signals in `mask` end a wait: to stop waiting for a message when the
peer dies, include PEER_CLOSED (`READABLE | PEER_CLOSED`).
Invariants: C3 (no lost wakeup: the check and the sleep are one atomic step), C3b (the wait is an observer on the object's list, registered in the section that checks; it is woken, by id, after the section that satisfies it, and only by it: a signal of another object, the close of another handle and a message for another caller do not wake it).
Tests: `wait_*` in `init`, `closing_many_handles_wakes_no_bystander`, `closing_another_handle_wakes_nobody`,
`a_signal_that_woke_waiters_is_theirs_though_cleared`; host `kcore/tests/observer_model.rs`.

### channel_call(channel, args) -> status, nbytes, nhandles

Sends one request and waits for its reply, in one call. The kernel issues the call a **reply id** (a counter of the caller's channel end, never reused on it), makes the call's **record** on the caller's end in the same hold of the pair's locks that queues the request, and the server answers it with `channel_reply` or `channel_reply_wait` naming the id (`channel_read` returns it in `a3`); the reply is staged **in the record, never in the channel's queue**, and wakes the caller in the same take. **The kernel reads no byte of the request or the reply** to match them: a request may be any bytes, of any length (a call of 0 bytes is allowed), and a plain `channel_write` is never taken for a reply.
`args` points to a 56-byte record in user memory (little endian):

| offset | field |
|---|---|
| 0 | `u64` request bytes pointer |
| 8 | `u64` request handles pointer |
| 16 | `u32` request byte count |
| 20 | `u32` request handle count |
| 24 | `u64` reply bytes buffer |
| 32 | `u64` reply handles buffer |
| 40 | `u32` reply buffer capacity (bytes) |
| 44 | `u32` reply buffer capacity (handles) |
| 48 | `u64` deadline (absolute nanoseconds, `u64::MAX` for none) |

Rights: WRITE and READ on `channel`; TRANSFER on the request handles.
Effects: the request is queued as `channel_write` queues it and the call's record is made in that take (so the reply, which can only follow the request's read, finds it); the reply is taken from the record. Other messages of the caller's end are not touched.
Blocking: until the reply arrives, the peer closes, or the deadline. The caller observes its call's record on its end and the peer going (C3b), so a message for another caller, or any plain message, does not wake it; a reply wakes the call that owns the record only, in the take that stages it; the server the request woke is handed to the caller's hart (L24), after the channel's lock is let go.
**The call ends** when the reply is taken, the deadline passes, its caller is killed or exits, or the peer goes: its record is removed under the caller's end's lock, a reply staged in it and not taken is freed (its bytes off the budget, its handles closed), and the request, if the server has not read it, stays in the server's queue. A `channel_reply` to it afterwards answers CALLER_GONE. **An interrupt (`thread_interrupt`) ends it in one of two ways, decided in one take of the pair's locks (CALL3, OD421):**
- **Before the server read the request** (it is in the server's queue, neither held nor taken out by a read): the request is **withdrawn**: taken out of the server's queue (the queue's counts, its room and the charge go back), the call's record removed, and the handles it carried put back **in the slots they left** (the same values). The call answers **NOT_DELIVERED** and nothing happened. A request a read holds in place, or took out whole (a one-section read), has been read: the call is treated as read, even if that read then fails and puts the request back (the server reads it again and its reply is this call's).
- **After it** (the server's read began): the call is **parked**: its waiter and its priority lend are removed, the record stays on the end (with the reply that comes, staged as always), and the thread keeps it in a **fixed array of four** (`ParkedRef{end, id}`, under the thread's own lock, which comes before `OBJ`). The call answers **INTERRUPTED with the call's id in `a1`** (and in `a3`). **A thread keeps at most four parked calls: a fifth abandons the oldest** (its record is removed, a reply staged in it is freed with its handles closed, and a later `channel_reply` answers CALLER_GONE). A thread's exit abandons every call it keeps (it walks the array of four, nothing else). **Closing the handle a call was made through abandons the calls parked through it, and so does sending it away in a message or replacing it** (not those made through another handle of the same end; a withdraw that puts the handle back does not bring the abandoned calls back): the close walks the end's list of parked calls, which is empty in the common case, never the end's whole map.
A reply that is already staged, or a peer that is gone, is not an interrupt's to report: the call takes it as it always did and the interrupt stays pending. An interrupt already pending when the call begins ends it before anything is sent: NOT_DELIVERED.
**Reserved slots (CALL3).** A call that carries handles keeps the sender's table slots **held** (the transfer's held state, not freed) from the send until the call can no longer be withdrawn: they are freed when the call ends or is parked, and a withdraw puts the entries back into them. The waits and bindings made through the handles end at the send as for `channel_write`. A held slot is no handle (no value names it), counts against the table's limit, is not copied by `process_clone_handles` (the clone has no such handle), and is freed by the table's teardown. A call with no handles pays nothing for any of this.
Errors before anything is sent, in order: INVALID_ARGS (a bad `args` pointer); BAD_HANDLE;
TOO_BIG (request over the limits); WRONG_TYPE, then ACCESS_DENIED (no READ or no WRITE on the channel); INVALID_ARGS
(a bad request pointer); then those of `channel_write` for the request (BAD_HANDLE for a listed
handle, ACCESS_DENIED for one without TRANSFER, INVALID_ARGS for a duplicate, NOT_SUPPORTED,
PEER_CLOSED, SHOULD_WAIT for a full queue; NO_MEMORY when the room for the call's record cannot be made, with nothing sent). **Errors after the request was sent** (it is
not taken back, and its handles have gone): PEER_CLOSED (the peer closed before replying),
TIMED_OUT (the deadline passed first; the call is over, a reply that comes later is answered CALLER_GONE to its server and reaches nobody), INTERRUPTED and NOT_DELIVERED (above), BUFFER_TOO_SMALL (the reply is too big for the capacity; the sizes come back in `nbytes`, `nhandles`, and the call is kept, as below), INVALID_ARGS (the reply buffer or reply handles
buffer is not writable, or stops being writable during the copy), QUOTA (the reply carries handles and the
table has no room); NO_MEMORY (there is no memory to commit a page of the reply buffers or for the kernel's copy of a reply of 1 KiB or more). **A copy that fails keeps the call** (CALL3): the reply stays staged in the record with its handles, the call is parked as an interrupted one is (the same array of four), and **its id is in `a3`** (BUFFER_TOO_SMALL keeps the sizes in `a1` and `a2`); `channel_call_resume` takes the reply with buffers that work. A call takes nothing from its record until the copy has succeeded (OD161), and a reply that another read holds is waited for to the deadline. **The same holds for a reply buffer in a page of a pager's VMO that is not there**: the kernel waits for the page inside the call (the request is never sent twice) and takes the reply again; if that wait ends in an answer (the pager's failure status, PEER_CLOSED when the pager is gone, INTERRUPTED for an interrupt or a kill) the reply is staged still, so the call is kept as above, its id in `a3`. `a3` of a `channel_call` that was not kept is 0.
**The two sections (IPF1, OD326 (5), OD364).** On the fast path the call takes its channel's locks twice: once to queue the request and register
for the reply, once to take the reply, which leaves its record in that section and is copied after it with no lock; a copy that fails puts the
reply back in its record and the full path reads it again and reports. Handles that came with it are in the reader's table meanwhile, but **no value
names them until the copy has succeeded**: no other thread can close, duplicate or send one, so a failed copy puts the message back with all of them.
A queued request or message keeps its place in the queue while it is out (a write meanwhile cannot take it), and a reader of the same end that finds nothing else
there is told SHOULD_WAIT, not PEER_CLOSED, even if the peer has closed; when the copy then succeeds PEER_CLOSED is asserted again (an EDGE binding of it fires once more). The same holds for a `channel_read` of a `channel_call` request. (Each
handle sent also takes its own object's lock once, to end the waits made through the value that left the sender's table, as for `channel_write`.)
The server that read the request runs at the caller's effective priority while the caller is in the call (DC1).
Tests: `channel_call_*` in `init`; CALL3: `an_unread_request_is_withdrawn_with_its_handles`, `an_interrupted_call_is_resumed_and_gets_its_reply`, `a_fifth_interrupted_call_abandons_the_oldest`, `closing_the_channel_abandons_its_parked_calls`; host `kcore/tests/call_records.rs`, `kcore/tests/hot_concurrency.rs` (loom and shuttle: `an_interrupt_races_a_one_section_read_that_fails_and_the_call_is_withdrawn_or_parked`, negative control `fault-withdraw-ignores-out`).

### channel_call_resume(channel, id, args) -> status, nbytes, nhandles

Waits again for the reply of a `channel_call` this thread **kept** (CALL3, OD421): one that answered INTERRUPTED after its server began to read the request, or whose reply could not be copied out; `id` is the id that call returned (`a1` of INTERRUPTED, `a3` of either). `args` is a `channel_call` record: **its request fields are not read** (nothing is sent), its reply buffers, their capacities and its deadline are the resume's. A `channel_call_resume` that is itself interrupted or whose copy fails keeps the call again, as `channel_call` does (its id in `a3`).
Rights: READ and WRITE on `channel` (the handle need not be the one the call was made through; **the call is made through the handle that resumed it from then on**: closing that handle, not the first, abandons it if it is parked again).
Effects: the call is looked up in the thread's array of four and in the end's map by `id` (O(log n)); if its reply is staged it is copied out and the call ends; otherwise the wait is registered on the record again, the thread is in the call again in the donation graph at the call's number and lends to the thread that read the request again, and it sleeps. **It never sends.** The reply is the call's: it may have come while the call was parked.
Errors, in order: INVALID_ARGS (a bad `args` pointer); BAD_HANDLE; WRONG_TYPE (not a channel); ACCESS_DENIED (no READ or no WRITE); **BAD_STATE for an id this thread does not keep on that end** (never kept, resumed already, abandoned by a fifth park, by the thread's exit or by a close of its handle, or another thread's call); then those of `channel_call` after the send: PEER_CLOSED, TIMED_OUT, INTERRUPTED (kept again), BUFFER_TOO_SMALL, INVALID_ARGS, QUOTA, NO_MEMORY.
Tests: `an_interrupted_call_is_resumed_and_gets_its_reply`, `a_failed_copy_of_a_reply_puts_it_back_with_its_handles`.

### channel_reply_wait(args, size) -> status, count, sent

`channel_write` of one message, then `port_wait_many`, in one call (seL4's ReplyRecv, QNX's reply-then-receive; IPF1, OD364): a server replies to
one request and waits for the next with one trap. `args` points to a versioned record of `u64` words, little endian, `size` bytes long
(`abi::reply_wait`; 88 bytes today, 80 in version 1, OD258; a shorter record than 88 reads the missing words as zeros):

| offset | field |
|---|---|
| 0 | channel the message is written to |
| 8 | message bytes pointer |
| 16 | message byte count |
| 24 | message handles pointer (8 bytes a handle) |
| 32 | message handle count |
| 40 | port waited on |
| 48 | packet buffer |
| 56 | packet capacity (1 to 64 records) |
| 64 | deadline (absolute nanoseconds, 0: do not block, `u64::MAX`: none) |
| 72 | packet record size (`port_wait_many`'s `record_size`) |
| 80 | reply id (CALL2: 0 writes the message plainly, as `channel_write`; non-zero answers the call of that reply id on `channel`, as `channel_reply`) |

Rights: WRITE on the channel, TRANSFER on each listed handle, WAIT on the port.
Effects: as `channel_write` then `port_wait_many` (CALL2: with a non-zero `reply_id` in the record, the write half is a `channel_reply` to that call, and its errors include CALLER_GONE, with nothing waited for). `sent` is 1 once the message is queued, whatever the status then says, and 0 when it was not.
The thread the message woke is handed to the caller's hart if the call blocks (L24).
Blocking: as `port_wait_many`.
Errors, in order: INVALID_ARGS (`size` below 80 or above 4096, or `args` not readable); NOT_SUPPORTED (a byte past the record's 88 that is not
zero); then those of `channel_write` for the message (and, with a reply id, of `channel_reply`, CALLER_GONE among them), with nothing sent and nothing waited for: TOO_BIG, BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED,
NOT_SUPPORTED, INVALID_ARGS, PEER_CLOSED, SHOULD_WAIT, QUOTA, NO_MEMORY; then, with the message sent, those of `port_wait_many`: INVALID_ARGS,
BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED, BUFFER_TOO_SMALL, INTERRUPTED, TIMED_OUT, NO_MEMORY.

Once the message is sent the call is never made again by the kernel or asks the caller to: a page of the packet buffer that a pager has not
supplied, or that a walk holds off, is waited for inside the call, and a pager's failure is then its status.
Tests: `reply_and_wait_*`, `channel_call_takes_two_sections` and `a_failed_copy_of_a_reply_puts_it_back_with_its_handles` in `init`.

### The bootstrap handle

Every process starts with exactly one handle, **handle value 1**: a channel endpoint, the
bootstrap channel, whose other end the creator keeps (OS-ARCHITECTURE section 9). It has
the default channel rights. Everything else a program is given arrives as a message on it.

## Memory objects and processes (S3c-2a)

### Objects

A **VMO** (memory object) is a lazily committed run of pages (1 page up to the user half, `abi::user::TOP` bytes: the
limits are the job's page quota and the memory there is, not a constant), zero until written, that can be read and written by handle and mapped into
processes. Rights: DUPLICATE, TRANSFER, READ, WRITE, EXECUTE, MAP. A **process** object
is a handle to an address space, a handle table and (once started) a thread. Rights:
DUPLICATE, TRANSFER, INSPECT (exit code), WAIT and the process rights (START, MAP_INTO, THREADS, KILL, SUSPEND, EXCEPTION, CLONE_FROM; no MANAGE, AC2). A process raises
the signal **TERMINATED** (bit 3) when it has ended: after its last thread has gone, its handles are closed (and what they alone held is released), its memory
is freed and its job has been credited for all of it (T308), so a reading of the job (the JOB topic of `object_get_info`) taken once TERMINATED is seen is exact, but
for the process object itself (its object count and kernel bytes), which a handle to it keeps until that handle is closed, and for the pages of a VMO of more than
64 committed pages that died with it, which come back, with their charge, when the kernel's memory worker has drained them (OMM4, as after `handle_close`). **Closing the last handle to a process
kills it** (so a creator that drops its handle cannot leave an unmanageable process behind);
closing the last handle to a VMO frees it once nothing maps it.

### vmo_create(bytes, job, flags) -> status, handle

**QUOTA or NO_MEMORY from this call can be transient** (SFU7, OD306): the refusal is answered at once, asks the collector for a pass in the section that refused it, and a retry after a collection may succeed ("Object lifetime").

New zero-filled VMO, **charged to a job for its whole size when it is made** (OD192, T297): `job` is
a job handle with MANAGE, or 0 for the caller's own job (a creation policy that denies VMOs there is ACCESS_DENIED, after the handle checks). The charge is the VMO's pages and the leaves of its page index (one leaf of kernel bytes per 64 pages, `kcore::pagemap::LEAF_BYTES`: 780 bytes, its 64 slots at their size class and its share of the index's chunks), and the machine's commit is charged the kernel heap's frames for those leaves (OD228: `kcore::pagemap::PROMISE_LEAF_BYTES` a leaf, kept by the heap as headroom only a build of a promised leaf takes; a commit with no room for them is NO_MEMORY), so a touch of any of its pages afterwards takes a frame the machine has promised and never fails for want of one, and never charges anyone. `flags` (MM6): bit 0 `RESIZABLE` makes the VMO's size changeable (`vmo_set_size`); bit 1 `RESERVE` makes a **reserve** VMO (OD192): nothing is charged for its pages when it is made, `vmo_commit` commits pages and charges them, and a touch of a page nobody committed is a page fault that ends the process (a `vmo_write` of such a page is BAD_STATE, a `vmo_read` of it reads zeros, and a kernel copy to or from it through a user pointer is INVALID_ARGS); bit 2 `LARGE` makes a **large-page VMO** (T318, OD235 (6), NT's `MEM_LARGE_PAGES`; ABI version 8; see below); any other bit is INVALID_ARGS. The handle carries the VMO rights (DUPLICATE, TRANSFER, READ, WRITE, EXECUTE, MAP, RESIZE; a LARGE VMO's handle has no RESIZE), and **COMMIT only for a RESERVE VMO** (OD213 (6), T307: RESERVE is the opt-in, since committing an ordinary VMO spends nobody's quota; the right to charge a job by committing is the RESERVE creator's, to narrow away before handing the VMO on). The size is in bytes, rounded up to whole pages (the VMO topic of `object_get_info` reports the rounded size). Errors: INVALID_ARGS (`bytes` is 0 or
above `abi::user::TOP`); BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED (`job`: no MANAGE, or a creation policy that denies VMOs there or above it); QUOTA (the job's pages, kernel bytes or objects: a job at one of its limits, or one above it); NO_MEMORY (the machine's commit limit: no more pages can be promised, or the object cap). A refused create changes nothing. **LARGE** (T318): `bytes` must be a whole number of 2 MiB blocks (`abi::vmo_flags::LARGE_BLOCK_BYTES`) and LARGE comes alone (not with RESIZABLE or RESERVE): INVALID_ARGS otherwise. Every block is committed **at the call**, as 512 physically contiguous frames aligned to 2 MiB taken from the allocator, zeroed and entered in the VMO's index (the call takes them a block at a time, with the locks let go between blocks, so it is not an atomic step for the machine, but the VMO is not reachable until it is whole); the VMO is charged whole as an ordinary one is (its pages, its index leaves) and its pages are also counted as the job's **large pages** (the JOB topic's `large_pages_used`), which the job and every ancestor may hold only up to their `large_pages` limit (the eighth word of the limits record: `u64::MAX` none of its own, 0 none allowed; the grant NT makes with `SeLockMemoryPrivilege`): QUOTA when that limit is spent; NO_MEMORY when the allocator has no aligned block (large pages need contiguous memory, and a machine that has run a while may have none: NT's `MEM_LARGE_PAGES` fails the same way), with every block taken so far given back and nothing charged. A LARGE VMO is never reclaimed or swapped, has no child (`vmo_create_child` refuses it), is never resized or decommitted (it is not RESIZABLE and its handle has no RESIZE: `vmo_set_size` and `vmo_decommit` refuse it, see their entries), and is not a pager's, device or DMA VMO. A mapping of it uses 2 MiB leaves (`process_map`, below). The machine's commit limit is its RAM less the kernel's own reserve, which is outside the ledger: since T255 (OD216) the kernel's heap, the IOMMU's frames and the kernel-stack slots are charged against the commit as the kernel's own, and the reserve is only what the commit cannot cover (the stack window's page tables, the harts' frame caches and the class-N reserve the heap draws on for what must not fail, OD223, sized from the harts and the user-thread backstop: `debug_stat` 236 and 240), so a user's commit can be refused (NO_MEMORY) by the kernel's own use, and the kernel's heap by the users'. Tests: `vmo_*` in `init`, `kcore/tests/commit_model.rs`, `a_machine_filled_from_several_jobs_is_refused_at_calls_and_no_page_fails`, `a_touch_of_an_uncommitted_reserve_page_ends_the_toucher`; LARGE: `kcore/tests/large_vmo.rs`, `vmo_create_large_rows` and `a_jobs_large_page_limit_is_the_eighth_word` (`ksys/tests/vmo_calls.rs`), `a_large_vmo_maps_with_no_level_zero_tables`, `a_large_vmo_refuses_children_and_partial_protect` and `a_jobs_large_page_limit_refuses_one_more` in `init`.

### vmo_read(vmo, offset, buffer, length) / vmo_write(vmo, offset, buffer, length) -> status

Copy between a VMO and user memory. Rights: READ / WRITE. Errors, in order: BAD_HANDLE;
WRONG_TYPE; ACCESS_DENIED; INVALID_ARGS (a bad user pointer, or the range does not lie
inside the VMO: `offset + length` wraps or exceeds its size; a zero `length` is allowed
anywhere inside or at the end). `length` is limited to `MAX_MSG_BYTES` per call (TOO_BIG).
Nothing is written on an error. **A `vmo_read` of a page up a chain of copy-on-write links is sliced** (VID4): the climb for a page is `mapwalk::WALK_BUDGET` (128) links a slice, and the family's section ends between slices (`MemAccess::end`), so the family's lock is held for no more than a slice; a read of a deep chain is therefore **not one atomic look at its pages** (a write that lands between two slices is seen by the pages after it), a page a pager owes or that is out on swap found after earlier pages were copied still answers as below (the bytes copied are dropped), and the call has no preemption window between slices (its work is bounded by the chain's length, each link a unit). **A `vmo_write` is all or nothing** (V2, T307 B): every page it writes is committed before a byte is copied, and a
refusal part-way (for want of frames, of memory for the page index, or of the job's kernel bytes for an index leaf: the codes `vmo_commit` gives)
gives back every frame and leaf this call took, so the VMO, the free frames and the job ledger are exactly as before; a page of a family member
that is only inherited and that no other member sees is taken over from the hidden node (no frame) only after everything that can fail has been
done. A page of a RESERVE VMO that was never committed (`vmo_create`) and a page a pager owes (below) are found before anything is done. A
read-only child (`vmo_create_child`) cannot be written (ACCESS_DENIED). **`vmo_write` under the code-creation policy** (T384, `abi::deny::MAKE_EXEC` of the **caller's** job; one read of the lock-free policy and a constant-time look at the VMO, after the handle checks): the write is ACCESS_DENIED, and writes nothing, while the VMO has an executable mapping in any space (the bytes would be code the moment they land); otherwise it is made and **marks the VMO written for good** (the mark is made after the bytes are copied in and before they are written, and stays if the write then fails: it only ever refuses more) (`Vmos::code_written`), so a job under the policy never maps or raises it to executable (`process_map`, `process_protect`, `process_clone_region`). A caller whose job is not under the policy writes as ever and leaves no mark. **A page of a pager's VMO that nobody has supplied** (MM9): the kernel asks the pager, waits with no lock held until the page is supplied (or the pager fails or dies, or the thread is killed or interrupted), and **makes the call again** (NR1: nothing changed before the page was met, so the caller never sees a refusal for it) or, when the pager failed the page, answers the pager's status. A `vmo_write`, `vmo_commit` or `vmo_read` over several absent pages asks the pager for the whole run of absent pages from the first (as far as its range goes) in **one request**, and is made again once **when the pager supplies the run whole**; a pager may supply fewer pages than it was asked for (the first supply wakes the call, which is made again and asks for the pages still absent in a new request: a pager that supplies in pieces, as `fsd` does in supplies of 32 pages, sees the remainder asked for again, and skips the pages it has supplied since). The same holds for a user pointer into such a page, in every call that copies from or to user memory (`channel_call` waits for a page of its reply buffer inside the call, so the request is never sent twice). A call that was interrupted (`thread_interrupt`) during that wait reports the interruption as any blocking call does and takes the flag; a **fault** ignores `thread_interrupt` and leaves the flag for the next blocking call.

**Where the call takes effect** (P1, Q-b12, OMM3): `vmo_read` and `vmo_write` are linearised at the handle's lookup, which reads the caller's table with no lock in one epoch read section and gives the VMO. A `handle_close` of the last handle that completed before the lookup is BAD_HANDLE; one that completes after it does not stop the call, which reads or writes the VMO it found (a VMO a region still holds is still there). A VMO's id is never valid again once the VMO is gone: a call whose VMO went meanwhile answers BAD_HANDLE. **A `vmo_write` is planned, then applied** (VID4, OD424): the pages it needs from the family's chains are found a slice at a time (`mapwalk::WALK_BUDGET` links a slice, the family's section ended between slices, so the call takes the family's lock **more than once**), and the write takes effect at the **apply**, in one bounded hold in which nothing is climbed: a change to the family between two slices (a write, a SNAPSHOT, a merge, a decommit, a new reader of a frame the write would take over) makes the plan begin again, twice at most, and after that it is made in one hold, so a call is never refused for it (no RETRY, no new status) and the bytes are written as they are at the apply. A call that fails changes nothing, as before.

### vmo_read_async(vmo, offset, length, job) -> status, request

**A read that never blocks its caller (AVR2, OD416; ABI 25.7).** `vmo_read_async` makes a **read request**, a kernel object (`KObj::ReadRequest`, topic READ_REQUEST (9), kind 18), that reads `length` bytes of the VMO from `offset` into a buffer **of its own** and says when it is done; `vmo_read_result` gives the bytes and the outcome. The call returns at once whatever backs the VMO: the request waits for a page a pager owes, or one that is out on swap, **one page at a time as a node of that pager's index** (INVARIANTS PG1, AR1), and the thread that ends the wait (the supply, the failure, the pager's death, the answer of a swap read, a decommit or a shrink, the destruction of a pager VMO: BAD_HANDLE for the waits for every page of a pager VMO whose last reference went, **by whatever path drops it**: the object's destruction, an unmap, a process's end, or the cascade of a PRIVATE child's close that frees its pager parent. `Vmos::release_last` leaves a note (the VMO's uid and its pager's object, in room made when the pager VMO was made, so a free never allocates and a note is never lost) and the notice queue's consumer, the memory worker, ends the waits after the family's section, under the pager's `OBJ` alone, a thread's wait too. A request on a private child waits under the pager VMO's key (the root of the family the access went through), so it ends when the pager VMO goes; a child that goes alone, with its pager VMO alive, ends no wait (the index finds waiters by key range, never by their reader): its read ends BAD_HANDLE at the page's own event, when its step finds the child gone, and its owner's close cancels it at any time) runs the request's next step; no thread, no timer and no poll waits for it.

`vmo_read_async` errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (no READ on the VMO); then the job `a3` as `vmo_create`'s (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED for no MANAGE or a creation policy that denies read requests: `deny::READ_REQUEST`, 1 << 13); INVALID_ARGS (`length` 0, or the range outside the VMO: `offset + length` wraps or exceeds its size); TOO_BIG (`length` over `MAX_MSG_BYTES`); NOT_SUPPORTED (a device VMO, whose pages are not memory); QUOTA (the job's kernel bytes or queued bytes, or its objects); NO_MEMORY (the object's room, the record or its buffer: **every QUOTA is answered before any of these allocations is tried**, the buffer being made last). **Nothing is made on an error**: the ledger is as before. The request is charged **to the named job** (the record as kernel bytes, the buffer as queued bytes (IpcBytes), both **as the allocator holds them** (`job::charged_bytes`: the size class, or the run of frames; a read of 5,000 bytes is charged 8,192), and one use of the job so that it outlives the request), all or nothing, and credited back by the one free; **there is no count of requests**, the job's limits are the only bound. The handle has the rights `WAIT | READ` and neither DUPLICATE nor TRANSFER (`object_get_info`'s READ_REQUEST topic needs READ, not INSPECT, which the handle has not; HANDLE_BASIC needs none); the signal READABLE is raised when the request is complete.

**The first step runs in the creating call**, after its section: an anonymous VMO's request is complete when the call returns; a request whose first page is owed registers with the pager and the call returns. **Every outcome of the read is the request's**, never the call's: OK; the status the pager failed the page with (`pager_fail`); PEER_CLOSED (the pager died, or no pager can supply the page); BAD_HANDLE (the VMO went); INVALID_ARGS (the VMO shrank below the range); **a file VMO a pager made (FILE, STR3) is read up to its content size at the time of each run (a run that began before a cut keeps the bytes it read: they were the file's when it read them), and the request answers short: OK with fewer bytes than `length` (`vmo_read_result`'s `actual` and the bytes are the ones moved; 0 for a range at or past the end)**; NO_MEMORY (a swap read that finds no frame with nothing in flight and nothing to write out: PG4 S5, at once). A read that fails returns no byte.

**Closing the handle is the cancel**, in every state: a complete request is freed; a request waiting in a pager's index is taken out of it (under that pager's `OBJ`) and freed; a request a thread is stepping at that moment is marked closed and the stepper, whose next move is to register or complete, finds the mark, frees it and gives the job back, so the record is freed **exactly once** (AR1). A process's death closes its handles and so cancels its requests; the pager's death, a failed page or a shrink complete them. A page supplied after a close is no one's. The call's work is capped by `MAX_MSG_BYTES` (the buffer). **A step allocates nothing**: it copies straight from the frames into the request's buffer (atomic words: eight bytes a store, no staging copy and no chunk on the stack), a section of the family for each run of 16 KiB (`ksys::aread::STEP_BYTES`, and for each slice of 64 pages' climb within it), no lock held between two; the only wait in a step is the wait for a walk that holds a page off (a SNAPSHOT's, a supply's: `Fenced`), as `vmo_read` waits, **which a kill of the thread running the step does not end** (a request is never ended by an interruption, and the request is another process's when an ender runs the step).

### vmo_read_result(request, buffer, capacity) -> status, outcome, actual

Copy a complete read request's bytes into user memory (the request is `vmo_read_async`'s, above). Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (no READ); SHOULD_WAIT (the request is not complete: nothing changed); BUFFER_TOO_SMALL (the read succeeded and `capacity` is below its length: nothing changed); NO_MEMORY (the copy's room); INVALID_ARGS (a bad user pointer). On success `a1` is the outcome (0 for OK, else the status code of the read's failure as a signed number) and `a2` the bytes copied (the length for OK, else 0). The result may be read any number of times. **The handle is resolved once**: the first look (under the request's own `OBJ`) finds the object, the outcome and the length; the room is made with no lock held; the bytes are copied in pieces of 4,096 bytes, the request's `OBJ` retaken for each (interrupts off for a piece alone, KW1), by the object the first look found, which answers BAD_HANDLE if the handle was closed in between (the caller's own doing); then the copy to the buffer under the caller's address-space lock.

### vmo_decommit(vmo, offset, length) -> status

**A decommit or a shrink of a RESERVE VMO that inherits is planned, then applied** (VID4, OD424): each step of at most 64 pages finds, a slice at a time (the family's section ended between slices), which of its pages an ancestor shows, and credits at the apply, in one bounded hold; a change to the family between two slices makes the step's plan begin again (twice at most, then one hold), and the credit is as the unsliced step's on the family as it is at the apply. No new status.

**A pinned page is kept** (T323, OD253, INVARIANTS PIN1): a page whose frame is pinned (`iodomain_map` pins what a device may reach) is not given back by a decommit, whatever the VMO, and stays committed and charged: the call takes the rest of the range, credits nothing for the kept page, and answers **BAD_STATE** (as for a pager's page that is kept, T317), and the page's mappings are taken down with the range and come back at the next touch. A **shrink** (`vmo_set_size`) takes a pinned page past the new end out of the VMO all the same, and the frame stays allocated through the pin's own reference until `iodomain_unmap`. Give back the pages `[offset, offset + length)` of a VMO (MM6): every mapping of them, in every address space, goes and every hart that ran an address space that mapped them drops its translations (the shootdown goes to the harts in the changed spaces' `ran_on`, TLB2) **before** any frame is freed, then the VMO drops its references and the frames return to the allocator. **An ordinary VMO keeps its charge** (OD192: it was paid for when it was made, and the pages are taken again, uncharged, by the next touch); **a RESERVE VMO gives back the charge with the frames**, and a touch of the range afterwards is a fault until `vmo_commit` commits it again. The range reads as zeros afterwards, through a mapping (an ordinary VMO's page faults in again as a fresh zero page; a member of a family with a parent maps the shared zero frame for a read) and through `vmo_read`. Pages that were never committed cost nothing. Rights: WRITE and RESIZE (T326, OD241: a writable handle without RESIZE, a file server's, is ACCESS_DENIED). `offset` and `length` must be page aligned and `length` not 0 (INVALID_ARGS), the range inside the VMO (INVALID_ARGS). Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED; NOT_SUPPORTED (a device, DMA or LARGE VMO: their frames are fixed, T318); INVALID_ARGS; BAD_STATE (a process of another job than the VMO's has a mapping that covers part of the range: V1, INVARIANTS: such a process holds its mapping on the promise that touching it never fails on the VMO's job; nothing changes; a decommit of a pager's VMO is not refused for this, OD234: the pager serves the next touch, and nor is a shrink of one, T317); and, for a pager's VMO, **a page that is dirty or in transit is kept** (the pager's only copy: INVARIANTS PG2): the clean pages of the range go as above and the call then answers BAD_STATE, so the pager writes the pages back and decommits again). **The range goes in batches of 64 pages** (T207): each batch is unmapped everywhere, shot down and freed under the locks, and the call lets other threads run between two batches; the VMO is *busy* meanwhile, so a second decommit or shrink, a child, a supply, a seal, a walk's begin and a mapping of it by a stranger's job **wait for it**: the VMO has one *holder* at a time (a range call's or a walk's, which names the thread that runs it, NR2, OD419), and a call it refuses sleeps on the holder, lending it its priority, until its end and is then made again by the kernel, so the caller sees no refusal. The memory-pressure drop of a pager's VMO is a range call too (its holder is the thread that runs the pass, or none to lend to on an idle hart: the pass cannot be switched out and ends within its bound). A fault inside the range after the batch that covered it brings a fresh page that stays; a fault ahead of the batches is taken away with the rest. A batch that needs a hole finds the leaf for it already paid (a child pays for its whole index when it is made), so a decommit of an ordinary VMO or of a child charges nothing and the only refusal left is NO_MEMORY for the kernel's own bookkeeping (the batches before it are done: the call may be repeated). For a member of a family (MM8) a page inside the window it inherits becomes an explicit hole: it reads zeros whatever its parent shows now or later, and a read maps the shared zero frame, uncharged; the hole's slot (8 bytes) is kernel bookkeeping not charged to the job, as the page index of any VMO is. Outside that window the pages simply go. The mappings stay (the regions keep their length); only the pages go. A decommit that finds nothing mapped anywhere costs no shootdown. Tests: `vmo_decommit_and_resize_from_user_mode`, `kcore/tests/vmo_ops_model.rs`.

### vmo_create_view(vmo, rights, job) -> status, view

**A view (STR7, OD396; ABI 27.4).** A second object on the same VMO, for a file server to hand its clients: what a client does through the view (a stream made from it, a mapping, a PRIVATE child, a read request) is **outside** the server, and the kernel counts it, so that the server learns when nothing outside holds the file and it may free it. The view's handle carries `rights` (`Rights::SAME`: the source handle's; else a subset of them that a VMO handle may carry, as `handle_duplicate`'s: EXECUTE only if the source handle had it); the object is charged to `job` (a handle with MANAGE, or 0 for the caller's own) as one object and no page. The file's **maker** is the object that gave the VMO its first content size (`vmo_set_content_size` through a handle that is not a view): the kernel remembers it (`FileRec::server`), and its own object, and no other, carries the signal **NO_HOLDERS** (bit 13) as a **level**: up while `outside` is 0 (and from the first content size, if nobody holds the file yet), down while it is not.

**What is counted** (`outside`, in the VMO topic; INVARIANTS ST5): each view object, each stream made from a view, each **region** mapped through a view (a split is one more; the count follows the region entries, so a clone of the mapping that shares the VMO is one too and the unmapping of the last page of a mapping ends it), each PRIVATE child made from a view (counted with the EXECUTE its handle was made with, so `exec_out` says whether anything can run the file's bytes through it; until its last reference goes: a SNAPSHOT child is not counted, its pages are independent of the file's after the hidden node), and each read request made from a view (until its object is destroyed). **Not counted:** the maker's own object, the streams made from it and mappings through it: they are the maker's. `exec_out` counts the views made with EXECUTE and the regions through a view that execute, and `write_out` the views, streams and regions that allow WRITE: **each falls in the call that ends the last one that held it, before that call returns** (a `handle_close`, `process_unmap`, a kill's teardown); the creation rights are what a view counts, even if a duplicate of its handle was narrowed after.

**The signal.** The count falls to 0 in the section of the closing call, which posts one note for the file (the room is made with the file's record: the close never allocates, and does not wait); **the memory worker** settles the level under the maker's `OBJ`: it reads the count again there, and raises NO_HOLDERS only if it is still 0. The call that raises the count from 0 (`vmo_create_view` is the only one: every other holder is made from a view, which is itself counted, and one that is made from a view whose close came first, a `process_map` (or its REPLACE) resolved before the close, finds the count 0 in the section that adds it and is refused with BAD_HANDLE, as if the close came first) lowers the level in its own call, under the same `OBJ`, from the count read there; so however a last close and a new view interleave, **the level ends true to the count** (`kcore/tests/holders_loom.rs`). A maker closes its handle after NO_HOLDERS **without a recheck only if it made no view since**: it makes every view itself, from one thread, so the count in the VMO topic says whether it did. **WAIT on a file's maker.** Waiting for NO_HOLDERS needs WAIT on the maker's handle, and **only the handle `vmo_create` returns carries WAIT** (`Rights::VMO_MADE`; a VMO's default set is without it): a child's, a view's (unless the source handle has it and `rights` keeps it: a view's object carries no NO_HOLDERS, so WAIT on it sees nothing), a received or a kernel-made VMO's handle has none, and rights only shrink, so no handle gains it; a handle made before STR7 changes nothing. What WAIT on the maker shows is the one bit the same handle's INSPECT already shows (`outside` in the VMO topic, zero or not), at the time it changes: no other client's activity, no address, no count. A maker whose object is destroyed first leaves the file with none: no note is posted from then on, and the holders go on being counted.

Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (the handle lacks DUPLICATE, or `rights` are not a subset of the handle's); INVALID_ARGS (`rights` has a bit no VMO handle has); then the job `a2` as `vmo_create`'s (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED for no MANAGE or a creation policy that denies VMOs); BAD_STATE (the VMO has no content size: it is not a file); QUOTA (the job's objects or kernel bytes); NO_MEMORY. **Nothing is made on an error.** Tests: `vmo_create_view_checks_its_arguments`, `a_file_server_hears_when_the_last_client_handle_goes`, `a_mapping_alone_keeps_a_file_held`, `a_killed_clients_holds_are_given_back`, `a_view_made_after_the_signal_lowers_it`, `kcore/tests/vmofamily_model.rs` (`a_files_outside_counts_equal_a_recount_of_its_holders`), `kcore/tests/holders_loom.rs`, `kcore/tests/stream_work.rs`.

### vmo_set_content_size(vmo, bytes) -> status

**The content size (STR1, OD394; ABI 27.2).** An ordinary VMO may have a **content size**, a byte count kept with its pages (`Vmo::file`, a `FileRec`): the length of the file the VMO holds, which the page-rounded size cannot say. It is made by this call and **changes only under the VMO's family lock, with the bytes it covers** (INVARIANTS ST1). Needs RESIZE on the handle. **The first size a VMO is given adopts what the VMO holds** (a server writes the file's bytes with `vmo_write`, then says how long it is): nothing is zeroed. A later **growth** reads as zeros from the old end: the section that raises the size zeroes `[old size, the end of the page that holds it)` (bytes a shrink or a write past the end left in the page), whole swapped pages are dropped, a tail page that is out on swap is waited for (the swap's need, as a read waits), and pages the VMO inherits from a parent are cut off at the gap's first whole page. A **shrink** forgets the bytes past the new size (a later growth shows zeros there). A VMO that can be resized (RESIZABLE) is grown to hold the new size (charged as `vmo_set_size` charges: QUOTA or NO_MEMORY, nothing changed); one that cannot is INVALID_ARGS for a size past its own. A VMO shrunk by `vmo_set_size` has its content size cut to its size. The object topic's VMO record reports `content_size` and `modified_ns` (the time of the last change of the content).

**A file VMO a pager made (`pager_create_vmo` with FILE; STR3, ABI 27.5)** has this call too, with RESIZE, and its **cut is allowed with children and mappings**: the section that lowers the size **lowers `content` first** (a reader is short at once, a touch of a page past the new `last` fails with no request), then the pages `[new last, old last)` are dropped in slices as a shrink's are (**dirty ones too**: the file lost them; the mappings of them go and every hart's translations before any frame is freed; the charge of every page goes back exactly), and the waits for them end **by looking again** (the waiters are woken as a supply wakes them, from the new end to the VMO's size, **before** the hold is let go, whatever the batches came to): a faulting thread takes its PAGER exception with cause INVALID_ARGS, a `vmo_read` or `vmo_write` by handle is INVALID_ARGS, a `stream_readv` is short, a read request answers short, and a growing stream write plans again. A PRIVATE child keeps the pages it owns and asks the parent's rule for the rest. The page that holds the new end has the bytes after it zeroed, so a growth never shows them again (INVARIANTS ST1). **While the cut's slices run the VMO is held** (a range call's hold, NR2): another cut, a growth, a decommit, a stream write that ends past the new content size and a pager's supply wait for the hold's end (the fence wait: the caller sees no refusal and no timeout). The VMO's size in pages is not touched by a cut or a growth (it is the largest size). A growth over a page the pager still holds is the pager's: it supplies zeros past the old end. Errors as below, and for a file VMO a pager made: NOT_SUPPORTED does not apply and `bytes` past `abi::user::TOP` is INVALID_ARGS.

Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (no RESIZE); NOT_SUPPORTED (a device VMO, a pager's or one with a pager above it, a LARGE one, one that hides children, or a RESERVE child: none of them has a content size); ACCESS_DENIED (a read-only VMO: a child sealed or made read-only); INVALID_ARGS (`bytes` past the user limit, or past a VMO that cannot grow); QUOTA; NO_MEMORY; INTERRUPTED (a kill or an interrupt ended the wait for a page of the old end that is out on swap: nothing changed). Tests: `stream_calls_check_their_arguments`, `a_content_size_is_byte_exact_and_a_regrowth_reads_zeros`, `kcore/tests/stream_model.rs`.

### stream_create(vmo, flags, seek, job) -> status, stream

A **stream** is a handle's view of a file VMO: its **flags** (`abi::stream::READ`, `WRITE`, `APPEND`) and a **seek offset**, shared by every handle that names the stream (`handle_duplicate`, a transfer, a cloned table), as a descriptor's offset is. The kernel object is `KObj::Stream` (kind 19, topic STREAM (10)); the stream's record lives in the VMO's file, under its family's lock, and the object holds the VMO and the record's key. Errors, in order: INVALID_ARGS (`flags` with a bit the call does not know, or neither READ nor WRITE); BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (the VMO handle lacks READ or WRITE for a flag that asks for it); then the job `a3` as `vmo_create`'s (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED for no MANAGE or a creation policy that denies streams: `deny::STREAM`, 1 << 15); INVALID_ARGS (`seek` above `abi::user::TOP`); BAD_STATE (the VMO has no content size: made none by `vmo_set_content_size`, or it cannot have one: a device VMO, a pager's or one with a pager above it, a LARGE one, one that hides children, or a RESERVE child); QUOTA (the record is charged as kernel bytes to the named job, with the object); NO_MEMORY. **Nothing is made on an error.** The handle's rights are DUPLICATE, TRANSFER, INSPECT and the READ and WRITE its flags name. Closing the last handle destroys the stream: threads waiting for its seek hold are told it is gone (BAD_HANDLE), its record leaves the file and its reference on the VMO goes. Tests: `stream_calls_check_their_arguments`, `a_stream_is_shared_by_dup_and_by_a_cloned_table`.

### stream_seek(stream, whence, offset) -> status, position

Set the stream's offset to `offset` from the start (`abi::stream::SEEK_SET`), from its present offset (SEEK_CUR) or from the content size (SEEK_END), and return it; `offset` is signed. Takes one section of the VMO's family and **no hold**: only a transfer that uses the stream's own offset takes the stream's hold. Needs no right beyond a handle to a stream. Errors, in order: BAD_HANDLE; WRONG_TYPE; INVALID_ARGS (a `whence` the call does not know, or a position below 0 or above `abi::user::TOP`). Test: `stream_calls_check_their_arguments`.

### stream_set_flags(stream, flags) -> status

Set or clear APPEND on the stream (`flags` is `abi::stream::APPEND` or 0). READ and WRITE are the stream's for life. Errors, in order: BAD_HANDLE; WRONG_TYPE; INVALID_ARGS (any other bit). Test: `stream_calls_check_their_arguments`.

### stream_readv(stream, args, size) / stream_writev(stream, args, size) -> status, count

Move bytes between the caller's memory and the file. `args` is a **versioned record** of `size` bytes (`abi::stream::ARGS_BYTES`, 32): `version` (`ARGS_V1`, 1), `iov` (a pointer to `iov_count` pairs of `(pointer, length)`, 16 bytes each), `iov_count` (at most `abi::stream::IOV_MAX`, 1,024) and `offset` (the file offset of the transfer, or `abi::stream::AT_SEEK`, `u64::MAX`, for the stream's own offset, which the call then moves past the bytes it moved). The total length is at most `abi::user::TOP`. Needs READ (`stream_readv`) or WRITE (`stream_writev`) on the stream handle. A read stops at the content size; a read at or past it moves nothing and answers OK with count 0. **A write at the end of the file grows it**: a resizable VMO is grown in the section that writes the bytes (charged as `vmo_set_size`; QUOTA or NO_MEMORY with nothing written), a VMO that cannot grow takes the bytes that fit, and a write with no byte that fits is INVALID_ARGS. A write past the content size leaves **zeros in the gap**. The content size and the bytes it covers move together, in one section of the VMO's family.

**The work is in chunks of at most 64 KiB** (`abi::stream::CHUNK`), each one section of the family (the plan sliced as `vmo_write`'s, VID4, the apply in the section where it ends): no section copies more than a chunk, and the work of a call is in proportion to the bytes it moves, whatever the VMO's other streams. A write's first chunk is copied from the caller with **nothing held**, so a page a pager owes of the buffers is waited for as `vmo_write`'s is; later chunks are copied while the holds below are held and **no wait is made for a source page**: a page that is not there ends the call with the count so far, so a caller cannot keep a hold by never supplying memory. Between two chunks there is a switch point at which a kill or an interrupt ends the call. A write is a write for the code-creation policy (T384: `deny::MAKE_EXEC`): refused ACCESS_DENIED while the VMO has an executable mapping, else it marks the VMO written, once a chunk.

**Partial success (the exception beside `channel_read`'s).** Once a byte has moved, anything that stops the call (a bad buffer after good ones, a VMO that cannot grow, a source page that is not there, an interrupt, a kill, the stream going) ends it with OK and the count of the bytes moved; with none moved it answers the status. A call that moved bytes is **never made again** from its original registers: the kernel waits inside the call for a page the call's own pager owes before the first byte moves, and the sections are all or nothing. A byte "moves" when it is written to the file or copied to the caller; the stream's offset is moved past the bytes that did.

**Grants (STR2, OD394; ABI 27.3).** A file VMO that a pager allows the growth of (`pager_attach_grants`) has a **limit**, a whole number of pages never below its content size (INVARIANTS ST4): a write whose chunk ends past the limit **writes nothing of that chunk**, posts **one** GRANT request for the range from the limit to the end of the whole write (`abi::pager::GRANT`; the key the pager gave, the limit as offset, the bytes in pages as length; one request per page however many writers wait for it, none for a write inside the limit), and **sleeps until** the pager answers `pager_grant`, answers `pager_fail_grant`, dies (PEER_CLOSED; a pager that became a swap area answers BAD_STATE), the server's own `vmo_set_content_size` raises the limit over the page, or a kill or an interrupt ends the call (the call holds the VMO and the stream, so neither goes away under it). A file whose pager died keeps its limit and cannot name another pager (`pager_attach_grants` is BAD_STATE): only `vmo_set_content_size` grows it. It holds the append hold it took (and the stream's hold) while it waits and **no lock and no stop point**; the wait has no deadline. A grant that covers only part of the range ends the wait: the write goes on as far as the new limit and asks again, for the rest only. **A refused range** (`pager_fail_grant`) ends the write as partial success does: the bytes the limit already holds are written and the call ends OK short, and with no byte moved the status is the call's. Under the limit a write is as before, with no message per write: a thousand small appends inside one grant send nothing.

**The holds** (INVARIANTS ST2, ST3; `kcore::hold`). A write takes the file's **append hold** if the stream has APPEND (the write lands at the content size, whatever `offset` says) or if its range ends past the content size when it starts, and keeps it for the whole call, so that an append is one piece and a write past the end cannot split one; a write within the content size takes none. A call that uses the stream's offset (`AT_SEEK`) takes the stream's **seek hold** the same way, so two threads that share a stream do not interleave; **the stream's hold is taken first, then the file's**. A holder rereads the content size in each section; `vmo_set_content_size` takes no hold. A thread that finds a hold taken waits in order (a node on its own stack, first in, first served; no thread is woken but the first waiter, once, at a release), and **the holder runs at the best priority waiting** (one donation edge from the first waiter, carrying the best of them by a 64-bit mask and counts: constant work at a hand-over; a waiter killed or interrupted leaves in constant time). The waits are for the holder's release only, with no timeout and no poll; the hold is bounded by the holder's own work, and a wait for a hold is not a suspend point of the holder's other holds. A wait for the stream's hold ended by a kill or an interrupt is INTERRUPTED (nothing moved).

Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (no READ or WRITE on the stream handle; a write into a read-only VMO or one an executable mapping of a job under the creation policy sees); INVALID_ARGS (`size` is not 32, `version` unknown, a pointer that is not the caller's, an `offset` above the user limit, a total above it, or a write with no byte that fits a VMO that cannot grow); TOO_BIG (`iov_count` over 1,024); NO_MEMORY (the vector's room, or a growth); QUOTA (a growth); INTERRUPTED (a wait ended by an interrupt, with no byte moved). The first four are about the call (the handle, then the record). **What the sections find comes after them**, in the order the call meets it: ACCESS_DENIED for a write into a read-only VMO or one an executable mapping of a job under the creation policy sees, NOT_SUPPORTED for a VMO that cannot be a file (as above), then a growth's QUOTA or NO_MEMORY, and INVALID_ARGS for a write with no byte that fits; the rest are what stopped the call before a byte moved. `stream_readv` has no growth: its list is the same without QUOTA, and its NO_MEMORY is the vector's or the chunk's room. **A write that grew the VMO and then ended before its bytes were in (an interrupt or a kill between two sections) leaves the VMO grown**: its pages stay charged to its job and the content size is what it was, until the VMO is resized or destroyed. Tests: `stream_calls_check_their_arguments`, `two_processes_append_whole_records`, `a_write_that_fails_midway_reports_what_it_wrote`, `a_killed_appender_lets_the_next_one_in`, `a_pwrite_past_the_end_does_not_split_an_append`, `an_appender_whose_source_page_never_comes_stops_nobody`, `a_low_holder_runs_at_the_third_waiters_priority`, `a_stream_write_obeys_the_code_creation_policy`, `kcore/tests/stream_model.rs`, `kcore/tests/hold_loom.rs`, `kcore/tests/stream_work.rs`.

### vmo_set_size(vmo, bytes) -> status

Change the size of a VMO made with `RESIZABLE` (MM6); `bytes` must be a whole number of pages, not 0, and at most `abi::user::TOP` bytes (INVALID_ARGS). Growing an ordinary VMO **charges the gain** (the new pages and their index leaves, QUOTA or NO_MEMORY at the call with the size as it was) and commits nothing; growing a RESERVE VMO charges nothing. Shrinking credits the pages and leaves past the new end (to the charge of an ordinary VMO, to the committed pages of a RESERVE one) and decommits the pages past the new end exactly as `vmo_decommit` does (mappings and translations first, then the frames) and the size follows; a mapping that reaches past the new end keeps its length, and **touching its part past the end is a page fault that ends the process** (the address is in no backed region). Rights: WRITE and RESIZE (T326, OD241). **A VMO with children may grow** (a child's window is fixed when it is made, so a growth gives it nothing new to see) **and may not shrink** (a child may still read the pages that would go: BAD_STATE, nothing changes); NT too extends a file whose views are open and refuses to truncate it. Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (no WRITE or no RESIZE, or the VMO was not made RESIZABLE: every device and DMA VMO is not, and is refused here, before the size is looked at); INVALID_ARGS; BAD_STATE (a shrink, when a process of another job than the VMO's maps part of the tail: as for `vmo_decommit`, except that a **pager's VMO is not refused for it** (OD248, T317: the stranger's touch past the new end is a fault; the waits for the pages that went end with a PAGER fault); or a shrink of a VMO that has children, MM8); QUOTA, NO_MEMORY (a growth the job or the machine cannot pay; a shrink whose VMO would promise more index than it does now, for the leaves past the end it built, that the machine cannot back, OD230, at the call with nothing changed; for a shrink, the locks for a later batch could not be made: the size is the old one again, the pages already taken stay gone, and a repeat finishes the shrink). Growing never fails on a mapping. Sizes are whole pages until the byte-sized VMOs of MM6's full text (docs/records/done.md, T207). Tests: `vmo_decommit_and_resize_from_user_mode`, `touching_past_a_shrunk_vmo_ends_the_process_cleanly`.

### vmo_create_child(vmo, offset, bytes, job, flags) -> status, handle

Make a copy-on-write child of the bytes `[offset, offset + bytes)` of a VMO (MM8, KERNEL-V1-SPEC 4.3). **A writable child is charged its whole size when it is made** (OD192: its pages and its index leaves, so the copy a write makes later takes a frame already paid for), and a SNAPSHOT also pays for the frames the hidden node it makes holds (the source's committed pages, charged exactly: `INVARIANTS` COW2; they are credited as the node gives them up). A job that cannot pay is refused at the call with QUOTA, or the machine with NO_MEMORY, and nothing changes. (OSP4: the child's object is made between the reckoning and the attach, the source's family let go; frames the source gained meanwhile, a fault or a `vmo_commit` on another hart, are charged at the attach, QUOTA if they do not fit, and a SNAPSHOT whose source changed so that the hidden node it reckoned with no longer applies is attached the way that applies now (NR4: the prepare paid and reserved for both a reuse of the source's hidden parent and a new node when the job and the heap allowed it, and the attach takes the one that applies and gives the other's payment back; a source that gained a few pages of its own gets its copies staged at the attach and takes the shallow plan; a shape that could not be paid for beforehand is paid in the attach's own hold, QUOTA or NO_MEMORY as a call that chose that shape from the start would have answered, nothing changing; the speculative payment of the other shape (an index floor, kernel bytes) is visible to the job's other calls for the length of one object creation and can make one of them QUOTA); a range call or a walk that began on the source or on the hidden node it hangs under, in that window or before the call, makes the kernel wait for its end, lending it the caller's priority, and make the call again; no RETRY.) **A child made from a handle without WRITE is read-only** (OD213 (9), T307; NT charges no commit for a read-only view): its handle carries the VMO rights without WRITE, COMMIT and RESIZE, so no handle to it can write, commit, decommit or resize it or map it writable (the kernel refuses those for it as well: a write fault through any mapping of it is a denied access, and a read of a page it sees no frame for maps the shared zero frame), and it is charged nothing for its size and no index leaves, only its record with its handle's object (kernel bytes); a SNAPSHOT made from such a handle still charges the hidden node it makes for the frames that node takes over (COW2), and a hidden node merged into a read-only child brings the charge for its frames with them, so it is charged exactly the frames it holds (a SNAPSHOT of it in turn moves them, and that charge, to the new node). A child of a read-only child is read-only too. `flags` is exactly one of `child_flags::SNAPSHOT` (1) or `PRIVATE` (2); **`PRIVATE` may carry `child_flags::WRITABLE` (4)** (OD235 Q2 (a), T315): the child of a source handle with READ only is then writable (the VMO rights, RESIZE only if the source had it, the whole size charged at the call as for any writable child, OD192) and its writes are copies of its own that never reach its parent (COW1); without the flag a child of a handle without WRITE is read-only as above, and `WRITABLE` with `SNAPSHOT` is INVALID_ARGS. Rights: READ on the source; the new handle carries the full VMO rights, or, from a source handle without WRITE, all but WRITE and COMMIT; **RESIZE only if the source handle had it** (T326, OD241: a client's private copy of a file made from a file server's handle cannot be resized or decommitted by a handle that never had the right) and never on a read-only child. `job` is a job handle with MANAGE, or 0 for the caller's own. **SNAPSHOT**: afterwards the source and the child each see the source's contents as they were, and each one's later writes are private to the writer. The child is charged to the source's job (`job` must be it: ACCESS_DENIED otherwise), so a page never changes payer (COW2). The source's committed pages move to a hidden node that both hang under (or, when the source holds nothing of its own since the last SNAPSHOT, or only a few pages (below), the child hangs under the node that is already there: a `fork` that clones every region of one VMO makes one node); every writable translation of the source is made read-only and dropped from every hart's TLB before the call returns (COW1: a walk over the source's mappings, one address space at a time after the call's section, which holds none; T335 C, OD283), and until then a write to a page the source or the child does not own takes no copy (the **SNAPSHOT fence**: a user store faults and its thread sleeps until the walk is over, then the store is tried again; a call whose copy meets it sleeps the same way and is made again), so a store through a translation the walk has not reached yet lands in the snapshot, as a store just before the call would; the first write to a page the writer only inherits copies it into the writer (charged to the writer's job), or takes the frame over when no other node can see it. When a leaf goes and a hidden node is left with one child, the node is merged into it. **PRIVATE**: the child sees the source's pages, including later changes to pages it has not written (a page nobody has committed reads as zeros through the shared zero frame, read-only, and a later write by the source shows); the child's writes copy into the child and are charged to its job; the source never sees them. Allowed across jobs. A chain of children has no depth limit (VID4: a read, a fault or a fork that climbs one does so a slice of 128 links at a time, so it costs the chain's length in links and holds the family's lock for no more than a slice (the section ends between slices; the fault holds the address space throughout, and a read or a fork's gap look has no preemption window between two slices); the limit is the objects and the VMOs of the job). `offset` and `bytes` must be page aligned and `bytes` not 0 (INVALID_ARGS), the range inside the source (INVALID_ARGS). Errors, in order: INVALID_ARGS (flags, alignment, zero length); BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (READ; MANAGE on the job; a SNAPSHOT into another job); BAD_STATE (**a SNAPSHOT while a process of another job than the VMO's maps the source**: V1, such a process holds its mapping on the promise that a write never charges the VMO's job, and a SNAPSHOT would turn its next write into a copy); then NOT_SUPPORTED (a device, DMA or LARGE VMO, T318; a SNAPSHOT of a pager's VMO, MM9), INVALID_ARGS (the range), then ACCESS_DENIED for a creation policy of the job that denies VMOs, then QUOTA (the job's pages, kernel bytes or objects, or the handle table); NO_MEMORY (the object cap, or no memory: the source is not touched until the handle exists). There is no limit on the live SNAPSHOT children of a written VMO beyond the job's: **a SNAPSHOT of a source that has at most 16 pages of its own inside the window (`SHALLOW_COPY_PAGES`, a 64 KiB copy; a hole counts as a page, a page out on swap or in transit to it makes the hidden node) makes no hidden node** (VID5, OD418 (4)): the frames for the copies are taken at the call (a refusal of them makes the hidden node, which needs none), the child hangs beside the source under the node the source already hangs under, and the copies are made in the last section of the walk, once every mapping of the source is read-only (a write to the source, and any access to the child's copied pages, waits for the walk's end like any access the fence holds; the source's own pages are mapped read-only until then, and a write to one of them after it upgrades the mapping in place, with no copy, since no other node sees the frame). A parent that writes a few pages between forks therefore keeps a chain of two links however many children live (children of a source with more than 16 pages of its own, written between two SNAPSHOTs while the earlier children live, add a hidden node each time, as before, children of an unwritten source share one node). Nothing changes on an error. Everything that holds a page of a family (the member's own mappings, the mappings of everything below it, in every address space) is kept coherent: a copy, or a page that becomes visible where a read had mapped the shared zero frame, drops the stale translations of every address space and every hart before the thread that caused it runs on. `vmo_write` and `vmo_commit` work on members; `vmo_decommit` of a member's range inside the window it inherits leaves an explicit hole (zeros whatever the parent shows, no frame, no charge); `vmo_set_size` of a VMO with children is refused (BAD_STATE) for a shrink and works for a growth (T326; a grown member reads zeros for the new pages). Tests: `copy_on_write_children_from_user_mode` (with its negative control, the `fault-skip-cow-protect` kernel), `kcore/tests/vmofamily_model.rs` (random trees against a reference, through `vmo_read`/`vmo_write` and two address spaces, with protect cycles, decommit and resize; mutation-checked), `kcore/tests/vmofamily_concurrency.rs` (shuttle), `ksys/tests/proc_calls.rs` (`a_snapshot_child_holds_no_space_and_walks_the_mappers_one_at_a_time`, `a_snapshot_whose_source_is_written_while_its_object_is_made_succeeds_in_one_call`), `kcore/tests/commit_model.rs` (the `a_snapshot_whose_*` and `a_snapshot_prepared_for_one_shape_*` tests: the shape that applies at the attach, the charges, the held hidden node), and in QEMU `a_snapshot_whose_source_changes_while_it_is_made_succeeds`, `kcore/tests/cow_rmap_model.rs` (the SNAPSHOT walk with the fence against a reference, and its negative control without it), `kcore/tests/shallow_snapshot.rs` (VID5: the shallow plan, its bounds, the fence and the copies), `ksys/tests/family_walk_cost.rs` (`a_parent_that_writes_three_pages_and_forks_again_and_again_keeps_a_chain_of_two_links`). A `vmo_decommit` or shrink of the VMO under way (its pages go in batches, see `vmo_decommit`) holds the call off, and so does a walk over its mappings, a SNAPSHOT's, a supply's or a writeback's: the call waits for the hold's end, lending the holder its priority, and is made again, so it answers no refusal for either (NR2, OD419; T335 C, OD284.)

**The child's rights and the code-creation policy (DL3, OD423).** A child's handle has EXECUTE **only if the handle it was made from had it** (before, every child had it). Under the creation policy `MAKE_EXEC` of the job the child is charged to (`a3`), a **writable** child (PRIVATE with WRITE on the source handle, or a SNAPSHOT) has no EXECUTE either, since a write would make new code; a **read-only child of an executable VMO keeps it**: it holds bytes that were already code. The boot image's VMO carries EXECUTE, so the children the launcher and the file servers make of it map executable as before.

### vmo_seal(vmo) -> status

Make the PRIVATE child `vmo` read-only for the rest of its life (DL3, KERNEL-V1-SPEC third amendment of 2026-12-17). **The child must be a PRIVATE child** (made with `vmo_create_child` and `PRIVATE`, not a SNAPSHOT child, and not itself the source of a SNAPSHOT) **whose handle has WRITE** (a child with none is read-only already). After the call: every write, commit, decommit, resize and new writable mapping of it is refused, whatever handle asks (the kernel's `read_only` of the VMO, INVARIANTS V1: the same state a child made from a handle without WRITE has); **its writable mappings are downgraded** in every process, with the shootdown before the call returns, and their ceilings lose W, so a `process_protect` back to W is ACCESS_DENIED; it reads what it held. **The charge is converted** (OD192): a writable child was charged its whole size and a leaf floor when it was made; a sealed child is charged only the frames it owns, so the call credits `charge - owned frames` pages and the leaf floor's kernel bytes, to the job that was charged. The credit is exact: the pages of the source the child never wrote are the source's, as for a child made read-only. A sealed child joins OD234's read-only exemption (a stranger's VMO is mappable without the owner's job). The handle keeps its rights (a seal is a state of the VMO, not of the handle); the seal cannot be undone. Rights: WRITE. Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (no WRITE); NOT_SUPPORTED (not a PRIVATE child: a root VMO, a SNAPSHOT child, a child that is the source of a SNAPSHOT, a pager, device, DMA or LARGE VMO); BAD_STATE (sealed already)(below). **A walk under way** on the VMO (a SNAPSHOT or a writeback) makes the kernel wait for it and make the call again; the caller does not see it. So does a chunked `vmo_decommit` or shrink of the VMO under way on another thread, as for `vmo_set_size` and `vmo_create_child` (NR2, OD419). Nothing changes on an error. Tests: `vmo_seal_*` in `ksys/tests/proc_calls.rs`, and in QEMU `a_sealed_child_is_charged_what_it_owns`.

### process_clone_region(source, target, vaddr, mode) -> status

Map the region of `source` that **starts at** `vaddr` into `target` at the same address with the same permissions and ceiling (MM8); no VMO handle is exposed, so a `fork` shim can loop over `process_map_info` and clone every region. `mode` `clone_mode::SHARE` (1) maps the same VMO; `SNAPSHOT` (2) maps a SNAPSHOT child of the source's VMO range (as `vmo_create_child` does, with its rules), which must be charged to the target's job (ACCESS_DENIED otherwise: a fork child runs in its parent's job). Rights: CLONE_FROM on the source and MAP_INTO on the target (and so authority over everything either maps: a holder of CLONE_FROM on one process and MAP_INTO on another can read and write the source's memory through a SHARE without any VMO handle, as the spec intends). The target must have no mapping in the range. Errors, in order: INVALID_ARGS (mode, alignment); BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (the rights); BAD_STATE (either process has ended or been killed: liveness is checked before the arguments, so an ended process is BAD_STATE whatever `vaddr` names); INVALID_ARGS (no region starts at `vaddr`, the target has a mapping there); QUOTA (the target's job is at its region limit; the system's region backstop is NO_MEMORY); ACCESS_DENIED (a SNAPSHOT of a VMO that is not charged to the target's job); BAD_STATE (a SNAPSHOT while a process of another job maps the VMO; a stranger's VMO that is not committed, as for `process_map`: a pager's VMO and a read-only child are not refused for that, OD234); NOT_SUPPORTED (a SNAPSHOT of a device or DMA region); QUOTA (the target's job is at its page or kernel-byte limit); NO_MEMORY (no memory). The page tables are charged to the target's job as for `process_map`. A SNAPSHOT is charged its whole size to the target's job as `vmo_create_child` charges a child (QUOTA or NO_MEMORY at the call), and makes a hidden node only for a region whose VMO has more than 16 pages of its own in the cloned window (VID5: a `fork` after writing at most 16 pages of each region adds no layer, and a parent's chain stays short however many children it has had; see `vmo_create_child`). Nothing changes on an error. A region of the stack arena is cloned like any other (a `fork` child needs the stack of the thread that forked at its address), and the clone is the target's from then on, freed with the process (`process_unmap` refuses it, as every region of the arena; OD157 (1) refuses the calls that map or unmap there by address, not this copy). A SNAPSHOT's section holds the source's and the target's address spaces (the lower process id first); the write-protect of the source VMO's other mappings is then a walk, one space at a time, fenced as `vmo_create_child`'s (T335 C). Tests: `process_clone_region_shares_or_snapshots_a_region_into_another_process`, `ksys/tests/proc_calls.rs` (`a_snapshot_clone_holds_its_pair_then_walks_the_mappers_one_at_a_time`). A `vmo_decommit` or shrink of the VMO under way (its pages go in batches, see `vmo_decommit`) holds the call until it ends, and so does a walk over its mappings, as for `vmo_create_child` (NR2, OD419; OD284). **A grow-down region cloned by SNAPSHOT (KLIM4, OD407 (4)):** the part of it below its first page that has anything behind it (a frame, a hole or a swap slot, in the VMO or in the VMOs it inherits from) is not copied: the target gets a new RESERVE VMO there, mapped `GROWSDOWN` and charged to the target's job as it commits (nothing at the clone), and the rest is the copy-on-write child, charged whole as any SNAPSHOT is. A SHARE clone, and a SNAPSHOT of a region with something behind its first page, give the target a region without the flag (the safe choice: the target's job is not charged by a growth it did not ask for). A stack the parent touched deep (one page far below the top) makes the fork pay for everything above that page. A `fork` of a process with the 8 MiB main stack therefore pays for the pages the stack holds, not for 2048, and the child's stack still grows to the whole reservation; the target has two regions where the source has one. Test: `ksys/tests/proc_calls.rs` (`a_snapshot_of_a_growing_stack_copies_only_what_the_stack_holds`).

**A range a REPLACE reserves (NR6, OD419):** a clone into a range of the target that a `process_map` with REPLACE reserves (its holes included) **waits for the REPLACE's end, lending it its priority, and is made again by the kernel**, then judged against what the REPLACE left; it never answers RETRY for it (see `process_map`, REPLACE).

### process_clone_handles(source, target) -> status

Copy the handle table of `source` into the empty table of `target` (OD235 Q5 (b), T315: what a `fork` shim needs for the child to hold what its parent held, at the same values). **Every handle of `source` that has DUPLICATE** goes to the same slot, with the same generation (so the same 64-bit value) and the same rights in `target`; the other slots stay empty, and a value `source` held without DUPLICATE is spent in `target` (its generation is raised), so no stale value names something else. A handle to the target's own process object (the creator's kill-on-close handle) is not copied, so closing the last outside handle to the target still kills it, and its value is spent in the target. CLONE_FROM on a process therefore yields every handle with DUPLICATE it holds, whatever its TRANSFER right. A copy is a reference to the same object (a handle to a process, including the self handle `process_self` returns, names the same process it named in `source`). Rights: CLONE_FROM on the source and START on the target (the target's table is empty: it is being set up for `process_start`). The two processes are in one job (ACCESS_DENIED otherwise). The target's table must never have held a handle, though it holds none now (BAD_STATE: a second clone, a clone under way and a table that has been used are refused, so a value is never reused, H2).

**The table may be of any size** (OD407 (5), KLIM5; the TOO_BIG over 65,536 slots is gone), and the call takes its steps inside the kernel, with a preemption point between two (KW1: `sliced(slots, 16384) + sliced(slots, 256)`; the total is bounded by the 2^24 - 1 slots a table can have). First one section checks everything and marks the target's table as being cloned into, for `n` slots, **`n` being the source's slot count at that moment** (a slot the source makes later is not copied, as if it had been opened after the call). Then the room for `n` slots (their vector, the free list and the readers' cells) is made, 16,384 slots a step (each step holds the target's table alone, and its work is bounded by the step), and **each step charges what it made** to the target's job as kernel bytes (the growth of any handle table: QUOTA or NO_MEMORY at a step ends the call and gives that step's room back; the target's table is then empty and unmarked, no handle was copied, no object has an added reference, and it keeps the room the earlier steps made and paid for, as a table keeps any capacity it has grown, so the same call can be made again; the readers' cells of the failed step, at most 16,384 of them, stay and are settled with the table's next call). The call is QUOTA at its first section when the target's table may hold fewer handles than the source's (`min(n, the source's limit)`) or fewer slots than `n`. Then the slots are copied, 256 a step, each handle taking a new reference of its object; **nothing in the copy can fail** (the room and the charge are taken, and a handle of the source owns a reference to an object that is there). While the target's table is marked, nothing can be inserted into it, `process_start` is BAD_STATE (with or without NO_BOOTSTRAP) and a second clone is BAD_STATE.

**The copy is not one atomic snapshot of the source** (Linux's `fork` takes one under the descriptor table's lock; a program whose other threads open and close descriptors while it forks has no order between their calls and the fork's to rely on, so this loses nothing a program can depend on). Each slot is copied as it was at some instant of the call: a handle closed in the source after its slot was copied stays in the target; a handle opened in a slot the copy has not reached is copied; one opened in a slot already copied, or past the `n` slots, is not. No authority is made: every handle in the target was held by the source with DUPLICATE at some instant of the call, with the generation and rights it had then, and no generation goes back (H2). A source or target that ends during the call, or a caller that is killed, ends the call with BAD_STATE: while the room is being made a target that lives is given back as it was (empty, unmarked, with the room it holds paid for); once the copy has begun the target's table, which can never be started, keeps what was copied until its teardown (with its creator's kill-on-close handle, or its job) gives the references back and credits the kernel bytes it was charged.

Errors, in order: BAD_HANDLE (source, then target); WRONG_TYPE; ACCESS_DENIED (CLONE_FROM on the source, START on the target; another job); BAD_STATE (either process has ended; the target's table has held a handle or is being cloned into; either process ended during the call); QUOTA; NO_MEMORY. Nothing changes on an error, except for a BAD_STATE that came from a process ending during the call (above). A source table with no slot installs nothing and leaves the target's table empty; a source whose slots hold no handle with DUPLICATE leaves the target's table with those slots empty and their values spent (a table that has held a handle: it is started with `process_start`'s NO_BOOTSTRAP bit). A process whose table holds handles has no bootstrap channel to give: it is started with `process_start`'s NO_BOOTSTRAP bit (OD238), and `process_start` without the bit is BAD_STATE for it. Tests: `process_clone_handles_*` and the clone tests in `ksys/tests/proc_calls.rs` (the values, the refusals in order, the charge, a table of 200,000 slots, the quota taken whole, a refusal part way, a process that ends between steps, the scripted changes between slices), `ksys/tests/start_calls.rs` (`start_during_a_clone_is_bad_state`), the allocation-failure sweep in `ksys/tests/allocfail.rs`, `kcore/tests/handle_clone.rs`, and in QEMU `cloned_handles_keep_their_values`, `process_clone_handles_takes_windows_in_slices` and `a_fork_with_100000_handles_works`.

### vmo_commit(vmo, offset, length) -> status

Commit the pages `[offset, offset + length)` of a VMO **now** (slice V). For a **RESERVE** VMO (OD192) this is where the charge is made: the VMO's *creating job* is charged for
each page that is not already committed, before the frames are taken (and the charge is undone with them if the call fails), so that a later touch of a committed page can neither fail nor
charge anyone. For an ordinary VMO the pages were paid for when it was made: the call takes the frames (a page of a family member that is only inherited is taken over from the hidden node that holds it, which needs no frame), and charges nothing. The page index costs the job kernel bytes too, one leaf (`kcore::pagemap::LEAF_BYTES`, 780 bytes) per 64 pages the VMO touches (T249): a leaf the job's kernel-byte allowance (its own limit, or an eighth of a page of kernel memory per page of its page limit) cannot pay is QUOTA like a page it cannot pay, and the same holds for `vmo_write`, a fault, `pager_supply` (the destination's job pays) and a decommit that has to make holes in an inheriting child. All or nothing: if the job's page limit or the frames run out, everything this call committed is
given back and the call returns QUOTA (the job's limit) or NO_MEMORY (the frames) with the VMO and the job ledger exactly as before. Rights
(OD213 (6), T307): **COMMIT for a RESERVE VMO** (only the handle `vmo_create` returns for it has the right, and a creator narrows it away
before handing the VMO to someone else, since a holder with COMMIT spends the creator's quota), and for a pager's, a device or a DMA VMO, whose
handles never have it (ACCESS_DENIED: a commit would put zeros where a pager's data belongs, and device and DMA memory is fixed, already
"committed"); **WRITE for an ordinary VMO** (and a writable child), which was charged whole when it was made, so a commit only takes frames
already paid for. The right is checked against the VMO's kind first, before the arguments. The call is linearised at the handle's lookup, as `vmo_read`'s and `vmo_write`'s are (P1, OMM3). `offset` and `length` must be page
aligned (INVALID_ARGS), inside the VMO (INVALID_ARGS) and at most 1024 pages (TOO_BIG). Pages that fit neither
the job's room (QUOTA) nor the free frames (NO_MEMORY) are refused up front, nothing changed. A VMO that is the source of a `pager_supply`
under way: the call waits for the supply to end, lending the supplier its priority, and is then made again (T305 B, OD284; nothing changed meanwhile). **The call is planned, then applied** (VID4, OD424), as `vmo_write` is: the frames and the takeovers the pages need are found a slice at a time with the family's section ended between slices, and the pages are taken, and a RESERVE VMO's creating job charged, at the apply, in one bounded hold; a plan the family's changes made stale begins again, twice at most, then is made in one hold. The charge is made once, at the apply, whatever the plan did.
Errors: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (no COMMIT, or no WRITE for an ordinary VMO; a read-only child); INVALID_ARGS; TOO_BIG; QUOTA; NO_MEMORY. A commit does not conflict with a decommit or shrink under way (it takes frames for pages nobody holds); a supply walk over the VMO holds it off, and the call then waits for the walk and is made again by the kernel (T335 C, OD284). A page of a pager's VMO is waited for and the call made again by the kernel (NR1). Tests: `ksys/tests/vmo_calls.rs` (`only_a_reserve_vmo_handle_has_commit_and_an_ordinary_vmo_is_committed_with_write`), `vmo_commit_charges_up_front_and_foreign_maps_need_it`.

### pager_create(job) -> status, pager, channel

(MM9, KERNEL-V1-SPEC 4.4.) A **pager** is the authority to back VMOs with a user-mode server. The call returns a pager handle (DUPLICATE, TRANSFER, MANAGE) and the user end of a channel on which the kernel writes **page requests**, each `abi::pager::REQUEST_BYTES` (40) bytes of five little-endian words: the VMO's key, the byte offset, the byte length (a READ's run of pages: one page, 4096, for a fault or a copy of one page, and for a `vmo_write`, `vmo_commit` or `vmo_read` over several absent pages the run of absent pages from the first, as far as its range and the VMO go (NR1); the first dirty run's length for a WRITEBACK), the kind (`abi::pager::READ` = 1: supply these pages (the pager may supply more or fewer: a page left absent is asked for again by the call that needs it); `abi::pager::WRITEBACK` = 2: the VMO has dirty pages, see `pager_query_dirty`), and 0. The kernel keeps the other end of the channel; the pager and the channel are charged to the job `job` names (a job handle with MANAGE, or 0 for the caller's own, AC4), and the messages with them like any channel's; the user end keeps room for `EXC_QUEUE_MSGS` (128) messages for its life (OMM1: the kernel's writes, made with no lock above the channel's own, never grow its queue), charged to the same job as kernel bytes (`queue_room_bytes`). The job's creation policy must allow both pagers and channels: ACCESS_DENIED for either denied, after the handle checks (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED for no MANAGE) and with nothing made. A page is requested **once** however many threads wait for it; a request that finds the channel full stays pending (and its waiters waiting) and is **written when there is room, by the pager's own read of the channel**: the read that takes a message from a channel with a request pending writes the pending requests, first come first, after the call's section, with no lock held (AVR1, OD417: nothing else retries it, and a wait for a page has no deadline). The kernel's write of a request is refused only when the queue is **full** or its reader's end is closed: the room the user end keeps pays for the requests, so no limit of the job and no budget of the machine refuses one. A pager whose channel has no reader left is dead: **the close that destroys the user end's last handle answers the pager's waiters** (the payer of that close, at the end of its payment and before its call returns, ends every wait for the pager's pages: PEER_CLOSED; if another close's payer takes the listing first, that payer does, before it returns; no call that destroyed no pager's reader does it; a write that meets the closed end does the same), whatever other pagers exist: no worker and no tick looks for dead pagers; a wait begun after the death fails PEER_CLOSED at once. The pager object ends with its last handle (its waits fail, the kernel's end of the channel is closed). Errors: QUOTA (the caller's handle table, the job's object limit, the job's kernel bytes for the queue's room); NO_MEMORY (the object cap, the kernel's memory for the queue's room or the job's list of pagers, or past 2^32 pagers made since boot).

### pager_create_vmo(pager, key, bytes, flags, job) -> status, handle

A VMO of `bytes` bytes (page aligned, not 0, at most `abi::user::TOP`) whose pages the pager supplies: none is committed, and a touch of a page nobody has supplied (a fault in a mapping, a `vmo_read`, a `vmo_write`, a kernel copy to or from a mapping) **asks the pager and waits**; the VMO reads as zeros nowhere. The handle has every VMO right (RESIZE included) but COMMIT (a commit would put zeros where the pager's data belongs). The VMO is charged to the job `job` names (a job handle with MANAGE, or 0 for the caller's own: AC4, P5) as its pages arrive, and its object body when it is made; `key` is the number the requests for it carry (the pager's own name for the file or object). It can be mapped, read, written, decommitted (its pages are asked for again), and given PRIVATE children (a child asks the parent's pager for the pages it inherits; its own writes copy as for any PRIVATE child); a SNAPSHOT of it is NOT_SUPPORTED. Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (MANAGE on the pager, then MANAGE on the job); INVALID_ARGS (`bytes`, `flags`); BAD_STATE (a swap area's pager); ACCESS_DENIED again for a creation policy that denies VMOs, after those; QUOTA; NO_MEMORY. The pager handle is checked before `job`.

**`flags`** is `abi::vmo_flags::RESIZABLE`, `abi::vmo_flags::FILE` or 0 (OD248, T317; any other bit is INVALID_ARGS, and RESIZABLE with FILE is too). A pager's VMO made without it is not resizable, so `vmo_set_size` on it is ACCESS_DENIED (T316). **A resizable pager's VMO** (the file server's, whose size is its file's) is grown and shrunk by `vmo_set_size` with the handle's RESIZE: a growth adds absent pages (asked for on the first touch), and a shrink drops the pages past the new end **whatever their state, dirty ones too** (the file lost them), ends the waits for them (a faulting thread takes a PAGER exception with INVALID_ARGS, a kernel copy returns it) and, unlike an ordinary VMO's, is not refused for a mapping of another job's process (V4's pager exemption: that process's touch past the end is a fault, as a file's mapping past its end is). A shrink of a VMO with children is BAD_STATE as for any VMO.

**`FILE` (STR3, OD394; ABI 27.5): a file the pager serves.** The VMO has the largest size, `abi::user::TOP` (2^38 bytes, 2^26 pages), which no call changes (`vmo_set_size` is ACCESS_DENIED, as for a VMO that was not made RESIZABLE), and a **content size** (`Vmo::file`, `vmo_set_content_size`, the streams) that **starts as `bytes`**: with FILE `bytes` need not be page aligned, may be 0 and must be at most `TOP` (INVALID_ARGS otherwise). Nothing is charged for the size: a page is charged as it comes (a pager's supply, or the page a stream write makes). **The end of the file is `last = content size rounded up to a page`.** A touch of a page at or past `last` (a fault in a mapping, a kernel copy to or from it, a `vmo_read` or `vmo_write` by handle past it: INVALID_ARGS before any page is looked at) **asks the pager for nothing**: a faulting thread takes a PAGER exception with cause INVALID_ARGS (`FaultError::PastEnd`, user-copy table below) and a kernel copy returns it. A PRIVATE child of it asks the parent's rule through the parent. **A frame at or past `last` is never mapped** (a fault-around leaves it), **a supply of a page at or past `last` is not taken** (the source keeps its page, nothing is charged: a cut may have put the page there since the request), and a write by handle makes no page past it (only a stream write does, in the section that moves the length). **The pages of a gap** (a write at an offset past the end, or a growth by `vmo_set_content_size`, leaves whole pages between the old end and the new that nobody holds) **are the pager's to supply, as zeros**: they are below `last` and a touch of one asks the pager like any page. The pages `[0, last)` are the pager's as for any pager's VMO: the page that holds the end is asked for as any page is, **and the pager supplies the bytes past the end of the file inside it as zeros** (the kernel zeroes them at a growth and a cut, but a page the pager supplies again after a reclaim is the pager's to clean). A stream write that ends past `last` makes the pages it needs past `last` **zero-filled in its own section** (charged to the VMO's job: QUOTA or NO_MEMORY, nothing changed) and, if the content ended inside a page the VMO does not hold, asks the pager for that old tail page first, that page only (`NeedPager`; a write ending inside the file asks for what it covers, as before). The server's own `vmo_set_content_size` growth never asks for an absent tail page (the server is the pager: it would wait for itself): the pager supplies the page's bytes with zeros past the old end. **A cut** (`vmo_set_content_size` smaller, below) drops the pages past the new end.

### pager_supply(pager, vmo, offset, length, source, source_offset) -> status

**Under the code-creation policy** (T384, `abi::deny::MAKE_EXEC`): a supply is a write into the pager's VMO. When the source is charged to a job under the policy, or was itself written under it (`Vmos::code_written`), the pager's VMO is claimed as `vmo_write` claims it: ACCESS_DENIED, nothing changed, while it has an executable mapping, else marked written for good, so that no job under the policy maps it executable. The mark is made before the frames move and stays if the supply then fails.

Give pages to a pager's VMO and wake the threads waiting for them. The pages **move**: the frames of `source` (an anonymous VMO of the caller's, with WRITE, with no parent, no children and no pager, whose pages in the range are all committed and **mapped by no one**) become the pager VMO's pages at `offset`, nothing is copied, and the pager VMO's job is **charged for them page by page** as they arrive (OD192: a pager VMO is charged nothing when it is made, and a supply the job cannot pay is QUOTA at the call, or NO_MEMORY for the machine, with the pages that did move staying moved; the pager then calls `pager_fail`); the source keeps what it was charged (an ordinary VMO's charge stays with it, a RESERVE source's follows its committed pages). The source's mappings of the range are removed first, in every address space, with the TLBs of every hart (refused, BAD_STATE, when a process of another job than the source's maps the range: V4): the call's first section checks everything and marks the source, a walk over its mappings then clears them one address space at a time, and the last section moves the frames (T335 C, OD283); from the first section to the last a fault on the source is held off (its thread sleeps until the supply is over, then tries again) and a call that would change it waits for the supply the same way, lending the supplier its priority, and is then made again (OD284). A destination page that is already there is left as it is (and the source keeps its page). `offset`, `length` and `source_offset` are page aligned (INVALID_ARGS), `length` not 0, both ranges inside their VMOs. Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (MANAGE on the pager; a VMO of another pager); INVALID_ARGS (alignment and range of the destination, a VMO that is not a pager's); TOO_BIG (more than `abi::limits::MAX_PAGER_RANGE_PAGES`, 16,384 pages: the call works over its range in one section, KW1, AC7; checked before the source is looked at); then the source: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (WRITE); INVALID_ARGS (its range, source and destination the same); BAD_STATE (a source page that is not committed or is still held by a mapping elsewhere; a stranger's mapping); QUOTA (the destination's job has no room); NO_MEMORY (no memory for the destination's index): the pages that did move stay moved and their waiters wake). Tests: `ksys/tests/pager_calls.rs`, `kcore/tests/pager_vmo.rs`, `a_pager_serves_a_vmo_to_a_reader_in_another_process`, `pager_calls_check_their_arguments`. A `vmo_decommit` or shrink of the source or of the pager's VMO under way (its pages go in batches, see `vmo_decommit`), met before anything moved, holds the call until it ends (NR2, OD419), as does a walk over the source's mappings (OD284). **A supply held off part-way waits and goes on** (NR3, OD419): when the destination is taken by another call (a writeback's walk over its mappings, a decommit, a shrink or a memory-pressure drop of it) after some pages have moved, the call waits inside the kernel for that holder, lending it its priority, with no lock held, and goes on from the first page not yet moved; **the pages it moved before stay supplied** (their waiters were woken by the batches that moved them), and the supplier's source stays marked meanwhile (the supply is in progress). Each later batch answers what a fresh supply of the remaining pages would at its first batch (a destination that shrank below the range: INVALID_ARGS for the pages past its end; one that went: BAD_HANDLE). A kill ends the wait: the pages moved stay moved, the rest stay with the source, and the source's mark goes with its sleepers woken. The call never answers RETRY for a holder of the destination (one that holds it before the first page moves is waited for by the kernel's remake of the call, as for any other call). Tests also: `a_supply_holds_no_space_and_clears_the_sources_mappers_one_at_a_time`, `a_supply_held_off_part_way_waits_and_resumes_from_where_it_stopped`, `a_supply_held_off_part_way_waits_and_finishes`, `a_supply_held_off_by_a_decommit_waits_and_finishes`, `a_supplier_killed_in_its_wait_wakes_the_sources_sleepers`, `a_suspended_supplier_does_not_keep_the_source_marked`, `a_supply_whose_destination_is_destroyed_while_it_waits_answers_bad_handle`, `kcore/tests/fence_chain.rs`.

### pager_fail(pager, vmo, offset, length, status) -> status

The pager cannot supply these pages: the threads waiting for them fail with `status` (a negative status code other than OK, SHOULD_WAIT and INTERRUPTED: INVALID_ARGS otherwise). A thread that was **faulting** takes a PAGER exception (`abi::arch::fault::PAGER`, the status as its cause, then the channels of EX2; with no handler the process ends with `-1000 - 6`); a kernel copy returns the status. A page that was failed is asked for again the next time a thread needs it. Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (MANAGE; a VMO of another pager); INVALID_ARGS (alignment, range, a VMO that is not a pager's); TOO_BIG (more than `abi::limits::MAX_PAGER_RANGE_PAGES`, 16,384 pages, KW1, AC7); INVALID_ARGS (`status`). Tests: `a_pager_failure_is_a_pager_exception_and_a_supplied_page_lets_it_retry`.

### pager_fail_grant(pager, vmo, offset, length, status) -> status

(STR2, ABI 27.3.) The stream writes waiting for a grant over `offset .. offset + length` of a file VMO this pager allows the growth of fail with `status` (the same codes `pager_fail` accepts): each write ends as "Grants" in `stream_writev` says (OK short with the bytes it moved, or `status` if none). The range is whole pages and has no cap (the waits end in batches, O(log n + waits ended)). Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (no MANAGE; a VMO another pager allows the growth of); INVALID_ARGS (alignment, an empty range or one past the user limit; a VMO no pager allows the growth of; `status`). Test: `a_failed_grant_ends_the_write_short`, `a_failed_grant_ends_the_write_with_the_bytes_already_granted_or_the_status` (`ksys/tests/grant_calls.rs`).

### pager_attach_grants(pager, vmo, key) -> status

(STR2, OD394; ABI 27.3.) Name `pager` as the one that allows the growth of the file VMO `vmo` (an ordinary resizable VMO with a content size: `vmo_set_content_size` was called). The VMO gets a **limit**, its content size rounded up to a page, and a stream write that would end past it asks the pager (see "Grants" in `stream_writev`) with `key` in the request; the pager's own `vmo_set_content_size` raises the limit with the size. The VMO is not a pager's VMO (no page of it is owed): its pages are the VMO's own. The object keeps a note room (`reserve_gone`) so that the pager's destruction, or the VMO's, ends the waits. Needs MANAGE on the pager and RESIZE on the VMO. Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (no MANAGE, no RESIZE; a read-only VMO); BAD_STATE (the pager is a swap area or dead; the VMO has no content size; it is not resizable; a pager allows its growth already); NO_MEMORY (the note room: nothing changed). Test: `the_calls_check_their_arguments` (`ksys/tests/grant_calls.rs`), `a_write_past_the_grant_waits_for_the_server`, `kcore/tests/grant_alloc.rs`.

### pager_grant(pager, vmo, offset, length) -> status, limit

Allow the file to grow over `offset .. offset + length` (whole pages, not empty, at most `abi::user::TOP`): the limit becomes the larger of it and `offset + length`, and **the writes waiting for a page below the new limit go on**. `offset` is at or below the present limit (a grant never covers a gap). Returns the new limit. Errors, in order: BAD_HANDLE; WRONG_TYPE; INVALID_ARGS (a range that is not whole pages or is empty); ACCESS_DENIED (no MANAGE; the VMO's pager is another); INVALID_ARGS (a range past the user limit; a VMO no pager allows the growth of); BAD_STATE (`offset` above the limit: nothing changed). Tests: `a_revoke_returns_the_unused_grant_and_a_grant_leaves_no_gap`, `a_partial_grant_ends_the_wait_short_and_the_second_request_is_for_the_rest`.

### pager_revoke(pager, vmo, offset) -> status, limit

Take back the grant above `offset` (a whole page): the limit becomes `offset`, **but not below the content size rounded up to a page**, and never higher than it was. Waits nothing and ends no wait: a writer that waits for a page the limit no longer covers keeps waiting for the pager to grant it again. Returns the new limit. Errors as `pager_grant`'s, less the refusal of a gap, and INVALID_ARGS for an `offset` that is not a whole page. Test: `a_revoke_returns_the_unused_grant_and_a_grant_leaves_no_gap`, `a_revoke_then_a_grant_leaves_no_gap`.

### pager_query_dirty(pager, vmo, offset, length, buffer, entries) -> status, actual, avail

(T317, OD249; the shape is Zircon's `zx_pager_query_dirty_ranges`.) A page of a pager's VMO is **clean** when it is supplied. A store through a mapping, or a `vmo_write`, makes it **dirty**. `pager_writeback_begin` puts a dirty page **in transit** and `pager_writeback_done` makes the pages still in transit clean; a page stored to in between is dirty again and `done` leaves it so. The call writes the runs of **dirty** pages (a page in transit is not dirty) of `[offset, offset + length)` to `buffer`, as pairs of little-endian words (byte offset, byte length), ascending and maximal, at most `entries` pairs (and 256): `a1` is how many pairs were written, `a2` how many there are in all (ask again with a narrower window for the rest). `buffer` must be writable memory of the caller's for `16 * min(entries, 256)` bytes (checked after the range and its size, before the query: nothing changes on a refusal; `entries` 0 needs none). **For a file VMO (FILE, STR3; ABI 27.5) the buffer begins with a header of `abi::pager::DIRTY_HEADER_BYTES` (16) bytes: the content size and `modified_ns`, two little-endian words, then the pairs; the buffer is `16 + 16 * min(entries, 256)` bytes, and `entries` 0 still writes the header (only two registers come back, so the header is where the size is answered).** A file VMO's query round's work is bounded by the window and the dirty runs in it, never by the VMO's size, and it **reaches the VMO's end** (re-arms the notice) when its window reaches the content size. A query whose window **reaches the VMO's end** (for a file VMO, its content size: `last`; the whole VMO, or the last piece of a look in pieces, since a range is at most `MAX_PAGER_RANGE_PAGES`) is the pager looking: the next page to go dirty is announced again (below). `offset` and `length` are page aligned, `length` not 0, inside the VMO. Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (MANAGE; a VMO of another pager); INVALID_ARGS (alignment, range, a VMO that is not a pager's); TOO_BIG (more than `abi::limits::MAX_PAGER_RANGE_PAGES`, 16,384 pages: the call works over its range in one section, KW1, AC7); INVALID_ARGS (a buffer that is not the caller's writable memory); NO_MEMORY.

**The notice.** When a page of a pager's VMO goes dirty and the pager has not been told since it last asked (a query that reached the VMO's end), the kernel writes a request of kind `abi::pager::WRITEBACK` on the pager's channel: the VMO's key, the byte offset and length of its first dirty run, 2, 0. It is a hint, sent once and never queued: a channel that is full or closed loses it and the next page to go dirty sends another, so a pager also asks on its own interval (fsd's commit interval) and on `msync` and `fsync`.

### pager_writeback_begin(pager, vmo, offset, length) -> status, pages

(T317, OD249; Zircon's `ZX_PAGER_OP_WRITEBACK_BEGIN`.) Every dirty page of the window is in transit, and the pager may read the VMO and write the pages out. **Every mapping of those pages loses its write permission in every address space, and every hart that ran such a space drops its cached translations, before the call returns** (TLB2, one downgrade shootdown for the call: OD233): a store that the pager's read would not see faults, and makes the page dirty again. The pages go in transit in the call's first section, and the write permission leaves the mappings in a walk, one address space at a time, before the call answers (T335 C, OD283); meanwhile another range call, supply or writeback of the VMO (`pager_writeback_done` included) waits for the walk to end, lending it its priority, and is made again (OD284). `a1` is how many pages went in transit. Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (MANAGE; a VMO of another pager); INVALID_ARGS (alignment, range, a VMO that is not a pager's); TOO_BIG (more than `abi::limits::MAX_PAGER_RANGE_PAGES`, 16,384 pages: the call works over its range in one section, KW1, AC7); NO_MEMORY. Tests: `ksys/tests/pager_calls.rs` (`the_range_calls_refuse_a_range_over_their_limit_before_any_effect`, `a_writeback_begin_holds_no_space_and_protects_the_mappers_one_at_a_time`), `pager_calls_check_their_arguments`.

### pager_writeback_done(pager, vmo, offset, length) -> status, pages

(T317.) Every page of the window still in transit is clean; a page stored to since the begin is dirty and stays so. `a1` is how many became clean. Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (MANAGE; a VMO of another pager); INVALID_ARGS (alignment, range, a VMO that is not a pager's); TOO_BIG (more than `abi::limits::MAX_PAGER_RANGE_PAGES`, 16,384 pages, KW1, AC7). Tests: `ksys/tests/pager_calls.rs`, `pager_calls_check_their_arguments`.

**A decommit of a pager's VMO takes the clean pages only**: a dirty page or one in transit is kept (the file server's only copy), and the call answers BAD_STATE after taking the rest; the pager writes the pages back and decommits again. **PG1** (INVARIANTS): a thread waiting for a pager holds no kernel lock and can always be killed; a reader killed while it waits leaves nothing behind (`killing_a_reader_waiting_for_a_pager_leaks_nothing`), a pager that dies fails every waiter (`a_pager_that_dies_fails_the_reader_with_a_pager_fault`).

### Device capabilities (S6a; S6-SPEC.md section 3)

The **root resource** is an object whose handle (rights DUPLICATE, TRANSFER, MANAGE) is the
authority to mint device memory and DMA buffers. **No call returns one** (P2, AC1): the kernel makes a root resource for each program it starts itself and sends it in that
program's startup message (`Role::Resource`: `init`, the only one in the interactive boot, and the test harness's `suite` and `crash` starts); the holder passes it on deliberately, as a
duplicate in another program's startup message. A process without it cannot reach device memory.

### vmo_create_physical(resource, pa, bytes, job) -> status, handle

A VMO over device memory (MMIO). `resource` needs MANAGE. The range must be page aligned,
non-empty, a whole number of pages and inside one *device window*: the kernel builds the windows at boot from the device tree (`kcore::devwin`) and the rule fails closed. A node
contributes its `reg` ranges, widened to whole pages, only if its `compatible` is on the list of devices the system drives (`google,goldfish-rtc`;
virtio devices are reached only as PCI functions behind the IOMMU since IOMMU12), its `status` is not disabled and every bus above it passes addresses through unchanged (`ranges;`). A PCI host
(`pci-host-ecam-generic`, IOMMU5, IOMMU-SPEC 2.6) is admitted only when its `iommu-map` puts its functions behind the IOMMU: it contributes
its configuration window (ECAM, its `reg`) and its memory windows (the 32- and 64-bit memory spaces of its `ranges`), never its I/O-port
window, and the windows are built only after the IOMMU denies every device. From the windows are cut RAM and everything reserved, the
console, the IOMMU's registers, and the ranges of every interrupt controller, timer, test finisher and power or reset node. On QEMU `virt`
with `iommu-sys=on` that is the RTC page, the PCI ECAM window and the two PCI memory windows. Anything else, RAM and every other
device included (the eight virtio-mmio slots, whose devices DMA around the IOMMU; fw-cfg, the flash banks, the IOMMU, the PCI I/O-port
window), is INVALID_ARGS. Rights: READ, WRITE, MAP, DUPLICATE, TRANSFER (never EXECUTE, never
DMA). The frames are not in the frame database: they are never freed, zeroed or charged as pages,
and `vmo_read`/`vmo_write` on it are NOT_SUPPORTED. **The kernel never copies through device
memory**: a syscall buffer pointer that lands in an MMIO mapping is INVALID_ARGS. Errors, in
order: BAD_HANDLE; WRONG_TYPE (the resource, then `job`); ACCESS_DENIED (the resource without MANAGE, then `job` without MANAGE); INVALID_ARGS (the window); TOO_BIG (more than `abi::limits::MAX_PHYSICAL_PAGES`, 16,384 pages: the VMO's page index is built in the call, a page at a time, KW1, AC7); ACCESS_DENIED again for a creation policy of the named job that denies VMOs (after the window check); QUOTA (handle table or the named job's object limit); NO_MEMORY (the object cap). `job` is a job handle with MANAGE, or 0 for the caller's own job: the job whose limits the object is charged to (AC4, P5).

### vmo_create_dma_in(resource, pages, job) -> status, handle

The only call that makes a DMA VMO for a device domain (IOMMU-SPEC 4.7). `resource` is the root resource with MANAGE; `job` a job
handle with MANAGE, or 0 for the caller's job: it is charged the pages (and the VMO's index as kernel bytes). The frames come from the
ordinary allocator, **not promised contiguous**, with no per-object page limit; the VMO is pinned, committed and zeroed at creation and
fixed (no decommit, resize, copy-on-write child or pager). The frames are taken and zeroed `RANGE_STEP` (64) at a time under the frame
lock only, while no handle names the VMO (amendment 2026-11-26, OD168). Limits: the job's pages; the system DMA backstop (RAM / 16).
Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (`resource`, `job`: the kinds rank across both handles; a creation policy of the named job that denies VMOs); INVALID_ARGS (`pages`
is 0 or past the backstop); QUOTA (the job's pages or kernel bytes); NO_MEMORY (the backstop's room, the frames). The handle has the VMO
rights without EXECUTE, plus DMA.

(No call tells user mode a physical address (INVARIANTS D2): devices see I/O addresses from `iodomain_map`. The two old calls, `vmo_phys_addr` and the
two-argument `vmo_create_dma`, are gone with their numbers (AC1, IOMMU-SPEC 4.8): a buffer at a known physical address was only for devices outside
the IOMMU, and none is reachable.)

### resource_dtb(resource, job) -> status, handle, length

A read-only VMO (rights READ, MAP, DUPLICATE, TRANSFER, INSPECT) over the device tree OpenSBI handed to the kernel, with the firmware's seeds zeroed; `length` is the tree's size in bytes. **The
kernel keeps one copy** (T342, OD305): at boot it makes a VMO of the scrubbed tree, charged to the root job, and holds a reference on it for good. Each call makes a new VMO **object**
over that same VMO (the VMO store's reference count, so the pages are shared by every holder: a read through one handle is a read of the pages every other sees) and copies nothing. So the call charges **one
object** (and its record bytes) to the named job and **no page**, takes no memory for a copy (no NO_MEMORY from one), and a job's death, or the close of every view, frees nothing of the kernel's copy. No
handle carries WRITE and none can be given it (a duplicate or a replacement cannot add a right: ACCESS_DENIED; `process_map` with W is ACCESS_DENIED), so the pages never change after boot; a child made
from a view (`vmo_create_child`) copies on write into pages of its own (a SNAPSHOT child is charged to the VMO's job, the root, so only a caller with that authority makes one). `resource` needs MANAGE. `job` is a job handle with MANAGE, or 0 for the caller's own job: the job whose limits and creation policy the object is charged to (AC4, P5).
Errors, in order: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED (`resource` without MANAGE, or `job` without MANAGE or a job that denies VMOs); NOT_SUPPORTED if the kernel found no tree at boot (or one over `MAX_DTB_BYTES`,
16 MiB, which the boot refuses: the number is shared with `kcore::fdt::MAX_BOOT_DTB_BYTES`, and a host test holds a `MAX_HARTS`-hart tree, about 3 MB, under it); QUOTA if the named job is out of objects or its handle table
is full; NO_MEMORY if the kernel has no memory for the object or its handle (or its koids are at their end). The tree is data from the firmware: the reader (`kcore::fdt::parse`) is hostile-input safe.

### system_set_placement(resource, policy) -> status

Chooses how a wake picks a hart (PM4, KERNEL-V1-SPEC 5.6): `policy` 0 is **spread** (the default: the thread's last hart if it would run there, else an idle hart, else the hart
running the lowest priority) and 1 is **pack** (the lowest-indexed online hart running something below the thread, so load consolidates and the other harts stay idle; when
every hart is busy, spread's rule). Threads already placed stay where they are; the next wake uses the new rule; what a hart pulls is the same under both, so the scheduler's
guarantee (no hart runs a lower priority than a thread waiting for it) holds under both. `resource` needs MANAGE. Errors: BAD_HANDLE; WRONG_TYPE (not a resource);
ACCESS_DENIED (no MANAGE); INVALID_ARGS (any other `policy`). `debug_stat` 125 reads the policy in force, and 126 whether the firmware has the system-suspend extension (1) or not (0). `debug_stat` 127 says 1 on a kernel built with the round-robin class (the suite's priority controls skip themselves there) and 0 otherwise. `debug_stat` 128 says 1 when the kernel was booted with `aslr=off` (test builds: every random placement is the first fit). `debug_stat` 129 is the kernel image's slide in 2 MiB pages and 130 the direct map's move in GiB (HD3). `debug_stat` 132 prints the scheduler's state and the unfinished processes to the console as `##SCHED` lines in a debug build (for a test that timed out or failed; 0 in a release build). `debug_stat` 203 says 1 on a kernel built with `fault-alloc` (the allocation-failure sweep, KT9: 200 arms the calling thread so its `a2`-th kernel heap allocation fails once, 201 disarms and says whether it failed, 202 counts, 204 the VMOs that exist, 206 the registry's live objects, 205 runs a whole reachability sweep; only that build answers them). `debug_stat` 209 to 212 sum over every hart the reschedule IPIs received, the retentive suspends, the `wfi` idles and the idle nanoseconds (T213: the pair benchmarks print their rates per thousand round trips), and 213 says which idle policy the boot asked for (0 normal, 1 `idle=nosuspend`: never the firmware's suspend, 2 `idle=spin`: never halt; controls that separate the emulator's halt cost from the kernel's). `debug_stat` 230 audits the frame ledger (T294, INVARIANTS J6): it takes one reading under the memory locks and the kernel table's lock (the processes on their way out count, so it is exact), compares the frames the database has handed out with the frames the VMOs, tables, stacks, heap and IOMMU hold (and those the mappings of a process on its way out alone hold, T349; `debug_stat` 383 reads, since boot, how many such frames the audits have found), and the root job's page usage with the books of what was charged, and answers 0 when they agree, else 1 (a frame with no owner), 2 (a page no VMO explains), 3 (a process's tables beyond what it was charged), 5 (committed memory that could not be backed) or 6 (a kernel frame jobs pay for that no kernel stack or page table explains, T254), printing the reading to the console. `debug_stat` 232 is the number of frames of kernel stacks and page tables the jobs pay for in kernel bytes (T254), so a test that weighs the kernel heap against a job's kernel bytes can take out what is frames. `debug_stat` 241, 242 and 243 (T304; test kernels and the release-suite kernel count, a plain release kernel answers 0) are the takes of `VMO` (any family's, or `VMOSTORE`, since T305 B), the outermost entries of the job ledger's gate (LGS3, OD342: where the takes of `JOBS` were counted; the gate is no lock, `kmem::ledger_gate`) and the takes of `FRAME` on the calling hart since boot, as `(hart << 48) | takes`, so a test can count the memory-lock takes a stretch of its own calls cost and see that it stayed on one hart (INVARIANTS LN1: the calls on handles take none; the creating calls enter the gate alone). `debug_stat` 358 (TTB3, every build) is the `futex_wait`s that slept on the quiet path (no lock) since boot, over every hart, and 359 the entries of `suspend_blocks` that found the thread's `stop_owed` flag set (the raise path), so a test can see that the path it means to exercise was taken (the suite's `an_interrupt_reaches_a_quiet_futex_sleeper_on_another_hart` and `a_suspended_waiter_takes_no_global_lock`). `debug_stat` 410 (AVR2, test kernels and the release-suite kernel; a plain release kernel answers 0) is a counter of the read requests by index in `a2`: 0 steps run, 1 registrations with a pager, 2 requests completed, 3 requests freed, 4 closes that found a request complete, 5 closes that found it being stepped, 6 closes that found it registered (taken out of the pager's index), 7 requests freed by their stepper (a close that came during its step); all ones past 7 (the suite's `a_read_request_reads_every_backing`, `closing_a_read_request_frees_it` read them to show that the code they test was reached). `debug_stat` 411 (NR10, every build) is the longest walk of a futex bucket's list of key heads any hart has made since boot (the distinct keys that had sleepers in one bucket at the look: the bound of INVARIANTS F3), and 412 (test kernels and the release-suite kernel; a plain release kernel answers 0) the threads asleep in the futex table now (the suite's `futex_wait_never_answers_no_memory` and `a_mutex_under_memory_pressure_sleeps` read it with the machine's commit drained). `debug_stat` 355 (LGS3, OD342, every build; 0 for an index past the job slots) is the takes of the per-job lock `JOB` of the job whose index is `a2`, since boot, over every hart, so a test can see that a process churn below a job takes no lock of the jobs above it. `debug_stat` 310 to 315 (KSC1, OD275: acceptance of the IPC and synchronisation program is structural, so the suite reads how often a call takes which lock) are the lock-take counters, in every build, per lock class (`a2` is the class number of `klock::Class`, one constant each in `abi::lock_class`, which `klock` checks at build time: `COLLECTOR` 1, `HT` 2, `PROC` 3 (one process's record, OLF1), `THREAD` 4 (a user thread's own state, per thread since TTB3, OD351), `AIA` 5 (the interrupt controller's route table, OSP7), `IRQSRC` 6 (per interrupt source, ODV2), `OBJ` 7 (per object), `PORTQ` 8, `TIMERQ` 9, `CPUTIMERS` 10, `AS` 11, `PROCS` 12 (the writers of one shard of the process table, OLF1), `FUTEX` 13, `VMO` 14, `VMOSTORE` 15, `JOB` 16 (per job since LGS3, OD342; it was the one `JOBS`), `PI` 17, `TT` 18, `RQ` 19, `KSTACK` 20, `IODOM` 21 (per device domain, ODV4), `IOMMU` 22, `SLOTGROW` 23, `FRAME` 24, `HEAP` 25, `PALLOC` 26, `ENTROPY` 27, `UART` 28, `SLOTLIST` 29 (a class put into the order renumbers those after it: a program names a class by its `abi::lock_class` constant, never by a number of its own; LA1 deleted the old `PROCS`, which OLF1 gives back as another class; ODL2 deleted the class of the old global object lock, so every number went down by one; OSP3: `HT` counts, one take per call that reads or writes the caller's table, two for `process_start` and `process_clone_handles`, none for the calls that only look a handle up; `COLLECTOR` is taken by no call (the collector's thread and a creating call short of room); `SLOTGROW` is taken once for each chunk of 64 object slots the slot table grows by (OSP5: `debug_stat` 342 counts the chunks) and `SLOTLIST` once for each batch of 16 free slots a hart's cache refills from or drains to the shared list, or a chunk the growth puts on it; `TIMERQ` is taken since OSP4 by the timer calls, under the timer's `OBJ`, and by the timer tick); all ones for any other number): 310 the takes (an outermost take of a spin lock or the console's; a `try_lock` that got the lock counts, one that did not does not; the heap's magazine fast path takes no lock and counts none), 311 the contended takes (the take found the lock held and looked again), 312 the time the contended takes waited in `time` counter units (from the first look at the held lock to the lock being the hart's), all on the **calling hart** since boot as `(hart << 48) | count`; 313, 314 and 315 are the same three summed over every started hart. The lock counters are plain per-hart words written by their own hart. `debug_stat` 329 to 331 (SFU7, OD306) are the collector's triggers since boot: 329 the refusals of the five calls that answer at once that asked for a pass, 330 the lifts of the thread above the ordinary threads, 331 the asks and lifts the memory-pressure level made, 333 the slices of owed references (at most 256 each, KW1) paid since boot by anyone, and 334 the part of those paid by the collector and creating calls' rounds (a `handle_close`'s own loop pays the rest; what a close leaves owed is the registry's, so the collector can pay a share of a chain, and a test that counts a close's preemption points adds 334 to the call's own) (`debug_stat` 320 to 326, 328, 366 and 367, KSC6, are the passes and slices by the collector and by creating calls, the passes that ended, the live objects, the references the dying lists owe (326, ORG1: pushed minus paid, 0 at rest), the shells they hold outstanding (366), whether a pass runs or is asked for, or a unit of the collector or of a creating call short of room has not made its counts in 320 to 324 yet (367, ORG1; so a reader that sees 0 sees every pass that began or ended counted) and the collector's instructions retired (328); 327 sets the object cap on test kernels). `debug_stat` 316 and 317 (KSC2, K6) are the attention counters of the hart whose index is `a2` (all ones for a hart that was not started), in every build, since boot: 316 the attention kicks sent to it (a kill, a stop, a suspend of the process it was running, or the exit of one of its threads that takes the others with it; a process's kill sends nothing to a hart that runs another process), 317 the checks of a trap from user mode on it that found the running process's attention word moved since its last return to user mode, so took the full path (a thread's first entry is not one). The reading is made **before** the call's handle check, so it does not count its own check's section of `OBJ`; it does count the section of the calls before it (before OSP7 every call also cost four sections outside its own path, the trap entry and three on the way back to user mode; since OSP7 none in the steady state), which is why the suite brackets a call with `LockTakes::measure`, which takes its own readings' sections out by measuring an empty bracket first. Test: `lock_takes_are_counted_per_class`, host `klock/tests/stats.rs`. `debug_stat` 318 (OSP4 part 3, OD321, every build) is the longest hold of an object lock (`OBJ`, timed from the outermost take of a nested pair to its release) on the **calling hart** since its last reading, in `time` counter units, as `(hart << 48) | ticks`; the reading starts the next stretch from 0 (the suite's `a_big_message_is_copied_outside_the_lock`). `debug_stat` 335 to 339 and 341 (OSP4 part 3, every build, since boot, over every hart) say what sends a call the slow way: 335 the registrations of waits that found the predicate already true and 336 the runs of them that fell back to a poll; 337 the returns to user mode that loaded a thread's FP or vector copy with no lock (two threads taking turns on a hart), 338 the returns from a path that held no lock that went the slow way for that state; 339 the hot calls that fell back to the full path (nothing changed) and 341 the hot calls that ended on the full return (the suite's `pairs_on_different_harts_share_no_lock` prints them when it fails). `debug_stat` 356 (every build) counts the calls the full path made again after a hot call slept on the quiet path and fell back (an `object_wait` ended by a thread interrupt, say): the hart's published process (`cur_as`, its handle-table growth record, the attention word it saw) is then another thread's, or a process that was torn down meanwhile, so that call reads none of it (the suite's `thread_interrupt_after_a_quiet_sleep_marks_the_full_call`: a wait ended by an interrupt after a quiet sleep, with other processes started and ended meanwhile). `debug_stat` 343 to 346 (OSP7, every build, since boot, over every hart) say what still goes the slow way in and out: 343 the trap entries whose FP or vector state could not be saved with no lock (`fp::entry_save`'s slow way: a thread's first save, or state from another hart), 344 the returns to user mode that went `activate_current`'s slow way ( a mark, a pending register write, a switch to a thread whose process the hart had not published, an older ASID generation), 345 nothing (0 since ORG1: a call's own destructions are paid by itself, `wake::pay_dying`, so there is no cleaning another call left to count), and 346 the timers the tick raised. `debug_stat` 347, 349 and 350 (the OSP7 follow-up, every build; 350 since the red epic gate 47895947248) count the takes of `COLLECTOR` and `AS` made by chosen threads: 347 with `a2` 1 puts the calling thread in the watched set (four threads at most; 1 when it is in, 0 when the set is full), with `a2` 0 empties the set and starts the counts from 0 (the handle is checked first); 349 and 350 are the takes of `COLLECTOR` and of `AS` charged to the watched threads since, machine-wide. A take is charged to the thread its hart runs as it is made, wherever that is, so the takes of other threads are not in the count. 349 and 350 are read with no lock. 348 (the old global object lock's takes) went with that class (ODL2, ABI 25.0): it is an unassigned selector. `debug_stat` 342 (OSP5, every build) is the number of chunks of the object slot table made since boot, machine-wide (a chunk is 64 slots; each is made under one take of `SLOTGROW`, so the takes of `SLOTGROW` over a stretch are at most the chunks made in it plus the growths that failed for memory; the suite's `object_create_and_close_take_no_global_lock`). `debug_stat` 247 to 249 (T305 B, KERNEL-V1-SPEC 4.3) are the VMO families: 247 the times since boot a hart found a family's lock taken, over every family; 248 the same for the family of the caller's VMO handle `a2` alone, since that family was made (all ones when `a2` is not a VMO's handle); 249 the families alive; 250 the families' cells on the kernel heap (a dead family's cell goes with the last pin on it, so at rest 250 equals 249). `debug_stat` 233 to 240 (T255, T271 PR B) are the kernel's own charge against the commit: the times frames became tight, the heap's charges an allocation made itself that the commit refused (OD227), the heap's headroom top-ups it cut short (OD225), the kernel's reserve, its charge for the heap in frames, the heap's ordinary charged headroom in frames (the part not kept for promised index leaves), the frames the heap holds (slabs and runs) and the class-N reserve in frames (OD223); 251 and 252 (T271) are the slab refills served inline from the frame caches and the leaf allocator, and the small allocations no slab could serve; 253 and 254 the frames the heap has drawn from the class-N reserve now and at most since boot; 255 the largest heap request since boot in bytes, 256 the runs of frames asked for of order `a2` since boot, and 257 the bytes the early-boot arena used (T271 PR B); 258 the heap's headroom kept for promised index leaves in frames, 259 the bytes of index promised to VMOs and not yet built (OD228); 260 the bytes promised to the leaves promised builds have built since boot, 261 the heap's frames those builds took, 262 those of them not paid from the promise (an ordinary take or a draw of the class-N reserve: zero in a correct kernel), and 263 the frames the heap keeps for promises above their sum (`PROMISE_SLACK`, OD229). `debug_stat` 354 (LGS2, OD341, every build) is the takes of `HEAP` made inside the heap's account paths (`heap::at_jobs`, a memory section's end, the rebalance), since boot, over every hart: 0, since those paths change the machine's account and commit with no lock (the suite's `section_ends_take_no_heap`). `debug_stat` 270 (T261 PR 2) takes a process handle of the caller in `a2` and answers the process id the kernel holds that process under, provided its record names that very object (all ones for anything else): the suite compares it with the koid `object_get_info`'s HANDLE_BASIC reports for the handle (a process id is its object's koid). `debug_stat` 271 to 274 (T261 PR 3, OD158 (1), TLB2) read the caller's own address space's `ran_on`: 271 the harts that have run it (a bit per hart index, 64 to a word: `a2` is the word wanted, 0 for harts 0 to 63, and a word past the machine's harts answers 0, OD279; sticky while the process lives, a hart's bit leaves it when the hart goes offline, KERNEL-V1-SPEC 5.3), 272 the harts fenced in all by the flushes made for this space (an unmap, protect, decommit, replace step or quiet fault of it, and, since T312, the copy-log sync, a SNAPSHOT's write-protect and a pager's range clear each flush the space on its own account; a teardown's space is out of its cell and is not counted), 273 the harts the last of those reached (a bit per index, in the word `a2` names: the set at the time less the harts offline and the hart that made the change), and 274 the harts that are online now (the same bits and words); a test reads them around one call to see that the shootdown reaches the harts the space ran on and not the others. `debug_stat` 275 to 279 (T312, OD158 (1), SCHED-SMP-SPEC 3.10) read the flush steps made for the caller's own address space: 275 the flushes by range (one per range and ASID: an unmap of one page under one ASID is one), 276 the flushes of a whole ASID (a change of more than 64 pages or 4 ranges, or of ranges times ASIDs above 8, or a freed page table), 277 the flushes of the whole TLB (the space held more ASIDs than its set keeps), 278 the pages the ranges named in all, and 279 the ASIDs the space may be cached under now (normally one; two after its tag was refreshed, until every hart that ran it has flushed since). A step clears at most 64 entries, so each flush of an unmap of 100 pages names 64 and then 36. `debug_stat` 376 to 378 (OMM4, every build) read the drain of the dying VMOs: 376 is 1 while a drain is pending (a VMO of more than 64 pages was released and its
pages are not all back), 377 the units of the drain begun since boot (by the memory worker, by a call refused for room that helps it, or by an idle hart's scrub),
378 the items the memory worker has run since boot (the drain's and the notices'). 398 (AVR6) the waiters registered on swap areas' pagers (reads for pages out on swap and room waits: 0 when nothing waits for swap). 399 (AVR6, test kernels and the release-suite kernel) takes frames for the kernel until `a2` are free (0: until none can be had; at most 8,192) and holds them, answering how many are held, 400 gives them all back (401: the pages' waiters the starved entry ended for want of a frame with no write in flight, since boot, 402: the swap areas flushed by a write's answer on another area since boot: the swap tests' oracles that the path they name ran; 403: the swap areas' starved marks as a bitmask of the areas' table slots, 0 when none is starved; 404 (`a2` nonzero sets, 0 clears; answers the old setting) makes `kcore::swap::in_begin` find no frame for a read, whatever the machine has, so that a read reaches the starved entry without the machine being drained (a drained machine fails the call's own allocations first, which is another state); 405 (`a2` the area's table slot plus one, 0 clears; answers the old setting) turns the entry/answer handshake on for the entries of that area: an entry that finds a write in flight stops between its two accesses (the mark, the count) until a write's answer has lowered the count and loaded the marks, which that answer then uses for its flushes; the stop is bounded; 406 answers 1 when an entry is stopped there (or was, and the answer let it go) and 2 when its stop **ended by the bound** and not by the answer (the test fails on it); 404 to 406 are inert unless set, and are answered by the kernels with the feature `test-knobs` only (every build but the production `release`; 403 and 399 are answered as before)); the kernels with no `test-knobs` carry none of the code of 404 and 405: the suite's swap tests use them to run the machine out of frames, which a user program cannot do (the commit is refused first). 379 (OLF3) the preemption points between two slices of the handle drains of process teardowns since boot. `debug_stat` 397 (AVR1, every build) is the reaps of dead pagers' waiters that a payer made since boot (a pager's death is the close's own act: the suite's `a_dead_pagers_waiters_are_answered_at_its_close` sees it one higher when its `handle_close` of the pager's channel returns). `debug_stat` 375 (OMM3; test kernels and the release-suite kernel, every other kernel answers INVALID_ARGS) makes the calling thread's next `vmo_commit` be refused as if the machine had no frame, before it does anything, so that the call's reclaim pass and its retry run (the suite's `memory_calls_take_no_global_lock` sees them on the census path `reclaim_pass`); it answers 0. `debug_stat` 231 is the number of the last reachability sweep begun (test kernels; a release kernel answers 0), so a test can say how many sweeps a stretch of teardowns ran. `debug_stat` 381 (IPF3) is the SHARED futex waits that slept on the quiet path since boot, over every hart, and 382 the SHARED quiet wakes that woke someone. `debug_stat` 385 (LOCKWAIT, SCHED-SMP-SPEC 3.12 B2) with `a2` a lock class's number (as 310 to 315) is the longest any hart waited for a lock of that class since boot, in `time` units, on a kernel built with `latency-trace` (else 0; all ones for a number that is no class). `debug_stat` 407 (every build) is the frames the allocator's leaf has free (not the frames the harts' caches hold) and 408 the order of its largest free block plus one (0: none free): the suite's `large_block` names them when a LARGE VMO's block is refused, since a 2 MiB block is a matter of how the free frames lie (run 50488944029). `debug_stat` 131 is how many calls of the old numbers of `clock_get` and `port_wait` the kernel has refused since boot (T313: the system library computes the clock in user mode, so a program's reads do not count; other unknown numbers are not counted).

### hart_set_online(resource, index, online) -> status

Takes hart `index` out of the scheduler (`online` 0) or brings it back (1) and returns when it has got there (PM1, KERNEL-V1-SPEC 5.3). Going offline is logical: the hart stays
powered and parks in its idle loop (the firmware's hart-stop is not used; see tidy item T228). It leaves the placement, pull and mark sets and the shootdown and poke sets (it flushes its TLB and leaves every address space's `ran_on`, so a shootdown for a space no longer asks it; a hart that comes back starts with an empty TLB and enters a space's set again when it next runs it); the thread it
was running is displaced and every thread and timer homed on it moves to online harts; its per-hart frame cache and heap magazines go back to the shared pools; device sources aimed at
it move to another online hart (IOMMU-SPEC 8.5: each gets an identity in that hart's file first, and the old one is retired by the hart
that had it). Coming back: its clock is reset, its TLB flushed, and placement may choose it again. Idempotent when the hart is already in the requested
state. `resource` needs MANAGE. Errors: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED; INVALID_ARGS (no such hart, `online` above 1); BAD_STATE (it is the last online hart, a thread is pinned to it,
or another `hart_set_online` call is under way, for any hart; a thread pinned to the hart cannot be made while the call takes it offline); NO_MEMORY (going offline: the other online harts have no free interrupt identity for a route the hart holds; nothing
changed, the hart stays online; the refusals of BAD_STATE change nothing either). OK means the hart is offline: its routes are on other
harts, and the identities they left may still be retiring on it (it keeps taking its file's messages until then); TIMED_OUT (the hart did not get there within two seconds: a kernel bug; the hart goes on towards the requested state, so the call can be repeated and answers OK once it is there). Hart 0 never goes offline today: the boot thread and the default affinity of kernel threads are pinned to it (BAD_STATE).

### hart_info(resource, index) -> state

Returns in `a1` the state of hart `index`: 0 offline, 1 starting, 2 online, 3 draining. `resource` needs MANAGE. Errors: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED; INVALID_ARGS (no such hart).

### system_suspend(resource) -> status

Suspends the machine to RAM through the firmware (PM3, KERNEL-V1-SPEC 5.5). `resource` needs MANAGE. Errors: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED; NOT_SUPPORTED, with nothing changed: the firmware has no system-suspend extension (`debug_stat` 126 says
whether it has), or it has and the kernel cannot yet stop its harts the way the extension requires (T229). **As built, the call is always NOT_SUPPORTED**: the QEMU `virt` firmware has no such extension, so the suspend path itself has never run; what is built is the
save and restore sequence (`kcore::powerseq`, host-tested over a fake machine) the path will use.

### Device domains (IOMMU6; IOMMU-SPEC 4, 6, 7.4)

A device domain is the I/O address space of one device id behind the platform IOMMU. The supervisor creates it and keeps the control
handle; it gives the driver a duplicate with IO_MAP and IO_UNMAP only, through which the driver maps DMA VMOs it holds and learns their
I/O addresses. The kernel chooses every I/O address (lowest fit, never reused before its fence) in the domain's **window: 2^28 pages (1 TiB, the top half of
Sv39x4) from `IO_BASE` (2^40)**, the first 2048 pages of which are the interrupt window (IOL5). What a domain holds of the window follows use (IOL6, OD410 (5)): its
allocator keeps a bitmap pair of 8 KiB for every 128 MiB (2^15 pages) of the window up to the highest address it has handed out, made by the map that first needs
it (outside every lock, charged to the domain's job in kernel bytes, credited when the domain is destroyed), and a map whose range fits what is made allocates nothing;
a map, an unmap and a fence's completion look at the words of their own range (a 64th of its pages), the summaries of the chunks they touch or cross and, at most, the
words of one more chunk (an unmap's fence completion: the free runs beside the range, none when a neighbour is live or is the chunk's first or last run; a map: the words of the chunk it
cuts its run from, to keep the chunk's longest free run exact), and never at the rest of the window. A destruction frees the chunks 64 to a hold, with no lock. A mapping holds its VMO until its
removal's fence has completed. Each call takes the domain's own lock (`IODOM`, ODV4), the IOMMU unit's (`IOMMU`) and the
memory locks in separate sections in the order of IOMMU-SPEC 11.2 and waits for its fences with no lock held (a look at the commands the unit
published and the IOMMU's head, ODV4), bounded by `IOMMU_FENCE_BOUND` (100 ms); large maps, unmaps and destructions go `RANGE_STEP` (64) pages
per hold of `IODOM`, and `IOMMU` is taken only to submit commands (once a map or an unmap), to write the directory and to allocate (twice a
create and twice a destruction). The handle errors rank across the handles of a call: every BAD_HANDLE first, then
WRONG_TYPE, then ACCESS_DENIED.

### iodomain_create(resource, device_id, job) -> status, handle

A domain for `device_id`, attached at once (the device leaves the empty directory or the quarantine). `resource`: the root resource
with MANAGE. `job`: a job handle with MANAGE, or 0 for the caller's: it pays for everything the domain holds (IOMMU-SPEC 5.3) and the
domain holds a use of it until its record is freed; the domain's object is charged to it, as every object is (AC4). Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (either handle; a creation policy of the named job that denies device domains);
INVALID_ARGS (`device_id` is not an id the tree's `iommu-map` covers); BAD_STATE (a live domain exists for the id, including one whose
destruction has not completed); QUOTA (the job's kernel bytes or objects, the handle table); NO_MEMORY (the machine's commit: the domain's root and
MSI table are the job's kernel frames, 4096 bytes each with a frame of commit, and the directory pages the device's context may need are the kernel's
own charge against the commit, T255; table frames, a soft-context id, a fence that did not complete). On failure nothing is left and the device's
state is unchanged. The handle has the rights listed under Rights.

### iodomain_map(domain, vmo, vmo_offset, pages, access) -> status, io_address

Maps `pages` pages of `vmo` from byte `vmo_offset` at an I/O address the kernel chooses, and returns it once the invalidation and fence
that follow are complete. `access` is 1 (READ: the device may read) or 3 (READ and WRITE). Needs IO_MAP on `domain`; on `vmo`, DMA,
READ, and WRITE when `access` has WRITE (IO4: never wider than the handle). The same page may be mapped any number of times; each mapping
is charged. Errors, in order: BAD_HANDLE; WRONG_TYPE (`domain` not a domain, `vmo` not a VMO or not a DMA VMO from
`vmo_create_dma_in`); ACCESS_DENIED; INVALID_ARGS (`pages` 0, `vmo_offset` not page aligned, the range not inside
the VMO, a bit of `access` other than READ and WRITE, or READ missing); BAD_STATE (the domain was destroyed, also when its destruction
begins while a large map is under way: the map gives way and is rolled back); QUOTA (the job's I/O-mapped pages, its kernel bytes
for the record, the tables or the allocator's chunks, IOL6: a map that goes above the made chunks is charged the most any such run could need, `ceil(pages / 2^15)` chunks and their
groups, and is credited what it did not take); NO_MEMORY (the machine's commit cannot back the tables the map may need, which are the job's kernel frames with
their commit, T255, checked before anything is mapped; no free run of `pages` I/O pages in the window's 2^28; the chunks could not be allocated; a fence that did not complete). A failed map is rolled back as an unmap: nothing is
left mapped and nothing freed before its fence.

### iodomain_unmap(domain, io_address, pages) -> status

Removes the one mapping `iodomain_map` returned at exactly `io_address` and `pages`. When it returns, the device can no longer reach the
frames and the mapping's hold is gone. Needs IO_UNMAP. Errors, in order (OD171, IOMMU-SPEC amendment 2026-11-26 part 4): BAD_HANDLE;
WRONG_TYPE; ACCESS_DENIED; BAD_STATE (the domain was destroyed, also by a destruction begun after the handle was resolved and before
the unmap's first step); INVALID_ARGS (not exactly a live mapping of this domain: `pages` 0, `io_address` not page aligned, no such
mapping).
Never NO_MEMORY or QUOTA. A fence that does not complete within its bound still returns OK and leaks the frames (counted, `debug_stat` 158). An
unmap under way when the domain's destruction begins returns OK: the destruction's fence covers it (OD170).

### iodomain_destroy(domain) -> status

Detaches the device (it becomes Quarantined: an empty table, fault reporting off) and empties the domain: every mapping is removed,
then the domain's tables, root and record are freed after the fence (IOMMU-SPEC 6.3), and its job credited. Needs IO_DESTROY. Errors:
BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED. A destroyed domain's destroy is OK and does nothing, and so is the destroy of a domain that another destroyer is already destroying (it does not wait for the other's holds or fence: whoever began finishes). **Step 1 is several holds of the domain's lock** (IOL5): the first makes the domain Detaching (maps, grants and moves are refused from then on), then the enable bits of its granted vectors are cleared 64 vectors a hold, a preemption point between two (the same for a domain handle's last close; the ending of the vectors' routes and the clearing of their records are in slices of 64 as well), and the last writes the device's quarantine state and queues the invalidations and the fence; a domain's walks of its vectors visit the ones granted (a bitmap), not its 2048 slots. The call returns when the device is
quarantined and the domain's mappings are released (the call finishes that itself); the domain's vectors' identities are retired by
their harts and their charges credited **in the background** (ODV1, the device worker), and `TERMINATED` rises on the domain object when all of it is
done (immediately, when the domain has no vector). **When `TERMINATED` rises, and when it does not:** it rises exactly once, after the destruction's last step on the
store's side **and** the retire and credit of the last vector, whichever ends last; a destruction whose fence never completes is abandoned (leaked, counted) and raises it all the
same. A vector's identity is retired by **the hart that holds it**: a route whose hart never answers (parked, or offline without having evacuated) is never retired, its
charge is never credited, and `TERMINATED` does not rise: a waiter should give `object_wait` a deadline. The worker runs below an ordinary thread, so a machine whose every
hart is busy with ordinary threads would delay it without bound; a queued unit that has waited 20 ms unserved is therefore lifted by the timer tick to the top of the ordinary
priorities until it has run (the collector's rule), so `TERMINATED` and the credits come within a few ticks of the retire whatever the load. **Closing the last handle** begins the destruction the same way (and so does the teardown of the last
process that held one): the device is quarantined (step 1's holds, as above) and the call returns; the device worker ends it in the background (the mappings' holds dropped, the
soft-context id and the tables freed, the job credited: until then the job's usage still counts it). `iodomain_create` for the same device in the meantime waits for
the worker and does not fail with BAD_STATE for a destruction in progress. A destroyed domain's other handles stay valid: `iodomain_map`, `iodomain_unmap` and
`iodomain_grant_vector` are BAD_STATE. The destruction revokes the domain's vectors (their objects stay, dead: IOMMU-SPEC 10.6).

### iodomain_grant_vector(domain, index) -> status, interrupt, msi_address

Grants vector `index` of the domain's device (IOMMU-SPEC 8.3): an MRIF entry at `index` of the domain's MSI page table, an interrupt
file of its own (512 bytes, eight to a frame) in which only identity 1 is ever enabled, an identity on the online hart with the
fewest routes (if that hart does not open it within the fence bound, an identity on the calling hart instead), and an **interrupt object** of the kind vector, armed. Returns a handle to it (rights DUPLICATE, TRANSFER, WAIT,
INSPECT, MANAGE: the rights of an interrupt object; it names no identity, file or address and cannot grant or revoke) and the address
to program into MSI-X table entry `index`, `IO_BASE + index * 4096`; the data word is always `abi::iodomain::MSI_DATA` (1), so it
is a constant of the ABI rather than a returned value. The pair works only for this device through this domain. The call returns once
the entry's fence has completed. Charged to the domain's job (the job `iodomain_create` was given; its interrupt object too, and a creation policy that denies interrupts makes the call ACCESS_DENIED with nothing granted): one vector (the job's vector limit, a field of the limits record, hierarchical) and the file's 512 bytes
of kernel memory, given back when the vector's identities are all free again. Needs IO_GRANT (the supervisor's handle; a driver's
duplicate with IO_MAP and IO_UNMAP cannot). Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED; INVALID_ARGS (`index` 2048 or
more: a device has MSI-X's 2048 vectors, IOL5); BAD_STATE (the index is granted, or the domain was destroyed); QUOTA (the job's vector limit or kernel bytes, the handle table: **not while vectors a close or destroy gave up are still being retired and credited**, ODV1: the call then waits for that, four waits of 50 ms at most, and looks again, so a close followed by a grant at the limit is not refused for the worker's lateness); NO_MEMORY (no free
identity on any online hart, a fence that did not complete, or the first vector of a group of eight when the machine's commit has no room for its
file's frame, which is the kernel's own charge, T255): nothing is granted. A refused grant's identity and charge come back in the background (ODV1).

A vector is **revoked** when the last handle to its object closes (at once, before the closing call returns: the enable bit cleared and the entry
made invalid, so the device's next message is a fault; then, in the background (ODV1, the device worker), the entry invalidated and fenced, its identity retired
by its hart, and the identity, the file and the charge freed) or when its domain is destroyed (the destruction's fence covers its entries; the identities and
charges in the background, as above, and `TERMINATED` on the domain says all of it is done); after a destruction the remaining handles name a
dead object that never fires again (`interrupt_ack` and `interrupt_deliver_here` are BAD_STATE). A message to a page whose vector is
not granted is an IOMMU fault (cause 262, the MSI entry not valid), a data word other than 1 sets a bit in the vector's own file that
sends nothing (found and counted at the next acknowledgement, at revoke or when the domain's files are freed: `debug_stat` 147), and a
data word above 2047 or a misaligned address is cause 263 (IOMMU-SPEC 8.4).

### iodomain_fault_read(domain) -> status, word, io_address

The oldest unread record of the domain's ring of 16 (IOMMU-SPEC 7.4), removed: `a1` = cause | direction << 16 | dropped << 32
(direction 0 none, 1 read, 2 write, 3 execute; dropped: the faults not stored since the previous successful read, reset by this one),
`a2` the I/O address. DEVICE_FAULT stays raised while a record waits. Needs INSPECT. Errors, in order: BAD_HANDLE; WRONG_TYPE;
ACCESS_DENIED; SHOULD_WAIT (the ring is empty). **DEVICE_FAULT may be up with the ring empty** for the moment between a fault's record being added and its
signal being raised (ODV2: the fault interrupt adds the record and raises the signal in two steps, each one take of its own lock, and a read in between clears
the signal only when no later record raised it): the read then answers SHOULD_WAIT and clears the signal, and the record that raised it again sets it again.

### futex_wait(address, expected, deadline, flags, bitset) -> status

Sleep if the 32-bit word at `address` (in the caller's address space) still equals `expected`. The
check and the enqueue are one step under the key's bucket lock (no lock is held while it sleeps, and `futex_wake` switches only when its wake asked for it, or when a kill, stop or dirty FP state needs the full path: L14. A SHARED wait or wake goes the same way: no futex call, private or shared, takes a lock with one instance, IPF3), so a wake that follows a user-mode store
to the word is never lost; the word is read with one aligned atomic load. `deadline` is an absolute
time in nanoseconds: `0` polls (equal: TIMED_OUT at once, no sleep), `u64::MAX` waits forever. OK when woken (the
sleeper left the table because of a `futex_wake`); spurious wakeups are allowed, so callers re-check.

**The flags word** (`abi::futex_flags`, OF4, ABI 20: the register was ignored before) has two bits, and a bit not defined is INVALID_ARGS. **SHARED (1)** names a *shared* futex: its key is the VMO the word's mapping maps and the byte offset of the word in it (not the process and the address), so that every process that maps the VMO, at whatever address, sleeps and wakes on the one word. The VMO is named by its **uid**, a 64-bit number the kernel gives it at creation and never gives again (CNT1, VID1; the VMO's id is where the store keeps it, and is not part of the key), so a futex does not outlive its VMO into another. A sleeper needs the word readable, as a private one. A call that reads or stores the word through its frame (a wait, a PI lock, a requeue's first word) on a mapping whose page can be replaced by a write is refused with BAD_STATE: a mapping of a PRIVATE or SNAPSHOT child, of the VMO a child hangs under, of one that has had a parent (a copy-on-write, the same word is then two frames at two moments); the check is made at the call, and a child made afterwards does not unmake a sleeper, and a wake, a PI unlock and a requeue's second word, which name sleepers by the key, are not refused for it (but user code that loads the word sees the copy, and a new wait is refused: do not make children of a VMO whose futexes are in use). **BITSET (2)** (`futex_wait` and `futex_wake` only): `bitset` (`a4` of a wait, `a3` of a wake) is a non-zero 32-bit mask; a wake whose mask shares no bit with the sleeper's leaves it asleep. Without BITSET the mask is every bit and the register is not looked at. The plain call is `flags` 0.

Errors, in order: INVALID_ARGS (a flag bit not defined; BITSET with a bitset of 0 or wider than 32 bits; `expected` wider than 32 bits; `address` not 4-aligned, outside user memory, not readable or not mappable; SHARED and `address` in no mapping); BAD_STATE (SHARED and the mapping is copy-on-write, above); SHOULD_WAIT (the word differs from `expected`: nothing
slept); TIMED_OUT (the deadline passed, never earlier, or a poll of an equal word); INTERRUPTED. **Queueing is never refused for memory** (NR10): the sleeper's place in the table is a node in its own thread's record, so queueing allocates nothing and no user-space lock spins on a refusal. The word's page is resolved as for any copy ("Copying from and to user memory"): a page that is not there and cannot be made is refused from that, for want of memory or of quota, before anything is queued. The kernel first helps a pending drain and runs one reclaim pass (with swap attached, again for each write that completes) and makes the call again, as for `vmo_read`; only a page that cannot be made after that answers. The C library reports it as the call's error (`ENOMEM`, or `EAGAIN` for a job at its limit) where its function can fail (`pthread_mutex_lock`, `pthread_join`, `pthread_once`, `pthread_cond_destroy`, `pthread_barrier_destroy`, `pthread_mutex_lock` of a PI mutex); `rt`'s infallible `Mutex::lock`, `Once` and `Condvar`, and the C library's barrier wait and read-write locks, which cannot back out of their protocol, end the process naming the status. A kill ends the
sleep (a sleeper that `futex_requeue` moved and that an event elsewhere in the system woke, with no interrupt for it and its deadline not passed, returns OK as a spurious wake: the caller checks its word and calls again with the same deadline); the sleeper leaves the table whichever way it ends (a sleeper that `futex_requeue` moved is found where it went). No rights are involved: a private futex is a
(process, address) pair and naming one grants nothing the process could not do with its own memory; a shared one is the same for a process that maps the VMO, and the right to *wake* it is the right to write it (`futex_wake`).

### futex_wake(address, count, flags, bitset) -> status, woken

Wake up to `count` sleepers on `address`, oldest first (FIFO), that answer to the bitset; `woken` is
how many. Without SHARED the futex is the caller's process's: another process sleeping on the same address number is not touched. With SHARED the futex is the VMO and the offset of the word in the caller's mapping, and **only a process with a writable mapping of the word may wake it** (OD151: a reader of a VMO can sleep on a word but not wake the writers' sleepers, so a process that can only read cannot be used to wake another process's futex): ACCESS_DENIED otherwise. `count` 0 wakes
nobody. Errors, in order: INVALID_ARGS (a flag bit not defined; BITSET with a bitset of 0 or wider than 32 bits; `address` not 4-aligned or outside user memory; SHARED and `address` in no mapping); ACCESS_DENIED (SHARED and the mapping is not writable). A wake is not refused for the state of the VMO's pages (the sleepers are named by the key). A private wake needs no mapping (nobody can be sleeping on an address the sleeper could not read), and the kernel needs no memory to wake or to requeue (the lists it works on are the sleepers' own records), so a wake cannot run out of memory.

### futex_requeue(address1, address2, wake, requeue, expected, flags) -> status, woken, requeued

Linux's `FUTEX_CMP_REQUEUE` (OF4): if the word at `address1` still holds `expected`, wake up to `wake` of its sleepers (oldest first, every bit), then move up to `requeue` of the rest to `address2`'s futex, in order, each keeping its bitset and its process; `woken` and `requeued` are the counts. The compare, the wakes and the moves are one step with both futexes' buckets locked (the lower bucket first), so a sleeper is on the one futex or the other at every moment, never in neither: a wake of `address2` that follows the call finds it. `flags` is 0 (both futexes private) or SHARED (both shared: both words in writable mappings of VMOs whose pages are their own, as for `futex_wake`); BITSET is not defined for it. A condition variable uses it to move the sleepers of the variable to the mutex's word without waking them all.

Errors, in order: INVALID_ARGS (a flag bit not defined, BITSET included; `expected` wider than 32 bits; an address not 4-aligned or outside user memory, or in no mapping; the two addresses name one futex; SHARED and the first word's mapping not readable); ACCESS_DENIED (SHARED and a mapping is not writable); BAD_STATE (SHARED and the first word's mapping is copy-on-write: the second word is only a key); SHOULD_WAIT (the first word differs from `expected`: nothing was done); **The move is never refused for memory** (NR10): a requeue moves nodes that already exist, so it allocates nothing and moves every sleeper it is asked to, up to `requeue` (the first word's page is resolved as for `futex_wait`). The second word is not read.

### interrupt_create(resource, source, job) -> status, handle

An interrupt object for AIA source `source`: one of the sources the admitted devices of the device tree name in `interrupts` (`kcore::aiatree`: on
QEMU `virt` the RTC, 11, alone: the virtio-mmio slots and their sources 1 to 8 are not admitted since IOMMU12), up to the APLIC's `riscv,num-sources`; every
other source, the console's included, is refused (the kernel never keeps for itself a source an admitted device names). The kernel delivers the source to an interrupt
identity it chooses in the calling hart's IMSIC file (IOMMU-SPEC 8.1: identities are per hart, 0 is invalid and 1 the inter-hart interrupt; any
other identity up to `riscv,num-ids` may be used). `resource` needs MANAGE. `job` is a job handle with MANAGE, or 0 for the caller's own job: the job whose limits the object is charged to (AC4, P5). The object is charged to that job. Rights: DUPLICATE, TRANSFER, WAIT,
INSPECT, MANAGE (acknowledge). The source is delivered (as an MSI to the IMSIC) to **the hart that called `interrupt_create`** (or, when that hart is going offline,
to the online hart with the fewest routes), and is masked when the object is destroyed. When it fires the kernel takes the message, **masks the source** and raises INTERRUPT; waiters wake. `interrupt_ack` asks for the source to move to the hart that acknowledges, so delivery follows the driver thread (the move is made a little later, by the kernel's device worker: the next message may still arrive on the old hart). A source may also be pending from before the object
existed (a device that raised its line while nobody listened): **drivers must tolerate a spurious
interrupt** right after `interrupt_create` and check their device's own status. Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (the resource without MANAGE, then the job: without MANAGE, or a creation policy that denies interrupts);
INVALID_ARGS (source 0, not a source of an admitted device, or past 32 bits); BAD_STATE (a live object already owns the source); NO_MEMORY (also when
the calling hart's file has no free interrupt identity, or the IMSIC does not list the calling hart: nothing changed).
The object's state (its source, INTERRUPT and its claims) is under its own lock; the kernel finds a source's owner through a word set before the
source is unmasked and fires it with no global lock and no allocation (INVARIANTS OW1).

### interrupt_ack(interrupt) -> status, claims

Clear INTERRUPT and unmask the source (a level still asserted fires again at once); the device condition must be cleared first or a level-triggered
device fires again. `claims` is how many times the kernel has claimed this source for the object
(a storm shows here). When the acknowledging hart is not the one the source is delivered to, the call asks the device worker to move the route to
a new identity in this hart's file, and returns; the move is made a little later (the source stays aimed where it was until then, and a message may arrive
there; when the file has no free identity, or the hart is going offline, the route stays where it is and the next acknowledgement from another hart asks
again); the old identity is closed, checked for a message still on its way (delivered, not lost) and freed by its own hart (IOMMU-SPEC 8.1). Rights: MANAGE. BAD_STATE if the source has not fired since the last ack.

On a **vector** (IOMMU7, IOMMU-SPEC 8.5) the mask is the enable bit of the vector's own interrupt file: the acknowledgement clears
INTERRUPT, sets the enable bit, then reads and clears the file's pending bit, and if it was set (a message came while the object was
fired) fires the object again at once; it also takes the file's stray bits (data words other than 1, counted in `debug_stat` 147). It
issues no IOMMU command. The vector's first `object_wait` or acknowledgement asks, once, for it to be moved to the calling hart (placement); the kernel's device worker
makes the placement after the call has returned (`debug_stat` 148 shows where the route is); a placement that finds no free identity on that hart's file, or
whose move stays busy past its bound, is asked again by the next first wait or acknowledgement (owner answer 4: `debug_stat` 372 counts them, 371 the placements made); one whose fence times out leaks the vector (IO8) and is not asked again. After
that only `interrupt_deliver_here` or a hart going offline moves it. BAD_STATE also for a vector whose domain was destroyed.

### interrupt_deliver_here(interrupt) -> status

Moves the interrupt's delivery to the calling hart (IOMMU-SPEC 8.5). On a vector: an identity is taken in this hart's file and opened
there, the vector's MSI entry is rewritten to name it with one store, invalidated and fenced, and then the old identity is retired by
its own hart (until then both deliver to the vector); the call returns when the entry names the new identity. An explicit placement
counts as the vector's placement (no first wait moves it again). On a wired source it moves the route as an acknowledgement does.
Rights: MANAGE. Errors, in order: BAD_HANDLE; WRONG_TYPE (not an interrupt object); ACCESS_DENIED (no MANAGE); BAD_STATE (a vector
whose domain was destroyed or that is being revoked, or whose move did not complete: a fence that did not complete leaks the vector,
IO8, its file disabled so that it sends nothing); NO_MEMORY (the calling hart's file has no free identity: nothing changed).

### process_create(job) -> status, handle

**QUOTA or NO_MEMORY from this call can be transient** (SFU7, OD306): the refusal is answered at once, asks the collector for a pass in the section that refused it, and a retry after a collection may succeed ("Object lifetime").

A new, empty, not yet started process: an address space with nothing mapped and an empty handle
table, charged to a job (S4.5): `job` is a job handle with MANAGE, or 0 for the caller's own
job. Errors: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED (`job` without MANAGE; then a creation policy of the job or one above it that denies processes); QUOTA (the job or an ancestor is
at its process, page or kernel-byte limit, or the handle table is full); NO_MEMORY (`MAX_PROCESSES` reached, or no memory, or the koids have run out: CNT1). The new process's **id** is the koid of its process object (KERNEL-V1-SPEC 3.3), so the koid HANDLE_BASIC (`object_get_info`) reports for the returned handle is the id the kernel keeps the process under; the kernel's own loader gives the process it starts the same (a process object the kernel holds, not a handle of the program's), and no id is ever issued twice.

**A closed process's charges come back later** (OLF3). Closing the last handle of a process that never started ends it, and its teardown is a kernel thread's, so a creation right after the close may be refused for what the dead process still holds: a shortage now is a refusal now, and the kernel neither waits nor retries. A program that needs the charges back does `process_kill`, then `object_wait` for TERMINATED, then closes the handle: TERMINATED is raised after the credits. (As for any process, not covered by it: the pages of a large VMO that died with it, which come back when the memory worker has drained them, and what only the collector or the device worker can free.)

### process_self() -> status, handle

A handle to the calling process, with MAP_INTO, THREADS, EXCEPTION, CLONE_FROM, INSPECT, WAIT and DUPLICATE (not TRANSFER, KILL, SUSPEND or START: a process ends itself with `process_exit`; AC2). For a process the kernel's loader started the handle names the process's own object (its koid is the process's id); for a process another created it is a separate view object, since the creator's handle is the one whose closing ends the process. **The view object is the one creating call with no `job` argument and no creation policy** (AC4): it is a handle to a process that exists, not a new kind of resource, and it is charged to the caller's own job.

### process_map(process, vmo, vaddr, vmo_offset, length, flags) -> status

Map `length` bytes of `vmo` starting at byte `vmo_offset` into `process` at `vaddr`, A stranger's mapping of a VMO a `vmo_decommit` or shrink holds (its pages go in batches, see `vmo_decommit`) waits for the call to end, lending it its priority, and is made again by the kernel, before any page table of a large mapping is built (NR2, OD419). A mapping (or clone) of more than 128 MiB builds its page tables a slice at a time with the locks let go between (T297, OD201): a sibling that keeps unmapping, or mapping into, the range meanwhile makes the slices that a freed table touched be built again, with no count and no RETRY (T372).
permissions `flags` (R = 1, W = 2, X = 4; write or execute implies read; W and X together is
INVALID_ARGS, INVARIANTS M2). **No permission bits** (T306, NT's `PAGE_NOACCESS`) map a guard range: the region is there (it costs its record and
remembers its ceiling, so `process_protect` can raise it) but none of its pages is ever translated, and any access to it is a page fault, an exception
to the process's handler, never a commit (so a RESERVE VMO mapped this way costs nothing until it is committed and given access). Pages are committed on first touch, **except** that a VMO charged to a job that is
neither the caller's nor the target process's must already be committed over the mapped range (BAD_STATE
otherwise; slice V, INVARIANTS V1): a process cannot be killed, or a stranger charged, by memory it was handed.
Rights: MAP_INTO on `process`; MAP on `vmo`, plus READ for any mapping, WRITE if W, EXECUTE if X.
**Under `MAKE_EXEC` (DL3), in a target whose job has the bit:** a handle with both WRITE and EXECUTE gets a ceiling of one of them, the one the flags ask for (a mapping that asks for neither gets a ceiling of W, and no X), so one mapping can never be switched from W to X; and **one VMO is never writable in one mapping and executable in another, whatever the handles' rights are** (a W+X handle duplicated into one without EXECUTE and one without WRITE is still one VMO): a W (or X) mapping of a VMO that has an X (or W) mapping anywhere, is ACCESS_DENIED (the check reads the VMO's own list of mappings, which carries the writable and executable bits). **And the VMO's own mark** (T384): a W mapping made in such a target, a raise to W by `process_protect`, a writable region cloned into it, and a `vmo_write` by a caller of such a job (`vmo_read`/`vmo_write`) mark the VMO written (`Vmos::code_written`: set by no other write, cleared by nothing, not by the unmap of the mapping, and given to a child made of it); **an X mapping of a marked VMO is ACCESS_DENIED** whatever handle asks, so map W, write, unmap, map X is refused as the two mappings at once are. A mark made in a call that then fails (no memory for the region) stays: it only ever refuses more. **A mapping that existed before the bit was set marks its VMO when it goes** (an unmap, a replace, a seal, or a `process_protect` away from writable, in a space of a job under the bit now); setting the bit revokes no mapping. **A child shows its ancestors' bytes**: an X mapping (or raise to X, or X clone) of a VMO is ACCESS_DENIED if the VMO or any ancestor is marked or has a writable mapping now (also one made before the bit), a SNAPSHOT or PRIVATE child of a VMO that is marked or writably mapped is marked,  and it marks every ancestor as seen executing (`exec_view`, sticky), after which `vmo_write` and a W mapping of that ancestor by a job under the bit are ACCESS_DENIED; the walk is at most `mapwalk::WALK_BUDGET` (128) links in one section, and a VMO whose chain is longer is ACCESS_DENIED for X under the bit. A **sealed** VMO (`vmo_seal`) is never mapped writable: ACCESS_DENIED. A received handle with EXECUTE and no WRITE maps X as always, except that a SNAPSHOT or PRIVATE child made (by anyone) of a VMO that a mapping writes at that moment is marked, so it is not mapped X by a job under the bit, and an X mapping outside the policy marks only the first `WALK_BUDGET` ancestors (`exec_view`; a deeper chain's far ancestors stay writable to a job that has the bit set later).
Errors, in order: BAD_HANDLE (process, then vmo); WRONG_TYPE; ACCESS_DENIED; BAD_STATE (the
process has ended); NOT_SUPPORTED (a reserved flag bit, HD5: `SHADOW_STACK` 256 and bit 9 (512) are named for mechanisms this kernel does not have; nothing is mapped); INVALID_ARGS (`vaddr`, `vmo_offset` or `length` not page aligned or
`length` 0; unknown flag bits; W with X; the range outside the user half (page zero is never mapped; address 0 is refused unless the flag ANYWHERE is set) or outside the
VMO; overlap with an existing mapping, unless REPLACE; REPLACE with ANYWHERE; a fixed range that touches the **stack arena**, `abi::user::STACK_ARENA_BASE` (`0x30_0000_0000`) to
`STACK_ARENA_END` (`0x38_0000_0000`), whose regions are the kernel's: the stacks `thread_spawn` provisions and a static-PIE's main stack, OD157 (1),
`the_stack_arena_is_the_kernels`); QUOTA (the job's kernel bytes for the page tables, 4096 for each, built and charged exactly now, and for the region's record; or its region limit); NO_MEMORY (the machine's commit limit, or no frame for a table). Mapping into a running process takes effect at once.

**A handle changed while the call runs** (OMM3): `process_map`, `process_unmap`, `process_protect`, `process_map_info` and `process_clone_region` resolve their process handles once to choose the address spaces they hold and again inside that hold, with no lock between; a program that replaces or closes such a handle in another thread meanwhile may see the call answer as for a process that has ended (BAD_STATE), with nothing changed.

**ANYWHERE (MM7):** the flag `ANYWHERE` (8; `vaddr` must be 0, else INVALID_ARGS) asks the kernel to choose (every argument error is found first, so a call refused for its arguments draws nothing from the entropy pool; one that fails later, for V1 or for want of memory, has drawn up to nine values): a page-aligned place in the mapping arena (`0x9_0000_0000`, above the runtime heap's window (`abi::user::HEAP_WINDOW_BASE` to `MAP_ARENA_BASE`), up to the stack arena), picked at random (the kernel entropy pool: HD1): eight random positions are tried, then the first fit from a random start, wrapping once; the address comes back in `a1`. NO_MEMORY when nothing fits. **The gap from the main stack (T208, OD266 D2; Linux's `stack_guard_gap`, 1 MiB):** an ANYWHERE mapping keeps `abi::user::ANYWHERE_STACK_GAP_PAGES` = **256 pages** (1 MiB) from the main stack on both sides: from the stack a fixed-address program has, the `STACK_RESERVE_PAGES` pages below `abi::user::STACK_TOP` (where the loader and `rt::spawn` put it, and which lies inside the mapping arena), from the base of the stack arena (the loader's position-independent main stack is above it), and from **the main stack of a started process wherever its spawner put it**: `process_start` notes the region that ends at the first thread's stack pointer (`rt::spawn` places a position-independent program's in the mapping arena), and the gap is kept from it on both sides. Other mappings may be adjacent; a mapping placed by an address is not held to the gap, and the arena that ANYWHERE chooses from is the two sides of that stack, so the largest ANYWHERE mapping is the room below the stack, a little under 92 GiB (the room above it, to the base of the stack arena, is 64 GiB). A mapping that touches another of the same VMO at the next offset with the same permissions becomes part of it. The mapping remembers what it may later be raised to (`process_protect`): read, write if the VMO handle had WRITE, execute if it had EXECUTE. Nothing the kernel places (an ANYWHERE mapping, a static-PIE image, the system library, a main or `thread_spawn` stack) lands above the stack arena, from `abi::user::STACK_ARENA_END` (`0x38_0000_0000`) to the top of the user half: a program that needs a fixed address it knows to be free uses that range (T272).
**GROWSDOWN (KLIM4, OD407 (4); amends OD192 point 3):** the flag `GROWSDOWN` (32) marks the mapping as one a fault on an uncommitted page grows: the VMO must be RESERVE (INVALID_ARGS otherwise, and never with REPLACE). A touch of a page of the mapping that nobody committed commits the 16 pages (aligned down to 16 pages of the VMO, clipped to the mapping) that hold it, in the fault's own section and charged to the VMO's job as `vmo_commit` charges; the touch then proceeds. A refusal (the job's limit: QUOTA; the machine's commit: NO_MEMORY) is final at once, with no reclaim and no wait, and ends the process with the stack-overflow fault kind (7). A mapping without the flag still ends its process on such a touch (kind 1). The flag is the mapping's and is kept by a split, and two mappings merge only if they agree on it. The kernel's loader maps every main stack so; `rt::spawn` does the same for the stacks it makes.

**REPLACE (T306, KERNEL-V1-SPEC 3.5 as amended 2026-11-30, OD213; NT's `MEM_REPLACE_PLACEHOLDER`):** the flag `REPLACE` (16; never with ANYWHERE,
INVALID_ARGS) lets a fixed mapping land on a range that is mapped: the mappings in `[vaddr, vaddr + length)` are split at its edges and removed,
and the new one takes their place, **all or nothing**: every refusal (the arguments, the rights, V1, the job's region limit and kernel bytes, the
machine's commit, the page tables the new mapping needs) is found while the old mappings are still there, and leaves them, and their contents,
as they were. A sibling thread sees the old mapping or the new one, never a hole: the old translations are cleared a batch of 64 at a time with
the TLB of every hart that ran the space flushed after each (its `ran_on`, TLB2), in **one pass that is never started again**: **the REPLACE reserves its whole range, holes
included, from its begin to its swap or abort** (NR6, OD419; `AddressSpace::reserved_by`, one binary search of the space's own list of live REPLACEs, and nothing at all when none is
live). **A `process_map` or a `process_clone_region` that meets the range, a fault on a page of a mapping the REPLACE holds, and a kernel copy that faults there, wait for the REPLACE's
end, lending it their priority, and are made again by the kernel**, the order Linux's `mmap_lock` gives; a map into a hole is then judged against what the REPLACE left (an overlap with
its new region, INVALID_ARGS; or, after an abort, made), and a fault or a copy finds the new mapping. Nothing is mapped into the range while the pass runs, so the pass never starts
again and the end clears nothing. A thread of the range that does not fault (a page still mapped, not yet cleared) reads on as before. A fault in the range waits whatever it would have met: an access the old mapping denies, or a hole, is judged against what the REPLACE left, not before it (a fault is not answered from a state the REPLACE is about to end). If the REPLACE meets a fence at its end (a walk over the VMO's mappings), it gives up and is made again whole, so the one pass is per attempt of the call, and the threads that waited for it are woken and wait again for the attempt that follows. The swap itself is one locked section, after which the old mappings' VMO references are given back (a VMO whose last
reference that was frees its frames then, after the shootdown). The page tables of a large replacement are built in slices first, as for any
mapping. Over a range with nothing mapped it is an ordinary fixed mapping. The swap is made only of the mappings this call marked when it began:
**A range another call holds (NR5, OD419):** if part of the range is being unmapped by an unmap, or replaced by another REPLACE, when this call begins, the call
**waits for that call to end, lending it its priority, and is made again by the kernel**; it never answers RETRY for it. The call under way is bounded (KW1), and its
thread's kill ends its hold (see `process_unmap`). A killed unmapper's regions that it had not cleared are **orphans**: this call **adopts** them (they count among
the old mappings, against `REPLACE_MAX_OLD`, and an abort puts them back as orphans). **INTERRUPTED** (a `thread_interrupt` of the waiting thread ends the wait): nothing
of the call happened. **A range another REPLACE reserves** (NR6): this call waits for that REPLACE as for any call
that holds part of its range, whether or not a mapping of it is there. **TOO_BIG**: the range holds more than 64 mappings (`REPLACE_MAX_OLD`: the swap removes them in
one locked section, X4); nothing changes, and the range may be replaced in parts (the C library's `MAP_FIXED` halves it). The errors come in
`process_map`'s order, with TOO_BIG after INVALID_ARGS and before QUOTA and NO_MEMORY, except for a mapping of more than
128 MiB: its page tables are built in slices before the replacement begins, so their QUOTA or NO_MEMORY comes first (and such a range that is
TOO_BIG builds and gives back its tables before the refusal). The old
mappings' VMO pages stay with their VMOs (a VMO still mapped elsewhere, or with a handle open, keeps them): giving them back is `vmo_decommit`'s,
which is what the C library's `MAP_FIXED` and `munmap` do. Tests: `kcore/tests/region_ops_model.rs`, `ksys/tests/shootdown_model.rs`,
`ksys/tests/proc_calls.rs`, `map_fixed_replace_is_atomic`.
Tests: `process_map_*` in `init`, `prot_none_is_a_guard_page`.

**Mapping a LARGE VMO (T318, OD235 (6)):** the 2 MiB slots of the mapping that lie whole inside it, when the mapping's address and its offset in the VMO agree
modulo 2 MiB (`vaddr` and `vmo_offset` have the same remainder), are mapped by **one level-1 leaf each** (a block of the VMO is 512 contiguous frames aligned
to 2 MiB, so a slot's frames are one block); every other slot, and every slot of a mapping whose address and offset do not agree, is mapped by 4 KiB leaves
over the same frames, and behaves as any mapping. The page tables are charged accordingly (`kcore::aspace::LargeGeo`): a leaf's slot needs the tables down to level 1
and no level-0 table, so a 16 MiB mapping at a 2 MiB boundary is charged the level-1 table, not eight level-0 tables more (`a_large_vmo_maps_with_no_level_zero_tables`).
ANYWHERE places a mapping of a LARGE VMO at an address that agrees with its offset (the arena search looks for the gap a block longer and takes the first agreeing
address in it), so that its whole blocks are leaves; any other VMO is placed as before. A touch of any page of a leaf's slot maps the whole leaf (one
fault, and one entry in a shootdown: a single `sfence.vma` of any of its addresses drops a superpage, TLB2), and the frames' counts are one reference for the VMO
and one for the leaf, each frame (M1, M3). A **protect, an unmap or a REPLACE of a mapping of a LARGE VMO cuts only between blocks**: a range that starts or ends
inside a 2 MiB block of the VMO (the cut's offset in the VMO is not a multiple of 2 MiB, wherever the mapping is) is INVALID_ARGS and nothing changes, so that a
leaf is never taken away or changed in part; a protect of whole blocks changes the leaf's permissions in place, an unmap takes the leaf, and the mapping merges
with a neighbour only where the boundary is a block's. `process_clone_region` SHARE of such a region clones it (its slots are leaves in the target too), and a
SNAPSHOT of it is NOT_SUPPORTED (the VMO has no children), which is what the C library's `fork` reports for a private mapping of one (ENOMEM) and the rule it
follows for a shared one (cloned SHARE). Tests: `kcore/tests/large_vmo.rs`, `kcore/tests/unmapbatch.rs`, `ksys/tests/proc_calls.rs`,
`a_large_vmo_maps_with_no_level_zero_tables`, `a_large_vmo_refuses_children_and_partial_protect`.

### process_unmap(process, vaddr, length) -> status

With `length` 0 (the original call): remove the mapping that starts at `vaddr`, whole. (A mapping is the region: two `process_map` calls of the same VMO at adjacent addresses, contiguous offsets and the same permissions are one mapping, so removing it by its start removes both; the range form below addresses pages and does not care.) With a `length` (MM7): remove every page of `[vaddr, vaddr + length)`; holes are fine, and a mapping that reaches past either edge is split there and the rest stays. Every hart drops its translations before a freed frame can be reused (TLB2). Rights: MAP_INTO. Errors: BAD_HANDLE; WRONG_TYPE;
ACCESS_DENIED; BAD_STATE; INVALID_ARGS (`length` 0: no mapping starts there, or the one that does touches the stack arena; otherwise `vaddr` or `length` not page aligned, the range is not inside the user half, or it touches the stack arena: its regions are the kernel's, OD157 (1), and nothing in it is unmapped; or the range cuts a mapping of a LARGE VMO inside one of its 2 MiB blocks, T318); INTERRUPTED (the call waited for
another call that holds part of the range, a `process_map` with REPLACE under way, T306, and a `thread_interrupt` ended the wait: nothing changed); QUOTA (the call needs to split a mapping and the address space is at its job's region limit); NO_MEMORY (the same split at the `MAX_REGIONS` backstop: a range that lands on mapping boundaries needs no split and never fails for this; or no room for the call's record in the space, below).

**A range a REPLACE holds (NR5, OD419):** a call over part of a range that a `process_map` with REPLACE holds, checked before any split, **waits for the REPLACE to end,
lending it its priority** (it sleeps on that call's list in the target's address space and the kernel makes it again, so the caller never sees a refusal); it is judged
against what the REPLACE left (Linux's order). The wait is bounded by the REPLACE (KW1). **An unmap is an operation of the space** (`AddressSpace::op_begin`) for the length of
its call: the thread that runs it, the range it marks and the list of the threads it holds off are in a record of the target space under its `AS` lock. **The record is not charged** (it is one call of one
thread, whose record is: `THREAD_RECORD_BYTES`), and the table keeps its room once made, which a space makes with its first mapping, so **an unmap never fails for want of
a record**: a process at its job's limit can unmap to give memory back, and the error list of the call is as it was. (If a second concurrent operation finds no memory for its
record it waits for one already there and tries again; only a space that never had a mapping can answer NO_MEMORY, and it has nothing to unmap.) Its end, at the last of its steps, or on the way out when its
caller was killed (the steps stop; the regions it had not cleared keep a mark that names no live call: **orphans**, which a later unmap clears as it clears any dying region and a
REPLACE adopts: while it holds them, a fault on them waits for the REPLACE's end, as for any mapping it takes, and an abort makes them orphans again), wakes exactly the threads it held off, 16 at a time with no lock held. The target's teardown ends every operation of the space and wakes what each holds off.
Unmaps do not wait for each other: a second unmap over a dying range takes the mark over and clears it too.

### process_protect(process, vaddr, length, flags) -> status

Change the permissions of `[vaddr, vaddr + length)` to `flags` (R = 1, W = 2, X = 4; write or execute implies read; MM7). No permission bits
(T306) take every access away: the range's translations go (with the shootdown of any downgrade) and its pages stay with the VMO, so a later protect
that gives access back finds the contents as they were. The **whole range must be mapped** (mappings that touch count as one), and `flags` must be within what each mapping may be raised to (read; write if the VMO handle that mapped it had WRITE; execute if it had EXECUTE), and never W with X. **Under `MAKE_EXEC` (DL3), raising a mapping to X is ACCESS_DENIED if its VMO was written under the policy (T384: the VMO's mark, see `process_map`), and raising to W marks it (ACCESS_DENIED while any mapping of the VMO is executable); raising a mapping to X is also ACCESS_DENIED if it was ever writable** (the region remembers a `was_writable` bit, which a split keeps and a merge ORs, in the byte that holds LARGE and GROWS) **or its ceiling has W** (so a mapping made before the bit was set cannot be made code), and raising a non-writable mapping to W is ACCESS_DENIED while another mapping of its VMO is executable. Mappings are split at the edges, the page-table entries change in place (no frame moves), and neighbours that now agree merge. A permission taken away is dropped by every hart before the call returns; pages that became executable are synchronised for instruction fetch on every hart (PL7). Rights: MAP_INTO. Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (MAP_INTO; or `flags` beyond the ceiling of part of the range, checked after the range is known to be mapped); INVALID_ARGS (unknown flag bits or W with X; `vaddr` or `length` not page aligned, `length` 0, or the range not inside the user half; part of the range not mapped); BAD_STATE (the process has ended);
part of the range is being replaced by a `process_map` with REPLACE (T306): the call, checked after the range and the flags, before any split, **waits for the
REPLACE to end, lending it its priority, and is made again by the kernel** (NR5, OD419; INTERRUPTED if a `thread_interrupt` ends the wait: nothing changed); INVALID_ARGS also for a range that cuts a mapping of a LARGE VMO inside a 2 MiB block (T318); QUOTA (the split would pass the job's region limit); NO_MEMORY (the `MAX_REGIONS` backstop, or no memory). Nothing changes on an error. Tests:
`process_protect_*` in `init`, `kcore/tests/region_ops_model.rs`, `ksys/tests/proc_calls.rs`.

### process_map_info(process, vaddr, buffer, size) -> status, next, actual

Describe the mapping that contains `vaddr`, or the first one above it (MM7; NT's `VirtualQueryEx`, Fuchsia's `ZX_INFO_PROCESS_MAPS` for one mapping): a record of `size`
bytes at `buffer` in the caller's memory, `abi::info::MapInfo`, eight little-endian `u64` words (64 bytes). **The call is a query at an address with a "next" result**,
not a cursor: `a1` is the base of the mapping after this one, or 0, so a walk is `at = next` until it is 0. With no mapping at or above `vaddr` the record is all zeros
and `a1` is 0. `a2` is the bytes written.

| Word | Field | Meaning |
|---|---|---|
| 0 | `base` | the mapping's first address |
| 1 | `length` | its length in bytes |
| 2 | `perms` | now: bit 0 read, bit 1 write, bit 2 execute (0 for a guard, T306) |
| 3 | `max_perms` | what it may be raised to (`process_protect`'s ceiling) |
| 4 | `vmo_koid` | the **koid** of the VMO object whose handle was mapped (HANDLE_BASIC's `koid`: never reused, CNT1; the store's id, which a holder of INSPECT on a process has no handle for, is never shown); 0 for a mapping the kernel made from a VMO that has no object: the kernel loader's image and stack, a thread's stack, the copy-on-write child a `process_clone_region` SNAPSHOT makes (a SHARE keeps the source's object) |
| 5 | `vmo_offset` | the byte offset into the VMO at which the mapping starts |
| 6 | `flags` | `abi::map_info_flags`: bit 0 **LARGE** (a mapping of a LARGE VMO), bit 1 **GUARD** (mapped, or protected, with no permission at all); the rest are reserved and read 0 |
| 7 | `committed_pages` | the pages of the mapping that have a frame in the VMO itself now: the VMO topic's `committed_pages` (a count of the VMO's own pages: a copy-on-write child's pages it sees through an ancestor are the ancestor's, and so after a SNAPSHOT or a `fork` the source's pages are the shared node's too: the source counts only what it has written since) restricted to the window the mapping shows. What Fuchsia reports as committed bytes and Linux's `smaps` as resident; it feeds `procd`'s memory figures |

**The record is versioned** as `object_get_info`'s records are (the output direction of "Versioned records", AC3; OD272): the kernel builds the record whole and writes the first
`min(size, 64)` bytes, so a program built against a shorter record reads the words it knows; the bytes of the buffer past what is written are the caller's, untouched; a record
only grows at its end (a minor bump). `size` below 8 (one word) or above **4096**: INVALID_ARGS, before the pointer is looked at. There is no input record, so no byte of a
tail can be unknown: an input's NOT_SUPPORTED for a non-zero byte past the known size does not arise here.

**Work class, and what a count costs (KW1, OD272).** The count of committed pages is *sliced*: the first section finds the mapping (the handle, the record's words, under the
space locks, as before); then the VMO's page index is counted **64 leaves at a time** (`ksys::MAP_INFO_SLICE_LEAVES`; a leaf is 64 pages and exists only where a page of
the VMO has ever had a frame or a hole, so a sparse mapping costs its leaves, not its length: a mapping of 2^19 pages with two committed pages is one slice), each slice under
the VMO family's lock alone, with a switch point (`irq::window`) and no lock held between two slices; a last section writes the record. A mapping unmapped or a VMO decommitted
between two slices is counted as the slices found it: the figure is a statistic, not one instant's (a VMO that is freed meanwhile ends the count with what it had: its id is never
valid again). **A call whose `size` stops before the last word (56 or less) counts nothing and costs what it cost before**: the C library's walk of its regions for `fork` asks for
six words. Rights: INSPECT on `process`. Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED; INVALID_ARGS (`size`); BAD_STATE; INVALID_ARGS (a bad buffer: found when the record
is written, after the count, and nothing is changed). Tests: `map_info_*`, `the_record_takes_any_size_from_a_word_to_4096_and_writes_the_prefix_it_has`,
`the_count_of_committed_pages_runs_in_slices_of_bounded_leaves_and_skips_holes` (`ksys/tests/proc_calls.rs`), `a_sliced_count_adds_up_to_the_whole_count_in_slices_of_bounded_work`
(`kcore/tests/pagemap_sparse.rs`), `process_map_info_reports_koid_flags_committed` (suite), `abi-conformance`'s `mappings`.

### process_sync_icache(process, vaddr, length) -> status

Make the instruction fetches of every hart that has run `process`'s address space agree with memory for `[vaddr, vaddr + length)`: `fence.i` on the calling hart and, by the
firmware's remote fence, on every other online hart in the space's `ran_on` set (the harts that have run it: SCHED-SMP-SPEC 3.10, TLB2), once, whatever the length. **The harts are those of this process's space**: a VMO that is executable in two spaces (a SHARE clone, a forked shared mapping) needs the call for each process that runs the code, as a program that shares code between processes keeps instruction fetches coherent per address space on Linux too. Linux's
`riscv_flush_icache` and `__builtin___clear_cache`, ARM's `cacheflush`: **the contract is the user's to keep (KERNEL-V1-SPEC, the amendment of 2026-12-03, item 6; INVARIANTS M2):
code written through one mapping and run through another becomes visible to execution only after this call.** The kernel keeps its own half as before: the pages that become
executable through `process_protect`, a fault or a map are synchronised on every hart before the thread runs (PL7); that is not changed. A program that writes code through a
writable mapping of a VMO and runs it through an executable mapping of the same VMO at another address (a JIT) calls this between the stores and the first run; one that flips
a page from writable to executable with `process_protect` needs no call. The range must lie in the user half; it need not be mapped, nor aligned (the fence is the hart's, not
the page's, so the range does not limit the work: constant). Rights: MAP_INTO on `process` (the right that lets the caller put code in its memory: AC2). Errors, in order:
BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED; BAD_STATE (the process has ended); INVALID_ARGS (`length` 0, or the range not inside the user half). Nothing changes on an error. Tests:
`process_sync_icache_fences_the_harts_that_ran_the_space_and_checks_its_arguments` (`ksys/tests/proc_calls.rs`: the machine is asked for exactly the space's `ran_on`),
`code_written_through_one_mapping_runs_through_another_after_the_icache_call` and `process_sync_icache_errors` (suite; the first runs the new code on this thread and on a thread
at another hart), `abi-conformance`'s `mappings`. **The negative control, a run that leaves the call out, cannot fail on QEMU** (its translator drops a translation when a
store hits a page it translated code from, so the new code always runs) and is allowed to fail on hardware: it is not made, and what the call does is shown where it can be, by the
host test above.

### process_start(process, args, size) -> status

`args` is a versioned `(ptr, size)` record ("Versioned records", AC3): five little-endian `u64`, 40 bytes in all, `abi::start_record::BYTES`, its first and only version: `entry`, `sp`, `bootstrap`, `arg`, `features`. Start the process's first thread at `entry` with stack pointer `sp`, `a0 = arg` and `a2` the base of the system library, which the kernel maps into the process before it starts (AB7; every thread of the process starts with that base in `a2`). The
channel endpoint `bootstrap` leaves the caller's table and becomes the new process's handle 1
(the bootstrap channel). Rights: START on `process`; TRANSFER on `bootstrap`. The process must
not have been started or ended, `entry` must lie in a mapping that is executable, `sp` must be
16-byte aligned and in the user half (what is mapped below it is the caller's business).
**`features` (HD5, the last word of the record) and NO_BOOTSTRAP (bit 3, value 8; OD238, KERNEL-V1-SPEC's amendment "starting a process whose handles were cloned"):**
with the bit set, `bootstrap` must be 0, no bootstrap channel is made, no handle is inserted into the new process's table and nothing leaves the caller's; the
process starts with the handles its table holds (the clone's, after `process_clone_handles`: the same values as in the parent, and no handle 1 unless the parent
had one) or none (an empty table is accepted too). Without the bit, the call is as above, and a process whose table has ever held a handle is BAD_STATE
(handle 1 must be the bootstrap channel). The rights are START on `process` only (there is no channel to carry). Bit 0 landing pads, bit 1 a shadow stack,
bit 2 pointer masking are named for mechanisms this kernel does not have (NOT_SUPPORTED); any other bit is INVALID_ARGS. The system library is still mapped fresh for the new process, at a base of its own (passed in `a2` of the first thread, AB7); a clone of the parent's memory that holds the parent's base must rebind from `a2`, since the kernel accepts system calls only from the process's own library. Errors, in order: BAD_HANDLE (the process); WRONG_TYPE (not a process); ACCESS_DENIED (no START); then the record: INVALID_ARGS (`size` below 40 or above 4096, or a bad pointer), NOT_SUPPORTED (a non-zero byte past the 40: a longer record with a zero tail is read); then the bootstrap handle the record names, unless NO_BOOTSTRAP: BAD_HANDLE, WRONG_TYPE (not a
channel), ACCESS_DENIED (no TRANSFER); INVALID_ARGS (an unknown `features` bit); NOT_SUPPORTED (a named `features` bit); INVALID_ARGS (with NO_BOOTSTRAP, a `bootstrap` that is not 0); BAD_STATE (already started, or ended, or, without NO_BOOTSTRAP, its handle table has held a handle: `process_clone_handles` put the bootstrap's slot in use, T315); INVALID_ARGS (`entry` or `sp`); ACCESS_DENIED (a creation policy of the process's job, or one above it, that denies threads: the first thread is one; the process stays Created and the caller keeps its bootstrap handle); QUOTA (the process's job or an ancestor
is at its thread, page, kernel-byte, object or region limit: a process covered by an exception channel pays its first thread's exception room here, see the exception calls); NO_MEMORY (the system already has `MAX_USER_THREADS` threads, or no memory for that room; the refusal comes before anything changes). **NO_MEMORY may come before the INVALID_ARGS of `entry` and `sp`**: the thread backstop and the first thread's record and room are reserved before those are read, so that a refusal changes nothing (as `thread_spawn`, OD184); under exhaustion a call that also has such an argument error may report NO_MEMORY instead.
On any error nothing changes (the handle stays with the caller). Tests: `process_start_*`, `the_start_record_is_a_versioned_ptr_size_record` (`ksys/tests/start_calls.rs`), `versioned_records_accept_short_and_refuse_unknown_tails` (suite),
`a_refused_process_start_changes_nothing_and_can_be_retried`, `reserved_abi_space_is_refused`; NO_BOOTSTRAP: `no_bootstrap_*` and `a_refused_no_bootstrap_start_changes_nothing` in `ksys/tests/start_calls.rs`, the `process_start_no_bootstrap` scenario of `ksys/tests/allocfail.rs`, and in QEMU `a_cloned_process_is_started_with_no_bootstrap_and_holds_its_parents_handle_values`.

### process_kill(process, code) -> status

End the process with exit code `code` (as if it had called `process_exit(code)`): its threads
stop, its handle table is closed, its address space is torn down, TERMINATED is raised.
Rights: KILL (nothing else opens it). Errors: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED; BAD_STATE (already ended).
A thread blocked in a wait is woken to die. The call returns before the process is gone (OLF3): the threads of a started process tear it down as the last of them ends, and a process that never started is torn down by a kernel thread of the teardown's own, so TERMINATED may rise after the return in both cases (wait for it); `job_kill` and a job's kill-on-close are the same. So closing the last handle of a process that never started (kill-on-close) frees what it was charged later: see `process_create`. A kill is never refused for want of memory and allocates nothing (T257): the threads of a started process are woken in batches from an array, and the teardown of one that never started has its sweep's room from `process_create` (`ksys/tests/allocfail.rs` `kill_unstarted`). Tests: `process_kill_*`.

### process_suspend(process) / process_resume(process) -> status

Stop every thread of the process, or let them go on (SIG2, OD123). Rights: SUSPEND (it was KILL before AC2: ending and stopping are separate rights). Errors: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED; BAD_STATE (the process ended, or was killed and is ending).
Both are idempotent (stopping a stopped process, or resuming one that runs, is OK), and a process may stop itself: its
calling thread parks as the call returns. A stopped thread **parks at its next return to user mode**, the point where a
kill takes effect: a thread running on another hart is kicked and parks at once, a thread blocked in a call stays blocked and
parks when the call returns (its timeout still runs, its signals still arrive), and a thread created in a stopped process
runs no user code until the process is resumed. A kill ends a stopped process as usual. The process's other state (handles,
memory, channels) is untouched and servers keep answering it. While stopped, the process object has the signal `STOPPED` (bit 6; waitable, cleared by `process_resume`; a process that ended has TERMINATED only), so a parent can wait for a stop. **`RESUMED`** (bit 7, NR13: the bit a thread's SUSPENDED has, signal bits being per kind) is up from the `process_resume` of a *stopped* process until the next `process_suspend`: a process that was never stopped does not show it, and resuming one that is not stopped changes nothing (the call succeeds). It is a level, asserted when it rises (STOPPED only goes down at a resume, which wakes nobody): a parent that waits for a child's going on binds `STOPPED | RESUMED` with `EDGE` and is told of each stop and each going on once, and polls nothing (the C library's `waitpid(WCONTINUED)`). Never set with TERMINATED or STOPPED. The PROCESS topic of `object_get_info` says SUSPENDED, and its exit code is 0 until it has ended. Tests: `process_suspend_*`.

## Jobs and limits (S4.5, OD56-OD58)

A **job** is an account that processes, threads and memory are charged to; jobs form a tree with
the kernel's **root job** (no limits) on top. A job has limits on seven resources: live
**processes**, live **threads**, **pages** of memory (committed VMO pages),
**jobs** (how many may exist below it, at any depth), **objects** (kernel objects alive that its
processes created), **ipc bytes** (data queued in the channels and sockets its processes
created), **kernel bytes** (the kernel memory its records, kernel stacks and page tables hold, below) and **large pages** (the pages of LARGE VMOs it
holds, T318)
(`u64::MAX` means no limit; a kernel-bytes limit of 0 is the derived default, an eighth of the page limit in bytes; a large-pages limit of 0 allows none). The limits travel as
the words of a versioned limits record (`abi::job_limits`, "Versioned records") in user memory, in this order: processes, threads, pages, jobs, objects, ipc bytes,
kernel bytes, large pages (the first eight words, 64 bytes, the first version), then `set`, the region limit, the I/O-mapped-pages limit and the interrupt-vector limit (96 bytes in all; below). A charge is applied to the job and **every ancestor**, so a job can never use more than
any ancestor allows, whatever its own limits say. Every process belongs to the job it was created
in; the kernel's first process (`init`) is in the root job.

The job rights are DUPLICATE, TRANSFER, MANAGE (create jobs, processes and VMOs in it), the per-kind KILL and SET_LIMITS (set limits),
KILL (`job_kill`), INSPECT (the JOB topic of `object_get_info`) and WAIT (T308). A job object has one signal, **NO_PROCESSES** (bit 8), as NT's job object reports an
active process count of zero: it is up exactly while the job and every job below it have no process (its JOB topic's `processes_used` is 0), and it
rises only after the teardown of the last one has credited what that process was charged, so one reading of the job after it is exact; a stopped
process is a process. It falls when a process is made in the job or below it (`process_create`). A new job has it at once. **No program can name a job it was not given**: there
is no call that returns the caller's own job and none that returns the root job: the kernel sends the root job in the startup message of the
process it starts (`init`, AC1), and a program holds only the jobs it was given. A limit reached is QUOTA (a refusal because of the machine, not the job, is NO_MEMORY: OD188).

What is charged: a process from `process_create` to its teardown; a thread from the moment it is
created (`process_start` or `thread_spawn`) until it ends, with its kernel stack as kernel bytes that take the machine's commit (T254); a
VMO's pages when it is made (a RESERVE VMO's as `vmo_commit` commits them, T297) until it is freed; **page tables** exactly
(T297, OD192), as kernel bytes (4096 a table) that also take the machine's commit (T254): one table for a process's root and one for
every table below it that the process's regions need, each charged to the process's job when the region that needs it is mapped
(the tables are built then, so that a touch never needs a frame for one) and credited when the last
region that needs it is unmapped, or the process ends. A table two regions share is charged once, and a
mapping that was split keeps the tables of what stays (the kernel's own objects are bounded by the global caps,
not charged). **Objects** are charged to the job they are created for: the creating process's job, except that a
process object and a VMO made with a job handle (`process_create(job)`, `vmo_create(bytes, job)`)
are charged to that job (a channel or socket pair counts two) and credited when they are destroyed. **Queued data** is charged to the job
that created the *endpoint holding the queue* (so the creator of a conversation pays for both
buffers, whoever writes into them), credited when read or when the endpoint is destroyed; a
socket write takes only as many bytes as the job has room for. A port's bindings are charged like queued data (32 bytes each) to the
port's job. Every
handle to a job names the job's one object (`job_create` makes it; the root job's is made at boot), so the koids of two handles to one job are
equal. The object lives while a handle names it, a process is in the job, or a job below it has its object (a kernel reference). The job's
account (its record) lives while its object, a process, a VMO or another object charged to it, or a child job's account holds it.

### job_create(parent, limits, size) -> status, handle

**QUOTA or NO_MEMORY from this call can be transient** (SFU7, OD306): the refusal is answered at once, asks the collector for a pass in the section that refused it, and a retry after a collection may succeed ("Object lifetime").

A child of `parent` (MANAGE) with the limits record of `size` bytes at `limits`, a versioned `(ptr, size)` record ("Versioned records", AC3). **The record** is little-endian `u64` words, `abi::job_limits`: the first
version is words 0 to 7 (`MIN_BYTES`, 64): processes, threads, pages, jobs, objects, queued IPC bytes, kernel bytes (OD213 (8)) and large pages (the pages of LARGE VMOs the job and below it
may hold: 0 none), each `u64::MAX` for no limit of its own. The kernel-bytes word 0 is the derived default: an eighth of the page limit in bytes (512 bytes a page), and no limit when the page
limit is none; any other value is the job's own kernel-bytes limit, whatever its page limit. Words 8 to 11 and **word 12 (`BYTES`, 104 in all)** fold in the two calls that set one more limit each (`job_set_region_limit`
and `job_set_io_limits`, deleted: their numbers are free): **word 8 is `set`**, a mask of which of the next three words the record sets (`REGIONS` 1, `IO_PAGES` 2, `IO_VECTORS` 4; any other bit
is INVALID_ARGS), **word 9 the region limit** (PL8: the most regions one address space of a process of the job may hold), **word 10 the limit on I/O-mapped pages** and **word 11 the limit on interrupt vectors**
(IOMMU-SPEC 5.3); **word 12 is the creation policy** (`abi::job_limits::DENY_WORD`, below). A field whose bit is clear is no limit of the job's own, whatever its word says, and so is every field a shorter record does not reach (the words read as zero, and zero
in `set` sets nothing: the rule of "Versioned records", chosen over a sentinel because 0 is a limit a job may be given, no I/O at all, and the encoding must keep zero as "as before"). The smallest value
set on the job and its ancestors applies to all three, and the hard backstop `MAX_REGIONS` caps the region limit; usage of the I/O limits is counted on every ancestor (J1). The sizes and the tail are
"Versioned records": INVALID_ARGS below 64 or above 4096 or for a bad pointer, NOT_SUPPORTED for a non-zero byte past the 104. **The new job is charged to `parent`** (the job the call names: its object count and body, and its job count; the caller's own job pays nothing, AC4, P5); there is no `job` argument beside it, and 0 is no parent (BAD_HANDLE). Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (`parent` without MANAGE, or a creation policy of `parent` or above it that denies jobs); INVALID_ARGS (`size`,
the pointer, `set` or an unknown bit of the policy word); NOT_SUPPORTED (a non-zero tail); QUOTA (the parent or an ancestor is at its limit on jobs or objects); NO_MEMORY (object cap, the job slots are exhausted (at most the objects backstop), the new job would be the 17th level (the root is level 1), or no memory for the record). A refusal for a job count or a slot that dead jobs still hold (a parent kept alive only by a dead child, freed by the collector's unlink; a slot waiting for it) is tried once more after the caller's own bounded unlink of at most 16 slots, so it is not seen unless the limit really binds. The caller's unlink runs beside the collector's, each holding different slots, so the refusal is seen only if no dead slot is on the unlink stack at the moment of the look: a slot is off it for the one slot's unlink by whoever holds it, so a creator that finds the collector mid-unlink of the last slot still sees the refusal. The table's capacity is soft: up to 32 free slots sit in each hart's cache, so a creation on another hart can answer NO_MEMORY at the capacity while slots are free. The handle carries
every job right.

**Creation policies** (AC4, P5, OD259). The limits record's word 12 is a mask of the kinds of object the job **may not make**, `abi::deny` (PROCESS 1, JOB 2, THREAD 4, VMO 8, CHANNEL 16, SOCKET 32, EVENT 64, PORT 128, PAGER 256, INTERRUPT 512, DEVICE_DOMAIN 1024, PRESSURE 2048, TIMER 4096; any other bit is INVALID_ARGS). The mask binds the job and every job below it: a creating call that names a job (or the caller's own, 0) makes an object of a denied kind only if no job from the named one up to the root denies it, else it is ACCESS_DENIED, after the handle checks and the call's own argument checks, at the point of charge and before any charge or effect (so nothing is charged and nothing made). A job's mask is its own and the denial is the union along the path to the root; a descendant may deny more and never fewer. `job_set_limits` may **add** bits and never clear one (a record that would clear a bit, including a shorter record that reads as 0, is ACCESS_DENIED, the one status for a refusal of authority; the mask is as it was). A kind with no bit is not deniable: `resource_swap` (a derived grant, no resource of its own) and the calls that make no object. **The kind is carried by the charge** (T329): the policy check gives the payer (`kcore::job::Payer`, the job and the kinds) that every charge of a new object, thread or process takes; an object is charged only to a payer admitted for its kind, and the object and thread charges ask the policy again before they take anything (the process and job counts are charged in the admission's own section), so a creating call cannot charge a job without naming its kind. Every creating call charges (there is none that makes an object and charges nothing). The charges no policy covers are exactly these: `resource_swap`'s object, `process_self`'s view of the caller's own process, the exception room and the thread object the kernel makes for a thread that faults, and the kernel's own objects (charged to the root: the root job's one object, made at boot (JBO1), the other roots `init` is given, the bootstrap channels and process objects of the programs the kernel starts, the image VMOs and channel ends it hands out). The kind a call makes is the kind it is charged as: `thread_spawn` and `process_start` (the first thread) make a THREAD in the target process's job; `process_create` a PROCESS; the exception channels and a pager's channel a CHANNEL (a pager also needs PAGER); `iodomain_grant_vector` an INTERRUPT; `vmo_create_dma_in`, `resource_dtb`, `vmo_create_child`, `vmo_create_physical` and the pager VMOs a VMO. The stack VMO of a `thread_spawn` and the SNAPSHOT of `process_clone_region` make a VMO with no handle and no object of its own, inside a call whose own kind (THREAD, or none) is the one checked: a VMO denial does not stop them. Tests: `kcore/tests/job_policy.rs` (a model of the mask against a plain reference, and of the charge: a payer admitted before a denial is refused at the charge), `every_creating_call_is_refused_by_a_job_that_denies_its_kind` (every creating call of `abi::syscall::TABLE`, refused by its job's parent's denial with nothing charged; a new call fails it until it is classified) `every_unpoliced_charge_is_a_listed_one` and `no_object_thread_or_process_is_charged_around_a_payer` (`ksys/tests/create_calls.rs`), `every_creating_call_names_its_payer_and_a_denied_kind_charges_nothing` and `a_thread_is_denied_by_its_process_s_job_and_charges_nothing` (`ksys/tests/create_calls.rs`), `the_creation_policy_is_the_thirteenth_word_and_only_grows` (`ksys/tests/job_calls.rs`), `a_job_policy_denies_a_kind_to_the_job_and_below` (suite).

Tests: `the_limits_record_is_a_versioned_ptr_size_record` and `the_region_limit_is_a_quota_that_children_inherit` (`ksys/tests/job_calls.rs`), `versioned_records_accept_short_and_refuse_unknown_tails` (suite).

### job_set_limits(job, limits, size) -> status

Needs SET_LIMITS (MANAGE is not enough: a holder of MANAGE can make children, processes and VMOs in
the job but cannot lift its limits). The limits record at `limits` of `size` bytes is the one of `job_create`, and **replaces every limit the job has of its own**: the eight limits, the region limit and the two I/O limits
(a field the record does not set is cleared, so a first-version record clears the three), **except the creation policy, which only grows**: the record's word 12 must contain every bit the job's mask has ("Creation policies" under `job_create`), else the call is ACCESS_DENIED and changes nothing. Usage above
a new limit is not undone; later charges fail
until usage is back under it. Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (the job without SET_LIMITS, or a record that would clear a bit of the policy); INVALID_ARGS (`size`, the pointer, `set` or an unknown policy bit);
NOT_SUPPORTED (a non-zero tail). The rights are checked before the record is touched, and a refused call changes nothing.

### job_set_nonpaged(swap, job) -> status

Mark a job **NONPAGED** (T323, OD253; NT's locked working set and Zircon's pinned VMOs, for a whole job): every page of every VMO charged to the job, or to a job below it, is **never chosen** by reclaim or by swap-out (INVARIANTS PIN3), so the services that must not wait on memory they themselves provide (the swap service, the block driver, the device manager) cannot be paged away from under the code that pages for them. `swap` is a swap resource handle with MANAGE (`resource_swap`: the root resource is WRONG_TYPE, the grant is its own and narrower); `job` is a job handle with SET_LIMITS (the flag restricts what the kernel may do with the job's memory, as a limit does). The flag is the job's own and is **never cleared** (there is no call that clears it: a family reclaim found with nothing it may take has left the reclaim list, and nothing would put it back); a job is NONPAGED while it or any ancestor has it set, so a child made before or after the call is covered. Setting it again changes nothing, and pages already taken are not undone. The JOB topic reads it (`nonpaged` 1 if the job is NONPAGED, `nonpaged_own` 1 if it has the flag of its own). Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (the swap resource without MANAGE, or the job without SET_LIMITS); the swap handle is checked first. A refused call changes nothing. Tests: `a_nonpaged_job_needs_the_swap_resource` (`init`), `ksys/tests/nonpaged_calls.rs`, `a_nonpaged_jobs_pages_are_never_dropped` (`ksys/tests/reclaim_calls.rs`).

### swap_attach(swap, pager, window, window_pages, slots, scope) -> status

Register a pager as a **swap area** (T324, OD254; KERNEL-V1-SPEC 4.4's swap pager, S6-SPEC): the kernel writes anonymous pages out to it and reads them back
on a fault. `swap` is a swap resource handle with MANAGE (`resource_swap`); `pager` a pager handle with MANAGE (`pager_create`: the area's number is the pager's,
and a slot is `area << 40 | local`); `window` a VMO handle with READ and WRITE whose first `window_pages` (1 to 64) pages are committed: the kernel **pins**
them (PIN4) and uses them as the bounce pages of every request, so a frame that is being written out never leaves the kernel's hands and is never mapped by
the service; `slots` (1 to 2^34, 64 TiB of 4 KiB pages) the area's size in pages; `scope` a job handle (SET_LIMITS) or 0: with a job, the area takes only pages of VMOs charged to that
job or below it, with 0 every job's (a service running the area would never put the pages of the jobs that are not NONPAGED out of reach of themselves: it
and everything it waits on are marked NONPAGED, `job_set_nonpaged`). The area's slots are added to the **commit limit** (a commit the machine's RAM cannot
back is accepted up to the limit plus the slots of the areas that are alive) and are taken off it when the area dies. **The area's map** (KLIM7, OD407 (7): one bit a slot and a summary tree over it, so a claim of a slot takes a bounded
number of steps, at most 6 levels, whatever the area's size) is **charged to the caller's job as kernel bytes**, about `slots / 8` bytes and a 64th more
for the summary, in blocks of 64 KiB: 2 GiB at 2^34 slots, so a quota refuses what it cannot hold. It is made after the arguments and the handles are
checked and before the pager's state and the window are looked at, outside any lock, with a preemption point between blocks; the charge is credited when the
area is gone **and** its last slot is back (a dead area's map stays while pages still lie on it, and the collector reaps it then), and the caller's job is held
until then. Up to 32 areas are attached at once (Linux's `MAX_SWAPFILES`). Errors, in order: BAD_HANDLE; WRONG_TYPE;
ACCESS_DENIED (the swap resource without MANAGE, the pager without MANAGE, the window without READ and WRITE, the scope job without SET_LIMITS);
INVALID_ARGS (a window or slot count out of its range, the pager's number 0 or 2^20 or more); QUOTA (the map's bytes would pass the caller's job's kernel-bytes
limit or an ancestor's) or NO_MEMORY (the machine has no memory for the map); PEER_CLOSED (the pager is gone: its channel closed); BAD_STATE
(the pager is an area already, or has named a file VMO whose growth it allows (`pager_attach_grants`, STR2: a grant request would be claimed as a swap read; the pager is a swap area or a grantor, never both), or 32 live areas are attached; a dead area's place still counts until its pages are gone and the collector has reaped its map, and then the call answers BAD_STATE only after the map was made and the window looked at, with the map given back); then the window: WRONG_TYPE (a pager's VMO), INVALID_ARGS
(smaller than `window_pages`), BAD_STATE (a page that is not committed or cannot be pinned, or the VMO is gone); NO_MEMORY. A refused call changes nothing.
The area holds the window VMO while it lives: a shrink of it (`vmo_set_size`) is BAD_STATE, a decommit of a pinned page keeps it (BAD_STATE). A pager that is an
area makes no VMO (`pager_create_vmo` is BAD_STATE for it).

The **protocol**: the kernel picks a page of an eligible job (the sweep, with the accessed-flag ageing of reclaim; a clean pager's page is dropped first), puts
it **in transit**, takes it out of every address space that maps it (one shootdown for each visit of the walk that changed a space, a space that maps
two nodes of the family once for each: TLB2, the frame is not freed before every hart has dropped its translation), copies it into a window page and writes a request on the pager's channel: 5 little-endian words, the kind (1 WRITE, 2 READ), the window
page's index, the area-local slot, 4096 and 0. The service does the I/O against the window (`vmo_read` of it for a WRITE, `vmo_write` into it for a READ)
and answers with `swap_done`. The frame is freed **only when a WRITE is acknowledged with status 0 and the page was not used, written or moved meanwhile**
(a store's fault, a snapshot, a decommit and a kill each end the transit: the write is given up and the slot freed; a mapping or a pin on the frame keeps it, too); a failed write keeps the page. The pin the write-out takes on the frame is held until the page is copied into the window.
A `pager_supply` whose source page is on swap reads it back first (the kernel waits for the read and makes the call again, NR1) and one whose page is in transit ends the transit. A page
fault on a page on swap takes a window page, sends a READ and waits (no lock is held across the wait, PG1, and the wait has no deadline: every state of it ends by an event or is NO_MEMORY at once, PG4); readers of the same page join. A caller that needs
a frame and finds none (a commit, a fault, a kernel copy of `vmo_read` or `vmo_write`) runs a sweep pass and waits for the room a write frees: the calls that
commit (`vmo_create`, `vmo_commit`, `vmo_create_child`, `vmo_set_size`, `vmo_read`, `vmo_write`) retry after it only when the machine lacked frames (the commit room was there) and the faults always, a bounded number of times (a killed or
interrupted caller stops waiting), and with no swap attached a refused commit is tried once more after one reclaim pass and no more, and
every other kernel copy that finds the machine out of frames answers NO_MEMORY as before. When the area dies (the pager's last handle closes, or the service
is killed) the pages on it fail as above, writes in flight are given up, its slots are dropped and the commit limit falls; pages still in memory are kept.
Tests: `committed_memory_beyond_ram_survives_on_swap`, `swapd_death_fails_only_the_pages_on_swap`, `a_fork_child_on_swap_sees_its_snapshot`, `thirty_two_swap_areas_attach` (`init`),
`kcore/tests/swapmap_blocks.rs` (32 areas, 2^30 slots in bounded steps, the map's bytes against the allocator's, the charge and its credit), `kcore/tests/swapmap_concurrency.rs` (shuttle: a claim against a free of a word's last bit),
`kcore/tests/swap_model.rs` (a model against a reference, its mutation: the frame freed before the acknowledgement), `kcore/tests/swap_concurrency.rs`
(shuttle: a write-out against a store and a snapshot). Two `swap_attach` calls of one pager that race may both answer BAD_STATE (OMM1: each finds the other's reservation of the area's number), and nothing is attached.

### swap_done(pager, index, status) -> status

The swap service says the request that used window page `index` is done (T324, OD254); `pager` is the area's pager handle with MANAGE; `status` 0 for done,
any other status code `pager_fail` accepts for a failure (a failed WRITE keeps the page and counts a failure; a failed READ fails the pages waiting on it with that status, as
`pager_fail` does). Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED; BAD_STATE (the pager is not an area); INVALID_ARGS (`status` is not a status code, or one `pager_fail` refuses (the "would block" and "stopped by the caller" codes),
or `index` names a window page with no request that has been sent: a second answer is refused and changes nothing).

**What an answer ends (AVR6, PG4).** A WRITE's answer frees its frame (status 0, the page unused) **then** lowers the count of writes in flight, **then** flushes the area and **every area marked starved** (a read that found no frame on any area is begun by the frame this answer freed; `kcore::starved`), and ends the room waits (`wake_room`); a READ's answer ends the waits for its page and flushes the area, whose waiters for a window page go on. A read that finds no frame with no write in flight is ended NO_MEMORY at once, and a swap area's request the kernel's channel write refused for a reason that is neither a full channel nor a closed peer is undone at once (a read's waiters NO_MEMORY). No wait on the area has a tick: the swap pager's answers, the pager's reads of its channel, the area's death, a call that takes the page's slot away (`vmo_decommit`, `vmo_set_size`: the waits for it end and the thread looks again) and the memory worker's unit `SWAP_STARVED` (work class `sliced(pages, IDLE_BATCH)` with a preemption point a pass) are the only events.

### The JOB topic: what a job reads

A job's usage, limits and accounts are read with `object_get_info(job, JOB, ...)` (AC5; the topic's fields are listed under `object_get_info`); the
two figures below need more words than the field list gives them.

**Kernel bytes (`kernel_bytes_used`)** are charged for object bodies (every call that creates an object: `channel_create`, `event_create`, `socket_create`, `port_create`, `vmo_create`, `thread_spawn`, `process_create`, `job_create`, `timer_create`, ... returns QUOTA when the job or an ancestor would pass its kernel-byte limit) and for the growth of a process's handle table (charged when the call that grew it returns: a job that cannot pay leaves the table unable to grow, so the calls that insert a handle return QUOTA, while closing and reusing handles still work; the table stays unable to grow until the next call the process makes after its job has room again, so the first insert after room returns can still be refused once) and for a thread's floating-point and vector register state, charged at the thread's first use of the unit; and (T254) for the frames of the job's kernel stacks (a thread's, `abi::layout::KSTACK_BYTES`, from `thread_spawn` or `process_start` to its end) and page tables (4096 bytes each: the root from `process_create`, the tables a mapping needs from the call that maps it, `process_map`, `process_clone_region`, `thread_spawn`'s stack, the library `process_start` maps, to their release), which also take the machine's commit like pages (refused with NO_MEMORY when it is spent). Each charge is the allocator's size for it (`kcore::job::charged_bytes`: the size class, or the run of frames). A job at its limit that makes a thread use floating point or vector instructions for the first time ends the process with the illegal-instruction exit code: the instruction faults like any illegal one (a program built for RVA23 whose start-up code is vectorised dies this way in a job whose kernel-byte limit is too small to run a single thread's register state).

**Pages (`pages_used`) count what the job has committed** (OD192, T297): the whole size of each ordinary VMO, the committed pages of each RESERVE VMO and of each pager VMO, the frames a hidden node of a copy-on-write family holds, and the user stacks (VMOs too). Kernel stacks and page tables are kernel bytes (`kernel_bytes_used`), not pages (T254). There is no prepaid pool: a fault takes a page already paid for and never charges, so `used` is exactly what the job's memory is charged.

### job_set_sched(job, max_prio, rt_budget_ns, cpu_weight) -> status

Set a job's scheduling limits (slice SC, SCHED-SMP-SPEC 4.9). Needs SET_LIMITS. `max_prio` (1 to 63) is the highest **base**
priority any thread of the job may have (the real-time band, 32 to 63, therefore only exists in a job whose maximum reaches
it); `rt_budget_ns` is real-time CPU per 100 ms window, enforced: when the job's threads of real-time base priority have run that long in a window they count as priority 31, round robin, until it ends, and a hart that has run real-time threads for 80 ms of a window gives the normal band the rest of it when the normal band has work; `cpu_weight` (1 to 65536) is stored
for a later fair class. No value may exceed the parent job's (PR2: ACCESS_DENIED); a new job starts with its parent's values;
**lowering `max_prio` lowers the base priority of every live thread in the job and below it that is above it, at once**
(PR1: the maximum is at least 1, so no thread reaches 0, the idle thread's priority) and lowers every descendant job's values; a thread created but not yet run is clamped when it first runs. A `thread_set_sched` that runs at the same time as a lowering never leaves its thread above the new maximum once both have returned. `rt_budget_ns` above the 100 ms window is INVALID_ARGS. Errors, in order: INVALID_ARGS (`max_prio` 0 or above 63, refused with nothing changed (OD185), `cpu_weight` outside 1
to 65536, `rt_budget_ns` above the window: all checked before the handle, T150); BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (no SET_LIMITS,
or a value above the parent's). Tests: `thread_priority_is_bounded_by_the_job`,
`kcore/tests/job_sched.rs`.

### thread_set_sched(thread, priority, flags, slack) -> status

(The priority, here; the timer slack and the `SLACK` flag are in the section of this call below.) Set a thread's base priority (1 to 63) and flags (bit 0: round robin within its level; the flag is stored and reported but not yet
passed to the scheduler, so a real-time thread (32 to 63) never rotates whatever the flag says, `work/T268.md` (its T107 part); the normal band always rotates). `thread` 0 names the caller (no right needed and still bounded). Otherwise MANAGE on the thread
handle. ACCESS_DENIED if `priority` exceeds the thread's job's `max_prio`. A new user thread inherits its creator's base
priority clamped to its job's maximum; the first thread of a process starts at 10, clamped. Errors: BAD_HANDLE; WRONG_TYPE;
ACCESS_DENIED; INVALID_ARGS (priority 0 without `SLACK` or above 63, a reserved flag bit, and the slack's refusals above); BAD_STATE (the thread has ended; a thread is registered by its spawner before the handle is returned, `ksys::thread_registered_by_spawner` (T177 PR 3a), so one that has not run yet is found).

### job_kill(job, code) -> status

Needs KILL. Sets the job's process and thread limits to 0 (nothing new may start in it or below
it) and ends every process in the job and its descendants with exit code `code`, as `process_kill`
does (a caller inside the job ends too, last). The victims come from the jobs' indexes of their own processes (each job keeps the ids of its own processes, in id order, and a set of its child jobs: LGS3, OD342), one at a time by a cursor on the job and the process id; a step costs the same however many other processes exist. Errors: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED.

## Threads (S3c-2b)

A process runs one or more user threads, all sharing its address space and handle table.
The first thread starts at `process_start` (or at load, for a kernel-started process); more
are made with `thread_spawn` (the kernel provisions the stack, or the caller brings one: CALLER_STACK). A thread is a kernel object (kind THREAD): a handle to it can
be waited on (TERMINATED) and asked for its exit code. Rights: DUPLICATE, TRANSFER, MANAGE,
INSPECT, WAIT. The job's thread level and the system-wide `MAX_USER_THREADS` bound the live threads (there is no per-process constant, PL8). A thread's kernel stack (four frames) is **billed to the process's job as kernel bytes, 4096 for each frame, with the thread's record (`THREAD_RECORD_BYTES`), for as long as the thread lives** (T254; and the thread itself counts against the job's thread limit); the job's kernel-byte limit can therefore refuse a thread (QUOTA), and the machine's commit (NO_MEMORY), but not its page limit.

Ending. `thread_exit(code)` ends the calling thread only. When the last live thread of a
process ends, the process ends, with exit code `code` of that last thread unless the
process had already been given one (`process_exit`, `process_kill`, a fault). `process_exit`,
`process_kill` and any fault in any thread end the **whole** process: every other thread
stops at its next return to user mode (a blocked one is woken to die), and the process object
is TERMINATED only after the last of its threads has gone and its memory is freed. A thread
that was killed before it ever ran never runs user code.

### thread_exit(code) -> does not return

End the calling thread (see above). Its thread object is TERMINATED with exit code `code`.

A syscall holds no lock across the call: it runs with interrupts off, takes interrupts only at its `irq::window()` points (T206), and takes the
locks it needs in the order of INVARIANTS K5; syscalls on different harts serialise only on the locks they share (T11, closed by L20).

## Sockets and ports (S3c-3)

### thread_interrupt(thread) -> status

Built (T56, SCHED-SMP-SPEC task 26). Sets the target thread's interrupt flag and wakes it. The next blocking call of the
target that would sleep (`object_wait`, `port_wait`, `futex_wait`, `channel_call`, with a deadline other than 0) returns
INTERRUPTED (-14) and takes the flag. A call that is satisfied without sleeping leaves the flag (so an interrupt is not lost
between two waits), and a poll (deadline 0) neither sees nor takes it. One interrupt ends one wait. A `channel_call`
interrupted while waiting leaves the request queued, as a timeout does; one interrupted before it sent anything (the flag was already pending) sends nothing, so a retry sends one request. The call ends waits only: a thread
running user code is not stopped. Rights: MANAGE on a thread handle (0 names the caller). Errors: BAD_HANDLE; WRONG_TYPE;
ACCESS_DENIED; BAD_STATE (the thread has ended). Callers treat INTERRUPTED as a retry or a cancellation point. Tests:
`thread_interrupt_*` in the suite (nine).

### Sockets

A socket is a connected pair of byte-stream endpoints (pipes, stdio, network socket endpoints
build on it). Each endpoint owns an inbound buffer of at most `SOCKET_BUFFER` (65536) bytes.
Rights: DUPLICATE, TRANSFER, READ, WRITE, WAIT. Signals: READABLE (own buffer not empty),
WRITABLE (peer exists, its buffer has free space, and no write to the peer was refused for room since the peer's last read that took bytes: NR14, below; the state belongs to the pair, not to the handle that wrote), PEER_CLOSED (the peer endpoint is gone;
READABLE stays set while bytes remain, so a reader drains them and then sees the end).

### socket_create(job) -> status, handle0, handle1

`job` is a job handle with MANAGE, or 0 for the caller's own job: the job whose limits the object is charged to (AC4, P5). Errors, in order: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED (`job` not a job handle with MANAGE, or a job whose creation policy denies sockets, to it or above it); QUOTA (the handle table has no room for two handles, or the named job is at its object or kernel-byte limit); NO_MEMORY (the object cap is reached or there is no memory). Nothing is made and nothing charged on an error. Tests: `every_creating_call_names_its_payer_and_a_denied_kind_charges_nothing` (`ksys/tests/create_calls.rs`), `every_creating_call_names_its_payer` and `a_job_policy_denies_a_kind_to_the_job_and_below` (suite).

### socket_write(socket, bytes, length) -> status, written

Append up to `length` bytes to the peer's buffer; a write that does not fit completely writes
what fits (a short write) and reports it. Rights: WRITE. `length` at most `SOCKET_BUFFER`.
Errors, in the order the code checks them: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED; TOO_BIG;
INVALID_ARGS (the source is not readable user memory); BAD_STATE (this endpoint has shut down
its write side, `socket_shutdown`); PEER_CLOSED (the peer is gone; nothing written; this holds for
`length` 0 too, so a zero-length write is a cheap probe for a dead peer); then, for `length` 0
on a live socket, OK with `written` 0; SHOULD_WAIT (the peer's buffer is full and `length` > 0;
nothing written); NO_MEMORY (the system-wide queued-data budget is spent) or QUOTA (the queued-data limit of the
job that owns the *receiving* endpoint is reached: its creator pays for what is queued) **when the receiving endpoint holds
no unread bytes**, since then no read of this socket can make room (a reader of another socket will, which this call cannot wait for); NO_MEMORY also if the buffer cannot grow.
**A refusal for room while the receiving endpoint holds unread bytes (NR14, OD425)**: when the quota or the system's budget refuses the write and the
reader has bytes unread, the answer is SHOULD_WAIT, and this end's WRITABLE is **low until the reader's next read that takes bytes** (that read raises it, asserted, so level,
ONESHOT and EDGE bindings, `object_wait` and `poll` all see it). A writer therefore waits on WRITABLE and needs no timer to learn that room came back; with nothing unread
the refusal is QUOTA or NO_MEMORY and WRITABLE is not touched.
A write that is not refused writes at least one byte.

### socket_read(socket, buffer, max) -> status, read

Remove up to `max` bytes from the own buffer into `buffer`. Rights: READ. `max` at most
`SOCKET_BUFFER`. Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED; TOO_BIG; then, if
`max` > 0 and the buffer is empty: PEER_CLOSED (the peer is gone: end of stream) or
SHOULD_WAIT; INVALID_ARGS (the destination is not writable user memory; nothing is removed); NO_MEMORY (no memory to
commit a page of the destination, or for the kernel's copy of a read of 1 KiB or more; nothing is removed); the pager's own status for a page of the destination in a pager's VMO that it failed, PEER_CLOSED for a pager that died (the kernel waits for the page and makes the call again: see `pager_create_vmo`, NR1).
The bytes are removed only after they have been copied (OD161, "Copying from and to user memory"): a failed copy, at any point, leaves
every byte queued, and a stream is never reordered.
`max` 0 is OK with `read` 0.

### socket_shutdown(socket) -> status

Half-close: this endpoint writes no more. The peer reads what is queued, then gets end of stream
(`socket_read` returns PEER_CLOSED) and sees the signal WRITE_CLOSED; PEER_CLOSED itself stays
clear, because the peer exists and may still write, and this endpoint can still read. After it,
this endpoint's `socket_write` fails with BAD_STATE and it no longer has WRITABLE. Irreversible
and idempotent (a second call is OK). Rights: WRITE. Errors, in order: BAD_HANDLE; WRONG_TYPE;
ACCESS_DENIED. A reader that waits for end of stream waits for READABLE | PEER_CLOSED |
WRITE_CLOSED.

### Ports

A port is a wait set: it watches signals on other objects and reports which are asserted.
Rights: DUPLICATE, TRANSFER, MANAGE (bind, unbind), WAIT (port_wait, object_wait), WRITE (`port_queue`: post a user packet). Its own
signal READABLE is set while any binding is ready or a user packet is queued, so a port can be waited on with
`object_wait`; a port cannot be bound to a port. A binding is by default *level-triggered*: it is ready
exactly while `signals(object) & mask != 0`, and reporting it consumes nothing; a binding made with `ONESHOT` is *disarmed* when `port_wait` reports it and stays quiet, whatever the level, until `port_rearm`. A binding
made with `EDGE` (WOB3, OD311; Linux's EPOLLET) is *edge-triggered*: it is listed ready each time a mutation of its object **asserts** a bit of its mask, and stays listed once, with the bits coalesced, until a poll takes it; the poll reports the bits asserted since the last report, and the binding is quiet from then on, whatever the level, until the next such mutation. A binding
holds no reference: when the object is destroyed the binding disappears.

**What asserts a signal (WOB3).** A mutation asserts a bit when it writes the bit to 1, whether or not it was 1 already; a bit that goes from 0 to 1 is asserted by whatever raised it. An EDGE binding sees both. The operations that assert a signal without a rise (the rest assert only by raising it):

| Object | Operation | Asserts |
|---|---|---|
| channel end | a message arrives at it (`channel_write`, `channel_call`'s request, a reply written to it) | READABLE of the receiving end, for every message |
| channel end | a held message is put back (a read whose copy failed) | READABLE of the end |
| socket end | bytes arrive at it (`socket_write` that stores at least one byte) | READABLE of the receiving end, for every write |
| event | `event_signal` | the bits of `set`, each time, whether or not they were up |
| timer | an expiry that sets SIGNALED, a `timer_set` whose deadline is already reached (it fires in the call, up already or not), and the firing of a CPU clock's timer when its subject ends (a periodic timer's later periods are only counted while it is pending, not asserted) | SIGNALED |
| interrupt | the source fires (wired, or an MSI vector) | INTERRUPT |
| device domain | a fault record is added (not a read that leaves records) | DEVICE_FAULT |
| file maker's VMO object | the last holder outside it ends and the memory worker has settled the level (`vmo_create_view`); a first content size on a file nobody holds | NO_HOLDERS (a level: up while `outside` is 0, lowered by the call that makes a view, before it returns) |

Every other signal is asserted when it is raised (it goes from 0 to 1): PEER_CLOSED and WRITE_CLOSED (the peer's close or `socket_shutdown`), WRITABLE (room appears, or the end is made), TERMINATED, STOPPED, RESUMED, SUSPENDED, NO_PROCESSES and the pressure levels (a change of level raises the new one), and a timer's SIGNALED after `timer_take`. A read, a `timer_take`, a clearing `event_signal` and the other operations that only lower a bit assert nothing. An EDGE binding made on an object reports, once, the bits of its mask that are up when it is made (as epoll's first report of an EPOLLET descriptor).

### port_create(job, flags, limit) -> status, handle

`job` is a job handle with MANAGE, or 0 for the caller's own job: the job whose limits the object is charged to (AC4, P5). `flags` is 0 or `abi::port_create_flags::LIMIT` (1); with `LIMIT`, `limit` (1 to `abi::limits::PORT_LIMIT_MAX`, 65536) is the port's **concurrency limit** (IPF2, ABI 24.0, see below), fixed for the port's life; without it `limit` is 0 and the port has none. Errors, in order: INVALID_ARGS (a flag bit not defined, `LIMIT` with a limit of 0 or above the maximum, or a limit without `LIMIT`); BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED (`job` without MANAGE, or ports denied by a creation policy); QUOTA (the handle table, or the named job's object or kernel-byte limit); NO_MEMORY. A port is charged, beside its object body, the kernel bytes of its state (the lists its waiters are filed on, `kcore::ipc::port_record_bytes`), credited when it is destroyed. Nothing is made and nothing charged on an error. Tests: as `socket_create`; `a_ports_state_is_charged_with_it_refused_and_credited_back` (`kcore/tests/job_kmem_objects.rs`); `abi-conformance` (`port_limits`), `a_port_limit_keeps_n_running`.

**Waiters and the limit (IPF2).** A port's waiters are woken **by best effective priority, then the most recent first**; what is ready stays first-come (PQ1). Without a limit, a port that has ready work wakes as many waiters as there are ready items; a woken waiter that blocks before it has taken (a wait for memory, a page fault on its buffer) does not keep the item, and the port wakes another for it (which may find nothing when the first runs again first, and waits again). A port with limit N keeps **at most N of the threads associated with it running**: a thread is associated from the moment it takes packets from the port until its next wait on that port, or until it takes packets from another port with a limit, or ends; an associated thread that blocks (any sleeping wait, including `nanosleep`-like waits, a futex, a page fault that waits for a pager) is not counted while it is blocked, and the port may then wake another waiter; when it wakes it counts again, so the count can pass N for a while, and no further packet is taken until it is below N. The same holds for a thread the port has woken, or one in the middle of a take, that blocks before the take ends (a wait for memory, a page fault on the buffer): it holds no unit while it is blocked and claims no item, so another waiter is woken for what is ready. A thread that waits on its port again gives its unit up and takes the next ready item itself, if that leaves it below N: no other waiter is woken in its place. A thread preempted or waiting for a hart is running. A `port_wait_many` at the limit takes nothing and waits (with `deadline` 0 it answers TIMED_OUT), whatever is ready.

### port_bind(port, object, mask, key, flags) -> status

Watch `object` for `mask`; report it under `key` (chosen by the caller, unique within the
port). Rights: MANAGE on `port`, WAIT on `object`. `mask` must be non-empty and within the
waitable signals. Errors, in order: BAD_HANDLE (port, then object); WRONG_TYPE (`port` is not
a port); ACCESS_DENIED; INVALID_ARGS (bad mask; `object` is a port; `key` already bound);
QUOTA (no room in the port's job queued-data limit) or NO_MEMORY (no room in the system-wide budget, checked first): a binding costs 32 bytes of each; there is no fixed count, but the system-wide budget (a backstop, "Limits") bounds the bindings of every port, which a wake of a bound object looks at (that object's own; `port_wait_many` takes ready bindings from the head of a list and looks at no other) (KW1, AC7: before AC7 the system-wide budget was not checked here). `flags` is a mask of `ONESHOT` (`abi::port_flags`, 1) and `EDGE` (2, ABI 22.1): `EDGE` makes the binding edge-triggered (see "Ports"), `EDGE | ONESHOT` reports once and is disarmed until `port_rearm`; any other bit is INVALID_ARGS (checked with the mask). Tests: `an_edge_binding_reports_each_arrival` (suite), `edge_bindings_report_the_assertions_since_the_last_report` (`kcore/tests/observer_model.rs`, against a reference that counts assertions), `abi-conformance` (`edge_bindings`). **The binding ends when the handle it was made through is closed, replaced or sent away** (L21c; a binding made through another handle to the same object stays), and when its object dies.

### port_queue(port, key, p0, p1, p2, p3) -> status

Post a **user packet** to a port (OF3, OD265, OD269): the caller's `key` and 32 bytes of payload, the four registers `a2` to `a5` (the payload is the little-endian bytes of `p0`, `p1`, `p2`, `p3`; there is no user-memory copy). Zircon's `zx_port_queue`, NT's `PostQueuedCompletionStatus`, Solaris's `port_send`: a thread posts to the multiplexer a thread waits on. A level signal would coalesce two posts into one; a queue keeps each, so every post is delivered once. `key` is not a binding's key and is not checked against one. User packets and ready bindings are **one first-come order**: `port_wait_many` gives the oldest first, and a packet posted after a binding became ready comes after it. Rights: **WRITE** on `port` (`Rights::PORT` has it): **the right to queue is the right to spend the port's job's queued-data quota**, so a duplicate handed to a sender should carry WRITE only when that is meant. Memory: the packet is allocated and charged **at this call**, never at wait, so blocking never allocates: a packet costs 64 bytes of the **port's job's** queued-data limit and of the system-wide budget (as a binding costs 32), credited when the packet is taken or when the port is destroyed (a packet in a destroyed port is freed with it). A post wakes a waiter of the port as a ready binding does. Errors, in order: BAD_HANDLE; WRONG_TYPE (not a port); ACCESS_DENIED (no WRITE); NO_MEMORY (no room in the system-wide budget, checked first, or the kernel cannot make the packet's record); QUOTA (the port's job is at its queued-data limit). Nothing changes and nothing is charged on an error. Tests: `port_queue_posts_user_packets_in_order`, `port_queue_checks_handles_and_rights`, `port_queue_is_charged_to_the_ports_job`, `a_port_reports_the_oldest_ready_first`, `kcore/tests/port_model.rs`, `kcore/tests/port_concurrency.rs` (shuttle; the posts against closes and signals), `ksys/tests/ipc_calls.rs`.

### port_rearm(port, key) -> status

Arm binding `key` again after a `ONESHOT` delivery (harmless on one that is armed). A level binding is ready at once if its object's signals match now, and a thread blocked in `port_wait` is woken for it. **An EDGE binding is armed without reporting the current level** (WOB3): it is listed by the next assertion of a bit of its mask, and the arrivals while it was disarmed are not remembered. Rights: MANAGE. Errors: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED; INVALID_ARGS (no such key).

### port_unbind(port, key) -> status

Rights: MANAGE. Errors: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED; INVALID_ARGS (no such key).

### port_wait(port, deadline) -> status, key, observed

Wait until some binding is ready or the absolute time `deadline` (nanoseconds) passes (0: do not block;
`u64::MAX`: no deadline), then return one ready binding's `key` and `observed` (`signals &
mask`). The ready bindings are reported **oldest first** (OF3): a binding that became ready earlier is reported before one that became ready later, a binding that stays ready (a level) goes behind everything waiting each time it is reported, so a binding is reported again only after every other ready binding and user packet that was waiting has been, and none starves; the poll takes the head of a per-port list (invariant P1: the list equals the scan of the bindings after every step), at constant cost however many bindings the port holds. Rights: WAIT.
Errors: BAD_HANDLE (also if the handle stops naming anything while waiting); WRONG_TYPE;
ACCESS_DENIED; TIMED_OUT; and the rest of `port_wait_many`'s. A killed process stops waiting at once. The system library makes it out of one
`port_wait_many` call with a capacity of one (T313): the kernel has no `port_wait` of its own. **A port that becomes ready wakes one waiter for each ready item** (within its concurrency limit), the best effective priority first and among equals the most recent to wait (IPF2); the others stay asleep.

### port_wait_many(port, buffer, capacity, deadline, record_size) -> status, count

`port_wait` for a batch (AB4), and the call that takes user packets. `capacity` is 1 to 64 records of **`record_size` bytes** (`abi::limits::PORT_PACKET_MIN`, 16, to `PORT_PACKET_MAX_RECORD`, 4096: a versioned record, OD258: a program passes the size of the record it was built against, and a later kernel that adds a field leaves an older program's records as they are). The 48 bytes the kernel knows today (`abi::port_packet`): `key` (`u64`, offset 0), `observed` (`u32`, offset 8: `signals & mask` of a binding, 0 for a user packet), `kind` (`u32`, offset 12: `SIGNAL` 0, a ready binding, which is also what the four zero bytes of the 16-byte record of ABI 18 were; `USER` 1, a packet posted with `port_queue`) and `payload` (32 bytes at offset 16, the posted payload, zero for a signal); bytes of a longer record past 48 are written as zeros. Waits as `port_wait` does (`deadline` in nanoseconds, 0: do not block, `u64::MAX`: none) until at least one binding is ready or one user packet is queued, then takes up to `capacity` of them **oldest first**, in the order that many successive `port_wait` calls would have given them, each ready binding at most once per call (a level binding goes to the back of the port's order as it is reported, and a delivered one-shot binding disarms exactly as it does for `port_wait`), each user packet exactly once. **A record shorter than 48 bytes has no room for a packet's payload**: a user packet is never taken into one and lost; it stays queued, and the call reports the records it has already written and stops before the packet, or, when the packet is first, answers BUFFER_TOO_SMALL (nothing taken). A poll whose copy of the records fails puts back what it took (the packets first in the queue in their order); a binding is put back only if it is still bound, as the same binding (another thread may unbind it, close its handle or end its object while the records are copied, and bind again, even the same object and key: a binding made since is never given the old one's state, re-review B4), and is listed by its object's signals as they are then (OSP4 part 3, review M2). The 16-byte record is the library's `port_wait` and its caller's choice. `count` is how many records were written. Rights: WAIT. Errors: INVALID_ARGS (`capacity` 0 or above 64, `record_size` outside 16 to 4096, or `buffer` not writable user memory for `capacity` records; checked before anything is taken, and again in the step that takes the packets, so a packet is never taken and lost); BAD_HANDLE (also if the handle stops naming anything while waiting); WRONG_TYPE; ACCESS_DENIED; BUFFER_TOO_SMALL (above); INTERRUPTED (as `port_wait`); TIMED_OUT; NO_MEMORY (the buffers of the step that takes the packets are made first, so no packet is taken: nothing changed). The library's `port_wait` is this call with a capacity of one and the 16-byte record (T313). Tests: `port_wait_many_*`, `port_queue_posts_user_packets_in_order`, `a_port_reports_the_oldest_ready_first`; `a_batch_wait_equals_that_many_single_waits` (host model).

A wait that finds nothing is filed as one of the port's **waiters** under the port's lock, under its effective priority (a later change of priority refiles it), and the port's rule runs in the same step (C3b, PW): what becomes ready wakes a waiter for each ready item, within the limit. A wait that cannot be admitted answers NO_MEMORY before anything is taken. A woken waiter that is interrupted, killed, suspended or times out gives its wake back and another waiter is woken in its place.

## Entry template

```text
### sys_<name>(args) -> result

What it does, in one or two sentences.

Preconditions:  what must hold about the arguments and the caller.
Rights:         the rights each handle argument must carry (or "none").
Effects:        what changes (objects created, handles moved, signals raised).
Blocking:       never | may block until <condition> | may be interrupted by <x>.
Errors:         each status the call can return and exactly when.
Invariants:     which rules in INVARIANTS.md this call touches.
Tests:          the tests covering success and every error above.
```

## Handles

### handle_close(handle) -> status

Closes a handle: the slot is freed and the object loses one reference. Closing the last handle of a device domain begins its destruction (the device is quarantined
at once) and returns; the kernel finishes it in the background (`iodomain_destroy`). Closing the last handle of a vector object revokes the vector at once (its interrupt
file is disabled and its entry made invalid); its identities are retired and its charge credited in the background (ODV1). Closing the last reference of a VMO of
more than 64 committed pages (OMM4, owner answer 1) makes it gone at once (its id answers BAD_HANDLE) and returns **before its pages are freed**: its frames and
its job's charge for them come back when the kernel's memory worker has drained it, a step of 64 pages at a time, as a process teardown's VMOs do. A call that
is then refused for room (QUOTA or NO_MEMORY: a commit, a `vmo_create`, `vmo_create_child`, `vmo_set_size`, `vmo_create_dma_in`, a creating call, `vmo_read`,
`vmo_write`, `process_create`, `process_map`, `process_start`, `process_clone_region`, `process_clone_handles`, `thread_spawn`, `job_create`) while a drain
is pending runs the drain itself first, up to the VMOs that were dying when it was refused, and is made again once: so a refusal of one of these calls (and of a
user page fault) is reported only after the drain, and a `fork` (made of them) right after the `munmap` of a large mapping is refused only if the memory is
not there once it has been drained. Other calls refused for room do not help it.
Preconditions: none beyond a valid handle. Rights: none. Blocking: never.
Effects: the slot's generation changes. If that was the last reference the object is
destroyed (see Object lifetime below).
Errors: BAD_HANDLE.
Invariants: H2, H4, H6. Tests: `handle_model`, `registry_model`.

### handle_duplicate(handle, rights) -> status, new_handle

Makes a second handle to the same object with `rights` (or SAME_RIGHTS).
Rights: the source needs DUPLICATE. Effects: one more reference to the object; the
table gains one entry. Locks (OSP3): `HT` of the caller once. Blocking: never.
Errors: BAD_HANDLE; ACCESS_DENIED (source lacks DUPLICATE, or `rights` has a bit the
source lacks, or `rights` has a bit no right uses); QUOTA (table full); NO_MEMORY (no memory for the table to grow); nothing
changes.
Invariants: H3. Tests: `handle_model`, `rights_escalation_is_refused`.

### handle_replace(handle, rights) -> status, new_handle

Atomically closes `handle` and returns a new handle to the same object with `rights`
(or SAME_RIGHTS). The old value is invalid afterwards, even if the call fails after
validation. Used to drop rights.
Rights: none needed on the source (replacing cannot widen). Effects: reference count
unchanged.
Errors: BAD_HANDLE; ACCESS_DENIED (`rights` is not a subset of the source's, or has an
unassigned bit). On error the handle is unchanged and still valid.
Invariants: H2, H3. Tests: `handle_model`, `rights_escalation_is_refused`.

## Channels

A channel is a pair of endpoints. A message is up to MAX_MSG_BYTES bytes and up to
MAX_MSG_HANDLES handles, delivered in order to the *other* endpoint's queue. The
kernel reads no message's bytes: a `channel_call`'s reply is matched by the reply id the kernel issues, not by anything in the message (`channel_call`, `channel_reply`).

### channel_create(job) -> status, handle0, handle1

Creates a connected pair. Both handles have DUPLICATE, TRANSFER, READ, WRITE, SIGNAL
and WAIT. `job` is a job handle with MANAGE, or 0 for the caller's own job: the job whose limits the object is charged to (AC4, P5). Errors, in order: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED (`job` without MANAGE, or channels denied by a creation policy); QUOTA (fewer than two free slots, or the named job at its object or kernel-byte limit); NO_MEMORY (`MAX_OBJECTS` reached, or no memory); nothing created and nothing charged.
Tests: `channel_basics`, `channel_model`.

### channel_write(channel, bytes, nbytes, handles, nhandles) -> status

**QUOTA or NO_MEMORY from this call can be transient** (SFU7, OD306): the refusal is answered at once, asks the collector for a pass in the section that refused it, and a retry after a collection may succeed ("Object lifetime").

Queues a message on the peer. The listed handles leave the caller's table and travel in
the message; they appear in the receiver's table when it reads.
Rights: `channel` needs WRITE; every listed handle needs TRANSFER.
Effects: the handles are removed from the caller's table *only if the whole call
succeeds*; the message holds one reference to each handle's object.
Blocking: never.
Errors, checked in this order: TOO_BIG (over MAX_MSG_BYTES or MAX_MSG_HANDLES; first,
because it bounds the work of every later check); BAD_HANDLE (the channel, before
any user memory is read); INVALID_ARGS (`bytes` or the handle list is not readable user
memory); BAD_HANDLE (each listed handle); WRONG_TYPE (not a channel); ACCESS_DENIED (no WRITE on the channel, then
a listed handle without TRANSFER); INVALID_ARGS (a handle listed twice); NOT_SUPPORTED
(either endpoint *of this channel*, by object identity, is in the list: that would put
an endpoint in its own queue); PEER_CLOSED; SHOULD_WAIT (the peer's queue does not have room for this message's cost beside what it holds: the rule of the channel's WRITABLE, below); QUOTA (the peer's job is at its queued-data limit, or, for the first message the peer end ever receives, at its kernel-byte limit: KLIM15, the end's two maps hold no block until then and the first message makes their floor, `CHANNEL_FLOOR_BYTES`, charged to the end's job and kept until the end is destroyed); NO_MEMORY (the system-wide queued-data budget is spent, or the kernel cannot
allocate the message or, for the first message, the floor; nothing changed). On any error the caller's table is unchanged.
**The transfer is exclusive** (OSP4): once the checks have passed, the listed handles leave the caller's table before the message is queued, so
from that point no other thread of the caller can use them (a lookup through one is BAD_HANDLE) and the reader of the message never shares one with
the sender. A write refused after that point (SHOULD_WAIT, QUOTA, NO_MEMORY, PEER_CLOSED from the queue) puts every handle back at the same value
with the same rights; another thread that used one of them during that window got BAD_HANDLE.
**READABLE and PEER_CLOSED** (NR8) of a channel end count only what a read can take now: READABLE is up exactly while a queued message is neither held nor out with a read, PEER_CLOSED while the peer is closed and none is ("Two readers of one end", under `channel_read`).
**WRITABLE** (OF3, OD266 D3, OD269): the signal on an end is up exactly while the peer exists and **the peer's queue has room for `CHANNEL_CAPACITY_MIN` of cost** (KLIM14: one message of the largest size the ABI allows, `MAX_MSG_BYTES` 65,536 bytes of data and `MAX_MSG_HANDLES` 253 handles at 24 bytes each, with the message's overhead: 72,256 today; the queue is its capacity, `channel_set_capacity`, which is never below it): one threshold, the rule of a pipe's POLLOUT, which means that a write of `PIPE_BUF` will not block. (Before ABI 19 it meant room for some message, so a 32 KiB reply to a client whose queue held 230 KiB was refused with SHOULD_WAIT while WRITABLE was up, and every service polled on a timer.) **WRITABLE observed means that a write of up to the maximum size would have succeeded then**: another writer to the same endpoint may take the room first, so the guarantee is per writer, as a pipe's (and a message a failed read copy puts back takes room too); **the guarantee is for any message the ABI allows**, handles included (KLIM14): a write after WRITABLE is never refused for room (it may still be refused for the other reasons the call lists), so a waiter that retries on WRITABLE cannot loop without sleeping. It reflects the peer's queue only, never a job's quota: a write refused with QUOTA or NO_MEMORY has no signal that says the quota has room again. A writer that waits for room waits on WRITABLE and writes again when it sees it; a service's held reply is sent that way (`rt::service`: no timer; a reply refused for QUOTA or NO_MEMORY is not held but answered at once with a header-only reply that carries the status). Sockets are unchanged: they take short writes, and their WRITABLE is room for some byte. Tests: `a_writable_channel_takes_a_maximum_message`, `a_maximum_message_with_253_handles_follows_writable_at_the_minimum_capacity`, `kcore/tests/channel_model.rs` (WRITABLE exactly when the queue has room for `CHANNEL_CAPACITY_MIN`; mutation: the old rule, `fault-writable-some-room`).

Invariants: H1, H3, H4. Tests: `channel_basics`, `channel_errors`, `channel_model`.

### channel_set_capacity(channel, bytes) -> status

Sets the capacity of this end's **inbound** queue, the one its peer's writes fill (KLIM6, OD407 (6); SO_RCVBUF's meaning). The capacity is counted in the cost of
a message, the figure the receiving job is charged (`channel_write`): its bytes, a fixed overhead for the queue's entries, and 24 bytes for each handle. The
default is `CHANNEL_CAPACITY_DEFAULT`, 212,992. A writer whose message would not fit beside what is queued gets SHOULD_WAIT; no legal message is too big for the capacity, which is never below `CHANNEL_CAPACITY_MIN` (below); WRITABLE on the peer is room for `CHANNEL_CAPACITY_MIN` of cost (`channel_write`). The capacity
can be read with `object_get_info`'s CHANNEL topic.
Rights: `channel` needs READ (the reader sets its own queue). Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (no READ); INVALID_ARGS (`bytes` is below `CHANNEL_CAPACITY_MIN`, KLIM14: `MAX_MSG_BYTES + MAX_MSG_HANDLES * 24 + the per-message overhead`, 72,256 today, one maximum message with all its handles, so an empty queue takes every message the ABI allows). **There is no maximum of its own**: the
queue is bounded by the receiving job's IPC bytes and the machine's backstop, so a capacity above them is a queue that the job's quota or the machine's memory ends first (the
writer's refusal, as `channel_write` says). **It charges nothing**; a capacity is a limit, not a reservation. **Lowering it below what is queued is allowed**: the queued messages stay and are read as
before, and the writers wait until the room is there. The WRITABLE signal of the peer is settled in the call. The kernel's own writes obey the capacity too (a pager's requests, the swap's and dirty notices), and each fits an empty queue, as every legal message does; the exception messages of a process's or job's exception channel are the one exception, which have room of their own (T257).
Work: const. Tests: `channel_set_capacity_checks_its_arguments`, `a_channel_capacity_is_set_and_charged_per_message`, `a_writable_channel_takes_a_maximum_message`, `kcore/tests/channel_model.rs`, `ksys/tests/ipc_calls.rs` (`channel_set_capacity_rows`).

### channel_read(channel, max_bytes, max_handles) -> status, bytes, handles

Dequeues the oldest message. Its handles are inserted into the caller's table (rights
unchanged) and returned. **`a3` is the message's reply id** (CALL2, OD421): for the request of a `channel_call` the id the kernel issued for that call, which the reader names in `channel_reply` or `channel_reply_wait` to answer it; 0 for any other message (a failed read also sets it to 0). **The kernel reads no message's bytes**: nothing in a message's bytes marks it as a request or a reply, and a read never skips, matches or picks a message by them (`channel_read_txid` is gone). A reply to a call is never in the queue to read: it goes to the call's record.
Rights: `channel` needs READ. Blocking: never (the syscall layer adds a blocking
variant with a wait; see `object_wait`).
Errors: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED; SHOULD_WAIT (queue empty and the peer is
open); PEER_CLOSED (queue empty and the peer is gone: messages queued before the peer
closed are still delivered first); BUFFER_TOO_SMALL (the front message does not fit
`max_bytes` or `max_handles`; **the message stays queued** and the actual sizes are
returned); QUOTA (the caller's table lacks room for the message's handles); NO_MEMORY (the kernel has no memory for its copy of a
message of 1 KiB or more it holds while it copies, or to commit a page of the destination; the message stays queued).
Invariants: H4. Tests: `channel_basics`, `channel_errors`, `channel_model`.

The user's destination pointers are checked against the **message actually delivered**, not
against the declared capacity: a 5-byte message needs 5 writable bytes however large
`max_bytes` is (a capacity over the limits counts as the limit). They are checked *after*
the status above is known (so BUFFER_TOO_SMALL and SHOULD_WAIT win over a bad pointer) and
*before* the message is dequeued, so a bad pointer is INVALID_ARGS and never loses a message.
The message is dequeued only after its bytes and handle numbers have been copied (OD161): a copy that fails later (a sibling thread that
unmaps or decommits the destination during the call: INVALID_ARGS; no memory to commit it again: NO_MEMORY) leaves the message queued, first,
with its handles.

A message of 1 KiB or more is copied in (`channel_write`, `socket_write`) before the channel's lock is taken and out (`channel_read`, `socket_read`) after it is let go (T215). The
errors and their order are those of a small message. A channel read holds the message (every other read skips it),
copies its bytes out with no lock held (not the channel's lock, not the caller's handle table: OSP4 part 3), and takes the lock again to commit:
it moves the message's handles into the caller's table, writes their numbers, and removes exactly the message it copied. A socket read claims
the bytes, copies them out with the lock let go and takes the lock again to commit; if another reader of the same socket took them in between,
the read starts again inside the kernel and delivers the next bytes (or the status an empty buffer gives), so every byte is delivered once, in
order. A process killed during the copy takes nothing; the message goes back, first, for another holder of the endpoint. A read whose handle
is closed by another thread during the copy finishes, as it would have had the close come after it; one whose endpoint is destroyed meanwhile
(its last handle closed) answers BAD_HANDLE. Tests: `ksys/tests/read_commit.rs`, the `*_big_deferred` scenarios of `ksys/tests/allocfail.rs`.

**Two readers of one end** (OSP4, NR8). A read holds the message it found from that moment until it is taken (OSP4 part 3): another read of the same
end skips it (it delivers the message behind it, or answers SHOULD_WAIT if there is none; "would block" is true), and the message's handles move
from the message to the reader's table in one step, so a handle is held by one holder at a time. A read whose copy then fails puts the message back
and it stays first in the queue; a read that skipped it may meanwhile have delivered a later message. With one reader per end the order is the
order of the queue. **The signals count what a read can take now (NR8).** READABLE of a channel end is up exactly while the queue holds a message no read holds or has out
(`takeable`: the queued messages less the held ones, kept with the queue and never a walk), so a reader that waited on READABLE is never answered SHOULD_WAIT: while the only queued message is
held, READABLE is down, and the second reader sleeps until the put-back of that message (which raises READABLE and asserts it: the end's waiters and EDGE
bindings are told, and the `channel_call`s waiting for its number are woken) or until another message arrives. PEER_CLOSED is up exactly while the peer is closed **and either a message is takeable or none is held or out
with a read** (a held one, `Message::held`, or one taken out by a one-section read, `Shared::lent`, IPF1): a read that finds nothing else while one is held or out answers **SHOULD_WAIT**, not
PEER_CLOSED (the message may come back: OSP4 part 3, review M5), and a waiter on PEER_CLOSED is not told early. While a message is takeable PEER_CLOSED stays up (a woken reader takes it), so it does not flicker with each read of a draining end; the last message taken for good raises PEER_CLOSED, and
an EDGE binding of it reports that rise once; a put-back raises READABLE. The take that holds the last takeable message
(or the first held on a closed peer's end) and the commit, the put-back and the end of a one-section read each settle the end in their own take, so the stored word follows the state at every step. A
`channel_call` whose reply another read of the caller's end holds waits for it (its reply is not there to take until that read puts it back), and
its reply half never answers SHOULD_WAIT: nothing to take before the deadline is waited for again (review M1, m4), except by a caller whose
process is killed or ending, whose call ends at once with TIMED_OUT (re-review A1). A socket end's READABLE is `buf` not empty and a read claims bytes without taking them from
`buf` until its commit (which starts again if another read took them first), so there is no state of a socket that READABLE counts and a read cannot take.

### channel_reply(channel, reply_id, bytes, nbytes, handles, nhandles) -> status

(CALL2, OD421.) Answers the `channel_call` whose request `channel_read` returned `reply_id` for: the message (a `channel_write`'s bytes and handles, with its checks, limits and copies) is staged **in the call's record** on the peer end, never in any queue, and the caller is woken in the same take of the pair's locks. The lend of the caller's priority to this thread (DC1) for that call ends when the call returns.
Rights: WRITE on `channel`; TRANSFER on each listed handle. Blocking: never. Work: as `channel_write`.
Errors, in order: those of `channel_write` for the message (TOO_BIG, BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED, NOT_SUPPORTED, INVALID_ARGS, PEER_CLOSED when the peer end is gone), then QUOTA and NO_MEMORY (nothing staged, the handles back in the table; the reply is charged as queued data to the caller's end's job and the system's budget), then **CALLER_GONE** (-17): the call is not live, because it ended (timed out, was interrupted, its caller was killed or exited, its reply buffer was too small), because `reply_id` names no call this end read, or because the call was answered already. On CALLER_GONE the message's **handles are closed**: they have left the sender's table, the caller never gets them, and the objects' other holders see the end of this grant (the peer end of a channel sent in it is told PEER_CLOSED); nothing is queued anywhere and nothing wakes. The lookup of the call is O(log n) in the caller's calls.
Tests: `ksys/tests/ipc_calls.rs` (`channel_reply_names_its_call_by_id_and_orders_its_errors`), `kcore/tests/call_records.rs`, `a_reply_never_enters_the_callers_queue`, `a_killed_caller_leaves_nothing_queued`, `channel_call_times_out_but_the_request_was_sent`, `a_plain_message_with_a_txid_wakes_no_call` in `init`.

### channel_call (planned, S3b)

`channel_write` then wait for the call's reply (staged in the call's record by `channel_reply`), in one call. The
point of a distinct call is priority donation (OS-ARCHITECTURE 5.3): the thread that reads the
request is lent the caller's effective priority while the caller is in the call (INVARIANTS DC1).

## Events

### event_create(job) -> status, handle

An object with 8 user signals. Rights: DUPLICATE, TRANSFER, SIGNAL, WAIT. `job` is a job handle with MANAGE, or 0 for the caller's own job: the job whose limits the object is charged to (AC4, P5).
Errors, in order: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED (`job` without MANAGE, or events denied by a creation policy); QUOTA (table full, or the named job at its object or kernel-byte limit); NO_MEMORY (`MAX_OBJECTS` reached, or no memory). Tests: `event_basics`.

### event_signal(event, clear_mask, set_mask) -> status

Clears then sets user signal bits.
Rights: SIGNAL. Errors: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED; INVALID_ARGS (a mask has
a bit outside the user signals).
Tests: `event_basics`, `event_model`.

## Timers (OF1, OD267)

A **timer** is a kernel object that fires at a deadline on the monotonic clock (or, OF2, on a thread's or a process's CPU clock) and, if it has a period, again every period. Firing is a **level signal**: `SIGNALED` (`abi::signals::SIGNALED`, bit 12; a timer's own, as the pressure levels are the pressure object's) goes up at the first expiry and stays up until `timer_take`, `timer_set` or `timer_cancel`. It is waited for with `object_wait` and bound to a port with `port_bind` like any other signal (a port packet carries the observed signals), so a thread can wait for a deadline and for messages at once. Time is nanoseconds on the `clock_get` clock; a deadline is **absolute**, as every deadline of the ABI.

*Expiry.* A timer fires on the hart that last set it, or that last took it while it was periodic and armed (`timer_take` re-homes it to the caller's hart, which re-arms its hardware timer), from that hart's timer interrupt, at its deadline or at the next interrupt after it, and **at the latest at the deadline plus its slack** (the thread's timer slack, SCHED-SMP-SPEC 4.11, is the slack a new timer starts with; `timer_set` may give another): the same rule as a sleeping thread's wake, so timers and sleepers coalesce on the one interrupt. A deadline that has already passed when `timer_set` runs fires in the call. A periodic timer fires once and does not fire again while it is signalled: the periods that pass meanwhile are **counted, not queued** (an expiry is one signal and one count, never a backlog): `timer_take` returns `floor((now - deadline) / period) + 1`, saturating at `u64::MAX`, and moves the deadline to the next period not yet passed (so the periods stay on their grid, however late the take is). At most 16 timers expire in one interrupt (KW1: the rest stay due and the hart's next interrupt is armed at once). A hart that goes offline (`hart_set_online`) hands its timers to an online hart, which fires them from then on.

*Charge.* A timer is an object of the job `timer_create` names, charged like any other (QUOTA on the job's object limit, kernel-byte limit or handle table) plus its record in the timer queues (`kcore::timer::record_bytes`, in the kernel-byte charge), which includes its three places in the list of timers armed on CPU clocks (`kcore::timer::cpu_list_bytes`, a few hundred bytes, paid whether the timer is ever armed on a CPU clock or not): the CPU timers a job can arm are bounded by its kernel bytes, and the machine's by the objects backstop, with no count of the system's (KLIM2, OD407 (2)). The queues' room is reserved at the call, so no call after `timer_create`, an expiry included, can fail for want of memory; the one call that can is a `timer_set` on a CPU clock, which makes the room for its place in the list (NO_MEMORY). The handle carries DUPLICATE, TRANSFER, WAIT, INSPECT and **SET** (a per-kind right, `abi::rights::TimerRights::SET`: `timer_set`, `timer_cancel` and `timer_take`). A timer ends with its last handle: it is then in no queue and never fires (INVARIANTS TM1).

### timer_create(job) -> status, handle

A timer, disarmed and not signalled, whose slack is the calling thread's. `job` is a job handle with MANAGE, or 0 for the caller's own job: the job whose limits the object is charged to (AC4, P5).
Errors, in order: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED (`job` without MANAGE, or timers denied by a creation policy); QUOTA (table full, or the named job at its object or kernel-byte limit); NO_MEMORY (`MAX_OBJECTS` reached, or no memory for the timer's room in the queues). A refused create changes nothing. Tests: the timer rows of `every_creating_call_names_its_payer`, `a_job_policy_denies_a_kind_to_the_job_and_below`, `creating_calls_at_a_job_limit_are_quota` and `counters_refuse_at_their_end` (suite), `a_timer_is_charged_to_its_job_with_its_queue_record`, `cpu_timers_are_limited_by_the_jobs_memory` (suite), `creation_is_charged_and_destruction_credits_it` (`kcore/tests/timer_model.rs`), `timer_create_is_quota_at_the_jobs_kernel_bytes` (`kcore/tests/cpu_clock_model.rs`). When both fail, NO_MEMORY for the queue room (checked first, before anything is charged) is reported ahead of QUOTA.

### timer_set(timer, ptr, size) -> status

Arms the timer from a **versioned record** (the rule of "Versioned records": `size` 40 to 4096, a longer record has a zero tail; the version 1 record of OF1 had five words and is read as a version 2 record whose `subject` is 0) of six little-endian `u64` words (`abi::timer`, 48 bytes): `clock` (`CLOCK_MONOTONIC` 0, `CLOCK_THREAD_CPU` 1 or `CLOCK_PROCESS_CPU` 2; any other value is INVALID_ARGS), `deadline` (absolute, ns, on the clock: see "CPU clocks"), `period` (ns; 0 one-shot; a period is not limited: a short one is a count, not a load, below), `slack` (ns, **with no maximum** (Linux's rule, T363, OD406): the timer fires at its deadline or at the next interrupt its hart takes for another reason after it, and in any case by the deadline plus the slack, a sum that saturates, so a slack near `u64::MAX - 1` means "at the next interrupt of the hart, or effectively never", which the program asked for; slacks coalesce per hart only, timers homed on different harts do not share an interrupt however large their slack; `abi::timer::SLACK_KEEP`, `u64::MAX`, keeps the timer's slack, so the largest a timer can be given is `u64::MAX - 1`; a CPU clock has no slack, see below) and `flags` (none yet: any bit is INVALID_ARGS), then `subject` (a handle to the thread, for clock 1, or the process, for clock 2, with INSPECT; **0 on the monotonic clock**: any other value there is INVALID_ARGS). A deadline of `u64::MAX` is *never*: the timer is disarmed (its signal and count cleared; the record's period and slack are taken as for any set; a CPU clock's subject is still checked). It **replaces** any earlier arming and clears the signal and the count, so a set is a clean start. A deadline of 0 or in the past fires in the call: `SIGNALED` is up when it returns.
Rights: SET. Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (the timer handle); then the record (a size under 40 or over 4096, or a bad pointer: INVALID_ARGS; a non-zero byte past the 48: NOT_SUPPORTED), then `flags`, `clock` and a subject on the monotonic clock: INVALID_ARGS; then, on a CPU clock, the subject handle: BAD_HANDLE (none: 0 is no handle), WRONG_TYPE (not a thread for clock 1, not a process for clock 2), ACCESS_DENIED (no INSPECT), NO_MEMORY (the process has no CPU clock record: more than `kcore::cpuclock::MAX_PROC_CLOCKS`, 2^22, processes exist); then NO_MEMORY (the room for the timer's place in the subject's bucket of the CPU list could not be made: a timer's places are paid for at `timer_create`, so no count refuses the call). A refused call changes nothing.
Tests: `timer_fires_after_its_deadline`, `a_periodic_timer_counts_missed_expiries`, `timer_set_errors`, `a_cpu_timer_fires_after_the_cpu_time_not_the_wall_time`, `a_process_cpu_timer_counts_all_its_threads`, `a_suspended_threads_cpu_timer_waits_for_it`, `a_cpu_timer_fires_once_when_its_subject_ends`, `a_periodic_cpu_timer_counts_periods_of_cpu_time`, `a_thread_cpu_timer_fires_when_its_process_is_killed`, `cpu_timers_are_limited_by_the_jobs_memory` (suite); `kcore/tests/timer_model.rs`, `kcore/tests/cpu_clock_model.rs`; the kernel-only boot's `cpu_timers_are_late_by_no_more_than_the_interrupt_latency`.

#### CPU clocks (OF2, OD268)

`CLOCK_THREAD_CPU` runs while the subject thread runs, and `CLOCK_PROCESS_CPU` while any thread of the subject process runs, at the rate of the threads that run at once: the clock **is** the subject's `cpu_ns` of `object_get_info` (the THREAD and PROCESS topics), nothing else (a process's `cpu_ns` is the total of its clock, which counts every thread it has had since it was made, whether or not the thread ended before the process had an object; a process with no clock record reports the sum of its object's and its live threads', as before). A **suspended** thread or process, a blocked thread and one that waits for a hart run nothing, so they accrue nothing and their timers wait (`thread_suspend` and `process_suspend` are covered: a stopped subject is not running). A **deadline is absolute CPU time of the subject** (what `cpu_ns` shows now, plus the CPU time to wait for; a reading and an addition, and the timer is the same set whenever it is made), not a time to wait: a timer set for a time the subject's clock has already passed fires in the call, as on the monotonic clock. `period` repeats on the subject's clock: it is counted at `timer_take`, exactly as for the monotonic clock, in CPU time, so a periodic CPU timer is the profiling timer (`ITIMER_PROF`); `timer_take` and the TIMER topic read the clock's reading as the time.

*Arming.* Tickless (OD131): nothing is armed for a subject no timer waits on, and the scheduler pays **one flag test per switch** for a thread that has no CPU timer and no process clock (a thread of a thread of a process also adds the time it ran to its process's record, one atomic add on every charge, relaxed while no process clock has an alarm and sequentially consistent with a fence while one has: more than a flag test, and the exact total of an absolute process clock needs it; OD268 (10) measures it). A subject with a timer has its alarm, the earliest deadline of its timers, in the scheduler; the hart that runs the thread arms its hardware timer for the earlier of its own next event and the time the alarm will be reached (for a thread, its remaining CPU time; for a process, the remaining CPU time divided by the number of its threads running at once, rounded up, never fewer than one, so the arming is never later than the deadline and, when a thread of the process stops, it is early at most: the interrupt re-arms for what is left). A charge that finds the clock at its alarm raises the hart's flag, and the timer interrupt that follows fires every timer on a CPU clock whose deadline has been reached, at most 16 in one interrupt (KW1: a full batch leaves the rest due and the hart's next interrupt is armed at once). Nothing allocates: the records are made at boot (a record per process, `ClockTable`, and the list of armed CPU timers, both bounded: 1024 and 256) and at `timer_create`.

*Lateness.* **A CPU timer never fires before its deadline and fires within one timer-interrupt latency after it, plus one `MIN_STEP` (20 us) for a process timer** (the hardware timer is set for the CPU time's instant and the first interrupt at or after it is the fire; a CPU clock has no slack, `slack` is read and kept but not applied to it). For a thread that is the whole bound. A process timer is armed for the time left divided, rounded up, by the threads running it (at most the harts online) and floored at `MIN_STEP`, so that the interrupts that close in on the deadline are finite; while any process clock has an alarm, arming and every timer interrupt bring every hart's accounts up to date, so a thread that started on another hart after the arming is counted at the next interrupt and the timer is not late by what it ran. A timer armed from another hart than the subject's adds the IPI that tells the subject's hart. The kernel-only boot at four harts measures it (`cpu_timers_are_late_by_no_more_than_the_interrupt_latency`: 4 ms for a thread and for a process, with the timer interrupt's latency under the emulator far below that).

*When the subject ends* (a thread exits or is killed, a process ends: the subject is gone; also a thread whose id was reaped or a process whose clock record was reused before the set): every timer on it **fires once, now**, whether or not its deadline was reached, its signal goes up, its count is 1, and it is **disarmed**: a periodic timer gets no more periods. A timer set on a subject that has already ended fires in the call, the same way. Nothing is an error: a timer holds no reference to its subject, so it does not keep a thread or process object alive, and the handle that named the subject may be closed at once. (The rule POSIX `timer_create` needs for a thread that has gone, ENOENT, is the library's to give: a thread that has ended is `object_get_info`'s state ENDED.)

### timer_cancel(timer) -> status

Disarms the timer and clears the signal and the count. A timer that was never armed, or is already cancelled, is unchanged: not an error. A cancel that returns means the timer will not fire until it is set again (an expiry that runs after it finds it disarmed).
Rights: SET. Errors: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED. Tests: `timer_fires_after_its_deadline` (a cancel clears and nothing fires), `a_closed_timer_never_fires`, `a_process_that_ends_with_armed_timers_leaves_nothing` (suite); `kcore/tests/timer_concurrency.rs` (expiry against cancel and close, under shuttle).

### timer_take(timer) -> status, expirations

Returns the expirations since the last `timer_set` or `timer_take` (0 if none) and clears them: the signal goes down in the same step. For a periodic timer the count includes the periods that passed while it was signalled (above) and the deadline moves past them; a one-shot returns 1 and stays disarmed. Never blocks.
Rights: SET. Errors: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED. Tests: `a_periodic_timer_counts_missed_expiries` (suite), `a_periodic_count_is_exact_and_saturates` (`kcore/tests/timer_model.rs`).

## Object lifetime

Every handle and every in-flight message entry holds one reference to its object. When
the last reference goes, the object is destroyed: a channel endpoint's queued messages
are dropped (their handles released in turn, iteratively, so nesting depth is no
problem), and its peer gets PEER_CLOSED. A **cycle** (two endpoints each queued in the
other's channel, with no handle to either) cannot be freed by counting; the kernel
reclaims such garbage by reachability from every process's handle table, in passes run
**by the collector thread, never by a system call or a process exit** (KSC6, OD297 layer 4,
OD301). A creating call (`channel_create`, `event_create`, `socket_create`, `port_create`,
`interrupt_create`, `timer_create`) that finds the object count past the threshold of the last
pass (`max(live * 2, SWEEP_MIN)` at its end, kept below the cap, OD37) only **asks**: it sets a flag in
the section that created and wakes the thread; it runs no sweep work. A process end that
dropped references asks for a pass that began after its drain and returns (a pass that began
after the drain covers it; many ends at once share the passes that begin after their drains,
T265/T278), so what a cycle held is freed after the process is gone, which garbage allows. The thread runs
one slice of a pass in a critical section and passes a preemption point before the next
(KW1; a slice is 256 slots, marked objects or roots); a pass never restarts because the
graph changed (the barrier marks what moves, and what became garbage meanwhile is the next
pass's); garbage stays within a constant factor of the live set. A reference counted away
by the pass's own freeing returns to survivors, so they are freed correctly.

**A creating call short of room** (a registry or job object count at its limit, the kernel
bytes of the object, not a full handle table) wakes the collector and **waits for the
collection to have had its chance**: each round it begins the pass if none runs or runs one
slice of the running one, at its own priority, and is made again by the kernel after a
preemption point (the pattern of the fence's restart, OD284; the call has changed nothing
meanwhile; the decision to wait is made in the section that refused it). It answers QUOTA or
NO_MEMORY when a pass that **began after its shortage** has ended and freed nothing, or when
nothing was dropped since a pass began, or after two such passes whose retries failed again
(other threads that take every slot a pass frees do not hold a refusal for ever), or when a
pass ended unfinished for want of memory, or when the shortage is of a kind no pass cures (a
full handle table is answered at once). Garbage that existed at the shortage is therefore
never left in the registry by a refusal that a pass could have cured, other than through those
bounds, and the work a refusal waits for is its own. A call with room does no sweep work at all.
The collector runs at a background priority and is **lifted above the ordinary threads while
garbage has outrun the passes** (the count is half as much again as the threshold the last pass
left, until a pass ends), so a busy system cannot starve the collection that bounds the garbage.
**Memory pressure is a trigger too** (SFU7, OD306): at the levels memd reads (`kcore::pressure`, no
frame-count threshold of its own), LOW asks for a pass and CRITICAL asks and lifts the collector as well, in
the section of a call or the end of the section that sees the level (once per change of level, and by every
object call while the level stays), and only when an event came after the latest pass began (something
for a pass to free): a heavy object (a VMO with frames, held by a cycle) lingers on a CPU-saturated machine
with few objects no longer than the machine's headroom.
The other calls that may be refused for want of room (`vmo_create`, `process_create`,
`thread_spawn`, `job_create`, a channel write against the queue meter) **are answered at once and wait
for nothing** (no new wait, no pass or slice run by the call, no lock taken for it), but on a refusal
(QUOTA or NO_MEMORY) they **ask for a pass and lift the collector, in the section that refused the call**
(the wanted flag is set there and the thread is woken after the section), when garbage may exist. So
**QUOTA or NO_MEMORY from those five calls can be transient: a retry after a collection may
succeed** (garbage that held the room was freed); a caller that wants the room retries (a sleep or a
yield between tries; the collector runs at its background priority, or lifted). A refusal with nothing to
collect (no garbage-making event since the latest pass began) stands and asks for nothing, so a caller
that is refused over and over does not keep the collector running. The six creating calls above are
different: they wait for the pass themselves.

Tests: `cycles_are_swept`, `a_sweep_gives_back_the_references_doomed_objects_held`,
`a_process_cannot_grow_kernel_memory_by_making_cycles`, `random_channels_agree_with_the_model`.

## Index

| Call | Status |
|---|---|
| handle_close, handle_duplicate, handle_replace | specified (S3a); implemented in S3b |
| channel_create, channel_write, channel_read | specified (S3a); implemented in S3b |
| channel_set_capacity | specified and implemented (KLIM6) |
| event_create, event_signal | specified (S3a); implemented in S3b |
| timer_create, timer_set, timer_cancel, timer_take | specified and implemented (OF1) |
| channel_call | specified (S3c-1) |
| object_wait (wait on a signal with a deadline) | specified (S3c-1) |
| port_create, port_bind, port_unbind, port_wait | specified (S3c-3) |
| debug_write, process_exit, thread_yield, clock_get, object_signals | specified (S3b numbers above); implemented in S3b |
| vmo_create, vmo_read, vmo_write | specified (S3c-2a) |
| vmo_set_size, vmo_create_child | specified and implemented (MM6, MM8) |
| process_clone_region | specified and implemented (MM8) |
| process_clone_handles | specified and implemented (T315, OD235 Q5 (b)) |
| process_map, process_unmap, process_protect, process_map_info | specified (S3c-2a, MM7); `process_map_info`'s versioned record with the koid, flags and committed pages, and ANYWHERE's gap from the main stack (T208, ABI 21) |
| process_sync_icache | specified and implemented (T208, ABI 21) |
| process_create, process_self, process_start, process_kill | specified (S3c-2a) |
| process_suspend, process_resume | specified and implemented (SIG2) |
| thread_spawn, thread_exit | specified (S3c-2b); `thread_spawn` takes a versioned record (AC3) |
| job_create, job_set_limits, job_kill | specified and implemented (S4.5) |
| object_get_info | specified and implemented (AC5): replaces `object_info`, `vmo_get_size`, `process_info`, `thread_info`, `job_info` and `thread_get_sched` |
| object_set_name, the NAME topic | specified and implemented (OF6, ABI 20.1) |
| socket_create, socket_write, socket_read | specified (S3c-3) |
| socket_shutdown | specified and implemented (tidy-up, T17) |
| vmo_create_physical | specified and implemented (S6a) |
| interrupt_create, interrupt_ack | specified and implemented (S6a-2) |
| vmo_create_dma_in, iodomain_create, iodomain_map, iodomain_unmap, iodomain_destroy, iodomain_fault_read | specified and implemented (IOMMU6) |
| iodomain_grant_vector, interrupt_deliver_here | specified and implemented (IOMMU7) |
| resource_dtb | specified and implemented (S6c) |
| memory_pressure_create | specified and implemented (T320, OD236 (4)) |
| resource_swap, job_set_nonpaged | specified and implemented (T323, OD253) |
| swap_attach, swap_done | specified and implemented (T324, OD254) |
| system_set_placement | specified and implemented (PM4) |
| hart_set_online, hart_info | specified and implemented (PM1) |
| system_suspend | specified; the firmware path is not built (PM3, T229): always NOT_SUPPORTED |
| futex_wait, futex_wake | specified and implemented (S7b); the flags word, SHARED, BITSET and `futex_requeue` (OF4, ABI 20) |

## Planned changes (SCHED-SMP-SPEC.md; **none of this is implemented**)

These calls and amendments are specified, not built. A call here answers BAD_SYSCALL until the task that adds it has
merged (task 8 for the priority calls, 9 for `thread_spawn`, 22 and 23 for donation and the PI futex, 26 for
`thread_interrupt`); the reserved numbers are in `SCHED-SMP-SPEC.md` section 5. The time unit of every deadline and of
`clock_get` changes from 1 ms ticks to nanoseconds in one flag-day change (task 6).

**Limits** (will replace the thread sentence): "`MAX_REGIONS` 65,530 per address space; live threads are limited by the
job's thread and page limits, with a system-wide backstop of `RAM_SIZE / 64 KiB` (4096)."

**Copying** (will be added): "A copy of more than 16 KiB is done in sections. If another thread of the same process unmaps the
destination buffer of a read while the read is copying, the read fails with INVALID_ARGS and the message or bytes stay queued (OD161: a read
takes nothing until its copy has succeeded)."

### thread_spawn(process, args, size) -> status, handle, tid

**QUOTA or NO_MEMORY from this call can be transient** (SFU7, OD306): the refusal is answered at once, asks the collector for a pass in the section that refused it, and a retry after a collection may succeed ("Object lifetime").

Create and start a thread in a running process, with its stack. `args` and `size` are a versioned `(ptr, size)` record ("Versioned records", AC3), 56 bytes in its first and only version, `abi::spawn::ARGS_BYTES` (the reserved word at offset 56 is gone; a longer record is read with a zero tail), little endian:

| offset | field |
|---|---|
| 0 | `u64` entry |
| 8 | `u64` argument (the thread's `a0`) |
| 16 | `u64` `tp` value (opaque to the kernel) |
| 24 | `u64` stack bytes (0: 256 KiB; rounded up to a page; no maximum but the stack arena's size: more than that is NO_MEMORY (KLIM4); the charge is the job's, QUOTA when it refuses) |
| 32 | `u64` guard bytes (0: one page; rounded up to a page) |
| 40 | `u32` priority (0: the creator's base priority, clamped to the new thread's job) |
| 44 | `u32` flags: bit 0 round robin; bit 1 detached (no handle is returned); bit 2 caller stack (use offset 48, provision nothing); bit 3 SUSPENDED (EX1: the thread exists, with its registers as below, but does not run until `thread_resume`; with detached it is INVALID_ARGS, since nothing could resume it) |
| 48 | `u64` stack pointer (caller stack only; otherwise 0) |

The thread starts at `entry` with `sp` at the top of its stack, `a0` the argument, `a1` its tid, `a2` the base of the
process's system library (AB7), `tp` as given, every other general register zero (`thread_spawn_starts_with_the_documented_state` reads all 31
at the first instruction). A kernel-provisioned stack is mapped in the process's stack arena, is charged to the process's
job as it is touched, and is unmapped and freed when the thread has ended. Rights: THREADS on `process`. Errors, in
order: INVALID_ARGS (`size` below 56 or above 4096, or a bad `args` pointer); NOT_SUPPORTED (a non-zero byte past the 56); BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (no THREADS; or the priority asked is
above the job's maximum); BAD_STATE (the process is not running); INVALID_ARGS (entry not executable; sizes out of
range; reserved flag bits set; a caller stack pointer not 16-aligned or outside user memory); ACCESS_DENIED (a creation policy of the target process's job, or one above it, that denies threads; after the argument checks, before anything is charged); QUOTA (a job
limit: threads, pages, regions, objects, kernel bytes, which include the new thread's exception room when its process is covered by an exception channel, see the exception calls; the caller's handle table); NO_MEMORY (the system backstop; no room in the stack arena; no memory); a stack of more than 128 MiB whose page tables a sibling frees while they are built is not refused for it: see below.
**NO_MEMORY may come first** (OD184, owner 2026-11-29): the kernel reserves the new thread's kernel stack and checks the thread-id headroom before it reads `args` or looks at the handle, so that a refusal changes nothing; under exhaustion a call that also has an argument or handle error may report NO_MEMORY instead. The order above holds among the other errors.
On error nothing changes. Locks: legacy until task 19.

**Built (task 9).** `a1` of the reply is the handle (0 for a detached thread), `a2` the tid. The stack arena is
`0x30_0000_0000` to `0x38_0000_0000`, and its regions are the kernel's (`process_map` at a fixed address there and `process_unmap` of
anything there are INVALID_ARGS, OD157 (1)); the kernel looks for the lowest gap that holds the guard, the stack and a guard above it at or after
a per-process hint (just above the last stack it gave), wrapping once, that also leaves every live spawned stack's **own** guard clear below and
above it (a stack that asked for a small guard never sits inside a neighbour's larger one: T83 (8), `ksys/tests/spawn_calls.rs`), and maps an anonymous VMO (charged to the
target's job whole, the stack's page tables charged and built exactly as `process_map` does it: in slices of 64 tables, each a section of its own with the switch point between, when the stack is longer than 128 MiB (the tables are built before the call's own section, a sibling that freed a table in the stack's range makes the call build the tables that went again, only those (the space remembers the ranges of its latest 8 frees; if more than 8 came meanwhile the call builds from the start), and one that took the place or rewrote the record makes it plan again, with no bound on the rounds and no RETRY, T372: each round follows another thread's progress and costs one slice and a check of at most 8 records; a refusal or a kill part way gives back what was built; the total is the stack's own size, at most 256 slices) and in the call's one section otherwise; `thread_exit` frees the stack the same way, its mappings 64 entries and its tables 64 tables a section, before the thread leaves its process) read-write above the
guard. A priority above the job's maximum is ACCESS_DENIED, one above 63 is INVALID_ARGS. When the thread ends the
region is unmapped, the translations of the other harts that ran the process are shot down and the VMO is freed before the frames can be reused; a
whole-process exit leaves the stacks to the teardown. `MAX_USER_THREADS` (4096) still applies. **A joinable thread holds a handle** in the
caller's table for as long as nobody closes it, so the joinable threads a process can hold are bounded by its handle table: at most
`kcore::handle::MAX_SLOTS` (2^24 - 1) handles, less the ones it holds for anything else, and in practice by its job's kernel bytes, which pay
for the table's growth (detached threads take no handle; the job's thread limit and the system backstop bound all threads). This is the design
(OD157 (2)): there is no separate limit on joinable threads. Tests: `thread_spawn_*`, `the_spawn_record_is_a_versioned_ptr_size_record` (`ksys/tests/spawn_calls.rs`), `versioned_records_accept_short_and_refuse_unknown_tails` (suite),
`two_thousand_threads_live`, `ten_thousand_threads_leak_nothing`, `find_gap_agrees_with_a_scan` (host).

### thread_set_sched(thread, priority, flags, slack) -> status

Set a thread's base priority (1 to 63), flags (bit 0, `abi::sched_flags::ROUND_ROBIN`: round robin within its level; bit 1, `SLACK`: set the timer slack; other bits reserved, zero)
and, with `SLACK`, its timer slack. `thread` 0 names the caller. Rights: MANAGE on the handle (none for 0). Errors: BAD_HANDLE; WRONG_TYPE;
ACCESS_DENIED (no MANAGE; or `priority` above the thread's job's `max_prio`); INVALID_ARGS (priority above 63, reserved flags; the slack rules below);
BAD_STATE (the thread has ended). The effective priority may be higher while other threads donate. **The slack (ABI 25.6, T363, OD406):** with `SLACK` set, `a3` (`slack`) is the thread's new
timer slack in nanoseconds, applied from its next sleep, and has **no maximum** (a thread asks for 100 ms to save power, or an hour); `a3` is read only with `SLACK`. `u64::MAX` is INVALID_ARGS (the "keep" sentinel of
`timer_set`; a thread's slack has no "keep"), and **0 sets the slack the thread was made with** (its creator's at creation, 50 us for a thread the kernel made), as Linux's `PR_SET_TIMERSLACK` of 0 does. A thread in the real-time band sleeps with
a slack of 0 whatever it has set. **Priority 0 is allowed only with `SLACK`**: it keeps the thread's base priority and its round-robin bit, so a program sets its slack alone; priority 0 without `SLACK`, or
with `ROUND_ROBIN` (with or without `SLACK`), is INVALID_ARGS. The slack is set on the thread's home hart's run-queue lock, the lock the priority change takes: no other. A thread made by another
(`thread_spawn`, `process_start`) has its creator's slack as it is when the call is made; a thread the kernel makes has the default. `prctl(PR_SET_TIMERSLACK, ns)` of the C library is this call with priority 0, and
`prctl(PR_GET_TIMERSLACK)` reads the THREAD topic's `timer_slack`. Tests: `a_thread_may_have_any_slack_and_a_child_has_its_creators` (`kcore/tests/timer_queue.rs`), `thread_target_and_set_sched_rows` (`ksys/tests/proc_calls.rs`), `timer_slack_is_not_capped` (suite), the "timer slack" section of the C transcript.

### thread_suspend(thread) / thread_resume(thread) -> status

**Reserved.** Validate the handle (MANAGE) and answer NOT_SUPPORTED.

### thread_suspend(thread) -> status, thread_resume(thread) -> status

(EX1, KERNEL-V1-SPEC 3.6.) A thread has a **suspend count**. `thread_suspend` (MANAGE) raises it and returns at once: the thread stops at its next return to user mode (a thread running user code on another hart is reached by the same inter-hart interrupt a kill uses), or where it is if it is **blocked in a call** (a thread that enters a blocking call after the suspend stops there too). SUSPENDED is raised by the thread when it reaches its stop point; a thread blocked in a call is woken to reach it, and its call is not ended by that. A thread whose count is above 0 never returns to user mode: it parks as it would return. When it has stopped its object raises the signal **SUSPENDED** (bit 7; waitable; a level: it falls when the count returns to 0; never set with TERMINATED). `thread_resume` (MANAGE) lowers the count; at 0 the thread runs again (a parked one is woken, one still inside its call just goes on). A thread may suspend itself (it parks as the call returns). Suspending is independent of `process_suspend`. The count is at most 2^20 (NO_MEMORY beyond). Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED (MANAGE); BAD_STATE (the thread has ended; for `thread_resume` also: its count is 0). A kill of a process ends a parked thread as it does any other. Tests: `thread_suspend_stops_a_thread_and_its_registers_can_be_read_and_written`, `suspend_and_state_calls_check_their_arguments_and_rights`, `kcore/tests/suspend_model.rs` (the count against a model: no lost wake, the signal exactly when stopped; mutation-checked).

### process_exception_channel(process) -> channel, job_exception_channel(job) -> channel, exception_resume(exception, how) -> status

(EX2, KERNEL-V1-SPEC 3.6.) A fault the kernel cannot resolve (a page fault it refuses, an illegal instruction, a breakpoint, a misaligned or refused access: `abi::arch::fault`) no longer ends the process at once if someone has asked to handle it. `process_exception_channel` (EXCEPTION on the process) and `job_exception_channel` (MANAGE on the job) return the user end of a new channel; the kernel keeps the other. A second call while the first channel's user end is open, or while another install on the same object is still running, is BAD_STATE; one whose user end has closed replaces it. When a thread takes such a fault the kernel **stops the thread** (it is in the exception state: stopped, SUSPENDED raised, `thread_read_state` and `thread_write_state` allowed) and offers the exception to the process's channel; if there is none, its user end is closed, or the write fails (no room, the job's object limit), to the process's job's channel, then each ancestor job's. With none, the process ends as it always did with `-1000 - kind`. The message is 40 bytes (five little-endian words: kind, tid, pc, address, cause, where cause is the architecture's raw cause: on RISC-V 12, 13 or 15 for a page fault on a fetch, a load or a store) with two handles: the thread (INSPECT, MANAGE, WAIT, as `thread_spawn` gives) and the **exception** object (TRANSFER, MANAGE). `exception_resume(exception, how)` (MANAGE) says what becomes of the thread (`abi::exception::`): `exception::RETRY` (1) returns it to user mode from its state, which the handler may have rewritten (the SIGSEGV pattern: fix the page with `process_protect`, then `exception::RETRY`), NEXT (2) offers it to the next level, KILL (3) ends the process with the usual code. An exception is resolved once (BAD_STATE after), and a process that has ended discards its exceptions (BAD_STATE). **Closing the last handle to an exception is NEXT.** Errors: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED; INVALID_ARGS (`how`; for `exception_resume`); BAD_STATE (an exception already resolved, or one that is no longer the thread's current one, or a process that has ended; for the channel calls a second open channel or an ended process); QUOTA (the caller's table, the target's job's object or kernel-byte limit: see the room below); NO_MEMORY (no memory). **A fault is delivered with nothing allocated and nothing charged but the message's queued bytes** (OD155 (4), T257): every thread a channel covers (the process's own threads, or every thread of every process in the job and below it) holds an **exception room**, paid when it becomes covered and deepened when another level covers it: for each level that covers it one exception object (charged to the thread's job as any object is, its count and its body; the job's creation policy must allow channels, else the call is ACCESS_DENIED with nothing changed, AC4) and the room for one message (its 40 bytes and its two handle entries, `ksys::exception::SLOT_BYTES` of kernel bytes), and once a kernel reference to the thread's object and the room's record (`ksys::exception::ROOM_BYTES`), and the channel's user end keeps room for a full queue of 128 messages (kernel bytes charged to the target's job with the channel, credited when that end goes). So the channel calls report QUOTA or NO_MEMORY, with nothing changed, when a thread already covered cannot be given its room, and `thread_spawn` and `process_start` do the same for a thread created in a covered process. A room is given back when its thread ends (not when the channel closes: a later channel covers the thread with it again). A delivery uses one level of the room, so a NEXT finds the next level's with nothing allocated and is never refused for want of memory; what was used is made whole again when that exception is resolved or its last handle goes, **best effort**: if that refill is refused (the job at its limit, say, while the handlers still hold the earlier exceptions), a later fault uses what is left, and a thread with nothing left (and none to be had) has its fault taken by no level, so its process ends as with no handler. A full queue or a job at its IPC-bytes limit at the receiving end is a level that does not take it too. `exception_resume` allocates nothing but that best-effort refill and is never refused for want of memory. The thread is stopped *for the exception*: `thread_resume` does not release it (BAD_STATE: its suspend count is 0) and only the exception's resolution does; a `thread_suspend` on top keeps it stopped after an `exception::RETRY` until it is resumed too. The thread handle in the message carries a reference of its own: closing it never destroys the thread's object. **A handler that takes an exception itself**, in the thread that reads the channel, is not special: the message waits and nobody reads it; the supervisor's job-level channel is the remedy. The kernel's end of a job's channel is released when its user end is closed (at that handle close or at that process's end), or when the job's object goes (no handle to the job, no process in it and no job below it with its object: nothing can fault into it any more; JBO2), and a process's own with the process; a later call after the user end closed makes a new one. `fault::PAGER` is produced by a pager failure (MM9, `pager_fail` or a pager that died): the cause is the pager's status. Tests: `a_handler_thread_can_make_a_faulting_store_succeed_and_retry`, `a_parent_handler_can_kill_a_child_that_took_an_illegal_instruction`, `next_reaches_the_job_channel_and_closing_the_handle_is_next`, `a_process_killed_with_a_pending_exception_leaks_nothing_and_a_closed_channel_is_skipped`, `a_fault_is_delivered_while_the_job_is_at_its_kernel_byte_limit` (a room made by `process_start`), `a_job_channel_outlives_the_job_handles`, `ksys/tests/exception_calls.rs` (`next_reaches_the_next_level_while_the_job_is_at_its_object_limit`, `a_job_channel_outlives_the_job_handles`), `ksys/tests/allocfail.rs` (`exception_delivered`, `exception_delivered_to_the_job`, `exception_resume_retry`, `exception_resume_next`, `exception_resume_next_to_the_job`, `exception_gone`, `thread_spawn_covered`, `job_object_destroyed_with_channel`).

### thread_read_state(thread, kind, buffer, length) -> status, thread_write_state(thread, kind, buffer, length) -> status

(HD5: `kind` 4, `CFI`, is reserved for the shadow-stack pointer and the landing-pad expectation and is NOT_SUPPORTED on both calls, before any handle is looked at: `reserved_abi_space_is_refused`.) (EX1.) Read or write the user registers of a thread that has **stopped**: SUSPENDED is up (parked at the return to user mode or blocked in a call), or it was made SUSPENDED and has not run. Rights: MANAGE on a thread handle (0, the caller itself, is BAD_STATE: it is running). `kind` and the layouts (RISC-V; `abi::thread_state`): GENERAL (1) is 32 little-endian words, x1 to x31 then pc (256 bytes); FP (2) is f0 to f31 then fcsr (264 bytes; fcsr's 8 defined bits); VECTOR (3) is vtype, vl, vstart, vcsr, then v0 to v31 of `vlenb` bytes each (`32 + 32 * vlenb` bytes; NOT_SUPPORTED on a machine without a vector unit). `length` must be exactly the layout's size (INVALID_ARGS). A thread that never used the FP or vector unit reads zeros; a write gives it the state (charged to its job's kernel bytes, QUOTA at the limit) and it runs with the unit on. A write to a thread that has run is **left for the thread to apply to its own frame when it wakes** (a read in between shows the pending value); the layout of every kind is applied before the thread runs another instruction. A write is refused (BAD_STATE) while the thread is **inside a blocking call** (a read is allowed: its user registers are as they were when it entered); a write to a GENERAL pc that is not a user address, or not 2-aligned, is INVALID_ARGS and changes nothing. Errors, in order: INVALID_ARGS (kind, length); BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED; BAD_STATE (not stopped; a write inside a blocking call; the thread itself); INVALID_ARGS (a bad buffer; the pc); QUOTA (the job's kernel bytes for a thread's first FP or vector state); NO_MEMORY (the buffer for the state or its copy, or the record of a pending write): nothing changed. Tests: `a_stopped_thread_can_be_sent_to_a_handler_and_back` (the signal-injection sequence), `a_thread_started_suspended_runs_only_after_resume_with_registers_written_first` (the `fork` child sequence), `fp_and_vector_state_round_trip_through_thread_state`.

### thread_interrupt(thread) -> status   (replaces the reserved entry at task 26)

Make the target's current blocking call, or its next one, return INTERRUPTED. Rights: MANAGE. Errors: BAD_HANDLE;
WRONG_TYPE; ACCESS_DENIED; BAD_STATE (ended). Every blocking call lists INTERRUPTED among its errors; a
`channel_call` interrupted after its request was sent leaves the request in flight, as a timeout does.

### job_set_sched(job, max_prio, rt_budget_ns, cpu_weight) -> status

Set a job's scheduling limits. Rights: SET_LIMITS. `max_prio` 1 to 63 (0 is INVALID_ARGS, OD185) and `rt_budget_ns` (per 100 ms window) must not
exceed the parent job's; `cpu_weight` 1 to 65536 (reserved for the fair class; stored). Lowering `max_prio` lowers the
base priority of every thread in the job and its descendants that is above it. Errors: BAD_HANDLE; WRONG_TYPE;
ACCESS_DENIED (no SET_LIMITS; or a value above the parent's); INVALID_ARGS. `object_get_info`'s JOB topic reads them back (`max_prio`, `rt_budget`, `cpu_weight`), with `rt_used` (RT time used this window) and
`cpu_ns` (CPU nanoseconds used by the job's subtree, the jobs that have ended included).

### futex_lock_pi(address, deadline, flags) -> status

The **64-bit** word at `address`, which must be **8-byte aligned** (any other address is INVALID_ARGS; ABI 22, OD289), holds 0 (free) or the owner's tid in bits 0-61, with bit 63 set while threads wait in the
kernel and bit 62 if an owner died holding it. A thread takes a free lock in user mode by compare-and-swap from 0 to
its tid and releases an uncontended one by compare-and-swap back to 0; it calls the kernel only when either fails.
`futex_lock_pi` returns OK when the caller owns the lock; while it waits, the owner runs at least at the caller's
effective priority. A deadline of 0 polls (TIMED_OUT if it would wait; a poll whose word keeps changing under it is TIMED_OUT too, not made again). **Built (L23).** The tid is the kernel thread id (`object_get_info`'s THREAD topic with handle 0 names the caller's); every tid fits the word: thread ids are a 64-bit counter that refuses at 2^62 - 1 (`thread_spawn` and `process_start` answer NO_MEMORY, CNT1; the NOT_SUPPORTED of a tid that did not fit is gone). The word is not a plain futex word: `futex_wait`, `futex_wake` and `futex_requeue` work on 32-bit words and no call treats one address as both. A waiter that gives up (a deadline, a kill, an interrupt) leaves the queue, and the last one to leave a futex **clears the `WAITERS` bit** of the word with one compare-and-swap, so the owner's unlock after it is the user-mode compare-and-swap (if the kernel cannot find the page then, translate-only, the bit stays and the next unlock finds no queue and writes 0). **`flags`** is 0 or SHARED (OF4; any other bit is INVALID_ARGS): a *shared* PI futex is the VMO and the offset of the word, the word must be in a **writable** mapping of a VMO whose pages are its own (ACCESS_DENIED, BAD_STATE as `futex_wake`), and its owner is a thread of **any process that maps the word writable** (the kernel reads the owner's thread id from the word, finds its process by the thread table with no lock, and asks the VMO's list of mappings, under the family's lock, whether that process maps the word writable: a lookup over its mappings of this VMO, with no look at its address space. The kernel holds the caller's address space alone, so there is no owner space to hold, no third process to recheck against, and nothing to refuse; NR7, F5), so priority is lent across processes and the owner-died bit is set, and the waiters woken with BAD_STATE, when the owner's thread or process ends holding it (the word is found through the owner's own process's writable mapping of it, or else in the VMO, a page the VMO itself owns; with neither, the next lock finds the owner gone and poisons it). Errors: INVALID_ARGS (as `futex_wait`, with `address` not 8-aligned); BAD_STATE (the word names no live thread of this process (a shared futex's: of a process that maps the word writable), and the kernel then poisons it; the lock is poisoned; the caller owns it already; or waiting would close a cycle of waiting threads: a deadlock; a waiter whose owner dies holding it, with the word poisoned, gets this too); TIMED_OUT; INTERRUPTED. **Queueing is never refused for memory** (NR10): the waiter's place is its thread's own node, and the lock's record lives in the head waiter's node (the word is resolved for writing as for any copy, which may be refused for want of memory or quota before anything is queued). **A word that other threads keep storing to is tried again inside the kernel** (NR7): a try that loses `SETTLE_TRIES` = 16 compare-and-swaps in a row to other threads' stores has changed nothing, so the call lets every lock go, passes a preemption point and makes the step again; each round follows 16 swaps lost to other threads' progress, not a spin on time, and it ends the call on a kill, on `thread_interrupt` (INTERRUPTED) or at the call's deadline (TIMED_OUT, checked before the step is made again). The call refuses nothing for it.
(A chain of waiters deeper than 8 is BAD_STATE too (the longest chain through the new edge, counted as the donation graph counts it: the donors below the waiter, the edge, and the owners above; TTB2), and so is a lock whose owner is ending: the owner is marked leaving before its futexes are settled, so a waiter that comes meanwhile is refused, not stranded; and a lock word in a page of a pager's VMO that is not there is waited for and the call made again by the kernel (NR1), so the caller never sees it. A word in a page a walk holds off is waited for and the call made again, as for any kernel copy: "Copying from and to user memory". Tests: `a_shared_pi_lock_passed_among_three_processes_never_refuses` (a third process rewrites the word with owners of two other processes by turns, which was a refusal after eight rechecks, and a lock passed among three processes with every call OK), `pi_lock_and_unlock_against_a_word_that_keeps_changing_finish_and_a_deadline_ends_the_lock` (another hart's thread keeps storing to the word: the lock ends with its deadline's TIMED_OUT, the unlock with OK or ACCESS_DENIED, and both finish once the stores stop), and in the kcore model `a_word_that_will_not_settle_ends_lock_unlock_and_poison_with_nothing_changed` (a word that changes under every compare-and-swap: `lock` and `unlock` give up after `SETTLE_TRIES` looks with nothing changed, which the kernel makes again) and `an_owner_in_a_third_process_that_maps_the_word_writable_is_accepted_with_no_recheck`.)

### futex_unlock_pi(address, flags) -> status

Hands the lock to the waiter with the best effective priority at that moment (first come among equals) or frees it. Errors:
INVALID_ARGS (a flag bit not defined, or `address` not 8-aligned or outside user memory); ACCESS_DENIED (the caller does not own it, or the word is poisoned); INTERRUPTED (a kill or `thread_interrupt` ended the call while it was trying again a word that other threads keep storing to: nothing was handed over, so call again; a record that named a dead or departed owner may have been dissolved first); a pager's page and a page a walk held off are waited for and the call made again by the kernel (NR1, T335 C), so the caller sees neither; BAD_STATE (the caller's process is gone). **A word that other threads keep storing to is tried again inside the kernel**, as for `futex_lock_pi` (NR7): after 16 lost swaps in a row the call lets every lock go, passes a preemption point and makes the step again, so it refuses nothing for it. `flags` is 0 or SHARED, as for `futex_lock_pi`; a shared unlock needs the word writable in the caller's mapping (ACCESS_DENIED) and, naming its waiters by the key, makes no check of the VMO's pages (a child made after a lock was taken does not stop the owner from releasing it).

### channel_call, priority (L22, built)

The caller lends its effective priority to the thread that reads its request, until the call ends for any reason (the
reply, a timeout, a kill, an interrupt, the peer closing), the reader answers it (`channel_reply`, `channel_reply_wait`) or that thread ends. A call's number is its thread's own counter (CALL2), so a hot call and a full-path call number the same way and none is reused. A request left queued by a call that
timed out lends nothing when it is read later. The THREAD topic of `object_get_info` shows the reader's raised effective priority.

## Planned changes (KERNEL-V1-SPEC.md, OD126 to OD141)

The v1 kernel changes this contract in the ways listed here; the entries above describe the kernel as it is and are
rewritten call by call as each change lands. Full semantics: `docs/specs/KERNEL-V1-SPEC.md` section 3.

* **The boundary moves.** Programs call the functions of the system library the kernel maps into every process
  (`sys_<name>`); syscall numbers and registers become private, and this file becomes the reference of that library.
  (Built: AB7 maps it; AB8 refuses an `ecall` from anywhere else, with an illegal-instruction exception, and a build with `ABI_SHUFFLE_SEED` renumbers every call.)
* **Handles are 64 bits** (24 slot bits, 40 generation bits); handle arrays are 8 bytes per handle. (Built: AB1.)
* **Times are nanoseconds**; `clock_get` is computed in user mode by the system library.
* **Identifiers** (koid, thread id) are 64-bit and never reused; no counter wraps.
* **Memory:** `vmo_create` by bytes with RESIZABLE, `vmo_set_size`, `vmo_decommit`, `vmo_create_child` (SNAPSHOT,
  PRIVATE), `process_map` with ANYWHERE returning the address, `process_unmap` and `process_protect` over ranges,
  `process_map_info`, `process_clone_region`, and the pager calls; `process_clone_handles` and `child_flags::WRITABLE` (ABI 5, T315).
* **Threads and exceptions:** `thread_spawn` is the only way to make a thread; it gains SUSPENDED; `thread_suspend`,
  `thread_resume`, `thread_read_state`, `thread_write_state`; `process_exception_channel`, `job_exception_channel`,
  `exception_resume`.
* **Waiting:** `port_wait_many`.
* **Harts and power** (root resource): `system_suspend`.
* **Debug calls** need a debug resource handle.
* **Limits:** the system-wide caps become backstops computed from RAM; per-process ceilings are job quotas.

## Versioning (AB9)

- `sys_abi_version()` returns the ABI version as a pair, now 27.5 (the minor is 5 since STR3: `pager_create_vmo`'s FILE flag, the header of `pager_query_dirty` for a file VMO, the cut of a file VMO a pager made and `FaultError::PastEnd`; 4 since STR7: `vmo_create_view`, NO_HOLDERS and the VMO topic's `outside`, `exec_out` and `write_out`; 3 since STR2; 2 since STR1): `a1` the major and `a2` the minor (see "ABI" above for the rule, the ELF note and the refusals). The major is 27 since no call answers RETRY and -16 is deleted (OD419, NR9; the epic's one bump, which also counts the reply-id changes of CALL2 to CALL4, OD421), and 26 was DL3's (OD423); at 25.1 the minor was 1 since KLIM9 (OD407 (9): the MACHINE topic and the JOB topic's `pages_in_force`, `pages_room` and `depth`; additive); the major is 25 since ODL2 (the lock-class numbers); it was 24 since IPF2 (OD366: `port_create`'s flags and limit); the minor was 1 at 23.1 since IPF1 (OD364: `channel_reply_wait`, additive); it was 0 at 23.0, since the major was bumped by OLF1 (two lock classes, `PROC` and `PROCS`, renumber those after them in `debug_stat` 310); it was 1 at 22.1 since WOB3 (OD311: `port_bind`'s `EDGE` flag; additive); it was 0 at 22.0, since the major was bumped by T208 (OD272: `process_map_info`'s versioned record and size, `process_sync_icache`); it was 1 at 20.1, since the display names (OF6, OD271: `object_set_name`, the NAME topic and the SET_NAME right; the minor restarts at a major: 20 since the futex flags word, OF4); it was 2 at 18.2: 1 since the timer object (OF1, OD267: `timer_create`, `timer_set`, `timer_cancel`, `timer_take`, the TIMER topic and kind, the SIGNALED signal and the TIMER bit of a creation policy), 2 since the timer record's `subject` word and the two CPU clocks (OF2, OD268). The major counts as the single number did (19 since `port_queue`, the 48-byte record of `port_wait_many` with its `record_size` argument and a channel's WRITABLE meaning room for a maximum-size message, OF3, OD266 D3, OD269; 18 since the status RETRY (-16) took SHOULD_WAIT's "try again" meanings and every call's work is bounded between preemption points (KW1: `process_clone_handles`, `vmo_create_physical` and the pager range calls have limits, `port_bind` checks the system-wide budget), AC6 and AC7, OD261; 17 since the one introspection call `object_get_info` replaced `object_info`, `vmo_get_size`, `process_info`, `thread_info`, `job_info` and `thread_get_sched`, AC5, OD260; 16 since every creating call names the job it charges (`job`, 0 the caller's own, the last argument) and a job has a creation-policy mask, a field of the limits record that makes it 13 words, AC4; 15 since the records of `job_create`, `job_set_limits`, `thread_spawn` and `process_start` are versioned `(ptr, size)` records, the region and I/O limits are fields of the limits record and `job_set_region_limit` and `job_set_io_limits` are gone, AC3; 14 since the rights are two ranges, generic and per kind, process MANAGE is split into START, MAP_INTO, THREADS, KILL, SUSPEND, EXCEPTION and CLONE_FROM, and `process_suspend` needs SUSPEND not KILL, AC2, OD257; 13 since the data page has a minor word, the call returns it and every program carries its pair in a note the loaders check, AC1b; 12 since the root job, root resource and debug resource arrive in the startup message and `job_root`, `resource_root`, `debug_root` and the two library stubs `vmo_create_dma` and `vmo_phys_addr` are gone, AC1; 11 since `swap_attach` and `swap_done`, T324, OD254; 10 since `resource_swap`, `job_set_nonpaged` and `job_info` 15, T323, OD253; 9 since `memory_pressure_create` and the pressure object's signals, T320, OD236 (4); 8 since the limits record's large-pages word and `vmo_create`'s LARGE flag, T318, OD235 (6); 7 since `process_start`'s NO_BOOTSTRAP feature bit, OD238; 6 since the RESIZE right: `vmo_set_size` and `vmo_decommit` need it, a VMO with children may grow, T326; 5 since `process_clone_handles` and `vmo_create_child`'s `WRITABLE` flag, T315; it is a word of the library's data page, read with no trap; 2 since `job_create` and `job_set_limits` read
  seven words, the seventh the kernel-bytes limit: OD213 (8), T254; 3 since `process_map` takes REPLACE and `process_map` and `process_protect` take no
  permission bits, T306; 4 since `vmo_commit` of an ordinary VMO takes a handle with WRITE and no COMMIT, OD213 (6), T307; the same change also took COMMIT away from
  every handle but a RESERVE VMO's creator's, so a DMA VMO's commit, a no-op before, is ACCESS_DENIED: a removal, which the owner decided in OD213
  (6), and which needs no number of its own). Until the freeze every PR that changes the ABI bumps the major, once (a program built for another major is refused at load, so a breaking change must say so); from the freeze a change that only adds is a minor bump (AC1b).
- **Additive only, from the freeze (FZ1).** From the freeze a released function keeps its name, its argument registers and its results; a call is added as a
  new function, a changed one is a new function beside the old, and a capability that is taken away stays as a function that returns `NOT_SUPPORTED`
  (KERNEL-V1-SPEC 3.1). Until then (owner, 2026-12-03) a call changes in place, a removed call is deleted with no stub, and numbers may be reused; each PR that
  changes the ABI bumps the version once.
- **Features are probed by calling.** A program asks whether the kernel does something by making the call and reading the status (`NOT_SUPPORTED`, `BAD_SYSCALL`
  from `sys_raw`), not by comparing versions.
- The list of the released symbols is `libsys/symbols-v1.txt`; `cargo test -p libsys` fails when one of them is missing from the built library.
