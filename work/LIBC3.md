---
id: LIBC3
kind: slice
title: "Large pages for C programs: mmap with MAP_HUGETLB gives a LARGE VMO or an error, munmap, mprotect and fork work on it, and a program can ask how many it may have"
area: libc
horizon: long
complexity: M
change_risk: M
blocked_by: [STR0]
refs: [OD235, OD250, OD448, T318, T328, T368, FZ1, KERNEL-V1-SPEC, SYSCALLS]
---

**The owner's decision** (2026-12-21, OD448): LARGE VMOs stay, and the C library finishes them. They are for ordinary programs that keep one big block of memory for a long time and touch it all over: databases,
language runtimes, numeric code, virtual machines. Nothing in the OS itself needs them.

**When.** After `streams`, which changes `mapcore`'s and libc's file mappings. Best before FZ1: the freeze should not fix rules for a kind of memory no program has used.

## Today

- The kernel half works and is tested (T318, OD250): `vmo_create` with LARGE, 2 MiB leaves, a job limit `large_pages`.
- **`mmap` ignores `MAP_HUGETLB`.** It looks at the flag bits it knows and at no other (`mmap`, `libc/src/compat.rs`), so a program that asks for large pages gets ordinary ones and is told nothing.
  `libc/include/sys/mman.h` does not define the flag.
- `fork` with a private LARGE mapping is ENOMEM (`libc/src/fork.rs`): the kernel makes no child of a LARGE VMO.

## The change

1. **`mmap`.** Define `MAP_HUGETLB`, `MAP_HUGE_SHIFT` and `MAP_HUGE_2MB` with Linux's values. With `MAP_ANONYMOUS` and `MAP_HUGETLB`, the mapping is a LARGE VMO of the length rounded up to 2 MiB. ENOMEM if the job may have no
   more or the machine has no free block. **It never falls back to ordinary pages.** A size other than 2 MiB is EINVAL. A file with the flag is EINVAL, as on Linux for a file not on hugetlbfs. `PROT_NONE` and `MAP_FIXED` work; an
   address that is not 2 MiB aligned is EINVAL.
   - **A flag `mmap` does not know:** look at what Linux does for each and decide whether to refuse or ignore it, on purpose and with a list in the code. `MAP_SHARED_VALIDATE` exists because old `mmap` ignored them.
2. **The pieces table.** `mapcore::Kind` gains `Large { shared }`. `munmap` and `mprotect` act on whole 2 MiB blocks and are EINVAL otherwise, as Linux's hugetlb mappings are and as the kernel requires. A partial `munmap` cannot give a
   block back (LARGE has no decommit): **settle this first.** The simplest way is one LARGE VMO for each block, so that unmapping a block closes its VMO; measure what that costs in objects for a 1 GiB mapping before choosing it.
3. **`fork`.** `MAP_SHARED` is cloned SHARE, as now. For `MAP_PRIVATE`, the parent makes the child a LARGE VMO of its own and copies into it. Linux copies on write, and kills the child if it then finds no block. Ours pays at `fork`
   and fails there with ENOMEM: say so in the header's comment. All of it is made before the first region is cloned, as `fork` requires.
4. **Asking.** `/proc/meminfo` gets Linux's `Hugepagesize`, `HugePages_Total` and `HugePages_Free`, with what each means here, since we have no reserved pool. `madvise` does not exist yet; if it is added, `MADV_HUGEPAGE` is a hint and may do nothing.
5. **Who may have them.** LARGE memory is never swapped or reclaimed, and `large_pages` is unlimited by default (`Limits::UNLIMITED`). Before programs can reach it, the session profile must be able to limit it, as it does the other
   limits (T328). Propose a default to the owner, and do not pick one.

No kernel change is expected. If one is needed, stop and say so.

## Acceptance

- **C, against a kept Linux transcript** (macOS has no such flag): `libc/tests/c/hugetlb.c`. Map, write, read, partial `munmap` on and off a block's edge, `mprotect`, `fork` private and shared, and the refusals above.
- **Suite:** `a_program_that_asks_for_large_pages_gets_them_or_an_error`: the job's `large_pages_used` rises by the mapping's size, and with the limit at 0 the call is ENOMEM. It fails today, when `mmap` succeeds with
  ordinary pages. `a_large_mapping_gives_every_block_back` at `munmap` and at exit.
- **A real program:** run one that has a switch for large pages (SQLite has none; Lua with a small allocator over `mmap`, or a program from the fetched corpus) and record that it works. QEMU cannot show the speed: claim none.
- T368 (a LARGE test that fails when memory is fragmented) is looked at again: these tests must not depend on how fragmented the machine is. Default review.
