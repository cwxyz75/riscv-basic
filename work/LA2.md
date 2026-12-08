---
id: LA2
kind: slice
title: "lock-audit 2: the allow-list of (class, path) pairs, checked against every smoke boot's census; the feature gate's ratchet on take sites"
area: testing
horizon: long
complexity: M
change_risk: L
epic: lock-audit
blocked_by: [LA1]
refs: [LA0, LA1, OD326, OD312, SCHED-SMP-SPEC, docs/prompts/lock-audit.md]
---

**What.** OD326 (3); SCHED-SMP-SPEC amendment of 2026-12-07 (g). The allow-list and the two checks that enforce it. No kernel change.
**Locking design:** none (scripts, CI and a reference file).

### The classes it covers

`OBJ0` and every class with one instance or a fixed handful: `COLLECTOR`, `AIA`, `VMOSTORE`, `JOBS`, `PI`, `TT` (instances 0 and
1), `KSTACK`, `IOMMU`, `SLOTGROW`, `FRAME`, `HEAP`, `PALLOC`, `ENTROPY`, `UART`, `SLOTLIST`. The per-instance classes (`HT`, `OBJ`,
`PORTQ`, `TIMERQ`, `AS`, `FUTEX`, `VMO`, `RQ`) are in the census but not in the list. Takes in the refill column (exception 1) are
not checked by the list.

### The list: `docs/reference/LOCK-ALLOW` (Markdown)

A reference document (changed in place with the code). Two tables the script parses, and prose saying what they are:
- **Allowed takes.** `| Class | Path | Allowed by |`, one row per (class, path) pair a boot may take outside a refill. `Allowed by` is
  one of: `exception 2` (a background thread's own state), `exception 3` (a lock per hardware unit), `exception 4` (an admin call),
  an OD number, or `to go: <item>` for a take that a planned ticket removes (`to go: LGS3` for a `JOBS` take; `to go: OD326` for
  every `OBJ0` row until the fix plan names its ticket). Every row has one; an empty cell fails the check.
- **Take sites.** `| Class | Entry points | Sites |`: for each covered class, the functions and expressions that take it, and how many
  call sites they have in `kernel/`, `ksys/`, `klock/` and `kcore/` (tests included). For `OBJ0`: `bkl::lock`, `bkl::try_lock`,
  `bkl::ensure`, `bkl::in_trap`, `bkl::in_trap_uncharged`, `bkl::reacquire`, `bkl::section`, `with_state`, `any_state`,
  `locked_state`, `with_caller`, `with_caller_opt`. For the others: the lock static's `.lock(` and `.try_lock(` (`JOBS`, `FRAMES`,
  `PALLOC`, `STORE`, `PI`, `KERNEL`, `HEAPS`, ...) and every function that returns its guard or runs a closure under it (`kmem::jobs`,
  `jobs_lock`, `frames`, `FrameHeld::take_counted`, `with_leaf`, `thread::kernel`, the run queues' `table`, ...). Find them from the
  statics' definitions; LA1's census names the classes that are taken.

### The script: `scripts/lock_census.py`

- `check LOG...`: reads the `LOCKCENSUS` lines of each boot log; every (class, path) pair with `takes > 0` whose class is covered
  must be in the Allowed table; prints every pair that is not, with its takes and the path's entries, and exits 1. A log with census
  lines but no `LOCKCENSUS end` fails too (a cut-off census is not a pass). A log with no census lines passes with a line saying
  so (boots without `census=on`).
- `sites`: counts each class's call sites of its entry points (a regular expression per entry point, comments excluded) and
  compares with the Sites column. **Equal passes; anything else fails**, with the counts: a higher count is a new take site, which
  is not allowed (OD326 (3)); a lower count passes only once the PR lowers the number in the table, so the record of progress moves
  with the code. `sites --list` prints every site as `file:function`, for LA7 and the fix tickets.
- `merge LOG...`: one table of every log's cells summed (takes, refill, entries), as TSV, for LA7.
- `--self-test`: fixtures of census lines and a small fake source tree; covers a listed pair, an unlisted one, a cut-off census,
  a site added and a site removed.
- `make docs-check` runs `sites` and `--self-test`. Each smoke job runs `check` on its boots' logs after the boots (in the make
  targets the smoke jobs call, so `make epic-bisect` gets it too).

### Making the first list

1. After LA1 merges, the manager starts the epic's one checkpoint smoke by hand (`gh workflow run ci.yml --ref epic/lock-audit`).
2. The engineer downloads its census artifacts, runs `merge`, and writes the Allowed table from every covered pair it shows,
   with `Allowed by` filled. They also run `sites --list` and fill the Sites table.
3. A pair that a later run takes and the list does not name is either a take the code already had (added with a row naming the
   run that found it and the site, as SCHED-SMP-SPEC (g) allows), or a new take, which goes back to the change that made it.

### Acceptance

- `--self-test` in the feature gate.
- **Negative controls** (once each, recorded in the PR, not committed):
  1. On a local branch, add one `bkl::section` around `event_signal`'s lookup: `make docs-check` fails on `sites`.
  2. Add a line `LOCKCENSUS path=event_signal class=Obj0 takes=1 refill=0` to a copy of a checkpoint log: `check` fails on it.
- The epic gate is green with the list enforced.

**Review.** Default. **PR.** One PR into `epic/lock-audit`, after the checkpoint smoke.
