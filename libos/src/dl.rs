//! The loader once the program runs: the table of the modules, and `dlopen`, `dlsym`, `dladdr` and `dlclose` over it (DL7). The C calls, `dlerror`
//! and the constructors are the C library's (`oslibc`'s `dlfcn.rs`); this is what it asks ([`oslibc::Loader`]).
//!
//! **A module is never unloaded** (`dlclose` counts), so a module's record is `'static` once it is in the table, the table only grows, and an index
//! into it stays what it was. Handles are indices, one up (0 is `RTLD_DEFAULT`).
//!
//! **Locks**, both the process's own, in this order, over the heap's and the thread list's (`rt::tls`), which are leaves:
//!
//! * [`LOAD`]: one `dlopen` at a time. It protects what only a load changes: which modules there are, their scopes, the TLS ids to be given. It is
//!   held across the load: across the loader service's reply and the reads of the module's own file, which a stalled disk can make long. Only this
//!   process's other loads wait for it.
//! * [`TAB`]: the containers of the table, for the moment of a look or of an append. Nothing waits under it, and no memory of a module is touched
//!   under it, so a `dlsym` or `dladdr` does not wait for a load that stalls. Taken by `dlsym` once a module it looks in.
//!
//! Both are the C library's locks: no handler runs on a thread that holds one.
//!
//! **A load is all or nothing.** Everything that can be refused is done before [`rt::tls::add_modules`] (which is itself all or nothing); what
//! follows it cannot fail. A load that fails unmaps what it mapped.

use core::ffi::c_int;
use core::fmt::Write;
use core::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};

use dynload::{
    after, closure, postorder, relocate, Layout, LoadOrder, Loaded, Module, Object, Place,
    Relative, TlsSlot,
};
use falloc::{FMap, FSet, FVec};
use kshared::tls::DTPREL_BIAS;
use oslibc::{Found, LibraryMutex, Loader, Opened, Unit};
use rt::{sys, trace};

use crate::map::{self, Mapped, Relro, Why, NOT_MAPPED, PRELOADED};

const RTLD_NOLOAD: c_int = 4;
const RTLD_GLOBAL: c_int = 256;
const RTLD_NEXT: usize = usize::MAX;
/// The program's handle, and `dlopen(NULL)`'s: its scope is the global one.
const PROGRAM: usize = 0;

/// A module: the program, a library of it or one loaded since.
pub struct Rec {
    /// What it was asked for as (empty: the program).
    name: FVec<u8>,
    /// Its `DT_SONAME` (empty: none), copied: the module's own string is its File's page, which is not touched under [`TAB`].
    soname: FVec<u8>,
    /// What `dladdr` names it, NUL-ended.
    path: FVec<u8>,
    /// What is mapped of it: `[lo, hi)`.
    lo: u64,
    hi: u64,
    /// What of `[lo, hi)` is not its own ([`map::gaps`]).
    pub gaps: FVec<(u64, u64)>,
    module: Module<'static>,
    /// What it needs, in `DT_NEEDED`'s order.
    deps: FVec<usize>,
    /// Of a module loaded by a path: the file's volume and node.
    id: Option<(u64, u64)>,
    unit: Unit,
    /// The load that brought it in, by its root: `RTLD_NEXT`'s list for a module that is not in the global scope.
    root: usize,
    /// Made by the first `dlopen` of it, under [`LOAD`].
    scope: AtomicPtr<Scope>,
    /// The `dlopen`s of it not yet closed.
    opened: AtomicUsize,
}

impl Rec {
    pub fn new(
        name: FVec<u8>,
        soname: FVec<u8>,
        path: FVec<u8>,
        (lo, hi): (u64, u64),
        module: Module<'static>,
        deps: FVec<usize>,
        unit: Unit,
    ) -> Rec {
        Rec {
            name,
            soname,
            path,
            lo,
            hi,
            gaps: FVec::new(),
            module,
            deps,
            id: None,
            unit,
            root: PROGRAM,
            scope: AtomicPtr::new(core::ptr::null_mut()),
            opened: AtomicUsize::new(0),
        }
    }

