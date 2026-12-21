#!/usr/bin/env python3
"""KT13 (T289): the kernel's large-frame allows. Clippy's `large_stack_frames` is denied at 1 KiB (`clippy.toml`, `stack-size-threshold`)
in every crate whose code runs on a kernel stack: `kernel`, `ksys`, `kcore`. An allow of it is accepted only for code that runs where nothing
else is under it, and says so:

  // KT13: boot or test only, on a stack nothing else is under   (boot code on the boot stack, a self-test, a test-only report)
  // KT13: a const fn that builds a static at compile time       (no run-time frame at all)

and a boot-or-test allow only in a test file (`*_tests.rs`, `selftest.rs`) or in a function `BOOT` lists, so that a frame on a path every
thread can take cannot be relabelled to pass. An allow with no note is refused. `KT13: audited` (the debt marker of T172) is refused in every
crate: T289 shrank every such frame (the kernel's first, then the 48 of `kcore` and `ksys` it had left), so there is no pin of what is left,
and a new one fails the check. The check also refuses a crate without its `clippy.toml` threshold or its crate-level `deny`, and one that the
dev profile builds unoptimised (no `[profile.dev.package.<crate>]` with `opt-level = 2` in the workspace's `Cargo.toml`): the boots run the dev
build, and an unoptimised crate's frames are several times its optimised ones (OD343: `ksys` was left at opt-level 0, and a thread spawn's path
through it went over the stack budget).

Usage: stack_allows.py [--list] [--self-test]"""
import os
import re
import sys

