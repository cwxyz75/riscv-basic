//! `<dlfcn.h>` (DL7): the C calls. What loads is the dynamic loader in `libos.so`, which gives itself to the library as a [`Loader`]; a static
//! program has none, and its `dlopen` fails. Here are the calls, `dlerror`'s text (per thread, in the thread's block), and the running of a loaded
//! module's init arrays and the list of its fini arrays.
//!
//! **Locks.** The loader's own are its business. This file has one, [`INIT`]: it is held while the constructors of modules loaded by `dlopen` run,
//! and protects their [`Unit`]s' being run once and in order. It is recursive (a constructor may call `dlopen`), and is taken only by a `dlopen`
//! that has a constructor still to run or to wait for, never with a lock of the library or the loader held. A thread that waits for it waits for
//! the constructors another thread is running, which is what it asked for.

use core::ffi::{c_char, c_int, c_void};
use core::fmt::Write;
use core::sync::atomic::{AtomicPtr, AtomicU8, AtomicUsize, Ordering};

use rt::tls::DL_ERROR;

/// What `dlopen` gives back of a load.
pub struct Opened {
    pub handle: usize,
    /// The modules whose constructors must have run before the handle is used, each after those of what it needs.
    pub units: &'static [&'static Unit],
}

/// What `dladdr` says of an address. The strings are NUL-terminated and stay for the life of the process.
pub struct Found {
    pub fname: *const u8,
    pub fbase: usize,
    /// Null: no symbol at or below the address.
    pub sname: *const u8,
    pub saddr: usize,
}

/// The dynamic loader, as the C calls use it. A failure says why into `err`.
pub trait Loader: Sync {
    /// `None` is the program itself.
    fn open(&self, name: Option<&[u8]>, flags: c_int, err: &mut dyn Write) -> Option<Opened>;
    /// `caller` is the address the call was made from (for `RTLD_NEXT`).
    fn sym(
        &self,
        handle: usize,
        name: &[u8],
        version: Option<&[u8]>,
        caller: usize,
        err: &mut dyn Write,
    ) -> Option<usize>;
    fn close(&self, handle: usize, err: &mut dyn Write) -> bool;
    fn addr(&self, addr: usize) -> Option<Found>;
    /// How many modules there are (a test hook's).
    fn modules(&self) -> usize;
}

static LOADER: AtomicPtr<&'static dyn Loader> = AtomicPtr::new(core::ptr::null_mut());

/// The loader's, before the program starts.
pub fn set_loader(loader: &'static &'static dyn Loader) {
    LOADER.store(core::ptr::from_ref(loader).cast_mut(), Ordering::Release);
}

fn loader() -> Option<&'static dyn Loader> {
    // SAFETY: made from a `&'static` by `set_loader`.
    unsafe { LOADER.load(Ordering::Acquire).as_ref().copied() }
}

pub(crate) fn modules() -> usize {
    loader().map_or(0, |l| l.modules())
}

const NOT_DYNAMIC: &str = "dynamic loading is not available in a static program";

// ---- dlerror ----

/// The text of a failure, written into the calling thread's block (cut at its size). A thread with no block keeps none.
struct Message {
    at: Option<core::ptr::NonNull<rt::tls::Tcb>>,
    len: usize,
}

impl Message {
    fn new() -> Message {
        Message {
            at: rt::tls::current(),
            len: 0,
        }
    }

    /// The call failed: what was written is what `dlerror` says next.
    fn failed(self) {
        let Some(t) = self.at else {
            return;
        };
        // SAFETY: the calling thread's own block.
        unsafe {
            let e = core::ptr::addr_of_mut!((*t.as_ptr()).dlerror);
            (*e).text[self.len] = 0;
            (*e).pending = true;
        }
    }
}

impl Write for Message {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let Some(t) = self.at else {
            return Ok(());
        };
        let n = s.len().min(DL_ERROR - 1 - self.len);
        // SAFETY: the calling thread's own block; `n` bytes fit below the last, which `failed` keeps for the NUL.
        unsafe {
            let e = core::ptr::addr_of_mut!((*t.as_ptr()).dlerror);
            (&mut (*e).text)[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        }
        self.len += n;
        Ok(())
    }
}

#[no_mangle]
pub extern "C" fn dlerror() -> *mut c_char {
    let Some(t) = rt::tls::current() else {
        return core::ptr::null_mut();
    };
    // SAFETY: the calling thread's own block.
    unsafe {
        let e = core::ptr::addr_of_mut!((*t.as_ptr()).dlerror);
        if !core::mem::replace(&mut (*e).pending, false) {
            return core::ptr::null_mut();
        }
        core::ptr::addr_of_mut!((*e).text).cast()
    }
}

// ---- constructors and destructors of loaded modules ----

