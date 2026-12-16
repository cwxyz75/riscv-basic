---
id: QDEF3
kind: slice
title: "Server tables and shell lines without counts: registry names (255 bytes, charged), `procd`, `/etc/mounts`, `memd` scopes and pagers, the foreground set; pipeline stages and words, `ish`'s line, `consoled`'s canonical line"
area: session
horizon: long
complexity: M
change_risk: M
epic: quota-defaults
blocked_by: [QDEF2]
refs: [QDEF0, OD406, OD409, OD97, OD118, SD-SPEC, S4-SPEC, FS-SPEC, SHELL-SPEC, T131, T106]
---

**What.** The tables servers keep and the shell's line limits lose their counts. Two rules take their place:
- What a client makes a server keep is charged to its account as held bytes, and admitted through `svc::Room` (QDEF2).
- What only trusted callers add (`procd`'s entries, `memd`'s scopes and marks, `/etc/mounts`) has no cap at all: its callers' own bounds
  hold it, and the server's memory through `Room`.

Name lengths become Linux's: 255 for a name, 251 for a volume (`vol-` + name must fit a registry name), 32 for a user (QDEF1). Line lengths
become Linux's too: 4095 bytes for a canonical terminal line (`N_TTY_BUF_SIZE` less one), and no limit for `ish`'s own editor or the
compat shell's parser. `ish`'s history keeps bash's `HISTSIZE` default, 500.

## Today, and the solution for each

### 1. The service directory

**Today** (`svc/src/directory.rs`):
- `MAX_NAME` 64 (`:13`), used by `valid_name` (`:18-22`).
- `MAX_NAMES` 256 (`:14`), checked in `publish` (`:115`).
- `View` holds `BTreeSet<Vec<u8>>` (`:36-60`), with no charge.
- `registryd` calls `publish`; the files are `init/src/bin/registryd.rs` and `svc/src/directory.rs`.

