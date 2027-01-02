//! ELF thread-local storage and the thread control block (DL5). The layout arithmetic is `kshared::tls`; this is the memory, the list of the process's
//! threads and `__tls_get_addr`.
//!
//! **One allocation per thread**: `[TCB][static TLS][blocks of modules loaded since][DTV]`. `tp` points at the start of the static TLS (RISC-V variant
//! I) and the [`Tcb`] is the `size_of::<Tcb>()` bytes below it, its first word the DTV pointer. Static TLS is the executable's `PT_TLS` (the dynamic
//! loader, DL1, adds its initial `DT_NEEDED` set). A module added later ([`add_module`], what `dlopen` calls) gets a block and a new DTV in every thread
//! of the process, out of one allocation made before anything is changed, so **`__tls_get_addr` never allocates** (OD441 (3)).
//!
//! **Who owns a block.** A thread that entered at the program's entry has its block on its own stack (from the heap if it is more than [`CARVE_MAX`]
//! bytes), and lets go of it in `thread_exit`; one made by [`new_thread`] (`pthread_create`, [`spawn`]) has it from the heap, freed by [`free_thread`].
//!
//! **The lock** (`THREADS`) covers the list of threads, each thread's chain of chunks and the module table. It is the process's own, taken when a thread
//! is made or ends and by [`add_modules`], never per TLS access. Under it only the heap's lock (a leaf) is taken. It is not taken from a signal handler.
//! What is done under it grows with the process's own threads and modules (the caller's own cost), and nothing sleeps under it but for the heap. A
//! new thread's block is filled outside it; the blocks of added modules are filled under it, by [`add_module`], for a module added while a block was
//! being made and for a thread that enters at the program's entry after modules were added.

use crate::{set_thread_pointer, sys, thread_pointer};
use core::alloc::GlobalAlloc as _;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use kshared::tls::{self, Module, ThreadLayout};

/// The thread-specific values a [`Tcb`] keeps inline (the C library's `pthread_key_t` hot path); keys past these are in [`Posix::more`].
pub const KEYS: usize = 32;

/// The largest block an entry thread puts on its own stack; a larger one is the heap's (a stack's size is its creator's choice).
#[cfg(feature = "heap")]
const CARVE_MAX: usize = 64 * 1024;

/// The second word of a [`Tcb`]: what says the memory below `tp` is one (a `tp` a creator chose for its own purposes is not read further).
const MAGIC: usize = 0x7274_5f74_6862_6c6b;

/// The C library's per-thread state.
#[repr(C)]
pub struct Posix {
    /// The kernel's id of the thread, once asked for (0: not yet).
    pub tid: AtomicU64,
    pub errno: i32,
    /// `EXITED` and `DETACHED`.
    pub state: AtomicU32,
    pub retval: *mut core::ffi::c_void,
    /// The thread object's handle (0 for a detached thread).
    pub handle: AtomicU64,
    /// The handle `fork` waits on once the thread has ended (0 for the main thread).
    pub fork_handle: u64,
    pub start: Option<unsafe extern "C" fn(*mut core::ffi::c_void) -> *mut core::ffi::c_void>,
    pub arg: *mut core::ffi::c_void,
    pub keys: [*mut core::ffi::c_void; KEYS],
    /// The generation of the key each value in `keys` was set under: a value whose key has been deleted since is none.
    pub generations: [u32; KEYS],
    /// The values of keys `KEYS..`, each with its generation, grown by `pthread_setspecific`.
    #[cfg(feature = "heap")]
    pub more: falloc::FVec<(*mut core::ffi::c_void, u32)>,
    /// The program's main thread.
    pub main: bool,
    /// The thread's `poll` set (0: none yet).
    pub poll: usize,
    /// The thread's sleep port for a wait that is not a `poll` (0: none yet).
    pub sleep: usize,
}

/// A thread's place in the list of the walks of `exit` and `fflush(NULL)` that wait for a busy stream.
pub struct Walker {
    pub next: AtomicUsize,
    pub linked: AtomicBool,
    /// A holder has interrupted the thread for it.
    pub woken: AtomicBool,
}