    fn is_called(&self, name: &[u8]) -> bool {
        (!self.name.is_empty() && self.name[..] == *name)
            || (!self.soname.is_empty() && self.soname[..] == *name)
    }

    fn scope(&self) -> Option<&'static Scope> {
        // SAFETY: stored from a `&'static`.
        unsafe { self.scope.load(Ordering::Acquire).as_ref() }
    }
}

/// What of a module a record copies out of it: its `DT_SONAME`, and its [`map::gaps`].
type Named = (FVec<u8>, FVec<(u64, u64)>);

/// What a handle's module brings with it.
struct Scope {
    /// It and what it needs, breadth-first.
    closure: FVec<usize>,
    /// The same, each after what it needs: the order their constructors run in.
    units: FVec<&'static Unit>,
}

/// A second name of a module.
struct Alias {
    name: FVec<u8>,
    index: usize,
}

struct Tab {
    recs: FVec<&'static Rec>,
    /// By the lowest address mapped.
    by_base: FMap<u64, usize>,
    global: FVec<usize>,
    aliases: FVec<Alias>,
}

static LOAD: LibraryMutex<()> = LibraryMutex::new(());
static TAB: LibraryMutex<Tab> = LibraryMutex::new(Tab {
    recs: FVec::new(),
    by_base: FMap::new(),
    global: FVec::new(),
    aliases: FVec::new(),
});
/// The process's loader service; 0: none.
static SERVICE: AtomicU64 = AtomicU64::new(0);

struct Dl;

static DL: &dyn Loader = &Dl;

/// The table of a program that has just been loaded: its modules in search order (all of them global), each [`Unit::started`]. `None`: no memory.
pub fn start(service: Option<u64>, recs: FVec<Rec>) -> Option<()> {
    let mut all = FVec::try_with_capacity(recs.len()).ok()?;
    let mut global = FVec::try_with_capacity(recs.len()).ok()?;
    let mut by_base = FMap::new();
    for (i, r) in recs.leak().iter().enumerate() {
        all.try_push(r).ok()?;
        global.try_push(i).ok()?;
        by_base.try_insert(r.lo, i).ok()?;
    }
    {
        // (the C library's locks are taken inside an entry)
        let _entry = oslibc::library_entry();
        let mut tab = TAB.lock();
        tab.recs = all;
        tab.global = global;
        tab.by_base = by_base;
    }
    SERVICE.store(service.unwrap_or(0), Ordering::Relaxed);
    oslibc::set_loader(&DL);
    Some(())
}

/// The modules there are, as a load sees them: nothing else adds one while it holds [`LOAD`].
fn records() -> Result<FVec<&'static Rec>, Why> {
    let tab = TAB.lock();
    Ok(FVec::try_from_slice(&tab.recs)?)
}

fn record(index: usize) -> Option<&'static Rec> {
    TAB.lock().recs.get(index).copied()
}

/// The module called `name`, by what it was asked for as, its `DT_SONAME` or a second name.
fn called(name: &[u8]) -> Option<usize> {
    let tab = TAB.lock();
    tab.recs.iter().position(|r| r.is_called(name)).or_else(|| {
        tab.aliases
            .iter()
            .find(|a| a.name[..] == *name)
            .map(|a| a.index)
    })
}

/// A load that is not in the table: what it has mapped, which goes if it is dropped unfinished.
struct Pending {
    me: u64,
    mapped: FVec<(u64, Layout)>,
    relro: FVec<Relro>,
    /// The module a failure is about.
    who: rt::Buf<128>,
    done: bool,
}

impl Pending {
    fn who(&mut self, name: &[u8]) {
        self.who = rt::Buf::new();
        let _ = self.who.write_str(map::text(name));
    }

