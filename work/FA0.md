---
id: FA0
kind: slice
title: "The falloc epic (umbrella): every daemon refuses with NO_MEMORY and keeps running; only the falloc crate links alloc, and a dependency check keeps it so"
area: libc
horizon: long
complexity: H
change_risk: M
epic: falloc
blocked_by: []
refs: [T379, OD422, T177, KT9, D20, QDEF0, QDEF2, QDEF3, NLIM2, NLIM3, NLIM4, OD411, CONCURRENCY, NR0]
---

**Purpose.** T379: Rust's ordinary collections (`Vec::push`, `String`, `format!`, `Box::new`, `BTreeMap::insert`, `collect`) cannot
report a refused allocation. So a daemon aborts at exhaustion and loses its clients and its state; memfsd loses its files. The owner's
rule is that **a daemon refuses with NO_MEMORY and keeps running**. Review finds the infallible allocations one at a time but cannot
find the next one added, so the rule is enforced by structure, not by reading code.

**The owner's decisions (2026-12-17, OD422):**
- **Covered: every daemon.** That is init, sessiond, registryd, launcher, procd, memd, memfsd, fsd, volmgr, blkd, devmgr, devd, netd,
  netdrv, netsup, dhcpc, clockd, rngd, consoled and authd, plus every library they run on, **the network stack included**.
- **Not covered:** tools, tests and probes, ports, the shell (it may abort; there is no graceful recovery for an interactive session),
  and `httpd` (a demo).
- **Built on our own types, not a third-party crate.** `FMap`, `FSet`, `FBox` and `ChunkVec`, which we wrote for the kernel (T177,
  T271), move into a new crate `falloc`. `falloc` adds `FVec`, `FString` and `try_format!`. The third-party survey T379 asked for is
  dropped: we adopt nothing.
- **Enforced by what is in scope, not by clippy.**
  - **Only `falloc` declares `extern crate alloc`.** In a daemon or a daemon's library, `Vec` or `format!` is not banned but absent: a
    plain compile error.
  - A script reads the manifests and `Cargo.lock`, computes the daemons' dependency closure, and fails if any workspace crate in it
    links `alloc` or any third-party crate in it is not on a whitelist. It runs in the commit hook and the feature gate.
- **The daemons move to their own package, `daemons/`**, so that their closure is exact: Cargo resolves dependencies per package, and
  `init`'s tools pull in ish, BASIC, oslibc and http1.
- **Reserve up front wherever possible; an undo log only where a worst case cannot be bounded.** A refused allocation leaves state as
  it was.
- **Startup may abort.** Code that runs before a daemon has served anyone aborts on a refusal through one named helper (`or_abort`), so
  every such site can be found and reviewed. Restart and login paths are not startup: they fail the one restart or login and keep the
  daemon running.
- **scrypt is replaced by our own ROMix** in `auth`, over a buffer authd reserves at startup. The `scrypt` crate allocates about 16 MiB
  infallibly on every password check, whatever its features.
- **A "not yet covered" list** lets the check go in early. It shrinks with every ticket. The work runs as **two epics in sequence**
  (below), so the list goes to `main` with `falloc-core` (the owner allowed it) and is emptied by `falloc`.

## Rules for every ticket

- **No heap probes.** NLIM2-4 and D20 made paths "ask the heap first, then allocate infallibly" (`svc::Room`, `tree_ask`,
  `HeapRoom`). That is a race and a stand-in. Each ticket replaces the probes in its code with real `try_*` calls on `falloc` types,
  and deletes the probe once nothing uses it.
