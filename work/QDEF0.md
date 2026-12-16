---
id: QDEF0
kind: slice
title: "The quota-defaults epic (umbrella): no job limits of their own for programs, sessions and services; server accounts, pools and tables without counts"
area: session
horizon: long
complexity: M
change_risk: M
epic: quota-defaults
blocked_by: [LLIM1]
refs: [OD406, OD409, OD414, OD247, OD118, OD84, OD191, OD197, OD92, R-SPEC, S4-SPEC, SD-SPEC, SCHED-SMP-SPEC, USER-VIEW-SPEC, T328]
---

**Purpose.** The owner's limits policy (OD406): limits are memory quotas, not counts, and a job's default is no limit of its own. This
epic's decisions are OD409.

The userspace defaults were set when programs were test binaries. All of these go:
- the launcher's 128 threads, 136 MiB, 256 objects, 1024 regions and 192 KiB of IPC a program;
- the session's 32 processes, 4000 objects and 1.5 MiB of IPC;
- the `apps` job's 16 processes and 160 MiB;
- the root services' 8 processes and 64 MiB;
- R-SPEC's 16 connections, 64 KiB and 16 requests an account;
- every service's connection pool (200 for memfsd);
- 256 accounts, 256 registry names of 64 bytes, 256 `/proc` entries, 64 `/etc/mounts` entries of 32 bytes;
- `memd`'s 64 scopes, 64 marks, 256 pagers, 8 clients and 4 pagers a scope;
- a spawn chain four deep with 32 live descendants;
- 16 handles in the foreground set;
- 16 stages and 64 words in a compat-shell line;
- 4096 characters in an `ish` line and 255 in a `consoled` canonical line.

**What remains:**
- the priority policy (SCHED-SMP-SPEC 4.9);
- creation prohibitions (`abi::deny`);
- the request-id window (`svc::ids::MAX_IDS`, a protocol contract);
- a profile's quota, which now bounds the session's `apps` job (pages, kernel bytes, IPC bytes, processes) and what each program may make a
  file server hold;
- per-client accounting in every server, as held bytes;
- a server that cannot grow refuses with `NO_MEMORY` and keeps running.

A session with no profile quota is unbounded. This is Linux's default for a user (owner, 2026-12-15), and `memd` refuses commits and never
kills a job its manifest did not mark (OD252, MD1 unchanged).

**Order of the epics (the lead's ruling, 2026-12-15).** This epic starts after `kernel-limits`' KLIM9 (the MACHINE topic and the JOB topic's
limit in force, which `/proc/meminfo` and `free` read) and `libc-limits`' LLIM1 (the `rt` heap's 128 MiB ceiling
goes). QDEF2 and QDEF3 need nothing from the kernel. QDEF2 is blocked by QDEF1 only for `profile::program_account`. The order is linear.

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | QDEF1 | Job limits: the launcher, the session, `apps` from the profile quota, the root services, the spawn chain's depth and live count, `memfsd`'s pool, `/proc/meminfo` from the limit in force (memfs's own limits: IOL7); the shell's spawn broker on one long-lived port with keyed tables | 800-1000 | default | KLIM9, LLIM1 |
| 2 | QDEF2 | Accounts: "none of its own" in every field, held bytes for every record a server keeps for a client, fallible admission (`svc::Room`), every service pool, one program account rule from the profile; accounts at most 16 deep (OD414) with a walk of limiting ancestors only, reaping by account | 1000-1300 | **Fable** (own PR) | QDEF1 |
| 3 | QDEF3 | Tables and shell lines: registry names (255 bytes, charged), `procd`, `/etc/mounts`, `memd` scopes and pagers, the foreground set; `shell-core`'s stages and words, `ish`'s line, `consoled`'s canonical line; every table indexed (registry pages and listeners, `/proc` pages and loadavg, `memd` maps and kept figures) | 900-1100 | default | QDEF2 |

Why the chain is linear:
- QDEF2 uses `profile::program_account` from QDEF1.
- QDEF3 uses QDEF2's `Room` and held-bytes charge.
- QDEF1 reads KLIM9's figures.

QDEF2 keeps its own PR because accounts are the confinement of hostile clients (R-SPEC 3, finding D11). QDEF1 and QDEF3 are default-reviewed
and may share a PR if the manager prefers, after QDEF2 merges.

No child changes kernel code, so no lock census applies. Each PR says so.

## How each is checked

The engineer runs each host acceptance test once, targeted. The feature gate only builds (OD405); host tests and the QEMU checks run at the
epic gate.

| Item | Host | Suite or shell test | QEMU only |
|---|---|---|---|
| QDEF1 | `profile` (allowance, quota without defaults, `apps_limits`, `program_account`, names), `proto::launch`, `shell-core` chains (step counts) | `a_launched_program_inherits_its_parents_limits`, `a_launched_program_may_not_make_a_job`, `a_fork_bomb_stops_at_the_allowance` reworked | s4e: an eight-deep spawn chain, 100 live descendants do not slow the shell, `meminfo`/`free` from the limit in force; uv5: `hog`, `bomb`, `ipchog` in `alice`'s quota session |
| QDEF2 | `svc` accounts (no count, nesting, depth 16, chain bytes, limiting-ancestor walk and reap by account in step counts, `Room` against a reference), `shell-core::program_limits` | `memfsd_takes_more_than_200_connections_from_one_client`, `a_server_out_of_memory_refuses_and_lives`, `ctest_hits_edquot_at_its_accounts_file_bytes`, `devd_queues_random_reads_past_the_backend_and_skips_the_gone` | none |
| QDEF3 | `svc` directory (page and listener step counts), `proto::memd` book, `proto::procfs` pages, `mounts`, `proto::console`, `shell-core` parser, `ish` line editor, `console` editor | `procd_lists_more_than_256_programs`, `a_foreground_set_larger_than_one_message_is_ended_by_ctrl_c`, `memd_connection_classes_are_enforced` extended | s4e: a 20-stage pipeline ended by Ctrl-C, a 1000-byte line typed to `cat` |

New shell steps stay under a few seconds each (the s4e budget, `TESTING.md` "Budgets").

## Done

The epic is done when:
- every child is merged with its review;
- the epic gate (smoke, one, two and four harts) is green on the pull request into `main`.

The closing commit, which goes into the epic before that pull request is opened, does all of this:
- runs `work.py done` for QDEF1, QDEF2, QDEF3 and this item;
- closes T328, which this epic covers fully:
  `scripts/work.py done T328 "default job limits removed under the limits policy (OD406, OD409): programs, sessions and services have none of their own; a profile quota bounds a session (QDEF1)" <PR>`;
- checks that the T136, T128, T131 and T15 notes this epic's planning added still say what was built.
