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
- `unpublish` credits. An entry whose payer's account is reaped keeps its charge on the nearest living ancestor; use `Accounts::parent`, as
  OD198 does for memfs owners.
- `View::restrict` is charged the same way to the asking connection's account: the sum of its names' lengths plus 64 a name. It is credited
  when the view's connection closes.
- `registryd` passes the connection's account and `Core` as the `Room`.

### 2. `procd`

**Today** (`init/src/bin/procd.rs`): `MAX_ENTRIES` 256 (`:51`), a `Vec<Entry>` with a linear `entry(pid)`, checked at `:398-405`. A full table
closes the new entry's handle.

**Solution:**
- `entries: BTreeMap<u32, Entry>` keyed by pid, with no count.
- Entries come only from the shell's control channel (trusted, UV6), and each one is a process the shell started. The `apps` job or the
  kernel's process backstop bounds them.
- Admit each through `Core::room(size_of::<Entry>() + args.len())`; on refusal, close the handle, as today when the table is full.
- Iteration (`ps`, `readdir`) is in pid order, which is what it is today.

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
- **Scopes and marks** come only from `sessiond` (`MemdAttach`) and `init` (`MemdControl`), both trusted. They become `Vec`s with no cap,
  each push admitted through `room`. Delete `MAX_SCOPES` and `MAX_MARKS`.
- **Scope accounts.** Opening a scope opens an account for it: a child of ROOT with `svc::Limits::NONE`, kept in `Scope`. Each client's own
  account (unchanged limits: a client is one connection) opens **under the scope's account**, not under ROOT.
- **Clients and pagers.** Delete `MAX_CLIENTS_PER_SCOPE`. Delete `MAX_PAGERS` and `MAX_PAGERS_PER_SCOPE`: a pager is a registered client
  connection, so pagers are at most clients. A pressure notice is one held message per pager, already charged to the pager's account.
- The LOW and CRITICAL fan-out walks every pager: O(pagers) userspace work in a policy daemon, and accepted.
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
  - The `MAX_NAMES` loop (`:127`) becomes: a publisher whose account has `held_bytes = 8192` is refused `Quota` once its names' bytes plus 64
    each exceed 8192; a NONE publisher publishes 10,000 names.
  - A 255-byte name is valid and a 256-byte one is not. Today the limit is 64, so a 65-byte name fails.
  - A republish of a stale name moves the charge (old payer's usage down, new payer's up, both by the entry's bytes).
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

QEMU suite:
- **`procd_lists_more_than_256_programs`** (replaces the s4e step the first plan had).
  - Start `procd` as the meminfo rig at `init/src/bin/suite.rs:16570-16600` does.
  - Send 300 `A` control messages (`pid` 1000 to 1299, args `sleep`), each carrying a duplicate of **one** child process handle. `procd`
    keys entries by pid, so 300 entries need one process, not 300. The test therefore runs on any boot, the 256 MiB suite included: the
    process backstop there is 256.
  - Read `/proc` through procd's directory connection: 300 pid entries plus the fixed files.
  - Today the 257th is missing (`MAX_ENTRIES` 256).
  - Then kill the child, and `/proc` lists none of them once procd has seen the ends (as `ps` does today).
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

Default review. No kernel code, so no lock census. About 600 to 800 lines.
