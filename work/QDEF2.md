---
id: QDEF2
kind: slice
title: "Accounts and service pools without counts: none of its own in every field, held bytes for every record a server keeps for a client, fallible admission, one program account rule"
area: ipc
horizon: long
complexity: H
change_risk: M
epic: quota-defaults
blocked_by: [QDEF1]
refs: [QDEF0, OD406, OD409, OD414, OD84, OD191, OD197, OD186, R-SPEC, S4-SPEC, INVARIANTS-H5, INVARIANTS-J7, T297]
---

**What.** Service accounts (R-SPEC 3) keep their mechanism but lose their fixed figures:
- every field of an account's limits may be "none of its own";
- the per-program default is none;
- every service's pool is none;
- the 256-account cap goes.

Two rules replace the counts:
- Every byte a server keeps for a client is charged to the client's account chain as **held bytes**: held replies, request-id outcomes,
  sub-account records, and (QDEF3) names, views and queued reads.
- A server admits new state for a client only after a fallible check that its heap can grow (`svc::Room`). Otherwise it refuses with
  `NO_MEMORY` and never aborts.

A session with a profile quota gives each program the account `profile::program_account` derives (QDEF1).

## Today

**Accounts** (`svc/src/accounts.rs`):
- `DEFAULT_LIMITS` (`:46-55`): 16 connections, 64 KiB held, 16 in flight, stream 0, file bytes none.
- `MAX_ACCOUNTS = 256` (`:57-58`), checked in `open` (`:132-134`) against a `Vec` with a free list (`:84-87`, `:148-156`).
- `open` refuses a child looser than its parent (`:123-131`). Only `file_bytes == u32::MAX` means "none of its own, allowed under any
  parent".
- Accounts are reaped when idle (`rt/src/service.rs:449-461`). An account whose only child holds connections stays alive, so a client can
  build a chain of accounts with one connection between them. Today only `MAX_ACCOUNTS` bounds that chain.

**Program accounts:**
- The launcher mints `PROGRAM_ACCOUNT = svc::DEFAULT_LIMITS` on every namespace entry (`init/src/bin/launcher.rs:41-66`). A forwarded
  connection in a tighter account makes that request looser than its parent, `BAD_REQUEST`, which ends the spawn (T297).
- The shell uses `shell_core::program_limits` (`shell-core/src/lib.rs:216-249`), a table keyed on the program's name:
  - connections: `busybox` and `ctest` 64, `sqlite3` and `lua` 32, everyone else 16;
  - file bytes: `FILE_BYTES_DEFAULT` 1 MiB (`:218`), `FILE_BYTES_WRITER` 4 MiB (`:220`), `lua` 2 MiB.
  - The callers are in `init/src/bin/sh.rs` (the account mints near `:1900-1925`, `refuses_room` at `:186`).

**Every service's pool** (`POOL`, the root account):

| Service | Where | Connections | Held | In flight |
|---|---|---|---|---|
| memfsd | `memfsd.rs:26` | 200 | 2 MiB | 16 |
| fsd | `fsd.rs:71` | 200 | 2 MiB | 16 |
| registryd | `registryd.rs:24` | 256 | 256 KiB | 16 |
| devd | `devd.rs:25` | 128 | 256 KiB | 16 |
| procd | `procd.rs:40` | 128 | 256 KiB | 16 |
| memd | `memd.rs:51` | 1024 | 1.5 MiB | 1024 |
| devmgr | `devmgr.rs:787` | 16 | 64 KiB | 16 |
| clockd | `clockd.rs:207` | 32 | | |
| rngd | `rngd.rs:349` | 64 | | |
| launcher | `launcher.rs:76` | 4 | 64 KiB | 4 |
| blkd | `blkd.rs:688` | 4 | 1 MiB | 1 |

Related figures:
- `devd.rs:35` `RANDOM_DEPTH = POOL.conns`.
- The sub-accounts a server makes for its own known clients: `fsd.rs:725`, `rngd.rs:281`, `clockd.rs:104`, `memd.rs:388-395`,
  `svc/src/ids.rs:231`.

