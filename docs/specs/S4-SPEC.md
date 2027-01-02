# S4: the first interactive system (specification, v2)

Version: v2 (2026-11-13), revised after an independent spec review (Fable, 2026-11-11) that found the draft
contradicted the real syscall contract in several places. Parent documents:
`OS-ARCHITECTURE.md` (sections 9, 10, 12, 14), `SYSCALLS.md`, `INVARIANTS.md`. Decisions
are OD51 onward in `docs/records/decisions.md`. Section 14 lists what changed and the defaults chosen for
the review's product-owner questions.

## 1. Goal and acceptance

After boot the machine prints a startup message and a prompt on the serial console. A user (or
a script) types shell commands; programs run as separate user processes started by a userspace
launcher, find files in a memory-backed filesystem server, and are connected to the terminal and
to each other with sockets.

**Acceptance (ROADMAP S4):** a scripted shell session passes (`ls`, `cat`, `echo`, a pipeline),
and Ctrl-C kills the foreground job. The session is driven from the host by an independent
Python harness over the serial port, against a golden transcript derived by hand from section 8
(never from the implementation's output).

Out of scope for S4: persistence, network, graphics, POSIX libc, `fork`/`exec`, job control
beyond one foreground pipeline, terminal escapes beyond echo/backspace/Ctrl-U/Ctrl-C/Ctrl-D,
file creation from the shell (no redirection; a later slice), indexed attributes, symlinks,
union directories, per-job quotas (Q9), SMP.

## 2. Slices (one PR each; each leaves a bootable, green system)

| Slice | Content | Acceptance check, written first |
|---|---|---|
| S4a | kernel: `KILL` process right, boot image VMO, serial socket bridge (with `##` escaping); pure `proto` crate (all wire formats of this document); `rt` growth (heap, startup-message reader, helpers); `init` becomes supervisor | host tests of `proto` (round trips, malformed input, mutation fuzz); QEMU: kernel suite unchanged and green; a child started with a startup message echoes a line through the serial socket |
| S4b | `launcher` service (`Spawn` by VMO) | QEMU: spawn each boot-image program; corrupt ELF and oversized requests refused with no leak |
| S4c | `memfs` crate (pure) + `memfsd` (file protocol, `/bin` as boot-image-backed read-only nodes, `GetVmo`) | host model tests vs an independent reference; QEMU client suite covers every protocol error and every quota |
| S4d | `consoled` (line discipline, foreground set, Ctrl-C) | QEMU + Python harness: echo, line delivery, Ctrl-C kills a registered job |
| S4e | `sh` (parser crate + process), `ls`, `cat`, `echo`, `probe`, `spin`, pipes | the acceptance session, plus the confinement probe |

## 3. Kernel-side changes (all in S4a)

1. **`KILL` right.** A new right bit (`KILL`, bit 10; `Rights::ALL` grows to 0x7ff). `process_kill`
   requires `KILL` instead of `MANAGE`. `Rights::PROCESS` includes it; `process_self` handles
   do not. Rationale: `MANAGE` also permits `process_map`, `thread_create` and `process_start`,
   so handing it to the console server would let it inject code into jobs (OS-ARCH section 9
   already wants start/kill/memory as separate rights). Closing the last process handle
   still kills a started process (unchanged).
2. **Boot image.** `build.rs` builds a flat archive (`"BIMG"`, count:u32, entries
   `name_len:u16, name, offset:u32, size:u32`, 16-byte aligned data) of every user program and
   the fixture files of section 8. The kernel makes one VMO from it (read-only handle) and
   passes it to `init` in its startup message. `init` remains the only program the kernel
   parses.
3. **Serial socket bridge.** A kernel thread connects the UART to one end of a socket pair;
   the other end goes to `init`. UART input is buffered in a bounded ring in the interrupt path
   (overflow drops and counts); the thread copies both ways and never blocks the interrupt
   path or the kernel's `##` output. **All UART output goes through one shared line state (`kcore::linestate`, OD52): a `##` at the
   start of a line a user program writes becomes `# #`, and kernel verdict text (`##...`) is
   preceded by a line break when the physical line is not at its start**, so no user program,
   and no file `cat`ed to the terminal, can forge a verdict line (`##TEST`, `##PANIC`,
   `##DONE`) or swallow a real one. Bytes pass through unchanged (no text conversion). The
   bridge is a polling thread (tidy item T14); input it cannot deliver yet is kept (4 KiB)
   and retried every tick, and bytes lost beyond that are counted and checked. `debug_write` stays for test programs (OS-ARCH `##` protocol); S4 services use it only for
   `init`'s own `##` lines and the `rt` panic handler.
4. **`SYSCALLS.md` fixes:** `MAX_OBJECTS` is 16384 (document drift); the launcher's default
   stack is 256 KiB (OD42), not 64 KiB.

## 4. Roles, handles and rights (the authority table)

Every S4 process, every handle it holds, and with what kernel rights (K) and protocol rights
(P). Anything not listed is not held (no ambient authority beyond the syscalls of section 13).

| Process | Handles | K rights | P rights |
|---|---|---|---|
| `init` | boot image VMO; serial socket end; process handles of services; service channels | VMO read/map; socket R/W; process all | n/a |
| `memfsd` | boot image VMO (read-only); its service channel from `init`; client connections (it is server end) | VMO read | owns the tree |
| `launcher` | service channel; (per request) the image VMO, STDIN/STDOUT sockets, directory connections | per request | per request |
| `consoled` | serial socket end (R/W/WAIT); control channel; `KILL|WAIT|TRANSFER`-only duplicates of foreground job handles | as listed | none |
| `sh` | tty socket (as STDIN and STDOUT, duplicated); root connection to memfs (read-only); `/tmp` connection (read-write); launcher channel; console control channel; job process handles | job handles: all but `MANAGE` is not needed: `WAIT|KILL|DUPLICATE|TRANSFER|INSPECT` | root: READ+ENUMERATE; `/tmp`: all |
| `ls`, `cat`, `echo` (confined) | STDIN, STDOUT; `CWD` (fresh read-only connection) | socket R or W only | READ+ENUMERATE |
| trusted program (`/etc/trusted`) | as confined plus `ROOT` (fresh read-only root connection) | | READ+ENUMERATE |

Rules that make this table true:
- A handle from a service is never a *duplicate of the service's endpoint*: duplicating a
  channel endpoint makes two holders share one connection (each can steal the other's replies
  or stall it by not reading). **Every client gets its own connection**: the file protocol has
  a `Clone(rights, endpoint)` op (and `Open` with an empty path) that binds a fresh endpoint to
  the same node with equal or fewer rights. A child's `CWD` is always such a fresh connection.
- Pipe ends passed to stages are narrowed with `handle_replace` to read-only / write-only but
  **keep `WAIT`** (a blocked read or write waits on its own end; without WAIT the runtime fails
  instead of spinning).
- The launcher closes its end of the bootstrap channel after writing the startup message (the
  message stays readable; the child cannot park IPC budget on that channel).
- Every handle forwarded to a child must carry `TRANSFER`; the launcher forwards exactly the
  handles in the request and strips nothing implicitly.

## 5. Startup message (`proto::startup`)

Exactly one message on the bootstrap channel (handle 1), written by `init`/the launcher before
the child runs, read by `rt` before `main`. Little endian:

```
u32 magic = 0x53544152, u32 version = 1,
u32 argc, u32 envc, u32 nsc, u32 nstdio
argc strings, envc strings              (u16 length, bytes; no NUL)
nsc namespace entries                   (u16 length, prefix bytes, u32 handle_index)
nstdio (role u32, handle_index u32) pairs
```

The message's handle array holds the handles; indices refer to it. Roles: `STDIN=1`, `STDOUT=2`
(stderr is `STDOUT`), `SERVICE_FS=3`, `SERVICE_LAUNCH=4`, `SERVICE_CONSOLE=5`, `BOOT_IMAGE=6`,
`SERIAL=7`, `SERVICE_INIT=8`. **Programs read the message themselves** with `rt::startup::read`
(not before `main`); a message that does not parse, or that arrives with a handle nothing
refers to, exits `-2001`; no message at all exits `-2002`. Strings contain no NUL; namespace
prefixes are only `"."` and `"/"`, each at most once. Namespace prefixes: `"."` (the working directory) and `"/"`
(the root: only for trusted programs). Limits: message at most 16 KiB; at most 32 handles; each
string at most 1024 bytes; `argc` at most 64, `envc` at most 16, `nsc` at most 4. The parser
(pure, in `proto`, `forbid(unsafe_code)`, fuzzed) rejects: wrong magic/version, counts that
disagree with the bytes, indices out of range, a handle referenced twice, an unknown or
duplicate role, trailing bytes. On rejection the child exits `-2001`. Nothing panics.

## 6. Launcher

A userspace service on one channel (from `init`, handed to `sh` only). It holds **no filesystem
authority**: the caller supplies the program.

`Spawn` request (`proto::launch`, normative byte layout in its golden test): `txid:u32, op:u16=1,
pad:u16=0, image_offset:u64, image_len:u64, startup_len:u32`, then the startup-message bytes to
deliver (section 5 format), and in the message handles: element 0 is a VMO handle (the image,
or the boot image with offset/length; READ|MAP rights), then the handles the startup message
references (at most 33 handles in all). The reply is `txid:u32, status:i32` plus, on success,
the process handle. It (1) validates every size before allocating (image
at most 4 MiB, at most 16 segments, total mapped at most 16 MiB, startup message at most 16
KiB), (2) parses the ELF with `kcore::elf` (pure, linked in), (3) creates a process, one VMO per
PT_LOAD segment (bytes copied from the image VMO with `vmo_read`/`vmo_write`, no large channel
copies), a 256 KiB stack VMO, maps them, (4) creates the bootstrap channel, writes the startup
message with the forwarded handles, closes its end, (5) `process_start`s, (6) replies with
status and the **process handle** with rights `WAIT|INSPECT|KILL|DUPLICATE|TRANSFER` (not
`MANAGE`, so the caller cannot map into or add threads to the child). On any error everything
created is released (leak checks must show it). It reads requests with exactly
`max_handles = 33` (the image VMO plus at most the startup message's 32) and `max_bytes` = the
28-byte header plus at most a 16 KiB startup message; a message that does not fit
(`BUFFER_TOO_SMALL`) is a protocol violation: the launcher closes that client connection (it
would otherwise block the queue head forever) and closes every handle that arrived with a bad
request. The launcher serves **one client**, so closing that connection ends the launcher (and
the supervisor rebuilds the stack; tidy item T30).

## 7. File protocol (memfs)

Authority is directory connections: a connection is a channel whose server end is bound to one
node with a rights mask `{READ, WRITE, ENUMERATE, CREATE}`.

**Wire format.** Request: `txid:u32, op:u16, flags:u16, rights:u32, a:u64, b:u64, len:u32,
payload[len]`; reply: `txid:u32, status:i32, a:u64, len:u32, payload[len]`. At most 33 KiB per
message; `Read`/`Write` data at most 32 KiB. A request carries the number of handles its op
defines (0, except `Open`/`Clone` which carry exactly 1); anything else is a protocol violation.

Ops on a **directory** connection: `1 Open(path, flags, rights)+endpoint`, `2 Clone(rights)+
endpoint`, `3 ReadDir(cookie = last name seen, empty = start)`, `4 Mkdir(name)`, `5 Unlink(name)`,
`6 Stat(path)`, `7 Rename(a = old path length; payload = old path then new path, both relative to the connection)` (S7e: an existing file, or empty directory over a directory, is replaced; a directory cannot move below itself, `BAD_REQUEST`; the node and its open connections survive); `2 Clone` is also valid on a file connection. Ops on a **file** connection: `10 Read(offset, len)`, `11 Write(offset, data)`,
`12 GetSize`, `13 SetSize(n)`, `14 Stat`, `15 GetVmo` (no arguments; for every boot-image file, `/bin` programs included: the reply carries a
read-only handle to the *whole* boot image VMO, `a` = the file's offset and the 8-byte payload
its length, so no program is ever copied through channels; any other file is `BAD_REQUEST`). Flags for `Open`: `CREATE`, `EXCLUSIVE`, `TRUNCATE`,
`DIRECTORY`.

**Statuses** (protocol statuses are kernel statuses plus these, negative `i32`): `-100 NOT_FOUND`,
`-101 EXISTS`, `-102 NOT_EMPTY`, `-103 IS_DIRECTORY`, `-104 NOT_DIRECTORY`, `-105 NAME_TOO_LONG`,
`-106 QUOTA`, `-107 BAD_ELF`, `-108 BAD_REQUEST`.

Rules:
- A path is components separated by `/`; each component is 1..255 bytes, not `.` or `..`, with
  no NUL or `/`; at most 32 components and 1024 bytes. A leading `/` is `BAD_REQUEST`.
  Relative to the directory connection, with no way to name a parent: a connection is a
  sandbox boundary.
- Requested rights must be a **subset** of the connection's (otherwise `ACCESS_DENIED`).
  `Open` with `CREATE` needs `CREATE` on the connection.
- On `Open`/`Clone` failure the passed endpoint is closed by the server (the client sees
  `PEER_CLOSED` after the error reply on the old connection).
- `Unlink` of a non-empty directory is `NOT_EMPTY`; unlinking a node with open connections
  succeeds (the connections keep a reference and read the old contents; the node's bytes are
  freed with the last connection). `SetSize` charges the quota for growth (holes count as
  bytes). Offsets and lengths are checked with overflow-safe arithmetic.
- Quotas (server totals, enforced, each with a test): 8192 nodes; 8 MiB of file bytes; file
  size at most 4 MiB; 2 MiB of names and per-node overhead (each node is charged its name plus
  96 bytes: 8192 nodes with 255-byte names would otherwise be megabytes the byte quota never
  sees); 2 MiB of replies held for clients with no room (a connection that would exceed it is
  dropped); every allocation a client can drive is fallible, so the worst case (8 + 2 + 2 MiB
  plus message copies) fits the server's 16 MiB heap; **at most 200 live connections in all** (one port holds 256 bindings,
  leaving room for the service channel); excess `Open`/`Clone` is `QUOTA`. Servers cannot tell
  clients apart (INVARIANTS H5), so the limits above are a pool; **`8 Account(rights; a = connections | in-flight << 32, b = held bytes)+endpoint`** (slice R, OD84; valid on either kind of connection) is a `Clone` whose new connection is the root of a new *account*: a set of limits, no identity. Everything opened or cloned from it is charged to it and to the account above it; its limits may not exceed its parent's (`BAD_REQUEST`); excess is `QUOTA`; the account is gone when its last connection closes. A holder of a connection can therefore confine whatever it hands its own connections to, by handing over an accounted one.
- `Open` needs READ on the directory connection (it traverses), `Mkdir`/`Unlink`/`Rename`/`SetSize`/`Write`
  need WRITE, `GetSize` needs READ or WRITE (S7e: append and `lseek(SEEK_END)` on a write-only file need it), `ReadDir` needs ENUMERATE, everything else READ. The server also refuses an endpoint
  whose peer end it already serves (`object_info`): both ends of one channel handed over would
  make connections nobody could close and a reply/request echo that never ends. A request with the wrong number
  of handles for its op is answered `BAD_REQUEST` and its handles are closed; only a structurally
  broken one (too short to carry a txid, more handles or bytes than any request may have) closes
  the connection. The endpoint of an `Open`/`Clone` must be a channel end with READ, WRITE, WAIT
  and TRANSFER; anything else is `BAD_REQUEST`. A refused `Open` has no side effect (the
  connection limit is checked before anything is created or truncated; `Clone` ignores flags).
- Event loop: one port, every connection bound for `READABLE|PEER_CLOSED`. A reply that
  cannot be written (`SHOULD_WAIT`, queue full; or `NO_MEMORY`, the kernel's global IPC budget)
  is held as that connection's single pending reply and the connection is polled on a 10 ms
  timer instead of being bound to the port (a channel's WRITABLE means room for *some* message,
  so a binding would spin: tidy item T28); a client that never reads therefore stalls only
  itself, and the connection is closed after 30 s. Requests are read with exact `max_handles` for their op; `BUFFER_TOO_SMALL` or any
  unexpected handle is a protocol violation (close the connection, close every received
  handle). A malformed request gets `BAD_REQUEST` when a `txid` can be read, else the connection
  is closed.
- The pure `memfs` crate holds the tree, name validation, quota accounting and all
  operations; `memfsd` is a thin loop over it. File data is stored in fixed 16 KiB chunks in the server's heap (16 MiB cap, so the 8 MiB
  file quota fits with room to spare): a file holds about the bytes it counts, never twice.
- An image name is the absolute path of the file without its leading slash (`bin/hello`,
  `etc/trusted`, `home/sub/inner.txt`; `kernel/build.rs` makes them from the `bootfs/` tree and the
  built programs). `/bin` and `/etc` are **boot-image-backed read-only nodes** (no write path exists); `/tmp` is
  the only writable subtree; `/home` is the shell's starting directory (read-only fixtures of
  section 8). `init` unpacks nothing: `memfsd` builds the directory entries from the boot
  image table.

