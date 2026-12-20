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
