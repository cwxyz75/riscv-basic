# The code-creation policy: known limits (T384, 2026-12-20)

A record, not a spec. It lists what the policy of KERNEL-V1-SPEC's amendments of 2026-12-17 (third) and 2026-12-19 (T384) does not
stop, why each gap exists, and what closing it would cost. The owner accepted these limits on 2026-12-20. The policy has no users
yet (no program sets `deny::MAKE_EXEC`), so none of these is reachable by shipped code.

**The policy's purpose.** Memory a job under the bit can write is not memory it can run, unless the bytes came from a handle with
EXECUTE it was given. T384 enforces it with a per-VMO "written" mark, a sticky "has an executable view" bit on the ancestors of an
executably mapped VMO, and constant-time counts of the VMO's writable and executable mappings.

## L1. A far ancestor of a long PRIVATE chain is not marked (F-B)

- **What.** Marking a VMO's ancestors `exec_view` (and checking them for a written mark at an X map) walks up the chain at most
  `mapwalk::WALK_BUDGET` = 128 links. In a chain deeper than 128, the ancestors beyond the 128th never get the bit.
- **What it allows.** A policed job writes (`vmo_write`, or a W mapping) into a far ancestor, and the bytes show through an executable
  mapping of a distant descendant. The job runs bytes it wrote. It gains no right it was not given: the deny rule is weaker than the
  amendment says, for this shape only.
- **Which shapes.** All of these are needed: a chain over 128 links deep (the job has to build it), a W+X handle it can use, and an
  executable mapping that predates the policy bit. Under the policy, an X map of a chain deeper than the bound is refused outright, so
  the gap is only for mappings made before the bit was set.
- **Why it stays.** The bound is the epic's rule: no unbounded walk on a per-call path (NR0's antipattern list). A higher fixed cap
  only moves the edge, and removing it brings back the unbounded walk. A job that holds X and W mappings from before the bit keeps
  them anyway: setting the bit on a running job revokes nothing (L3), so L1 adds little beyond L3 for such a job.
- **To close it.** Keep the "has an executable view" state per VMO in a form that does not need the walk (for example a count held at
  the chain's root, kept by the child-made and child-gone events), which changes where the chain's accounting lives. That is its own
  design item.

## L2. A snapshot of what an outside job wrote is refused to a policed job (F-A)

- **What.** A SNAPSHOT or PRIVATE child of a VMO that is marked written, or that has a writable mapping at that moment, is marked
  written, by whoever makes it, including a job outside the policy. A policed job is then refused X on it.
- **Direction.** This refuses more than strictly needed. Example: an outside JIT snapshots its code and hands the snapshot to a policed
  job, which cannot map it X. It never allows more than the policy intends.
- **Why it stays.** The exact fix is a one-time pass over every VMO with a writable region when the bit is set. That is a scan of a
  whole class of objects, which the epic's rules forbid.

## L3. Setting the bit revokes nothing that exists

A job that turns the policy on keeps the mappings it already has. A writable mapping older than the bit marks its VMO when it goes
(unmap, replace, seal, protect away from writable), so the mark catches up later, but a W mapping and an X mapping of one VMO that
both predate the bit stay usable. This is by design (monotonic opt-out, no revocation).

## L4. Races inside the policy checks

Two re-checks (a REPLACE and a protect to X over regions of more than one family) are made again in the section that changes the entry.
If a policed write races a protect to X, the region that lost stays as it was and the call still answers OK, because failing part-way
would leave stale writable page-table entries on the regions already changed. The outcome is safe. The two races have no
deterministic host test: they need a second hart between a check and an insert.

See `docs/reference/INVARIANTS.md` M2 and `docs/reference/SYSCALLS.md` (the `process_map` and `vmo_write` entries) for the rules as
built, and `docs/specs/KERNEL-V1-SPEC.md` for the amendments.
