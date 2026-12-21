---
id: STR16
kind: slice
title: "Kernel: the pages of a file's gap are the kernel's zeros. A watermark per file says what the pager holds; an absent page above it is zero-filled with no request, and a supply there is not taken, so a cut and a regrowth can never show old bytes"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: streams
blocked_by: [STR6]
refs: [STR0, STR3, STR4, STR5, STR6, STR10, OD394, OD437, CONCURRENCY, INVARIANTS, SYSCALLS, KERNEL-V1-SPEC]
---

**The owner's ruling** (2026-12-21, on the open question from STR3, PR #1353, deviation 4): **gap pages get a watermark.** The kernel
keeps one number per file record: how far the pager is known to hold the file's real bytes. An absent page above it is zero-filled by the
kernel on demand and the pager is asked nothing for it; below it the pager is asked, as today.

**The spec already asks for this; no amendment is needed.** KERNEL-V1-SPEC, amendment of 2026-12-20 (OD437), item 1: "Bytes between the old
end and the new are zeros, in the last page too, whatever a mapping stored there." Item 4: "Pages a write adds past the end are the kernel's
zeros. The pager is not asked for them." STR3 built the opposite for the pages of a gap (SYSCALLS.md `FILE`: "are the pager's to supply, as
zeros"). This ticket brings the code in line with the amendment, and changes `SYSCALLS.md` and `INVARIANTS.md` in the same PR. Nothing
under `docs/specs/` changes.

File and line references are to commit 7eb22c7d on `epic/streams`. If a line has moved, find the named function.

## Today

A file VMO a pager made (`pager_create_vmo` with `FILE`) has a content size `content` and an end `last = page_round_up(content)`
(`Vmo::file_end`, `kcore/src/aspace.rs:1417`). A write at an offset past the end, or a growth by `vmo_set_content_size`, leaves whole
**gap pages** between the old end and the new that nobody holds. Every absent page below `last` is the pager's:

- `need_of` (`aspace.rs:5547`) asks the pager for any absent page below `last`. Its callers include the fault (`page_decide`, :11007), a
  write's plan (`plan_hit`, :9331), a read (`read_page`, :9599, which also serves `stream_readv` and `vmo_read_async` through
  `ksys/src/aread.rs:374`), and a read-only child (`read_only_answer`).
- `supply_page` (`aspace.rs:6682`) takes any page below `last`.
- `tail_ready` and `tail_absent` (`kcore/src/aspace/file.rs:767`, :805): a write past the end asks the pager for an absent old tail page,
  however that page came to be absent.
- `cut_begin` (`file.rs:369`) zeroes the bytes after the new end only when that page is resident. `gap_cleared` and `zero_bytes`
  (:439, :482) zero only the entries the VMO holds. An absent tail is left to the pager. SYSCALLS.md says the same: "a page the pager
  supplies again after a reclaim is the pager's to clean".

**The failing cases:**

1. **Stale bytes after a cut.** A file of 3 pages is supplied with 0x77. The server cuts it to 0 (all pages dropped), then grows it to 3
   pages again. A read of page 2 sends a READ request. A pager whose store still holds the old bytes supplies 0x77 where the amendment says
   zeros. Only the servers' habit of truncating their stores prevents this. The same happens to the bytes after the new end of a cut
   inside a page, when that page is absent at the regrowth.
2. **A request per hole page.** After a growth to 1 GiB, a read of the whole file sends 262,144 READ requests for zeros.
3. **The server waits for itself.** A `vmo_write` or stream write through the server's own object into an absent gap page reaches
   `plan_hit`'s `None` arm (:9363). It posts a READ request to its own pager and waits for its own supply. A single-threaded server never
   answers.
4. **The model cannot see any of this.** `kcore/tests/pager_file_model.rs` has a pager that truncates its disk at every cut
   (`disk.retain`, :144) and answers zeros for any page it never wrote (:69). The suite test `cut_then_grow_reads_zeros`
   (`init/src/stream_tests.rs:2079`) passes only because the pages are resident when it reads them.

## The change

### 1. The state

- **`FileRec::held: u64`, in bytes** (`file.rs:16`). The pager holds the file's real bytes below it. It is set and read only for a file
  VMO a pager made (`is_file_pager`), and is ignored for an ordinary file VMO. It is set to `content` at `create_pager_file_in`, because the
  pager holds the file it describes. **Invariant:** `held <= last * PAGE` after every section. It is bytes, not pages, so the page that
  holds it can be part the pager's and part kernel zeros. That is what closes the tail cases.
