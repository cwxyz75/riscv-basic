//! QDEF1 follow-up: a start the machine had no memory for reaches the program as ENOMEM, and one that met a limit as EAGAIN, not as the EIO of
//! `UNAVAILABLE`. The launcher answers with the kernel's own status; the shell wraps it in a message (`launcher_refusal`) and answers the program
//! with `start_refusal_status(message)`, which libc's `status_errno` turns into an errno (`-5` and `-15` are ENOMEM there, the file `QUOTA` is EAGAIN).
use abi::status::Status;
use shell_core::{launcher_refusal, start_refusal_status};

#[test]
fn a_start_without_memory_is_answered_no_memory() {
    let m = launcher_refusal(Status::NoMemory.code());
    assert_eq!(start_refusal_status(&m), Status::NoMemory.code());
}

#[test]
fn a_jobs_memory_limit_is_enomem_like_a_machine_without_memory() {
    // (OD188: the kernel's Quota is ENOMEM to C; libc maps -5 and -15 alike)
    let m = launcher_refusal(Status::Quota.code());
    assert_eq!(start_refusal_status(&m), Status::NoMemory.code());
}

#[test]
fn a_limit_on_processes_is_answered_quota() {
    // (the launcher answers `file::status::QUOTA` for it: EAGAIN)
    let m = launcher_refusal(proto::file::status::QUOTA);
    assert_eq!(start_refusal_status(&m), proto::file::status::QUOTA);
}

#[test]
fn any_other_refusal_is_unavailable_and_old_messages_keep_their_answers() {
    let m = launcher_refusal(Status::BadHandle.code());
    assert_eq!(start_refusal_status(&m), proto::file::status::UNAVAILABLE);
    assert_eq!(
        start_refusal_status("quota (no room to watch the program)"),
        proto::file::status::QUOTA
    );
    assert_eq!(
        start_refusal_status("something else"),
        proto::file::status::UNAVAILABLE
    );
}

#[test]
fn a_refused_account_mint_says_what_it_met() {
    use shell_core::account_refusal_what as w;
    assert_eq!(w(proto::file::status::BAD_REQUEST), "bad account limits");
    assert_eq!(
        start_refusal_status(w(Status::NoMemory.code())),
        Status::NoMemory.code()
    );
    assert_eq!(
        start_refusal_status(w(proto::file::status::QUOTA)),
        proto::file::status::QUOTA
    );
}
