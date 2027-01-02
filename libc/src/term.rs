//! The terminal for programs (T124): `tcgetattr`, `tcsetattr`, `ioctl(TIOCGWINSZ)`, `tcflush`. A program does not hold the console
//! server's control channel: it asks the shell that started it (`proto::spawn::OP_TERM`), which answers a program of the foreground
//! job and puts the mode back when the job ends. The three flags the console server has (`ICANON`, `ECHO`, `ISIG`) and `TOSTOP`,
//! which the process server keeps (SGN11, `jobctl.rs`), are the whole of what `c_lflag` can say; the rest of `struct termios` is the usual raw-terminal answer. `VMIN` and `VTIME` are kept here and
//! used by `read` on the terminal when `ICANON` is off.
//!
//! The foreground process group (`tcgetpgrp`, `tcsetpgrp`, `TIOCGPGRP`, `TIOCSPGRP`; SGN10) is the process server's, for the
//! session's terminal: neither the shell nor the console server is asked.

use crate::errno;
use core::ffi::{c_int, c_ulong};
use core::sync::atomic::{AtomicU8, Ordering};
use proto::console::mode;
use proto::spawn::{TERM_GET_MODE, TERM_GET_SIZE, TERM_SET_MODE};

const ISIG: u32 = 0o1;
const ICANON: u32 = 0o2;
const ECHO: u32 = 0o10;
/// Kept by the process server, in the terminal's page (SGN11).
const TOSTOP: u32 = 0o400;
const VTIME: usize = 5;
const VMIN: usize = 6;

/// `VMIN` and `VTIME` as the program last set them (the defaults of a fresh terminal: 1 and 0).
pub static TERM_VMIN: AtomicU8 = AtomicU8::new(1);
pub static TERM_VTIME: AtomicU8 = AtomicU8::new(0);
/// Whether the program has turned `ICANON` off.
pub static TERM_RAWISH: AtomicU8 = AtomicU8::new(0);

#[repr(C)]
pub struct Termios {
    pub(crate) c_iflag: u32,
    pub(crate) c_oflag: u32,
    pub(crate) c_cflag: u32,
    pub(crate) c_lflag: u32,
    pub(crate) c_line: u8,
    pub(crate) c_cc: [u8; 32],
    pub(crate) c_ispeed: u32,
    pub(crate) c_ospeed: u32,
}

#[repr(C)]
pub struct Winsize {
    pub(crate) ws_row: u16,
    pub(crate) ws_col: u16,
    pub(crate) ws_xpixel: u16,
    pub(crate) ws_ypixel: u16,
}

fn need_tty(fd: c_int) -> bool {
    if crate::fd::is_tty(fd) {
        return true;
    }
    errno::set(25); // ENOTTY
    false
}

#[no_mangle]
pub unsafe extern "C" fn tcgetattr(fd: c_int, t: *mut Termios) -> c_int {
    let _entry = crate::sig::enter();
    if !need_tty(fd) {
        return -1;
    }
    let m = match crate::spawn::term_via_shell(TERM_GET_MODE, 0) {
        Ok(m) => m as u8,
        Err(e) => {
            errno::set(e);
            return -1;
        }
    };
    let tostop = match crate::jobctl::tostop() {
        Ok(on) => on,
        Err(e) => {
            errno::set(e);
            return -1;
        }
    };
    let mut cc = [0u8; 32];
    cc[0] = 3; // VINTR ^C
    cc[1] = 0x1c; // VQUIT
    cc[2] = 0x7f; // VERASE
    cc[3] = 0x15; // VKILL
    cc[4] = 4; // VEOF ^D
    cc[8] = 0x11; // VSTART ^Q
    cc[9] = 0x13; // VSTOP ^S
    cc[10] = 0x1a; // VSUSP ^Z (the console stops the foreground job, OD124)
    cc[VTIME] = TERM_VTIME.load(Ordering::Relaxed);
    cc[VMIN] = TERM_VMIN.load(Ordering::Relaxed);
    *t = Termios {
        c_iflag: 0o400 | 0o2000, // ICRNL | IXON
        c_oflag: 0o1 | 0o4,      // OPOST | ONLCR
        c_cflag: 0o60 | 0o200,   // CS8 | CREAD
        c_lflag: (if m & mode::ISIG != 0 { ISIG } else { 0 })
            | (if m & mode::ICANON != 0 { ICANON } else { 0 })
            | (if tostop { TOSTOP } else { 0 })
            | (if m & mode::ECHO != 0 { ECHO } else { 0 }),
        c_line: 0,
        c_cc: cc,
        c_ispeed: 0o15,
        c_ospeed: 0o15,
    };
    0
}

