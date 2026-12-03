---
id: AC1b
kind: slice
title: The ABI version becomes a major/minor pair; every program carries the pair it was built against in an ELF note, and loaders refuse a program that does not fit the running kernel
area: kernel
horizon: near
complexity: M
change_risk: M
epic: abi-coherence
blocked_by: [AC1]
refs: [AC0, AC1, KERNEL-V1-SPEC, OD128, M7, AB7, AB9, docs/prompts/abi-coherence.md]
---

Owner-requested on 2026-12-03 ("Let's add it to AC1"). It is planned as AC1's second PR, a ticket of its own, because AC1
with it would be about 2000 lines mixing two unrelated risks: start-up authority, and parsing untrusted ELF notes. One PR per
ticket. It runs straight after AC1 and before AC2, so every later ABI PR bumps the pair.

**What.** The ABI version is one number: `libsys::page::ABI` (11), word `page::ABI_VERSION` of the data page,
returned in `a1` by `sys_abi_version` (generated in `libsys/src/build.rs`, computed in user mode). `abi_conformance.rs` (~201) and
`suite.rs` (~2940) read it. Nothing compares the version a program was built for with the kernel it runs on. SYSCALLS.md also says
10 at ~272 and 11 at ~1646 (AC1 fixes the number; this ticket replaces the text).

**Why.** A program built for one ABI must not run on a kernel with another. With a major/minor pair, an additive change (a
minor bump) keeps old programs running, and a breaking change (a major bump) refuses them at load instead of failing
mid-run.

**The rule** (owner, 2026-12-03). A program runs only if its major **equals** the kernel's major, **and** the kernel's minor is at least
the minor the program was built against.
- A minor bump is strictly additive: new calls, new `object_get_info` topics, new trailing fields of `(ptr, size)` records, new
  flag bits.
- Anything that changes or removes something is a major bump. Before FZ1 every breaking PR bumps the major, so minors matter only after the freeze.
- The build minor is conservative: the minor the program was built against, not the lowest it needs. A later tool could compute
  the minimum.

**Proper fix (assumptions settled from the code, owner may veto).**
1. **One source constant.** `abi::version::{MAJOR, MINOR}`, and the predicate `abi::version::compatible(built: (u32, u32),
   running: (u32, u32)) -> bool`, pure and host-tested. `libsys::page` and the note both take the pair from `abi`, so they
   cannot drift. **Numbering:** the major continues the old count, so the version never goes back: this PR makes it 12.0. AC2 to AC6
   each bump the major.
2. **The data page and the call.**
   - The page holds the major in word `ABI_VERSION` and the minor in a new word appended to the page layout (the layout belongs to the major).
   - `sys_abi_version` returns `a1` = major and `a2` = minor. Two registers, not a packed word: no packing rule to document or get wrong.
3. **The note.**
   - Section `.note.sysabi`, a standard ELF note:
     - owner `"SYSABI\0"` (a vendor-style name, as Linux's `.note.ABI-tag` uses "GNU"; the OS has no name yet, Q-OS12, and the owner
       string is one constant in `abi`);
     - type 1;
     - desc two little-endian `u32`: major, minor; 4-byte aligned.
   - It is emitted once, from the constants, by `rt` as a `#[used]` `#[link_section]` static. Every in-tree program is a binary
     of the `init` crate linked with `rt` (Rust programs and the C ports, `ctest`, BusyBox, Lua, SQLite, Kilo, which link through
     the same `cargo`/`rust-lld` step, `init/build.rs`).
   - Both linker scripts (`init/link-pie.ld`, `init/link.ld`) get a `note PT_NOTE FLAGS(4)` program header and
     `.note.sysabi : { KEEP(*(.note.sysabi)) } :rodata :note`. `KEEP` survives `--gc-sections`; `--strip-all` keeps an allocated
     note section.
   - The system library is not a program and carries none.
