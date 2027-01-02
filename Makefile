KERNEL_TARGET := riscv64gc-unknown-none-elf
# User space (DL2) is built on its own pinned nightly for our own target (`targets/`), into its own target directory (`init/.cargo/config.toml`).
USER_TARGET   := riscv64gc-unknown-riscv-os
USER_DIR      := target/user/$(USER_TARGET)
# The nightly user space is pinned to (`init/rust-toolchain.toml`): Miri runs on the same one.
MIRI_TOOLCHAIN := $(shell sed -n 's/^channel *= *"\(.*\)"/\1/p' init/rust-toolchain.toml)
HOME_ELF      := target/$(KERNEL_TARGET)/debug/home-kernel
QEMU          := qemu-system-riscv64
QEMU_FLAGS    := -machine virt -nographic -bios default

# The disk for SAVE/LOAD: a raw image on a virtio block device. The kernel's
# driver speaks the modern virtio-mmio transport, hence force-legacy=false.
DISK          := disk.img
DISK_FLAGS    := -global virtio-mmio.force-legacy=false -drive file=$(DISK),if=none,format=raw,id=hd0 -device virtio-blk-device,drive=hd0


.PHONY: os-prebuild os-prebuild-release os-prebuild-abi os-boot-test-sbi-console os-boot-test-entropy os-boot-test-loadaddr os-latency os-bench os-boot-test-overflow fetch-third-party suite-sources libc-gap
.PHONY: compile-tests compile-tests-kcore compile-tests-rest compile-models os-ktest-heap-refusal os-ktest-heap-refusal-neg os-models-pager-swap-2 os-models-objects-holds-2 os-count-2 os-ktest-shuffle-3 os-ktest-shuffle-4 os-boot-test-smoke-m os-boot-test-fail-demo-2 os-boot-test-fail-demo-3 os-models-fence-hview os-models-loom-core os-models-loom-waits os-models-loom-waits-2 os-models-loom-observers os-count-neg os-models-ledger os-models-ledger-2 os-models-machine os-models-jobs-swap os-models-objects os-models-objects-slots os-models-objects-slots-2 os-models-objects-ptab os-models-objects-ptab-2 os-models-objects-inflight os-models-objects-sweep os-ktest-window-neg os-boot-neg-avr6 os-boot-avr2 os-boot-avr3 os-boot-avr45 os-ktest-loader-neg os-ktest-big-threads soak-piece overnight-piece lint-host os-aarch64-check os-models os-models-loom os-models-shuttle os-models-shuttle-controls os-models-host-controls os-models-host-controls-rest os-models-shuttle-runs os-models-shuttle-runs-hot os-models-futex os-models-futex-model os-models-futex-requeue os-models-aread os-models-pager-swap os-models-pager-swap-2 os-models-port-waits os-models-shuttle-controls-2 os-models-host-controls-2 os-models-futex-requeue-2 os-models-aread-host os-models-loom-observers-controls os-models-objects-ttab os-models-objects-holds os-models-objects-holds-2 feature build lint-target hooks epic-bisect os-allocfail os-fuzz-host os-coverage os-mutants os-chaos smoke soak check-all overnight-repeat-smp os-boot-test-checked os-kchecked-build kernel-main kernel-fail lint-kernel os-repeat os-boot-test-fail-run os-ktest os-ktest-small os-ktest-2 os-ktest-4 os-ktest-4-swap os-ktest-release os-ktest-release-content os-ktest-shuffle os-ktest-entry-neg os-ktest-exhaust os-ktest-exhaust-neg os-ktest-counters-end kquick os-boot-test-smoke os-boot-test-smoke-a os-boot-test-smoke-b os-boot-test-smoke-c os-boot-test-smoke-g os-boot-test-smoke-h os-boot-test-smoke-i os-boot-test-smoke-j os-boot-test-smoke-l docs-check alloc-check alloc-check-strict os-boot-test-smp-neg help disk os-user kernel os-test os-miri os-miri-1 os-miri-2 os-miri-3 os-miri-4 os-miri-5 os-miri-6 os-boot-test os-boot-test-main os-boot-test-fail-demo os-boot-test-rr os-boot-test-release os-boot-test-smp os-boot-test-smp-neg os-boot-test-sched-neg os-boot-test-nodisk os-boot-test-aia os-boot-test-cpu-neg os-boot-test-iommu-neg os-boot-test-iommu-bare os-boot-test-iommu-inval os-boot-test-iommu-msi os-interactive os-shell-image os-repl-image os-run os-release os-release-run os-release-smoke os-serial-test os-auth-test test fmt fmt-check lint home-kernel home-run home-run-logo home-debug home-boot-test check os-boot-test-smoke-d os-boot-test-smoke-f os-ktest-4-2 os-ktest-4-swap-2 os-ktest-4-swap-3 os-ktest-4-swap-4 os-ktest-4-swap-3 os-ktest-4-swap-4 os-ktest-4-3 os-ktest-4-4 os-ktest-release-2 os-ktest-release-3 os-ktest-release-4 os-ktest-release-content-2 os-ktest-release-content-3 os-ktest-release-content-4 os-ktest-shuffle-2 os-ktest-small-2

help:
	@echo "make test       host tests for the home-computer crates (no QEMU needed)"
	@echo "make home-kernel  build the home-computer kernel ELF"
	@echo "make home-run     boot the home computer in QEMU (Ctrl-A then X to exit)"
	@echo "make home-run-logo boot with a graphics window (ramfb); press 2 at the menu for LOGO"
	@echo "make home-debug   boot paused with a gdb stub on :1234"
	@echo "make home-boot-test boot in QEMU non-interactively and check the output"
	@echo "make disk       create disk.img (2 MiB, for SAVE/LOAD) if it does not exist"
	@echo "make os-test     OS track: host tests, plus loom and shuttle (os-miri adds Miri)"
	@echo "make kernel      OS track: build the kernel (with the user programs)"
	@echo "make os-boot-test OS track: boot the kernel headlessly, check its structured output"
	@echo "make hooks      install the commit hook (format, docs check, alloc check, clippy); once per clone"
	@echo "make alloc-check the daemons' dependency closure links no alloc beyond docs/reference/ALLOC-ALLOW.md (FA2)"
	@echo "make alloc-check-strict  the same after cargo fetch; a crate with no source to verify fails (the feature gate)"
	@echo "make feature    the feature gate: what CI runs on a pull request into an epic branch (builds only: no tests, no QEMU)"
	@echo "make check      the epic gate (smoke): what CI runs on a pull request into main"

# The host tests' binaries, built and not run: the feature gate compiles only (OD405); `test` runs them in the epic gate. In two parts, so that
# CI's two halves stay inside a job's budget (TESTING.md, "Budgets"): `kcore` and the crates whose tests build it (`host`), and every other crate
# (`build (release)`). A crate of `test` goes in exactly one of the two lists (`scripts/check_job_coverage.py`).
COMPILE_PKGS_KCORE := -p kcore -p ksys -p klock -p unixshim
COMPILE_PKGS_REST := -p abi -p cfmt -p clockmodel -p data -p ish -p kfuzz-gen -p mapcore -p iommucore -p pcicore -p virtio -p netwire -p netcore -p netsim -p nettcp -p rngcore -p dynload -p os -p falloc -p failalloc -p filelock -p kshared -p sockshim -p stdiocore -p dns -p http1 -p supervise -p dhcp -p netring -p proto -p pidtable -p svc -p memfs -p mounts -p pathres -p profile -p fsfmt -p heapcore -p fdtable -p fdbundle -p waitcore -p sigwords -p doofs -p doofs-tools -p fileserver -p basic -p basic-script -p cartfs -p console -p turtle -p logo -p rv64 -p libsys

compile-tests: compile-tests-kcore compile-tests-rest

compile-tests-kcore:
	cargo test --no-run $(COMPILE_PKGS_KCORE)

compile-tests-rest:
	cargo test --no-run $(COMPILE_PKGS_REST)
	cargo test --no-run -p proto --features variant --test variant

# The loom and shuttle model tests, which `compile-tests` builds to nothing (Q-MODELGATE, OD519): `cargo check`, warnings as errors, no test run. The
# list is derived from the test files and this Makefile's model targets (`scripts/check_models.py --list`).
compile-models:
	python3 scripts/check_models.py

test:
	cargo test -p abi -p cfmt -p clockmodel -p data -p ish -p kcore -p ksys -p kfuzz-gen -p klock -p mapcore -p iommucore -p pcicore -p virtio -p netwire -p netcore -p netsim -p nettcp -p rngcore -p dynload -p os -p falloc -p failalloc -p filelock -p kshared -p sockshim -p stdiocore -p unixshim -p dns -p http1 -p supervise -p dhcp -p netring -p proto -p pidtable -p svc -p memfs -p mounts -p pathres -p profile -p fsfmt -p heapcore -p fdtable -p fdbundle -p waitcore -p sigwords -p doofs -p doofs-tools -p fileserver -p basic -p basic-script -p cartfs -p console -p turtle -p logo -p rv64 -p libsys
	# (the release half of falloc's `insert_reserved` contract: with no debug assertions a missed reserve is `Err(NoMemory)`, which the debug build panics on)
	cargo test -p falloc --release --test insert_reserved
	# (DL9: the changed file protocol's wire form, which only the `variant` build has)
	cargo test -p proto --features variant --test variant
	python3 home/scripts/verify_demo_images.py

fmt:
	cargo fmt --all

fmt-check:
	cargo fmt --all -- --check

# Clippy, in two halves: the host crates, then the crates built for the target (the home kernel, the user programs, the OS kernel).
# `lint` is both, and is what the commit hook runs (clippy does the whole of `cargo check`, so the hook needs no separate check).
lint: lint-host lint-target

lint-host:
	cargo clippy -p abi -p cfmt -p clockmodel -p data -p ish -p kcore -p ksys -p kfuzz-gen -p klock -p mapcore -p iommucore -p pcicore -p virtio -p netwire -p netcore -p netsim -p nettcp -p rngcore -p dynload -p os -p falloc -p failalloc -p filelock -p kshared -p sockshim -p stdiocore -p unixshim -p dns -p http1 -p supervise -p dhcp -p netring -p proto -p pidtable -p svc -p memfs -p mounts -p pathres -p profile -p fsfmt -p heapcore -p fdtable -p fdbundle -p waitcore -p sigwords -p doofs -p doofs-tools -p fileserver -p basic -p basic-script -p cartfs -p console -p turtle -p logo -p rv64 --all-targets -- -D warnings

lint-target:
	cd home/kernel && cargo clippy -- -D warnings
	# (user space's clippy is the pinned nightly's: `--no-deps`, so that the crates every build shares are linted once, by the host lint's stable clippy, and a newer nightly's new lints do not
	# fail them here; rt, oslibc and init, which only user space builds, are linted by the nightly's clippy)
	scripts/user_cargo.sh clippy --no-deps -p rt -p resolve -p oslibc -p init -- -D warnings
	# (DL6: `os` and the programs written on it)
	scripts/user_cargo.sh -C apps clippy --no-deps -p apps -p os -- -D warnings
	# (DL6: `libos.so`'s package, the same)
	scripts/user_cargo.sh -C libos clippy --no-deps -p libos -p rtcore -- -D warnings
	# (FA2: the daemons are a package of their own; the same clippy, from inside `daemons/`)
	scripts/user_cargo.sh -C daemons clippy --no-deps -p daemons -- -D warnings
	# (FA13's fault build, which only the soak boots: `rt`'s system half refuses allocations in it)
	scripts/user_cargo.sh -C daemons clippy --no-deps -p daemons --features fault-alloc-refuse-every -- -D warnings
	scripts/user_cargo.sh -C sysinit clippy --no-deps -p sysinit -- -D warnings
	# (DL8: the system set's tools, and `rt` as the system set builds it)
	scripts/user_cargo.sh -C systools clippy --no-deps -p systools -p rt -- -D warnings
	cd kernel && cargo clippy -- -D warnings
	# SFU2: the latency trace's code is linted on every pull request too (a stack-frame lint in `latency::report` was found only by hand, KSC1)
	cd kernel && cargo clippy --features latency-trace --target-dir ../target/clippy-latency -- -D warnings
	# AVR6b: the production configuration (no `test-knobs`: the knobs' code is out, the `cfg`s that gate it are checked as they are built)
	cd kernel && cargo clippy --no-default-features --features release --target-dir ../target/clippy-prod -- -D warnings

# The kernel crate's own clippy run (the panic-finding lints of KT3 are denied in its syscall, trap, memory and scheduler modules); `lint` runs it too.
lint-kernel:
	cd kernel && cargo clippy -- -D warnings

home-kernel:
	cd home/kernel && cargo build

# Created only if missing (no prerequisites), so your saved files are never wiped.
$(DISK):
	python3 home/scripts/disk.py new $(DISK)

disk: $(DISK)

home-run: home-kernel $(DISK)
	$(QEMU) $(QEMU_FLAGS) $(DISK_FLAGS) -kernel $(HOME_ELF)

# Same machine plus a framebuffer, shown in a window (QEMU picks the display
# backend). The serial console stays in this terminal; Ctrl-A then X quits.
# On macOS the Cocoa window can show the screen magnified 2x and cropped to one
# quadrant on a Retina display; zoom-to-fit scales the whole screen to the window.
ifeq ($(shell uname),Darwin)
LOGO_DISPLAY := -display cocoa,zoom-to-fit=on
endif

home-run-logo: home-kernel $(DISK)
	$(QEMU) -machine virt -bios default $(DISK_FLAGS) -device ramfb $(LOGO_DISPLAY) -serial mon:stdio -kernel $(HOME_ELF)

home-debug: home-kernel $(DISK)
	$(QEMU) $(QEMU_FLAGS) $(DISK_FLAGS) -kernel $(HOME_ELF) -s -S

home-boot-test: home-kernel
	python3 home/scripts/console_test.py $(HOME_ELF)
	python3 home/scripts/trap_test.py $(HOME_ELF)
	python3 home/scripts/basic_test.py $(HOME_ELF)
	python3 home/scripts/demo_test.py $(HOME_ELF)
	python3 home/scripts/menu_test.py $(HOME_ELF)
	python3 home/scripts/logo_test.py $(HOME_ELF)
	python3 home/scripts/jit_test.py $(HOME_ELF)
	python3 home/scripts/logo_diff_test.py $(HOME_ELF)
	python3 home/scripts/disk_test.py $(HOME_ELF)

# --- OS track (S-series; see OS-ARCHITECTURE.md) ---
OS_ELF      := target/$(KERNEL_TARGET)/debug/kernel
OS_FAIL_ELF := target/os-fail/$(KERNEL_TARGET)/debug/kernel
OS_RR_ELF   := target/os-rr/$(KERNEL_TARGET)/debug/kernel
OS_NOSHOOT_ELF := target/os-fault-shootdown/$(KERNEL_TARGET)/debug/kernel
OS_NOSATP_ELF  := target/os-fault-satp/$(KERNEL_TARGET)/debug/kernel
OS_NOCOWPROT_ELF := target/os-fault-cowprot/$(KERNEL_TARGET)/debug/kernel
OS_NODECOMMIT_ELF := target/os-fault-decommit/$(KERNEL_TARGET)/debug/kernel
OS_NOPROTSHOOT_ELF := target/os-fault-protshoot/$(KERNEL_TARGET)/debug/kernel
OS_ASTAKEALL_ELF := target/os-fault-astakeall/$(KERNEL_TARGET)/debug/kernel
OS_NOKTRIM_ELF := target/os-fault-ktrim/$(KERNEL_TARGET)/debug/kernel
OS_NOKILL_ELF  := target/os-fault-killipi/$(KERNEL_TARGET)/debug/kernel
OS_NOFPSAVE_ELF := target/os-fault-fpsave/$(KERNEL_TARGET)/debug/kernel
OS_NOCBZE_ELF := target/os-fault-cbze/$(KERNEL_TARGET)/debug/kernel
OS_NOTHREADEND_ELF := target/os-fault-thread-end/$(KERNEL_TARGET)/debug/kernel
OS_OMM4NOHELP_ELF := target/os-fault-omm4-no-help/$(KERNEL_TARGET)/debug/kernel
OS_OMM4POINT_ELF := target/os-fault-omm4-point-in-drop/$(KERNEL_TARGET)/debug/kernel
OS_NODEFERRED_ELF := target/os-fault-deferred/$(KERNEL_TARGET)/debug/kernel
OS_LATESTART_ELF := target/os-fault-start-after-wake/$(KERNEL_TARGET)/debug/kernel
OS_NODRAIN_ELF := target/os-fault-backstop-no-drain/$(KERNEL_TARGET)/debug/kernel
OS_AIAREADLOCKED_ELF := target/os-fault-aia-read-locked/$(KERNEL_TARGET)/debug/kernel
OS_NOBOOST_ELF := target/os-fault-no-boost/$(KERNEL_TARGET)/debug/kernel
OS_NOTICKARM_ELF := target/os-fault-no-tick-arm/$(KERNEL_TARGET)/debug/kernel
OS_NOCOLLBOOST_ELF := target/os-fault-coll-no-boost/$(KERNEL_TARGET)/debug/kernel
OS_NOCOLLTICKARM_ELF := target/os-fault-coll-no-tick-arm/$(KERNEL_TARGET)/debug/kernel
OS_NOREPEND_ELF := target/os-fault-repend/$(KERNEL_TARGET)/debug/kernel
OS_OVERFLOW_ELF := target/os-overflow/$(KERNEL_TARGET)/debug/kernel
OS_FATAL_ELF := target/os-fatal/$(KERNEL_TARGET)/debug/kernel
OS_NOUNMASK_ELF := target/os-fault-unmask/$(KERNEL_TARGET)/debug/kernel
OS_VNOUNMASK_ELF := target/os-fault-vunmask/$(KERNEL_TARGET)/debug/kernel
OS_VNOREPEND_ELF := target/os-fault-vrepend/$(KERNEL_TARGET)/debug/kernel
OS_NOMSIRETIRE_ELF := target/os-fault-msiid/$(KERNEL_TARGET)/debug/kernel
OS_NOFORCED_ELF := target/os-fault-forced/$(KERNEL_TARGET)/debug/kernel
OS_NOPOKE_ELF  := target/os-fault-poke/$(KERNEL_TARGET)/debug/kernel
OS_NOPULL_ELF  := target/os-fault-pull/$(KERNEL_TARGET)/debug/kernel
OS_EARLYREAP_ELF := target/os-fault-earlyreap/$(KERNEL_TARGET)/debug/kernel
OS_RTLATE_ELF := target/os-fault-rtlate/$(KERNEL_TARGET)/debug/kernel
OS_RTLATE_IRQOFF_ELF := target/os-fault-rtlate-irqoff/$(KERNEL_TARGET)/debug/kernel

# CI builds each kernel image once (the jobs `kernel (build)`, `kernel (build, release)` and `kernel (build, abi)` run the three targets
# below) and the boot jobs take it from there: with OS_PREBUILT=1 (set by `.github/actions/prebuilt-kernels`) the targets those jobs run
# build no kernel and no user program and boot what is under target/ (the harness still builds the host's fsck). Each boot job had spent about four of its ten minutes building the same image
# (TESTING.md, Budgets). `check_job_coverage.py` holds the boot jobs to it. Unset, every target builds what it boots, as ever.
UNLESS_PREBUILT := test -n "$(OS_PREBUILT)" ||

os-prebuild: suite-sources kernel-main
	cd kernel && cargo build --features latency-trace --target-dir ../target/os-kbig

os-prebuild-release: suite-sources
	scripts/user_cargo.sh build --release
	cd kernel && OS_USER_PROFILE=release cargo build --release --target-dir ../target/os-krelease
	cd kernel && OS_USER_PROFILE=release cargo build --release --no-default-features --features release-suite,test-knobs --target-dir ../target/os-krc

os-prebuild-abi: suite-sources
	ABI_SHUFFLE_SEED=ab8-seed scripts/user_cargo.sh build --release
	cd kernel && ABI_SHUFFLE_SEED=ab8-seed OS_USER_PROFILE=release cargo build --release --target-dir ../target/os-shuffle

# The OS kernel, plus a build with `fail-demo` (one test fails on purpose) that the
# boot test uses to prove it can see a failure.
# The user programs (init, crash) are built for the no-FPU user target and embedded in the
# kernel image, so they must exist before the kernel is built.
os-user:
	$(UNLESS_PREBUILT) scripts/user_cargo.sh build

# Only the normal kernel (what the smoke boot needs); `kernel` adds the fail-demo and round-robin builds.
kernel-main: os-user
	$(UNLESS_PREBUILT) (cd kernel && cargo build)

kernel-fail: os-user
	cd kernel && cargo build --features fail-demo --target-dir ../target/os-fail

kernel: kernel-main kernel-fail
	cd kernel && cargo build --features sched-round-robin --target-dir ../target/os-rr

# The model jobs rebuild a crate for every negative control (its fault feature), 30 s each on the runner with the release profile's one codegen unit (2026-12-18, the
# io-vmo-async epic's gate: `models (aread)` and `models (shuttle, controls)` were cancelled at 10 minutes). Sixteen units compile the same code about 2.3 times as fast
# and the loom and shuttle runs take as long (inflight_concurrency under loom: 107 s against 120 s); the setting is the model targets' alone (the kernel's build is not one).
os-models-%: export CARGO_PROFILE_RELEASE_CODEGEN_UNITS = 16

# Host tests of the OS crates: plain, then the same code under the loom and
# shuttle model checkers (separate target dirs: the cfg flags rebuild everything).
os-test:
	cargo test -p abi -p kcore -p ksys -p kfuzz-gen -p klock -p mapcore -p iommucore -p pcicore -p virtio
	$(MAKE) os-models
	$(MAKE) os-models-futex

# AR1 (OD143): the kernel compiles against the AArch64 stub in kernel/src/arch/aarch64 (no code is built or run for it).
os-aarch64-check:
	cd kernel && cargo check --target aarch64-unknown-none

# OF4's and NR10's negative controls, a job of their own (each rebuilds kcore with a fault feature, which the `models` job's budget cannot hold; TESTING.md, "Budgets"):
# a shared key with the pid in it, a requeue that loses a sleeper, a bitset that is ignored, a requeue that does not write the bucket it sent a sleeper to, and the PI
# queue's two (a hand-over that loses the record's owner, a queue with no priority levels) (the host models), and, under loom and shuttle, a requeue that lets go of
# its first bucket early and a requeue that does not record where it sent a sleeper
# Two CI jobs since 2026-12-07 (`models (futex, attention and model)`: os-models-futex-model; `models (futex, requeue)`: os-models-futex-requeue): 25
# rebuilds of kcore ran 7.5 to 10 minutes in one job and met its 10 on a slow runner (PR #894). The union is the same set, in the same order.
os-models-futex: os-models-futex-model os-models-futex-requeue os-models-futex-requeue-2

# KSC2's attention word (loom) and its controls, T335 F's and KSC6's controls, the futex model's host controls, and AVR6's starved-state controls (the pager wait list's,
# the dead-pager scan's, the fence model's and the port hook's controls are in `os-models-port-waits` since 2026-12-18)
os-models-futex-model:
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test attention_concurrency --target-dir target/loom
	# KSC2's negative controls: the process's attention word bumped before the mark, and a quiet return that compares before it publishes (loom)
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-attention-bump-first was not caught by attention_concurrency' cargo test -p kcore --release --features fault-attention-bump-first --test attention_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-attention-publish-late was not caught by attention_concurrency' cargo test -p kcore --release --features fault-attention-publish-late --test attention_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-attention-weak-fence-scan was not caught by attention_concurrency' cargo test -p kcore --release --features fault-attention-weak-fence-scan --test attention_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-attention-weak-fence-publish was not caught by attention_concurrency' cargo test -p kcore --release --features fault-attention-weak-fence-publish --test attention_concurrency --target-dir target/neg-loom
	# T335 F's negative control (in this target, the shorter job: the models job is held to 10 minutes): the process clocks' free list of slots without its count of changes (a slot handed out twice)
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-clock-pop-aba was not caught by cpu_clock_concurrency' cargo test -p kcore --release --features fault-clock-pop-aba --test cpu_clock_concurrency --target-dir target/neg-loom
	# KSC6's negative controls (OD301), host tests of the collector model: a pass that restarts when the graph changes (`fault-collect-restart`), and a creating call that runs its whole pass in its round (`fault-collect-help-whole`)
	@scripts/neg_control.sh 'fault-collect-restart was not caught by collector_model' cargo test -p ksys --features fault-collect-restart --test collector_model --target-dir target/neg-collect
	@scripts/neg_control.sh 'fault-collect-help-whole was not caught by collector_model' cargo test -p ksys --features fault-collect-help-whole --test collector_model --target-dir target/neg-collect
	@scripts/neg_control.sh 'fault-futex-key-pid was not caught by futex_model' cargo test -p kcore --features fault-futex-key-pid --test futex_model --target-dir target/neg-futex
	@scripts/neg_control.sh 'fault-futex-requeue-loses was not caught by futex_model' cargo test -p kcore --features fault-futex-requeue-loses --test futex_model --target-dir target/neg-futex
	@scripts/neg_control.sh 'fault-futex-bitset-ignored was not caught by futex_model' cargo test -p kcore --features fault-futex-bitset-ignored --test futex_model --target-dir target/neg-futex
	@scripts/neg_control.sh 'fault-futex-requeue-no-bucket was not caught by futex_model' cargo test -p kcore --features fault-futex-requeue-no-bucket --test futex_model --target-dir target/neg-futex
	@scripts/neg_control.sh 'fault-pi-handover-loses-owner was not caught by pifutex_model' cargo test -p kcore --features fault-pi-handover-loses-owner --test pifutex_model --target-dir target/neg-futex
	@scripts/neg_control.sh 'fault-pi-no-levels was not caught by pifutex_model' cargo test -p kcore --features fault-pi-no-levels --test pifutex_model --target-dir target/neg-futex
	# AVR6 (OD417): the starved state of a swap read: the entry's mark-then-count against the answer's count-then-marks (loom, shuttle), the reference machine of every state
	# of the table, and the protocol over `kcore::starved`'s rules with no deadline on the wait (shuttle)
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-starved-count-first was not caught by swap_starved_loom (loom)' cargo test -p kcore --release --features fault-starved-count-first --test swap_starved_loom --target-dir target/neg-loom
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-starved-count-first was not caught by swap_starved_loom (shuttle)' cargo test -p kcore --release --features fault-starved-count-first --test swap_starved_loom --target-dir target/neg-shuttle
	# DSC4 (OD428): a write seal that looks at the count of writable mappings in one hold and sets the seal in another (loom, shuttle)
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-seal-count-before-hold was not caught by seal_concurrency (loom)' cargo test -p kcore --release --features fault-seal-count-before-hold --test seal_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-seal-count-before-hold was not caught by seal_concurrency (shuttle)' cargo test -p kcore --release --features fault-seal-count-before-hold --test seal_concurrency --target-dir target/neg-shuttle