/// The per-thread signal state (SGN2): the C library's (`libc/src/sig.rs`). All zero is a thread that blocks and has nothing. Atomics because a signal
/// handler runs on the thread in the middle of the code that uses them, and SGN4 writes `pending` from other threads.
#[repr(C)]
pub struct SignalState {
    /// The blocked set.
    pub mask: AtomicU64,
    /// The signals sent to this thread.
    pub pending: AtomicU64,
    /// When each of them was last sent to it, by a count of the process's (the C library's edge-triggered looks at a signalfd).
    pub stamp: [AtomicU64; 64],
    /// The alternate signal stack (`sigaltstack`; SGN3): a size of 0 is none. The C library's signal thread reads it of a thread it has stopped.
    pub altstack_sp: AtomicUsize,
    pub altstack_size: AtomicUsize,
    /// The save area the C library's signal thread made for this thread's frames (0: none; SGN3).
    pub save: AtomicUsize,
    /// Which `fork` child the process is, which tells its parked places from its parent's.
    pub forks: AtomicU32,
    /// Entries made so far: an entry's id, which rises.
    pub serial: AtomicU64,
    /// Handlers running, and those of them on frames the signal thread made (a test hook). One left by a jump is still counted.
    pub running: AtomicU32,
    pub framed: AtomicU32,
    /// The mapping of the stack the thread began on: until `own_hi` is set, `own_lo` is an address on it.
    pub own_lo: AtomicUsize,
    pub own_hi: AtomicUsize,
    /// The thread holds the lock of the C library's table of actions (SGN3): the signal thread then does not take it for a fault of this one.
    pub table: AtomicU32,
    /// How many C library entries the thread is inside (0: the program's own code, or a sleep): no handler runs on the way out of an inner one.
    pub depth: AtomicU32,
    /// What handlers have run since the last clearing: bit 0 one ran, bit 1 one without `SA_RESTART` ran.
    pub ran: AtomicU32,
    /// The C library's locks the thread holds: no handler runs while it holds one.
    pub held: AtomicU32,
    /// A request of the current library call has been answered, so a later one is never given up for a signal.
    pub effect: AtomicU32,
    /// Set by whoever posts a signal or a cancellation to this thread, cleared by the thread as it looks (SGN4, `waitcore::sigpoke`): the
    /// cancellable stubs make no call while it is set, and a wait with nothing else to wait for sleeps on it.
    pub poke: AtomicU32,
    /// The looks that have cleared a set `poke` (`waitcore::sigpoke::clear`).
    pub used_up: AtomicU32,
    /// The handlers this thread has run from a delivery of its own.
    pub handled: AtomicU32,
    /// `pthread_cancel`'s word (SGN4): the C library's bits (asked, disabled, asynchronous, acting).
    pub cancel: AtomicU32,
    /// The thread is inside a server call of a library entry, where `depth` reads 0 so that handlers may run: it is not to be cancelled
    /// there, the entry's frames being above it.
    pub calling: AtomicU32,
    /// A thread of the C library's own (the signal thread, its watchdog).
    pub library: AtomicU32,
    /// The thread has ended its part: a signal for it is dropped.
    pub gone: AtomicU32,
    /// A handle to the thread (MANAGE, WAIT) by which it is interrupted and stopped; 0 for none.
    pub handle: AtomicU64,
    /// The signals a `sigwait` of this thread is waiting for: it takes them although its mask holds them.
    pub awaiting: AtomicU64,
    /// The signals this thread is listed for in the C library's choice of a thread (written under its table's lock).
    pub listed: AtomicU64,
    /// The thread's cleanup handlers, the newest first (`pthread_cleanup_push`; the records lie on the thread's stack).
    pub cleanup: AtomicUsize,
    /// SGN5: the thread sleeps (or is about to) until a wall-clock time: the signal thread interrupts it at a step of the clock.
    pub realwait: AtomicU32,
    /// Counts the wakes for a child this thread has had (it sleeps on it), and how many waits for one it is inside.
    pub child_word: AtomicU32,
    pub child_waits: AtomicU32,
    /// Inside a call that waits under a mask of its own (`sigsuspend`, `ppoll`): the mask that was. The process server is told as
    /// blocked what both block, so that it is never told of less than the mask the call puts back.
    pub masked_was: AtomicU64,
    /// The mask that the wait whose code runs puts back (a handler's `ucontext` says it, and may change it), and whether there is
    /// such a wait (1).
    pub under_mask: AtomicU64,
    pub under_at: AtomicU32,
    /// The record of the wait whose code runs (`libc`'s `WaitRecord`), 0 in the program's own code and in every handler.
    pub in_call: AtomicUsize,
    /// The signals the C library counts this thread as not blocking, in its count of who could take each (SGN7).
    pub counted: AtomicU64,
    /// The ids of the calls the thread keeps parked (at most four), and how many.
    pub parked: [AtomicU64; PARKED],
    pub nparked: AtomicU32,
    // (the two large or seldom used ones are last: what a byte call reads stays near the block's start)
    /// The thread's place among the walks queued for busy streams (`libc`'s `file/lock.rs`, under its list's lock).
    pub walker: Walker,
    /// The C library's entries for the thread's handlers, waits and stream holds (`libc`'s `words.rs`). They lie below the [`Tcb`]
    /// in the block, not in it: they are large, and its size is in every look for it.
    pub records: AtomicPtr<Records>,
    /// An entry may have been made: 0 says there is none, at the price of one load for a call that only asks.
    pub any_entry: AtomicU32,
}

/// The C library's tables. Changed by the thread itself while no handler can run on it, or by the library's signal thread while
/// the thread is stopped in the program's own code (`libc`'s `words.rs`).
#[repr(transparent)]
pub struct Records(pub UnsafeCell<sigwords::table::Tables>);

// SAFETY: the two never change it at once (above).
unsafe impl Sync for Records {}

/// The tables of a [`SignalState`] that is in no thread's block: nothing is put in them.
static NONE: Records = Records(UnsafeCell::new(sigwords::table::Tables::NEW));

/// What lies below the TCB in a thread's block, and is of its size class: the records.
const RECORDS: usize =
    core::mem::size_of::<Records>().next_multiple_of(core::mem::align_of::<Tcb>());

/// The calls a thread may keep parked (the kernel's limit).
pub const PARKED: usize = 4;

