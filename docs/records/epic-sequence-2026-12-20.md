# The order of the epics, 2026-12-20

The owner let the planner place the IPC and libc rationalization's epics and change the planned ones (OD433). This replaces
`epic-sequence-2026-12-17.md` from `falloc-core` on. Epics still run one after another.

| # | Epic | Items | Why here |
|---|---|---|---|
| 1 | `falloc-core` | FA1-FA5 | as planned; everything after it writes new daemon code on fallible types |
| 2 | `streams` | STR0-STR13 | replaces the data paths of fsd, memfsd, `rt` and libc before `falloc` converts them |
| 3 | `descriptors` | DSC0-DSC5 | a file's record is its stream; sockets need the bundle |
| 4 | `ipc-kernel` | IPK0-IPK5 | the kernel half of sockets, in an epic of its own so that its gate runs before anything stands on it |
| 5 | `sockets` | SKT0-SKT9 | the first user of 4, at once, so a flaw in the new calls shows while they are fresh |
| 6 | `falloc` | FA0, FA6-FA13 | converts fsd, memfsd and the network in their final shape |
| 7 | `signals` | SGN0-SGN12, DL5 | the process server is written on `falloc`; the thread block is laid out once, for signals and TLS |
| 8 | `dynlink` | DL0, DL1, DL4, DL6-DL9 | `libos.so` gives a versioned surface to libc and `rt` when nothing under it is about to move |
| 9 | the freeze | FZ1 | certifies the calls that all of these use |

**The rules behind the order**, kept from 2026-12-17: delete before converting; one build restructuring at a time; `rt`'s and libc's
surfaces settle before they are wrapped.

**The cost.** The daemons' low-memory work (`falloc`) starts four epics later than planned. Until then fsd, memfsd and `netd` can still
abort when memory runs out, except in the code the new epics write.

**How the order is held.** The first tickets of each epic are blocked by the umbrella of the one before it. No `blocked_by` points at a later epic.

**Spec permission** is per epic (OD387): each umbrella lists the sections it amends, and the owner's approval of that umbrella is the
permission for those.

**The three questions** this planning raised were answered by the owner the same day: OD434 (local sockets), OD435 (what a program may see and signal), OD436 (the escape key).