ROOT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..")
CRATES = {"kernel": "src/main.rs", "ksys": "src/lib.rs", "kcore": "src/lib.rs", "kshared": "src/lib.rs"}
THRESHOLD = 1024
BOOT_NOTE = "KT13: boot or test only, on a stack nothing else is under"
CONST_NOTE = "KT13: a const fn that builds a static at compile time"
TEST_FILE = re.compile(r"(_tests|selftest)\.rs$")
# Boot-only and test-only functions outside the test files: (file, function). A new entry is a claim a reviewer checks: the function runs once
# at boot on the boot stack (or only in a test build, or only on a test's failure), never on a path a user thread or an interrupt takes.
BOOT = {
    # IOL5: the route table and the identity table, made once at boot (`aia::init`; the tests' worlds), and their audits (the host tests' oracles, built only with `count-visits`)
    # AVR1: the pager index's whole-structure check, a host test's oracle (behind `std-cells`, which the kernel never turns on)
    ("kcore/src/pager.rs", "check"),
    # STR14: the store of VMO families, made once at boot (`Vmos` is by value in it), and the host graph's hold node, built for a test (a slot on the stack, then moved to the heap)
    ("kcore/src/vmofam.rs", "with_index_bits"),
    ("kcore/src/donate.rs", "try_make_hold"),
    ("kcore/src/iovec.rs", "new"),
    ("kcore/src/iovec.rs", "audit"),
    ("kcore/src/msiid.rs", "with_routes"),
    ("kcore/src/msiid.rs", "audit"),
    ("kcore/src/iodomain.rs", "audit_vectors"),
    # ORG3: the observer table's growth, while the registry is its only owner (boot and the tests)
    ("kcore/src/object.rs", "with_recs"),
    ("kernel/src/main.rs", "kmain"),
    ("kernel/src/interactive.rs", "run"),
    ("kernel/src/kmem.rs", "init"),
    # T343: the one ledger, made in `kmem::init` at boot
    ("kcore/src/job.rs", "new"),
    # ORG1 (K22): the user state's registry and its section answer, made once at boot (`ksys::UserState::over`; the tests' worlds)
    ("kcore/src/object.rs", "with"),
    # LGS2: the same ledger on the machine's state (`Jobs::new` and the kernel's `kmem::init` call it)
    ("kcore/src/job.rs", "with_machine"),
    # LGS3: the same ledger with its stocks and per-job locks given (`with_machine` and the kernel's `kmem::init` call it)
    ("kcore/src/job.rs", "with_parts"),
    # LGS2: the machine's state, made once in `kmem::init` (and by `Jobs::new` for the host tests)
    ("kcore/src/machine.rs", "new"),
    ("kernel/src/vmofam.rs", "init"),
    ("kernel/src/thread.rs", "init"),
    ("kernel/src/thread.rs", "timer_report"),
    ("kernel/src/thread.rs", "report_threads"),
    ("kernel/src/smp.rs", "start_secondaries"),
    # OD279: the per-hart tables, made once at boot from the device tree (an element is built on the stack, then moved to the heap)
    ("kernel/src/smp.rs", "size_for"),
    ("kernel/src/percpu.rs", "init"),
    ("kcore/src/sched_smp.rs", "over"),
    ("kernel/src/entropy.rs", "init"),
    ("kernel/src/dtb.rs", "ff_report"),
    ("kernel/src/dtb.rs", "require_extensions"),
    ("kernel/src/dtb.rs", "find_chosen"),
    ("kernel/src/arch/riscv64/aia.rs", "discover"),
    ("kernel/src/arch/riscv64/iommu.rs", "init"),
    ("kernel/src/arch/riscv64/iommu.rs", "selftest"),
    ("kernel/src/user/mod.rs", "fresh_state"),
    # the futex buckets, made once at boot by `fresh_state` (a bucket is built on the stack, then moved into the table)
    ("kernel/src/user/waits.rs", "init_futex_buckets"),
    ("kernel/src/user/mod.rs", "report_processes"),
    ("kernel/src/user/dying.rs", "report"),
    ("kernel/src/user/loader.rs", "build_and_start"),
    ("kernel/src/user/loader.rs", "bootstrap_channel"),
    ("kernel/src/user/loader.rs", "spawn_first"),
    ("kernel/src/user/syslib.rs", "build_lib"),
    # the user state: built once at boot by `kernel::user::fresh_state` (and by the host tests)
    ("ksys/src/state.rs", "with_irq_slots"),
    ("ksys/src/state.rs", "new"),
    ("ksys/src/state.rs", "with_cells"),  # (OSP4: the kernel's user state over its store of object slots)
    ("ksys/src/state.rs", "over"),
    ("ksys/src/state.rs", "host_kobjs"),
    ("ksys/src/state.rs", "default"),
    # OLF1: `process_start` whole in one call, built only with ksys's `host` feature (the host tests; the kernel runs the sections itself)
    ("ksys/src/thread.rs", "process_start_sections"),
    # a process record put in the table by the boot loader (`kernel::user::loader::spawn_first`) and by the host tests
    ("ksys/src/proc.rs", "put_process"),
    # kcore: the device tree, the ELF images and the IOMMU tables are read by boot code only; the audits are the tests' invariant checks
    ("kcore/src/stdcells.rs", "new"),  # KLIM1: the host's job slot, built by a test (feature `std-cells`)
    ("kcore/src/aiatree.rs", "discover_with"),
    ("kshared/src/iommutree.rs", "pci_memory_windows"),
    ("kshared/src/iommutree.rs", "discover"),
    ("kcore/src/iommutree.rs", "highest_address"),
    ("kshared/src/fdt.rs", "scan"),
    ("kshared/src/fdt.rs", "test_finisher_base"),
    ("kshared/src/fdt.rs", "walk_props"),
    # T340: the walker under the parses, the parse without `/cpus`, the harts read a node at a time (boot code only: a `CpuRef` is a few KiB)
    ("kshared/src/fdt.rs", "walk"),
    ("kshared/src/fdt.rs", "next"),  # FA3: the cursor over the nodes (`Nodes`), read by user space's device manager and the host tests; the kernel never calls it
    ("kcore/src/fdt.rs", "parse_skipping"),
    ("kcore/src/fdt.rs", "for_each_cpu"),
    ("kcore/src/fdt.rs", "cpu_intc_harts"),
    ("kcore/src/fdt.rs", "cache_cpu"),
    ("kcore/src/isa.rs", "extensions_of"),
    ("kcore/src/devwin.rs", "device_windows"),
    ("kcore/src/frame.rs", "with_ranges"),
    ("kshared/src/elf.rs", "parse_source"),
    ("kshared/src/elf.rs", "abi_note_source"),
    ("kshared/src/elf.rs", "check_relocations"),
    # the ABI note (AC1b): read by the loader's `build_and_start` (boot) and by user code's `rt::spawn`, never on a thread's or an interrupt's kernel stack
    ("kshared/src/elf.rs", "phdr_table"),
    ("kshared/src/elf.rs", "one_note"),
    ("kcore/src/iodomain.rs", "new"),
    # the object registry: made once at boot by `UserState::new` (and by the host tests)
    ("kcore/src/object.rs", "new"),
    ("kcore/src/object.rs", "with_cells"),  # (OSP4: `new` over a given store of slots)
    ("kcore/src/aspace.rs", "audit_maps"),
    ("kcore/src/buddy.rs", "audit"),
    ("kcore/src/futex.rs", "audit"),
    ("kcore/src/futex.rs", "audit_list"),
    ("kcore/src/ipc.rs", "port_audit"),
    ("kcore/src/ipc.rs", "audit_bound_index"),
    ("kcore/src/ipc.rs", "timers_audit"),
    ("kcore/src/observe.rs", "obs_audit"),
    ("kcore/src/observe.rs", "audit_buckets"),
    ("kcore/src/observe.rs", "audit_list"),
    ("kcore/src/observe.rs", "obs_audit_waiting"),
    ("kcore/src/donate.rs", "audit"),
    ("kcore/src/donate.rs", "add"),  # (the host tests' graph, `std-cells`: not in the kernel)
    ("kcore/src/timer.rs", "audit"),
    ("kcore/src/swapmap.rs", "preset_all_used_but"),
    ("kcore/src/pifutex.rs", "audit"),
    ("kcore/src/sched.rs", "audit"),
    ("kcore/src/sched2.rs", "audit"),
    ("kcore/src/sched_smp.rs", "audit"),
    ("kcore/src/slab.rs", "audit"),
    ("kcore/src/wait.rs", "audit"),
}
ALLOW = re.compile(r"#\[allow\(([^)]*)\)\]")
# Any attribute that can silence the lint: an outer or inner `allow` or `expect`, or one inside `cfg_attr`.
ATTR = re.compile(r"#!?\[\s*(allow|expect|cfg_attr)\s*\(")
FN = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:const\s+)?(?:unsafe\s+)?(?:extern\s+\"C\"\s+)?fn\s+(\w+)")


