//! Program start: read the startup message and the descriptor bundle, set up `argv`, the environment and the descriptor table, run `main`.

use alloc::vec::Vec;
use core::ffi::{c_char, c_int};
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use proto::startup::Role;

/// A program's `main`, as the exported start takes it.
/// A `main` that takes fewer arguments ignores the rest.
pub type Main =
    unsafe extern "C" fn(argc: c_int, argv: *mut *mut c_char, envp: *mut *mut c_char) -> c_int;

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

// ---- the init and fini arrays of a dynamic program (DL1) ----

/// A function of an init array: given what `main` is, as glibc gives it (one that takes nothing ignores the rest).
type Init = extern "C" fn(c_int, *mut *mut c_char, *mut *mut c_char);

/// The functions of the init arrays and of the fini arrays, each list in the order its module's initialisation puts it: the fini list is run from
/// its end. Set by the loader before the start; none in a static program.
static INIT: AtomicPtr<usize> = AtomicPtr::new(core::ptr::null_mut());
static FINI: AtomicPtr<usize> = AtomicPtr::new(core::ptr::null_mut());
/// A module's turn: where its init functions end in `INIT`, and its fini functions in `FINI`.
static TURNS: AtomicPtr<(usize, usize)> = AtomicPtr::new(core::ptr::null_mut());
static TURN_COUNT: AtomicUsize = AtomicUsize::new(0);
/// The fini functions not yet run.
static FINI_LEFT: AtomicUsize = AtomicUsize::new(0);

/// Give the start the dynamic program's arrays: the start runs `init` in order once the library is set up, before `main`, and `exit` runs what of
/// `fini` belongs to a module whose turn has come, from its end, after the `atexit` handlers. `turns` is the modules in their order of
/// initialisation, each with the end of its functions in `init` and in `fini`.
///
/// # Safety
/// Every word of both is the address of a function of the program or of a library of it, relocated, which stays; the caller is the loader, before
/// the start.
pub unsafe fn set_module_arrays(
    init: &'static [usize],
    fini: &'static [usize],
    turns: &'static [(usize, usize)],
) {
    INIT.store(init.as_ptr().cast_mut(), Ordering::Release);
    FINI.store(fini.as_ptr().cast_mut(), Ordering::Release);
    TURNS.store(turns.as_ptr().cast_mut(), Ordering::Release);
    TURN_COUNT.store(turns.len(), Ordering::Release);
}

fn run_init(argc: c_int, argv: *mut *mut c_char) {
    let mut i = 0;
    for turn in 0..TURN_COUNT.load(Ordering::Acquire) {
        // SAFETY: `set_module_arrays` was given this many turns, which stay.
        let (init_end, fini_end) = unsafe { *TURNS.load(Ordering::Acquire).add(turn) };
        // (from here on an `exit` runs this module's fini functions, as glibc does: also one that its own constructor calls)
        FINI_LEFT.store(fini_end, Ordering::Release);
        while i < init_end {
            // SAFETY: a turn ends within `init`, whose words are addresses of functions, which stay.
            let f: Init = unsafe { core::mem::transmute(*INIT.load(Ordering::Acquire).add(i)) };
            // SAFETY: the environment is set up.
            f(argc, argv, unsafe { crate::stdlib::ENVIRON });
            i += 1;
        }
    }
}

/// What the program's constructors are given, also those of a module `dlopen` loads later.
static ARGC: AtomicUsize = AtomicUsize::new(0);
static ARGV: AtomicPtr<*mut c_char> = AtomicPtr::new(core::ptr::null_mut());

/// # Safety
/// `f` is the address of a function of an init array.
pub(crate) unsafe fn run_constructor(f: usize) {
    // SAFETY: as said.
    let f: Init = unsafe { core::mem::transmute(f) };
    // SAFETY: the environment was set up by the start.
    f(
        ARGC.load(Ordering::Relaxed) as c_int,
        ARGV.load(Ordering::Relaxed),
        unsafe { crate::stdlib::ENVIRON },
    );
}