    /// Map an image; its parsed module.
    fn map(&mut self, vmo: u64, offset: u64, len: u64) -> Result<Object<'static>, Why> {
        self.mapped.try_reserve(1)?;
        let Mapped {
            base,
            layout,
            object,
            ..
        } = map::map_module(self.me, vmo, offset, len, &mut self.relro)?;
        // (room reserved above)
        self.mapped.try_push((base, layout))?;
        Ok(object)
    }

    /// Give back the last module mapped: it is one that is there already.
    fn drop_last(&mut self) {
        if let Some((base, layout)) = self.mapped.pop() {
            map::unmap(self.me, base, &layout, &mut self.relro);
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if !self.done {
            while !self.mapped.is_empty() {
                self.drop_last();
            }
        }
        sys::handle_close(self.me);
    }
}

/// The root of a load: its image, and what it is known by.
struct Root<'a> {
    /// As `dlopen` was given it.
    name: &'a [u8],
    handle: u64,
    offset: u64,
    len: u64,
    id: Option<(u64, u64)>,
}

fn copy(bytes: &[u8]) -> Result<FVec<u8>, Why> {
    Ok(FVec::try_from_slice(bytes)?)
}

/// `name` with its NUL.
pub fn c_name(name: &[u8]) -> Result<FVec<u8>, falloc::NoMemory> {
    let mut v = FVec::try_with_capacity(name.len() + 1)?;
    v.try_extend_from_slice(name)?;
    v.try_push(0)?;
    Ok(v)
}

/// The base name of a path.
pub fn base_name(path: &[u8]) -> &[u8] {
    path.rsplit(|&c| c == b'/').next().unwrap_or(path)
}

/// [`LoadOrder`]'s refusals, which borrow the names it was given: of memory, or of what makes no sense.
fn of_order(e: dynload::Error<'_>) -> Why {
    match e {
        dynload::Error::NoMemory => Why::NoMemory,
        _ => dynload::Error::Malformed("the DT_NEEDED closure").into(),
    }
}

