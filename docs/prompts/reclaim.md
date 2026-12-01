# The reclaim epic: an addendum for its manager and engineers

Read this **in addition to** `docs/prompts/manager.md` or `docs/prompts/engineer.md`, after them. It applies to the reclaim epic
(`epic/reclaim`, umbrella `work/RCL0.md`, and `epic/swap` if the manager splits it there) and to nothing else. Everything in
`CLAUDE.md`, `docs/reference/TESTING.md` and those prompts stands.

## Before anything starts

The owner decided (2026-12-01) that swap is in scope and optional. `Q-RCL` holds the remaining design choices; T319 drafts the
amendment from its answers and the owner approves it before it is written. The epic branch is cut from `main` after the posix-memory
epic has merged (T321 reads T317's dirty state) and T319's amendment is on `main`.

## The rule: follow Windows NT where the design is silent (OD209)

| Question | NT | Here |
|---|---|---|
| The commit limit | RAM plus the page files | RAM less the reserve, plus attached swap slots (the owner, 2026-12-01) |
| Clean file pages | The standby list, outside the commit | Q-RCL Q1: charged at supply, dropped under pressure (standby accounting later) |
| Choosing victims | Working-set aging by the Accessed bit | T321: A cleared with OD233's downgrade batch; Svade refault sets it |
| Writing anonymous pages | The modified page writer through the storage stack | T324 through `swapd` (user mode) |
| A page that cannot be read back | An in-page error to the process | A PAGER exception (KERNEL-V1-SPEC 4.4's shape) |
| Low memory | Memory resource notifications; no killer | T320's object; `memd` ends only marked jobs |
| The write path's own memory | Non-paged pool, locked drivers | NONPAGED jobs (`swapd`, `blkd`, `devmgr`), the class-N reserve (OD223), pins |

## Rules this epic must keep

- **A page lives in exactly one place**: a frame, a swap slot, or in transit (pinned). A frame is freed only after the slot's write is
  acknowledged and every translation of it was shot down (TLB2).
- **Nothing waits holding a lock** (PG1): a read-back parks as a pager wait does.
- **A swapped page's location is in the VMO's page index**, never in a page-table entry: a page goes out only after its mappings are
  removed. `PageTableFormat::is_valid` stays the one rule for entries.
- **No page of a NONPAGED job, a LARGE VMO or a pinned frame is chosen.**
- **With no swap area, nothing changes**: the same commit limit, no `swapd`, no new boot.

## What QEMU can and cannot show

QEMU shows the device I/O and the refaults. It does not show a stale translation (it drops them at every `satp` write) or a lost
store in a race: the host models (mutation-checked) and shuttle tests are the oracles, with the Fable reviews.

## Coordination points

- **Checkpoint smokes** after T321 and after each PR of T324 (`gh workflow run ci.yml --ref epic/reclaim`).
- **The split** after T322 (RCL0): the manager retags T323 to T325 `epic: swap` in the reclaim epic's closing commit and says so.
- **Counts:** aging adds faults; re-record `bench/counts.tsv` from CI's numbers where they move and say by how much.

## Spec problems found while building

Stop that part, write a `kind: decision` item, finish what it does not block, and report it. Never edit `docs/specs/`.
