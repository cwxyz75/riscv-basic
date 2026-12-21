---
id: STR15
kind: slice
title: "Kernel: a file's maker is claimed explicitly: the handle pager_create_vmo makes with FILE is the maker from creation, vmo_create_maker claims (or adopts) an ordinary VMO, and vmo_set_content_size claims nothing"
area: kernel
horizon: long
complexity: M
change_risk: H
epic: streams
blocked_by: []
refs: [STR0, STR3, STR7, STR9, STR10, OD394, OD396, CONCURRENCY, INVARIANTS, SYSCALLS]
---

**Note (2026-12-21, OD445).** STR20 gives a view a type of its own, File. This ticket lands first and is built as written, with views. STR20 then turns
its refusal of a view into WRONG_TYPE.

**Note (2026-12-21, the owner's order).** **STR14 (PR #1377) merges first; merge the epic into this branch after it, before this PR opens.**
STR14 makes a file record's hold node outside the family section: `pager_create_vmo` with FILE checks `has_file`, makes the node with
`HoldNodes::make` before the section, passes it in, and retires it if the call did not use it (`FileAt::wants_node` for a call that finds
out inside the section that it makes the record). Wherever this ticket makes or touches a file record (the claim of `vmo_create_maker`,
FILE creation), follow that pattern. T389, T390 and STR16 run beside this ticket; the merge order is T389, STR15, T390, STR16, each merging
the epic before its PR.

**ABI (2026-12-21).** Of STR15 and STR16, whichever merges first takes 28.0 and the second the next major, N+1.0 (section 8 and the owner's
answer 1 below stand for the rule; only the number depends on the order).

**The owner's ruling** (2026-12-21): **the file maker claim is explicit, from the start.** A FILE VMO's maker is the handle
`pager_create_vmo` returns, from the moment it is made. An ordinary VMO (memfsd's `/tmp` files, a VMO a server was handed and did not
make) is claimed by an explicit call, which is also how a server adopts a VMO it did not create. The implicit claim of the first
`vmo_set_content_size` goes.

File and line references are to commit 7eb22c7d (`epic/streams`, 2026-12-21). If a line has moved, find the named function.

## Today

- **The maker is whoever sets a size first.** `kernel/src/user/stream.rs:1183-1186` (`set_size_call`): after every successful
  `vmo_set_content_size`, `claim_maker_call` runs `ksys::stream::claim_maker` (`ksys/src/stream.rs:255`). Under the object's `OBJ` (taken
  through `ipc::vmo_flags_settled`, `kcore/src/ipc.rs:7579`), it calls `Vmos::file_claim` (`kcore/src/aspace/file.rs:1138`), which sets
  `FileRec.server` (:44) if it is `None`. Then it sets `vmo_obj::SERVER` and settles NO_HOLDERS from the count it reads there. A view or an
  object that is already the maker changes nothing (STR7 deviation 4). The guard is a convention: the first caller with RESIZE wins.
- **The failing case: a FILE VMO that never grows hears nothing.** Since STR3, `pager_create_vmo` with FILE makes a `FileRec` with a content
  size at birth (`ksys/src/vmo.rs:458-517`, `file_vmo_make`). A server that makes a file at its final size never calls
  `vmo_set_content_size`. Then nothing claims, `server` stays `None`, `file_note` (`file.rs:1196`) posts nothing, and NO_HOLDERS never rises.
  Whatever the server would reclaim on the signal is never reclaimed.
- **And the FILE maker could not wait in any case.** `pager_create_vmo` gives its handle `Rights::PAGER_VMO` (`ksys/src/vmo.rs:449`;
  `abi/src/lib.rs:402`: `= Rights::VMO`, no WAIT). Only `vmo_create`'s handle carries WAIT (`Rights::VMO_MADE`, `abi/src/lib.rs:361`). So
  even a FILE VMO claimed by a later `vmo_set_content_size` shows the level to a handle that cannot wait for it or bind it to a port. fsd's
  let-go (STR10 item 8: "Bind NO_HOLDERS per file VMO") cannot be built on today's kernel.