**Allocation failure.** `rt::service::Core::add_conn` (`rt/src/service.rs:386-421`) inserts into `svc::ConnTable` and a `BTreeSet` with
infallible allocation. A server whose heap cannot grow aborts: the allocator returns null and `handle_alloc_error` ends the server
(`rt/src/heap.rs:11-13`). Only `svc/src/ids.rs:188`, `cookies.rs:146`, `accounts.rs:152` and `service.rs:793`, `:813` use `try_reserve`.

**Spec.** S4-SPEC 7 (`:178-185`) states memfsd's "at most 200 live connections in all" and "2 MiB of replies held".

**Tests that pin the old figures:**
- `svc/tests/program_accounts.rs`, which uses `DEFAULT_LIMITS.conns` throughout.
- The `shell-core` unit test `program_limits_are_the_default_but_for_the_programs_known_to_need_more` (`lib.rs:278-293`).
- Suite tests:
  - `memfsd_quotas_and_connection_limit` (`suite.rs:28812`): 200 connections;
  - `memfsd_accounts_confine_a_client` (`:28432`);
  - `launcher_program_accounts_nest_under_the_account_they_were_made_from` (`:28763`): the T297 `BAD_REQUEST`;
  - `memfsd_survives_memory_pressure_from_quota_legal_clients` (`:29401`);
  - `request_ids_are_charged_to_the_account`.
- `scripts/s4e_shell_test.py:438`: `ctest posix2`'s "a write past the account's file-bytes quota (4 MiB for ctest) is EDQUOT", which relies
  on the shell's name table.

## Solution, in order

1. **"None of its own" in every field.**
   - In `svc::Limits`, `u32::MAX` in any field is none of its own: allowed under any parent and held by the accounts above it. This
     generalises the `file_bytes` rule at `accounts.rs:128`.
   - `Accounts::open` refuses (`Refuse::Invalid`, `BAD_REQUEST` on the wire) only a **finite** field above the parent's finite room along the
     chain. Generalise `file_room` (`:159-172`) to a per-field `room(id, field)`.
   - **`stream_bytes` widens to `u64`** in `svc::Limits`, with `u64::MAX` none of its own. This ticket owns the widening (coordinator's
     ruling, 2026-12-15); net-limits' NLIM2 only uses it.
     - The account's usage word `Acct.stream` (`accounts.rs:73`) widens too, and so do `charge_stream`, `release_stream` and
       `stream_usage` (`:330-341`), all to `u64`. The generic `charge`/`credit` get a `u64` twin, or become generic over the counter type.
     - The other fields stay `u32`, with `u32::MAX` none of their own.
     - Callers to update: `init/src/bin/netd.rs:1118`, `:1329` (drop the `u64::from`), `:1498` (drop the `as u32`), `:1951`, `:2077`. The
       constants they use (`pn::limits::STREAM_BYTES_PER_ACCOUNT`, `POOL_STREAM_BYTES`) stay as they are here; NLIM2 changes them.
     - **No wire change.** Op 8 (`Account`) carries `a = conns | inflight << 32`, `b = held bytes` and an optional `c = file bytes` payload
       (`rt/src/fs.rs:405-450`, S4-SPEC 7 and its amendment of 2026-11-29). It has no stream field: an account made over op 8 gets
       `stream_bytes` none of its own (`u64::MAX`), which is what servers already assume (`fs.rs` never set it). No `proto` golden changes.
   - Add `pub const NONE: Limits` (`conns`, `held_bytes`, `inflight` and `file_bytes` `u32::MAX`, `stream_bytes` `u64::MAX`) and make
     `DEFAULT_LIMITS = Limits::NONE`. A server with no streams never charges `stream_bytes`.
   - The wire of op 8 is unchanged: it already carries 32-bit fields (`rt/src/fs.rs:405-450`).
   - T297's case changes. A launcher's NONE account under a tighter forwarded account nests, and the parent's limits bind; it is no longer
     `BAD_REQUEST`.