# The read request's models (AVR2, AVR6), a CI job of its own (`models (aread)`) since the io-vmo-async epic's gate: they were controls of `models (futex, attention and model)`,
# which the epic's 37 added controls took past its 10 minutes (TESTING.md, Budgets). The starved state of a swap read (loom, shuttle), the read request's state word (loom),
# the real step, enders and close of `ksys::aread` (shuttle), and the host controls of the calls over the pagers.
os-models-aread:
	# AVR2 (OD416, AR1): the read request's state word: the closer against an ender and a stepper at every boundary (loom, and shuttle), each of the word's three faults must be caught by the loom model
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-aread-complete-closed was not caught by aread_loom (loom)' cargo test -p kcore --release --features fault-aread-complete-closed --test aread_loom --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-aread-register-closed was not caught by aread_loom (loom)' cargo test -p kcore --release --features fault-aread-register-closed --test aread_loom --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-aread-free-stepping was not caught by aread_loom (loom)' cargo test -p kcore --release --features fault-aread-free-stepping --test aread_loom --target-dir target/neg-loom
	# (the real step, enders and close of `ksys::aread`, over the real pager object, index, records and page state, on shuttle threads: the positive run, then the same four faults; a registration that does not look again is a lost wake)
	RUSTFLAGS="--cfg shuttle" cargo test -p ksys --release --test aread_concurrency --target-dir target/shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-aread-no-relook was not caught by aread_concurrency' cargo test -p ksys --release --features fault-aread-no-relook --test aread_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-aread-complete-closed was not caught by aread_concurrency' cargo test -p ksys --release --features fault-aread-complete-closed --test aread_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-aread-register-closed was not caught by aread_concurrency' cargo test -p ksys --release --features fault-aread-register-closed --test aread_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-aread-free-stepping was not caught by aread_concurrency' cargo test -p ksys --release --features fault-aread-free-stepping --test aread_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-aread-no-gone-note was not caught by aread_concurrency' cargo test -p ksys --release --features fault-aread-no-gone-note --test aread_concurrency --target-dir target/neg-shuttle

# The host controls of the calls over the pagers, from `os-models-aread`, a CI job of its own (`models (aread, host)`) since 2026-12-18, the io-vmo-async epic's gate (`os-models-aread` was cancelled at 10 minutes; TESTING.md, Budgets).
os-models-aread-host:
	# (the calls over the host's pagers: an ender that hands its requests to no step, a free that credits nothing, a completion that raises no signal, a close that leaves the node in the index)
	@scripts/neg_control.sh 'fault-aread-no-step was not caught by aread_calls' cargo test -p ksys --features fault-aread-no-step --test aread_calls --test aread_model --target-dir target/neg-host
	@scripts/neg_control.sh 'fault-aread-no-credit was not caught by aread_calls' cargo test -p ksys --features fault-aread-no-credit --test aread_calls --test aread_model --target-dir target/neg-host
	@scripts/neg_control.sh 'fault-aread-no-raise was not caught by aread_calls' cargo test -p ksys --features fault-aread-no-raise --test aread_calls --test aread_model --target-dir target/neg-host
	@scripts/neg_control.sh 'fault-aread-no-unlink was not caught by aread_calls' cargo test -p ksys --features fault-aread-no-unlink --test aread_calls --test aread_model --target-dir target/neg-host
	@scripts/neg_control.sh 'fault-aread-no-gone-note was not caught by aread_calls' cargo test -p ksys --features fault-aread-no-gone-note --test aread_calls --test aread_model --target-dir target/neg-host
	@scripts/neg_control.sh 'fault-aread-walks-index was not caught by aread_steps' cargo test -p ksys --release --features fault-aread-walks-index --test aread_steps --target-dir target/neg-host

# The pager's and the swap's host and shuttle controls from the io-vmo-async epic, a CI job of its own (`models (pager, swap)`; TESTING.md, Budgets): the pager's events and index,
# the swap read's flush and events, the table allocation failures and the pager calls.
os-models-pager-swap:
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-pager-mark-load-first was not caught by pager_events_loom (shuttle)' cargo test -p kcore --release --features fault-pager-mark-load-first --test pager_events_loom --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-pager-end-before-alive was not caught by pager_events_loom (shuttle)' cargo test -p kcore --release --features fault-pager-end-before-alive --test pager_events_loom --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-grant-link-after-check was not caught by grant_loom (shuttle)' cargo test -p kcore --release --features fault-grant-link-after-check --test grant_loom --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-grant-link-after-check was not caught by grant_loom (loom)' cargo test -p kcore --release --features fault-grant-link-after-check --test grant_loom --target-dir target/neg-loom
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-trap-transit-keeps-grant was not caught by trap_concurrency (shuttle)' cargo test -p kcore --release --features fault-trap-transit-keeps-grant --test trap_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-trap-transit-keeps-grant was not caught by trap_concurrency (loom)' cargo test -p kcore --release --features fault-trap-transit-keeps-grant --test trap_concurrency --target-dir target/neg-loom
	@scripts/neg_control.sh 'fault-pager-range-from-first was not caught by pager_index' cargo test -p kcore --release --features fault-pager-range-from-first --test pager_index --target-dir target/neg-host
	@scripts/neg_control.sh 'fault-pager-no-handover was not caught by pager_index' cargo test -p kcore --release --features fault-pager-no-handover --test pager_index --target-dir target/neg-host
	@scripts/neg_control.sh 'fault-pager-no-resend was not caught by pager_grant_word' cargo test -p kcore --release --features fault-pager-no-resend --test pager_grant_word --target-dir target/neg-host
	@scripts/neg_control.sh 'fault-pager-no-flush-after-read was not caught by pager_events' cargo test -p ksys --features fault-pager-no-flush-after-read --test pager_events --target-dir target/neg-host
	@scripts/neg_control.sh 'fault-pager-no-again was not caught by pager_events' cargo test -p ksys --features fault-pager-no-again --test pager_events --target-dir target/neg-host
	@scripts/neg_control.sh 'fault-pager-refused-sticky was not caught by pager_events' cargo test -p ksys --features fault-pager-refused-sticky --test pager_events --target-dir target/neg-host

# The second half of `os-models-pager-swap` (from the area's controls on), a CI job of its own (`models (pager, swap, 2)`) since 2026-12-28, the sockets epic's gate: the whole was cancelled at its 10 minutes (TESTING.md, Budgets).
os-models-pager-swap-2:
	@scripts/neg_control.sh 'fault-area-no-again was not caught by swap_flush' cargo test -p ksys --features fault-area-no-again --test swap_flush --target-dir target/neg-host
	@scripts/neg_control.sh 'fault-swap-keep-s5 was not caught by swap_events (kcore)' cargo test -p kcore --features fault-swap-keep-s5 --test swap_events --target-dir target/neg-host
	@scripts/neg_control.sh 'fault-swap-keep-s5 was not caught by swap_flush (ksys)' cargo test -p ksys --features fault-swap-keep-s5 --test swap_flush --target-dir target/neg-host
	@scripts/neg_control.sh 'fault-tables-count-then-expect was not caught by table_alloc_fail' cargo test -p kcore --features fault-tables-count-then-expect --test table_alloc_fail --target-dir target/neg-host
	@scripts/neg_control.sh 'fault-tables-keep-chain was not caught by table_alloc_fail' cargo test -p kcore --features fault-tables-keep-chain --test table_alloc_fail --target-dir target/neg-host
	@scripts/neg_control.sh 'fault-swap-flush-own-only was not caught by swap_flush (ksys)' cargo test -p ksys --features fault-swap-flush-own-only --test swap_flush --target-dir target/neg-host
	@scripts/neg_control.sh 'fault-area-refused-two-holds was not caught by swap_flush (ksys)' cargo test -p ksys --features fault-area-refused-two-holds --test swap_flush --target-dir target/neg-host
	@scripts/neg_control.sh 'fault-flush-steps-return was not caught by swap_flush (ksys)' cargo test -p ksys --features fault-flush-steps-return --test swap_flush --target-dir target/neg-host
	@scripts/neg_control.sh 'fault-starved-entry-global was not caught by swap_flush (ksys)' cargo test -p ksys --features fault-starved-entry-global --test swap_flush --target-dir target/neg-host
	@scripts/neg_control.sh 'fault-s5-no-recheck was not caught by swap_flush (ksys)' cargo test -p ksys --features fault-s5-no-recheck --test swap_flush --target-dir target/neg-host
	@scripts/neg_control.sh 'fault-wait-prio-zero was not caught by swap_flush (ksys)' cargo test -p ksys --features fault-wait-prio-zero --test swap_flush --target-dir target/neg-host
	@scripts/neg_control.sh 'fault-starved-no-best was not caught by swap_flush (ksys)' cargo test -p ksys --features fault-starved-no-best --test swap_flush --target-dir target/neg-host
	@scripts/neg_control.sh 'fault-prio-max-ever was not caught by swap_flush (ksys)' cargo test -p ksys --features fault-prio-max-ever --test swap_flush --target-dir target/neg-host
	@scripts/neg_control.sh 'fault-settle-skip was not caught by swap_flush (ksys)' cargo test -p ksys --features fault-settle-skip --test swap_flush --target-dir target/neg-host
	@scripts/neg_control.sh 'fault-decommit-no-flush was not caught by swap_flush (ksys)' cargo test -p ksys --features fault-decommit-no-flush --test swap_flush --target-dir target/neg-host
	@scripts/neg_control.sh 'fault-pager-died-end-first was not caught by pager_calls' cargo test -p ksys --features fault-pager-died-end-first --test pager_calls --target-dir target/neg-host a_death_clears_alive_before_it_ends_the_waiters

# The port hook's loom run and controls, the pager wait list's, the dead-pager scan's and the fence model's shuttle controls, and the hot creation (OSP5) run and controls: a CI job of
# its own (`models (port hook, waits)`) since the io-vmo-async epic's gate: they were in `models (futex, attention and model)` and `models (shuttle, runs, hot)`, which met their 10 minutes (TESTING.md, Budgets).
os-models-port-waits:
	# (OMM1's and OMM2's shuttle controls, moved here from `os-models-shuttle-controls` on 2026-12-11: that job was cancelled at its 10 minutes on the obj0-memory smoke 48891454581; TESTING.md, Budgets)
	# OMM1's negative controls: the dead-pager scan with the counter stored, not swapped (a death lost); the supplier that ends the waits before it moves the
	# frames, the waiter that links without the look in the same hold, and the flusher that writes without the sending claim
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-pager-dead-store was not caught by dead_pager_scan (shuttle)' cargo test -p kcore --release --features fault-pager-dead-store --test dead_pager_scan --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-pager-end-before-move was not caught by pager_waitlist (shuttle)' cargo test -p kcore --release --features fault-pager-end-before-move --test pager_waitlist --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-pager-link-unchecked was not caught by pager_waitlist (shuttle)' cargo test -p kcore --release --features fault-pager-link-unchecked --test pager_waitlist --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-pager-no-claim was not caught by pager_waitlist (shuttle)' cargo test -p kcore --release --features fault-pager-no-claim --test pager_waitlist --target-dir target/neg-shuttle
	# OMM2's negative controls: the fence sleeper's join that looks in one hold and links in another, and the walk's end that collects before its bump
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-fence-join-split was not caught by fence_model (shuttle)' cargo test -p kcore --release --features fault-fence-join-split --test fence_model --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-fence-collect-before-bump was not caught by fence_model (shuttle)' cargo test -p kcore --release --features fault-fence-collect-before-bump --test fence_model --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-chain-supplier-end-skips-collect was not caught by fence_chain (shuttle)' cargo test -p kcore --release --features fault-chain-supplier-end-skips-collect --test fence_chain --target-dir target/neg-shuttle
	# (from `os-models-loom-observers`, 2026-12-13: that job ran 533 s; TESTING.md, Budgets)
	# IPF2: a port's block hook racing an arrival, two blocks under one mark, a filing racing a priority change and a refile racing a leave; its
	# controls (loom): the hook's fence left out and the count lowered after the look (the other fences' controls are in `os-models-shuttle-runs-hot`,
	# for `models (loom, observers)`'s 10 minutes)
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test port_hook_concurrency --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-port-hook-no-fence was not caught by port_hook_concurrency (loom)' cargo test -p kcore --release --features fault-port-hook-no-fence --test port_hook_concurrency --target-dir target/neg-loom -- --exact a_block_racing_an_arrival_wakes_the_waiter
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-port-hook-late-count was not caught by port_hook_concurrency (loom)' cargo test -p kcore --release --features fault-port-hook-late-count --test port_hook_concurrency --target-dir target/neg-loom -- --exact a_block_racing_an_arrival_wakes_the_waiter
	# IPF2's other loom controls (here for the time `os-models-loom-observers` had; the hook's loom run is in `os-models-port-waits`): the port's side of the hook's pair, and each side of the filing's
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-port-publish-no-fence was not caught by port_hook_concurrency (loom)' cargo test -p kcore --release --features fault-port-publish-no-fence --test port_hook_concurrency --target-dir target/neg-loom -- --exact a_block_racing_an_arrival_wakes_the_waiter
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-port-register-no-fence was not caught by port_hook_concurrency (loom)' cargo test -p kcore --release --features fault-port-register-no-fence --test port_hook_concurrency --target-dir target/neg-loom -- --exact refile::a_filing_racing_a_priority_change_ends_under_the_new_one
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-port-priority-no-fence was not caught by port_hook_concurrency (loom)' cargo test -p kcore --release --features fault-port-priority-no-fence --test port_hook_concurrency --target-dir target/neg-loom -- --exact refile::a_filing_racing_a_priority_change_ends_under_the_new_one

# OF4's requeue controls under loom and shuttle, and since 2026-12-11 the scheduler's (SC2), the hart set's (KSC5) and OF3's port and channel models' host controls
# (about 4 minutes on CI before them, and about 3 more for them)
os-models-futex-requeue:
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-futex-requeue-no-bucket was not caught by futex_requeue_concurrency (loom)' cargo test -p kcore --release --features fault-futex-requeue-no-bucket --test futex_requeue_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-futex-requeue-no-bucket was not caught by futex_requeue_concurrency (shuttle)' cargo test -p kcore --release --features fault-futex-requeue-no-bucket --test futex_requeue_concurrency --target-dir target/neg-shuttle

# The host controls of the scheduler, the hart set, the port hook and the port waiters, from `os-models-futex-requeue`, a CI job of its own (`models (futex, requeue, 2)`) since 2026-12-18, the io-vmo-async epic's gate (the first ran 9 m 41 s with 21 controls; TESTING.md, Budgets).
os-models-futex-requeue-2:
	# (moved from `os-models-host-controls` on 2026-12-11, in their order and unchanged: that job was cancelled at its 10 minutes on the obj0-devices smoke, run 48833193399, in its last control; this one ran about 4 minutes there)
	# SC2's negative control: with no hart ever marked overloaded the masks' acceptance test must fail
	@scripts/neg_control.sh 'fault-skip-overloaded was not caught by sched_masks' cargo test -p kcore --features fault-skip-overloaded --test sched_masks --target-dir target/neg-overloaded
	# KSC5's negative control (OD279): a hart set that drops the harts from 64 up (the u64 mask of before) must fail the 65 and 128 hart walks of the scheduler and the set's own property tests
	@scripts/neg_control.sh 'fault-hartset-low-word was not caught by sched2_kernel_walk' cargo test -p kcore --features fault-hartset-low-word --test sched2_kernel_walk --target-dir target/neg-hartset
	@scripts/neg_control.sh 'fault-home-none-moving was not caught by sched2_kernel_walk' cargo test -p kcore --features fault-home-none-moving --test sched2_kernel_walk --target-dir target/neg-hartset
	@scripts/neg_control.sh 'fault-home-none-moving was not caught by sched2_smp_model' cargo test -p kcore --features fault-home-none-moving --test sched2_smp_model --target-dir target/neg-hartset
	@scripts/neg_control.sh 'fault-hartset-low-word was not caught by hartset' cargo test -p kcore --features fault-hartset-low-word --test hartset --target-dir target/neg-hartset
	@scripts/neg_control.sh 'fault-hartset-low-word was not caught by asid_model' cargo test -p kcore --features fault-hartset-low-word --test asid_model --target-dir target/neg-hartset
	# (from `os-models-shuttle-runs`, which met its 10 minutes on IPF3's gate, 10 m 0 s: this job and `models (objects, process table)` had room; TESTING.md, Budgets)
	# IPF2: the port hook's host controls: waiters served first come first served, a grant not held, a claim not marked (its shuttle checks are in `os-models-objects-ptab`)
	@scripts/neg_control.sh 'first come first served was not caught by port_waiters_model' env IPF2_MODEL_FIFO=1 cargo test -p kcore --release --test port_waiters_model --target-dir target/neg-ipf2
	@scripts/neg_control.sh 'fault-port-grant-not-held was not caught by port_waiters_model' cargo test -p kcore --release --features fault-port-grant-not-held --test port_waiters_model --target-dir target/neg-ipf2
	@scripts/neg_control.sh 'fault-port-claim-unmarked was not caught by port_waiters_model' cargo test -p kcore --release --features fault-port-claim-unmarked --test port_waiters_model --target-dir target/neg-ipf2

# The loom and shuttle model checkers alone. CI runs them as jobs side by side, `models`, `models (loom, waits)` and `models (loom, observers)`
# (os-models-loom, in three parts) and `models (shuttle, controls)`, `models (host, controls)`, `models (shuttle, runs)` and `models (shuttle, runs, hot)` (os-models-shuttle: the negative
# controls of the model checkers (the host ones in `os-models-host-controls`) and the shuttle runs), because together they took over the 10 minutes of a job (TESTING.md, "Budgets").
os-models: os-models-fence-hview os-models-aread os-models-aread-host os-models-pager-swap os-models-pager-swap-2 os-models-port-waits os-models-objects-ttab os-models-objects-holds os-models-objects-holds-2 os-models-shuttle-controls-2 os-models-host-controls-2 os-models-loom os-models-shuttle os-models-objects os-models-ledger os-models-ledger-2 os-models-machine os-models-jobs-swap os-models-host-controls-rest

# The loom runs, in three CI jobs since the ledger-scale fix (OD343): as one job they ran 6 to 9.5 minutes and met its 10 on the epic's smoke.
os-models-loom: os-models-loom-core os-models-loom-waits os-models-loom-waits-2 os-models-loom-observers os-models-loom-observers-controls

# `models`: the epoch scheme, the sweep's grace, the handle-table cell, the doorbell, the latch and the job head, with their negative controls
# (about 4 minutes on CI, most of it the controls' rebuilds)
os-models-loom-core:
	RUSTFLAGS="--cfg loom" cargo test -p klock --release --test spin_concurrency --test epoch_concurrency --target-dir target/loom
	# OSP2's negative controls (the epoch scheme: reclaim one epoch on, a pin without its fence, a retire without its fence, an advance without its fence, an advance that ignores a hart): each must fail the model
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-epoch-reclaim-early was not caught by epoch_concurrency' cargo test -p klock --release --features fault-epoch-reclaim-early --test epoch_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-epoch-no-fence was not caught by epoch_concurrency' cargo test -p klock --release --features fault-epoch-no-fence --test epoch_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-epoch-retire-no-fence was not caught by epoch_concurrency' cargo test -p klock --release --features fault-epoch-retire-no-fence --test epoch_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-epoch-advance-no-fence was not caught by epoch_concurrency' cargo test -p klock --release --features fault-epoch-advance-no-fence --test epoch_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-epoch-ignore-participant was not caught by epoch_concurrency' cargo test -p klock --release --features fault-epoch-ignore-participant --test epoch_concurrency --target-dir target/neg-loom
	# OSP4 part 3, SW1: a handle in flight from a message to a table is moved in one pin, which a sweep's start waits out; and its negative control (a grace period that ends at once)
	RUSTFLAGS="--cfg loom" cargo test -p klock --release --test sweep_grace --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-epoch-grace-early was not caught by sweep_grace' cargo test -p klock --release --features fault-epoch-grace-early --test sweep_grace --target-dir target/neg-loom
	# OSP3: the published copy of a handle table's slot (a sequence lock), and its three negative controls (a reader that does not look at the version again, a version stored before the words, a version stored without the fence that orders the removal before the new words)
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test hview_concurrency --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-hview-no-recheck was not caught by hview_concurrency' cargo test -p kcore --release --features fault-hview-no-recheck --test hview_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-hview-publish-first was not caught by hview_concurrency' cargo test -p kcore --release --features fault-hview-publish-first --test hview_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-hview-no-fence was not caught by hview_concurrency' cargo test -p kcore --release --features fault-hview-no-fence --test hview_concurrency --target-dir target/neg-loom
	RUSTFLAGS="--cfg loom" cargo test -p netring --release --test doorbell_concurrency --target-dir target/loom
	# SIO1: `rt::ring`'s doorbells under loom (no lost doorbell, no record lost or doubled, backpressure), and its two negative controls (the flag read before
	# the publish; a sleeper that does not look again)
	RUSTFLAGS="--cfg loom" cargo test -p kshared --release --test ring_concurrency --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-ring-flag-early was not caught by ring_concurrency (loom)' cargo test -p kshared --release --features fault-ring-flag-early --test ring_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-ring-no-recheck was not caught by ring_concurrency (loom)' cargo test -p kshared --release --features fault-ring-no-recheck --test ring_concurrency --target-dir target/neg-loom
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test latch_concurrency --target-dir target/loom
	# JBO1: a job's direct count and its object's structure reference (creations racing ends and the last closes), and its negative control (the 0 -> 1 step that looks, adds, and retains after)
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test job_head_concurrency --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-jobhead-unretained was not caught by job_head_concurrency (loom)' cargo test -p kcore --release --features fault-jobhead-unretained --test job_head_concurrency --target-dir target/neg-loom
	# MLK1 (OD315 (1)): the frame records' compare-and-swaps under loom (the last drops, a pin against drops, pins, an allocation against a drop), and the control
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test frame_concurrency --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-frame-plain-store was not caught by frame_concurrency (loom)' cargo test -p kcore --release --features fault-frame-plain-store --test frame_concurrency --target-dir target/neg-loom
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test quiesce_concurrency --target-dir target/loom
	# OLF1: the exact backstop with a per-hart stock, and the process state words (start against kill, spawn against the last thread's end), with their negative controls
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test backstop_concurrency --test proc_state_model --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-backstop-no-drain was not caught by backstop_concurrency (loom)' cargo test -p kcore --release --features fault-backstop-no-drain --test backstop_concurrency --target-dir target/neg-loom
	@scripts/neg_control.sh 'fault-backstop-no-drain was not caught by backstop_model' cargo test -p kcore --features fault-backstop-no-drain --test backstop_model --target-dir target/neg-backstop
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-spawn-unlocked was not caught by proc_state_model (loom)' cargo test -p kcore --release --features fault-spawn-unlocked --test proc_state_model --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-teardown-pushed-twice was not caught by proc_state_model (loom)' cargo test -p kcore --release --features fault-teardown-pushed-twice --test proc_state_model --target-dir target/neg-loom
	# OD520: the correct-code runs no target had: a held-off call's join against the operation's end (NR5), the count of destroyed peers (KSC4) and the per-call dying list (ORG1)
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test spaceop_loom --test closed_log --test dying_list_concurrency --target-dir target/loom
	# ODV2: a vector's notice and acknowledgement as one take of the object's lock each (D5), and its negative control (the three steps of a notice in three takes)
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test iovec_notice_loom --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-notice-split-takes was not caught by iovec_notice_loom (loom)' cargo test -p kcore --release --features fault-notice-split-takes --test iovec_notice_loom --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-vector-no-repend was not caught by iovec_notice_loom (loom)' cargo test -p kcore --release --features fault-vector-no-repend --test iovec_notice_loom --target-dir target/neg-loom

