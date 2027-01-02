//! The dynamic loader (DL1). `libos.so` is a dynamic program's interpreter: its starter maps and relocates it as any static PIE and hands it the program
//! in `Role::ProgramImage` and a loader service in `Role::LoaderService` (`docs/reference/LIBOS-ABI.md`, "The loader"). This maps the program and its
//! libraries, relocates them (every binding at load), makes their RELRO read-only for good, lays out their static TLS, leaves the table of them to
//! `dlopen` (`dl.rs`) and enters the program. What is done to one module is `map.rs`'s.
//!
//! It runs on the process's one thread, before any of the program's code. A load that fails ends the process with `rt::EXIT_LOAD_FAILED`; what was
//! mapped goes with it.

use core::ffi::{c_char, c_int};
use core::fmt::Write as _;
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

use dynload::{relocate, static_tls, LoadOrder, Loaded, Module, Relative};
use falloc::{FVec, NoMemory};
use proto::startup::Role;
use rt::{println, sys};

use crate::dl::{self, Rec};
use crate::map::{self, check, Mapped, Owned, Relro, Why, NOT_MAPPED, PRELOADED};

/// The load that failed, and of which module.
type Failed = (&'static [u8], Why);

fn at<T, E: Into<Why>>(name: &'static [u8], r: Result<T, E>) -> Result<T, Failed> {
    r.map_err(|e| (name, e.into()))
}

/// A copy of `bytes` for the life of the process.
fn keep(bytes: &[u8]) -> Result<&'static [u8], NoMemory> {
    Ok(FVec::try_from_slice(bytes)?.leak())
}

/// What is kept of a module once its `Object` is in the search list.
struct Kept {
    name: &'static [u8],
    base: u64,
    layout: dynload::Layout,
    /// Its `DT_NEEDED`, by index in the search list.
    deps: FVec<usize>,
}