impl SignalState {
    pub const fn new() -> Self {
        SignalState {
            mask: AtomicU64::new(0),
            pending: AtomicU64::new(0),
            stamp: [const { AtomicU64::new(0) }; 64],
            altstack_sp: AtomicUsize::new(0),
            altstack_size: AtomicUsize::new(0),
            save: AtomicUsize::new(0),
            records: AtomicPtr::new(core::ptr::addr_of!(NONE).cast_mut()),
            any_entry: AtomicU32::new(0),
            forks: AtomicU32::new(0),
            serial: AtomicU64::new(0),
            running: AtomicU32::new(0),
            framed: AtomicU32::new(0),
            walker: Walker {
                next: AtomicUsize::new(0),
                linked: AtomicBool::new(false),
                woken: AtomicBool::new(false),
            },
            own_lo: AtomicUsize::new(0),
            own_hi: AtomicUsize::new(0),
            table: AtomicU32::new(0),
            depth: AtomicU32::new(0),
            ran: AtomicU32::new(0),
            held: AtomicU32::new(0),
            effect: AtomicU32::new(0),
            parked: [const { AtomicU64::new(0) }; PARKED],
            nparked: AtomicU32::new(0),
            poke: AtomicU32::new(0),
            used_up: AtomicU32::new(0),
            handled: AtomicU32::new(0),
            cancel: AtomicU32::new(0),
            calling: AtomicU32::new(0),
            library: AtomicU32::new(0),
            realwait: AtomicU32::new(0),
            gone: AtomicU32::new(0),
            handle: AtomicU64::new(0),
            awaiting: AtomicU64::new(0),
            listed: AtomicU64::new(0),
            cleanup: AtomicUsize::new(0),
            counted: AtomicU64::new(0),
            child_word: AtomicU32::new(0),
            child_waits: AtomicU32::new(0),
            masked_was: AtomicU64::new(0),
            under_mask: AtomicU64::new(0),
            under_at: AtomicU32::new(0),
            in_call: AtomicUsize::new(0),
        }
    }
}

impl Default for SignalState {
    fn default() -> Self {
        Self::new()
    }
}

/// The thread control block: the `size_of::<Tcb>()` bytes below `tp`.
#[repr(C, align(16))]
pub struct Tcb {
    /// `[generation, block of module 1, ...]`. First, so that `__tls_get_addr` and the loader find it at a fixed offset.
    dtv: AtomicPtr<usize>,
    magic: usize,
    /// The start argument (T244).
    pub start_arg: usize,
    /// The allocation this block is in; null for one on the thread's own stack.
    alloc: *mut u8,
    alloc_size: usize,
    alloc_align: usize,
    // (the next four are written under `THREADS` only)
    prev: *mut Tcb,
    next: *mut Tcb,
    linked: bool,
    /// Made for a thread that entered at the program's entry, which lets go of it in `thread_exit`.
    entry: bool,
    /// The thread's slots in the chunks `add_module` made, newest first.
    chunks: *mut Slot,
    /// What a thread of [`spawn`] runs.
    run: Option<extern "C" fn(usize)>,
    /// The thread's cache of small blocks (`heap`).
    #[cfg(feature = "heap")]
    pub(crate) cache: core::cell::UnsafeCell<crate::heap::ThreadCache>,
    /// The thread's file message buffers (`fs`), kept from call to call (LSC2).
    #[cfg(feature = "heap")]
    pub(crate) buffers: core::cell::UnsafeCell<crate::fs::BufferSlot>,
    pub posix: Posix,
    pub signal: SignalState,
    /// `dlerror`'s (DL7).
    pub dlerror: DlError,
}

/// The longest text `dlerror` keeps, its NUL counted; a longer one is cut.
pub const DL_ERROR: usize = 256;

/// The C library's last failure of a `<dlfcn.h>` call of this thread, for `dlerror`. All zero is none.
#[repr(C)]
pub struct DlError {
    pub text: [u8; DL_ERROR],
    /// Not yet asked for.
    pub pending: bool,
}

/// The header of a slot ([`tls::SLOT_HEADER`] bytes).
#[repr(C)]
struct Slot {
    chunk: *mut Chunk,
    next: *mut Slot,
}

const _: () = assert!(core::mem::size_of::<Slot>() == tls::SLOT_HEADER);

/// The header of a chunk: freed when the last thread with a slot in it has let go (under `THREADS`).
#[repr(C)]
struct Chunk {
    refs: usize,
    size: usize,
    align: usize,
}

/// A module's TLS: its segment and its initial image (`filesz` bytes), which lives as long as the process.
#[derive(Clone, Copy)]
struct Image {
    module: Module,
    at: *const u8,
}

#[cfg(feature = "heap")]
struct Registry {
    threads: *mut Tcb,
    /// The modules added since the process started (ids follow the static ones'). Only ever grows.
    added: falloc::FVec<Image>,
}

#[cfg(feature = "heap")]
// SAFETY: the pointers name blocks that live while they are on the list, and modules' images that live as long as the process; all are reached under the lock.
unsafe impl Send for Registry {}

#[cfg(feature = "heap")]
static THREADS: crate::sync::Mutex<Registry> = crate::sync::Mutex::new(Registry {
    threads: core::ptr::null_mut(),
    added: falloc::FVec::new(),
});

extern "C" {
    /// The program's ELF header, which its first `PT_LOAD` maps (the linker defines it).
    static __ehdr_start: u8;
}

/// The static modules a dynamic loader found (DL1): their number (0: none, the executable's own `PT_TLS` stands) and where their images are. Set once,
/// before the process has a second thread ([`adopt_static`]).
static LOADED: AtomicPtr<Image> = AtomicPtr::new(core::ptr::null_mut());
static LOADED_COUNT: AtomicUsize = AtomicUsize::new(0);