/// Load `root` and what it needs, and put them in the table; the root's index. `global`: its scope joins the global one.
fn load(p: &mut Pending, root: Root<'_>, global: bool) -> Result<usize, Why> {
    let recs = records()?;
    let first = recs.len();
    let service = SERVICE.load(Ordering::Relaxed);
    let service = (service != 0).then_some(service);

    // The closure of DT_NEEDED, breadth-first: what is in the table already is not asked for.
    let mut objects: FVec<Object<'static>> = FVec::new();
    objects.try_push(p.map(root.handle, root.offset, root.len)?)?;
    // (a library asked by name that says it is one that is there: another name of that one, as for a `DT_NEEDED`. A file opened by path is the
    // file it is: two of one `DT_SONAME` are two modules.)
    if root.id.is_none() {
        let soname = objects.first().and_then(|o| o.soname());
        let there = soname.and_then(|so| recs.iter().position(|r| r.is_called(so)));
        if let Some(index) = there {
            drop(objects);
            p.drop_last();
            let name = copy(root.name)?;
            let mut tab = TAB.lock();
            tab.aliases.try_push(Alias { name, index })?;
            return Ok(index);
        }
    }
    let mut names: FVec<FVec<u8>> = FVec::new();
    names.try_push(copy(root.name)?)?;
    let mut aliases: FVec<Alias> = FVec::new();
    let mut known: FVec<&[u8]> = FVec::new();
    for r in recs.iter() {
        if !r.name.is_empty() {
            known.try_push(&r.name)?;
        }
        if let Some(so) = r.module.object.soname() {
            known.try_push(so)?;
        }
    }
    let old_aliases: FVec<(FVec<u8>, usize)> = {
        let tab = TAB.lock();
        let mut v = FVec::try_with_capacity(tab.aliases.len())?;
        for a in tab.aliases.iter() {
            v.try_push((FVec::try_from_slice(&a.name)?, a.index))?;
        }
        v
    };
    for (name, _) in old_aliases.iter() {
        known.try_push(name)?;
    }
    known.try_extend_from_slice(&PRELOADED)?;
    // (a library that needs the root again)
    known.try_push(root.name)?;
    let root_soname = objects.first().and_then(|o| o.soname());
    if let Some(so) = root_soname {
        known.try_push(so)?;
    }
    let root_needed = FVec::try_from_slice(objects.first().ok_or(NOT_MAPPED)?.needed())?;
    let mut order = LoadOrder::new(&root_needed, &known).map_err(of_order)?;
    while let Some(wanted) = order.next() {
        p.who(wanted);
        let (h, offset, len) = map::ask(service, wanted)?;
        let object = p.map(h.0, offset, len)?;
        match order
            .loaded(object.soname(), object.needed())
            .map_err(of_order)?
        {
            Loaded::New => {
                objects.try_push(object)?;
                names.try_push(copy(wanted)?)?;
            }
            Loaded::Library(i) => {
                // (a second name within this load: remembered with the load)
                p.drop_last();
                aliases.try_push(Alias {
                    name: copy(wanted)?,
                    index: first + i,
                })?;
            }
            Loaded::Preloaded => {
                // (another name of one that is there: remembered, so that it is not asked for again)
                let so = object.soname().unwrap_or(wanted);
                // (a name it is known by: a module's, a second one of it, or else the root's own)
                let second =
                    |list: &FVec<Alias>| list.iter().find(|a| a.name[..] == *so).map(|a| a.index);
                let index = recs
                    .iter()
                    .position(|r| r.is_called(so))
                    .or_else(|| old_aliases.iter().find(|a| a.0[..] == *so).map(|a| a.1))
                    .or_else(|| second(&aliases))
                    .unwrap_or(first);
                drop(object);
                p.drop_last();
                aliases.try_push(Alias {
                    name: copy(wanted)?,
                    index,
                })?;
            }
        }
    }
    p.who(root.name);

    let new = objects.len();
    let mut deps: FVec<FVec<usize>> = FVec::try_with_capacity(new)?;
    for object in objects.iter() {
        let mut mine = FVec::try_with_capacity(object.needed().len())?;
        for &need in object.needed() {
            let named =
                |list: &FVec<Alias>| list.iter().find(|a| a.name[..] == *need).map(|a| a.index);
            let index = order
                .index(need)
                .map(|i| first + i)
                .or_else(|| recs.iter().position(|r| r.is_called(need)))
                .or_else(|| named(&aliases))
                .or_else(|| old_aliases.iter().find(|a| a.0[..] == *need).map(|a| a.1))
                .or_else(|| (need == root.name || Some(need) == root_soname).then_some(first))
                .ok_or(dynload::Error::Malformed("a DT_NEEDED nothing answers"))?;
            mine.try_push(index)?;
        }
        deps.try_push(mine)?;
    }
    let needs = |i: usize| -> &[usize] {
        match i.checked_sub(first) {
            Some(k) => deps.get(k).map_or(&[], |d| d.as_slice()),
            None => recs.get(i).map_or(&[], |r| r.deps.as_slice()),
        }
    };

    // The modules, each with the TLS id it will have.
    let mut modules: FVec<Module<'static>> = FVec::try_with_capacity(new)?;
    let mut tls: FVec<rt::tls::Added> = FVec::new();
    let mut id = rt::tls::next_module_id() as u64;
    for (object, (base, layout)) in IntoIterator::into_iter(objects).zip(p.mapped.iter()) {
        let slot = match layout.headers.tls {
            Some((module, vaddr)) => {
                if layout.piece_at(vaddr, module.filesz as u64).is_none() {
                    return Err(NOT_MAPPED);
                }
                tls.try_push(rt::tls::Added {
                    module,
                    image: base.wrapping_add(vaddr) as usize as *const u8,
                })?;
                let slot = TlsSlot { id, offset: None };
                id += 1;
                Some(slot)
            }
            None => None,
        };
        modules.try_push(Module {
            object,
            base: *base,
            tls: slot,
        })?;
    }

    // Every binding: the global scope, then the load's own.
    let mine = closure(first, needs)?;
    let mut search: FVec<usize> = {
        let tab = TAB.lock();
        FVec::try_from_slice(&tab.global)?
    };
    let mut seen = FSet::new();
    for &i in search.iter() {
        seen.try_insert(i)?;
    }
    for &i in mine.iter() {
        if !seen.contains(&i) {
            search.try_push(i)?;
        }
    }
    let mut scope: FVec<&Module<'static>> = FVec::try_with_capacity(search.len())?;
    for &i in search.iter() {
        let m = match i.checked_sub(first) {
            Some(k) => modules.get(k),
            None => recs.get(i).map(|r| &r.module),
        };
        scope.try_push(m.ok_or(NOT_MAPPED)?)?;
    }
    for (k, name) in names.iter().enumerate() {
        p.who(name);
        let (base, layout) = p.mapped.get(k).ok_or(NOT_MAPPED)?;
        let at = search
            .iter()
            .position(|&i| i == first + k)
            .ok_or(NOT_MAPPED)?;
        let mut words = map::Writable {
            layout,
            base: *base,
        };
        relocate(&scope, at, &mut words, Relative::Apply)?;
    }
    drop(scope);
    p.who(root.name);
    map::seal(p.me, &mut p.relro)?;

    // Everything else that can be refused: the arrays, the records, the room in the table.
    let mut arrays: FVec<(FVec<usize>, FVec<usize>)> = FVec::try_with_capacity(new)?;
    for (m, (base, layout)) in modules.iter().zip(p.mapped.iter()) {
        if m.object.preinit_array().is_some() {
            return Err(dynload::Error::Unsupported("DT_PREINIT_ARRAY in a library").into());
        }
        let (mut init, mut fini) = (FVec::new(), FVec::new());
        map::functions(layout, *base, m.object.init_array(), &mut init)?;
        map::functions(layout, *base, m.object.fini_array(), &mut fini)?;
        arrays.try_push((init, fini))?;
    }
    let mut paths: FVec<FVec<u8>> = FVec::try_with_capacity(new)?;
    for name in names.iter() {
        paths.try_push(c_name(name)?)?;
    }
    let mut traced: FVec<trace::Traced> = FVec::try_with_capacity(new)?;
    let mut made: FVec<Rec> = FVec::try_with_capacity(new)?;
    let order = postorder(first, needs)?;
    let mut sonames: FVec<Named> = FVec::try_with_capacity(new)?;
    for (m, (base, layout)) in modules.iter().zip(p.mapped.iter()) {
        let soname = copy(m.object.soname().unwrap_or(&[]))?;
        sonames.try_push((soname, map::gaps(layout, *base)?))?;
    }
    let mut units: FVec<&'static Unit> = FVec::try_with_capacity(order.len())?;
    let mut scopes: FVec<Scope> = FVec::try_with_capacity(1)?;
    {
        let mut tab = TAB.lock();
        tab.recs.try_reserve(new)?;
        tab.by_base.reserve(new)?;
        tab.aliases.try_reserve(aliases.len())?;
        tab.global.try_reserve(mine.len())?;
    }
    // (the last thing that can be refused, and all or nothing itself)
    // SAFETY: each image is `filesz` bytes of a module mapped here, relocated and sealed, which stays.
    let given = unsafe { rt::tls::add_modules(&tls) }
        .map_err(|s| map::refused("thread storage", s.code()))?;
    // (the ids are in the relocated words already; only a load adds a module, so the ones predicted are the ones given)
    debug_assert!(given == rt::tls::next_module_id() - tls.len());

    // ---- nothing below can fail: each vector has its room ----
    p.done = true;
    let parts = IntoIterator::into_iter(modules)
        .zip(IntoIterator::into_iter(names))
        .zip(IntoIterator::into_iter(paths))
        .zip(IntoIterator::into_iter(arrays))
        .zip(IntoIterator::into_iter(deps))
        .zip(IntoIterator::into_iter(sonames))
        .zip(p.mapped.iter());
    for (k, ((((((module, name), path), (init, fini)), deps), (soname, gaps)), (base, layout))) in
        parts.enumerate()
    {
        let (lo, hi) = (
            base.wrapping_add(layout.start),
            base.wrapping_add(layout.end),
        );
        // SAFETY: relocated entries of the arrays of a module that stays mapped.
        let unit = unsafe { Unit::new(init.leak(), fini.leak()) };
        let mut rec = Rec::new(name, soname, path, (lo, hi), module, deps, unit);
        rec.gaps = gaps;
        rec.root = first;
        if k == 0 {
            rec.id = root.id;
        }
        let _ = made.try_push(rec);
    }
    let made: &'static [Rec] = made.leak();
    for r in made {
        let _ = traced.try_push(trace::Traced::new(trace::Module {
            base: r.module.base as usize,
            end: r.hi as usize,
            name: base_name(r.path.split_last().map_or(&[][..], |(_, n)| n)),
        }));
    }
    for i in order.iter() {
        let unit = match i.checked_sub(first) {
            Some(k) => made.get(k).map(|r| &r.unit),
            None => recs.get(*i).map(|r| &r.unit),
        };
        if let Some(u) = unit {
            let _ = units.try_push(u);
        }
    }
    let _ = scopes.try_push(Scope {
        closure: mine,
        units,
    });
    let scope: &'static [Scope] = scopes.leak();
    if let (Some(root), Some(scope)) = (made.first(), scope.first()) {
        root.scope
            .store(core::ptr::from_ref(scope).cast_mut(), Ordering::Release);
    }
    {
        let mut tab = TAB.lock();
        for (k, r) in made.iter().enumerate() {
            let _ = tab.recs.try_push(r);
            let _ = tab.by_base.insert_reserved(r.lo, first + k);
        }
        for a in IntoIterator::into_iter(aliases) {
            let _ = tab.aliases.try_push(a);
        }
        if global {
            if let Some(scope) = scope.first() {
                join_global(&mut tab, &scope.closure);
            }
        }
    }
    for t in traced.leak() {
        trace::add_module(t);
    }
    Ok(first)
}

