# A content size on every VMO? An evaluation (2026-12-21)

A record, not a spec. The owner asked whether a VMO's **content size** should belong to every VMO, as in Fuchsia, so that the `streams`
epic stops making VMOs that "work one way" and others that "work another". The occasion is the boot image. memfsd copies each image file
into a fresh VMO only because a content size needs RESIZE and the image's handle does not have it (STR9, PR #1355, deviation 5).

This record lists what the code does today, states the uniform model and an intermediate option as rules, and costs both. It ends with a
recommendation the owner can accept or reject. File and line references are to `epic/streams` at a7f7312d (2026-12-21). `main` is
at 0ff1f1c1.

**Recommendation in one line:** adopt the uniform model (section 8), as two tickets, STR18 (kernel) and STR19 (memfsd and procd),
before STR10 starts. The intermediate option costs nearly as much and adds a rule rather than removing one. Section 10 lists the calls
that behave by kind. The only one the owner was weighing a split for (`pager_revoke`) is better unified with `pager_grant` in the same
major.

## 1. What Fuchsia does (checked against fuchsia.dev, 2026-12-21)

Verified from the public reference pages:

- `zx_vmo_create`: "The content size of the VMO will be initialized to the given (unrounded) size." The size itself "will be rounded up
  to the next system page size boundary". `ZX_VMO_UNBOUNDED` makes "a VMO that is initialized to the largest possible size". With it,
  the size argument "sets the stream size only". That is our FILE.
- `zx_vmo_create_child`: the same sentence. "The content size of the VMO will be initialized to the given (unrounded) size." Only the
  offset must be page aligned. The page does not ask for an aligned size.
- `zx_vmo_set_size`: "The content size of the VMO will be set to the given (unrounded) size." Needs WRITE and RESIZE.
- `zx_stream_create`: refused with WRONG_TYPE only if the VMO "is contiguous, physical or not a VMO handle". The page names no
  content-size condition.
- `zx_stream_writev`: a write past the content size grows it, "filling any new, unwritten content with zero bytes". "The content size of
  the stream is bound by the size of the underlying VMO". A write that does not fit is partial. With nothing written, it fails with
  FILE_BIG, OUT_OF_RANGE or NO_SPACE.

**Not verified** (the pages reached do not say):

- The rights needed to set `ZX_PROP_VMO_CONTENT_SIZE`. `zx_object_set_property` needs `ZX_RIGHT_SET_PROPERTY` in general, but the
  property's own entry was not on the pages fetched.
- Whether that property may exceed the VMO's size.
- Whether a growth by the property zeroes the old tail.

What we remember is that the property stays within the VMO's size and that Zircon zeroes the tail of the last page. Treat both as
unverified.

So Fuchsia's model is the uniform one: every VMO has a content size from birth, a child's is the exact length asked for, and a stream
works on any VMO that is not physical or contiguous. Fuchsia still has kinds: pager-backed VMOs, contiguous and physical VMOs, and
resizable ones. What it does not have is a kind defined by "has a content size or not".

## 2. Today's VMO kinds, and where their rules differ

Each cell is traced to the code or to SYSCALLS.md on `epic/streams`.

`FileRec` (`kcore/src/aspace/file.rs:16`) is the file record. `file_check` (`file.rs:260-282`) is the gate every content-size call and
every stream transfer passes.

| Kind | Made by | Size | Content size | Resize | Maker (STR7) | Children | Streams |
|---|---|---|---|---|---|---|---|
| Ordinary, no content size | `vmo_create` (`ksys/src/vmo.rs:113`); the kernel's own (`vmo_with_bytes`, `kernel/src/vmofam.rs:1637`, the boot image among them) | bytes rounded up to pages; bytes 0 is INVALID_ARGS (`vmo.rs:117-122`) | **none**: no `FileRec`. The info topic reports `pages * 4096` (`ksys/src/info.rs:272-276`) | `vmo_set_size` with RESIZE if made RESIZABLE | nobody: `vmo_create_view` is BAD_STATE (`view_counted`, `ksys/src/stream.rs:362-376`) | page-aligned offset and length (`ksys/src/proc.rs:3537`) | `stream_create` BAD_STATE (`ksys/src/stream.rs:165`) |
| Ordinary with a content size (STR1) | the above, then `vmo_set_content_size` (RESIZE) | as above, grown if RESIZABLE when the content passes it (`file_room`, `file.rs:299`) | `FileRec.content`, made by the **first** call, which "adopts what the VMO holds: nothing is zeroed" (`file.rs:316-341`). Later growths zero the gap | as above; `vmo_set_size` shrink clips the content | the first non-view handle that sets a size claims it (STR7; STR15 makes the claim explicit) | as above | yes, READ/WRITE/APPEND |
| Read-only child (OD213 (9)) | `vmo_create_child` from a handle without WRITE | page-aligned length | **cannot have one**: `vmo_set_content_size` is ACCESS_DENIED (`file_check` returns `ReadOnly`), and its handle has no RESIZE anyway | never | nobody | read-only too | BAD_STATE: it has no content size. The stream read path would accept it (`file_read_step` lets `ReadOnly` through, `file.rs:837-841`) |
| RESERVE child, LARGE VMO, a VMO with a pager above it, hidden node | various | — | **cannot have one**: `file_check` is NotFile, so `vmo_set_content_size` is NOT_SUPPORTED and streams are BAD_STATE | — | nobody | — | no |
| Device and DMA VMOs | `vmo_create_physical`, `vmo_create_dma_in` | fixed | cannot (`file_check`: `VmoError::Device` for a device VMO, `NotFile` for a DMA one, both NOT_SUPPORTED, `ksys/src/stream.rs:24`) | no | nobody | NOT_SUPPORTED | no |
| Pager VMO, not FILE | `pager_create_vmo` flags 0 or RESIZABLE | bytes, pages; RESIZABLE grows by `vmo_set_size` (OD248) | **cannot have one** (`file_check`: `v.pager.is_some() && v.file.is_none()`) | as flagged | nobody | PRIVATE only (no SNAPSHOT, MM9) | no |
| FILE (STR3) | `pager_create_vmo` with FILE | `TOP` for life | **from creation**, `= bytes`, which may be unaligned or 0 (`create_pager_file_in`, `kcore/src/aspace.rs:6131-6155`) | `vmo_set_size` ACCESS_DENIED; grows and is cut by its content size, a cut allowed with children | its creating handle claims (STR15, planned); today the first size set | PRIVATE asks the parent's end (`file_end`) | yes. A fault, `vmo_read_async` and a supply stop at `last` (`Vmo::file_end`, `aspace.rs:1417`; `ksys/src/aread.rs:394`) |
| FILE plus TRAP_DIRTY (STR4) | flag at creation | as FILE | as FILE | as FILE | as FILE | as FILE | yes; a write through a view needs a grant |
| FILE plus WRITER_PAYS (STR5) | flag at creation | as FILE | as FILE | as FILE | as FILE | as FILE | yes; the dirtier pays |
| Grant-limited ordinary (STR2) | `pager_attach_grants` on an ordinary RESIZABLE VMO **with** a content size (BAD_STATE without, `ksys/src/pager.rs:2604`) | as ordinary | `content <= limit` (ST4) | as ordinary | as ordinary | as ordinary | yes; a write past `limit` asks the pager |
| View (STR7) | `vmo_create_view` | — (an object, not a VMO) | the VMO's | — | never a maker | counted in `outside` | counted |

