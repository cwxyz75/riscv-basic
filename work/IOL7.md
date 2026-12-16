---
id: IOL7
kind: slice
title: "memfsd's ceilings are tmpfs's: half of RAM, no node count of its own"
area: fs
horizon: long
complexity: M
change_risk: M
epic: io-limits
blocked_by: [LLIM1, QDEF1, IOL2]
refs: [IOL0, OD406, OD410, S4-SPEC, OD191, OD197, T294, OD394]
---

## Today

- `memfs/src/lib.rs:151-158` `Limits::default`: `max_nodes` 8192, `max_bytes` 8 MiB, `max_file` 4 MiB, `max_meta` 2 MiB. memfsd uses it.
- `memfs/src/lib.rs:205-207,396-398` `OWNER_SPARE` 1024: the owner table's capacity is `max_nodes + OWNER_SPARE`.
- memfsd's file data is in 16 KiB chunks in its heap (S4-SPEC 7, l.205: "16 MiB cap"); its heap's ceiling is LLIM1's (libc-limits) and its
  job's limits are QDEF1's (quota-defaults: no limits of its own), and its pool's `file_bytes` (`init/src/bin/memfsd.rs:26-33`, 8 MiB) is
  QDEF1's too. **This ticket owns `memfs::Limits` as memfsd sets them, and the owner table**; QDEF1 owns memfsd's job and pool.
- **Scans that lifting `max_nodes` would make unbounded** (scan review, 2026-12-16):
  - `owner_release` (`memfs/src/lib.rs:419-475`) walks every node slot (`:440`) to give a dying owner's files to its heir, with a
    binary search up the owner chain for each node, every time an account's last connection closes. `owners.remove(i)` (`:462`)
    also shifts the table.
  - `query` (`:1284-1350`) visits every node slot, walks up the parents of each match and sorts all matches, for every page of 1000.
    memfs has no index structure: `indexes` maps a name to its type only.
  - memfsd serves no `QUERY` or `MAKE_INDEX` today, so the query scan is reached by the host tests and the doofs differential alone.
    It is fixed all the same: the library is a server's, and IOL2 gives doofs a budget that memfs must match.

## Solution

1. Linux's tmpfs defaults: `size` is half of RAM, `nr_inodes` half of RAM's pages. Add `memfs::Limits::for_ram(ram_pages: u64) -> Limits`:
   `max_bytes` = `max_file` = `ram_pages * 4096 / 2`, `max_nodes` = `ram_pages / 2`, `max_meta` = `ram_pages * 4096 / 2` (names and overhead
   are memory of the same heap; the heap and the job refuse first if the data has used it). `Limits::default()` stays for host tests.