4. **Parsing.** A new function, `kcore::elf::abi_note(bytes) -> Result<(u32, u32), NoteError>`, separate from `parse`, so the
   library's load (`kernel/src/user/syslib.rs`) does not ask for a note. It walks the `PT_NOTE` program headers, each inside the
   file, and each note inside its segment (namesz, descsz and the 4-byte padding all checked with `checked_add` against the
   segment's end). It wants exactly one note with this owner and type and an 8-byte desc. It is pure and panic-free on any input, like `parse`
   (INVARIANTS M7).
5. **A program with no note is refused** (the strict answer). Every in-tree program gets one. A missing note means a
   program not built by this tree's rules, and accepting it would bypass the rule for the case it exists to catch.
6. **Enforcement, at every path that makes a process from an ELF.**
   - **The kernel's loader** (`kernel/src/user/loader.rs`, `start`: `init`, `suite`, `crash` and the others the kernel starts)
     refuses with a new `LoadError::Abi`.
   - **The userspace launcher** (`rt::spawn`: `spawn`, `spawn_exact`, `spawn_in`, `spawn_in_exact`, used by `init`'s launcher, the
     shell's spawn service and thereby libc's `posix_spawn`, `execve` and `vfork`, `devmgr` and the suite) returns a new
     `SpawnError::AbiMismatch`. The spawn protocol carries it as its own reply code, and libc maps it to `ENOEXEC`.
   - `fork` clones a process and loads no ELF, so it has no check.
   - **No new syscall status.** No syscall takes an ELF: the kernel never parses one except at boot (OS-ARCHITECTURE 9), so the
     refusal is a loader error and a launcher reply code, not a status code.
7. **`rt` start-up checks too.** `rt_start` compares `sys_abi_version()` with the constants compiled into the program, using
   the same predicate. On a mismatch it prints `##PANIC`-style one line naming both pairs and exits with a fixed code (state it).
   This is the second line, for a launcher that skipped the check.
8. **A build check.** `kernel/build.rs`, when it builds the boot image, checks with `abi_note` that every program in it carries the
   note with exactly the constants, so a program that lost its note fails the build, and with it the feature gate.
9. **Docs, in place.**
   - SYSCALLS.md "ABI": the rule, the minor/major semantics above, the note's format, `sys_abi_version`'s two results, and
     the refusals.
   - The principle **P10 "Versioned by major.minor; a minor is additive"** goes into SYSCALLS.md "Design principles" (written by
     AC1) with its checks: the predicate's host test, the build check and the suite test. Set its status to "holds".
   - INVARIANTS: a row "a program runs only on a kernel whose ABI fits the pair in its note" (the loader, `rt::spawn`, `rt_start`).
   - The data-page description; `abi_conformance.rs` (both results, against the page); `syscall-tests.tsv` if a row changes.
10. **Decision log.** An OD entry: the pair, the rule, the note's owner and format, the no-note refusal, where it is enforced, and why there is no
    new status.

**Acceptance, written first.**
- Host, `abi`:
  - `compatible` over every combination around the boundaries: an equal major with built minor below, equal to and above the
    running minor; majors one apart either way; 0 and `u32::MAX`.
  - **Mutation checks, by hand:** flip `>=` to `>`, and drop the major equality; each must fail a case.
- Host, `kcore/tests/elf_note.rs`:
  - a valid note;
  - no `PT_NOTE`, and a `PT_NOTE` with no matching note;
  - wrong owner, wrong type, a desc of the wrong size, two matching notes;
  - a truncated note header, a truncated name or desc, a huge `namesz` or `descsz` (`u32::MAX`), and padding past the segment;
  - a `PT_NOTE` outside the file.

  Every one is an error and none panics. The 3000-image mutation fuzz of `elf_loader.rs` is extended to call `abi_note` too.
- Suite (no new boot): `programs_are_refused_unless_their_abi_fits`. It takes the `hello` image (the helper's `H` message), and
  patches copies of its note: major + 1, major - 1, minor = the running minor + 1, the note removed (its type changed).
  `rt::spawn` refuses each with `AbiMismatch` and nothing is left behind (no process, the job's counts unchanged). The unpatched image runs and exits 0: the negative control.
- Kernel-only boot (an existing boot): `a_program_built_for_another_abi_is_not_started`. Next to
  `a_corrupt_program_is_refused_without_leaks` (`user_tests.rs`), it starts a patched copy of `CRASH_ELF` and expects `LoadError::Abi`
  with no leak.
- `abi-conformance`: `sys_abi_version` returns the page's major and minor.
- The build check: shown by hand once by building with the note's `KEEP` removed. The build fails.
- `rt_start`'s check has no QEMU negative control: it needs a kernel with a lower minor, which no boot builds. The predicate's host
  test and the review cover it. Say so in the PR.
- **Approved spec amendment to append in this PR (owner-approved 2026-12-03, covered by the KERNEL-V1-SPEC 3.1 approval), dated, at the
  end:** 3.1's "`sys_abi_version()` returns a number that only grows" is replaced by the major/minor rule above (exact major,
  kernel minor at least the program's, a minor is additive, the note).
- **Also approved (owner, 2026-12-03, "Yes, approve both"), appended as dated amendments in this PR:**
  - KERNEL-V1-SPEC 3.1, line ~158 ("one read-only data page (ABI version, ...)"): the page holds the ABI major and minor.
  - KERNEL-V1-SPEC, the AB7 amendment of 2026-11-23, line ~553 ("the page holds nine words (`libsys::page`): the ABI version, ..."):
    the page gains a word, the minor, beside the major.

**Review.** **Fable**, own PR: it parses untrusted input in the kernel and in every launcher. Named review targets:
- `kcore::elf::abi_note`: bounds, overflow, padding, duplicate notes;
- the loader and `rt::spawn` checks: no path that makes a process from an ELF skips them, and a refusal leaks nothing;
- the predicate.

**Risk.** A program that loses its note stops starting. The build check catches that before any boot. Invariants: M7, ABI1, AB9.
