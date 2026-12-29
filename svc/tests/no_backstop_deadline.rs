//! NR12 (OD420): the runtime stands in no timer for an event, and a call to a service on this machine has no deadline of rt's own. A grep-style check of the
//! sources (rt does not build on the host): the constants and loops that were here are gone, and the calls that replaced them pass no deadline.

const IO: &str = include_str!("../../rt/src/io.rs");
const NET: &str = include_str!("../../rt/src/net.rs");
const FS: &str = include_str!("../../rt/src/fs.rs");
const LAUNCH: &str = include_str!("../../rt/src/launch.rs");
const RPC: &str = include_str!("../../rt/src/rpc.rs");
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
    // every call of the file client is made with no deadline. fs.rs calls through `rpc::call`, `rpc::call_whole` (a signal never ends it, SGN2) and
    // `rpc::resume`, the first two also chosen by value into a local `call`: each invocation of any of them passes `NO_DEADLINE` as its last argument
    let fs = code(FS);
    let invocations = [
        "rpc::call(",
        "rpc::call_whole(",
        "rpc::resume(",
        " call(self.ch",
    ];
    for how in invocations {
        for (at, _) in fs.match_indices(how) {
            let rest = &fs[at..];
            let end = rest.find(");").expect("the call ends");
            assert!(
                rest[..end]
                    .trim_end()
                    .trim_end_matches(',')
                    .ends_with("NO_DEADLINE"),
                "a call of fs.rs with a deadline: {}",
                &rest[..end]
            );
        }
    }
    assert!(
        fs.contains("const NO_DEADLINE: u64 = u64::MAX;"),
        "NO_DEADLINE is no deadline"
    );
    // the request and the wait for a kept one are both there to have been looked at
    assert!(fs.contains(" call(self.ch"), "fs.rs sends its requests");
    assert!(
        fs.contains("rpc::resume("),
        "fs.rs waits for a kept call again"
    );
    // a function named by value is only ever chosen into that `call`, and nothing goes round rpc
    let chosen =
        "let call = if matches!(op,file::op::MAKE_ROOM|file::op::UNLOCK|file::op::LOCK_CANCEL){rpc::call_whole}else{rpc::call};";
    let squeeze = |s: &str| s.split_whitespace().collect::<String>();
    let mut left = squeeze(&fs).replace(",)", ")");
    assert!(
        left.contains(&squeeze(chosen)),
        "how fs.rs chooses its call"
    );
    left = left.replace(&squeeze(chosen), "");
    for how in ["rpc::call", "rpc::call_whole"] {
        for (at, _) in left.match_indices(how) {
            let after = &left[at + how.len()..];
            assert!(
                after.starts_with('(') || after.starts_with("_whole") || after.starts_with("Error"),
                "{how} passed on by value"
            );
        }
    }
    assert!(
        !fs.contains("channel_call"),
        "fs.rs calls the kernel itself"
    );
    // and rpc hands the deadline it is given to the kernel: it reads no clock (the C library's `Blocking` hook is given none)
    assert!(!code(RPC).contains("clock_get()"), "rpc.rs reads the clock");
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
