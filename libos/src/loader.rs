//! The dynamic loader (DL1). `libos.so` is a dynamic program's interpreter: its starter maps and relocates it as any static PIE and hands it the program
//! in `Role::ProgramImage` and a loader service in `Role::LoaderService` (`docs/reference/LIBOS-ABI.md`, "The loader"). This maps the program and its
//! libraries, relocates them (every binding at load), makes their RELRO read-only for good, lays out their static TLS and enters the program. What is
//! to be written is `dynload`'s; every system call is here.
//!
//! It runs on the process's one thread, before any of the program's code. A load that fails ends the process with `rt::EXIT_LOAD_FAILED`; what was
//! mapped goes with it.

use core::ffi::{c_char, c_int};
use core::fmt::Write as _;
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

use dynload::{
    ehdr, headers, layout, loads, relocate, static_tls, Array, Layout, LoadOrder, Loaded, Module,
    Object, Relative, Segment, Source, Words, EHDR,
};
use falloc::{FVec, NoMemory};
use proto::ldsvc::{self, status, Request};
use proto::startup::Role;
use rt::abi::map_flags;
use rt::abi::rights::{Rights, VmoRights};
use rt::abi::status::Status;
use rt::aread::{Reader, Sink};
use rt::{println, sys};

const PAGE: u64 = 4096;
/// `process_map`'s permission bits.
const R: u64 = 1;
const W: u64 = 2;
const X: u64 = 4;
/// What is preloaded: this library, and the system library the kernel mapped. Never asked of the service.
const PRELOADED: [&[u8]; 2] = [b"libos.so", b"libsys.so"];

/// Why a load failed.
enum Why {
    NoMemory,
    NotFound,
    /// What `dynload` refused.
    Bad(dynload::Error<'static>),
    /// A system call, and the status it answered.
    Call(&'static str, i32),
}

impl From<NoMemory> for Why {
    fn from(_: NoMemory) -> Why {
        Why::NoMemory
    }
}

impl From<dynload::Error<'static>> for Why {
    fn from(e: dynload::Error<'static>) -> Why {
        match e {
            dynload::Error::NoMemory => Why::NoMemory,
            e => Why::Bad(e),
        }
    }
}

/// The status of a call that failed: a refusal for memory or quota is [`Why::NoMemory`].
fn refused(what: &'static str, status: i32) -> Why {
    if status == Status::NoMemory.code() || status == Status::Quota.code() {
        Why::NoMemory
    } else {
        Why::Call(what, status)
    }
}

/// The call's answer, or why not.
fn check(r: rt::Ret, what: &'static str) -> Result<rt::Ret, Why> {
    if r.status == 0 {
        Ok(r)
    } else {
        Err(refused(what, r.status))
    }
}

/// A handle closed on the way out, whichever way.
struct Owned(u64);

impl Drop for Owned {
    fn drop(&mut self) {
        sys::handle_close(self.0);
    }
}

/// A module that is mapped: where link address 0 is, its layout and what it says. The mappings stay for the life of the process.
struct Mapped {
    name: &'static [u8],
    base: u64,
    layout: Layout,
    entry: u64,
    object: Object<'static>,
}

/// `len` bytes of the image in `vmo` from `at`, by read requests (a File has no `vmo_read`, STR20), into `sink`.
fn read_into(vmo: u64, at: u64, len: u64, sink: Sink) -> Result<Reader, Why> {
    let mut reader =
        Reader::start(vmo, at, len, 0, sink).map_err(|s| refused("reading an image", s))?;
    loop {
        if let Some(h) = reader.handle() {
            check(
                sys::object_wait(h, rt::abi::signals::READABLE, u64::MAX),
                "waiting for a read",
            )?;
        }
        if let core::task::Poll::Ready(r) = reader.advance().poll {
            return r
                .map(|()| reader)
                .map_err(|s| refused("reading an image", s));
        }
    }
}

fn read(vmo: u64, at: u64, len: u64) -> Result<FVec<u8>, Why> {
    let sink = Sink::to_vec(len).map_err(|_| Why::NoMemory)?;
    let bytes = read_into(vmo, at, len, sink)?.take();
    if bytes.len() as u64 != len {
        return Err(Why::Bad(dynload::Error::Malformed("the image is short")));
    }
    Ok(bytes)
}

/// The `len` bytes at `addr` of this process.
///
/// # Safety
/// They are mapped readable and are not written while the slice lives.
unsafe fn memory(addr: u64, len: u64) -> &'static [u8] {
    // SAFETY: the caller's.
    unsafe { core::slice::from_raw_parts(addr as usize as *const u8, len as usize) }
}

