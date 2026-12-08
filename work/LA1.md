---
id: LA1
kind: slice
title: "lock-audit 1: every lock take counted by class and path; irq::without deleted, its callers on bkl::section; PROCS deleted"
area: sched
horizon: near
complexity: M
change_risk: M
epic: lock-audit
refs: [LA0, OD326, KSC1, SCHED-SMP-SPEC, docs/prompts/lock-audit.md]
---

**What.** OD326 (3) and (4); SCHED-SMP-SPEC amendment of 2026-12-07 (g). Three changes, none of which changes what any path locks.

### 1. `irq::without` deleted

`irq::without` ([irq.rs](kernel/src/arch/riscv64/irq.rs)) disables interrupts **and takes `OBJ0`**, which its name hides.
- Add `bkl::section(f)` in `kernel/src/bkl.rs`, with exactly `irq::without`'s body (the interrupts off, `bkl::lock`, the outermost
  commit and preemption point, the latency marks), and `#[track_caller]` kept.
- **Every** caller of `irq::without` (55 on 2026-12-07, tests included) calls `bkl::section` instead. No caller is converted to
  `irq::off` or to anything without the lock: that is the fix epics' work, each with its own design. A caller that seems not to
  need the lock is listed in the PR description for LA3 to LA6, and left on `bkl::section`.
