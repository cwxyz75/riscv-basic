//! The native runtime for user programs (OS-ARCHITECTURE.md, section 14; S3b): raw
//! syscalls, a `_start` that calls the program's `app_main`, a panic handler, and a
//! small formatted-output and test-reporting layer, all without an allocator.
//!
//! Only builds for the RISC-V user target (it contains `ecall`).
#![no_std]

use abi::status::Status;
use core::arch::asm;
#[cfg(not(feature = "system"))]
use core::arch::global_asm;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub use abi;

#[cfg(feature = "heap")]
pub mod aread;
#[cfg(feature = "heap")]
pub mod blk;
#[cfg(feature = "bundle")]
pub mod bundle;
#[cfg(feature = "heap")]
pub mod clock;
#[cfg(feature = "heap")]
pub mod fs;
#[cfg(all(feature = "heap", not(feature = "system")))]
pub mod heap;
#[cfg(feature = "heap")]
pub mod io;
#[cfg(feature = "heap")]
pub mod launch;
#[cfg(feature = "heap")]
pub mod ldsvc;
pub mod name;
#[cfg(feature = "heap")]
pub mod net;
#[cfg(feature = "heap")]
pub mod paths;
#[cfg(feature = "heap")]
pub mod pid;
#[cfg(feature = "heap")]
pub mod pipeline;
pub mod random;
pub mod ring;
pub mod rpc;
#[cfg(feature = "heap")]
pub mod service;
#[cfg(feature = "heap")]
pub mod spawn;
#[cfg(feature = "heap")]
pub mod startup;
pub mod svc;
#[cfg(feature = "system")]
mod system;
/// What a program of the system set has of the heap's test hooks: its own allocator refuses (`system.rs`).
#[cfg(all(feature = "system", feature = "fault-alloc-refuse-every"))]
pub mod heap {
    pub fn fault_refuse(on: bool) {
        super::system::FAULT_REFUSE.store(on, core::sync::atomic::Ordering::Relaxed);
    }
}
#[cfg(not(feature = "system"))]
pub mod tls;
/// A backtrace by frame pointers.
pub mod trace;

/// The debug resource this process holds (HD4): `sys::debug_write` and `sys::debug_stat` use it. A program gets it from its startup message
/// (`Role::Debug`), and the kernel's `init` and test harness are started with one in theirs (AC1); without one the two calls are refused and print nothing.
pub mod debug {
    use core::sync::atomic::{AtomicU64, Ordering};
    static HANDLE: AtomicU64 = AtomicU64::new(0);

    /// The handle (0: none).
    pub fn handle() -> u64 {
        HANDLE.load(Ordering::Relaxed)
    }

    pub fn set(h: u64) {
        HANDLE.store(h, Ordering::Relaxed);
    }
}

/// The root handles a program was started with (AC1: authority is only ever a handle; there is no call that makes one). The kernel starts `init` and the
/// test harness's `suite` and `crash` with the root job, the root resource and a debug resource in their startup message; `take_from` stores the two
/// that are not the debug resource (that one is `debug`'s), and `job` and `resource` give out a duplicate of each as a result, the way the removed
/// `job_root` and `resource_root` did (BAD_HANDLE when the program has none).
#[cfg(feature = "heap")]
pub mod roots {
    use core::sync::atomic::{AtomicU64, Ordering};
    static JOB: AtomicU64 = AtomicU64::new(0);
    static RESOURCE: AtomicU64 = AtomicU64::new(0);

    /// Keep the handles of `Role::Job` (the root job) and `Role::Resource` (the root resource) of the startup message `env`.
    pub fn take_from(env: &crate::startup::Env) {
        use proto::startup::Role;
        if let Some(h) = env.handle(Role::Job) {
            JOB.store(h, Ordering::Relaxed);
        }
        if let Some(h) = env.handle(Role::Resource) {
            RESOURCE.store(h, Ordering::Relaxed);
        }
    }

    fn dup(h: u64) -> crate::Ret {
        crate::sys::handle_duplicate(h, abi::rights::Rights::SAME.0)
    }

    /// A new handle to the root job (`a1`), or the status of the duplicate.
    pub fn job() -> crate::Ret {
        dup(JOB.load(Ordering::Relaxed))
    }

    /// A new handle to the root resource (`a1`).
    pub fn resource() -> crate::Ret {
        dup(RESOURCE.load(Ordering::Relaxed))
    }
}
pub mod sync;

/// The system surface of `libos.so` (DL8 8C): what the static `rt` of a dynamic program of the system set takes from the library, as `$with` is given it.
/// `system.rs` declares these, `rtcore` defines them and `libos/symbols.txt` lists them at `LIBOS_SYSTEM`. The two sides are of one build: the surface is
/// version-locked to the boot image and is no interface.
#[macro_export]
macro_rules! system_surface {
    ($with:ident) => {
        $with! {
            /// The heap's `alloc`, `dealloc` and `realloc` (`GlobalAlloc`'s, the layout as a size and an alignment); null is no memory.
            fn __libos_sys_alloc(size: usize, align: usize) -> *mut u8;
            fn __libos_sys_free(block: *mut u8, size: usize, align: usize);
            fn __libos_sys_realloc(block: *mut u8, size: usize, align: usize, new_size: usize) -> *mut u8;
            /// Move the startup message the loader read into `env`, an `rt::startup::Env` of `size` bytes: 0; 1 if there is none to take; -1 for a
            /// `size` that is not the library's.
            fn __libos_sys_startup(env: *mut u8, size: usize) -> i32;
            /// The handle of the startup message's namespace entry `prefix` (0: none), asked before the C library's start, which the message is left for. A
            /// program of the system set that starts as a C program (`ping`, `netinfo`) has its services from it.
            fn __libos_sys_namespace(prefix: *const u8, len: usize) -> u64;
            /// Where the system library is mapped (`rt::library::base`).
            fn __libos_sys_libsys_base() -> usize;
            /// A program's end on a panic (`rt::die`), with the modules the loader named in its `##TRACE`.
            fn __libos_sys_panic(text: *const u8, len: usize) -> !;
        }
    };
}

/// The argument record of `process_start` (SYSCALLS.md; `abi::start_record`): 40 bytes, little endian.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct StartArgs {
    pub entry: u64,
    pub sp: u64,
    /// The bootstrap channel end (0 with `start_features::NO_BOOTSTRAP`).
    pub bootstrap: u64,
    pub arg: u64,
    pub features: u64,
}

/// The argument record of `thread_spawn` (SYSCALLS.md): 56 bytes, little endian (a versioned `(ptr, size)` record, AC3). Zero a field to take its default.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SpawnArgs {
    pub entry: u64,
    pub arg: u64,
    pub tp: u64,
    pub stack_bytes: u64,
    pub guard_bytes: u64,
    pub priority: u32,
    pub flags: u32,
    pub sp: u64,
}

/// One record of `port_wait_many` (SYSCALLS.md, `abi::port_packet`): 48 bytes. A signal packet (`kind` 0) is a ready binding's key and the signals observed
/// under its mask, with a zero payload; a user packet (`kind` 1) is what `port_queue` posted: its key, `observed` 0 and the 32 bytes of payload.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PortPacket {
    pub key: u64,
    pub observed: u32,
    pub kind: u32,
    pub payload: [u64; 4],
}

const _: () = assert!(core::mem::size_of::<PortPacket>() == abi::limits::PORT_PACKET_BYTES);

/// The result of a raw syscall: the status code and the result registers (`a3` is written by `channel_read` (the reply id of the request it read, 0 for a plain
/// message) and by `channel_call` and `channel_call_resume` (the id of the call they kept, 0 for none: CALL3) alone; any other call leaves what its wrapper
/// returns, which is meaningless).
#[derive(Debug, Clone, Copy)]
pub struct Ret {
    pub status: i32,
    pub a1: usize,
    pub a2: usize,
    pub a3: usize,
}

impl Ret {
    pub fn status(&self) -> Option<Status> {
        Status::from_code(self.status)
    }
}

/// A raw syscall (SYSCALLS.md, "ABI"). Every call goes through the system library (AB7): the kernel maps `libsys.so` into the process and passes its base
/// in `a2` of the first thread; `_start` reads the library's `.dynsym` into a table of entry points (`library::init`), and this calls the wrapper the table
/// names for `number` (or the library's raw entry for a number it has no wrapper for). The program has no `ecall` of its own.
pub fn syscall(number: usize, args: [usize; 6]) -> Ret {
    // (a load of a word that is written once, unless a test asked for the count)
    if COUNTING.load(Ordering::Relaxed) {
        count_one();
    }
    call(library::entry(number), number, args)
}

/// [`syscall`] through the call's cancellable wrapper (SGN4): nothing is asked of the kernel if the word at `poke` is not zero, and the answer
/// is that of a call interrupted before it began. Only a call of `libsys::CANCELLABLE`.
pub fn syscall_c(number: usize, poke: *const u32, args: [usize; 6]) -> Ret {
    if COUNTING.load(Ordering::Relaxed) {
        count_one();
    }
    // (`a6` is the word's address: the wrapper reads it, and the kernel ignores it)
    call(library::cancellable(number), poke as usize, args)
}

static COUNTING: AtomicBool = AtomicBool::new(false);
static SYSCALLS: AtomicU64 = AtomicU64::new(0);

/// One call of the program's: the C library's own threads (the signal thread and its watchdog, `SignalState::library`), whose calls are
/// there or not with the timing of a signal, are not counted.
#[cold]
fn count_one() {
    // (a program of the system set has no thread of the C library's)
    #[cfg(feature = "system")]
    let library = false;
    #[cfg(not(feature = "system"))]
    let library = tls::current()
        // SAFETY: the block lives as long as the calling thread.
        .is_some_and(|t| unsafe { (*t.as_ptr()).signal.library.load(Ordering::Relaxed) != 0 });
    if !library {
        SYSCALLS.fetch_add(1, Ordering::Relaxed);
    }
}

/// The system calls this process has made through [`syscall`] since the first call of this function, which starts the count: a test
/// takes two readings and subtracts.
pub fn count_syscalls() -> u64 {
    COUNTING.store(true, Ordering::Relaxed);
    SYSCALLS.load(Ordering::Relaxed)
}

/// Call the library's entry point `f` (a wrapper, or `sys_raw`, which takes `number` in `a6`).
fn call(f: usize, number: usize, args: [usize; 6]) -> Ret {
    let (status, a1, a2, a3): (usize, usize, usize, usize);
    // SAFETY: `f` is the address of a wrapper in the library the kernel mapped (read-only, executable); it issues the call and returns, touching only `a7` and
    // the result registers (SYSCALLS.md: the kernel preserves every other register), which `clobber_abi` and the outputs declare. No memory is touched
    // except through pointers the caller passed, which the kernel validates, and the wrapper's own frame below `sp` (`sys_port_wait`'s record, given back
    // before it returns: the asm block does not say `nostack`). (`a6` carries the number for the raw entry, which ignores `a7`.)
    unsafe {
        asm!(
            "jalr {f}",
            f = in(reg) f,
            inlateout("a0") args[0] => status,
            inlateout("a1") args[1] => a1,
            inlateout("a2") args[2] => a2,
            inlateout("a3") args[3] => a3,
            in("a4") args[4],
            in("a5") args[5],
            in("a6") number,
            clobber_abi("C"),
            // (no `nostack`: a library function may use the stack, as `sys_port_wait` does for its one record, T313)
        );
    }
    Ret {
        status: status as i32,
        a1,
        a2,
        a3,
    }
}

/// The system library as the program sees it (AB7).
pub mod library {
    use core::sync::atomic::{AtomicUsize, Ordering};

    /// The address of the wrapper of each call, by number; 0 where the library has none.
    #[allow(clippy::declare_interior_mutable_const)] // (the array's initialiser: each element is its own atomic)
    static ENTRIES: [AtomicUsize; abi::syscall::LIMIT] = {
        const NONE: AtomicUsize = AtomicUsize::new(0);
        [NONE; abi::syscall::LIMIT]
    };
    /// `sys_raw`: the number in `a6`.
    static RAW: AtomicUsize = AtomicUsize::new(0);
    /// The library's own functions, which have no kernel number (`sys_clock_get`, `sys_port_wait`).
    static CLOCK_GET: AtomicUsize = AtomicUsize::new(0);
    static PORT_WAIT: AtomicUsize = AtomicUsize::new(0);
    /// The cancellable wrappers (`sys_<name>_c`, SGN4), by number; 0 where there is none.
    #[allow(clippy::declare_interior_mutable_const)]
    static CANCELLABLE: [AtomicUsize; abi::syscall::LIMIT] = {
        const NONE: AtomicUsize = AtomicUsize::new(0);
        [NONE; abi::syscall::LIMIT]
    };
    static CANCEL_TABLE: AtomicUsize = AtomicUsize::new(0);
    /// `sys_abi_version` (AC1b): the data page's major and minor, no kernel entry.
    static ABI_VERSION: AtomicUsize = AtomicUsize::new(0);
    /// The base the kernel mapped the library at, and the data page's address.
    static BASE: AtomicUsize = AtomicUsize::new(0);
    static DATA: AtomicUsize = AtomicUsize::new(0);

    /// Read the library's symbols from its mapping at `base` (what the kernel passed in `a2`). Returns whether it is the library; a process that was
    /// started without one cannot make a call (nothing here may call `syscall` before this has succeeded).
    pub fn init(base: usize) -> bool {
        if base == 0 {
            return false;
        }
        // SAFETY: the kernel mapped the library's first segment (headers, symbols and code, read-only) at `base`, at least a page of it, and nothing unmaps it.
        let head = unsafe { core::slice::from_raw_parts(base as *const u8, 4096) };
        let Some(len) = libsys::image::image_len(head) else {
            return false;
        };
        // SAFETY: as above, for the segment's whole length (`image_len` read it from the headers the kernel mapped).
        let bytes = unsafe { core::slice::from_raw_parts(base as *const u8, len) };
        let Ok(img) = libsys::Image::new(bytes) else {
            return false;
        };
        for sym in img.symbols() {
            let at = base.wrapping_add(sym.value as usize);
            if sym.name == "sys_raw" {
                RAW.store(at, Ordering::Relaxed);
            } else if sym.name == "libsys_data" {
                DATA.store(at, Ordering::Relaxed);
            } else if sym.name == "sys_clock_get" {
                CLOCK_GET.store(at, Ordering::Relaxed);
            } else if sym.name == "sys_port_wait" {
                PORT_WAIT.store(at, Ordering::Relaxed);
            } else if sym.name == "sys_abi_version" {
                ABI_VERSION.store(at, Ordering::Relaxed);
            } else if sym.name == "sys_cancel_table" {
                CANCEL_TABLE.store(at, Ordering::Relaxed);
            } else if let Some(plain) = sym.name.strip_suffix("_c") {
                if let Some(&(_, n)) = abi::syscall::TABLE
                    .iter()
                    .find(|&&(c, _)| libsys::is_wrapper_of(plain, c))
                {
                    CANCELLABLE[n].store(at, Ordering::Relaxed);
                }
            } else if sym.name.starts_with("sys_") {
                if let Some(&(_, n)) = abi::syscall::TABLE
                    .iter()
                    .find(|&&(c, _)| libsys::is_wrapper_of(sym.name, c))
                {
                    ENTRIES[n].store(at, Ordering::Relaxed);
                }
            }
        }
        BASE.store(base, Ordering::Relaxed);
        RAW.load(Ordering::Relaxed) != 0
    }

    /// Where to call for `number`: its wrapper, else the raw entry. Without a library there is nothing to call: the program stops (`unimp` traps).
    pub fn entry(number: usize) -> usize {
        let f = ENTRIES.get(number).map_or(0, |e| e.load(Ordering::Relaxed));
        let f = if f != 0 {
            f
        } else {
            RAW.load(Ordering::Relaxed)
        };
        if f == 0 {
            // SAFETY: `unimp` raises an illegal-instruction exception: the process dies with it, by design (there is no way to call the kernel).
            unsafe { core::arch::asm!("unimp", options(noreturn)) }
        }
        f
    }