/// The fini arrays, each function once: one that calls `exit` goes on with the ones not yet run. What `dlopen` loaded goes first (it came later).
pub(crate) fn run_fini() {
    loop {
        if crate::dlfcn::run_one_fini() {
            continue;
        }
        let left = FINI_LEFT.load(Ordering::Acquire);
        let Some(i) = left.checked_sub(1) else {
            return;
        };
        if FINI_LEFT
            .compare_exchange(left, i, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            continue;
        }
        // SAFETY: `set_module_arrays` was given the address of a function at every index below the count, which stay.
        let f: extern "C" fn() =
            unsafe { core::mem::transmute(*FINI.load(Ordering::Acquire).add(i)) };
        crate::sig::callback(f);
    }
}

/// The one start of a program on the library (DL6): set the process up from its startup message and descriptor bundle, run `main`, and `exit` with what it
/// answered. A dynamic program's `_start` (C's `crt1`, the `os` crate's) jumps here. A second call ends the process.
///
/// # Safety
/// Called by the program's entry, with its `main`, before the program uses the C library. (`rt`'s entry and the loader have run: what of the startup
/// message they read, they leave with `rt::startup::hold`.)
#[no_mangle]
pub unsafe extern "C" fn __libos_start_main(main: Main) -> ! {
    // SAFETY: as this function's contract says.
    rt::sys::exit(unsafe { start(main) })
}

/// [`__libos_start_main`] for a program whose `main` is linked beside the library: answers the exit status, which the runtime's entry exits with.
pub fn run_main() -> i32 {
    extern "C" {
        fn main(argc: c_int, argv: *mut *mut c_char, envp: *mut *mut c_char) -> c_int;
    }
    // SAFETY: `main` is the C program's entry point, and this is the program's start.
    unsafe { start(main) }
}

/// # Safety
/// As [`__libos_start_main`].
unsafe fn start(main: Main) -> i32 {
    // (the message arrives once: a second start would wait for it without end)
    static STARTED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    if STARTED.swap(true, Ordering::Relaxed) {
        return rt::startup::EXIT_BAD_STARTUP;
    }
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
    crate::spawn::init(env.handle(Role::ServiceSpawn).unwrap_or(0));
    if !crate::sig::init() {
        return rt::startup::EXIT_BAD_STARTUP;
    }
    crate::wallclock::init(
        env.handle(Role::Clock).unwrap_or(0),
        env.handle(Role::ClockStep).unwrap_or(0),
    );
    crate::socket::SVC.store(env.namespace(b"/svc").unwrap_or(0), Ordering::Relaxed);
    // the namespace table: every absolute prefix with its handle. The working directory is not in it: it is the bundle's record, read below, and a program without
    // one has none (a relative path is ENOENT). `PWD` is an ordinary variable that says its path and carries nothing.
    let mut table = pathres::Table::default();
    for (prefix, i) in &env.startup.namespace {
        if let Some(&h) = env.handles.get(*i as usize) {
            table.mounts.push((pathres::parse_abs(prefix), h));
        }
    }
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
    // the descriptors the starting program gave (DSC2): read to the end of the bundle before `main`. They are the whole table, standard streams included:
    // what the starter had nothing at is a dead end (below) at 0 to 2. The working directory is here too, as its record.
    let mut timers = crate::bundle::Timers::default();
    if let Some(b) = env.handle(Role::Descriptors) {
        timers = crate::bundle::receive(b);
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
    crate::file::set_std_buffering();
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
    // (DL1: the constructors of a dynamic program and its libraries: the library is set up, and they are the program's own code as `main` is)
    ARGC.store(env.startup.args.len(), Ordering::Relaxed);
    ARGV.store(argv, Ordering::Relaxed);
    run_init(env.startup.args.len() as c_int, argv);
    // main runs on the main stack the spawner made (8 MiB, grow-down: KLIM4)
    // SAFETY: `argv` is the array above, `environ` the one `env_init` made, and `main` the program's.
    let code = unsafe {
        main(
            env.startup.args.len() as c_int,
            argv,
            crate::stdlib::ENVIRON,
        )
    };
    // (a return from `main` is `exit` with its answer)
    crate::stdlib::exit(code)
}