- **Adoption is impossible.** A server handed a VMO it did not make (the kernel's, another server's) has a handle without WAIT. Rights only
  shrink, so even a successful first-size claim gives it a level it cannot hear.
- **The death of a maker.** `release_vmo_object` (`kernel/src/vmofam.rs:1668`) calls `file_unclaim` (`file.rs:1153`), which clears
  `server` and `pending` whatever object is named. The queued note carries the old object (`released: (id, uid, server)`, :1227), and
  `take_holders` (:1236) passes over a note whose object is no longer the maker. With one claim per life this is harmless. With a
  re-claim (adoption after a death) it would leave two notes for one file, past the room `reserve_file_note` made (one per file).
- **In-tree claimers** (every caller of `vmo_set_content_size` through a non-view handle claims):
  - memfsd `SysVmos::attach_stream` (`daemons/src/bin/memfsd.rs:138-158`): a `/tmp` file. It binds NO_HOLDERS on the same handle. This is
    the one in-tree user of the signal.
  - memfsd `Tree::image_copy` (:764-787): a boot-image file's copy, kept for life. It claims by accident, and nothing waits on it.
  - memfs `Vmos::set_content_size` (`daemons/src/bin/memfsd.rs:161`, `memfs/src/store.rs:342`): later sizes of a file already claimed.
  - The suite (`init/src/stream_tests.rs`): the STR7 tests (:1414-1710) make a file with `vmo_create` and `vmo_set_content_size`, and
    then expect the level (:1450, "a file nobody holds shows NO_HOLDERS"). The STR1 to STR5 stream tests call it with no interest in the
    level.
  - Host tests call `file_claim` directly (`kcore/tests/vmofamily_model.rs:1349`, `region_ops_model.rs:1203`, `stream_work.rs:156`,
    `ksys/tests/pager_calls.rs:1653`).
  - fsd does not call `vmo_set_content_size` yet (STR10 converts it). The boot image (`kernel/src/vmofam.rs:1640`) has no content size, and
    memfsd's handle to it has no RESIZE (the `image_copies` comment, `memfsd.rs:200`), so it is neither claimed nor claimable. memfsd copies it.

## The change

### 1. Where the claim lives (unchanged representation)

`FileRec.server: Option<ObjId>` stays the one record of the maker. `vmo_obj::SERVER` is set on that object's flags, and both are set in the
**one take** of that object's `OBJ`, with the `FileRec` change made in a section of the family nested in it (`OBJ` before `VMO`, as
today). The level NO_HOLDERS stays on the maker's object (`KObj::Vmo(_, flags)`). No word is added to `FileRec`. Two fields **change
meaning**:

- `server` is cleared **only by the destruction of the object it names**. No compare is needed, and no object id has to be plumbed:
  - SERVER is set only by a successful claim.
  - `server` is cleared only by the destruction of an object with SERVER.
  - While `server` is `Some`, no other object can claim.
  So a destroyed object with SERVER always names the current `server`. `file_unclaim(id)` keeps its signature. It adds a
  `debug_assert!(server.is_some())`, and where an id is at hand (the hot close's `entry.obj`, `kcore/src/ipc_hot.rs:2911`) it adds a
  debug assert of equality. ST5 states the argument.
- **The note names the file, not the maker.** `released` holds `(id, uid)`. `take_holders` reads the **current** `server` when it pops: a
  file with none is passed over, and one with a maker is settled for that maker. `file_unclaim` **no longer clears `pending`**. A note queued
  under a maker that has died serves the next maker instead of being dropped. So a file never has more than one note queued, whatever
  sequence of deaths and claims it sees, and the room `reserve_file_note` makes (one per file record) stays enough. `file_note` still posts
  only when `server` is `Some`, `outside == 0` and `!pending`. `take_holders` clears `pending` on **every** pop, before it looks at
  `server` (as `file.rs:1238` does today). An implementer must not skip that for a file with no maker, or its `pending` sticks and no
  later maker is ever told.

### 2. The claim step (one function, two callers)

`ksys::stream::claim_maker` becomes `claim(objs, mem, vmo, obj) -> Result<(), Status>`. It is the **only** place a file gets a maker.
Under `obj`'s `OBJ`, in one `vmo_flags_settled` take:

1. **One section of the family:** `file_claim(id, obj)` succeeds only if the VMO has a `FileRec` and `server` is `None`. In the **same**
   section, read `outside`. Today the claim and the read are one `mem.fam` borrow, and this must stay one section.
2. Set `SERVER` on the object's flags, and settle NO_HOLDERS from the count read in step 1 (`holders::settle(.., from_note: false)`).

**Why the level ends true to the count** (the ST5 argument, extended). Every change of `outside` and every change of `server` happens in a
section of the family, and these sections are totally ordered. A claim settles from the count read in **its own** section, under `OBJ`. Take
a last close racing a claim:

- If the close's section comes first, it sees `server == None` and posts no note. The claim then reads 0 and raises the level.
- If the claim's section comes first, the close sees `Some` and posts a note. The worker settles under the same `OBJ` from a fresh read.

A new view racing a claim works the same way:

- If the view's section comes first, the view reads `server == None` and settles nobody. The claim reads at least 1 and lowers the level.
- If the claim comes first, the view reads `Some(obj)` and settles after its section.

In every interleaving, the last change has a settle under `OBJ` that reads the count after it. So the STR7 rule "whoever changes it last
settles from a read under `OBJ`" holds with the claim as one more participant.

**Both claiming calls claim before the handle is published.** Each call:

1. makes the object with `ipc::vmo_object_make`, with no handle yet (`kcore/src/ipc.rs:6275-6292`; its doc says it exists so that a
   caller can finish the VMO between the two steps; precedent: `child_publish`, `ksys/src/proc.rs:3644-3656`);
2. claims under the object's `OBJ`;
3. only then calls `ipc::object_publish`.

Until step 3, no thread can name the object or race it with a second claim or a close, so a claim at creation **is** made before anything
outside can exist. The new nesting is `HT` (2), then `OBJ` (7), then `VMO` (14), allowed by the order; the lock census covers it. The
settle argument above still covers a view made from *another* handle to the same VMO (for `vmo_create_maker`).

### 3. A FILE VMO's maker from creation

`pager_create_vmo` with FILE makes its object, claims it and then publishes it (make, claim, publish, item 2) in place of `vmo_publish`.
It does this outside any `OBJ0` section of the call (`pager_create_vmo` is a full-path call, `kernel/src/user/trap.rs:3032`). The claim
cannot be refused: the `FileRec` is new, `server` is `None`, and no handle to the object exists yet. When the call returns, `file_server`
is already its object, and the level is up because the count is 0. A failure of the publish (the table's NO_MEMORY) unmakes the object and
the VMO, as `vmo_publish`'s failure does now.

**Its handle gains WAIT** (`Rights::PAGER_VMO | WAIT` for FILE only). Pager VMOs without FILE keep `PAGER_VMO`. **The safety argument for
widening a default right** (ST5's monotonicity clause, which this ticket rewrites):

- (a) The right is given only on a **new object**, made by this call and handed only to its caller. No existing handle or object gains
  anything.
- (b) A VMO object raises no signal but NO_HOLDERS, and only on its maker's object. So WAIT on the maker shows one bit, `outside == 0`,
  when it changes. The same handle's INSPECT already reads that bit from the VMO topic (`outside`).
- (c) The holder of this handle is the server that supplies every page of the file. It learns nothing about another client that it could
  not learn from the requests it already serves.

The handle's rights are otherwise unchanged, so duplicates and transfers carry WAIT only if the duplicate keeps it.

### 4. An ordinary VMO, and adoption: `vmo_create_maker(vmo, job) -> maker` (a new call)

The call makes a **new VMO object** on the same VMO, as `vmo_create_view` does, and makes it the file's maker. It returns a handle whose
rights are the source handle's plus WAIT. The object is charged to `job` (a handle with MANAGE, or 0 for the caller's own) as one object
and no page, and it holds one reference on the VMO.

- **Rights on `vmo`:** RESIZE (the server's right: whoever can set the content size can claim) **and** DUPLICATE (it makes a second handle
  onto the VMO, as a view does).
- **Errors, in order:**
  - BAD_HANDLE, WRONG_TYPE.
  - ACCESS_DENIED: no RESIZE or no DUPLICATE; or the handle's object is a **view** (`vmo_obj::VIEW`). A view is outside by definition and is
    never a maker, whatever rights it was given.
  - The job's errors: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED, QUOTA, and the creation policy `deny::VMO`.
  - BAD_STATE: the VMO has no content size. Claim after `vmo_set_content_size`, as for a view.
  - BAD_STATE: the file has a maker whose object is not destroyed.
  - QUOTA, NO_MEMORY.
  - Nothing is made on an error.
- **Order inside the call.**
  1. Resolve and check the handle and the job.
  2. **Pre-check**, in one section of the family: a content size, and `server == None`. This gives BAD_STATE before any charge, so the
     error order above holds and its test is deterministic.
  3. Make the object with `vmo_object_make`, with flags 0 and no handle.
  4. `claim` on it. The claim re-checks. A claim that lost a race since the pre-check unmakes the object, undoing its charge, and
     answers BAD_STATE. No handle number was ever published, so nothing in the caller's table is touched.
  5. `object_publish`.
  No `OBJ0` (OMM3).
- **Adoption** is the same call on a handle the claimer did not create: anything with RESIZE and DUPLICATE on a non-view object of a VMO
  with a content size. A server handed a VMO first gives it a content size if it has none (that also needs RESIZE), then claims.
  **What adoption does not see:** handles to the VMO that are not views (the creator's own, a plain duplicate somebody else holds) are not
  counted, as today (ST5: only views are outside). An adopter learns only of holders made through views.
- **After the maker's death.** "Death" is the destruction of the maker **object**, when its last handle goes. It is not the end of a
  process: a duplicate held elsewhere, or a handle in an unread channel message, keeps the object, and the claim, alive. When the maker's
  object is destroyed (`release_vmo_object`), `server` is cleared. A later claim **from another non-view object** succeeds and re-adopts
  the file. For example, the process that made an ordinary VMO with `vmo_create` still holds that handle (a different object from the
  maker) and claims again.
  - **A FILE VMO cannot be re-adopted.** `pager_create_vmo`'s object is its only non-view object: duplicates, transfers and
    `process_clone_handles` name that same object, views are VIEW, and `vmo_view_object` (`ksys/src/vmo.rs:74`) has no RESIZE. Once
    that object dies, nobody can claim the file. STR10 must not assume that a restarted fsd re-adopts its files. It makes them again.
    SYSCALLS says so.
  - **When the death is visible.** The claimer's view of "the maker is gone" must be ordered after the clear. Read in the code by the
    reviewer, and to be confirmed by the implementer in the PR:
    - The hot close runs `release_vmo_object` in `close_and_free`, before the call returns (`kernel/src/user/hot.rs:2064-2072`).
    - The full path pays its dying list before it returns (`pay_dying`; no graveyard, ORG1).
    - A kill runs `teardown_objects`, then `pay_dying`, then `teardown_end`, which raises TERMINATED
      (`kernel/src/user/lifecycle.rs:199-210`).
    **The caveat:** the dying process's channels can raise PEER_CLOSED earlier in the same pay than the VMO object's cleanup. So an
    adopter must order its claim on **TERMINATED** of the process that held the maker, or on its own close of the maker's last handle,
    never on PEER_CLOSED. SYSCALLS and ST5 say so. Ordered that way, BAD_STATE is never a "call again" answer. If the implementer finds
    either order does not hold, they stop and record it.
- **What WAIT means here.** It is the same argument as in item 3: a new object, one bit that INSPECT already shows, and a holder that must
  have RESIZE, the server's right over the file's length. The handle is new; the source handle and every other handle are unchanged.

**A call, not a flag on `vmo_create`** (the alternative considered):

- Adoption needs a call whatever is chosen, so a flag would be a second way to do one thing.
- An ordinary VMO has no `FileRec` at `vmo_create`: it is made at the first `vmo_set_content_size`. A claim at creation would have to make
  every flagged VMO's file record at creation, and add a branch to `vmo_create`'s hot path (OSP5, `vmo_create_hot_args`). The call is off
  every hot path.
- `vmo_create`'s flags describe the memory (RESIZABLE, RESERVE, LARGE). Being a file's maker is a property of an object, which is what the
  call makes.

### 5. `vmo_create`'s handle loses WAIT

`Rights::VMO_MADE` existed (STR7) only so that a `vmo_create` handle could become a maker. Under this ticket, the maker of an ordinary VMO
is the object `vmo_create_maker` makes, so WAIT on a `vmo_create` handle would show nothing. Keeping it would leave a default right that
serves no purpose (least authority). So:

- `vmo_create` gives `Rights::VMO` again, as before STR7. Both paths change: the full path (`ksys/src/vmo.rs:146-148`) and the hot
  path's `vmo_create_store` (:190-192). So do the assertions in `ksys/tests/vmo_calls.rs:228,243`.
- `VMO_MADE` is deleted.
- WAIT on a VMO object is given at creation **only** by `pager_create_vmo` with FILE and by `vmo_create_maker`. The handles to
  those objects, and duplicates and views derived from them that keep the right, carry it. On any object but a maker it shows nothing:
  `signals_of_object` for `KObj::Vmo` raises only NO_HOLDERS (`kcore/src/ipc.rs:4312-4318`), and VMO rights have no SIGNAL.

### 6. The implicit claim goes

`set_size_call` no longer calls `claim_maker_call`. `vmo_set_content_size` of a file with no maker sets the size and nothing else. Every
in-tree caller is moved:

| Caller | Change |
|---|---|
| memfsd `SysVmos::attach_stream` (`/tmp` files) | After `vmo_set_content_size` and `pager_attach_grants`, call `vmo_create_maker(v, 0)`. Bind NO_HOLDERS on the maker. The maker **replaces** `v` in the store, and `v` is closed, **only once every step has succeeded** (size, grants, maker, `port_bind_flags`). On any failure after the maker is made, the maker is closed and `v` stays, so a later `open_stream` that calls `attach_stream` again can claim again. memfs's `Vmos::attach_stream` takes `&mut Self::Vmo`, and the fake in `memfs/tests/common/mod.rs` follows. The maker has `v`'s rights (RESERVE's COMMIT included), and views are made from it. Its object is memfsd's own, charged to memfsd's job. |
| memfsd `Tree::image_copy` | No change in code. It stops claiming, and nothing waited on it. Its streams are views, counted as before; nobody hears them. |
| memfs `set_content_size` (later sizes) | None. |
| The suite's STR7 tests and their helper (`init/src/stream_tests.rs:1414-1710`) | Each file they make is claimed with `vmo_create_maker` after its first size. The level and wait checks use the maker's handle. `a_files_wait_right_is_the_makers_alone_and_a_child_that_can_run_it_is_counted` is rewritten: `vmo_create`'s handle has no WAIT (ACCESS_DENIED); the maker's and a FILE `pager_create_vmo` handle's have it. |
| The suite's other stream tests | None, because none reads the level. The implementer greps `vmo_set_content_size`, `NO_HOLDERS` and `object_wait` over `init/`, `daemons/`, `rt/`, `libc/` and `fileserver/` and lists what was checked in the PR. `init/src/bin/abi_conformance.rs:379` sets a size and reads no level: no change. |
| Host tests that call `file_claim` or `file_unclaim` | Follow the note that names the file and the unclaim that leaves `pending`: `kcore/tests/region_ops_model.rs:1253-1255`, `vmofamily_model.rs:1411-1412` and `stream_work.rs:156-171` assert today's unclaim. |
| procd (STR12, landed in parallel) | It binds NO_HOLDERS on a `vmo_create` handle (`daemons/src/bin/procd.rs:574`), which loses WAIT and no longer claims by its size: procd claims each snapshot with `vmo_create_maker` after its size and binds on the maker (added by STR17's planning). |
| fsd | Nothing now. STR10 binds NO_HOLDERS on the handle `pager_create_vmo` returns, which now carries WAIT and is the maker. STR10 is blocked by this ticket. |
| The boot image | Nothing: it is not claimable (no content size, no RESIZE), and memfsd copies it. |

### 7. Transfer, duplication and death

- **Transfer and duplication.** The claim, `SERVER` and the level are the **object's**. `handle_duplicate` and a transfer name the same
  object, so whoever holds a handle to it with WAIT observes the same level. A duplicate narrowed below WAIT cannot wait (STR7's test stays).
  Transferring the maker's handle to another process moves the observer, not the claim. This is checked against the code
  (`KObj::Vmo(v, flags)` and `vmo_object_of`), and ST5 says so.
- **The maker's death.** When the last handle to the maker's object goes, its destruction clears `server` (only if it names this object).
  No note is posted from then on, because no one is left to hear one. The holders go on being counted. A note already queued stays and
  serves a later maker (item 1). A later `vmo_create_maker` from another non-view object (never possible for a FILE VMO, item 4) re-adopts the file and settles the level at once from the exact count (item 2).

### 8. ABI

- The new call `vmo_create_maker` is additive (a minor bump on its own).
- WAIT gained by the FILE handle of `pager_create_vmo` is additive: a right gained refuses nothing.
- **But two changes remove a meaning.** `vmo_set_content_size` no longer claims, and `vmo_create`'s handle loses WAIT. By the written rule
  (SYSCALLS.md "ABI": "Anything that changes or removes something is a major bump"; 26.0 was a handle's rights shrinking), **this is a
  major bump, 28.0**, unless the owner rules otherwise (open question 1).
- New syscall number: the next free one in `abi::nr`. Add `sys_vmo_create_maker` to `libsys/symbols-v1.txt` and an `rt::sys` wrapper.

### 9. Cost and the antipatterns

**Cost.**
- A claim costs one object, one `OBJ` take and one family section. `pager_create_vmo` with FILE adds one `OBJ` take and one section to a
  creating call, which is not a per-event path.
- The close path is unchanged.
- The worker's pop reads one more word.
- Per file: no word added. `released` entries shrink by the `ObjId`.
- Per claimed ordinary file: one more object, paid by the claimer's job (the server's). This is the creator-pays rule (OD212).

**The antipatterns** (the owner's list of 2026-12-15, as written in NR0):

- *"no scan of a whole class of objects (every thread, every process, every VMO, every region of a space, every op in flight), and no
  scan of an unbounded list on a per-call path"*: the claim names one VMO and one object. The worker pops one note.
- *"no global atomic written on a per-call or per-event path"*: none. The object's id and charge are those of `vmo_create_view`, which
  already passes this check.
- *"no single-instance lock on a per-call path"*: the claim takes the caller's `HT`, the new object's `OBJ` and the VMO's family lock, all
  per-instance.
- *"no sleep, poll, timeout or backoff as the end of a wait"*: the call never waits. A refusal is a plain failure (BAD_STATE, a maker
  lives), and the death ordering in item 4 makes sure it is never a "try again".
- *"no wake-all: a holder wakes only the threads it held off"*: the settle wakes the observers of the one maker object whose level
  changed, through the existing `vmo_flags_settled`.
- *"no work under a lock that grows with a caller-chosen size"*: O(1) under each lock.
- STR0 adds *"no recursion over a structure a user shapes"*: none.

### 10. Docs in the implementing PR

- **SYSCALLS.md:** `vmo_create_maker` (new). The view paragraph's definition of the maker (`SYSCALLS.md:953`) is rewritten: the handle of
  `pager_create_vmo` with FILE, or the object `vmo_create_maker` makes. The WAIT paragraph moves from `vmo_create` to the two maker
  handles. `vmo_create`'s rights, `pager_create_vmo`'s rights, `vmo_set_content_size` (claims nothing), the signal table row (:1828) and
  the ABI version history are updated.
- **INVARIANTS.md ST5:** the claim is one more settle-after-change participant. `server` is cleared only by its own object's
  destruction. The note names the file. Rights: which two handles carry WAIT, and argument (a) to (c).
- **No spec amendment is needed, in this planner's reading.** KERNEL-V1-SPEC's amendment of 2026-12-20, item 7, says "the maker of a
  file's VMO" and "a level signal on the maker's own handle". It does not say how one becomes the maker. Item 5 says "the VMO handle it
  made", which item 3 keeps for FILE VMOs. Adoption makes a server that did not create the VMO its "maker" (open question 2).

### Overlap with the other tickets planned at the same time

The gap-pages watermark ticket also touches `FileRec`. This ticket adds no field and changes `server`, `pending` and the note queue only.
The two touch different words, but the implementer who lands second merges `file.rs`, the `record_bytes.rs` room check and ST5/ST-rows
with care. STR14 (hold priority, rule B) does not touch these words.

**STR18** (every VMO has a content size from creation; `docs/records/vmo-content-size-uniform-2026-12-21.md`) removes the error
"BAD_STATE: the VMO has no content size" of `vmo_create_maker` and the sentence "A server handed a VMO first gives it a content size if
it has none"; the claim makes the file record with STR18's `file_rec_ensure` if none exists. The boot image's row reads "not claimable
(no RESIZE)". STR18 is blocked by this ticket, which lands first: STR18 then removes them. The logic is unchanged.

### Owner's answers (2026-12-21)

1. **ABI: follow the written rule.** Removing the implicit claim and `vmo_create`'s WAIT changes existing meanings: **28.0**, as the ticket recommends.
2. **"Maker" covers an adopter.** No amendment to item 7 of the 2026-12-20 amendment is needed.

Nothing is open for the engineer on these two.

## Acceptance

Write the tests first and watch each fail on the current code (the negative controls below must fail with their fault on).

- **Host, model** (`kcore/tests/vmofamily_model.rs`, `a_files_outside_counts_equal_a_recount_of_its_holders`, extended): the random
  sequences gain *claim (by a new object, through a view, twice)*, *the maker's death* and *re-claim*. They are checked against a reference
  that keeps the maker and the count:
  - a claim succeeds exactly when the reference has no maker and the VMO has a content size;
  - a claim through a view never succeeds;
  - `file_server` equals the reference's maker after every step;
  - `released` never holds two notes for one file and never exceeds its room;
  - after the worker drains the notes, a settle of the current maker shows a level equal to `outside == 0`.
  - `region_ops_model.rs` and `stream_work.rs` follow the new signatures.
- **Host, the note** (`kcore`): a maker dies with a note queued, a new one claims, and the last close comes. One note serves it, and the
  level rises on the new maker. A host test of `take_holders` checks it.
- **Loom and shuttle** (`kcore/tests/holders_loom.rs`), because a race exists:
  - a claim racing the last close of a view;
  - a claim racing a new view;
  - the level ends true to the count in every interleaving.
  - **Negative control `fault-holders-claim-no-read`** (the claim sets `server` and raises the level without reading the count) must fail
    loom. The existing controls keep failing.
  - **Negative control `fault-holders-unclaim-clears-pending`** (unclaim clears `pending` as today): the model's "never two notes for
    one file" check must fail with it.
  - Optional: a claim racing the maker object's destruction. It is refused BAD_STATE only while `server` still names the dying object,
    and succeeds after.
- **ksys host** (`ksys/tests/pager_calls.rs`, `ksys/tests/vmo_calls.rs`, `ksys/tests/create_calls.rs`):
  - `vmo_create`'s handle is `Rights::VMO` (no WAIT).
  - `pager_create_vmo` with FILE gives WAIT and claims (`file_server` is its object, the level up at once with no `vmo_set_content_size`).
    Without FILE: no WAIT, no claim.
  - `vmo_set_content_size` claims nothing.
  - `file_server` is already set when `pager_create_vmo` returns, before any other call.
  - `vmo_create_maker`'s handle has the source's rights plus WAIT, with COMMIT kept for a RESERVE source.
  - `vmo_create_maker` is classified in `create_calls` (`deny::VMO`, its job argument, nothing made on each refusal), and the object cap's
    NO_MEMORY case is in `kcore/tests/object_room.rs`.
- **Suite (QEMU, one hart), new tests:**
  - `a_file_vmo_made_at_its_final_size_hears_no_holders`: `pager_create_vmo` FILE, no `vmo_set_content_size` ever; a view, then its close;
    the maker's wait ends with NO_HOLDERS.
  - `an_ordinary_file_is_claimed_explicitly`: `vmo_create`, a content size, no level and no maker until `vmo_create_maker`; then the
    level, a view lowers it, its close raises it.
  - `a_server_adopts_a_file_it_did_not_make`: one process makes and sizes the VMO and transfers a handle with RESIZE and DUPLICATE. The
    receiver claims and hears the last view close.
  - `a_file_is_re_adopted_after_its_maker_dies`. The setup:
    - The test process makes an ordinary VMO with `vmo_create` and gives it a size. It keeps that handle, which is a different object
      from the maker.
    - It makes the maker and transfers the maker's **only** handle to a child process. A third process holds a view.
    The child is killed. After its TERMINATED, the test claims again from its `vmo_create` handle. The claim succeeds at once (no
    BAD_STATE), the level is down (the view is out), and the view's close raises it.
  - `a_file_vmo_cannot_be_re_adopted`: after the death of the only handle of a FILE VMO's maker (ordered on TERMINATED of the process
    that held it), `vmo_create_maker` through a view with every right it can have is refused ACCESS_DENIED, and nothing changes. No
    non-view handle remains to try: nobody can claim the file (item 4). *(Corrected 2026-12-21: this test ended with a sentence copied
    from the re-adoption test above, "a claim succeeds at once", which contradicted item 4.)*
  - `vmo_create_maker_checks_its_arguments`, in SYSCALLS order: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED (no RESIZE; no DUPLICATE; a view
    with both), the job's errors, BAD_STATE (no content size; a second claim while the maker lives; a claim of a FILE VMO, already claimed
    at creation), QUOTA.
  - `setting_a_size_claims_nothing`: a first `vmo_set_content_size` leaves the file with no maker (the level never rises; a later
    `vmo_create_maker` succeeds).
  - The five STR7 suite tests, rewritten as item 6 says, pass. `a_files_wait_right_...` checks that `vmo_create`'s handle cannot wait
    (ACCESS_DENIED) and that both maker handles can.
- **Note for the implementer:** the rewritten `a_killed_clients_holds_are_given_back` copies the whole table with
  `process_clone_handles` (`stream_tests.rs:1566-1600`). Those copies name the same objects, so the maker survives the kill. That is
  intended.
- **Every in-tree server still passes its own tests:** memfsd's `/tmp` let-go tests (STR9) and memfs's host tests with the new
  `attach_stream`.
- **The rows and the generators:**
  - `docs/reference/syscall-tests.tsv` has a row for each status of `vmo_create_maker`.
  - kfuzz-gen knows the call.
  - `rt::sys::vmo_create_maker` exists, and `libsys/symbols-v1.txt` lists `sys_vmo_create_maker`.
  - The ABI version matches open question 1's answer, and `abi_conformance` follows.
- **Docs:** SYSCALLS.md and INVARIANTS ST5 rewritten in the same PR (item 10).
- **Locking:** the claim adds `OBJ` and `VMO` takes on two call paths (`pager_create_vmo` with FILE, `vmo_create_maker`), in the
  allowed nesting `HT`, then `OBJ`, then `VMO` (make, claim, publish: item 2). The census may need an allowed-pair row for it. So `TESTING.md` rule 4 applies: one `make os-ktest-4` with `OS_CENSUS_OUT=<file>` and `scripts/lock_census.py check <file>` before
  the PR opens, and the PR says so.
- **Review:** a Fable review first (kernel, rights). An Opus re-review of the fix diff only if the fixes touch the claim's lock order, the
  note queue or the settle.
- **Runs, once each, after the last change:**
  - one narrowed one-hart boot of the new and rewritten suite tests;
  - the slice-aware four-hart boot;
  - the host tests of the touched crates (`kcore`, `ksys`, `memfs`, `fileserver`), because the epic's feature gate runs none.
  - No smoke, no soak: CI and the owner do.
