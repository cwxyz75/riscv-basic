#!/usr/bin/env python3
"""Every syscall error names a test (KT4). The errors of each call are the status names in its section of docs/reference/SYSCALLS.md;
`docs/reference/syscall-tests.tsv` has one row per (call, status): the call, the status, and a test of `init/src/bin/suite.rs` (or
`init/src/net_tests.rs`) whose body calls `sys::<call>(` and mentions the status (`S::BadHandle`, `Status::BadHandle`), or the word
UNTESTED. The check fails when an error in the reference has no row, a row names a test that does not exist or does not mention both,
or a row says UNTESTED for a pair a test now covers (so the table only gets better).

  syscall_tests.py            check (also run by `make docs-check`)
  syscall_tests.py --write    regenerate the table (keeps nothing by hand: the evidence is the source)
  syscall_tests.py --self-test  plant a failure in each check of a host-test row and see it caught

A pair the machine cannot decide (a race that no user-mode program can win with certainty) is covered by a host test instead: it is
listed in HOST_COVERS below, its row names `host:<file>::<fn>`, and the check requires that file to hold a `#[test]` of that name
(AVR2's rows below).
"""
import os, re, sys
ROOT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..")
DOC = os.path.join(ROOT, "docs/reference/SYSCALLS.md")
TSV = os.path.join(ROOT, "docs/reference/syscall-tests.tsv")
SUITES = ["init/src/bin/suite.rs", "init/src/net_tests.rs", "init/src/stream_tests.rs"]
HOST_COVERS = {
    # CLK1: the machine cannot reach the kernel's object cap; the host's test fills it and asks for a clock
    ("clock_create", "NO_MEMORY"): "host:kcore/tests/object_room.rs::the_object_cap_refuses_a_clock_and_makes_nothing",
    # AVR2: the machine cannot make the kernel run out of room for an object or for the room of a result; the host's tests make exactly that (the registry's cap, a failing allocation in turn)
    ("vmo_read_async", "NO_MEMORY"): "host:ksys/tests/aread_calls.rs::vmo_read_async_errors_in_order_and_makes_nothing",
    # STR2: the note room of a grant is one allocation; the host's failing allocator refuses it (`kcore/tests/grant_alloc.rs`)
    ("pager_attach_grants", "NO_MEMORY"): "host:kcore/tests/grant_alloc.rs::an_attach_that_cannot_make_its_note_room_changes_nothing",
    ("vmo_read_result", "ACCESS_DENIED"): "host:ksys/tests/aread_calls.rs::a_request_handle_without_read_is_access_denied_and_the_rights_are_wait_and_read",
    ("vmo_read_result", "NO_MEMORY"): "host:ksys/tests/allocfail.rs::every_failing_allocation_is_reported_as_no_memory_and_leaves_the_state_clean",
    # STR1: the records and the growth of the content size's calls are failed in turn on the host (the kernel's heap for a transfer's vector is out of its reach); QUOTA of a growth
    ("stream_create", "NO_MEMORY"): "host:kcore/tests/stream_allocfail.rs::a_stream_is_made_or_refused_with_nothing_changed",
    ("vmo_set_content_size", "NO_MEMORY"): "host:kcore/tests/stream_allocfail.rs::a_content_growth_is_made_or_refused_with_nothing_changed",
    # STR7: the view's object is refused at the registry's cap, and the count the call took is given back by the call
    ("file_create", "NO_MEMORY"): "host:kcore/tests/object_room.rs::the_object_cap_refuses_a_file_and_makes_nothing",
    ("file_copy", "NO_MEMORY"): "host:kcore/tests/object_room.rs::the_object_cap_refuses_a_copy_and_makes_nothing",
    # STR15: the maker's object is refused at the registry's cap too, and the reference the call took is given back
    ("vmo_create_maker", "NO_MEMORY"): "host:kcore/tests/object_room.rs::the_object_cap_refuses_a_maker_and_makes_nothing",
    # STR4: the trapped file's `pager_revoke` reads a length (the suite has the wrapper `pager_revoke_range`, which this check does not know for `pager_revoke`)
    # T394: the idle-only flag answers SHOULD_WAIT while a call has asked for leave, which the suite cannot hold still (the host's test counts the call by hand)
    ("pager_revoke", "SHOULD_WAIT"): "host:ksys/tests/trap_calls.rs::the_idle_only_flag_of_pager_revoke_answers_should_wait_while_a_call_has_asked_and_other_bits_are_refused",
    ("pager_revoke", "TOO_BIG"): "host:ksys/tests/trap_calls.rs::the_revoke_of_a_trapped_file_reads_a_length_and_answers_the_bytes_taken_back",
    # STR4: the leaf of a trapped file's grant is refused by the job's kernel-byte limit, and by a failing allocation, on the host
    ("pager_grant", "QUOTA"): "host:ksys/tests/trap_calls.rs::a_grant_with_no_quota_for_its_leaf_is_refused_and_grants_nothing",
    ("pager_grant", "NO_MEMORY"): "host:kcore/tests/grant_alloc.rs::a_trapped_grant_that_cannot_build_its_leaf_grants_nothing_and_charges_nothing",
    # SGN1: `thread_self`'s QUOTA needs a full handle table and its NO_MEMORY a failing allocation: the host's tests make both
    ("thread_self", "QUOTA"): "host:ksys/tests/spawn_calls.rs::thread_self_names_the_one_object_and_the_two_counts_are_their_own",
    ("thread_self", "NO_MEMORY"): "host:ksys/tests/allocfail.rs::every_failing_allocation_is_reported_as_no_memory_and_leaves_the_state_clean",
    ("stream_writev", "NO_MEMORY"): "host:kcore/tests/stream_allocfail.rs::a_growing_write_is_made_or_refused_with_nothing_changed",
}


