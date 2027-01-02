---
id: DL9
kind: slice
title: "The epic's acceptance: a dynamically linked binary built before a deliberate change to a server protocol it never sees keeps running after it; N instances share their images; D21 and the epic close"
area: libc
horizon: long
complexity: M
change_risk: L
epic: dynamic
blocked_by: [DL8]
refs: [DL0, DL1, DL8, OD423, OD128, D21, FZ1, OD454]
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
   - By the charges, as in DL4 (each start has a File of its own, so koids differ): the job's charge for instances 2-20 is their private pages only, and the charge of the owners of the program's and `libos.so`'s file VMOs does not rise after the first.
   - Record the numbers in the PR, alongside D21's original measurement (1,655 kB a child, 95 children on 256 MiB, 2026-12-16; and work/DL4.md, slice F).
3. **Close.** `work.py done` for DL0-DL9 (D21 was closed by DL4, 2027-01-01), in the epic's closing commit. FZ1's `blocked_by` loses DL0.

## Acceptance

- Both tests pass at the epic's smoke, run by CI.
- The negative control fails as it should, without the feature switch.

## The epic split and the slices (2027-01-02, `docs/records/dl8-plan.md`)

DL9 is in the epic **`dynamic`** with DL8; DL0 (the `dynlink` umbrella) still needs both. Slice 9B (the sharing measurement) needs only DL1; 9A (the
protocol-change test) needs 8D (`work/DL8.md`).

**9A built (OD534).** The test is `a_stored_program_survives_a_changed_file_protocol`.

**2027-01-02 (9B on the combined branch).** `n_instances_share_their_images` failed at 256M and at 272M alike: the file server's job held 426 pages after the
first `dyntest` and 490 from the second on, one chunk of its heap (`memfsd` is dynamic since DL8 8E). The test now allows that chunk once, between the first
and the second start, and holds the other eighteen to `OWNER_NOISE_PAGES` of the second.
