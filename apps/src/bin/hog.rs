//! `hog`: takes memory until the job it runs in says no (S4.5). It prints how many MiB it holds
//! after each MiB, so the shell shows how far it got. The heap has no ceiling of its own (LLIM1): when the job
//! refuses more memory the heap cannot grow, the allocation fails (a null return, never a fault), and `hog` says
//! so and exits 7 (`[exit 7]`).
#![no_std]
#![no_main]

extern crate alloc;

#[path = "../common.rs"]
mod common;

use alloc::vec::Vec;

os::entry!(run);

fn run(_args: os::Args) -> i32 {
    let mut held: Vec<Vec<u8>> = Vec::new();
    loop {
        let mut chunk: Vec<u8> = Vec::new();
        if chunk.try_reserve_exact(1 << 20).is_err() {
            let line = alloc::format!("hog: refused at {} MiB\n", held.len());
            let _ = common::out(line.as_bytes());
            return 7;
        }
        // (filled, so every page is really committed)
        chunk.resize(1 << 20, 0xa5);
        held.push(chunk);
        let line = alloc::format!("hog: {} MiB\n", held.len());
        if let Err(c) = common::out(line.as_bytes()) {
            return c;
        }
    }
}
