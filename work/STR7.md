---
id: STR7
kind: slice
title: "Kernel: a file server learns when nothing outside it holds a file VMO (a counted view and a level signal), and whether anything runs from it"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: streams
blocked_by: [STR1]
refs: [STR0, OD396, DL4, INVARIANTS, SYSCALLS]
---

## Today

- fsd counts connections, keeps every mapped file for ever (`mapped`, `init/src/bin/fsd.rs:859`), retries `stuck` ones at each sync (:1033), and
  finds children by trying to shrink (`Cache::close`).
- A VMO's `refs` covers objects, regions and children together, and the kernel raises no signal on a VMO. The server hands out duplicates of its own handle: one object, one count.
- `vmo_view_object` (`ksys/src/vmo.rs:74`) already puts a second object on one VMO.

## The change

1. **`vmo_create_view(vmo, rights) -> handle`**: a second object on the same VMO, with rights narrowed as a duplicate's are, EXECUTE only if
   the source has it. The server gives clients views and streams made from views, never its own handle.
2. **The count.** `FileRec.outside: u32`: view objects, streams made from a view, regions, PRIVATE children and read requests. The server's own
   object and streams are not counted. A region records one bit, "mapped through a view", set at the map from the object it came through.
3. **The signal NO_HOLDERS** (a free kernel bit, 13) on the server's object, whose id `FileRec.server` keeps: a level, up while `outside` is 0.
   - On 1 to 0, `Vmos::release` (`aspace.rs:8073`) sets one bit "note pending" and, if it was clear, posts the note. Room for **one** note per VMO is made with its `FileRec`, ordinary VMOs included, as `note_gone`'s is for pager VMOs (:8185).
   - The memory worker clears the bit, rechecks the count and settles the signal under the server object's `OBJ`, which may not be taken under `VMO`.
   - On 0 to 1 the create call does the same settle itself, after its `VMO` section: take `OBJ`, recheck the count, set the level to match. So whichever comes last leaves it true.
   - If the server's object goes first, `server` is cleared and no note is posted.
4. **No lost hold.** The server makes every view itself, in one thread. After NO_HOLDERS it may close its own handle without a recheck only if it made no view since; the count in the VMO topic tells it.
5. **Executable use.** `FileRec.exec_out: u32`: views made with EXECUTE plus executable regions. **`FileRec.write_out: u32`**, the same for WRITE: views, streams and regions that allow it. The VMO topic reports both. They change **in the close that ends the last one**, before that call returns, so `cc -o a.out && ./a.out` never sees a writer that has gone. DL4 uses them: a running program's file refuses a writer, and a file being written refuses to run.

## Acceptance

- **Host** (`vmofamily_model.rs` extended): `outside`, `exec_out` and `write_out` equal the model's count after random views, maps, splits, clones, children and closes.
- **Loom:** the last close racing a new view: the level ends true to the count. Negative control: the worker raises with no recheck.
- **Suite:** `a_file_server_hears_when_the_last_client_handle_goes`, `a_mapping_alone_keeps_a_file_held`,
  `a_killed_clients_holds_are_given_back`, `a_view_made_after_the_signal_lowers_it`.
- **Work count:** the last close is O(1) at 1 and 10,000 other files. Census boot. **Fable review.**