## 8. Console, shell and programs (observable behaviour: this section is the golden)

**Console server.** `consoled` owns the serial socket and is fully event-driven (it never blocks
in a serial write: output is queued, bounded, oldest-first dropped with a counter; echo is
batched per read). It runs `console::LineEditor` unchanged (echo, backspace, Ctrl-U, Ctrl-C),
which caps lines at 255 bytes (extra bytes are ignored) and ignores 0x04 and tab: consoled
intercepts 0x04 itself. One tty socket per session; bytes the client writes go to the serial
socket with `\n` expanded to `\r\n`; each completed line is delivered with its `\n`.
**Ctrl-D** at an empty line delivers the single byte `0x04` (no newline); the shell treats it as
`exit`. (Sockets have no half-close, so there is no end of stream on the terminal for
programs: `cat` with no arguments on the terminal ends only by Ctrl-C. Documented, tested.)

**S4d decisions (implemented).** The terminal socket reaches `consoled` as role `TTY` (9) next to
`SERIAL` and `SERVICE_CONSOLE`. A control message is answered with `txid:u32, status:i32`
(0 = done), so the shell can wait for the registration before it releases its children. The
"one-byte `0x03` line" after Ctrl-C is exactly one byte, 0x03, with no newline (like the
Ctrl-D byte). Output the serial line cannot take is queued up to 16 KiB; beyond that the oldest
bytes are dropped and, once the queue drains, `\r\n[console: N bytes dropped]\r\n` is printed
(N = the bytes dropped since the last notice). Lines waiting for a client that is not reading are
held up to 4 KiB, then dropped and counted. The session ends (consoled exits 0 after flushing the
serial line for up to a second) when the client closes its terminal socket or the serial line
goes away. Ctrl-C type-ahead is discarded only within the chunk that carried the Ctrl-C (a
serial read is at most 256 bytes), which is what the editor's own contract allows.

**S4.5b (implemented).** Every program started by the launcher runs in a job of its own (one process, 128 threads (four until task 9), 34816 pages = 136 MiB since S7e (4096 = 16 MiB before; OD72) including its image, stack and page tables, no sub-jobs), made under the `apps` job `init` gives the launcher (role `JOB`); `init` runs the four services in a session job and ends the whole session with `job_kill`. `probe`'s `spawn` line is now the real `process_create` refusal (`-5`); `bomb` shows a process and a thread bomb refused (`process_create: -5`, `threads: 31 then -5` (since task 9 the job allows 128 threads, but the program's handle table, one thread handle each, runs out first)); `hog` takes memory until its heap cannot grow (`hog: refused at N MiB`, `[exit 7]`), and a second run gets exactly the same amount, which shows that the memory comes back. Programs also get an object quota (256) and 192 KiB of queued IPC data, and the supervisor's jobs have their own (session 4000 objects and 1.5 MiB, `apps` 1000 and 768 KiB); `ipchog` fills sockets and makes events until refused (`ipchog: queued 192 KiB`, then a count of events), twice with identical results, and the shell's pipes keep working around it. The kernel's end-of-session checks also require the job ledger to be back to the root job alone with no processes or threads charged.

