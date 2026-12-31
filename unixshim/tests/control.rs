//! The control messages of `SCM_RIGHTS` (`struct cmsghdr`): what a `sendmsg` carries ([`parse_control`], Linux's `__scm_send`) and what a `recvmsg` gives ([`plan_control`], [`write_control`], Linux's
//! `scm_detach_fds`). The rule of where a stream's rights are is `tests/stream_rights.rs`'s.
use unixshim::errno::*;
use unixshim::rights::*;

fn cmsg(level: i32, kind: i32, data: &[u8]) -> Vec<u8> {
    let mut v = ((CMSG_HDR + data.len()) as u64).to_ne_bytes().to_vec();
    v.extend_from_slice(&level.to_ne_bytes());
    v.extend_from_slice(&kind.to_ne_bytes());
    v.extend_from_slice(data);
    while !v.len().is_multiple_of(8) {
        v.push(0);
    }
    v
}

fn ints(v: &[i32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_ne_bytes()).collect()
}

#[test]
fn control_messages_are_read_as_linux_reads_them() {
    assert_eq!(parse_control(&[]), Ok(vec![]));
    assert_eq!(
        parse_control(&cmsg(SOL_SOCKET, SCM_RIGHTS, &ints(&[3, 4, 5]))),
        Ok(vec![3, 4, 5])
    );
    // two messages add up
    let mut two = cmsg(SOL_SOCKET, SCM_RIGHTS, &ints(&[1]));
    two.extend(cmsg(SOL_SOCKET, SCM_RIGHTS, &ints(&[2, 9])));
    assert_eq!(parse_control(&two), Ok(vec![1, 2, 9]));
    // another level is skipped, a socket-level message that is not rights is refused
    assert_eq!(parse_control(&cmsg(0, 1, &ints(&[1]))), Ok(vec![]));
    // (credentials carry no descriptor; a `struct ucred` of the wrong size is refused: SGN7)
    let creds = cmsg(SOL_SOCKET, SCM_CREDENTIALS, &ints(&[7, 8, 9]));
    assert_eq!(parse_control(&creds), Ok(vec![]));
    assert_eq!(control_creds(&creds), Some([7, 8, 9]));
    assert_eq!(
        parse_control(&cmsg(SOL_SOCKET, SCM_CREDENTIALS, &[0; 8])),
        Err(EINVAL)
    );
    let mut out = [0u8; 40];
    assert_eq!(write_creds(&mut out, [7, 8, 9]), (32, false));
    assert_eq!(control_creds(&out[..32]), Some([7, 8, 9]));
    assert_eq!(write_creds(&mut out[..27], [7, 8, 9]), (0, true));
    assert_eq!(parse_control(&cmsg(SOL_SOCKET, 77, &[])), Err(EINVAL));
    // a length that is short, long or odd
    let mut bad = cmsg(SOL_SOCKET, SCM_RIGHTS, &ints(&[1]));
    bad[..8].copy_from_slice(&8u64.to_ne_bytes());
    assert_eq!(parse_control(&bad), Err(EINVAL));
    let mut bad = cmsg(SOL_SOCKET, SCM_RIGHTS, &ints(&[1]));
    bad[..8].copy_from_slice(&99u64.to_ne_bytes());
    assert_eq!(parse_control(&bad), Err(EINVAL));
    assert_eq!(
        parse_control(&cmsg(SOL_SOCKET, SCM_RIGHTS, &[1, 2, 3])),
        Err(EINVAL)
    );
    // 253 is the most
    let many: Vec<i32> = (0..253).collect();
    assert_eq!(
        parse_control(&cmsg(SOL_SOCKET, SCM_RIGHTS, &ints(&many)))
            .unwrap()
            .len(),
        253
    );
    let many: Vec<i32> = (0..254).collect();
    assert_eq!(
        parse_control(&cmsg(SOL_SOCKET, SCM_RIGHTS, &ints(&many))),
        Err(EINVAL)
    );
}

#[test]
fn a_receive_installs_as_many_as_the_buffer_holds() {
    let p = plan_control(CMSG_HDR + 12, 3);
    assert_eq!((p.fit, p.truncated), (3, false));
    assert_eq!(p.used, 28);
    let p = plan_control(CMSG_HDR + 8, 3);
    assert_eq!((p.fit, p.truncated, p.used), (2, true, 24));
    // no room for one
    assert_eq!(
        plan_control(CMSG_HDR, 1),
        ControlPlan {
            fit: 0,
            used: 0,
            truncated: true
        }
    );
    assert_eq!(
        plan_control(0, 1),
        ControlPlan {
            fit: 0,
            used: 0,
            truncated: true
        }
    );
    assert_eq!(
        plan_control(100, 0),
        ControlPlan {
            fit: 0,
            used: 0,
            truncated: false
        }
    );
    // the message written is the one parsed
    let mut buf = [0xffu8; 40];
    write_control(&mut buf, &[7, 8, 9]);
    assert_eq!(parse_control(&buf[..32]), Ok(vec![7, 8, 9]));
    assert_eq!(&buf[28..32], &[0; 4]);
}
