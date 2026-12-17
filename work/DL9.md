---
id: DL9
kind: slice
title: "The epic's acceptance: a dynamically linked binary built before a deliberate change to a server protocol it never sees keeps running after it; N instances share their images; D21 and the epic close"
area: libc
horizon: long
complexity: M
change_risk: L
epic: dynlink
blocked_by: [DL7, DL8]
refs: [DL0, DL1, DL8, OD423, OD128, D21, FZ1]
---

**Why.** This is DL1's original acceptance check: "a dynamically linked program that keeps running across a change of a server protocol
it does not know about". It is what makes `libos.so` the program-facing boundary that FZ1 freezes (OD128, OD423).

## The change

1. **The protocol-change test.** A suite test with a test-only build:
   - Build a small dynamic program (`dyncat`: open a file, read it, print it) against the current `libos.so`.
   - Keep its binary as a fixture in the boot image, built once and stored, not rebuilt by the test.
   - Build a second `memfsd` and `libos.so` pair in which the file protocol's `READ` request is changed incompatibly: say, renumbered, with a field moved. Both sides change, as they would in a real protocol change.
   - Boot with the changed pair, run the stored `dyncat`, and it prints the file.
   - **Negative control:** a **static** build of `dyncat`, from before the change, fails against the changed `memfsd`. That shows the test would catch a leak.
   - Building the variant pair is a feature on `memfsd` and `libos` (`proto-variant`), used only by this test's build. It is not in the normal image.
2. **The sharing measurement.**
   - `N_instances_share_their_images`: 20 instances of one program and of a program using `libos.so`.
   - Through `object_get_info`, the text and rodata of the program and of `libos.so` are the same VMOs in all 20, and the job's charge for instances 2-20 is their private pages only.
   - Record the numbers in the PR, alongside D21's original measurement.
3. **Close.** `work.py done` for D21, DL0-DL9, in the epic's closing commit. FZ1's `blocked_by` loses DL0.

## Acceptance

- Both tests pass at the epic's smoke, run by CI.
- The negative control fails as it should, without the feature switch.