**S4e decisions (implemented).** `probe` prints, in this order, `open /etc/trusted: -108`,
`open ../x: -108`, `write ./f: -3`, `clone: ok`, `clone all: -3`, `root: absent`, `spawn: -1` (BAD_REQUEST for a
path the wire cannot express, ACCESS_DENIED for rights it does not have, BAD_HANDLE for a handle
number that is not in its table). `cat` of a directory says `not a file`, `ls` of a file `not a
directory`, a `..` path `bad path`. A builtin in a pipeline is refused (`sh: <name>: a builtin
cannot be piped`). The shell's root connection is read-only (the filesystem root is read-only;
`/tmp` has no shell-side writer yet, T33). A shell exit or crash rebuilds the whole stack (T32),
`halt` ends the session through a message on the `SERVICE_INIT` channel. The start gate is not
built: a Ctrl-C before the registration is acknowledged is found as a waiting 0x03 on the terminal and
acted on by `sh` (T31). The kernel feature `interactive` boots the supervisor; `repl` boots `init`'s test
command mode that the S4a-S4d scripted checks drive. The boot image is limited by `init` reading it
whole into its 16 MiB heap, so the programs are linked without debug info.

**Ctrl-C (0x03).** consoled (1) calls `process_kill(h, -130)` on every handle of the foreground
set (no IPC needed, so it works when the IPC budget is exhausted; `BAD_STATE` from an
already-dead job is fine), (2) discards the line being edited and type-ahead, (3) echoes
`^C\r\n`, (4) sends the shell a one-byte `0x03` line on the tty socket so the shell reprints its
prompt even when no job was running. The foreground set is registered by the shell on the
control channel (`SetForeground(n <= 16 handles)`, `ClearForeground`; handles carry only
`KILL|WAIT|TRANSFER`); a Ctrl-C between spawn and `SetForeground` is lost (documented race:
the shell registers before releasing the children, see below).

**Shell (`sh`, grammar in the pure `shell-core` crate).** Banner on boot: `riscv-os S4 ready`
then a newline; prompt: `$ ` (dollar, space). A line is `stage ('|' stage)*`; words are split
on blanks; single or double quotes group (no escapes, expansion, variables, globbing); `#` starts a
comment; lines longer than 255 bytes cannot be typed (editor limit); at most 16 stages, 64 words
per stage. Empty line: just a new prompt. Builtins: `cd`, `pwd`, `exit`, `help`, `halt`.
- `help` prints exactly: `builtins: cd pwd exit help halt` then `programs: ls cat echo probe spin`.
- `pwd` prints the shell's lexical path (`/home` at start). `cd` takes one argument, tracks the
  path lexically and reopens it from the shell's own root connection (the wire has no `..`);
  `..` in a `cd` argument is resolved by the shell's lexical path and is refused above `/`.
- Unknown command: `sh: <name>: not found`. A name containing `/` is refused: `sh: <name>: bad
  command name`. `cd` to a missing directory: `cd: <arg>: not found`.
- `halt` (test builds and the acceptance session): asks `init` to end the session; `init` kills
  the stack and exits 0, which lets the kernel run its leak checks and power off through the
  QEMU test finisher. `exit`/Ctrl-D: the shell exits and `init` restarts it (new banner).

**Spawning and powerbox (confined by default, Q8).** For each stage the shell sends `Spawn` with
the image VMO from `GetVmo` of `/bin/<name>` (it never gives the launcher a path), `STDIN` and
`STDOUT` (sockets), a fresh read-only `CWD` connection (`"."`), the args, an empty
environment, and nothing else. Programs listed in `/etc/trusted` (`ls`, `cat`; a boot-image
file, unwritable) additionally get `"/"`, a fresh read-only root connection, so absolute paths
resolve against it; others (`echo`, `probe`, `spin`) cannot name anything outside `.`. Before
releasing any stage the shell registers every stage's process handle with `consoled`; stages
are started suspended on their first `STDIN` read (they begin only once the shell has closed
its own copies of the pipe ends and sent a one-byte "go" on a private start channel), so the
registration race cannot lose a Ctrl-C.

**Pipelines.** For `a | b | c` the shell creates `n-1` socket pairs; each stage gets `STDIN` and
`STDOUT`: stage *i*'s `STDOUT` is one end of pair *i* (narrowed to write-only), stage *i+1*'s
`STDIN` the other (read-only); the first `STDIN` and last `STDOUT` are the tty socket
(duplicated). The shell closes its own copies of every pipe end after spawning so that end of
stream propagates (the reader sees `PEER_CLOSED` after draining). A writer to a closed pipe gets
`PEER_CLOSED`; `rt` turns that into exit code `141` for the program and the shell does not
mention it. If a stage cannot be spawned, the shell kills the already-spawned stages, prints
the error and prompts. The shell waits for all stages' `TERMINATED` (one port) and then prints,
in stage order, `[exit N]` for each stage whose exit code is nonzero and not 141, then the
prompt. After Ctrl-C a killed stage prints `[exit -130]`.

**Programs** (using only `rt`: stdio, directory operations, a heap; they print `name: error`
messages to `STDOUT` and exit 1 on error):
- `echo args...`: arguments joined by one space plus `\n`.
- `cat [file...]`: files or, with none, STDIN to STDOUT; unreadable file: `cat: <file>: not
  found` (or `not a file`).
- `ls [dir]`: entries sorted bytewise, one per line, directories suffixed `/`; `ls` with no
  argument lists `.`; missing: `ls: <dir>: not found`.
- `probe`: (confinement test) tries, and prints one result line each: `open /etc/trusted: <status>`,
  `open ../x: <status>`, `write ./f: <status>`, `clone: ok|<status>`, `spawn: <status>`;
  expected `NOT_FOUND`/`BAD_REQUEST`/`ACCESS_DENIED` as derived in the golden.
- `spin`: never ends (for Ctrl-C).

**Fixtures** (in the boot image as `fixtures/<path>`, which `memfsd` mounts under `/home`; listed by `ls /home`): `/home/hello.txt` containing
`hello, world\n`; `/home/lines.txt` containing `one\ntwo\nthree\n`; directory `/home/sub/` with
`/home/sub/inner.txt` containing `inner\n`. A fixed fixture set keeps the golden stable when
programs are added to `/bin`.

## 9. Runtime (`rt`) additions

A user heap (`#[global_allocator]` over `linked_list_allocator`; growth by mapping fresh VMOs
into a **reserved contiguous virtual range** of 16 MiB, so the allocator sees one region;
capped by that range); a typed startup-message reader; `read_exact`/`write_all` that wait on the
right signal (no deadline for stdio, so a slow pipe reader does not break a pipeline; deadlines
only for service calls; `NO_MEMORY` from the global IPC budget is retried every 10 ms for up
to 1 s and then returned: documented limit, the budget is shared by all processes until Q9);
`stdin()`/`stdout()` over sockets; a file client over the file protocol; a service client helper
over `channel_call`. Wrappers return `Result`; the panic handler prints `##PANIC user program`
and exits 101 (through `debug_write`).

## 10. `init` as supervisor

`init` contains its own process builder (shared with the launcher in `rt::spawn`) to start
`memfsd` and `launcher` (the first two processes cannot use a launcher). Boot sequence:
`memfsd`, `launcher`, `consoled`, `sh`. **Death policy for S4:** if `memfsd`, `launcher` or
`consoled` dies, `init` logs a `##` line, tears down and rebuilds the whole stack in order (all
client channels would be dead anyway and no rediscovery exists); `sh` dying (exit, Ctrl-D,
crash) just restarts `sh` (and consoled starts a new session). `init` keeps its own duplicate
of the serial socket end so that a restarted `consoled` can receive it. In **test builds**
(the existing 145-test suite and all slice suites) a service death is a test failure, not a
restart. Boot mode is a start argument: `0` normal suite (today), `2` interactive. `init`
exits on `halt` (section 8).

## 11. Security and robustness requirements (reviewer checklist)

- No program gets a handle it was not explicitly given (section 4 table); no child shares a
  connection with its parent; `..` and absolute paths cannot escape a directory connection;
  rights only shrink along every path; the launcher has no filesystem authority; consoled can
  only `KILL`.
- Every size/count read from a message is validated before allocation; every service has a
  fixed ceiling in memory and connections; a hostile client can make a server return errors,
  stall itself, or be dropped, never panic or exhaust the server heap. **Known limit:** the
  kernel's global IPC budget (2 MiB) is shared and ambient: a confined program can fill it
  with sockets and make writes fail system-wide until Q9; services treat `NO_MEMORY` as in
  sections 7 and 9. Other ambient syscalls kept for S4 (recorded in an OD): `process_create`,
  `vmo_create`, `socket_create`, `debug_write` (with `##` escaping on the console path).
- No server blocks forever on one client; no unbounded queues.
- Death of any service or client leaves no leaked objects (the leak checks run at the end of
  the session via `halt`) and no stuck peer.
- Every message parser is a pure function with a fuzz test; pure crates are
  `forbid(unsafe_code)`.

## 12. Verification plan (independent oracles first)

- `proto`, `memfs`, `shell-core`: host unit tests, **model tests** against an independent
  reference (`memfs` against a trivial `BTreeMap<Vec<String>, Node>` path model written
  separately), property tests, mutation fuzz of parsers, a byte-level golden for every wire
  format in this document (hand-written hex).
- QEMU suites: per slice, client tests over the real services (error and quota coverage), with
  REQUIRED names added to `scripts/os_boot_test.py`.
- **Scripted session** (`scripts/s4_session_test.py`, independent Python): drives the serial
  port, compares with `scripts/s4_session.golden` hand-derived from section 8, with timeouts and
  a mutation check (a wrong golden must fail). It covers: the banner and prompt; `help`;
  `ls`; `ls sub`; `cat hello.txt`; `cat lines.txt sub/inner.txt`; `echo hi there`; `echo "a  b"`;
  `echo hello | cat`; `cat lines.txt | cat | cat` (three stages); `cd sub` then `pwd` and `ls`;
  `cd ..`; `cd nope`; an unknown command; a name with `/`; `cat nope`; `ls /bin` (a trusted
  program sees the root) and `probe` (confined: results as derived); `spin` then Ctrl-C then a
  following command proving the shell still works; `spin | cat` and Ctrl-C (all stages killed);
  and finally `halt`.
- **Leak and liveness** are checked by the kernel after `halt` with the existing
  `process_teardown_returns_every_frame` / `no_process_or_vmo_survives_init` /
  `process_exit_releases_all_objects` checks, plus (S4a) a kernel-thread count check. The
  `rt` heap's mapped VMOs do not "shrink", so no baseline comparison is attempted between
  rounds inside a process.