    /// The cancellable wrapper of `number`: the program stops if there is none.
    pub fn cancellable(number: usize) -> usize {
        nonzero(
            CANCELLABLE
                .get(number)
                .map_or(0, |e| e.load(Ordering::Relaxed)),
        )
    }

    /// The stubs' ranges (`sys_cancel_table`): where `pc` is to go if it lies between a stub's check and its `ecall`. It reads the library's
    /// mapped table with no lock.
    pub fn cancel_exit(pc: usize) -> Option<usize> {
        let t = CANCEL_TABLE.load(Ordering::Relaxed);
        if t == 0 {
            return None;
        }
        // SAFETY: the table lies in the library's mapped code segment: a count, then three words a stub.
        let word = |i: usize| unsafe { core::ptr::read_volatile((t + 4 * i) as *const u32) } as i32;
        (0..word(0) as usize).find_map(|i| {
            let at = |k: usize| t.wrapping_add_signed(word(1 + 3 * i + k) as isize);
            (at(0) <= pc && pc <= at(1)).then(|| at(2))
        })
    }

    /// A library function's address, or the stop `entry` makes when there is no library (`unimp`).
    fn nonzero(f: usize) -> usize {
        if f == 0 {
            // SAFETY: `unimp` raises an illegal-instruction exception: the process dies with it, by design.
            unsafe { core::arch::asm!("unimp", options(noreturn)) }
        }
        f
    }

    /// `clock_get`: the library computes it from the data page, with no kernel entry (`a1` the nanoseconds since boot).
    pub fn clock_get() -> crate::Ret {
        crate::call(nonzero(CLOCK_GET.load(Ordering::Relaxed)), 0, [0; 6])
    }

    /// `abi_version`: the kernel's ABI major (`a1`) and minor (`a2`), read from the data page with no kernel entry (AC1b).
    pub fn abi_version() -> crate::Ret {
        crate::call(nonzero(ABI_VERSION.load(Ordering::Relaxed)), 0, [0; 6])
    }

    /// `port_wait(port, deadline_ns)`: the library's wrapper of one `port_wait_many` record of 16 bytes (`a1` the key, `a2` the observed signals): for a port that has
    /// signal packets only. A user packet at its head stays queued and the call is BUFFER_TOO_SMALL (a thread that takes user packets uses `port_wait_many`).
    pub fn port_wait(port: usize, deadline_ns: usize) -> crate::Ret {
        crate::call(
            nonzero(PORT_WAIT.load(Ordering::Relaxed)),
            0,
            [port, deadline_ns, 0, 0, 0, 0],
        )
    }

    /// A call through the library's raw entry, which takes the number as an argument: for a number the library has no wrapper for (the suite's calls with
    /// numbers that are not calls) and for comparing a call that has a wrapper that does not enter the kernel (`clock_get`) with the call itself.
    pub fn raw(number: usize, args: [usize; 6]) -> crate::Ret {
        crate::call(RAW.load(Ordering::Relaxed), number, args)
    }

    /// The base the library is mapped at (0 before `init`).
    pub fn base() -> usize {
        BASE.load(Ordering::Relaxed)
    }

    /// The address of the data page (0 before `init`).
    pub fn data_addr() -> usize {
        DATA.load(Ordering::Relaxed)
    }

    /// The data page the kernel fills, as the library's `libsys_data` symbol places it.
    pub fn page() -> Option<libsys::page::Page> {
        let at = DATA.load(Ordering::Relaxed);
        if at == 0 {
            return None;
        }
        let mut raw = [0u8; libsys::page::WORDS * 8];
        for (i, b) in raw.iter_mut().enumerate() {
            // SAFETY: the data page is mapped read-only next to the library, `WORDS * 8` bytes of it are inside the page.
            *b = unsafe { core::ptr::read_volatile((at + i) as *const u8) };
        }
        libsys::page::Page::from_bytes(&raw)
    }

    /// The text range of the library: from its base to the end of its code (the symbols and code are one segment).
    pub fn text() -> (usize, usize) {
        let base = BASE.load(Ordering::Relaxed);
        if base == 0 {
            return (0, 0);
        }
        // SAFETY: as in `init`.
        let head = unsafe { core::slice::from_raw_parts(base as *const u8, 4096) };
        (base, base + libsys::image::image_len(head).unwrap_or(0))
    }
}

pub mod sys {
    use super::{syscall, Ret, SpawnArgs, StartArgs};

    use abi::syscall::*;

