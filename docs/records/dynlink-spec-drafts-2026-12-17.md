# Draft spec amendments for the dynlink epic, 2026-12-17 (for the owner's review)

The owner agreed the content of these changes on 2026-12-17 (OD423), and asked to see each amendment's text before it goes into a spec.
**None of this is in any spec yet.** Once approved, each paragraph below is appended to its spec as a dated, user-approved
amendment, in one docs PR, and the epic's tickets (DL0) then follow it. The reference documents (SYSCALLS.md, INVARIANTS.md) change with
the code in each ticket, as usual.

## KERNEL-V1-SPEC

**1. Making executable memory is a job's policy; receiving it is not.**
- A process may always map executable a VMO through a handle that carries EXECUTE, whatever it received the handle from.
- Making executable memory is governed by its job's **code-creation policy**. Making means:
  - a VMO the process creates getting EXECUTE;
  - a writable copy-on-write child getting EXECUTE;
  - a mapping that was writable being raised to execute;
  - one VMO mapped writable in one place and executable in another.
- The policy is **on by default**. A job may turn it off for itself and every job below it, through its creation policy (P5). Once off, no job below can turn it on.
- EXECUTE is given only when an object is created, by the creating call or the authority that made the object, and is never added to a handle later.
- **A child of a VMO has EXECUTE only if the handle it was made from had it.**
- The kernel's boot-image VMO carries EXECUTE: the kernel is the authority for its own image.
- Section 3.5's "this is how a JIT turns a page from writable to executable" holds where the policy is on.

**2. A private child can be sealed.**
- `vmo_seal` makes a PRIVATE child read-only for the rest of its life: every write, commit, decommit and resize is refused, and its writable mappings become read-only.
- A sealed child is charged exactly the frames it owns, as a read-only child is. The rest of the whole-size charge a writable child pays at creation (the amendment of 2026-11-29, OD192) is returned.
- Sealed children are exempt from V1 as read-only children are (OD234).

**3. Image pages are charged to the image's owner.**
- A program's or library's read-only segments are mapped from its file's VMO and charged once, to that VMO's owner.
- Its relocated and writable segments are private children, charged to the process's job as they are made, and exactly once sealed.
- No program needs to know how its image is backed.

**4. Relocations belong in writable or RELRO segments (HD2 amended).**
- The amendment that let the loader relocate words "in any segment" is replaced: a relocation's target must lie in a writable segment or in the PT_GNU_RELRO range, and `DT_TEXTREL` is refused.
- Text and plain read-only data are never relocated, so they are the same at any base and can be shared.

**5. Dynamic programs (3.1 and AC1b amended).**
- The kernel still loads only static position-independent executables (`init`, and the system library's interpreter `libos.so`) and maps the system library itself.
- A dynamically linked program names `libos.so` as its interpreter. The spawner starts `libos.so`, which loads the program and its libraries in user space.
- Static programs and `libos.so` carry the `.note.sysabi` kernel ABI note, checked as before. A dynamic program instead depends on `libos.so`'s symbol versions, which the loader checks; it needs no ABI note.

## USER-VIEW-SPEC

**6. The program boundary is `libos.so` (DL1's amendment).**
- Programs link `libos.so`, the dynamic loader, runtime and C library in one shared object, with versioned C-ABI exports (`LIBOS_1`, ...) that only grow.
- Rust programs use it through the static `os` crate. Rust has no stable ABI, so anything shared across a library boundary has a C ABI with Rust underneath.
- **Server protocols are private**: only the system set (the daemons, the shell, the launcher and the supervisors, version-locked with the servers) speaks them directly. Every other program reaches services through `libos.so`, so a program keeps working across a change of a protocol it does not know about.
- A program finds libraries through the **loader service** its spawner hands it. A program can load only what its launcher allows.
- `dlopen` is supported. `dlclose` never unloads a library.

## OS-ARCHITECTURE

**7. Sections 9 and 14 (the launcher and the runtime layers).**
- The launcher maps static programs and starts dynamic ones through their interpreter `libos.so`, handing it the program's image and a loader-service channel.
- The two runtime layers of section 14 become one shared object for programs (`libos.so`) and the static server runtime for the system set (`rt::service`, `svc`, `proto`).

## S4-SPEC

**8. Executing a file.**
- Files carry an executable bit.
- A connection has an EXECUTE right, granted and narrowed like the others.
- `GetVmo` with its EXEC flag, on a connection with EXECUTE and a file with the executable bit, returns a read-only handle with EXECUTE (never WRITE). Without them, `GetVmo` returns what it does today, never with EXECUTE.

## S7-SPEC

**9. `dlopen`.** "No `dlopen`" (sections 1 and 7) is replaced: ports may use `dlopen` through `libos.so`. Lua's C modules and SQLite's extensions are enabled.

## Decision records (not specs; changed in the same PR)

- OD141's "DL1 after the freeze" is superseded by OD423.
- OD242 (3) and (11): file servers grant EXECUTE through the exec form, and libc's hand-narrowing of children becomes unnecessary once a child inherits EXECUTE only from its source.

**Applied (2026-12-17).** The owner approved every draft above with "Approve as written". Each was appended, unchanged, as a dated
user-approved amendment to its spec. The two decision-record notes at the end are recorded by OD423 itself; the decision log is
append-only, so the earlier rows OD141 and OD242 are not edited.
