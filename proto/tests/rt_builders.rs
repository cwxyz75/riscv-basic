//! FA5: the pure builders `rt` runs, host-tested under the N-th-allocation-failure sweep (`failalloc`), since `rt` itself builds only for the user target: the
//! header-only reply of a refusal (`proto::frame`, what `rt::service::Core` writes when the kernel refuses a reply) and the startup message with one more role
//! (`proto::startup::with_role_handle`, what `rt::spawn` makes to hand on the debug resource, HD4). Each answers `NoMemory` or the same bytes as the run
//! that made them all, and a refusal leaves nothing behind (no handle made, nothing to close).
use abi::status::Status;
use failalloc::sweep_eq;
use falloc::{FVec, NoMemory};
use proto::frame::{Frame, FRAME_MAX};
use proto::startup::{with_required_role, with_role_handle, Role, RoleRefused, Startup};

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

const FRAMES: [Frame; 9] = [
    Frame::File,
    Frame::Short,
    Frame::Blk,
    Frame::Devmgr,
    Frame::Net,
    Frame::Random,
    Frame::Memd,
    Frame::Launch,
    Frame::Clock,
];

#[test]
fn a_refusal_frame_is_all_or_nothing_for_every_protocol() {
    for frame in FRAMES {
        for why in [Status::Quota, Status::NoMemory] {
            let mut arr = [0u8; FRAME_MAX];
            let n = frame.encode(77, why, &mut arr);
            let want = arr[..n].to_vec();
            assert!(n >= 8, "{frame:?}: txid and status at least");
            assert_eq!(
                want[..4],
                77u32.to_le_bytes(),
                "{frame:?}: begins with the txid"
            );
            // the sweep: the one allocation of the owned form fails or the bytes are the array's
            let s = sweep_eq(
                || (),
                |_| {
                    let v = frame.refusal(77, why)?;
                    assert_eq!(&v[..], &want[..], "{frame:?} {why:?}");
                    Ok::<(), NoMemory>(())
                },
                |_| (),
            );
            assert!(s.points > 0 && s.refusals > 0, "{frame:?}: {s:?}");
        }
    }
}

/// A startup message with inline strings, a namespace entry and one handle named by it.
fn inline_msg() -> (FVec<u8>, [u64; 1]) {
    let mut s = Startup::of(&[b"prog", b"arg"], &[(Role::ServiceLaunch, 0)]).unwrap();
    s.push_env(b"A=1").unwrap();
    (s.encode_with_handles(1).unwrap().inline().unwrap(), [10])
}

#[test]
fn a_startup_message_with_a_role_added_is_all_or_nothing() {
    let (msg, hs) = inline_msg();
    // the success run: a handle is made once, last, and named by the new role
    let mut made = 0;
    let (bytes, handles) = with_role_handle(&msg, &hs, Role::Debug, || {
        made += 1;
        Some(99)
    })
    .unwrap();
    assert_eq!(made, 1);
    assert_eq!(&handles[..], &[10, 99]);
    let head = Startup::decode_head(&bytes, 2).unwrap();
    assert_eq!(
        head.handle_of(Role::Debug),
        Some(1),
        "the new role names the new handle"
    );
    assert_eq!(head.handle_of(Role::ServiceLaunch), Some(0));

    // the sweep: a refusal means the handle was never made (nothing to close), and success is the same message
    let mut leaked = 0;
    let s = sweep_eq(
        || (),
        |_| {
            let mut mine = 0;
            let r = with_role_handle(&msg, &hs, Role::Debug, || {
                mine += 1;
                Some(99)
            });
            match &r {
                Ok((b, h)) => {
                    assert_eq!((&b[..], &h[..]), (&bytes[..], &handles[..]));
                    assert_eq!(mine, 1);
                }
                Err(_) => {
                    // (a refusal before the handle was made leaves none: one the runtime would have to close)
                    leaked += mine;
                }
            }
            r.map(|_| ())
        },
        |_| (),
    );
    assert!(s.points > 3 && s.refusals > 0, "{s:?}");
    assert_eq!(
        leaked, 0,
        "a handle was made and then a refusal left it behind"
    );
}