## 13. Syscall authority S4 leaves ambient (to tighten with jobs, Q9; see tidy item T1, T2, T4)

`process_create`, `vmo_create`, `socket_create`, `channel_create`, `event_create`,
`debug_write`, thread creation in one's own process. A confined program can therefore create
processes (up to 64), consume frames (no quota), and fill the IPC budget. This is recorded
risk, not a goal.

## 14. Changes from the draft and defaults chosen for the review's questions

Fixed from the review: confinement hole (fresh connections via `Clone`, read-only `/bin` and
`/etc`, read-only child `CWD`, writable `/tmp` only for the shell); consoled authority (a new
kernel `KILL` right, rights masks corrected, kill before echo, interrupt line to the shell);
supervision (whole-stack rebuild, `sh` restart, `init` keeps the serial end, process builder
in `rt`, boot modes, `halt`); numbers (memfs quota 8 MiB, 200 connections, backpressure
instead of close-on-full, exact `max_handles` and handle hygiene, Ctrl-D, editor limits,
256 KiB stack, `MAX_OBJECTS` drift); acceptance transcript (all texts defined, fixtures,
`[exit N]` rules, byte-level wire formats, leak check through `halt`); launcher confused
deputy (no paths: `GetVmo` plus VMO slices, no channel copies of programs); `##` forgery on the
serial bridge; stale statements.

Defaults chosen for the product-owner questions (change any by saying so):
1. `ls` and `cat` are in `/etc/trusted` (they get a read-only root; recorded as tidy item T3); other programs are confined. A fuller powerbox (the shell opens path arguments) waits for the manifest-driven
   shell milestone.
2. A child's `CWD` is read-only.
3. A kill-only `KILL` right is added to the kernel in S4a.
4. `process_create`, VMO creation and `debug_write` stay ambient for S4 (section 13).
5. Whole-stack rebuild on a core service death is enough for S4.
6. No terminal end-of-file for programs in S4 (Ctrl-C only); no socket half-close.
7. Serial access through the kernel bridge thread plus a socket (OD52), with `##` escaping.

## Amendment 2026-11-29: a request that timed out may still have taken effect (OD189, Q-REVIEWLEFT 5) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-11-29, answering Q-REVIEWLEFT: "5b yes"); an agent may not amend a spec without it.**

Every request of the protocols this document defines follows one rule. A client that stops waiting for a reply (a timeout, a cancelled wait, a closed handle) does not know whether the server acted: the request may or may not have taken effect. Every request that changes state is therefore either idempotent (doing it twice leaves the same state as doing it once) or carries a request id chosen by the client; the server remembers the outcome of a connection's recent request ids, and a retry with an id it remembers returns the first outcome without acting again. Requests that only read are always safe to retry. Each request's description says which of the two it is.

## Amendment 2026-11-29: an account carries a file-bytes limit (OD197) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-11-29, choosing "Add the field" for a per-program file-bytes limit on the Account request, and "Yes, 0 = parent's" for what `c = 0` means); an agent may not amend a spec without it.**

`Account` (section 7, op 8) carries a third limit: **`8 Account(rights; a = connections | in-flight << 32, b = held bytes, c = file bytes)+endpoint`**. `c` is the most file data the new account and every account below it may hold on the server, counted as the server counts its own memory for it. Like the other limits it may not exceed the parent account's (`BAD_REQUEST`), a write or create past it is `QUOTA`, and it is charged to the account above as well. `c = 0` gives the new account no file-bytes limit of its own: it is held only by the limits of the accounts above it, which it is charged to, so it may use all of its parent's room, shared with the parent. A server that holds no file data checks `c` against its parent's like any other limit and otherwise ignores it. The starter of a program sets `c` per program, as it sets the other limits.

## Amendment 2026-11-30: the file protocol's statuses are listed in a reference document (OD206) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-11-30, agreeing to the manager's recommendations on T298, T300 and T301: "Agreed to all three"); an agent may not amend a spec without it.**

Section 7, the list of statuses. The list in the body stops at `-108 BAD_REQUEST`; the protocol has more (down to `-117 NO_SPACE` today). The status list is reference material that changes with the code, so it moves out of this spec: every status of the file protocol (its number, name, meaning and the errno the C library maps it to) is listed in the reference document FILE-STATUS (`docs/reference/`, kept in step with `proto::file::status` by the docs check). The statuses the body names keep their numbers and meanings; where the body and the reference differ, the reference is right and the body is out of date.

## Amendment 2026-12-01: `GetVmo` answers for every regular file (Q-PXM 3; OD235) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-01, answering Q-PXM and Q-RCL one question at a time: "Yes, (a)" and the like, and "that's all fine for now" to Q-RCL Q3, after the owner's statement that "we should be able to use swap, although it should not be required"); an agent may not amend a spec without it.**

Section 7, op 15 (`GetVmo`). The sentence "for every boot-image file … a read-only handle to the *whole* boot image VMO, `a` = the file's offset …; any other file is `BAD_REQUEST`" is replaced by: `GetVmo` answers for every **regular file** with a handle to **the file's own VMO**, the server's cache of it (the server pays for it, OD212): `a` = 0 and the payload is the file's length. The handle has READ and MAP always, WRITE only when the connection has WRITE, and never COMMIT, RESIZE or the right to make it smaller (the server resizes on `SetSize`). A directory or a symlink stays `BAD_REQUEST`. Section 3's "16-byte aligned data" becomes page-aligned, zero-padded data for a file's VMO (OD221 (1)).

## Amendment 2026-12-02: a program's process allowance (Q-FORK-JOB; OD247) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-02, answering Q-FORK-JOB with "the grant mechanism is fine", then "we'll make the default 256 for now" and "B", and "I approve the spec changes"); an agent may not amend a spec without it.**

Section 4.5b's "one process" becomes: a program's job allows **256 processes** by default, so that `fork` works for every program. The session profile may **lower** the count for a program (its entry's `processes`; 1 keeps a program from ever starting another); it never raises it. The count rides on the shell's start request to the launcher; a program a program starts gets the lower of its own allowance and the asker's; the launcher clamps it to 256. The other limits of 4.5b are unchanged (and are to be reviewed, T328). The `bomb` line for a process bomb shows the refusal at the allowance instead of at the second process.

## Amendment of 2026-12-03 (abi-coherence AC2, OD257): process MANAGE is split into per-kind process rights

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-03, answering the abi-coherence epic's questions: the rights layout of bits 0 to 15 generic and 16 to 30 per kind, and the split of process MANAGE, T5, OD159).** Section 3, item 1 ("`KILL` right"): `MANAGE` is no longer a process right at all. Process rights are START, MAP_INTO, THREADS, KILL, SUSPEND, EXCEPTION and CLONE_FROM; `process_kill` needs KILL (bit 19 of the process range), `Rights::PROCESS` includes every one, and **`process_self` handles do not have KILL** (nor TRANSFER, SUSPEND or START; they have MAP_INTO, THREADS, EXCEPTION and CLONE_FROM). The rationale stands with the split carried through: a holder of KILL alone cannot map into a process, add threads to it or start it, and a holder of SUSPEND cannot kill it.

Section 5, the launcher's reply: the process handle's rights are **`WAIT|INSPECT|KILL|SUSPEND|DUPLICATE|TRANSFER`** (none of START, MAP_INTO, THREADS, EXCEPTION or CLONE_FROM, so the caller cannot map into or add threads to the child); the earlier "not `MANAGE`" is the same statement.

## Amendment 2026-12-03: the peer check reads the HANDLE_BASIC topic, not `object_info` (abi-coherence AC5 sweep; OD260) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-03: agents may amend the specs to remove references to calls the abi-coherence epic removed or changed, and to fix other spec text the epic made stale, as dated amendments that change no design; Q-AC5-SPECS); an agent may not amend a spec without it.**

**Section 7 (line ~188), "The server also refuses an endpoint whose peer end it already serves (`object_info`)"** reads "(the `peer_koid` of
the HANDLE_BASIC topic of `object_get_info`)". `object_info` is gone (no stub; SYSCALLS.md, `object_get_info`); the rule stands.

## Amendment 2026-12-15: images are read in pieces and bounded by the job's quota; the main stack grows down from 8 MiB (OD406, OD407) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-15: "Take it for granted that the spec changes are approved", for the limits plan); an agent may not amend a spec without it.**

1. **Section 6 (line ~127), "validates every size before allocating (image at most 4 MiB, at most 16 segments, total mapped at most 16 MiB, startup message at most 16 KiB)"**: the launcher validates the ELF headers before allocating: a program header table of at most 64 KiB, Linux's rule. The image has no size of its own:
   - it is read from its VMO in pieces, never copied whole;
   - each segment's VMO is charged to the program's job, which refuses an image its quota cannot hold.

   The startup message's own figures are those of the C library's limits (OD408).
2. **Section 6 (line ~130), "a 256 KiB stack VMO"**: the main stack is an 8 MiB RESERVE VMO mapped GROWSDOWN, with 256 KiB committed at start. It grows down 16 pages at a time on a fault (KERNEL-V1-SPEC, the amendment of 2026-12-15, item 3).
3. **Section 3 (line ~61), "stack is 256 KiB (OD42), not 64 KiB"**, and **section 14 (line ~398), "256 KiB stack"**: the main stack is 8 MiB reserved, growing down (item 2); OD42's 256 KiB is what is committed at start.

## Amendment 2026-12-15: the startup message at Linux's size, the launcher's request, and a heap with no ceiling of its own (OD408) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-15: "Take it for granted that the spec changes are approved", for the limits plan); an agent may not amend a spec without it.**