- Delete `irq::without`, so a missed caller does not compile. Update every comment and document that names it (grep `without`
  in `kernel/`, `ksys/`, `docs/reference/`, `docs/prompts/`; not `docs/specs/` or `docs/records/`, which are the owner's and history).

### 2. The class `PROCS` deleted

`klock::Class::Procs` is declared and never taken. Delete it from `Class`, `Class::ALL` and every table indexed by class
(`klock/src/stats.rs` sizes from `ALL`). Classes are numbered by their place in the order; renumbering the later classes is
allowed (the numbers are not in the ABI; `debug_stat`'s per-class selectors take a class number, so update the suite's numbers and
`docs/reference/TEST-TOOLS.md` with them, or keep the numbers by leaving the slot unused: the engineer's choice, said in the PR).

### 3. The census: every lock take counted by class and by path

**Locking design.** The census adds **no lock**. Its state is per hart, written only by its own hart with interrupts off (a lock
take already runs with them off), and read by other harts only to print. It adds no atomic read-modify-write on any path.

- **The path tag.** `PerHart` gains `path: u16`, kept in an `AtomicU16` written with plain stores by the owning hart. Path ids:
  - `0..=127`: a system call, by its number in `abi` (the highest is 127 on 2026-12-07; size the range from `abi`'s largest
    number, so a new call needs no change here);
  - `128` timer interrupt, `129` device interrupt (external), `130` page fault on the quiet way, `131` page fault on the full way,
    `132` FP or vector trap, `133` any other exception, `134` the return to user mode's tail (`user::return_tail` and
    `return_tail_after`), `135` boot (before the first user thread runs), `136` the idle loop;
  - `137` onwards: one id per kind of kernel thread, by the `name` given to `thread::spawn` and its siblings (the collector, the
    pager and swap threads, the timer migration, the reaper, ...: list them from the spawn sites and give each an id; a thread whose
    name is not in the list gets `255`, "other kernel thread", and the census prints it so a missing name is seen).
- **Where the tag is set.**
  - The trap handler (`kernel/src/arch/riscv64/trap.rs`) saves the hart's tag in a local at entry, sets the trap's id (a system
    call: its number, read from the frame before anything takes a lock), and puts the saved tag back before it returns. An
    interrupt over kernel code therefore counts as the interrupt and leaves the interrupted path's tag as it was.
  - `user::return_tail` and `return_tail_after` set `134` and put the previous tag back when they end.
  - **A switch carries the tag with the thread**: `thread::reschedule` reads the hart's tag into a local before the switch, and
    writes it back after the switch returns (which happens when this thread runs again, on whatever hart). No field in `Context`,
    no table, no lock. A new thread's first run sets its own id in the entry trampoline (a user thread's first run: `134`; a kernel
    thread: its kind's id).
- **The refill column.** `PerHart` gains `refilling: u8`, a depth. The refill and drain functions of every per-hart cache that
  takes a shared lock (SCHED-SMP-SPEC amendment 2026-12-06 (e), exception 1) raise it on entry and lower it on exit: the heap's
  slab refill and drain, the frame cache's refill and drain (`kmem`), the slot cache's refill and drain (`klock::slotpool`), the
  kernel-stack slot cache. List them in the PR from the code. A take while `refilling > 0` is counted in the refill column.
- **The table.** One per hart: for each path id (`0..=255`) and each class, two `u64` (takes outside a refill, takes in one), plus
  one `u64` per path for its **entries** (each trap or call that set that tag, so the census can report takes per call). About
  100 KiB per hart with 24 classes; allocated only when the census is on.
- **On.** The kernel line word `census=on` (`dtb::boot_arg_present`). At boot, after the heap and before the first secondary
  hart starts, the boot hart allocates a table for every hart the device tree names and stores each pointer in that hart's
  `PerHart::census` (an `AtomicPtr`, set once, never freed). With the word absent every pointer is null and the cost is one load
  and a branch per lock take. The new atomic fields go in the C5 count of `scripts/check_docs.py` with the reason.
- **Counting.** `bkl::count_take` (every take of every class goes through it: the `klock` spin locks by `Machine::counted`,
  `OBJ0` and the console by their own takes) reads `census`; if not null, it adds one to `[path][class][refilling > 0]`, a plain
  load and store. The trap entry and the return tail add one to the path's entries when they set the tag.
- **Printing.** When the census is on, the kernel prints the whole table, summed over harts, on the way to the exit device (every
  boot ends there, pass or fail; a panic prints it too, after the panic message): one line per non-zero cell,
  `LOCKCENSUS path=<name> class=<name> takes=<n> refill=<n>`, and one per path with entries, `LOCKCENSUS path=<name> entries=<n>`,
  then `LOCKCENSUS end`. Path names: the call's name from `abi` (add a `name(n)` function there if there is none), or the trap
  kind's or thread kind's name. Class names: `Class`'s `Debug` name.
- **Reading one cell.** `debug_stat` 351: `a2` a path id, `a3` a class number: the takes outside refills summed over harts;
  352: the same, the refill column; 353: the entries of path `a2`. `docs/reference/TEST-TOOLS.md` and `SYSCALLS.md`'s
  `debug_stat` list gain them.
- **The smoke and the census.** Every QEMU boot of the epic gate that runs user code gets `census=on` on its kernel line
  (`scripts/os_boot_test.py`'s line builder), so the census covers every boot: the servers, the suite, the stress tests. The
  release smoke's boot does not: its timings stay clean. CI keeps every smoke job's `LOCKCENSUS` lines as an artifact
  (`actions/upload-artifact`, one file per job, named by job).

### Acceptance (written first)

- **Host (`klock`).** The table's indexing as a pure function: a take of class C on path P with refilling 0 and 1 lands in the right
  cell; a path id above 255 or a class number out of range is dropped, not written elsewhere.
- **Suite `lock_census_counts_by_path`** (skipped, with a line saying so, when `debug_stat` 353 reports the census off): read the
  cells, make 50 `handle_duplicate` and 50 `handle_close` calls, read again. The entries of `handle_duplicate` rose by at least 50;
  its `OBJ0` takes outside refills by at least 50 (it is a full-path call); `handle_close`'s entries by at least 50. A tag set at
  the wrong place (every take counted as a timer interrupt, or as the previous call) fails it. Watch it fail by setting the tag
  after the call's first lock take.
- **Kernel test `census_path_survives_a_switch`** (in `smp_tests.rs`, run by the kernel-only boots): a kernel thread sets its tag
  to a test id, sleeps 1 ms (a switch, perhaps to another hart), and checks the hart's tag is its id again; a second thread with
  another id runs meanwhile and checks its own. Watch it fail by removing the restore in `reschedule`.
- The epic's checkpoint smoke (hand-started once, after this PR merges) produces the census LA2 needs.

**Review.** **Fable** (it changes the trap entry, the switch and every `OBJ0` call site). **PR.** One PR into `epic/lock-audit`.