Two things in the table are themselves kinds.

- **"Is a FILE VMO" is encoded as "a pager VMO that has a `FileRec`"** (`Vmo::is_file_pager`, `aspace.rs:1427`). So the content-size
  axis and the FILE axis are tangled in the code.
- **The content size bounds faults and kernel copies only for FILE.** For an ordinary VMO it bounds stream reads only. `vmo_read`, a
  mapping and `vmo_read_async` see whole pages (`aread.rs:392-397`).

Rules that differ by kind, in one list:

1. Whether `stream_create` and `vmo_create_view` work: only where a `FileRec` exists.
2. Whether the first `vmo_set_content_size` zeroes. It never does ("adopts"). Every later growth does.
3. Whether a child's length can be byte-exact. Never for `vmo_create_child`; always for FILE's own `bytes`.
4. Who can give a VMO a content size: a holder of RESIZE on a VMO `file_check` accepts. So it is never the receiver of a read-only
   child, which is the boot-image case.
5. What the info topic says: a real content size, or `pages * 4096` standing in for one.
6. Whether the end of content bounds faults: FILE only.

## 3. The uniform model, as rules

**U1. Every VMO has a content size, always.** It is a plain `u64` on the VMO (`Vmo.content`), beside `pages`, with the time of its last
change (`Vmo.modified_ns`) and its generation (`Vmo.content_gen`, bumped at every change). None of them is in `FileRec`. The generation
moves too: `vmo_set_content_size`'s own sliced gap zeroing reads it to see a shrink and regrowth between its sections (`gap_cleared` at
`file.rs:447`, the field's reason at `file.rs:31-33`), and a VMO with no record would otherwise have none.

**U2. It starts as the byte count the VMO was made with**, not rounded:

- `vmo_create(bytes)`: `bytes`.
- `vmo_create_child(.., offset, bytes, ..)`: `bytes`. `offset` stays page aligned. `bytes` need not be; the child has
  `ceil(bytes / 4096)` pages.
- `pager_create_vmo`: `bytes`, with or without FILE.
- `vmo_create_physical` and `vmo_create_dma_in`: their length.
- The kernel's own VMOs (`vmo_with_bytes`): `bytes.len()`. So the boot image's content size is the image's length.
- `process_clone_region` and other internal children: their page-aligned length.
- A hidden node: its size. Nothing names it, so nothing reads it.

`modified_ns` starts at the creation time. Reading the time costs one `time` CSR read (Sstc is required, OD47), with no lock and no
shared word.

**U3. Invariant: `content <= pages * 4096`**, and for FILE `pages` is `TOP`, so the rule needs no FILE exception. Every call that changes
the content keeps it:

- `vmo_set_content_size(vmo, bytes)` needs **RESIZE**, on every kind. A growth writes zeros, so it passes the write gate of U5: the kinds
  that gate refuses answer NOT_SUPPORTED, for what the memory cannot do. Past the size, a RESIZABLE VMO grows to hold it, as today
  (`file_room`). Any other VMO answers INVALID_ARGS, as today. A FILE VMO never needs to grow.
- A stream write past the content size grows it (spec item 2). Past the size it grows a RESIZABLE VMO, and otherwise ends short.
- `vmo_set_size` keeps its meaning. It sets the size in pages. **It does not raise the content size**; a shrink below the content cuts
  the content to the new size, as today.

  This is a deliberate difference from Fuchsia, for two reasons. First, memfs grows a streamed file's pages with `vmo_set_size` before it
  sets the length (`memfs/src/store.rs:338-342` and `resize_pages`, `:361`). If `vmo_set_size` also set the content, a reader would see the
  page-rounded length between the two calls. Second, this leaves the meaning of a call `main` already has unchanged.