const PENDING: u8 = 0;
const RUNNING: u8 = 1;
const DONE: u8 = 2;

/// The init and fini arrays of one module.
pub struct Unit {
    state: AtomicU8,
    init: &'static [usize],
    fini: &'static [usize],
    /// The fini functions not yet run.
    left: AtomicUsize,
    next: AtomicPtr<Unit>,
}

impl Unit {
    /// A module loaded by `dlopen`, its arrays relocated. Every word is the address of a function of a module that stays mapped.
    ///
    /// # Safety
    /// As said.
    pub unsafe fn new(init: &'static [usize], fini: &'static [usize]) -> Unit {
        Unit {
            state: AtomicU8::new(PENDING),
            init,
            fini,
            left: AtomicUsize::new(0),
            next: AtomicPtr::new(core::ptr::null_mut()),
        }
    }

    /// A module of the program's start, whose arrays the start runs.
    pub const fn started() -> Unit {
        Unit {
            state: AtomicU8::new(DONE),
            init: &[],
            fini: &[],
            left: AtomicUsize::new(0),
            next: AtomicPtr::new(core::ptr::null_mut()),
        }
    }
}

/// The modules whose constructors have begun, the latest first: `exit` runs their destructors from here.
static LATE: AtomicPtr<Unit> = AtomicPtr::new(core::ptr::null_mut());

static INIT: rt::sync::Mutex<()> = rt::sync::Mutex::new(());
/// The thread that holds [`INIT`], by its block (a `fork` child's thread has its parent's, and holds what that held).
static OWNER: AtomicUsize = AtomicUsize::new(0);

/// A constructor that ends its thread lets go of [`INIT`].
extern "C" fn let_go(_: *mut c_void) {
    OWNER.store(0, Ordering::Relaxed);
    // SAFETY: this thread holds it, and the frame that had the guard never runs again.
    unsafe { INIT.force_unlock() };
}

/// Run the constructors of `units` that have not run, in their order, and wait for those another thread is running.
fn initialise(units: &'static [&'static Unit]) {
    if units
        .iter()
        .all(|u| u.state.load(Ordering::Acquire) == DONE)
    {
        return;
    }
    let me = rt::tls::current().map_or(1, |t| t.as_ptr() as usize);
    // (only this thread ever stores its own block there)
    let guard = (OWNER.load(Ordering::Relaxed) != me).then(|| {
        let g = INIT.lock();
        OWNER.store(me, Ordering::Relaxed);
        g
    });
    let mut record = core::mem::MaybeUninit::<crate::cancel::Cleanup>::uninit();
    if guard.is_some() {
        // SAFETY: the record stays in this frame until its pop below.
        unsafe {
            crate::cancel::__os_cleanup_push(record.as_mut_ptr(), let_go, core::ptr::null_mut())
        };
    }
    for &u in units {
        // (a module that is RUNNING here is one whose constructor is below this frame: it is not waited for)
        if u.state
            .compare_exchange(PENDING, RUNNING, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            continue;
        }
        // (from here on an `exit` runs its destructors, also one that its own constructor calls)
        u.left.store(u.fini.len(), Ordering::Release);
        let mut head = LATE.load(Ordering::Acquire);
        loop {
            u.next.store(head, Ordering::Relaxed);
            match LATE.compare_exchange(
                head,
                core::ptr::from_ref(u).cast_mut(),
                Ordering::Release,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(now) => head = now,
            }
        }
        for &f in u.init {
            // SAFETY: `Unit::new`'s words are functions.
            unsafe { crate::start::run_constructor(f) };
        }
        u.state.store(DONE, Ordering::Release);
    }
    if guard.is_some() {
        // SAFETY: the record pushed above.
        unsafe { crate::cancel::__os_cleanup_pop(record.as_mut_ptr(), 0) };
        OWNER.store(0, Ordering::Relaxed);
    }
    drop(guard);
}

/// Run the next destructor of a module loaded by `dlopen`, the latest module's first, each from its end; false when there is none left.
pub(crate) fn run_one_fini() -> bool {
    loop {
        let head = LATE.load(Ordering::Acquire);
        // SAFETY: every unit on the list is `'static`.
        let Some(u) = (unsafe { head.as_ref() }) else {
            return false;
        };
        let left = u.left.load(Ordering::Acquire);
        let Some(i) = left.checked_sub(1) else {
            let next = u.next.load(Ordering::Acquire);
            let _ = LATE.compare_exchange(head, next, Ordering::AcqRel, Ordering::Acquire);
            continue;
        };
        if u.left
            .compare_exchange(left, i, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            continue;
        }
        let Some(&f) = u.fini.get(i) else {
            continue;
        };
        // SAFETY: `Unit::new`'s words are functions.
        let f: extern "C" fn() = unsafe { core::mem::transmute(f) };
        crate::sig::callback(f);
        return true;
    }
}