def allows_in(rel, text):
    """(line, function, note) for each allow of `large_stack_frames` in a file's text; the note is the `// KT13:` text on the allow's line or on the
    comment line after it (rustfmt moves a trailing comment there when more attributes follow), or ''."""
    out = []
    lines = text.split("\n")
    for i, first in enumerate(lines):
        if not first.lstrip().startswith(("#[allow(", "#![allow(")) and not ALLOW.search(first):
            continue
        # (a multi-line allow runs to its `)]`: it is read as one line, and its note is on its last line or the comment after it)
        end, line = i, first
        while ")]" not in line and end + 1 < len(lines):
            end += 1
            line += " " + lines[end].strip()
        m = ALLOW.search(line)
        if not m or "clippy::large_stack_frames" not in m.group(1):
            continue
        note = ""
        for cand in (line, lines[end + 1] if end + 1 < len(lines) else ""):
            k = cand.find("// KT13:")
            if k >= 0 and (cand is line or cand.strip().startswith("//")):
                note = cand[k + 3:].strip()
                break
        func = "?"
        for j in range(i, min(i + 12, len(lines))):
            f = FN.match(lines[j])
            if f:
                func = f.group(1)
                break
        out.append((i + 1, func, note))
    return out


def file_problems(rel, text):
    bad = []
    for n, line in enumerate(text.split("\n"), 1):
        if "KT13: audited" in line:
            bad.append(f"{rel}:{n}: `KT13: audited` (the debt marker of T172) is gone: shrink the frame (T289)")
    lines = text.split("\n")
    for i, first in enumerate(lines):
        if not ATTR.search(first):
            continue
        end, attr = i, first
        while ")]" not in attr and end + 1 < len(lines):
            end += 1
            attr += " " + lines[end].strip()
        code = attr.split("//", 1)[0]
        if "large_stack_frames" not in code and "clippy::nursery" not in code:
            continue
        if "clippy::nursery" in code:
            bad.append(f"{rel}:{i + 1}: an allow of the clippy::nursery group silences large_stack_frames (KT13): allow the lint you mean")
        elif not ALLOW.search(code) or code.lstrip().startswith("#!"):
            bad.append(f"{rel}:{i + 1}: clippy::large_stack_frames silenced by an inner, `expect` or `cfg_attr` attribute (KT13): a plain `#[allow]` on the function, with its note")
        else:
            nxt = next((l.strip() for l in lines[end + 1 :] if l.strip() and not l.strip().startswith(("//", "#["))), "")
            if re.match(r"(pub(\([^)]*\))?\s+)?(unsafe\s+)?(impl|mod|trait)\b", nxt):
                bad.append(f"{rel}:{i + 1}: an allow of clippy::large_stack_frames on an `impl`, `mod` or `trait` (KT13): put it on the function")
    for n, func, note in allows_in(rel, text):
        if note.startswith(CONST_NOTE):
            # (only on a `const fn`: a run-time function cannot be relabelled to pass)
            sig = next((l for l in lines[n - 1 : n + 11] if FN.match(l)), "")
            if not re.search(r"\bconst\s+(unsafe\s+)?fn\b", sig):
                bad.append(f"{rel}:{n}: `{func}` is marked a const fn but is not one (KT13)")
            continue
        if note.startswith(BOOT_NOTE):
            if not TEST_FILE.search(rel) and (rel, func) not in BOOT:
                bad.append(f"{rel}:{n}: `{func}` is marked boot or test only but is not a test file's or in stack_allows.py's BOOT list")
            continue
        if "KT13: audited" not in note:
            bad.append(f"{rel}:{n}: an allow of clippy::large_stack_frames in `{func}` with no KT13 note (boot or test only, or a const fn)")
    return bad