**Solution:**
- `MAX_NAME = names::MAX_NAME` (255), and `svc` depends on `names` (pure). Delete `MAX_NAMES`.
- `Directory::publish(name, listener, payer: AccountId, accounts: &mut Accounts, room: &mut impl Room)`:
  - checks `room` and charges `name.len() + NAME_ENTRY_BYTES` (`NAME_ENTRY_BYTES = 64`, the entry's map share and its listener field) to the
    payer as held bytes;
  - records `(payer, bytes)` in the entry.
- A republish of a stale name credits the old payer and charges the new one.
- `unpublish` credits.
- **The charge keeps the payer's account alive.** `Accounts::close` refuses while `held != 0` (`accounts.rs:181`), so the runtime's reap
  (`rt/src/service.rs:451-462`) leaves a payer's account, and the accounts above it, open while one of its names is published, even after its
  last connection closes. Nothing moves and nothing is searched: `unpublish` or a republish credits the recorded payer, which is still
  alive. (Each such account costs its own `ACCOUNT_BYTES`, already charged to its parent's chain, QDEF2 step 2.)
- `View::restrict` is charged the same way to the asking connection's account: the sum of its names' lengths plus 64 a name. The new
  connection's `Conn` records `(account, bytes)`; `closed` credits it.
- `registryd` passes the connection's account and `Core` as the `Room`.
- **A listener's name is found by the listener, not by a walk.** Today a listener close (`registryd.rs:98-113`) walks every entry to find
  the names bound to that handle. Each publish carries its own handle, so a listener names one entry. `Directory` gains
  `by_listener: BTreeMap<L, Vec<u8>>` (`L: Ord + Copy`), kept in step with `entries` by `publish` (insert; a republish removes the old
  listener's key and inserts the new one), `unpublish` (remove), and `mark_stale_listener(l)` (look up, mark that entry stale). Its nodes
  are charged with the entry (`NAME_ENTRY_BYTES` covers both maps' shares, and the name is counted twice: the charge is
  `2 * name.len() + NAME_ENTRY_BYTES`). `registryd::other_event` calls `mark_stale_listener(h)`, and `listeners()` is deleted if nothing
  else uses it.
- **`READDIR` reads one page, not every name.** Today each page calls `list(&view)` (`directory.rs:155-161`), which copies every visible
  name, then keeps those after the cookie and takes 128 (`registryd.rs:197-212`): listing `N` names costs O(N^2/128). Replace `list`
  with `Directory::list_after(view, after: &[u8], n: usize) -> Vec<Vec<u8>>`: for the full view,
  `entries.range::<[u8], _>((Excluded(after), Unbounded)).take(n)` (from the start when `after` is empty); for a restricted view, the same
  range over the view's own set, keeping the names `entries` has. `registryd` calls it with `n = 128`.
- **The view is shared, not copied.** Today every request clones the connection's view (`registryd.rs:139-144`), the whole name set, which
  can now be thousands of names. `Conn.view` becomes `Rc<View>`; a request takes `Rc::clone` (a count), and `restrict` builds a new
  `Rc<View>` for the new connection.

### 2. `procd`

**Today** (`init/src/bin/procd.rs`): `MAX_ENTRIES` 256 (`:51`), a `Vec<Entry>` with a linear `entry(pid)`, checked at `:398-405`. A full table
closes the new entry's handle.

**Solution:**
- `entries: BTreeMap<u32, Entry>` keyed by pid, with no count.
- Entries come only from the shell's control channel (trusted, UV6), and each one is a process the shell started. The `apps` job or the
  kernel's process backstop bounds them.
- Admit each through `Core::room(size_of::<Entry>() + args.len())`; on refusal, close the handle, as today when the table is full.
- Iteration (`ps`, `readdir`) is in pid order, which is what it is today.
- **A `/proc` page reads one page.** Today `dir_entries(Root)` (`procd.rs:329-341`) formats and sorts every pid on every page, and
  `file::entries_after` then searches for the cookie. For `Node::Root`, `READDIR` builds its page directly: the pids after the cookie
  (`entries.range(c + 1..)`, where `c` is the cookie parsed as a pid, or from the start when it is empty or not a pid), up to the page's
  room, then `SYS_FILES` once the pids are exhausted (the cookie of a sys file name continues within `SYS_FILES`). `Node::Pid` keeps
  its fixed list.
- **`/proc/loadavg` keeps its figures instead of counting them.** Today it makes one `process_exit_code` system call per entry on every
  read and scans for the largest pid (`procd.rs:316-323`). `last` becomes `entries.last_key_value()`. `Procd.running: usize` is kept
  up to date: an entry is added running and its process handle is bound on procd's port for TERMINATED under the key
  `ENTRY_KEY | pid` (top bit tags, as `CTL_KEY`); `other_event` for that key decrements `running` once (an `Entry.ended: bool` keeps it
  once) and unbinds; a `D` that removes a still-running entry decrements it and unbinds. The bind is part of the entry's admission
  (a failed bind closes the handle, as a full table does today). A port binding needs the WAIT right, so the shell's `proc_announce`
  (`sh.rs:802`) duplicates the handle with `INSPECT | TRANSFER | WAIT`.

### 3. `/etc/mounts`

**Today** (`mounts/src/lib.rs`):
- `MAX_NAME` 32 (`:51`), used by `valid_name` (`:87-94`).
- `MAX_ENTRIES` 64 (`:52`), checked at `:136` beside a linear duplicate scan.
- `volmgr` publishes `vol-<name>` and `vol-uuid-<hex>` (`init/src/bin/volmgr.rs:250-252`).

**Solution:**
- `pub const MAX_NAME: usize = names::MAX_NAME - b"vol-".len();` (251).
  - `mounts` depends on `names` (pure, `no_std`; add it to `mounts/Cargo.toml` if absent), **not** on `svc`.
  - `svc::directory::MAX_NAME` is `names::MAX_NAME` too (item 1), so the two cannot drift.
  - Add `const _: () = assert!(b"vol-uuid-".len() + 32 <= names::MAX_NAME);`.
  - The comment names `volmgr`'s `vol-<name>` (`volmgr.rs:250-252`) as the reason for the 4.
- Delete `MAX_ENTRIES`. The duplicate check uses two `BTreeSet`s (uuids, names) built during the parse.
- The profile's volume names use `mounts::valid_name` (QDEF1 step 4).

### 4. `memd`

**Today** (`init/src/bin/memd.rs`):

| Constant | Line | Checked at | Value |
|---|---|---|---|
| `MAX_MARKS` | `:42` | `:314` | 64 |
| `MAX_SCOPES` | `:43` | `:637` | 64 |
| `MAX_PAGERS` | `:44` | `:519` | 256 |
| `MAX_CLIENTS_PER_SCOPE` | `:46` | `:381-386` | 8 |
| `MAX_PAGERS_PER_SCOPE` | `:47` | `:519` | 4 |

Each client gets an account of its own under ROOT (1 connection, 2048 held, 2 in flight; `:388-395`).

**Solution:**
- **Scopes and marks** come only from `sessiond` (`MemdAttach`) and `init` (`MemdControl`), both trusted. They lose their caps, and each
  insert is admitted through `room`. Delete `MAX_SCOPES` and `MAX_MARKS`. They are also no longer `Vec`s searched by id: today
  `scope_index` (`:267`) is a linear search run per forwarded open, per stat, per kill and once per pager inside `trim_all`;
  `add_mark` (`:310`), `kill` (`:246`) and `drop_scope_if_done` (`:281-289`) walk every mark; and `closed` runs
  `pagers.retain(has_conn)` (`:602-603`) on every connection close. The tables become:
  - `scopes: BTreeMap<u32, Scope>` keyed by the scope id (ids rise from `next_scope`); `scope_index` is deleted and each caller does
    `scopes.get(&id)`/`get_mut`.
  - `marks: BTreeMap<u64, Mark>` keyed by the job's koid (the duplicate check of `add_mark` is `contains_key`, `kill` is `remove`), and
    `Scope.marks: BTreeSet<u64>`, the koids that scope offered, kept by `add_mark`, `kill`, the prune and the scope's drop.
    `drop_scope_if_done` removes exactly `Scope.marks` from `marks`.
  - `pagers: BTreeSet<u64>` (connection keys). `Conn` gains `key: u64`, so `closed(conn)` removes `conn.key` if `conn.pager.is_some()`.
    `trim_all` iterates the set.
  - **Per-scope figures kept, not counted.** `Scope` gains `pagers: u64`, `cache_pages: u64` and `marks.len()`; `Memd` gains the same
    three machine-wide. `OP_PAGER` (a new registration) adds to the pager count and its pages to `cache_pages`; `OP_REPORT` adjusts
    `cache_pages` by `new - old`; `closed` of a pager subtracts both; `add_mark`/`kill`/prune/scope drop keep the mark counts.
    `stat_for` (`:324-368`) then reads them in O(1) (today it walks every pager of every scope and every mark on each `OP_STAT`,
    which `procd`'s `/proc/meminfo` reaches from any program).
- **No work per message at NORMAL.** Today the runtime calls `next_deadline` (`:612`) and `tick` → `evaluate` (`:186-207`) on every loop
  iteration (`rt/src/service.rs:869`, `:888`), so on every message `memd` serves; between them they call `jobs()` (one `job_usage`
  system call per mark) twice and `prune_marks` (one more per mark, with a `Vec::remove` each), about three system calls per mark per
  message, even at NORMAL. Replace:
  - `next_deadline` returns `None` at NORMAL before anything else (the reactor has no wake there), and otherwise passes
    `!marks.is_empty()` as "a victim may exist" instead of choosing one.
  - **Marks are pruned only where they are read.** `prune_marks` stops running on every `evaluate`. Its test (`job_usage` fails, or the
    job's limit reads 0 because it was killed) moves into the one pass that reads every mark, the victim choice below: a mark found
    ended there is removed (from `marks` and its scope's set) and its handle closed, in the same walk. An ended mark is otherwise only
    memory until then: marks come from trusted callers, one offer per session plus `init`'s manifest marks, and a session's go when its
    scope drops. (A port binding on the job's `NO_PROCESSES` is not used: that signal is a level and is up for a live job that has no
    process at the moment, such as an idle session's `apps` job.)
  - `evaluate` calls `jobs()` (now also the prune) and `choose_victim` only when the reactor's step can kill: at CRITICAL with marks
    present, at most once per step that kills (not eight times a call). That O(marks) pass is the choice itself (Linux's
    `select_bad_process` walks every task) and runs only then. At NORMAL and LOW, `evaluate` reads no job.
- **Scope accounts.** Opening a scope opens an account for it: a child of ROOT with `svc::Limits::NONE`, kept in `Scope`. Each client's own
  account (unchanged limits: a client is one connection) opens **under the scope's account**, not under ROOT.
- **Clients and pagers.** Delete `MAX_CLIENTS_PER_SCOPE`. Delete `MAX_PAGERS` and `MAX_PAGERS_PER_SCOPE`, and with the latter the
  `in_scope` count `OP_PAGER` makes by walking every pager (`:512-517`): a pager is a registered client connection, so pagers are at
  most clients. A pressure notice is one held message per pager, already charged to the pager's account.
- The LOW and CRITICAL fan-out sends one notice per pager: O(pagers) userspace work in a policy daemon, and accepted. Each send looks its
  scope up in the map (O(log scopes)), not by a walk.
- Closing a scope closes its account once its clients have gone (`reap` does it).

### 5. The foreground set

**Today:**
- `proto/src/console.rs:49-50` `MAX_JOBS` 16, checked in `decode` (`:139`) for `OP_SET_FOREGROUND`, and pinned by the tests at `:271-275`.
- `consoled.rs:342` reads into `[u64; MAX_JOBS + 1]` and keeps `jobs: Vec<u64>` (`:72`).
- `sh.rs:550-568` `register_foreground` sends every stage's process handle in one `SetForeground`.

**Solution:**
- The limit per message becomes `abi::limits::MAX_MSG_HANDLES`, a wire figure (253 after KLIM6; use the name). Delete `MAX_JOBS`.
- Add `OP_ADD_FOREGROUND: u16 = 9`: the same encoding as `SetForeground`, carrying 1 to `MAX_MSG_HANDLES` handles, which **adds** them to the
  set.
  - Its retry class is `Retry::Id` (add it to `REQUESTS`): it is not idempotent.
  - `Control::AddForeground`.
- `consoled`:
  - reads into `[u64; MAX_MSG_HANDLES]` and appends to `jobs` on `AddForeground`;
  - answers `AddForeground` with no foreground set as `BAD_STATE` (status code as the other refusals of `on_ctl`).
- The shell sends the first `MAX_MSG_HANDLES` with `SetForeground` and the rest in chunks with `AddForeground`. A failed chunk closes the
  remaining duplicates and returns `false`, as a failed `SetForeground` does.

### 6. The compat shell's parser (`shell-core`)

**Today:** `MAX_STAGES` 16 and `MAX_WORDS` 64 (`shell-core/src/lib.rs:16-17`), checked at `:56`, `:86` and `:109`, with
`ParseError::TooManyStages` and `TooManyWords` (`:28-29`, messages `:38-39`). They are pinned by the tests at `:468-475`, and S4-SPEC 4d
(`:265`) states them.

**Solution:**
- Delete both constants, both variants and their checks. A line's stages and words are bounded by the line, which the terminal bounds
  (item 7), and by the startup message for what reaches a program (LLIM3's figures).
- Each stage is a process in `apps` (QDEF1's bounds).

### 7. Line lengths

**`ish`** (`ish/src/line.rs`):
- `MAX_LINE` 4096 (`:57`), checked in `insert` (`:174`), and pinned by `ish/tests/line_props.rs:221-223`.
- `MAX_HISTORY` 200 (`:56`, `:124`), pinned by `line_props.rs:206`.

Solution: delete `MAX_LINE`, so the line is the shell's own memory (bash and readline have no limit). `MAX_HISTORY` becomes 500, bash's
`HISTSIZE` default.

**`consoled`'s canonical line.**
- Today: `proto::tty` uses `console::LineEditor` (`home/console/src/editor.rs:5`, `MAX_LEN` 255, a fixed `[u8; MAX_LEN]` buffer at `:44`).
  So a canonical-mode line in the OS is at most 255 bytes, and S4-SPEC 4d (`:265`) says so.
- `home/console` is the home computer's crate: its 255 is the home computer's contract and must not change (CLAUDE.md, "Layout and
  boundaries").

Solution, in `home/console`:
- Make the buffer length a const generic without changing the home computer's type:
  - rename the struct `LineEditorN<const N: usize>`, with `buf: [u8; N]`;
  - add `pub type LineEditor = LineEditorN<MAX_LEN>;`;
  - `impl<const N: usize> LineEditorN<N>` keeps `pub const fn new()`.
- The home kernel and the home tests use `LineEditor` as now, and their goldens do not move.
- Check this with `make test` for `home/console` only (`cargo test -p console`, targeted) and `make home-kernel` (a build): the home
  computer's behaviour is unchanged.

Solution, in `proto::tty` (`proto/src/tty.rs:27`, `:51`, `:69`, `:91`, `:204`, `:214`):
- use `LineEditorN<CANON_MAX>`, with `pub const CANON_MAX: usize = 4095` (Linux's `N_TTY_BUF_SIZE` less one: the longest canonical line
  Linux delivers).

## Acceptance (written first; each fails today)

Host (the engineer runs each once, targeted):
- **`svc/tests/directory_model.rs`**:
  - The `MAX_NAMES` loop (`:127`) becomes: a publisher whose account has `held_bytes = 8192` is refused `Quota` once its names' charges
    (twice the name's bytes plus 64 each) would exceed 8192; a NONE publisher publishes 10,000 names.
  - A 255-byte name is valid and a 256-byte one is not. Today the limit is 64, so a 65-byte name fails.
  - A republish of a stale name moves the charge (old payer's usage down, new payer's up, both by the entry's bytes).
  - `a_payers_charge_keeps_its_account`: a payer account whose last connection is released while one of its names is published is still
    open (`close` is `Invalid`), and `unpublish` credits it so that `close` succeeds.
  - `readdir_reads_one_page` (step counter: `Directory` gains `pub fn steps(&self) -> u64`, entries visited by `list_after` and the
    listener lookup, always compiled): `list_after(all, cookie, 128)` from a cookie in the middle visits at most 129 entries at 1,000 and
    at 10,000 names; for a 3-name view over 10,000 names it visits at most 4. Today `list` visits every name. The pages read in a loop
    from an empty cookie yield every name once, in order, against a plain sorted-list reference.
  - `a_closed_listener_is_found_by_its_handle`: with 10 and then 10,000 names published, `mark_stale_listener(l)` adds the same steps,
    and exactly that name becomes stale.
- **`mounts`** host tests:
  - a 251-byte name parses and a 252-byte one does not (today 32);
  - `profile/tests/profile.rs`: a profile whose program mount names a 251-byte volume parses (today `valid_name` refuses anything above 32);
  - 1000 distinct entries parse (today refused after 64);
  - duplicates are still refused;
  - the no-panic sweep is unchanged.
- **`proto/src/console.rs`** tests:
  - `decode` of `SetForeground` with `MAX_MSG_HANDLES` handles is OK and with one more is `BadHandles` (today the limit is 16);
  - `AddForeground` round-trips, and its `retry_class` is `Id`.
- **`shell-core`** tests: a 100-stage line and a 10,000-word line parse. Today they are `TooManyStages` and `TooManyWords`.
- **`ish/tests/line_props.rs`**:
  - a 100,000-character line is kept whole (today 4096);
  - history holds 500 (today 200).
- **`home/console`**: `LineEditorN::<4095>` delivers a 4095-byte line and drops the 4096th byte. `LineEditor`'s existing tests (`:241-245`,
  255) pass unchanged.
- **`proto/src/memd.rs`** (the tables move into a pure `pm::Book`: scopes, marks, pagers and the kept figures of item 4, with the handles
  as plain numbers, and `pub fn steps(&self) -> u64` counting the entries visited; `memd.rs` keeps the system calls):
  - `stat_reads_kept_figures`: `stat_for(scope)` adds the same steps with 1 and with 1,000 marks and pagers spread over 100 scopes, and
    its figures equal a reference that sums them from a plain list after a seeded random run of registrations, reports, closes, marks,
    kills and scope drops.
  - `normal_reads_no_job`: at NORMAL and at LOW, `Book::needs_jobs(level)` is false, so `memd`'s loop makes no `job_usage` call; at
    CRITICAL with marks it is true.
  - `dropping_a_scope_visits_its_own_marks`: dropping a scope with 2 marks among 1,000 visits 2.
- **`proto/src/procfs.rs`** (new, pure: `root_page(pids: &BTreeMap<u32, E>, cookie: &[u8], max: usize) -> Page`, the pids and the sys
  files of one `/proc` page, used by `procd`, with a visit count in `Page`):
  - `a_proc_page_reads_one_page`: from a cookie in the middle, one page of 64 visits at most 65 entries at 300 and at 30,000 pids; pages
    read from an empty cookie yield every pid in order and then every sys file once.

QEMU suite:
- **`procd_lists_more_than_256_programs`** (replaces the s4e step the first plan had).
  - Start `procd` as the meminfo rig at `init/src/bin/suite.rs:16570-16600` does.
  - Send 300 `A` control messages (`pid` 1000 to 1299, args `sleep`), each carrying a duplicate of **one** child process handle (with `INSPECT | TRANSFER | WAIT`, as the shell's now are). `procd`
    keys entries by pid, so 300 entries need one process, not 300. The test therefore runs on any boot, the 256 MiB suite included: the
    process backstop there is 256.
  - Read `/proc` through procd's directory connection: 300 pid entries plus the fixed files.
  - Today the 257th is missing (`MAX_ENTRIES` 256).
  - Then kill the child, and `/proc` lists none of them once procd has seen the ends (as `ps` does today).
  - Before the kill, `/proc/loadavg` reads `300/300 1299`; after it (and before the shell's `D`s), `0/300 1299`: the running count is
    kept from the TERMINATED events, not counted by system calls.
- **`a_foreground_set_larger_than_one_message_is_ended_by_ctrl_c`** (`AddForeground` needs a QEMU check: the host test proves only the
  encoding, not that `consoled` appends to the set and ends what was added).
  - Start `consoled` as `request_ids_consoled` does (`init/src/request_ids_tests.rs:505-530`: the serial and tty sockets and the control
    channel held by the suite).
  - Start 20 spinning children (`crash` spin).
  - Send `SetForeground` with `MAX_MSG_HANDLES` handles: duplicates of children 1 to 15, round-robin.
  - Send `AddForeground` with 10 more: duplicates of children 16 to 20 only, so those five are named **only** by `AddForeground`.
  - Write `0x03` to the serial socket.
  - Assert that all 20 children are TERMINATED within 2 s, the five of the added batch in particular.
  - Today `SetForeground` above 16 handles is `BadHandles` and op 9 is `BadOp`.
  - Mutation check by hand: make `consoled` replace the set on `AddForeground` instead of appending; children 1 to 15 then survive and the
    test fails.
- `memd_connection_classes_are_enforced` (`init/src/bin/suite.rs:15848`), extended: one scope registers 20 pagers, and all 20 get a trim
  notice at LOW. Today the 5th registration is refused (4 a scope), and so is the 9th client.

QEMU shell test (`scripts/s4e_shell_test.py`):
- **A 20-stage pipeline is ended by Ctrl-C, every stage.** `busybox cat | ` 19 times, then `busybox cat`; send `^C`; the prompt returns and
  `ps` shows none of them. Today the line is refused: "too many commands in pipeline".
- **A 1000-byte line typed to `cat`** in canonical mode comes back whole. Today it is cut at 255.

## Tests and docs to update in the same PR

- The tests above.
- `REQUEST-IDS.md`: the console row gains `console::OP_ADD_FOREGROUND` (id).
- `docs/reference/TEST-TOOLS.md`: rows of the extended tests, if listed.
- `INVARIANTS.md`: SV1 (QDEF2) gains "published names and views" in its test list (directory model).
- `SYSCALLS.md`: nothing.
- Existing items:
  - T131 (1): `/proc`'s view is unchanged, so no edit.
  - T106: no edit.

## Review and gates

Default review. No kernel code, so no lock census. About 900 to 1100 lines (the directory's range read and listener map, `procd`'s page and
kept running count, `pm::Book` and memd's maps add about 300 with their tests).
