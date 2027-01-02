//! `waitkid`: the program `ctest children` starts two hundred of (LSC5), which the suite serves as the child its C program asks for. It is on `rt`'s start because
//! two hundred of them live at once: on the C library's start it has 24 writable pages of image to this one's 10, and at 256 MiB the 180th start of the 200 was
//! refused for want of memory (measured at OT6). It takes `children <mode>
//! <code>` and speaks over descriptors 0 and 1 of the bundle its starter gave (OT5); the C side is `child_main` in `libc/tests/c/children.c`.
#![no_std]
#![no_main]

extern crate alloc;

use proto::startup::Role;

/// Descriptors 0 and 1, from the bundle on `channel`: a pipe's end each, `None` where the starter gave none. Every record is accepted, and what it holds is
/// kept until the program ends, as a program holds what it inherited. `None` for the whole: the bundle could not be read.
fn streams(channel: u64) -> Option<[Option<u64>; 2]> {
    // (the starter's three descriptors and its working directory: under 300 bytes and 7 handles. Small, so that reading them costs no page of stack: two
    // hundred of these live at once)
    let mut bytes = [0u8; 512];
    let mut handles = [0u64; 16];
    let mut decoder = fdbundle::Decoder::new();
    let mut std = [None; 2];
    loop {
        let r = rt::sys::channel_read(
            channel,
            bytes.as_mut_ptr(),
            bytes.len(),
            handles.as_mut_ptr(),
            handles.len(),
        );
        if r.status == rt::abi::status::Status::PeerClosed.code() {
            // (the end of the bundle: its writer closed its end before this program ran)
            rt::sys::handle_close(channel);
            return Some(std);
        }
        if r.status != 0 {
            return None;
        }
        decoder.message(
            &bytes[..r.a1],
            &handles[..r.a2],
            &mut |e| {
                if let fdbundle::Body::Pipe { .. } = e.body {
                    for n in e.numbers.iter() {
                        if let Some(slot) = std.get_mut(n as usize) {
                            *slot = e.handles.first().copied();
                        }
                    }
                }
                Ok(())
            },
            &mut |h| {
                rt::sys::handle_close(h);
            },
        );
    }
}

#[no_mangle]
pub fn app_main() -> i32 {
    let Ok(env) = rt::startup::read() else {
        return 0;
    };
    let args = env.startup.args.get(1..).unwrap_or(&[]);
    if args.first().map(|a| a.as_slice()) != Some(b"children") {
        return 0;
    }
    let Some([Some(stdin), stdout]) = env.handle(Role::Descriptors).and_then(streams) else {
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
            let Some(stdout) = stdout else {
                return 125;
            };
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
