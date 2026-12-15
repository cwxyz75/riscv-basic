---
id: IOL2
kind: slice
title: "doofs format 2 and memfs without counts: link targets and 4 KiB attribute values in parts, u32 index numbers and no index count, depth bounded by the volume, a volume's ceilings from the volume"
area: fs
horizon: long
complexity: H
change_risk: M
epic: io-limits
blocked_by: [IOL1]
refs: [IOL0, OD406, OD410, FS-SPEC, T115, T117, OD212]
---

## Today

- **Link targets.** One record `04 id` (`doofs/src/lib.rs:10,548,605,644`) whose value is bounded by `fsfmt::MAX_VALUE` 1100
  (`fsfmt/src/lib.rs:34`, checked at `fsfmt/src/tree.rs:136`): IOL1's 4095-byte target does not fit. fsck reads one record per link and
  compares its length with the inode's size (`doofs/src/fsck.rs:52-53,135-151`).
- **Attribute values.** `MAX_ATTR_VALUE` 1024 (`memfs/src/lib.rs:67,1180`; `doofs/src/attrs.rs:15,180`); doofs keeps one record
  `08 id name -> type, value` (`attrs.rs:90-95,170-175,204-206`), also bounded by `MAX_VALUE`. fsck reads it at `fsck.rs:64`.
- **Indexes.** At most `MAX_INDEXES` 16 (`memfs/src/lib.rs:69,1238`; `doofs/src/attrs.rs:16,301`), and doofs numbers them in one byte: the
  definition `09 name -> [type, number:u8]` (`attrs.rs:97-101,134-167`), the number `FIRST_USER + defs.len() as u8` (`attrs.rs:327`),
  the entry key `0a number:u8 esc(key) id` (`attrs.rs:83-88`); fsck `fsck.rs:67-70,221-241`.
- **Depth.** `doofs/src/lib.rs:48` `MAX_DEPTH` 4096: the parent walks (`:510` in `depth_below`, `:788` in `is_within`, `attrs.rs:346` in
  `path_below`) call a chain longer than 4096 corrupt, so a legal tree 4097 deep (reachable through directory handles today, directly
  after IOL1) fails.
- **A volume's ceilings.** `init/src/bin/fsd.rs:1948-1956` `limits_for`: `max_nodes` 1 << 20 and `max_meta` 64 MiB whatever the volume's
  size (a 1 TiB volume holds at most a million nodes).
- FS-SPEC 3 (l.43), 9.1 (l.184 "at most 1024 bytes", l.190 "at most 16", l.203 "1 to 1024 bytes") and 12 (l.265), amended by OD410.

## Solution