# `models (loom, waits)`: the ticket lock, the futex table, the user-space sync words, park, the FP claim, ran-on and the CPU clocks (about 5 minutes
# on CI: ticket about 1, usync about 1, park 1.3 to 1.7)
os-models-loom-waits:
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test ticket_concurrency --target-dir target/loom
	# SGN7: which waiter for a child an event wakes (`waitcore::wake`)
	RUSTFLAGS="--cfg loom" cargo test -p waitcore --release --test wake_loom --target-dir target/loom
	# EPL2: the C library's eventfd (`waitcore::evcount`: a counter and the two bits that follow it)
	RUSTFLAGS="--cfg loom" cargo test -p waitcore --release --test evcount_loom --target-dir target/loom
	# SGN4: a signal against a thread's check before it sleeps, its depth, a mask change and its end, and the negative control of the stub's check
	RUSTFLAGS="--cfg loom" cargo test -p waitcore --release --test sigpoke_loom --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'a sleep without the stub check was not caught by sigpoke_loom' cargo test -p waitcore --release --test sigpoke_loom --target-dir target/neg-loom -- --ignored --exact neg_a_sleep_without_the_stub_check_loses_a_signal
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'a call that keeps no word was not caught by sigpoke_loom' cargo test -p waitcore --release --test sigpoke_loom --target-dir target/neg-loom -- --ignored --exact neg_a_call_that_keeps_no_word_loses_a_signal
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'a stop taken without its generation was not caught by sigpoke_loom' cargo test -p waitcore --release --test sigpoke_loom --target-dir target/neg-loom -- --ignored --exact neg_a_release_without_the_generation_takes_another_threads_stop
	# SGN5: the wall-clock page's sequence count (`clockmodel::page`): a reader never mixes two generations
	RUSTFLAGS="--cfg loom" cargo test -p clockmodel --release --test page_loom --target-dir target/loom
	# DSC3: the flags of an open description that its holders share (`waitcore::shared`), and the negative control of each rule
	RUSTFLAGS="--cfg loom" cargo test -p waitcore --release --test shared_loom --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'a set after the publish was not caught by shared_loom' cargo test -p waitcore --release --test shared_loom --target-dir target/neg-loom -- --ignored --exact neg_a_set_made_after_the_publish_without_a_swap_is_lost
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'a share with no ring was not caught by shared_loom' cargo test -p waitcore --release --test shared_loom --target-dir target/neg-loom -- --ignored --exact neg_a_share_that_does_not_ring_leaves_the_reader_asleep
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test futex_concurrency --test futex_requeue_concurrency --test futex_shared_concurrency --test pifutex_concurrency --test donate_concurrency --test usync_concurrency --target-dir target/loom
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test park_concurrency --test fp_claim_concurrency --test ran_on_concurrency --test cpu_clock_concurrency --test thread_flags_concurrency --test suspend_concurrency --target-dir target/loom

# The second part of `os-models-loom-waits` (from the FP claim's controls on), a CI job of its own (`models (loom, waits, 2)`) since 2026-12-28 (TESTING.md, Budgets).
os-models-loom-waits-2:
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-fp-free-before-unclaim was not caught by fp_claim_concurrency (loom)' cargo test -p kcore --release --features fault-fp-free-before-unclaim --test fp_claim_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-asid-prune-drops-current was not caught by ran_on_concurrency (loom)' cargo test -p kcore --release --features fault-asid-prune-drops-current --test ran_on_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-asid-uncounted-old was not caught by ran_on_concurrency (loom)' cargo test -p kcore --release --features fault-asid-uncounted-old --test ran_on_concurrency --target-dir target/neg-loom
	# OMM1: a pager's waiters (`pager_waitlist`, the rules over the list's model) and the intrusive list itself (`klock`'s `waitlist`: link, end and cancel
	# from threads, the node freed as soon as its result is seen)
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test pager_waitlist --target-dir target/loom
	RUSTFLAGS="--cfg loom" cargo test -p klock --release --test waitlist --target-dir target/loom
	# OMM2: a walk's fence sleepers in the fenced VMO's family (`fence_model`: the join, the walk's last section and end, a kill, a second walker)
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test fence_model --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-fence-join-split was not caught by fence_model (loom)' cargo test -p kcore --release --features fault-fence-join-split --test fence_model --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-fence-collect-before-bump was not caught by fence_model (loom)' cargo test -p kcore --release --features fault-fence-collect-before-bump --test fence_model --target-dir target/neg-loom
	# NR3: the chain a supply held off part-way makes (the source's sleepers, the supplier, the destination's holder)
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test fence_chain --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-chain-supplier-end-skips-collect was not caught by fence_chain (loom)' cargo test -p kcore --release --features fault-chain-supplier-end-skips-collect --test fence_chain --target-dir target/neg-loom
	# (from `os-models-shuttle-runs` on 2026-12-12, and from `os-models-loom-observers` on 2026-12-13: that job was cancelled at its 10 minutes; TESTING.md, Budgets)
	# OSP3: the handle table's published copy under shuttle (a close racing a lookup never yields another occupancy's object or more rights), and the two controls shuttle can see (its memory is sequentially consistent, so the fence is loom's alone)
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test hview_concurrency --target-dir target/shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-hview-no-recheck was not caught by hview_concurrency (shuttle)' cargo test -p kcore --release --features fault-hview-no-recheck --test hview_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-hview-publish-first was not caught by hview_concurrency (shuttle)' cargo test -p kcore --release --features fault-hview-publish-first --test hview_concurrency --target-dir target/neg-shuttle

# The fence and handle-table blocks of `os-models-loom-waits`, a CI job of its own (`models (fence, hview)`) since 2026-12-19, the io-vmo-async epic's gate: `models (loom, waits)`
# ran 540 s of its 600 (run 50483247698) and the runners vary by a third (TESTING.md, Budgets). The commands are unchanged.
os-models-fence-hview:
	# (LGS's / STR5's `Ledger::transfer` controls, moved here from `os-models-ledger` on 2026-12-25, the streams epic's gate: that job ran 9 m 15 s with the six; this job ran 24 s)
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-ledger-transfer-charges-all was not caught by ledger_concurrency (shuttle)' cargo test -p kcore --release --features fault-ledger-transfer-charges-all --test ledger_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-ledger-transfer-charges-all was not caught by ledger_concurrency (loom)' cargo test -p kcore --release --features fault-ledger-transfer-charges-all --test ledger_concurrency --target-dir target/neg-loom
	@scripts/neg_control.sh 'fault-ledger-transfer-charges-all was not caught by ledger_model' cargo test -p kcore --release --features fault-ledger-transfer-charges-all --test ledger_model --target-dir target/neg-ledger
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-ledger-transfer-stock-leaks was not caught by ledger_concurrency (shuttle)' cargo test -p kcore --release --features fault-ledger-transfer-stock-leaks --test ledger_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-ledger-transfer-stock-leaks was not caught by ledger_concurrency (loom)' cargo test -p kcore --release --features fault-ledger-transfer-stock-leaks --test ledger_concurrency --target-dir target/neg-loom
	@scripts/neg_control.sh 'fault-ledger-transfer-stock-leaks was not caught by ledger_model' cargo test -p kcore --release --features fault-ledger-transfer-stock-leaks --test ledger_model --target-dir target/neg-ledger

# `models (loom, observers)`: the observer lists (2.6 to 3.5 minutes on CI alone), the hot creation and copy-on-write sync (about 4.5 minutes); SC3's `shutdown_read_model` is one level run under loom (about 4 s: a second write or poll, and the EDGE variant, cost a minute each, so they are shuttle's)
os-models-loom-observers:
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test observer_concurrency --target-dir target/loom

# The controls of `os-models-loom-observers`, a CI job of its own (`models (loom, observers, controls)`) since 2026-12-18, the io-vmo-async epic's gate: the loom run of `observer_concurrency` alone is 6 m 17 s on the runner (TESTING.md, Budgets).
os-models-loom-observers-controls:
	# (from `os-models-loom-observers`, 2026-12-28: that job met its 10 minutes; its one long loom test cannot be split; TESTING.md, Budgets)
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test hot_concurrency --test cow_sync_concurrency --target-dir target/loom
	# OLF5's ordering (the matched word and the waiter's look with no lock): the look without its acquire fence, and the unlink without its release, must fail
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-latch-no-fence was not caught by hot_concurrency (loom)' cargo test -p kcore --release --features fault-latch-no-fence --test hot_concurrency --target-dir target/neg-loom -- a_waiter_that_reads_itself_unlisted
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-latch-on-relaxed was not caught by hot_concurrency (loom)' cargo test -p kcore --release --features fault-latch-on-relaxed --test hot_concurrency --target-dir target/neg-loom -- a_waiter_that_reads_itself_unlisted
	# (two of ODV2's shuttle controls, from `os-models-host-controls`, 2026-12-14: that job met its 10 minutes; TESTING.md, Budgets)
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-work-take-before-flag was not caught by work_loop_concurrency' cargo test -p kcore --release --features fault-work-take-before-flag --test work_loop_concurrency --target-dir target/neg-shuttle
	# ODV2's negative control: a fault read's clear of DEVICE_FAULT that ignores a raise numbered after its look at the ring leaves a record in the ring with the flag clear
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-fault-clear-plain was not caught by iodomain_fault_seq' cargo test -p kcore --release --features fault-fault-clear-plain --test iodomain_fault_seq --target-dir target/neg-shuttle
	# (moved here from `os-models-loom-waits` on 2026-12-25, the streams epic's gate: that job ran 9 m 14 s, its limit at a slow runner's speed; this one ran 1 m 38 s)
	# STR7: the level NO_HOLDERS of a file's maker (`holders_loom`: the last close racing a new view; its control, the worker that raises with no recheck)
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test holders_loom --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-holders-no-recheck was not caught by holders_loom (loom)' cargo test -p kcore --release --features fault-holders-no-recheck --test holders_loom --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-holders-derived-unchecked was not caught by holders_loom (loom)' cargo test -p kcore --release --features fault-holders-derived-unchecked --test holders_loom --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-holders-claim-no-read was not caught by holders_loom (loom)' cargo test -p kcore --release --features fault-holders-claim-no-read --test holders_loom --target-dir target/neg-loom

# The object split's model checks, CI jobs of their own (`models (objects, ...)`): the loom, shuttle and futex jobs were at their 10 minutes. OSP5's slot
# pool and process table (loom), and OSP6's in-flight collector (OD324): the pass beside a reader and a writer on the hot paths (loom and shuttle); a
# take-out with no barrier (loom and shuttle) and the take-out's shade alone (shuttle) must fail it; a holder with no counted reference and a take-out
# with no barrier must fail the oracle against the whole-graph sweep; KSC6's trigger on the live objects must fail the liveness test.
# (three CI jobs since the OSP7 follow-up: together they ran 10 minutes on a runner and met the job's limit)
os-models-objects: os-models-objects-slots os-models-objects-slots-2 os-models-objects-ptab os-models-objects-ptab-2 os-models-objects-inflight os-models-objects-sweep

os-models-objects-slots:
	# OSP5: the pool of free object slots (per-hart caches, the shared list, growth, reuse through the epoch) against a reference allocator; and its three negative controls (a freed slot reused without the epoch, a refill that reads and cuts the list under two takes of its lock, a drain that reads the head and links its batch under two)
	RUSTFLAGS="--cfg loom" cargo test -p klock --release --test slot_pool_concurrency --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-slot-reuse-no-epoch was not caught by slot_pool_concurrency' cargo test -p klock --release --features fault-slot-reuse-no-epoch --test slot_pool_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-slot-list-unlocked was not caught by slot_pool_concurrency' cargo test -p klock --release --features fault-slot-list-unlocked --test slot_pool_concurrency --target-dir target/neg-loom

# The second part of `os-models-objects-slots` (the drain's control, the families' table and the work queue), a CI job of its own (`models (objects, slots, 2)`) since 2026-12-28 (TESTING.md, Budgets).
os-models-objects-slots-2:
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-slot-drain-unlocked was not caught by slot_pool_concurrency' cargo test -p klock --release --features fault-slot-drain-unlocked --test slot_pool_concurrency --target-dir target/neg-loom
	# MLK3 (OD347): the VMO store's table of families (a lookup against the family's death and the last unpin, the queues' flag), and its two negative controls (the last unpin frees the cell at once, a push that looks at the flag and sets it in two steps)
	RUSTFLAGS="--cfg loom" cargo test -p klock --release --test famtab_concurrency --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-famtab-free-early was not caught by famtab_concurrency' cargo test -p klock --release --features fault-famtab-free-early --test famtab_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-famtab-queue-no-flag was not caught by famtab_concurrency' cargo test -p klock --release --features fault-famtab-queue-no-flag --test famtab_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-famtab-hint-order was not caught by famtab_concurrency' cargo test -p klock --release --features fault-famtab-hint-order --test famtab_concurrency --target-dir target/neg-loom
	# ODV1: the lock-free work queue and its completion list (a queue racing a worker's take, a queue made from inside a run, a node untouched after its owner may leave), and the helpable-help and pending-set models; negative controls: an item made idle after its run, no once-only guard, a help that runs a unit it did not take
	RUSTFLAGS="--cfg loom" cargo test -p klock --release --test workq --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-workq-idle-after-run was not caught by workq' cargo test -p klock --release --features fault-workq-idle-after-run --test workq --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-workq-no-guard was not caught by workq' cargo test -p klock --release --features fault-workq-no-guard --test workq --target-dir target/neg-loom
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test deferred_model --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-help-try-running was not caught by deferred_model' cargo test -p kcore --release --features fault-help-try-running --test deferred_model --target-dir target/neg-loom

os-models-objects-ptab:
	# OSP5 item 3: the process table's lookup with no lock against an exit (the record retired, the epoch moved on, reclaimed) and an insert, and a walk's share of the owner's cell against the teardown's wait (PT2); and its negative controls (a removed record freed at once, a record published with a relaxed store, a cell vacated without the wait)
	RUSTFLAGS="--cfg loom" cargo test -p klock --release --test ptab_concurrency --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-ptab-free-early was not caught by ptab_concurrency' cargo test -p klock --release --features fault-ptab-free-early --test ptab_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-ptab-publish-relaxed was not caught by ptab_concurrency' cargo test -p klock --release --features fault-ptab-publish-relaxed --test ptab_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-ptab-vacate-no-wait was not caught by ptab_concurrency' cargo test -p klock --release --features fault-ptab-vacate-no-wait --test ptab_concurrency --target-dir target/neg-loom

# The second part of `os-models-objects-ptab` (the shuttle runs: the port hook, the wanted sets, the sockets), a CI job of its own (`models (objects, process table, 2)`) since 2026-12-28 (TESTING.md, Budgets).
os-models-objects-ptab-2:
	# (from `os-models-shuttle-runs`, 2026-12-13: that job met its 10 minutes; TESTING.md, Budgets)
	# IPF2: the port hook's checks under shuttle; its controls: a wake made under the run-queue lock, a refile that does not look again under PORTQ
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test port_hook_concurrency --target-dir target/shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'a wake under the run-queue lock was not caught by port_hook_concurrency' env IPF2_WAKE_UNDER_RQ=1 cargo test -p kcore --release --test port_hook_concurrency --target-dir target/shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-port-refile-unchecked was not caught by port_hook_concurrency' cargo test -p kcore --release --features fault-port-refile-unchecked --test port_hook_concurrency --target-dir target/neg-shuttle
	# (two more of ODV2's shuttle controls, from `os-models-host-controls`, the same day)
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-wants-set-first was not caught by wants_concurrency' cargo test -p kcore --release --features fault-wants-set-first --test wants_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-wants-check-outside was not caught by wants_concurrency' cargo test -p kcore --release --features fault-wants-check-outside --test wants_concurrency --target-dir target/neg-shuttle
	# (STR/IPK shuttle runs of the socket models and their controls, moved here from `os-models-objects-ttab` on 2026-12-27, the sockets epic's gate: that job ran 401 to 494 s and met its 10 minutes in 4 of 8 runs; this one ran 231 to 373 s)
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test socket_need_loom --target-dir target/shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test socket_peek_loom --target-dir target/shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test socket_watermark_loom --target-dir target/shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-socket-watermark-strict was not caught by socket_watermark_loom (shuttle)' cargo test -p kcore --release --features fault-socket-watermark-strict --test socket_watermark_loom --target-dir target/neg-shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test wait_threshold_loom --target-dir target/shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-wait-threshold-strict was not caught by wait_threshold_loom (shuttle)' cargo test -p kcore --release --features fault-wait-threshold-strict --test wait_threshold_loom --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-socket-need-cleared-on-read was not caught by socket_need_loom (shuttle)' cargo test -p kcore --release --features fault-socket-need-cleared-on-read --test socket_need_loom --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-hold-node-stale-retarget was not caught by hold_prio_loom (shuttle)' cargo test -p kcore --release --features fault-hold-node-stale-retarget --test hold_prio_loom --target-dir target/neg-shuttle

# STR14's `holdtab_concurrency` under loom and its three loom controls, moved out of `os-models-objects-ttab` (2026-12-25, the streams epic's gate: that job ran 8 m 22 s and was cancelled at 10, the loom run alone 161 s on the runner), a CI job of its own (`models (objects, holds)`)
os-models-objects-holds:
	RUSTFLAGS="--cfg loom" cargo test -p klock --release --test holdtab_concurrency --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-holdtab-free-early was not caught by holdtab_concurrency' cargo test -p klock --release --features fault-holdtab-free-early --test holdtab_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-holdtab-reuse-same-generation was not caught by holdtab_concurrency' cargo test -p klock --release --features fault-holdtab-reuse-same-generation --test holdtab_concurrency --target-dir target/neg-loom

# The second part of `os-models-objects-holds` (the control that explores as much as the positive run), a CI job of its own (`models (objects, holds, 2)`) since 2026-12-28 (TESTING.md, Budgets).
os-models-objects-holds-2:
	# (the remote stack's two orders, a release at the push and an acquire at the owner's swap: weak memory, so loom only, as `fault-ttab-publish-relaxed`)
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-holdtab-push-relaxed was not caught by holdtab_concurrency' cargo test -p klock --release --features fault-holdtab-push-relaxed --test holdtab_concurrency --target-dir target/neg-loom

# TTB1's thread table (`ttab_concurrency` under loom and its two controls), from `os-models-objects-ptab`, a CI job of its own (`models (objects, thread table)`) since 2026-12-18, the io-vmo-async epic's gate (`models (objects, process table)` ran 9 m 7 s; TESTING.md, Budgets).
os-models-objects-ttab:
	# (each ttab control runs only the test it must fail: the whole binary's remove test passes under `fault-ttab-publish-relaxed` and took 45 s of the job's 494 on the runner)
	# TTB1's thread table: a lookup racing a remove and a retire never reads a freed record; its two controls (a record freed without the epoch, a Relaxed publish)
	RUSTFLAGS="--cfg loom" cargo test -p klock --release --test ttab_concurrency --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-ttab-free-early was not caught by ttab_concurrency' cargo test -p klock --release --features fault-ttab-free-early --test ttab_concurrency --target-dir target/neg-loom -- --exact a_lookup_concurrent_with_a_remove_never_sees_a_freed_record
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-ttab-publish-relaxed was not caught by ttab_concurrency' cargo test -p klock --release --features fault-ttab-publish-relaxed --test ttab_concurrency --target-dir target/neg-loom -- --exact a_lookup_concurrent_with_an_insert_sees_nothing_or_the_whole_record
	# STR14: the table of hold nodes (`holdtab_concurrency`: a lookup racing a retire, a slot's reuse by its owner after a remote free; its loom run and loom controls are in `os-models-objects-holds`) and what a hold lends with walks in flight
	# (`hold_loom`, `hold_prio_loom`), each under loom and shuttle, with its controls (a node given back without the epoch, a slot reused with the same generation, a release that
	# wakes nobody, a hold node's edge ended and made again with no new generation)
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test hold_loom --test hold_prio_loom --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-hold-release-wakes-nobody was not caught by hold_loom' cargo test -p kcore --release --features fault-hold-release-wakes-nobody --test hold_loom --target-dir target/neg-loom
	# (IPK2: two ATOMIC writers and a reader around a refusal, and its control: a read that clears `need`)
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test socket_need_loom --target-dir target/loom
	# (IPK3: a peek racing a read: bytes of the stream, and the read never starts again because of it)
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test socket_peek_loom --target-dir target/loom
	# (T410: a reader that sets its mark while writers send, and is told exactly when the mark is reached or the stream ends, and its control: a mark that must be passed)
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test socket_watermark_loom --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-socket-watermark-strict was not caught by socket_watermark_loom' cargo test -p kcore --release --features fault-socket-watermark-strict --test socket_watermark_loom --target-dir target/neg-loom
	# (D32: two waiters with different byte counts on one end while writers send and one sets the mark, each told at its own count; its control: a count that must be passed)
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test wait_threshold_loom --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-wait-threshold-strict was not caught by wait_threshold_loom' cargo test -p kcore --release --features fault-wait-threshold-strict --test wait_threshold_loom --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-socket-need-cleared-on-read was not caught by socket_need_loom' cargo test -p kcore --release --features fault-socket-need-cleared-on-read --test socket_need_loom --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-hold-node-stale-retarget was not caught by hold_prio_loom' cargo test -p kcore --release --features fault-hold-node-stale-retarget --test hold_prio_loom --target-dir target/neg-loom
	RUSTFLAGS="--cfg shuttle" cargo test -p klock --release --test holdtab_concurrency --target-dir target/shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-holdtab-free-early was not caught by holdtab_concurrency (shuttle)' cargo test -p klock --release --features fault-holdtab-free-early --test holdtab_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-holdtab-reuse-same-generation was not caught by holdtab_concurrency (shuttle)' cargo test -p klock --release --features fault-holdtab-reuse-same-generation --test holdtab_concurrency --target-dir target/neg-shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test hold_loom --test hold_prio_loom --target-dir target/shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-hold-release-wakes-nobody was not caught by hold_loom (shuttle)' cargo test -p kcore --release --features fault-hold-release-wakes-nobody --test hold_loom --target-dir target/neg-shuttle
	# OSP5: creation and the last close with no OBJ0 on several harts (makers and a looker; a hot creation's payer against the close of its job's last handle and a
	# job_create; lock-free admission beside the full path's admission, creation and promise; a hot creation racing a sweep's start), and its two negative controls
	# (the payer resolved with no use of the job kept; no room kept for the full path's admissions)
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test hot_create_concurrency --target-dir target/shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-hot-payer-unheld was not caught by hot_create_concurrency (shuttle)' cargo test -p kcore --release --features fault-hot-payer-unheld --test hot_create_concurrency --target-dir target/neg-shuttle a_hot_creation_charges_the_job
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-stash-shared was not caught by hot_create_concurrency (shuttle)' cargo test -p kcore --release --features fault-stash-shared --test hot_create_concurrency --target-dir target/neg-shuttle lock_free_admission

os-models-objects-inflight:
# (each loom control runs only the test it must fail: `cargo test` runs the whole binary, and the other test, which passes, takes 53 s to 127 s on a laptop and about twice that on the runner, which the job's 10 minutes did not have; the sockets epic's gate)
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test inflight_concurrency --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-copy-no-barrier was not caught by inflight_concurrency (loom)' cargo test -p kcore --release --features fault-copy-no-barrier --test inflight_concurrency --target-dir target/neg-loom -- --exact a_pass_beside_reads_and_writes_frees_nothing_held
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-socket-rights-no-shade was not caught by inflight_concurrency (loom)' cargo test -p kcore --release --features fault-socket-rights-no-shade --test inflight_concurrency --target-dir target/neg-loom -- --exact a_pass_beside_socket_rights_frees_nothing_held
	
# The second half of OSP6's checks, a CI job of its own (`models (objects, sweep)`) since the libc-limits epic's gate: `models (objects, in flight)` ran out of its
# 10 minutes (five recompiles of kcore and a 223 s loom test came to 400 to 562 s on main, and kcore grew).
os-models-objects-sweep:
# (OSP6's shuttle run of `inflight_concurrency` and its two shuttle controls, moved here from `os-models-objects-inflight` on 2026-12-25, the streams epic's gate: that job was cancelled at its 10 minutes in the loom run, which is 260 s on `main`'s runner and longer since)
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test inflight_concurrency --target-dir target/shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-copy-no-barrier was not caught by inflight_concurrency (shuttle)' cargo test -p kcore --release --features fault-copy-no-barrier --test inflight_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-takeout-no-shade was not caught by inflight_concurrency (shuttle)' cargo test -p kcore --release --features fault-takeout-no-shade --test inflight_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-socket-rights-no-shade was not caught by inflight_concurrency (shuttle)' cargo test -p kcore --release --features fault-socket-rights-no-shade --test inflight_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-socket-dup-plain-retain was not caught by inflight_concurrency (shuttle)' cargo test -p kcore --release --features fault-socket-dup-plain-retain --test inflight_concurrency --target-dir target/neg-shuttle
# ORG3: the whole-graph sweep over the registry's shared part alone, beside readers and a writer: the barrier only greys; its control (a barrier that marks nothing)
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test sweep_concurrency --target-dir target/shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-shade-no-grey was not caught by sweep_concurrency (shuttle)' cargo test -p kcore --release --features fault-shade-no-grey --test sweep_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-born-white was not caught by sweep_concurrency (shuttle)' cargo test -p kcore --release --features fault-born-white --test sweep_concurrency --target-dir target/neg-shuttle
# IPK4: the marker follows a queue in slices (a cursor by message serial) while a hot read takes messages out behind and ahead of it and a hot write puts one on; its control is the in-flight barrier's
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test slice_concurrency --target-dir target/shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-copy-no-barrier was not caught by slice_concurrency (shuttle)' cargo test -p kcore --release --features fault-copy-no-barrier --test slice_concurrency --target-dir target/neg-shuttle
	@scripts/neg_control.sh 'fault-uncounted-holder was not caught by inflight_oracle' cargo test -p kcore --features fault-uncounted-holder --test inflight_oracle --target-dir target/neg-collect
	@scripts/neg_control.sh 'fault-born-white was not caught by sweep_slices' cargo test -p kcore --features fault-born-white --test sweep_slices --target-dir target/neg-bw
	@scripts/neg_control.sh 'fault-insert-no-shade was not caught by sweep_slices' cargo test -p kcore --features fault-insert-no-shade --test sweep_slices --target-dir target/neg-noshade
	@scripts/neg_control.sh 'fault-copy-no-barrier was not caught by inflight_oracle' cargo test -p kcore --features fault-copy-no-barrier --test inflight_oracle --target-dir target/neg-collect
	@scripts/neg_control.sh 'fault-collect-live-trigger was not caught by collector_model' cargo test -p ksys --features fault-collect-live-trigger --test collector_model --target-dir target/neg-collect
	# ODV3 (P14 (ii)): a grant's attach that does not look at the object (a close between the object's creation and the attach leaves a route naming a dead object), and a
	# refused attach that does not close the new handle (a destroy or a revoke between the two steps leaves the object and its charge): this job had the headroom (252 s, PR #996)
	@scripts/neg_control.sh 'fault-attach-no-live-check was not caught by iodomain_calls' cargo test -p ksys --features fault-attach-no-live-check --test iodomain_calls --target-dir target/neg-collect
	@scripts/neg_control.sh 'fault-grant-keeps-handle was not caught by iodomain_calls' cargo test -p ksys --features fault-grant-keeps-handle --test iodomain_calls --target-dir target/neg-collect -- between_a_grants_object
	# (the loom runs of the pager's events, the swap read's starved state and the read request, moved here from `os-models-loom-waits` on 2026-12-18: that job ran 9 m 25 s on the runner, three more test binaries to build)
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test pager_events_loom --test grant_loom --test trap_concurrency --test swap_starved_loom --test aread_loom --test seal_concurrency --target-dir target/loom