2. memfsd at start reads the machine's RAM pages from KLIM9's MACHINE topic (`rt::sys::machine()`'s `MachineInfo::ram_pages`, KLIM9 section 4) and uses
   `Limits::for_ram`.
3. **The owner table grows, and an owner knows its files.**
   - `owners` becomes a `BTreeMap<OwnerId, Owner>` (inserts on `owner_open` and removals on death are O(log n), with no shifting;
     a growth the heap refuses is `NoMemory`, step 4; `Quota` stays only for the `Limits` figures). Delete `OWNER_SPARE` and
     `owner_cap`. A living owner is still bounded by connections (OD198), which the accounts bound.
   - **Per-owner node lists.** `Node` gains `owner_prev` and `owner_next` (`NodeId`, `NO_NODE` for none), and `Owner` gains
     `first: NodeId`, making an intrusive doubly linked list of the nodes charged to the owner. It is kept in the three places a
     node's `owner` is set or ends:
     - `insert` (link at the actor's head);
     - the node's free in `release` (unlink);
     - `owner_release` (below).
     Lookups and the lists live in memfsd's heap like the nodes. The 16 bytes a node are part of the node's record and are counted in
     its cost (`NODE_OVERHEAD` grows by 16).
   - **`owner_release` walks only the dying owners' lists.** For each owner on the way from the dying one up to (not including) the
     heir, it walks that owner's list, sets each node's `owner` to the heir and splices the whole list onto the heir's head (O(1) once
     walked). Then the owner is removed from the map. The cost is the dying owners' own files, whose charge moves anyway. The binary
     search up the chain per node goes: a node on owner X's list belongs to X.
4. **Query by index sets** (with IOL2's budget).
   - memfs gains `index_sets: BTreeMap<Vec<u8>, BTreeSet<(Vec<u8>, NodeId)>>`, one set of `(key, node)` per user index, plus three
     fixed sets for the built-ins `name`, `size` and `mtime`.
   - The sets are kept where the values change:
     - `attr_set` and `attr_remove` (the old key out, the new in, when the attribute is indexed and of the index's type);
     - `make_index` (back-fill from the nodes, one call's work as doofs's);
     - node free (every key of the node out, from its attributes and the three built-ins);
     - `rename` (name);
     - every store of a node's size or `mtime` (the six `mtime = now` sites, `memfs/src/lib.rs:678,736,820,825,952,982`, and the
       length changes beside them). These go through one helper, `touch(id, new_len, now)`, which moves the node's built-in entries,
       one remove and one insert each, O(log n).
   - An entry's bytes (`key.len() + 8 + INDEX_ENTRY_OVERHEAD`, 32) are charged to the node's `attr_cost` and to `max_meta`, as doofs's
     entries are. A built-in entry is part of `NODE_OVERHEAD`. The sets' nodes come from the heap as a directory's `BTreeMap` entries and
     the attribute maps already do. They are bounded by `max_meta`, which is checked before the insert, as for an attribute.
   - `query` becomes a range of the set from `max(lo or eq, after)`. It checks `path_below(id, dir)` for each entry and stops at
     `max` hits or at IOL2's `QUERY_BUDGET` of entries examined plus parent steps, answering a resume cursor as doofs does. The sort
     goes.
   - **The old scan stays as the oracle.** Today's whole-node scan moves, unchanged, to `query_by_scan`, behind
     `cfg(any(test, feature = "model"))`. `memfs/tests/model.rs` checks, after random operations, that `query` paged to the end equals
     `query_by_scan`. The index sets are thereby tested against an independent reading of the nodes, and the doofs differential keeps
     comparing doofs with memfs.

5. **A heap refusal is `NO_MEMORY`, not `Quota`** (OD409 (7), SV1). File data already grows with `try_reserve_exact`
   (`memfs/src/store.rs:69,99-107,260`), but `memfs/src/lib.rs:289` maps `StoreError::NoMemory` to `Error::Quota`. Add
   `memfs::Error::NoMemory`, map `StoreError::NoMemory` to it, and have memfsd (`init/src/bin/memfsd.rs`'s status mapping beside `:186`)
   answer the kernel's `NO_MEMORY` status for it (the C library gives `ENOMEM`); doofs, which re-exports memfs's `Error`, answers the same
   if it ever meets it. `Quota` (and `NoSpace` on a volume) stay for the `Limits` figures alone. LLIM1 makes the heap's growth fallible,
   so nothing new aborts. When OD394 moves memfsd's data into VMOs,
   the same ceilings apply to those pages.

## Acceptance check (written first)

- Host (run once): `memfs/tests/model.rs`: `Limits::for_ram(262_144)` (1 GiB) gives 512 MiB, 512 MiB per file and 131,072 nodes; a memfs
  with `max_nodes` 100 opens 2000 owners (accounts) without a refusal; a `Store` whose allocation fails answers `Error::NoMemory`, not `Quota`. Fails today (no function; the owner table is capped at 1124).
- **Step counts at two sizes** (host, written first, as KLIM12's were; each fails today). memfs counts the nodes it visits in
  `owner_release` and the entries and parent steps it visits in `query`, with a `steps()` counter behind
  `cfg(any(test, feature = "model"))`.
  - With 1,000 and with 100,000 nodes owned by the root owner, the release of an account that owns 1 file visits 1 node, and that
    file belongs to the heir afterwards.
  - With 100,000 nodes and 10 tagged ones below `dir`, a query visits about 10 entries, and the same at 1,000 nodes.
  - With 20,000 tagged nodes outside `dir`, one call stops at `QUERY_BUDGET` with a resume cursor.
  - `query` paged to the end equals `query_by_scan` on 200 random operation sequences.
- Suite on the default test machine (256 MiB, `OS_RAM` in `scripts/os_boot_test.py:1505`; `/tmp` may then hold 128 MiB and 32,768 nodes):
  a 32 MiB file is written to `/tmp` and read back, and 20,000 empty files are made in `/tmp` and removed. Fails today: `Quota` at 4 MiB of file and at 8192 nodes.

## Tests and docs in the same PR

The suite's memfsd quota tests that pin 8192 nodes or 8 MiB (`grep -n "8192\|8 \* 1024 \* 1024" init/src/bin/suite.rs` near the
`memfsd_` tests: they start memfsd with explicit `Limits` or move to the new figures); `docs/reference/TEST-TOOLS.md` for the suite test.
S4-SPEC 7 is amended by OD410.

## Review and gates

Default review. No lock census. 450-700 lines (the owner lists and the index sets with their oracle about 350).