- **One fallible step per operation where possible.** Compute the operation's worst case from the request (a name ≤ 255 bytes, an
  attribute ≤ 4 KiB, a reply ≤ `MAX_MESSAGE`), reserve it all, then run steps that cannot fail. An undo log is for the cases the survey
  found unbounded (doofs's reap and `make_index`), and doofs's copy-on-write transaction already is one.
- **Release paths never allocate.** Close, unlink and free must not fail, so their room is kept reserved by the operation that made the
  thing being released (for example, memfs keeps `free`'s capacity at `nodes.len()`).
- **The CONCURRENCY rules apply:** a shortage now is a failure now; no wait for memory, no retry on a timer.
- **The antipattern rules apply** (NR0's list): no scan of a whole class of objects, no global atomic written per request, no work
  under a lock that grows with a caller-chosen size.
- **Tests.**
  - Each library operation gets a **fail-the-N-th-allocation sweep** in host tests: the operation answers NO_MEMORY, and its state
    equals the state before, compared against the library's reference model where one exists. This uses the harness FA1 extracts from
    `ksys/tests/allocfail.rs`, with its child-process mode, so an infallible allocation left behind shows up as an abort.
  - Each daemon ticket adds its daemon to the suite's out-of-memory tests: the daemon in a job capped near its baseline, filled until
    refused, still serving afterwards.
  - Write the acceptance test first and watch it fail. Run no smoke and no soak; CI runs the epic gate.
- **Review.** Default review for the mechanical conversions. Fable for FA1 (the crate and its API, which the kernel shares), FA7
  (doofs's transaction) and FA12 (netcore). One Opus re-review of each new rollback, as T379 asked.

## Tickets

| Ticket | What | Blocked by |
|---|---|---|
| FA1 | The `falloc` crate: `FMap`, `FSet`, `FBox` and `ChunkVec` moved from kcore (kcore re-exports them); only fallible calls exposed; `FMap` takes owned keys with borrowed lookups; `FVec`, `FString`, `try_format!`, one `NoMemory`, `or_abort`; the failing-allocator harness as a dev crate | — |
| FA2 | The `daemons/` package; the dependency check (script, whitelist, not-yet list) in the hook and the feature gate | FA1 |
| FA3 | kcore leaves the daemons' closure: the user-side modules (`usync`, `ring`, `elf`, `fdt`, `iommutree`) move to alloc-free crates | FA1 |
| FA4 | `svc` and `proto` (all but `proto::net`) on falloc; encoders write into reserved buffers; the probes go | FA1 |
| FA5 | `rt` on falloc; `rt::resolve` and `dns` move out of rt (client-only); `offload`'s `Arc` restructured; tools and libc follow rt's API | FA3, FA4 |
| FA6 | memfs and memfsd | FA5 |
| FA7 | doofs, fsfmt and fsd | FA6 |
| FA8 | The request-path daemons: consoled (with `proto::tty`), launcher, devmgr, authd (with auth's own ROMix), registryd, procd, memd, devd, clockd, rngd, blkd, and their small libraries | FA5 |
| FA9 | The supervisors: init, sessiond (with `session.rs` and `profile`), volmgr, and netsup's non-network parts; startup aborts, restart and login paths fail softly | FA5 |
| FA10 | The network's wire, ring and protocol layer: `proto::net` and `netledger` encoders and tables, `dhcp` on fixed arrays, `netring` without kcore | FA3, FA4 |
| FA11 | `nettcp` | FA10 |
| FA12 | `netcore`: every table on falloc with reserve-then-commit across its indexes, a frame slab, event sinks instead of returned `Vec`s | FA11 |
| FA13 | netd, netdrv, dhcpc and netsup's network parts; the not-yet list emptied; the D20 mutant made a repeatable negative control | FA12, FA8, FA9 |

**Two epics, run in sequence (2026-12-17, `docs/records/epic-sequence-2026-12-17.md`):**
- **`falloc-core`** holds FA1-FA5, the crate, the package, the check, and `svc`, `proto` and `rt`. It runs after `no-retry` and
  `dynlink-base`:
  - FA2 waits for DL2, so the `daemons/` package is made once, on the new toolchain;
  - FA4 and FA5 wait for no-retry's deletions (CALL4, NR9, NR12, NR13), so falloc never converts code that is about to go.
- **`falloc`** holds FA0 and FA6-FA13: the filesystems, the daemons, the supervisors and the network.

**Order inside them.**
- `falloc-core`: FA1 first; FA2, FA3 and FA4 then in parallel; FA5 last.
- `falloc`: the fs, daemon and supervisor tickets (FA6-FA9) in parallel with the network chain (FA10-FA12); FA13 closes it.

**2026-12-20 (OD433).** `falloc` now runs after `streams`, `descriptors`, `ipc-kernel` and `sockets`
(`docs/records/epic-sequence-2026-12-20.md`): they replace code in fsd, memfsd and `netd` that this epic would otherwise convert and throw away. New code there uses `falloc`'s types from the start, and a crate those epics add enters
the daemons' closure only if it links no `alloc`.

**Done when** the not-yet list is empty, the dependency check passes strictly in the feature gate, every daemon's out-of-memory suite
test passes, and the always-yes heap mutant shows every daemon refusing and surviving. FA1-FA5 close in `falloc-core`'s closing commit,
FA0 and FA6-FA13 and T379 in `falloc`'s.
