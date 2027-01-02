//! What the loader does to a module, at the start (`loader.rs`) and for `dlopen` (`dl.rs`): read its image, map it, give its words to `dynload`'s
//! relocations, and seal its RELRO. What is to be written is `dynload`'s; every system call is here.
//!
//! A module is mapped over one reservation, each piece by `REPLACE`, so that no other thread's mapping can come between the pieces (`dlopen` runs
//! beside the program's other threads).

use dynload::{ehdr, headers, layout, loads, Array, Layout, Object, Segment, Source, Words, EHDR};
use falloc::{FVec, NoMemory};
use proto::ldsvc::{self, status, Request};
use rt::abi::map_flags;
use rt::abi::rights::{Rights, VmoRights};
use rt::abi::status::Status;
use rt::aread::{Reader, Sink};
use rt::sys;

pub const PAGE: u64 = 4096;
/// `process_map`'s permission bits.
const R: u64 = 1;
const W: u64 = 2;
const X: u64 = 4;
/// What is preloaded: this library, and the system library the kernel mapped. Never asked of the service.
pub const PRELOADED: [&[u8]; 2] = [b"libos.so", b"libsys.so"];

/// Why a load failed.
pub enum Why {
    NoMemory,
    NotFound,
    /// `RTLD_NOLOAD` of what is not loaded.
    NotLoaded,
    /// A file that could not be opened as an image: the C library's `errno`.
    Errno(i32),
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
pub fn refused(what: &'static str, status: i32) -> Why {
    if status == Status::NoMemory.code() || status == Status::Quota.code() {
        Why::NoMemory
    } else {
        Why::Call(what, status)
    }
}

/// The call's answer, or why not.
pub fn check(r: rt::Ret, what: &'static str) -> Result<rt::Ret, Why> {
    if r.status == 0 {
        Ok(r)
    } else {
        Err(refused(what, r.status))
    }
}

/// `call`, made again for as long as it says INTERRUPTED. Only for the calls made here, under the loader's lock (or at the start): a signal's sender
/// interrupts whatever its target sleeps in, no handler can run on a thread that holds that lock, and the signal stays pending until the entry is left.
pub fn again(mut call: impl FnMut() -> rt::Ret) -> rt::Ret {
    loop {
        let r = call();
        if r.status != Status::Interrupted.code() {
            return r;
        }
    }
}

/// A handle closed on the way out, whichever way.
pub struct Owned(pub u64);

impl Drop for Owned {
    fn drop(&mut self) {
        sys::handle_close(self.0);
    }
}

/// A module that is mapped: where link address 0 is, its layout and what it says. The mappings stay for the life of the process, unless the load
/// fails ([`unmap`]).
pub struct Mapped {
    pub base: u64,
    pub layout: Layout,
    pub entry: u64,
    pub object: Object<'static>,
}

/// A RELRO piece mapped writable so far: where, how long, and the handle of its memory.
pub type Relro = (u64, u64, Owned);

/// `len` bytes of the image in the VMO `vmo` from `at`, by `vmo_read` straight to `to`, a call for each `MAX_MSG_BYTES`. `false`: the handle is a
/// File, which has no `vmo_read` (STR20), and nothing was read.
///
/// # Safety
/// The `len` bytes at `to` are mapped writable, and no reference is to them.
unsafe fn vmo_read_to(vmo: u64, at: u64, len: u64, to: u64) -> Result<bool, Why> {
    let mut done = 0;
    while done < len {
        let n = (len - done).min(rt::abi::limits::MAX_MSG_BYTES as u64);
        let r =
            again(|| sys::vmo_read(vmo, at + done, (to + done) as usize as *mut u8, n as usize));
        // (the first call says which: a File is refused before anything else is looked at)
        if done == 0 && r.status == Status::WrongType.code() {
            return Ok(false);
        }
        check(r, "reading an image")?;
        done += n;
    }
    Ok(true)
}

/// `len` bytes of the image in the File `vmo` from `at`, by read requests (a File has no `vmo_read`, STR20), into `sink`.
fn read_into(vmo: u64, at: u64, len: u64, sink: Sink) -> Result<Reader, Why> {
    let mut reader =
        Reader::start(vmo, at, len, 0, sink).map_err(|s| refused("reading an image", s))?;
    loop {
        if let Some(h) = reader.handle() {
            check(
                again(|| sys::object_wait(h, rt::abi::signals::READABLE, u64::MAX)),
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

/// `len` bytes of the image from `at`, and whether it is a File ([`vmo_read_to`]): `file` says so when an earlier read has found it, and no
/// `vmo_read` is tried. A VMO is read to the end of its last page, past which its content may end (zeros); a File ends at its content.
fn read(vmo: u64, at: u64, len: u64, file: bool) -> Result<(FVec<u8>, bool), Why> {
    if !file {
        let mut bytes: FVec<u8> = FVec::new();
        bytes.try_resize(len as usize, 0)?;
        // SAFETY: the vector's own bytes, and nothing else refers to them.
        if unsafe { vmo_read_to(vmo, at, len, bytes.as_mut_ptr() as usize as u64)? } {
            return Ok((bytes, false));
        }
    }
    let sink = Sink::to_vec(len).map_err(|_| Why::NoMemory)?;
    let bytes = read_into(vmo, at, len, sink)?.take();
    if bytes.len() as u64 != len {
        return Err(Why::Bad(dynload::Error::Malformed("the image is short")));
    }
    Ok((bytes, true))
}

/// The `len` bytes at `addr` of this process.
///
/// # Safety
/// They are mapped readable and are not written while the slice lives.
unsafe fn memory(addr: u64, len: u64) -> &'static [u8] {
    // SAFETY: the caller's.
    unsafe { core::slice::from_raw_parts(addr as usize as *const u8, len as usize) }
}

pub const NOT_MAPPED: Why = Why::Bad(dynload::Error::Malformed(
    "a table outside the loaded segments",
));

/// Map the module that is the `len` bytes of `vmo` from `offset` into this process and read its dynamic section. Its RELRO pieces are added to
/// `relro`, writable until [`seal`]. A refusal leaves nothing mapped.
pub fn map_module(
    me: u64,
    vmo: u64,
    offset: u64,
    len: u64,
    relro: &mut FVec<Relro>,
) -> Result<Mapped, Why> {
    offset
        .checked_add(len)
        .ok_or(dynload::Error::Malformed("the image's extent"))?;
    let head_len = len.min(PAGE);
    let (head, file) = read(vmo, offset, head_len, false)?;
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
        far = read(vmo, offset + header.phoff, bytes, file)?.0;
        &far[..]
    };
    let layout = layout(phdrs, len)?;

    // The memory that is copied, made before any address space is set aside, and a File's filled, by read requests, which allocate: nothing may
    // allocate between the reservation and the maps. A VMO's is read after, straight into the mapped piece (`vmo_read`).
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
                if n != 0 && file {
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
    let kept = relro.len();
    let image = (vmo, offset, file, header.entry);
    match fill_module(me, image, base, layout, fills, relro) {
        Ok(m) => Ok(m),
        Err(e) => {
            relro.truncate(kept);
            again(|| sys::process_unmap_range(me, at, span));
            Err(e)
        }
    }
}

/// [`map_module`] once the address space is reserved at `base`.
fn fill_module(
    me: u64,
    (vmo, offset, file, entry): (u64, u64, bool, u64),
    base: u64,
    layout: Layout,
    mut fills: FVec<Option<Owned>>,
    relro: &mut FVec<Relro>,
) -> Result<Mapped, Why> {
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
                let flags = R | exec | map_flags::MAY_WAIT | map_flags::REPLACE;
                check(
                    again(|| sys::process_map(me, h.0, addr, offset + from, n, flags)),
                    "mapping an image",
                )?;
            }
            (
                Source::Fill {
                    lead,
                    offset: from,
                    len,
                },
                Some(made),
            ) => {
                // (a VMO's bytes are still to be read, and are read through the mapping: writable for that, whatever the piece)
                let unread = !file && len != 0;
                if piece.write || unread {
                    let flags = R | W | map_flags::REPLACE;
                    check(
                        again(|| sys::process_map(me, made.0, addr, 0, n, flags)),
                        "mapping data",
                    )?;
                }
                if unread {
                    // SAFETY: inside the piece mapped writable just above (`layout` keeps `lead + len` within its pages), which nothing else knows of yet.
                    if !unsafe { vmo_read_to(vmo, offset + from, len, addr + lead)? } {
                        return Err(refused("reading an image", Status::WrongType.code()));
                    }
                }
                if !piece.write {
                    narrow(made)?;
                    let flags = R | map_flags::REPLACE;
                    check(
                        again(|| sys::process_map(me, made.0, addr, 0, n, flags)),
                        "mapping data",
                    )?;
                }
            }
            (Source::Fill { .. }, None) => return Err(NOT_MAPPED),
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

    // RELRO is narrowed and mapped again once the module is relocated: its handles stay until then. Of the rest, none is left.
    for (piece, fill) in layout.pieces.iter().zip(fills.iter_mut()) {
        if let (true, Some(made)) = (piece.relro, fill.take()) {
            relro.try_push((base.wrapping_add(piece.vaddr), piece.bytes(), made))?;
        }
    }
    // (what lies between the pieces is given back: a stray pointer there faults. Last, and with nothing that can fail after it: once it is free,
    // another thread's mapping may be there, so the reservation must not be unmapped whole again. One that will not go stays reserved, which faults too.)
    let mut end = layout.start;
    for piece in layout.pieces.iter() {
        if piece.vaddr > end {
            again(|| sys::process_unmap_range(me, base.wrapping_add(end), piece.vaddr - end));
        }
        end = end.max(piece.vaddr + piece.bytes());
    }
    Ok(Mapped {
        base,
        layout,
        entry,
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

/// OD446: each RELRO is mapped again, in one step, through a handle without WRITE, which is then closed: the mapping's ceiling has no write, and no
/// handle of the memory is left to map it again with.
pub fn seal(me: u64, relro: &mut FVec<Relro>) -> Result<(), Why> {
    while let Some((addr, len, mut made)) = relro.pop() {
        narrow(&mut made)?;
        check(
            again(|| sys::process_map(me, made.0, addr, 0, len, R | map_flags::REPLACE)),
            "sealing RELRO",
        )?;
    }
    Ok(())
}

/// Give back what [`map_module`] mapped, of a load that failed or of a library that turns out to be one already there. Its `Object` is not used again.
pub fn unmap(me: u64, base: u64, layout: &Layout, relro: &mut FVec<Relro>) {
    for piece in layout.pieces.iter() {
        again(|| sys::process_unmap_range(me, base.wrapping_add(piece.vaddr), piece.bytes()));
    }
    let (from, end) = (
        base.wrapping_add(layout.start),
        base.wrapping_add(layout.end),
    );
    relro.retain(|&(at, ..)| at < from || at >= end);
}

/// A module that is there already (`libos.so`, the system library), mapped from its headers at `base`, which is its link address 0.
pub fn preloaded(base: u64) -> Result<(Object<'static>, dynload::Headers, u64), Why> {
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
    let end = loads(phdrs)
        .map(|l| l.vaddr.saturating_add(l.memsz))
        .max()
        .unwrap_or(0);
    Ok((Object::parse(&segments, dynamic)?, found, end))
}

/// What of the module's extent is not its own: the gaps between its pieces, by address. Another mapping may be in one.
pub fn gaps(layout: &Layout, base: u64) -> Result<FVec<(u64, u64)>, NoMemory> {
    let mut gaps = FVec::new();
    let mut end = layout.start;
    for piece in layout.pieces.iter() {
        if piece.vaddr > end {
            gaps.try_push((base.wrapping_add(end), base.wrapping_add(piece.vaddr)))?;
        }
        end = end.max(piece.vaddr + piece.bytes());
    }
    Ok(gaps)
}

/// A module's writable memory, by link address.
pub struct Writable<'a> {
    pub layout: &'a Layout,
    pub base: u64,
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
pub fn functions(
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

/// The library `name`, asked of `service`: its handle, and where in it the image is.
pub fn ask(service: Option<u64>, name: &[u8]) -> Result<(Owned, u64, u64), Why> {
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

/// A name as text: a module's and a program's are the files' and the starter's bytes.
pub fn text(b: &[u8]) -> &str {
    core::str::from_utf8(b).unwrap_or("?")
}

/// `<module>: <reason>`. A missing symbol's name is the module's own memory: this is written before the module is unmapped.
pub fn reason(out: &mut dyn core::fmt::Write, module: &[u8], why: &Why) {
    let _ = write!(out, "{}: ", text(module));
    let _ = match why {
        Why::NoMemory => write!(out, "no memory"),
        Why::NotFound => write!(out, "not found"),
        Why::NotLoaded => write!(out, "not loaded"),
        Why::Errno(e) => {
            extern "C" {
                fn strerror(e: core::ffi::c_int) -> *const core::ffi::c_char;
            }
            // SAFETY: a string of the library's table.
            let said = unsafe { core::ffi::CStr::from_ptr(strerror(*e)) };
            write!(out, "{}", text(said.to_bytes()))
        }
        Why::Bad(dynload::Error::Missing { symbol, version }) => {
            let _ = write!(out, "no symbol {}", text(symbol));
            match version {
                Some(v) => write!(out, "@{}", text(v)),
                None => Ok(()),
            }
        }
        Why::Bad(e) => write!(out, "{e:?}"),
        Why::Call(what, status) => write!(out, "{what}: status {status}"),
    };
}