#[test]
fn a_message_that_cannot_be_extended_is_copied_as_it_is() {
    let (msg, hs) = inline_msg();
    // the role is already there: plain copies, and no handle is made
    let (b, h) =
        with_role_handle(&msg, &hs, Role::ServiceLaunch, || panic!("made a handle")).unwrap();
    assert_eq!((&b[..], &h[..]), (&msg[..], &hs[..]));
    // a message that does not decode: plain copies
    let (b, h) = with_role_handle(b"junk", &hs, Role::Debug, || panic!("made a handle")).unwrap();
    assert_eq!((&b[..], &h[..]), (&b"junk"[..], &hs[..]));
    // no handle to give: plain copies
    let (b, h) = with_role_handle(&msg, &hs, Role::Debug, || None).unwrap();
    assert_eq!((&b[..], &h[..]), (&msg[..], &hs[..]));
    // and each of those under the sweep
    let s = sweep_eq(
        || (),
        |_| with_role_handle(&msg, &hs, Role::ServiceLaunch, || None).map(|_| ()),
        |_| (),
    );
    assert!(s.refusals > 0, "{s:?}");
}

#[test]
fn a_required_role_that_cannot_be_added_is_a_refusal() {
    let (msg, hs) = inline_msg();
    let clock =
        |m: &[u8], h: &[u64], made: Option<u64>| with_required_role(m, h, Role::Clock, || made);
    assert_eq!(clock(&msg, &hs, Some(99)).unwrap().1.len(), hs.len() + 1);
    assert_eq!(clock(&msg, &hs, None).err(), Some(RoleRefused::NoHandle));
    // no handle slot left
    let full: Vec<u64> = (1..=proto::startup::MAX_HANDLES as u64).collect();
    let names: Vec<Vec<u8>> = (0..full.len() - 1)
        .map(|n| format!("/d{n}").into_bytes())
        .collect();
    let dirs: Vec<(&[u8], u32)> = names
        .iter()
        .enumerate()
        .map(|(n, d)| (&d[..], n as u32))
        .collect();
    let m = Startup::with(
        &[b"p"],
        &[],
        &dirs,
        &[(Role::ServiceLaunch, full.len() as u32 - 1)],
    )
    .unwrap()
    .encode_inline()
    .unwrap();
    assert_eq!(clock(&m, &full, Some(99)).err(), Some(RoleRefused::NoRoom));
    // already named, and a message that does not decode: given back
    assert!(with_required_role(&msg, &hs, Role::ServiceLaunch, || panic!("made a handle")).is_ok());
    assert!(clock(b"junk", &hs, Some(99)).is_ok());
}

#[test]
fn a_split_startup_message_with_a_role_added_is_all_or_nothing() {
    // strings over the inline limit travel in a VMO: the head alone is the message, and the strings' handle is the last of the message's
    let big = vec![b'x'; proto::startup::INLINE_STRINGS + 10];
    let s = Startup::of(&[&big[..]], &[(Role::ServiceLaunch, 0)]).unwrap();
    let (head, hs) = match s.encode_with_handles(1).unwrap() {
        proto::startup::Encoded::Split { head, .. } => (head, [10u64, 11]),
        proto::startup::Encoded::Inline(_) => panic!("expected a split message"),
    };
    let (b, h) = with_role_handle(&head, &hs, Role::Debug, || Some(99)).unwrap();
    assert_eq!(&h[..], &[10, 11, 99]);
    assert_eq!(
        Startup::decode_head(&b, 3).unwrap().handle_of(Role::Debug),
        Some(2)
    );
    let mut leaked = 0;
    let st = sweep_eq(
        || (),
        |_| {
            let mut mine = 0;
            let r = with_role_handle(&head, &hs, Role::Debug, || {
                mine += 1;
                Some(99)
            });
            if r.is_err() {
                leaked += mine;
            }
            r.map(|_| ())
        },
        |_| (),
    );
    assert!(st.refusals > 0 && leaked == 0, "{st:?} {leaked}");
}