# LGS1 (OD340): the job ledger's counters and per-hart stock, a CI job of its own (`models (ledger)`: every other models job is near its 10
# minutes). The model against today's ledger runs with the host tests; here its two host controls (a refusal that does not drain, a report that forgets the stock); the
# concurrency models under loom and shuttle and their controls (a charge that looks then adds, a stock take that stores, a drain that empties before
# it credits, a fill that does not look again after a lowering, a clear of the over mark that ignores a marking since its look, a charge that passes a new limit unmarked).
os-models-ledger:
	@scripts/neg_control.sh 'fault-ledger-no-drain was not caught by ledger_model' cargo test -p kcore --release --features fault-ledger-no-drain --test ledger_model --target-dir target/neg-ledger
	@scripts/neg_control.sh 'fault-ledger-report-no-stock was not caught by ledger_model' cargo test -p kcore --release --features fault-ledger-report-no-stock --test ledger_model --target-dir target/neg-ledger
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test ledger_concurrency --test no_processes_concurrency --target-dir target/loom
	# (with the debug assertions on, so the kernel's own checks in `kcore::job` run in the models too: T355's was one, and compiled out it was not seen)
	RUSTFLAGS="--cfg shuttle -C debug-assertions=on" cargo test -p kcore --release --test ledger_concurrency --target-dir target/shuttle
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-ledger-check-then-add was not caught by ledger_concurrency (loom)' cargo test -p kcore --release --features fault-ledger-check-then-add --test ledger_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-ledger-take-store was not caught by ledger_concurrency (loom)' cargo test -p kcore --release --features fault-ledger-take-store --test ledger_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-ledger-take-no-busy was not caught by ledger_concurrency (loom)' cargo test -p kcore --release --features fault-ledger-take-no-busy --test ledger_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-ledger-take-no-busy was not caught by ledger_concurrency (shuttle)' cargo test -p kcore --release --features fault-ledger-take-no-busy --test ledger_concurrency --target-dir target/neg-shuttle

# The second part of the ledger's job (from the `fault-ledger-hint-unchecked` controls on: OD515's, against the model and against the stale-hint
# test under loom and shuttle; then `fault-ledger-no-recheck` on), a CI job of its own (`models (ledger, 2)`): the one job took 527 of its 600 s on the sockets epic's gate, run 52423673952 (TESTING.md, Budgets).
os-models-ledger-2:
	@scripts/neg_control.sh 'fault-ledger-hint-unchecked was not caught by ledger_model' cargo test -p kcore --release --features fault-ledger-hint-unchecked --test ledger_model --target-dir target/neg-ledger
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-ledger-hint-unchecked was not caught by ledger_concurrency (loom)' cargo test -p kcore --release --features fault-ledger-hint-unchecked --test ledger_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-ledger-hint-unchecked was not caught by ledger_concurrency (shuttle)' cargo test -p kcore --release --features fault-ledger-hint-unchecked --test ledger_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-ledger-no-recheck was not caught by ledger_concurrency (shuttle)' cargo test -p kcore --release --features fault-ledger-no-recheck --test ledger_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-ledger-clear-unversioned was not caught by ledger_concurrency (shuttle)' cargo test -p kcore --release --features fault-ledger-clear-unversioned --test ledger_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-ledger-charge-no-remark was not caught by ledger_concurrency (shuttle)' cargo test -p kcore --release --features fault-ledger-charge-no-remark --test ledger_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-np-no-reread was not caught by no_processes_concurrency (loom)' cargo test -p kcore --release --features fault-np-no-reread --test no_processes_concurrency --target-dir target/neg-loom
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test job_walk_concurrency --target-dir target/shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-job-unlink-early was not caught by job_walk_concurrency (shuttle)' cargo test -p kcore --release --features fault-job-unlink-early --test job_walk_concurrency --target-dir target/neg-shuttle
	# (moved from `os-models-loom-core` on 2026-12-12: that job took 584 s on a slow runner; TESTING.md, Budgets)
	# ODV3: the source's word between two creators and the burial of an older owner, and the DMA backstop's one reservation (sub-second runs; the controls' rebuilds are the time, about 30 s)
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test irqown_claim --test dma_budget --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-irqown-no-claim was not caught by irqown_claim (loom)' cargo test -p kcore --release --features fault-irqown-no-claim --test irqown_claim --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-dma-share-snapshot was not caught by dma_budget (loom)' cargo test -p kcore --release --features fault-dma-share-snapshot --test dma_budget --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-quiesce-no-wait was not caught by quiesce_concurrency (loom)' cargo test -p kcore --release --features fault-quiesce-no-wait --test quiesce_concurrency --target-dir target/neg-loom
	# (from `os-models-loom-waits`, 2026-12-13: that job ran 544 s; TESTING.md, Budgets)
	# ODV4: the lock-free fence look (`cmdq_seen`: the waiter never counts more than the IOMMU retired; head-first must fail) and the store's split on one domain
	# (`iodomain_cells`: a map's steps, a destroy and a fault's two holds; a fault stored without its state check must fail)
	RUSTFLAGS="--cfg loom" cargo test -p iommucore --release --test cmdq_seen --target-dir target/loom
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test iodomain_cells --target-dir target/loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-cmdq-head-first was not caught by cmdq_seen (loom)' cargo test -p iommucore --release --features fault-cmdq-head-first --test cmdq_seen --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-fault-store-any-state was not caught by iodomain_cells (loom)' cargo test -p kcore --release --features fault-fault-store-any-state --test iodomain_cells --target-dir target/neg-loom

# LGS2 (OD341): the machine's state (`kcore::commit`, `heapacct`, `swapmap`, `machine`), a CI job of its own (`models (machine)`: with LGS1's
# ledger in one job the controls' rebuilds met its 10 minutes). The commit counter against an exact count, the heap's account as atomics
# against the locked one, the counter and the swap maps under the checkers, and their negative controls.
os-models-machine:
	cargo test -p kcore --release --test commit_counter_model --test heapacct_model
	@scripts/neg_control.sh 'fault-commit-no-sum was not caught by commit_counter_model' cargo test -p kcore --release --features fault-commit-no-sum --test commit_counter_model --target-dir target/neg-ledger
	@scripts/neg_control.sh 'fault-commit-lower-no-drain was not caught by commit_counter_model' cargo test -p kcore --release --features fault-commit-lower-no-drain --test commit_counter_model --target-dir target/neg-ledger
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test commit_concurrency --test heapacct_concurrency --target-dir target/loom
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test commit_concurrency --target-dir target/shuttle
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-commit-check-then-add was not caught by commit_concurrency (loom)' cargo test -p kcore --release --features fault-commit-check-then-add --test commit_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-commit-take-store was not caught by commit_concurrency (loom)' cargo test -p kcore --release --features fault-commit-take-store --test commit_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-commit-no-recheck was not caught by commit_concurrency (shuttle)' cargo test -p kcore --release --features fault-commit-no-recheck --test commit_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-heapacct-load-store was not caught by heapacct_concurrency (loom)' cargo test -p kcore --release --features fault-heapacct-load-store --test heapacct_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-commit-settle-after-add was not caught by commit_concurrency (shuttle)' cargo test -p kcore --release --features fault-commit-settle-after-add --test commit_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-commit-merge-unmarked was not caught by commit_concurrency (shuttle)' cargo test -p kcore --release --features fault-commit-merge-unmarked --test commit_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-commit-flush-outside-move was not caught by commit_concurrency (shuttle)' cargo test -p kcore --release --features fault-commit-flush-outside-move --test commit_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-machine-note-gives-up was not caught by commit_concurrency (shuttle)' cargo test -p kcore --release --features fault-machine-note-gives-up --test commit_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-commit-drain-unmarked was not caught by commit_concurrency (shuttle)' cargo test -p kcore --release --features fault-commit-drain-unmarked --test commit_concurrency --target-dir target/neg-shuttle

# The kernel-limits epic's model checks and what they displaced (`models (jobs, swap)`, 2026-12-16; TESTING.md, Budgets): `models (machine)` was cancelled at its 10 minutes
# (run 49796941961) and `models (ledger)` ran 9 m 36 s to 9 m 55 s on all three of the epic's runs, 6 m 49 s to 8 m 19 s on `main`'s. Moved, with unchanged flags and controls (the runs merged into one loom and one shuttle line), from
# `os-models-ledger`: KLIM1's `job_closed_stack` and `job_listed_index` under loom with their three controls, KLIM13's `job_unlink_consumers` under shuttle with its control; from
# `os-models-machine`: KLIM7's `swapmap_loom` and the shuttle run of `swapmap_concurrency` with their three controls (two are KLIM7's, one is older), and SIO1's shuttle run of
# `rt::ring` with its two controls. The union of the three targets is what the two jobs ran.
os-models-jobs-swap:
	RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test job_closed_stack --test job_listed_index --test swapmap_loom --target-dir target/loom
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test swapmap_concurrency --test job_unlink_consumers --target-dir target/shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p kshared --release --test ring_concurrency --target-dir target/shuttle
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-closed-relaxed was not caught by job_closed_stack (loom)' cargo test -p kcore --release --features fault-closed-relaxed --test job_closed_stack --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-closed-clear-late was not caught by job_closed_stack (loom)' cargo test -p kcore --release --features fault-closed-clear-late --test job_closed_stack --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-listed-stays was not caught by job_listed_index (loom)' cargo test -p kcore --release --features fault-listed-stays --test job_listed_index --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-swap-summary-weak-order was not caught by swapmap_loom (loom)' cargo test -p kcore --release --features fault-swap-summary-weak-order --test swapmap_loom --target-dir target/neg-loom
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-swapmap-sub-then-empty was not caught by swapmap_concurrency (shuttle)' cargo test -p kcore --release --features fault-swapmap-sub-then-empty --test swapmap_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-swap-summary-before-leaf was not caught by swapmap_concurrency (shuttle)' cargo test -p kcore --release --features fault-swap-summary-before-leaf --test swapmap_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-unlink-shared-consume was not caught by job_unlink_consumers (shuttle)' cargo test -p kcore --release --features fault-unlink-shared-consume --test job_unlink_consumers --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-ring-flag-early was not caught by ring_concurrency (shuttle)' cargo test -p kshared --release --features fault-ring-flag-early --test ring_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-ring-no-recheck was not caught by ring_concurrency (shuttle)' cargo test -p kshared --release --features fault-ring-no-recheck --test ring_concurrency --target-dir target/neg-shuttle

# Host negative controls that the `host (controls)` job runs (no model checker, so no job of the models is needed; a job of their own since 2026-12-19: as a step of `host (rest)` they met its 10 minutes, run 50483247698): the ones `os-models-objects-slots` and
# `os-models-loom-observers` gave up at their 10 minutes (2026-12-13; TESTING.md, Budgets).
os-models-host-controls-rest:
	# OQ2 review (SW1): a duplicate made from a peeked record takes a plain reference, the shade left to the table's insert
	@scripts/neg_control.sh 'fault-socket-dup-plain-retain was not caught by peek_dup_barrier' cargo test -p kcore --features fault-socket-dup-plain-retain --test peek_dup_barrier --target-dir target/neg-prefix
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-socket-rights-on-abort was not caught by read_commit_concurrency' cargo test -p kcore --release --features fault-socket-rights-on-abort --test read_commit_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-socket-rights-unbounded was not caught by read_commit_concurrency' cargo test -p kcore --release --features fault-socket-rights-unbounded --test read_commit_concurrency --target-dir target/neg-shuttle
	# SC3's negative controls (hot_concurrency `shutdown_read_model`): READ answers Ok and shuts nothing; the peer's flag is set in a second take that settles nothing
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-socket-write-shut-unchecked was not caught by hot_concurrency control_socket_write_shut_unchecked' cargo test -p kcore --release --features fault-socket-write-shut-unchecked --test hot_concurrency --target-dir target/neg-shuttle -- --exact control_socket_write_shut_unchecked
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-socket-shutdown-read-lazy was not caught by hot_concurrency control_socket_shutdown_read_lazy' cargo test -p kcore --release --features fault-socket-shutdown-read-lazy --test hot_concurrency --target-dir target/neg-shuttle -- --exact control_socket_shutdown_read_lazy
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-socket-shutdown-read-second-take was not caught by hot_concurrency control_socket_shutdown_read_second_take_level' cargo test -p kcore --release --features fault-socket-shutdown-read-second-take --test hot_concurrency --target-dir target/neg-shuttle -- --exact control_socket_shutdown_read_second_take_level
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-socket-shutdown-read-second-take was not caught by hot_concurrency control_socket_shutdown_read_second_take_edge' cargo test -p kcore --release --features fault-socket-shutdown-read-second-take --test hot_concurrency --target-dir target/neg-shuttle -- --exact control_socket_shutdown_read_second_take_edge
	# OQ1's negative control: `RightsQ::bound` returns the read's whole size (a read goes on past a record's span and takes two records)
	@scripts/neg_control.sh 'fault-rightsq-bound-max was not caught by sockrights_model' cargo test -p kcore --features fault-rightsq-bound-max --test sockrights_model --target-dir target/neg-prefix
	@scripts/neg_control.sh 'fault-socket-rights-unbounded was not caught by socket_rights' cargo test -p ksys --features kcore/fault-socket-rights-unbounded --test socket_rights --target-dir target/neg-prefix
	@scripts/neg_control.sh 'fault-socket-rights-on-abort was not caught by socket_rights' cargo test -p ksys --features kcore/fault-socket-rights-on-abort --test socket_rights --target-dir target/neg-prefix
	# OQ3's negative control: a read that stops exactly short of a record's first byte delivers the record (rights before their byte; `unixshim::streamrights`'s model)
	@scripts/neg_control.sh 'fault-rights-early was not caught by stream_rights' cargo test -p unixshim --features fault-rights-early --test stream_rights --target-dir target/neg-prefix
	# OF3's negative controls: a taken user packet that stays queued, one that is not credited, a binding that is not moved behind the others, a touch of a bound object that wakes no port waiter, and WRITABLE for some room
	@scripts/neg_control.sh 'fault-port-packet-twice was not caught by port_model' cargo test -p kcore --features fault-port-packet-twice --test port_model --target-dir target/neg-port
	@scripts/neg_control.sh 'fault-port-no-credit was not caught by port_model' cargo test -p kcore --features fault-port-no-credit --test port_model --target-dir target/neg-port
	@scripts/neg_control.sh 'fault-port-binding-starves was not caught by port_model' cargo test -p kcore --features fault-port-binding-starves --test port_model --target-dir target/neg-port
	@scripts/neg_control.sh 'fault-writable-some-room was not caught by channel_model' cargo test -p kcore --features fault-writable-some-room --test channel_model --target-dir target/neg-port
	# ODV4's host controls (from `os-models-loom-observers`): the fence's look reading the head first must fail `cmdq_seen`'s property
	# test, and a fence's every look under the unit's lock again must fail the lock counts of `iodomain_calls`
	@scripts/neg_control.sh 'fault-cmdq-head-first was not caught by cmdq_seen' cargo test -p iommucore --features fault-cmdq-head-first --test cmdq_seen --target-dir target/neg-iommu
	@scripts/neg_control.sh 'fault-fence-look-locked was not caught by iodomain_calls' cargo test -p ksys --features fault-fence-look-locked --test iodomain_calls --target-dir target/neg-collect -- a_map_and_an_unmap_take_the_unit_once

# `os-models-shuttle` is two CI jobs since 2026-12-07 (`models (shuttle, controls)`: os-models-shuttle-controls; `models (shuttle, runs)`:
# os-models-shuttle-runs): one job ran 7.5 to 8.5 minutes and met its 10 on slow runners (epic gate 47882776391). The controls job grew with TTB2 and met its 10
# on the thread-tables epic gate (48388744066), so its host-only controls are a third job since 2026-12-09 (`models (host, controls)`: os-models-host-controls).
# The union is the same set but for the controls moved to os-models-futex (ODV2's ten host controls to os-models-futex-requeue, OMM1's and OMM2's six shuttle
# controls to os-models-futex-model, 2026-12-11): the feature gate and `make os-test` run both.
os-models-shuttle: os-models-shuttle-controls os-models-shuttle-controls-2 os-models-host-controls os-models-host-controls-2 os-models-shuttle-runs os-models-shuttle-runs-hot

# The negative controls under loom and shuttle of the frame records, the stop protocol, TTB2's donation graph, OSP4's timer, OF2's CPU clocks and OF3's port (about 5 minutes of make on CI)
os-models-shuttle-controls:
	# ORG1's negative controls (OD353): one list of destructions that every call shares (a reference another call pushed is lost under a take-out and a put-back), and a reaper that clears the peer-death counter with a store, not a swap
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-dying-shared was not caught by dying_list_concurrency (shuttle)' cargo test -p kcore --release --features fault-dying-shared --test dying_list_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-dead-peers-store was not caught by closed_log (shuttle)' cargo test -p kcore --release --features fault-dead-peers-store --test closed_log --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-notice-split-takes was not caught by iovec_notice_loom (shuttle)' cargo test -p kcore --release --features fault-notice-split-takes --test iovec_notice_loom --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-vector-no-repend was not caught by iovec_notice_loom (shuttle)' cargo test -p kcore --release --features fault-vector-no-repend --test iovec_notice_loom --target-dir target/neg-shuttle
	# MLK1 (OD315 (1), OD344): the frame records' and the stop protocol's negative controls (their runs are in `os-models-shuttle-runs`)
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-frame-plain-store was not caught by frame_concurrency (shuttle)' cargo test -p kcore --release --features fault-frame-plain-store --test frame_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-quiesce-no-wait was not caught by quiesce_concurrency (shuttle)' cargo test -p kcore --release --features fault-quiesce-no-wait --test quiesce_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-quiesce-generation-first was not caught by quiesce_concurrency (shuttle)' cargo test -p kcore --release --features fault-quiesce-generation-first --test quiesce_concurrency --target-dir target/neg-shuttle

# The second half of `os-models-shuttle-controls`, a CI job of its own (`models (shuttle, controls, 2)`) since 2026-12-18, the io-vmo-async epic's gate: the first was cancelled at 10 minutes (18 controls, each a rebuild
# of `kcore`: TESTING.md, Budgets).
os-models-shuttle-controls-2:
	# TTB2's negative controls (OD352): the donation graph's three faults, each caught by `donate_concurrency` under loom and shuttle (the unordered pair is caught by loom as a deadlock)
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-donate-no-revalidate was not caught by donate_concurrency (loom)' cargo test -p kcore --release --features fault-donate-no-revalidate --test donate_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-donate-check-first was not caught by donate_concurrency (loom)' cargo test -p kcore --release --features fault-donate-check-first --test donate_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-donate-pair-unordered was not caught by donate_concurrency (loom)' cargo test -p kcore --release --features fault-donate-pair-unordered --test donate_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-donate-no-revalidate was not caught by donate_concurrency (shuttle)' cargo test -p kcore --release --features fault-donate-no-revalidate --test donate_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-donate-check-first was not caught by donate_concurrency (shuttle)' cargo test -p kcore --release --features fault-donate-check-first --test donate_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-donate-pair-unordered was not caught by donate_concurrency (shuttle)' cargo test -p kcore --release --features fault-donate-pair-unordered --test donate_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-donate-no-callcheck was not caught by donate_concurrency (loom)' cargo test -p kcore --release --features fault-donate-no-callcheck --test donate_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-donate-no-callcheck was not caught by donate_concurrency (shuttle)' cargo test -p kcore --release --features fault-donate-no-callcheck --test donate_concurrency --target-dir target/neg-shuttle
	# OSP4's timer negative control: an expiry that raises under its hart's TIMERQ deadlocks against a set's OBJ then TIMERQ (shuttle)
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-timer-raise-under-timerq was not caught by timer_concurrency (shuttle)' cargo test -p kcore --release --features fault-timer-raise-under-timerq --test timer_concurrency --target-dir target/neg-shuttle
	# OF2's negative controls: the process CPU clocks with relaxed orderings (loom) and `set_cpu_alarm` that does not look for a thread that moved (shuttle)
	@RUSTFLAGS="--cfg loom" scripts/neg_control.sh 'fault-cpuclock-relaxed was not caught by cpu_clock_concurrency' cargo test -p kcore --release --features fault-cpuclock-relaxed --test cpu_clock_concurrency --target-dir target/neg-loom
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-cpu-alarm-no-retry was not caught by cpu_clock_concurrency' cargo test -p kcore --release --features fault-cpu-alarm-no-retry --test cpu_clock_concurrency --target-dir target/neg-shuttle

# The negative controls that run on the host (no model checker) with the scheduler, sweep, hart set and port models: OSP3's sweep, the scheduler, SC2, KSC5's hart set and OF3's port and channel models (about 3.5 minutes of make on CI).
# Split from `os-models-shuttle-controls` on 2026-12-09 (its job ran into its 10 minutes after TTB2 added six controls): the CI job `models (host, controls)`. The shuttle controls of ODV2's
# models are here too since 2026-12-11 (the controls job met its 10 minutes again with them; this job ran 3.5), and three of OF3's port controls since the obj0-devices smoke (`models (shuttle, controls)` ran 572 s there and was cancelled at its 10 minutes on the next run: each control is a 25 s rebuild of `kcore`). SC2's, KSC5's and OF3's
# port and channel models' host controls (ten) moved on to `os-models-futex-requeue` on 2026-12-11: this job was cancelled at its 10 minutes on the obj0-devices smoke's second run
# (48833193399), in its last control.
os-models-host-controls:
	# OLF5's negative control: a match that records no word for its waiter (`object_wait` would sleep again after a signal cleared at once)
	@scripts/neg_control.sh 'fault-wait-no-latch was not caught by observer_model' cargo test -p kcore --features fault-wait-no-latch --test observer_model --target-dir target/neg-latch
	# IPF1's negative controls: a write that takes the place of a message out with a one-section read, and a read that says PEER_CLOSED while it is out
	@scripts/neg_control.sh 'fault-lent-no-room was not caught by hot_calls' cargo test -p kcore --features fault-lent-no-room --test hot_calls --target-dir target/neg-lent
	@scripts/neg_control.sh 'fault-lent-peer-closed was not caught by hot_calls' cargo test -p kcore --features fault-lent-peer-closed --test hot_calls --target-dir target/neg-lent
	# OF3's negative controls: a taken user packet that stays queued, one that is not credited, a binding that is not moved behind the others, a touch of a bound object that wakes no port waiter, and WRITABLE for some room
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-port-packet-twice was not caught by port_concurrency' cargo test -p kcore --release --features fault-port-packet-twice --test port_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-port-no-credit was not caught by port_concurrency' cargo test -p kcore --release --features fault-port-no-credit --test port_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-port-no-binder-wake was not caught by port_concurrency' cargo test -p kcore --release --features fault-port-no-binder-wake --test port_concurrency --target-dir target/neg-shuttle
	# ORG4's negative control: the end words of a process's cell are stored before the attention bump (`kcore::attention::raise`'s order); with the bump first the test sees the word moved inside the mark
	@scripts/neg_control.sh 'fault-attention-bump-first was not caught by klock aslock' cargo test -p klock --features fault-attention-bump-first --test aslock --target-dir target/neg-aslock
	# OSP3's negative control: a handle table's insert that does not shade its object (the sweep's write barrier) must fail the sweep's slice tests, the one with an insert under another hart's slice included
	# ORG1's negative control (OD353): a finished body left in its slot on no list is out of `live`, the meter and the ledger; the shells outstanding (`Shared::dying_owed`) must show it
	@scripts/neg_control.sh 'fault-dying-leak-shell was not caught by dying_refs_oracle' cargo test -p kcore --features fault-dying-leak-shell --test dying_refs_oracle --target-dir target/neg-leakshell
	@scripts/neg_control.sh 'fault-offline-skip-blocked was not caught by sched_offline' cargo test -p kcore --features fault-offline-skip-blocked --test sched_offline --target-dir target/neg-offline
	@scripts/neg_control.sh 'fault-offline-pin-open was not caught by sched2_smp_model' cargo test -p kcore --features fault-offline-pin-open --test sched2_smp_model --target-dir target/neg-offline