/// The static modules, in id order (id 1 first): what a dynamic loader set, else the executable's own.
fn statics() -> impl Iterator<Item = Image> + Clone {
    let n = LOADED_COUNT.load(Ordering::Acquire);
    let loaded: &'static [Image] = if n == 0 {
        &[]
    } else {
        // SAFETY: `adopt_static` leaked this many images and stored the pointer before the count.
        unsafe { core::slice::from_raw_parts(LOADED.load(Ordering::Acquire), n) }
    };
    let own = if n == 0 { executable() } else { None };
    own.into_iter().chain(loaded.iter().copied())
}

/// The static TLS a dynamic loader found (DL1): `modules` in load order, each with its initial image, which lives as long as the process and is
/// relocated already. The calling thread is given a block laid out by them, in place of the one it entered with (which held no module's).
///
/// # Safety
/// The caller is the process's one thread, no code that uses thread-local storage has run, each `at` is readable for its module's `filesz`, and this
/// is called once.
#[cfg(feature = "heap")]
pub unsafe fn adopt_static(
    modules: impl Iterator<Item = (Module, *const u8)>,
) -> Result<(), falloc::NoMemory> {
    let mut images: falloc::FVec<Image> = falloc::FVec::new();
    for (module, at) in modules {
        images.try_push(Image { module, at })?;
    }
    let n = images.len();
    if n == 0 {
        return Ok(());
    }
    let images = images.leak();
    LOADED.store(images.as_mut_ptr(), Ordering::Release);
    LOADED_COUNT.store(n, Ordering::Release);
    let arg = current().map_or(0, |t| (*t.as_ptr()).start_arg);
    let t = new_thread()?;
    (*t).start_arg = arg;
    (*t).entry = true;
    retire_entry_thread();
    set_thread_pointer(tp_of(t));
    Ok(())
}

/// The executable's TLS module, from its own program headers. A program whose `PT_TLS` makes no sense cannot run.
fn executable() -> Option<Image> {
    let ehdr = core::ptr::addr_of!(__ehdr_start);
    // SAFETY: the ELF header and the program header table it names are mapped with the program's first segment, and never written.
    let phdrs = unsafe {
        let phoff = core::ptr::read_unaligned(ehdr.add(32).cast::<u64>());
        let phnum = core::ptr::read_unaligned(ehdr.add(56).cast::<u16>());
        core::slice::from_raw_parts(ehdr.add(phoff as usize), phnum as usize * tls::PHDR)
    };
    match tls::program_tls(phdrs) {
        Ok(found) => found.map(|(module, at)| Image {
            module,
            // (the offset is from the header to a segment of the program)
            at: ehdr.wrapping_add(at as usize),
        }),
        Err(()) => {
            crate::println!("##PANIC user program: a PT_TLS that makes no sense");
            sys::exit(101)
        }
    }
}

#[cfg(feature = "heap")]
impl Registry {
    /// Every module, in id order (id 1 first).
    fn modules(&self) -> impl Iterator<Item = Image> + Clone + '_ {
        statics().chain(self.added.iter().copied())
    }

    /// Put `t` on the list.
    ///
    /// # Safety
    /// `t` is an initialised block that is on no list and stays until it is unlinked.
    unsafe fn link(&mut self, t: *mut Tcb) {
        (*t).prev = core::ptr::null_mut();
        (*t).next = self.threads;
        (*t).linked = true;
        if !self.threads.is_null() {
            (*self.threads).prev = t;
        }
        self.threads = t;
    }

    /// Take `t` off the list, if it is on it.
    ///
    /// # Safety
    /// `t` is a block that `link` was given, or one that never was.
    unsafe fn unlink(&mut self, t: *mut Tcb) {
        if !(*t).linked {
            return;
        }
        let (prev, next) = ((*t).prev, (*t).next);
        if prev.is_null() {
            self.threads = next;
        } else {
            (*prev).next = next;
        }
        if !next.is_null() {
            (*next).prev = prev;
        }
        (*t).linked = false;
    }
}

fn layout_of(modules: impl Iterator<Item = Image> + Clone) -> Option<ThreadLayout> {
    tls::thread_layout(
        RECORDS + core::mem::size_of::<Tcb>(),
        core::mem::align_of::<Tcb>(),
        modules.map(|i| i.module),
    )
}

/// Copy `image` to `to` and zero the rest of its `memsz` bytes.
///
/// # Safety
/// `to` is writable for `memsz` bytes that nothing else names.
unsafe fn fill(to: *mut u8, image: &Image) {
    core::ptr::copy_nonoverlapping(image.at, to, image.module.filesz);
    core::ptr::write_bytes(
        to.add(image.module.filesz),
        0,
        image.module.memsz - image.module.filesz,
    );
}

