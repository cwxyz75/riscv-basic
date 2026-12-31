//! `<string.h>`.

use core::ffi::{c_char, c_int, c_void};
use core::sync::atomic::{AtomicPtr, Ordering};

unsafe fn len(s: *const c_char) -> usize {
    let mut n = 0;
    while *s.add(n) != 0 {
        n += 1;
    }
    n
}

#[no_mangle]
pub unsafe extern "C" fn strlen(s: *const c_char) -> usize {
    len(s)
}

#[no_mangle]
pub unsafe extern "C" fn strnlen(s: *const c_char, max: usize) -> usize {
    let mut n = 0;
    while n < max && *s.add(n) != 0 {
        n += 1;
    }
    n
}

#[no_mangle]
pub unsafe extern "C" fn strcpy(d: *mut c_char, s: *const c_char) -> *mut c_char {
    let mut i = 0;
    loop {
        let c = *s.add(i);
        *d.add(i) = c;
        if c == 0 {
            return d;
        }
        i += 1;
    }
}

#[no_mangle]
pub unsafe extern "C" fn strncpy(d: *mut c_char, s: *const c_char, n: usize) -> *mut c_char {
    let mut i = 0;
    while i < n && *s.add(i) != 0 {
        *d.add(i) = *s.add(i);
        i += 1;
    }
    while i < n {
        *d.add(i) = 0;
        i += 1;
    }
    d
}

#[no_mangle]
pub unsafe extern "C" fn strcat(d: *mut c_char, s: *const c_char) -> *mut c_char {
    strcpy(d.add(len(d)), s);
    d
}

#[no_mangle]
pub unsafe extern "C" fn strncat(d: *mut c_char, s: *const c_char, n: usize) -> *mut c_char {
    let end = d.add(len(d));
    let mut i = 0;
    while i < n && *s.add(i) != 0 {
        *end.add(i) = *s.add(i);
        i += 1;
    }
    *end.add(i) = 0;
    d
}

#[no_mangle]
pub unsafe extern "C" fn strcmp(a: *const c_char, b: *const c_char) -> c_int {
    let mut i = 0;
    loop {
        let (x, y) = (*a.add(i) as u8, *b.add(i) as u8);
        if x != y || x == 0 {
            return c_int::from(x) - c_int::from(y);
        }
        i += 1;
    }
}

