# USER-VIEW-SPEC: the command-line view of the system (specification, draft v0, 2026-11-15)

Version: v0, 2026-11-15, from the design discussion with the owner, with later decisions marked inline. It covers what
the system looks like from a command line, whether the one looking is a person at a console or software: the POSIX
surface and which existing programs should work, the filesystem as a program sees it, the terminal, sessions and
login, and the shell (detailed in `SHELL-SPEC.md`, which this file does not repeat).

Labels used throughout. **Decided**: the owner answered yes in the discussion. **Proposal**: the drafter's, needs a
yes. **Open**: deliberately undecided (collected in section 15). Nothing here is in the decision log
(`OS-ARCHITECTURE.md` section 17) until section 14's entries are accepted. Where this file amends an existing
decision it says which (OD11 and OD20, mainly).

Basis: `OS-ARCHITECTURE.md` sections 6.3, 10, 12 (namespaces, `fork` room, the file protocol, symlinks, unions),
OD8, OD11, OD19, OD20, OD67, OD73, OD97 (the service directory, `/svc`), OD84 (accounts), `FS-SPEC.md` (doofs: no
hard links, no users or modes on disk, attributes wanted), `S7-SPEC.md` (the C libc), and the current `consoled`,
`proto::tty` and `init/src/bin/sh.rs`.

## 1. Principles

* **P1 (Decided).** The native interface is **handles plus service protocols**. The filesystem tree holds
  **adapters** over it: `/proc`, `/net`, the sockets in `/run`, parts of `/dev`, and the libc's POSIX calls
  (`*at`, `fork`/`exec`) are renderings of native things for byte-oriented software. A program without an adapter still
  works natively. No operation may be reachable through an adapter that is not reachable through the handle.
* **P2 (Decided).** **POSIX is a porting surface, not a personality.** We provide what a named corpus of real
  programs needs, measure it, and write down what we refuse. "Works" means a gate in section 3, not a feeling.
  Small, documented patches to a port are acceptable; highly tuned software may not work, and that is fine.
* **P3 (Decided).** **Every process has its own view.** What a program sees is its **namespace table** (section 5),
  built by whoever launched it. There is no global root that programs truly see. The Docker and Plan 9 model.
* **P4 (Decided).** **Servers never see identities** (INVARIANTS H5). A "user" is a profile (section 10). Sharing is by
  handle. Advisory uid, gid and mode exist for POSIX compatibility and enforce nothing.
* **P5 (Decided).** **Pipelines carry bytes.** Structure lives in the shell's values and in service protocols, and is
  converted at the edges (`SHELL-SPEC.md`).

## 2. Two runtimes (OD19, refined; **Proposal**)

OD19 has a native Rust runtime (`rt`, `no_std`, capability-native) and a C libc. We add: **a Rust `std` for our target as
a Unix-family target on top of the C libc** (the Redox pattern), because the ecosystem's crates (`libc`, `nix`,
`rustix`, `uucore`) assume a Unix target. Native programs written for this OS stay on `rt`. This makes the libc a
load-bearing layer, not a thin shim, and is a precondition for uutils, cargo and rustc. A native `std` that is not
Unix-family would not compile uutils.

## 3. Porting targets (Decided as direction; the ladder is a **Proposal**)

| Tier | Targets | What it forces |
|---|---|---|
| A | Lua, SQLite, BusyBox (NOMMU build), tcc, a small editor (kilo) | mostly S7; terminal basics; `vfork`/`posix_spawn`; honest file semantics |
| B | GNU utilities (tar, gzip, grep, sed, coreutils, findutils, diffutils, make), dash, autoconf `configure` | file metadata, the `*at` family, `fork` shim or `vfork`, spawn speed |
| C | nginx | `poll`/`select` over many handles, sockets, shared `mmap`, a signals subset; `master_process off` first |
| D | clang/LLVM, then rustc and cargo (full self-hosting) | ELF TLS (`__thread`), a C++ runtime (libc++, libc++abi, an unwinder), multi-GB memory and big `mmap`, process spawn, dynamic loading (`dlopen`) for rustc proc macros, a Rust `std` port, `flock` and sockets for cargo |
| + | uutils/coreutils alongside BusyBox, once the Rust `std` exists | a Unix-family `std` on our libc; the GNU coreutils tests as an oracle |

Notes (**Decided** unless marked):
* **BusyBox NOMMU first.** It uses `vfork`+`exec` and avoids `fork`, so it is the cheapest first real userland (ash
  plus the basic tools) and needs only the S7 libc plus spawn. **dash** needs `fork` for subshells: the S11 shim, or a
  patch to `vfork`; it is the probe of the "small patches" line.
* **uutils is added, not substituted.** It has no shell, and `tar`, `gzip`, `sed`, `grep` and `find` are separate or less
  mature projects. Over time prefer uutils for the core utilities where it passes; keep GNU or BusyBox `tar` and `gzip`
  until a Rust equivalent matches. Redox is the precedent for a non-Linux OS with its own libc shipping uutils.
* **tcc** is the early self-hosting win and the feasibility test for tier D. **git** is the stress test and a "might
  never" target; it is useful for finding the line.
* **Cross-built bring-up** for clang and rustc (build on the host, run natively) is the **Proposal**. Open Q2 covers
  dynamic linking.