/// Map and prepare the program in `image` and its libraries; the address to enter it at.
fn load(image: u64, service: Option<u64>, name: &'static [u8]) -> Result<u64, Failed> {
    let me = Owned(at(name, check(sys::process_self(), "the process"))?.a1 as u64);
    let len = at(name, check(sys::bytes_held(image), "the program's image"))?.a1 as u64;
    let mut relro: FVec<Relro> = FVec::new();
    let program = at(name, map::map_module(me.0, image, 0, len, &mut relro))?;

    // The closure of DT_NEEDED, breadth-first.
    let mut order = at(name, LoadOrder::new(program.object.needed(), &PRELOADED))?;
    let mut modules: FVec<Mapped> = FVec::new();
    let mut names: FVec<&'static [u8]> = FVec::new();
    at(name, modules.try_push(program))?;
    at(name, names.try_push(name))?;
    while let Some(wanted) = order.next() {
        let (h, offset, len) = at(wanted, map::ask(service, wanted))?;
        let m = at(wanted, map::map_module(me.0, h.0, offset, len, &mut relro))?;
        match at(wanted, order.loaded(m.object.soname(), m.object.needed()))? {
            Loaded::New => {
                at(wanted, modules.try_push(m))?;
                at(wanted, names.try_push(wanted))?;
            }
            Loaded::Library(_) | Loaded::Preloaded => {
                map::unmap(me.0, m.base, &m.layout, &mut relro)
            }
        }
    }
    let init_order = at(name, order.init_order())?;

    // The modules in search order: the program, its libraries, this library and the system library.
    extern "C" {
        static __ehdr_start: u8;
    }
    let own = [
        (core::ptr::addr_of!(__ehdr_start) as u64, PRELOADED[0]),
        (rt::library::base() as u64, PRELOADED[1]),
    ];
    let mut there = FVec::new();
    for (base, name) in own {
        let (object, found, end) = at(name, map::preloaded(base))?;
        at(name, there.try_push((base, object, found, end, name)))?;
    }
    let slots = at(
        name,
        static_tls(
            modules
                .iter()
                .map(|m| m.layout.headers.tls.map(|(module, _)| module))
                .chain(
                    there
                        .iter()
                        .map(|(_, _, h, ..)| h.tls.map(|(module, _)| module)),
                ),
        ),
    )?
    .slots;
    let loaded = modules.len();
    let mut all: FVec<Module<'static>> = FVec::new();
    let mut kept: FVec<Kept> = FVec::new();
    let mut tls: FVec<(kshared::tls::Module, u64)> = FVec::new();
    let mut init: FVec<usize> = FVec::new();
    let mut fini: FVec<usize> = FVec::new();
    let mut turns: FVec<(usize, usize)> = FVec::new();
    let entry = {
        let program = at(name, modules.first().ok_or(NOT_MAPPED))?;
        if !program
            .layout
            .piece_at(program.entry, 2)
            .is_some_and(|p| p.exec)
        {
            return Err((
                name,
                Why::Bad(dynload::Error::Malformed("an entry outside the code")),
            ));
        }
        program.base.wrapping_add(program.entry)
    };
    // (every `DT_NEEDED` by index, for `dlsym` by handle: `libos.so` and `libsys.so` are the last two)
    let mut deps: FVec<FVec<usize>> = FVec::new();
    for (m, module) in modules.iter().zip(names.iter()) {
        let mut mine = FVec::new();
        for &need in m.object.needed() {
            let index = PRELOADED
                .iter()
                .position(|&p| p == need)
                .map(|i| loaded + i)
                .or_else(|| order.index(need));
            if let Some(index) = index {
                at(module, mine.try_push(index))?;
            }
        }
        at(module, deps.try_push(mine))?;
    }
    for (i, (m, module)) in modules.iter().zip(names.iter()).enumerate() {
        let slot = slots.get(i).copied().flatten();
        if let (Some(_), Some((t, vaddr))) = (slot, m.layout.headers.tls) {
            if m.layout.piece_at(vaddr, t.filesz as u64).is_none() {
                return Err((module, NOT_MAPPED));
            }
            at(module, tls.try_push((t, m.base.wrapping_add(vaddr))))?;
        }
    }
    let parts = IntoIterator::into_iter(modules)
        .zip(IntoIterator::into_iter(names))
        .zip(IntoIterator::into_iter(deps));
    for (i, ((m, module), deps)) in parts.enumerate() {
        let tls = slots.get(i).copied().flatten();
        at(
            module,
            all.try_push(Module {
                object: m.object,
                base: m.base,
                tls,
            }),
        )?;
        at(
            module,
            kept.try_push(Kept {
                name: module,
                base: m.base,
                layout: m.layout,
                deps,
            }),
        )?;
    }
    // (the two that are there already, their extents kept beside)
    let mut ends: FVec<(u64, &'static [u8])> = FVec::new();
    for (j, (base, object, _, end, module)) in IntoIterator::into_iter(there).enumerate() {
        let tls = slots.get(loaded + j).copied().flatten();
        at(name, all.try_push(Module { object, base, tls }))?;
        at(name, ends.try_push((end, module)))?;
    }

    // Every binding, at load. (This library was relocated by the spawner, and the system library by the kernel: neither is written.)
    for (i, k) in kept.iter().enumerate() {
        let mut words = map::Writable {
            layout: &k.layout,
            base: k.base,
        };
        at(k.name, relocate(&all, i, &mut words, Relative::Apply))?;
    }
    at(name, map::seal(me.0, &mut relro))?;

    if !tls.is_empty() {
        // SAFETY: this is the process's one thread and none of the program's code has run; each image is the module's initial block, mapped and
        // relocated, for the life of the process; this is the one call.
        let adopted = unsafe {
            rt::tls::adopt_static(
                tls.iter()
                    .map(|&(module, at)| (module, at as usize as *const u8)),
            )
        };
        at(name, adopted)?;
    }

    // The program's preinit array, then each module's init array after those of what it needs; the fini arrays in the reverse order.
    let view =
        |i: usize| -> Option<(&Module<'static>, &Kept)> { Some((all.get(i)?, kept.get(i)?)) };
    if let Some((m, k)) = view(0) {
        at(
            k.name,
            map::functions(&k.layout, m.base, m.object.preinit_array(), &mut init),
        )?;
        at(k.name, turns.try_push((init.len(), 0)))?;
    }
    for &i in init_order.iter() {
        let (m, k) = at(name, view(i).ok_or(NOT_MAPPED))?;
        at(
            k.name,
            map::functions(&k.layout, m.base, m.object.init_array(), &mut init),
        )?;
        at(
            k.name,
            map::functions(&k.layout, m.base, m.object.fini_array(), &mut fini),
        )?;
        at(k.name, turns.try_push((init.len(), fini.len())))?;
    }
    // SAFETY: each word is a relocated entry of an init or fini array of a module that stays mapped; the start has not run.
    unsafe { oslibc::set_module_arrays(init.leak(), fini.leak(), turns.leak()) };

    // The table `dlopen` works on, and the names `##TRACE` says.
    let mut recs: FVec<Rec> = at(name, FVec::try_with_capacity(all.len()))?;
    let mut traced: FVec<rt::trace::Traced> = at(name, FVec::try_with_capacity(kept.len()))?;
    let ends = IntoIterator::into_iter(ends);
    let mut kept = IntoIterator::into_iter(kept);
    let mut ends = ends;
    for (i, module) in IntoIterator::into_iter(all).enumerate() {
        let (called, path, lo, hi, gaps, deps) = match kept.next() {
            Some(k) => {
                let lo = k.base.wrapping_add(k.layout.start);
                let hi = k.base.wrapping_add(k.layout.end);
                at(
                    k.name,
                    traced.try_push(rt::trace::Traced::new(rt::trace::Module {
                        base: k.base as usize,
                        end: hi as usize,
                        // (the name is in the program's copy or the needer's strings: both stay)
                        name: k.name,
                    })),
                )?;
                // (the program is asked for by no name)
                let called: &[u8] = if i == 0 { b"" } else { k.name };
                let gaps = at(k.name, map::gaps(&k.layout, k.base))?;
                (called, k.name, lo, hi, gaps, k.deps)
            }
            None => {
                let (end, n) = at(name, ends.next().ok_or(NOT_MAPPED))?;
                (
                    n,
                    n,
                    module.base,
                    module.base.wrapping_add(end),
                    FVec::new(),
                    FVec::new(),
                )
            }
        };
        let soname = module.object.soname().unwrap_or(&[]);
        let soname = at(name, FVec::try_from_slice(soname))?;
        let mut rec = Rec::new(
            at(name, FVec::try_from_slice(called))?,
            soname,
            at(name, dl::c_name(path))?,
            (lo, hi),
            module,
            deps,
            oslibc::Unit::started(),
        );
        rec.gaps = gaps;
        at(name, recs.try_push(rec))?;
    }
    at(name, dl::start(service, recs).ok_or(NoMemory))?;
    for t in traced.leak() {
        rt::trace::add_module(t);
    }
    Ok(entry)
}

/// The text a program that could not be loaded writes to its error stream.
static SAY: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());
static SAY_LEN: AtomicUsize = AtomicUsize::new(0);

/// The `main` of a program whose load failed: it says why, where the program's own errors would go, and ends.
extern "C" fn say(_: c_int, _: *mut *mut c_char, _: *mut *mut c_char) -> c_int {
    extern "C" {
        fn write(fd: c_int, buf: *const u8, len: usize) -> isize;
    }
    // SAFETY: `fail` stored the text and its length, in a frame that stays.
    unsafe {
        write(
            2,
            SAY.load(Ordering::Relaxed),
            SAY_LEN.load(Ordering::Relaxed),
        )
    };
    sys::exit(rt::EXIT_LOAD_FAILED)
}

/// The longest of a program's name that a failed load's message carries.
const NAME_SAID: usize = 255;

/// End a load that failed: a `##LOAD` line on the debug output, and for any reason but memory the same on the program's standard error, if the library
/// can be started to write it.
fn fail(program: &[u8], env: rt::startup::Env, (module, why): Failed) -> ! {
    let mut reason = rt::Buf::<400>::new();
    map::reason(&mut reason, module, &why);
    let reason = map::text(reason.as_bytes());
    println!("##LOAD {reason}");
    let mut line = rt::Buf::<700>::new();
    let program = map::text(program.get(..NAME_SAID).unwrap_or(program));
    let _ = writeln!(line, "{program}: cannot load: {reason}");
    let said = line.as_bytes();
    if !matches!(why, Why::NoMemory) {
        SAY.store(said.as_ptr().cast_mut(), Ordering::Relaxed);
        SAY_LEN.store(said.len(), Ordering::Relaxed);
        rt::startup::hold(env);
        extern "C" {
            fn __libos_start_main(
                main: extern "C" fn(c_int, *mut *mut c_char, *mut *mut c_char) -> c_int,
            ) -> !;
        }
        // SAFETY: the library's start, with a `main` of the shape it calls.
        unsafe { __libos_start_main(say) }
    }
    sys::exit(rt::EXIT_LOAD_FAILED)
}

/// Load the program this process was started for and enter it; the exit status of a start that cannot be used.
pub fn run() -> i32 {
    let mut env = match rt::startup::read() {
        Ok(env) => env,
        Err(rt::startup::EnvError::NoMessage) => return rt::startup::EXIT_NO_STARTUP,
        Err(_) => return rt::startup::EXIT_BAD_STARTUP,
    };
    let Some(image) = env.handle(Role::ProgramImage) else {
        return rt::startup::EXIT_BAD_STARTUP;
    };
    let service = env.handle(Role::LoaderService);
    let first = env.startup.args.first().map_or(&b""[..], |a| &a[..]);
    let base = first.rsplit(|&c| c == b'/').next().unwrap_or(first);
    let Ok(name) = keep(if base.is_empty() { b"program" } else { base }) else {
        println!("##LOAD program: no memory");
        return rt::EXIT_LOAD_FAILED;
    };
    match load(image, service, name) {
        Ok(entry) => {
            // (the image is mapped: its handle is spent. The loader service's stays, for `dlopen`, DL7)
            sys::handle_close(image);
            for h in env.handles.iter_mut().filter(|h| **h == image) {
                *h = 0;
            }
            rt::startup::hold(env);
            // SAFETY: the entry of the program, in its code (checked), mapped and relocated: `crt1`'s or `os::entry!`'s, which takes nothing and
            // does not return.
            let enter: extern "C" fn() -> ! = unsafe { core::mem::transmute(entry as usize) };
            enter()
        }
        Err(why) => fail(name, env, why),
    }
}