2. **Account records are paid for.**
   - Add `pub const ACCOUNT_BYTES: u32`: `size_of::<Acct>()` rounded up to a multiple of 64. A host test asserts it is at least the size.
   - `Accounts::open` first charges `ACCOUNT_BYTES` to the **parent's** chain as held bytes (`charge_held`, all or nothing); `close` credits
     it.
   - A refusal is `Refuse::Quota`, the same wire answer as today's `MAX_ACCOUNTS`.
   - Delete `MAX_ACCOUNTS` and the count check.
   - **`count()` stops scanning.** Today it filters the whole `Vec` (`accounts.rs:115-117`) and `open` calls it on every open. Add
     `live: usize` to `Accounts`: `new` sets it to 1 (the root), `open` adds 1, `close` subtracts 1, and `count()` returns it. Nothing in
     `open` reads it; it stays for the tests and for a server's statistics.
   - A chain of accounts with no connections then costs its root 64 bytes an account, so it is bounded wherever any account above has a
     held-bytes limit. With none anywhere, the server's memory bounds it (step 3), and the depth bound (step 2a) bounds every walk.
2a. **Depth and the charge walk** (OD414, owner 2026-12-16: an account chain is at most 16 deep, the root being 1, as jobs are).
   Today every `charge`/`credit` (`accounts.rs:223-261`), `would_admit_conn` (`:264`), `full_for_conn` (`:280`), `file_room` (`:162`) and
   `is_within` (`:293`) walks the whole chain to the root, on every request (`charge_inflight`), every held reply and every `add_conn`.
   Without `MAX_ACCOUNTS` a client could stack NONE accounts over op 8 without end and make every request it sends cost the
   single-threaded server O(depth). Two fields on `Acct` bound it:
   - **`depth: u8`.** The root is 1, and a child is its parent's plus one. `pub const MAX_ACCOUNT_DEPTH: u8 = 16`. `open` under a parent of
     depth 16 is `Refuse::Quota` (`QUOTA` on the wire for op 8), checked before the `ACCOUNT_BYTES` charge and before `room`. Every
     chain walk is therefore at most 16 steps.
   - **`up: Option<AccountId>`, the nearest limiting ancestor.** An account is *limiting* when any field of its limits is finite (not
     NONE); the root counts as limiting always, so every chain ends there. `open` sets `up = Some(parent)` if the parent is limiting,
     else `parent.up`. Nothing else changes it: limits never change after `open`, and a parent outlives its children.
   - **The charge walk is self, then `up`, then its `up`, and so on** (the account itself always, then only limiting accounts). `charge`,
     `credit`, `would_admit_conn`, `full_for_conn` and the per-field `room` (step 1) all use it. `is_within` keeps the `parent` chain
     (at most 16 steps).
   - **What usage means changes for a NONE account.** Its counters hold only what was charged to it directly (its own connections,
     holds, requests and records), not its descendants'; a limiting account's counters still include every account whose walk passes
     through it, which is all its descendants. `close`'s test (no connections, no children, nothing held) is unchanged and still exact:
     a descendant with usage implies `children != 0`. `usage()` and `stream_usage()` say so in their docs.
   - **Normalisation at `open`.** A finite field **equal to** the least limit along the parent's chain (`room(parent, field)`, step 1: the
     least limit, not limit less usage) is stored as none of its own: the child's usage never exceeds that ancestor's, so it could never
     bind, and storing it as finite would make the account limiting for nothing. A field above it is `Invalid` (step 1).
   - **Callers that read room.** `netd.rs:1329-1330` computes an account's stream room as `limits - stream_usage`; it calls the new
     `stream_left(a)` (the least `limit - usage` along the walk: self, then `up`) instead.
   - **What the depth means for programs.** In memfsd the shell mints a program's account under its starter's (`sh.rs:1479-1492`,
     `mint_account`), and the launcher adds one NONE level under each namespace entry (`launcher.rs:51-66`). A program at spawn depth
     `k` below the shell sits at account depth `k + 2` under the shell's own root, and a volume's at `k + 3` (the registry-forwarded
     account of `fsd.rs:724-730` is one more level). So spawn chains about 13 deep are served; a deeper start's mint answers `QUOTA`,
     and the shell reports "quota (memory filesystem: ...)" as for any refused mint. QDEF1's eight-deep chain is well inside it. QDEF1
     says the same in its step 3.
   - R-SPEC's amendment (OD414) states the 16 and the walk; this ticket edits no spec.
