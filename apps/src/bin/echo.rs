//! `echo args...`: the arguments joined by one space, and a newline.
#![no_std]
#![no_main]

extern crate alloc;

#[path = "../common.rs"]
mod common;
use alloc::vec::Vec;

os::entry!(run);

fn run(args: os::Args) -> i32 {
    let mut line: Vec<u8> = Vec::new();
    for (i, a) in common::operands(args).iter().enumerate() {
        if i > 0 {
            line.push(b' ');
        }
        line.extend_from_slice(a);
    }
    line.push(b'\n');
    match common::out(&line) {
        Ok(()) => 0,
        Err(c) => c,
    }
}
