---
id: OF6
kind: slice
title: Display names for objects: a NAME topic and object_set_name, usability only
area: kernel
horizon: long
complexity: M
change_risk: L
epic: object-finish
blocked_by: [OF4]
refs: [OBJ0, OD265, AC5, KERNEL-V1-SPEC, INVARIANTS]
---

**What.** Every real OS names its processes and threads (Linux `prctl(PR_SET_NAME)`, `pthread_setname_np` and `/proc/<pid>/comm`; NT
`SetThreadDescription`) and Fuchsia names every object (`ZX_PROP_NAME`, 32 bytes). A kernel that can print "thread `netd/rx` of
process `netd`" in a panic or stability dump instead of two numbers is far easier to diagnose headlessly (the project's rule for
everything), and `procd`, `ps` and debuggers want the same. Add:
- a **NAME** topic of `object_get_info` (INSPECT, as every topic but HANDLE_BASIC) and an **`object_set_name(handle, bytes, len)`**
  (a right to set: the engineer chooses between a generic right and a per-kind one and records it);
- for the kinds **process, thread, VMO, job, channel, port and timer** (OF1); not the device kinds;
- at most 32 bytes; the call refuses control characters and anything that would make a dump ambiguous (INVALID_ARGS); an empty name
  is valid and is the default; setting replaces the whole name atomically; stored inside the object's record (the record sizes the
  suite measures change: update the constants and `kcore` size checks, OD195, OD201).

## The rule, and where it is written down (owner's proviso, 2026-12-03)

**Names are for display only. They are not to be relied on as a kernel or OS mechanism for any other purpose**: not to identify,
look up, authorise, rate-limit, order, deduplicate, route or log-filter an object; they are not unique; whoever holds the right sets
them; a program can set any name; they can be empty. This is stated, in each place, as one rule (INVARIANTS **NM1**):
1. **In the code:** a type `DisplayName` in `kcore` whose doc comment says so, with **no** `PartialEq`, `Eq`, `Hash`, `Ord` or
   `Borrow` impl and no accessor but `as_bytes`/`Display`, so that comparing or keying by a name does not compile; a `compile_fail`
   doctest that pins it (mutation: derive `PartialEq` and the doctest fails). The same doc comment on `abi::info` NAME and on
   `rt`/libc's wrappers.
2. **In `docs/reference/INVARIANTS.md`:** the invariant NM1 and how it is enforced (the type, the doctest, and that no call in
   `abi` takes a name as a key; `abi-conformance` asserts it: no syscall has a name argument other than `object_set_name`).
3. **In `docs/reference/SYSCALLS.md`:** the `object_set_name` entry and the NAME topic say it first, before anything else.
4. **In the spec:** KERNEL-V1-SPEC's amendment of 2026-12-03 (item 4) says it; already approved and appended (OD266).
5. In the launcher and libc where they set a name: a comment that the name is a label.

## Users (small, in this PR)

- The kernel's panic and stability dumps print a thread's and its process's names when set (T266-style diagnostics).
- `rt`: `rt::name::set(handle, &str)`; the launcher names a process after its program at spawn; libc's `pthread_setname_np` and
  `pthread_getname_np` (and `prctl(PR_SET_NAME)` if the libc has `prctl`).
- `procd` and `ps`/`top` show the name where they show a command today; they never match or sort by it as an identity.

**Acceptance.** OBJ0's table rows; the doctest and its mutation; `syscall-tests.tsv`; the record-size constants; one version bump.
A grep in `check_docs.py` or the docs check that INVARIANTS names NM1 and SYSCALLS' `object_set_name` entry begins with the rule.
