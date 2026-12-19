---
id: NR9
kind: slice
title: "abi::Status::Retry is deleted and -16 is never reused; the kernel's remake is keyed on the thread's posted need, not on a status; all user-space RETRY handling, libc's again and the suite's retrying go; the reference docs and the ABI major follow"
area: kernel
horizon: long
complexity: M
change_risk: M
epic: no-retry
blocked_by: [NR1, NR2, NR3, NR4, NR5, NR6, NR7, NR8]
refs: [NR0, OD419, OD261, AC6, AC1b, KW1, T354, SYSCALLS, INVARIANTS, KERNEL-V1-SPEC]
---

**The owner's ruling (2026-12-17, OD419).** The status is deleted, not kept reserved, so any user-space handling left behind fails to
compile. -16 is never given another meaning.

## Today (after NR1-NR8)

- No path answers RETRY to user space. Inside the kernel, `Status::Retry` is still the value a refusal returns up the stack to say
  "a need is posted; wait and make the call again". `dispatch_and_retry` checks it in `a0`. These sites still use it:
  - `kcore/src/usercopy.rs` :95 and :103;
  - `ksys/src/vmo.rs`, `ksys/src/pager.rs:45`, the `range_status` family in `ksys/src/proc.rs`, `ksys/src/wait.rs:163`;
  - `kernel/src/user/{trap,waits}.rs`.
- Some internal uses mean something else:
  - `tables_gone` (proc.rs ~:2729, ~:3436) is turned into `Redo` by `ksys/src/rounds.rs:147`;
  - `no_stack` and `stack_map_made` (`ksys/src/thread.rs` :415, :1035) are turned into `Stale` by `kernel/src/user/proccalls.rs`
    :575, :600;
  - `ksys/src/swap.rs:411` and `ksys/src/pager.rs:599` filter RETRY out of a pager's failure status.
- User space still handles it (counts from the research of 2026-12-17):
  - **rt**, 28 matches:
    - loops: `vmo_read_retrying` and `vmo_write_retrying` (`rt/src/lib.rs:870-906`), `rt/src/direct.rs:94` and :125,
      `rpc.rs:50`, `random.rs:80`, `clock.rs:89`, `net.rs:410` and :940, `io.rs:44` and :69, `startup.rs:132`,
      `service.rs:1127`, `offload.rs:49`;
    - arms lumped with SHOULD_WAIT: `sync.rs:212`, `ring.rs:103-106`, `pipeline.rs:44`, `service.rs:755`, :886, :966, :1135,
      `net.rs:266`, :1082, :1122, :1157, and `blk.rs`.
  - **libc:**
    - `again` (`libc/src/compat.rs:601-619`), with 15 call sites;
    - `thread.rs` (NR7 removes its PI arms), `fd.rs:1547`, `sig.rs:614` and :655;
    - the -16 to EAGAIN maps in `fd.rs:678`, `spawn.rs:430`, `compat.rs:596`, and `sockshim/src/lib.rs:74`.
  - **libsys:** `page.rs:31`, the version-18 note.
  - **init servers**, 31 matches:
    - `sh` 11, `consoled` 6, `netd` 5, `init` 2, `crash` 2, `netdrv` 1;
    - `fsd` 3: `retry()`, 1000 tries, at :148, and a filter at :203;
    - `memfsd` 1: RETRY to `StoreError::Busy`, at :42.
  - **suite:** 18 direct sites, plus the `retrying` helper (`suite.rs` ~:20434: up to a million tries, 26 uses).
  - `abi_conformance` asserts that RETRY is -16 (:422-425).
- **Not this status, and kept:**
  - `abi::exception::RETRY` (= 1, the exception-resume disposition);
  - `proto::retry::RETRY` (0x8000) and `enum Retry` (`proto/src/retry.rs`), the protocols' resend bit;
  - libc `fork.rs:145`'s `RETRY` flag.

## The change