const NOT_MAPPED: Why = Why::Bad(dynload::Error::Malformed(
    "a table outside the loaded segments",
));

/// Map the module that is the `len` bytes of `vmo` from `offset` into this process and read its dynamic section.
fn map_module(
    me: u64,
    name: &'static [u8],
    vmo: u64,
    offset: u64,
    len: u64,
) -> Result<Mapped, Why> {
    offset
        .checked_add(len)
        .ok_or(dynload::Error::Malformed("the image's extent"))?;
    let head_len = len.min(PAGE);
    let head = read(vmo, offset, head_len)?;
    let header = ehdr(&head)?;
    let bytes = header.phdr_bytes() as u64;
    let end = header
        .phoff
        .checked_add(bytes)
        .filter(|&e| e <= len)
        .ok_or(dynload::Error::Malformed("the program header table"))?;
    let far;
    let phdrs = if end <= head_len {
        head.get(header.phoff as usize..end as usize)
            .ok_or(NOT_MAPPED)?
    } else {
        far = read(vmo, offset + header.phoff, bytes)?;
        &far[..]
    };
    let layout = layout(phdrs, len)?;

    // The memory that is copied, made and filled before any address space is set aside: nothing may allocate between the reservation and the maps.
    let mut fills: FVec<Option<Owned>> = FVec::try_with_capacity(layout.pieces.len())?;
    for piece in layout.pieces.iter() {
        let fill = match piece.source {
            Source::Image { .. } => None,
            Source::Fill { .. } if piece.exec => {
                return Err(Why::Bad(dynload::Error::Unsupported(
                    "code that is not whole pages of the image",
                )))
            }
            Source::Fill {
                lead,
                offset: from,
                len: n,
            } => {
                let v = check(sys::vmo_create(piece.pages), "a segment's memory")?;
                let made = Owned(v.a1 as u64);
                if n != 0 {
                    let sink = Sink::ToVmo {
                        vmo: made.0,
                        at: lead,
                    };
                    read_into(vmo, offset + from, n, sink)?;
                }
                Some(made)
            }
        };
        fills.try_push(fill)?;
    }

    let span = layout.end - layout.start;
    let at = rt::spawn::reserve(me, span, 0).map_err(|s| refused("address space", s))?;
    let base = at.wrapping_sub(layout.start);
    check(sys::process_unmap_range(me, at, span), "address space")?;
    for (piece, fill) in layout.pieces.iter().zip(fills.iter_mut()) {
        let addr = base.wrapping_add(piece.vaddr);
        let n = piece.bytes();
        let exec = if piece.exec { X } else { 0 };
        match (piece.source, fill.as_mut()) {
            (Source::Image { offset: from }, _) => {
                // (the image's own pages, by a handle that can do what the mapping does and no more: the mapping's ceiling is its rights)
                let mut rights = Rights::READ.0 | VmoRights::MAP.bits();
                if piece.exec {
                    rights |= VmoRights::EXECUTE.bits();
                }
                let d = check(sys::handle_duplicate(vmo, rights), "an image's handle")?;
                let h = Owned(d.a1 as u64);
                let flags = R | exec | map_flags::MAY_WAIT;
                check(
                    sys::process_map(me, h.0, addr, offset + from, n, flags),
                    "mapping an image",
                )?;
            }
            (Source::Fill { .. }, Some(made)) => {
                if piece.write {
                    check(
                        sys::process_map(me, made.0, addr, 0, n, R | W),
                        "mapping data",
                    )?;
                } else {
                    narrow(made)?;
                    check(sys::process_map(me, made.0, addr, 0, n, R), "mapping data")?;
                }
            }
            (Source::Fill { .. }, None) => return Err(NOT_MAPPED),
        }
    }
    // (the handle of RELRO's memory is kept to map it again; of the rest, none is left)
    for (piece, fill) in layout.pieces.iter().zip(fills.iter_mut()) {
        if !piece.relro {
            *fill = None;
        }
    }

    // The tables `dynload` reads are in what is never written.
    let mut segments: FVec<Segment<'static>> = FVec::try_with_capacity(layout.pieces.len())?;
    for piece in layout.pieces.iter().filter(|p| !p.write) {
        // SAFETY: mapped above, readable; nothing writes a piece that is not writable.
        let bytes = unsafe { memory(base.wrapping_add(piece.vaddr), piece.bytes()) };
        segments.try_push(Segment {
            vaddr: piece.vaddr,
            bytes,
        })?;
    }
    let (dynamic, dynamic_len) = layout
        .headers
        .dynamic
        .ok_or(dynload::Error::Malformed("no dynamic section"))?;
    if layout.piece_at(dynamic, dynamic_len).is_none() {
        return Err(NOT_MAPPED);
    }
    // SAFETY: inside a mapped piece (checked); `parse` copies what it wants of it, and nothing writes it until the relocations, after.
    let dynamic = unsafe { memory(base.wrapping_add(dynamic), dynamic_len) };
    let object = Object::parse(&segments, dynamic)?;

    // RELRO is narrowed and mapped again once the module is relocated: its handles stay until then.
    for (piece, fill) in layout.pieces.iter().zip(fills.iter_mut()) {
        if let (true, Some(made)) = (piece.relro, fill.take()) {
            RELRO.keep(base.wrapping_add(piece.vaddr), piece.bytes(), made)?;
        }
    }
    Ok(Mapped {
        name,
        base,
        layout,
        entry: header.entry,
        object,
    })
}