/// Add to the global scope what of `closure` is not in it; the room is reserved.
fn join_global(tab: &mut Tab, closure: &[usize]) {
    for &i in closure {
        if !tab.global.contains(&i) {
            let _ = tab.global.try_push(i);
        }
    }
}

/// The scope of module `index`, made now if it was never opened (a library of another load, or of the start). Under [`LOAD`].
fn scope_of(index: usize) -> Result<&'static Scope, Why> {
    // (one made already costs nothing: the load that made it must not be refused afterwards)
    let rec = record(index).ok_or(NOT_MAPPED)?;
    if let Some(s) = rec.scope() {
        return Ok(s);
    }
    let recs = records()?;
    let needs = |i: usize| -> &[usize] { recs.get(i).map_or(&[], |r| r.deps.as_slice()) };
    let closure = closure(index, needs)?;
    let order = postorder(index, needs)?;
    let mut units = FVec::try_with_capacity(order.len())?;
    for &i in order.iter() {
        units.try_push(&recs.get(i).ok_or(NOT_MAPPED)?.unit)?;
    }
    let mut made = FVec::try_with_capacity(1)?;
    made.try_push(Scope { closure, units })?;
    let scope: &'static [Scope] = made.leak();
    let scope = scope.first().ok_or(NOT_MAPPED)?;
    rec.scope
        .store(core::ptr::from_ref(scope).cast_mut(), Ordering::Release);
    Ok(scope)
}

