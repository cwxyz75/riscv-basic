//! `bomb`: tries to make more processes and threads than its job allows (S4.5) and says what
//! happened. A program has no limit of its own (OD406): the first process is made and the rest are made until one is refused (in a session, by the
//! limit of all the session's programs together, the profile's `processes`), and so are threads (by the session's kernel bytes, which a thread's stack and
//! records are charged to). The threads wait, so that a bomb of them costs memory and not time.
#![no_std]
#![no_main]

extern crate alloc;

#[path = "../prog.rs"]
mod prog;

use alloc::format;
use alloc::vec::Vec;
use rt::sys;

/// An event nobody signals: what each thread waits on (a thread that cannot make an event of its own, at the quota, still sleeps).
static NEVER: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

extern "C" fn idle(_: usize) -> ! {
    loop {
        let e = NEVER.load(core::sync::atomic::Ordering::Relaxed);
        if e == 0 {
            // (no event could be made: sleep in long naps, never spin)
            rt::io::nap(1000);
            continue;
        }
        sys::object_wait(e, rt::abi::signals::USER_MASK, u64::MAX);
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
    let e = sys::event_create();
    if e.status == 0 {
        NEVER.store(e.a1 as u64, core::sync::atomic::Ordering::Relaxed);
    }
    // threads on stacks from the heap, until one is refused (a quota, whichever the session's comes first: no count of threads limits them)
    let me = sys::process_self().a1 as u64;
    let mut stacks: Vec<Vec<u8>> = Vec::new();
    let mut started = 0;
    let mut last = 0;
    // (no event to wait on: no thread, which would only spin)
    let rounds = if e.status == 0 { 100_000 } else { 0 };
    if rounds == 0 {
        last = e.status;
    }
    for _ in 0..rounds {
        let mut stack: Vec<u8> = Vec::new();
        if stack.try_reserve_exact(8192).is_err() {
            last = -2;
            break;
        }
        stack.resize(8192, 0);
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