# The shuttle controls of ODV2's review, from `os-models-host-controls`, a CI job of its own (`models (host, controls, 2)`) since 2026-12-18, the io-vmo-async epic's gate (the first met 7 m 21 s with 16 controls; TESTING.md, Budgets).
os-models-host-controls-2:
	# ODV2 (review): the lock-free reads of the vectors' words against the writers (the vectors' concurrency model with its memory that panics on a write to a freed frame), the identity words, the placement word, the
	# work loop and the source requests; each control is a feature of kcore that the model must catch
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-readers-uncounted was not caught by iodomain_vectors_concurrency' cargo test -p kcore --release --features fault-readers-uncounted --test iodomain_vectors_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-leak-no-recheck was not caught by iodomain_vectors_concurrency' cargo test -p kcore --release --features fault-leak-no-recheck --test iodomain_vectors_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-attach-split-takes was not caught by iodomain_vectors_concurrency' cargo test -p kcore --release --features fault-attach-split-takes --test iodomain_vectors_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-idword-transient-free was not caught by msiid_words_concurrency' cargo test -p kcore --release --features fault-idword-transient-free --test msiid_words_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-place-check-outside was not caught by route_place_concurrency' cargo test -p kcore --release --features fault-place-check-outside --test route_place_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-claim-no-count was not caught by route_place_concurrency' cargo test -p kcore --release --features fault-claim-no-count --test route_place_concurrency --target-dir target/neg-shuttle
	# (moved here from `os-models-futex-model` on 2026-12-25, the streams epic's gate: that job ran 8 m 20 s; this one ran 3 m 5 s)
	# STR15: an unclaim that clears the note's bit leaves two notes for one file (`vmofamily_model`'s claim, death and re-claim steps)
	@scripts/neg_control.sh 'fault-holders-unclaim-clears-pending was not caught by vmofamily_model' cargo test -p kcore --features fault-holders-unclaim-clears-pending --test vmofamily_model --target-dir target/neg-holders
	@scripts/neg_control.sh 'fault-holders-claim-no-read was not caught by vmofamily_model' cargo test -p kcore --features fault-holders-claim-no-read --test vmofamily_model --target-dir target/neg-holders

# The first part of the shuttle runs, with the controls of IOMMU7, OSP2's epoch scheme, OSP5's slot pool and process table and OSP3's handle table (about 4 minutes on CI)
os-models-shuttle-runs:
	# T52 (OD508): a stream's lock against the walk of exit and fflush(NULL); the test also fails unless the model catches each fault it plants
	RUSTFLAGS="--cfg shuttle" cargo test -p stdiocore --release --test walk_shuttle --target-dir target/shuttle
	# IOMMU7's negative control on the host: basic-translate MSI entries (the device's data word reaches the hart) must fail the vector model
	@scripts/neg_control.sh 'fault-iommu-msi-basic was not caught by iodomain_vectors_model' cargo test -p kcore --features fault-iommu-msi-basic --test iodomain_vectors_model --target-dir target/neg-msi
	RUSTFLAGS="--cfg shuttle" cargo test -p klock --release --test spin_concurrency --test epoch_concurrency --target-dir target/shuttle
	# OSP2: the two controls shuttle can see (its memory is sequentially consistent, so the three fences are loom's alone)
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-epoch-reclaim-early was not caught by epoch_concurrency (shuttle)' cargo test -p klock --release --features fault-epoch-reclaim-early --test epoch_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-epoch-ignore-participant was not caught by epoch_concurrency (shuttle)' cargo test -p klock --release --features fault-epoch-ignore-participant --test epoch_concurrency --target-dir target/neg-shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p klock --release --test sweep_grace --target-dir target/shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-epoch-grace-early was not caught by sweep_grace (shuttle)' cargo test -p klock --release --features fault-epoch-grace-early --test sweep_grace --target-dir target/neg-shuttle
	# OSP5: the slot pool under shuttle (with a fourth model, three harts churning through everything at once), and its three negative controls
	RUSTFLAGS="--cfg shuttle" cargo test -p klock --release --test slot_pool_concurrency --target-dir target/shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-slot-reuse-no-epoch was not caught by slot_pool_concurrency (shuttle)' cargo test -p klock --release --features fault-slot-reuse-no-epoch --test slot_pool_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-slot-list-unlocked was not caught by slot_pool_concurrency (shuttle)' cargo test -p klock --release --features fault-slot-list-unlocked --test slot_pool_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-slot-drain-unlocked was not caught by slot_pool_concurrency (shuttle)' cargo test -p klock --release --features fault-slot-drain-unlocked --test slot_pool_concurrency --target-dir target/neg-shuttle
	# MLK3 (OD347): the VMO store's table of families under shuttle, and its two negative controls
	RUSTFLAGS="--cfg shuttle" cargo test -p klock --release --test famtab_concurrency --target-dir target/shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-famtab-free-early was not caught by famtab_concurrency (shuttle)' cargo test -p klock --release --features fault-famtab-free-early --test famtab_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-famtab-queue-no-flag was not caught by famtab_concurrency (shuttle)' cargo test -p klock --release --features fault-famtab-queue-no-flag --test famtab_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-famtab-hint-order was not caught by famtab_concurrency (shuttle)' cargo test -p klock --release --features fault-famtab-hint-order --test famtab_concurrency --target-dir target/neg-shuttle
	# ODV1: the work queue and the deferred-work models under shuttle (the worker that never sleeps with work queued, the owed kick, the lift's raise and lower, the device kind's help), with their negative controls (loom's memory is not sequentially consistent, so the park and the lift are shuttle's alone)
	RUSTFLAGS="--cfg shuttle" cargo test -p klock --release --test workq --target-dir target/shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-workq-idle-after-run was not caught by workq (shuttle)' cargo test -p klock --release --features fault-workq-idle-after-run --test workq --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-workq-no-guard was not caught by workq (shuttle)' cargo test -p klock --release --features fault-workq-no-guard --test workq --target-dir target/neg-shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test deferred_model --target-dir target/shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-deferred-look-first was not caught by deferred_model (shuttle)' cargo test -p kcore --release --features fault-deferred-look-first --test deferred_model --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-deferred-kick-lost was not caught by deferred_model (shuttle)' cargo test -p kcore --release --features fault-deferred-kick-lost --test deferred_model --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-lift-plain-store was not caught by deferred_model (shuttle)' cargo test -p kcore --release --features fault-lift-plain-store --test deferred_model --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-help-try-running was not caught by deferred_model (shuttle)' cargo test -p kcore --release --features fault-help-try-running --test deferred_model --target-dir target/neg-shuttle
	# ORG3: the collector's sleep (prepare first) and its lift (asked by atomics, applied by the collector thread alone), with their controls
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test collector_sleep --test collector_lift --test collector_room --target-dir target/shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-collector-look-first was not caught by collector_sleep (shuttle)' cargo test -p kcore --release --features fault-collector-look-first --test collector_sleep --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-lift-caller-sets was not caught by collector_lift (shuttle)' cargo test -p kcore --release --features fault-lift-caller-sets --test collector_lift --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-lift-help-sets was not caught by collector_lift (shuttle)' cargo test -p kcore --release --features fault-lift-help-sets --test collector_lift --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-room-read-last-first was not caught by collector_room (shuttle)' cargo test -p kcore --release --features fault-room-read-last-first --test collector_room --target-dir target/neg-shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p klock --release --test ptab_concurrency --target-dir target/shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-ptab-free-early was not caught by ptab_concurrency (shuttle)' cargo test -p klock --release --features fault-ptab-free-early --test ptab_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-ptab-vacate-no-wait was not caught by ptab_concurrency (shuttle)' cargo test -p klock --release --features fault-ptab-vacate-no-wait --test ptab_concurrency --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-ptab-insert-head was not caught by ptab_concurrency (shuttle)' cargo test -p klock --release --features fault-ptab-insert-head --test ptab_concurrency --target-dir target/neg-shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p klock --release --test ttab_concurrency --target-dir target/shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-ttab-free-early was not caught by ttab_concurrency (shuttle)' cargo test -p klock --release --features fault-ttab-free-early --test ttab_concurrency --target-dir target/neg-shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p netring --release --test doorbell_concurrency --target-dir target/shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test latch_concurrency --target-dir target/shuttle
	# JBO1: the job heads' direct count under shuttle, and its negative control
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test job_head_concurrency --target-dir target/shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-jobhead-unretained was not caught by job_head_concurrency (shuttle)' cargo test -p kcore --release --features fault-jobhead-unretained --test job_head_concurrency --target-dir target/neg-shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test frame_concurrency --target-dir target/shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test quiesce_concurrency --target-dir target/shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test ticket_concurrency --target-dir target/shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test futex_concurrency --test futex_requeue_concurrency --test pifutex_concurrency --test donate_concurrency --test fp_claim_concurrency --test usync_concurrency --test timer_concurrency --test cpu_list_model --target-dir target/shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test idle_concurrency --test charge_migrate_concurrency --test sched_offline_concurrency --target-dir target/shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test rq_concurrency --target-dir target/shuttle
	# OD520: the shuttle runs no target had (the first three have their loom runs in `models`, the rest in `models` and `models (loom, waits)`)
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test spaceop_loom --test closed_log --test dying_list_concurrency --test backstop_concurrency --test proc_state_model --test suspend_concurrency --test thread_flags_concurrency --target-dir target/shuttle

# The second part of the shuttle runs (OF2's CPU clocks onward: the page, VMO and IOMMU models, OF3's port, the hot lists and OSP5's creation, with their controls),
# split from `os-models-shuttle-runs` on 2026-12-09 (it ran 9 minutes 13 seconds on the pull request gate of #957): the CI job `models (shuttle, runs, hot)`.
os-models-shuttle-runs-hot:
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test fcache_concurrency --test ran_on_concurrency --test cpu_clock_concurrency --target-dir target/shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test read_commit_concurrency --target-dir target/shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test vmofamily_concurrency --test vmofam_locks_concurrency --test frozen_concurrency --test cow_sync_concurrency --target-dir target/shuttle
	# OMM1: a pager's waiters under its lock (`pager_waitlist`: a page's waiters, a supply, a cancel and flushers; one write per page, no lost wake) and the
	# dead-pager scan of the memory worker (`dead_pager_scan`: every pager whose reader died is found once)
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test pager_waitlist --test pager_events_loom --test grant_loom --test trap_concurrency --test fence_model --test fence_chain --test dead_pager_scan --test pager_writeback_concurrency --test reclaim_concurrency --test swap_concurrency --test swap_starved_loom --test aread_loom --test holders_loom --test seal_concurrency --target-dir target/shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test park_concurrency --target-dir target/shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test iodomain_concurrency --target-dir target/shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test iodomain_vectors_concurrency --target-dir target/shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test iovec_notice_loom --target-dir target/shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test msiid_words_concurrency --test route_place_concurrency --test work_loop_concurrency --test wants_concurrency --test iodomain_fault_seq --target-dir target/shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test port_concurrency --target-dir target/shuttle
	RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test observer_concurrency --test hot_concurrency --target-dir target/shuttle
	# (red epic gate 47913109180 and its review: a bind or a rearm that looks at the object's word in a take of its own, apart from the take that joins or tells
	# the binding, loses a hot write between them; an unbind that frees the port's slot before the object's list lets go of it loses a hot packet to a cascade.
	# Each control's test passes only when its model is caught for its reason, and then fails on purpose: `control` in hot_concurrency.rs)
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-bind-told-apart was not caught by hot_concurrency control_bind_told_apart_level' cargo test -p kcore --release --features fault-bind-told-apart --test hot_concurrency --target-dir target/neg-shuttle -- --exact control_bind_told_apart_level
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-bind-told-apart was not caught by hot_concurrency control_bind_told_apart_oneshot' cargo test -p kcore --release --features fault-bind-told-apart --test hot_concurrency --target-dir target/neg-shuttle -- --exact control_bind_told_apart_oneshot
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-bind-told-apart was not caught by hot_concurrency control_bind_told_apart_edge' cargo test -p kcore --release --features fault-bind-told-apart --test hot_concurrency --target-dir target/neg-shuttle -- --exact control_bind_told_apart_edge
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-bind-told-apart was not caught by hot_concurrency control_bind_told_apart_peer_close' cargo test -p kcore --release --features fault-bind-told-apart --test hot_concurrency --target-dir target/neg-shuttle -- --exact control_bind_told_apart_peer_close
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-rearm-told-apart was not caught by hot_concurrency control_rearm_told_apart_armed' cargo test -p kcore --release --features fault-rearm-told-apart --test hot_concurrency --target-dir target/neg-shuttle -- --exact control_rearm_told_apart_armed
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-rearm-told-apart was not caught by hot_concurrency control_rearm_told_apart_disarmed' cargo test -p kcore --release --features fault-rearm-told-apart --test hot_concurrency --target-dir target/neg-shuttle -- --exact control_rearm_told_apart_disarmed
	# (IPK1: `object_signal_peer` writes the peer's bits in a take that settles nothing: the bit is not in the word when the call returns)
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-signal-peer-unsettled was not caught by hot_concurrency control_signal_peer_unsettled_level' cargo test -p kcore --release --features fault-signal-peer-unsettled --test hot_concurrency --target-dir target/neg-shuttle -- --exact control_signal_peer_unsettled_level
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-signal-peer-unsettled was not caught by hot_concurrency control_signal_peer_unsettled_edge' cargo test -p kcore --release --features fault-signal-peer-unsettled --test hot_concurrency --target-dir target/neg-shuttle -- --exact control_signal_peer_unsettled_edge
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-unbind-frees-first was not caught by hot_concurrency control_unbind_frees_first' cargo test -p kcore --release --features fault-unbind-frees-first --test hot_concurrency --target-dir target/neg-shuttle -- --exact control_unbind_frees_first
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-putback-told-apart was not caught by hot_concurrency control_putback_told_apart' cargo test -p kcore --release --features fault-putback-told-apart --test hot_concurrency --target-dir target/neg-shuttle -- --exact control_putback_told_apart
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-putback-per-entry was not caught by hot_concurrency control_putback_per_entry' cargo test -p kcore --release --features fault-putback-per-entry --test hot_concurrency --target-dir target/neg-shuttle -- --exact control_putback_per_entry
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-withdraw-ignores-out was not caught by hot_concurrency control_withdraw_ignores_out' cargo test -p kcore --release --features fault-withdraw-ignores-out --test hot_concurrency --target-dir target/neg-shuttle -- --exact control_withdraw_ignores_out
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-call-end-leaks-reply was not caught by hot_concurrency control_call_end_leaks_reply' cargo test -p kcore --release --features fault-call-end-leaks-reply --test hot_concurrency --target-dir target/neg-shuttle -- --exact control_call_end_leaks_reply
	# OF3's port, the hot lists' and the CPU lists' negative controls (moved from `os-models-shuttle-controls` on 2026-12-12: that job ran 551 s; TESTING.md, Budgets)
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-bind-check-apart was not caught by port_concurrency' cargo test -p kcore --release --features fault-bind-check-apart --test port_concurrency --target-dir target/neg-shuttle -- two_binds_of_one_key
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-cpu-sync-outside-obj was not caught by cpu_list_model' cargo test -p kcore --release --features fault-cpu-sync-outside-obj --test cpu_list_model --target-dir target/neg-shuttle
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-obs-stack-no-tag was not caught by observer_concurrency' cargo test -p kcore --release --features fault-obs-stack-no-tag --test observer_concurrency --target-dir target/neg-shuttle
	# WN1: an append to an answer's wake chain that does not claim the record cuts the chain another answer is draining
	@RUSTFLAGS="--cfg shuttle" scripts/neg_control.sh 'fault-wake-chain-no-flag was not caught by observer_concurrency' cargo test -p kcore --release --features fault-wake-chain-no-flag --test observer_concurrency --target-dir target/neg-shuttle -- a_record_matched_again_while_its_chain_drains
	@scripts/neg_control.sh 'fault-cpu-tick-thread-only was not caught by cpu_list_concurrency' cargo test -p kcore --release --features fault-cpu-tick-thread-only --test cpu_list_concurrency

# Miri needs a nightly toolchain with the miri component: the pin of `init/rust-toolchain.toml` (DL2: one nightly for user space and Miri; `rustup toolchain
# install <pin> --profile minimal --component miri --component rust-src`); CI runs it, `make check` does not.
# Of kcore, only the unit tests and the frame-database model run under Miri: the page-table and
# address-space model tests are minutes slow there, and kcore forbids unsafe code,
# so Miri has little to find in them (the fake memory in the tests is safe code too).
# `make os-miri` is all of it, one shard after the other (about six hours on a hosted runner). The soak runs it as the
# shards `os-miri-1` .. `os-miri-6`, each its own job and each a piece of at most about 70 minutes (T283; TEST-TOOLS.md has the
# minutes). Every file in ksys/tests/ and iommucore/tests/ is in exactly one MIRI_KSYS_n or MIRI_IOMMU_n (`make docs-check`
# refuses a file in none or in two).
MIRI_KSYS_1 := code_policy grant_calls trap_calls iodomain_calls create_calls exception_calls job_calls job_walk_cost family_walk_cost pager_calls pager_events swap_flush place_anywhere narrow_calls rights_table fence_lend spaceop_lend stale_ends tag_reuse
MIRI_KSYS_2 := hold_node_balance fuzz proc_calls read_commit ipc_calls socket_vec socket_rights spawn_calls start_calls vmo_calls wait_calls allocfail aread_calls aread_model entry
MIRI_KSYS_3 := iodomain_free_slices collector_model thread_set_model shootdown_model io_frames record_bytes family_calls reclaim_calls nonpaged_calls info_calls proc_table rounds aread_steps aread_concurrency
MIRI_IOMMU_3 := msi_model vectors accessors sim_bringup store_order
MIRI_IOMMU_4 := iopt_model queues ddt_model
MIRI_IOMMU_5 := iova_props iova_chunks sim_conformance
MIRI_IOMMU_6 := walkers cmdq_seen
MIRI_SHARDS := os-miri-1 os-miri-2 os-miri-3 os-miri-4 os-miri-5 os-miri-6
os-miri:
	$(MAKE) $(MIRI_SHARDS)
os-miri-1:
	cargo +$(MIRI_TOOLCHAIN) miri test -p ksys $(addprefix --test ,$(MIRI_KSYS_1)) --target-dir target/miri
os-miri-2:
	# (the allocation-failure sweep starts child processes of itself, which Miri cannot do; the host run and `os-allocfail` cover it)
	cargo +$(MIRI_TOOLCHAIN) miri test -p ksys $(addprefix --test ,$(MIRI_KSYS_2)) --target-dir target/miri -- --skip every_failing_allocation_is_reported_as_no_memory_and_leaves_the_state_clean
os-miri-3:
	cargo +$(MIRI_TOOLCHAIN) miri test -p abi -p kcore -p kshared --lib --test frame_model --test direct_copy --target-dir target/miri
	cargo +$(MIRI_TOOLCHAIN) miri test -p ksys --lib $(addprefix --test ,$(MIRI_KSYS_3)) --target-dir target/miri
	cargo +$(MIRI_TOOLCHAIN) miri test -p ksys --doc --target-dir target/miri
	cargo +$(MIRI_TOOLCHAIN) miri test -p klock --target-dir target/miri
	cargo +$(MIRI_TOOLCHAIN) miri test -p iommucore --lib $(addprefix --test ,$(MIRI_IOMMU_3)) --target-dir target/miri
	cargo +$(MIRI_TOOLCHAIN) miri test -p iommucore --doc --target-dir target/miri
os-miri-4:
	cargo +$(MIRI_TOOLCHAIN) miri test -p iommucore $(addprefix --test ,$(MIRI_IOMMU_4)) --target-dir target/miri
os-miri-5:
	cargo +$(MIRI_TOOLCHAIN) miri test -p iommucore $(addprefix --test ,$(MIRI_IOMMU_5)) --target-dir target/miri
os-miri-6:
	cargo +$(MIRI_TOOLCHAIN) miri test -p iommucore $(addprefix --test ,$(MIRI_IOMMU_6)) --target-dir target/miri

# Tier 1 (smoke, OD83): the whole suite once, on the default (AIA) machine at four harts. The normal
# kernel at four harts is also the fastest full run (35 s: waits overlap).
# The suite is eleven boots, shards `a`, `b`, `c`, `d`, `f`, `g`, `h`, `i`, `j`, `l` and `m` (`m` since 2026-12-28) (OD121; `c` since the wake-observers epic, `f` since 2026-12-25, `g` and `h` since 2026-12-27, `i`, `j` and `l` since the second round of that day; `k` is the kernel-only boot's), so CI can run them as parallel jobs and each fits its budget with room;
# locally `make os-boot-test-smoke` runs both, one after the other.
os-boot-test-smoke: suite-sources os-boot-test-smoke-a os-boot-test-smoke-b os-boot-test-smoke-c os-boot-test-smoke-d os-boot-test-smoke-f os-boot-test-smoke-g os-boot-test-smoke-h os-boot-test-smoke-i os-boot-test-smoke-j os-boot-test-smoke-l os-boot-test-smoke-m

os-boot-test-smoke-a: kernel-main
	OS_SHARD=a OS_SMP=4 python3 scripts/os_boot_test.py $(OS_ELF)

os-boot-test-smoke-b: kernel-main
	OS_SHARD=b OS_SMP=4 python3 scripts/os_boot_test.py $(OS_ELF)

# shard c: the slowest tests of what was shard a (smoke a ran into its 10 minutes, red epic gate 47630980214; TESTING.md, Budgets)
os-boot-test-smoke-c: kernel-main
	OS_SHARD=c OS_SMP=4 python3 scripts/os_boot_test.py $(OS_ELF)

# shard d: the next slowest tests of what was left of shard a (smoke a took 570 of its 600 seconds, red run 50431842414; TESTING.md, Budgets)
os-boot-test-smoke-d: kernel-main
	OS_SHARD=d OS_SMP=4 python3 scripts/os_boot_test.py $(OS_ELF)

# shard f (`e` is the end-of-range boot): mid-sized tests of what was left of shard a (smoke a was cancelled at its 10 minutes, red run 51744664572; TESTING.md, Budgets)
os-boot-test-smoke-f: suite-sources kernel-main
	OS_SHARD=f OS_SMP=4 python3 scripts/os_boot_test.py $(OS_ELF)

# shard m: the later part of shard f (smoke f ran 587 of its 600 s on the sockets epic's gate, 2026-12-28; TESTING.md, Budgets)
os-boot-test-smoke-m: suite-sources kernel-main
	OS_SHARD=m OS_SMP=4 python3 scripts/os_boot_test.py $(OS_ELF)

# shard g: the heavier tests of what was left of shard a, and shard h: half of shard c (smoke a and smoke c were cut at their 10 minutes on the sockets epic's gate, 2026-12-27, runs 52096017343 to 52105621746; TESTING.md, Budgets)
os-boot-test-smoke-g: suite-sources kernel-main
	OS_SHARD=g OS_SMP=4 python3 scripts/os_boot_test.py $(OS_ELF)

os-boot-test-smoke-h: kernel-main
	OS_SHARD=h OS_SMP=4 python3 scripts/os_boot_test.py $(OS_ELF)

# shard i: half of shard d, shard j: what was shard a's heavier half, shard l: half of shard b's network tests (smoke d, a and b were at 9 to 10 minutes on the sockets epic's gate, 2026-12-27,
# run 52116714279: `kernel (smoke d)` was cut; TESTING.md, Budgets, the second round)
os-boot-test-smoke-i: kernel-main
	OS_SHARD=i OS_SMP=4 python3 scripts/os_boot_test.py $(OS_ELF)

os-boot-test-smoke-j: kernel-main
	OS_SHARD=j OS_SMP=4 python3 scripts/os_boot_test.py $(OS_ELF)

os-boot-test-smoke-l: kernel-main
	OS_SHARD=l OS_SMP=4 python3 scripts/os_boot_test.py $(OS_ELF)

# The kernel-only boot (KT1, KERNEL-V1-SPEC 8): the kernel, `init` and the Kernel tests of the suite (`init/ktests.txt`: the PCI disks,
# no network), as shard `k`. `os-ktest` boots the test build at one, two and four harts; `os-ktest-release` the optimised build
# (debug assertions and overflow checks off, no fat LTO so that the build is short) at four. The harness check proves the shard's
# required list holds no System test and fails when a Kernel test is missing.
os-ktest: suite-sources os-ktest-small os-ktest-small-2 os-ktest-2 os-ktest-4 os-ktest-4-2 os-ktest-4-3 os-ktest-4-4 os-ktest-4-swap os-ktest-4-swap-2 os-ktest-4-swap-3 os-ktest-4-swap-4

# one hart, without the tests marked `slow` in init/ktests.txt (the harness check first)
# (in two slices, `OS_KSLICE=0/2` here and `1/2` in `os-ktest-small-2`: the one boot was 5 minutes of the 10 of its job, red run 50431842414; TESTING.md, Budgets)
os-ktest-small: suite-sources kernel-main
	OS_SHARD=k python3 scripts/os_boot_test.py --selftest-k
	# HD2: one hart under `aslr=off` (every placement the first fit; random placement runs at two and four harts)
	OS_BOOT_ARGS="aslr=off" OS_KSLICE=0/2 OS_SHARD=k OS_KFAST=1 OS_SMP=1 python3 scripts/os_boot_test.py $(OS_ELF)
	# HD3: ten boots, at least six distinct slides, four distinct direct-map bases and four distinct kernel-stack window bases; `kaslr=off` gives one layout
	python3 scripts/kaslr_check.py $(OS_ELF)

os-ktest-small-2: suite-sources kernel-main
	OS_BOOT_ARGS="aslr=off" OS_KSLICE=1/2 OS_SHARD=k OS_KFAST=1 OS_SMP=1 python3 scripts/os_boot_test.py $(OS_ELF)