    /// The readings of a job the callers of [`job_usage`] take as a pair, each two fields of the JOB topic (`abi::info::JobInfo`).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Reading {
        /// The usage and the limit of a resource (the job and everything below it).
        Processes,
        Threads,
        Pages,
        Jobs,
        Objects,
        IpcBytes,
        KernelBytes,
        LargePages,
        /// `max_prio` and the real-time budget.
        Sched,
        /// The online harts, in both.
        Processors,
        /// The real-time nanoseconds run in the current window, and the budget.
        RtTime,
        /// The CPU nanoseconds of the job and the jobs below it, and 0.
        CpuTime,
        /// The effective region limit, in both.
        Regions,
        /// The I/O-mapped pages and the vectors: usage and effective limit.
        IoPages,
        IoVectors,
        /// NONPAGED (the job's or an ancestor's), and the job's own flag.
        Nonpaged,
        /// The page limit in force along the job's chain (at most the machine's commit limit) and the room under it (KLIM9).
        PagesInForce,
    }

    impl Reading {
        /// The pair from the record.
        pub fn of(self, r: &abi::info::JobInfo) -> (u64, u64) {
            match self {
                Reading::Processes => (r.processes_used, r.processes_limit),
                Reading::Threads => (r.threads_used, r.threads_limit),
                Reading::Pages => (r.pages_used, r.pages_limit),
                Reading::Jobs => (r.jobs_used, r.jobs_limit),
                Reading::Objects => (r.objects_used, r.objects_limit),
                Reading::IpcBytes => (r.ipc_bytes_used, r.ipc_bytes_limit),
                Reading::KernelBytes => (r.kernel_bytes_used, r.kernel_bytes_limit),
                Reading::LargePages => (r.large_pages_used, r.large_pages_limit),
                Reading::Sched => (r.max_prio, r.rt_budget),
                Reading::Processors => (r.processors, r.processors),
                Reading::RtTime => (r.rt_used, r.rt_budget),
                Reading::CpuTime => (r.cpu_ns, 0),
                Reading::Regions => (r.regions_limit, r.regions_limit),
                Reading::IoPages => (r.io_pages_used, r.io_pages_limit),
                Reading::IoVectors => (r.io_vectors_used, r.io_vectors_limit),
                Reading::Nonpaged => (r.nonpaged, r.nonpaged_own),
                Reading::PagesInForce => (r.pages_in_force, r.pages_room),
            }
        }
    }

    /// Write to the kernel's console with this process's debug resource (HD4): BAD_HANDLE, and nothing printed, when it has none.
    pub fn debug_write(bytes: &[u8]) -> Ret {
        syscall(
            DEBUG_WRITE,
            [
                crate::debug::handle() as usize,
                bytes.as_ptr() as usize,
                bytes.len(),
                0,
                0,
                0,
            ],
        )
    }
    pub fn exit(code: i32) -> ! {
        syscall(PROCESS_EXIT, [code as usize, 0, 0, 0, 0, 0]);
        loop {
            core::hint::spin_loop();
        }
    }
    pub fn thread_yield() -> Ret {
        syscall(THREAD_YIELD, [0; 6])
    }
    /// The kernel clock in nanoseconds since boot (the ABI's unit, SYSCALLS.md "Time").
    pub fn clock_ns() -> u64 {
        crate::library::clock_get().a1 as u64
    }
    /// The kernel clock in **milliseconds** since boot: the convenience unit of the servers and tests (`clock_ns() / 1e6`). Deadlines
    /// built on it (`clock_get() + 500`) are milliseconds too, and the wrappers below convert them to the ABI's nanoseconds.
    pub fn clock_get() -> u64 {
        clock_ns() / abi::time::NS_PER_MS
    }
    /// A deadline in absolute milliseconds as the ABI wants it: 0 (poll) and `u64::MAX` (never) stay, the rest becomes nanoseconds.
    pub fn deadline_ns(ms: u64) -> u64 {
        match ms {
            0 | u64::MAX => ms,
            _ => ms.saturating_mul(abi::time::NS_PER_MS),
        }
    }
    /// A kernel counter (see SYSCALLS.md `debug_stat`): 0 blocking waits entered, 1 waits that were woken
    /// without being satisfied (spurious wakes), 2 threads woken.
    pub fn debug_stat(which: u64) -> u64 {
        let r = syscall(
            DEBUG_STAT,
            [crate::debug::handle() as usize, which as usize, 0, 0, 0, 0],
        );
        // (a refusal leaves `a1` as it was: the selector; 0 for a process with no debug resource)
        if r.status == 0 {
            r.a1 as u64
        } else {
            0
        }
    }
    /// `debug_stat` with an argument (`which` 327 sets the object cap on a test kernel, KSC6): the counter's value.
    pub fn debug_stat2(which: u64, arg: u64) -> u64 {
        let r = syscall(
            DEBUG_STAT,
            [
                crate::debug::handle() as usize,
                which as usize,
                arg as usize,
                0,
                0,
                0,
            ],
        );
        if r.status == 0 {
            r.a1 as u64
        } else {
            0
        }
    }
    /// `memory_pressure_create(resource)`: a memory-pressure object (T320); its level signals are `signals::PRESSURE_NORMAL`, `PRESSURE_LOW` and `PRESSURE_CRITICAL`.
    pub fn memory_pressure_create(resource: u64) -> Ret {
        syscall(MEMORY_PRESSURE_CREATE, [resource as usize, 0, 0, 0, 0, 0])
    }
    // The creating calls that name the job they charge (AC4, SYSCALLS.md P5): each `_in` variant takes the job as its last argument, a job handle with MANAGE, or 0 for
    // the caller's own (which is what the plain wrapper passes).
    /// `channel_create` charged to `job`.
    pub fn channel_create_in(job: u64) -> Ret {
        syscall(CHANNEL_CREATE, [job as usize, 0, 0, 0, 0, 0])
    }
    /// `event_create` charged to `job`.
    pub fn event_create_in(job: u64) -> Ret {
        syscall(EVENT_CREATE, [job as usize, 0, 0, 0, 0, 0])
    }
    /// `socket_create` charged to `job`, with no flags (a plain pair: a pipe, a stream that never holds a rights record). The flags register is passed as 0 explicitly.
    pub fn socket_create_in(job: u64) -> Ret {
        socket_create_flags(job, 0)
    }
    /// `socket_create(job, flags)` (OQ1, OD464): `flags` is 0 or `abi::socket_create_flags::RIGHTS`, a pair whose ends hold rights records. The pair's ends each hold a ring of `abi::limits::SOCKET_RIGHTS_MAX`
    /// records (OQ2); any other flag bit is INVALID_ARGS.
    pub fn socket_create_flags(job: u64, flags: u64) -> Ret {
        syscall(SOCKET_CREATE, [job as usize, flags as usize, 0, 0, 0, 0])
    }
    /// `port_create` charged to `job`.
    pub fn port_create_in(job: u64) -> Ret {
        syscall(PORT_CREATE, [job as usize, 0, 0, 0, 0, 0])
    }
    /// `timer_create` charged to `job` (OF1).
    pub fn timer_create_in(job: u64) -> Ret {
        syscall(TIMER_CREATE, [job as usize, 0, 0, 0, 0, 0])
    }
    /// `pager_create` charged to `job`.
    pub fn pager_create_in(job: u64) -> Ret {
        syscall(PAGER_CREATE, [job as usize, 0, 0, 0, 0, 0])
    }
    /// `pager_create_vmo` charged to `job`.
    pub fn pager_create_vmo_in(pager: u64, key: u64, bytes: u64, flags: u64, job: u64) -> Ret {
        syscall(
            PAGER_CREATE_VMO,
            [
                pager as usize,
                key as usize,
                bytes as usize,
                flags as usize,
                job as usize,
                0,
            ],
        )
    }
    /// `interrupt_create` charged to `job`.
    pub fn interrupt_create_in(resource: u64, irq: u32, job: u64) -> Ret {
        syscall(
            INTERRUPT_CREATE,
            [resource as usize, irq as usize, job as usize, 0, 0, 0],
        )
    }
    /// `memory_pressure_create` charged to `job`.
    pub fn memory_pressure_create_in(resource: u64, job: u64) -> Ret {
        syscall(
            MEMORY_PRESSURE_CREATE,
            [resource as usize, job as usize, 0, 0, 0, 0],
        )
    }
    /// `resource_swap` charged to `job`.
    pub fn resource_swap_in(resource: u64, job: u64) -> Ret {
        syscall(RESOURCE_SWAP, [resource as usize, job as usize, 0, 0, 0, 0])
    }
    /// `vmo_create_physical` charged to `job`.
    pub fn vmo_create_physical_in(resource: u64, pa: u64, bytes: u64, job: u64) -> Ret {
        syscall(
            VMO_CREATE_PHYSICAL,
            [
                resource as usize,
                pa as usize,
                bytes as usize,
                job as usize,
                0,
                0,
            ],
        )
    }
    /// `resource_dtb` charged to `job`.
    pub fn resource_dtb_in(resource: u64, job: u64) -> Ret {
        syscall(RESOURCE_DTB, [resource as usize, job as usize, 0, 0, 0, 0])
    }
    pub fn handle_close(h: u64) -> Ret {
        syscall(HANDLE_CLOSE, [h as usize, 0, 0, 0, 0, 0])
    }
    pub fn handle_duplicate(h: u64, rights: u32) -> Ret {
        syscall(HANDLE_DUPLICATE, [h as usize, rights as usize, 0, 0, 0, 0])
    }
    pub fn handle_replace(h: u64, rights: u32) -> Ret {
        syscall(HANDLE_REPLACE, [h as usize, rights as usize, 0, 0, 0, 0])
    }
    pub fn channel_create() -> Ret {
        syscall(CHANNEL_CREATE, [0; 6])
    }
    pub fn channel_write(
        ch: u64,
        bytes: *const u8,
        nbytes: usize,
        handles: *const u64,
        nhandles: usize,
    ) -> Ret {
        syscall(
            CHANNEL_WRITE,
            [
                ch as usize,
                bytes as usize,
                nbytes,
                handles as usize,
                nhandles,
                0,
            ],
        )
    }
    pub fn channel_read(
        ch: u64,
        bytes: *mut u8,
        max_bytes: usize,
        handles: *mut u64,
        max_handles: usize,
    ) -> Ret {
        syscall(
            CHANNEL_READ,
            [
                ch as usize,
                bytes as usize,
                max_bytes,
                handles as usize,
                max_handles,
                0,
            ],
        )
    }
    /// `channel_read` with the flag PEEK (IPK3): the front message's bytes (at most `max_bytes`) copied, nothing held or taken and no handle moved. `a1` is the message's
    /// whole size, `a2` its handle count.
    pub fn channel_peek(ch: u64, bytes: *mut u8, max_bytes: usize) -> Ret {
        syscall(
            CHANNEL_READ,
            [
                ch as usize,
                bytes as usize,
                max_bytes,
                0,
                0,
                abi::channel_read_flags::PEEK as usize,
            ],
        )
    }
    /// `channel_read` with PEEK and DUP (OQ2, OD466 (2)): the front message's bytes (at most `max_bytes`) copied and its handles **duplicated** into the caller's table, their numbers written to
    /// `handles` in order (0 for a handle without DUPLICATE: skipped); the message stays queued. `a1` is the message's whole size, `a2` its handle count.
    pub fn channel_peek_dup(
        ch: u64,
        bytes: *mut u8,
        max_bytes: usize,
        handles: *mut u64,
        max_handles: usize,
    ) -> Ret {
        syscall(
            CHANNEL_READ,
            [
                ch as usize,
                bytes as usize,
                max_bytes,
                handles as usize,
                max_handles,
                (abi::channel_read_flags::PEEK | abi::channel_read_flags::DUP) as usize,
            ],
        )
    }
    /// [`channel_peek_dup`] of **the first message no read holds whose serial is at least `from`** (OQ4: `channel_read_flags::FROM`, the serial in the bits of the flags from
    /// `SERIAL_SHIFT`; 0 is the front). `a2` is the message's handle count in the low bits and its serial from `SERIAL_SHIFT` up: the next call's `from` is that serial plus one.
    /// SHOULD_WAIT when the queue has no message at or above `from`, whether or not the peer is gone.
    pub fn channel_peek_dup_from(
        ch: u64,
        bytes: *mut u8,
        max_bytes: usize,
        handles: *mut u64,
        max_handles: usize,
        from: u64,
    ) -> Ret {
        let f = abi::channel_read_flags::PEEK
            | abi::channel_read_flags::DUP
            | abi::channel_read_flags::FROM
            | (from << abi::channel_read_flags::SERIAL_SHIFT);
        syscall(
            CHANNEL_READ,
            [
                ch as usize,
                bytes as usize,
                max_bytes,
                handles as usize,
                max_handles,
                f as usize,
            ],
        )
    }
    /// `channel_read` with raw flags (the sixth argument), for the tests of its errors.
    pub fn channel_read_flags(ch: u64, bytes: *mut u8, max_bytes: usize, flags: u64) -> Ret {
        syscall(
            CHANNEL_READ,
            [ch as usize, bytes as usize, max_bytes, 0, 0, flags as usize],
        )
    }
    /// `channel_reply(ch, reply_id, bytes, nbytes, handles, nhandles)` (CALL2): the reply to the call `reply_id` (what `channel_read` returned in `a3` for its
    /// request), staged in the call's record, never in the caller's queue. CALLER_GONE when the call has ended (the handles are closed).
    pub fn channel_reply(
        ch: u64,
        reply_id: u64,
        bytes: *const u8,
        nbytes: usize,
        handles: *const u64,
        nhandles: usize,
    ) -> Ret {
        syscall(
            CHANNEL_REPLY,
            [
                ch as usize,
                reply_id as usize,
                bytes as usize,
                nbytes,
                handles as usize,
                nhandles,
            ],
        )
    }
    /// `channel_set_capacity(channel, bytes)` (KLIM6, OD407 (6)): the capacity of this end's inbound queue, in the cost bytes the receiving job is charged per
    /// message (the bytes, the overhead of the message's entries and its handles). Needs READ on the end (SO_RCVBUF's meaning); at least one maximum message with its
    /// handles (KLIM14: `kcore::ipc::CHANNEL_CAPACITY_MIN`, 74,344 bytes today; below it is INVALID_ARGS), no maximum of its own. Charges nothing: the job's IPC bytes bound what is queued.
    pub fn channel_set_capacity(ch: u64, bytes: u64) -> Ret {
        syscall(
            CHANNEL_SET_CAPACITY,
            [ch as usize, bytes as usize, 0, 0, 0, 0],
        )
    }
    pub fn event_create() -> Ret {
        syscall(EVENT_CREATE, [0; 6])
    }
    /// A timer (OF1), charged to the caller's job: returns its handle. Its slack starts as the calling thread's.
    pub fn timer_create() -> Ret {
        syscall(TIMER_CREATE, [0; 6])
    }
    /// Arm a timer from a record (`abi::timer`: clock, absolute deadline (nanoseconds on the `clock_ns` clock, or the subject's CPU time on a CPU
    /// clock), period (0: one-shot), slack (`abi::timer::SLACK_KEEP`: keep it), flags, subject (a handle of the thread or process whose CPU
    /// clock it is, with INSPECT; 0 on the monotonic clock)), replacing any earlier arming and clearing its signal and count. Needs SET.
    pub fn timer_set_record(timer: u64, record: &[u64; 6]) -> Ret {
        syscall(
            TIMER_SET,
            [
                timer as usize,
                record.as_ptr() as usize,
                core::mem::size_of_val(record),
                0,
                0,
                0,
            ],
        )
    }
    /// Arm a timer on a clock object (CLK1; `clock` needs INSPECT): `deadline` and `period` are wall times, in nanoseconds since 1970, and `flags` is 0
    /// or `abi::timer::CANCEL_ON_SET`. `a2` of the result is the cancelled answer (a step nobody had taken, 0 or 1).
    pub fn timer_set_wall(
        timer: u64,
        clock: u64,
        deadline: u64,
        period: u64,
        slack: u64,
        flags: u64,
    ) -> Ret {
        timer_set_record(
            timer,
            &[
                abi::timer::CLOCK_WALL,
                deadline,
                period,
                slack,
                flags,
                clock,
            ],
        )
    }
    /// A clock object (CLK1), charged to the caller's job: returns its handle.
    pub fn clock_create() -> Ret {
        syscall(CLOCK_CREATE, [0; 6])
    }
    /// `clock_create` charged to `job`.
    pub fn clock_create_in(job: u64) -> Ret {
        syscall(CLOCK_CREATE, [job as usize, 0, 0, 0, 0, 0])
    }
    /// Say how wall time follows from the monotonic clock (`abi::clock`: `offset` in nanoseconds, `ppb`, whether the time jumped); needs SET.
    pub fn clock_set(clock: u64, offset: i64, ppb: i64, step: bool) -> Ret {
        let record = [
            offset as u64,
            ppb as u64,
            if step { abi::clock::STEP } else { 0 },
        ];
        clock_set_raw(
            clock,
            record.as_ptr() as usize,
            core::mem::size_of_val(&record),
        )
    }
    /// `clock_set` with a record of any pointer and size (for the tests of its errors).
    pub fn clock_set_raw(clock: u64, ptr: usize, size: usize) -> Ret {
        syscall(CLOCK_SET, [clock as usize, ptr, size, 0, 0, 0])
    }
    /// `timer_set_record` for the monotonic clock: fire at `deadline` (ns), then every `period` ns (0: once), no later than `slack` ns after.
    pub fn timer_set(timer: u64, deadline: u64, period: u64, slack: u64) -> Ret {
        timer_set_record(
            timer,
            &[abi::timer::CLOCK_MONOTONIC, deadline, period, slack, 0, 0],
        )
    }
    /// Arm a timer on the CPU clock of `subject` (OF2): `clock` is `abi::timer::CLOCK_THREAD_CPU` (a thread handle) or `CLOCK_PROCESS_CPU` (a
    /// process handle), `deadline` an absolute CPU time of the subject in nanoseconds (what `cpu_ns` of its `object_get_info` shows).
    pub fn timer_set_cpu(timer: u64, clock: u64, subject: u64, deadline: u64, period: u64) -> Ret {
        timer_set_record(timer, &[clock, deadline, period, 0, 0, subject])
    }
    /// `timer_set` with a record of any pointer and size (for the tests of its errors).
    pub fn timer_set_raw(timer: u64, ptr: usize, size: usize) -> Ret {
        syscall(TIMER_SET, [timer as usize, ptr, size, 0, 0, 0])
    }
    /// Disarm a timer, clearing its signal and count (needs SET).
    pub fn timer_cancel(timer: u64) -> Ret {
        syscall(TIMER_CANCEL, [timer as usize, 0, 0, 0, 0, 0])
    }
    /// The expirations since the last set or take, cleared (the signal goes down); `a1` of the result (needs SET). `a2` is the cancelled answer of a
    /// `CANCEL_ON_SET` timer on a clock (1: the clock stepped; then `a1` is 0 and the expiry is kept).
    pub fn timer_take(timer: u64) -> Ret {
        syscall(TIMER_TAKE, [timer as usize, 0, 0, 0, 0, 0])
    }
    /// Clear then set user bits (24 to 31) of an event, or of the caller's **own** channel end or socket end (needs SIGNAL; `event_signal` until ABI 40.0).
    pub fn object_signal(h: u64, clear: u32, set: u32) -> Ret {
        syscall(
            OBJECT_SIGNAL,
            [h as usize, clear as usize, set as usize, 0, 0, 0],
        )
    }
    /// Clear then set user bits (24 to 31) of the **other end** of a channel or socket (needs SIGNAL_PEER). PEER_CLOSED with no peer. A set is an edge even
    /// when the bit was up; a bit set before this end closes is seen no later than the close (INVARIANTS K1-ORDER).
    pub fn object_signal_peer(h: u64, clear: u32, set: u32) -> Ret {
        syscall(
            OBJECT_SIGNAL_PEER,
            [h as usize, clear as usize, set as usize, 0, 0, 0],
        )
    }
    pub fn object_signals(h: u64) -> Ret {
        syscall(OBJECT_SIGNALS, [h as usize, 0, 0, 0, 0, 0])
    }
    /// Wait until `signals(h) & mask != 0` or the absolute time `deadline` in **milliseconds** on the `clock_get` clock (0: do not
    /// wait, u64::MAX: forever).
    pub fn object_wait(h: u64, mask: u32, deadline: u64) -> Ret {
        object_wait_ns(h, mask, deadline_ns(deadline))
    }
    /// `object_wait` with the deadline in nanoseconds on the `clock_ns` clock (the ABI's own unit).
    pub fn object_wait_ns(h: u64, mask: u32, deadline: u64) -> Ret {
        syscall(
            OBJECT_WAIT,
            [h as usize, mask as usize, deadline as usize, 0, 0, 0],
        )
    }
    /// `object_wait` of a stream socket end whose READABLE means **at least `bytes` queued** for this wait alone (D32, ABI 41.0; `deadline` in milliseconds as `object_wait`'s):
    /// the end's low-water mark is neither read nor written. `mask` must name READABLE. `flags`: 0 or `abi::wait_flags::CAPPED` (the count is `min(bytes, the end's mark)`).
    pub fn object_wait_bytes(h: u64, mask: u32, bytes: u32, flags: u64, deadline: u64) -> Ret {
        object_wait_bytes_ns(h, mask, bytes, flags, deadline_ns(deadline))
    }
    /// `object_wait_bytes` with the deadline in nanoseconds.
    pub fn object_wait_bytes_ns(h: u64, mask: u32, bytes: u32, flags: u64, deadline: u64) -> Ret {
        syscall(
            OBJECT_WAIT_BYTES,
            [
                h as usize,
                mask as usize,
                deadline as usize,
                bytes as usize,
                flags as usize,
                0,
            ],
        )
    }
    /// [`object_wait`] through the cancellable wrapper (SGN4, [`super::syscall_c`]).
    pub fn object_wait_c(poke: *const u32, h: u64, mask: u32, deadline: u64) -> Ret {
        super::syscall_c(
            OBJECT_WAIT,
            poke,
            [
                h as usize,
                mask as usize,
                deadline_ns(deadline) as usize,
                0,
                0,
                0,
            ],
        )
    }
    /// [`object_wait_bytes`] through the cancellable wrapper.
    pub fn object_wait_bytes_c(
        poke: *const u32,
        h: u64,
        mask: u32,
        bytes: u32,
        flags: u64,
        deadline: u64,
    ) -> Ret {
        super::syscall_c(
            OBJECT_WAIT_BYTES,
            poke,
            [
                h as usize,
                mask as usize,
                deadline_ns(deadline) as usize,
                bytes as usize,
                flags as usize,
                0,
            ],
        )
    }
    /// `object_get_info(handle, topic, buffer, size)` (AC5): `a1` the bytes written (`actual`), `a2` the record's size (`avail`).
    pub fn object_get_info(h: u64, topic: u64, buf: &mut [u8]) -> Ret {
        object_get_info_raw(h, topic, buf.as_mut_ptr() as usize, buf.len())
    }
    /// `object_get_info` with any pointer and size (the tests of the error rows).
    pub fn object_get_info_raw(h: u64, topic: u64, ptr: usize, size: usize) -> Ret {
        syscall(
            OBJECT_GET_INFO,
            [h as usize, topic as usize, ptr, size, 0, 0],
        )
    }
    /// The whole record of `topic` (a buffer of the largest record), or the call's refusal.
    fn record(h: u64, topic: u64) -> Result<[u8; abi::info::MAX_BYTES], Ret> {
        let mut b = [0u8; abi::info::MAX_BYTES];
        let r = object_get_info(h, topic, &mut b);
        if r.status != 0 {
            return Err(r);
        }
        Ok(b)
    }
    /// HANDLE_BASIC: the object's koid, its peer's, its kind and the handle's rights (no right needed).
    pub fn handle_basic(h: u64) -> Result<abi::info::HandleBasic, Ret> {
        record(h, abi::info::HANDLE_BASIC).map(|b| abi::info::HandleBasic::from_bytes(&b))
    }
    /// The MACHINE topic (KLIM9; handle 0, no right): the RAM pages, the commit limit and its room, and the harts online.
    pub fn machine() -> Result<abi::info::MachineInfo, Ret> {
        record(0, abi::info::MACHINE).map(|b| abi::info::MachineInfo::from_bytes(&b))
    }
    /// The VMO topic (INSPECT).
    pub fn vmo_record(h: u64) -> Result<abi::info::VmoInfo, Ret> {
        record(h, abi::info::VMO).map(|b| abi::info::VmoInfo::from_bytes(&b))
    }
    /// The FILE topic (INSPECT, STR20): a File's flags, content size, time of change and holders.
    pub fn file_record(h: u64) -> Result<abi::info::FileInfo, Ret> {
        record(h, abi::info::FILE).map(|b| abi::info::FileInfo::from_bytes(&b))
    }
    /// How many bytes this **VMO or File** holds (`a1`; STR20), for code that takes either (the launcher, `rt::spawn`, libc's `mmap`): a VMO's size (whole pages), a File's content size (the file's length).
    pub fn bytes_held(h: u64) -> Ret {
        match vmo_record(h) {
            Ok(r) => ok(r.size, 0),
            Err(e) if e.status == abi::status::Status::WrongType as i32 => {
                file_record(h).map_or_else(|e| e, |r| ok(r.content_size, 0))
            }
            Err(e) => e,
        }
    }
    /// The PROCESS topic (INSPECT).
    pub fn process_record(h: u64) -> Result<abi::info::ProcessInfo, Ret> {
        record(h, abi::info::PROCESS).map(|b| abi::info::ProcessInfo::from_bytes(&b))
    }
    /// The THREAD topic (INSPECT; handle 0 is the calling thread).
    pub fn thread_record(h: u64) -> Result<abi::info::ThreadInfo, Ret> {
        record(h, abi::info::THREAD).map(|b| abi::info::ThreadInfo::from_bytes(&b))
    }
    /// The CHANNEL topic (INSPECT; KLIM6): the cost queued at the end, the messages queued, and the capacity (what `FIONREAD` and `getsockopt(SO_RCVBUF)` read).
    pub fn channel_record(h: u64) -> Result<abi::info::ChannelInfo, Ret> {
        record(h, abi::info::CHANNEL).map(|b| abi::info::ChannelInfo::from_bytes(&b))
    }
    /// The SOCKET topic (INSPECT; IPK3): the bytes queued for this end, its capacity, the peer's room, the shut-down state and the bytes ever queued and taken at both
    /// ends (what `FIONREAD`, `SIOCOUTQ` and `getsockopt(SO_RCVBUF)` read).
    pub fn socket_record(h: u64) -> Result<abi::info::SocketInfo, Ret> {
        record(h, abi::info::SOCKET).map(|b| abi::info::SocketInfo::from_bytes(&b))
    }
    /// The JOB topic (INSPECT).
    pub fn job_record(h: u64) -> Result<abi::info::JobInfo, Ret> {
        record(h, abi::info::JOB).map(|b| abi::info::JobInfo::from_bytes(&b))
    }
    /// `object_set_name(handle, bytes)` (OF6): replace the object's display name (SET_NAME; handle 0 names the calling thread and needs no right). **A name is for
    /// display only (NM1)**: see [`crate::name`].
    pub fn object_set_name(h: u64, name: &[u8]) -> Ret {
        object_set_name_raw(h, name.as_ptr() as usize, name.len())
    }
    /// `object_set_name` with any pointer and length (the tests of the error rows).
    pub fn object_set_name_raw(h: u64, ptr: usize, len: usize) -> Ret {
        syscall(OBJECT_SET_NAME, [h as usize, ptr, len, 0, 0, 0])
    }
    /// The NAME topic (INSPECT; handle 0 is the calling thread): the display name. **For display only (NM1).**
    pub fn name_record(h: u64) -> Result<abi::info::NameInfo, Ret> {
        let mut b = [0u8; abi::info::NameInfo::BYTES];
        let r = object_get_info(h, abi::info::NAME, &mut b);
        if r.status != 0 {
            return Err(r);
        }
        Ok(abi::info::NameInfo::from_bytes(&b))
    }
    /// The TIMER topic (INSPECT; OF1).
    pub fn timer_record(h: u64) -> Result<abi::info::TimerInfo, Ret> {
        record(h, abi::info::TIMER).map(|b| abi::info::TimerInfo::from_bytes(&b))
    }
    fn ok(a1: u64, a2: u64) -> Ret {
        Ret {
            status: 0,
            a1: a1 as usize,
            a2: a2 as usize,
            a3: 0,
        }
    }
    fn refused(s: abi::status::Status) -> Ret {
        Ret {
            status: s as i32,
            a1: 0,
            a2: 0,
            a3: 0,
        }
    }
    /// The koid of the object `h` names (`a1`) and of its peer (`a2`, 0 for none): HANDLE_BASIC.
    pub fn koids(h: u64) -> Ret {
        handle_basic(h).map_or_else(|e| e, |r| ok(r.koid, r.peer_koid))
    }
    pub fn vmo_create(pages: u64) -> Ret {
        syscall(
            VMO_CREATE,
            [pages.saturating_mul(4096) as usize, 0, 0, 0, 0, 0],
        )
    }
    /// A VMO of `bytes` bytes (rounded up to whole pages), charged to `job` (0: the caller's own), with `flags` (`abi::vmo_flags`).
    pub fn vmo_create_bytes(bytes: u64, job: u64, flags: u64) -> Ret {
        syscall(
            VMO_CREATE,
            [bytes as usize, job as usize, flags as usize, 0, 0, 0],
        )
    }
    /// A VMO whose pages are charged to `job` (a handle with MANAGE) instead of the caller's own.
    pub fn vmo_create_in(pages: u64, job: u64) -> Ret {
        syscall(
            VMO_CREATE,
            [
                pages.saturating_mul(4096) as usize,
                job as usize,
                0,
                0,
                0,
                0,
            ],
        )
    }
    /// A VMO with `flags` (`abi::vmo_flags`: RESIZABLE), charged to `job` (0: the caller's own).
    pub fn vmo_create_flags(pages: u64, job: u64, flags: u64) -> Ret {
        syscall(
            VMO_CREATE,
            [
                pages.saturating_mul(4096) as usize,
                job as usize,
                flags as usize,
                0,
                0,
                0,
            ],
        )
    }
    /// Give back the committed pages of `[offset, offset + len)` of a VMO (needs WRITE; page aligned): every mapping of them goes, and they read as zeros.
    pub fn vmo_decommit(vmo: u64, offset: u64, len: u64) -> Ret {
        syscall(
            VMO_DECOMMIT,
            [vmo as usize, offset as usize, len as usize, 0, 0, 0],
        )
    }
    /// Change the size of a resizable VMO to `bytes` (a multiple of the page size; needs WRITE).
    pub fn vmo_set_size(vmo: u64, bytes: u64) -> Ret {
        syscall(VMO_SET_SIZE, [vmo as usize, bytes as usize, 0, 0, 0, 0])
    }
    /// Add the seals `seals` (`abi::vmo_seals`: SHRINK, GROW, WRITE, SEAL; DSC4) to the ordinary VMO `vmo`, for good (needs WRITE). They bind every holder. INVALID_ARGS for a bit past the four,
    /// NOT_SUPPORTED for a pager's, device or DMA VMO, ACCESS_DENIED once SEAL is set, BAD_STATE for WRITE while a writable mapping lives or of a child whose parent can still be written.
    pub fn vmo_seal(vmo: u64, seals: u64) -> Ret {
        syscall(VMO_SEAL, [vmo as usize, seals as usize, 0, 0, 0, 0])
    }
    /// A copy-on-write child of `bytes` bytes of `vmo` from `offset`, charged to `job` (0: the caller's own): `flags` is `child_flags::SNAPSHOT` or `PRIVATE` (MM8). Returns the handle.
    pub fn vmo_create_child(vmo: u64, offset: u64, bytes: u64, job: u64, flags: u64) -> Ret {
        syscall(
            VMO_CREATE_CHILD,
            [
                vmo as usize,
                offset as usize,
                bytes as usize,
                job as usize,
                flags as usize,
                0,
            ],
        )
    }
    pub fn vmo_read(vmo: u64, offset: u64, buf: *mut u8, len: usize) -> Ret {
        syscall(
            VMO_READ,
            [vmo as usize, offset as usize, buf as usize, len, 0, 0],
        )
    }
    /// `vmo_read_async(vmo, offset, length, job) -> request` (AVR2): a read request (READABLE when complete; closing its handle cancels it). `job` 0 is the caller's own.
    pub fn vmo_read_async(vmo: u64, offset: u64, length: u64, job: u64) -> Ret {
        syscall(
            VMO_READ_ASYNC,
            [
                vmo as usize,
                offset as usize,
                length as usize,
                job as usize,
                0,
                0,
            ],
        )
    }
    /// `vmo_set_content_size(vmo, bytes)` (STR1, ABI 27.2): the byte-exact content size of a VMO (RESIZE on the handle; every VMO has one from its creation, STR18). Nothing is adopted from what the VMO holds; a growth reads as zeros from the old end.
    pub fn vmo_set_content_size(vmo: u64, bytes: u64) -> Ret {
        syscall(
            VMO_SET_CONTENT_SIZE,
            [vmo as usize, bytes as usize, 0, 0, 0, 0],
        )
    }
    /// `file_create(vmo, rights, job) -> file` (STR20, ABI 32.0; `vmo_create_view` before): a **File** over `vmo` (a VMO, never a File), its rights narrowed like a duplicate's and only READ, WRITE, EXECUTE, MAP, INSPECT, DUPLICATE and
    /// TRANSFER; what the file's maker counts as held outside it. `job` 0 is the caller's own.
    pub fn file_create(vmo: u64, rights: u64, job: u64) -> Ret {
        syscall(
            FILE_CREATE,
            [vmo as usize, rights as usize, job as usize, 0, 0, 0],
        )
    }
    /// `file_copy(file, offset, bytes, job, flags) -> file` (STR20, ABI 32.0): a private copy of `bytes` bytes of a File from `offset`, itself a File, charged to `job` (0: the caller's own); `flags` is 0 or
    /// `abi::file_copy_flags::WRITABLE`. Written through a mapping only.
    pub fn file_copy(file: u64, offset: u64, bytes: u64, job: u64, flags: u64) -> Ret {
        syscall(
            FILE_COPY,
            [
                file as usize,
                offset as usize,
                bytes as usize,
                job as usize,
                flags as usize,
                0,
            ],
        )
    }
    /// `vmo_create_maker(vmo, job) -> maker` (STR15, ABI 28.0): a new object on a VMO that has a content size, made the file's maker (RESIZE and DUPLICATE on `vmo`): its handle has the source's rights and WAIT, so its
    /// NO_HOLDERS can be waited for or bound. How an ordinary VMO is claimed, and how a server adopts one it did not make. `job` 0 is the caller's own.
    pub fn vmo_create_maker(vmo: u64, job: u64) -> Ret {
        syscall(VMO_CREATE_MAKER, [vmo as usize, job as usize, 0, 0, 0, 0])
    }
    /// `stream_create(vmo, flags, seek, job) -> stream` (STR1): a stream over a file VMO (`abi::stream::READ`, `WRITE`, `APPEND`), its offset at `seek`. `job` 0 is the caller's own.
    pub fn stream_create(vmo: u64, flags: u64, seek: u64, job: u64) -> Ret {
        syscall(
            STREAM_CREATE,
            [
                vmo as usize,
                flags as usize,
                seek as usize,
                job as usize,
                0,
                0,
            ],
        )
    }
    /// `stream_readv(stream, args, size) -> count` (STR1): `args` is the versioned record `abi::stream::ARGS_BYTES` long (`version, iov, iov_count, offset`).
    pub fn stream_readv(stream: u64, args: *const u64, size: usize) -> Ret {
        syscall(
            STREAM_READV,
            [stream as usize, args as usize, size, 0, 0, 0],
        )
    }
    /// `stream_writev(stream, args, size) -> count` (STR1): as [`stream_readv`].
    pub fn stream_writev(stream: u64, args: *const u64, size: usize) -> Ret {
        syscall(
            STREAM_WRITEV,
            [stream as usize, args as usize, size, 0, 0, 0],
        )
    }
    /// `stream_seek(stream, whence, offset) -> position` (STR1): `whence` is `abi::stream::SEEK_SET`, `SEEK_CUR` or `SEEK_END`, `offset` signed.
    pub fn stream_seek(stream: u64, whence: u64, offset: i64) -> Ret {
        syscall(
            STREAM_SEEK,
            [stream as usize, whence as usize, offset as usize, 0, 0, 0],
        )
    }
    /// `stream_set_flags(stream, flags)` (STR1): APPEND on or off.
    pub fn stream_set_flags(stream: u64, flags: u64) -> Ret {
        syscall(
            STREAM_SET_FLAGS,
            [stream as usize, flags as usize, 0, 0, 0, 0],
        )
    }
    /// One `stream_readv` or `stream_writev` over one buffer, at `offset` (`abi::stream::AT_SEEK`: the stream's own): the bytes moved, or the status.
    pub fn stream_xfer(stream: u64, write: bool, buf: *mut u8, len: usize, offset: u64) -> Ret {
        let iov = [buf as u64, len as u64];
        let args = [abi::stream::ARGS_V1, iov.as_ptr() as u64, 1, offset];
        if write {
            stream_writev(stream, args.as_ptr(), abi::stream::ARGS_BYTES)
        } else {
            stream_readv(stream, args.as_ptr(), abi::stream::ARGS_BYTES)
        }
    }
    /// `vmo_read_result(request, buffer, capacity) -> outcome, actual` (AVR2): `a1` is the read's outcome (0 for OK, else the status code) and `a2` the bytes copied.
    pub fn vmo_read_result(request: u64, buf: *mut u8, capacity: usize) -> Ret {
        syscall(
            VMO_READ_RESULT,
            [request as usize, buf as usize, capacity, 0, 0, 0],
        )
    }
    /// `vmo_read` of `len` bytes in pieces of at most `MAX_MSG_BYTES` (one call takes no more), each a plain `vmo_read` (a page of a pager's VMO that is not there is waited for inside the call, NR1): the
    /// first failing piece's status, or 0. It waits for as long as a pager takes to supply a page of the VMO: a server never calls it on a client's VMO: it makes
    /// read requests (`crate::aread`).
    pub fn vmo_read_all(vmo: u64, offset: u64, buf: &mut [u8]) -> i32 {
        let mut at = 0usize;
        while at < buf.len() {
            let n = (buf.len() - at).min(abi::limits::MAX_MSG_BYTES);
            let r = vmo_read(vmo, offset + at as u64, buf[at..].as_mut_ptr(), n);
            if r.status != 0 {
                return r.status;
            }
            at += n;
        }
        0
    }
    /// `vmo_write` of `buf` in pieces of at most `MAX_MSG_BYTES`, each a plain `vmo_write`: the first failing piece's status, or 0.
    pub fn vmo_write_all(vmo: u64, offset: u64, buf: &[u8]) -> i32 {
        let mut at = 0usize;
        while at < buf.len() {
            let n = (buf.len() - at).min(abi::limits::MAX_MSG_BYTES);
            let r = vmo_write(vmo, offset + at as u64, buf[at..].as_ptr(), n);
            if r.status != 0 {
                return r.status;
            }
            at += n;
        }
        0
    }
    /// Commit pages `[offset, offset + len)` of a VMO now: a RESERVE VMO needs the COMMIT right (its creator's job pays now), an ordinary one WRITE (it
    /// was paid for when it was made).
    pub fn vmo_commit(vmo: u64, offset: u64, len: u64) -> Ret {
        syscall(
            VMO_COMMIT,
            [vmo as usize, offset as usize, len as usize, 0, 0, 0],
        )
    }
    pub fn vmo_write(vmo: u64, offset: u64, buf: *const u8, len: usize) -> Ret {
        syscall(
            VMO_WRITE,
            [vmo as usize, offset as usize, buf as usize, len, 0, 0],
        )
    }
    /// `resource_swap(resource)`: the swap resource, derived from the root resource (MANAGE) (T323, OD253).
    pub fn resource_swap(resource: u64) -> Ret {
        syscall(RESOURCE_SWAP, [resource as usize, 0, 0, 0, 0, 0])
    }
    /// `job_set_nonpaged(swap, job)`: set a job's NONPAGED flag, for good (T323, OD253); `swap` is the swap resource, `job` a job handle with SET_LIMITS.
    pub fn job_set_nonpaged(swap: u64, job: u64) -> Ret {
        syscall(JOB_SET_NONPAGED, [swap as usize, job as usize, 0, 0, 0, 0])
    }
    /// `swap_attach(swap, pager, window, window_pages, slots, scope)`: register `pager` as a swap area (T324, OD254). `window` is a VMO whose first `window_pages` pages
    /// are committed (the kernel pins them), `slots` the area's size in pages, `scope` a job whose pages (and those below it) the area takes, or 0 for every job's.
    pub fn swap_attach(
        swap: u64,
        pager: u64,
        window: u64,
        window_pages: u64,
        slots: u64,
        scope: u64,
    ) -> Ret {
        syscall(
            SWAP_ATTACH,
            [
                swap as usize,
                pager as usize,
                window as usize,
                window_pages as usize,
                slots as usize,
                scope as usize,
            ],
        )
    }
    /// `swap_done(pager, index, status)`: the swap pager says the request that used window page `index` is done (`status` 0: it was) (T324, OD254).
    pub fn swap_done(pager: u64, index: u64, status: i32) -> Ret {
        syscall(
            SWAP_DONE,
            [
                pager as usize,
                index as usize,
                status as i64 as usize,
                0,
                0,
                0,
            ],
        )
    }
    pub fn vmo_create_physical(resource: u64, pa: u64, bytes: u64) -> Ret {
        syscall(
            VMO_CREATE_PHYSICAL,
            [resource as usize, pa as usize, bytes as usize, 0, 0, 0],
        )
    }
    /// A DMA VMO of `pages` zeroed, pinned frames (not promised contiguous), charged to `job` (0: the caller's) (IOMMU-SPEC 4.7).
    pub fn vmo_create_dma_in(resource: u64, pages: u64, job: u64) -> Ret {
        syscall(
            VMO_CREATE_DMA_IN,
            [resource as usize, pages as usize, job as usize, 0, 0, 0],
        )
    }
    /// A device domain for `device_id`, attached at once, paid for by `job` (0: the caller's) (IOMMU-SPEC 4.2).
    pub fn iodomain_create(resource: u64, device_id: u64, job: u64) -> Ret {
        syscall(
            IODOMAIN_CREATE,
            [resource as usize, device_id as usize, job as usize, 0, 0, 0],
        )
    }
    /// Map `pages` pages of a DMA VMO from byte `offset` into the domain: `a1` is the I/O address the kernel chose (4.3).
    pub fn iodomain_map(domain: u64, vmo: u64, offset: u64, pages: u64, access: u64) -> Ret {
        syscall(
            IODOMAIN_MAP,
            [
                domain as usize,
                vmo as usize,
                offset as usize,
                pages as usize,
                access as usize,
                0,
            ],
        )
    }
    /// Remove exactly the mapping `iodomain_map` returned at `io_address` (4.4).
    pub fn iodomain_unmap(domain: u64, io_address: u64, pages: u64) -> Ret {
        syscall(
            IODOMAIN_UNMAP,
            [
                domain as usize,
                io_address as usize,
                pages as usize,
                0,
                0,
                0,
            ],
        )
    }
    /// Detach the device and empty the domain (4.5).
    pub fn iodomain_destroy(domain: u64) -> Ret {
        syscall(IODOMAIN_DESTROY, [domain as usize, 0, 0, 0, 0, 0])
    }
    /// The oldest unread fault: `a1` is cause | direction << 16 | dropped << 32, `a2` the I/O address (7.4).
    pub fn iodomain_fault_read(domain: u64) -> Ret {
        syscall(IODOMAIN_FAULT_READ, [domain as usize, 0, 0, 0, 0, 0])
    }
    /// Grant vector `index` of the domain's device (IOMMU-SPEC 8.3, needs IO_GRANT): `a1` an interrupt handle, `a2` the MSI-X address;
    /// the data word is `abi::iodomain::MSI_DATA`.
    pub fn iodomain_grant_vector(domain: u64, index: u64) -> Ret {
        syscall(
            IODOMAIN_GRANT_VECTOR,
            [domain as usize, index as usize, 0, 0, 0, 0],
        )
    }
    /// Move the interrupt's delivery to the calling hart (8.5; needs MANAGE).
    pub fn interrupt_deliver_here(interrupt: u64) -> Ret {
        syscall(INTERRUPT_DELIVER_HERE, [interrupt as usize, 0, 0, 0, 0, 0])
    }
    /// Choose how a wake picks a hart (PM4): 0 spread (the default), 1 pack (consolidate load on the low harts, so the others idle).
    pub fn system_set_placement(resource: u64, policy: u64) -> Ret {
        syscall(
            SYSTEM_SET_PLACEMENT,
            [resource as usize, policy as usize, 0, 0, 0, 0],
        )
    }
    /// Take hart `index` out of the scheduler (`online` 0) or bring it back (1) (PM1). Returns when it has got there.
    pub fn hart_set_online(resource: u64, index: u64, online: u64) -> Ret {
        syscall(
            HART_SET_ONLINE,
            [resource as usize, index as usize, online as usize, 0, 0, 0],
        )
    }
    /// The state of hart `index` (PM1): 0 offline, 1 starting, 2 online, 3 draining.
    pub fn hart_info(resource: u64, index: u64) -> Ret {
        syscall(HART_INFO, [resource as usize, index as usize, 0, 0, 0, 0])
    }
    /// Suspend the machine to RAM through the firmware (PM3). NOT_SUPPORTED where the firmware has no such extension.
    pub fn system_suspend(resource: u64) -> Ret {
        syscall(SYSTEM_SUSPEND, [resource as usize, 0, 0, 0, 0, 0])
    }
    /// A read-only VMO holding the device tree; `a2` is its length in bytes.
    pub fn resource_dtb(resource: u64) -> Ret {
        syscall(RESOURCE_DTB, [resource as usize, 0, 0, 0, 0, 0])
    }
    /// Sleep if the 32-bit word at `addr` still equals `expected`; `deadline` is an absolute time in milliseconds on the `clock_get`
    /// clock (0: poll, `u64::MAX`: forever). OK when woken, SHOULD_WAIT if the word differed, TIMED_OUT (a word in a page a pager owes is waited for and
    /// read by the kernel, which makes the call again: NR1).
    pub fn futex_wait(addr: *const u32, expected: u32, deadline: u64) -> Ret {
        futex_wait_ns(addr, expected, deadline_ns(deadline))
    }
    /// `futex_wait` with the deadline in nanoseconds.
    pub fn futex_wait_ns(addr: *const u32, expected: u32, deadline: u64) -> Ret {
        syscall(
            FUTEX_WAIT,
            [addr as usize, expected as usize, deadline as usize, 0, 0, 0],
        )
    }
    /// [`futex_wait`] (with flags 0 and bitset 0) or [`futex_wait_ext`] through the cancellable wrapper (SGN4).
    pub fn futex_wait_c(
        poke: *const u32,
        addr: *const u32,
        expected: u32,
        deadline: u64,
        flags: u64,
        bitset: u32,
    ) -> Ret {
        super::syscall_c(
            FUTEX_WAIT,
            poke,
            [
                addr as usize,
                expected as usize,
                deadline_ns(deadline) as usize,
                flags as usize,
                bitset as usize,
                0,
            ],
        )
    }
    /// `futex_wait` with the flags word (`abi::futex_flags`: SHARED, BITSET) and the bitset (used with BITSET; else 0). The deadline is in milliseconds as
    /// `futex_wait`'s (OF4).
    pub fn futex_wait_ext(
        addr: *const u32,
        expected: u32,
        deadline: u64,
        flags: u64,
        bitset: u32,
    ) -> Ret {
        futex_wait_ext_ns(addr, expected, deadline_ns(deadline), flags, bitset)
    }
    /// [`futex_wait_ext`] with the deadline in nanoseconds.
    pub fn futex_wait_ext_ns(
        addr: *const u32,
        expected: u32,
        deadline: u64,
        flags: u64,
        bitset: u32,
    ) -> Ret {
        syscall(
            FUTEX_WAIT,
            [
                addr as usize,
                expected as usize,
                deadline as usize,
                flags as usize,
                bitset as usize,
                0,
            ],
        )
    }
    /// Wake up to `count` threads of this process sleeping on `addr`; returns how many.
    pub fn futex_wake(addr: *const u32, count: u32) -> Ret {
        syscall(FUTEX_WAKE, [addr as usize, count as usize, 0, 0, 0, 0])
    }
    /// `futex_wake` with the flags word and the bitset (OF4). With SHARED the futex is the VMO and the offset of `addr`, and the caller's mapping of it
    /// must be writable (ACCESS_DENIED otherwise); with BITSET only the sleepers whose bitset shares a bit with `bitset` wake.
    pub fn futex_wake_ext(addr: *const u32, count: u32, flags: u64, bitset: u32) -> Ret {
        syscall(
            FUTEX_WAKE,
            [
                addr as usize,
                count as usize,
                flags as usize,
                bitset as usize,
                0,
                0,
            ],
        )
    }
    /// `futex_requeue` (OF4): if the word at `addr1` still equals `expected`, wake up to `wake` of its sleepers and move up to `requeue` of the rest to
    /// `addr2`. `a1` is how many woke and `a2` how many moved. SHOULD_WAIT when the word differed (nothing was done); INVALID_ARGS for one futex twice
    /// or a flag not SHARED; with SHARED both words must be in writable mappings (ACCESS_DENIED) of VMOs of their own (BAD_STATE).
    pub fn futex_requeue(
        addr1: *const u32,
        addr2: *const u32,
        wake: u32,
        requeue: u32,
        expected: u32,
        flags: u64,
    ) -> Ret {
        syscall(
            FUTEX_REQUEUE,
            [
                addr1 as usize,
                addr2 as usize,
                wake as usize,
                requeue as usize,
                expected as usize,
                flags as usize,
            ],
        )
    }
    /// Take the priority-inheritance futex at `addr` (the slow path: user code first tries a compare-and-swap of 0 to its tid, bits 0 to 61 of the
    /// 64-bit word, which is 8-byte aligned: any other address is INVALID_ARGS, OD289); `deadline` in milliseconds as `futex_wait`. OK when the caller owns it. While it waits the owner runs at least at the caller's priority.
    /// NO_MEMORY (the kernel could not make room to queue the caller; nothing changed) means try again.
    pub fn futex_lock_pi(addr: *const u64, deadline: u64) -> Ret {
        futex_lock_pi_ns(addr, deadline_ns(deadline))
    }
    /// `futex_lock_pi` with the deadline in nanoseconds.
    pub fn futex_lock_pi_ns(addr: *const u64, deadline: u64) -> Ret {
        syscall(
            FUTEX_LOCK_PI,
            [addr as usize, deadline as usize, 0, 0, 0, 0],
        )
    }
    /// `futex_lock_pi` with the flags word (SHARED: the futex is the VMO and the offset, and the owner may be a thread of another process that maps the
    /// word writable, OF4). The deadline is in milliseconds as `futex_lock_pi`'s.
    pub fn futex_lock_pi_flags(addr: *const u64, deadline: u64, flags: u64) -> Ret {
        syscall(
            FUTEX_LOCK_PI,
            [
                addr as usize,
                deadline_ns(deadline) as usize,
                flags as usize,
                0,
                0,
                0,
            ],
        )
    }
    /// [`futex_lock_pi_flags`] through the cancellable wrapper (SGN4).
    pub fn futex_lock_pi_c(poke: *const u32, addr: *const u64, deadline: u64, flags: u64) -> Ret {
        super::syscall_c(
            FUTEX_LOCK_PI,
            poke,
            [
                addr as usize,
                deadline_ns(deadline) as usize,
                flags as usize,
                0,
                0,
                0,
            ],
        )
    }
    /// Release the priority-inheritance futex at `addr` (the slow path): the lock goes to the highest-priority waiter, or the word becomes 0.
    pub fn futex_unlock_pi(addr: *const u64) -> Ret {
        syscall(FUTEX_UNLOCK_PI, [addr as usize, 0, 0, 0, 0, 0])
    }
    /// `futex_unlock_pi` with the flags word (SHARED, OF4).
    pub fn futex_unlock_pi_flags(addr: *const u64, flags: u64) -> Ret {
        syscall(FUTEX_UNLOCK_PI, [addr as usize, flags as usize, 0, 0, 0, 0])
    }
    pub fn interrupt_create(resource: u64, irq: u32) -> Ret {
        syscall(
            INTERRUPT_CREATE,
            [resource as usize, irq as usize, 0, 0, 0, 0],
        )
    }
    pub fn interrupt_ack(interrupt: u64) -> Ret {
        syscall(INTERRUPT_ACK, [interrupt as usize, 0, 0, 0, 0, 0])
    }
    /// A VMO's size in bytes (`a1`): the VMO topic.
    pub fn vmo_size(vmo: u64) -> Ret {
        vmo_record(vmo).map_or_else(|e| e, |r| ok(r.size, 0))
    }
    pub fn process_create() -> Ret {
        syscall(PROCESS_CREATE, [0; 6])
    }
    /// A process charged to `job` (a handle with MANAGE) instead of the caller's own job.
    pub fn process_create_in(job: u64) -> Ret {
        syscall(PROCESS_CREATE, [job as usize, 0, 0, 0, 0, 0])
    }
    /// The first version of the limits record (`abi::job_limits::MIN_BYTES`): processes, threads, pages, jobs, objects, ipc bytes, kernel bytes, large pages
    /// (`u64::MAX` means no limit; 0 large pages allows none), in that order. Kernel bytes 0 ([`KERNEL_BYTES_DERIVED`]) is the default: an eighth of the page
    /// limit, in bytes (OD213 (8)). The calls that take it send it as a shorter record, which the kernel zero-extends: no region limit and no I/O limits.
    pub type Limits = [u64; crate::abi::job_limits::V1_WORDS];
    /// The kernel-bytes word of a [`Limits`] that asks for the default (an eighth of the page limit, in bytes).
    pub const KERNEL_BYTES_DERIVED: u64 = 0;
    /// No limit on anything.
    pub const NO_LIMITS: Limits = [u64::MAX; crate::abi::job_limits::V1_WORDS];
    /// The whole limits record (`abi::job_limits::BYTES`, AC3): the first version's words, then `set`, a mask of the `abi::job_limits` bits for the fields that
    /// follow it, which are limits of the job's own only where their bit is set (zero is a limit: no regions, no I/O).
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct JobLimits {
        pub base: Limits,
        pub set: u64,
        pub regions: u64,
        pub io_pages: u64,
        pub io_vectors: u64,
        /// The job's own creation-policy mask (AC4, `abi::deny`).
        pub deny: u64,
    }
    impl JobLimits {
        /// `base` and no limits of the job's own on regions or I/O.
        pub const fn new(base: Limits) -> JobLimits {
            JobLimits {
                base,
                set: 0,
                regions: 0,
                io_pages: 0,
                io_vectors: 0,
                deny: 0,
            }
        }
        /// With the kinds of object in `mask` (`abi::deny`) forbidden to the job and every job below it (AC4). `job_set_limits` never clears a bit.
        pub const fn with_deny(mut self, mask: u64) -> JobLimits {
            self.deny = mask;
            self
        }
        /// With a limit of `n` regions in one address space of the job's processes (PL8).
        pub const fn with_regions(mut self, n: u64) -> JobLimits {
            self.set |= crate::abi::job_limits::REGIONS;
            self.regions = n;
            self
        }
        /// With limits of `pages` I/O-mapped pages and `vectors` interrupt vectors (IOMMU-SPEC 5.3).
        pub const fn with_io(mut self, pages: u64, vectors: u64) -> JobLimits {
            self.set |= crate::abi::job_limits::IO_PAGES | crate::abi::job_limits::IO_VECTORS;
            self.io_pages = pages;
            self.io_vectors = vectors;
            self
        }
    }
    /// A child job of `parent` (MANAGE) with the first version of the limits record (a shorter record than the kernel knows: no region or I/O limit).
    pub fn job_create(parent: u64, limits: &Limits) -> Ret {
        job_create_record(
            parent,
            limits.as_ptr() as usize,
            core::mem::size_of::<Limits>(),
        )
    }
    /// `job_create` with the whole record, including the region limit and the I/O limits.
    pub fn job_create_with(parent: u64, limits: &JobLimits) -> Ret {
        job_create_record(
            parent,
            limits as *const JobLimits as usize,
            core::mem::size_of::<JobLimits>(),
        )
    }
    /// `job_create` with a record of any `size` at `ptr` (a test's, or a caller that builds one of its own).
    pub fn job_create_record(parent: u64, ptr: usize, size: usize) -> Ret {
        syscall(JOB_CREATE, [parent as usize, ptr, size, 0, 0, 0])
    }
    /// Replace a job's limits (SET_LIMITS) with the first version of the record: the region limit and the I/O limits are cleared too.
    pub fn job_set_limits(job: u64, limits: &Limits) -> Ret {
        job_set_limits_record(
            job,
            limits.as_ptr() as usize,
            core::mem::size_of::<Limits>(),
        )
    }
    /// `job_set_limits` with the whole record.
    pub fn job_set_limits_with(job: u64, limits: &JobLimits) -> Ret {
        job_set_limits_record(
            job,
            limits as *const JobLimits as usize,
            core::mem::size_of::<JobLimits>(),
        )
    }
    /// `job_set_limits` with a record of any `size` at `ptr`.
    pub fn job_set_limits_record(job: u64, ptr: usize, size: usize) -> Ret {
        syscall(JOB_SET_LIMITS, [job as usize, ptr, size, 0, 0, 0])
    }
    /// One reading of the JOB topic as a pair (`a1`, `a2`): see [`Reading`].
    pub fn job_usage(job: u64, which: Reading) -> Ret {
        job_record(job).map_or_else(
            |e| e,
            |r| {
                let (x, y) = which.of(&r);
                ok(x, y)
            },
        )
    }
    /// Set a job's scheduling limits (`max_prio`, RT budget in ns per 100 ms window, CPU weight): SET_LIMITS.
    pub fn job_set_sched(job: u64, max_prio: u8, rt_budget_ns: u64, cpu_weight: u32) -> Ret {
        syscall(
            JOB_SET_SCHED,
            [
                job as usize,
                max_prio as usize,
                rt_budget_ns as usize,
                cpu_weight as usize,
                0,
                0,
            ],
        )
    }
    /// Set a thread's base priority (1 to 63) and flags (bit 0: round robin); `thread` 0 is the caller.
    pub fn thread_set_sched(thread: u64, priority: u8, flags: u8) -> Ret {
        syscall(
            THREAD_SET_SCHED,
            [thread as usize, priority as usize, flags as usize, 0, 0, 0],
        )
    }
    /// The priority a pager (`fsd`, `blkd`) runs at (OD395, CONCURRENCY rule 3): beyond the 20 that a launched program's job allows, so that no program the launcher started can keep a page-in or a grant from running.
    pub const PAGER_CEILING: u8 = 21;
    /// Raise the calling thread to [`PAGER_CEILING`] (the first thing a pager's `main` does). `Err(status)` where the job caps below it (ACCESS_DENIED): the caller says so and goes on at the job's maximum.
    pub fn raise_to_pager_ceiling() -> Result<(), i32> {
        let r = thread_set_sched(0, PAGER_CEILING, 0);
        if r.status == 0 {
            Ok(())
        } else {
            Err(r.status)
        }
    }
    /// Set a thread's timer slack alone (`thread_set_sched` with `SLACK` and priority 0: the base priority and the round-robin bit are kept), in nanoseconds with no
    /// maximum, applied from its next sleep; 0 sets what the thread was made with (its creator's slack); `u64::MAX` is INVALID_ARGS. `thread` 0 is the caller.
    pub fn thread_set_slack(thread: u64, slack: u64) -> Ret {
        syscall(
            THREAD_SET_SCHED,
            [
                thread as usize,
                0,
                abi::sched_flags::SLACK as usize,
                slack as usize,
                0,
                0,
            ],
        )
    }
    /// A thread's timer slack as set (`a1`, nanoseconds; 0 once it has ended); handle 0 names the calling thread: the THREAD topic.
    pub fn thread_slack(thread: u64) -> Ret {
        thread_record(thread).map_or_else(|e| e, |r| ok(r.timer_slack, 0))
    }
    pub fn job_kill(job: u64, code: i32) -> Ret {
        syscall(JOB_KILL, [job as usize, code as usize, 0, 0, 0, 0])
    }
    pub fn process_self() -> Ret {
        syscall(PROCESS_SELF, [0; 6])
    }
    pub fn process_map(
        process: u64,
        vmo: u64,
        vaddr: u64,
        vmo_offset: u64,
        length: u64,
        flags: u64,
    ) -> Ret {
        syscall(
            PROCESS_MAP,
            [
                process as usize,
                vmo as usize,
                vaddr as usize,
                vmo_offset as usize,
                length as usize,
                flags as usize,
            ],
        )
    }
    pub fn process_unmap(process: u64, vaddr: u64) -> Ret {
        syscall(
            PROCESS_UNMAP,
            [process as usize, vaddr as usize, 0, 0, 0, 0],
        )
    }
    /// Unmap every page of `[vaddr, vaddr + len)`: holes are fine and mappings are split at the edges (MM7).
    pub fn process_unmap_range(process: u64, vaddr: u64, len: u64) -> Ret {
        syscall(
            PROCESS_UNMAP,
            [process as usize, vaddr as usize, len as usize, 0, 0, 0],
        )
    }
    /// Change the permissions of a fully mapped range (`flags`: R 1, W 2, X 4; MM7).
    pub fn process_protect(process: u64, vaddr: u64, len: u64, flags: u64) -> Ret {
        syscall(
            PROCESS_PROTECT,
            [
                process as usize,
                vaddr as usize,
                len as usize,
                flags as usize,
                0,
                0,
            ],
        )
    }
    /// Map `length` bytes of `vmo` where the kernel chooses; the address is in `a1` (MM7).
    pub fn process_map_anywhere(
        process: u64,
        vmo: u64,
        vmo_offset: u64,
        length: u64,
        flags: u64,
    ) -> Ret {
        process_map(
            process,
            vmo,
            0,
            vmo_offset,
            length,
            flags | abi::map_flags::ANYWHERE,
        )
    }
    /// The mapping at or after `vaddr` (MM7, T208): the record ([`abi::info::MapInfo`], eight words) in `rec`; `a1` is the next base or 0, `a2` the bytes written.
    pub fn process_map_info(process: u64, vaddr: u64, rec: &mut [u64; 8]) -> Ret {
        process_map_info_raw(process, vaddr, rec.as_mut_ptr() as usize, 64)
    }
    /// `process_map_info` for a record of `size` bytes at any pointer: the first `min(size, 64)` bytes are written (a `size` of 56 or less stops short of the committed
    /// pages, which are then not counted: the cheap form, for a walk that wants the layout only). `size` is 8 to 4096.
    pub fn process_map_info_raw(process: u64, vaddr: u64, buf: usize, size: usize) -> Ret {
        syscall(
            PROCESS_MAP_INFO,
            [process as usize, vaddr as usize, buf, size, 0, 0],
        )
    }
    /// `process_sync_icache(process, vaddr, length)` (T208): after writing code through one mapping and before running it through another, make the instruction
    /// fetches of every hart that ran `process`'s space agree with memory (Linux's `riscv_flush_icache`). MAP_INTO. The range must be in the user half; it need not be
    /// mapped.
    pub fn process_sync_icache(process: u64, vaddr: u64, length: u64) -> Ret {
        syscall(
            PROCESS_SYNC_ICACHE,
            [process as usize, vaddr as usize, length as usize, 0, 0, 0],
        )
    }
    /// Map the region of `source` that starts at `vaddr` into `target` at the same address: `clone_mode::SHARE` or `SNAPSHOT` (MM8).
    pub fn process_clone_region(source: u64, target: u64, vaddr: u64, mode: u64) -> Ret {
        syscall(
            PROCESS_CLONE_REGION,
            [
                source as usize,
                target as usize,
                vaddr as usize,
                mode as usize,
                0,
                0,
            ],
        )
    }
    /// Copy every handle of `source` that has DUPLICATE into the same slot, generation and rights of `target`'s empty handle table (OD235 (5)).
    pub fn process_clone_handles(source: u64, target: u64) -> Ret {
        syscall(
            PROCESS_CLONE_HANDLES,
            [source as usize, target as usize, 0, 0, 0, 0],
        )
    }
    pub fn process_start(process: u64, entry: u64, sp: u64, bootstrap: u64, arg: u64) -> Ret {
        process_start_features(process, entry, sp, bootstrap, arg, 0)
    }
    /// `process_start` with the `features` word (HD5): `start_features::NO_BOOTSTRAP` starts a process whose handles `process_clone_handles` copied, with
    /// no bootstrap channel (`bootstrap` must be 0; OD238).
    pub fn process_start_features(
        process: u64,
        entry: u64,
        sp: u64,
        bootstrap: u64,
        arg: u64,
        features: u64,
    ) -> Ret {
        let rec = StartArgs {
            entry,
            sp,
            bootstrap,
            arg,
            features,
        };
        process_start_record(
            process,
            &rec as *const StartArgs as usize,
            core::mem::size_of::<StartArgs>(),
        )
    }
    /// `process_start` with a record of any `size` at `ptr` (a test's, or a caller that builds one of its own; AC3).
    pub fn process_start_record(process: u64, ptr: usize, size: usize) -> Ret {
        syscall(PROCESS_START, [process as usize, ptr, size, 0, 0, 0])
    }
    /// `socket_create` charged to the caller's own job, with no flags: `socket_create_in(0)`.
    pub fn socket_create() -> Ret {
        socket_create_in(0)
    }
    /// `socket_write(socket, bytes, len, 0)`: as much of the bytes as fit (a short write), at most `abi::limits::SOCKET_IO_MAX`.
    pub fn socket_write(socket: u64, bytes: *const u8, len: usize) -> Ret {
        socket_write_flags(socket, bytes, len, 0)
    }
    /// `socket_write(socket, bytes, len, flags)` (IPK2): with `abi::socket_write_flags::ATOMIC`, at most `abi::limits::PIPE_BUF` bytes are queued whole or none (SHOULD_WAIT).
    pub fn socket_write_flags(socket: u64, bytes: *const u8, len: usize, flags: u64) -> Ret {
        syscall(
            SOCKET_WRITE,
            [socket as usize, bytes as usize, len, flags as usize, 0, 0],
        )
    }
    /// `socket_set_capacity(socket, bytes, 0)` (IPK2): the capacity of this end's inbound data, rounded up to a whole page; needs READ on the end; at least one page
    /// (`abi::limits::SOCKET_PAGE`), no maximum. The pages are charged to the end's maker as they are taken, not when the capacity is set.
    pub fn socket_set_capacity(socket: u64, bytes: u64) -> Ret {
        socket_set_capacity_flags(socket, bytes, 0)
    }
    /// `socket_set_capacity(socket, bytes, flags)` (T406): with `abi::socket_capacity_flags::PEER` the capacity of the **peer's** inbound queue, as a writer sizes a pipe: needs
    /// WRITE on the end, at most `abi::limits::SOCKET_PEER_CAPACITY_MAX`; PEER_CLOSED with no peer.
    pub fn socket_set_capacity_flags(socket: u64, bytes: u64, flags: u64) -> Ret {
        syscall(
            SOCKET_SET_CAPACITY,
            [socket as usize, bytes as usize, flags as usize, 0, 0, 0],
        )
    }
    /// `socket_set_watermark(socket, bytes)` (T410): this end's low-water mark (`SO_RCVLOWAT`): its READABLE rises only once `bytes` are queued, or the stream has ended,
    /// or the peer can write no more. Needs READ; `bytes` at least 1.
    pub fn socket_set_watermark(socket: u64, bytes: u64) -> Ret {
        syscall(
            SOCKET_SET_WATERMARK,
            [socket as usize, bytes as usize, 0, 0, 0, 0],
        )
    }
    pub fn socket_read(socket: u64, buf: *mut u8, max: usize) -> Ret {
        syscall(SOCKET_READ, [socket as usize, buf as usize, max, 0, 0, 0])
    }
    /// `socket_readv(socket, args, size)` (IPK3): `args` is the versioned record `abi::socket_vec::ARGS_BYTES` long (`version, iov, iov_count, flags`); `flags` may be
    /// `abi::socket_read_flags::PEEK` and `RIGHTS`. The result is the bytes read in `a1`; **`a2` is the
    /// rights handle** a read with `abi::socket_read_flags::RIGHTS` returns (OQ1, OD464: 0 for none), which the kernel writes only for a read that named the flag (OQ2): the handle of the record the read took, 0 for none, and for a PEEK a duplicate of it,
    /// or `abi::socket_read_flags::PEEK_REFUSED` when the record's handle may not be duplicated; a caller reads `a2` only of a read that named the flag.
    pub fn socket_readv(socket: u64, args: *const u64, size: usize) -> Ret {
        syscall(
            SOCKET_READV,
            [socket as usize, args as usize, size, 0, 0, 0],
        )
    }
    /// `socket_writev(socket, args, size, rights)` (IPK3, OQ1): as [`socket_readv`]; `flags` may be `abi::socket_write_flags::ATOMIC`. `rights` is 0 or a handle to queue as a rights
    /// record with the bytes (OD464): every caller that sends no handle passes 0 (the register is always written, never left over).
    pub fn socket_writev(socket: u64, args: *const u64, size: usize, rights: u64) -> Ret {
        syscall(
            SOCKET_WRITEV,
            [socket as usize, args as usize, size, rights as usize, 0, 0],
        )
    }
    /// One `socket_readv` or `socket_writev` over the buffers `iov` (`(pointer, length)` pairs) with `flags`: the bytes moved, or the status.
    pub fn socket_xferv(socket: u64, write: bool, iov: &[[u64; 2]], flags: u64) -> Ret {
        let args = [
            abi::socket_vec::ARGS_V1,
            iov.as_ptr() as u64,
            iov.len() as u64,
            flags,
        ];
        if write {
            socket_writev(socket, args.as_ptr(), abi::socket_vec::ARGS_BYTES, 0)
        } else {
            socket_readv(socket, args.as_ptr(), abi::socket_vec::ARGS_BYTES)
        }
    }
    /// One `socket_writev` over the buffers `iov` that queues `rights` (a handle: 0 for none) as a rights record with the bytes it writes (OD464): the bytes written in `a1` (at least one when
    /// `rights` is not 0; a short write keeps the record with the bytes it took). A refusal leaves the handle where it was.
    pub fn socket_writev_rights(socket: u64, iov: &[[u64; 2]], flags: u64, rights: u64) -> Ret {
        let args = [
            abi::socket_vec::ARGS_V1,
            iov.as_ptr() as u64,
            iov.len() as u64,
            flags,
        ];
        socket_writev(socket, args.as_ptr(), abi::socket_vec::ARGS_BYTES, rights)
    }
    /// `socket_read` with the flag PEEK, over one buffer: the bytes copied, none taken.
    pub fn socket_peek(socket: u64, buf: *mut u8, max: usize) -> Ret {
        socket_xferv(
            socket,
            false,
            &[[buf as u64, max as u64]],
            abi::socket_read_flags::PEEK,
        )
    }
    /// `socket_shutdown(socket, how)` (SC3): `how` is [`abi::socket_shutdown_how`]'s WRITE, READ or both.
    pub fn socket_shutdown(socket: u64, how: u64) -> Ret {
        syscall(SOCKET_SHUTDOWN, [socket as usize, how as usize, 0, 0, 0, 0])
    }
    pub fn port_create() -> Ret {
        syscall(PORT_CREATE, [0; 6])
    }
    /// A port with a concurrency limit of `limit` (1 to `abi::limits::PORT_LIMIT_MAX`; IPF2).
    pub fn port_create_limited(limit: u32) -> Ret {
        syscall(
            PORT_CREATE,
            [
                0,
                abi::port_create_flags::LIMIT as usize,
                limit as usize,
                0,
                0,
                0,
            ],
        )
    }
    pub fn port_bind(port: u64, object: u64, mask: u32, key: u64) -> Ret {
        syscall(
            PORT_BIND,
            [
                port as usize,
                object as usize,
                mask as usize,
                key as usize,
                0,
                0,
            ],
        )
    }
    /// `port_bind` with flags (`abi::port_flags::ONESHOT`, `abi::port_flags::EDGE`).
    pub fn port_bind_flags(port: u64, object: u64, mask: u32, key: u64, flags: u64) -> Ret {
        syscall(
            PORT_BIND,
            [
                port as usize,
                object as usize,
                mask as usize,
                key as usize,
                flags as usize,
                0,
            ],
        )
    }
    /// `port_bind` of a stream socket end with the binding's own byte count (`abi::port_flags::BYTES`, D32, ABI 41.0): its READABLE means at least `bytes` are queued (or the stream
    /// has ended, or the peer can add no more), whatever the end's low-water mark. `flags` is the other flags (`ONESHOT`, `EDGE`).
    pub fn port_bind_bytes(
        port: u64,
        object: u64,
        mask: u32,
        key: u64,
        flags: u64,
        bytes: u32,
    ) -> Ret {
        syscall(
            PORT_BIND,
            [
                port as usize,
                object as usize,
                mask as usize,
                key as usize,
                (flags | abi::port_flags::BYTES) as usize,
                bytes as usize,
            ],
        )
    }
    pub fn port_rearm(port: u64, key: u64) -> Ret {
        syscall(PORT_REARM, [port as usize, key as usize, 0, 0, 0, 0])
    }
    pub fn port_unbind(port: u64, key: u64) -> Ret {
        syscall(PORT_UNBIND, [port as usize, key as usize, 0, 0, 0, 0])
    }
    /// Wait for a binding to be ready; `deadline` in absolute milliseconds as for `object_wait`.
    pub fn port_wait(port: u64, deadline: u64) -> Ret {
        port_wait_ns(port, deadline_ns(deadline))
    }
    /// Wait for something to be ready (a binding, or a user packet) and take up to `buf.len()` (1 to 64) items at once, oldest first, as 48-byte records
    /// (`PortPacket`); `deadline` as for `port_wait`. `a1` of the result is how many records were written.
    pub fn port_wait_many(port: u64, buf: &mut [super::PortPacket], deadline: u64) -> Ret {
        port_wait_many_ns(port, buf, deadline_ns(deadline))
    }
    /// [`port_wait_many`] with the deadline in nanoseconds.
    pub fn port_wait_many_ns(port: u64, buf: &mut [super::PortPacket], deadline: u64) -> Ret {
        syscall(
            PORT_WAIT_MANY,
            [
                port as usize,
                buf.as_mut_ptr() as usize,
                buf.len(),
                deadline as usize,
                core::mem::size_of::<super::PortPacket>(),
                0,
            ],
        )
    }
    /// [`port_wait_many`] through the cancellable wrapper (SGN4).
    pub fn port_wait_many_c(
        poke: *const u32,
        port: u64,
        buf: &mut [super::PortPacket],
        deadline: u64,
    ) -> Ret {
        super::syscall_c(
            PORT_WAIT_MANY,
            poke,
            [
                port as usize,
                buf.as_mut_ptr() as usize,
                buf.len(),
                deadline_ns(deadline) as usize,
                core::mem::size_of::<super::PortPacket>(),
                0,
            ],
        )
    }
    /// `channel_reply_wait` (IPF1): write `bytes` and `handles` to channel `ch`, then wait on `port` for up to `buf.len()` packets as
    /// `port_wait_many` does (`deadline` as for it). The write's errors come first and nothing is waited for. `a1` is how many packets were written,
    /// `a2` 1 when the message was sent (the status is then the wait's) and 0 when it was not.
    pub fn channel_reply_wait(
        ch: u64,
        bytes: &[u8],
        handles: &[u64],
        port: u64,
        buf: &mut [super::PortPacket],
        deadline: u64,
    ) -> Ret {
        channel_reply_wait_id(ch, 0, bytes, handles, port, buf, deadline)
    }
    /// `channel_reply_wait` whose write half is `channel_reply(ch, reply_id, ...)` when `reply_id` is not zero (CALL2: the record's `REPLY_ID` word).
    pub fn channel_reply_wait_id(
        ch: u64,
        reply_id: u64,
        bytes: &[u8],
        handles: &[u64],
        port: u64,
        buf: &mut [super::PortPacket],
        deadline: u64,
    ) -> Ret {
        use abi::reply_wait as w;
        let mut record = [0u64; w::WORDS];
        for (at, v) in [
            (w::CHANNEL, ch),
            (w::BYTES, bytes.as_ptr() as u64),
            (w::NBYTES, bytes.len() as u64),
            (w::HANDLES, handles.as_ptr() as u64),
            (w::NHANDLES, handles.len() as u64),
            (w::REPLY_ID, reply_id),
            (w::PORT, port),
            (w::BUFFER, buf.as_mut_ptr() as u64),
            (w::CAPACITY, buf.len() as u64),
            (w::DEADLINE, deadline_ns(deadline)),
            (
                w::RECORD_SIZE,
                core::mem::size_of::<super::PortPacket>() as u64,
            ),
        ] {
            if let Some(word) = record.get_mut(at) {
                *word = v;
            }
        }
        syscall(
            CHANNEL_REPLY_WAIT,
            [
                record.as_ptr() as usize,
                core::mem::size_of_val(&record),
                0,
                0,
                0,
                0,
            ],
        )
    }
    /// `port_wait_many` with the record size given (the versioned record, `abi::limits::PORT_PACKET_MIN` to `PORT_PACKET_MAX_RECORD`) over raw memory:
    /// `capacity` records of `record_size` bytes at `buffer`.
    pub fn port_wait_many_sized(
        port: u64,
        buffer: *mut u8,
        capacity: usize,
        record_size: usize,
        deadline: u64,
    ) -> Ret {
        syscall(
            PORT_WAIT_MANY,
            [
                port as usize,
                buffer as usize,
                capacity,
                deadline_ns(deadline) as usize,
                record_size,
                0,
            ],
        )
    }
    /// `port_queue(port, key, payload)` (OF3): post a user packet, the key and 32 bytes of payload (four words, little endian), charged to the port's job.
    pub fn port_queue(port: u64, key: u64, payload: [u64; 4]) -> Ret {
        syscall(
            PORT_QUEUE,
            [
                port as usize,
                key as usize,
                payload[0] as usize,
                payload[1] as usize,
                payload[2] as usize,
                payload[3] as usize,
            ],
        )
    }
    /// `port_wait` with the deadline in nanoseconds.
    pub fn port_wait_ns(port: u64, deadline: u64) -> Ret {
        crate::library::port_wait(port as usize, deadline as usize)
    }
    /// A thread on a stack the caller provides (`thread_spawn` with CALLER_STACK; the call `thread_create` is gone, AB5): it starts at
    /// `entry` with `a0 = arg` and `sp` as given. `a1` of the result is its handle, `a2` its tid.
    pub fn thread_on_stack(process: u64, entry: u64, sp: u64, arg: u64) -> Ret {
        let rec = SpawnArgs {
            entry,
            arg,
            flags: abi::spawn::CALLER_STACK,
            sp,
            ..SpawnArgs::default()
        };
        thread_spawn(process, &rec)
    }
    /// Create and start a thread (SYSCALLS.md `thread_spawn`): `a1` is its handle (0 if detached), `a2` its tid.
    pub fn thread_spawn(process: u64, rec: &SpawnArgs) -> Ret {
        thread_spawn_record(
            process,
            rec as *const SpawnArgs as usize,
            core::mem::size_of::<SpawnArgs>(),
        )
    }
    /// `thread_spawn` with a record of any `size` at `ptr` (a test's, or a caller that builds one of its own; AC3).
    pub fn thread_spawn_record(process: u64, ptr: usize, size: usize) -> Ret {
        syscall(THREAD_SPAWN, [process as usize, ptr, size, 0, 0, 0])
    }
    /// The user end of the channel the exceptions of `process`'s threads are delivered on (EX2; needs EXCEPTION): a message of
    /// `abi::exception::MESSAGE_BYTES` bytes with two handles (the thread, the exception) per fault the kernel cannot resolve.
    pub fn process_exception_channel(process: u64) -> Ret {
        syscall(PROCESS_EXCEPTION_CHANNEL, [process as usize, 0, 0, 0, 0, 0])
    }
    /// The same for the processes of `job` (and of the jobs below it) that have no channel of their own.
    pub fn job_exception_channel(job: u64) -> Ret {
        syscall(JOB_EXCEPTION_CHANNEL, [job as usize, 0, 0, 0, 0, 0])
    }
    /// A pager (MM9): returns the pager handle (a1) and the user end of the channel the kernel writes its page requests on (a2), each
    /// `abi::pager::REQUEST_BYTES` bytes: key, byte offset, byte length, kind, who (0, except a GRANT a fault made: `abi::pager::BY_FAULT`, STR26).
    pub fn pager_create() -> Ret {
        syscall(PAGER_CREATE, [0; 6])
    }
    /// A **file** VMO of `bytes` bytes of content whose pages `pager` supplies (needs MANAGE on the pager; STR22). Its handle has every VMO right but COMMIT and TRANSFER (it cannot be sent); touching a page
    /// nobody supplied asks the pager for it (the key goes in the request) and waits; a page goes dirty only with the pager's grant. `flags` is `abi::vmo_flags::WRITER_PAYS` or 0.
    pub fn pager_create_vmo(pager: u64, key: u64, bytes: u64, flags: u64) -> Ret {
        syscall(
            PAGER_CREATE_VMO,
            [
                pager as usize,
                key as usize,
                bytes as usize,
                flags as usize,
                0,
                0,
            ],
        )
    }
    /// Move `length` bytes of `source` (committed pages of an anonymous VMO, WRITE) from `source_offset` to `vmo` at `offset`; the threads
    /// waiting for those pages go on.
    pub fn pager_supply(
        pager: u64,
        vmo: u64,
        offset: u64,
        length: u64,
        source: u64,
        source_offset: u64,
    ) -> Ret {
        syscall(
            PAGER_SUPPLY,
            [
                pager as usize,
                vmo as usize,
                offset as usize,
                length as usize,
                source as usize,
                source_offset as usize,
            ],
        )
    }
    /// The pager cannot supply these pages: the threads waiting for them fail with `status` (a faulting thread takes a PAGER exception).
    pub fn pager_fail(pager: u64, vmo: u64, offset: u64, length: u64, status: i32) -> Ret {
        syscall(
            PAGER_FAIL,
            [
                pager as usize,
                vmo as usize,
                offset as usize,
                length as usize,
                status as isize as usize,
                0,
            ],
        )
    }
    /// The stream writes waiting for a grant over the range fail with `status` (a write that has already moved bytes ends with them; STR2).
    pub fn pager_fail_grant(pager: u64, vmo: u64, offset: u64, length: u64, status: i32) -> Ret {
        syscall(
            PAGER_FAIL_GRANT,
            [
                pager as usize,
                vmo as usize,
                offset as usize,
                length as usize,
                status as isize as usize,
                0,
            ],
        )
    }
    /// Name `pager` as the grantor of `vmo`'s growth, with `key` in its GRANT requests (STR2): the file VMO (resizable) gets a limit, and a stream write past it asks the pager.
    pub fn pager_attach_grants(pager: u64, vmo: u64, key: u64) -> Ret {
        syscall(
            PAGER_ATTACH_GRANTS,
            [pager as usize, vmo as usize, key as usize, 0, 0, 0],
        )
    }
    /// Allow the file `vmo` to grow over `offset .. offset + length` (whole pages, `offset` at or below the limit): returns the bytes granted (a1: the new limit less the old one for a file with a limit, the pages of a trapped file's range; STR18); the writes waiting for it go on (STR2).
    pub fn pager_grant(pager: u64, vmo: u64, offset: u64, length: u64) -> Ret {
        syscall(
            PAGER_GRANT,
            [
                pager as usize,
                vmo as usize,
                offset as usize,
                length as usize,
                0,
                0,
            ],
        )
    }
    /// Take back the grant of `vmo` over `offset .. offset + length` that nobody has spent (whole pages, `length` not 0; STR18: one meaning for every file): a file with a limit gives back its grant
    /// above `offset` (the range must reach the limit, and the limit never falls below the content size, rounded to a page), a pager's file the grants of the range (at most
    /// `MAX_PAGER_RANGE_PAGES`). Returns the bytes of grant taken back (a1), never waits (STR2, STR4).
    pub fn pager_revoke(pager: u64, vmo: u64, offset: u64, length: u64) -> Ret {
        syscall(
            PAGER_REVOKE,
            [
                pager as usize,
                vmo as usize,
                offset as usize,
                length as usize,
                0,
                0,
            ],
        )
    }
    /// [`pager_revoke`] **idle-only** (T394, the pull rule): if a stream-write call of the file has asked the pager for leave and not returned, nothing is taken back and the status is `SHOULD_WAIT` (busy); the pager is
    /// owed one `abi::pager::UNUSED` notice when the last such call returns.
    pub fn pager_revoke_idle(pager: u64, vmo: u64, offset: u64, length: u64) -> Ret {
        syscall(
            PAGER_REVOKE,
            [
                pager as usize,
                vmo as usize,
                offset as usize,
                length as usize,
                abi::pager::REVOKE_IDLE as usize,
                0,
            ],
        )
    }
    /// The runs of dirty pages of `vmo` (a pager's) inside `offset .. offset + length`, written to `buffer` as `entries` pairs of little-endian words
    /// (byte offset, byte length) at most (T317): returns how many were written (a1) and how many there are (a2). A page in transit is not listed.
    pub fn pager_query_dirty(
        pager: u64,
        vmo: u64,
        offset: u64,
        length: u64,
        buffer: *mut u8,
        entries: u64,
    ) -> Ret {
        syscall(
            PAGER_QUERY_DIRTY,
            [
                pager as usize,
                vmo as usize,
                offset as usize,
                length as usize,
                buffer as usize,
                entries as usize,
            ],
        )
    }
    /// Begin writing back the dirty pages of `vmo` inside `offset .. offset + length`: they are in transit, and no mapping can store to them until the
    /// call is over and a store faults and makes the page dirty again (T317). Returns the number of pages that went in transit (a1).
    pub fn pager_writeback_begin(pager: u64, vmo: u64, offset: u64, length: u64) -> Ret {
        syscall(
            PAGER_WRITEBACK_BEGIN,
            [
                pager as usize,
                vmo as usize,
                offset as usize,
                length as usize,
                0,
                0,
            ],
        )
    }
    /// The pages of `vmo` inside the range that are still in transit are clean; a page stored to since the begin stays dirty (T317). Returns the
    /// number that became clean (a1).
    pub fn pager_writeback_done(pager: u64, vmo: u64, offset: u64, length: u64) -> Ret {
        syscall(
            PAGER_WRITEBACK_DONE,
            [
                pager as usize,
                vmo as usize,
                offset as usize,
                length as usize,
                0,
                0,
            ],
        )
    }
    /// The pages of `vmo` inside the range that are still in transit are **dirty again**: the file system refused them (STR4). They keep the grant they spent and are listed by the next
    /// `pager_query_dirty`; the writes and stores waiting for a grant of them go on. Returns how many pages became dirty again (a1).
    pub fn pager_writeback_fail(pager: u64, vmo: u64, offset: u64, length: u64) -> Ret {
        syscall(
            PAGER_WRITEBACK_FAIL,
            [
                pager as usize,
                vmo as usize,
                offset as usize,
                length as usize,
                0,
                0,
            ],
        )
    }
    /// Say what becomes of the thread that took `exception`: `abi::exception::RETRY`, `NEXT` or `KILL`.
    pub fn exception_resume(exception: u64, how: u64) -> Ret {
        syscall(
            EXCEPTION_RESUME,
            [exception as usize, how as usize, 0, 0, 0, 0],
        )
    }
    /// Raise a thread's suspend count (EX1; needs MANAGE): it stops at its next return to user mode, or where it is if it is blocked in a call.
    /// Its object then raises SUSPENDED.
    pub fn thread_suspend(thread: u64) -> Ret {
        syscall(THREAD_SUSPEND, [thread as usize, 0, 0, 0, 0, 0])
    }
    /// Lower a thread's suspend count (EX1); at 0 it runs again. BAD_STATE when it is not suspended.
    pub fn thread_resume(thread: u64) -> Ret {
        syscall(THREAD_RESUME, [thread as usize, 0, 0, 0, 0, 0])
    }
    /// `thread_suspend` with its flags word (SGN1, `abi::suspend_flags`): `AT_USER` stops the thread only at its return to user code.
    pub fn thread_suspend_flags(thread: u64, flags: u64) -> Ret {
        syscall(
            THREAD_SUSPEND,
            [thread as usize, flags as usize, 0, 0, 0, 0],
        )
    }
    /// `thread_resume` of the count `flags` names.
    pub fn thread_resume_flags(thread: u64, flags: u64) -> Ret {
        syscall(THREAD_RESUME, [thread as usize, flags as usize, 0, 0, 0, 0])
    }
    /// A handle to the calling thread (SGN1): `a1`.
    pub fn thread_self() -> Ret {
        syscall(THREAD_SELF, [0; 6])
    }
    /// Read a stopped thread's registers into `buf` (EX1): `kind` is `abi::thread_state::GENERAL`, `FP` or `VECTOR`; `len` is exactly the layout's size.
    pub fn thread_read_state(thread: u64, kind: u64, buf: *mut u8, len: usize) -> Ret {
        syscall(
            THREAD_READ_STATE,
            [thread as usize, kind as usize, buf as usize, len, 0, 0],
        )
    }
    /// Write a stopped thread's registers from `buf` (EX1); refused while the thread is inside a blocking call.
    pub fn thread_write_state(thread: u64, kind: u64, buf: *const u8, len: usize) -> Ret {
        syscall(
            THREAD_WRITE_STATE,
            [thread as usize, kind as usize, buf as usize, len, 0, 0],
        )
    }
    /// End the blocking call `thread` is in (`object_wait`, `port_wait`, `futex_wait`, `channel_call`) with INTERRUPTED; a thread in none has its next blocking call ended so (the interrupt stays pending). Needs MANAGE on
    /// the thread. A signal handler's wait and the C library's cancellation use it (SIG4); no server uses it to end a read of a client's memory (that is a read request, `crate::aread`).
    pub fn thread_interrupt(thread: u64) -> Ret {
        syscall(THREAD_INTERRUPT, [thread as usize, 0, 0, 0, 0, 0])
    }
    pub fn thread_exit(code: i32) -> ! {
        // (the cached blocks of a thread that entered at `rt_start` go back, LSC1; the C library retires its own threads' blocks itself)
        #[cfg(all(feature = "heap", not(feature = "system")))]
        crate::tls::retire_entry_thread();
        syscall(THREAD_EXIT, [code as usize, 0, 0, 0, 0, 0]);
        loop {
            core::hint::spin_loop();
        }
    }
    /// The exit code of an ended thread (`a1`, sign-extended); BAD_STATE while it runs: the THREAD topic.
    pub fn thread_exit_code(thread: u64) -> Ret {
        thread_record(thread).map_or_else(|e| e, |r| exit_code(r.state, r.exit_code))
    }
    /// A live thread's scheduling state as one word (`a1`: the base priority in bits 0 to 7, the flags in 8 to 15, the effective priority in 16 to
    /// 23) and its thread id (`a2`); BAD_STATE once it has ended; handle 0 names the calling thread: the THREAD topic.
    pub fn thread_sched(thread: u64) -> Ret {
        thread_record(thread).map_or_else(
            |e| e,
            |r| {
                // (ended, or not yet known to the scheduler: no priority, as `thread_get_sched` said)
                if r.state == abi::info::state::ENDED || r.base_priority == 0 {
                    refused(abi::status::Status::BadState)
                } else {
                    ok(
                        r.base_priority | r.sched_flags << 8 | r.effective_priority << 16,
                        r.tid,
                    )
                }
            },
        )
    }
    /// CPU nanoseconds a thread has run (`a1`); handle 0 names the calling thread (AB6): the THREAD topic.
    pub fn thread_cpu_ns(thread: u64) -> Ret {
        thread_record(thread).map_or_else(|e| e, |r| ok(r.cpu_ns, 0))
    }
    /// CPU nanoseconds the threads of a process have run, ended and live (`a1`; AB6): the PROCESS topic.
    pub fn process_cpu_ns(process: u64) -> Ret {
        process_record(process).map_or_else(|e| e, |r| ok(r.cpu_ns, 0))
    }
    fn exit_code(state: u64, code: u64) -> Ret {
        if state == abi::info::state::ENDED {
            ok(code, 0)
        } else {
            refused(abi::status::Status::BadState)
        }
    }
    pub fn process_kill(process: u64, code: i32) -> Ret {
        syscall(PROCESS_KILL, [process as usize, code as usize, 0, 0, 0, 0])
    }
    /// Stop every thread of `process` until `process_resume` (needs SUSPEND).
    pub fn process_suspend(process: u64) -> Ret {
        syscall(PROCESS_SUSPEND, [process as usize, 0, 0, 0, 0, 0])
    }
    pub fn process_resume(process: u64) -> Ret {
        syscall(PROCESS_RESUME, [process as usize, 0, 0, 0, 0, 0])
    }
    /// The exit code of an ended process (`a1`, sign-extended); BAD_STATE until it has ended: the PROCESS topic.
    pub fn process_exit_code(process: u64) -> Ret {
        process_record(process).map_or_else(|e| e, |r| exit_code(r.state, r.exit_code))
    }
    /// `channel_call`; `args.deadline` is an absolute time in **milliseconds** on the `clock_get` clock (`u64::MAX`: never; 0 is INVALID_ARGS, IPK5).
    pub fn channel_call(ch: u64, args: &super::CallArgs) -> Ret {
        let ns = super::CallArgs {
            req_bytes: args.req_bytes,
            req_handles: args.req_handles,
            req_nbytes: args.req_nbytes,
            req_nhandles: args.req_nhandles,
            rep_bytes: args.rep_bytes,
            rep_handles: args.rep_handles,
            rep_max_bytes: args.rep_max_bytes,
            rep_max_handles: args.rep_max_handles,
            deadline: deadline_ns(args.deadline),
        };
        channel_call_ns(ch, &ns)
    }
    /// `channel_call_resume` (CALL3): wait again for the reply of the call `id` this thread kept, with `args.deadline` in milliseconds as `channel_call`'s; only
    /// the record's reply fields and deadline are read. `a3` of the result is the id of a call it kept again (a reply that could not be copied, or INTERRUPTED).
    pub fn channel_call_resume(ch: u64, id: u64, args: &super::CallArgs) -> Ret {
        let ns = super::CallArgs {
            req_bytes: args.req_bytes,
            req_handles: args.req_handles,
            req_nbytes: args.req_nbytes,
            req_nhandles: args.req_nhandles,
            rep_bytes: args.rep_bytes,
            rep_handles: args.rep_handles,
            rep_max_bytes: args.rep_max_bytes,
            rep_max_handles: args.rep_max_handles,
            deadline: deadline_ns(args.deadline),
        };
        channel_call_resume_ns(ch, id, &ns)
    }
    /// [`channel_call`] (`id` none) or [`channel_call_resume`] through the cancellable wrapper (SGN4).
    pub fn channel_call_c(
        poke: *const u32,
        ch: u64,
        id: Option<u64>,
        args: &super::CallArgs,
    ) -> Ret {
        let ns = super::CallArgs {
            deadline: deadline_ns(args.deadline),
            ..*args
        };
        let at = &ns as *const super::CallArgs as usize;
        match id {
            None => super::syscall_c(CHANNEL_CALL, poke, [ch as usize, at, 0, 0, 0, 0]),
            Some(id) => super::syscall_c(
                CHANNEL_CALL_RESUME,
                poke,
                [ch as usize, id as usize, at, 0, 0, 0],
            ),
        }
    }
    /// `channel_call_resume` with `args.deadline` in nanoseconds (the ABI's own unit).
    pub fn channel_call_resume_ns(ch: u64, id: u64, args: &super::CallArgs) -> Ret {
        syscall(
            CHANNEL_CALL_RESUME,
            [
                ch as usize,
                id as usize,
                args as *const super::CallArgs as usize,
                0,
                0,
                0,
            ],
        )
    }
    /// `channel_call` with `args.deadline` in nanoseconds (the ABI's own unit).
    pub fn channel_call_ns(ch: u64, args: &super::CallArgs) -> Ret {
        syscall(
            CHANNEL_CALL,
            [
                ch as usize,
                args as *const super::CallArgs as usize,
                0,
                0,
                0,
                0,
            ],
        )
    }
}

