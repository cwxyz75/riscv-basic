//! `ipchog`: queues channel messages, then socket data, then makes events, each until its job's quotas say no (S4.5c),
//! and reports how far it got. It has no limit of its own (OD406): in a session the profile's quota says no. A queued message is
//! charged as IPC bytes; a socket's data is pages of its maker's kernel bytes (OD429), so each limit has its own fill.
#![no_std]
#![no_main]

extern crate alloc;

#[path = "../prog.rs"]
mod prog;

use alloc::format;
use rt::sys;

#[no_mangle]
pub fn app_main() -> i32 {
    let p = match prog::start() {
        Ok(p) => p,
        Err(c) => return c,
    };
    let block = [3u8; 1024];
    // (the messages stay queued while the sockets fill: neither is read. Large ones, so that what each is charged beyond its bytes is little)
    let message = [3u8; 4096];
    let mut sent = 0usize;
    'post: loop {
        let pair = sys::channel_create();
        if pair.status != 0 {
            break;
        }
        let mut any = false;
        loop {
            let w = sys::channel_write(
                pair.a1 as u64,
                message.as_ptr(),
                message.len(),
                core::ptr::null(),
                0,
            );
            if w.status != 0 {
                // (a full queue takes the next channel; a channel that takes nothing is the job's limit)
                if any {
                    break;
                }
                break 'post;
            }
            sent += message.len();
            any = true;
        }
    }
    if let Err(c) = p.out(format!("ipchog: queued {} KiB in messages\n", sent / 1024).as_bytes()) {
        return c;
    }
    let mut queued = 0usize;
    'fill: loop {
        let pair = sys::socket_create();
        if pair.status != 0 {
            break;
        }
        for _ in 0..32 {
            let w = sys::socket_write(pair.a1 as u64, block.as_ptr(), block.len());
            if w.status != 0 {
                break 'fill;
            }
            queued += w.a1;
        }
    }
    if let Err(c) = p.out(format!("ipchog: queued {} KiB in sockets\n", queued / 1024).as_bytes()) {
        return c;
    }
    let mut events = 0;
    while sys::event_create().status == 0 {
        events += 1;
    }
    match p.out(format!("ipchog: made {} events\n", events).as_bytes()) {
        Ok(()) => 0,
        Err(c) => c,
    }
}