1. **Format version 2.** `fsfmt/src/superblock.rs:10` `VERSION` 2. A version-1 volume fails the mount closed, as any other version does
   (`:97`). Test volumes are made by `mkfs-doofs` per run (`scripts/s4e_shell_test.py:100`, the suite's `DiskRig` formats in the guest),
   so nothing is migrated.
2. **Link targets in parts.** Key `04 id part:u8`, parts numbered from 0, each value at most `PART` = 1024 bytes, every part but the last
   exactly `PART` bytes (a 4095-byte target is four parts). Written in `insert`'s transaction (`doofs/src/lib.rs:604`), deleted in `reap`
   (`:644`) by deleting the parts found by a range scan of `[04 id, 04 (id+1))`, read in `read_link` (`:546`) by that range scan and
   concatenated. One helper pair, `put_parts(prefix, bytes)` and `get_parts(prefix) -> Option<Vec<u8>>`, serves both this and step 3.
3. **Attribute values of 4 KiB** (owner, 2026-12-15). `MAX_ATTR_VALUE` = 4096 in memfs (doofs imports it). In doofs the record
   `08 id name` keeps `[type] ++ first part` (at most `PART` bytes of value), so `attr_list`'s range scan over `08 id` is unchanged; the
   rest of the value goes in `0c id name 00 part:u8` records (`K_ATTRMORE` = 12, parts 1, 2, 3; a name has no NUL byte, so `name 00` is
   prefix-free between names). `attr_set` writes the first record and the parts, deleting the old value's parts first, in its one
   transaction; `attr_get` reads `08` then the `0c id name 00` range; `drop_attrs` and `attr_remove` delete the `0c` records with the
   `08` one. Charging is unchanged (`name.len() + value.len() + ATTR_OVERHEAD` against the metadata quota). The wire already carries a
   4 KiB value in one message (`ATTR_SET` and `ATTR_GET` payloads are under `MAX_IO`). `MAX_INDEX_VALUE` stays 255: a value over it on an
   indexed name is `TooBig` as today.
4. **Index numbers are `u32`** (big-endian, so entries still sort by index then key): the definition value is `[type, number:u32]`
   (5 bytes), the entry key `0a number:u32 esc(key) id` (worst case 1 + 4 + 512 + 2 + 8 = 527 bytes, under `MAX_KEY` 600: a host test
   asserts the worst case fits). The built-ins stay 0, 1, 2 (now u32); `FIRST_USER` 3; a new index takes `FIRST_USER + number of
   definitions` (no `DropIndex` exists, so a number is never reused; T115 (3) says so). `MAX_INDEXES` is deleted in memfs and doofs; what
   bounds indexes is the metadata quota each already pays (`name.len() + INDEX_OVERHEAD`, `memfs/src/lib.rs:1252`, `attrs.rs:321`),
   refused with `Quota` as today. A back-fill stays one call's work over the volume (T117 (10) unchanged).
5. **Depth bounded by the volume.** Delete `MAX_DEPTH`. A parent walk gives up as `Corrupt` after `counters.nodes + 1` steps (more steps
   than live nodes is a cycle on any volume). memfs's walks are over a live arena and need no bound (they have none).
6. **A volume's ceilings are the volume's.** Move `limits_for` into doofs as the free function `doofs::limits_for_volume(blocks: u64) ->
   Limits` (`Limits` is memfs's type, re-exported; an inherent impl on it from doofs would not compile): `max_nodes` `usize::MAX`, `max_bytes`, `max_file` and `max_meta` the volume's bytes (metadata lives in the same blocks; the
   B+tree's `NO_SPACE` is the real bound). `fsd` calls it. The accounts' `file_bytes` are unchanged.
7. **fsck** (`doofs/src/fsck.rs`): link-target and attribute parts numbered from 0 (attribute parts from 1) with no gap, every part but
   the last exactly `PART` bytes, a link's total equal to its inode's size, the text passing `check_link_target`'s rule, an attribute's
   total at most `MAX_ATTR_VALUE`, no `0c` record without its `08` record; definitions of 5 bytes; entries with a 4-byte number. New
   findings: "symlink {id}: its target's parts are not whole", "attribute {name} of {id}: its parts are not whole".

## Acceptance check (written first)

All host tests, run once by the engineer (the gate builds them, OD405):
- `doofs/tests/differential.rs`: the target generator adds targets of 1023, 1024, 1025, 2048 and 4095 bytes (built from valid
  components); attribute values of 1024, 1025, 3000 and 4096 bytes (4097 is `TooBig` on both); the operation mix makes 20 user indexes
  and queries each. memfs and doofs agree. Fails today: doofs refuses values over 1100 bytes, both refuse attributes over 1024, the
  17th index is `Quota`.
- `doofs/tests/crash.rs`: a 4095-byte link, a 4096-byte attribute replaced by a 10-byte one, and 20 indexes survive a remount at every
  power-cut point of the existing loop, and fsck is clean.
- `doofs/tests/fsck.rs`: a volume with a target part or an attribute part deleted by hand, or one added, is reported.
  `doofs/tests/corruption.rs`: a parent cycle is still reported as corrupt.
- `doofs/tests/review.rs` (or a new `doofs/tests/depth.rs`): a directory chain 5000 deep; `is_within`, `depth_below` and a query from the
  top find the bottom. Fails today at 4096.
- `doofs::limits_for_volume(1 << 28)` has `max_nodes` `usize::MAX` and `max_meta` equal to the volume's bytes (`doofs/tests/space.rs`). Fails
  today (no such function).
- `memfs/tests/attrs.rs`: a 4096-byte value sets and reads back, 4097 is `TooBig`; 20 indexes are made.

## Tests and docs in the same PR

`fsfmt/tests/*` that build a version-1 superblock by hand (`grep -rn VERSION fsfmt/tests`); `doofs/tests/fsck.rs` for the new record
shapes; `docs/reference/TEST-TOOLS.md` doofs rows (the differential's target and value lengths, the index count). No SYSCALLS or
INVARIANTS change (the FI rows are about slots and reachability, not key shapes).

## Review and gates

Default review (user mode, host-tested, the differential is the oracle). No lock census. 650-950 lines.