# two harts, without the tests marked `slow`. AB3 (CNT1): every counter started 16 below 2^32, so the whole shard runs across the old 32-bit boundaries (counters
# from zero run at one and four harts). VID2: and every VMO family's slot and every family tag's slot starts at its last generation (`vmogen:0xff,vmotag:0xffffffff`,
# both clamped), so each place wraps at its first reuse and the whole shard runs with places reused all the time. One boot, not two: the plain two-hart boot was a third copy of the shard (red smoke 46168818849). It was the second boot
# of `os-ktest-small` until the obj0-memory epic's smokes ran that job into its 10 minutes, then the second step of the swap job until the obj0-lifecycle
# epic's gate cancelled that one (TESTING.md, Budgets): CI runs it in `kernel (home computer)`.
os-ktest-2: suite-sources kernel-main
	OS_BOOT_ARGS="ff=tid:0xfffffff0,koid:0xfffffff0,objgen:0xfffffff0,handlegen:0xfffffff0,fptoken:0xfffffff0,vmogen:0xff,vmotag:0xffffffff" OS_SHARD=k OS_KFAST=1 OS_SMP=2 python3 scripts/os_boot_test.py $(OS_ELF)

# four harts, every Kernel test between this target and `os-ktest-4-swap`
# (in two boots, as the 4 GiB one is: the one boot ran at the edge of its 10-minute job, red smoke 47617627701; TESTING.md, Budgets)
# (and the first half in four slices, `OS_KSLICE=0/4` here, `1/4` in `os-ktest-4-2`, `2/4` in `os-ktest-4-3` and `3/4` in `os-ktest-4-4`: two slices were 5 minutes of boot in a job of 10 on a
# fast runner and cut at its 10 minutes on a slow one, the sockets epic's gate, runs 52096017343 to 52105621746; TESTING.md, Budgets)
os-ktest-4: suite-sources kernel-main
	OS_KPART=noswap OS_KSLICE=0/4 OS_SHARD=k OS_SMP=4 python3 scripts/os_boot_test.py $(OS_ELF)

os-ktest-4-2: suite-sources kernel-main
	OS_KPART=noswap OS_KSLICE=1/4 OS_SHARD=k OS_SMP=4 python3 scripts/os_boot_test.py $(OS_ELF)

os-ktest-4-3: suite-sources kernel-main
	OS_KPART=noswap OS_KSLICE=2/4 OS_SHARD=k OS_SMP=4 python3 scripts/os_boot_test.py $(OS_ELF)

os-ktest-4-4: suite-sources kernel-main
	OS_KPART=noswap OS_KSLICE=3/4 OS_SHARD=k OS_SMP=4 python3 scripts/os_boot_test.py $(OS_ELF)

# the other half: the heavy swap tests (134 s of guest time) and the five heavy lifecycle tests (`LIFECYCLE_HEAVY` of the harness), after the kernel's own tests. A separate CI job.
os-ktest-4-swap: suite-sources kernel-main
	OS_KPART=swap OS_KSLICE=0/4 OS_SHARD=k OS_SMP=4 python3 scripts/os_boot_test.py $(OS_ELF)

# (the swap half in four slices, `OS_KSLICE=0/4` above, `1/4` here, `2/4` in `-3` and `3/4` in `-4`: it was two slices, `0/2` and `1/2`, after 606 s of 600 in one job, run 50497388016,
# and the second of those was cut at 616 s on the sockets epic's gate, 2026-12-27, run 52125500873; TESTING.md, Budgets, the third round)
os-ktest-4-swap-2: suite-sources kernel-main
	OS_KPART=swap OS_KSLICE=1/4 OS_SHARD=k OS_SMP=4 python3 scripts/os_boot_test.py $(OS_ELF)

os-ktest-4-swap-3: suite-sources kernel-main
	OS_KPART=swap OS_KSLICE=2/4 OS_SHARD=k OS_SMP=4 python3 scripts/os_boot_test.py $(OS_ELF)

os-ktest-4-swap-4: suite-sources kernel-main
	OS_KPART=swap OS_KSLICE=3/4 OS_SHARD=k OS_SMP=4 python3 scripts/os_boot_test.py $(OS_ELF)

# The kernel-only boot at 4 GiB of RAM (T207 PR 4, B1): the Kernel tests at four harts on a kernel built with `latency-trace`; the first test commits a
# 2 GiB VMO whole, unmaps, decommits and kills its last holder, and fails when an interrupts-off span (debug_stat 14) is over B1's smoke bound (20 ms): a call whose chunks no longer have a window between them.
OS_KBIG_ELF := target/os-kbig/$(KERNEL_TARGET)/debug/kernel
os-ktest-big: suite-sources os-user
	$(UNLESS_PREBUILT) (cd kernel && cargo build --features latency-trace --target-dir ../target/os-kbig)
	OS_KPART=rest OS_RAM=4G OS_KFAST=1 OS_SHARD=k OS_SMP=4 OS_BOOT_TIMEOUT=300 python3 scripts/os_boot_test.py $(OS_KBIG_ELF)

# The other half of the 4 GiB boot (it outgrew 300 s as one): the one test that makes 33,000 threads, alone, after the kernel's own tests. A separate CI job.
os-ktest-big-threads: suite-sources os-user
	$(UNLESS_PREBUILT) (cd kernel && cargo build --features latency-trace --target-dir ../target/os-kbig)
	OS_KPART=threads OS_RAM=4G OS_KFAST=1 OS_SHARD=k OS_SMP=4 OS_BOOT_TIMEOUT=300 python3 scripts/os_boot_test.py $(OS_KBIG_ELF)

OS_KREL_ELF := target/os-krelease/$(KERNEL_TARGET)/release/kernel
# (in four slices, `OS_KSLICE=0/4` here, `1/4` in `os-ktest-release-2`, `2/4` in `os-ktest-release-3` and `3/4` in `os-ktest-release-4`: two slices were cancelled at 10 minutes, run 50497388016,
# and again on the sockets epic's gate, runs 52096017343 to 52105621746; TESTING.md, Budgets)
os-ktest-release: suite-sources
	$(UNLESS_PREBUILT) scripts/user_cargo.sh build --release
	$(UNLESS_PREBUILT) (cd kernel && OS_USER_PROFILE=release cargo build --release --target-dir ../target/os-krelease)
	OS_KSLICE=0/4 OS_SHARD=k OS_SMP=4 python3 scripts/os_boot_test.py $(OS_KREL_ELF)

os-ktest-release-2: suite-sources
	$(UNLESS_PREBUILT) scripts/user_cargo.sh build --release
	$(UNLESS_PREBUILT) (cd kernel && OS_USER_PROFILE=release cargo build --release --target-dir ../target/os-krelease)
	OS_KSLICE=1/4 OS_SHARD=k OS_SMP=4 python3 scripts/os_boot_test.py $(OS_KREL_ELF)

os-ktest-release-3: suite-sources
	$(UNLESS_PREBUILT) scripts/user_cargo.sh build --release
	$(UNLESS_PREBUILT) (cd kernel && OS_USER_PROFILE=release cargo build --release --target-dir ../target/os-krelease)
	OS_KSLICE=2/4 OS_SHARD=k OS_SMP=4 python3 scripts/os_boot_test.py $(OS_KREL_ELF)

os-ktest-release-4: suite-sources
	$(UNLESS_PREBUILT) scripts/user_cargo.sh build --release
	$(UNLESS_PREBUILT) (cd kernel && OS_USER_PROFILE=release cargo build --release --target-dir ../target/os-krelease)
	OS_KSLICE=3/4 OS_SHARD=k OS_SMP=4 python3 scripts/os_boot_test.py $(OS_KREL_ELF)

# HD4 part 3: the Kernel tests on a kernel with the release content (no boot self-tests, no scheduler or SMP tests, no `fault-*` features: the `release-suite` feature),
# at four harts, from the separately built suite. The release content itself (no deny-listed symbol) is checked by `os-release-smoke`.
OS_KRC_ELF := target/os-krc/$(KERNEL_TARGET)/release/kernel
# (in four slices, `OS_KSLICE=0/4` here, with the checks of the images, and `1/4` in `os-ktest-release-content-2`, `2/4` in `-3` and `3/4` in `-4`: two slices were 577 and 483 s on the sockets epic's gate,
# 2026-12-27, run 52116714279; TESTING.md, Budgets)
os-ktest-release-content: suite-sources
	scripts/user_cargo.sh build --release
	python3 scripts/check_pie.py --self-test
	python3 scripts/check_pie.py $(USER_DIR)/release
	# DL1: the dynamic programs are all there, as the loader's tests need them
	python3 scripts/check_pie.py $(USER_DIR)/release --fixtures
	# AB7: no program makes a system call of its own (only the test programs `crash` and `suite` plant them)
	python3 scripts/check_ecall.py --self-test
	python3 scripts/check_ecall.py $(USER_DIR)/release
	cd kernel && OS_USER_PROFILE=release cargo build --release --no-default-features --features release-suite,test-knobs --target-dir ../target/os-krc
	OS_RELEASE_SUITE=1 OS_KSLICE=0/4 OS_SHARD=k OS_SMP=4 python3 scripts/os_boot_test.py $(OS_KRC_ELF)

os-ktest-release-content-2: suite-sources
	$(UNLESS_PREBUILT) scripts/user_cargo.sh build --release
	$(UNLESS_PREBUILT) (cd kernel && OS_USER_PROFILE=release cargo build --release --no-default-features --features release-suite,test-knobs --target-dir ../target/os-krc)
	OS_RELEASE_SUITE=1 OS_KSLICE=1/4 OS_SHARD=k OS_SMP=4 python3 scripts/os_boot_test.py $(OS_KRC_ELF)
os-ktest-release-content-3: suite-sources
	$(UNLESS_PREBUILT) scripts/user_cargo.sh build --release
	$(UNLESS_PREBUILT) (cd kernel && OS_USER_PROFILE=release cargo build --release --no-default-features --features release-suite,test-knobs --target-dir ../target/os-krc)
	OS_RELEASE_SUITE=1 OS_KSLICE=2/4 OS_SHARD=k OS_SMP=4 python3 scripts/os_boot_test.py $(OS_KRC_ELF)
os-ktest-release-content-4: suite-sources
	$(UNLESS_PREBUILT) scripts/user_cargo.sh build --release
	$(UNLESS_PREBUILT) (cd kernel && OS_USER_PROFILE=release cargo build --release --no-default-features --features release-suite,test-knobs --target-dir ../target/os-krc)
	OS_RELEASE_SUITE=1 OS_KSLICE=3/4 OS_SHARD=k OS_SMP=4 python3 scripts/os_boot_test.py $(OS_KRC_ELF)

# AB8: the kernel-only suite on a build whose syscall numbers are shuffled (`ABI_SHUFFLE_SEED`, `abi::syscall::number`): code that writes a number of its own
# instead of using the table or the library fails. And the negative control: with the entry check off (`fault-skip-entry-check`) the test for a call from
# outside the library must fail. The user programs are built into the shared target directory, so the next ordinary build rebuilds them.
OS_SHUF_ELF := target/os-shuffle/$(KERNEL_TARGET)/release/kernel
OS_NOENTRY_ELF := target/os-fault-entry/$(KERNEL_TARGET)/debug/kernel
# (in four slices, `OS_KSLICE=0/4` here to `3/4` in `os-ktest-shuffle-4`: two slices took up to 584 s of the jobs' 600 on the sockets epic's gate, 2026-12-28; TESTING.md, Budgets)
os-ktest-shuffle: suite-sources
	$(UNLESS_PREBUILT) ABI_SHUFFLE_SEED=ab8-seed scripts/user_cargo.sh build --release
	$(UNLESS_PREBUILT) (cd kernel && ABI_SHUFFLE_SEED=ab8-seed OS_USER_PROFILE=release cargo build --release --target-dir ../target/os-shuffle)
	OS_KSLICE=0/4 OS_SHARD=k OS_SMP=2 python3 scripts/os_boot_test.py $(OS_SHUF_ELF)
os-ktest-shuffle-2: suite-sources
	$(UNLESS_PREBUILT) ABI_SHUFFLE_SEED=ab8-seed scripts/user_cargo.sh build --release
	$(UNLESS_PREBUILT) (cd kernel && ABI_SHUFFLE_SEED=ab8-seed OS_USER_PROFILE=release cargo build --release --target-dir ../target/os-shuffle)
	OS_KSLICE=1/4 OS_SHARD=k OS_SMP=2 python3 scripts/os_boot_test.py $(OS_SHUF_ELF)
os-ktest-shuffle-3: suite-sources
	$(UNLESS_PREBUILT) ABI_SHUFFLE_SEED=ab8-seed scripts/user_cargo.sh build --release
	$(UNLESS_PREBUILT) (cd kernel && ABI_SHUFFLE_SEED=ab8-seed OS_USER_PROFILE=release cargo build --release --target-dir ../target/os-shuffle)
	OS_KSLICE=2/4 OS_SHARD=k OS_SMP=2 python3 scripts/os_boot_test.py $(OS_SHUF_ELF)
os-ktest-shuffle-4: suite-sources
	$(UNLESS_PREBUILT) ABI_SHUFFLE_SEED=ab8-seed scripts/user_cargo.sh build --release
	$(UNLESS_PREBUILT) (cd kernel && ABI_SHUFFLE_SEED=ab8-seed OS_USER_PROFILE=release cargo build --release --target-dir ../target/os-shuffle)
	OS_KSLICE=3/4 OS_SHARD=k OS_SMP=2 python3 scripts/os_boot_test.py $(OS_SHUF_ELF)
os-ktest-entry-neg:
	scripts/user_cargo.sh build
	cd kernel && cargo build --features fault-skip-entry-check --target-dir ../target/os-fault-entry
	OS_SHARD=k OS_SMP=1 python3 scripts/os_boot_test.py --neg $(OS_NOENTRY_ELF) child_faults_are_contained

# AVR6: the negative controls of the swap waits on the boot, one boot each (the kernel-only shard at four harts, narrowed to the test): the kernel built with
# `fault-swap-flush-own-only` must fail `a_swap_read_waits_for_a_frame_a_write_frees` (an answer flushes its own area only), `fault-swap-keep-s5` must fail
# `a_swap_read_with_no_frame_and_nothing_in_flight_is_no_memory` (a read with no frame and nothing in flight keeps waiting), and `fault-starved-count-first` must
# fail `a_starved_entry_marks_before_it_counts` (the entry loads the count of writes in flight before it raises its mark). `NEG=count-first` runs one. A targeted
# boot, run by hand: in neither smoke nor soak (only the owner adds it to a tier). `init/ktests.txt` is put back after it.
os-boot-neg-avr6:
	python3 scripts/os_avr6_neg.py $(NEG)

# AVR2: the read requests' suite tests on one targeted boot each (`NEG=pos`: the ordinary kernel, they pass; `NEG=no-step` and the like: a kernel with one negative control, the guarding test fails). By hand, in no tier.
os-boot-avr2:
	python3 scripts/os_avr2_boot.py $(NEG)

# AVR3: the long-read suite test on one targeted boot (four harts, the kernel-only shard narrowed to it). By hand, in no tier.
os-boot-avr3:
	python3 scripts/os_avr3_boot.py

# AVR4 and AVR5: the suite tests named in TESTS on one targeted boot (four harts, the kernel-only shard narrowed to them). By hand, in no tier.
os-boot-avr45:
	python3 scripts/os_avr45_boot.py $(TESTS)

# SFU6 (red smoke 47539347817): the negative control of #836. A kernel whose `irq::window` reads the hart's lock record with the caller's interrupts on
# (`fault-window-irq-on`: the order before the fix, where a tick between the hart read and the record read can resume the thread on another hart) must
# stop at its first window taken by a kernel thread, on `HeldCell::with`'s assertion, not only on the rare boot where the record read is a wrong one.
# (built into the heap-refusal kernels' target directory, which the job `kernel (ktest window control)` builds next: neither feature reaches a dependency, so the
# dependencies are compiled once; it had the 4 GiB boot's directory while it was a step of that job, and built them twice after it left, TESTING.md, Budgets)
OS_WINDOW_ELF = $(HEAP_REFUSAL_ELF)
os-ktest-window-neg: os-user
	cd kernel && cargo build --features fault-window-irq-on --target-dir ../target/os-fault-alloc
	OS_SHARD=k OS_SMP=2 python3 scripts/os_boot_test.py --expect-panic "read with interrupts on" $(OS_WINDOW_ELF)

# WN4, WN2, WN3: the suite's heap-refusal tests (`port_wait_many`'s delivery; a thread's first wait; a call kept at its park; the waits) alone, on a `fault-alloc`
# kernel at two and four harts. `os-ktest-heap-refusal-neg` (a CI job of its own) holds the negative controls: WN3's (`fault-wait-on-hart-section`: a wait on the hart's section must fail), WN5's (`fault-nothing-entry-refuses`: a call that makes nothing refused at entry must fail) and WN6's (`fault-wake-waits-for-room`: a woken `channel_call` that waits for memory must fail) (the suite built for those tests; the last line of each target puts the ordinary user programs back where this `make` goes on to other targets).
HEAP_REFUSAL_ELF := target/os-fault-alloc/$(KERNEL_TARGET)/debug/kernel
HEAP_REFUSAL_TESTS := fetch_the_program_image,port_wait_takes_packets_with_the_heap_refusing,a_threads_first_wait_admits_nothing,a_kept_call_is_kept_with_the_heap_refusing,a_wait_is_never_refused_for_memory,a_call_never_waits_for_memory_after_its_reply_came,a_woken_wait_makes_no_allocation,a_hart_keeps_its_spare_while_a_thread_sleeps,calls_that_make_nothing_are_never_refused,a_stopped_thread_can_be_resumed_with_the_heap_refusing,a_binding_ends_with_a_handle_sent_by_reply_wait,a_binding_ends_with_a_handle_sent_by_channel_call,a_supervisor_loop_survives_a_refusing_heap,a_signal_is_delivered_with_the_heap_refusing,a_caught_fault_with_the_signal_thread_refused_ends_the_process,an_interrupted_call_is_restarted_with_the_heap_refusing,a_call_that_waited_for_a_page_is_refused_only_with_nothing_done,a_pager_close_needs_no_memory,a_call_that_reaps_at_its_send_takes_no_second_section,a_call_that_reaps_as_it_takes_its_reply_takes_no_second_section,a_spawn_round_makes_its_wakes_before_its_preemption_point
# (no `os-user` first: the narrowed build below builds all of user space. The ordinary programs are put back only when more targets were
# asked for in this `make`, which builds `os-user` once: alone, the next `make` that wants them builds them, the variable having changed.)
# (a hang ends by the harness's stall report well inside the CI job's limit: these few tests are never silent for long)
define HEAP_REFUSAL_USER
OS_SUITE_ONLY=$(HEAP_REFUSAL_TESTS) scripts/user_cargo.sh build
touch target/user/riscv64gc-unknown-riscv-os/debug/suite
endef
HEAP_REFUSAL_RESTORE = $(if $(filter-out os-ktest-heap-refusal os-ktest-heap-refusal-neg,$(MAKECMDGOALS)),scripts/user_cargo.sh build)
os-ktest-heap-refusal os-ktest-heap-refusal-neg: export OS_BOOT_STALL ?= 90
os-ktest-heap-refusal: suite-sources
	$(HEAP_REFUSAL_USER)
	cd kernel && cargo build --features fault-alloc --target-dir ../target/os-fault-alloc
	for n in 2 4; do OS_REQUIRE_LINE="port polls ran with the heap refusing" OS_SMP=$$n python3 scripts/os_boot_test.py --one $(HEAP_REFUSAL_ELF) $(HEAP_REFUSAL_TESTS) || exit 1; done
	$(HEAP_REFUSAL_RESTORE)

os-ktest-heap-refusal-neg: suite-sources
	$(HEAP_REFUSAL_USER)
	cd kernel && cargo build --features fault-alloc,fault-wait-on-hart-section --target-dir ../target/os-fault-alloc
	OS_SMP=2 python3 scripts/os_boot_test.py --one-fails $(HEAP_REFUSAL_ELF) a_wait_is_never_refused_for_memory
	cd kernel && cargo build --features fault-alloc,fault-wake-waits-for-room --target-dir ../target/os-fault-alloc
	OS_SMP=2 python3 scripts/os_boot_test.py --one-fails $(HEAP_REFUSAL_ELF) a_call_never_waits_for_memory_after_its_reply_came
	cd kernel && cargo build --features fault-alloc,fault-nothing-entry-refuses --target-dir ../target/os-fault-alloc
	OS_SMP=2 python3 scripts/os_boot_test.py --one-fails $(HEAP_REFUSAL_ELF) calls_that_make_nothing_are_never_refused
	$(HEAP_REFUSAL_RESTORE)

# The window control's kernel stops long before the suite runs, so when it is the only goal (CI's job, which goes on to
# `os-ktest-heap-refusal`) it is built with that target's narrowed suite, and user space is compiled once for the two.
ifeq ($(MAKECMDGOALS),os-ktest-window-neg)
os-ktest-window-neg: export OS_SUITE_ONLY := $(HEAP_REFUSAL_TESTS)
endif

# The negative control of `the_frame_ledger_is_exact_while_the_boot_loader_builds_a_program` (ODL1's red smoke): a kernel whose boot loader builds with
# interrupts on while that test audits must fail it. At one hart: at more, an idle hart's own audit panics first, inside `run_all`, which reports its tests only at its end. A targeted boot, run by hand: in neither smoke nor soak (only the owner adds it to a tier).
OS_LOADER_IRQ_ELF := target/os-fault-loader/$(KERNEL_TARGET)/debug/kernel
os-ktest-loader-neg: os-user
	cd kernel && cargo build --features fault-loader-irq-on --target-dir ../target/os-fault-loader
	OS_SHARD=k OS_SMP=1 python3 scripts/os_boot_test.py --neg $(OS_LOADER_IRQ_ELF) the_frame_ledger_is_exact_while_the_boot_loader_builds_a_program

# FA13 (D20): the out-of-memory test of `netd` with a heap that refuses every allocation (`fault-alloc-refuse-every`) passes; the same test against a
# `netd` whose reservations abort on a refusal must report FAIL. Two boots of the one test. A soak target (owner, 2026-12-29, OD472).
# The last line puts the ordinary user programs back: a soak job runs several targets in one `make`, which builds `os-user` once.
.PHONY: os-netd-oom-neg
os-netd-oom-neg: os-user
	scripts/netd_oom_boot.sh fault-alloc-refuse-every
	scripts/netd_oom_boot.sh fault-alloc-refuse-every,fault-netd-abort-on-refusal --must-fail
	scripts/user_cargo.sh build

# The exhaustion boot (T255, OD216): a machine of 128 MiB at two harts, the kernel's own tests and then the one suite test that fills the machine's
# commit (`user_memory_is_refused_before_the_kernel_runs_dry`, shard `x`). A targeted boot, run by hand: it is in neither smoke nor soak (only
# the owner adds it to a tier). `os-ktest-exhaust-neg` is its negative control: a kernel whose heap takes headroom and runs without a charge
# (`fault-heap-uncharged`) must fail it.
OS_UNCHARGED_ELF := target/os-fault-uncharged/$(KERNEL_TARGET)/debug/kernel
os-ktest-exhaust: kernel-main
	OS_SHARD=x OS_SMP=2 python3 scripts/os_boot_test.py $(OS_ELF)
os-ktest-exhaust-neg: os-user
	cd kernel && cargo build --features fault-heap-uncharged --target-dir ../target/os-fault-uncharged
	OS_SHARD=x OS_SMP=2 python3 scripts/os_boot_test.py --neg $(OS_UNCHARGED_ELF) user_memory_is_refused_before_the_kernel_runs_dry

# The end-of-range counter boot (T261 A5, CNT1, OD158 (2)): two harts with every counter started near the end of its range (thread ids 6143
# from 2^62 - 1 (OD289), koids 16 Ki from it, object and handle generations 16 from their last, FP and vector tokens one from it: the first state of each kind takes the last, a VMO family's slot
# generation and the family tags' near theirs), shard `e`: the kernel's own tests but the scheduler and SMP ones, the suite's
# `counters_refuse_at_their_end` (FP and vector state past the token end, VMOs across the generation ends, user threads to their refusal,
# objects to the koid's end), the kernel's leak checks and `counters_stop_at_the_end`. A soak target: the owner runs it.
os-ktest-counters-end: kernel-main
	OS_BOOT_ARGS="ff=tid:0x3fffffffffffe800,koid:0xffffffffffffbfff,objgen:0xffffffffffffffef,handlegen:0xffffffffef,fptoken:0xfffffffffffffffe,vmogen:0xf0,vmotag:4090" OS_SHARD=e OS_SMP=2 python3 scripts/os_boot_test.py $(OS_ELF)

# `make os-repeat TARGET=<target> N=<n>`: run a target N times with SOAK_JOBS=1 and print `pass/N` (KT2, OD140); the serial log of
# every failing run is saved under target/repeat/. Over a soak target this is a soak run, which only the owner starts (OD142).
N ?= 20
# The fail-demo kernel run as if it should pass (the kernel-only boot at one hart): a target that always fails, for the check of the repeat
# tooling (`make os-repeat TARGET=os-boot-test-fail-run N=3` reports 0/3 with three logs).
os-boot-test-fail-run: suite-sources kernel
	OS_SHARD=k OS_SMP=1 python3 scripts/os_boot_test.py $(OS_FAIL_ELF)

os-repeat: suite-sources
	python3 scripts/os_repeat.py $(TARGET) $(N)

# One targeted boot for a kernel change: format, the pure kernel crates' host tests, the kernel-only boot at four harts. A local
# experiment (watching an acceptance check fail, then pass), not a routine before a commit or a push (TESTING.md).
kquick: suite-sources fmt-check kernel-main
	cargo test -p kcore -p ksys -p kfuzz-gen -p klock
	OS_SHARD=k OS_SMP=4 python3 scripts/os_boot_test.py $(OS_ELF)

