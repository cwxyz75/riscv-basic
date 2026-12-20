---
id: STR5
kind: slice
title: "Kernel: the writer pays. A pager page charge moves to the job that dirtied it, in one ledger step that never double-counts, and back to the server when the page is clean"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: streams
blocked_by: [STR4]
refs: [STR0, STR4, OD192, OD394, OD313, INVARIANTS, SYSCALLS]
---

## Today

- `supply_page` charges the VMO's job one page (`aspace.rs:6328`). Every credit path assumes that job: `credit_tracked` :1393, `release_last` :8132,
  `free_committed` :3205, `stash_dying`/`drain_dying` :8243-8349, `step_take_credit`/`credit_step` :9937, :10052, `range_end` :10134.
- `Jobs::charge` and `credit` (`kcore/src/job.rs:2517`, `:2686`) climb the ancestors with no lock and stock 64 pages a hart. `charge(to)` then
  `credit(from)` would count shared ancestors and the machine's commit twice for a moment, and give a false QUOTA near a limit.
- A slot has only bits 52 to 61 free, too few for a job. `charged_pages` (:9456), which the frame audit reads, sums over VMOs and survives a move between jobs.

## The change

1. **`Jobs::transfer(from, to, pages) -> Result<(), JobError>`.** Charge `to` and its ancestors up to, not including, the lowest common ancestor;
   then credit `from`'s side the same way. The common ancestors and the commit counter are not touched. The job tree is at most 16 deep, so
   finding the common ancestor is bounded. It uses the harts' stocks as `charge` does. A refusal undoes what it charged.
2. **The payer.** Each `Leaf` gains `payer: Option<FBox<[u32; 64]>>`, made at the leaf's first dirty page and charged to that writer as kernel
   bytes; the array records who paid, and goes, with its charge, when its last nonzero entry does. It is prepared **before** the section that dirties the page. Entry 0 means the VMO's job. Each nonzero run of entries holds one use of the job, counted per leaf and job.
3. **Dirty.** When a page goes dirty by a job other than the VMO's, in the same section: `transfer(payer(page), writer, 1)` for a resident page (its payer is the VMO's job, or an earlier writer whose page the server could not take back), or
   `charge(writer, 1)` for a page growth made. The first dirtier pays; a later writer pays nothing. Pass the acting job down `write_step` and
   `pager_page`: `vmo_write` has it, a fault has `AddressSpace::meter` (:12014).
4. **Clean.** `pager_writeback_done` moves each cleaned page back with `transfer(payer, vmo job, n)`, in runs per payer, at most 64 pages a family section with the lock let go between (`writeback_done` does its whole range in one hold today). **If the server's job has no
   room, the page stays with its payer**, stays clean, and is counted in a second result, `unpaid`. The server then drops those pages
   (`vmo_decommit`), which credits the payer. No limit is exceeded and nothing waits.
5. **Every credit path above** credits `payer(page)`, grouped per leaf, in the slices it already uses. Write one helper, `credit_pages(leaf, mask)`, and route them all through it.
6. INVARIANTS COW2 and OD192's "a page never changes payer" get the exception: a pager VMO's page, and only by the two steps above. `NO_PROCESSES`
   no longer promises that a job's usage is gone (`abi/src/lib.rs:1070`): say that dirty file pages may outlive its processes.

## Acceptance

- **Host:** `kcore/tests/ledger_model.rs` gains `transfer` (random trees, limits at every level: never a refusal that a charge with the old one
  already credited would not give); `ledger_concurrency.rs` runs it under loom and shuttle, with the `charge`+`credit` version as the negative control.
- **Host:** `pager_vmo.rs`: random dirtying by three jobs, writebacks, cuts, decommits and destruction; each job's usage equals the model's after every step.
- **Suite:** `a_writer_pays_for_the_pages_it_dirties`, `a_second_writer_of_a_dirty_page_pays_nothing`,
  `a_clean_page_is_the_servers_again`, `a_server_at_its_limit_leaves_clean_pages_with_their_payer_and_drops_them`,
  `a_dead_writers_pages_are_credited_when_they_are_written_back`, `an_unpaid_page_dirtied_by_a_second_job_leaves_the_first`.
- The frame-ledger audit stays green in the suite. Census boot. **Fable review.**
