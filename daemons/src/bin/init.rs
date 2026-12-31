//! `init`: the kernel's first process. It starts the process server (`pidd`, SGN6), `memd` and the session manager (`sessiond`), gives the
//! latter handles to the job the sessions are made under, the root resource, the boot image and the serial line, and waits for it (T128). If
//! `pidd` dies its table cannot be rebuilt: `init` ends the sessions and the services and starts them again. All of that is
//! `daemons/src/init_stack.rs`. Its test aids are a program of their own, `init/src/bin/initdemo.rs`.
//!
//! **Allocations** (FA9, OD422): all of it is start-up, and a refusal aborts; the programs it starts are streamed from the boot image's VMO.
#![no_std]
#![no_main]

use proto::startup::Role;
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};

#[path = "../init_stack.rs"]
mod init_stack;

/// `init` has no test aid.
struct NoAid;

impl init_stack::Aid for NoAid {}

#[no_mangle]
pub fn app_main() -> i32 {
    let env = match startup::read() {
        Ok(e) => e,
        Err(startup::EnvError::NoMessage) => return EXIT_NO_STARTUP,
        Err(_) => return EXIT_BAD_STARTUP,
    };
    let (Some(serial), Some(image_vmo)) = (env.handle(Role::Serial), env.handle(Role::BootImage))
    else {
        return 3;
    };
    // (AC1: the kernel started `init` with the root job and the root resource in its startup message; no call makes them)
    rt::roots::take_from(&env);
    // (`init` reads only the image's table; the programs are streamed from the image's VMO)
    let recovery = env.startup.args.get(1).map(|a| a.as_slice()) == Some(b"recovery");
    init_stack::run_sessiond(serial, image_vmo, recovery, &mut NoAid)
}