os-boot-test: suite-sources kernel
	python3 scripts/os_boot_test.py $(OS_ELF) $(OS_FAIL_ELF) $(OS_RR_ELF)

# The same, split so CI can run the parts as separate jobs (a slow or flaky one does not hide the
# others): the normal and fail-demo kernels, and the round-robin kernel.
os-boot-test-main: suite-sources kernel
	python3 scripts/os_boot_test.py $(OS_ELF) $(OS_FAIL_ELF)

# Only the fail-demo kernel: the check that the harness still sees a failure (CI runs it when the harness changed; the
# normal kernel was just booted by the smoke run).
# (the deliberate failure is a kernel test that runs in every shard, so the fast kernel-only boot (`k`, `kfast`: the `slow` tests of
# `init/ktests.txt` are skipped) is enough to prove the harness sees it; shard b ran the swap tests, which take minutes in this
# unoptimised kernel and went silent for longer than the stall limit)
# (it builds the fail-demo kernel alone, not the other kernels of `kernel`: with them its job ran past its 10 minutes on the obj0-lifecycle
# epic's gate, TESTING.md, Budgets)
# (three slices since 2026-12-29, three CI jobs: TESTING.md, Budgets; the deliberate failure is in every boot, so each slice must detect it)
os-boot-test-fail-demo: suite-sources kernel-fail
	OS_KSLICE=0/3 OS_SHARD=k OS_KFAST=1 OS_SMP=1 python3 scripts/os_boot_test.py --fail-demo $(OS_FAIL_ELF)
os-boot-test-fail-demo-2: suite-sources kernel-fail
	OS_KSLICE=1/3 OS_SHARD=k OS_KFAST=1 OS_SMP=1 python3 scripts/os_boot_test.py --fail-demo $(OS_FAIL_ELF)
os-boot-test-fail-demo-3: suite-sources kernel-fail
	OS_KSLICE=2/3 OS_SHARD=k OS_KFAST=1 OS_SMP=1 python3 scripts/os_boot_test.py --fail-demo $(OS_FAIL_ELF)

os-boot-test-rr: suite-sources kernel
	python3 scripts/os_boot_test.py --rr $(OS_RR_ELF)

# The same boot test on QEMU's AIA interrupt controller (APLIC + IMSIC) instead of the
# PLIC (OD35). Needs QEMU with `-machine virt,aia=...` (7.2 or later).
# The same suite on an optimised build with debug assertions and overflow checks off, which is
# what a real release would be: optimisation and assertions can each hide or expose bugs.
OS_REL_ELF := target/os-release/$(KERNEL_TARGET)/release/kernel
os-boot-test-release: suite-sources
	scripts/user_cargo.sh build --release
	cd kernel && OS_USER_PROFILE=release CARGO_PROFILE_RELEASE_LTO=fat cargo build --release --target-dir ../target/os-release
	python3 scripts/os_boot_test.py $(OS_REL_ELF)
	OS_SMP=4 python3 scripts/os_boot_test.py $(OS_REL_ELF)

# The same suite with several harts (S5): the secondary harts must come online, take timer and
# inter-hart interrupts, and leave every other test as it was.
os-boot-test-smp: suite-sources kernel os-interactive
	OS_SMP=2 python3 scripts/os_boot_test.py $(OS_ELF)
	OS_SMP=4 python3 scripts/os_boot_test.py $(OS_ELF) $(OS_FAIL_ELF) $(OS_RR_ELF)

# The SMP negative controls (each disables one safety mechanism and the guarding test must fail) and the
# serial sessions at four harts. A separate target so CI can run it as its own job: the whole SMP part took
# about 28 minutes, too close to the job's timeout.
# The scheduler's negative controls (L11d, SCHED-SMP-SPEC task 11): each kernel breaks one mechanism and the guarding test must fail (or the
# kernel must stop). Kernel-only boots (shard k): no network. Part of the soak tier (OD142): the owner starts it.
os-boot-test-sched-neg: suite-sources kernel
	cd kernel && cargo build --features fault-skip-poke --target-dir ../target/os-fault-poke
	OS_SHARD=k OS_SMP=4 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --expect-panic "starved thread" $(OS_NOPOKE_ELF)
	cd kernel && cargo build --features fault-skip-pull --target-dir ../target/os-fault-pull
	OS_SHARD=k OS_SMP=4 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --expect-panic "starved thread" $(OS_NOPULL_ELF)
	cd kernel && cargo build --features fault-early-reap --target-dir ../target/os-fault-earlyreap
	# (T164: the control frees only the stack, as a premature free would; its poison, overwritten by the frames the thread pushes on its
	# way out, stops the kernel at the next hand-out of the slot)
	OS_SHARD=k OS_SMP=4 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --expect-panic "written after it was freed" $(OS_EARLYREAP_ELF)
	# T284: a host pause is told from a kernel delay. The planted delay (every real-time wake 5 ms late, the interrupts on time) fails the
	# latency test with and without the host-stall injector; the normal kernel passes the kernel-only boot with the emulator stopped for
	# 20 ms about every 200 ms (the windows a pause covers are taken again, and the guest's own self-test shows the stalls land)
	cd kernel && cargo build --features fault-rt-wake-late --target-dir ../target/os-fault-rtlate
	OS_NEG_DETAIL="with three hogs running (bound: 4 ms" OS_SHARD=k OS_SMP=4 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --neg $(OS_RTLATE_ELF) realtime_thread_stays_responsive_under_load
	OS_NEG_DETAIL="with three hogs running (bound: 4 ms" OS_HOST_STALL=20:200 OS_SHARD=k OS_SMP=4 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --neg $(OS_RTLATE_ELF) realtime_thread_stays_responsive_under_load
	# and the planted delay with interrupts off (5 ms on the probe's own hart): one hart late is not a pause, so it too fails on the bound
	cd kernel && cargo build --features fault-rt-wake-late-irqoff --target-dir ../target/os-fault-rtlate-irqoff
	OS_NEG_DETAIL="with three hogs running (bound: 4 ms" OS_HOST_STALL=20:200 OS_SHARD=k OS_SMP=4 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --neg $(OS_RTLATE_IRQOFF_ELF) realtime_thread_stays_responsive_under_load
	OS_HOST_STALL=20:200 OS_SHARD=k OS_SMP=4 python3 scripts/os_boot_test.py $(OS_ELF)

os-boot-test-smp-neg: suite-sources kernel os-interactive
	cd kernel && cargo build --features fault-skip-shootdown --target-dir ../target/os-fault-shootdown
	cd kernel && cargo build --features fault-skip-kernel-satp --target-dir ../target/os-fault-satp
	cd kernel && cargo build --features fault-skip-cow-protect --target-dir ../target/os-fault-cowprot
	cd kernel && cargo build --features fault-decommit-no-shootdown --target-dir ../target/os-fault-decommit
	cd kernel && cargo build --features fault-protect-no-shootdown --target-dir ../target/os-fault-protshoot
	OS_SMP=4 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --neg $(OS_NOSHOOT_ELF) unmap_while_siblings_touch
	OS_SMP=4 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --neg $(OS_NOSATP_ELF) teardown_with_threads_on_other_harts
	# (the guarded test of a control that is a Kernel test of the suite (`init/ktests.txt`) runs in the kernel-only shard: the full suite has grown
	# until its guarded test comes later than the 240 s a boot may take on a hosted runner, and the control then never reached it, soak 2026-11-30)
	OS_SHARD=k OS_SMP=4 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --neg $(OS_NOCOWPROT_ELF) copy_on_write_children_from_user_mode
	OS_SMP=4 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --neg $(OS_NODECOMMIT_ELF) decommit_while_siblings_touch
	OS_SMP=4 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --neg $(OS_NOPROTSHOOT_ELF) protect_while_siblings_write
	# T335 F (check 6): `process_map` that takes every space again: the order checker stops the debug kernel at the third `AS` lock, the kernel-only boot with processes
	cd kernel && cargo build --features fault-as-take-all --target-dir ../target/os-fault-astakeall
	OS_SHARD=k OS_SMP=4 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --expect-panic "lock order violation: taking As" $(OS_ASTAKEALL_ELF)
	# T303 (OD210, TLB2): a trim of kernel-stack slots that frees the frames with no shootdown; the boot self-test that reads a trimmed stack page
	# from a sibling hart must fail (a kernel-only boot: the self-tests run before init)
	cd kernel && cargo build --features fault-kstack-trim-no-shootdown --target-dir ../target/os-fault-ktrim
	OS_SHARD=k OS_SMP=4 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --neg $(OS_NOKTRIM_ELF) a_trimmed_kernel_stack_is_gone_from_every_hart
	cd kernel && cargo build --features fault-skip-kill-ipi --target-dir ../target/os-fault-killipi
	OS_SMP=4 python3 scripts/os_boot_test.py --neg $(OS_NOKILL_ELF) user_threads_run_in_parallel,kill_a_spinner_on_another_hart
	cd kernel && cargo build --features fault-skip-fp-save --target-dir ../target/os-fault-fpsave
	OS_SMP=2 python3 scripts/os_boot_test.py --neg $(OS_NOFPSAVE_ELF) user_threads_run_in_parallel,fp_state_is_private_to_each_thread_and_process
	# ORG5: `leave` without its census path: the ends of the noise's processes are not entries of `thread_end`, which fall below one per ended process
	cd kernel && cargo build --features fault-census-no-thread-end --target-dir ../target/os-fault-thread-end
	OS_SHARD=k OS_SMP=2 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --neg $(OS_NOTHREADEND_ELF) incidental_work_has_its_own_paths
	# OMM4: a call refused for room does not help the drain: the create right after the close of a 32 MiB VMO at the job's quota answers QUOTA
	cd kernel && cargo build --features fault-omm4-no-help --target-dir ../target/os-fault-omm4-no-help
	OS_SHARD=k OS_SMP=2 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --neg $(OS_OMM4NOHELP_ELF) refused_commit_helps_the_drain
	# (and the SNAPSHOT clone right after the same close answers QUOTA: the help of `room_refusal_helps`'s calls, red gate 48930398038)
	OS_SHARD=k OS_SMP=2 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --neg $(OS_OMM4NOHELP_ELF) refused_clone_helps_the_drain
	# OMM4 (LA5 O2): a switch point inside a reclaim drop's stretch with interrupts off: the debug kernel panics in the reclaim suite
	cd kernel && cargo build --features fault-omm4-point-in-drop --target-dir ../target/os-fault-omm4-point-in-drop
	OS_SHARD=k OS_SMP=2 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --expect-panic "a switch point inside a reclaim drop's stretch" $(OS_OMM4POINT_ELF)
	# OLF1: a thread's start written into its record after the thread is runnable: the kernel stops in the first run of a thread of `a_thread_runs_only_after_its_record_is_complete`
	cd kernel && cargo build --features fault-start-after-wake --target-dir ../target/os-fault-start-after-wake
	OS_SHARD=k OS_SMP=4 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --expect-panic "a thread start in the record" $(OS_LATESTART_ELF)
	# OLF1: a backstop that refuses without taking the other harts' stock back: the process and thread backstops are not exact
	cd kernel && cargo build --features fault-backstop-no-drain --target-dir ../target/os-fault-backstop-no-drain
	OS_SHARD=k OS_SMP=4 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --neg $(OS_NODRAIN_ELF) the_process_backstop_is_exact_with_stock_on_other_harts
	# ODV1: the device unit run at the tail of a call again (`cow_sync`): the takes of `AIA` and `IOMMU` rise on `channel_write`, `channel_read` and `vmo_read` beside the churn of domains and vectors
	cd kernel && cargo build --features fault-deferred-on-tail --target-dir ../target/os-fault-deferred
	OS_SHARD=k OS_SMP=2 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --neg $(OS_NODEFERRED_ELF) device_teardown_is_off_other_calls
	# ODV2: the route table's lock around the classification of every message again (`act`): `AIA` rises on `device_interrupt`
	cd kernel && cargo build --features fault-aia-read-locked --target-dir ../target/os-fault-aia-read-locked
	OS_SHARD=k OS_SMP=2 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --neg $(OS_AIAREADLOCKED_ELF) interrupt_path_takes_no_global_lock
	# ODV1: no starvation lift of the device worker: with a CPU-bound thread on every hart, TERMINATED of a domain with vectors never rises
	cd kernel && cargo build --features fault-deferred-no-boost --target-dir ../target/os-fault-no-boost
	OS_SHARD=k OS_SMP=2 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --neg $(OS_NOBOOST_ELF) device_worker_is_not_starved
	# ODV1 follow-up: the timer is not armed for the starvation bound: a hart running a thread nothing preempts takes no tick, and the worker waits for the hogs to end
	cd kernel && cargo build --features fault-deferred-no-tick-arm --target-dir ../target/os-fault-no-tick-arm
	OS_SHARD=k OS_SMP=2 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --neg $(OS_NOTICKARM_ELF) device_worker_is_not_starved
	# ORG3: the collector's starvation bound (KERNEL-V1-SPEC 4.6 item 4): no lift, and the timer not armed for it: with a CPU-bound thread on every hart no pass ends and no pressure object shows its level
	cd kernel && cargo build --features fault-collector-no-boost --target-dir ../target/os-fault-coll-no-boost
	OS_SHARD=k OS_SMP=2 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --neg $(OS_NOCOLLBOOST_ELF) collector_is_not_starved
	cd kernel && cargo build --features fault-collector-no-tick-arm --target-dir ../target/os-fault-coll-no-tick-arm
	OS_SHARD=k OS_SMP=2 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --neg $(OS_NOCOLLTICKARM_ELF) collector_is_not_starved
	cd kernel && cargo build --features fault-skip-cbze --target-dir ../target/os-fault-cbze
	OS_SMP=1 python3 scripts/os_boot_test.py --neg $(OS_NOCBZE_ELF) vector_state_is_private_to_each_thread_and_process
	cd kernel && cargo build --features fault-skip-forced-touch --target-dir ../target/os-fault-forced
	OS_SMP=2 python3 scripts/os_boot_test.py --neg $(OS_NOFORCED_ELF) replacing_a_handle_ends_a_siblings_wait
	OS_SMP=4 python3 scripts/s4a_serial_test.py $(OS_REPL_ELF)
	OS_SMP=4 python3 scripts/s4e_shell_test.py $(OS_INTERACTIVE_ELF)

# The same suite with no disk attached (neither PCI disk): the device manager must find no block device on either bus and start nothing.
os-boot-test-nodisk: suite-sources kernel
	OS_DISK=0 python3 scripts/os_boot_test.py $(OS_ELF)

# The AIA is the default machine (OD75): this adds two harts and the negative control for the acknowledgement.
# The plain board has only a PLIC, which the kernel no longer drives: no interrupt controller, drivers poll.
# A kernel thread overflows its stack on purpose: the guard page and the emergency stack must produce a
# `##PANIC kernel stack overflow` report (slice T).
os-boot-test-overflow: kernel-main
	cd kernel && cargo build --features stack-overflow-demo --target-dir ../target/os-overflow
	python3 scripts/os_boot_test.py --expect-panic "kernel stack overflow" $(OS_OVERFLOW_ELF)
	# (and a fatal trap, an illegal instruction in kernel mode: its report goes through the panic writer, or it would print nothing, T150)
	cd kernel && cargo build --features fatal-trap-demo --target-dir ../target/os-fatal
	python3 scripts/os_boot_test.py --expect-panic "unexpected trap" $(OS_FATAL_ELF)

# Benchmarks (slice B, SCHED-SMP-SPEC 6.1; soak tier): the suite's `##BENCH` lines at full length at one and four
# harts, compared with the checked-in baseline (a 3x slowdown fails). The numbers are QEMU debug-build costs on whatever
# machine runs them: look at the printed ratios, and update `bench/baseline.tsv` on purpose (and the table in
# TESTING.md) when a change is meant to move them.
# (3x on the machine that made the baseline; CI runners are several times slower, so soak.yml sets BENCH_RATIO=30: the futex pair numbers swing by 30 times between runs with where the pair is placed, T231, T232)
BENCH_RATIO ?= 3
os-bench: suite-sources kernel-main
	python3 scripts/bench_compare.py --provenance > target/bench.tsv
	OS_BENCH=target/bench.tsv OS_BENCH_FULL=1 OS_SMP=1 python3 scripts/os_boot_test.py $(OS_ELF)
	OS_BENCH=target/bench.tsv OS_BENCH_FULL=1 OS_SMP=4 python3 scripts/os_boot_test.py $(OS_ELF)
	python3 scripts/bench_compare.py target/bench.tsv bench/baseline.tsv --max-ratio $(BENCH_RATIO) --scaling-floor bench/scaling.tsv

# KT5: the guest's retired-instruction counts of the main syscall paths (`##BENCH count_<name> <n> instr` lines of the suite's
# `instruction_counts_report`), booted at one hart under `-icount shift=0`, where they are deterministic. bench/counts.tsv holds the recorded
# values; a rise of more than 25 % fails (slack for runners and for unrelated changes that move the counts, T223), a fall of more than 5 % is printed (record it: `make os-count-record`).
# No disks (OS_DISK=0): under `sleep=off` guest time does not bound the host's disk I/O, so the block tests cannot be judged there (the
# harness refuses the combination); the disk path through the IOMMU is the other Kernel boots' (os-ktest-small, os-ktest-4).
# Two slices of the one boot, `os-count` and `os-count-2`, two CI jobs since 2026-12-28 (TESTING.md, Budgets). `instruction_counts_report` is in slice 1 of 2 (its name's hash),
# so `os-count` compares; were it renamed into the other slice, `os-count` would fail on every baseline row that "did not run", not pass.
os-count: suite-sources kernel-main
	python3 scripts/bench_compare.py --provenance > target/count.tsv
	OS_KSLICE=1/2 OS_SHARD=k OS_KFAST=1 OS_SMP=1 OS_DISK=0 OS_ICOUNT="shift=0,sleep=off" OS_BENCH=target/count.tsv OS_BENCH_FULL=1 python3 scripts/os_boot_test.py $(OS_ELF)
	python3 scripts/bench_compare.py target/count.tsv bench/counts.tsv --prefix count_ --max-ratio 1.25
os-count-2: suite-sources kernel-main
	python3 scripts/bench_compare.py --provenance > target/count.tsv
	OS_KSLICE=0/2 OS_SHARD=k OS_KFAST=1 OS_SMP=1 OS_DISK=0 OS_ICOUNT="shift=0,sleep=off" OS_BENCH=target/count.tsv OS_BENCH_FULL=1 python3 scripts/os_boot_test.py $(OS_ELF)

# The negative control of the counts row `futex_sleepers_elsewhere` (not part of CI: a local check of the row's measurement, which `os-count-2` runs): a kernel
# whose futex sleeper walks every sleeper of every bucket when it leaves must fail `cost_does_not_grow_with_the_number_of_objects` on that row.
OS_FUTEXWALK_ELF := target/os-fault-futexwalk/$(KERNEL_TARGET)/debug/kernel
os-count-neg: os-user
	cd kernel && cargo build --features fault-futex-leave-walks-all --target-dir ../target/os-fault-futexwalk
	OS_NEG_DETAIL="futex_sleepers_elsewhere/per_own_sleeper" OS_SHARD=k OS_KFAST=1 OS_SMP=1 OS_DISK=0 OS_ICOUNT="shift=0,sleep=off" python3 scripts/os_boot_test.py --neg $(OS_FUTEXWALK_ELF) cost_does_not_grow_with_the_number_of_objects

os-count-record: suite-sources kernel-main
	python3 scripts/bench_compare.py --provenance > target/count.tsv
	OS_KSLICE=1/2 OS_SHARD=k OS_KFAST=1 OS_SMP=1 OS_DISK=0 OS_ICOUNT="shift=0,sleep=off" OS_BENCH=target/count.tsv OS_BENCH_FULL=1 python3 scripts/os_boot_test.py $(OS_ELF)
	# (the `#@` lines name the machine and the QEMU the counts were measured on, T195: bench_compare says when a run's differ)
	awk -F'\t' '/^#@ / || $$2 ~ /^count_/' target/count.tsv > bench/counts.tsv

# S9 Q30 (soak tier): the bulk TCP tests (fetch, httpd, echo) with the guest's network behind the lossy relay
# (scripts/net_lossy_relay.py: loss 2%, duplication 1%, reordering 5%, delay 5 ms on TCP frames) for each seed, at two and four
# harts. LOSSY_SEEDS is a list ("1 2 3 ... 20" for the full run). The capture is checked as ever.
LOSSY_SEEDS ?= 1 2 3
os-boot-test-lossy: suite-sources kernel-main
	python3 scripts/net_lossy_relay.py --selftest
	for smp in 2 4; do for seed in $(LOSSY_SEEDS); do \
	  echo "lossy relay: seed $$seed at -smp $$smp"; \
	  OS_SMP=$$smp OS_NET_LOSSY=$$seed python3 scripts/os_boot_test.py $(OS_ELF) || exit 1; \
	done; done

# The latency trace (slice B task 2; soak tier): a kernel built with `latency-trace` runs the suite at four harts and
# prints the longest interrupts-off span (with its site) and the calls with the most time; the test
# `the_latency_trace_can_see_a_long_section` proves the instrumentation sees a 5 ms section within 20%.
OS_LATENCY_ELF := target/os-latency/$(KERNEL_TARGET)/debug/kernel
# (also the benchmarks of SCHED-SMP-SPEC 6.1 that need the trace: `irq_off_max` and the `rt_latency` probe, as `##BENCH`
# lines at one and four harts, and the suite's `pair_scaling`, compared with `bench/latency.tsv`; the numbers are the machine's, so the
# threshold is generous like `os-bench`'s)
os-latency: suite-sources kernel-main
	cd kernel && cargo build --features latency-trace --target-dir ../target/os-latency
	python3 scripts/bench_compare.py --provenance > target/latency.tsv
	OS_BENCH=target/latency.tsv OS_BENCH_FULL=1 OS_SHOW=latency: OS_SMP=4 python3 scripts/os_boot_test.py $(OS_LATENCY_ELF)
	python3 scripts/bench_compare.py target/latency.tsv bench/latency.tsv --max-ratio $(BENCH_RATIO) --scaling-floor bench/scaling-latency.tsv

os-boot-test-aia: suite-sources kernel
	OS_SMP=2 python3 scripts/os_boot_test.py $(OS_ELF)
	cd kernel && cargo build --features fault-aia-no-unmask --target-dir ../target/os-fault-unmask
	python3 scripts/os_boot_test.py --neg $(OS_NOUNMASK_ELF) interrupt_object_fires_and_masks
	cd kernel && cargo build --features fault-aia-no-repend --target-dir ../target/os-fault-repend
	python3 scripts/os_boot_test.py --neg $(OS_NOREPEND_ELF) interrupt_object_fires_and_masks
	# (IOMMU4, IO12: an interrupt identity freed at the move instead of after its hart retired it)
	cd kernel && cargo build --features fault-msiid-free-at-move --target-dir ../target/os-fault-msiid
	OS_SHARD=k OS_SMP=4 python3 scripts/os_boot_test.py --neg $(OS_NOMSIRETIRE_ELF) interrupt_moves_do_not_lose_or_leak
	# (IOMMU9: the same two controls for an MSI-X vector, D5 through the MRIF)
	cd kernel && cargo build --features fault-vector-no-unmask --target-dir ../target/os-fault-vunmask
	OS_SHARD=k python3 scripts/os_boot_test.py --neg $(OS_VNOUNMASK_ELF) pci_virtio_blk_interrupts_through_msix
	cd kernel && cargo build --features fault-vector-no-repend --target-dir ../target/os-fault-vrepend
	OS_SHARD=k python3 scripts/os_boot_test.py --neg $(OS_VNOREPEND_ELF) pci_virtio_blk_interrupts_through_msix

# The interactive system (S4): the kernel built with the `interactive` feature, and the scripted
# serial check of it.
OS_INTERACTIVE_ELF := target/os-interactive/$(KERNEL_TARGET)/debug/kernel
OS_REPL_ELF := target/os-repl/$(KERNEL_TARGET)/debug/kernel

os-interactive: os-shell-image os-repl-image

# The two images apart: the shell test (`kernel (shell test)` and its parts in CI) boots only the first and does not build the second.
os-shell-image: os-user
	cd kernel && cargo build --features interactive --target-dir ../target/os-interactive

os-repl-image: os-user
	cd kernel && cargo build --features repl --target-dir ../target/os-repl

# Boot the OS to its shell in this terminal (type `basic`; Ctrl-A then X leaves QEMU).
os-run: os-interactive
	python3 scripts/host_cores.py --exec qemu-system-riscv64 -machine virt,aia=aplic-imsic,iommu-sys=on -cpu rva23s64 -bios default -m 256M -nographic -serial mon:stdio -monitor none -kernel $(OS_INTERACTIVE_ELF)

# The system as it is meant to be used (T48): optimised kernel and programs, no boot self-tests, no
# test banners. `make os-release-run` boots it in this terminal; `os-release-smoke` boots it
# headlessly to the shell and a BASIC session so it cannot rot.
OS_RELEASE_ELF := target/os-release-run/$(KERNEL_TARGET)/release/kernel

os-release:
	scripts/user_cargo.sh build --release
	cd kernel && OS_USER_PROFILE=release CARGO_PROFILE_RELEASE_LTO=fat cargo build --release --no-default-features --features release --target-dir ../target/os-release-run

os-release-run: os-release
	python3 scripts/host_cores.py --exec qemu-system-riscv64 -machine virt,aia=aplic-imsic,iommu-sys=on -cpu rva23s64 -bios default -m 256M -nographic -serial mon:stdio -monitor none -kernel $(OS_RELEASE_ELF)

