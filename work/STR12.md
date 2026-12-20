---
id: STR12
kind: slice
title: "procd renders each /proc file once, at open, into a small VMO behind a read-only stream, so a reader sees one moment"
area: session
horizon: long
complexity: L
change_risk: L
epic: streams
blocked_by: [STR9]
refs: [STR0, OD394, T131, USER-VIEW-SPEC]
---

## Today

`render` runs again for STAT, FSTAT, GETSIZE and every READ (`init/src/bin/procd.rs:701-760`), so a file read in two pieces can mix two renderings. `meminfo` parks the
request until memd answers (`reads_meminfo`, :143), for READ, GETSIZE, FSTAT and STAT.

## The change

1. OPEN of a file renders it, makes a VMO of that size, writes it, sets the content size, makes a READ stream from a view (STR7) and replies with it. procd keeps its own handle and binds NO_HOLDERS: that is when the VMO goes and its charge returns.
   `meminfo`'s OPEN parks as its READ does now: add OPEN to `reads_meminfo`, and take the others out.
2. FSTAT answers the snapshot's size. STAT by path answers size 0 and renders nothing, as Linux does.
3. Charge the connection's account the rendered bytes, so a client that opens many files meets its own limit.
4. Delete the READ and GETSIZE arms.

## Acceptance

- **Suite:** `a_proc_file_read_a_byte_at_a_time_is_one_rendering` (a process starts between two reads), `stat_of_proc_renders_nothing` (a render counter),
  `many_open_proc_files_meet_the_openers_account`.
- `ps`, `free` and `nproc` print as before in the shell test. Default review.