/// The handle value of the bootstrap channel every process starts with (SYSCALLS.md).
pub const BOOTSTRAP: u64 = 1;

/// The argument record of `channel_call` (SYSCALLS.md; 56 bytes).
#[repr(C)]
pub struct CallArgs {
    pub req_bytes: u64,
    pub req_handles: u64,
    pub req_nbytes: u32,
    pub req_nhandles: u32,
    pub rep_bytes: u64,
    pub rep_handles: u64,
    pub rep_max_bytes: u32,
    pub rep_max_handles: u32,
    pub deadline: u64,
}

/// A fixed-size text buffer: formatted output without an allocator.
pub struct Buf<const N: usize> {
    bytes: [u8; N],
    len: usize,
}

impl<const N: usize> Buf<N> {
    pub const fn new() -> Self {
        Buf {
            bytes: [0; N],
            len: 0,
        }
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

impl<const N: usize> Default for Buf<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> Write for Buf<N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &b in s.as_bytes() {
            if self.len < N {
                self.bytes[self.len] = b;
                self.len += 1;
            }
        }
        Ok(())
    }
}

/// Print formatted text to the serial console (one `debug_write` per call).
pub fn print(args: fmt::Arguments) {
    let mut buf = Buf::<512>::new();
    let _ = buf.write_fmt(args);
    sys::debug_write(buf.as_bytes());
}

