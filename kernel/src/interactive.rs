//! The interactive boot (S4, feature `interactive`): instead of the user test suite, start the
//! supervisor `init` with the boot image and a serial socket, and bridge the UART to that
//! socket until `init` exits. The bridge is a polling kernel thread (OD52): no user driver
//! exists until S6. Everything it forwards from a user program to the UART has any line-start
//! `##` rewritten to `# #`, so no program can forge a verdict line.

use crate::{console, thread, user};
use kcore::sched2::MS;

type Outcome = Result<(), String>;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use proto::startup::{Role, Startup};

static mut BRIDGE_SOCKET: Option<user::KernelSocket> = None;

/// How many UART input bytes were dropped because the process was not reading.
static DROPPED: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Set by `run` when `init` is gone, so the bridge stops even if some process still holds a
/// duplicate of the serial socket.
static STOP: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Input the process has not taken yet is kept (bounded) and retried every tick: a full socket
/// or an exhausted IPC budget delays input, it does not lose it, until this many bytes pile up.
const PENDING_MAX: usize = 4096;

/// Forward whatever the process wrote that the bridge has not yet printed. Called when the bridge
/// stops (init is gone), so output written just before exit is not lost.
fn flush_output(sock: &user::KernelSocket) {
    while let Ok(bytes) = sock.read(256) {
        if bytes.is_empty() {
            break;
        }
        console::write_user(&bytes);
    }
}

fn bridge_main(_: usize) {
    use core::sync::atomic::Ordering;
    // SAFETY: set by `run` just before this thread is spawned, taken once here.
    let sock = unsafe { (*core::ptr::addr_of_mut!(BRIDGE_SOCKET)).take() }
        .expect("the bridge socket was set");
    let mut pending: Vec<u8> = Vec::new();
    while !STOP.load(Ordering::Relaxed) {
        // UART -> process
        while pending.len() < PENDING_MAX {
            match console::try_read() {
                Some(b) => pending.push(b),
                None => break,
            }
        }
        if !pending.is_empty() {
            match sock.write(&pending) {
                Ok(n) => {
                    pending.drain(..n);
                }
                Err(abi::status::Status::PeerClosed) => return flush_output(&sock),
                Err(_) => {} // full or out of budget: try again next tick
            }
            if pending.len() >= PENDING_MAX {
                // the UART side has more than we can hold: count what we will not read
                let mut lost = 0u32;
                while console::try_read().is_some() {
                    lost += 1;
                }
                DROPPED.fetch_add(lost, Ordering::Relaxed);
            }
        }
        // process -> UART
        match sock.read(256) {
            Ok(bytes) => console::write_user(&bytes),
            Err(abi::status::Status::PeerClosed) => return flush_output(&sock), // init is gone
            Err(_) => {}
        }
        thread::sleep_ns(MS);
    }
    flush_output(&sock);
}

/// Run the interactive system to the end of `init`; returns the kernel-side checks.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the boot thread's start of `init`)
pub fn run() -> crate::report::Report {
    let mut tests: Vec<(String, Outcome)> = Vec::new();
    let threads_before = thread::thread_count();
    let result = (|| -> Result<i32, String> {
        #[cfg(feature = "repl")]
        let first = user::INITDEMO_ELF;
        #[cfg(not(feature = "repl"))]
        let first = user::INIT_ELF;
        let (pid, tid) =
            user::start(first, 2).map_err(|e| format!("could not start init: {e:?}"))?;
        let end = user::take_bootstrap(pid).ok_or("no bootstrap end")?;
        let (ksock, user_sock) =
            user::kernel_socket_pair().map_err(|e| format!("socket: {e:?}"))?;
        let image =
            user::ktable_readonly_vmo(user::BOOT_IMAGE).map_err(|e| format!("image: {e:?}"))?;
        // (AC1: the root job, the root resource and a debug resource are handles in `init`'s startup message: no call makes them)
        let roots = user::Roots::make().map_err(|e| format!("roots: {e:?}"))?;
        let mut roles: Vec<(Role, u32)> = alloc::vec![(Role::BootImage, 0), (Role::Serial, 1)];
        roles.extend(user::Roots::roles(2));
        let args: &[&[u8]] = if cfg!(feature = "repl") {
            &[b"initdemo", b"repl"]
        } else if crate::dtb::boot_arg_present("recovery") {
            // the physical console asked for credential recovery at this boot (UV5a)
            &[b"init", b"recovery"]
        } else {
            &[b"init"]
        };
        let msg = Startup::of(args, &roles)
            .map_err(|e| format!("startup: {e:?}"))?
            .encode_inline()
            .map_err(|e| format!("startup: {e:?}"))?;
        let [job, resource, debug] = roots.handles();
        if let Err(e) = end.write_handles(&msg, &[image, user_sock, job, resource, debug]) {
            user::ktable_close(image);
            user::ktable_close(user_sock);
            roots.discard();
            return Err(format!("startup write: {e:?}"));
        }
        end.close();
        // SAFETY: the bridge thread has not been spawned yet; it takes this once.
        unsafe { *core::ptr::addr_of_mut!(BRIDGE_SOCKET) = Some(ksock) };
        let bridge = thread::spawn_boot(
            kcore::kwindow::BootKthread::SerialBridge,
            "serial",
            20,
            bridge_main,
            0,
        );
        thread::check_boot_kthreads(true); // (the first program's thread and the bridge are alive: the window's kernel part is the boot's own, SFU2)
        let code = user::finish(pid, tid);
        STOP.store(true, core::sync::atomic::Ordering::Relaxed);
        thread::join(bridge);
        Ok(code)
    })();
    let verdict = match &result {
        Ok(0) => Ok(()),
        Ok(c) => Err(format!("init exited with code {c}")),
        Err(e) => Err(e.clone()),
    };
    tests.push(("interactive_init_exits_cleanly".into(), verdict));
    // The services `init` started (launcher, filesystem) end when their last client, `init`,
    // is gone; give them a bounded time (a loaded machine needs more than a few ticks).
    // (a process leaves the table first and gives its job credit back at the end of its chunked teardown (L19), so the wait is for the ledger too: a real leak still fails after the bound)
    for _ in 0..2000 {
        if user::process_count() == 0 && user::job_ledger() == (1, 0, 0, 0, 0, 0) {
            break;
        }
        thread::sleep_ns(MS);
    }
    thread::sleep_ns(3 * MS);
    let dropped = DROPPED.load(core::sync::atomic::Ordering::Relaxed);
    tests.push((
        "interactive_no_input_was_dropped".into(),
        if dropped == 0 {
            Ok(())
        } else {
            Err(format!("{dropped} UART input bytes were dropped"))
        },
    ));
    tests.push((
        "interactive_nothing_survives_init".into(),
        if user::process_count() == 0
            && user::live_objects() == 0
            && user::job_ledger() == (1, 0, 0, 0, 0, 0)
        {
            Ok(())
        } else {
            Err(format!(
                "{} processes, {} objects and (jobs, processes, threads, objects, ipc bytes) {:?} left",
                user::process_count(),
                user::live_objects(),
                user::job_ledger()
            ))
        },
    ));
    tests.push((
        "interactive_no_kernel_thread_survives".into(),
        if thread::thread_count() == threads_before {
            Ok(())
        } else {
            Err(format!(
                "kernel threads {} -> {}",
                threads_before,
                thread::thread_count()
            ))
        },
    ));
    crate::report::Report {
        tests,
        user_reported: user::reported(),
    }
}
