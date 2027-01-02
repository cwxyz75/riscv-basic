//! `nproc`: the number of processors, counted from `/proc/cpuinfo` (UV6).
#![no_std]
#![no_main]

extern crate alloc;

#[path = "../common.rs"]
mod common;

os::entry!(run);

fn run(args: os::Args) -> i32 {
    let Ok(data) = common::read_file(b"/proc/cpuinfo") else {
        return match common::complain(args, b"/proc/cpuinfo", "not found") {
            Ok(()) => 1,
            Err(c) => c,
        };
    };
    let n = data
        .split(|&b| b == b'\n')
        .filter(|l| l.starts_with(b"processor"))
        .count();
    match common::out(alloc::format!("{n}\n").as_bytes()) {
        Ok(()) => 0,
        Err(c) => c,
    }
}