2b. **Reaping closed connections walks only the full account's subtree.** Today `rt::service::Core::reap_closed` (`rt/src/service.rs:320-335`)
   runs whenever an account on the chain is at its connection limit, and walks **every** connection of the server
   (`conns.keys()` copies all of them) with an `is_within` chain walk on each. Without the 200-connection pools, any client could make
   every refused open cost O(all connections): mint a 1-connection account with op 8, then keep opening.
   - **Child links in `Accounts`.** Add `first_child`, `next_sibling` and `prev_sibling: Option<AccountId>` to `Acct` (an intrusive
     doubly linked list of a parent's children). `open` pushes the new account at the head of its parent's list, and `close` unlinks it
     in O(1). The `children: u32` count stays (what `close` tests).
   - **`Accounts::subtree(top) -> Subtree`**: an iterator over `top` and every account below it, depth first, with an explicit stack of
     at most `MAX_ACCOUNT_DEPTH` entries (a `[Option<AccountId>; 16]`, no allocation).
   - **Connections by account in `ConnTable`.** Add `by_acct: BTreeSet<(AccountId, u64)>`, kept in step with `map` by `insert` and
     `remove` (the same rule as `holds`, T192). Its nodes are part of `CONN_BYTES` (step 3), so `room` admits them.
   - **`ConnTable::keys_within(&Accounts, top) -> Vec<u64>`**: for each account of `subtree(top)`, the keys in
     `by_acct.range((a, 0)..=(a, u64::MAX))`. `reap_closed(top)` iterates that list instead of `conns.keys()` and drops the
     `is_within` test.
   - **What this costs.** `top` is full, so its subtree holds exactly `top`'s connection limit of connections, plus the accounts above
     them (each living account has a connection or a child below it, or a charge such as a published name that the client paid for).
     The walk is the full client's own state. When `top` is the root of a server with a finite pool (only `blkd` keeps one, step 4)
     the walk is every connection, and there are four.
   - Accounts and `ConnTable` are in `svc`, so both are host-tested (below).
3. **`Room`: fallible admission.**
   - In `svc`, add `pub trait Room { fn room(&mut self, bytes: usize) -> bool; }`, and an `impl Room for Budget` (a byte budget) for the
     host tests.
   - `rt::service::Core` implements it:
     - `alloc::alloc::alloc` a `Layout` of `bytes + ADMISSION_SLACK`, where `ADMISSION_SLACK = 2 * proto::file::MAX_MESSAGE` (room for the
       request being served and its reply);
     - then `dealloc` it at once;
     - a null result is `false`.
     - The heap keeps one freed run (`rt/src/heap.rs:11-13`), so the growth that follows takes it.
   - The runtime calls `room` before each of these, and refuses with `Status::NoMemory` if it fails:

     | Point | What a refusal does |
     |---|---|
     | `add_conn`, sized `CONN_BYTES`: the slot, the state and the set entry, a `const` with a host test of its bound | drops the connection, as a full account does today |
     | `Accounts::open`, sized `ACCOUNT_BYTES` | the op-8 reply |
     | a held reply, sized by the reply | ends the connection, as a full account does today |
     | `IdTable::begin` | already `try_reserve`s; add the check |

   - QDEF3's tables use the same check.
   - The existing `try_reserve` sites stay.
4. **Pools.** Every `POOL` in the table becomes `svc::Limits::NONE`, keeping its `stream_bytes` and `file_bytes` meaning. The exceptions:
   - **`blkd` keeps its pool.** `inflight 1` is the driver's one request at a time, and `conns 4` its attach slots: a driver shape, not a
     client allowance.
   - **`memfsd`'s `file_bytes`** is `u32::MAX` (QDEF1 step 7); memfs's own `max_bytes` is IOL7's.
   - **`devd`'s random reads.** `RANDOM_DEPTH` (`devd.rs:35`) stops being `POOL.conns`. The outstanding requests to the random service
     stay at the backend's fixed depth (`RANDOM_DEPTH = 128`, today's figure, now a constant of its own: what the random service's
     channel holds); reads beyond it
     wait in `Devd.waiting: VecDeque<Waiting>` with no cap, where `Waiting { fill: Fill, account: AccountId, bytes: u32 }`.
     - A read that finds the backend full is admitted through `room`, charged to the reader's account as held bytes
       (`WAITING_BYTES = 64` plus `len`, the bytes it will collect), and pushed at the back. A refusal answers the read `QUOTA`
       (`NO_MEMORY` for `room`), as a full account does for a held reply.
     - When the backend has room (`backend()`, after each reply), the front is popped. **A closed reader is skipped lazily**: if
       `!core.has_conn(w.fill.key)` the entry's charge is credited to `w.account` and it is dropped. No close walks the queue.
     - The charge keeps the reader's account alive after its connection closes (`close` refuses while `held != 0`, step 2a) until its
       entry reaches the front. That delay is bounded by the queue ahead of it, which the random service drains.
     - A live entry's charge is credited when its read is answered (`answer_read`), whether it went to the backend or failed.
   - **The servers' own sub-accounts** for forwarded opens (read 2026-12-15). These three all become `Limits::NONE`:

     | Where | What it is | Its limits today |
     |---|---|---|
     | `fsd.rs:724-730` | a registry-forwarded `Open` of a volume | 64 connections, 256 KiB held, 16 in flight |
     | `rngd.rs:280-286` | a forwarded `Open` of `/svc/rng` | 4, 16 KiB, 4 |
     | `clockd.rs:103-109` | a forwarded `Open` of `/svc/clock` | 4, 4 KiB, 4 |

     Each is opened fresh under ROOT for every forwarded open. A client that wants more simply opens the name again, so the finite figures
     never bounded a client in total. The server is protected by the held-bytes charge and `room`. `stream_bytes` and `file_bytes` stay
     none.

     `memd`'s per-client account (`memd.rs:388-395`: 1 connection, 2048 held, 2 in flight) stays finite. It is the protocol's shape: a
     client is exactly one connection with at most two requests. QDEF3 re-parents it under its scope.

   S4-SPEC 7's figures change by the amendment of OD409.
