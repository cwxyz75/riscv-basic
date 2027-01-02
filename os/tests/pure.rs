use core::fmt::Write;
use os::pure::{c_string, port_string, ExitStatus, Fixed, EINVAL};

#[test]
fn a_c_string_ends_with_one_nul_and_refuses_an_inner_one() {
    assert_eq!(&c_string(b"/tmp/x").unwrap()[..], b"/tmp/x\0");
    assert_eq!(&c_string(b"").unwrap()[..], b"\0");
    assert_eq!(c_string(b"a\0b").err(), Some(EINVAL));
}

#[test]
fn a_port_is_its_decimal_digits() {
    assert_eq!(&port_string(0), b"0\0\0\0\0\0");
    assert_eq!(&port_string(80), b"80\0\0\0\0");
    assert_eq!(&port_string(65535), b"65535\0");
}

#[test]
fn a_wait_status_is_a_code_or_a_signal() {
    let exited = ExitStatus(7 << 8);
    assert_eq!(
        (exited.code(), exited.signal(), exited.success()),
        (Some(7), None, false)
    );
    assert!(ExitStatus(0).success());
    let killed = ExitStatus(9);
    assert_eq!((killed.code(), killed.signal()), (None, Some(9)));
    let stopped = ExitStatus((19 << 8) | 0x7f);
    assert_eq!((stopped.code(), stopped.signal()), (None, None));
}

#[test]
fn a_fixed_buffer_leaves_out_what_does_not_fit() {
    let mut f = Fixed::<8>::new();
    write!(f, "abc {}", 123456).unwrap();
    assert_eq!(f.as_bytes(), b"abc 1234");
}