* **Gates** (each tier names programs; "works" is these pass): a program's own test suite where one exists
  (SQLite's, Lua's, uutils' with the GNU coreutils tests, `toml-test`-style corpora elsewhere), plus runs of real
  `configure` scripts for tier B. Any program failing a gate that cannot be fixed within P2 is recorded as refused.

## 4. The POSIX surface policy (**Proposal**; every row is confirmed by the gap survey in step UV0)

| Area | Policy |
|---|---|
| Process creation | `posix_spawn` and `vfork` first (cheap, no COW); `fork` composed in the libc from COW VMOs in S11 (OD8); no kernel `fork` or `exec` |
| Signals | a subset in the libc over protocol events (interrupt, hangup, resize, child exit, pipe broken); no async signal-safe guarantees beyond what the corpus needs; masks and `pthread_cancel` stay unimplemented (OD73) |
| Terminal | `isatty`, `termios` (cooked and raw, `VMIN`/`VTIME`), window size, `/dev/tty`, a pty as a terminal backend (section 9) |
| Waiting | `poll` and `select` as shims over waiting on many handles; they must work across sockets, pipes and terminals |
| Files | the `*at` family maps onto directory handles; `rename` atomic over; `fsync` a real commit (F4); `pread`/`pwrite`/`ftruncate`; `fcntl` and `flock` advisory locking, honest enough for SQLite |
| Metadata | `stat` fully populated (section 6); nanosecond times; symlinks; **no hard links** |
| Identity | uid, gid, `getpwuid`, `getgrgid`, `umask` synthesized from the session's profile; `chmod` and `chown` record advisory attributes |
| Memory | `mmap` private and shared (S11); `MAP_NORESERVE`-style reserve and commit for tier D |
| Threads | pthreads as a shim over cheap one-to-one kernel threads (OD73); ELF TLS (`__thread`) added before tier D, and pthreads wants it too (OD67 excluded it from S7) |
| Locale and time | UTF-8 with a **C locale only** (**Proposal**); a timezone database in `/share`; `date` and `localtime` |
| Refused (so far) | hard links; setuid and real privilege changes; `ptrace` as Linux does it; `/proc/sys`, `kcore`; SysV IPC; the rest of the refusals are recorded as tidy items in `work/` |

## 5. Namespaces and paths (**Decided**; amends OD11)

* A process's view is its **namespace table**, prefix to handle, in the libc (OD11 stands). The kernel has no paths.
* **`..` is defined by the table, not by handles, servers or disk.** The protocol still forbids `..` (the server never
  interprets it), so the sandbox is the handles, exactly as before. The **libc resolves `..` lexically** against the
  process's own table, with a **clamp at the table's root** (the chroot rule): `/..` is `/`, and `/work/..` is `/`
  because the table says `/work` hangs off `/`. A handle with no table context has no `..` (and a file handle never
  did); `openat(fd, "../x")` works only if the libc recorded the path when it opened `fd` (**path-annotated fds** in the
  fd table), otherwise it fails.
* **The cwd is a root-relative path string plus its handle**, inherited through the startup message; `chdir` validates
  by opening the directory; `getcwd` returns the string. A relative path that never climbs above the cwd starts from
  the cwd handle (the fast case); one that climbs re-walks from the matching table prefix.
* **Symlinks:** the server returns the target text and **how much of the path it consumed**; the libc resolves a
  relative target from the link's own directory path (lexically), an absolute one against the table. A loop limit
  gives `ELOOP`.
* **The root is a skeleton filesystem the launcher builds** (a small memfs holding the real directories, the
  symlinks and the empty mount points), with table entries mounted over it. So `ls /`, `ls -l` and `readlink` give
  honest answers and a launcher can build a different skeleton for a different kind of program. Intermediate
  directories above mounts therefore exist as real entries, not as a libc fiction.
* **Known deviations (recorded as tidy items):** lexical `..` differs from physical `..` across symlinks; a cwd whose
  parent is renamed keeps the old name; `shell-core::resolve` currently returns an error above the root where the
  chroot rule clamps (to change in step UV1).
* **9P stays an adapter** (OD11, section 10 of the architecture); unions, `/svc` and the rest are unchanged.

## 6. File metadata (**Proposal**, consistent with `FS-SPEC.md`)

doofs v1 keeps its non-goals (users, modes and ACLs on disk; hard links, F3). POSIX metadata is carried instead as
**advisory extended attributes** in the attribute system we already want (BeOS-style, indexed, format-independent,
built in memfs first):

* `posix.mode`, `posix.uid`, `posix.gid` attributes. The libc **synthesizes defaults** when absent (directories
  `0755`, files `0644`, executables `0755`, uid and gid from the profile). `chmod`, `chown`, `umask` and `install -m`
  write the attributes. **Enforcement is by handle rights, not by these bits.** The execute bit matters to `PATH`
  lookup, `test -x` and `make install`, so the launcher and the libc honour it as data, not as a check.
* **Hard links are refused** (`EPERM`); `st_nlink` is 1. `tar` extraction falls back to a copy; `cp -l` and `ln` fail.
* **`st_dev` and `st_ino` are opaque tokens** (the server's identity, composed by the libc, plus an object token),
  never doofs ids, so the on-disk format stays hidden behind `proto::file`. Stable within a mount, unique enough for the
  loop detection that `find`, `tar` and `cp` do.
* Times are nanosecond; `mtime` is what `make` sees. Names are UTF-8 and case-sensitive; limits are per volume.
* Q8 is resolved: the names above, and `posix.*` may be indexed. `STAT` carries them (`proto::file::StatInfo`), so a `stat` is one round trip.

## 7. The canonical layout (**Proposal**; this is the default table an interactive session builds)

A convention, not a fixed tree: every process gets only the entries its launcher grants. A service may see just `/tmp`,
`/dev/null` and its own data.

```
/                  skeleton memfs built by the launcher
├── bin            union: system, then the user's, then the project's (OS-ARCHITECTURE section 10)
├── lib            libraries
├── include        headers
├── share          data files, terminfo, zoneinfo
├── etc            system configuration; read-only to most programs
│   ├── passwd, group    small, synthesized from profiles
│   ├── hosts, resolv.conf, profile, trusted
├── dev            synthesized: null, zero, urandom, tty, fd/N, console
├── proc           synthesized, minimal (section 8)
├── svc            the service directory: a registry VIEW (OD97); only the names this program may use
├── run            a WRITABLE registry area: bind() and connect() for AF_UNIX (section 8)
├── tmp            memfs, private per job (quota domain), gone with the job
├── home           the user's volume (doofs); /home/<user> is $HOME
├── mnt            volumes granted to this program, one directory each: /mnt/<name> (names from etc/mounts, see below)
├── boot           the boot image, read-only (what bootfs is today)
├── net            optional: a file-shaped adapter over /svc/net, only if the program holds that view
└── usr            compatibility only: bin, lib, include, share are symlinks to ../bin, ../lib, ...
```

* **Volumes are granted at `/mnt/<name>`** (decided with the owner, 2026-11-17; amends the earlier `/vol/<label>` draft). The
  name is the one the mount table (`/etc/mounts`, `FS-SPEC.md` section 6) gives the volume's uuid, never the disk's own label.
  `/svc/vol/...` lists the volumes that exist (a view the program may not have); `/mnt/...` is what this program was given:
  the two never share a prefix. Built in the filesystem slice (step 5e): `/etc/trusted` lines name the volumes a program gets;
  the session manager's profiles (UV5) and the manifest (S10) replace that list. `/home` is the user's own volume, granted the
  same way.
* **`/usr` is a real directory of four or five symlinks**, not a self-link (`/usr -> /` would make `find -L` and
  `tar -h` walk `/usr/usr/...` to the loop limit). `/usr/local` is not provided until the install-layout question is
  settled.
* `/lib` is the real directory and `/usr/lib` the link.
* **Install layout is the flat merged layout above (Q4, resolved 2026-11-17).** The alternative, kept as a later option: `/pkg/<name>/<version>/{bin,lib,share}` with
  `/bin` and `/lib` built as unions from manifests (a fit for per-process views; more machinery; `--prefix` covers most
  build systems). System `/bin` read-only, user tools in `/home/<user>/bin` unioned in, would make "trusted programs"
  a visible layer instead of a config file.
* `/svc` replaces any need for a separate `/srv`; there is no `/srv`.
* Queries (BeOS-style) stay a command-line tool for now; a `/query/<expr>` virtual directory is Open Q9.

## 8. Adapters (**Decided** as a principle, P1; contents are a **Proposal**)

Every file in an adapter is a commitment, so each is added only when the corpus needs it and is documented as a
"compat rendering of X".

**`/proc`** is a synthesized server in front of the process server, scoped by the process handles the holder has:

* `self`, plus an entry per process the holder has a handle to (children, descendants, and the members of a job it
  holds); the system-wide view is what a handle to the **root job** shows, so there is no special-case privilege.
* Per process, with the rights on the handle deciding what appears: `status` and `stat` (what `ps`, `top` and `pidof`
  read), `cmdline`, `environ` (only with the right), `fd/` (the open handles; `self` at least, because some programs
  enumerate it), `task/` (threads), `maps` (`self` only), and **`ns`** (the namespace table, one line per prefix and
  server; the data behind the shell's `ns`; `/proc/mounts` is a rendering of it).
* System files **scoped to the caller's job**, in the manner of lxcfs: `cpuinfo`, `meminfo`, `uptime`, `loadavg`
  report the job's quota and allowed CPUs, not the machine. The libc's `sysconf` answers the same questions directly;
  the files are for unmodified programs.
* **Skipped or faked:** `exe` and `cwd` as links (a target is meaningful only in the reader's namespace), `/proc/sys`,
  `kcore`, `net/*` (that belongs to `/net`).
* `kill(pid)` stays in the libc, talking to the process server. A Plan 9 `ctl` file is possible later.
* **PIDs: local to a job or global** is Open Q5.

**`/dev`:** `null`, `zero`, `urandom`, `tty`, `fd/N`, `console` are small synthesized servers the launcher mounts;
`/dev/console` can be a window onto `consoled`. Hardware devices stay services (`devmgr`), not `/dev` nodes, until a
port needs one.

**`/svc` versus `/dev`:** `/svc/<name>` gives a *connection to a service that speaks its own protocol* (network,
launcher, process server); `/dev/<name>` gives a *file-like byte stream* with a POSIX flavour.

**`/run` and Unix sockets:** the registry already has `Publish` (with a listener channel and a `PUBLISH` right) and
an open that forwards to the listener, which is what `bind` and `connect` on an `AF_UNIX` path mean. `/run` is a
**writable area of the registry**: `bind("/run/x.sock")` publishes, `connect()` opens, the libc hides it. A job gets its
own `/run` subtree, and the `PUBLISH` right is the permission to bind. `SCM_RIGHTS`-style fd passing is handle
passing; passing a service connection to another program, and revocation, are the registry's Q10 and stay open.
(**Proposal**; Open Q6 asks whether to build it now or wait for a port that needs it.)

**`/net`:** optional, Plan 9 style, over `/svc/net`, so a shell script can use a socket with redirection. Not needed
by the sockets API, which goes through the libc.

## 9. The terminal (**Decided**: items 1 to 4 and the detach feature; the rest **Proposal**)

Today `consoled` is a console server that does **cooked** line editing itself (the pure `console::LineEditor`),
echoes, and on ^C kills the foreground job (it was given the `KILL` right, OD51) and tells the shell. There is no raw
mode, no window size, no terminal types, and no notion of a session.

1. **A terminal is a server-side object with a pluggable backend**: the UART, a virtio console, a framebuffer
   console, a **channel held by another process (a pty)**, or the network. A pty is a use of the design, not a
   feature; an ssh server, `script`, a terminal emulator and an expect-style test harness are all backend providers.
2. **Two modes.** **Cooked** for simple programs that read lines (editing in the terminal server, using `console`).
   **Raw** for the shell and editors, with escape sequences passed through, where `console` becomes a library the
   shell uses itself (history, namespace-aware completion, multi-line).
3. **Control events are protocol events, not signals**: interrupt, suspend, hangup, resize, delivered to the
   terminal's **foreground job**. Native programs receive messages; the libc maps them to `SIGINT`, `SIGTSTP`,
   `SIGHUP`, `SIGWINCH` for ported software.
4. **The foreground job is a handle** the shell gives the terminal (a job handle with `KILL`, later a suspend right).
   Job control then needs no process groups or sessions in the kernel; the libc **emulates** them for ported shells.
5. **Terminal types:** a small `TERM` set (vt100 and an xterm-compatible one), a `terminfo` database in `/share`,
   UTF-8 with character-width tables, and the **window size as a property**, queried from the host terminal over
   serial. A framebuffer console (a VT emulator) is a separate server, later.
6. **Software-facing behaviour:** a program tells a terminal from a pipe by `isatty` (the connection's kind). A pty
   backend lets software drive an interactive program. There is also a control channel for events, so software does not
   have to inject escape sequences.
7. **Multiple terminals** (virtual consoles) map to sessions; switching needs a keyboard source (framebuffer era).
8. **Detach and reattach are a designed feature (Decided).** A session's job outlives its backend, a new backend can
   attach to the same terminal object, and the terminal keeps enough state (screen or scrollback, size, mode) to
   redraw. Hangup and detach are distinguishable events, since a closing backend can mean either.

## 10. Sessions and login (**Decided**: the framing; mechanism **Proposal**)

* A **session** is: a **job** (the quota and kill domain), a **namespace table** built from a **profile**, an optional
  **terminal**, an environment, and an identity record. Closing it ends its job (unless detached).
* A **profile** is a table template (which prefixes, which `/svc` views), a home volume, quotas, a shell, and the values
  the libc synthesizes for uid, gid and `getpwuid`. **A user is a profile.** Nothing in the kernel or any server knows
  about users. A user's home is private because only that user's sessions hold a handle to it.
* A **session manager** service builds sessions. **Authentication is only what permits it to build one.** Autologin on
  the console is the development default; a remote login is a terminal backend that authenticates, asks for a session
  and connects a pty-like terminal. How a party is authenticated, how the first profile comes to exist and how access
  returns after a lost credential are in section 10.1.
* Daemons run in sessions with no terminal (`supervise` is the starter). A registry of live sessions (`/svc/session`,
  seen through `/proc`) answers `who`, `w` and `last`.
* **Re-authentication for more authority** (the `su` and `sudo` equivalent): ask the manager for a child session with a
  different profile. The design of that is the authority-UX topic (section 12).
* **Sharing between profiles is by handle** (Decided); the mechanism is deferred. A sketch (not a decision): one
  session sends an attenuated handle to a named inbox in the session manager and the recipient's next session receives it
  in its table.
* **No multi-user identity** (Decided): no ACLs, no groups, no identity in servers. Revisit only if a real
  sharing need shows up; the session manager is where it could be added without touching servers.

### 10.1 Authentication, enrolment and recovery (**Decided** in the 2026-11-16 discussion unless marked)

Authentication answers one question: **may this party obtain this capability?** It is a gate in front of the session
manager, never a name that another server checks (P4, UVI6). Surveyed for this (from memory, not fresh research):
Unix and PAM (a uid checked everywhere: the ambient model P4 rejects), Windows NT (a token minted by the LSA, plus the
secure attention sequence as a trusted path), Plan 9 (`factotum`, a per-user agent that holds secrets and runs the auth
protocols so programs never see them), Fuchsia (no uid; a userspace account manager authenticates and starts a session),
EROS, KeyKOS and Genode (authentication is a small trusted component outside the kernel), and Android, systemd-homed and
macOS (the credential releases the key that decrypts the user's storage). The shape below is Plan 9 and Fuchsia, with the
trusted path from Windows and the key release from the last group.

1. **`authd` is a service of its own, separate from the session manager** (Decided). It holds the credential verifiers
   (a password hash to begin with; SSH public keys next; WebAuthn later) and nothing else. Its output is **the right to
   ask the session manager for a session from profile X**, as an attenuated handle; it is never a uid or a name. The
   session manager therefore holds no secrets and does not check passwords, and `authd` builds no sessions.
2. **Secrets stay in the agent** (Decided; the factotum and ssh-agent pattern). A program that must authenticate to
   something (an `ssh` or HTTPS client, a `git` remote) asks `authd` or its per-session agent to run the exchange and
   never holds the secret. The agent's protocol is the authority-UX topic's (section 12) first concrete piece.
3. **The trusted path mostly comes free** (Decided as a property to keep). Only a process holding the console handle can
   draw on it, so no other program can fake the console login. The weak spot is a **fake re-authentication prompt
   inside a session** (the `sudo` case); `authd` must prompt through a channel the session's programs do not hold, as
   the Windows secure desktop does. The design of that channel belongs with the authority-UX topic.
4. **A remote login is a terminal backend** (Decided): sshd (or a login service) authenticates through `authd`, then asks
   the session manager for a session and connects a pty-like terminal. No other path changes.
5. **A password-hash gate is enough until storage encryption exists** (Decided). The hash is a memory-hard one (argon2
   or scrypt: a small utility crate needing its own decision-log entry), stored by `authd` on its own volume.
6. **Later (Proposal, not scheduled): derive the home volume's key from the credential** (the homed and Android
   pattern), so a wrong password yields no data instead of a refusal that a bypass could skip. It needs storage
   encryption in `fsd` first and is the point where a lost credential stops being resettable (see recovery below).
7. **Program identity is separate from user identity** (Decided as a direction): what a program may do comes from its
   manifest (S10), as with Fuchsia component URLs, never from the user who ran it.

**Enrolment**: how the first profile and its credential come to exist. Three ways, each tied to a scenario, and all
three are the same act (giving the session manager its first "may build profile X" grant), so they add no mechanism:

* **Owner claim at first boot** (the real-use default). With no profile on the volume, the console starts a **setup
  session**: an unauthenticated profile that can do exactly one thing, create the first profile and set its credential.
  When that is done the setup profile ceases to exist. The physical console is the root of trust, as on a phone or a
  new Mac.
* **A seed credential in the image or manifest** (tests and headless boots). The build, or the S10 manifest, supplies
  a public key or a hash. The credential sits in the image, which is acceptable for QEMU tests and development and for
  nothing else.
* **Autologin** (the development default, and what the system does today). A named profile (`autologin`) that the
  manifest enables; it is **off in every non-development manifest**, and its use is logged.

**Recovery**: how access returns after a lost credential. Authority has to come from somewhere other than the lost
credential, and **how much to promise is a per-system policy, not one built-in answer** (owner, 2026-11-16: physical
access is fine for most uses, something more elaborate for a handful). The policy is `authd` configuration read at boot
(its format is Q13). The mechanisms, from weakest to strongest:

* **Physical console** (the default and the first one built): booting with a recovery flag, or from install media,
  gives the console session the right to reset credentials. Physical access equals full authority, which is right for a
  single-owner machine whose disk is not encrypted.
* **A second enrolled credential** (a spare SSH key or hardware key) authenticates a reset. No console is needed.
* **A recovery key**, generated at enrolment and kept by the owner elsewhere, accepted in place of the credential. It is
  **mandatory once the home volume's key derives from the credential** (item 6): then a reset cannot recover the data,
  so without the recovery key a lost credential means lost data, and the policy must say so out loud.
* **No recovery** (a policy a system may choose): console access does not reset anything.

Which mechanisms a system enables, and whether any needs a second party or a delay, is configuration; the mechanisms
themselves are built one at a time, in the order above.

## 11. The shell

See **`SHELL-SPEC.md`**. In one paragraph: the native shell, **ish** ("improved shell"), is es-style (closures, exceptions, hook functions), with the
JSON data model plus closures, byte-stream pipelines, capability verbs (`ns`, `bind`, `mount`, `confine`), spawn-native
process starts, and a raw-mode interactive layer; dash or BusyBox ash is `/bin/sh` for ported software. It amends OD20.

## 12. Topics not yet designed (the backlog; each wants its own discussion)

Authority UX (what replaces `sudo`; how grants and revocation feel; avoiding prompt fatigue); software installation,
update and rollback; in-system documentation (`man`, `--help`, completion definitions); boot, shutdown and service
management from the CLI (a `svcctl`, startup scripts in the new shell); logging and diagnostics (a log service, a
`dmesg` equivalent, crash reports, `strace`-like tracing over process handles); time, timezone and locale; resource
control from the CLI (`ulimit`, `nice`, `time`, accounting over jobs and quotas); scheduled work (`cron`, `at`);
named pipes, special file types and locking; pagers and a terminal multiplexer; the host workflow (the 9p share,
getting files in and out of QEMU).

## 13. Steps, each with an acceptance check written before the code (**Proposal**)

Ordering follows dependencies on the S-series (S9 network, S10 filesystem, S11 compat) and on the review queue.
Acceptance for anything that touches SMP is said plainly as `-smp 2` and `-smp 4`.

* **UV0: the gap survey.** Table each tier-A and tier-B program against what the libc and `rt` provide today.
  *Acceptance:* the table is committed (program, the calls it needs, present, absent, small or structural), and the
  policy table in section 4 is corrected from it. No code.
* **UV1: `..`, the cwd string and path-annotated fds.** libc changes plus the `shell-core::resolve` clamp.
  *Acceptance:* host tests (clamp at root; `..` across a mount boundary; relative symlink with `..`; `openat` on a
  path-annotated fd; `openat` with `..` on an unannotated handle fails); the suite checks that the **server still
  refuses a raw `..`**; one mutation check per new test.
* **UV2: the skeleton root and the canonical layout.** Launcher builds the skeleton, `/usr` links, `/dev` servers
  (`null`, `zero`, `urandom`, `tty`, `fd`), a private `/tmp` per job. *Acceptance:* a suite test lists `/`, reads
  `/usr/bin` through the link, and reads and writes `/dev/null`; a confined program sees only its table.
* **UV3: advisory POSIX attributes.** `posix.mode/uid/gid`, defaults, `stat` populated, opaque `st_dev`/`st_ino`, hard
  links refused. *Acceptance:* host tests against memfs; a differential run of `ls -l`-style output against the
  expected on a corpus; `chmod` then `stat` round trips.
* **UV4: the terminal's raw mode, events and window size.** *Acceptance:* a scripted session over the serial console
  (the `proto::tty` host tests extended, then QEMU): raw reads with `VMIN`/`VTIME`, resize delivered, interrupt and
  hangup distinguishable; the existing cooked behaviour is unchanged.
* **UV5: the session manager, profiles and autologin.** *Acceptance:* boot goes to a session built from a profile; a
  second profile cannot open the first's home; closing a session ends its job; `/proc/self/ns` matches the table.
* **UV5a: `authd`, enrolment and the physical-console recovery** (after UV5; section 10.1). *Acceptance:* a boot with an
  empty volume starts only the setup session, which can create one profile and then no longer exists; a wrong password
  yields no session and a right one yields a session for that profile only; `authd` and the session manager are separate
  processes and the manager's table holds no verifier; a seed-credential boot (the test manifest) logs in headlessly; the
  recovery flag resets a credential and an ordinary boot refuses it; autologin is refused by a manifest that does not
  enable it. A negative control per property (a mutation that lets the wrong password through, or the setup session
  survive, must fail a test).
* **UV6: `/proc`.** The adapter, driven by the corpus (`ps`, `free`, `nproc`, `top`). *Acceptance:* each file
  has a test from the program that reads it; a process cannot see processes it holds no handle to.
* **UV7: detach and reattach.** *Acceptance:* a long job keeps running when the backend closes; a new backend
  attaches and sees the screen state; hangup still ends the job.
* **UV8: BusyBox NOMMU as the first real userland.** *Acceptance:* ash plus the basic applets run the tier-A gates; its
  own tests where it has them; spawn rate measured (the `configure` case).
* **UV9: `/run` and `AF_UNIX`** when a port needs it; **UV10: the Rust `std` on our libc and uutils** (with S11).

## 14. Decision-log entries to add on acceptance (draft text; numbers provisional)

* **OD-UV1 (amends OD11).** The protocol forbids `..`; the libc resolves it lexically against the process's own table,
  clamped at the table's root; the cwd is a root-relative string plus a handle; fds opened through the table carry
  their path; handles received elsewhere have no `..`.
* **OD-UV2 (amends OD20).** The native shell is es-style with the JSON data model plus closures; dash or BusyBox ash is
  `/bin/sh` for ported software only (`SHELL-SPEC.md`).
* **OD-UV3.** POSIX compatibility is a porting surface judged by a named corpus (section 3); refusals are recorded.
* **OD-UV4.** Adapters (`/proc`, `/net`, `/run` sockets, parts of `/dev`) render handles and service protocols for
  byte-oriented software; nothing reachable through an adapter is unreachable by its handle.
* **OD-UV5.** The canonical layout (section 7), with a launcher-built skeleton root and a symlinked `/usr`.
* **OD-UV6.** POSIX mode, uid and gid are advisory attributes; hard links are refused; `st_dev` and `st_ino` are opaque.
* **OD-UV7.** A terminal is a server object with a pluggable backend (a pty is a channel backend); cooked and raw
  modes; control events are protocol events delivered to a foreground-job handle; sessions are detachable.
* **OD-UV8.** A session is a job, a table built from a profile, an optional terminal and an environment; a user is a
  profile; servers never see identities (restates H5); sharing is by handle.
* **OD-UV9.** The Rust `std` for the target is a Unix-family target over the C libc; native programs stay on `rt`
  (refines OD19).
* **OD-UV10.** Authentication is a capability-granting gate: an `authd` service, separate from the session manager,
  holds the credential verifiers and yields only the right to ask for a session from a profile, never a name. Secrets
  stay in `authd` or a per-session agent; a re-authentication prompt uses a channel the session's programs do not hold. A
  salted memory-hard password hash is enough until storage encryption exists.
* **OD-UV11.** Enrolment is the first "may build profile X" grant, by one of three scenario-tied routes: an owner claim
  through a one-shot setup session (real use), a seed credential in the image or manifest (tests, headless), or the
  logged `autologin` profile (development only, off in other manifests). Recovery is a per-system policy configured
  in `authd`, with physical-console reset as the default and a second credential, a recovery key (mandatory once the
  home key derives from the credential) and no recovery as stronger options.

## 15. Open questions (stop and ask)

1. **Q1 (resolved 2026-11-15):** `{ }` is a JSON map literal, `[ ]` a list literal, and shell code blocks are
   `do ... end` (`SHELL-SPEC.md` Q1).
2. **Q2: dynamic linking.** A deliberate later project (a `.so` loader, `dlopen`), or avoid it by keeping rustc
   proc macros out of scope at first?
3. **Q3: handles as shell values** (`SHELL-SPEC.md` Q3).
4. **Q4 (resolved 2026-11-17): install layout** is the flat merged one of section 7 (`/bin`, `/lib`, `/include`, `/share`). `/pkg/<name>/<version>` with unions needs the union server (S10) and stays a later option; flat does not prevent it.
5. **Q5: PIDs**: local to a job, or global numbers from the process server.
6. **Q6: `/run` and `AF_UNIX`**: build with the registry now, or wait for a port that needs it.
7. **Q7: system configuration format**: TOML, or shell data literals (`SHELL-SPEC.md` Q2).
8. **Q8 (resolved 2026-11-17): advisory attribute names** are `posix.mode`, `posix.uid` and `posix.gid` (`U64`, the mode being the permission and set-id bits), and they may be indexed like any attribute.
9. **Q9: queries in the tree** (`/query/<expr>`) or only a command.
10. **Q10 (the registry's, open already): passing a service connection to another program, and revocation.**
11. **Q11: the self-hosting bring-up path**: cross-build and run natively (Proposal), or bootstrap from tcc.
12. **Q12 (resolved 2026-11-17): default namespace for a program the shell launches** is the confined one: the current directory's subtree, standard input, output and error, and a few `/dev` entries (`null`, `zero`, `urandom`, `tty`). Anything wider (the skeleton root, volumes, `/svc` views) is an explicit grant: `/etc/trusted` lines until the session manager's profiles (UV5) and the manifest (S10) replace them. (OD20 stands.)

13. **Q13: the recovery policy's format and menu** (section 10.1): the configuration keys, whether a mechanism can
    require a second party or a delay, and whether the policy is changeable only by an authenticated session or also
    from the console. The first built mechanism is the physical console only.
14. **Q14: deriving the home volume's key from the credential** (section 10.1, item 6): when, with which key
    hierarchy, and what `fsd` encryption it needs. Not scheduled; it turns recovery from a reset into a recovery-key
    question and so must be decided before it is built, not after.
15. **Q15: the multi-factor and hardware-key story** (WebAuthn, a TOTP, a smartcard): which `authd` verifier kinds, and
    in what order. Later; the verifier interface should not assume a password.

## 16. Invariants to add when built

* **UVI1** `..` is resolved only by the libc against the process's own table; a server never sees one; no path a
  process can name reaches a handle outside its table.
* **UVI2** An adapter never offers an operation the underlying handle's rights do not allow.
* **UVI3** `/proc` shows only processes the holder has handles to; `meminfo`, `cpuinfo` and the like report the
  caller's job, never more.
* **UVI4** A terminal's foreground job is a handle the shell gave it, and an event reaches only that job.
* **UVI5** Closing the last backend of a detachable session never kills its job; hangup does.
* **UVI6** No server stores or checks an identity; uid, gid and mode are data.
* **UVI7** `authd`'s output is a handle to ask for a session from one profile, never a name; the session manager holds
  no credential verifier, and no program other than `authd` and its agent ever holds a secret.
* **UVI8** The setup session exists only while no profile does, and can only create one; `autologin` exists only where
  the manifest enables it.

## 17. Shortcuts to record as tidy items

`/etc/passwd` and `/etc/group` are static one-entry files from the boot image until the session manager (UV5) synthesizes them; authentication and the profile format are decided at UV5 (owner, 2026-11-17); lexical `..` deviation and stale cwd after a parent rename; advisory metadata that enforces nothing; no hard links;
`/proc` kept minimal and scoped; a C locale only; no `/usr/local`; the `shell-core::resolve` error above the root until
UV1; a one-user, single-owner session model with guest and service profiles only; **recovery is physical-console reset
only** (a system that needs a second credential, a recovery key or no recovery waits for the configurable policy, Q13), and
**home volumes are not encrypted** (Q14), so a password gate is the whole defence.

## 18. Risks

* **The libc becomes load-bearing** (section 2). Every POSIX call we add is a permanent commitment; the corpus and the
  refusals list are what keep it bounded.
* **Lexical `..` and symlinks.** The deviation is small and rarely matters, but a build system that depends on physical
  `..` across a symlinked directory would break; the gate runs would find it.
* **Adapters drifting into the real interface.** Mitigated by P1 and UVI2, and by describing each file as a
  rendering of something native.
* **Terminal and session scope.** Detach, pty and remote login are three features that look small and are not;
  UV4 to UV7 are sliced so each is useful alone.
* **A custom shell language.** Fewer ecosystem scripts, and models know POSIX sh better; mitigated by a small,
  specified grammar, golden transcripts and a differential check against upstream `es` on the shared subset.

---

## Amendment 2026-11-18: dynamic linking and the program contract (OD128; closes Q2 of section 15)

Dynamic linking is decided: the stable interface for programs is the kernel's system library and, above it, a
dynamically linked C library (KERNEL-V1-SPEC 3.1). Statically linked programs remain valid, but a program that is to
keep working across system versions links the libraries dynamically, because the server protocols behind them are
private. This replaces "Cross-built bring-up ... Open Q2 covers dynamic linking" in section 3 and the tier D note that
`dlopen` is an open question. The kernel side is part of the v1 kernel; the loader is user-space work after it.
Section 4's "Signals" row stands as the policy for the C library; the mechanism under it is the kernel's exception
channels and thread state (KERNEL-V1-SPEC 3.6), which lifts the limit "delivery only where a program waits".

## Amendment 2026-11-30: `authd`'s `set` carries a request id (OD208) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-11-30, agreeing to the manager's recommendations on T298, T300 and T301: "Agreed to all three"); an agent may not amend a spec without it.**

Section 10.1, under the rule of OS-ARCHITECTURE's amendment of 2026-11-29 (OD189, OD193). `authd`'s text protocol answers a `set` that is not allowed with `refused`, and a `set` succeeds only once while the store is empty, so a client that stopped waiting and sent it again could not tell its own success from a refusal. Every request of `authd`'s protocol that changes state (`set` today) therefore carries a client-chosen request id as its first argument (`set <id> <name> <password>`); `authd` remembers the replies to its client's recent ids (at least the last 16) and answers a repeated id with the first reply, without acting again. Read-only requests (`check`, `reset-allowed`, `count`) carry none and are always safe to repeat. A request that changes state and has no id is refused.

## Amendment 2026-12-03: Q10 is answered: revocation is by proxy (OD264) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-03, answering Q-OBJ with D1 (a), D2 (a), D3 (a) and "Approve all six"); an agent may not amend a spec without it.**

Section 15, item 10 and the sentence of section 8 (Adapters) that leaves "passing a service connection to another program, and revocation" open: **answered (OD264)**. Revocation is by proxy: the kernel has no revoke call; a program that passes a connection on and must keep the power to cut it off passes a proxy connection. Passing a connection on is an ordinary handle transfer. (Q-SIGINT's answer, OD263, goes into this specification with the userland signals, SIG4.)

## Amendment 2026-12-15: a profile's quota is optional and is the only limit on a session; `meminfo` shows the limit in force (OD409) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-15: "Take it for granted that the spec changes are approved", for the limits plan); an agent may not amend a spec without it.**

1. **Section 10 (line ~237), "A profile is a table template ..., a home volume, quotas, a shell".**
   - A profile's `quota` has two optional keys, `memory_mib` and `processes`. A missing key is no limit, and there is no default quota.
   - A session without a quota is unbounded, as a Linux user is: a commit the machine cannot hold is refused, and no job is ended for memory
     unless the boot manifest marks it.
   - A quota bounds the session's programs together (S4-SPEC 4.5b): pages, the kernel memory and queued data they cause (an eighth each), and
     their processes. It also bounds what each program may make a file server keep: held bytes an eighth of the quota, file bytes the quota.
   - A profile entry's `processes` is from 1 to 65535.
   - A user name is at most 32 bytes (Linux's `useradd`). A program name follows the file-name rule (at most 255 bytes).
2. **UVI3 (line ~429), "`meminfo`, `cpuinfo` and the like report the job's quota".**
   - `meminfo` reports the page limit in force on the session's job: the smallest of its own and its ancestors', or, when none has one, the
     machine's commit limit, as Linux shows the machine outside a memory cgroup.
   - `MemFree` and `MemAvailable` report the room under that limit.

## Amendment 2026-12-17: the program boundary is libos.so (DL1, OD423) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-17:** the owner answered "Approve as written" to the drafts in `docs/records/dynlink-spec-drafts-2026-12-17.md`, whose content they had agreed the same day (OD423). An agent may not amend a spec without such approval.

**The program boundary is `libos.so` (DL1's amendment).**
- Programs link `libos.so`, the dynamic loader, runtime and C library in one shared object, with versioned C-ABI exports (`LIBOS_1`, ...) that only grow.
- Rust programs use it through the static `os` crate. Rust has no stable ABI, so anything shared across a library boundary has a C ABI with Rust underneath.
- **Server protocols are private**: only the system set (the daemons, the shell, the launcher and the supervisors, version-locked with the servers) speaks them directly. Every other program reaches services through `libos.so`, so a program keeps working across a change of a protocol it does not know about.
- A program finds libraries through the **loader service** its spawner hands it. A program can load only what its launcher allows.
- `dlopen` is supported. `dlclose` never unloads a library.

## Amendment 2026-12-20: what a started program inherits: descriptors, close-on-exec, shared flags, pidfd and memfd (OD389, OD399, OD428) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-20.** Told that the `descriptors` epic needs amendments to KERNEL-V1-SPEC (seals), S4-SPEC (the spawn request's bundle and the `Descriptors` startup role) and USER-VIEW-SPEC (what a started program inherits), the owner answered "i am OK with all the spec changes and your recommendations". The drafted text, which also changes S7-SPEC and S9-SPEC and settles the details in OD439, is in `docs/records/spec-drafts-2026-12-20.md`; the owner answered "Approve all drafts". The approval covers these amendments and no other. An agent may not amend a spec without it.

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

## Amendment 2026-12-20 (second): a bound local socket is a node in the file tree, and `/run` is a directory of the session (OD398, OD434) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-20.** Told that the `sockets` epic needs amendments to S9-SPEC sections 4.4, 6, 8.2 to 8.5 and 9.2 to 9.4, NET-SPEC 5.5 and 7.5, USER-VIEW-SPEC sections 8 and 15 and S4-SPEC section 7, the owner answered "i am OK with all the spec changes and your recommendations". The drafted text, which also changes NET-DESIGN and further sections of S9-SPEC, NET-SPEC and USER-VIEW-SPEC and settles the details in OD442, is in `docs/records/spec-drafts-2026-12-20.md`; the owner answered "Approve all drafts". The approval covers these amendments and no other. An agent may not amend a spec without it.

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

## Amendment 2026-12-20 (third): POSIX signals, one process server with PIDs scoped to the session, a true `exec`, and the terminal's process groups (OD263, OD391, OD392, OD432, OD435, OD436) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-20.** Told that the `signals` epic needs amendments to KERNEL-V1-SPEC 3.6, USER-VIEW-SPEC, S4-SPEC and S7-SPEC, the owner answered "i am OK with all the spec changes and your recommendations". The drafted text, which also changes SCHED-SMP-SPEC, FS-SPEC, SHELL-SPEC and OS-ARCHITECTURE and settles the details in OD441, is in `docs/records/spec-drafts-2026-12-20.md`; the owner answered "Approve all drafts". The approval covers these amendments and no other. An agent may not amend a spec without it.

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

## Amendment 2026-12-26: `/svc/unix` is in the service directory (D31, OD458) — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-26** ("The other spec changes you had are approved as well", on the list of amendments that `unixd` needs). The approval covers this amendment and no other. An agent may not amend a spec without it.

Section 7's layout of `/svc` gains the name **`unix`**: the service that holds the state of local sockets that more than one process holds (S9-SPEC, amendment 2026-12-26 (fourth)). A program's view has it if the profile gives it, like any name (OD97). A program without the name still uses local sockets, and one that is given a socket by `fork`, `exec` or `SCM_RIGHTS` shares its state through the record the sender made; without the name it cannot make a new record, and the description is shared by its flags alone.

## Amendment 2026-12-26 (second): `/svc/unix` keeps no handles (OD465) — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-26** ("You may change the specs as you've described", on the one-queue plan whose amendment text is in `docs/records/onequeue-plan-2026-12-26.md`). The approval covers this amendment and no other. An agent may not amend a spec without it.

It changes the amendment of 2026-12-26: `/svc/unix` keeps the state of a shared local socket and none of its handles (S9-SPEC, amendment 2026-12-26 (sixth)).

## Amendment 2026-12-26 (third): the read half's shut state of a stream is the socket's (SC3, OD467) — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-26** ("yes", accepting the recommendations of the split-conduits audit, `docs/records/split-conduits-audit-2026-12-26.md`, including TCP `SHUT_RD` discarding what arrives and the change to the frozen kernel spec under the epic's one ABI bump). The approval covers this amendment and no other. An agent may not amend a spec without it.

It changes the sentence "`O_NONBLOCK` and the read half's shut state are bits of one kernel event": for a stream (TCP, `socketpair`, connected AF_UNIX) only `O_NONBLOCK` is a bit of the description's event; the read half's shut state is the socket's (S9-SPEC, amendment 2026-12-26 (eighth)). For message sockets both stay bits of the event.

## Amendment 2026-12-30: `pidd` writes the terminal's page (OD488) — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-30** ("The other spec drafts are all approved.", on the drafts in `docs/records/spec-drafts-2026-12-30-signals.md`, draft 4). The approval covers this amendment and no other. An agent may not amend a spec without it.

In item 6 of the amendment of 2026-12-20 (third), "`consoled` publishes the terminal's foreground group in a read-only page each client maps." becomes "`pidd`, which keeps the
terminal's foreground group, writes it in a read-only page each client of the terminal maps."

## Amendment 2026-12-30 (second): the kernel memory a quota allows — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-30** ("The other spec drafts are all approved.", on the drafts in `docs/records/spec-drafts-2026-12-30-signals.md`, draft 6). The approval covers this amendment and no other. An agent may not amend a spec without it.

In item 1 of the amendment of 2026-12-15, "pages, the kernel memory and queued data they cause (an eighth each), and their processes" becomes: "pages; the queued data they cause, an eighth of the memory; the kernel
memory they cause, the larger of an eighth of the memory and 1 MiB for each process the quota allows; and their processes".

## Amendment 2026-12-30 (third): the rights of the default namespace (Q12) — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-30** ("The other spec drafts are all approved.", on the drafts in `docs/records/spec-drafts-2026-12-30-signals.md`, draft 9). The approval covers this amendment and no other. An agent may not amend a spec without it.

Q12 gains, after "(`null`, `zero`, `urandom`, `tty`)": "Each is mounted with the right to write unless the place is itself read-only or the program's starter may not write there (S4-SPEC, amendment of 2026-12-30 (fifth))."

## Amendment 2026-12-30 (fourth): every program inherits its working directory in the bundle — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-30**: asked "Do you approve the six redirection amendments as written?", with the dead end's two choices put to them (a write dropped, or refused with an error), the owner answered "Approve as written", on the drafts in `docs/records/spec-drafts-2026-12-30-streams.md` (draft 5). The approval covers this amendment and no other. An agent may not amend a spec without it.

It changes item 6 of the amendment of 2026-12-20 and adds to Q12.

1. **The working directory is inherited one way.** Item 6's sentence becomes: "inherited: every program gets its starter's current
   directory, after any `chdir`, as the working-directory record of its bundle: the directory's connection and its path". The startup
   message has no `.` entry. `PWD` is an ordinary environment variable that says the path, and carries nothing.

2. **It is an open directory, not a name.** The working directory is a thing the starter holds open and hands on, like a descriptor. It
   need not be reachable by name in the new program's namespace, and it gives the program that directory's subtree with the rights of
   the connection and nothing above it (`..` does not climb out of a directory handle, OS-ARCHITECTURE section 10).

3. **Its rights, and who pays.** A program the shell starts itself gets a fresh connection with the rights of S4-SPEC's amendment of
   2026-12-30 (fifth), opened from the program's own account, so what it makes there is charged to it. A program started by another
   program gets a duplicate of the starter's own connection: no more rights than the starter has, and charged where the starter's is.
   A program started with no bundle has no working directory, and a relative path fails with `ENOENT`.

4. **Q12.** "standard input, output and error" in Q12 are descriptors 0, 1 and 2 as the starter gave them. An open file or directory a
   program inherits may lie outside what its namespace can name: the starter, who could reach it, opened it and gave that one open thing
   (item 7 of the amendment of 2026-12-20). The namespace bounds what a program can open by name; it does not bound what it is handed.

## Amendment 2026-12-31: a signal handler's context inside a C library call — **user-approved**

**This amendment was made with the project owner's explicit permission, given in conversation on 2026-12-31**: shown the paragraph below, with the one remaining difference from Linux explained (code that a handler sent elsewhere out of a waiting call cannot come back to that call), and asked to approve it, the owner answered "The USER-VIEW-SPEC paragraph change is approved." The approval covers this amendment and no other. An agent may not amend a spec without it.

It adds to "Delivery is in user space" in item 1 of the amendment of 2026-12-20 (third), after "and changes the handler made to its `ucontext` count.":

> A signal that finds its thread inside a C library call is delivered by that thread, at the call's end or in its wait, and its context is then of a point inside the library, as on Linux for a signal that interrupts a system call. Every change the handler makes to it counts. A handler that changes the `pc` of a context taken in a wait leaves that call for good, as `siglongjmp` does; resuming that context later ends the process with a named line.

## Amendment 2027-01-02: the program boundary made precise (DL1, DL6, DL8) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2027-01-02:** asked about the spec amendments that were waiting for review, the owner answered "all approved". It was written from the sentences proposed in the plans of the `dynlink` and `dynamic` work to what the code does, and where it differs from a draft it says what the code does; this final wording was not put to the owner before it was appended. An agent may not amend a spec without the owner's approval.

It adds to the amendment of 2026-12-17.

1. **`LIBOS_SYSTEM` and `LIBOS_PRIVATE` are no interface:** their names may change or go in any release. A name of `LIBOS_1` that a stored program binds is released.
2. **The system set** includes the tools `ping` and `netinfo`, which speak the network service's protocol and are version-locked with it.
3. **A load that fails** ends the process before any code of the program or its libraries runs, with exit status -3004, which `wait` shows as 127. The debug output names the module and the reason; for any reason but lack of memory the program's standard error does too.
4. **Binding.** There are no copy relocations. No definition in a program or a library replaces the library's own calls to itself.
5. **Errors.** The POSIX and C calls report as their standards say, mostly -1 and `errno`. The `os_*` calls that can fail answer a status, 0 or negative.