1. **The kernel's remake is keyed on the posted need.** After NR1-NR8, every internal refusal that asks for a remake has posted a `Need`
   in the thread's own record (NR1 makes "a refusal with no need" a bug).
   - `dispatch_and_retry`'s loop becomes "while this thread has a need pending: wait for it (or window, for `Look` and `Settle`), then
     remake". The reply's status is not read.
   - The refusal sites return their need through one helper, `ksys::refuse(need) -> Status`. It posts the need and returns
     `Status::BadState` as the carrier value. That value is always overwritten by the remake or by the wait's failure status, and the
     carrier is never what decides anything.
   - Add a `debug_assert!` in `reply` that no need is pending when a reply is written to the frame.
   - Every host test of a refusal path asserts that the refusal posted its need. NR1-NR8 wrote those tests; check that none was missed.
   - Why not a cargo feature that keeps a kernel-only variant: features unify across the workspace, so user crates would see it.
   - **`ksys::pi_make_again` goes (added 2026-12-19, owner).** NR7 landed the settle retry of `futex_lock_pi` and `futex_unlock_pi` as
     a private loop in that function, because no need-keyed remake loop existed then. That loop is deleted, not moved: the two calls
     post `Need::Settle` through `ksys::refuse` like every other refusal, and `dispatch_and_retry`'s one loop handles it (`irq::window()`,
     no sleep, then remake; ends on a kill, on INTERRUPTED, and at the call's deadline with TIMED_OUT, checked before the remake). No
     second loop for the PI calls remains anywhere in `ksys`, `kcore` or `kernel`. Move NR7's host test of the interrupt, deadline,
     poll and error exits onto the dispatch loop, and keep it. Also restore what NR7 deviated on: after this ticket `SYSCALLS.md`
     lists no RETRY for `futex_lock_pi` and `futex_unlock_pi`, and libc's RETRY arms around them are gone (item 4 covers libc).
2. **The internal "stale" meanings get their own types.**
   - `tables_gone` returns a `Stale` error type of `ksys::rounds`, not a `Status`.
   - `no_stack` and `stack_map_made` return the `Stale` that `proccalls` already converts to.
   - Delete every remaining `Status::Retry` in `ksys`, `kcore` and `kernel`.
3. **`abi`.**
   - Delete `Retry = -16` and its `from_code` arm. Add a comment at its place: "-16 was RETRY until ABI major N (OD419); never reuse it."
   - Fix the stale doc of `Interrupted` (abi/src/lib.rs ~:52): "callers should treat it like a retry" was written before the call
     existed.
   - Bump `abi::version::MAJOR` once, here, for the epic. SYSCALLS.md "Versioning (AB9)" gets the line: "N since no call answers RETRY
     and -16 is deleted (OD419)".
4. **User space.**
   - Delete every loop and arm listed under *Today*. A loop whose only purpose was RETRY goes whole. In an arm shared with SHOULD_WAIT,
     only the RETRY pattern goes.
   - `libc::again` and `AGAIN_TRIES` go, and their call sites call directly. The -16 to EAGAIN maps go.
   - `rt::vmo_read_retrying` and `rt::vmo_write_retrying` go. Their callers call `vmo_read` and `vmo_write` (AVR3 keeps the name for
     trusted images: rename that use, or have AVR3's code call `vmo_read`, whichever has landed).
   - `fsd`'s `retry()`, 1000 tries, goes if RETRY was its only cause. Read its other causes first. If it retries something else, that
     is T354's question; say so in the PR and leave that part.
   - `memfsd`'s RETRY to `Busy` goes.
   - Only the RETRY arms go here. Retry logic of libc's and rt's own that is not about -16 (`rt::direct`'s INTERRUPTED and try counts,
     the naps on quota, the connect back-offs, `fork`'s 20 tries, the 10 ms polls) is NR11's, NR12's and NR13's. Do not touch it here.
5. **Tests.**
   - Delete the suite's `retrying` helper. Its 26 call sites call directly.
   - `abi_conformance` asserts that no call in its sweep answers -16, and that `Status::from_code(-16)` is `None`.
   - Delete the host tests that still assert RETRY. NR1-NR8 rewrote the ones about behaviour; what is left asserts the constant.
6. **Reference docs.**
   - SYSCALLS.md: the status table loses its RETRY row and gets a note that -16 is retired. P8 in "Design principles". KW1's
     "Execution model of a syscall" says a slice that a concurrent call can invalidate waits for that call and is made again inside the
     kernel. "Copying from and to user memory" changes to match.
   - INVARIANTS: KW1 (:274), V4 (:174), and any row still naming RETRY.
   - `scripts/check_docs.py`'s `check_work_classes`, if it knows the word RETRY.
   - CONCURRENCY.md's "Where they apply" paragraph: the RETRY part of T354 is done. Change it in this PR, as a reference doc.
   - The specs were amended when the epic was filed. Do not touch them.

## Acceptance

- `grep -rn "Status::Retry\|status::RETRY" --include=*.rs` over the repo finds nothing outside the excluded meanings above. Add this
  as a `scripts/check_docs.py` check, so it stays so.
- The workspace builds, with every user crate compiling without the variant. This is the feature gate's job.
- `abi_conformance`'s -16 sweep passes, which needs a boot: the epic's smoke, not a local run. One `make kquick` of `abi_conformance`
  to watch it pass is fine.
- The suite has no `retrying` and no RETRY loop.
- `grep -rn pi_make_again` over the repo finds nothing, and the PI calls' settle remake is the dispatch loop's (test: a lock against a word
  another hart keeps storing to finishes once the stores stop; a deadline ends it with TIMED_OUT).