/// `dlopen` under [`LOAD`].
fn open(p: &mut Pending, name: &[u8], flags: c_int) -> Result<usize, Why> {
    let global = flags & RTLD_GLOBAL != 0;
    let absent = || Why::NotLoaded;
    let index = if name.contains(&b'/') {
        let image = oslibc::open_image(name).map_err(Why::Errno)?;
        let handle = map::Owned(image.handle);
        let there = TAB.lock().recs.iter().position(|r| r.id == Some(image.id));
        match there {
            Some(i) => i,
            None if flags & RTLD_NOLOAD != 0 => return Err(absent()),
            None => load(
                p,
                Root {
                    name,
                    handle: handle.0,
                    offset: image.offset,
                    len: image.len,
                    id: Some(image.id),
                },
                global,
            )?,
        }
    } else {
        match called(name) {
            Some(i) => i,
            None if flags & RTLD_NOLOAD != 0 => return Err(absent()),
            None => {
                let service = SERVICE.load(Ordering::Relaxed);
                let (h, offset, len) = map::ask((service != 0).then_some(service), name)?;
                load(
                    p,
                    Root {
                        name,
                        handle: h.0,
                        offset,
                        len,
                        id: None,
                    },
                    global,
                )?
            }
        }
    };
    let scope = scope_of(index)?;
    if global {
        let mut tab = TAB.lock();
        // (a load has joined its own already, and asks for no room)
        let missing = scope
            .closure
            .iter()
            .filter(|i| !tab.global.contains(i))
            .count();
        if missing != 0 {
            tab.global.try_reserve(missing)?;
            join_global(&mut tab, &scope.closure);
        }
    }
    Ok(index)
}

