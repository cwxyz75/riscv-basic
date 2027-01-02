//! Program start: read the startup message, set up `argv`, the environment and the standard
//! streams, run `main`.

use alloc::vec::Vec;
use core::ffi::{c_char, c_int};
use core::sync::atomic::Ordering;
use proto::startup::Role;

extern "C" {
    fn main(argc: c_int, argv: *mut *mut c_char) -> c_int;
}

static PROG_NAME: core::sync::atomic::AtomicPtr<c_char> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// The program's name (the last component of `argv[0]`), or `?`.
pub fn program_name() -> *const c_char {
    let p = PROG_NAME.load(core::sync::atomic::Ordering::Relaxed);
    if p.is_null() {
        c"?".as_ptr()
    } else {
        p
    }
}

/// A NUL-terminated copy of `s`, leaked (argv and environ live as long as the process).
fn leak_c_string(s: &[u8]) -> *mut c_char {
    let mut v: Vec<u8> = Vec::with_capacity(s.len() + 1);
    v.extend_from_slice(s);
    v.push(0);
    v.leak().as_mut_ptr() as *mut c_char
}

fn leak_array(items: &[falloc::FVec<u8>]) -> *mut *mut c_char {
    let mut v: Vec<*mut c_char> = items.iter().map(|s| leak_c_string(s)).collect();
    v.push(core::ptr::null_mut());
    v.leak().as_mut_ptr()
}

extern "C" fn call_main(arg: usize) -> c_int {
    // SAFETY: `arg` points to the `(argc, argv)` pair `run_main` keeps alive for the call.
    let (argc, argv) = unsafe { *(arg as *const (c_int, *mut *mut c_char)) };
    // SAFETY: `main` is the C program's entry point.
    unsafe { main(argc, argv) }
}

/// Start the C program: the exit status of `main`, after the `atexit` handlers have run (the
/// runtime's entry then exits with it).
pub fn run_main() -> i32 {
    // (first: the depth is in the thread's block, which this makes if the starter gave none)
    crate::thread::init_main_thread();
    // (the library's own start is an entry: it takes its locks)
    let entry = crate::sig::enter();
    let env = match rt::startup::read() {
        Ok(e) => e,
        Err(rt::startup::EnvError::NoMessage) => return rt::startup::EXIT_NO_STARTUP,
        Err(_) => return rt::startup::EXIT_BAD_STARTUP,
    };
    // (kept for as long as the process, as `argv` is: a Rust program asks it for its services, `crate::native::env`)
    let env: &'static rt::startup::Env = alloc::boxed::Box::leak(alloc::boxed::Box::new(env));
    crate::native::keep(env);
    let out = env.handle(Role::Stdout).unwrap_or(0);
    crate::fd::init_std(
        env.handle(Role::Stdin).unwrap_or(0),
        out,
        // no separate standard error: it shares standard output
        env.handle(Role::Stderr).unwrap_or(out),
        env.var(b"STDIN") == Some(&b"tty"[..]),
        env.var(b"STDOUT") == Some(&b"tty"[..]),
    );
    crate::spawn::init(env.handle(Role::ServiceSpawn).unwrap_or(0));
    crate::sig::init();
    crate::wallclock::init(
        env.handle(Role::Clock).unwrap_or(0),
        env.handle(Role::ClockStep).unwrap_or(0),
    );
    crate::socket::SVC.store(env.namespace(b"/svc").unwrap_or(0), Ordering::Relaxed);
    // the namespace table: every absolute prefix with its handle, and the cwd as a path (the `PWD` the parent set) plus handle
    let mut table = pathres::Table::default();
    for (prefix, i) in &env.startup.namespace {
        if let Some(&h) = env.handles.get(*i as usize) {
            if prefix.first() == Some(&b'/') {
                table.mounts.push((pathres::parse_abs(prefix), h));
            }
        }
    }
    table.cwd_handle = env.namespace(b".");
    table.cwd = env
        .var(b"PWD")
        .filter(|p| p.first() == Some(&b'/'))
        .map(pathres::parse_abs);
    crate::fd::set_table(table);
    if let Some(u) = env
        .var(b"UID")
        .and_then(|v| core::str::from_utf8(v).ok())
        .and_then(|v| v.parse::<u32>().ok())
    {
        crate::fd::DEFAULT_UID.store(u, Ordering::Relaxed);
    }
    if let Some(g) = env
        .var(b"GID")
        .and_then(|v| core::str::from_utf8(v).ok())
        .and_then(|v| v.parse::<u32>().ok())
    {
        crate::fd::DEFAULT_GID.store(g, Ordering::Relaxed);
    }
    // the descriptors the starting program gave (DSC2): read to the end of the bundle before `main`. They replace the standard streams the startup
    // message named, which a C starter's bundle repeats: descriptor 0 to 2 is what the starter had there, a dead end (below) if it had nothing. The working
    // directory the bundle names is the program's, not the startup message's `.`.
    let mut timers = crate::bundle::Timers::default();
    if let Some(b) = env.handle(Role::Descriptors) {
        crate::fd::clear_std();
        let cwd;
        (cwd, timers) = crate::bundle::receive(b);
        if cwd {
            if let Some(old) = env.namespace(b".") {
                rt::sys::handle_close(old);
            }
        }
    }
    // (OT1: a program never starts with descriptor 0, 1 or 2 empty)
    crate::fd::fill_dead_ends();
    // (after the bundle: what an `exec` kept, the mask and the ignored signals among it, is in place before the server hears of them and before
    // anything it kept for this program is delivered)
    crate::pids::init(env.handle(Role::Process).unwrap_or(0));
    timers.start();
    // (an `exec`'s program: its PID's children, before `main`)
    if crate::spawn::children_owed() {
        crate::reactor::list_children();
        crate::reactor::drain();
    }
    if let Some(v) = env.var(crate::fd::LIMITS_ENV.as_bytes()) {
        crate::fd::inherit_limits(v);
    }
    crate::file::init_std_buffering();
    let argv = leak_array(&env.startup.args);
    // (the program's name, for `error` and friends: the last component of `argv[0]`)
    // SAFETY: `argv` is a leaked array of `args.len()` strings followed by NULL.
    unsafe {
        {
            let a0 = *argv as *const c_char;
            if !a0.is_null() {
                let mut last = a0;
                let mut p = a0;
                while *p != 0 {
                    if *p == b'/' as c_char && *p.add(1) != 0 {
                        last = p.add(1);
                    }
                    p = p.add(1);
                }
                PROG_NAME.store(last as *mut c_char, core::sync::atomic::Ordering::Relaxed);
            }
        }
    }
    // SAFETY: single-threaded start-up; the array is leaked and NULL-terminated.
    unsafe {
        let shown: alloc::vec::Vec<&[u8]> = env
            .startup
            .env
            .iter()
            .map(|v| &v[..])
            .filter(|v| !crate::spawn::is_limits(v))
            .collect();
        crate::compat::env_init(shown.iter().map(|s| leak_c_string(s)).collect())
    };
    drop(entry);
    // main runs on the main stack the spawner made (8 MiB, grow-down: KLIM4)
    let code = call_main(&(env.startup.args.len() as c_int, argv) as *const _ as usize);
    crate::stdlib::run_atexit();
    let _entry = crate::sig::enter();
    crate::file::flush_all();
    code
}
