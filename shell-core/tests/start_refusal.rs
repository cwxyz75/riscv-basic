//! QDEF1 follow-up: a start the machine had no memory for reaches the program as ENOMEM, and one that met a limit as EAGAIN, not as the EIO of
//! `UNAVAILABLE`. Whoever refuses (the launcher, a file server, the shell's own calls) gives a status; `refusal_status` says what the asking program
//! is answered, and libc's `status_errno` turns it into an errno (-5 and -15 are ENOMEM there, the file `QUOTA` is EAGAIN, the rest EIO).
use abi::status::Status;
use shell_core::{account_refusal_ends_start, out_of_room, refusal_status, refusal_text};

#[test]
fn a_start_without_memory_is_answered_no_memory() {
    assert_eq!(
        refusal_status(Status::NoMemory.code()),
        Status::NoMemory.code()
    );
}

#[test]
fn a_jobs_memory_limit_is_enomem_like_a_machine_without_memory() {
    // (OD188: the kernel's Quota is ENOMEM to C; libc maps -5 and -15 alike)
    assert_eq!(
        refusal_status(Status::Quota.code()),
        Status::NoMemory.code()
    );
}

#[test]
fn a_limit_on_processes_or_an_account_is_answered_quota() {
    assert_eq!(
        refusal_status(proto::file::status::QUOTA),
        proto::file::status::QUOTA
    );
}

#[test]
fn everything_else_is_unavailable_whoever_refused() {
    // (L1: a mint that timed out is the same from the launcher and from the shell's own mint)
    for s in [
        Status::BadHandle.code(),
        Status::TimedOut.code(),
        proto::file::status::BAD_REQUEST,
        proto::file::status::NOT_FOUND,
    ] {
        assert_eq!(
            refusal_status(s),
            proto::file::status::UNAVAILABLE,
            "status {s}"
        );
    }
    assert!(account_refusal_ends_start(Status::TimedOut.code()));
    // (a job at its memory limit cannot make a channel for the account: the start ends, the mount is not dropped)
    assert!(account_refusal_ends_start(Status::Quota.code()));
}

#[test]
fn out_of_room_is_memory_or_a_limit() {
    for s in [
        Status::NoMemory.code(),
        Status::Quota.code(),
        proto::file::status::QUOTA,
    ] {
        assert!(out_of_room(s), "{s}");
    }
    for s in [
        Status::TimedOut.code(),
        Status::BadHandle.code(),
        proto::file::status::NOT_FOUND,
    ] {
        assert!(!out_of_room(s), "{s}");
    }
}

#[test]
fn the_words_say_what_was_met() {
    assert!(
        refusal_text("the working directory", Status::NoMemory.code())
            .to_string()
            .starts_with("no memory: the working directory")
    );
    assert!(refusal_text("a mount", proto::file::status::QUOTA)
        .to_string()
        .starts_with("quota: a mount"));
    assert!(refusal_text("a mount", Status::TimedOut.code())
        .to_string()
        .starts_with("could not start: a mount"));
}