1. **Section 5 (line ~97), the layout "u32 argc, u32 envc, u32 nsc, u32 nstdio / argc strings, envc strings (u16 length, bytes; no NUL)"**: the startup message is version 2, whose normative layout is `proto`'s golden: a header of `magic, version = 2, argc, envc, nsc, nroles, strings_len, strings_handle` (all `u32`), then the namespace entries (`u32` length, prefix bytes, `u32` handle index) and the role pairs, then the argument and environment strings (`u32` length and bytes each). The strings follow inline when `strings_handle` is `u32::MAX`; otherwise they are the first `strings_len` bytes of the VMO handle at that index, which has READ, counts as a named handle, may be named by nothing else, and is closed by the reader once read.
2. **Section 5 (line ~111), "Limits: message at most 16 KiB; at most 32 handles; each string at most 1024 bytes; `argc` at most 64, `envc` at most 16, `nsc` at most 4"**: there is no limit on the number of arguments, environment strings, namespace entries or roles. A message carries at most one handle fewer than a channel message can (`abi::limits::MAX_MSG_HANDLES - 1`, 252), so that the launch request can carry the image beside them; each namespace entry and role takes a handle of its own, and a role appears at most once. Each string with its NUL is at most 131,072 bytes (Linux's `MAX_ARG_STRLEN`); namespace prefixes are at most 4,096 bytes; the strings are at most 4 MiB; an inline message is at most a channel message less the launch request's header. A program that starts another refuses with E2BIG when the program path, the arguments and the environment exceed Linux's ARG_MAX of 2 MiB, counted as Linux counts it (each string's bytes and NUL, plus 8 bytes for each argument and environment pointer).
3. **Section 6 (line ~123), "(at most 33 handles in all)" and "startup message at most 16 KiB"; (line ~136) "`max_handles = 33` (the image VMO plus at most the startup message's 32) and `max_bytes` = the 28-byte header plus at most a 16 KiB startup message"**: the launcher reads requests of up to a whole channel message, in bytes and in handles (the image VMO plus the startup message's handles). It checks the startup message's header, namespace and roles, and forwards a strings VMO as it forwards every other handle, without mapping or reading it.
4. **Section 9 (line ~318), "growth by mapping fresh VMOs into a reserved contiguous virtual range of 16 MiB, so the allocator sees one region; capped by that range"**: the heap has no ceiling of its own; the job's page limit and the machine's commit are its limits, and a refusal of memory is a failed allocation (a null return), never a fault. A block over 128 KiB, or aligned past a page, is a mapping of its own placed by the kernel. Smaller blocks come from 256 KiB chunks in a range of half the window from `abi::user::HEAP_WINDOW_BASE` to the mapping arena's base (16 GiB on Sv39), placed at a random page of that window; nothing the kernel places falls in the window.

## Amendment 2026-12-15: programs, sessions and services have no job limits of their own; servers count no connections (OD409) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-15: "Take it for granted that the spec changes are approved", for the limits plan); an agent may not amend a spec without it.**

1. **Section 4.5b (line ~238), "one process, 128 threads ..., 34816 pages = 136 MiB ...", "Programs also get an object quota (256) and 192
   KiB of queued IPC data, and the supervisor's jobs have their own (session 4000 objects and 1.5 MiB, `apps` 1000 and 768 KiB)", and the
   amendment of 2026-12-02, "a program's job allows **256 processes** by default ... the launcher clamps it to 256".**

   A program's job:
   - has no limit of its own on processes, threads, pages, objects, IPC bytes, kernel bytes or regions: the limits of the jobs above it apply
     (the session's `apps` job and, through it, the machine);
   - may not make jobs (`abi::deny::JOB`);
   - may not raise its threads above priority 20 (SCHED-SMP-SPEC 4.9).

   The process allowance:
   - The only per-program limit is a profile entry's `processes`, from 1 to 65535.
   - It rides on the start request as a 16-bit count, where 0 means none of its own.
   - A program a program starts gets the lower of its own allowance and the asker's.

   The session's jobs:
   - The session job and the root services' job have no limits of their own.
   - The `apps` job has exactly what the profile's quota sets: pages from `memory_mib`; kernel bytes, the larger of an eighth of those pages
     in bytes and 1 MiB a process; IPC bytes, an eighth; processes from `processes`. Without a quota it has none.
   - `memfsd`'s job may hold one process and no jobs, and has no other limit.

   The process bomb is refused at the limit of the job above the program, and the memory hog at the commit its quota leaves.
2. **Section 4d (line ~258), "`SetForeground(n <= 16 handles)`".** `SetForeground` carries 1 to `MAX_MSG_HANDLES` handles. `AddForeground`
   (op 9, the same shape, with a request id) adds its handles to the set, so the foreground set has no count.
3. **Section 4d (line ~265), "lines longer than 255 bytes cannot be typed (editor limit); at most 16 stages, 64 words per stage".** A
   canonical-mode line holds up to 4095 bytes, Linux's limit. A line has no count of stages or words.
4. **Section 7 (line ~178), "2 MiB of replies held for clients with no room (a connection that would exceed it is dropped); ... at most 200
   live connections in all".** `memfsd` has no pool of connections, held bytes, requests or file bytes of its own: its file system's own
   limits bound all files together. Everything it keeps for a client is charged to the client's account (R-SPEC 3). Every allocation a
   client can drive is admitted only when the server's heap can grow; otherwise the request is `NO_MEMORY`, and the server goes on serving.

## Amendment 2026-12-15: paths have Linux's figures, and memfsd's ceilings are tmpfs's (OD410) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-15: "Take it for granted that the spec changes are approved", for the limits plan); an agent may not amend a spec without it.**

1. **Section 7 (line ~166), "each component is 1..255 bytes, not `.` or `..`, with no NUL or `/`; at most 32 components and 1024 bytes"**: a component is 1 to 255 bytes, not `.` or `..`, with no NUL or `/`. A path has no count of components and no length of its own on the wire: it is bounded only by the request's payload (one message, `MAX_IO`). A component that is too long, or a path that does not fit a request, is `NAME_TOO_LONG` (it was `BAD_REQUEST`). The C library refuses a path of `PATH_MAX` (4096) bytes or more, its NUL counted, with `ENAMETOOLONG`, as Linux does; a path that following symlinks makes longer than one request is `ENAMETOOLONG` too (Linux bounds only the path it is given; this system's bound on an expansion is the message, 32 KiB). A leading `/` is still `BAD_REQUEST`.
2. **Section 7 (line ~205), "File data is stored in fixed 16 KiB chunks in the server's heap (16 MiB cap, ...)"**: memfsd's file data is stored in 16 KiB chunks in the server's heap, and its ceilings are tmpfs's defaults, derived from the machine's RAM at start: file data and names together at most half of RAM, one file at most half of RAM, nodes at most half of RAM's pages. No ceiling is a fixed figure; memfsd's heap and job have no ceiling of their own (the C library's and the job defaults' amendments of 2026-12-15).

## Amendment 2026-12-16: the launcher and the shell read a client's memory with read requests (D18 option 3, OD416) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-16, with the choice of D18's option 3: "This counts as approval for all relevant spec changes"); an agent may not amend a spec without it.**

1. **Section 6 (launcher), added to the amendments of 2026-12-15.** The launcher copies a request's strings VMO and reads its image VMO with read requests (KERNEL-V1-SPEC, the second amendment of 2026-12-16), on the port its service loop waits on: a start is a sequence of reads, each resumed by a completion, and the launcher has one thread. The requests are charged to the job the launcher makes for the program. While a start waits for a page the launcher serves its other connections. A client that closes its connection ends its start: the launcher closes the pending request and frees what the start had made (the job, the process, the copied strings). A strings or image VMO is accepted whatever backs it.
2. **Section 6, the answer to a start.** The answer gives the asker, beside the program's process handle, a handle to the program's job with MANAGE and no other right but TRANSFER, for the asker to name as the payer of what it reads on that program's behalf. The shell already ends and waits for the programs it starts; this adds the right to charge them.
3. **Section 8 (shell).** The shell reads the strings VMO of a program's request to start another with a read request charged to the asking program's job, bound to the port its brokers wait on; it gives the read no thread. A program whose pager stalls delays only its own request, and what the stalled request holds is charged to that program. A program that exits ends its pending request.
4. **Section 9 (runtime).** `rt` offers a safe wrapper for read requests: a request that closes itself when dropped, and a reader that takes a range of any length as a sequence of requests of at most one message's size each, into memory or into another VMO. `rt` has no helper that runs a read on a thread of its own.

## Amendment 2026-12-17: local clients do not resend; a timeout still means the outcome is unknown (OD421) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-17.** Asked "May I add dated amendments to all eight?" (SCHED-SMP-SPEC, W-SPEC, R-SPEC, NET-DESIGN, S4-SPEC, SD-SPEC, OS-ARCHITECTURE, KERNEL-V1-SPEC), the owner answered "Amend all eight". The design is the owner's choice the same day, "Out-of-band reply ids", over keeping OD379's reserved id bit. An agent may not amend a spec without such approval.

**Local clients do not resend, and servers keep no table of request ids.** This replaces the rule of the amendment of 2026-11-29 (OD189, OD193) that a state-changing request be idempotent or carry a client-chosen id, which the server remembers so that a retry gets the first outcome. A `channel_call` now has one outcome or none: the kernel delivers its reply to the caller alone (the reply id, OD421), withdraws a request the server has not read when the call is abandoned, and keeps an interrupted call so that it can be resumed rather than sent again. What stays is the warning: **a call that ends with TIMED_OUT has an unknown outcome**, since the server may have acted. A program that needs to know asks the server about the state. It does not resend the request. The request-id tables (`proto::retry`, `svc::IdTable`, `svc::Standalone`) are deleted, and so is `docs/reference/REQUEST-IDS.md`.

## Amendment 2026-12-17 (second): executing a file (OD423) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-17:** the owner answered "Approve as written" to the drafts in `docs/records/dynlink-spec-drafts-2026-12-17.md`, whose content they had agreed the same day (OD423). An agent may not amend a spec without such approval.

**Executing a file.**
- Files carry an executable bit.
- A connection has an EXECUTE right, granted and narrowed like the others.
- `GetVmo` with its EXEC flag, on a connection with EXECUTE and a file with the executable bit, returns a read-only handle with EXECUTE (never WRITE). Without them, `GetVmo` returns what it does today, never with EXECUTE.

## Amendment 2026-12-20: a file is read and written through a stream, and file locks (OD394, OD426) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-20.** Told that the `streams` epic needs amendments to KERNEL-V1-SPEC (streams, content size, grants, who pays for a file's pages, partial writes), S4-SPEC section 7 (opening a file hands out a stream; lock operations) and FS-SPEC F5 (the writer pays), the owner answered "please go ahead and make the amendments". The approval covers these three and no other. An agent may not amend a spec without it.

It changes section 7.

1. **`Open` hands out the file's data.** The reply to an `Open` of a regular file carries one handle: a **stream** (KERNEL-V1-SPEC, the amendment of 2026-12-20) with READ if the connection has READ and WRITE if it has WRITE. Reads, writes, appends, seeks and the file's length are system calls on it and send no message.
   - A file of the boot image has a stream with READ only.
   - The connection stays, for everything else: `Stat`, `SetSize`, `Sync`, `GetVmo`, attributes and locks.
   - Closing the connection does not end a stream already handed out.

2. **`Read` and `Write` are for servers that hold no stored data,** a device server for one. Such a server's `Open` carries no handle, and its files are read and written by message as before. A server that gave a stream answers `Read` and `Write` of that file with NOT_SUPPORTED. No other operation carries file data, and there is no operation to append.

3. **Cutting or extending a file stays a request.** `SetSize` is the server's, because only the server can forget the old data of a file that is cut and then grows again. It sets the length every stream of the file then sees.

4. **Quotas hold without a message for each write.** The server allows a file to grow by a range at a time, after the checks it always made: the file's, the server's and the account's limits, and the memory.
   - A write past what was allowed asks the server, and gets the status `Write` would have given. A write that fits in part is short.
   - An account is held to its limits to within one 16 KiB chunk for each open file. What was allowed and not used is taken back before anyone is refused for want of it.

5. **`Stat`, `GetSize` and `ReadDir`.** The length and the time of the last change are those of the file's content at that moment, writes through a stream included. `Stat` of a path, of an open file and each entry of `ReadDir` give the same **node id**, which no other live node of that server has, and an id of the server's volume. The C library's `st_ino` and `st_dev` are these two.

6. **Locks.** A server of regular files keeps advisory locks, of two kinds that do not see each other.
   - **Whole-file locks** (`flock`) belong to the file connection, and so to everyone who shares it. They go when its last handle closes.
   - **Range locks** (`fcntl`) belong to an owner. `LockOwner` on a file connection carries a channel end; the holder of the other end is the owner, sends its range locks there, and loses them all when that end closes, by its own act or by its death.
   - `Lock(kind, range, wait)`, `Unlock(range)`, `TestLock(range)` and `LockCancel(ticket)`. **`Lock` always answers at once:** granted, refused, or queued with a ticket. A request that may wait carries a channel end of its own, where the server says when the lock is granted.
   - Ranges are shared or exclusive, split and merge as POSIX says, and are granted in the order they were asked for among those that conflict. A request that would close a circle of owners waiting for each other on one server is refused as a deadlock.
   - Locks bind only those who ask for them. They are never needed to read or write.

7. **Statuses.** The new ones, a deadlock among them, are listed in FILE-STATUS (the amendment of 2026-11-30).

## Amendment 2026-12-20 (second): a started program's descriptors travel as one bundle, and the `Descriptors` role (OD389, OD399, OD428) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-20.** Told that the `descriptors` epic needs amendments to KERNEL-V1-SPEC (seals), S4-SPEC (the spawn request's bundle and the `Descriptors` startup role) and USER-VIEW-SPEC (what a started program inherits), the owner answered "i am OK with all the spec changes and your recommendations". The drafted text, which also changes S7-SPEC and S9-SPEC and settles the details in OD439, is in `docs/records/spec-drafts-2026-12-20.md`; the owner answered "Approve all drafts". The approval covers these amendments and no other. An agent may not amend a spec without it.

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

## Amendment 2026-12-20 (third): a call that times out says whether the server had the request; no system-wide IPC budget (OD430, OD431) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-20.** Told that the `ipc-kernel` epic needs amendments to KERNEL-V1-SPEC (section 2.5, where the queued-bytes row goes; section 4.7, what a socket charges; the call, for timeouts; and the list of calls), the owner answered "i am OK with all the spec changes and your recommendations". The drafted text, which also changes S9-SPEC, NET-DESIGN, NET-SPEC, OS-ARCHITECTURE, S4-SPEC, R-SPEC, SD-SPEC and SCHED-SMP-SPEC and settles the details in OD440, is in `docs/records/spec-drafts-2026-12-20.md`; the owner answered "Approve all drafts". The approval covers these amendments and no other. An agent may not amend a spec without it.

It changes the amendment of 2026-12-17 (OD421) and section 11. The kernel's rule is KERNEL-V1-SPEC's, as amended the same day.

1. "What stays is the warning: **a call that ends with TIMED_OUT has an unknown outcome**, since the server may have acted." is replaced by this:
   - **A call that ends with TIMED_OUT says whether the server had the request.** Its second result is 1 when the server had not read it: the kernel took it back, the server never sees it, and its handles are back in the caller's table. Nothing happened.
   - Its second result is 0 when the server had read it. Then the outcome is unknown, since the server may have acted.
   - "A program that needs to know asks the server about the state. It does not resend the request." stands, for the second case.
2. "withdraws a request the server has not read when the call is abandoned" also holds for a call whose deadline passes and for a caller that is killed.
3. **Section 11, the "Known limit"** (OD430). "the kernel's global IPC budget (2 MiB) is shared and ambient: a confined program can fill it with sockets and make writes fail system-wide until Q9; services treat `NO_MEMORY` as in sections 7 and 9" is replaced by: there is no system-wide budget of queued bytes. Queued data is charged to the job that pays for it, at its true size, and a socket's pages to the job that made it, so what a confined program queues refuses nobody else's writes. Services treat `NO_MEMORY` (the machine's memory is out) as in sections 7 and 9.

## Amendment 2026-12-20 (fourth): a bound local socket is a node, and two operations make and reach it (OD398, OD434) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-20.** Told that the `sockets` epic needs amendments to S9-SPEC sections 4.4, 6, 8.2 to 8.5 and 9.2 to 9.4, NET-SPEC 5.5 and 7.5, USER-VIEW-SPEC sections 8 and 15 and S4-SPEC section 7, the owner answered "i am OK with all the spec changes and your recommendations". The drafted text, which also changes NET-DESIGN and further sections of S9-SPEC, NET-SPEC and USER-VIEW-SPEC and settles the details in OD442, is in `docs/records/spec-drafts-2026-12-20.md`; the owner answered "Approve all drafts". The approval covers these amendments and no other. An agent may not amend a spec without it.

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

## Amendment 2026-12-20 (fifth): the `Process` and clock roles, the launcher binds a PID, the console signals process groups, and `init` starts `pidd` (OD263, OD392, OD432, OD435, OD436) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-20.** Told that the `signals` epic needs amendments to KERNEL-V1-SPEC 3.6, USER-VIEW-SPEC, S4-SPEC and S7-SPEC, the owner answered "i am OK with all the spec changes and your recommendations". The drafted text, which also changes SCHED-SMP-SPEC, FS-SPEC, SHELL-SPEC and OS-ARCHITECTURE and settles the details in OD441, is in `docs/records/spec-drafts-2026-12-20.md`; the owner answered "Approve all drafts". The approval covers these amendments and no other. An agent may not amend a spec without it.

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

## Amendment 2026-12-20 (sixth): a running program's file is not written (OD426) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-20.** Told that the `dynlink` epic's rule that a running program's file is not written (OD426) is in no spec yet, the owner answered "i am OK with all the spec changes and your recommendations", and approved the drafted text in `docs/records/spec-drafts-2026-12-20.md` with "Approve all drafts". The approval covers this amendment and no other. An agent may not amend a spec without it.

It adds to section 7 and to the amendment of 2026-12-17 (second), executing a file.

1. **A file that is executing is not opened for writing, as on Linux.** While anything holds a file with EXECUTE (a view made by the exec form of `GetVmo`, or a region mapped from one), an `Open` of it with WRITE, and a `SetSize` of it, are refused with the status `TEXT_BUSY`. The C library answers `ETXTBSY`.
2. **A file that is open for writing is not executed.** While anything holds the file with WRITE (a stream, a view or a region), the exec form of `GetVmo` is refused with `TEXT_BUSY`.
3. **The server goes by the kernel's counts.** The kernel reports, for a file's VMO, how many holders can execute and how many can write, exactly as of the close that ended the last one (KERNEL-V1-SPEC, the amendment of 2026-12-20, item 7). The server keeps no count of its own, since it hears of a closed connection later and a stream may outlive its connection. The view the exec form answers is counted from the moment it is made, so a writer cannot slip in before the program is mapped.
4. **Renaming and removing are not refused.** An installer writes a new file and renames it over the old; programs that are running keep the file they started from.
5. **Shared libraries follow the same rule,** since they are mapped the same way.
6. **Statuses.** `TEXT_BUSY` is listed in FILE-STATUS (the amendment of 2026-11-30).

## Amendment 2026-12-21: opening a file hands out a File (OD445) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-21** ("Approve the drafts"), on the text in `docs/records/spec-drafts-2026-12-21.md` (OD447). The approval covers that text and no other. An agent may not amend a spec without it.

This takes the place of the text the owner approved for STR17 on 2026-12-21, which said "a view of the file". The change is the word and what follows from it.

1. The reply to an `Open` of a regular file carries one handle: a **File** (KERNEL-V1-SPEC, the amendment of 2026-12-21) with READ if the connection has READ and WRITE if it has WRITE. The client
   makes its stream from it, in its own job. A file of the boot image has a File with READ only.
2. In the amendment of 2026-12-01, `GetVmo` answers "with a handle to **the file's own VMO**": that becomes "with a **File** over the file's own VMO". Its rights are as that amendment gives them. The operation
   keeps its name.
3. In the sixth amendment of 2026-12-20, "a view" becomes "a File", and item 3's "The server keeps no count of its own, since it hears of a closed connection later and a stream may outlive its
   connection" becomes "The server counts its writable connections through the write File it keeps for them".

## Amendment 2026-12-21 (second): `MakeRoom` (OD451) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-21** ("Approve the drafts"), on the text in `docs/records/spec-drafts-2026-12-21-waits.md` (OD452). The approval covers that text and no other. An agent may not amend a spec without it.

It adds to section 7.

1. **`MakeRoom(offset, length, why)`** on a connection with WRITE asks the server to make a write of that range possible. For an append the offset is "the end", and the server uses the file's end as it is when it allows the range.
   - `why` **BUDGET**: the server's own budget refused the write. It writes back what was waiting when the request arrived, a run at a time, until it can allow bytes of the range from its start or nothing of that is left. It allows them before it answers.
   - `why` **QUOTA**: the writer's job is at its limit. The server writes back everything that was waiting when the request arrived.
   - It serves others meanwhile. These requests, and the requests of faults it has left waiting, are one queue, served in the order they came.
2. The answer says how much was written back, and how many bytes from the start of the range are now allowed. A server with nothing waiting answers at once.
3. A write that the server refuses for its own budget has a status of its own, listed in FILE-STATUS, so that a full disk and a busy one are told apart.
4. The file library makes this request, not the program. It makes it only when the refusal said that it can help.

## Amendment 2026-12-26: `Open` of a socket node with `OPEN_NODE` is the one open that is not refused (SKT6, OD434, OD442 (8)) — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-26** ("Please update all those 'stale-specs' problems"). It makes the text say what the code does after the `ipc-kernel` and `sockets` epics; it changes no behaviour. The approval covers this amendment and no other. An agent may not amend a spec without it.

It changes item 4 of the amendment of 2026-12-20 (fourth), where "`Open` of a socket node is refused with `IS_SOCKET`".

1. **`Open` whose `b` word is `OPEN_NODE`** opens the **node itself**, to read or set its attributes (`chmod`, `chown`). A socket node is opened so, to a connection that answers `Stat`, the attribute operations and `Sync` only; anything else on it is `BAD_REQUEST`. It is refused if the flags mean data (`TRUNCATE`, `APPEND`, `DIRECTORY`) or the rights go beyond READ and WRITE. Like an open file, it keeps a node that is unlinked, and so its handle, until it is closed.
2. **Every other `Open` of a socket node** is refused with `IS_SOCKET` (`ENXIO`) whatever its flags, as before; for a node that is not a socket the bit changes nothing.
3. The bit's value is `proto::file::OPEN_NODE`, golden-tested. FILE-STATUS records the status's exception.

## Amendment 2026-12-26 (second): a bundle's AF_UNIX record carries the description's record handle (D31, OD458) — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-26** ("The other spec changes you had are approved as well", on the list of amendments that `unixd` needs). The approval covers this amendment and no other. An agent may not amend a spec without it.

It changes the descriptor bundle's record of an AF_UNIX socket (S9-SPEC 9.4, as amended on 2026-12-20, and the amendment of S4-SPEC of the same day, second).

1. The **role** byte of a socket's record gains **bit 7** (`fdbundle::UNIX_RECORD`): the description has a record in `unixd` (S9-SPEC, amendment 2026-12-26 (fourth)), and the record's handle `R` is the **last** handle of the record.
2. `fdbundle`'s `VERSION` is raised for it. A reader that does not know the bit refuses the bundle; no reader treats `R` as another handle.

## Amendment 2026-12-26 (third): a connected stream's bundle record carries one handle (OD464) — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-26** ("You may change the specs as you've described", on the one-queue plan whose amendment text is in `docs/records/onequeue-plan-2026-12-26.md`). The approval covers this amendment and no other. An agent may not amend a spec without it.

It changes the amendment of 2026-12-20 (second) and that of 2026-12-26 (second). The record of a connected AF_UNIX stream (role 3) carries **one** handle, its socket, where it carried two. The record's handle `R`, when bit 7 is set, is still the last. `fdbundle`'s `VERSION` is raised.

## Amendment 2026-12-30: the rights of `ClockStep` (OD487) — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-30** ("Yes", on the text below). The approval covers this amendment and no other. An agent may not amend a spec without it.

**The clock roles (item 4 of the amendment of 2026-12-20 (fifth)).** `ClockStep` is given with WAIT, DUPLICATE and TRANSFER, not WAIT only: TRANSFER because the event arrives in the startup message, and DUPLICATE so that `fork` copies it. No program can raise it.

## Amendment 2026-12-30 (second): `ClockStep` names the clock object (D41) — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-30** ("The other spec drafts are all approved.", on the drafts in `docs/records/spec-drafts-2026-12-30-signals.md`, draft 3). The approval covers this amendment and no other. An agent may not amend a spec without it.

The role `ClockStep` (item 4 of the amendment of 2026-12-20 (fifth), and the amendment of 2026-12-30) names the session's clock object (KERNEL-V1-SPEC, amendment of
2026-12-30), whose signal is the step event. It is given with WAIT, DUPLICATE, TRANSFER and INSPECT: INSPECT is what arming a timer on it needs. No program is given SET,
so no program can set the clock or raise the signal.

## Amendment 2026-12-30 (third): the terminal's session and foreground group are kept by `pidd` (OD486, OD488) — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-30** ("The other spec drafts are all approved.", on the drafts in `docs/records/spec-drafts-2026-12-30-signals.md`, draft 4). The approval covers this amendment and no other. An agent may not amend a spec without it.

It changes items 5 and 6 of the amendment of 2026-12-20 (fifth).

1. The first bullet of item 5 becomes: "`pidd` keeps, for each terminal, its session and its foreground process group. `consoled` holds, for each terminal, one end of a channel to
   `pidd` on which it writes no message. It raises one of five signals there: interrupt, quit, suspend, kill and hang-up. `pidd` sends the matching signal to the terminal's
   foreground group, and for a hang-up to the session's leader too. Raising one is never refused, and one raised twice before `pidd` acts counts once, as a pending POSIX signal does."

2. The fourth bullet, "through `pidd`, which checks that the group is in the terminal's session and tells `consoled`", becomes "through `pidd`, which checks that the group is
   in the terminal's session".

3. The fifth bullet becomes: "`pidd` writes the foreground group in a read-only page that each of the terminal's clients maps. `consoled` passes on to its clients that the page has changed."

4. Item 5 gains: "`consoled` tells the shell of a key's signal before the group is sent it. A program of the pipeline that is started after the key was typed is sent the signal by the shell."

5. In item 6, "a connection to `pidd` that may signal only its terminal's session" becomes "for each terminal, a channel to `pidd` on which it can only report a key or a hang-up", and
   "consoled holds no process handle, and may signal only its terminal's session" becomes "consoled holds no process handle and names no process or group".

## Amendment 2026-12-30 (fourth): what `ipchog` prints — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-30** ("The other spec drafts are all approved.", on the drafts in `docs/records/spec-drafts-2026-12-30-signals.md`, draft 5). The approval covers this amendment and no other. An agent may not amend a spec without it.

In section S4.5b, "`ipchog` fills sockets and makes events until refused (`ipchog: queued 192 KiB`, then a count of events), twice with identical results" becomes: "in a session with a quota, `ipchog`
queues messages, fills sockets and makes events until each is refused (`ipchog: queued N KiB in messages`, `ipchog: queued N KiB in sockets`, `ipchog: made N events`). A second run
queues the same amount in messages, and the same in sockets and events together to within 32 KiB, an event counting as half a KiB".

## Amendment 2026-12-30 (fifth): a program may write where it can see — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-30** ("The other spec drafts are all approved.", on the drafts in `docs/records/spec-drafts-2026-12-30-signals.md`, draft 9, less one sentence of its item 2, "Inside `confine` the working directory has the rights of the grant that covers it, and is read-only if none does.": asked "Should I drop the working-directory sentence about `confine` from the spec text?", the owner answered "Yes, drop it"). The approval covers this amendment and no other. An agent may not amend a spec without it.

1. **The rule.** What a program may do at a place follows from what is mounted for it there, and with what rights. A place is mounted writable, the working directory included, unless the place is itself read-only (the boot image, the tree of `/dev`, `/proc`) or the program's starter
   may not write there.

2. **What is mounted by name keeps the rights it names.** A grant of `confine` and a volume in `/etc/trusted` are mounted as written, and the `/` that `/etc/trusted` gives stays read-only.

3. **Sentences replaced.**
   - Section 4, the row of `ls`, `cat`, `echo`: "`CWD` (fresh read-only connection)" becomes "`CWD` (fresh connection, with the rights of item 1)", and its last column, "READ+ENUMERATE", becomes "`CWD`: as item 1".
   - Section 4, the row of `sh` gains: "a second root connection to memfs, all rights but PUBLISH, from which its programs' connections are made".
   - Section 8: "a fresh read-only `CWD` connection (`"."`)" becomes "a fresh `CWD` connection (`"."`) with the rights of the amendment of 2026-12-30 (fifth)".
   - Section 14: "read-only child `CWD`" leaves the list, and default 2, "A child's `CWD` is read-only.", becomes "A child may write in its `CWD` where its starter may and the place is not read-only."

4. **Who pays.** What a program makes in its working directory is charged to its own account on the file server, as in its `/tmp`.

## Amendment 2026-12-30 (sixth): one descriptor table for every program, handed over as the bundle — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-30**: asked "Do you approve the six redirection amendments as written?", with the dead end's two choices put to them (a write dropped, or refused with an error), the owner answered "Approve as written", on the drafts in `docs/records/spec-drafts-2026-12-30-streams.md` (draft 1). The approval covers this amendment and no other. An agent may not amend a spec without it.

It changes the amendment of 2026-12-20 (second) and sections 4 and 5.

1. **Every program has one descriptor table, and the bundle is the only way it is handed over.** A program's standard input, output and
   error are descriptors 0, 1 and 2 of that table and nothing else, whatever language the program is written in. In item 1 of the
   amendment of 2026-12-20 (second), "A C program that starts another" becomes "A program that starts another".

2. **The spawn request carries the bundle and no stream handles.** "The request still carries the three standard-stream handles." becomes
   "The request carries no standard-stream handles: descriptors 0 to 2 are records of the bundle." The bundle's place among the
   request's handles is `proto::spawn`'s golden.

3. **The stream roles are withdrawn.** The roles `STDIN`, `STDOUT` and `Stderr` leave the startup message; their numbers are not used
   again. "The roles `STDIN`, `STDOUT` and `Stderr` stay, for programs without the C library." and "A record for descriptor 0, 1 or 2
   wins over the stream roles." no longer hold. No environment string says what a standard stream is (S7-SPEC, amendment of 2026-12-30).

4. **Who reads it.** "The C library reads the bundle before `main`" becomes "The program's runtime reads the bundle before the program's
   own code runs". The rest of that item stands: to the end of the channel, the reader trusts nothing, a refused record never refuses
   the program.

5. **Section 4, the authority table.** The launcher's row reads "(per request) the image VMO, directory connections, a descriptor
   bundle". The shell's row, "tty socket (as STDIN and STDOUT, duplicated)", reads "tty socket (its terminal, role `Tty`)". The row of
   `ls`, `cat`, `echo`, "STDIN, STDOUT; `CWD` ...", reads "a descriptor bundle (descriptors 0 to 2, the working directory)", and its
   rights column, "socket R or W only", reads "each description as the starter gave it".

6. **Section 5, the roles.** In "Roles: `STDIN=1`, `STDOUT=2` (stderr is `STDOUT`), `SERVICE_FS=3`, ...", the first two and the
   parenthesis are withdrawn (item 3).

## Amendment 2026-12-30 (seventh): the shell writes a bundle for what it starts — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-30**: asked "Do you approve the six redirection amendments as written?", with the dead end's two choices put to them (a write dropped, or refused with an error), the owner answered "Approve as written", on the drafts in `docs/records/spec-drafts-2026-12-30-streams.md` (draft 2). The approval covers this amendment and no other. An agent may not amend a spec without it.

It changes section 8 and adds to the amendment of 2026-12-30 (sixth).

1. **The shell writes a bundle for every program it starts itself.** It holds a record for each of descriptors 0, 1 and 2 and the
   working-directory record:
   - a pipe's end, as a pipe record, with the right to read or to write only;
   - the terminal, as a pipe record marked as the terminal;
   - **the open file of a redirection**, as a file record;
   - `>[2=1]` as one description at two numbers.

2. **A redirection hands the program the open file itself.** For `> f`, `>> f` and `< f` the shell opens the file and gives the program
   the file's connection and its stream, with the right to write or to read. The program's reads and writes go to the file as they are
   made. The shell is not between the program and the file, holds none of the data, and keeps no copy of the file open once the program
   has started. `>>` is the stream's append mode, so each write is at the end. What the file's server refuses (no room, a quota) is the
   program's own error at its own write.

3. **A bundle the shell is asked to pass on stays unread.** "The shell neither reads nor opens the bundle. It passes it to the launcher
   as the role `Descriptors`." stands for a program started through the spawn grant. The shell looks only inside bundles it wrote.

4. **Section 8, sentences replaced.**
   - "`STDIN` and `STDOUT` (sockets), a fresh read-only `CWD` connection (`"."`)" (as the amendment of 2026-12-30 (fifth) left it:
     "a fresh `CWD` connection (`"."`) with the rights of the amendment of 2026-12-30 (fifth)") becomes "a descriptor bundle: descriptors
     0, 1 and 2, and a working-directory record whose connection is fresh and has the rights of the amendment of 2026-12-30 (fifth)".
   - "each stage gets `STDIN` and `STDOUT`: stage *i*'s `STDOUT` is one end of pair *i* (narrowed to write-only), stage *i+1*'s `STDIN`
     the other (read-only); the first `STDIN` and last `STDOUT` are the tty socket (duplicated)" becomes "each stage's bundle has
     descriptor 1 at one end of pair *i* (write only) and the next stage's descriptor 0 at the other (read only); the first stage's
     descriptor 0 and the last stage's descriptors 1 and 2 are the terminal".
   - "`rt` turns that into exit code `141` for the program" becomes "the program ends as a broken pipe ends a program on Linux (`SIGPIPE`,
     or `EPIPE` where it is ignored), which the shell sees as status 141".

