//! `bomb`: tries to make more processes and threads than its job allows (S4.5) and says what
//! happened. Its job allows 256 processes (OD247), so the first is made and the rest are made until one is refused (in a session, by the limit
//! of all the session's programs together, 16 processes, which is reached before the program's own 256 objects); it may run 128 threads in
//! all (its handle table gives out first: 31 thread handles).
#![no_std]
#![no_main]

extern crate alloc;

#[path = "../prog.rs"]
mod prog;

use alloc::format;
use alloc::vec::Vec;
use rt::sys;

extern "C" fn idle(_: usize) -> ! {
    loop {
        core::hint::spin_loop();
    }
}

#[no_mangle]
pub fn app_main() -> i32 {
    let p = match prog::start() {
        Ok(p) => p,
        Err(c) => return c,
    };
    let r = sys::process_create();
    if let Err(c) = p.out(format!("bomb: process_create: {}\n", r.status).as_bytes()) {
        return c;
    }
    // more of them, until one is refused (an unstarted process holds nothing but its slot; the handles are closed before the thread test)
    let mut made: Vec<u64> = Vec::new();
    if r.status == 0 {
        made.push(r.a1 as u64);
    }
    let mut refused = 0;
    for _ in 0..300 {
        let c = sys::process_create();
        if c.status != 0 {
            refused = c.status;
            break;
        }
        made.push(c.a1 as u64);
    }
    for h in made {
        sys::handle_close(h);
    }
    let line = if refused != 0 {
        format!("bomb: more processes: refused with {refused}\n")
    } else {
        "bomb: more processes: not refused\n".into()
    };
    if let Err(c) = p.out(line.as_bytes()) {
        return c;
    }
    // threads on stacks from the heap, until one is refused
    let me = sys::process_self().a1 as u64;
    let mut stacks: Vec<Vec<u8>> = Vec::new();
    let mut started = 0;
    let mut last = 0;
    for _ in 0..200 {
        let mut stack = alloc::vec![0u8; 8192];
        let top = (stack.as_mut_ptr() as u64 + 8192) & !15;
        let t = sys::thread_on_stack(me, idle as *const () as usize as u64, top, 0);
        stacks.push(stack);
        if t.status == 0 {
            started += 1;
        } else {
            last = t.status;
            break;
        }
    }
    match p.out(format!("bomb: threads: {started} then {last}\n").as_bytes()) {
        Ok(()) => 0,
        Err(c) => c,
    }
}
