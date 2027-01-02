//! `waitkid`: the program `ctest children` starts two hundred of (LSC5), which the suite serves as the child its C program asks for. It is on `rt`'s start because
//! two hundred of them live at once: a program on the C library's start has some 26 private pages of image alone, this one about 9. It takes `children <mode>
//! <code>` and speaks over the streams its startup message gives; the C side is `child_main` in `libc/tests/c/children.c`.
#![no_std]
#![no_main]

extern crate alloc;

#[no_mangle]
pub fn app_main() -> i32 {
    let Ok(env) = rt::startup::read() else {
        return 0;
    };
    let args = env.startup.args.get(1..).unwrap_or(&[]);
    if args.first().map(|a| a.as_slice()) != Some(b"children") {
        return 0;
    }
    let (Some(stdin), Some(stdout)) = (
        env.handle(proto::startup::Role::Stdin),
        env.handle(proto::startup::Role::Stdout),
    ) else {
        return 3;
    };
    let mode = args.get(1).map_or(&b""[..], |a| a.as_slice());
    let code: i32 = args
        .get(2)
        .and_then(|a| core::str::from_utf8(a).ok())
        .and_then(|a| a.parse().ok())
        .unwrap_or(0);
    let mut c = [0u8; 1];
    if mode == b"echo" {
        while let Ok(1) = rt::io::read(stdin, &mut c) {
            if rt::io::write_all(stdout, &c).is_err() {
                return 125;
            }
        }
        return 0;
    }
    let want = usize::from(mode.starts_with(b"exit"));
    match rt::io::read(stdin, &mut c) {
        Ok(n) if n == want => code,
        _ => 124,
    }
}
