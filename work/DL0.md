---
id: DL0
kind: slice
title: "The dynlink epic (umbrella): PIC everywhere, program images shared through their files' VMOs, a code-creation policy per job, and dynamic linking through one libos.so with versioned C-ABI surfaces; FZ1 waits for it"
area: libc
horizon: long
complexity: H
change_risk: H
epic: dynlink
blocked_by: []
refs: [OD423, OD128, OD141, OD242, D21, DL1, FZ1, FA0, KERNEL-V1-SPEC, USER-VIEW-SPEC, OS-ARCHITECTURE, S4-SPEC, AC1b, HD2]
---

**Purpose.** This epic covers two items, decided together on 2026-12-17 (OD423):
- **D21**, how read-only program memory is shared between processes;
- **DL1**, dynamic linking, which was after the freeze and is now moved ahead of it.

The owner's criterion: "what's the best solution long-term", knowing that dynamic linking will come.

**What we measured** (2026-12-17):
- **Text carries no dynamic relocations in any program.** The relocated words are in rodata. That's because `init/link-pie.ld` folds `.data.rel.ro` into `.rodata`, and because the prebuilt `core`/`alloc` are not PIC.
- **Every spawn copies every segment into fresh VMOs** (`rt::spawn::map_image_src`), so two instances of one program share nothing.
- **The runtime floor of a program**, `rt` plus `core`, is about 65-150 KB; for a C program (libc + rt) it is about 300 KB.

## The owner's decisions (OD423)

1. **PIC everywhere**, `core` and `alloc` included, with per-process ASLR. That is the Linux, Android and Fuchsia school, not Windows' and macOS's per-boot relocation.
2. **User space builds on a pinned nightly**, through **our own Rust target** (PIC by default, dynamic linking on) and `-Z build-std`. The kernel stays on stable.
3. **The code-creation policy.**
   - A process may always **receive and map** a VMO handle that carries EXECUTE, for example one from a file server.
   - **Making** executable memory (a VMO it created getting EXECUTE, or a mapping raised to X) needs its job's policy.
   - The policy is **on by default**. A job can turn it **off** for itself and everything below. It is **monotonic**: a job under one that has it off can't turn it back on.
   - EXECUTE is given at creation by an authority, never added to a handle later.
4. **Image charging.**
   - Shared image pages are charged once, to the file VMO's owner.
   - Private pages are charged to the process's job as they're made.
   - ("A sealed child is charged exactly what it owns" is withdrawn: OD446. RELRO and data are copied into ordinary VMOs and charged whole.)