- **A page the pager holds above `held`: an "island".** This is where one number alone is not enough. A client writes a page above a hole
  (a pwrite past the end). The server writes it back, and the kernel then reclaims it. The pager now holds that page but not the hole
  below it. The watermark cannot rise over the hole, because then the pager would be asked for the hole, which breaks item 4. It cannot
  stay below the page either: the page would then be zero-filled, and its data lost. So the kernel marks the page itself, in its **page
  index slot**, with **no new memory**:
  - **A resident frame** of the file's VMO gets the flag `PAGER_HAS` and its own `z` (below). A frame number on RVA23 is below 2^44
    (56-bit physical addresses; assert the bound at boot), so bits 44 to 61 of a frame slot are free (`pagemap.rs:16-26`; STR5 found
    them unused): one bit for the flag and 13 for `z`. **One helper masks them**, and every place `PageMap` hands out a slot value goes
    through it: `get`, `decode`, `remove_keeping`, `swap_out`, `drain_entries`, `take_frames_in`, `make_hole`, `clear_keeping`. A flagged
    value that leaks would free or map a bogus frame number.
  - **An absent page the pager holds** is a new slot encoding, `Entry::Owed(z)`. Bit 63 is set and the value is neither `NONE` nor `HOLE`:
    `(1 << 63) | z`, with `z` in `0..=4096`. `z` is the byte of the page from which the kernel zeroes a supply (4096: nothing to zero).
    **`z` travels with the page:** a frame that leaves keeps its `z` in the `Owed` slot, and a supply into `Owed(z)` puts a frame with
    `PAGER_HAS` and that `z`. A slot that holds `Owed` counts in the leaf's `used`, so the leaf stays, already charged to the VMO's job as any
    index leaf is. It is never on swap, because a pager's VMO is not `swappable` (`aspace.rs:5961`).
  - **`Owed` is never `Hole`.** `Hole` means zeros and `Owed` means "ask the pager". Only the **counts** treat them alike (`frames()`,
    `count_frames_in`, the ledger and the audit count neither as a frame). Every other match on `Entry` gets an `Owed` arm of its own:
    `need_of` (which matches `Entry::None` only today), `hit_of` (which maps any unknown kind to `None`), `zero_page` (which must lower
    `z`), the climb, and the drops of a cut. If `Owed` falls through to `Make`, the page's data is lost.
  - **The frame-to-`Owed` change is an in-place `PageMap` method**, not `clear_keeping`: no leaf freed, the frame count down by one,
    `used` unchanged, `CHANGED` set, and the grant bit kept for a reclaim (ST7). A decommit calls `take_payer` first, so a writer-paid
    dirty page leaves no payer entry on a slot with no frame (`pagemap.rs:1322`).
  - **Flags and `Owed` exist only above `held`.** When `held` rises past a flagged frame its flag and `z` are cleared, and an
    `Owed(4096)` it passes becomes `None`. So the leaves of a dense file are freed by reclaim as today. Only a chunk of 64 pages that holds
    an island above a hole keeps its leaf.
- **No other state.** There is no list, no map and no per-hole memory. A 1 GiB sparse hole costs one number.

### 2. Who produces a page

For an absent page `p` of a file VMO a pager made, below `last`. "Absent" means `Entry::None`, as the climb finds it in the pager's node:

| The slot | `p` against `held` | The page is |
|---|---|---|
| `Owed(z)` | at or above `held` | the pager's: asked; the supply's bytes from `z` are zeroed, and the frame gets `PAGER_HAS` and `z` |
| `None` | `p * PAGE < held` | the pager's: asked; if `held` is inside `p`, the supply's bytes from `held % PAGE` are zeroed |
| `None` | `p * PAGE >= held` | **the kernel's zeros**: no request, ever |

One helper decides this, `Vmos::zero_fill(found) -> bool`, the sibling of `found_past_end`. `need_of` returns `None` for such a page, and
every caller already treats that as "not the pager's":

