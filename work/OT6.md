---
id: OT6
kind: slice
title: "The stream roles, the spawn request's three handles, the tty markers and the stand-ins are withdrawn: the bundle is the only way a descriptor reaches a program"
area: libc
horizon: long
complexity: M
change_risk: M
epic: one-table
blocked_by: [OT2, OT4, OT5]
refs: [OT0, OD428, OD118, S4-SPEC, S7-SPEC, DL6]
---

**Acceptance, written first.**
- `proto::startup::Role` has no `Stdin`, `Stdout` or `Stderr`, and the decoder refuses their numbers (1, 2, 17) as unknown: a host test
  and the golden. So nothing can pass or read one, and the build is the check that nothing does.
- `proto::spawn`: a request's handles are the bundle, the registration and the strings' VMO; `HANDLES` is 0. Golden updated and read.
- `grep -n 'STDIN=\|STDOUT=\|STDERR=\|stand_in\|role_handle\|init_std\|clear_std' -r libc init rt ish daemons` finds nothing.
- Suite: a C program whose environment holds `STDOUT=tty` and whose output is a pipe has `isatty(1)` false.
- Suite: the four directions (shell to native, shell to C, C to native, C to C), each with the terminal, a pipe, a file, `/dev/null` and
  a socket on descriptor 1: one table-driven test, with the same expectation in every row.
- The whole suite and the shell transcripts pass at the epic's smoke.

**The change.**
1. `proto/src/startup.rs`: the three roles go. `proto/src/spawn.rs`: the three leading handles go.
2. `libc/src/spawn.rs`: `role_handle`, `stand_in` and the environment markers (their filtering and their adding) go; a start sends the
   bundle. `libc/src/start.rs` and `fd.rs`: `init_std`, `clear_std` and the reading of the roles and markers go; the table is the bundle's
   records, then OT1's dead ends.
3. `init/src/bin/sh.rs`: `Stdio::Handles` is the bundle alone; the shell's own starts send no stream role. The launcher's checks of a
   request (`daemons/src/bin/launcher.rs`) lose the stream roles.
4. `rt`: nothing reads a stream role.
5. **`work/DL6.md`**: in its list of the `os_*` surface, "startup (args, env, handle by role)" gains "standard streams are descriptors 0 to
   2 of the one table, never a role", and `os` gets no call that names a standard stream by role. This slice makes that true.
6. The comments and reference documents that describe the old path (search `docs/reference/` for the roles).

**Deletes.** `Role::Stdin`, `Role::Stdout`, `Role::Stderr`; `proto::spawn`'s three handles; `role_handle`, `stand_in`, `init_std`,
`clear_std`; the markers.

**Review.** A Fable review of this slice with OT1's reader and OT3 and OT4's writer, against INVARIANTS and the bundle's rule that the
reader trusts nothing: the shell is a new writer and every native command a new reader. Its findings are fixed here.