**U4. Every growth of the content zeroes from the old end** (spec item 1: "Bytes between the old end and the new are zeros, in the last
page too"). There is no "first size adopts" exception any more, because there is no first size. A server that writes bytes and then says
how long they are must make the VMO at that length, or write through a stream.

**U5. `stream_create` works on any VMO `vmo_read` can read.** The rights are as today: READ on the stream needs READ on the VMO, and
WRITE needs WRITE. A stream with WRITE is refused NOT_SUPPORTED, when it is made, on the VMOs whose writes or growth the transfer
machinery cannot do: a LARGE VMO, a pager VMO without FILE, a VMO with a pager above it, a RESERVE child, and a DMA VMO. These are today's
`file_check` refusals, now stated as what they are: properties of the memory, as Fuchsia refuses physical and contiguous VMOs. They are no
longer "this VMO has no content size". A device VMO is refused for READ as well, as `vmo_read` refuses it (`read_step_into`,
`kcore/src/aspace.rs:9531-9533`). A DMA VMO is readable by `vmo_read`, so a READ stream works on it.

**U6. The file machinery is made when it is first needed.** `FileRec` keeps the append hold, the streams map, `limit` and `granter`,
`trap`, `writer_pays`, the maker and the holders' counts, `pending`, and STR16's `held`. It is made by the first of:

- `stream_create`;
- `vmo_create_view`;
- `pager_attach_grants`;
- `pager_create_vmo` with FILE, at creation, as today;
- STR15's `vmo_create_maker`.

`vmo_set_content_size` makes none. It moves the number and the generation, and raises `limit` if a granter exists.

**U7. FILE is a flag on the VMO, not "a pager VMO with a `FileRec`".** `Vmo::is_file_pager` reads a bit set at creation. Its meaning is
unchanged: the size is `TOP`, the end of content bounds faults and supplies (ST6), and `vmo_set_size` is refused.

**What stays a kind under U1-U7**, said plainly: FILE, TRAP_DIRTY, WRITER_PAYS, RESIZABLE, RESERVE, LARGE, device and DMA, pager-backed,
and read-only children. Each describes the memory or who pays for it. The uniform model removes one axis, "has a content size or not", and
the rules that hung on it (section 2, items 1 to 5). It does not make every VMO the same.

**Information through the last page.** A child of an unaligned length maps, and `vmo_read`s, its whole last page, so it shows the
parent's bytes past `content` in that page. This is the same as today's page-aligned children, which show whole pages, and the same as
Zircon. memfsd's image children are safe because `proto::bootimg` starts every file on a page and zeros the rest of its last page
(`daemons/src/bin/memfsd.rs:970-973`). A server that needs a byte-exact secret boundary must pad as the image does. SYSCALLS must say so.

## 4. The intermediate option, as rules

**I1.** Keep the kinds. **I2.** `vmo_create_child` accepts an unaligned `bytes`, and **every child gets a content size equal to
`bytes`**, whatever its source, with no right needed. **I3.** `vmo_create` and the kernel's VMOs still have none until
`vmo_set_content_size`.

What it buys: the boot-image copy goes, since memfsd's read-only child has a content size at birth.

What it costs:

- The content must still be stored for every child. Either a `FileRec` is allocated for every child (a heap allocation on
  `vmo_create_child`, which `libc/src/fork.rs` reaches for every private region of every fork), or the number moves onto the `Vmo`. The
  second is U1's main refactor.
- It **adds** a rule. Children always have a content size; fresh VMOs and kernel VMOs do not. A program that makes a VMO and a program
  that makes a child of it get different answers from `stream_create`.

So it is dominated by the uniform model: about the same kernel work, and more kinds at the end.

## 5. What each changes in code and ABI, call by call

### The uniform model

| Call | Change of meaning | Code |
|---|---|---|
| `vmo_create` | The VMO has a content size `= bytes` (was none: `stream_create` BAD_STATE). | `create_in` takes the byte count; the hot path's `vmo_create_store` (`ksys/src/vmo.rs:174-200`) passes it. One store, no branch. |
| `vmo_create_child` | `bytes` may be unaligned (was INVALID_ARGS); the child's content size is `bytes`. | `ksys/src/proc.rs:3537` drops `bytes.is_multiple_of(4096)`; the attach stores `content`. |
| `pager_create_vmo` (no FILE) | Has a content size `= bytes` (was none). | Store at creation. |
| `pager_create_vmo` FILE | None. | `is_file_pager` becomes a flag (U7). |
| `vmo_create_physical`, `vmo_create_dma_in` | Content size = length (visible in the info topic only). | Store at creation. |
| `vmo_set_content_size` | No "first size adopts" (every growth zeroes, U4). Its NOT_SUPPORTED kinds stay (U5's write gate), now stated as what the memory cannot do; a read-only child stays ACCESS_DENIED. | `set_content_size_step` (`file.rs:319-366`) loses the `new_file` branch; `file_check` splits into a read gate and a write gate. |
| `vmo_set_size` | Unchanged (U3). | `cut_content` reads `Vmo.content`. |
| `stream_create` | BAD_STATE "no content size" goes. NOT_SUPPORTED as U5. | `stream_new` makes the `FileRec` if absent (with `reserve_file_note`). |
| `vmo_create_view` | BAD_STATE "no content size" goes. | Makes the `FileRec` if absent. |
| `pager_attach_grants` | BAD_STATE "no content size" goes. | Makes the `FileRec` if absent (`pager.rs:2604`). |
| `vmo_create_maker` (STR15, planned) | Its BAD_STATE "the VMO has no content size" never exists. | As STR15, with the record made if absent. |
| `object_get_info` VMO topic | `content_size` is the real one for every VMO (was `pages * 4096` standing in). | `info.rs:272-276` reads `Vmo.content`. |
| `vmo_read`, `vmo_write`, `process_map` | None. They remain bounded by pages; for FILE by `last` (ST6), as today. | — |

**ABI.** SYSCALLS.md's rule: "Anything that changes or removes something is a major bump."

- `vmo_set_content_size`'s adoption, `stream_create`'s and `vmo_create_view`'s BAD_STATE, and the content of a fresh VMO all change
  meanings, so the uniform model is a **major bump**.
- **Every changed meaning exists only on the unmerged epic.** `git diff origin/main origin/epic/streams -- docs/reference/SYSCALLS.md`
  shows that content size, streams, views, FILE and grants arrived in 27.2 to 27.7 on `epic/streams`. `main` is at 27.1
  (`abi/src/version.rs`: NR14's minor; main's own version-history line still says 27.0, which is stale) and has no content size at
  all.
- Against `main`, the only call whose meaning changes is `vmo_create_child`: an unaligned `bytes` stops being INVALID_ARGS. That is a
  relaxation.
- STR15 is already 28.0 (owner, 2026-12-21: follow the written rule). STR16 takes "the next major" too. By the same rule, whichever of
  them lands after another major has been taken takes the next one. **Open question Q1** asks whether one major may cover several
  tickets of the same unmerged epic.

### The intermediate option

`vmo_create_child` only: an unaligned `bytes` and a content size on every child. That is a major bump on the epic for the same reason, and
the `Vmo.content` refactor (or a `FileRec` per child).

## 6. Memory and time

**Per VMO.**

- Today every VMO is **already charged for a `FileRec` it may never have**. `VMO_RECORD_BYTES` went from 4032 to 4480 in STR1 "for a
  VMO's file record ... 384 bytes in a 512-byte class", and `kcore/tests/record_bytes.rs` holds it by giving every VMO it measures a
  content size (`kcore/src/job.rs:59-61`).
- The uniform model adds 24 bytes to each `Vmo` slot (`content`, `modified_ns`, `content_gen`) and removes the same 24 bytes from
  `FileRec`. STR16 adds 8 to `FileRec` either way.
- **The charge may move a little, and is set by measurement.** The `Vmo` slot grows by 24 bytes. `FileRec` may not drop out of its
  512-byte class when it loses them, so the heap a VMO holds with a record can rise by up to the slot's growth. `kcore/tests/record_bytes.rs`
  re-measures it, and `VMO_RECORD_BYTES` follows the measurement. Expect tens of bytes on 4480, not a new class.

**Who pays for the lazily made `FileRec`.** The VMO's job, through `VMO_RECORD_BYTES`, as today. That is the creator-pays rule
(OD212). The lazy creators (stream, view, maker, attach) are each charged their own object as now.

The alternative is to take the 512 bytes out of every VMO's record and charge the record to whoever first makes it: the client pays. It
would save about 11% of the kernel bytes of every anonymous VMO. But a record charged to a job other than the VMO's would need its own
payer and its own credit when that job dies. **Not recommended**: the saving is small and the ledger gains a case. Open question Q3.

**Per event.**

- `file_end` and the stream read and write paths read `v.content` in place of `v.file.as_deref()?.content`. That is one fewer pointer
  chase, and no new branch.
- `vmo_create`'s hot path stores two words and reads the time once.
- `vmo_create_child` stores one word.
- No path gains a lock take, an allocation under a lock it did not have, a loop or a wake. The lazy `FileRec` allocation moves from
  `vmo_set_content_size` (where it is made in the family's section today, `file.rs:335-343`) to the four calls in U6, which already
  allocate their own objects.

**The owner's antipatterns** (STR0, as in NR0), checked one by one:

- *"no scan of a whole class of objects, and no unbounded list walked on a per-call path"*: nothing walks. Every change is a store on
  one VMO.
- *"no global atomic written, and no single-instance lock taken, on a per-call or per-event path"*: the creation time is a CSR read.
  Nothing global.
- *"no work, allocation or copy under a lock that grows with a size the caller chose"*: an unaligned child does no zeroing at
  creation. A content growth's zeroing keeps today's budget (`ZERO_BUDGET`, slices with a window). The one-page tail zeroing of U4 is
  bounded.
- *"no wake-all"*: no wake is added.
- *"no recursion over a structure a user shapes"*: none.

**One antipattern the intermediate option risks.** A `FileRec` allocated per child is one heap allocation per region per `fork`. It is
not a scan, but it is a new allocation on a path NR0's work made lean. The uniform model avoids it, because the number is in the slot.

## 7. What it removes, simplifies or makes harder

**Removed or simplified:**

- **The boot-image copy goes.** memfsd makes the read-only PRIVATE child it already makes for `GETVMO` (`file_vmo`, `memfsd.rs:974`), at
  the file's exact length. It makes a READ view and stream over that child, and deletes `image_copy` (`memfsd.rs:758-795`) and
  `image_copies`. That saves memfsd's job up to the whole image in pages: a debug boot image is over 4,096 pages (`vmofam.rs:1648`).
  The empty file stays one page of its own (U2 keeps `vmo_create(0)` INVALID_ARGS), given content size 0 on memfsd's own handle.
- **procd** (STR12, `daemons/src/bin/procd.rs:599-620`) makes the VMO at the text's length and drops its `vmo_set_content_size`. For
  an empty rendering it keeps the call.
- **STR15** loses the error "BAD_STATE: the VMO has no content size" of `vmo_create_maker`, the sentence "A server handed a VMO first
  gives it a content size if it has none", and the boot image's row ("not claimable (no content size, no RESIZE)"). The image child is
  still not claimable, since its handle has no RESIZE, but nobody needs to claim it. Nothing in STR15's design (claim at creation, the
  note naming the file, WAIT only on makers) conflicts.
- **The RESIZE-versus-size confusion.** Today `vmo_set_content_size` both *makes* a file and *sizes* it, so RESIZE doubles as "may turn
  this into a file". Under U3 and U6, RESIZE means one thing, "may change this VMO's length", and making a file is no act at all.
- **`stream_create`'s BAD_STATE** goes. The only refusals left say what the memory cannot do (U5).
- **DSC5's memfd** (`work/DSC5.md`: "`ftruncate` sets the size and the content size") becomes `vmo_create` plus `stream_create`, with
  `ftruncate` as one `vmo_set_content_size`, which grows a RESIZABLE VMO's pages.
- **STR11** (`mmap`'s length is the content size) needs no "if it has one".
- **The info topic** stops reporting a made-up content size.

**Made harder:**

- **The "first size adopts" convenience goes (U4), and memfs relies on it today.**
  - A `/tmp` file is made at `max(PAGE, round_up(len))`. Under U2 its content size starts at that.
  - It is then grown by `vmo_set_size` and written by `vmo_write` while it is served by messages (`memfs/src/store.rs:360-410`,
    `resize_pages`). Under U3, `vmo_set_size` does not raise the content.
  - It gets its first content size only at its first stream open: `attach_stream(v, key, len)`, called by `PagedStore::open_stream`
    (`store.rs:259-279`). The trait's doc (`store.rs:197`) says "a first size adopts what the VMO holds".
  - Under U4 that call is a **growth** whenever the file grew past its creation size, and it would zero the file's bytes.
  - So **memfs must keep the content size equal to the file's length for every file, from the VMO's creation**. A VMO is made in three
    places, `resize_pages`, `share` (`store.rs:247-249`) and `open_stream` (`:266-268`), each at `round_up(len).max(PAGE)`, and
    `resize` returns early when the length does not change (`:334`). So the length is set where the VMO is made (the `Vmos::create` of the
    trait takes the length as well as the size), and again at every change of length in `resize_pages`, for every file. `attach_stream`
    then sets no size. The trait's contract for `set_content_size` ("Only called for a VMO attach_stream was called for", `store.rs:202`)
    and the fake's assert of it (`memfs/tests/common/mod.rs:146-150`) change with it. This is a
    required caller move, and it goes in STR18 with the kernel change, as STR15 moves its callers. With it, memfs's own tail zeroing
    (`store.rs:404-409`) is the kernel's for every file.
  - procd announces a length at or below its creation size (`procd.rs:601-616`), which is a shrink, so it is safe.
  - `image_copy` is deleted (STR19).
  - The engineer greps every `vmo_set_content_size` caller and every suite helper that writes and then sizes, and confirms that each is a
    shrink or keeps the size current from creation.
- **The lazy `FileRec` has four makers in place of one.** Each must call `reserve_file_note` first (STR7's room rule) and handle
  NO_MEMORY with nothing made.
- **`is_file_pager` stops being free.** It becomes a flag, and every FILE test that builds a VMO by hand must set it.
- **Host models.** `stream_model.rs`, `vmofamily_model.rs`, `pager_file_model.rs` and `record_bytes.rs` change their reference: every
  VMO has a content size.

**Effect on each open or planned ticket:**

| Ticket | Effect |
|---|---|
| STR6 (writer waits) | None. |
| STR10 (fsd on streams) | Simpler: fsd's FILE VMOs are unchanged, and no fsd code may rely on BAD_STATE "no content size" or on the first size adopting. Should wait for STR18 so it is built on the new shape (section 9). |
| STR11 (old paths go) | Simpler: `mmap`'s length is always the content size. |
| STR13 (locks), STR14 (hold priority) | None. |
| STR15 (explicit maker) | One error and two sentences go (above); a textual merge in `FileRec` and in `vmo_create_maker`'s pre-check. Logic unchanged. |
| STR16 (gap watermark) | None in logic: `held` is FILE-only and FILE VMOs make their `FileRec` at creation. Textual: it reads `v.content` in place of `f.content`, and `is_file_pager` is a flag. |
| STR17 (the client makes its own stream; landed on `epic/streams` at 25ef02cb while this record was written) | No conflict. It keeps the image copy and says its removal is "written as its own ticket from that ruling" (its item 6): that is STR19, which makes the image file's read lender a view of the exact-length child in place of a view of the copy. Under the uniform model a client's `stream_create` on any duplicate it is given never meets the BAD_STATE "no content size". The client ticket's own concerns (who pays for an open, lenders, NO_HOLDERS) are untouched. STR19 waits for it, so the two do not edit memfsd's open path at once. |
| DSC4 (seals) | None: GROW and SHRINK apply to `vmo_set_content_size` as before. |
| DSC5 (memfd) | Simpler (above). |

## 8. Migration path

**A big-bang refactor is not needed.** The change splits along the line the epic already uses:

- **STR18, kernel (Fable review, own PR).**
  - `Vmo.content` and `Vmo.modified_ns`, and the FILE flag.
  - Every creation sets the content (U2).
  - `vmo_create_child` takes unaligned `bytes`.
  - `vmo_set_content_size` has no adoption.
  - The lazy `FileRec` at its four makers.
  - `file_check` split into a read gate and a write gate.
  - `stream_create`'s and `vmo_create_view`'s refusals as U5.
  - SYSCALLS, INVARIANTS (ST1, ST5, ST6), the ABI major.
  - The callers that relied on adoption move in the same PR: memfs keeps every file's content size equal to its length (section 7).
  - Rough size: `kcore/src/aspace.rs` (Vmo, `file_end`, `is_file_pager`, `move_content`, `cut_content`, create paths),
    `kcore/src/aspace/file.rs` (about 40 `file.as_deref` sites, `set_content_size_step`, `new_file`), `ksys/src/{vmo,proc,stream,pager,info,aread}.rs`,
    `kernel/src/vmofam.rs`; host tests in about 15 `kcore`/`ksys` test files (listed in the ticket); the suite's
    `stream_calls_check_their_arguments` and the BAD_STATE cases; `abi_conformance`; `syscall-tests.tsv`. Comparable to STR3.
- **STR19, memfsd and procd (default review).**
  - The image copy goes (section 7).
  - procd's call goes.
  - A suite test: a boot-image file's stream is over a child, and memfsd's job holds no copy.
  - Rough size: `memfsd.rs`, `procd.rs`, one suite test. (The memfs fake moves in STR18.)

**Before STR10 starts:** STR18 has landed. fsd's FILE VMOs are the same under both shapes, but STR10's let-go and size code reads
`content` and the maker, and it should be written against `Vmo.content` and the lazy record, not migrated afterwards. STR10's
`blocked_by` gains STR18.

**Order with STR15 and STR16: STR15 first.** Today the maker is claimed by the first `vmo_set_content_size` of a non-view object, and
the claim needs a `FileRec` (`kernel/src/user/stream.rs:1183-1185`, `claim_maker`; `Vmos::file_claim`, `file.rs:1138-1148`). STR18's
`vmo_set_content_size` makes no record, and STR18's memfs move leaves `attach_stream` with no size call. Landed before STR15, that would
leave memfsd's `/tmp` files, procd's snapshots (`procd.rs:573-577`) and the suite's STR7 tests (`init/src/stream_tests.rs:10-18`) with
no maker, and NO_HOLDERS would never rise. So **STR18 is blocked by STR15**, whose explicit claim makes the record with
`file_rec_ensure`. STR16 may land in either order, and the second to land merges `FileRec`.

**A gap in STR15 found here.** procd (STR12, merged after STR15 was planned) claims implicitly too: it sets a content size and binds
NO_HOLDERS on the same handle (`procd.rs:573-577`, `:725`). STR15's table of callers does not list it, and it must call
`vmo_create_maker`. A note has been added to STR15. If the owner
allows one major for several tickets of the epic (Q1), landing STR15, STR16 and STR18 before the epic merges costs one bump.

## 9. Risks, and questions only the owner can answer

**Risks.**

- **R1.** A caller that relied on "first size adopts" with a growth loses bytes. memfs does today (section 7), so STR18 moves it in
  the same PR. A suite test pins it: a `/tmp` file grown by messages past its first page, then opened for a stream, reads whole. The
  grep in STR18's acceptance covers the rest.
- **R2.** The read gate is widened to kinds no stream has read before: a pager VMO without FILE, a pager-above child, a RESERVE child,
  a LARGE VMO and a DMA VMO.
  Each needs a suite test of a stream read that waits for a page. If one cannot be made right in STR18, it stays refused (NOT_SUPPORTED)
  with its reason in SYSCALLS. It is a property of the memory, not a missing content size.
- **R3.** An unaligned child shows the source's bytes in its last page through a mapping or `vmo_read` (section 3). This is not new in
  kind, since aligned children show whole pages too, but a reader of the new SYSCALLS text may assume otherwise. It must be stated.
- **R4.** The FILE flag replaces a structural fact (a `FileRec` on a pager VMO) with a bit. A FILE test that forgets it would pass while
  testing an ordinary pager VMO. The host model asserts `is_file_pager == FILE` for every VMO it builds.

**Questions for the owner.**

- **Q1. ABI.** By the written rule this is a major bump. STR15 is 28.0, and STR16 also claims "the next major". May the tickets of one
  unmerged epic that change meanings share one major (bumped once, by the first to land), or does each take its own? The tickets follow
  the written rule (one each) unless the owner rules otherwise.
- **Q2. Spec wording.** KERNEL-V1-SPEC's amendment of 2026-12-20, item 1, says "A VMO **may** have a content size ... A VMO without one
  behaves as before."
  - The uniform model can be built **without contradicting** that text. Every VMO has one, so the second sentence describes no VMO.
    Every call it names (`vmo_set_content_size` with RESIZE, the zeros, `object_get_info`) works as written.
  - But the text was written for an optional content size, and under U1 "may" reads as a promise the kernel no longer keeps.
  - **This record does not amend the spec.** If the owner reads item 1 as requiring that a VMO can lack a content size, the uniform
    model needs a one-line amendment ("Every VMO has a content size ... it starts as the bytes the VMO was made with"), which only the
    owner can approve.
  - If the owner reads it as permissive, none is needed. **Recommended reading: permissive, no amendment**, the same reading the owner
    took for STR15's "maker".
- **Q3. Who pays for the file record.** Keep it in every VMO's record charge (recommended; today's rule), or charge it to whoever first
  makes it?
- **Q4. `vmo_create(0)`.** Fuchsia allows a zero-size VMO. Ours refuses it. Under U2 an empty file needs `vmo_create(4096)` and then a
  content size of 0 (two calls). Keep the refusal (recommended: the kernel assumes a VMO has a page, e.g. `vmofam.rs:1646`'s `.max(1)`),
  or allow 0?
- **Q5. `pager_grant` and `pager_revoke`** (section 10): unify their registers and results in the same major as STR18 (recommended), split `pager_revoke` into its own call (a minor, but it keeps a register read by kind), or leave them as they are?

## 10. Calls whose arguments, registers or results depend on the kind of VMO

The coordinator asked for this list (2026-12-21). The owner is holding the small follow-up "`pager_revoke` gets its own call" until
this record lands, so that the ABI is not churned twice.

**The question for each call:**

- What differs by kind?
- Does the uniform model, or the intermediate option, remove the difference?
- Keep it, split it into a call of its own, or unify it?

Each row was checked in `docs/reference/SYSCALLS.md` and the code on `epic/streams`.

| Call | What differs, by kind | Uniform model removes it? | Recommendation |
|---|---|---|---|
| `pager_grant(pager, vmo, offset, length)` | **Result and behaviour.** Trapped VMO (TRAP_DIRTY, STR4): sets per-page bits a leaf per step, may answer TOO_BIG, QUOTA or NO_MEMORY, has no gap rule, **returns bytes granted**. Ordinary grant-limited VMO (STR2): raises a limit, refuses a gap (BAD_STATE), **returns the new limit** (`ksys/src/pager.rs:2621-2631`, `grant_trapped` against `grant_limit`; PR #1356, deviation 2). | **No.** These are two grant models: a limit for growth, and a bit per page for dirtying. They have nothing to do with content size. | **Unify the registers and the unit** (see below). |
| `pager_revoke(pager, vmo, offset[, length])` | **Arguments and result.** Trapped VMO: reads a length from `a3`, takes back unspent grants over the range, **returns bytes taken back**. Ordinary VMO: ignores `a3`, lowers the limit to `offset` (not below the content), **returns the new limit**; memfsd also uses a revoke at `TOP` to read the limit (`pager.rs:2728-2760`; PR #1356, deviation 5, shipped as a minor, 27.6). | **No**, for the same reason. | **Unify** with `pager_grant` (below), not split. |
| `pager_fail_grant` (29) | Already its own call (STR2): it ends grant waits, as `pager_fail` ends content waits. Same shape for both grant models. | — | **Keep.** It is a different event (a grant refused, not a page refused), which is the right reason for a call of its own. |
| `pager_query_dirty` | **Buffer layout.** A FILE VMO's buffer begins with a 16-byte header (content size, `modified_ns`), and `entries` 0 still writes it. Any other pager VMO's has no header (`pager.rs:2217-2240`; STR3, deviation 1). | **It could**: every VMO would have a content size, so every pager VMO could get the header. But a non-FILE pager VMO's content size never moves by a write (U5's write gate refuses its streams), so the header would tell its pager nothing. And `pager_query_dirty` is on `main` (T317): a header for every pager VMO would change a `main` meaning for no gain. | **Keep** as it is. The header answers a question only a FILE VMO raises: how far writes grew the file. |
| `pager_writeback_done` | `a2` (pages left with their payer) can be nonzero only for WRITER_PAYS; for any other VMO it is 0. | — | **Keep.** It is one definition for every kind ("pages the VMO's job could not take back"), which is 0 where no other job pays. That is not a kind rule. |
| `pager_writeback_fail` | Works for every pager VMO, trapped or not. | — | Nothing to do. |
| `vmo_set_content_size` | Kinds without a content size refuse (NOT_SUPPORTED); a read-only child refuses (ACCESS_DENIED); the first size adopts; a FILE VMO's cut is allowed with children. | **Yes**, for "has no content size" and for adoption (U3, U4). The write gate's refusals stay as properties of the memory. A FILE VMO's cut stays FILE's (a pager's own act, spec item 4). | **Unify** (STR18). |
| `stream_create`, `vmo_create_view`, `pager_attach_grants` | BAD_STATE for a VMO with no content size. | **Yes** (U5, U6). | **Unify** (STR18). |
| `vmo_set_size` | ACCESS_DENIED for FILE. | — | **Keep.** It is the same rule as for every VMO not made RESIZABLE (`RESIZABLE` with FILE is INVALID_ARGS), not a FILE rule. |
| `pager_create_vmo` flags | TRAP_DIRTY and WRITER_PAYS need FILE (INVALID_ARGS without); RESIZABLE with FILE is INVALID_ARGS. FILE's `bytes` may be unaligned or 0. | The unaligned `bytes` stops being FILE's alone (U2 gives every creation the exact bytes as content). The flag dependencies stay. | **Keep** the flag rules. They describe the memory: a trap and a payer only make sense for a file whose growth is by content size. |
| `vmo_create_child` | NOT_SUPPORTED for device, DMA and LARGE VMOs and for a SNAPSHOT of a pager's VMO (MM9); read-only from a handle without WRITE; page-aligned length only. | The aligned length goes (U2). The rest stay. | **Keep** the rest: properties of the memory. |
| `vmo_read_async` | Short at the content size for FILE only (`ksys/src/aread.rs:391-401`, `file_room`). | It could clamp every VMO at its content size, but `vmo_read` does not, and a read request is `vmo_read` made asynchronous. | **Keep**: the content size bounds kernel copies only where the size in pages is fictitious (FILE, ST6). |
| `object_get_info` VMO topic | `content_size` is invented (`pages * 4096`) for a VMO with none. | **Yes**. | **Unify** (STR18). |
| `vmo_seal` (DSC4, planned) | NOT_SUPPORTED for pager, device and DMA VMOs (KERNEL-V1-SPEC amendment of 2026-12-20, second). | — | **Keep**: the spec's rule. |

**`pager_grant` and `pager_revoke`: unify, not split.**

The difference here is in the **registers and the unit**, not in what the server means: "allow this range" and "take back this range".
One signature serves both models:

- `pager_grant(pager, vmo, offset, length) -> bytes granted`.
  - For a grant-limited file it raises the limit to `max(limit, offset + length)`, refuses a gap (BAD_STATE) as today, and returns
    `new limit - old limit`.
  - For a trapped file it does what it does today.
- `pager_revoke(pager, vmo, offset, length) -> bytes taken back`. **It always reads `length`.**
  - For a grant-limited file the range must reach the limit (`offset + length >= limit`, INVALID_ARGS otherwise, since a limit cannot
    have a hole). The limit falls to `max(offset, content rounded up)`, and the call returns `old limit - new limit`.
  - For a trapped file it does what it does today.

This is better than a separate call because:

- **No register is read by kind**, and no result changes unit by kind. A server that serves both kinds (memfsd's `/tmp` files are
  grant-limited; fsd's files will be trapped) uses one code path and accounts in bytes either way.
- **The cost to memfsd is real, and it is named here.** memfsd accounts a `/tmp` file by its limit. It stores the limit
  `pager_revoke` returns (`fs.set_grant(node, r.a1)`, `memfsd.rs:738-742`), and it reads the limit by revoking at `TOP`, which changes
  nothing (`memfsd.rs:874-878`). Under one signature, the VMO topic of `object_get_info` reports the limit, which is additive and is
  the honest way to read it. memfsd reads it there, and the revoke-at-`TOP` idiom goes (it was itself a call used for a side answer).
  memfsd can also track the limit from the bytes each call returns, since it makes every grant itself.
- **A separate call would add an ABI entry to keep a kind dependency**: two calls whose choice depends on how the VMO was made. That is
  the "some VMOs work one way" shape the owner objects to.

The cost:

- It changes the meaning of `pager_grant`'s result and `pager_revoke`'s registers for grant-limited files. That is a **major bump**, on
  calls that exist only on `epic/streams` (27.3 and 27.6; `main` is 27.1 and has neither).
- In-tree users: memfsd's grant code (`revoke`, the grant answer) and its fake (`memfs/tests/common/mod.rs`), and the STR2 and STR4
  host and suite tests. The VMO topic gains `limit`.
- **The alternative, also defensible:** give the trapped model its own pair (`pager_grant_pages`, `pager_revoke_pages`), as STR2 gave
  `pager_fail_grant` its own number. Each call then has one meaning, and memfsd is untouched.
  - The old pair would then refuse a trapped VMO. That removes a 27.6 meaning, so it is a major bump too.
  - It is not "a minor". Moving the trapped revoke off `pager_revoke` changes what `pager_revoke` does for a trapped VMO.
  - Its weakness is the one the owner named: which call to use depends on how the VMO was made.
  - The planner prefers unifying. The owner decides (Q5).

**On the ABI churn the owner wants to avoid:**

- The uniform model (STR18) is a major bump.
- Unifying the two calls is a major bump.
- Splitting `pager_revoke` into its own call is also a major bump once the old call stops reading `a3` for a trapped VMO; only a split
  that leaves the old behaviour in place is a minor, and it keeps the kind dependency. If the owner chose the split now and the uniform
  model later, that is two ABI changes.
- **Recommendation: drop the "own call" follow-up and do the unification in the same major as STR18.** Either fold it into STR18 (it
  touches `ksys/src/pager.rs` only, plus memfsd's two call sites) or give it its own small ticket landed before the epic merges, if
  the owner allows one major for several tickets of the epic (Q1).

**Which splits the uniform model makes unnecessary, and which it still wants:**

- It makes unnecessary every call or flag that exists only to give a VMO a content size: the boot-image copy, RESIZE on the image's
  handle, a "content size at child creation" flag, and STR15's "give it a content size first" step.
- It does **not** remove the two grant models, so it neither needs nor forbids the `pager_revoke` split. That question stands on its
  own, and the answer above is "unify", whichever way the content-size question goes.
- It wants **no new split**.

**Does this change the overall recommendation?** No. It adds one: unify `pager_grant` and `pager_revoke` in the same major as STR18
(Q5).

## 11. Recommendation

**Adopt the uniform model**, as STR18 (kernel) and STR19 (memfsd and procd), before STR10 starts.

- **It removes rules.** Five of the six differences listed in section 2 go. "Has a content size or not" stops being a kind. The kinds
  that remain describe the memory, as Fuchsia's do.
- **It does what the owner asked for in the boot-image case,** with no new right, no flag and no "file-like parent". A read-only child
  is made at the file's length and is streamable.
- **It costs about one STR3-sized kernel ticket.** About 24 bytes per VMO are added, set by measurement, and nothing is
  added per event. Every changed meaning is still unmerged, so `main` sees only one relaxation.
- **The intermediate option** needs most of the same refactor and leaves one more kind than today. It is not recommended.
- **Keeping the kinds** would cost the least now, but leaves memfsd's copies (up to the image's size, in memfsd's job), a BAD_STATE
  every new stream user meets, and the RESIZE-means-two-things confusion for every later server (fsd, memfd, procd) to work around.

**If the owner rejects this**, the smallest steps that remove the boot-image copy within the kinds are:

1. **RESIZE on memfsd's image handle, and on its children.** Today a read-only child never has RESIZE, whatever the source had
   (`ksys/src/proc.rs:3604-3612`), and the image handle has no WRITE, so all its children are read-only. So this needs two kernel rules
   changed: the child-rights rule, so that a read-only child keeps RESIZE, and `file_check`, so that it accepts a read-only child for
   `vmo_set_content_size`. It also widens memfsd's authority over the image.
2. Or **content size at child creation, when the parent has one**, plus a content size on the kernel's image (made at boot). That is the
   intermediate option restricted to file-like parents, the special case the owner called weird.

Neither is recommended over the uniform model.