/// Make a thread's block in `mem`: the TCB (all zero but what says it is one), the modules' blocks from `tp` and the DTV.
///
/// # Safety
/// `mem` is `layout.size` writable bytes aligned to `layout.align`, and `layout` is [`layout_of`] these `modules`.
unsafe fn init_block(
    mem: *mut u8,
    layout: &ThreadLayout,
    modules: impl Iterator<Item = Image> + Clone,
) -> *mut Tcb {
    let t = mem
        .add(layout.tp - core::mem::size_of::<Tcb>())
        .cast::<Tcb>();
    // (zero is a valid value of every field: null pointers, `None`, an empty `FVec` is written properly below)
    core::ptr::write_bytes(t, 0, 1);
    #[cfg(feature = "heap")]
    {
        core::ptr::write(
            core::ptr::addr_of_mut!((*t).cache),
            core::cell::UnsafeCell::new(crate::heap::ThreadCache::new()),
        );
        core::ptr::write(
            core::ptr::addr_of_mut!((*t).buffers),
            core::cell::UnsafeCell::new(None),
        );
        core::ptr::write(
            core::ptr::addr_of_mut!((*t).posix.more),
            falloc::FVec::new(),
        );
    }
    let records = t.cast::<u8>().sub(RECORDS).cast::<Records>();
    core::ptr::write(
        records,
        Records(UnsafeCell::new(sigwords::table::Tables::NEW)),
    );
    (*t).signal.records = AtomicPtr::new(records);
    core::ptr::write(core::ptr::addr_of_mut!((*t).posix.start), None);
    core::ptr::write(core::ptr::addr_of_mut!((*t).run), None);
    (*t).magic = MAGIC;
    let dtv = mem.add(layout.dtv).cast::<usize>();
    dtv.write(layout.count);
    let mut images = modules.clone();
    tls::walk(layout.tp, modules.map(|i| i.module), |i, _, off| {
        let image = images.next().expect("the walk has one step a module");
        fill(mem.add(off), &image);
        dtv.add(i + 1).write(mem.add(off) as usize);
    });
    (*t).dtv.store(dtv, Ordering::Release);
    t
}

/// What `tp` is for the thread of block `t`.
pub fn tp_of(t: *mut Tcb) -> usize {
    t as usize + core::mem::size_of::<Tcb>()
}

/// The block below a stopped thread's `tp`, if one is there (the C library's signal thread looks for the block of a thread that faulted, SGN3): the
/// magic word is probed with a call the kernel answers for any address, so a `tp` that names nothing is `None` and no fault.
pub fn of_tp(tp: usize) -> Option<core::ptr::NonNull<Tcb>> {
    let t = tp.checked_sub(core::mem::size_of::<Tcb>())?;
    if t == 0 || t % core::mem::align_of::<Tcb>() != 0 {
        return None;
    }
    let t = t as *mut Tcb;
    // (a wait with a deadline that has passed: no sleep; an address that is not mapped is refused)
    let magic = t
        .cast::<u8>()
        .wrapping_add(core::mem::offset_of!(Tcb, magic))
        .cast::<u32>();
    let probe = sys::futex_wait(magic, 0, 0).status();
    if !matches!(
        probe,
        Some(abi::status::Status::TimedOut | abi::status::Status::ShouldWait)
    ) {
        return None;
    }
    // SAFETY: the probe says the word is readable; the block below a `tp` is all one allocation.
    if unsafe { core::ptr::read_volatile(core::ptr::addr_of!((*t).magic)) } != MAGIC {
        return None;
    }
    core::ptr::NonNull::new(t)
}

/// The calling thread's block: `None` for a thread with `tp` 0, or with a `tp` its creator chose that has no block below it (a creator that gives a thread a
/// `tp` of its own points it at memory with room for a [`Tcb`] below, or the thread neither allocates nor asks for its start argument).
pub fn current() -> Option<core::ptr::NonNull<Tcb>> {
    let tp = thread_pointer();
    if tp < core::mem::size_of::<Tcb>() || !tp.is_multiple_of(core::mem::align_of::<Tcb>()) {
        return None;
    }
    let t = (tp - core::mem::size_of::<Tcb>()) as *mut Tcb;
    // SAFETY: a `tp` that is not 0 is a block of this thread's or memory its creator chose (above); the magic word says which.
    let magic = unsafe { core::ptr::read_volatile(core::ptr::addr_of!((*t).magic)) };
    (magic == MAGIC).then(|| core::ptr::NonNull::new(t))?
}

/// Make `t` the calling thread's block (`None`: none).
pub fn set_current(t: Option<core::ptr::NonNull<Tcb>>) {
    set_thread_pointer(t.map_or(0, |t| tp_of(t.as_ptr())));
}

// ---- the entry ----

/// What the carved stack is for.
struct Entry {
    arg: usize,
    layout: ThreadLayout,
    then: extern "C" fn() -> !,
}

core::arch::global_asm!(
    r#"
    .section .text.__tls_carve,"ax",@progbits
    .balign 4
__tls_carve:                    # (bytes, ctx, f): take `bytes` of stack, a page at a time so the guard is met, and call f(mem, ctx)
    sub  t0, sp, a0
    andi t0, t0, -16
    li   t1, 4096
1:  sub  t2, sp, t1
    bltu t2, t0, 2f
    mv   sp, t2
    sd   zero, 0(sp)
    j    1b
2:  mv   sp, t0
    sd   zero, 0(sp)
    mv   a0, sp
    jr   a2
"#
);

extern "C" {
    fn __tls_carve(bytes: usize, ctx: *const u8, f: extern "C" fn(*mut u8, *const u8) -> !) -> !;
}