#[no_mangle]
pub unsafe extern "C" fn tcsetattr(fd: c_int, _actions: c_int, t: *const Termios) -> c_int {
    let _entry = crate::sig::enter();
    if !need_tty(fd) {
        return -1;
    }
    let l = (*t).c_lflag;
    let m = (if l & ISIG != 0 { mode::ISIG } else { 0 })
        | (if l & ICANON != 0 { mode::ICANON } else { 0 })
        | (if l & ECHO != 0 { mode::ECHO } else { 0 });
    if let Err(e) = crate::spawn::term_via_shell(TERM_SET_MODE, u32::from(m)) {
        errno::set(e);
        return -1;
    }
    if let Err(e) = crate::jobctl::set_tostop(l & TOSTOP != 0) {
        errno::set(e);
        return -1;
    }
    TERM_VMIN.store((*t).c_cc[VMIN], Ordering::Relaxed);
    TERM_VTIME.store((*t).c_cc[VTIME], Ordering::Relaxed);
    TERM_RAWISH.store(u8::from(l & ICANON == 0), Ordering::Relaxed);
    0
}

#[no_mangle]
pub extern "C" fn tcflush(fd: c_int, _queue: c_int) -> c_int {
    let _entry = crate::sig::enter();
    if !need_tty(fd) {
        return -1;
    }
    0
}

/// The errno of the process server's refusal of a terminal operation.
fn pgrp_errno(status: i32) -> c_int {
    use proto::pid::status as st;
    match status {
        st::PERMISSION => 1,   // EPERM
        st::NO_TERMINAL => 25, // ENOTTY
        st::ORPHANED => 5,     // EIO
        _ => 22,               // EINVAL
    }
}

#[no_mangle]
pub extern "C" fn tcgetpgrp(fd: c_int) -> c_int {
    let _entry = crate::sig::enter();
    if !need_tty(fd) {
        return -1;
    }
    let conn = crate::pids::conn();
    if conn == 0 {
        errno::set(25);
        return -1;
    }
    match rt::pid::tcgetpgrp(conn) {
        Ok(g) => g as c_int,
        Err(e) => {
            errno::set(pgrp_errno(e));
            -1
        }
    }
}

/// From a background group the server sends the group SIGTTOU and does nothing: with the default action the group is stopped, and the
/// call is made again when it is continued; a handler runs and the call is `EINTR`; an ignored or blocked SIGTTOU lets it through.
#[no_mangle]
pub extern "C" fn tcsetpgrp(fd: c_int, pgrp: c_int) -> c_int {
    const SIGTTOU: u32 = 22;
    let _entry = crate::sig::enter();
    if !need_tty(fd) {
        return -1;
    }
    let conn = crate::pids::conn();
    if conn == 0 || pgrp <= 0 {
        errno::set(if conn == 0 { 25 } else { 22 });
        return -1;
    }
    loop {
        // (the server must know what this process does with SIGTTOU as it is now)
        crate::pids::publish();
        match rt::pid::tcsetpgrp(conn, pgrp as u32, crate::sig::thread_blocks(SIGTTOU)) {
            Ok(()) => return 0,
            Err(proto::pid::status::BACKGROUND) => {
                let caught = crate::sig::sets().0 & (1 << (SIGTTOU - 1)) != 0;
                crate::reactor::drain();
                crate::sig::deliver();
                if caught {
                    errno::set(4); // EINTR
                    return -1;
                }
            }
            Err(e) => {
                errno::set(pgrp_errno(e));
                return -1;
            }
        }
    }
}

/// `ioctl`: the terminal requests; any other is `ENOTTY`. The third argument is a pointer for every request handled here.
#[no_mangle]
pub unsafe extern "C" fn ioctl(fd: c_int, request: c_ulong, arg: usize) -> c_int {
    let _entry = crate::sig::enter();
    match request {
        0x5401 => tcgetattr(fd, arg as *mut Termios),
        0x5402..=0x5404 => tcsetattr(fd, 0, arg as *const Termios),
        // TIOCSCTTY: a session has its terminal from the start (`sessiond`), so this says whether this one has
        0x540E => {
            if tcgetpgrp(fd) < 0 {
                -1
            } else {
                0
            }
        }
        0x540F => {
            let g = tcgetpgrp(fd);
            if g < 0 {
                return -1;
            }
            *(arg as *mut c_int) = g;
            0
        }
        0x5410 => tcsetpgrp(fd, *(arg as *const c_int)),
        0x5413 => {
            if !need_tty(fd) {
                return -1;
            }
            match crate::spawn::term_via_shell(TERM_GET_SIZE, 0) {
                Ok(v) => {
                    *(arg as *mut Winsize) = Winsize {
                        ws_row: (v >> 16) as u16,
                        ws_col: v as u16,
                        ws_xpixel: 0,
                        ws_ypixel: 0,
                    };
                    0
                }
                Err(e) => {
                    errno::set(e);
                    -1
                }
            }
        }
        // FIONREAD (`SIOCINQ`) and `SIOCOUTQ` (`TIOCOUTQ`): the bytes queued to read, and the bytes written and not yet taken (SKT4)
        0x541B | 0x5411 => crate::fd::ioctl_count(fd, request == 0x5411, false, arg as *mut c_int),
        // `SIOCOUTQNSD`: the bytes of a TCP socket's send queue that are not yet sent (T408)
        0x894B => crate::fd::ioctl_count(fd, true, true, arg as *mut c_int),
        _ => {
            errno::set(25);
            -1
        }
    }
}