def host_problem(row, root=ROOT):
    """None if `host:<file>::<fn>` names an existing `#[test]` fn in an existing file, else the reason."""
    path, _, fn = row[len("host:"):].partition("::")
    try:
        src = open(os.path.join(root, path)).read()
    except OSError:
        return f"{path} does not exist"
    if re.search(rf"#\[test\]\s*(?:#\[[^\n]*\]\s*)*fn {re.escape(fn)}\(", src) is None:
        return f"{path} has no #[test] fn {fn}"
    return None


def camel(name):
    return "".join(w.capitalize() for w in name.split("_"))


def statuses_of_doc(text):
    m = re.search(r"### Status codes\n(.*?)\n###", text, re.S)
    return [r.split("|")[1].strip() for r in m.group(1).splitlines() if re.match(r"\| [A-Z_]+ \|", r) and "| OK |" not in r]


def doc_pairs():
    text = open(DOC).read()
    names = statuses_of_doc(text)
    pairs = []
    for sec in re.split(r"\n### ", text)[1:]:
        head, _, body = sec.partition("\n")
        calls = re.findall(r"\b([a-z][a-z0-9_]*)\(", head.split("->")[0]) or []
        # "process_suspend(process) / process_resume(process)" and lists like "thread_yield(), clock_get(), ..."
        calls = [c for c in calls if c not in ("a", "n")]
        if not calls or "Errors" not in body and "errors" not in body:
            continue
        # the error sentences: from "Errors" to the end of the paragraph
        for para in re.split(r"\n\n", body):
            for m in re.finditer(r"[Ee]rrors?[^\n]*(?:\n(?!\n)[^\n]*)*", para):
                # (a constant named by its module, `exception::RETRY`, is not a status: the resume mode shares the status's name, AC6)
                for st in re.findall(r"(?<!::)\b([A-Z][A-Z_]+[A-Z])\b", m.group(0)):
                    if st in names:
                        for c in calls:
                            pairs.append((c, st))
    return sorted(set(pairs))


def test_bodies():
    """name -> body, for every `fn` of the suite files (a test is a function; the registered ones are the tests)."""
    bodies = {}
    for f in SUITES:
        src = open(os.path.join(ROOT, f)).read()
        starts = [(m.group(1), m.start()) for m in re.finditer(r"\n(?:pub )?fn ([a-z0-9_]+)\(", src)]
        for i, (n, p) in enumerate(starts):
            e = starts[i + 1][1] if i + 1 < len(starts) else len(src)
            bodies[n] = src[p:e]
    return bodies