extern "C" fn entered(mem: *mut u8, ctx: *const u8) -> ! {
    // SAFETY: `ctx` is in the caller's frame, above the stack just taken; `mem` is at least `layout.size + layout.align` bytes of it.
    let entry = unsafe { &*ctx.cast::<Entry>() };
    let mem = mem.wrapping_add((mem as usize).wrapping_neg() & (entry.layout.align - 1));
    // SAFETY: as above; the layout is the static modules'.
    let t = unsafe {
        let t = init_block(mem, &entry.layout, statics());
        (*t).start_arg = entry.arg;
        (*t).entry = true;
        t
    };
    set_thread_pointer(tp_of(t));
    // (a build without a heap has no `add_module`, so no list)
    #[cfg(feature = "heap")]
    {
        let mut reg = THREADS.lock();
        // (a thread started at the entry after modules were added: their blocks come from the heap, as `add_module` gives them)
        if !reg.added.is_empty() {
            let count = reg.modules().count();
            // SAFETY: the one thread is this one, and has none of the added modules.
            if unsafe { install(&reg.added, count, 1, || core::iter::once(t)) }.is_err() {
                drop(reg);
                no_memory()
            }
        }
        // SAFETY: the block is new, and stays on this thread's stack until the thread ends (`retire_entry_thread`).
        unsafe { reg.link(t) };
    }
    (entry.then)()
}

/// There is no memory for the thread-local storage of a thread that already runs (one that entered at the program's entry): it ends, and only it (the
/// process ends with this code if it was the only one).
#[cfg(feature = "heap")]
fn no_memory() -> ! {
    crate::println!("##PANIC user program: no memory for its thread-local storage");
    set_thread_pointer(0);
    sys::thread_exit(101)
}

/// The start of a thread that entered at the program's entry with no `tp`: its block on its own stack, `arg` its start argument, then `then`.
pub(crate) fn enter(arg: usize, then: extern "C" fn() -> !) -> ! {
    let Some(layout) = layout_of(statics()) else {
        crate::println!("##PANIC user program: its thread-local storage does not fit");
        sys::exit(101)
    };
    #[cfg(feature = "heap")]
    if layout.size.saturating_add(layout.align) > CARVE_MAX {
        let Ok(t) = new_thread() else { no_memory() };
        // SAFETY: the block is new and this thread's own.
        unsafe {
            (*t).start_arg = arg;
            (*t).entry = true;
        }
        set_thread_pointer(tp_of(t));
        then()
    }
    let ctx = Entry { arg, layout, then };
    // SAFETY: the stack below is this thread's own and nothing returns through this frame.
    unsafe {
        __tls_carve(
            layout.size + layout.align,
            core::ptr::addr_of!(ctx).cast(),
            entered,
        )
    }
}

/// The calling thread is ending: if its block is one made for it at the program's entry, it leaves the list and gives its cache and slots back. The block is
/// found by being on the list: a `tp` its creator chose is compared as a number and not looked into. A block [`new_thread`] made is retired by whoever
/// made it.
#[cfg(feature = "heap")]
pub(crate) fn retire_entry_thread() {
    let at = thread_pointer().wrapping_sub(core::mem::size_of::<Tcb>());
    // SAFETY: under the lock, for as long as the list is walked.
    let found = unsafe { list(THREADS.lock().threads).find(|&t| t as usize == at) };
    let Some(t) = found else {
        return;
    };
    // SAFETY: a block on the list, and the calling thread's own.
    unsafe {
        if (*t).entry {
            detach_thread(t);
            crate::heap::retire_thread();
            set_thread_pointer(0);
            free_thread(t);
        }
    }
}

// ---- other threads ----

/// A block for a thread about to be made, from the heap, holding every module loaded at this moment; its `tp` is [`tp_of`] it. It is on the list, so a
/// module added from now on reaches it. NO_MEMORY if the heap refuses it.
#[cfg(feature = "heap")]
pub fn new_thread() -> Result<*mut Tcb, falloc::NoMemory> {
    let first = statics().count();
    let (count, layout) = {
        let reg = THREADS.lock();
        (reg.modules().count(), layout_of(reg.modules()))
    };
    let layout = layout.ok_or(falloc::NoMemory)?;
    // (modules are only ever added, so the first `count` stay what they were: each is read under the lock, and the block filled outside it)
    let modules = statics().chain((first..count).map(move |i| THREADS.lock().added[i - first]));
    let of = core::alloc::Layout::from_size_align(layout.size, layout.align)
        .map_err(|_| falloc::NoMemory)?;
    // SAFETY: the size is not 0 (it holds a `Tcb`).
    let mem = unsafe { crate::heap::HEAP.alloc(of) };
    if mem.is_null() {
        return Err(falloc::NoMemory);
    }
    // SAFETY: the allocation is of that layout, which is these modules'; the block is new and stays until `free_thread`.
    let t = unsafe {
        let t = init_block(mem, &layout, modules);
        (*t).alloc = mem;
        (*t).alloc_size = layout.size;
        (*t).alloc_align = layout.align;
        t
    };
    let mut reg = THREADS.lock();
    let now = reg.modules().count();
    // SAFETY: under the lock; the block has the first `count` modules and is on no list yet.
    unsafe {
        // (modules added while it was being filled)
        if now > count
            && install(&reg.added[count - first..], now, 1, || core::iter::once(t)).is_err()
        {
            drop(reg);
            free_thread(t);
            return Err(falloc::NoMemory);
        }
        reg.link(t);
    }
    Ok(t)
}