// ---- the calls ----

#[no_mangle]
pub unsafe extern "C" fn dlopen(name: *const c_char, flags: c_int) -> *mut c_void {
    // (a cancellation that arrives meanwhile is acted on at the caller's next point: the load and its constructors are not left half done)
    let mut was = 0;
    // SAFETY: a valid state and a place for the old one.
    unsafe { crate::cancel::pthread_setcancelstate(1, &mut was) };
    // SAFETY: the caller's.
    let handle = unsafe { open(name, flags) };
    // SAFETY: as above.
    unsafe { crate::cancel::pthread_setcancelstate(was, core::ptr::null_mut()) };
    handle
}

/// # Safety
/// `name` is null or a C string.
unsafe fn open(name: *const c_char, flags: c_int) -> *mut c_void {
    let mut err = Message::new();
    let opened = {
        let _entry = crate::sig::enter();
        // SAFETY: the caller's.
        let name = (!name.is_null()).then(|| unsafe { core::ffi::CStr::from_ptr(name) }.to_bytes());
        match loader() {
            Some(l) => l.open(name, flags, &mut err),
            None => {
                let _ = err.write_str(NOT_DYNAMIC);
                None
            }
        }
    };
    match opened {
        // (outside the entry: a constructor is the program's code, and handlers run on it)
        Some(o) => {
            initialise(o.units);
            o.handle as *mut c_void
        }
        None => {
            err.failed();
            core::ptr::null_mut()
        }
    }
}

#[no_mangle]
pub extern "C" fn dlclose(handle: *mut c_void) -> c_int {
    let _entry = crate::sig::enter();
    let mut err = Message::new();
    let done = match loader() {
        Some(l) => l.close(handle as usize, &mut err),
        None => {
            let _ = err.write_str(NOT_DYNAMIC);
            false
        }
    };
    if done {
        return 0;
    }
    err.failed();
    1
}

/// # Safety
/// `name` and `version` are C strings (`version` may be null).
unsafe fn symbol(
    handle: *mut c_void,
    name: *const c_char,
    version: *const c_char,
    caller: usize,
) -> *mut c_void {
    let _entry = crate::sig::enter();
    // SAFETY: the caller's.
    let (name, version) = unsafe {
        (
            core::ffi::CStr::from_ptr(name).to_bytes(),
            (!version.is_null()).then(|| core::ffi::CStr::from_ptr(version).to_bytes()),
        )
    };
    let mut err = Message::new();
    let found = match loader() {
        Some(l) => l.sym(handle as usize, name, version, caller, &mut err),
        None => {
            let _ = err.write_str(NOT_DYNAMIC);
            None
        }
    };
    match found {
        Some(at) => at as *mut c_void,
        None => {
            err.failed();
            core::ptr::null_mut()
        }
    }
}

/// `dlsym` and `dlvsym` with the address they were called from, which `RTLD_NEXT` needs.
unsafe extern "C" fn sym_from(
    handle: *mut c_void,
    name: *const c_char,
    caller: usize,
) -> *mut c_void {
    // SAFETY: `dlsym`'s caller's.
    unsafe { symbol(handle, name, core::ptr::null(), caller) }
}

unsafe extern "C" fn vsym_from(
    handle: *mut c_void,
    name: *const c_char,
    version: *const c_char,
    caller: usize,
) -> *mut c_void {
    // SAFETY: `dlvsym`'s caller's.
    unsafe { symbol(handle, name, version, caller) }
}

core::arch::global_asm!(
    r#"
    .section .text.os_dlsym,"ax",@progbits
    .globl dlsym
    .type dlsym,@function
dlsym:
    mv a2, ra
    tail {sym}
    .size dlsym, . - dlsym
    .globl dlvsym
    .type dlvsym,@function
dlvsym:
    mv a3, ra
    tail {vsym}
    .size dlvsym, . - dlvsym
"#,
    sym = sym sym_from,
    vsym = sym vsym_from,
);

/// `Dl_info`.
#[repr(C)]
pub struct DlInfo {
    pub(crate) fname: *const u8,
    pub(crate) fbase: *mut c_void,
    pub(crate) sname: *const u8,
    pub(crate) saddr: *mut c_void,
}

#[no_mangle]
pub unsafe extern "C" fn dladdr(addr: *const c_void, info: *mut DlInfo) -> c_int {
    let _entry = crate::sig::enter();
    let Some(found) = loader().and_then(|l| l.addr(addr as usize)) else {
        return 0;
    };
    // SAFETY: the caller's.
    unsafe {
        info.write(DlInfo {
            fname: found.fname,
            fbase: found.fbase as *mut c_void,
            sname: found.sname,
            saddr: found.saddr as *mut c_void,
        })
    };
    1
}
