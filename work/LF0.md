---
id: LF0
kind: slice
title: "The libc-falloc epic (umbrella): no C call ends the process because an allocation was refused; libc and its ten crates link no alloc"
area: libc
horizon: long
complexity: H
change_risk: M
epic: libc-falloc
blocked_by: []
refs: [OD422, OD522, OD523, OD524, OD525, OD526, DL8]
---

**Purpose.** The C library (`libc/`, which is inside `libos.so`) and `cfmt`, `fdtable`, `fdbundle`, `mapcore`, `pathres`, `pregex`,
`resolve`, `unixshim`, `waitcore` and `dns` still link `alloc`, so many C calls end the process (exit 101) when the heap refuses. This
epic converts them, about 400 sites, and enforces it by structure (the OD422 mechanism). The plan is `docs/records/libc-falloc-plan.md`.

**The owner's decision (2027-01-02):** the full conversion is approved, so that no C call ends the process because an allocation was
refused, as an epic to go after `dynamic`. It answers D43 (on `epic/dynlink` and `epic/dynamic`, not yet on `main` when this was
filed) with its second answer: convert. Close D43 once `main` has it (LF8 at the latest).

**Decided.** The epic runs before the freeze, all of it (OD522). The heap hook is in a test build of `libos.so` only (OD523). No release
build of `libos.so` holds a strictly-test hidden symbol (OD524, LF9). libc may have a reference counted shared pointer (OD525) and may
abort during startup (OD526). No question is open.

**When.** Cut `epic/libc-falloc` when `dynamic` is in `main`: everything that edits `libc/src` waits for it (the items are blocked
by DL8). The epic that closes DL8 has to drop DL8 from their `blocked_by`.

## Tickets

| Ticket | Slice | What | Blocked by |
|---|---|---|---|
| LF1 | A | The checks: test build, heap hook, sweep, enforcement root, not-yet list | DL8 |
| LF2 | B | The shared pointer and the `Arc` swap | LF1, DL8 |
| LF3 | C | `cfmt` without a heap | LF1, DL8 |
| LF4 | D | The other nine crates | LF1, DL8 |
| LF5 | E | Descriptors and files | LF2, LF4, DL8 |
| LF6 | F | Processes (Fable review, own PR) | LF2, LF4, DL8 |
| LF7 | G | poll, sockets, AF_UNIX | LF2, LF4, DL8 |
| LF8 | H | Closing | LF1-LF7, LF9, DL8 |
| LF9 | - | Strictly-test hidden symbols out of the release `libos.so`, into the test build | LF1, LF5, LF6, LF7, DL8 |

**Order.** LF1; then LF2, LF3 and LF4 together; then LF5, LF6 and LF7; then LF9; then LF8. At most three engineers; about seven PRs (LF1; LF2;
LF3 with LF4 if they finish together; LF5 with LF7; LF6; LF9; LF8).

**The `os` crate.** Nothing is required. One recommended change, in LF5: `Dir::next_entry` returns
`Result<Option<DirEntry>>` before `LIBOS_1` is released.

**Done when** both not-yet lists are empty and removed, the dependency check passes strictly with `oslibc` as a root, `oomsweep`
passes with an empty list, and the port oracles of LF8 match the host.