/// Take the thread of `t` off the list and give back its slots: no module added later reaches it, and its thread-local storage of added modules is gone.
/// Calling it again does nothing.
///
/// # Safety
/// `t` is a block whose thread will touch no thread-local storage of an added module again.
#[cfg(feature = "heap")]
pub unsafe fn detach_thread(t: *mut Tcb) {
    let mut dead: *mut Slot = core::ptr::null_mut();
    {
        let mut reg = THREADS.lock();
        reg.unlink(t);
        let mut s = core::mem::replace(&mut (*t).chunks, core::ptr::null_mut());
        while !s.is_null() {
            let next = (*s).next;
            let c = (*s).chunk;
            (*c).refs -= 1;
            if (*c).refs == 0 {
                // (chained through its slot, to be freed once the lock is let go)
                (*s).next = dead;
                dead = s;
            }
            s = next;
        }
    }
    while !dead.is_null() {
        let (next, c) = ((*dead).next, (*dead).chunk);
        let of = core::alloc::Layout::from_size_align_unchecked((*c).size, (*c).align);
        crate::heap::HEAP.dealloc(c.cast(), of);
        dead = next;
    }
}

/// Free the block [`new_thread`] made.
///
/// # Safety
/// The thread of `t` has let go of it (`tp` no longer points at it) or never ran, and nothing else will reach `t`.
#[cfg(feature = "heap")]
pub unsafe fn free_thread(t: *mut Tcb) {
    detach_thread(t);
    let (mem, size, align) = ((*t).alloc, (*t).alloc_size, (*t).alloc_align);
    if mem.is_null() {
        return; // (a block on a stack is the stack's)
    }
    core::ptr::drop_in_place(t);
    crate::heap::HEAP.dealloc(
        mem,
        core::alloc::Layout::from_size_align_unchecked(size, align),
    );
}

/// In a `fork` child, after [`after_fork`]: give back the block of a thread of the parent's that is not here (the C library's signal thread, SGN3).
/// It is on no list of this process, whatever its copied words say.
///
/// # Safety
/// `t` was made by [`new_thread`] in the parent, was not freed there, and nothing in this process uses it.
#[cfg(feature = "heap")]
pub unsafe fn free_lost_thread(t: *mut Tcb) {
    (*t).linked = false;
    free_thread(t);
}

/// In a `fork` child: the calling thread is the only one. Called while nothing else can hold the lock (`fork` is refused with a second thread).
#[cfg(feature = "heap")]
pub fn after_fork() {
    let mut reg = THREADS.lock();
    reg.threads = core::ptr::null_mut();
    if let Some(t) = current() {
        // SAFETY: the calling thread's own block.
        unsafe { reg.link(t.as_ptr()) };
    }
}

#[cfg(feature = "heap")]
extern "C" fn spawned(t: *mut Tcb) -> ! {
    // SAFETY: `spawn` filled the block before the thread started, and `tp` points past it.
    unsafe {
        if let Some(run) = (*t).run {
            run((*t).start_arg);
        }
        detach_thread(t);
        crate::heap::retire_thread();
        set_thread_pointer(0);
        free_thread(t);
    }
    sys::thread_exit(0)
}

/// A thread of this process that runs `run(arg)` with its own thread-local storage, and ends when `run` returns (its block is freed then; a thread that
/// calls `thread_exit` itself keeps it). The handle returned is the caller's, to wait on and close. NO_MEMORY, or whatever `thread_spawn` refuses.
#[cfg(feature = "heap")]
pub fn spawn(run: extern "C" fn(usize), arg: usize) -> Result<u64, abi::status::Status> {
    use abi::status::Status;
    let t = new_thread().map_err(|_| Status::NoMemory)?;
    // SAFETY: the block is new and its thread not yet made.
    unsafe {
        (*t).run = Some(run);
        (*t).start_arg = arg;
    }
    let me = sys::process_self();
    let r = if me.status == 0 {
        let rec = crate::SpawnArgs {
            entry: spawned as *const () as usize as u64,
            arg: t as u64,
            tp: tp_of(t) as u64,
            ..crate::SpawnArgs::default()
        };
        let r = sys::thread_spawn(me.a1 as u64, &rec);
        sys::handle_close(me.a1 as u64);
        r
    } else {
        me
    };
    if r.status != 0 {
        // SAFETY: the thread was not made.
        unsafe { free_thread(t) };
        return Err(r.status().unwrap_or(Status::InvalidArgs));
    }
    Ok(r.a1 as u64)
}

// ---- modules added while running ----

/// Give each of `threads` (`n` of them) a slot with the blocks of the last of `added` it lacks and a DTV of `count` modules, out of one chunk. Nothing is
/// changed unless the chunk is had.
///
/// # Safety
/// Under `THREADS`; the threads are on the list (or are the caller's own, not on it yet), `n` is their number, and each one's DTV has `count - added.len()` modules.
#[cfg(feature = "heap")]
unsafe fn install<I: Iterator<Item = *mut Tcb>>(
    added: &[Image],
    count: usize,
    n: usize,
    threads: impl Fn() -> I,
) -> Result<(), falloc::NoMemory> {
    if n == 0 {
        return Ok(());
    }
    let modules = added.iter().map(|i| i.module);
    let l = tls::chunk_layout(core::mem::size_of::<Chunk>(), modules.clone(), count, n)
        .ok_or(falloc::NoMemory)?;
    let align = l.align.max(core::mem::align_of::<Chunk>());
    let of = core::alloc::Layout::from_size_align(l.size, align).map_err(|_| falloc::NoMemory)?;
    let mem = crate::heap::HEAP.alloc(of);
    if mem.is_null() {
        return Err(falloc::NoMemory);
    }
    let chunk = mem.cast::<Chunk>();
    chunk.write(Chunk {
        refs: n,
        size: l.size,
        align,
    });
    let had = count - added.len();
    for (k, t) in threads().enumerate() {
        let base = mem.add(l.first + k * l.stride);
        let slot = base.cast::<Slot>();
        slot.write(Slot {
            chunk,
            next: (*t).chunks,
        });
        (*t).chunks = slot;
        let dtv = base.add(l.dtv).cast::<usize>();
        let old = (*t).dtv.load(Ordering::Relaxed);
        dtv.write(count);
        core::ptr::copy_nonoverlapping(old.add(1), dtv.add(1), had);
        tls::walk(tls::SLOT_HEADER, modules.clone(), |i, _, off| {
            if let Some(image) = added.get(i) {
                fill(base.add(off), image);
                dtv.add(had + i + 1).write(base.add(off) as usize);
            }
        });
        // (the old DTV stays: the thread may be reading it; it goes with the thread's block or chunk)
        (*t).dtv.store(dtv, Ordering::Release);
    }
    Ok(())
}

