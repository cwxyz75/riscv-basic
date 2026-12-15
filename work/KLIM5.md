---
id: KLIM5
kind: slice
title: "process_clone_handles copies a table of any size, in slices of 256 slots; no CLONE_HANDLE_SLOTS"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: kernel-limits
blocked_by: []
refs: [KLIM0, OD406, OD407, OD235, T315, OD238, OD393, KW1, AC7, H2, OSP3, docs/reference/CONCURRENCY.md]
---

**What.** OD407 (5). `fork` works whatever the size of the parent's handle table. The copy is done in slices inside one call, with a
preemption point between slices, so no user-visible restart is needed. All the room and the whole charge are taken first, so nothing
after that can fail. LLIM4 raises libc's hard descriptor limit to 1,048,576, Linux's `nr_open`; today it is 65,536 (OD373, OD393).

## Today

- `abi::limits::CLONE_HANDLE_SLOTS = 65536` (`abi/src/lib.rs:1170-1173`), checked at `ksys/src/proc.rs:3183`. A larger table is
  TOO_BIG.
- The call (`ksys/src/proc.rs:3087-3120`) runs in two parts:
  - It builds a plan from the whole source table: `HandleTable::clone_plan` (`kcore/src/handle.rs:560-588`), a `ChunkVec<Slot>` of every
    slot.
  - `install_clone` (`:652-705`) installs the plan in one section: `merge_history` (`:590-624`), `take_references` (`:626-650`) and
    `publish_all` (`:707-717`), each O(slots).
- Documents: SYSCALLS.md `:887-889` and "Limits" (`:212`).
- Tests:
  - `ksys/tests/proc_calls.rs:3748-3761`, the TOO_BIG before any effect;
  - `ksys/tests/allocfail.rs`;
  - `kcore/tests/handle_clone.rs`;
  - the suite's `cloned_handles_keep_their_values`.

## The design

### Phase A: one section; it may fail, and then nothing has changed

1. The existing checks, without the TOO_BIG.
2. Read `n = source.slot_count()`. This is the **snapshot length**: slots the source makes after this are not copied, as if they were
   opened after the fork.
3. A new `HandleTable::clone_begin(n)` reserves the target's whole slot vector, free list and readers' directory for `n` slots
   (`ChunkVec::try_reserve`, `dir.extend(n)`).
4. Charge the bytes to the target's job as `KernelBytes`. A refusal is QUOTA or NO_MEMORY, as `install_clone` charges today.
5. Allocate a buffer of 256 `(slot, gen, Option<Entry>)` records. It is charged with the call's transient memory and freed at the end.
6. Mark the target's table `Cloning { next: 0, len: n }`. While the table is in that state:
   - any insert into it is BAD_STATE;
   - `process_start` is BAD_STATE;
   - a second `process_clone_handles` sees a table that has held handles, which is BAD_STATE as today.

### Phase B: slices of `CLONE_SLICE = 256` slots

The work class is `sliced(slots, 256)`, with a preemption point between slices.

**Under the source's `HT`** (`clone_slice_take`), for slots `[next, next + 256)`:
- Read each slot.
- For a handle that is kept (it has DUPLICATE, is not hidden, and is not the target's own process object), `retain` its object
  **while the source's `HT` is held**, as `handle_duplicate` does, so the object cannot go.
- Write the slot's record into the buffer.
- Let the source's `HT` go.

**Under the target's `HT`** (`clone_slice_put`):
- Apply `merge_history`'s rule to those slots: today's per-slot logic, restricted to the range.
- Push the slots and the free entries, and publish their readers' cells (OSP3).
- Set `next += 256`.

The two `HT`s are never held together, as today's plan and install are not.

Nothing in phase B can fail:
- the room is reserved;
- a retain of a live handle's object cannot fail;
- `merge_history`'s BAD_STATE cannot arise for a table that has never held a handle.

### Phase C: one section

The state goes from `Cloning` to `Ready`, and the answer is OK.

If the **caller** is killed between slices, the target stays `Cloning`. A target that never started cannot be started (BAD_STATE). It
is torn down by its creator's kill-on-close handle, or with its job, and the ordinary table teardown releases the references taken so
far: it walks the slots filled so far.

### What the copy promises

**The copy is not one atomic snapshot**, and SYSCALLS.md says so. Each slot is copied as it was at some instant during the call:
- a handle closed in the source after its slot was copied stays in the target;
- a handle opened in a slot the copy has not reached is copied.

No authority is created: every copied handle was held by the source with DUPLICATE at that instant, and generations never go back
(H2, kept per slot by `merge_history`). In a program that forks while another of its threads opens or closes descriptors, each
descriptor is seen either before or after that other thread's call. Linux gives one atomic snapshot (`dup_fd` under `file_lock`), but
a multithreaded `fork` has no order between the two threads' calls for a program to rely on.

`libc/src/fork.rs:448` needs no change.

### What goes

Delete `CLONE_HANDLE_SLOTS`. The work class becomes `capped(objects) + sliced(slots, 256)`.

## Acceptance check (written first)

**Host, `ksys/tests/proc_calls.rs`:**
- `process_clone_handles_copies_a_table_of_200000_slots`: today the answer is TOO_BIG.
- `a_clone_is_refused_whole_by_quota`: phase A's charge is refused, nothing has changed, no reference was taken, and the target's table
  is empty.
- `start_during_a_clone_is_bad_state`.
- `a_source_change_between_slices_is_seen_or_not_never_half`: a scripted interleaving closes and opens source handles between slices.
  Every target handle is one the source held with DUPLICATE at some instant, and no generation goes back.

**Host, `ksys/tests/allocfail.rs`:** the allocation-failure sweep covers phase A.

**Suite:**
- `process_clone_handles_takes_windows_in_slices`: a source with 100,000 slots, again duplicates of a few objects, and at least `100000/256 - 1` windows read with
  `debug_stat` 300. Mutation-checked by removing the slice's window.
- `a_fork_with_100000_handles_works`: a test program forks while it holds 100,000 handles, and the child finds them at the same
  values. The handles are duplicates (`handle_duplicate`) of a few objects: a VMO, an event and a channel end. On the default 256 MiB
  boot the objects backstop is 65,536, so 100,000 distinct objects cannot exist.

## Tests and documents to update in the same PR

- `ksys/tests/proc_calls.rs:3748-3761` (rewritten).
- SYSCALLS.md:
  - `process_clone_handles` (`:887-889`): the TOO_BIG clause goes, and the slices and the snapshot rule come in;
  - "Limits" (`:212`);
  - the work column;
  - the list of sliced classes (`:437-442`), which gains `process_clone_handles`.
- INVARIANTS: H2 (the rule is unchanged, the path is new) and OSP3's publish.
- TEST-TOOLS.md.

## Review and gates

Fable review, in its own PR. Lock census: **yes**, for the new pattern of `HT` takes in slices. Size: 600-900 lines.