/// The address `rec`'s symbol `s` stands for, in the calling thread.
fn address(rec: &Rec, s: dynload::Symbol<'_>) -> Option<usize> {
    match s.place() {
        Place::Module(v) => Some(rec.module.base.wrapping_add(v) as usize),
        Place::Absolute(v) => Some(v as usize),
        Place::Tls(v) => {
            let index = rt::tls::TlsIndex {
                module: rec.module.tls?.id as usize,
                offset: (v as usize).wrapping_sub(DTPREL_BIAS),
            };
            // SAFETY: the module is in the table, so every thread has its block.
            Some(unsafe { rt::tls::__tls_get_addr(&index) } as usize)
        }
        Place::Indirect(_) => None,
    }
}

/// The module that `addr` is in.
fn module_at(addr: u64) -> Option<(usize, &'static Rec)> {
    let tab = TAB.lock();
    let (_, &i) = tab.by_base.range(..=addr).next_back()?;
    let rec = *tab.recs.get(i)?;
    let in_gap = rec.gaps.iter().any(|&(a, b)| (a..b).contains(&addr));
    (addr < rec.hi && !in_gap).then_some((i, rec))
}

/// What a symbol is looked for in.
enum Search {
    Global,
    Closure(&'static Scope),
    /// `RTLD_NEXT` of the module, whose load's scope is the second.
    Next(usize, &'static [usize]),
}

impl Search {
    fn nth(&self, n: usize) -> Option<&'static Rec> {
        let tab = TAB.lock();
        let i = match self {
            Search::Global => tab.global.get(n),
            Search::Closure(s) => s.closure.get(n),
            Search::Next(caller, group) => after(*caller, &tab.global, group).get(n),
        };
        tab.recs.get(*i?).copied()
    }
}

/// The module of `handle`, if it is one that is open.
fn open_module(handle: usize) -> Option<(usize, &'static Rec)> {
    let index = handle.checked_sub(1)?;
    let rec = record(index)?;
    (rec.opened.load(Ordering::Acquire) > 0).then_some((index, rec))
}

impl Loader for Dl {
    fn open(&self, name: Option<&[u8]>, flags: c_int, err: &mut dyn Write) -> Option<Opened> {
        let _load = LOAD.lock();
        // (no name, or an empty one, is the program)
        let Some(name) = name.filter(|n| !n.is_empty()) else {
            record(PROGRAM)?.opened.fetch_add(1, Ordering::AcqRel);
            return Some(Opened {
                handle: PROGRAM + 1,
                units: &[],
            });
        };
        let me = sys::process_self();
        if me.status != 0 {
            let _ = err.write_str("no handle of the process");
            return None;
        }
        let mut pending = Pending {
            me: me.a1 as u64,
            mapped: FVec::new(),
            relro: FVec::new(),
            who: rt::Buf::new(),
            done: false,
        };
        pending.who(name);
        let opened = open(&mut pending, name, flags).and_then(|index| {
            let scope = scope_of(index)?;
            let rec = record(index).ok_or(NOT_MAPPED)?;
            rec.opened.fetch_add(1, Ordering::AcqRel);
            Ok(Opened {
                handle: index + 1,
                units: &scope.units,
            })
        });
        match opened {
            Ok(o) => Some(o),
            Err(why) => {
                // (before `pending` unmaps what a missing symbol's name lies in)
                map::reason(err, pending.who.as_bytes(), &why);
                None
            }
        }
    }