#[macro_export]
macro_rules! println {
    ($($arg:tt)*) => {{
        $crate::print(format_args!("{}\n", format_args!($($arg)*)));
    }};
}

/// Why a test failed: a one-line message in a fixed buffer.
pub type Detail = Buf<200>;

/// Fail a test with a formatted message unless `cond` holds.
#[macro_export]
macro_rules! ensure {
    ($cond:expr, $($arg:tt)*) => {
        if !($cond) {
            let mut d = $crate::Detail::new();
            let _ = core::fmt::Write::write_fmt(&mut d, format_args!($($arg)*));
            return Err(d);
        }
    };
}

/// Compare two values; fail with both in the message.
#[macro_export]
macro_rules! ensure_eq {
    ($got:expr, $want:expr, $($arg:tt)*) => {{
        let (g, w) = (&$got, &$want);
        if *g != *w {
            let mut d = $crate::Detail::new();
            let _ = core::fmt::Write::write_fmt(&mut d, format_args!("{}: got {:?}, want {:?}", format_args!($($arg)*), g, w));
            return Err(d);
        }
    }};
}

/// Report one test in the structured form the boot harness reads.
pub fn report(name: &str, result: Result<(), Detail>) -> bool {
    match result {
        Ok(()) => {
            println!("##TEST {} PASS", name);
            true
        }
        Err(detail) => {
            let text = core::str::from_utf8(detail.as_bytes()).unwrap_or("(not utf-8)");
            println!("##TEST {} FAIL {}", name, text);
            false
        }
    }
}

