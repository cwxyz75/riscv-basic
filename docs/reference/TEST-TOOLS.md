# Test tools

What each check is, how to run it and how to replay a failure. When and where a check runs is policy: `TESTING.md`.
Measured costs and first results are records (`docs/records/testing-2026-11-20.md`).

## The boot harness

`scripts/os_boot_test.py <kernel>` boots a kernel headlessly, reads the structured serial output (`##TEST` lines) and
exits with pass or fail. Its switches are environment variables:

| Variable | Meaning |
|---|---|
| `OS_SMP` | hart count |
| `OS_SHARD` | which part of the suite: `a`, `b`, `k` (below), `x` (the exhaustion boot: the kernel's own tests and `user_memory_is_refused_before_the_kernel_runs_dry` alone, no network or disks, 128 MiB unless `OS_RAM` says; T255), `e` (the end-of-range counter boot: no scheduler or SMP tests of the kernel's, the suite's `fetch_the_program_image` and `counters_refuse_at_their_end`, the kernel's leak checks and `counters_stop_at_the_end`; it needs `ff=` in `OS_BOOT_ARGS`, no network or disks; T261 A5), empty for all |
| `OS_DTB` | boot with this device tree (`-dtb`); `scripts/entropy_boot_test.py` (`make os-boot-test-entropy`, soak) uses a copy of QEMU's own with `/chosen/rng-seed` removed |
| `OS_LOAD` | the physical address the image was built for (`make os-boot-test-loadaddr` sets it): the kernel line carries `load=<address>` and the test `the_image_is_where_the_loader_put_it` compares it with where the early boot code found the image |
| `OS_RAM` | the RAM QEMU is given (`-m`; default `256M`); the harness also puts `ram=<size>` on the kernel line, and the kernel test `ram_matches_the_machine` checks the frame count against it |
| `OS_MACHINE` | the machine; default `virt,aia=aplic-imsic,iommu-sys=on` (the AIA and the platform IOMMU, both required by the kernel); only `os-boot-test-iommu-neg` sets it, to the machine without the IOMMU |
| `OS_PCI_TEST` | `0` leaves off the virtio-pci function behind the IOMMU (`virtio-rng-pci` at `00:04.0`, `iommu_platform=on`) that the suite's `iommu_*` tests drive by hand |
| `OS_CPU` | the CPU model; always `rva23s64` (the kernel refuses to boot below the profile); only `os-boot-test-cpu-neg` sets it, to `rv64` |
| `OS_BOOT_STALL` | seconds without output before a boot is called stalled (default 180) |
| `OS_BOOT_TIMEOUT` | the runaway ceiling in seconds (default 1800) |
| `OS_PROFILE=<file>` | append host seconds and guest ticks per test to a TSV |
| `OS_RECORD=<dir>`, `OS_REPLAY=<file>`, `OS_GDB=1` | record and replay (below) |
| `OS_HOST_STALL=<ms>[:<period ms>[:<seed>]]` | the host-stall injector (below): stop the emulator for `<ms>` at seeded moments about every `<period>` |
| `OS_DISK_THROTTLE=<drive>:<options>[;...]` | QEMU block throttling on a disk, by hand (below, "A slow or failing disk on cue") |

**A boot is judged on progress, not on total time.** A loaded host slows a healthy suite several times over, so the
harness fails a boot that prints nothing for the stall window, not one that is slow. A test must not assume the boot is
young either: a window on the RTC or on the clock since boot has to be wide.

Every failing boot leaves its serial log in `target/fail-logs/`.

## The suite and its shards

The suite is `init/src/bin/suite.rs`, run by the guest at boot. The guest filters by the `shard=` kernel argument and
the harness checks that each shard reported exactly its own tests.

