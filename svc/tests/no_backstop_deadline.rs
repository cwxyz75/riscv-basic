//! NR12 (OD420): the runtime stands in no timer for an event, and a call to a service on this machine has no deadline of rt's own. A grep-style check of the
//! sources (rt does not build on the host): the constants and loops that were here are gone, and the calls that replaced them pass no deadline.

const IO: &str = include_str!("../../rt/src/io.rs");
const NET: &str = include_str!("../../rt/src/net.rs");
const FS: &str = include_str!("../../rt/src/fs.rs");
const LAUNCH: &str = include_str!("../../rt/src/launch.rs");
const LIBC_FD: &str = include_str!("../../libc/src/fd.rs");
const SERVICE: &str = include_str!("../../rt/src/service.rs");

/// The source without its comment lines.
fn code(src: &str) -> String {
    src.lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn a_file_call_waits_for_a_slow_server_past_thirty_seconds() {
    // (the suite cannot afford a server that answers after 35 s of wall time: the absence of the deadline is checked here, and `a_server_reply_to_a_timed_out_call_is_counted_as_caller_gone`
    // shows a call's deadline is the one it is given)
    for (name, src) in [("fs.rs", FS), ("launch.rs", LAUNCH)] {
        let c = code(src);
        assert!(!c.contains("REPLY_TIMEOUT"), "{name} has REPLY_TIMEOUT");
        assert!(!c.contains("ANSWER_TIMEOUT"), "{name} has ANSWER_TIMEOUT");
        assert!(
            !c.contains("clock_get() +"),
            "{name} makes a deadline of its own"
        );
        assert!(!c.contains("30_000"), "{name} has a thirty-second bound");
    }
    // every call of the file client is made with no deadline: each `rpc::call(` and `rpc::resume(` passes `NO_DEADLINE` as its last argument
    let fs = code(FS);
    let mut calls = 0;
    for start in fs
        .match_indices("rpc::call(")
        .chain(fs.match_indices("rpc::resume("))
    {
        let rest = &fs[start.0..];
        let end = rest.find(");").expect("the call ends");
        assert!(
            rest[..end]
                .trim_end()
                .trim_end_matches(',')
                .ends_with("NO_DEADLINE"),
            "a call of fs.rs with a deadline: {}",
            &rest[..end]
        );
        calls += 1;
    }
    assert!(calls >= 2, "fs.rs makes its calls through rpc");
    assert!(code(LAUNCH).contains("u64::MAX"));
}

#[test]
fn a_write_refused_for_quota_or_memory_fails_at_once() {
    for (name, src) in [("io.rs", IO), ("net.rs", NET)] {
        let c = code(src);
        // (io.rs defines `nap` for programs that ask for one; nothing in it or in net.rs calls it)
        assert_eq!(
            c.matches("nap(").count(),
            usize::from(name == "io.rs"),
            "{name} naps"
        );
        assert!(!c.contains("nomem_since"), "{name} times a refusal");
    }
    // write_all returns the refusal itself (a socket write has no QUOTA refusal since SKT4: a refusal for the maker's limit is NoMemory or SHOULD_WAIT)
    let w = code(IO);
    assert!(!w.contains("Quota"), "a socket write has no QUOTA refusal");
    assert!(w.contains("Some(Status::NoMemory) => return Err(IoError::NoMemory)"));
}

#[test]
fn rt_net_has_no_default_deadline() {
    let c = code(NET);
    assert!(!c.contains("DEFAULT"), "a default deadline");
    assert!(
        !c.contains("clock_get() +") && !c.contains("clock_get().saturating_add"),
        "rt::net makes a deadline of its own"
    );
}

#[test]
fn a_stream_read_has_no_retry_cap() {
    // (the C library's read and write of a file go through the kernel's stream: a call waits for the pages a server owes it and is made again by the kernel, NR1; what
    // the library does is go on after a short count; that an interrupt is the caller's is the suite's `a_stream_read_makes_progress_over_a_capped_cache_and_returns_an_interrupt`)
    let c = code(LIBC_FD);
    for gone in ["PAGE_RETRIES", "MAX_TRIES", "let mut tries"] {
        assert!(!c.contains(gone), "fd.rs has `{gone}`");
    }
}

#[test]
fn the_service_runtime_has_no_refused_list_and_answers_a_refusal() {
    let c = code(SERVICE);
    for gone in [
        "refused_head",
        "refused_next",
        "retry_refused",
        "REFUSED_RETRY_TICKS",
    ] {
        assert!(!c.contains(gone), "service.rs still has `{gone}`");
    }
    assert!(c.contains("fn refused("), "the answer to a refused reply");
}