5. **One program account rule.**
   - `shell_core::program_limits(prog, cap)` drops the name table and `FILE_BYTES_DEFAULT`/`FILE_BYTES_WRITER`.
     - Its signature becomes `program_limits(quota: Option<&profile::Quota>, cap: Option<svc::Limits>) -> svc::Limits`.
     - It returns `profile::program_account(quota)` (QDEF1), `min`-ed with `cap` field by field; a NONE field never lowers.
   - The shell passes its session's quota: it has the profile already, the way it has the grants (`sh.rs`, where `trusted` is built).
   - The launcher's `PROGRAM_ACCOUNT` stays `svc::DEFAULT_LIMITS`, now NONE: a grouping under the shell's account.
6. **`ctest posix2`'s EDQUOT step moves to the suite.**
   - Remove it from `libc/tests/c/posix2.c` and its expected line in `scripts/s4e_shell_test.py:438`. The unlimited `user` session has no
     file quota, only `/tmp`'s size.
   - Add `ctest edquot`, the removed code as a subcommand that prints the same lines.
   - Add the suite test `ctest_hits_edquot_at_its_accounts_file_bytes`:
     - it starts the launcher with `start_launcher_with_jobs` and memfsd with `start_memfsd`;
     - it gives `ctest edquot` a `.` connection minted with `Fs::account(NONE fields, file_bytes 4 MiB)` (`rt/src/fs.rs:410`);
     - the launcher's NONE account nests under it, so the write stops with EDQUOT at 4 MiB;
     - it checks the transcript against the host's (`posix_tests.py`'s mechanism).