def covers(body, call, status):
    c = camel(status)
    # (`sys::<call>_in(`: the library wrapper that names the job, AC4; `_ext` and `_flags`: the one that takes the futex flags word, OF4; it is the same call)
    return any(f"sys::{call}{suffix}(" in body for suffix in ("", "_in", "_ext", "_flags")) and re.search(rf"\b(?:S|Status)::{c}\b", body) is not None


def best_test(bodies, registered, call, status):
    cands = sorted(n for n, b in bodies.items() if n in registered and covers(b, call, status))
    return cands[0] if cands else None


def registered_tests():
    reg = set()
    for f in SUITES:
        src = open(os.path.join(ROOT, f)).read()
        reg |= set(re.findall(r'\(\s*"([a-z0-9_]+)",\s*[a-z0-9_:]+\s*,?\s*\)', src))
    return reg


def self_test():
    """Each planted failure of a host-test row is reported."""
    import tempfile
    good = next(iter(HOST_COVERS.values()))
    assert host_problem(good) is None, host_problem(good)
    assert host_problem("host:kcore/tests/no_such_file.rs::x"), "a missing file was not caught"
    assert host_problem(good.rsplit("::", 1)[0] + "::no_such_test"), "a missing test was not caught"
    with tempfile.TemporaryDirectory() as d:
        open(os.path.join(d, "t.rs"), "w").write("fn helper() {}\n#[test]\nfn real() {}\n")
        assert host_problem("host:t.rs::real", d) is None
        assert host_problem("host:t.rs::helper", d), "a fn without #[test] was not caught"
    print("syscall_tests self-test: ok")
    return 0


def main():
    if "--self-test" in sys.argv:
        return self_test()
    bodies, reg, pairs = test_bodies(), registered_tests(), doc_pairs()
    if "--write" in sys.argv:
        rows = [(c, s, HOST_COVERS.get((c, s)) or best_test(bodies, reg, c, s) or "UNTESTED") for c, s in pairs]
        with open(TSV, "w") as f:
            f.write("# call\\tstatus\\ttest  (generated by scripts/syscall_tests.py --write; the check is scripts/syscall_tests.py)\n".replace("\\t", "\t"))
            for r in rows:
                f.write("\t".join(r) + "\n")
        print(f"{len(rows)} rows, {sum(1 for r in rows if r[2] == 'UNTESTED')} untested")
        return 0
    rows = {}
    for line in open(TSV):
        if line.startswith("#") or not line.strip():
            continue
        c, s, t = line.rstrip("\n").split("\t")
        rows[(c, s)] = t
    problems = []
    for c, s in pairs:
        if (c, s) not in rows:
            problems.append(f"syscall-tests.tsv: {c} {s} (an error SYSCALLS.md lists) has no row; run scripts/syscall_tests.py --write and look at the diff")
    for (c, s), t in rows.items():
        if (c, s) not in pairs:
            problems.append(f"syscall-tests.tsv: row {c} {s} is no longer an error SYSCALLS.md lists")
        elif (c, s) in HOST_COVERS and t != HOST_COVERS[(c, s)]:
            problems.append(f"syscall-tests.tsv: {c} {s} is covered by {HOST_COVERS[(c, s)]}, not {t}: regenerate")
        elif t.startswith("host:"):
            if (c, s) not in HOST_COVERS:
                problems.append(f"syscall-tests.tsv: {c} {s} names a host test but is not in HOST_COVERS")
            elif host_problem(t):
                problems.append(f"syscall-tests.tsv: {c} {s}: {host_problem(t)}")
        elif t == "UNTESTED":
            if best_test(bodies, reg, c, s):
                problems.append(f"syscall-tests.tsv: {c} {s} is marked UNTESTED but {best_test(bodies, reg, c, s)} covers it: regenerate")
        elif t not in reg:
            problems.append(f"syscall-tests.tsv: {c} {s} names {t}, which is not a registered test of the suite")
        elif not covers(bodies.get(t, ""), c, s):
            problems.append(f"syscall-tests.tsv: {t} does not call sys::{c} (or its `_in` form) and mention {s}")
    untested = sum(1 for t in rows.values() if t == "UNTESTED")
    if "--quiet" not in sys.argv:
        print(f"syscall errors: {len(pairs)} pairs, {len(pairs) - untested} with a test, {untested} untested (T-item: see work/)")
    for p in problems:
        print(p)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
