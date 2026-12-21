# IPC and VMO audit (2026-12-21)

A record, not a spec. The owner asked whether the kernel has grown too many *kinds* of VMO behind one API that behaves differently for each.
That is a question here, not a finding. This record describes what the code does, for every IPC mechanism and for VMOs in detail. It makes no recommendations: the independent
review does that (`ipc-vmo-review-2026-12-21.md`).

**Baseline.** `epic/streams` at 8c83ae4f, which contains `main` (0ff1f1c1) and the merged part of the `streams` epic. Line numbers are
to that commit. Behaviour that is only on `epic/streams` is marked **[streams]**. Planned work is in section 6.

**A note on epics.** The epic under way that changes VMOs is `streams`. The `signals` epic is planned and has not started; it changes
thread suspension and process control, and almost nothing about VMOs. Both are covered.

## 1. The mechanisms

Nineteen kinds of kernel object exist (`KObj`, `kcore/src/ipc.rs:1046`). These carry IPC:

| Mechanism | Carries | Blocks? | Who pays for what is in flight | How the end is heard | Discovering a dead peer |
|---|---|---|---|---|---|
| **Channel** | Messages: up to 64 KiB and 253 handles | `write` and `read` never do (SHOULD_WAIT) | The receiving end's job | READABLE, WRITABLE, PEER_CLOSED | PEER_CLOSED |
| **`channel_call`** | One request and one reply, matched by a kernel-issued id; the reply never enters a queue | Until the reply, the peer's close or the caller's deadline. The server runs at the caller's priority | As a channel | The call returns | PEER_CLOSED; the server hears CALLER_GONE |
| **`channel_reply_wait`** | A reply, then a port wait, in one trap | As `port_wait_many` | As a channel | - | - |
| **Socket** | A byte stream, 64 KiB per end, short writes | Never | The receiving end's job | READABLE, WRITABLE, PEER_CLOSED | PEER_CLOSED |
| **Port** | Readiness of many objects (level, ONESHOT or EDGE bindings), and 4-word user packets | `port_wait*`, to a deadline | The port's job, 32 bytes a binding | The wait returns | Through a binding on the object |
| **Event** | 8 user signal bits | No | - | `object_wait` or a port | None: an event has no peer |
| **Timer** | SIGNALED and an expiry count | No | Its job | `object_wait` or a port | - |
| **Futex** | Nothing: a wait on a word. SHARED keys on the VMO's uid and offset | To a deadline | Nothing | Wake | None, but for PI and robust words |
| **Interrupt**, device domain | INTERRUPT, DEVICE_FAULT | No | Its job | `object_wait` or a port | - |
| **Exception channel** | A fault, to a debugger or handler | The faulting thread waits | - | As a channel | - |
| **VMO** | Shared or moved memory | **It depends on the VMO** (section 3) | **It depends on the VMO** | No signal, except NO_HOLDERS on a file's maker **[streams]** | **None** |
| **Pager** | Page, writeback and grant requests to a server, on a channel | The *client* blocks, not the pager | The VMO's job, or the writer's | Requests on the pager's channel | Waiters end with PEER_CLOSED |
| **Read request** (`vmo_read_async`) | A copy out of a VMO that never blocks its caller | No | The named job | READABLE on the request | Its outcome is PEER_CLOSED |
| **Stream** **[streams]** | A cursor on a file VMO: offset, append flag, vectors | **Yes**: for the append hold, for a pager's page and for a grant | The VMO's job, or the writer's | The call returns | PEER_CLOSED |

Rules shared by all of these except VMOs, pagers and streams:

- **A call that moves data never waits for the other side.** It answers SHOULD_WAIT, and a signal bit says when to try again. (It can wait
  for a page of the caller's *own* buffer, if a pager backs that buffer.)
- **Waiting is explicit** and has the caller's own deadline: `object_wait`, `port_wait*`, `channel_call`.
- **A dead peer is a signal** (PEER_CLOSED).
- **The type of the object tells you what the call will do.**

Section 3 describes how VMOs compare. A difference is not by itself a fault: memory is not a message, and some of these rules may
not suit it.

## 2. What a VMO is in the code

There is one object, `KObj::Vmo`, and one record, `struct Vmo` (`kcore/src/aspace.rs:1226`). Its `kind` field has three values: `Plain`,
`Device` and `Dma` (`aspace.rs:1056`). These fields affect behaviour too:

| Discriminator | Set by | Sites in kcore, ksys and kernel (textual count) | In `object_get_info`? |
|---|---|---|---|
| `kind` (Plain, Device, Dma) | The creating call | 21 name Device or Dma | **No** |
| `reserve` | `vmo_create` RESERVE | 69 | Yes |
| `resizable` | `vmo_create`, `pager_create_vmo` RESIZABLE | 4 | Yes |
| `large` | `vmo_create` LARGE | 17 | Yes |
| `pager` (is it a pager's?) | `pager_create_vmo` | 34 | **No** |
| `pager_above` (does an ancestor have a pager?) | Child creation | 12 | **No** |
| `read_only` | A child of a handle without WRITE; `vmo_seal` | 19 | **No** |
| `hidden`, `had_parent`, `inherit` | A SNAPSHOT; child creation | 21 (`hidden`), 9 (`had_parent`) | **No** |
| `file` (is there a `FileRec`?) **[streams]** | The first content size; FILE | 44 | **No**: a size is made up for a VMO with none |
| FILE, which is `pager` and `file` together **[streams]** | `pager_create_vmo` FILE | 21 | **No** |
| `trap` (TRAP_DIRTY) **[streams]** | A flag with FILE | 6 | **No** |
| `writer_pays` **[streams]** | A flag with FILE | 7 | **No** |
| `granter`, `limit` (grant-limited) **[streams]** | `pager_attach_grants` | - | **No** |
| `swap_windows` | `swap_attach` | 8 | **No** |
| `code_written`, `exec_view` | Set by use, for good | - | **No** |

The counts are matches of the field's name and include declarations and comments, so read them as orders of magnitude. The topic's
`flags` word is built at `ksys/src/info.rs:266-270` and holds RESIZABLE, RESERVE and LARGE only.

So the holder of a handle cannot learn from this call whether touching the memory may block on another process.

The bytes that implement VMOs: `aspace.rs` 15,475 lines (address spaces too), `aspace/file.rs` 1,467, `aspace/payer.rs` 457,
`ksys/src/pager.rs` 3,002, `ksys/src/vmo.rs` 961.

## 3. How VMO operations behave, by kind

**How this was checked.** An agent traced it through the code. Nothing was run. **[C]** marks what the author of this record then
confirmed in the code. The rest is the trace's reading. Short paths: `A` is `kcore/src/aspace.rs`, `F` is `kcore/src/aspace/file.rs`,
and `V`, `P`, `S`, `G`, `R` are `ksys/src/{vmo,proc,stream,pager,aread}.rs`.

A *stranger* is a process of another job than the VMO's payer.

### 3.1 Reading and writing by handle

| VMO | `vmo_read` | `vmo_write` |
|---|---|---|
| Ordinary | Zeros where nothing was written | A page already paid for |
| RESERVE, page not committed | **Zeros** | **BAD_STATE** [C] (`A:9331` ff.) |
| Read-only or sealed | Works | ACCESS_DENIED |
| Pager's, page absent | **Waits for the pager** [C] | Waits, then the page is dirty |
| FILE, past the end | INVALID_ARGS | INVALID_ARGS |
| PRIVATE child of a FILE, past the end | INVALID_ARGS | **Makes a zero page** [C] (`A:9340-9348`) |
| TRAP_DIRTY | As FILE | Through a view, also waits for a grant |
| WRITER_PAYS | As FILE | The *caller's* job pays. QUOTA is possible |
| Page out on swap | Waits for the swap pager | The same |
| Device | NOT_SUPPORTED | NOT_SUPPORTED |

`vmo_read_async` never blocks its caller. On a FILE it answers OK and short at the exact content byte, where `vmo_read` works in whole
pages and answers INVALID_ARGS past them. On a PRIVATE child of a FILE the short rule does not apply (`R:339`, `R:395`).

### 3.2 Touching a mapping

| Page | Result |
|---|---|
| Ordinary, first touch | Zeros |
| RESERVE, not committed | A page fault, for a read too; the process ends if it has no handler [C] |
| The same, in a GROWSDOWN mapping | Commits 16 pages, charged to the VMO's job |
| Past the end after `vmo_set_size` shrank it | **PAGE_FAULT** [C] (`NoRegion`, `A:10988`) |
| Past the end of a FILE, or of its child | **PAGER** exception, cause INVALID_ARGS [C] (`PastEnd`, `A:11020`) |
| A pager's, absent | **Waits, with no deadline, and an interrupt does not end the wait** [C] (`kernel/src/user/pagers.rs:566`). The pager's failure or death is a PAGER exception |
| TRAP_DIRTY, a store with no grant | Waits for the grant, through the server's own mapping too |
| WRITER_PAYS, a store by a writer at its quota | PAGE_FAULT |

### 3.3 Size, pages and children

| Call | What depends on the VMO |
|---|---|
| `vmo_create`, `pager_create_vmo` | `vmo_create` rounds the size up. `pager_create_vmo` refuses an unaligned size, except with FILE, which keeps the exact bytes |
| `vmo_commit` | Needs COMMIT for RESERVE and WRITE for an ordinary VMO. Never allowed on a pager's |
| `vmo_decommit` | Needs RESIZE, even on a VMO that is not RESIZABLE. Ordinary: the charge stays. RESERVE: the charge goes back. A pager's dirty pages stay, and the answer is BAD_STATE |
| `vmo_set_size` | A shrink is BAD_STATE if the VMO has a child or (unless it is a pager's) a stranger maps it. ACCESS_DENIED on a FILE |
| `vmo_set_content_size` | A FILE's cut is allowed with children and mappings. It makes no check for strangers, where `vmo_set_size` does |
| `vmo_create_child` SNAPSHOT | NOT_SUPPORTED under a pager. BAD_STATE if any stranger maps the source |
| `vmo_create_child` PRIVATE | A live view of what the parent has not had overwritten: not a stable copy |
| `vmo_seal` | A PRIVATE child whose parent is not hidden, else NOT_SUPPORTED [C]. So forking the child makes a later seal fail |
| `iodomain_map` | DMA VMOs only |
| `pager_supply`, as the source | An ordinary VMO with no family, every page resident |
| Stream write into a RESERVE VMO | **Commits and charges the pages, with no COMMIT right** [C] (`F:743`, `reserve_ready`) |
| `futex`, SHARED | BAD_STATE in a copy-on-write mapping. `futex_lock_pi` is NOT_SUPPORTED on TRAP_DIRTY |

### 3.4 What can block, and what ends the wait

| Wait | On whom | Deadline | Ended by |
|---|---|---|---|
| A page, in a system call | A user pager | None | A supply, `pager_fail`, the pager's death, a shrink, an interrupt, a kill |
| A page, in a fault | A user pager | None | The same, **except the interrupt** |
| A grant **[streams]** | A user pager | None | A grant, a refusal, the pager's death, a kill; an interrupt if in a call |
| The append or seek hold **[streams]** | Another writer, who may itself be waiting for a grant | None | Its release, an interrupt, a kill |
| A walk or range call on the VMO | Another thread, which inherits the waiter's priority | None | Its end, a kill |

The absence of deadlines is a decision (OD417; CONCURRENCY rule 2): the pager's death ends the wait. A pager that is alive and does not
answer holds its clients until something kills one side.

### 3.5 A VMO from someone you do not trust

- `vmo_read` of a client's VMO can stop the server's thread for as long as the client likes. The server cannot find out first.
- Mapping it and touching it can do the same, or raise an exception with a status the client chose. The rule that a stranger's mapping
  must be fully committed (V1) exempts pagers' VMOs on purpose (OD234) [C] (`A:9949`).
- An ordinary VMO's bytes can change, or turn to zeros by a decommit, while the server looks. DSC4's seals address this, for ordinary
  VMOs.
- A receiver can also change what the *owner's* calls answer: a stranger's mapping or a child makes the owner's shrink BAD_STATE.

The system's answer is a convention, written in `rt/src/aread.rs:3-6`: "no server refuses one for what backs it". A server reads a
client's VMO with `vmo_read_async` only, or makes the VMO itself (`daemons/src/bin/blkd.rs:17-22`). The survey found no server that
breaks it. The kernel does not enforce it.

## 4. How userspace uses the mechanisms

### 4.1 Which kinds of VMO have a user

| Kind | Production users |
|---|---|
| Ordinary | Heaps, ELF segments, rings, supply sources, `/proc` renderings, copies of boot-image files |
| RESERVE | Anonymous `mmap`, stacks (with GROWSDOWN) |
| RESIZABLE + RESERVE + content size + grants | Every `/tmp` file (memfsd) |
| RESIZABLE pager's | Every fsd file: the only pager VMO in production |
| PRIVATE child | `MAP_PRIVATE`, boot-image files given out by GETVMO |
| SNAPSHOT child | `fork` |
| View | memfsd, procd |
| DMA, device | Drivers, through devmgr |
| **FILE, TRAP_DIRTY, WRITER_PAYS** | **None yet** [C]. STR10 makes fsd their first user |
| **LARGE** | **None** [C] |
| **`vmo_seal`** | **None yet** [C]. The planned `dynlink` epic is its user |

### 4.2 The paths bytes take

Copies are of file or stream data, without DMA, and count a kernel call as one. Inside the kernel, a stream or `vmo_read` transfer is two
copies, through a heap buffer; a read also zeroes a page-sized or larger buffer twice first [C] (`kernel/src/user/stream.rs:1003-1010`,
`ksys/src/vmo.rs:921-930`, `kernel/src/heap.rs:839`). *(i)* marks a count that was inferred.

| Path | Kernel calls and round trips | Copies |
|---|---|---|
| `/tmp` read, or write without growth | One stream call | 1 |
| `/tmp` write that grows past the grant | One stream call, and one grant round trip for every 16 KiB to 1 MiB | 1 |
| fsd read, page cached | One `vmo_read` and a look at the state page | 1 |
| fsd read, page absent | A pager request, then `vmo_create`, `vmo_write`, `pager_supply`, `handle_close` **for each run** | About 3, and a move *(i)* |
| fsd append or growth | A message to the server | 3 *(i)* |
| `mmap` of a file | GETVMO, then `process_map` | 0 |
| Block I/O by ring | A shared ring and events | 1 |
| Pipe | `socket_write`, `socket_read` | 2 |
| TCP, each way | A socket between client and netd, then netd's own buffers | 4 *(i)* |
| Starting a program | `vmo_read_async`, `vmo_read_result`, `vmo_write` for each 64 KiB | 3 |

### 4.3 The same job done in more than one way

- **File data has three models at once:** streams (memfsd, procd), `rt::direct` with a state page (fsd), and messages. STR10 and STR11
  delete the second and most of the third.
- **"The other side died"** is learnt from: PEER_CLOSED on a channel, TERMINATED on a process, a channel held as a lease (locks,
  registry), NO_HOLDERS on a file's maker, a FIN notice beside a socket, robust futexes, CALLER_GONE, and the end of a pager wait.
- **"Something is ready"** is learnt from port bindings, ring events, futexes, libc's own `Watchers`, published pages, and notices on a
  side channel. `ipc-kernel` and `sockets` remove the last.
- **Code that branches on what a VMO refuses:** a shared futex falls back to a private key on BAD_STATE, since
  copy-on-write memory is not shared between processes anyway (`libc/src/thread.rs:568-640`) [C]; memfs keeps a "streamed or not"
  state per file (`memfs/src/store.rs:339`, `:409`); memfsd copies image files because a child cannot have a content size
  (`daemons/src/bin/memfsd.rs:757-795`).

## 5. Points where the code and its rules may disagree

From reading only; **none has been reproduced in a run**.

1. **`pager_supply` from a source page that is out on swap** [C]. `supply_side` counts a page as committed only if it has a frame
   (`A:6236`, `pagemap.rs:441`), so `supply_args` refuses with BAD_STATE. The code written to wait for that page (`supply_swap_ready`,
   `A:6292`) runs after it, from `supply_hold` (`ksys/src/pager.rs:670-674`). So the same call would succeed or fail with memory
   pressure. fsd supplies right after it writes, so its window is small.
2. **Invariant V3 and stream writes** [C]. V3 says that only a holder of COMMIT can commit a RESERVE VMO's pages. A stream write
   commits them with WRITE alone. For `/tmp` this is the design, and memfsd's grants bound it. For a RESERVE VMO with a content size and
   no grants, nothing but its size does. V3's text names `vmo_commit` only, so this breaks its purpose and not its letter.
3. **A PRIVATE child past the end of its FILE** [C]. `vmo_write` makes a page there; a store through a mapping of the same child raises
   PAGER. A comment (`A:5572-5577`) describes the first as the rule.
4. **A stream over a RESERVE file that is then SNAPSHOT.** The source gains a parent, `file_check` then refuses it (`F:275`) [C], and
   transfers on existing streams would answer NOT_SUPPORTED. A stranger cannot make a SNAPSHOT, so `/tmp` clients cannot cause it.
5. **The content-size record has small errors.** It gives NOT_SUPPORTED for `vmo_set_content_size` on device, DMA and LARGE VMOs; their
   handles never have RESIZE, so callers would get ACCESS_DENIED. It calls a read request "`vmo_read` made asynchronous", which 3.1
   contradicts for FILE.
6. **BAD_STATE has at least eight meanings** across VMO calls: a stranger maps it, it has children, dirty pages stayed, pages are pinned,
   pages are not committed, it has no content size, it is sealed already, the process has ended.

## 6. Planned changes

### `streams` (under way)

Merged to the epic: STR1 to STR5, STR7 to STR9, STR12 and STR13. STR6 is an open pull request (#1373). The rest are tickets.

| Ticket | State | What it does to VMOs |
|---|---|---|
| STR1 | Merged | Content size and streams on ordinary VMOs |
| STR2 | Merged | Grants: an ordinary VMO may name a pager that must allow its growth |
| STR3 | Merged | FILE: a pager VMO of the largest size, whose content size is its end |
| STR4 | Merged | TRAP_DIRTY: the first write to a clean page waits for the server's grant |
| STR5 | Merged | WRITER_PAYS: the charge for a page moves to the job that dirtied it, and back |
| STR7 | Merged | Views: a second object on the same VMO whose use is counted; NO_HOLDERS for the maker |
| STR6 | Open PR | A writer at its limit waits for its own dirty pages to be written back. A new wait inside a stream write, and a new call `pager_fail_writeback` |
| STR14 | Planned | A hold becomes a node of the priority-donation graph |
| STR15 | Planned, answers given | The maker is claimed explicitly (`vmo_create_maker`), not by the first content size. ABI 28.0 |
| STR16 | Planned, answers given | A watermark per file, and a mark per page: the kernel supplies the zeros of a gap and does not ask the pager |
| STR17 | Planned, answers given | OPEN answers a duplicate of a per-file view, and the client makes its own stream |
| STR18 | Planned, **every recommendation accepted** | **Every VMO has a content size from creation.** "Has a content size" stops being a kind. FILE becomes a flag. `pager_grant` and `pager_revoke` get one meaning |
| STR19 | Planned | memfsd stops copying boot-image files |
| STR10 | Planned | fsd moves to FILE, TRAP_DIRTY and WRITER_PAYS: the first real user of them |
| STR11 | Planned | The old file paths are deleted |

The evaluation behind STR18 (`vmo-content-size-uniform-2026-12-21.md`, on `epic/streams`) lists the differences that hang on the content
size and says what stays a kind afterwards: FILE, TRAP_DIRTY, WRITER_PAYS, RESIZABLE, RESERVE, LARGE, device and DMA, pager-backed, and
read-only children. Its position is that these describe the memory or who pays for it. Whether a holder can tell them apart is outside its scope.

### `signals` (planned, seventh in the epic order)

No new kind of VMO and no change to a VMO call. What touches IPC:

- **SGN1:** `thread_suspend(AT_USER)`, a signal STOPPED_AT_USER, and `thread_self`. A page fault finishes before the thread parks. So a
  thread that waits for a pager cannot run a signal handler until the pager answers: a fault ignores an interrupt today
  (`kernel/src/user/pagers.rs:351-420`), and the ticket keeps that.
- **SGN3 and SGN4:** faults arrive on the process's exception channel, and a signal thread rewrites the target. The PAGER exception
  (a failed or past-the-end page of a mapped file) becomes SIGBUS.
- **SGN6 to SGN9:** a process server, `pidd`. Child events and signals are pushed on a channel per process. The bytes a full channel
  drops today go.

### Others in the sequence that change IPC

- **`descriptors`, third:** DSC4 gives `vmo_seal` four more seals (SHRINK, GROW, WRITE, SEAL) for ordinary VMOs, and the info topic will
  report them. They are kept in a word apart from `read_only`. DSC5 builds `memfd_create` on a VMO, a stream and seals.
- **`ipc-kernel`, fourth:** signals to the peer; socket data in pages the *maker* pays for (today the receiving end's job); no
  system-wide cap on queued bytes; vectors and peek; a timed-out call takes back its unread request.
- **`sockets`, fifth:** connection state as bits on the socket, `accept` as a call, and AF_UNIX with SCM_RIGHTS.