/// Replace `made`'s handle by one that can be read and mapped, never written.
fn narrow(made: &mut Owned) -> Result<(), Why> {
    let r = check(
        sys::handle_replace(made.0, Rights::READ.0 | VmoRights::MAP.bits()),
        "narrowing a handle",
    )?;
    made.0 = r.a1 as u64;
    Ok(())
}

/// The RELRO pieces mapped writable so far.
struct Relro {
    pieces: rt::sync::Mutex<FVec<(u64, u64, Owned)>>,
}

static RELRO: Relro = Relro {
    pieces: rt::sync::Mutex::new(FVec::new()),
};

impl Relro {
    fn keep(&self, addr: u64, len: u64, made: Owned) -> Result<(), NoMemory> {
        self.pieces.lock().try_push((addr, len, made))
    }

    /// OD446: each is mapped again, in one step, through a handle without WRITE, which is then closed: the mapping's ceiling has no write, and no
    /// handle of the memory is left to map it again with.
    fn seal(&self, me: u64) -> Result<(), Why> {
        loop {
            let Some((addr, len, mut made)) = self.pieces.lock().pop() else {
                return Ok(());
            };
            narrow(&mut made)?;
            check(
                sys::process_map(me, made.0, addr, 0, len, R | map_flags::REPLACE),
                "sealing RELRO",
            )?;
        }
    }
}

/// Give back what [`map_module`] mapped, for a library that turns out to be one already there.
fn unmap(me: u64, m: &Mapped) {
    for piece in m.layout.pieces.iter() {
        sys::process_unmap_range(me, m.base.wrapping_add(piece.vaddr), piece.bytes());
    }
    let end = m.base.wrapping_add(m.layout.end);
    RELRO
        .pieces
        .lock()
        .retain(|&(at, ..)| at < m.base.wrapping_add(m.layout.start) || at >= end);
}

/// A module that is there already (`libos.so`, the system library), mapped from its headers at `base`, which is its link address 0.
fn preloaded(base: u64) -> Result<(Object<'static>, dynload::Headers), Why> {
    // SAFETY: the first segment of a module that is mapped holds its headers: at least a page, read-only.
    let head = unsafe { memory(base, PAGE) };
    let header = ehdr(head.get(..EHDR).ok_or(NOT_MAPPED)?)?;
    let end = (header.phoff as usize).saturating_add(header.phdr_bytes());
    let phdrs = head.get(header.phoff as usize..end).ok_or(NOT_MAPPED)?;
    let mut segments: FVec<Segment<'static>> = FVec::new();
    for l in loads(phdrs).filter(|l| !l.write && l.filesz > 0) {
        // SAFETY: a read-only segment of a mapped module.
        let bytes = unsafe { memory(base.wrapping_add(l.vaddr), l.filesz) };
        segments.try_push(Segment {
            vaddr: l.vaddr,
            bytes,
        })?;
    }
    let found = headers(phdrs)?;
    let (at, len) = found
        .dynamic
        .ok_or(dynload::Error::Malformed("no dynamic section"))?;
    // SAFETY: the dynamic section of a mapped module, which nobody writes now.
    let dynamic = unsafe { memory(base.wrapping_add(at), len) };
    Ok((Object::parse(&segments, dynamic)?, found))
}

/// A module's writable memory, by link address.
struct Writable<'a> {
    layout: &'a Layout,
    base: u64,
}