/// The threads on the list from `head`.
///
/// # Safety
/// Under `THREADS` while the iterator is used.
#[cfg(feature = "heap")]
unsafe fn list(head: *mut Tcb) -> impl Iterator<Item = *mut Tcb> {
    core::iter::successors((!head.is_null()).then_some(head), |&t| {
        // SAFETY: `t` is on the list.
        let next = unsafe { (*t).next };
        (!next.is_null()).then_some(next)
    })
}

/// The id [`add_module`] or [`add_modules`] gives the next module: what a dynamic loader relocates against before it adds the module. It holds
/// while nothing else adds one (`dlopen` adds under the loader's lock).
#[cfg(feature = "heap")]
pub fn next_module_id() -> usize {
    THREADS.lock().modules().count() + 1
}

/// A module's TLS to add ([`add_modules`]): its segment, and its initial image (`module.filesz` bytes), which lives as long as the process.
#[derive(Clone, Copy)]
pub struct Added {
    pub module: Module,
    pub image: *const u8,
}

/// Add the TLS of `new` modules to the process (what `dlopen` does before a module can be referred to). Every thread gets their blocks and a DTV
/// that holds them, out of one allocation. Their ids are the returned one and the next ones (for `__tls_get_addr`). NO_MEMORY adds nothing to any
/// thread.
///
/// # Safety
/// Each `image` is readable for its module's `filesz` bytes for the life of the process, and is not written any more.
#[cfg(feature = "heap")]
pub unsafe fn add_modules(new: &[Added]) -> Result<usize, abi::status::Status> {
    use abi::status::Status;
    let mut images = falloc::FVec::new();
    for a in new {
        images
            .try_push(Image {
                module: a.module,
                at: a.image,
            })
            .map_err(|_| Status::NoMemory)?;
    }
    let mut reg = THREADS.lock();
    let first = reg.modules().count() + 1;
    if images.is_empty() {
        return Ok(first);
    }
    reg.added
        .try_reserve(images.len())
        .map_err(|_| Status::NoMemory)?;
    let count = first - 1 + images.len();
    let head = reg.threads;
    // SAFETY: under the lock; every thread on the list has the `first - 1` modules before these.
    unsafe {
        let n = list(head).count();
        install(&images, count, n, || list(head)).map_err(|_| Status::NoMemory)?;
    }
    for &image in images.iter() {
        reg.added.try_push(image).map_err(|_| Status::NoMemory)?; // (room reserved above)
    }
    Ok(first)
}

/// [`add_modules`] of one module: its initial image, `memsz`, `p_align` and `p_vaddr`. Returns its id. INVALID_ARGS for a segment that makes no
/// sense.
#[cfg(feature = "heap")]
pub fn add_module(
    image: &'static [u8],
    memsz: usize,
    align: usize,
    vaddr: usize,
) -> Result<usize, abi::status::Status> {
    let module = Module::new(vaddr as u64, image.len() as u64, memsz as u64, align as u64)
        .ok_or(abi::status::Status::InvalidArgs)?;
    // SAFETY: the image is `'static` and `filesz` bytes long.
    unsafe {
        add_modules(&[Added {
            module,
            image: image.as_ptr(),
        }])
    }
}

/// The argument of `__tls_get_addr`: the pair a `TLS_DTPMOD64` and a `TLS_DTPREL64` fill.
#[repr(C)]
pub struct TlsIndex {
    pub module: usize,
    pub offset: usize,
}

/// The general-dynamic and local-dynamic models' access (RISC-V psABI). It allocates nothing and cannot fail: every thread's DTV holds every module that
/// code can refer to.
///
/// # Safety
/// `index` names a module that was loaded before the calling code could run, and the calling thread has a block.
#[no_mangle]
pub unsafe extern "C" fn __tls_get_addr(index: *const TlsIndex) -> *mut u8 {
    let t = (thread_pointer() - core::mem::size_of::<Tcb>()) as *const Tcb;
    let dtv = (*t).dtv.load(Ordering::Acquire);
    let block = *dtv.add((*index).module);
    // (wrapping: a `DTPREL` word is the offset less the bias, which is negative for a symbol in the first 0x800 bytes)
    block
        .wrapping_add((*index).offset)
        .wrapping_add(tls::DTPREL_BIAS) as *mut u8
}