def opt_problem(crate, cargo_toml):
    """The dev profile's optimisation of `crate` in the workspace's `Cargo.toml` text: a problem, or None when it is `opt-level = 2` (or 3)."""
    m = re.search(rf'^\[profile\.dev\.package\."?{re.escape(crate)}"?\]\s*\n((?:[^\[\n].*\n?)*)', cargo_toml, re.M)
    if m and re.search(r"^opt-level\s*=\s*[23]\s*$", m.group(1), re.M):
        return None
    return (f"Cargo.toml: no `[profile.dev.package.{crate}]` with `opt-level = 2` or 3 (KT13, OD343: the boots run the dev build, and an "
            f"unoptimised crate's frames on a kernel stack are several times its optimised ones)")


def crate_problems(crate, root=ROOT):
    bad = []
    opt = opt_problem(crate, open(os.path.join(root, "Cargo.toml")).read())
    if opt:
        bad.append(opt)
    toml = os.path.join(root, crate, "clippy.toml")
    if not os.path.exists(toml) or not re.search(rf"^stack-size-threshold\s*=\s*{THRESHOLD}\s*$", open(toml).read(), re.M):
        bad.append(f"{crate}/clippy.toml: no `stack-size-threshold = {THRESHOLD}` (KT13: the crate's frames run on a kernel stack)")
    top = os.path.join(root, crate, CRATES[crate])
    if "#![deny(clippy::large_stack_frames)]" not in open(top).read():
        bad.append(f"{crate}/{CRATES[crate]}: no `#![deny(clippy::large_stack_frames)]` (KT13)")
    return bad


def sources(root=ROOT):
    for crate in CRATES:
        for d, _, files in os.walk(os.path.join(root, crate, "src")):
            for f in sorted(files):
                if f.endswith(".rs"):
                    path = os.path.join(d, f)
                    yield os.path.relpath(path, root), open(path, encoding="utf-8").read()


def problems(root=ROOT):
    bad = []
    for crate in CRATES:
        bad += crate_problems(crate, root)
    for rel, text in sources(root):
        bad += file_problems(rel, text)
    return bad