    fn sym(
        &self,
        handle: usize,
        name: &[u8],
        version: Option<&[u8]>,
        caller: usize,
        err: &mut dyn Write,
    ) -> Option<usize> {
        let search = match handle {
            0 => Search::Global,
            RTLD_NEXT => {
                let Some((index, rec)) = module_at(caller as u64) else {
                    let _ = err.write_str("RTLD_NEXT from no module");
                    return None;
                };
                let group = record(rec.root)
                    .and_then(Rec::scope)
                    .map_or(&[][..], |s| &s.closure);
                Search::Next(index, group)
            }
            _ => match open_module(handle) {
                Some((PROGRAM, _)) => Search::Global,
                Some((_, rec)) => Search::Closure(rec.scope()?),
                None => {
                    let _ = err.write_str("not a handle of an open object");
                    return None;
                }
            },
        };
        let mut n = 0;
        while let Some(rec) = search.nth(n) {
            n += 1;
            match rec.module.object.lookup(name, version) {
                Ok(Some(s)) => {
                    let at = address(rec, s);
                    if at.is_none() {
                        let _ = write!(err, "{}: a symbol with no address", map::text(name));
                    }
                    return at;
                }
                Ok(None) => {}
                Err(e) => {
                    let _ = write!(err, "{e:?}");
                    return None;
                }
            }
        }
        let _ = write!(err, "undefined symbol: {}", map::text(name));
        if let Some(v) = version {
            let _ = write!(err, "@{}", map::text(v));
        }
        None
    }

    fn close(&self, handle: usize, err: &mut dyn Write) -> bool {
        let closed = open_module(handle).is_some_and(|(_, rec)| {
            rec.opened
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
                .is_ok()
        });
        if !closed {
            let _ = err.write_str("not a handle of an open object");
        }
        closed
    }

    fn modules(&self) -> usize {
        TAB.lock().recs.len()
    }

    fn addr(&self, addr: usize) -> Option<Found> {
        let (_, rec) = module_at(addr as u64)?;
        let base = rec.module.base;
        let symbol = rec
            .module
            .object
            .nearest((addr as u64).wrapping_sub(base))
            .ok()
            .flatten();
        let (sname, saddr) = match symbol {
            // (the name is in the module's string table, with its NUL)
            Some(s) => (s.name.as_ptr(), address(rec, s).unwrap_or(0)),
            None => (core::ptr::null(), 0),
        };
        Some(Found {
            fname: rec.path.as_ptr(),
            fbase: base as usize,
            sname,
            saddr,
        })
    }
}