#[cfg(not(feature = "system"))]
extern "Rust" {
    fn app_main() -> i32;
}

#[cfg(not(feature = "system"))]
global_asm!(
    r#"
    .section .text._start
    .globl _start
_start:
    li s0, 0            # (the end of every walk of frame records, `trace.rs`)
    li ra, 0
    tail rt_start
"#
);

/// The first Rust code of every static program: call the program's `app_main` and exit with
/// its result. (The kernel starts a process with `a0` = its start argument.)
#[cfg(not(feature = "system"))]
#[no_mangle]
extern "C" fn rt_start(arg: usize, _bootstrap: usize, library_base: usize) -> ! {
    // (AB7: the system library first: no call can be made before its entry points are known)
    let have_library = library::init(library_base);
    // (AC1b: keeps the program's ABI note in the link: the note is a static nothing else names, and an archive member that nothing references is not linked)
    core::hint::black_box(&ABI_NOTE);
    // The second line of P10, for a launcher that skipped the first (the kernel's loader and `rt::spawn` refuse a program that does not fit): this
    // program was built for the pair compiled in below; the kernel says which it is. On a mismatch the program says so and ends before it runs.
    if have_library {
        let v = library::abi_version();
        let running = (u32::try_from(v.a1), u32::try_from(v.a2));
        let fits = matches!(running, (Ok(ma), Ok(mi)) if abi::version::compatible((abi::version::MAJOR, abi::version::MINOR), (ma, mi)));
        if v.status != 0 || !fits {
            // (a program prints only with a debug resource, which comes with its startup message, not yet read: the exit code is what a launcher sees)
            println!(
                "##PANIC user program: built for ABI {}.{}, the kernel is {}.{}",
                abi::version::MAJOR,
                abi::version::MINOR,
                v.a1,
                v.a2
            );
            sys::exit(EXIT_ABI_MISMATCH);
        }
    }
    // (T244: the argument is the thread's own: kept in the thread's control block, which `tp` points past (DL5) unless the creator gave the thread a `tp` of
    // its own)
    if thread_pointer() == 0 {
        tls::enter(arg, run_app)
    }
    run_app()
}