## Acceptance (written first; each fails today)

Host, in `svc/tests/program_accounts.rs` (the engineer runs it once, targeted):
- `ten_thousand_accounts_open_under_an_unlimited_root`: under a NONE root, 10,000 `open`s all succeed. Today it is `Quota` at 256.
- `a_none_account_nests_under_a_tight_parent_and_the_parent_binds`: a NONE child of a 4-connection parent takes its 4th connection, and the
  5th is `Quota`. Today the child is `Invalid`.
- `a_finite_child_above_its_parent_is_invalid`: unchanged behaviour, kept as a regression test.
- `stream_bytes_are_a_64_bit_count`: under a root with `stream_bytes = 6 << 30`, `charge_stream` of `5 << 30` succeeds, and another
  `1 << 30` succeeds exactly to the limit; one byte more is `Quota`. `NONE.stream_bytes == u64::MAX`. Today the field is `u32`, so the test
  does not compile.
- `a_chain_of_accounts_costs_its_root_held_bytes`: under a root with `held_bytes = 8192`, accounts opened side by side under the root (no
  nesting, so the depth bound does not interfere) are refused at exactly `8192 / ACCOUNT_BYTES` (128 with 64-byte records). Today they go
  on to 255.
- `accounts_nest_sixteen_deep_and_no_deeper`: a chain under the root reaches depth 16 (15 `open`s), and the 16th `open` is `Quota` and
  changes nothing (usage, `count()`). Today it goes on to 255.
- `the_charge_walk_visits_only_limiting_ancestors` (step counter): `Accounts` gains `pub fn steps(&self) -> u64`, a count of accounts
  visited by every chain or subtree walk, always compiled (one add a visit). A `charge_inflight` on an account at depth 16 whose 14
  ancestors below the root are all NONE visits 2 accounts; with all 15 finite, 16. Today both visit 16 and, with no depth bound, a
  10,000-deep chain visits 10,000.
- `a_none_account_counts_only_its_own_usage`: a NONE child of a 4-connection parent, with a NONE grandchild holding 2 connections: the
  parent's usage is 2, the child's 0, and `close` of the child is `Invalid` until the grandchild is gone.
- `count_is_kept_not_counted`: `count()` after 10,000 opens and 5,000 closes is 5,001, with `steps()` unchanged by the calls to
  `count()`.
- `reap_walks_only_the_full_accounts_subtree` (`svc/tests/conns.rs`, step counter): a 4-connection account at its limit with 4
  connections, beside 10 and then 10,000 connections of other accounts: `keys_within(top)` returns its 4 keys, and `steps()` grows by
  the same amount at both sizes. Today `reap_closed` visits every connection.
- `child_links_survive_any_close_order`: open 50 children under one parent, close them in a random order (seeded), and after each close
  `subtree(parent)` yields exactly the living ones; the reference is a plain list.

Host, in `svc/tests/model.rs`:
- Extend the random walk with a fake `Room` that refuses at random.
- The reference is a plain list model with no shared code.
- Assert that a refused admission changes nothing (usage, accounts, connections) and is `NoMemory`.
- Mutation check by hand: make one admission skip `room` and see the test fail.

Host, `shell-core`: `program_limits(None, None) == Limits::NONE` for `busybox`, `ls` and `lua` alike, and quota-derived with a quota. Today
`busybox` has 64 connections.

QEMU suite (server behaviour over the real runtime):
- **`memfsd_takes_more_than_200_connections_from_one_client`**: a NONE account opens 1000 connections, and all are served. Today `QUOTA` at
  200.
