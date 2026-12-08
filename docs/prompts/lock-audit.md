# The OBJ0 program: an addendum for its managers and engineers

Read this **in addition to** `docs/prompts/manager.md` or `docs/prompts/engineer.md`, and `docs/prompts/sync-scale.md`, after them. It
applies to the `lock-audit` epic and its inventories (umbrella `work/LA0.md`), and to the epics that the fix plan writes from them
to remove `OBJ0` and every other lock with one instance from the hot paths. The decision is OD326.

## Why this program exists

`obj-split` was meant to delete the global object lock. It landed with `OBJ0` still taken once by about 79 of the 100 system
calls, by the rare ways of the trap paths, and inside `irq::without`, a helper whose name did not say it took the lock. Its
acceptance test checked only the calls it named, so it passed. Earlier epics with the same goal ended the same way: a report said
the lock was gone, and it was not.

OSP7 also added the `AIA` lock and took it on every device interrupt: the ticket said "move the routes out of `OBJ0`" and left
the design to the engineer, who locked the whole table. Other kernels read interrupt routes with no lock.

## The rules (the owner's lessons, 2026-12-07)

1. **Measure, then plan.** No ticket that moves state off `OBJ0` is written before the census (LA1, LA7) and the inventory of its
   area (LA3 to LA6) exist. The inventories list every **two-step pair**: state read in one hold and acted on in another, or two
   sections that rely on `OBJ0` being held across both. The global lock hid every one of them; moving state off it exposes them.
   Find them in the code before the gate finds them.
2. **Every lock-removal ticket carries its locking design** (OD326 (5)): the state moved; for each piece, the new lock (class,
   what an instance is, its place in the order) or the lock-free scheme (an epoch, an atomic, a per-hart table); which paths take
   it, in what mode, and how often; what readers do; each two-step pair it touches with the fix chosen; and the allow-list rows it
   removes. **The engineer builds that design and does not choose another.** If it does not fit the code, stop, write a
   `kind: decision` item with what you found, and ask. A lock the design does not name is not added.
3. **Check every new lock for where it is taken and how often**, before the ticket is accepted: grep its class and its uses. A lock
   with one instance on a per-call, per-event or per-fault path goes back, even when a spec exception ("a lock per hardware unit")
   seems to allow it.
4. **The census is the judge, not the report.** "The global lock is gone" means the allow-list's `OBJ0` rows are empty and the
   epic gate fails on any take. A ticket's acceptance names the allow-list rows it removes; the manager checks the list in the
   PR, and the epic gate's census, not the engineer's summary.
5. **Smaller epics.** Three or four tickets each. One smoke started by hand, after the riskiest slice (the umbrella names it); no
   other.
6. **Every lock-path change gets a review, however small it looks.** A change to what a path locks, the order, a lock's instances,
   or the trap, switch or wake paths: Fable for the first review. Re-reviews as `docs/prompts/manager.md` says.

## The tools

- **The census** (LA1): boots with `census=on` on the kernel line count every lock take by class and path, and print the table
  (`LOCKCENSUS` lines) on the way to the exit device. `debug_stat` 351 to 353 read single cells for tests. Every smoke boot that
  runs user code has it on; CI keeps the lines as artifacts.
- **The allow-list** (LA2): `docs/reference/LOCK-ALLOW` (Markdown), checked by `scripts/lock_census.py check` on every smoke boot and by
  `scripts/lock_census.py sites` in `make docs-check`. A row leaves the list in the PR whose change removes the take; the Sites
  column goes down with it.
- **`bkl::section`** (LA1): the only way to run a closure under `OBJ0` with the outermost commit. `irq::off` takes no lock.