/// The program's `app_main`, then the exit with its result.
#[cfg(not(feature = "system"))]
extern "C" fn run_app() -> ! {
    // SAFETY: `app_main` is defined by the program being linked, with this signature.
    let code = unsafe { app_main() };
    sys::exit(code)
}

#[cfg(not(feature = "system"))]
fn thread_pointer() -> usize {
    let tp: usize;
    // SAFETY: reads the thread pointer register.
    unsafe { core::arch::asm!("mv {}, tp", out(reg) tp, options(nomem, nostack)) };
    tp
}

#[cfg(not(feature = "system"))]
fn set_thread_pointer(tp: usize) {
    // SAFETY: writes the thread pointer register, which only thread-local accesses use; the kernel saves and restores it for each thread.
    unsafe { core::arch::asm!("mv tp, {}", in(reg) tp, options(nostack)) };
}

/// The exit code of a program whose ABI does not fit the kernel it runs on, found by `rt_start` (AC1b, P10). Outside the range libc reads as "killed by a signal" (-2001 to -2064: -2003 is Ctrl-\\) and the fault range (-1000 to -1100).
pub const EXIT_ABI_MISMATCH: i32 = -3003;

/// The exit code of a dynamic program whose load failed (DL1): a library not found, a symbol or a version missing, no memory. Beside [`EXIT_ABI_MISMATCH`],
/// outside the ranges libc reads as a signal.
pub const EXIT_LOAD_FAILED: i32 = -3004;

