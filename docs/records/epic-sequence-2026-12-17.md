# The order of the epics, 2026-12-17

The owner asked (2026-12-17) for the epics planned that day to run **in sequence**, not in parallel. The plans were re-cut so that each
epic waits only on epics before it: no `blocked_by` points at a later epic. This was checked with a script over `work/` on the day.

| # | Epic | Items | Waits on | Why here |
|---|---|---|---|---|
| 1 | `vmo-ids` | VID0-VID6 | — | in flight; NR2-NR4 and the AVR items need VID0 |
| 2 | `async-vmo` | AVR0-AVR6 | `vmo-ids` | in flight; NR1 needs AVR1 |
| 3 | `no-retry` | NR0-NR13, CALL1-CALL4 | `vmo-ids`, `async-vmo` | deletes the RETRY loops, client resends, request-id tables and `proto::retry` before anything converts them |
| 4 | `dynlink-base` | DL2, DL3 | `no-retry` (DL3 needs NR7) | the toolchain before falloc makes its packages; the code-creation policy and the child-EXECUTE security fix early |
| 5 | `falloc-core` | FA1-FA5 | `no-retry` (CALL4, NR9, NR12, NR13), `dynlink-base` (DL2) | the falloc crate, the `daemons/` package and check, and `svc`, `proto` and `rt` converted; the not-yet list goes to `main` here |
| 6 | `falloc` | FA0, FA6-FA13 | `falloc-core` | the filesystems, daemons, supervisors and network stack; empties the not-yet list |
| 7 | `dynlink` | DL0, DL1, DL4-DL9 | `dynlink-base`, `falloc-core` (DL6 needs FA5, DL8 needs FA2), `falloc` | `libos.so` is built on the converted `rt`; every program goes dynamic |

FZ1 (the freeze) comes after all of them: it waits on CALL1 and DL0, plus T360, T361 and T364.

**The rules behind the order:**
- **Delete before converting.** no-retry removes code (client resends, `proto::retry`, the `svc` id tables, RETRY loops in `rt`) that falloc would otherwise convert to fallible types and then throw away.
- **`rt`'s API settles in three steps**, each on the last one's result: no-retry removes from it, falloc reshapes it, and dynlink wraps it in `libos.so`.
- **One build restructuring at a time.** DL2 (our own target on a pinned nightly) comes before FA2 (the `daemons/` package), not alongside it.
- **The security fix does not wait.** DL3 closes the child-EXECUTE gap right after `no-retry`.

Other open epics on the day (`io-limits`, `kernel-limits`, `stability`) are not part of this sequence and are planned on their own.