def self_test():
    ok = 'fn main() {}\n'
    planted = {
        "an audited allow": ("kernel/src/user/calls.rs", "#[allow(clippy::large_stack_frames)] // KT13: audited, a frame over 1 KiB\nfn process_call() {}\n"),
        "an allow with no note": ("ksys/src/proc.rs", "#[allow(clippy::large_stack_frames)]\npub fn proc_call() {}\n"),
        "a production frame relabelled": ("kernel/src/user/trap.rs", f"#[allow(clippy::large_stack_frames)] // {BOOT_NOTE}\nfn syscall() {{}}\n"),
        "an invariant comment instead of a KT13 note": ("kernel/src/user/calls.rs", "#[allow(clippy::large_stack_frames)]\n// INVARIANT: one frame\nfn pager_supply_call() {}\n"),
        "a multi-line allow with no note": ("kernel/src/user/syslib.rs", "#[allow(\n    clippy::expect_used,\n    clippy::large_stack_frames\n)]\n// INVARIANT: once\nfn ensure() {}\n"),
    }
    planted["an inner allow"] = ("kernel/src/user/trap.rs", "#![allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under\nfn syscall() {}\n")
    planted["an expect"] = ("kernel/src/user/trap.rs", "#[expect(clippy::large_stack_frames)]\nfn syscall() {}\n")
    planted["a cfg_attr allow"] = ("kernel/src/user/trap.rs", "#[cfg_attr(not(test), allow(clippy::large_stack_frames))]\nfn syscall() {}\n")
    planted["the nursery group"] = ("kcore/src/aspace.rs", "#[allow(clippy::nursery)]\nfn page_for() {}\n")
    planted["an allow on an impl"] = ("kernel/src/kmem.rs", f"#[allow(clippy::large_stack_frames)] // {BOOT_NOTE}\nimpl X {{\n    pub fn init() {{}}\n    fn other() {{}}\n}}\n")
    # (the marker T289 used for the frames it left in `kcore` and `ksys`, now gone: refused in every crate, not counted against a pin)
    left = "KT13: audited, clippy's estimate over 1 KiB, left by T289"
    planted["the left marker in the kernel"] = ("kernel/src/user/trap.rs", f"#[allow(clippy::large_stack_frames)] // {left}\nfn syscall() {{}}\n")
    planted["the left marker in kcore"] = ("kcore/src/aspace.rs", f"    #[allow(clippy::large_stack_frames)] // {left} (see work/T289.md)\n    fn page_for() {{}}\n")
    planted["an audited allow in ksys"] = ("ksys/src/proc.rs", "#[allow(clippy::large_stack_frames)] // KT13: audited, a frame over 1 KiB\npub fn proc_call() {}\n")
    planted["a run-time fn labelled const"] = ("ksys/src/thread.rs", f"#[allow(clippy::large_stack_frames)] // {CONST_NOTE}\npub fn thread_spawn() {{}}\n")
    planted["a ksys production frame relabelled"] = ("ksys/src/thread.rs", f"#[allow(clippy::large_stack_frames)] // {BOOT_NOTE}\npub fn thread_spawn() {{}}\n")
    for what, (rel, text) in planted.items():
        assert file_problems(rel, text), f"stack_allows self-test: {what} was not refused"
    # (OD343: a kernel crate the dev profile leaves unoptimised, or at opt-level 0, is refused; one at 2 is not)
    assert opt_problem("ksys", "[profile.dev.package.kcore]\nopt-level = 2\n"), "stack_allows self-test: an unoptimised ksys was not refused"
    assert opt_problem("ksys", "[profile.dev.package.ksys]\nopt-level = 0\n"), "stack_allows self-test: ksys at opt-level 0 was not refused"
    assert opt_problem("ksys", "[profile.dev.package.ksys]\ndebug = 0\n[profile.dev.package.kcore]\nopt-level = 2\n"), (
        "stack_allows self-test: another crate's opt-level was taken for ksys's")
    assert not opt_problem("ksys", "[profile.dev.package.ksys]\nopt-level = 2\n"), "stack_allows self-test: ksys at opt-level 2 was refused"
    accepted = {
        "a test file": ("kernel/src/smp_tests.rs", f"#[allow(clippy::large_stack_frames)] // {BOOT_NOTE} (the samples)\nfn harts_come_online() {{}}\n"),
        "a listed boot function": ("kernel/src/main.rs", f"#[allow(clippy::large_stack_frames)]\n// {BOOT_NOTE}\n#[no_mangle]\npub extern \"C\" fn kmain() {{}}\n"),
        "a const fn": ("kernel/src/percpu.rs", f"    #[allow(clippy::large_stack_frames)] // {CONST_NOTE}; no run-time frame\n    const fn new() -> PerHart {{}}\n"),
        "no allow": ("kcore/src/aspace.rs", ok),
        "a listed ksys boot function": ("ksys/src/proc.rs", f"#[allow(clippy::large_stack_frames)] // {BOOT_NOTE} (the boot loader)\npub fn put_process() {{}}\n"),
    }
    for what, (rel, text) in accepted.items():
        assert not file_problems(rel, text), f"stack_allows self-test: {what} was refused: {file_problems(rel, text)}"
    print("stack_allows self-test: ok")
    return 0


def main():
    if "--self-test" in sys.argv:
        return self_test()
    if "--list" in sys.argv:
        for rel, text in sources():
            for n, func, note in allows_in(rel, text):
                print(f"{rel}:{n}: {func}: {note or '(no note)'}")
    bad = problems()
    for b in bad:
        print(b)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