5. **DL1 joins this epic**, and **FZ1 waits for it**: the libraries become the program-facing boundary that the freeze stabilises.
6. **Rust underneath, C-ABI surfaces** for anything that can be dynamically linked. Rust has no stable ABI, so a shared library exports versioned C-ABI functions, and Rust programs use them through a thin static crate with safe types. This is a general pattern for the system, not only for this epic.
7. **One shared object, `libos.so`**: the dynamic loader, the runtime surface (today's `rt`) and the C library (today's `oslibc`, already Rust with 485 C exports). It is the program's interpreter (`PT_INTERP`), and it owns every per-process singleton: the heap, the thread control block, startup, and the namespace and descriptor tables.
8. **The daemons link dynamically.** So does everything else, except `init` and `libos.so` itself, which the kernel and the loader start as static PIEs.
9. **The loader finds libraries through a loader-service channel** handed to each program in its startup message (Fuchsia's shape). The spawner decides what a program may load. Early boot uses one backed by the boot image.
10. **Protocol privacy.**
    - The **system set** (daemons, the shell, the launcher, supervisors) is version-locked and may link `proto` statically. It is the set of servers.
    - **Every other program reaches services only through `libos.so`**, enforced by a dependency check.
11. **`dlopen` is built now**, with `dlsym` and `dladdr`. **`dlclose` never unloads** (musl's rule).

## The engineer's choices recorded with the plan

- `libos.so` and every static program carry the `.note.sysabi` kernel ABI note. A dynamic program instead depends on `libos.so`'s symbol versions (`LIBOS_1`, ...), checked by the loader. This is an AC1b amendment.
- Symbol versioning uses GNU version nodes through a version script. A checked symbol list, like libsys's `symbols-v1.txt`, enforces "only grows".
- RISC-V TLS variant I: the thread control block moves **below** `tp`. Static TLS covers the executable and its initial set; a DTV with `__tls_get_addr` covers `dlopen`.
- Files gain an executable bit. The file protocol gains an EXECUTE connection right, and an exec form of `GetVmo` that returns a read-only handle with EXECUTE.
- The kernel's boot-image VMO carries EXECUTE: the kernel is the authority for the boot image.

## Rules for every ticket

- **The antipattern rules** (NR0's list). **CONCURRENCY.md** applies to every wait; the loader service never waits on a timer.
- **falloc (FA0) applies.** Everything that runs in a daemon, which now includes `libos.so`, is fallible and links `alloc` only through `falloc`.
  - Order: **DL6 waits for FA5**, which reshapes `rt` onto falloc. `libos.so`'s surface is built on the result, not converted twice.
- **Tests.** Acceptance first. Logic on the host, syscall behaviour in the suite, only what the machine shows in QEMU. No smoke or soak run by the engineer; CI runs the epic gate.
- **The lock census** for DL3, which changes rights checks and charging.
- **Fable review** for DL3 (kernel, security policy), DL1 (the loader) and DL6 (the library boundary).
- **Specs.** The owner approved the amendments' text on 2026-12-17 ("Approve as written"). They are in KERNEL-V1-SPEC (third amendment of 2026-12-17), USER-VIEW-SPEC, OS-ARCHITECTURE (second), S4-SPEC (second) and S7-SPEC, all dated 2026-12-17. The drafts are in `docs/records/dynlink-spec-drafts-2026-12-17.md`. Tickets build what those amendments say. The reference documents (SYSCALLS, INVARIANTS) change with the code, as usual.

## Tickets

| Ticket | What | Blocked by |
|---|---|---|
| DL2 | Toolchain: user space on a pinned nightly with our own target and `build-std`; the root toolchain pinned; a real RELRO layout with packed relocations and `-z now`; `-z text` replaces `-znotext`; `kcore::elf` accepts RELR and RELRO and allows relocations only where they belong | — |
| DL3 | Kernel: the code-creation policy (a job deny bit, monotonic), the child EXECUTE fix, EXECUTE on the boot-image VMO, `vmo_seal`, and the charging of sealed children | — |
| DL4 | Shared images for static programs: the file protocol's exec form, executable bits in memfs and doofs, and `rt::spawn` mapping text and rodata straight from the file's VMO with RELRO and data copied into ordinary memory (OD446; fixes D21) | DL2, DL3 |
| DL5 | ELF TLS. **Moved to the `signals` epic (2026-12-20)**, which runs before this one | — |
| DL6 | `libos.so`: rt and oslibc built as one PIC shared object with versioned C-ABI exports, the symbol-list check, and the thin static `os` crate for Rust programs | DL2, DL5, FA5 |
| DL1 | The loader in `libos.so`: `PT_INTERP`, the loader-service channel, `DT_NEEDED`, GNU hash, relocations, RELRO made read-only, init arrays, libsys preloaded, the ABI-note rule | DL4, DL5, DL6 |
| DL7 | `dlopen`, `dlsym`, `dladdr`, `dlclose` (never unloads), dynamic TLS; Lua C modules and SQLite extensions as the oracles | DL1 |
| DL8 | Every program but `init` linked dynamically; the `proto` rule and its dependency check; the boot image carries `libos.so` | DL1, FA2 |
| DL9 | The acceptance run: a dynamic binary survives a change to a protocol it never sees, and N instances share their images; D21 and the epic close | DL7, DL8 |

**Two epics, run in sequence (2026-12-17, `docs/records/epic-sequence-2026-12-17.md`):**
- **`dynlink-base`** holds DL2 (the toolchain) and DL3 (the kernel's code-creation policy and the child EXECUTE fix). It runs right after
  `no-retry`: DL3 needs NR7, and the security fix should not wait for the rest. DL2 goes before `falloc-core`, so that falloc's packages
  are made once, on the new toolchain.
- **`dynlink`** holds DL0, DL1 and DL4-DL9, and runs last, after `falloc`. DL6 builds on FA5, and DL8 on FA2.

**Order inside them.**
- `dynlink-base`: DL2 and DL3 in parallel.
- `dynlink`: DL4 and DL5, then DL6, DL1, then DL7 and DL8, then DL9.

**2026-12-20 (OD433).** The epic runs after `signals` (`docs/records/epic-sequence-2026-12-20.md`). DL4 gains the rule that a running program's file is not written.

**2027-01-02.** DL8 and DL9 are a second epic, `dynamic` (`work/DL8.md`). This umbrella still needs them: it closes only with them.

**2027-01-02 (the `dynamic` epic lands).** DL8 and DL9 are closed. This umbrella now waits only for DL6, which waits for the owner.
