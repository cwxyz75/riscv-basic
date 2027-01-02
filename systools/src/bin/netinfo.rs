//! `netinfo`: what the network stack says about itself (the `Info` call), one line.
#![no_std]
#![no_main]

extern crate alloc;

#[path = "../tool.rs"]
mod tool;

use alloc::format;
use rt::fs::Fs;
use rt::net::Net;
use rt::sys;

tool::entry!(run);

fn run(args: os::Args) -> i32 {
    let Some(svc) = tool::svc() else {
        tool::complain(args, "no /svc");
        return 3;
    };
    let mut fs = Fs::new(svc);
    let net = match Net::connect(&mut fs, b"net") {
        Ok(n) => n,
        Err(e) => {
            tool::complain(args, &format!("cannot reach the network service: {e:?}"));
            return 4;
        }
    };
    match net.info(sys::clock_get() + 5000) {
        Ok(i) => {
            let ip = |a: [u8; 4]| format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3]);
            let line = format!(
                "netinfo: addr={} mask={} gateway={} dns={} mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} mtu={} link={} configured={}\n",
                ip(i.addr), ip(i.mask), ip(i.gateway), ip(i.dns), i.mac[0], i.mac[1], i.mac[2], i.mac[3], i.mac[4], i.mac[5], i.mtu, i.link, i.configured
            );
            let _ = tool::out(line.as_bytes());
            0
        }
        Err(e) => {
            tool::complain(args, &format!("Info failed: {e:?}"));
            5
        }
    }
}
