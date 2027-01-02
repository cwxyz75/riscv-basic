//! OF3 (T28, WR1): no service polls on a timer for its clients' WRITABLE. The services (memfsd, launcher, devmgr, blkd, and the rest on `rt::service`) hold a
//! reply a client has no room for and wait on the client's WRITABLE, which means room for a maximum-size message; the only timer in the runtime is the hold
//! timeout. A reply the kernel refuses for quota or memory is not held and not retried: the request is answered with that status (NR12, OD420). A grep-style
//! check of the sources.

const RUNTIME: &str = include_str!("../../rt/src/service.rs");
const SERVICES: &[(&str, &str)] = &[
    ("memfsd", include_str!("../../daemons/src/bin/memfsd.rs")),
    (
        "launcher",
        include_str!("../../daemons/src/bin/launcher.rs"),
    ),
    ("devmgr", include_str!("../../daemons/src/bin/devmgr.rs")),
    ("blkd", include_str!("../../daemons/src/bin/blkd.rs")),
    ("fsd", include_str!("../../daemons/src/bin/fsd.rs")),
    (
        "registryd",
        include_str!("../../daemons/src/bin/registryd.rs"),
    ),
    ("procd", include_str!("../../daemons/src/bin/procd.rs")),
    ("devd", include_str!("../../daemons/src/bin/devd.rs")),
    ("memd", include_str!("../../daemons/src/bin/memd.rs")),
    ("rngd", include_str!("../../daemons/src/bin/rngd.rs")),
    ("clockd", include_str!("../../daemons/src/bin/clockd.rs")),
    ("netd", include_str!("../../daemons/src/bin/netd.rs")),
];

/// What the polling runtime was made of: a constant for a poll period, and the calls that retried every held reply and said whether to wake on a timer.
const POLL_NAMES: &[&str] = &[
    "HOLD_POLL_TICKS",
    "poll_held",
    "any_held",
    // (NR12: the retry of a reply refused for quota or memory, on a timer)
    "REFUSED_RETRY_TICKS",
    "retry_refused",
    "refused_head",
    "next_retry",
];

#[test]
fn the_runtime_waits_on_writable_for_a_held_reply() {
    for n in POLL_NAMES {
        assert!(
            !RUNTIME.contains(n),
            "rt::service still has `{n}`: a timer poll for WRITABLE"
        );
    }
    // a held reply is bound for WRITABLE (and the client leaving), and the loop reacts to it
    assert!(
        RUNTIME.contains("signals::WRITABLE | signals::PEER_CLOSED"),
        "no WRITABLE binding for a held reply"
    );
    assert!(
        RUNTIME.contains("observed & signals::WRITABLE"),
        "the loop does not act on WRITABLE"
    );
    // the loop's only deadline for held replies is the hold timeout
    let deadline = RUNTIME
        .split("pub fn next_hold_deadline")
        .nth(1)
        .and_then(|t| t.split("\n    }\n").next())
        .expect("next_hold_deadline");
    assert!(
        deadline.contains("next_expiry(self.hold_timeout)") && !deadline.contains("retry"),
        "the loop wakes for a held reply only at its timeout"
    );
}

#[test]
fn no_service_polls_on_a_timer_for_writable() {
    for (name, src) in SERVICES {
        for n in POLL_NAMES {
            assert!(!src.contains(n), "{name} uses `{n}`");
        }
        // a service has no loop of its own around the runtime's held replies: it runs `rt::service::run`
        assert!(
            src.contains("service::run") || src.contains("rt::service"),
            "{name} does not use the runtime loop"
        );
        for (i, line) in src.lines().enumerate() {
            let l = line.trim_start();
            if l.starts_with("//") {
                continue;
            }
            assert!(
                !(l.contains("WRITABLE") && (l.contains("clock_get()") || l.contains("deadline"))),
                "{name}:{}: a wait for WRITABLE with a timer: {line}",
                i + 1
            );
        }
    }
}

/// DL1: the loader services answer at once. Neither the protocol's dispatch nor the boot image's service reads a clock or sleeps (the runtime's hold timeout,
/// for a client that does not read its reply, is every service's).
#[test]
fn the_loader_services_wait_for_no_time() {
    for (name, source) in [
        ("proto::ldsvc", include_str!("../../proto/src/ldsvc.rs")),
        ("rt::ldsvc", include_str!("../../rt/src/ldsvc.rs")),
    ] {
        for word in ["clock_get", "clock_ns", "sleep", "next_deadline"] {
            assert!(!source.contains(word), "{name} has `{word}`");
        }
    }
}