- **`read_page`** (`vmo_read`, `stream_readv`, `vmo_read_async`, the server's own reads at writeback) puts zeros (`dest.put_zero`). Nothing
  is committed or charged, and no request is sent. A read of a 1 GiB hole costs its copy and nothing else.
- **`plan_hit`** (every write by handle or stream, `gap_cleared`'s tail write) plans `Make(None)`. The write's apply already does what a
  new page of a file needs: `file_pages_charge` (the writer pays, STR5), the grant check through `first_ungranted` for a trapped VMO (STR4:
  a page that comes into being needs a grant), `write_pay`, and `mark_written` (dirty). **The server's own write into a hole asks nobody**,
  which removes failing case 3.
- **`extend_need_run`** ends a run at a page the kernel zero-fills. **`still_needed`** answers `false` for one, so a waiter looks again.
  **`read_only_answer`** maps the shared zero frame.
- **A PRIVATE child** reaches its parent's node by its climb, so it follows the parent's rule through the parent (STR3). A read maps the
  shared zero frame (`inherits`). A write makes the child's own page, charged as the child's pages are.
- **Fault-around** (`window_frames`, `neighbour_frame`) maps only frames that exist. It never zero-fills, and is unchanged.
- **`tail_ready`** (`file.rs:767`) **asks nothing for a file VMO a pager made**, whoever writes. Today it posts a READ for an absent old
  tail page, which makes the server's own pwrite past the end wait for itself (failing case 3 by another route). The table's zeroing at
  supply already gives the right bytes: `held` or `z` falls to the old end at the growth (section 3). STR3's suite test
  `a_growing_write_asks_for_the_old_tail_page_at_most` changes to "asks for nothing"; say so in the PR. A resident tail page is zeroed
  in place as today.

**The fault (and every kernel copy, which goes through `handle_fault`) is the one new arm.** `page_decide` would otherwise reach
`page_make`. That allocates a frame without the page charge a tracked VMO needs, so the arm comes before `page_found_rest`, for a page of
the file VMO itself (`node == id`):

- **Read:** a **kernel supply of a zero page**. It is charged one page to the VMO's job, exactly as `supply_page` charges (amendment item
  6: a clean page of a pager's VMO is the VMO's job's), with `v.charge += 1`. It is a frame with no flag, clean, and not mapped writable.
  **It goes through `log_gate` and `log_copy` as `page_make` does** (or reuses `page_make` with the charge added). A PRIVATE child that
  read the page before has the shared zero frame mapped. Without the log, the child's mapping would keep showing zeros after the parent
  later stores to the page, while the child's `vmo_read` shows the parent's bytes. `read_only_answer` needs the same.
  QUOTA or NO_MEMORY is a plain refusal (the fault's PAGER exception with that cause, or the copy's status), with nothing changed and no
  retry.
  - **Not chosen:** mapping the shared zero frame read-only and committing nothing. A later frame for the page (a server's write) would
    then need every mapping of it changed, and a non-inheriting VMO's mappings have no such path.
- **Store:** in the same section, in this order:
  1. the grant, for a trapped VMO (`admits_dirty`, else `grant_fault`, as `pager_page` does);
  2. the charge to the writer, or to the VMO's job without `WRITER_PAYS`, as `file_pages_charge` charges a page a write grows;
  3. the frame, zeroed, put;
  4. the payer recorded (`pay_core` with the page as made, as `write_pay` does), and `mark_dirty`.

  A refusal undoes what the section did (QUOTA or NO_MEMORY, nothing changed). Reuse the write apply's one-page `Make`
  (`file_pages_charge`, `write_fresh`, `write_pay`) instead of writing a second copy of it. Pass the actor down as `pager_page` has it.
  **A zero-filled page that is stored to is a new page like any other:** it needs the grant, the writer pays, it is dirty, it is in the
  next dirty query, and its charge goes back to the VMO's job at `pager_writeback_done` (STR5). A read-faulted zero page that a store
  then reaches is a clean resident page. `pager_page`'s store arm takes it as it takes a supplied page: grant, `pay_core`'s transfer from
  the VMO's job to the writer, `mark_dirty`.

### 3. How `held` and the flags move (each under the family's lock, in the section named)

| Path | What it does to `held` and the flags |
|---|---|
| `create_pager_file_in` | `held = content`. |
| **Growth**: `set_content_size_step`'s raise, and `write_done` of a stream write that ends past the end | `held = min(held, old content)`, in the section that moves `content` (ST1). The bytes past the old end become zeros even in a page the pager holds. If the old tail page is resident, `zero_bytes` zeroes it in place. If it is a flagged frame, its `z` falls to `old % PAGE` too. If the tail page is `Owed(z)`: `z = min(z, old % PAGE)`. **Nothing is marked dirty and nothing is asked**, whoever grows the file: the pager's copy may keep its old bytes, and the kernel zeroes them at every supply, from `held` or `z`. (Marking the tail dirty would make a page dirty with no grant when a client's pwrite with a gap goes through a view of a TRAP_DIRTY file, against ST7.) The server's own growth never waits for itself. |
| **Cut** (`cut_begin`) | `held = min(held, new content)`, in its first section, with `move_content`. The page that holds the new end: if resident, zeroed in place as today, and if flagged its `z` falls to `new % PAGE`. If `Owed(z)`: `z = min(z, new % PAGE)`. Nothing is marked dirty. The drop's slices remove `Owed` entries past the new end with the frames (`Holder::range`, as for any entry). **This is failing case 1:** after a cut, every absent page above the new end is the kernel's zeros. A regrowth (by size, by append, by a pwrite with a gap) never asks the pager for the old bytes. A supply of them is not taken. |
| `pager_supply` (`supply_page`) | **A page the table calls the kernel's zeros is not taken**: the source keeps its page and nothing is charged, as for a page past `last`. A page the pager is asked for is taken, and the kernel zeroes its bytes from the smaller of `z` (`Owed`) and `held % PAGE` (the page that holds `held`). The page stays clean. A supply into `Owed(z)` makes a frame with `PAGER_HAS` and the same `z`, so a second reclaim leaves `Owed(z)` again, not `None`. The zeroing is redone at every supply of such a page until a writeback of it gives the pager the corrected copy. A supply never raises `held`. |
| **`pager_writeback_done`** (`writeback_done`, :6100; `PageMap::end_writeback`, `pagemap.rs:957`, returns the cleaned pages as masks per leaf, not a count) | The one path that makes the pager hold more. **A cleaned page's `z` goes to 4096**: the pager now holds the corrected copy. **Rise:** if a cleaned page is the page at `held`, `held` moves to the end of the run that starts there and goes on over pages the pager holds whole: pages cleaned by this call, and `PAGER_HAS` frames and `Owed` slots whose `z` is 4096. Each flag it passes is cleared, and each `Owed(4096)` becomes `None`. It stops at the first other page: absent `None`, a kernel zero page, a page dirty that was never the pager's, a page with `z` below 4096, or the window's end. It is clamped to `last * PAGE`. **Flag:** each cleaned page still at or above the new `held` gets `PAGER_HAS`. The work is mask operations over the leaves of the window, which the call already visits (STR5: at most 64 pages a family section). Unpaid pages (STR5) are cleaned, so they are flagged or risen over. |
| Reclaim (`Holder::reclaim`) and the server's `vmo_decommit` of a **clean** page | A `PAGER_HAS` frame leaves `Owed(4096)`. A frame below `held` leaves `None`, as today (asked again). A frame above `held` with no flag is a kernel zero page that was never stored to; it leaves `None`, and reads as zeros again. |
| The server's `vmo_decommit` of a **dirty** page | As for a clean page, by its flag and `z` (`take_payer` first). The bytes not written back are lost, which is decommit's meaning. Above `held` with no flag, the page is zeros again, even when it was in a writeback that failed or was stored to during one: the pager holds no copy the kernel knows of. |
| `pager_writeback_begin`, `pager_writeback_fail` | Nothing. The pager holds nothing new. |
| `pager_grant`, `pager_revoke`, TRAP_DIRTY grants (STR4) | Nothing. A grant is a reservation for dirtying, not contents. A granted page above `held` that is stored to is zero-filled and spends the grant. |
| STR2's grant limit on an ordinary file VMO | Not a pager's VMO: `held` is unused. |
| The server's own `vmo_write` and stream write above `held` | Nothing at the dirtying. The page is dirty and resident, and `held` or the flag follows at `writeback_done`, when the pager has it. **Not at the dirtying, as the ruling's sketch had it:** a rise there would put the holes below the page in the pager's hands before the pager has anything. |
| A PRIVATE child's own pages, fault-around, `vmo_read_async` | Nothing. They read the parent's rule. |
| The VMO's death | `Owed` slots go with their leaves (no frame, nothing credited for them). |

**The shape.** `held` falls only at a cut or growth, which `move_content` counts in the family's shape already. A rise changes no
page's answer: it passes only pages the pager holds, and an `Owed(4096)` that becomes `None` below `held` is still asked. So a rise needs
no shape bump. Bumping one would restart sliced climbs across the whole family at every `writeback_done`. The debug plan oracle
(`plan_oracle_step`) must accept a rise between slices. Check this in the oracle, not by a bump.

### 4. What each operation costs

- **The touch decision:** O(1). One comparison with `held`, and the slot the climb already read.
- **A zero-fill:** one page, the same work as a supply. There is no walk over the gap.
- **Growth and cut:** one number, plus at most one tail page (zeroed, or one `z` lowered). The cut's slices are unchanged.
- **Supply:** O(1) more per page, and at most two partial-page zeroings per file.
- **`writeback_done`:** O(leaves of its window) mask operations, within the bound it already has.
- **Memory:** 8 bytes per `FileRec`, charged with the record to the VMO's job (`record_bytes.rs` moves by 8). No per-hole and no per-island
  allocation. An `Owed` page keeps its index leaf, which was charged to the VMO's job when the page arrived, until `held` rises past
  it or a cut drops it. So the memory that stays is about one leaf (`LEAF_BYTES`) per 64-page chunk that holds a reclaimed island above
  a hole. That is bounded by the pages the file's writers made there and paid for. A dense file keeps none.

### 5. The antipattern rules (the owner's list, NR0, 2026-12-15)

- **"No scan of a whole class of objects ..., and no scan of an unbounded list on a per-call path."** The watermark is one number, read in
  O(1). The zero-fill is per touched page. A gap of any size costs nothing until a page of it is touched, and then the same per page.
  `writeback_done`'s rise walks only the window the pager named, which is bounded (`MAX_PAGER_RANGE_PAGES`, 64-page sections).
- **"No global atomic written on a per-call or per-event path."** None. The state is the file's record and its slots, under the family's
  lock. `F_RECLAIM_DUE`, set by `writeback_done` today, is unchanged.
- **"No single-instance lock on a per-call path."** None is taken. Every step runs in a section of the VMO family that the path holds
  already.
- **"No sleep, poll, timeout or backoff as the end of a wait."** No wait is added, and one is removed: a gap page's wait for the pager.
- **"No wake-all."** No wake is added. A cut's ending of the waits for its pages is unchanged (`pager_shrunk`).
- **"No work under a lock that grows with a caller-chosen size."** A growth or cut of any size is one number and at most one page. No
  per-page loop over the gap. The allocations are a frame and the write apply's prepared rooms, the same as a supply or a write's.
- **"No recursion over a structure a user shapes"** (STR0's list). None.
- **Waits (CONCURRENCY rules 1 to 4).** No RETRY, nothing waits for time, and a shortage (QUOTA, NO_MEMORY) is a plain failure with
  nothing changed.

### 6. Races

There is no new lock, wait or wake. `held` and the slots are read and written only under the family's lock, in the sections that make or
drop the frames.

**The interleaving to check: the watermark rising against a touch that is zero-filling.**

- The decision and the make happen in **one section**, so no rise can come between them.
- A climb sliced across a rise is thrown away by the shape.
- A rise moves `held` only over pages the pager holds, which are resident or `Owed`, never over an absent `None`. So it never changes the
  answer for a page a climb found absent.

So **no loom or shuttle model is needed.** The host model interleaves sections and slices. If the implementation finds a race that this
argument misses, stop and add a shuttle model with its negative control.

### 7. The rejected alternatives

- **Accept as built.** This breaks amendment items 1 and 4, and fails cases 1 to 3.
- **The kernel zero-fills the gap eagerly, at the write or the growth.** Memory and work for holes: a 1 GiB hole costs 1 GiB and a
  per-page loop under the lock. That is the antipattern rule.
- **The watermark alone (the ruling's literal "one number"), rising over a hole at a writeback above it.** The pager is then asked for the
  hole again, which item 4 forbids. A pager that kept stale bytes past its own cut shows them again: failing case 1 by another route.
  Rising only over pages the pager holds, with no record of an island, is worse: a written-back page above a hole would be zero-filled
  after a reclaim, which loses data. The `PAGER_HAS` flag and `Owed` slot cost no memory and close this. This is open question 1.
- **A map of islands in `FileRec`, or a mask in the leaf.** A map needs an allocation that `writeback_done` cannot fail with, so it would
  have to be reserved at `pager_writeback_begin`. That adds a QUOTA refusal to that call (a major ABI bump by SYSCALLS.md's rule, as
  STR5's entry reasons) and a sliced removal at a cut. A leaf mask breaks the 64-byte leaf (`pagemap.rs`: `size_of::<(u64, Leaf)>() ==
  64`) for every VMO's index. The slot bits do neither.

### 8. Other tickets

- **STR6** (in flight) counts dirty pages per payer in the steps STR5 added. The new store arm must go through the same steps
  (`file_pages_charge`, `write_pay`), so that STR6's `dirty_paid` counts it. **Land after STR6** to avoid three-way edits of the payer
  path.
- **STR14** (hold priority, D23 rule B) touches `kcore::hold`, and the `FileRec` field `append` only through `HoldRec`. There is no overlap
  in logic. At most there is a textual merge in `FileRec`.
- **STR15** (the file maker claimed explicitly) changes `create_pager_file_in` and `FileRec`'s maker fields. That is a textual overlap
  with this ticket's `held` field and its initialisation, and there is no overlap in logic. Whichever lands second merges the other's
  `FileRec`.
- **STR17** (every VMO has a content size, `content` moves from `FileRec` to `Vmo`, and FILE becomes a flag on the VMO) is a textual
  overlap: `held` stays in `FileRec`, which a FILE VMO makes at creation; this ticket reads `v.content` and the FILE flag once STR17 has
  landed. No overlap in logic.
- **STR10** (fsd on streams) is the first real server of `FILE` VMOs. It should be written against this contract: a pager need not, and
  cannot, supply gap pages, and the kernel zeroes past-end bytes. The planner recommends that STR10 come after STR16. That is the
  coordinator's call; this ticket does not change STR10.

## Acceptance

Write each test first and watch it fail on 7eb22c7d (after STR6) where it can.

1. **The independent oracle: `kcore/tests/pager_file_model.rs`, extended.**
   - **The pager becomes adversarial.** It **never truncates** its disk at a cut, and keeps the old bytes. For a page it never wrote back
     (and that was not in the file at creation) it answers **poison**, 0xA5 in every byte. Now and then it supplies pages **nobody asked
     for**, with its stale bytes, over random ranges.
   - **The oracle:** after every operation every byte read equals the model's byte vector. In the serve step, assert that **every request
     names a page the pager's disk holds since its last cut**: the kernel asks only for what the pager has.
   - **New operations:** reclaim of clean pages, the server's decommit of clean and dirty pages, growths by size and by pwrite with a
     gap, cuts inside a page, the server's own writes into holes, and a store by fault (the host fault path `vmos.fault` or its
     equivalent) as well as writes.
   - **Charges:** each job's usage equals the model's after every step, writer-pays included (three jobs, as STR5's `pager_vmo.rs`), and
     all are back to 0 at release.
   - **Mutation checks**, run by hand, each must fail the model, recorded in the file's header:
     - `need_of` ignores `held` (STR3 as built);
     - `held` not lowered at a growth;
     - a supply above `held` taken;
     - no zeroing from `held` or `z` at supply;
     - `PAGER_HAS` not set at `writeback_done` (a reclaimed written-back page reads zeros);
     - `Owed` kept across a cut;
     - the rise passing over an absent `None` page, or over a page whose `z` is below 4096;
     - a supply into `Owed` not given `PAGER_HAS` (data lost at the second reclaim);
     - `z` dropped when an `Owed` page comes back as a frame (stale bytes after a decommit of the dirty page);
     - the rise made at the dirtying instead of at `writeback_done`.
2. **Fixed host cases (`kcore/tests/pager_file.rs`):**
   - `a_page_above_the_watermark_reads_zeros_and_asks_nothing`
   - `a_pager_that_keeps_the_old_bytes_cannot_show_them_after_a_cut_and_regrowth`: regrowth by size, by append, and by pwrite with a gap;
     tails inside a page, resident and absent.
   - `a_supply_above_the_watermark_is_not_taken`
   - `the_kernel_zeroes_a_supplied_tail_at_every_supply_until_it_is_written_back`
   - `a_supply_into_an_owed_page_survives_a_second_reclaim`
   - `a_dirty_zeroed_tail_decommitted_by_the_server_after_a_cut_and_regrowth_shows_zeros`
   - `a_clients_pwrite_with_a_gap_on_a_trapped_file_dirties_no_page_without_a_grant` (the old tail page stays clean)
   - `a_private_childs_mapping_sees_the_parents_later_store_to_a_hole_page`. This one needs the mapping layer: child reads, parent
     read-faults, parent stores, child loads. Put it in `kcore/tests/cow_rmap_model.rs` or the suite if the host cannot map.
   - `a_written_back_page_above_a_hole_is_asked_for_after_reclaim_and_the_hole_is_not`
   - `a_zero_page_never_stored_to_is_reclaimed_and_reads_zero_again`
   - `the_servers_own_write_into_a_hole_asks_nobody`
3. **The grant and the payer (`kcore/tests/pager_trap.rs`, `pager_vmo.rs`):**
   - A store to a zero-filled page of a `TRAP_DIRTY | WRITER_PAYS` file needs the grant, exactly as a new page does. The writer is charged
     exactly 1 page, the page is dirty and listed, and the charge moves back to the VMO's job at `writeback_done`. Do this both for a store
     to an absent page (made dirty) and for one to a read-faulted clean zero page (transfer).
   - Charges are exact at every step, and 0 after release. A refusal (QUOTA, a refused grant) leaves nothing changed.
4. **The work count (`kcore/tests/pager_file_work.rs`).**
   - Read one page and ten pages in a hole after growths to 1 MiB, 1 GiB and `TOP`. The sections, the climb steps and the requests (0)
     are the same at each size.
   - A growth by `vmo_set_content_size` to 1 GiB is one section, the same as to 1 MiB.
   - A `writeback_done` of 10 pages above a 1 GiB hole costs the same as above a 1 MiB hole.
5. **Suite** (`init/src/stream_tests.rs`, QEMU):
   - `a_pager_that_keeps_old_bytes_cannot_show_them_after_a_cut_and_regrowth`. The pager answers every request with 0x77, and also
     supplies the old range unasked after the regrowth. Read through a stream, `vmo_read`, a mapped load and `vmo_read_async`: all zeros,
     and `fp_no_request` for the pages above the cut.
   - `a_hole_of_a_gibibyte_reads_zeros_with_no_request`. A growth to 1 GiB, then reads at 512 MiB and at the last page: zeros, and no
     request. The VMO's committed pages (`object_get_info`) are 0 after the stream reads, and 1 after a mapped load.
   - `a_store_into_a_hole_waits_for_the_grant_and_the_writer_pays`. `TRAP_DIRTY | WRITER_PAYS`, a client's view, a mapped store: a GRANT
     request (never a READ), the client's job charged 1 page, and back to the server's job after `writeback_done`.
   - `a_written_back_page_above_a_hole_is_asked_for_again_after_a_decommit`. A decommit by the server is the deterministic stand-in for
     a reclaim. Expect one READ for that page, and none for the hole.
   - `the_servers_own_write_into_a_hole_never_waits_for_itself`. One thread, no request.
   - `the_servers_own_pwrite_past_the_end_with_a_reclaimed_tail_never_waits`. The server decommits its tail page, then pwrites past
     the end with a gap through its own stream. One thread, no request, and the tail's old bytes past the old end read as zeros.
   - The existing `cut_then_grow_reads_zeros`, `a_growing_write_asks_for_the_old_tail_page_at_most` and
     `a_reader_waiting_for_a_page_that_is_cut_ends` stay green. The frame-ledger audit stays green.
6. **The encoding's negative control.** Add a feature, `fault-pager-has-everywhere`, that sets `PAGER_HAS` and a `z` on every frame of
   a pager's VMO. Run `frame_model.rs`, `ledger_model.rs`, `pagemap_swap.rs` and `pagemap_sparse.rs` under it: they must stay green, which
   shows every decode masks the bits. Then show that a mask removed from one decode fails them. The model also decommits writer-paid
   dirty pages (the `take_payer` order). `ledger_model.rs` and `record_bytes.rs` check the index-leaf charges after reclaims leave
   `Owed` slots, and after a rise frees them.
7. **Existing checks stay green:** the STR1-STR6 host tests (`stream_model.rs`, `stream_work.rs`, `grant_limit.rs`, `pager_vmo.rs`,
   `pager_trap.rs`, `trap_concurrency.rs`, `ledger_model.rs`, `record_bytes.rs` with its measured bytes, `pagemap_swap.rs` and
   `pagemap_sparse.rs` with the new encoding, `frame_model.rs`), and `kfuzz-gen`'s pager and stream calls. Run the host tests of the
   touched crates (`kcore`, `ksys`) once, locally, before the PR: the feature gate runs none.
8. **Reference docs, in the same PR:**
   - **SYSCALLS.md `FILE`** (:1051). Replace "The pages of a gap ... are the pager's to supply, as zeros" and "a page the pager supplies
     again after a reclaim is the pager's to clean" with the table of section 2.
   - **SYSCALLS.md `pager_supply`:** a page the kernel zero-fills is not taken. The bytes the kernel zeroes in a supplied page.
   - **SYSCALLS.md `pager_writeback_done`:** the watermark's rise.
   - **SYSCALLS.md `pager_create_vmo`'s "the VMO reads as zeros nowhere":** except a `FILE` VMO's pages above the watermark.
   - **SYSCALLS.md user-copy table:** a fault in a hole is a page made, not `NeedPager`.
   - **INVARIANTS:** a new row **ST8**, "a file VMO a pager made asks its pager only for a page the pager holds (below `held`, or `Owed`),
     never takes a supply of another, and zeroes in the kernel every byte the amendment calls zeros". It names the tests above. **ST6**
     loses "the pages of a gap are the pager's". **ST7** is unchanged (the kernel dirties no page of its own accord). The
     pagemap row (PIN4's encodings) adds `Owed` and the `PAGER_HAS` bit.
9. **ABI: a major bump (the next major, 28.0 unless another ticket bumped it first).** No call, flag, status, register or layout is added. But a pager that obeys the 27.7 text can see
   behaviour change:
   - no READ request for a page above `held` (a server that allocates or logs on a READ sees fewer);
   - a supply there is not taken, so the source keeps those pages, still charged to its job;
   - `object_get_info`'s committed count moves at a fault with no supply;
   - a client's fault in a hole can be refused QUOTA against the server's job with no request.

   SYSCALLS.md's rule says "Anything that changes or removes something is a major bump". The rule prefers a new flag to a changed
   meaning, and a flag (for example `pager_create_vmo`'s `KERNEL_GAPS`) would make this a minor bump. But it would leave two kinds of
   `FILE` VMO, and the old kind breaks amendment item 4 ("The pager is not asked for them"), so the flag is not open: the change is
   unavoidable. Before the freeze a major bump is allowed. Only the suite's own pagers use `FILE` today (STR10 brings fsd). Record it in
   the version paragraph with this reason.
10. **Lock census.** No new take of a covered lock class is expected: every step runs in a family section its path already holds, and
   the ledger charges are those a supply or a write already makes. If the implementation adds a take or a new call path under a covered
   class, run one `make os-ktest-4` with `OS_CENSUS_OUT=<file>` and `scripts/lock_census.py check <file>` before the PR opens, and say so
   (`TESTING.md` rule 4).
11. **Boots.**
    - One narrowed boot at one hart of the new suite tests, after the last change: watch them fail on 7eb22c7d first, with one
      `make kquick` if needed.
    - The slice-aware boot at four harts of the slice that holds them.
    - No smoke and no soak: CI runs the epic gate.
12. **Review.** A **Fable** first review (kernel), aimed at:
    - the slot encoding (every decode masks `PAGER_HAS` and `z`; `Owed` is never counted as a frame and never read as `Hole`; the in-place frame-to-`Owed` change);
    - the fault's new arm (charge, grant and payer order, undo);
    - the rise's stop rule;
    - the supply's not-taken rule against `pager_shrunk`'s ended waits.

    An Opus re-review of the fix diff only if a fix touches wait, wake or lock logic. The ticket has its own PR into `epic/streams`.

## Open questions for the owner (not decided here; the engineer stops on them if the answer is needed)

1. **One number, or one number plus a mark per island page?** The ruling said one number per file record. One number cannot express a
   page the pager holds above a hole. That page is made by a pwrite past the end, written back and then reclaimed. There are two ways to
   use one number alone:
   - **(a)** Let the watermark rise over the hole at that writeback. The pager is then asked for the hole's pages, which amendment item 4
     forbids, and a pager that kept stale bytes shows them: failing case 1 again, by a longer route.
   - **(a′)** Rise only over pages the pager holds, with no record of the island. The island is then zero-filled after a reclaim, and its
     data is lost.

   This ticket adds the island mark in the page's own index slot: a free slot bit for a resident page, and a new absent encoding for a
   reclaimed one. It costs no memory, no allocation and no new refusal, and it is empty for a file written without holes. **Planner's
   recommendation: the slot mark, as written here.** If the owner prefers (a), drop the `PAGER_HAS` and `Owed` parts and have the rise go
   over holes. That needs an amendment to item 4, and the owner's approval of its text; this ticket makes none.