impl Words for Writable<'_> {
    fn read(&self, vaddr: u64) -> Option<u64> {
        self.layout.writable(vaddr, 8).then(|| {
            let at = self.base.wrapping_add(vaddr) as usize as *const u64;
            // SAFETY: eight bytes of a writable piece (checked), which is mapped read-write until RELRO is sealed, and no reference is to it.
            unsafe { at.read_unaligned() }
        })
    }

    fn write(&mut self, vaddr: u64, value: u64) -> bool {
        if !self.layout.writable(vaddr, 8) {
            return false;
        }
        let at = self.base.wrapping_add(vaddr) as usize as *mut u64;
        // SAFETY: as above.
        unsafe { at.write_unaligned(value) };
        true
    }
}

/// Append to `out` the functions of the relocated `array` of the module laid out by `layout` at `base`, in the array's order.
fn functions(
    layout: &Layout,
    base: u64,
    array: Option<Array>,
    out: &mut FVec<usize>,
) -> Result<(), Why> {
    let Some(a) = array else {
        return Ok(());
    };
    let bytes = a.count.checked_mul(8).ok_or(NOT_MAPPED)?;
    if layout.piece_at(a.vaddr, bytes).is_none() {
        return Err(NOT_MAPPED);
    }
    for i in 0..a.count {
        let at = base.wrapping_add(a.vaddr + i * 8) as usize as *const usize;
        // SAFETY: inside a mapped piece (checked above), and aligned (`dynload` checks the array's address).
        let f = unsafe { at.read() };
        // (0 and -1 are the old toolchains' markers, not functions)
        if f != 0 && f != usize::MAX {
            out.try_push(f)?;
        }
    }
    Ok(())
}

/// What is kept of a module once its `Object` is in the search list: its name, base and layout.
type Kept = (&'static [u8], u64, Layout);
/// A module of the search list and what is kept of it.
type View<'a> = (&'a Module<'static>, &'a Kept);

/// The load that failed, and of which module.
type Failed = (&'static [u8], Why);

fn at<T, E: Into<Why>>(name: &'static [u8], r: Result<T, E>) -> Result<T, Failed> {
    r.map_err(|e| (name, e.into()))
}

/// The library `name`, asked of `service`: its handle, and where in it the image is.
fn ask(service: Option<u64>, name: &[u8]) -> Result<(Owned, u64, u64), Why> {
    if !ldsvc::valid_name(name) {
        return Err(Why::Bad(dynload::Error::Malformed("a DT_NEEDED name")));
    }
    let service = service.ok_or(Why::NotFound)?;
    let (reply, handle) = rt::ldsvc::ask(service, Request::Load(name), &[])
        .map_err(|s| refused("asking the loader service", s))?;
    let handle = (handle != 0).then(|| Owned(handle));
    match (reply.status, handle) {
        (status::OK, Some(h)) => Ok((h, reply.offset, reply.len)),
        (status::NOT_FOUND, _) => Err(Why::NotFound),
        (status::NO_MEMORY, _) => Err(Why::NoMemory),
        _ => Err(Why::Call("the loader service", reply.status)),
    }
}

/// A copy of `bytes` for the life of the process.
fn keep(bytes: &[u8]) -> Result<&'static [u8], NoMemory> {
    Ok(FVec::try_from_slice(bytes)?.leak())
}