#[no_mangle]
pub unsafe extern "C" fn strncmp(a: *const c_char, b: *const c_char, n: usize) -> c_int {
    for i in 0..n {
        let (x, y) = (*a.add(i) as u8, *b.add(i) as u8);
        if x != y || x == 0 {
            return c_int::from(x) - c_int::from(y);
        }
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn strcoll(a: *const c_char, b: *const c_char) -> c_int {
    strcmp(a, b) // the "C" locale
}

#[no_mangle]
pub unsafe extern "C" fn strchr(s: *const c_char, c: c_int) -> *mut c_char {
    let mut p = s;
    loop {
        if *p as u8 == c as u8 {
            return p as *mut c_char;
        }
        if *p == 0 {
            return core::ptr::null_mut();
        }
        p = p.add(1);
    }
}

#[no_mangle]
pub unsafe extern "C" fn strrchr(s: *const c_char, c: c_int) -> *mut c_char {
    let mut found = core::ptr::null_mut();
    let mut p = s;
    loop {
        if *p as u8 == c as u8 {
            found = p as *mut c_char;
        }
        if *p == 0 {
            return found;
        }
        p = p.add(1);
    }
}

#[no_mangle]
pub unsafe extern "C" fn strstr(h: *const c_char, n: *const c_char) -> *mut c_char {
    let nl = len(n);
    if nl == 0 {
        return h as *mut c_char;
    }
    let mut p = h;
    while *p != 0 {
        if strncmp(p, n, nl) == 0 {
            return p as *mut c_char;
        }
        p = p.add(1);
    }
    core::ptr::null_mut()
}

unsafe fn in_set(c: c_char, set: *const c_char) -> bool {
    let mut p = set;
    while *p != 0 {
        if *p == c {
            return true;
        }
        p = p.add(1);
    }
    false
}

#[no_mangle]
pub unsafe extern "C" fn strspn(s: *const c_char, accept: *const c_char) -> usize {
    let mut n = 0;
    while *s.add(n) != 0 && in_set(*s.add(n), accept) {
        n += 1;
    }
    n
}

#[no_mangle]
pub unsafe extern "C" fn strcspn(s: *const c_char, reject: *const c_char) -> usize {
    let mut n = 0;
    while *s.add(n) != 0 && !in_set(*s.add(n), reject) {
        n += 1;
    }
    n
}

#[no_mangle]
pub unsafe extern "C" fn strpbrk(s: *const c_char, set: *const c_char) -> *mut c_char {
    let mut p = s;
    while *p != 0 {
        if in_set(*p, set) {
            return p as *mut c_char;
        }
        p = p.add(1);
    }
    core::ptr::null_mut()
}

#[no_mangle]
pub unsafe extern "C" fn memchr(s: *const c_void, c: c_int, n: usize) -> *mut c_void {
    let p = s as *const u8;
    for i in 0..n {
        if *p.add(i) == c as u8 {
            return p.add(i) as *mut c_void;
        }
    }
    core::ptr::null_mut()
}

#[no_mangle]
pub unsafe extern "C" fn strdup(s: *const c_char) -> *mut c_char {
    let _entry = crate::sig::enter();
    let n = len(s) + 1;
    let d = crate::stdlib::malloc(n) as *mut c_char;
    if !d.is_null() {
        core::ptr::copy_nonoverlapping(s, d, n);
    }
    d
}

#[no_mangle]
pub unsafe extern "C" fn strerror(e: c_int) -> *const c_char {
    crate::errno::message(e).as_ptr() as *const c_char
}

#[no_mangle]
pub unsafe extern "C" fn stpncpy(d: *mut c_char, s: *const c_char, n: usize) -> *mut c_char {
    let mut i = 0;
    while i < n && *s.add(i) != 0 {
        *d.add(i) = *s.add(i);
        i += 1;
    }
    let end = d.add(i);
    while i < n {
        *d.add(i) = 0;
        i += 1;
    }
    end
}

#[no_mangle]
pub unsafe extern "C" fn strtok_r(
    s: *mut c_char,
    delim: *const c_char,
    save: *mut *mut c_char,
) -> *mut c_char {
    let in_delim = |c: c_char| {
        let mut p = delim;
        while *p != 0 {
            if *p == c {
                return true;
            }
            p = p.add(1);
        }
        false
    };
    let mut p = if s.is_null() { *save } else { s };
    if p.is_null() {
        return core::ptr::null_mut();
    }
    while *p != 0 && in_delim(*p) {
        p = p.add(1);
    }
    if *p == 0 {
        *save = core::ptr::null_mut();
        return core::ptr::null_mut();
    }
    let start = p;
    while *p != 0 && !in_delim(*p) {
        p = p.add(1);
    }
    if *p == 0 {
        *save = core::ptr::null_mut();
    } else {
        *p = 0;
        *save = p.add(1);
    }
    start
}

static STRTOK_SAVE: AtomicPtr<c_char> = AtomicPtr::new(core::ptr::null_mut());

/// `strtok` keeps its place in one static, as the standard says (not for two threads at once: `strtok_r` is for that).
#[no_mangle]
pub unsafe extern "C" fn strtok(s: *mut c_char, delim: *const c_char) -> *mut c_char {
    let mut save = STRTOK_SAVE.load(Ordering::Relaxed);
    let r = strtok_r(s, delim, &mut save);
    STRTOK_SAVE.store(save, Ordering::Relaxed);
    r
}

/// `strsignal`: Linux's names for the signals the library has; any other is "Unknown signal N".
#[no_mangle]
pub unsafe extern "C" fn strsignal(sig: c_int) -> *mut c_char {
    static mut UNKNOWN: [u8; 32] = [0; 32];
    let name: &[u8] = match sig {
        1 => b"Hangup\0",
        2 => b"Interrupt\0",
        3 => b"Quit\0",
        4 => b"Illegal instruction\0",
        5 => b"Trace/breakpoint trap\0",
        6 => b"Aborted\0",
        7 => b"Bus error\0",
        8 => b"Floating point exception\0",
        9 => b"Killed\0",
        10 => b"User defined signal 1\0",
        11 => b"Segmentation fault\0",
        12 => b"User defined signal 2\0",
        13 => b"Broken pipe\0",
        14 => b"Alarm clock\0",
        15 => b"Terminated\0",
        17 => b"Child exited\0",
        18 => b"Continued\0",
        19 => b"Stopped (signal)\0",
        20 => b"Stopped\0",
        21 => b"Stopped (tty input)\0",
        22 => b"Stopped (tty output)\0",
        23 => b"Urgent I/O condition\0",
        24 => b"CPU time limit exceeded\0",
        25 => b"File size limit exceeded\0",
        26 => b"Virtual timer expired\0",
        27 => b"Profiling timer expired\0",
        28 => b"Window changed\0",
        29 => b"I/O possible\0",
        31 => b"Bad system call\0",
        _ => {
            let buf = &mut *core::ptr::addr_of_mut!(UNKNOWN);
            let text = b"Unknown signal ";
            buf[..text.len()].copy_from_slice(text);
            let mut digits = [0u8; 10];
            let (mut n, mut i) = (sig.unsigned_abs(), 0);
            loop {
                digits[i] = b'0' + (n % 10) as u8;
                n /= 10;
                i += 1;
                if n == 0 {
                    break;
                }
            }
            let mut at = text.len();
            if sig < 0 {
                buf[at] = b'-';
                at += 1;
            }
            while i > 0 {
                i -= 1;
                buf[at] = digits[i];
                at += 1;
            }
            buf[at] = 0;
            return buf.as_mut_ptr() as *mut c_char;
        }
    };
    name.as_ptr() as *mut c_char
}
