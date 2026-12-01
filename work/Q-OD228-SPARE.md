---
id: Q-OD228-SPARE
kind: decision
title: OD228's promise per leaf is a share of a frame; what bounds the reserve when others take a promised frame's spare objects
area: kernel
horizon: near
---

Found by the Fable review of #699 (the fix of `epic/allocator-leaf`'s red smoke). OD228 promises each index leaf its amortised share of the heap's
frames (`kcore::pagemap::PROMISE_LEAF_BYTES`, about 745 bytes of a 4096-byte frame). A promised build that needs a new slab frame pays one whole
frame from the promise, and the spare objects of that frame are free heap memory: an ordinary allocation of the same size class (a RESERVE
VMO's leaf at `vmo_commit`, a leaf above the floor, a map chunk) takes them with no charge. On a full machine, a workload that alternates
promised builds with such allocations makes each promised build cost about a frame against 0.18 promised; since #699 the difference is drawn
from the class-N reserve (the build is not refused, the frame taken as class N), and `rebalance` cannot repay it while the commit is full. A
large enough VMO (16,384 leaves for 4 GiB) outruns the reserve, and then the build, and the scheduler's class-N takes, are refused.

The choice is the owner's, because each option has a cost the spec does not settle:
- (a) Promise a whole frame per leaf (and per map chunk): exact whatever takes the spare objects, at about 1.6 % of every ordinary VMO's size
  in commit (one frame per 64 pages) held until its leaves are built.
- (b) Keep promised frames' spare objects for promised builds (a slab, or a per-class pool, of their own): exact at the amortised cost, a larger
  change to the heap.
- (c) Accept the bound of the class-N reserve and say so in INVARIANTS J1 and SYSCALLS (`vmo_create`: "never refused" while the reserve lasts).

Until then the behaviour is (c) in fact; the documents say the build is never refused.

Source: #699 review (finding 2 and its re-review A); OD228.