- **`a_server_out_of_memory_refuses_and_lives`**:
  - Start memfsd in a job whose page limit is its baseline (read after start) plus 128 pages.
  - Client A, in a NONE account, opens connections and then accounts side by side (each op 8 on a connection of its root account, so
    the depth bound of step 2a is never reached) until a reply is `NO_MEMORY`. Assert `NO_MEMORY`, not
    `QUOTA`.
  - Client B then opens and reads `/bin/hello`, which shows memfsd alive.
  - After A closes everything, `job_settled` brings memfsd's job's pages back to the baseline.
  - Today A meets `QUOTA` at 200 connections and 256 accounts.
  - Mutation check by hand: `room` always says yes, so memfsd aborts and the test fails on client B.
- **`ctest_hits_edquot_at_its_accounts_file_bytes`** (step 6).
- **`devd_queues_random_reads_past_the_backend_and_skips_the_gone`**: 200 connections to `devd`'s `urandom` each send a 64-byte read
  before any answer is read, so 72 wait in the queue; 20 of the waiting ones close before their turn. The 180 live reads are all answered
  with 64 bytes, and once the queue is empty `devd`'s root usage (held bytes) is back to what it was before. Today the 129th connection is
  `QUOTA` (the 128-connection pool) and reads past the backend's depth are `IO_ERROR`.
- **`launcher_program_accounts_nest_under_the_account_they_were_made_from`**: its T297 half becomes "a forwarded connection in a
  16-connection account starts the program, and the program's 17th connection is `QUOTA`".
- **`memfsd_quotas_and_connection_limit`**: its 200-connection half becomes "an explicit 50-connection account binds at 50".

## Tests and docs to update in the same PR

- The tests above.
- `INVARIANTS.md`: add the row **SV1**:

  > A server keeps for a client only what it charged to the client's account chain as held bytes (held replies, request-id outcomes,
  > sub-account records, names, views, queued reads), and admits such state only when its heap can grow: otherwise `NO_MEMORY`, never an
  > abort; an account limit of `u32::MAX` is none of its own and a finite one never exceeds its parent's; an account chain is at
  > most 16 deep, the root being 1 (OD414).

  Its tests are the host and QEMU ones above.
- `REQUEST-IDS.md`: unchanged. `MAX_IDS` stays: it is the protocols' window, and its entries are already charged.
- `docs/reference/TEST-TOOLS.md`: the new `svc` cases and the new suite tests, if the file lists them.
- `SYSCALLS.md`: nothing (no syscall changes).
- The T128 (8) note this epic's planning added stays true; check it.

## Kept, with reasons

- **`svc::ids::MAX_IDS` 16** (`svc/src/ids.rs:16`) and **`cookies.rs:19`**: the request-id window of the protocols (REQUEST-IDS.md "The
  bound"), a wire contract that clients rely on.
- **`consoled`'s `OUT_CAP` 16 KiB, `DELIVER_CAP` 4 KiB and `SCROLL_CAP` 8 KiB** (`consoled.rs:37-50`): the buffers of a stream bridge with
  drop-oldest output (R-SPEC 2), the analogue of Linux's tty buffers. They do not limit what a program may do.

## Review and gates

**Fable**, in its own PR, with fresh context, against R-SPEC 3, OD409 and OD414, and against INVARIANTS H5, J7 and SV1. Accounts are the
confinement of hostile clients. No kernel code, so no lock census. About 1000 to 1300 lines (the depth, the limiting-ancestor walk, the
child links and the connection index add about 300 with their tests).

For the reviewer, one point to check in step 3: `Room`'s probe is `bytes + ADMISSION_SLACK` (about 66 KiB), a medium-class allocation in
`heapcore`, while `CONN_BYTES` and `ACCOUNT_BYTES` are small-class allocations, so a probe that succeeds does not by itself prove the small
class can take a new span. The ticket's "the heap keeps one freed run" describes the allocator before `heapcore`. Check that the probe's
success implies the admitted records' allocation succeeds (for instance because a medium span and a small span come from the same mapped
chunks), or that the engineer made the probe allocate in the class the records use as well.