os-release-smoke: os-release
	python3 scripts/release_symbols.py --self-test
	python3 scripts/release_symbols.py $(OS_RELEASE_ELF)
	python3 scripts/release_smoke_test.py $(OS_RELEASE_ELF)
	@if S4_TIMEOUT=15 python3 scripts/release_smoke_test.py $(OS_RELEASE_ELF) --break-expectation >/dev/null 2>&1; then echo "the release smoke test passed a broken expectation"; exit 1; fi

# The serial session scripts the epic gate runs (ci.yml, `kernel (shell test, part 3)`), each with its control; `os-serial-test` is all of them.
os-session-scripts: os-repl-image
	python3 scripts/uv5_sessions_test.py $(OS_REPL_ELF)
	@if S4_TIMEOUT=15 python3 scripts/uv5_sessions_test.py $(OS_REPL_ELF) --break-expectation >/dev/null 2>&1; then echo "the sessions test passed a broken expectation"; exit 1; fi

os-serial-test: suite-sources os-interactive
	python3 scripts/s4a_serial_test.py $(OS_REPL_ELF)
	python3 scripts/s4d_console_test.py $(OS_REPL_ELF)
	python3 scripts/s4e_shell_test.py $(OS_INTERACTIVE_ELF)
	python3 scripts/uv5_sessions_test.py $(OS_REPL_ELF)
	$(MAKE) os-auth-test
	python3 scripts/uv7_detach_test.py $(OS_REPL_ELF)
	python3 scripts/sgn6_pidd_restart_test.py $(OS_REPL_ELF)
	@# the harness must be able to fail: a wrong expectation has to be reported
	@if S4_TIMEOUT=15 python3 scripts/s4a_serial_test.py $(OS_REPL_ELF) --break-expectation >/dev/null 2>&1; then echo "the serial test passed a broken expectation"; exit 1; fi
	@if S4_TIMEOUT=15 python3 scripts/s4d_console_test.py $(OS_REPL_ELF) --break-expectation >/dev/null 2>&1; then echo "the console test passed a broken expectation"; exit 1; fi
	@if S4_TIMEOUT=15 python3 scripts/uv5_sessions_test.py $(OS_REPL_ELF) --break-expectation >/dev/null 2>&1; then echo "the sessions test passed a broken expectation"; exit 1; fi
	@if python3 scripts/uv7_detach_test.py $(OS_REPL_ELF) --break-expectation >/dev/null 2>&1; then echo "the detach test passed a broken expectation"; exit 1; fi
	@if S4_TIMEOUT=15 python3 scripts/sgn6_pidd_restart_test.py $(OS_REPL_ELF) --break-expectation >/dev/null 2>&1; then echo "the pidd restart test passed a broken expectation"; exit 1; fi
	@if S4_TIMEOUT=15 python3 scripts/s4e_shell_test.py $(OS_INTERACTIVE_ELF) --break-expectation >/dev/null 2>&1; then echo "the shell test passed a broken expectation"; exit 1; fi

# PL4c: the image loaded at other physical addresses boots the kernel-only shard: 6 MiB above the default (the same gigabyte, a different
# 2 MiB page) and at 3 GiB + 2 MiB on a 2 GiB machine (another gigabyte, so the early table's identity slot is not the default one). The
# link address does not change; the early boot code works out the difference. The harness reads each ELF's load address itself and refuses
# a build that did not take the address it was asked for.
os-boot-test-loadaddr: suite-sources os-user
	cd kernel && KERNEL_LMA=0x80600000 cargo build --target-dir ../target/os-loadaddr
	OS_LOAD=0x80600000 OS_SHARD=k OS_SMP=4 python3 scripts/os_boot_test.py target/os-loadaddr/riscv64gc-unknown-none-elf/debug/kernel
	cd kernel && KERNEL_LMA=0xc0200000 cargo build --target-dir ../target/os-loadaddr2
	OS_LOAD=0xc0200000 OS_RAM=2G OS_SHARD=k OS_SMP=4 python3 scripts/os_boot_test.py target/os-loadaddr2/riscv64gc-unknown-none-elf/debug/kernel

# PL5b: all output through the firmware's debug console (SBI DBCN) instead of the UART the tree names: the fallback path for a machine
# whose tree names no 16550, exercised here on one that has it.
os-boot-test-sbi-console: suite-sources kernel
	OS_BOOT_ARGS=console=sbi OS_SHARD=k OS_SMP=4 python3 scripts/os_boot_test.py $(OS_ELF)

# HD1: the entropy pool differs at every boot; a tree without a seed boots unseeded and passes (needs dtc).
os-boot-test-entropy: kernel
	python3 scripts/entropy_boot_test.py $(OS_ELF)

# The reference CPU of the OS track (OD47).
# PL1 (OD47, OD127): a CPU without the profile must end the boot in `##PANIC missing extension` (QEMU's plain rv64 has no V, Zicond or Svade).
os-boot-test-cpu-neg: kernel
	OS_CPU=rv64 OS_BOOT_TIMEOUT=60 python3 scripts/os_boot_test.py --expect-panic "missing extension" $(OS_ELF)

# IOMMU5 (IOMMU-SPEC 2.5): the machine without its platform IOMMU (no `iommu-sys=on`) must end in `##PANIC ... no IOMMU`.
os-boot-test-iommu-neg: kernel-main
	OS_MACHINE=virt,aia=aplic-imsic OS_PCI_TEST=0 OS_BOOT_TIMEOUT=60 python3 scripts/os_boot_test.py --expect-panic "no IOMMU" $(OS_ELF)

# IOMMU5 negative control (TESTING.md rule 9): a kernel that writes `ddtp` Bare (no translation, no isolation) must fail
# `iommu_is_on_and_denies_by_default`. Kernel-only boot.
OS_IOMMUBARE_ELF := target/os-fault-iommubare/$(KERNEL_TARGET)/debug/kernel
os-boot-test-iommu-bare: kernel-main
	cd kernel && cargo build --features fault-iommu-bare --target-dir ../target/os-fault-iommubare
	OS_SHARD=k OS_SMP=2 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --neg $(OS_IOMMUBARE_ELF) iommu_is_on_and_denies_by_default

# IOMMU6 negative control (TESTING.md rule 9): a kernel whose unmap clears the leaves and frees without the invalidation and fence
# must fail `iodomain_unmap_stops_the_device` (the device still reaches the frame through the IOMMU's cache). Kernel-only boot.
OS_IOMMUINVAL_ELF := target/os-fault-iommuinval/$(KERNEL_TARGET)/debug/kernel
os-boot-test-iommu-inval: kernel-main
	cd kernel && cargo build --features fault-iommu-skip-inval --target-dir ../target/os-fault-iommuinval
	OS_SHARD=k OS_SMP=2 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --neg $(OS_IOMMUINVAL_ELF) iodomain_unmap_stops_the_device
	# (IOMMU12: the hostile-driver matrix's row that uses its own unmapped mapping is a second test the control must fail)
	OS_SHARD=k OS_SMP=2 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --neg $(OS_IOMMUINVAL_ELF) hostile_dma_after_its_own_unmap

# IOMMU7 negative control (TESTING.md rule 9): a kernel that writes basic-translate MSI entries (the device's own data word reaches the
# hart's file) must fail `msi_forgery_faults` (IO11). Kernel-only boot.
OS_IOMMUMSI_ELF := target/os-fault-iommumsi/$(KERNEL_TARGET)/debug/kernel
os-boot-test-iommu-msi: kernel-main
	cd kernel && cargo build --features fault-iommu-msi-basic --target-dir ../target/os-fault-iommumsi
	OS_SHARD=k OS_SMP=2 OS_BOOT_TIMEOUT=240 python3 scripts/os_boot_test.py --neg $(OS_IOMMUMSI_ELF) msi_forgery_faults

# Download third-party sources into third_party/fetched/ (ignored by git; checksums pinned in
# third_party/fetch-manifest.txt). Used by the libc gap survey (UV0-GAP-SURVEY.md); nothing here builds them.
fetch-third-party:
	bash scripts/fetch_third_party.sh

# The fetched sources that tests are built from: the Open POSIX Test Suite (`ctest pts`) and SQLite (`sqlite3`); without them the boot image has a
# stub for each. Every target that boots such a test has this first among its prerequisites (the docs check), so that the sources are there before
# the image is built. Only what is missing is downloaded (pinned by sha256); with everything there it checks two checksums and uses no network.
# A plain build does not fetch.
suite-sources:
	@FETCH_ONLY="posixtest sqlite" bash scripts/fetch_third_party.sh

# The libc gap survey (UV0): compile real sources syntax-only against libc/include and list what is undeclared.
# Output in target/libc-gap/. `make libc-gap LIBC_GAP_ARGS="kilo tcc --check"` runs a subset as a gate.
libc-gap: fetch-third-party
	python3 -I scripts/libc_gap_survey.py $(LIBC_GAP_ARGS)

# Contract-document checks (work item T55): known-stale statements and the decision log's bookkeeping.
docs-check:
	python3 scripts/check_docs.py
	# DL6: the check of `libos.so`'s own rules (the built library is checked by every user build, `scripts/build_libos.py`)
	python3 -I scripts/check_libos.py --self-test
	# the shards' name rules agree between the harness and the suite, and every test of the suite runs in exactly one job of each boot (TESTING.md, Budgets)
	python3 scripts/check_shard_rules.py
	python3 scripts/check_job_coverage.py
	# FA2 (OD422): the check's own self-test (the check itself is the `alloc-check` target: the hook and the feature gate run it)
	python3 -I scripts/alloc_check.py --self-test
	# DL6: the C library surface check reports planted faults (the check itself is part of `build`: it needs the built library and clang)
	python3 scripts/check_libc_surface.py --self-test
	# DL6: the `os` crate's declarations are the library's exports and signatures, `os.h` is generated, and `apps/` depends on `os` alone
	python3 -I scripts/check_os.py --self-test
	python3 -I scripts/check_os.py
	# LA2 (OD326 (3)): the take sites of the covered lock classes may not grow (docs/reference/LOCK-ALLOW.md), and the checker's own tests
	python3 -I scripts/lock_census.py sites
	python3 -I scripts/lock_census.py --self-test
	python3 scripts/bench_compare.py --self-test
	python3 scripts/syscall_tests.py --self-test
	# T195: two boots at once get their own host fixture ports, and the kernel line tells each guest its own
	python3 scripts/host_fixtures.py --self-test
	# T284: the host-stall injector stops a process for the time asked, and says so (no emulator)
	python3 scripts/host_stall.py --self-test
	# OD183: a boot that would put more harts in flight than the host has cores is refused, and chaos packs its boots to fit (no emulator)
	python3 scripts/host_cores.py --self-test
	# T283: the tiers' summary and pieces, and the docs check's own rules for the workflows' dispatch inputs
	python3 scripts/tier.py --self-test
	python3 scripts/check_docs.py --self-test
	# IOMMU-SPEC amendment 2026-11-27 part 2 (L7, OD175): the boot harness refuses a device that reads memory at a physical address
	python3 scripts/refused_devices.py --self-test
	python3 -I scripts/net_pcap_check.py net/tests/data/slirp-probe.pcap --self-test
	python3 -I scripts/net_pcap_check.py net/tests/data/slirp-tcp-probe.pcap --self-test

# Everything that is compiled for the target, built and not run: the OS kernel with its user programs, and the home computer's kernel.
# (The optimised build is `os-release`; CI builds it in its own job.)
build: kernel-main home-kernel
	python3 scripts/check_vector_codegen.py
	# (DL6: the C library as built against its headers: every export declared or a listed test hook, the layouts programs compile in)
	python3 scripts/check_libc_surface.py

# The commit hook (scripts/hooks/pre-commit): format, the docs check, the alloc check and clippy, on every commit; no tests. Once per clone
# (worktrees share the setting).
hooks:
	git config core.hooksPath scripts/hooks
	@echo "commit hook installed (scripts/hooks/pre-commit)"

# Which commit of an epic broke it? Bisects from the epic's fork point on origin/main to HEAD, one run of TARGET per step
# (default: the kernel-only boot at four harts). `make epic-bisect TARGET=os-boot-test-smoke-a`.
epic-bisect:
	sh scripts/epic_bisect.sh $(or $(TARGET),os-ktest-4)

# FA2 (OD422, docs/reference/ALLOC-ALLOW.md): the daemons' dependency closure links no alloc (falloc aside); no third-party crate that
# the whitelist does not name. Manifests and Cargo.lock only: no build, no network, well under a second. The commit hook, the feature gate and CI's `alloc check` run it.
alloc-check:
	python3 -I scripts/alloc_check.py

# The feature gate's form (FA0, OD422): every third-party crate of the daemons' closure is verified from its source, which `cargo fetch` puts in the
# registry; a crate that cannot be verified fails. CI runs it in the `host` job (`alloc-check`, above, is the hook's and the `docs` job's).
alloc-check-strict:
	cargo fetch --locked
	python3 -I scripts/alloc_check.py --strict

# Tier 0, the feature gate (OD144, OD405, TESTING.md): what a pull request into an epic branch must pass. Format, the docs check, clippy,
# and a build of everything with warnings as errors in CI: the host crates' tests (built, not run), the OS kernel with its user programs, the
# home kernel, the optimised system image, the kernel against the AArch64 stub. No test runs and nothing starts QEMU (the docs check refuses both).
# CI runs it (the `host`, `build` and `build (release)` jobs); it is not a local routine.
FEATURE_TARGETS := fmt-check docs-check alloc-check alloc-check-strict lint compile-tests-kcore compile-tests-rest compile-models os-aarch64-check build os-release
feature: $(FEATURE_TARGETS)

# Tier 1, the epic gate (OD144, OD405, TESTING.md): what an epic branch must pass before it merges into main. The feature gate, the host tests and
# the model checkers, then the boots: the suite on the default machine at four harts, the kernel-only boots, the instruction counts, the home computer's boot,
# the release smoke.
SMOKE_TARGETS := $(FEATURE_TARGETS) test os-models-loom-core os-models-loom-waits os-models-loom-waits-2 os-models-fence-hview os-models-loom-observers os-models-shuttle-controls os-models-host-controls os-models-shuttle-runs os-models-shuttle-runs-hot os-models-futex-model os-models-futex-requeue os-models-aread os-models-aread-host os-models-pager-swap os-models-pager-swap-2 os-models-port-waits os-models-objects-ttab os-models-objects-holds os-models-objects-holds-2 os-models-shuttle-controls-2 os-models-host-controls-2 os-models-futex-requeue-2 os-models-loom-observers-controls os-models-objects-slots os-models-objects-slots-2 os-models-objects-ptab os-models-objects-ptab-2 os-models-objects-inflight os-models-objects-sweep os-models-ledger os-models-ledger-2 os-models-machine os-models-jobs-swap os-models-host-controls-rest home-boot-test os-boot-test-smoke os-ktest os-ktest-big os-ktest-big-threads os-ktest-release os-ktest-release-content os-ktest-entry-neg os-ktest-window-neg os-ktest-heap-refusal os-ktest-heap-refusal-neg os-ktest-shuffle os-count os-release-smoke os-ktest-release-content-2 os-ktest-release-content-3 os-ktest-release-content-4 os-ktest-shuffle-2 os-ktest-shuffle-3 os-ktest-shuffle-4 os-count-2 os-ktest-release-2 os-ktest-release-3 os-ktest-release-4 os-session-scripts
smoke: suite-sources $(SMOKE_TARGETS)

# Tier 2 (soak): the full matrix, every negative control, the serial sessions. Never required, and run ONLY when the
# owner asks for it (OD142): not nightly, not on a label, not by an agent on its own judgement. The targets run one at a time
# (SOAK_JOBS, default 1, T195): the boots follow the host's clock, so several at once on one machine report timing failures that are
# not bugs (the first full soak, 2026-11-21, at three at a time: eight targets failed that passed alone). `make soak` keeps going after a
# failure and ends with one line per target (PASS or FAIL, its wall time, the log of a failing one under target/tier/).
SOAK_TARGETS := os-bench os-latency os-ktest-counters-end os-boot-test os-boot-test-overflow os-boot-test-smp os-boot-test-smp-neg os-boot-test-sched-neg os-boot-test-nodisk os-boot-test-aia os-boot-test-cpu-neg os-boot-test-iommu-neg os-boot-test-iommu-bare os-boot-test-iommu-inval os-boot-test-iommu-msi os-boot-test-loadaddr os-boot-test-sbi-console os-boot-test-entropy os-boot-test-lossy os-serial-test os-netd-oom-neg
SOAK_JOBS ?= 1
soak:
	python3 scripts/tier.py run "$(SOAK_JOBS)" "$(MAKE)" $(SOAK_TARGETS)

# One soak target as a piece of at most two hours (STAB0, T283): `make soak-piece PIECE=os-boot-test-smp`. soak.yml's `piece` job runs it
# when the owner dispatches the workflow with a `target`; a PIECE that is not one of SOAK_PIECES is refused. (SOAK_PIECES: the soak
# targets, the parts soak.yml runs `os-boot-test` as, and the shards of Miri: `os-miri` itself is six hours, too long for a piece.)
SOAK_PIECES := $(SOAK_TARGETS) os-boot-test-main os-boot-test-rr os-boot-test-release $(MIRI_SHARDS)
soak-piece:
	# (the shell's $$PIECE, from the command line through the environment: never make's text pasted into the script before it is checked)
	python3 scripts/tier.py piece "$$PIECE" $(SOAK_PIECES)
	$(MAKE) $(PIECE)

# Tier 3 (overnight): hours-long runs, started ONLY by the owner (OD142, KT6): `overnight.yml` has a manual trigger and nothing else.
# Each KT item that adds a long run adds its target here, and `overnight.yml` runs it as a job. Never required to merge.
OVERNIGHT_TARGETS := overnight-repeat-smp os-boot-test-checked os-chaos os-mutants os-coverage os-fuzz-host os-allocfail
# N (20) consecutive kernel-only boots at four harts: the intermittent-failure hunt of OD140 (a red run is a work item the same day). It
# repeats `os-ktest-4` and `os-ktest-4-swap`, the two halves of the boot the epic gate runs (OD161, Q3 of T266; the second has the swap tests and, since
# 2026-12-12, the lifecycle race tests); a piece of two hours is about N=12 on a hosted runner.
overnight-repeat-smp:
	$(MAKE) os-repeat TARGET=os-ktest-4 N=$(N)
	$(MAKE) os-repeat TARGET=os-ktest-4-swap N=$(N)

# One overnight target as a piece of at most two hours (STAB0, T283): `make overnight-piece PIECE=os-chaos CHAOS_SEEDS=1..10`,
# `PIECE=overnight-repeat-smp N=10`, `PIECE=os-mutants PKG=kcore SHARD=3/8`. overnight.yml's `piece` job runs it when the owner
# dispatches the workflow with a `target`; a PIECE that is not an overnight target, or a malformed variable, is refused.
overnight-piece:
	python3 scripts/tier.py piece "$$PIECE" $(OVERNIGHT_TARGETS)
	$(MAKE) $(PIECE)

# KT12: the release kernel with the debug assertions on, through the whole suite at four harts and the kernel-only shard at one, two and eight.
# The eight-hart boot runs at min(8, the host's cores) (OD183: no more harts than cores): at eight on a host with eight cores or more (the
# owner's laptop), at four on a hosted runner, and the log says so (`host_cores.py --cap`).
OS_KCHK_ELF := target/os-kchecked/$(KERNEL_TARGET)/release-checked/kernel
os-boot-test-checked: suite-sources
	$(MAKE) os-kchecked-build
	OS_SHARD= OS_SMP=4 python3 scripts/os_boot_test.py $(OS_KCHK_ELF)
	OS_SHARD=k OS_SMP=1 python3 scripts/os_boot_test.py $(OS_KCHK_ELF)
	OS_SHARD=k OS_SMP=2 python3 scripts/os_boot_test.py $(OS_KCHK_ELF)
	smp=$$(python3 scripts/host_cores.py --cap 8 "os-boot-test-checked: the eight-hart kernel-only boot") && OS_SHARD=k OS_SMP=$$smp python3 scripts/os_boot_test.py $(OS_KCHK_ELF)
os-kchecked-build:
	scripts/user_cargo.sh build --release
	cd kernel && OS_USER_PROFILE=release cargo build --profile release-checked --target-dir ../target/os-kchecked

# KT7: schedule perturbation. The kernel-only shard on a `chaos` kernel, one boot per seed and hart count (`CHAOS_SEEDS=1..20` by default: about 10 seeds fit a two-hour piece on a 4-core runner (OD183), so 20 fit the 300-minute overnight job; a larger range is run as pieces);
# a failure prints its seed and keeps its log under target/chaos/. Overnight. The boots run side by side only while their harts fit the host's
# cores, and the eight-hart ones only on a host of eight cores or more (OD183, `scripts/chaos.py`).
CHAOS_SEEDS ?= 1..20
OS_CHAOS_ELF := target/os-chaos/$(KERNEL_TARGET)/debug/kernel
os-chaos: suite-sources
	scripts/user_cargo.sh build
	cd kernel && cargo build --features chaos --target-dir ../target/os-chaos
	python3 scripts/chaos.py $(OS_CHAOS_ELF) "$(CHAOS_SEEDS)"

# KT10: mutation testing of kcore, klock, iommucore, pcicore and virtio with their host tests as the oracle (needs `cargo install cargo-mutants --locked --version 25.3.1`).
# `make os-mutants` runs the three crates; `make os-mutants PKG=kcore SHARD=3/8` one slice, which is how overnight.yml fits the job budget.
# Fails on a surviving mutant that is not in mutants-accepted.txt with a reason. Hours: the owner starts it (OD142).
os-mutants:
ifeq ($(PKG),)
	python3 scripts/mutants.py klock
	python3 scripts/mutants.py iommucore
	python3 scripts/mutants.py pcicore
	python3 scripts/mutants.py virtio
	python3 scripts/mutants.py kcore
	python3 scripts/mutants.py kshared
else
	python3 scripts/mutants.py $(PKG) $(if $(SHARD),--shard $(SHARD),)
endif

# KT11: line and region coverage of the pure kernel crates and the syscall layer (needs `rustup component add llvm-tools-preview` and
# `cargo install cargo-llvm-cov --locked --version 0.9.2`). The summary goes to the job summary, the HTML report to target/cov/html (an
# artifact in CI). Not a gate. (0.6.16 cannot read the coverage data of rustc 1.100 and reports 0 percent everywhere: found by the first overnight
# run, 2026-11-21; with 0.9.2 the host tests of the four crates cover 90.4 percent of regions and 91.3 percent of lines.)
os-coverage:
	cargo llvm-cov -p kcore -p kshared -p klock -p abi -p ksys -p iommucore --summary-only
	cargo llvm-cov report --html --output-dir target/cov

# KT8: the host fuzzer of the syscall layer (`ksys/tests/fuzz.rs`, sequences from `kfuzz-gen`, audits after every call) over many seeds. A failing
# seed is named and replays with `KFUZZ_SEEDS=<seed> cargo test -p ksys --test fuzz`. `cargo test` runs the same test with 16 short sequences.
FUZZ_SEEDS ?= 0..20000
FUZZ_CALLS ?= 600
os-fuzz-host:
	KFUZZ_SEEDS="$(FUZZ_SEEDS)" KFUZZ_CALLS=$(FUZZ_CALLS) cargo test --profile release-checked -p ksys --test fuzz sequences

# KT9: the allocation-failure sweep of the syscall layer in both modes (one allocation fails; every allocation from the N-th on fails). `cargo test`
# runs the first mode only. A failing case replays with `KALLOC_CHILD=<scenario>:<n>[:persist] cargo test -p ksys --test allocfail child_entry -- --exact --nocapture`.
os-allocfail: suite-sources os-user
	KALLOC_PERSIST=1 cargo test --profile release-checked -p ksys --test allocfail every -- --nocapture
	# the guest half: a kernel whose heap fails the N-th allocation of an armed thread, and the suite's `kernel_allocation_failure_sweep` over its scenarios
	cd kernel && cargo build --features fault-alloc --target-dir ../target/os-fault-alloc
	OS_REQUIRE_LINE="alloc sweep: map and touch" OS_BOOT_ARGS="kaslr=off aslr=off" OS_SHARD=k OS_SMP=1 OS_BOOT_TIMEOUT=900 python3 scripts/os_boot_test.py target/os-fault-alloc/$(KERNEL_TARGET)/debug/kernel

# `check` is the epic gate, tiers 0 and 1.
check: smoke

# Everything: smoke, then soak.
check-all: smoke soak

# UV5a: `authd` and the login policy, on three boot images (tests/uv5a overlays): no profile at all, and seed credentials.
OS_AUTH_EMPTY_ELF := target/os-auth-empty/$(KERNEL_TARGET)/debug/kernel
OS_AUTH_SEED_ELF := target/os-auth-seed/$(KERNEL_TARGET)/debug/kernel

os-auth-test: os-user
	cd kernel && OS_BOOTFS_OVERLAY=$(CURDIR)/tests/uv5a/empty cargo build --features interactive --target-dir ../target/os-auth-empty
	cd kernel && OS_BOOTFS_OVERLAY=$(CURDIR)/tests/uv5a/seed cargo build --features interactive --target-dir ../target/os-auth-seed
	python3 scripts/uv5a_auth_test.py $(OS_AUTH_EMPTY_ELF) $(OS_AUTH_SEED_ELF)
	@if S4_TIMEOUT=15 python3 scripts/uv5a_auth_test.py $(OS_AUTH_EMPTY_ELF) $(OS_AUTH_SEED_ELF) --break-expectation >/dev/null 2>&1; then echo "the auth test passed a broken expectation"; exit 1; fi
