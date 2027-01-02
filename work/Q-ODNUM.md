---
id: Q-ODNUM
kind: decision
title: "May the spec amendments of 2027-01-02 be given an appended amendment that corrects their decision numbers?"
area: kernel
horizon: long
refs: [DL1, DL8]
---

Three amendments of 2027-01-02 name decisions of `epic/dynlink` and `epic/dynamic` by the numbers they had on those branches. `main` took OD522-OD526 for
the libc-falloc rulings (#1786), so the epics' decisions moved up by five and the numbers in the specs now name other decisions, or the wrong ones.

| Spec, amendment | Says | Means now |
|---|---|---|
| `S4-SPEC.md`, "starting a dynamic program, and the loader service" | OD522, OD523, OD526 | OD527, OD528, OD531 |
| `OS-ARCHITECTURE.md`, "who links `libos.so`, and what the system set uses of it" | OD527, OD528 | OD532, OD533 |
| `KERNEL-V1-SPEC.md`, "how a program's image is loaded" | OD524 | OD529 |

The decision log's rows say which number each one had. A spec is the owner's: nothing was changed there. **Recommendation:** approve one short appended
amendment in each of the three files that gives the new numbers.