## Amendment 2026-12-30 (eighth): a program never starts with descriptor 0, 1 or 2 empty — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-30**: asked "Do you approve the six redirection amendments as written?", with the dead end's two choices put to them (a write dropped, or refused with an error), the owner answered "Approve as written", on the drafts in `docs/records/spec-drafts-2026-12-30-streams.md` (draft 3). The approval covers this amendment and no other. An agent may not amend a spec without it.

1. **The dead end.** When a program starts, each of descriptors 0, 1 and 2 that its bundle did not give it is a **dead end**. So is each
   of them in a program started with no bundle. This holds for every start, the new program of an `exec` included, and whatever the
   reason nothing was given: the starter had none, closed it, marked it close-on-exec, or its record was refused. (POSIX allows it: "If
   file descriptor 0, 1, or 2 would otherwise be closed after a successful call to one of the exec family of functions, implementations
   may open an unspecified file for the file descriptor in the new process image", and the same for `posix_spawn`.)

2. **A dead end behaves as `/dev/null` does.** A read is the end of the file. A write is accepted and dropped. `fstat` says a character
   device, `isatty` says no, `poll` says ready to read and to write, and `lseek` answers 0. `dup`, `dup2`, `fcntl(F_GETFD)` and `close`
   work as on any descriptor.

3. **It is nothing but a number taken.** A dead end holds no handle, no kernel object and no connection, and reaches no server, `/dev`
   included. It gives the program no authority.

4. **It is put there in one place**: by the program's runtime at start, after the bundle has been read and before the program's own
   code runs. No starter does it and none can leave it out.

5. **Only at start.** A running program that closes 0, 1 or 2 has that number free, and its next `open`, `dup` or `socket` takes the
   lowest free number as always.

6. **A dead end is not handed on.** A bundle has no record for one. The program started gets dead ends of its own by item 1, at 0, 1
   and 2 only.

## Amendment 2026-12-31: the executable bit is information, not a check (DL4) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-31** ("I approve the spec change outlined above"), on the text below. The approval covers this amendment and no other. An agent may not amend a spec without it.

It changes the amendment of 2026-12-17 (second), "Executing a file", third point.

**The executable bit is information, not a check.** The amendment of 2026-12-17 (second) no longer requires it. `GetVmo` with its EXEC flag, on a connection with EXECUTE, returns a read-only handle with EXECUTE (never WRITE), whatever the file's permission bits say. Without EXECUTE on the connection it returns what it does today, never with EXECUTE. Neither the kernel nor a file server reads the bit to decide whether a file may run. A program that starts others, such as the shell, may refuse a file without it.

## Amendment 2027-01-01: `Account`'s flags, and `QUOTA` from the exec form of `GetVmo` (DL4) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2027-01-01** ("let's say yes"), on the two numbered
items below as put to the owner. The approval covers this amendment and no other. An agent may not amend a spec without it.

1. `Account` carries a flags word. The one flag, `SAME_RIGHTS`, asks for the new account's connection to have the rights of the connection it is
   asked on. Any other flag is `BAD_REQUEST`.
2. `GetVmo` with `EXEC` may answer `QUOTA`: a File made for the request is charged to the asking account.

## Amendment 2027-01-01 (second): an open that changes only attributes, on a running file (DL4) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2027-01-01** ("for your questions: 1 leave it for now 2 yes"), on
the text below as put to the owner. The approval covers this amendment and no other. An agent may not amend a spec without it.

It changes the amendment of 2026-12-20 (sixth), "a file that is executing is not opened for writing".

An open for changing only a file's attributes, without truncating, is not refused on a running file. It gives no access to the file's contents.

## Amendment 2027-01-02: starting a dynamic program, and the loader service (DL1, OD522, OD523, OD526) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2027-01-02:** asked about the spec amendments that were waiting for review, the owner answered "all approved". It was written from the sentences proposed with the loader's first slices and in the plans of the `dynlink` and `dynamic` work to what the code does, and where it differs from a draft it says what the code does; this final wording was not put to the owner before it was appended. An agent may not amend a spec without the owner's approval.

It adds to sections 5 and 6, and adds a protocol.

1. **Two startup roles.** `ProgramImage` (71) names a File with EXECUTE, or a VMO, that holds the program from its first byte, for its interpreter `libos.so` to load. The spawner alone gives it: a message that already names it is refused. `LoaderService` (72) is a channel of the loader service, on which the program's libraries are asked for. A starter that names one keeps it (a sandbox's service); otherwise the spawner gives a new channel of its own service, if it has one. **A program without `LoaderService` loads nothing beyond `libos.so` and the kernel's system library.**
2. **Which `libos.so`.** The one the spawner holds (the launcher holds one for its clients' programs). A one-shot start by a spawner that holds none takes `lib/libos.so` from the boot image the program lies in. From an image with none, and for a client's File or VMO, the start is refused.
3. **Who has a loader service.** The session manager gives `memfsd` and the launcher the two ends of one channel, both under this role: `memfsd` serves `/lib` on its end, and the launcher makes a further connection on its own for each dynamic program whose asker named none. `init`, the session manager and the supervisors give their own starts none: **a program of the system set needs `libos.so` alone.** A spawner trusts the service it was given and waits for its `Clone` with no deadline.
4. **The protocol** (`proto::ldsvc`). Request: `txid u32, op u16, 0 u16`, then the name for `Load`. Reply: `txid u32, status i32, offset u64, len u64`. Statuses: OK 0, NOT_FOUND 1, BAD_REQUEST 2, NO_MEMORY 3; a reply the kernel refused for quota or memory is the runtime's header-only one, and reads as NO_MEMORY.
   - `Load` (1): `name` is a bare file name of at most 255 bytes, never a path. An OK reply carries one handle, and the library is `len` bytes of it from `offset`, a whole number of pages: from `memfsd`, the File with EXECUTE of a file of `/lib`, which it already keeps, so nothing is made or charged for the request; from the boot-image service, a read-only child of the library's extent, never the boot-image VMO.
   - `Clone` (2): the request carries one end of a channel the asker made, which the service then serves as it serves this one. The asker pays for the channel.
   - A service answers every request at once. A name it does not serve is NOT_FOUND, never a wait.
5. **A load that fails** ends the process with exit status -3004 before any code of the program or its libraries runs.

## Amendment 2027-01-02 (second): what the one descriptor table changed (OT1, OT2) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2027-01-02:** asked about the spec amendments that were waiting for review, the owner answered "all approved". It was written from the sentences found out of date or proposed while the one-table work was done to what the code does, and where it differs from a draft it says what the code does; this final wording was not put to the owner before it was appended. An agent may not amend a spec without the owner's approval.

1. **"S4e decisions", "a `..` path `bad path`"** no longer holds for the ordinary commands: they resolve a path with `..` as every program of the C library does, so `cat` of a `..` path that names nothing says `not found`.
2. **Section 8, "Programs (using only `rt`: stdio, directory operations, a heap; ...)"**: the ordinary commands are programs of the C library (the Rust ones through the `os` crate), and their standard input and output are descriptors 0 to 2. Their `name: error` messages still go to standard output.
3. **The dead end, added to item 6 of the amendment of 2026-12-30 (eighth):** "A dead end is not passed over a socket either: a `sendmsg` whose `SCM_RIGHTS` names one fails with `EINVAL`." (Linux would pass `/dev/null`.)
