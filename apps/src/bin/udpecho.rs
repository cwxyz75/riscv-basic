//! `udpecho PORT`: bind a UDP port and send every datagram back to its sender (S8, NET-SPEC 7.6). Runs until killed. Prints
//! `udpecho: listening on PORT` once it is bound (the host-side test waits for it).
#![no_std]
#![no_main]

extern crate alloc;

#[path = "../common.rs"]
mod common;

use alloc::format;
use alloc::vec;

os::entry!(run);

const EACCES: i32 = 13;
const ENETDOWN: i32 = 100;

fn run(args: os::Args) -> i32 {
    let Some(port) = args
        .get(1)
        .and_then(|a| core::str::from_utf8(a).ok())
        .and_then(|a| a.parse::<u16>().ok())
    else {
        let _ = common::complain(args, b"", "usage: udpecho PORT");
        return 2;
    };
    let udp = match os::UdpSocket::bind(port) {
        Ok(u) => u,
        Err(e) => {
            // (no network in the view, or no privileged name for a low port: the service could not be reached)
            let (what, code) = if matches!(e.0, EACCES | ENETDOWN) {
                (format!("cannot reach the network service: {e}"), 4)
            } else {
                (format!("cannot bind port {port}: {e}"), 5)
            };
            let _ = common::complain(args, b"", &what);
            return code;
        }
    };
    let _ = common::out(format!("udpecho: listening on {port}\n").as_bytes());
    // (the largest datagram)
    let mut buf = vec![0u8; 65536];
    loop {
        match udp.recv_from(&mut buf, 1000) {
            Ok(Some((n, from))) => {
                let _ = udp.send_to(&buf[..n], from);
            }
            Ok(None) => {}
            Err(_) => return 6, // the stack went away: exit, the shell or the test starts us again
        }
    }
}