/// The ABI note (AC1b, `abi::version`; a dynamic program carries none, `libos.so`'s is its check): the version pair this program was built against, as a standard ELF note in the section the linker scripts
/// collect into a `PT_NOTE`. Every program links `rt`, so every program carries it; the kernel's loader and `rt::spawn` read it from the file.
#[cfg(not(feature = "system"))]
#[repr(C, align(4))]
struct AbiNote([u8; abi::version::NOTE_BYTES]);

#[cfg(not(feature = "system"))]
#[used]
#[link_section = ".note.sysabi"]
static ABI_NOTE: AbiNote = AbiNote(abi::version::note(abi::version::MAJOR, abi::version::MINOR));

/// The start argument the kernel passed in `a0` to the calling thread when it entered at the program's entry (`rt_start`): each thread's own, however many were
/// started with other arguments (T244). 0 for a thread that did not enter there, or that was started with a `tp` of its own.
#[cfg(not(feature = "system"))]
pub fn start_arg() -> usize {
    // SAFETY: the calling thread's own block.
    tls::current().map_or(0, |t| unsafe { (*t.as_ptr()).start_arg })
}

/// `##TRACE`: the return addresses from here out, as addresses in the program's file. `start` and `main` say which file it is
/// (`scripts/os_boot_test.py` names the functions from it).
#[cfg(not(feature = "system"))]
fn print_trace() {
    use core::fmt::Write as _;
    extern "C" {
        static __ehdr_start: u8;
    }
    let base = core::ptr::addr_of!(__ehdr_start) as usize;
    let mut line = Buf::<{ 32 * 32 }>::new();
    let _ = write!(
        line,
        "##TRACE rt_start={:#x} app_main={:#x}",
        (rt_start as *const () as usize).wrapping_sub(base),
        (app_main as *const () as usize).wrapping_sub(base)
    );
    let mut n = 0;
    trace::walk(trace::frame_pointer(), &mut |ra| {
        if n < 24 {
            // (DL1: an address in a module of a dynamic program is that module's; any other is this program's, `libos.so` there)
            let _ = match trace::module_of(ra) {
                Some(m) => write!(
                    line,
                    " {}+{:#x}",
                    core::str::from_utf8(m.name).unwrap_or("?"),
                    ra.wrapping_sub(m.base)
                ),
                None => write!(line, " {:#x}", ra.wrapping_sub(base)),
            };
            n += 1;
        }
    });
    println!("{}", core::str::from_utf8(line.as_bytes()).unwrap_or(""));
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    die(format_args!("{info}"))
}

/// A program's end on a panic: the `##PANIC` line, the `##TRACE` line and exit status 101. The panic handler, and the library's `os_panic` (DL6) for a
/// program with a handler of its own.
pub fn die(why: fmt::Arguments<'_>) -> ! {
    // (in a dynamic program of the system set the library ends it: it adds the prefix, so none is written here)
    #[cfg(feature = "system")]
    let mut line = Buf::<511>::new();
    #[cfg(feature = "system")]
    let _ = write!(line, "{why}");
    // (cut to leave room for the newline: without it the `##TRACE` line would follow on this one)
    #[cfg(not(feature = "system"))]
    let mut line = Buf::<511>::new();
    #[cfg(not(feature = "system"))]
    let _ = write!(line, "##PANIC user program: {why}");
    let text = match core::str::from_utf8(line.as_bytes()) {
        Ok(t) => t,
        Err(e) => core::str::from_utf8(&line.as_bytes()[..e.valid_up_to()]).unwrap_or(""),
    };
    #[cfg(feature = "system")]
    system::panic(text);
    #[cfg(not(feature = "system"))]
    {
        println!("{text}");
        print_trace();
        sys::exit(101)
    }
}
