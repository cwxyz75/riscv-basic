---
id: FA6
kind: slice
title: "memfs and memfsd: every mutating operation reserves its worst case before it changes anything, rename and insert reorder, release paths never allocate, listings are built straight into a reserved reply"
area: fs
horizon: long
complexity: M
change_risk: M
epic: falloc
blocked_by: [FA5, SKT0]
refs: [FA0, FA1, FA4, FA5, OD422, T379, D20]
---

## Today (research of 2026-12-17)

**memfs** (`memfs/src/lib.rs`, `store.rs`) backs memfsd (`memfs::Fs<PagedStore<SysVmos>>`, memfsd.rs:125). Its structures:
- `nodes: Vec<Option<Node>>` with a `free: Vec<NodeId>` list (:271-272);
- a directory is `Data::Dir(BTreeMap<Vec<u8>, NodeId>)` (:233);
- each node keeps its `name: Vec<u8>` (:254) and `attrs: BTreeMap<Vec<u8>, (AttrType, Vec<u8>)>` (:258);
- `indexes: BTreeMap<Vec<u8>, AttrType>`, which holds definitions only (:279);
- `owners: Vec<(OwnerId, Owner)>` (:281);
- file data in `Store`, already fallible (`Blob::resize` uses `try_reserve`; `PagedStore` uses VMOs).

The problems, per operation:
- **insert** (create, mkdir, image file, symlink; :621-683): `name.to_vec()` (:659) and `nodes.try_reserve(1)` run, `live` and `meta`
  are bumped (:674-675), and **then** comes the infallible `m.insert(name.to_vec(), id)` (:680). A refusal there leaves a placed node
  and changed counters. The worst case is two copies of the name (≤ 255 bytes), one map slot, and the symlink target (≤ 1024).
- **rename** (:749-835): **destructive steps come first.** The target is removed and collected (:811-817) and the source entry removed
  (:821-822). Only then come the infallible `m.insert(to_name.to_vec(), src)` (:827) and `moved.name = to_name.to_vec()` (:833). A
  refusal there loses the file. The worst case is two copies of `to_name` plus one map slot. Attributes live in the node, and there are
  no index entries, so rename moves nothing else.
- **collect** (:866, on release, unlink and rename) does `vec![id]` (:867) and `free.push(id)` (:894), both infallible, on the close
  path.
- **attr_set** (:1172) does an infallible `insert(name.to_vec(), (ty, value.to_vec()))`. The worst case is 255 + 1024 bytes
  (`MAX_ATTR_VALUE`) plus a map slot.
- **make_index** (:1233) bumps `meta` (:1253) before `indexes.insert` (:1254): the wrong order.
- **owner_open** (:377): already `try_reserve`.

**memfsd's READDIR** (memfsd.rs:486-512):
- `read_dir(node, cookie, 128)` returns a `Box<dyn Iterator>`, an `out` `Vec` and up to 128 `name.clone()`s;
- the result is collected into `Vec<DirEntry>`, then encoded, then copied again in `encode_reply`.
- memfsd does not serve ATTR_LIST or QUERY.

**Startup:** `build_tree`, including `read_dir(usize::MAX)` (:960-1030), and the `HOME_SRC` `to_vec`, run before memfsd serves anyone.

**The model:** `memfs/tests/model.rs:295` is a path-keyed `BTreeMap` with a hand-rolled random walk over create, unlink, write, read,
set_size and list. It does **not** cover rename or attributes, which have unit tests in `memfs/tests/rename.rs` and `attrs.rs`.
`doofs/tests/differential.rs` uses memfs as doofs's oracle.

## The change

1. **Types:**
   - `nodes: FVec<Option<Node>>`, `free: FVec<NodeId>`;
   - directories `FMap<FVec<u8>, NodeId>`, looked up by `&[u8]` (FA1's owned keys);
   - `name: FVec<u8>`, `attrs: FMap<FVec<u8>, (AttrType, FVec<u8>)>`, `indexes: FMap<FVec<u8>, AttrType>`, `owners: FVec`.
2. **Reserve, then mutate.** Each operation starts with a `reserve` step that makes every allocation it can need (from the bounds
   under *Today*) and returns NO_MEMORY before anything changes. The step after allocates nothing:
   - **insert:** reserve the node slot (or take a free one), the map slot, and both name copies, built as `FVec`s up front and moved
     in. Then place the node, bump the counters and insert.
   - **rename:** reserve the destination map slot and the new name `FVec` first. Then remove the target, remove the source entry,
     insert and swap the name in. None of those steps can fail now.
   - **attr_set:** build the name and value `FVec`s and reserve the map slot, then insert, then update the cost.
   - **make_index:** reserve the map slot and the name, insert, then add the cost.
3. **Release paths never allocate.**
   - Keep `free`'s capacity ≥ `nodes.len()`: when `insert` grows `nodes`, it reserves one more in `free` in the same reserve step. Then
     `collect`'s push cannot fail.
   - Replace `collect`'s `vec![id]` work stack with a walk that needs no stack. A dying directory is empty by the time unlink or
     rename collects it, which both already enforce. Turn the "defence in depth" case into a `debug_assert!` and a counted, logged
     leak rather than an allocation.
4. **Reads build their reply straight into the reply buffer.** `read_dir` becomes a visitor (`for_each_entry(node, after, |name, id|
   -> Continue)`) that holds no `Box<dyn Iterator>`. memfsd reserves one buffer of `REPLY_HEADER + dir_page` (≤ `MAX_MESSAGE`) and
   appends each entry with `push_entry` until the next does not fit. That is one allocation per reply.
5. **`split_path`** uses FA4's fixed-array form.
6. **memfsd's startup** (`build_tree`, `HOME_SRC`) uses `or_abort`. Its request paths are fully fallible.
7. **Store errors** map to the same `NoMemory`.

## Acceptance

- **Extend `memfs/tests/model.rs`** with rename (same directory, cross-directory, replace), attribute set and remove, and make_index,
  against the model.
- **A `failalloc` sweep for every mutating operation:**
  - at each allocation point the operation answers NO_MEMORY, and the tree equals the model's state before;
  - a run in child-process mode shows no abort, so no infallible allocation is left.
  - **Mutation checks:**
    - an insert that bumps `live` before its reserve;
    - a rename that removes the source before reserving, caught as a lost file;
    - a `collect` that pushes without the reserved capacity, caught as an abort in the child.
- `doofs/tests/differential.rs` still passes against the converted memfs.
- **Suite:** `a_server_out_of_memory_refuses_and_lives` (memfsd) keeps passing. Add `memfsd_renames_under_memory_pressure_lose_nothing`:
  memfsd in a capped job, renames and creates until refused, every file still listed afterwards.
- memfs and memfsd leave the not-yet list.

**2026-12-20 (OD433).** Runs after `streams` and `sockets`. By then the request match is in `fileserver` (STR8), already on `falloc`; data goes through streams, so `Store` and the READ, WRITE and APPEND arms are gone; nodes have a socket kind (SKT6) and lock tables (STR13). What is left here is `memfs` itself: insert, rename, attributes, the release paths and the listings. Read "Today" again against the code before starting.