| Shard | Holds | Machine |
|---|---|---|
| `a` | everything not in `b` or `c` | no network device |
| `b` | the `net_*` tests, the C sockets test, the three heaviest stress tests, the two swap tests (`committed_memory_beyond_ram_survives_on_swap`, `a_fork_child_on_swap_sees_its_snapshot`: about a minute each, they fill the machine; moved from `a` on 2026-12-03 when smoke a took 8:50 and b 5 minutes) and their prerequisite | network |
| `c` | the fifteen slowest tests of what was `a` (`SHARD_C_TESTS` in `scripts/os_boot_test.py`, the same list in the suite: `map_fixed_replace_is_atomic`, the volume manager's retry test, `cost_does_not_grow_with_the_number_of_objects` and twelve more, 126 of `a`'s 265 s on a developer's machine; moved from `a` on 2026-12-06 when smoke a was cancelled at its 10 minutes), their prerequisite and the kernel's own self-tests | no network device; no strict checks except that the volume manager's retry test did not skip |
| `k` | the Kernel tests only (`init/ktests.txt`: a test that needs no network or console service; the IOMMU tests among them start `devmgr`, and the block rig `blkd` on the PCI disks) and the kernel's own self-tests | the two PCI disks, no network |

A test that starts children carries its prerequisite along into its shard. `os_boot_test.py --selftest-k` proves the
harness fails a `k` boot that lacks a Kernel test or ran a System test.

| Target | What |
|---|---|
| `make os-boot-test-smoke-a`, `-b`, `-c` | one shard of the whole suite at four harts (`os-boot-test-smoke`: all three, one after the other) |
| `make os-ktest-small` | the kernel-only boot at one and two harts, without the tests marked `slow` |
| `make os-ktest-4` | the kernel-only boot at four harts, every Kernel test |
| `make os-ktest-release` | the kernel-only boot of the optimised build at four harts (CI: the job `kernel (ktest release)`; `os-ktest-release-content` is its own job, `kernel (ktest release content)`, since the two in one job took over 10 minutes, 2026-12-03) |
| `scripts/check_ecall.py DIR [--self-test]` | AB7: no embedded user program has an `ecall` instruction (every call goes through `libsys`); only `crash` is exempt (its AB8 test makes a call from outside the library on purpose); run by `os-ktest-release-content` |
| `cargo test -p libsys` | AB7: builds `libsys.so` and checks it (no relocations, a symbol per call in `abi::syscall::TABLE`, the data page's segment); the same check runs in the kernel's build script |
| `scripts/kaslr_check.py ELF` | HD3: ten boots of the kernel (each stopped at its `kaslr:` lines) show at least six slides, four direct-map bases and four kernel-stack window bases (OD293), and `kaslr=off` one layout; run by `os-ktest-small` |
| `scripts/unsafe_inventory.py [--list\|--check\|--self-test]` | KT14: every `unsafe` in `kernel/src` with a hash; the docs check fails for a block that is not in `docs/records/reviews/kt14-unsafe-audit.tsv` (a new or changed block is audited again) |
| `make os-ktest-shuffle` | AB8: the kernel-only boot (two harts) of a release build whose syscall numbers are shuffled by a seed (`ABI_SHUFFLE_SEED`): a program or kernel path that uses a literal number fails |
| `make os-ktest-entry-neg` | AB8: negative control `fault-skip-entry-check` (no `sepc` check); `child_faults_are_contained` must fail (the boot stops there) |
| kernel feature `wait-audit` (`cd kernel && cargo build --features wait-audit`, no target of its own) | WOB2 (C3b): at the end of every outermost section the kernel checks that no registered observer has a true predicate (`Registry::obs_audit_waiting`: a `Mask` or `Call` that should have been woken; a port's poller exempt) and panics with the first that has; a debug check, for a boot by hand, not in a gate |
| `make os-ktest-window-neg` | SFU6 (red smoke 47539347817, #836): negative control `fault-window-irq-on` (`irq::window` reads the hart's lock record with the caller's interrupts on, the order before the fix); the boot must stop with `##PANIC` on `HeldCell::with`'s "read with interrupts on" assertion, at the first window a kernel thread takes, so the fix is checked on every boot and not only on the rare one where a thread moved |
| `make os-ktest-exhaust` | T255: the exhaustion boot (`OS_SHARD=x`, 128 MiB, two harts): a job commits until NO_MEMORY, then calls that take only the kernel's heap are refused at the heap's gate (NO_MEMORY) after the commit refused a growth, and the frame ledger balances once all is back. A targeted boot, in neither smoke nor soak (the owner decides where it runs) |
| `make os-ktest-counters-end` | T261 A5 (CNT1, OD158 (2)), a **soak** target: the end-of-range counter boot (`OS_SHARD=e`, two harts) with every counter near the end of its range (`ff=`: thread ids, koids, object and handle generations, FP and vector tokens, a VMO family's slot generation, the family tags'). FP and vector processes keep their registers past the token end, VMO children and families are reused across their generation ends, user threads are made until NO_MEMORY at the thread ids' margin (a process start is then refused too, nothing charged), objects until NO_MEMORY at the koid's end; then the leak checks, and kernel threads are still made from the margin, the token counters have ended. About a minute; mutation-checked by hand (the koid admission off: the kernel panics at its debug check) |
| `make os-ktest-exhaust-neg` | T255: its negative control, `fault-heap-uncharged` (the heap tops its headroom up and charges what an allocation lacks with no charge); `user_memory_is_refused_before_the_kernel_runs_dry` must fail (the ledger's L7 catches it first) |
| `make os-ktest-release-content` | the kernel-only boot at four harts of a kernel with the release content (feature `release-suite`: no boot self-tests, no scheduler or SMP tests), run from the separately built suite (HD4 part 3) |
| `make kquick` | format, the pure kernel crates' host tests and the four-hart kernel-only boot: one targeted boot for a kernel change |
| `make os-release-smoke` | the release image boots to the shell and shows no test banners, and its symbol table holds no test-only code (`scripts/release_symbols.py`: the self-tests, the user-mode test driver, the SMP and scheduler tests are not compiled into a `release` kernel, HD4; the deny-list is in the script and its self-test plants a name) |
| `make home-boot-test` | the home computer boots and runs its checks |

After a passing boot the harness prints the suite's guest time and the six slowest tests.

## Finding a failure

**Which commit of an epic.** `make epic-bisect [TARGET=<target>]` (`scripts/epic_bisect.sh`) bisects the first-parent
commits from the epic's fork point on `origin/main` to `HEAD`, running one make target per step (default `os-ktest-4`).
It needs a clean tree and leaves the bisect open; `git bisect reset` returns to the branch.

**A boot that hangs.** The harness puts `stalldump` on the kernel line. A hart in its idle loop checks whether the console has printed nothing
for 30 s while every other hart is halted in its idle loop or passing through it (nothing runs and nothing is said: a hang with the harts parked, or one in
which they spin in the scheduler's idle path); if so the kernel prints, once per silence, lines
starting `stalldiag:` (`kernel/src/stalldiag.rs`): every hart's current thread, queue and next event, the scheduler's record of every thread
(state, park word, deadline), the pager table (waits, requests not written, wakes not yet issued), every thread registered on an object with
the object's signals now (a thread waiting for READABLE on an object that shows it is a lost wake), and the processes. A hart that idles with
nothing armed arms a heartbeat 10 s ahead so the check runs; a boot without the word arms and checks nothing. The harness separately asks
QEMU's monitor for each hart's mode, pc, `ra` and `sp` three times, half a second apart, when it declares a stall. (A test that sleeps for 30 s with everything idle, such as the swap tests under
host stalls, also prints a report: it is a look, not a failure.) (all harts in M-mode at one pc is OpenSBI's retentive suspend, a `wfi`).

**IOMMU faults.** The suite prints `iofaults: <test> <n>` for each test during which the IOMMU counted faults
(`debug_stat` 150) and `iofaults: suite <n>` for the whole test run (from the first test to the last; the kernel's own
boot self-test is outside it). `os_boot_test.py` fails a boot whose faults fall in a test that is not in its
`DELIBERATE_FAULT_TESTS`, or whose suite total is not the sum of the tests' (a fault between tests), and puts the total
on its pass line.

**Record and replay.** `OS_RECORD=<dir>` boots under QEMU's record mode and keeps the recording only when the boot
fails; `OS_REPLAY=<file>` replays it, and `OS_GDB=1` waits for gdb on :1234. Recording needs a boot with no network
device, so use `OS_SHARD=k` (the PCI disks go through QEMU's `blkreplay` filter). Record mode runs the harts in one TCG thread: a race that needs truly parallel
harts may not reproduce under it, and its instruction-counted time changes what timing-dependent tests see.

**A host pause or a kernel delay?** (T284) A bound on host time fails when the host does not run an emulated hart, and the boot used
to say nothing about whether that happened. Two tools now say it:

- *The host-stall injector* (`scripts/host_stall.py`): `OS_HOST_STALL=<ms>[:<period>[:<seed>]]` makes the harness stop the QEMU process
  (SIGSTOP) for `<ms>` milliseconds, then continue it, again and again, the gaps drawn uniformly from half to one and a half periods
  (default period 1000 ms, seed 1). Each stall goes into the serial log as `##HOSTSTALL <t> <ms>` (seconds since QEMU started, the
  measured stop). The kernel line gets `hoststall=<ms>:<period>`, and the guest's self-test `a_host_stall_is_seen_by_the_guest` (run only
  then) must see a stall land: a 1 ms sleep across which the clock jumped by the stall, with the detector showing it. The harness fails a
  boot with the variable set that made no stall or lacks that test. `host_stall.py --self-test` (the docs check) stops a child process
  that reads its clock and sees the gap, and sees none without the injector. Reproduce "a loaded host" on purpose with
  `OS_HOST_STALL=20:200 OS_SHARD=k OS_SMP=4`: the kernel before T284 failed `realtime_thread_stays_responsive_under_load` in every
  such boot.
- *The pause detector* (`kernel/src/pause.rs`, the rule in `kcore::pause`, `debug_stat` 216 to 218): per hart, how late its own timer
  interrupts came against what it programmed. A window of a timing test is covered by a pause only when **two harts** were later than
  the test's bound inside it (the one hart on a one-hart machine): a pause of the host stops every vCPU at once, while a kernel that
  holds interrupts off or waits for a lock in its timer handler does it on one hart. While a test measures, every hart keeps a deadline
  at most 1 ms ahead (the heartbeat, `pause::watch`, `debug_stat` 218), and after taking a timer interrupt a hart arms a 1 ms sentinel
  until its handler arms the next event, so a stopped hart is late for something wherever the stop lands (without these, stalls were
  seen to land between a taken interrupt and the re-arm, unseen). A hart that is late **now**, its armed interrupt overdue and not taken
  when the window is judged, counts as late inside it (T287: a window was judged while the host still had two harts stopped, and no ring
  had seen them yet). The negative controls of the latency probes (`the_latency_test_can_fail` and the user twin) do not give up on three
  covered windows: a covered window is no evidence either way, so they look for at most 200 windows and stop at the first kept one past
  their bound. The tests take a covered window again, print `##PAUSE <test> hart
  <h> late <us> us` for it, and fail after three covered windows in a row (`host pause: ...` in the message); a late window with no
  pause fails on the bound as before, and names a one-hart lateness it saw. Two planted delays are the controls, in
  `os-boot-test-sched-neg`: `fault-rt-wake-late` (every real-time wake 5 ms late, the interrupts on time) and
  `fault-rt-wake-late-irqoff` (the hart held 5 ms with interrupts off at every real-time wake); both must fail on the bound, with and
  without the injector (`OS_NEG_DETAIL` makes `--neg` insist on the failure's words). Under `-icount` with `sleep=off` at one hart the
  harness puts `guesttime` on the kernel line: nothing is excused there and the real-time probe's bound is 1 ms of guest time. What
  the two-hart rule still cannot tell from a pause is a kernel delay that shows on two harts at once (a lock held with interrupts off
  on one hart while another spins for it with interrupts off, for longer than the bound): only the three-in-a-row rule catches that,
  when it happens at every wake, and the `latency-trace` build (`make os-latency`) measures such spans directly. Record
  mode is a further discriminator: it runs every hart in one TCG thread, so a failure that also shows under `OS_RECORD` is not a pause
  of one hart.

**A late thread or a lost wake?** (T287) A test that waits for something to happen polls for it with a deadline far above any host
pause, instead of a fixed nap, and when the deadline passes it says which: the semaphore test (`once_and_semaphore`) has each worker
record how it took its permit (`kcore::usync::Took`: at once, after a wake, after a changed word, only after its futex wait timed out),
and fails "a lost wake" for a permit left with a worker asleep or taken only after a timeout, "a late thread" for a worker that never
began to wait. The protocol itself is checked on the host under loom and shuttle over a model futex built on the kernel's futex table
(`kcore/tests/usync_concurrency.rs`, part of `make os-models`). A test may print `##SLOW <test> <what>` for something that came late
without failing it (T167: a fresh user thread not running after 300 ticks, with its state, home, deadline, every hart's running thread,
next event and armed timer, and the pause record): the harness prints it as `note:` when the boot passes. `harts_go_offline_and_come_back`
says, when it fails, where each sleeper's timer sits, what each hart has armed, which harts are late now and the pause record of the
window: a stopped vCPU shows deadlines overdue on online harts, a timer left behind shows one on the offline hart.

On the development machine (macOS) the detector also showed the emulator taking a timer interrupt programmed T ahead about T / 2 late,
every time, with the hart running and interrupts on (a 3 ms sleep about 1.6 ms, a 10 ms slice end 5.04 to 5.09 ms): a host lateness that
the heartbeat keeps under a millisecond while a test measures.

**A slow or failing disk on cue** (T286). Storage timing is made deterministic with QEMU's own block features rather than a loaded
host. The kernel-only boot (`OS_SHARD=k`, with the disks) carries two fault disks besides the scratch and second disks: at `00:08.0` a
read-only disk of 1 MiB (`readonly=on`, so the device offers `VIRTIO_BLK_F_RO`) whose reads of sector 64 fail with EIO (a `blkdebug`
rule under `raw`), and at `00:09.0` a disk throttled to 2 KiB/s (`throttling.bps-total`: a request right after another waits about four
seconds, past `blkd`'s two, while the emulator runs on; a device reset drains a throttled request at once).
`blk_reports_read_only_io_errors_and_timeouts` asserts `ReadOnly`, `IoError` and `Timeout` on them and kills a driver while the device
holds its request; the harness fails a kernel-only boot that did not reach its end. Only that boot has them, and not under record
and replay (`blkreplay` reads its image node directly, past a drive's throttle, and the throttle's timers run on the host's clock): a System test (the
volume manager, a session) probes every disk and would pay the throttled one's seconds. By hand, `OS_DISK_THROTTLE=<drive>:<options>`
(`pd0` to `pd3`, several separated by `;`) adds `throttling.<option>` to a drive, e.g. `OS_DISK_THROTTLE=pd1:iops-total=4` makes the
second disk a slow one for the filesystem and volume-manager tests of shard a. `.github/actions/install-qemu/check-qemu.sh` checks
that CI's QEMU has the `blkdebug` driver.

**Repeat.** `make os-repeat TARGET=<target> N=<n>` runs a target N times, one at a time, prints `pass/N` and keeps the
serial log of every failing run in `target/repeat/`. Over a soak target this is a soak run (`TESTING.md` rule 6). The overnight
`overnight-repeat-smp` is `os-repeat` of `os-ktest-4`, the kernel-only boot at four harts that the epic gate runs (OD161), `N` times
(20 by default, about two hours on a hosted runner).

**Where a panic came from.** A kernel `##PANIC` line ends with `[stack 0x... 0x...]` (T266: whatever stack the panic ran on, found from `sp` by
`kcore::stackwalk`: a user or kernel thread's kernel stack, the hart's boot stack, which its idle loop runs on, or its emergency stack): the words on
that stack that point into the kernel's code, innermost first (the panic handler's own frames, then the return addresses of the calls that led
here, among a few stale ones). `python3 scripts/resolve_trace.py <kernel ELF> <log file>` names the symbol nearest each address (it needs only
`nm`); `llvm-addr2line -e <ELF> <addr>` gives the line. It is how a panic whose location is the standard library's (T233) is traced to its caller. Two debug detectors say more than where they fired
(T266): the big-lock spin panic (`has spun for ... 30 million iterations`) ends with `owner at the start: ..., owner takes since: <n>, waited <ms> ms` and a
reading (the lock is FIFO: the same owner with no take since held it the whole wait, at the site named, unless the host did not run its hart;
another owner means it passed through the harts queued ahead; takes since mean FIFO order broke), and the starvation watchdog counts a sample only
when the hart the thread waits on took an interrupt since the last one (`kcore::watchdog`), so `starved thread` means that hart ran and left the
thread, and `stalled hart` means it took no interrupt for 10 s.

**What outlived init.** When `no_process_or_vmo_survives_init` or `no_kernel_thread_survives_init` fails, the kernel prints `leak:` lines
first (T278): the live kernel objects by kind, every process left (its state, threads, handles by kind, job), and every thread that was not
there before init started, with its scheduler state and the kernel-text words on its stack as `[stack ...]` in **link** addresses (KASLR's
slide taken off), so `resolve_trace.py <ELF> 0x...` names them directly. `OS_SHOW=leak:` prints such lines from a passing run too.
`leak: dying <pid>` lines (T265) name every process on its way out, in the table or already out of it (a process the job still counts after
`teardown_take`): its stage (ending, closing handles, draining devices, freeing memory), the thread that noted it, and how long it has
been ending and out of the table (`kernel/src/user/dying.rs`). When `process_teardown_returns_every_frame` fails, it prints the per-hart
frame-cache fill, the heap's headroom, what it drew from the class-N reserve and its inline slab refills, the live kernel stacks, the
exited threads not yet reaped, the FP and vector records, and the **walk oracle** for the kernel-stack window: what a walk of the kernel's page
table finds under the window (`PageTable::frames_in_range`) against what the leak oracle's formula counts (`kcore::kwindow`, proved by Kani;
the boot self-test `kernel_windows_hold_what_their_formulas_say` and its twin after init check that the two agree). The heap has had no window
since T271 PR B: its frames are slabs and runs, which it counts itself (`heap::frames_held`). Since T303 the stack window has holes: a
trimmed slot keeps its tables and gives its pages back, and the formula is the mapped slots' pages and the tables of every slot made
(`debug_stat` 244 is that count, 246 the oracle from user mode, which `kernel_stack_slots_are_trimmed_when_idle` reads after a trim).

**The harness can see a failure.** `make os-boot-test-fail-demo` boots a kernel built with a deliberate fault and
requires the harness to fail it; CI runs it when the harness or the Makefile changed. It runs the fast kernel-only boot (`OS_SHARD=k OS_KFAST=1`, one hart):
the deliberate failure is a kernel test, and the unoptimised kernel takes minutes over the stress and swap tests (shard b, and the `slow` Kernel tests),
which is more silence than the stall limit allows.

## Measuring

`OS_PROFILE=<file>` on any boot appends per-test host seconds and guest ticks. `python3 scripts/profile_check.py [dir]`
times every phase of the gate and prints the slowest boots and tests. Re-measure before changing a budget or moving a
test between tiers, and put the numbers in a dated record.

**Lock-take counters (KSC1, OD275).** The kernel counts, per hart and per lock class, the takes, the contended takes and the time they waited, in
every build (`klock::stats`; read with `debug_stat` 310 to 315, SYSCALLS.md). The suite's `LockTakes` (`snapshot`, `delta`, `measure`) brackets a call
and returns what it cost per class, so a test asserts "this call takes `OBJ` n times": structural acceptance, never a timing. The counters are the
hart's, so a bracket on two or more harts also holds the takes of any thread that ran on that hart inside it (they only add: a test keeps the least
over attempts); a zero that must hold of the calling thread alone ("and no `AS`") is read from the takes charged to it (`debug_stat` 347 and 350),
as `lock_takes_are_counted_per_class` does since the red epic gate 47895947248. With
`--features latency-trace` the `latency:` report line also prints each syscall's call count and total time beside its big-lock wait and hold.

**The lock census (LA1, OD326).** With `census=on` on the kernel line (`scripts/os_boot_test.py` puts it on every boot that runs user code, except the instruction-count boot, `OS_BENCH_FULL`, and any run with `OS_CENSUS=0`; the release smoke has its own harness and does not) the kernel counts **every** lock take by class and by **path**, the path being what the hart was doing:
a system call (its number), the timer interrupt, a device interrupt, a page fault on the quiet or the full way, an FP or vector trap, any other exception, the return to user mode's tail, boot, the idle loop, or a kernel
thread (the collector, the console bridge; any other name is "other kernel thread", which the census prints so a missing name is seen). A second column counts the takes made while a per-hart cache refills or drains
(the heap's magazines, the frame cache, the slot cache), and each path has its entries (traps or calls that set its tag), so the census can say takes per call. The table is per hart (about 100 KiB, allocated
only when the census is on), written by its own hart with plain stores (no lock, no read-modify-write), summed over harts when printed. On the way to the exit device (a panic's too) the kernel prints one line per
non-zero cell, `LOCKCENSUS path=<name> class=<name> takes=<n> refill=<n>`, one per path with entries, `LOCKCENSUS path=<name> entries=<n>`, and `LOCKCENSUS end lines=<n>`; the harness refuses a census that was cut short and,
when `OS_CENSUS_OUT` names a file, appends the lines of every boot to it (CI sets it and keeps the file as the artifact `census-<job>`). `debug_stat` 351 to 353 read one cell (SYSCALLS.md). Tests: the host
test `klock/tests/census.rs` (the table's indexing), the suite's `lock_census_counts_by_path` (a Kernel test: 50 `handle_duplicate` and 50 `handle_close` move the cells of their own paths; negative control: set the
tag after the call's first lock take) and the kernel test `census_path_survives_a_switch` (`smp_tests.rs`: a thread's tag is back after a sleep; negative control: remove the restore in `thread::reschedule`) and `census_reap_has_its_own_path` (the free of a detached thread after a switch is counted under the path `switch_reap` and not under the resumed thread's tag; negative control: remove the `enter` in `thread::reap_prev`) and `census_reclaim_pass_has_its_own_path` (MLK3: `calls::reclaim_pass` run under a call's tag is counted under `reclaim_pass`, none under the call's; negative control: remove the `enter_pass_path` in `reclaim_pass`) and `census_call_tail_drain_has_its_own_path` (`iommu::drain` with a vector's work due is counted under `call_tail_drain`, none under the call's tag; negative control: remove the `enter` in `iommu::drain`). LGS3 (OD342) reads the census in the suite's `ledger_paths_take_no_job_lock` (a Kernel test: over 20 threads it spawns, each using the FP unit and touching a fresh stack page, `thread_spawn`, a full page fault and `fp_trap` take no `JOB`; `iodomain_grant_vector` none since boot; `process_exit`'s and `job_kill`'s takes of their own job's lock are printed). `JOB` (one lock per job record) is a per-instance class, so the allow-list does not cover it; `debug_stat` 355 counts each job's takes, and the suite's `process_churn_takes_no_ancestor_job_lock` (1,000 process creations and ends in a child of the root on two harts: no take of the root's) reads it. The other LGS3 Kernel tests: `ledger_charges_take_no_global_lock` (1,000 `channel_write` and `channel_read` pairs and 1,000 creates and closes, with a second hart doing the same: no take of `JOB`), `a_refusal_is_exact_with_stock_on_other_harts` (a job with an IPC-byte limit has stock left by three helper threads on the other harts, as many as the boot has; this hart's writes are refused exactly when the true usage would pass the limit) and `job_usage_is_exact` (the JOB topic's usage is the sum the test computes while other harts hold stock). The host counting test `ksys/tests/job_calls.rs` `process_churn_in_a_job_with_a_process_takes_no_obj_of_its_job_object` (a counting `SlotCells`: 1,000 create and exit pairs in a job that keeps a process take no `OBJ` of its job object or of the root's; the first process's two takes are its control; mutation-checked: without the `np_shown` skip it counts 2,000).

**The lock allow-list (LA2, OD326 (3), OD328).** `docs/reference/LOCK-ALLOW.md` names, for `OBJ0` and every class with one instance or a fixed handful, the (class, path) pairs a boot may take outside a refill, each with what allows it (an exception of SCHED-SMP-SPEC (e), an OD, or `to go: <ticket>`), and the number of call sites of each class's take entry points in `kernel/`, `ksys/`, `klock/` and `kcore/`. `scripts/lock_census.py` is its checker: `check LOG...` (a covered pair with takes that the list does not name fails; so does a census with no `end` line), `sites` (equal to the table passes, anything else fails: a new take site is refused, a removed one must lower the number in the same PR), `sites --list` (every site as `class, file:function`), `merge LOG...` (the cells of several censuses summed, TSV) and `--self-test`. `make docs-check` runs `sites` and `--self-test`; `scripts/os_boot_test.py` runs the `check` on every boot of its main run that has the census on (so every smoke job and `make epic-bisect`; not the `--neg` and expect-panic boots, whose kernels are built to fail), and a failure prints the pair, its takes and the path's entries. Negative controls (by hand, once each): a `bkl::section` added around a lookup fails `sites`; a `LOCKCENSUS path=event_signal class=Obj0 takes=1 refill=0` line added to a good census fails `check`.

## Host checks

| Target | What |
|---|---|
| `make test` | the host tests of every crate, and the demo pictures against the independent renderer |
| `make os-models` | the lock, latch, futex, park, idle and run-queue protocols under the loom and shuttle model checkers: `make os-models-loom` and `make os-models-shuttle` (the shuttle runs and the model checkers' negative controls), jobs of their own in CI: the loom runs in three since OD343 (as one job they ran 6 to 9.5 minutes and met its 10): `models` (`make os-models-loom-core`: the epoch scheme, the sweep's grace and the handle-table cell with their negative controls, the doorbell, the latch, the job head and its control; about 4 minutes), `models (loom, waits)` (`make os-models-loom-waits`: the ticket lock, the futex table, the user-space sync words, park, the FP claim, ran-on and the CPU clocks; about 5) and `models (loom, observers)` (`make os-models-loom-observers`: the observer lists, the hot creation and copy-on-write sync; about 4.5), `make os-models-loom` still the union of the three; and, since 2026-12-07, `models (shuttle, controls)` (`make os-models-shuttle-controls`: the negative controls of OSP4's timer, OSP3's sweep, the scheduler, KSC5's hart set, OF2's CPU clocks and OF3's port) and `models (shuttle, runs)` (`make os-models-shuttle-runs`: every shuttle run, with the controls of IOMMU7, OSP2's epoch scheme, OSP5's slot pool, process table and hot creation and OSP3's handle table); one shuttle job ran 7.5 to 8.5 minutes and met its 10 on slow runners. `make os-models-shuttle` is still the union of the two |
| `make os-models-futex` | OF4: the futex table's negative controls (the seven faults of `kcore`'s `fault-futex-*` features, each of which a model or loom or shuttle test must catch), jobs of their own in CI because eleven rebuilds of `kcore` do not fit `models`' budget: since 2026-12-07 two (`models (futex, attention and model)`: `make os-models-futex-model`, KSC2's attention word under loom with its controls, T335 F's, KSC6's and the futex model's host controls; `models (futex, requeue)`: `make os-models-futex-requeue`, the requeue controls under loom and shuttle), since 25 rebuilds in one job met its 10 minutes on a slow runner; `make os-models-futex` is their union; also KSC6's two host negative controls of the collector's model (`fault-collect-restart`: a pass restarted by a change of the graph; `fault-collect-help-whole`: a creating call that runs its whole pass in one round; both must fail `ksys/tests/collector_model.rs`) |
| MLK1 (OD344) frame and quiesce models | `kcore/tests/frame_concurrency.rs` (the last two drops, a pin against drops, pins, an allocation against a drop: loom and shuttle; negative control `fault-frame-plain-store`) and `kcore/tests/quiesce_concurrency.rs` (`kcore::quiesce::Gate`, the protocol that stops every other hart for the frame ledger's audit: Q1, no other hart is in a section while one has stopped them; two stoppers, a late hart; loom and shuttle; negative controls `fault-quiesce-no-wait` (loom, shuttle) and `fault-quiesce-generation-first` (shuttle, a fixed seed: the three-hart race needs about a million schedules)), both in `make os-models-loom` and `make os-models-shuttle-runs` |
| `make os-models-objects` | The object split's model checks, three CI jobs of their own since the OSP7 follow-up (`models (objects, slots)`: `make os-models-objects-slots`; `models (objects, process table)`: `os-models-objects-ptab`; `models (objects, in flight)`: `os-models-objects-inflight`; one job of them all met its 10 minutes): OSP5's `klock/tests/slot_pool_concurrency.rs` and `ptab_concurrency.rs` under loom with their negative controls (moved from `os-models-loom`, which was at its 10 minutes), and OSP6's (OD324): `kcore/tests/inflight_concurrency.rs` under loom and shuttle, and the negative controls: `fault-copy-no-barrier` (loom and shuttle) and `fault-takeout-no-shade` (shuttle, the take-out's shade alone) against it, `fault-uncounted-holder` and `fault-copy-no-barrier` against `kcore/tests/inflight_oracle.rs`, and `fault-collect-live-trigger` (KSC6's trigger on the live set) against `ksys/tests/collector_model.rs` |
| `make os-models-ledger` | LGS1's job ledger (OD340), a CI job of its own (`models (ledger)`): `kcore/tests/ledger_concurrency.rs` under loom and shuttle, and the negative controls: `fault-ledger-no-drain` and `fault-ledger-report-no-stock` against `kcore/tests/ledger_model.rs` (which runs with the host tests), `fault-ledger-check-then-add`, `fault-ledger-take-store` and `fault-ledger-take-no-busy` against `ledger_concurrency` under loom, and `fault-ledger-take-no-busy`, `fault-ledger-no-recheck`, `fault-ledger-clear-unversioned` and `fault-ledger-charge-no-remark` under shuttle; LGS3 (OD342): `kcore/tests/no_processes_concurrency.rs` under loom (a creator and an ender on one job and its parent: at quiescence every job object's NO_PROCESSES equals `processes == 0`) and its negative control `fault-np-no-reread` (no read of the count after the set), and `kcore/tests/job_walk_concurrency.rs` under shuttle (a walk of a job's subtree while a child of it dies and its slot is reused by a job made elsewhere with a process: the walk never yields the new job's process, and every use it took is given back) and its negative control `fault-job-walk-no-recheck` (no check, after the child's use is taken, that the child is still in the set). About five minutes, most of it the controls' rebuilds of `kcore` |
| `make os-models-machine` | LGS2's machine state (OD341), a CI job of its own (`models (machine)`; it was part of `models (ledger)` until the two sets of rebuilds met that job's 10 minutes): `kcore/tests/commit_counter_model.rs` and `heapacct_model.rs`, `commit_concurrency.rs` under loom and shuttle and `heapacct_concurrency.rs` under loom, and the negative controls: `fault-commit-no-sum` and `fault-commit-lower-no-drain` against `commit_counter_model`, `fault-commit-check-then-add` and `fault-commit-take-store` against `commit_concurrency` under loom, `fault-commit-no-recheck`, `fault-commit-settle-after-add`, `fault-commit-merge-unmarked`, `fault-commit-flush-outside-move`, `fault-machine-note-gives-up` and `fault-commit-drain-unmarked` under shuttle, `fault-heapacct-load-store` against `heapacct_concurrency`, and `swapmap_concurrency.rs` under shuttle with `fault-swapmap-sub-then-empty`. About five minutes, most of it the controls' rebuilds of `kcore` |
| `make os-aarch64-check` | the kernel compiles against the AArch64 stub (the architecture boundary is complete) |
| `make lint` | clippy with warnings denied: `lint-host` (the host crates) and `lint-target` (the home kernel, the user programs, the OS kernel with its panic-finding deny list) |
| `scripts/ci_changes.py [--self-test]` | SFU1: what a pull request touched, written to `changes`'s outputs: `os`, `home`, `smoke` and `docs_only` (the allow-list that decides whether a change is documentation-only, and the scan for the Markdown files code reads; it fails closed: `TESTING.md`, "The gates"). `--self-test` (the docs check and the `docs` job) is a table of path lists (a rename, an empty list, a workflow change) and the expected answer |
| `scripts/neg_control.sh MESSAGE cargo test ...` | SFU2: the one way the `Makefile` runs a negative control: it builds the test first (the compiler's output shown; a build that fails fails the control), then runs it, and it must fail |
| `make docs-check` | `scripts/check_docs.py` (documents, the decision log, the work queue, the testing tiers, the atomics allow-list, the architecture boundary, the workflows, the syscall-error table, and the SFU1 guards: every job of `ci.yml` needs `changes` and runs when it fails, the `docs` job never skips, the documentation-only allow-list admits nothing code builds or reads; `--self-test` plants each failure) the self-tests of the benchmark comparison and the packet-capture checker, and `scripts/refused_devices.py --self-test` (the boot harness refuses a command line that names a device which reads or reports memory at a physical address, `iommu-testdev`: IOMMU-SPEC amendment 2026-11-27 part 2, L7; the feature gate runs it too), and `scripts/host_cores.py --self-test` (a boot that would put more harts in flight than the host has cores is refused, and `chaos.py` packs its boots to fit: OD183; the feature gate runs it too); and the one-resolve rule of OSP1 (a handle is resolved by `kcore::ipc::resolve`, and an object is indexed in `kcore::ipc` and `kcore::object` only: `handles.get(`, `ktable.get(`, `objs.get(`, `reg.get(` and `Registry::get` anywhere else in `kcore`, `ksys` or `kernel` fail the check; `--self-test` plants each form) |
| `make build` | the OS kernel (with its user programs) and the home kernel, then `scripts/check_vector_codegen.py` (PL3): the built C code (Lua, the C tests) must hold vector instructions, so a `-march` that lost the V extension cannot pass silently |
| `cargo test -p kcore --test timer_model` | OF1 (TM1, TM2; OSP4): the kernel timers (`kcore::timer`: the bodies, the per-hart queues, driven by slot through `tests/timertab` as `kcore::ipc` drives them) against a reference of sorted expiries and an instants enumeration, over random create, set, cancel, take, expire, migrate and destroy with periods, slack, storms and clocks that jump, and an expiry's two steps apart (a pop whose raise waits while other calls run: the raise fires exactly the timers nothing touched since their pop): the signal, the exact periodic count (saturating), the queues, the lock-free hints and the audit (each entry against its body) agree after every step; the object-level calls (`kcore::ipc::timer_*`): the signal follows expiry, take, set and cancel, a closed timer is in no queue, the errors come in order, the charge and the credit; mutation-checked (a set that keeps the signal, a count that wraps, a destroy that leaves the slot, a raise that ignores the generation) |
| `cargo test -p kcore --test cpu_clock_model` | OF2 (TM3): the timer table's CPU clocks and the real scheduler (`Sched2` over the model run queues, virtual clock, one to four harts, one or two processes, each hart's interrupt up to 40 us late) driven as the kernel drives them, against a reference that knows only which thread ran when: a CPU timer is never early (the subject's reference CPU time has reached the deadline when it fires) and never later than the interrupt latency after it, `clock_time` equals the reference, the table's audit holds; hand-derived scenarios (a spinning and a sleeping thread, a process timer over three harts, a blocked thread, a deadline already reached, a subject that ends, the 256 bound, a full batch, a periodic timer counted in CPU time, the subject handle's errors), a counting allocator over the hook and the table's CPU paths (nothing allocates), and 300 random runs; mutation-checked (an alarm armed as wall time fails the sleeping-thread test and the random runs; a process alarm not divided by the threads running fails late; a charge that does not add to the process clock fails the process tests; an expiry that keeps a one-shot in the list fails the audit) |
| `RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test timer_concurrency --target-dir target/shuttle` | OF1 (TM1, TM2), OF2 (TM3), OSP4: over the host's per-object (`OBJ`) and per-hart (`TIMERQ`) locks, the lock-free look of the tick sees an arming that completed; both steps of an expiry (pop under `TIMERQ`, raise under `OBJ`) against cancel, against close, against take and against a set that re-homes the timer; two harts ticking while a timer is re-homed and closed (threads of their own, not one lock around the lot); a CPU timer set while the subject's charge looks for the alarm (the set sees the deadline reached or the charge sees the alarm, never neither); negative control `fault-timer-raise-under-timerq` (the raise under `TIMERQ`: shuttle finds the deadlock against a set's `OBJ` then `TIMERQ`); part of `make os-models` |
| `RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test cpu_clock_concurrency --target-dir target/loom` (and `--cfg shuttle`) | OF2 (TM3): the process CPU clocks' weak-memory orderings under loom (a deadline crossed between a charge and an arming is seen by one of them; a live clock is exact while other slots come and go; a stale tag names nothing once its slot is reused; the count of threads; a freed clock is not reused while a killed thread can still charge it; T335 F: the free list of slots never hands a slot out twice however pops and pushes race) and `set_cpu_alarm` against a thread pulled to another hart (set, cleared as expiry does, a deadline already reached) under shuttle; negative controls `fault-cpuclock-relaxed` (loom), `fault-clock-pop-aba` (loom: the free list without its count of changes) and `fault-cpu-alarm-no-retry` (shuttle) must fail it (`make os-models`) |
| `cargo test -p kcore --test hartset` (and `--test harts`) | KSC5, OD279 (SMP6): `HartSet` and `AtomicHartSet` against a `BTreeSet<u32>` over random operations at 1, 64, 65, 128 and 4096 harts (insert, remove, contains, count, iteration order, intersect, union, retain, the atomic set's drain, `iter_and` and `store_from`), a hart past the size panics, `checked_count`; and `harts.rs`: a device tree with 4097 usable harts is refused with a message that names both numbers, one with 4096 is taken whole, a disabled hart does not count. Also the 65 and 128 (130) hart rows of `sched2_kernel_walk`, `sched2_smp_model`, `sched_smp_model` and `asid_model`, and `ran_on_concurrency` with a set across two words (loom and shuttle). Negative control `fault-hartset-low-word` (a set that keeps only the harts below 64): run on the host against `sched2_kernel_walk`, `hartset` and `asid_model` in `make os-models`; it also fails the others and the loom case |
| `cargo test -p kcore --test job_members` | T335 F: a job's index of its processes (`Jobs::members`, `next_member`) against a scan of every process with `is_within`, on random trees of jobs with processes added and removed; mutation-checked by an `add_member` that leaves out the ancestors |
| `cargo test -p kcore --test port_model` | OF3 (PQ1): random runs of ports against a reference model (a list ordered by the step a thing became ready at): bind, unbind, re-arm, signals, `port_queue`, single and batch polls, handle closes; the ready list against the scan (P1) and the audit after every step, user packets and bindings in one first-come order, the charge exact against a quota ledger and the meter, the signal exact before and after the commit, the log overflow, and the cost units constant in the number of bindings; negative controls `fault-port-packet-twice`, `fault-port-no-credit`, `fault-port-binding-starves` must fail it (`make os-models`) |
| `cargo test -p kcore --test channel_model` | OF3 (WR1): WRITABLE on a channel end exactly when the peer's queue has room for a maximum-size message and a slot, and a maximum-size write succeeding exactly then; negative control `fault-writable-some-room` must fail it (`make os-models`) |
| `cargo test -p kcore --test observer_model` | WOB1 and WOB2 (WO1, C3b): the observer lists and stored signal words against a predicate oracle: one registry runs a random sequence (create, write, read, call, reply, close, replace, duplicate, transfer, bind, unbind, rearm, poll, queue, destroy, kill) with threads that block the way the kernel's waits do; after every step every thread woken has a true predicate or a removed handle, no sleeper has a true predicate (a port's poller behind the baton excepted), the ports' ready lists equal the scan of their bindings (and each changed port is in the answer), the walk also makes processes, threads and pressure objects and shares transaction ids between callers, and `Registry::obs_audit` holds (stored words, lists, call map); mutation checks by hand: a peer's word forgotten, a close that wakes nobody, a destruction that wakes nobody, a reply that wakes only one of its callers |
| `cargo test -p kcore --test observer_noalloc` | WOB1 (KT9): a counting allocator over a mutation that wakes observers and lists a binding, a call's reply, a handle removal and a destruction with observers and a binding: none allocates; an answer taken while another is out loses nothing; observing is refused while a binding list is behind |
| `RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test observer_concurrency --target-dir target/loom` (and `--cfg shuttle`) | WOB1 (PK1 per object): the real registry under one mutex with the real `Park` word: two waiters (one ends on a bit, one only when its handle is removed), a mutator and a closer; no waiter is left blocked, every list is empty at the end; negative controls in the test (a registration in a section of its own after the check, a wake decided outside the mutation's section) must be caught |
| `RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test port_concurrency --target-dir target/shuttle` | OF3 (PQ1): two posters, a signaller, a closer of a bound object and two consumers against the real port, each step a critical section with the kernel's commit: every packet delivered once, no registered waiter beside a readable port, the audit after every section, the credit exact at the end; negative controls `fault-port-packet-twice` and `fault-port-no-credit` must fail it (`make os-models`) |
| `cargo test -p kcore --test futex_model` | OF4 (F3, F4): the futex table against a reference list: keys (a shared key is the VMO and the offset, never the process: a private and a shared key with the same numbers never meet), wake and requeue with bitsets, stale-key leave by mark, the per-process index of shared sleepers; mutations `fault-futex-key-pid`, `fault-futex-requeue-loses` and `fault-futex-bitset-ignored` must each fail it (`make os-models`) |
| `cargo test -p kcore --test futex_requeue_concurrency` (loom, bound 3; and `RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test futex_requeue_concurrency --target-dir target/shuttle`) | OF4 (F4): a requeue between two buckets (one lock per bucket, lower first) against a waker of each word, a sleeper giving up, and a process that ends: every sleeper is woken, found or taken exactly once, the decision checked at the moment it is made; negative controls `fault-futex-requeue-two-phase`, `fault-futex-leave-no-search` and `fault-futex-destroy-one-pass` must each fail it under both checkers (`make os-models`) |
| `cargo test -p klock --test order` | the lock-order checker against the written table of SCHED-SMP-SPEC 3.3 (the classes that may be held twice, in ascending instance, include `FUTEX` for `futex_requeue`: OF4) |
| `cargo test -p klock --test epoch` | OSP2: the epoch scheme on the host: the epoch advances with every hart unpinned, an item is given back two epochs after its retire and not before, a pinned hart holds the epoch back, pins nest, a pin with preemption enabled panics, a switch point inside a pin panics through the held-lock checker, and with one hart pinned for ever a bag stops at its bound and reports it (INVARIANTS EP1) |
| `RUSTFLAGS="--cfg loom" cargo test -p klock --release --test epoch_concurrency --target-dir target/loom` (and `--cfg shuttle`) | OSP2: the epoch scheme's orderings: a reader that is inside a section and found an item never sees it given back. Negative controls (`make os-models-loom`, `make os-models-shuttle`; each must fail): `--features fault-epoch-reclaim-early` (given back one epoch after the retire), `fault-epoch-no-fence`, `fault-epoch-retire-no-fence` and `fault-epoch-advance-no-fence` (a pin, a retire, an advance without its fence: loom only, shuttle's memory is sequentially consistent), `fault-epoch-ignore-participant` (an advance that never looks at the last hart) |
| `cargo test -p kcore --test ledger_model` | LGS1 (OD313, OD340): the job ledger as atomic counters with a per-hart stock (`kcore::ledger`, the kernel's ledger since LGS3) against today's `kcore::job::Jobs` as the reference: random job creations and deaths, charges and credits of every resource on four simulated harts, limit changes (below usage too), device charges and drains, with the kernel's batches and with small batches and three cells; after every step the two answer every charge alike (a refusal of one is a refusal of the other), report the same usage, and no counter is above its limit while stock is held below it. Also a sibling's stock drained by a refusal, a lowered limit, a death, and the host count (10,000 charges and credits of one job on one hart walk the shared counters at most 10,000 / batch x 2 times). Negative controls (`make os-models-ledger`, each must fail): `--features fault-ledger-no-drain` (a refusal answered without draining), `fault-ledger-report-no-stock` (a report that forgets the stock) |
| `RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test ledger_concurrency --target-dir target/loom` (and `--cfg shuttle`) | LGS1: two harts charging one job near its limit with a third draining (no counter above the limit after any charge, the report exactly the charges that succeeded, nothing lost or doubled), a job's death against a sibling's refusal that drains its stock (the refusal is exact, no credit reaches the freed record), a credit being stocked against the first lowering of the job's limit below its usage and a credit that clears the over mark against a second lowering (no stock is left below a job above its limit), a charge to the counters against a lowering that looked before it landed (the job, above its new limit, stays marked), a credit's merge into a cell against a drain, and an eviction against the evicted job's death. Negative controls (`make os-models-ledger`): `--features fault-ledger-check-then-add` and `fault-ledger-take-store` (loom), `fault-ledger-take-no-busy`, `fault-ledger-no-recheck`, `fault-ledger-clear-unversioned` and `fault-ledger-charge-no-remark` (shuttle; loom catches them too). Seconds |
| `cargo test -p kcore --release --test commit_counter_model` | LGS2 (OD313, OD341): the machine's commit as a per-hart batched counter (`kcore::commit`) against an exact count: random charges, credits, partial and forced charges and limit changes on random harts, in the kernel's batch on four harts and in batches of 2 and 3; every charge gets the exact count's answer, the exact report is the count's after every step, and the pressure input's room is off the exact room by at most what the cells hold (and unmoved by a fill, flush or drain, `stock_transfers_do_not_move_the_input`); negative controls `fault-commit-no-sum` and `fault-commit-lower-no-drain` (`make os-models-ledger`) |
| `RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test commit_concurrency --target-dir target/loom` (and `--cfg shuttle`) | LGS2: two charges near the limit (one admitted), a stocked charge against a refusal that sums the per-hart parts (both admitted, none lost), a fill against a lowering (no stock left past the new limit) and the pressure input against a fill, a merge and a drain (no reading of a move half done); under shuttle only, the Fable review's races: a summing refusal against a merge and a stock taken between its add and its look (admitted), two summing refusals against each other's drains (both admitted), a flush against a drain (no reading of `stocked` below zero) and a note against a move whose end does not note (the cell at rest is the books'); negative controls `fault-commit-check-then-add`, `fault-commit-take-store` (loom), `fault-commit-no-recheck`, `fault-commit-settle-after-add`, `fault-commit-merge-unmarked`, `fault-commit-flush-outside-move`, `fault-machine-note-gives-up` and `fault-commit-drain-unmarked` (shuttle) |
| `RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test swapmap_concurrency --target-dir target/shuttle` | LGS2 (the Fable review): a swap area's death and its last slot's free, each against a reader holding a use of its own: no bitmap freed under the reader, the place's word intact, the area gone and its number attachable again; negative control `fault-swapmap-sub-then-empty` |
| `cargo test -p kcore --test heapacct_model` | LGS2: the heap's account as atomics (`AtomicHeapAccount`) against the locked `HeapAccount` it replaced, the same random payments, promised builds, undos, grants, settings of the promised part, give-backs, top-ups, surpluses, takes and repays: every answer and reading the reference's |
| `RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test heapacct_concurrency --target-dir target/loom` | LGS2: two payments for the last unit of headroom (one paid), a payment against a top-up and a grant (each lands once); negative control `fault-heapacct-load-store` |
| `RUSTFLAGS="--cfg loom" cargo test -p klock --release --test slot_pool_concurrency --target-dir target/loom` (and `--cfg shuttle`) | OSP5: the pool of free object slots (`klock::slotpool`: per-hart caches, the shared list under `SLOTLIST`, growth by a chunk under `SLOTGROW`, reuse through the epoch) against a reference allocator, with the kernel's code at small sizes: no slot handed out twice, none lost (every slot made is in a cache, on the list or held, exactly once), and a slot freed through the epoch never handed out while a pinned reader that saw its old object can reach it (loom: three models: the epoch, refills and growth, and a drain racing a refill, the drain counted so the model cannot pass without one; shuttle: those and a churn of three harts doing everything at once). Negative controls (`make os-models-objects` (loom), `make os-models-shuttle`; each must fail under both): `--features fault-slot-reuse-no-epoch` (a freed slot goes straight back to its hart's cache), `fault-slot-list-unlocked` (a refill reads the list under one take of its lock and cuts it under a second), `fault-slot-drain-unlocked` (a drain reads the head under one take and links its batch under a second). About a minute under loom |
| `RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test hot_create_concurrency --target-dir target/shuttle` | OSP5: creation and the last close with no `OBJ0` on several harts (`kcore::ipc::hot`): makers and a looker share no slot or koid and the ledger returns to zero; a hot `channel_create(hJ)` racing the close of the job's last handle and a `job_create` charges the job `hJ` named, answers BAD_HANDLE or goes to the full path, never the new job (`payer_take` holds a use of the job); lock-free admission beside the full path's admission, creation and promise keeps `live + promised` within the cap and the lists' room (KT9) and hands no koid out twice; a hot creation racing a sweep's start is never freed (SW1). Negative controls (`make os-models-shuttle`; each must fail): `--features fault-hot-payer-unheld` (no use of the job kept), `fault-hot-admit-no-slack` (`CREATE_SLACK` 0). Seconds |
| `RUSTFLAGS="--cfg loom" cargo test -p klock --release --test ptab_concurrency --target-dir target/loom` (and `--cfg shuttle`) | OSP5 item 3 (INVARIANTS PT1): the process table's lookup by id with no lock, in an epoch section, against an exit (the record unlinked under its shard's lock, retired, the epoch moved on by another hart, reclaimed) and against an insert into the same bucket: a lookup never returns a reclaimed record (the model marks a record when it is given back and keeps its memory until the end), finds a record whole or not at all, and always finds a record that stays; and (PT2) a walk concurrent with the exit (the walker's share of the owner's cell taken in its section, the teardown's `wait_walkers` before it vacates and re-arms the cell) never uses a vacated or re-armed cell, and no vacate happens with a share out. Negative controls (`make os-models-objects` (loom), `make os-models-shuttle`; each must fail): `--features fault-ptab-free-early` (the removed record given back at once, not through the epoch), `fault-ptab-publish-relaxed` (the record published with a `Relaxed` store: loom only, shuttle's memory is sequentially consistent) and `fault-ptab-vacate-no-wait` (the teardown vacates without waiting for the walkers) |
| `cargo test -p ksys --test proc_table` | OSP5 item 3: `ksys::ProcTable` against a reference map over random inserts, replaces and removes: pid order, `get`, `get_mut`, `range`, `len`, and the lock-free index (`head`: the id, the job, the address-space cell) in step after every step, no header for a process not in the table; the shard count is four per hart rounded up to a power of two |
| `cargo test -p svc --test no_timer_poll` | OF3 (WR1, T28): a grep-style check that `rt::service` has no timer poll for WRITABLE (only the retry of a reply refused for quota or memory and the hold timeout) and that no service has a wait for WRITABLE with a deadline |
| `cargo test -p kcore --test pressure_model` | T320: the memory-pressure level as a pure function (`kcore::pressure`): monotone in the available memory, hysteresis (one page back and forth at a mark never flaps), the marks of RAM sizes 64 MiB to 128 GiB in order with a band, the cell against the function over random readings, the ledger noting every kind of change of the commit into the cell; mutation-checked (a band of 0 fails three of its tests; `without_hysteresis` is the negative control the flap test is held against) |
| `cargo test -p proto --test memd` | T322: `memd`'s pure half (`proto::memd`): victim choice against a reference over random jobs (largest marked, ties by koid, never an unmarked job), the trim targets, the reactor against a clock (trim then kill at CRITICAL, one kill per settle time or relief, none at LOW, and a wake time that is never a deadline already past), the codecs and the decoders on malformed input; mutation-checked (ignoring the mark fails two tests, no grace or no settle fails one and four) |
| `memd_ends_only_a_marked_hog`, `memd_connection_classes_are_enforced`, `fsd_trims_its_cache_on_low`, `proc_meminfo_shows_commit_cache_and_swap` (`init`, kernel tests; the `MemdRig` helpers: a `memd` of the test's own with a control and an attach connection, scopes, forwarded client connections, `hello commit <pages>` hogs, `DiskRig::fsd_with` for an `fsd` that registers as a pager) | T322: at CRITICAL the marked hog ends and the other's commit is refused while the machine stays up and the level returns; each connection class refuses the others' requests; `fsd`'s job usage falls after LOW; the session's figures match the JOB topic of `object_get_info` and `/proc/meminfo` |
| `cargo test -p kcore --test reclaim_model` | T321 (PG3): the reclaim sweep (`Vmos::reclaim_scan`, `AddressSpace::age_vmo_pages`) against a page-by-page reference clock over a 150-page pager VMO under random supply, kernel reads, loads, stores, `vmo_write`, writeback begins and dones, and sweeps (aged mask, run of victims, used mask from the flags' snapshot, aging a downgrade batch iff a flag was set, PG2, the pager's job charge, the frames balance); mutation-checked (counting a dirty page clean fails it) |
| `cargo test -p ksys --test thread_set_model` | T191 (T310): a process's set of live threads (`Process::live_tids`) equals the thread records that name it, and `threads_alive()` is its length, after every step of 40 random runs of spawns (joinable and detached), exits and kills (a teardown walks the process's own set); mutation-checked (an exit that leaves the set alone fails it) |
| `cargo test -p ksys --test reclaim_calls` | T321 (PG3, TLB2, J6, COW1): `ksys::reclaim` over a store per family and real processes: a pass goes round three families and gives the frames and the job's pages back, the families go with the closed VMOs; a page mapped in two processes and in a PRIVATE child is aged in every mapping (one shootdown for each space that changed), a page used after the aging (the Svade fault) keeps its place and the rest of its run goes, and every mapping goes with a dropped page; mutation-checked (leaving out the shootdown fails it). `reclaim_model` also checks the idle backoff |
| `cargo test -p ksys --test nonpaged_calls` | T323 (PIN3): `job_set_nonpaged` needs the swap resource (MANAGE) and a job handle with SET_LIMITS, in order; the flag is the job's own, covers jobs made before and after, and is never cleared; the JOB topic of `object_get_info` reads it (`nonpaged`, `nonpaged_own`) |
| `cargo test -p ksys --test info_calls` | AC5 (P7, INVARIANTS H8): `object_get_info` for every kind and topic: each record's fields against the object's state, INSPECT needed and not for HANDLE_BASIC, WRONG_TYPE for a topic of another kind, INVALID_ARGS for an unknown topic, every prefix of every record with `avail` exact, a bad pointer writes nothing, handle 0 only for THREAD, a reading charges nothing and settles first; mutation-checked (a JOB read that skips INSPECT, handle 0 for every topic, a copy of the whole record whatever the size, a topic of another kind accepted, no settle) |
| `cargo test -p kcore --test pagemap_swap` | T323 (PIN4): the page index's swap slot against a reference over random operations (insert, swap out, swap in, remove, drain); `NONE` and `HOLE` keep their meaning; slots are not frames |
| `cargo test -p kcore --test vmo_swap` | T323 (PIN1, PIN4): the VMO layer over a page out on swap or a pinned frame: read, write and commit of a swapped page need the swap area's pager (`NeedPager`), a decommit of one reads zeros and credits its charge, a hidden-node merge keeps it, swap-out refuses a pinned page, a decommit keeps a pinned page and credits nothing for it; mutation-checked (merge, read check) |
| `cargo test -p kcore --test swap_model` | T324 (PIN4, PG1, J6): the swap-out and read-back protocol over a model of the kernel's page index, frames and slots, against a reference store of every page's content: write-out and read-back keep every byte, a failed write keeps the page and its frame, a page in transit that is stored to or snapshotted is not freed, a pinned or in-transit page is refused, the window bounds the writes in flight, a hidden-node page is taken by the sweep, a dead area fails only the pages on it, the commit limit counts live areas only, a VMO closed with a write in flight (or between its begin and its stage) leaks nothing, a frame someone holds is kept at the acknowledgement (mutation-checked), a decommit ends a write-out, a SNAPSHOT ends one, 40 seeds of 600 random steps with decommits; the negative control `freeing_the_frame_before_the_ack_loses_the_page` frees the frame before the acknowledgement (`#[should_panic]`); mutation-checked (a failed write committed, the transit not ended by `mark_written`) |
| `RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test swap_concurrency` | T324 (PG1, TLB2, COW1, `make os-models` runs it): a model over the real `PageMap` bits (the sweep's and the answer's steps are written out in the test; `swap_model` checks the real code) of a swap write-out racing a store through a cached translation and a SNAPSHOT (`cancel_all_transit`) never loses a store and never frees a frame the hidden node owns; negative controls: no shootdown, and a snapshot that leaves the transit alone |
| suite `committed_memory_beyond_ram_survives_on_swap`, `swapd_death_fails_only_the_pages_on_swap`, `a_fork_child_on_swap_sees_its_snapshot`, `swap_attach_and_done_check_their_arguments` | T324 (kernel boots, `slow` for the first three): a fake swap backend (`crash` 148: a process in a NONPAGED job keeping a page as one byte, so that the device is the size of the overcommit) behind `swap_attach` with a pad of committed frames making the machine small; a VMO beyond RAM is filled, written out and read back whole, a backend killed fails only the pages on it, a SNAPSHOT child's pages come back from swap; the calls' argument errors |
| `RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test reclaim_concurrency` | T321 (PG3, `make os-models` runs it): a reclaim drop racing a fault and a store never loses the store; the negative control (a dirty page dropped) must fail |
| `cargo test -p doofs --test cache` | T316: fsd's page cache (`doofs::cache`) against a fake kernel (pager VMOs, requests, supplies, decommits) over the real `Fs` on a memory disk: one supply per request, write-through with exactly the touched pages dropped, truncate and growth, the cap shared by every file, a page the kernel reclaimed asked for again, the file limit, failed requests, a refused invalidation, and a random model over 40 seeds that checks the invariants (FC1) after every step; mutation-checked by hand. The doofs power-cut harness and `fsck.doofs` are unchanged |
| `cargo test -p mapcore` | S11-MMAP: the C library's table of the pieces of its mappings (kinds, handles, what a cut gives back, which ranges are mapped) against a page-by-page reference, 200 random sequences, the pages given back checked exactly |
| `ctest mmap disk /mnt/store` (in `scripts/s4e_shell_test.py`) | T316: `libc/tests/c/mmap.c`'s disk mode on the volume: read-only and private mappings of a doofs file follow `pwrite`, `ftruncate` and unlink; the transcript is the host's (`libc/tests/c/mmap_disk.expected`); a SQLite database with `PRAGMA mmap_size` on the volume follows it, with the host `sqlite3`'s answers |
| `scripts/posix_tests.py [--list\|--self-test]` | S11-MMAP, S11-FORK: the Open POSIX Test Suite's `mmap`, `munmap`, `fork` and `pthread_atfork` conformance tests (LTP 20240524, fetched by `make fetch-third-party` as `posixtest`, pinned by sha256) built for the host with `libc/tests/c/pts.c`; prints the host's transcript, which the shell test requires `ctest pts` on the OS to print line for line. On a Linux host (CI) the transcripts of `ctest pts` and `ctest mmap` are built live and must equal the committed `pts.expected` and `mmap.expected`; on any other host (an Apple host fails `mmap/5-1` and `mmap/23-1`, and has other page sizes) the committed files are the oracle (the cases are `libc/tests/c/pts.list`, the others and why are `pts.skipped`). The framework's `output` stamps each line with the time, so the wrapper of each case defines `localtime` to return NULL (it then prints `[??:??:??]`), and the runner sets its standard output fully buffered so that a forked child's copy of the parent's buffer is flushed the same way on every host. The `fork` cases are run by `ctest pts` the same way: the child is a copy-on-write snapshot (`libc/src/fork.rs`), and the six fork cases have the verdict a Linux host gives (`pts.fork.expected`; the suite's `open_posix_fork_cases_match_the_host` compares it in the guest). The suite has no `mprotect` or `msync` tests: `libc/tests/c/mmap.c` (`ctest mmap`, its host transcript `mmap.expected`) covers those and files private and shared, two processes, `MAP_FIXED` over a mapping and the errors |
| `ctest pshared` (in `scripts/s4e_shell_test.py`) | OF5: `libc/tests/c/pshared.c`: a shared mutex, condition variable, barrier, read-write lock and semaphore between a process and its `fork` child (a `MAP_SHARED` mapping), a named semaphore, robust mutexes (`EOWNERDEAD`, `pthread_mutex_consistent`, `ENOTRECOVERABLE`, an owner that dies with a waiter, a thread that ends holding one), a PI mutex, `pthread_cond_broadcast` with the mutex held and let go (private and shared: the requeue), the header `sizeof`s (`_Static_assert`s, OS build only). The transcript is the host's (`libc/tests/c/pshared.expected`; `posix_tests.py --pshared-c`: on a Linux host (CI) it is built and run there and must equal the committed file; Apple's has no barriers, robust mutexes or unnamed process-shared semaphores, and runs the part it has). Ordered by pipes and the shared words, not by time; the shell test runs at `OS_SMP` harts (CI: one, two and four) |
| `ctest pts pshared` (in `scripts/s4e_shell_test.py`) | OF5: the Open POSIX Test Suite's `pthread_*attr_setpshared`, `sem_init` (and the optional `sem_open`, `sem_close`, `sem_unlink`, robust-mutex) directories (`libc/tests/c/pts.pshared.list`, minus `pts.pshared.skipped`), run as the `mmap` cases are, one process each. The step and the build of the cases exist only once `pts.pshared.expected` is committed (`posix_tests.py --pshared-write`, with the sources fetched and the output read): a case that does not compile against the C library's headers would stop the build of every program, and which ones those are is found by that run |
| `make os-miri` | Miri (nightly toolchain; soak): kcore's unit tests and frame-database model, and every test of `abi`, `ksys`, `klock` and `iommucore`. It is the six shards `make os-miri-1` .. `os-miri-6` one after the other (about six hours on a hosted runner); the soak runs each shard as its own job or piece ("Pieces of two hours") |

**The frame ledger audit (T294).** `kernel/src/ledger.rs` is the kernel's own check that every frame in use has an owner and that every owner is
charged to a job (INVARIANTS J6). `debug_stat` 230 runs it and answers 0, or the number of the identity that does not hold (1 a frame with no owner, 2
a frame no job paid for, 3 a process's tables beyond the pages it was charged), printing the reading. The reading is exact (one take of the object lock, the memory locks and the kernel table's lock, the processes on their way out counted as terms, the IOMMU's frames counted where they are taken) and a debug kernel runs it after every 16th process teardown and panics with the identity. The suite's
`the_frame_ledger_balances_while_memory_is_held_and_after_it_is_given_back` takes it with nothing running, with VMOs committed and mapped, with a
child alive and after everything is given back; `kernel_records_are_charged_for_what_they_hold` measures each kind of kernel record (thread,
VMO, mapping, process) against what its job was charged, with the heap leak oracle (`debug_stat` 109), so a record kind that is not charged fails;
`the_frame_ledger_is_exact_while_processes_are_torn_down` takes 400 audits while processes are being killed, and
`the_frame_ledger_balances_with_a_live_iommu_domain` one with a domain live.

**The fuzzer of the syscall layer.** `kfuzz-gen` generates call sequences from a model of what the process holds
(mostly valid, some near-valid, some garbage). `ksys/tests/fuzz.rs` runs them against the real syscall layer on the fake
machine and audits after every call: no panic, the frame database, every handle names a live object, reference counts
equal the handles and objects that name each object, the job ledger equals what is held, and nothing remains after
everything is closed. `cargo test` runs a few short sequences; `make os-fuzz-host` (overnight) runs many long ones in
the checked release build (`FUZZ_SEEDS`, `FUZZ_CALLS`). A failure prints its replay command
(`KFUZZ_SEEDS=<seed> KFUZZ_CALLS=<n> cargo test --profile release-checked -p ksys --test fuzz sequences`);
`KFUZZ_TRACE=1` prints every call.

The guest half is the program `init/src/bin/kfuzz.rs`: the same generator, its calls made through the system library against the real kernel, one seed per child process in a small job (the suite test `the_guest_fuzzer_leaves_nothing_behind` runs seeds 1 to 4 on every kernel boot; widen `SEEDS` there, or run the shard with a larger range, for a long hunt). A kernel panic is the boot test's `##PANIC`; after each child the job is killed and its counters (processes, threads, pages, jobs, objects, IPC bytes, kernel bytes) must settle at zero and the kernel heap must come back. A seed replays to the same calls (the window moves with ASLR, but the calls are relative to it).

**The allocation-failure sweep.** `ksys/tests/allocfail.rs` runs each scenario with its N-th allocation failing, for
every N until the scenario finishes without reaching it. Each case runs in a child process, because an infallible
allocation aborts on failure: a child that dies is reported with the scenario, the N and the frames of the failing
allocation. A child that survives must have returned NO_MEMORY from the call that met the failure, the same call must
succeed when repeated with memory, and the state must pass the fuzzer's audits. `cargo test` runs the one-failure mode;
`make os-allocfail` (overnight) adds the persistent mode, where every allocation from the N-th on fails.
The guest half (`make os-fault-alloc` family, `init/src/bin/suite.rs` "alloc sweep") does the same in the real kernel: the suite thread arms the
N-th allocation (`debug_stat` 200), runs a scenario, disarms (201) and checks that no VMO or object was left behind (204, 206, after a reachability
sweep, 205). The epilogue of every call (the wakes taken at the end of the section, cleanup, copy-on-write sync) is **counted**, not exempt: what it allocates is either
allocation-free (the observer lists, the address-space scratch), refused with `NO_MEMORY` at an R point, or in `heap::nofail` (class N, counted per file by
`scripts/check_docs.py`). After the one-failure sweep of a scenario a **persistent pass** (`debug_stat` 208) fails every class-R allocation from the
first on, with class N exempt as the reserve makes it: nothing may panic or leak. (A scenario that touches a lazily committed page is left out of
that pass: its fault ends the process, which is the right answer, and the process is the one running the suite.)
`KALLOC_SCENARIO=<name>` and `KALLOC_MAX=<n>` run one scenario; `KALLOC_CHILD=<scenario>:<n>[:persist]` replays one case.

**Bounded proofs (Kani, by hand, OD177, OD182).** `cargo kani -p kcore` proves the window formulas (`kcore::kwindow`); `cargo kani -p klock`
(about 75 s) proves the lock-order table and the held stack: the class order is strict and total and `Class::ALL` lists it; no sequence of
five operations (takes of any class and instance, and releases of any held entry, out of order too) lets `Held` accept a descending take or
hold a class more often than it may; and a release (`Held::release`, which `pop` asserts) succeeds exactly for a held entry or a `UART` one,
removing just that entry (`klock/src/lib.rs`, `mod proofs`; under `cfg(kani)` the held stack is 8 deep, which no sequence of the proofs
fills). Not in CI.

**Kernel stack depth (KT13, T289).** Three checks, from cheap to real. Clippy's `large_stack_frames` is denied at 1 KiB in `kernel`,
`ksys` and `kcore` (each has `clippy.toml`'s `stack-size-threshold`): its estimate is the sum of a function's MIR locals, about what an
unoptimised frame holds. `scripts/stack_allows.py` (part of the docs check; `--self-test` plants the refusals, `--list` prints every allow)
accepts an allow only as `KT13: boot or test only, on a stack nothing else is under` (a test file, or a function its `BOOT` list names) or
`KT13: a const fn that builds a static at compile time`; it refuses `KT13: audited` in every crate (no frame on a run-time path is left
over the estimate: T289). It also refuses a kernel crate (`kernel`, `ksys`, `kcore`) that the dev profile leaves unoptimised: the boots run the dev build, and `ksys` at opt-level 0 put a thread spawn's path (the exception room's slot allocation under `thread_spawn`) over the budget (OD343). The real depth is measured in every boot: `kernel_stack_budget` fails a thread that ended above 8 KiB of its
16 KiB stack (`thread::STACK_BUDGET`, the same in the debug and the optimised build); the line `kernel: deepest kernel stack use among ended
threads` leaves out the deliberate deep-stack test. By hand, `python3 scripts/stack_depth.py <kernel ELF> [--root NAME]... [--top N]
[--budget BYTES]` bounds the paths no boot takes, from the linked kernel itself: every function's frame from its prologue, the direct calls
(tail calls counted as calls), the deepest chain under `thread_bootstrap`, `user_thread_main` and `trap_handler` plus a nested trap on top;
indirect calls are not followed and recursion is cut and listed (`--self-test` checks the parser on a planted disassembly). Not in CI.

**Mutation testing.** `make os-mutants` (overnight; cargo-mutants) mutates `kcore`, `klock` and `iommucore` with their host tests as
the oracle. A survivor that is not in `mutants-accepted.txt` with a reason fails the run. `PKG=` and `SHARD=` run a slice.

**Coverage.** `make os-coverage` (overnight; cargo-llvm-cov) reports line and region coverage of the host tests of
`kcore`, `klock`, `iommucore`, `abi` and `ksys`. It is a report, never a gate: a number says where a test is missing, not that the
code is right.

## Kernel checks under QEMU

**Scaling check (T192, T310).** The suite test `cost_does_not_grow_with_the_number_of_objects` (a Kernel test, about 5 s of guest time) holds n objects of a kind (live threads, handles, mappings, port bindings, ready bindings, queued packets, child jobs and processes, wall and CPU timers, private and shared futex sleepers) and measures the retired instructions of an operation that involves them at a small and a large n (64 and 1024; 16 and 128 for jobs and CPU timers, 4 and 48 for processes, which the machine bounds; a kill of 100 and of 800 threads, per thread), printing `##BENCH scale_<row>_<operation>_<n>`. It fails when an operation grows by more than a quarter and by more than 4 instructions for each object added (a tree's depth stays under both; a scan of the objects does not), and a kill's cost per thread may not double; a kill of 800 threads must also end within 20 s of guest time. The counter is a hart's own, so the verdict is given on a one-hart boot (`make os-count`, exact under `-icount shift=0`, where it costs about a minute of the boot); at more harts the rows run and print only. Mutation-checked: with the port's key index taken out (`port_bind` back to a scan of every slot), `bindings/bind_unbind` fails at 37006 against 64392 instructions. Long tests print `progress: <test>: <what> (guest <ms> ms)` marks (`two_thousand_threads_live`, `thread_limit_and_slots_are_reused`, `thousands_of_threads_come_and_go`, `jobs_do_not_leak`, `benchmarks_run_and_report`), so that a stall report says where a test was.

**The collector's checks (KSC6, OD297, OD301).** Host: `ksys/tests/collector_model.rs` drives the real `UserState` with living and dying processes, garbage makers, creators short of room (`RoomWait`, `Registry::room_step`, `UserState::help_unit`) and the collector (`collect_unit`), against an independent reachability oracle (see INVARIANTS SW1 for what it asserts). Suite: `a_cycle_of_channels_is_freed_by_the_collector_and_no_call_pays_for_a_pass` (a Kernel test, tens of ms of guest time at four harts) makes cycles of channels until a pass is asked for, sleeps, and reads the counters below: the collector began a pass and ended one, no call began a pass or ran a slice, and the live objects came back to the count before. The scaling rows `exit_with_live_objects` (a started child is killed with n events live in this process: instructions from the kill to its end, less what the collector retired in the window) and `create_near_the_cap` (n events live and the object cap lowered to two above them, a create and a close; the old creating call ran a whole pass each time) are judged on the one-hart count boot with n up to 100,000 (the cap at 256 MiB gives 61,523) and run at 4,000 elsewhere. Every scaling row's figure leaves out what the collector thread retired in its window (`instr_per_op`, `debug_stat` 328), so a pass that a trigger asked for and that ran while the measured thread slept is not the operation's cost. **The in-flight collector (OSP6, OD324).** Host: `kcore/tests/inflight_oracle.rs` runs the in-flight pass (`kcore::collect::Pass`) and the whole-graph sweep (MM10, the reference model) side by side over the same random operations (writes with handles, calls, reads whole, too small, by transaction id and with a failed copy-out, duplicates, closes, clones and drains of tables, cycles, a counted kernel holder) and asserts after every one that they leave the same objects and that every in-flight count equals a scan of the queues (INVARIANTS IF1), then runs a pass a unit at a time with operations between its slices, and a directed case of a reader that takes a handle out of a queue between the roots and the flood. `kcore/tests/inflight_concurrency.rs` (loom and shuttle; shuttle runs random schedules and PCT) runs a pass beside a reader and a writer on the hot paths. `ksys/tests/collector_model.rs` `many_live_objects_do_not_hold_back_the_collection_of_cycles` holds 6,000 live events beside cycles and bounds the garbage. Suite: the scaling row `collect_with_live_objects` (n events live; a ring of 16 channels, each end in the next's queue, freed by the pass a killed child's teardown asks for: the collector's retired instructions over it) is judged with the other rows. Counters (`debug_stat`, every build): 320 passes begun by the collector, 321 by creating calls short of room, 322 and 323 the slices by each, 324 the passes ended, 325 the live objects, 326 1 while a pass runs or is asked for, 328 the instructions the collector retired in its units; 327 (test kernels and the release-suite kernel) sets the object cap to `a2` unless that is below the live and promised objects and answers the cap it replaced (`a2` = 0 reads it).

**Handle-table checks (OSP3, OD319).** Host: `kcore/tests/handle_model.rs` (a model of the table driven from two threads under shuttle: a close racing a lookup never yields a reclaimed object or more rights), `kcore/tests/hview_concurrency.rs` (the cell protocol under loom and shuttle; negative controls `fault-hview-no-fence`, `fault-hview-publish-first`, `fault-hview-no-recheck`, each must fail), `kcore/tests/slot_limbo.rs` (a freed object slot is reused only after the epoch gives it back), `kcore/tests/sweep_slices.rs` (an insert under `HT` from a second thread while a slice runs; negative control `fault-insert-no-shade`), `klock/tests/htcell.rs` (the `HtCell`, the directory's blocks, two tables in ascending order). The controls run in `make os-models-loom`, `os-models-shuttle` and the sweep control with the models. QEMU suite tests: `handle_lookups_take_no_lock` (KSC1 counters: `handle_duplicate` takes `HT` once and no `OBJ`; it still takes `OBJ0` until OSP5) and `a_handle_closed_by_a_sibling_mid_call_is_bad_handle`. Host tests cannot see a missing `HT` pre-lock (`HtCell::held` is true when no hooks are installed): only a boot does, through the `held_mut` assertion.

**The way in and out with no global lock (OSP7, OD325).** Suite: `object_calls_take_no_global_lock` (a Kernel test) counts exactly, four times each, the takes of `OBJ0` and `COLLECTOR` charged to the test's thread, its call server and its helper (`debug_stat` 347 to 349, the OSP7 follow-up: a take is charged to the thread its hart runs, so other threads and harts are out of the count by construction, and the readings' own two sections are counted exactly; an empty bracket must cost nothing more) over a `channel_call` and its reply (the server echoes it), a `channel_write` and a `channel_read`, two `event_signal`s, a `timer_set` and its expiry, raised by the tick while the thread polls the bound port, an `object_wait` on an event the helper signals, the RTC's alarm taken while the thread polls its interrupt object (a machine with no RTC window skips that part and says so), and a `handle_duplicate` (the full path) with its hot close: `OBJ0` and `COLLECTOR` are never taken, and the duplicate takes `OBJ0` exactly once, its own section. `lock_takes_are_counted_per_class` counts 1 for the pair since OSP7 (the entry and the return took four before). `debug_stat` 343 to 346 count the rare ways that still take the object lock and the notifies and expiries that took none. The cost row `call_with_objects_elsewhere` (16 and 4096 events live, and 64 other processes with no thread at both sizes: a `channel_call` round trip to a server thread) is judged with the other rows. Host: `klock/tests/order.rs` `the_route_table_lock_is_after_the_tables_and_before_the_objects`.

**Instruction counts.** `make os-count` boots the kernel-only shard at one hart under `-icount shift=0,sleep=off`, where the
guest's retired-instruction counter is deterministic, with no disks (`OS_DISK=0`: under `sleep=off` the guest's clock jumps to its next
timer deadline whenever it idles, so guest time bounds no host disk I/O and a disk test there times out at random; the harness refuses
`sleep=off` with disks, unless `OS_PCI_TEST=0`), and compares the suite's `##BENCH count_<name> <n> instr` lines
with `bench/counts.tsv`. A rise of more than 25 % fails (the slack absorbs the runner and unrelated changes, T223); a fall of more than 5 % is printed with a request to record it
(`make os-count-record`, then read the diff of the file). Record and compare in the same configuration (the `kfast` boot). The file holds the numbers of the CI run (2026-11-20: PL1 moved the test CPU to `rva23s64` and the kernel's code generation to the profile's extensions, and the epic gate's numbers then differed from a laptop's by up to 12 % in either direction, so the recorded values came from the gate's own log): a local `make os-count` is a reproduction, not the check.

**Benchmarks.** The suite prints `##BENCH <name> <ns> ns` lines (a malformed one fails the boot). Every boot runs the
benchmarks at a tenth of the iterations with sanity assertions only, so they cannot rot. `make os-bench` (soak) runs
them in full at one and four harts and compares with `bench/baseline.tsv` through `scripts/bench_compare.py`: a
threefold slowdown fails. The numbers are costs of the emulated machine and move with the host: read the ratios. Every run file
and baseline names where it was measured in `#@ machine:` and `#@ qemu:` lines (`bench_compare.py --provenance`; the make targets start
each run file with them, `make os-count-record` keeps them), and `bench_compare.py` says so when the run's machine or QEMU differs
from the baseline's, or when the baseline names neither (T195): a laptop's wall times against another machine's baseline were 1.2 to 3
times off, and one build's instruction counts under another QEMU 70% above `bench/counts.tsv`.
`pair_scaling_<kind>_n<N>` (futex and `channel_call` pairs, one, two and four) is the cost per round trip over all pairs;
`bench_compare.py` prints the scaling, the cost at one pair over the cost at N (SCHED-SMP-SPEC 5.2's figure, for reading), and `--scaling-floor bench/scaling.tsv` (on in `make os-bench`) fails if a recorded ratio falls below its floor. A floor row names its reference: the ratio is the cost at `ref_N` pairs on the `ref_label` boot over the cost at N on the row's boot, both from the same run file. `bench/scaling.tsv` compares each four-hart figure with the same series on the one-hart boot (`smp4 nN` over `smp1 nN`, the speed-up four harts give the same work), because on one hart every round trip blocks whatever the placement, while the four-hart one pair (and the futex two pairs) need not: the futex pair's two threads on two harts each see the other's store before sleeping, so neither blocks (5 to 17 us a round trip, against 44 us locally when it blocked), and a ratio over that figure fell tenfold with no regression (2026-11-28). The floors are tripwires for a collapse (about 60% of the lowest of the recorded runs: futex 1.2 at n2 and 1.0 at n4, `channel_call` 0.5 and 0.4), not the design's goals of 3.0 and 2.5, which are not gates (SCHED-SMP-SPEC amendment of 2026-11-24, T252); the file holds the runs. A wake cost that only the multi-hart boot pays trips the futex n4 row, and a dropped reschedule IPI stops the kernel at its starvation check; a slowdown both boots share cancels out of the ratio (the baseline's ratio sees it); a serialisation that still leaves four harts faster than one does not trip them, and no ratio of these figures separates it from the runs' spread (the mutation checks are in the file). `make os-latency` uses `bench/scaling-latency.tsv`: one four-hart boot, so `channel_call` over its four-hart one pair, and no futex row (the traced futex pair is not comparable). `rt_latency_p99` and `rt_latency_max` are the
real-time probe's lateness, printed by the kernel's scheduler test.

**The latency trace.** `make os-latency` (soak) builds the kernel with the `latency-trace` feature, runs the suite at
four harts and prints the longest interrupts-off span of any hart with where it began, and per syscall the big kernel
lock's hold and wait. The test `the_latency_trace_can_see_a_long_section` proves a planted section is reported. The run also
prints them as `##BENCH irq_off_max`, `bkl_hold_max` and, for the ten worst syscalls, `bkl_hold_max_sys<N>` and
`bkl_wait_max_sys<N>`, and compares the first two with `bench/latency.tsv` (`bench_compare.py`). Per syscall the `latency:` line's wait and hold of
the big lock are booked to the call, **sections after a switch included** (the call number goes with the thread when it is switched out and comes back when it is
switched in, SFU2; `kcore::latrace`, with a host test), so `(wait total + hold total) / total time` of a call that blocks is exact, not the lower bound it was
(KSC1). `make lint-target` (the `build` job) lints this feature's code (`cargo clippy --features latency-trace`) on every pull request.

**Schedule perturbation.** `make os-chaos` (overnight) boots the kernel-only shard on the `chaos` kernel, one boot per
seed in `CHAOS_SEEDS` and per hart count, with delays at lock, IPI, switch and user-return points. A failing seed is
named and its log kept under `target/chaos/`; `OS_CHAOS_POINTS=<mask>` (1 acquire, 2 release, 4 IPI, 8 switch, 16 user
return, 32 copy-out, 64 the stage boundaries of a process teardown) narrows the point. The boots run side by side only while their
harts fit the host's cores (OD183; "Running several boots at once"): the hart counts are 2, 4 and 8 on a host of eight cores or more,
and 2 and 4 elsewhere, which the run says first and last.

**The checked release kernel.** `make os-boot-test-checked` (overnight) runs the whole suite at four harts and the
kernel-only shard at one, two and eight on the `release-checked` profile: optimised, with debug assertions and
overflow checks on. The eight-hart boot runs at the host's cores when it has fewer than eight (OD183: four on a hosted runner), and
says so; its eight-hart form is a run on the owner's machine.

**The matrix and the negative controls** (soak): `os-boot-test` (the normal, fail-demo, round-robin and release
kernels), `os-boot-test-smp` (two and four harts), `os-boot-test-nodisk`,
`os-boot-test-cpu-neg` (a CPU without the profile ends in `##PANIC missing extension`), `os-boot-test-iommu-neg` (a machine without the platform IOMMU ends in `##PANIC ... no IOMMU`), `os-boot-test-overflow` (a kernel stack overflow and a fatal trap, each ending in its `##PANIC` report), `os-serial-test`, and the negative controls, each a kernel built with one
mechanism disabled that the suite must then fail: `os-boot-test-smp-neg` (since T303 also `fault-kstack-trim-no-shootdown`, a trim of
kernel-stack slots that frees their frames with no shootdown: the boot self-test `a_trimmed_kernel_stack_is_gone_from_every_hart` must fail), and, since T335 F, `fault-as-take-all`, a `process_map` that takes every process's address space again: the lock-order checker must stop the debug kernel at the third `AS` lock), `os-boot-test-sched-neg`, `os-boot-test-aia` (also the vector twins `fault-vector-no-unmask` and `fault-vector-no-repend`, which `pci_virtio_blk_interrupts_through_msix` must fail, and `fault-msiid-free-at-move`), `os-boot-test-iommu-bare` (`ddtp` Bare: `iommu_is_on_and_denies_by_default` must fail), `os-boot-test-iommu-inval`
(`fault-iommu-skip-inval`, an unmap without its invalidation and fence: `iodomain_unmap_stops_the_device` and, since IOMMU12,
the hostile-driver matrix's `hostile_dma_after_its_own_unmap` must fail),
`os-boot-test-iommu-msi` (`fault-iommu-msi-basic`, basic-translate MSI entries that pass the device's data word to the hart:
`msi_forgery_faults` must fail; `make os-models` also checks that the host model `iodomain_vectors_model` fails with it).
Every `--neg` control (`scripts/os_boot_test.py --neg KERNEL TEST[,TEST...]`) stops at the first FAIL line of a named
test (2026-11-28): the verdict is in, so the rest of the suite is not run. A control whose named test passes, crashes or hangs runs on
to the end or the stall, as before, so that a vacuous guard or a later hang is still seen.

**The network checks by tier.**

| Check | Tier | Where |
|---|---|---|
| `nettcp`, `netcore` TCP, `netwire::tcp`, the `netsim` lossy-link suite (reduced seeds), `dns`, `http1`, `sockshim`, `rngcore` | 0 | `make test` |
| the streams, sockets, random, fetch and `httpd` tests of the suite; `net_tcp_churn` in its short form | 1 | shard `b` |
| the bulk TCP tests behind the lossy relay (`make os-boot-test-lossy`, `LOSSY_SEEDS`), `net_tcp_churn` at full length, the `##BENCH tcp_*` lines | 2 | `make os-boot-test-lossy`, `make os-bench` |

## Running several boots at once

**Host ports.** The host side of the network tests the guest connects to (a TCP server, a scripted DNS server, an HTTP server, and a
port held bound but not listening, where the fetch test's connection is refused: `scripts/host_fixtures.py`) binds ports the host chooses,
one set per boot, and the kernel line tells the guest where they are (`hostports=<tcp>,<dns>,<http>,<refused>`, read as `debug_stat` 15).
The refused port is the harness's too: a fixed one (47899) was once the boot's own TCP server's port, and the fetch test and the host-server
test both failed (red epic gate 47906332086). The ports the host forwards into the guest were already chosen per boot. So two
network boots at once on one machine no longer collide (they did, at fixed ports 47802 to 47804, until T195); `host_fixtures.py
--self-test` (in the docs check) starts two sets at once and checks that their ports differ and that each answers on its own. A boot whose
guest ran the network tests must also have reached the fixtures: the harness fails it if the fetch or the host-server test skipped.

**Harts and cores** (OD183, the owner's answer to Q-HOSTCORES). A boot is refused before its QEMU starts when its harts, added to
those of the `qemu-system-riscv64` processes already running on the machine, would exceed the host's cores (`os.sched_getaffinity`,
else `os.cpu_count`). With more harts in flight than cores, each hand-over of the big lock waits for the host to run the next hart, and
boots stall or fail timing tests for no fault of the kernel (T266, "Fixer (2026-11-28)"). The refusal names the rule, the harts asked
for, the boots in flight with their pids and harts, and the cores, and the harness exits with status 3. A boot under instruction
counting (`OS_ICOUNT`, record and replay) counts as one, as QEMU runs all its harts on one thread. Every OS-track boot goes
through `scripts/host_cores.py` (`spawn`: the count, the decision and the exec under one lock shared by every checkout and user on the
machine): `os_boot_test.py` and the scripts built on it (`chaos.py`, `os_repeat.py`, `entropy_boot_test.py`), the serial sessions
(`s4a_serial_test.py` and the tests built on it), `kaslr_check.py`, `bench_release.py`, and the interactive `make os-run` and `make
os-release-run` (`host_cores.py --exec`). The exceptions run no hart: `entropy_boot_test.py`'s `dumpdtb` call, which writes the device
tree and exits, and the `-machine none` slirp of the network probes and the lossy relay. `scripts/chaos.py` packs its boots so the harts in flight never exceed the cores (a small boot may go
ahead of a large one by one seed at most), leaves out a hart count above the cores when it chose the counts, refuses one asked for with
`--smp`, refuses a run whose largest boot does not fit beside the boots already running, and stops when the harness refuses a boot;
each refusal exits 3. `make os-boot-test-checked` runs its eight-hart boot at `min(8, cores)`. `OS_ALLOW_OVERCOMMIT=1` lets an overcommitted boot run, for an experiment: the harness then says, at the
boot's start and at the end of the run, that the run is overcommitted and its timing results are not evidence. `host_cores.py
--self-test` (in the docs check and the feature gate) checks the rule, the parsing of QEMU's command lines, the packing, and
`chaos.py --dry-run` (the scheduler with made-up boots on a made-up host of four cores). On a hosted runner (four cores) every
target boots at four harts or fewer, one boot at a time; `SOAK_JOBS` above 1 runs targets side by side, and a boot whose harts do
not fit is refused: `tier.py` reports that target as REFUSED, not FAIL.

**Timing.** `make soak` runs its targets one at a time (`SOAK_JOBS`, default 1) and ends with one line per target: PASS or FAIL, its
wall time, and the log of a failing one under `target/tier/` (`scripts/tier.py run`). The tests follow the host's clock, so several
boots at once on one machine, or a machine doing anything else, report timing failures that are not bugs (the realtime and latency
bounds, the benchmark comparison): a larger `SOAK_JOBS` is a quick look, not a result to trust.

**Pieces of two hours** (STAB0). `make soak-piece PIECE=<soak target>` and `make overnight-piece PIECE=<overnight target>` run one
target of the tier, with its size where it has one: `CHAOS_SEEDS=A..B` for `os-chaos`, `N=<boots>` for `overnight-repeat-smp`,
`PKG=<crate> SHARD=k/n` for `os-mutants`. They refuse a target of another tier and a malformed size (`scripts/tier.py piece`). The
workflows run them in their `piece` job when the owner dispatches with inputs, each piece within 120 minutes:
`gh workflow run soak.yml --ref <branch> -f target=os-boot-test-smp`, `gh workflow run overnight.yml --ref <branch> -f
target=os-chaos -f chaos_seeds=1..10` (about 10 seeds a piece on a hosted runner, at two and four harts; `chaos.py` ends with the
seconds a seed took and how many seeds of that size fit 120 minutes on the host it ran on), `-f target=overnight-repeat-smp -f n=20`, `-f target=os-mutants -f pkg=kcore -f shard=3/8`.
Miri is six pieces, each within the 120 minutes with room: `-f target=os-miri-1` .. `-f target=os-miri-6` (T283; the whole
tier runs them as the six jobs of soak.yml's `miri` matrix). `make os-miri` runs all six for a local run, and is not a piece. The
shards are lists of test files in the Makefile, `MIRI_KSYS_n` for `ksys/tests/` and `MIRI_IOMMU_n` for `iommucore/tests/`; the
docs check refuses a file in no shard or in two, a crate (abi, kcore, klock) no shard runs, a shard that is not a soak piece, and a
`miri` matrix in soak.yml that is not the Makefile's shards. Their minutes on a hosted runner, at the slow end (the runners vary
by about two to one): from run 46186730721 (at 92f6c911) and earlier soaks for `ksys`, and for `iommucore` and `shootdown_model`
a laptop's Miri times 2.5 (the ratio of the two on `job_calls`):

| Shard | Minutes | What |
|---|---|---|
| `os-miri-1` | 60 | `ksys`: `iodomain_calls` (51 alone: `maps_and_unmaps_far_larger_than_a_step` 13, `vmo_create_dma_in_rows` 9), `create_calls`, `exception_calls`, `job_calls`, `pager_calls`, `place_anywhere` |
| `os-miri-2` | 50 | `ksys`: `fuzz` 14, `proc_calls` 8, `read_commit` 8, `ipc_calls` 4, `spawn_calls`, `start_calls`, `vmo_calls`, `wait_calls`, `allocfail` |
| `os-miri-3` | 35 | `ksys`'s `shootdown_model` 23, `info_calls` and its unit and doc tests, kcore's unit tests and frame model 2, `klock`, `iommucore`'s unit and doc tests and its `msi_model` 6, `vectors`, `accessors`, `sim_bringup`, `store_order` |
| `os-miri-4` | 65 | `iommucore`: `iopt_model` 42, `queues` 14, `ddt_model` 7 |
| `os-miri-5` | 65 | `iommucore`: `iova_props` 39, `sim_conformance` 25 |
| `os-miri-6` | 65 | `iommucore`: `walkers` 62 |

A new test file goes in a shard with room; one that would take a shard past about 75 minutes gets Miri-sized parameters
(`cfg!(miri)`, as `fuzz.rs`, `proc_calls.rs`, `shootdown_model.rs`, `iopt_model.rs`, `msi_model.rs` and `walkers.rs` have) or a shard of its own.
With no input a dispatch runs the whole tier as before. The docs check refuses any other trigger, any other input, a piece job without
its 120-minute limit or its guard, and a whole-tier job that would also run in a piece (`check_docs.py --self-test` plants each).

## CI's QEMU

CI boots on **QEMU 11.1.3**, the version the project develops on and the one the IOMMU facts were taken from
(`docs/records/notes/2026-11-25-iommu-qemu-facts.md`). It is not the distribution's package: Ubuntu 26.04 ships 10.2.1, whose `virt`
machine writes an `iommu-map` that leaves PCI requester id 0xffff outside the IOMMU, so the kernel (IOMMU-SPEC 2.2) keeps the PCI
windows closed and the IOMMU, MSI and device-capability tests fail. 11.1.0 is the first release with the single full entry.

**What is built.** `.github/actions/install-qemu/build-qemu.sh` pins the version, the tarball's sha256 (the same as Homebrew's
formula) and the fingerprint of the QEMU release key (`CEAC C9E1 5534 EBAB B82D 3FA0 3353 C9CE F108 B584`; the public key is
`qemu-release-key.asc` beside the script). It downloads the tarball from download.qemu.org, checks both before extracting it, and
builds `riscv64-softmmu` alone with `--without-default-features` plus TCG, slirp (`-netdev user`), pixman (`screendump`, ramfb) and the
system libfdt, with `--disable-download` (nothing is fetched at configure time); no GUI, VNC, docs, tools or guest agent, and
the UEFI images (about 300 MB) are deleted after the install. `-bios default` is the OpenSBI that ships with the release (1.8.1 in 11.1.3),
as on a developer's machine; the distribution's `opensbi` package is no longer installed.

**The cache.** The install prefix (`~/qemu`) is one Actions cache entry, keyed
`qemu-<version>-<distribution><release>-<arch>-<config>`, where `<config>` is a hash of the build script and the release key (so a new
version, checksum or configure flag is a new entry) and the distribution part follows the runner image whose libraries the binary
links against. The apt packages are cached by the same action, keyed by the distribution too. The install action
(`.github/actions/install-qemu`) has two modes:

- `mode: use` (default; every job that boots): restore the entry, install its run-time libraries from the apt cache, put it on the
  `PATH` and run `check-qemu.sh`. A miss **fails the job**; a job that boots never builds QEMU and never falls back to apt.
- `mode: fill` (the tool-build job only): look the entry up without downloading it; on a miss, build it (the build dependencies come
  through the same apt cache) and save it.

`check-qemu.sh` is the version assertion: the `qemu-system-riscv64` on the `PATH` must be `~/qemu/bin/qemu-system-riscv64` and must
print `QEMU emulator version 11.1.3` (the version is read from the build script, so the two cannot drift); it also requires each of the
`aia` and `iommu-sys` machine options, the `rva23s64` CPU and the `user` network backend. The action runs it after every restore, and
the smoke jobs `kernel (smoke a)`, `kernel (smoke b)` and `kernel (smoke c)` run it again as a step of their own.

**Who fills it.** GitHub scopes a cache to the ref that saved it: a run can restore entries of its own ref and of `main`, and a
pull request also those of its base branch. Two places build into the cache:

- **ci.yml's `qemu` job**, which every job that boots `needs` (the docs check refuses a booting job without it). On a warm cache it is
  a lookup (the job takes some tens of seconds with the runner's start, which every boot job now waits for); on a cold one it builds
  before any boot starts. So every smoke is correct with no step by hand, wherever
  it runs: a smoke dispatched on `epic/<name>` fills that epic's scope, the epic's pull request into `main` reads `main`'s entry (or
  builds into its own scope the first time), and the push to `main` that merges an epic fills `main`, after which every branch and
  pull request reads `main`'s entry. It is the tool-build exception to the gate's budget (`TESTING.md`, "Budgets"). The docs check
  also refuses, in `ci.yml`, `soak.yml` and `overnight.yml`, a job that boots without the install action (or with `qemu: 'false'`),
  and a job that uses CI's QEMU without needing this job (soak and overnight have their own `qemu` job).
- **`qemu.yml`**, which runs the same lookup-or-build and then checks the entry from a fresh runner as a boot job would (restore, the
  version assertion, the device tree's `iommu-map` must be the single full entry `<0 phandle 0 0x10000>`
  (`check-iommu-map.py`), the machine started with no kernel to OpenSBI's banner with the harness's devices and backends, the lossy
  relay's hub and socket backends, and record mode). It runs by itself on a push, to any branch but `main`, that changes
  `.github/actions/install-qemu/` or `qemu.yml`. On a feature branch that proves the build but warms only the branch itself (its
  pull request runs under `refs/pull/<n>/merge` and reads the base's entries, not the branch's); the push of the squash-merge then
  warms the epic. By hand: `gh workflow run qemu.yml --ref <branch>`.

**When to dispatch `qemu.yml` by hand.** Only to keep a cold build out of a smoke's wall time: before a smoke on an epic whose scope
has no entry (an epic cut before `main` had one, or after the entry was evicted: GitHub drops an entry unused for 7 days, and
evicts the least recently used first when the repository's 10 GB, shared with the Rust caches, is full), run
`gh workflow run qemu.yml --ref epic/<name>` and start the smoke when it is green. Nothing else needs it; a smoke without it is
still correct, only longer by the build (about 3 minutes cold, measured 2026-11-26).

**Changing the version.** Edit `QEMU_VERSION`, `QEMU_SHA256` (and the key file and `QEMU_KEY_FPR` if the release manager changed)
in `build-qemu.sh`; the key changes, the next tool-build job builds it, and `check-qemu.sh` then expects the new version.
