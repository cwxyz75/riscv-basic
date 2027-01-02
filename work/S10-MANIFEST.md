---
id: S10-MANIFEST
kind: slice
title: Manifest-driven, confined-by-default shell
area: security
horizon: long
---

- [ ] Manifest-driven, confined-by-default shell (the design is in slice UV above: `USER-VIEW-SPEC.md`, `SHELL-SPEC.md`; the manifest replaces `/etc/trusted`)

## When per-job namespaces are built: take the confinement out of the shell (owner, 2026-12-31)

The owner's direction (2026-12-30) is a namespace of its own for each job, handed down to its children and only ever narrowed on the way.
Asked about `confine`, they said (2026-12-31) that what the shell has now "will get overhauled whenever our real name-scoping system gets
built, and most of the logic should move out of the shell", and asked for this note, "or we will end up with parallel confinement systems".

So this work is not done while the shell still confines by rules of its own. What to revisit, and remove where the namespace does it:

- `confine` in `init/src/bin/sh.rs` (`Os::confine`, `confined`, `table`, `open_grant`): the grant table, the rule that a block only
  narrows (SHELL-SPEC SHI2), and what a started program is given in a block. The verb can stay; it should make a narrowed namespace and run
  the block in it.
- The check of the shell's own `>`, `<`, `cd`, globs and sourcing against the block's table (T426). A shell inside the
  narrowed namespace needs no such check.
- The private `/tmp` and `/run` the shell makes for each program or block, and the special cases for them in the grants.
- `/etc/trusted` and its grants, which the manifest replaces (above).
- What a program started by a program gets (`may_pass_on` and the starter's `confined` grants, kept by the shell for it).

Left open by T426, for the namespace to settle (checked 2026-12-31):

- A read-only grant **below** the directory a block was entered in limits the shell but not a program's `.`: in `/tmp/t`, inside
  `confine { "/tmp/t/keep": "r" }`, a program is refused `/tmp/t/keep/x` by that name and **writes** `keep/x` through its working
  directory (also after its own `cd keep`, and by its `>`). Not fixed.
- `halt`, `exit`, `jobs`, `fg`, `bg` and `disown` work inside a block, on the surrounding script's jobs too.
- A grant of a parent directory does not make the directory a block is entered in read-only (the owner's decision, OD495: `confine`
  does not itself decide what may be written there).

Until then `confine` stays small: holes are closed, nothing is built on it.
