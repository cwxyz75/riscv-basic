//! `fork`'s errno for a refused memory call (NR13): a shortage of the job's quota is EAGAIN (POSIX's resource limit), a shortage of memory is
//! ENOMEM, and no other status is ever EAGAIN.

use abi::status::Status;
use mapcore::fork::mem_errno;

const EAGAIN: i32 = 11;
const ENOMEM: i32 = 12;
const EINVAL: i32 = 22;

#[test]
fn the_table() {
    assert_eq!(mem_errno(Status::Quota as i32), EAGAIN);
    assert_eq!(mem_errno(Status::NoMemory as i32), ENOMEM);
    // (a LARGE VMO's SNAPSHOT, and a size no VMO can have: the fork has no memory for them)
    assert_eq!(mem_errno(Status::NotSupported as i32), ENOMEM);
    assert_eq!(mem_errno(Status::TooBig as i32), ENOMEM);
    assert_eq!(mem_errno(Status::AccessDenied as i32), 13);
    assert_eq!(mem_errno(Status::Interrupted as i32), 4);
    for s in [
        Status::InvalidArgs,
        Status::BadHandle,
        Status::WrongType,
        Status::BadState,
        Status::ShouldWait,
        Status::PeerClosed,
        Status::TimedOut,
    ] {
        assert_eq!(mem_errno(s as i32), EINVAL, "{s:?}");
    }
}

#[test]
fn nothing_but_quota_is_eagain() {
    for code in -64..=64 {
        let e = mem_errno(code);
        assert_eq!(e == EAGAIN, code == Status::Quota as i32, "status {code}");
    }
}