/// Map and prepare the program in `image` and its libraries; the address to enter it at.
fn load(image: u64, service: Option<u64>, name: &'static [u8]) -> Result<u64, Failed> {
    let me = Owned(at(name, check(sys::process_self(), "the process"))?.a1 as u64);
    let len = at(name, check(sys::bytes_held(image), "the program's image"))?.a1 as u64;
    let program = at(name, map_module(me.0, name, image, 0, len))?;

    // The closure of DT_NEEDED, breadth-first.
    let mut order = at(name, LoadOrder::new(program.object.needed(), &PRELOADED))?;
    let mut modules: FVec<Mapped> = FVec::new();
    at(name, modules.try_push(program))?;
    while let Some(wanted) = order.next() {
        let (h, offset, len) = at(wanted, ask(service, wanted))?;
        let m = at(wanted, map_module(me.0, wanted, h.0, offset, len))?;
        match at(wanted, order.loaded(m.object.soname(), m.object.needed()))? {
            Loaded::New => at(wanted, modules.try_push(m))?,
            Loaded::Library(_) | Loaded::Preloaded => unmap(me.0, &m),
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
        let (object, found) = at(name, preloaded(base))?;
        at(name, there.try_push((base, object, found)))?;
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
                        .map(|(_, _, h)| h.tls.map(|(module, _)| module)),
                ),
        ),
    )?
    .slots;
    let mut all: FVec<Module<'static>> = FVec::new();
    let mut layouts: FVec<Kept> = FVec::new();
    let mut tls: FVec<(kshared::tls::Module, u64)> = FVec::new();
    let mut traced: FVec<rt::trace::Module> = FVec::new();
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
    for (i, m) in modules.iter().enumerate() {
        let slot = slots.get(i).copied().flatten();
        if let (Some(_), Some((module, vaddr))) = (slot, m.layout.headers.tls) {
            if m.layout.piece_at(vaddr, module.filesz as u64).is_none() {
                return Err((m.name, NOT_MAPPED));
            }
            at(m.name, tls.try_push((module, m.base.wrapping_add(vaddr))))?;
        }
        at(
            m.name,
            traced.try_push(rt::trace::Module {
                base: m.base as usize,
                end: m.base.wrapping_add(m.layout.end) as usize,
                // (the name is in the module's own strings, or the program's copy: both stay)
                name: m.name,
            }),
        )?;
    }
    for (i, m) in IntoIterator::into_iter(modules).enumerate() {
        let tls = slots.get(i).copied().flatten();
        at(
            m.name,
            all.try_push(Module {
                object: m.object,
                base: m.base,
                tls,
            }),
        )?;
        at(m.name, layouts.try_push((m.name, m.base, m.layout)))?;
    }
    let loaded = layouts.len();
    for (j, (base, object, _)) in IntoIterator::into_iter(there).enumerate() {
        let tls = slots.get(loaded + j).copied().flatten();
        at(name, all.try_push(Module { object, base, tls }))?;
    }

    // Every binding, at load. (This library was relocated by the spawner, and the system library by the kernel: neither is written.)
    for (i, (module, base, layout)) in layouts.iter().enumerate() {
        let mut words = Writable {
            layout,
            base: *base,
        };
        at(module, relocate(&all, i, &mut words, Relative::Apply))?;
    }
    at(name, RELRO.seal(me.0))?;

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
    let view = |i: usize| -> Option<View<'_>> { Some((all.get(i)?, layouts.get(i)?)) };
    if let Some((m, (module, _, layout))) = view(0) {
        at(
            module,
            functions(layout, m.base, m.object.preinit_array(), &mut init),
        )?;
        at(module, turns.try_push((init.len(), 0)))?;
    }
    for &i in init_order.iter() {
        let (m, (module, _, layout)) = at(name, view(i).ok_or(NOT_MAPPED))?;
        at(
            module,
            functions(layout, m.base, m.object.init_array(), &mut init),
        )?;
        at(
            module,
            functions(layout, m.base, m.object.fini_array(), &mut fini),
        )?;
        at(module, turns.try_push((init.len(), fini.len())))?;
    }
    // SAFETY: each word is a relocated entry of an init or fini array of a module that stays mapped; the start has not run.
    unsafe { oslibc::set_module_arrays(init.leak(), fini.leak(), turns.leak()) };
    rt::trace::set_modules(traced.leak());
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

/// A name as text: a module's and a program's are the files' and the starter's bytes.
fn text(b: &[u8]) -> &str {
    core::str::from_utf8(b).unwrap_or("?")
}

/// End a load that failed: a `##LOAD` line on the debug output, and for any reason but memory the same on the program's standard error, if the library
/// can be started to write it.
fn fail(program: &[u8], env: rt::startup::Env, (module, why): Failed) -> ! {
    let mut reason = rt::Buf::<400>::new();
    let _ = write!(reason, "{}: ", text(module));
    let _ = match &why {
        Why::NoMemory => write!(reason, "no memory"),
        Why::NotFound => write!(reason, "not found"),
        Why::Bad(dynload::Error::Missing { symbol, version }) => {
            let _ = write!(reason, "no symbol {}", text(symbol));
            match version {
                Some(v) => write!(reason, "@{}", text(v)),
                None => Ok(()),
            }
        }
        Why::Bad(e) => write!(reason, "{e:?}"),
        Why::Call(what, status) => write!(reason, "{what}: status {status}"),
    };
    let reason = text(reason.as_bytes());
    println!("##LOAD {reason}");
    let mut line = rt::Buf::<700>::new();
    let program = text(program.get(..NAME_SAID).unwrap_or(program));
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
