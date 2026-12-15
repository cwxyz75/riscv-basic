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
refs: [QDEF0, OD406, OD409, OD84, OD191, OD197, OD186, R-SPEC, S4-SPEC, INVARIANTS-H5, INVARIANTS-J7, T297]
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
   - Delete `MAX_ACCOUNTS` and the count check. Keep `count()` for the tests.
   - A chain of accounts with no connections then costs its root 64 bytes an account, so it is bounded wherever any account above has a
     held-bytes limit. With none anywhere, the server's memory bounds it (step 3).
   - The charge walk is O(depth) in a userspace server. That is user work, not KW1's kernel bound, and R-SPEC's amendment states it.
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
   - **`devd`'s random reads.** `RANDOM_DEPTH` (`devd.rs:35`) stops being `POOL.conns`. The queue of pending random reads becomes a
     `VecDeque` with no cap. Each entry is admitted through `room` and charged to the reader's account as held bytes: 16 bytes, plus the
     reply when it is held.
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
- `a_chain_of_accounts_costs_its_root_held_bytes`: under a root with `held_bytes = 8192`, a chain of accounts, each made under the previous
  one with the previous connection released, is refused at exactly `8192 / ACCOUNT_BYTES` (128 with 64-byte records). Today it goes on to
  255.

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
  - Client A, in a NONE account, opens connections and then builds an account chain until a reply is `NO_MEMORY`. Assert `NO_MEMORY`, not
    `QUOTA`.
  - Client B then opens and reads `/bin/hello`, which shows memfsd alive.
  - After A closes everything, `job_settled` brings memfsd's job's pages back to the baseline.
  - Today A meets `QUOTA` at 200 connections and 256 accounts.
  - Mutation check by hand: `room` always says yes, so memfsd aborts and the test fails on client B.
- **`ctest_hits_edquot_at_its_accounts_file_bytes`** (step 6).
- **`launcher_program_accounts_nest_under_the_account_they_were_made_from`**: its T297 half becomes "a forwarded connection in a
  16-connection account starts the program, and the program's 17th connection is `QUOTA`".
- **`memfsd_quotas_and_connection_limit`**: its 200-connection half becomes "an explicit 50-connection account binds at 50".

## Tests and docs to update in the same PR

- The tests above.
- `INVARIANTS.md`: add the row **SV1**:

  > A server keeps for a client only what it charged to the client's account chain as held bytes (held replies, request-id outcomes,
  > sub-account records, names, views, queued reads), and admits such state only when its heap can grow: otherwise `NO_MEMORY`, never an
  > abort; an account limit of `u32::MAX` is none of its own and a finite one never exceeds its parent's.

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

**Fable**, in its own PR, with fresh context, against R-SPEC 3 and OD409, and against INVARIANTS H5, J7 and SV1. Accounts are the
confinement of hostile clients. No kernel code, so no lock census. About 700 to 1000 lines.
