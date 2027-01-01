//! The signal frame (SGN3): the bytes of Linux riscv64's `rt_sigframe`, with the vector extension's record, built from and read back into the
//! layouts of `thread_read_state` (`abi::thread_state`). Pure: the C library's signal thread writes a frame into a save area it owns, the stub
//! on the target copies it to the stack, and on the return the restorer copies it back and the signal thread reads it here.
//!
//! ```text
//! 0     siginfo (128)
//! 128   ucontext: uc_flags, uc_link, uc_stack (24), uc_sigmask (8, padded to 128), then at +176 uc_mcontext:
//! 304     pc, x1 to x31 (256)
//! 560     f0 to f31, fcsr (in the union of the FP states, 528)
//! 1080    the first extension header: the vector record {magic, size, vstart, vl, vtype, vcsr, vlenb, datap, v0 to v31}, then the END header
//! ```
//!
//! After Linux's frame (rounded to 16) comes a trailer of the C library's own ([`Trailer`]), which no program is told of.
//! The offsets are checked against the kernel's headers (`tests/linux_riscv64.tsv`).

#![no_std]
#![forbid(unsafe_code)]

pub const SIGINFO_SIZE: usize = 128;
pub const UC: usize = SIGINFO_SIZE;
pub const UC_SIZE: usize = 960;
pub const UC_FLAGS: usize = 0;
pub const UC_LINK: usize = 8;
pub const UC_STACK: usize = 16;
pub const UC_SIGMASK: usize = 40;
pub const UC_MCONTEXT: usize = 176;
/// Offsets from the start of the ucontext.
pub const UC_REGS: usize = UC_MCONTEXT;
pub const UC_FPREGS: usize = 432;
pub const FP_FCSR: usize = 256;
pub const UC_EXT_RESERVED: usize = 948;
pub const UC_EXT_HDR: usize = 952;
pub const HDR_SIZE: usize = 8;
pub const V_STATE_SIZE: usize = 48;
pub const V_MAGIC: u32 = 0x5346_5457;
pub const END_MAGIC: u32 = 0;
/// `sizeof(struct rt_sigframe)`.
pub const FIXED_SIZE: usize = SIGINFO_SIZE + UC_SIZE;
/// The trailer's room.
/// The trailer is the top of the frame, and a handler may push on the interrupted stack (a runtime's injected call, or two words
/// written just under the `sp` of the code it interrupted), over the last of it: its last 16 bytes are nothing, and what is read by
/// value and could move the program's registers, the library's address, is at the bottom, with its complement.
pub const TRAILER_SIZE: usize = TRAILER_WORDS_OFFSET + 8 * TRAILER_WORDS + 16;
/// The words of the trailer, which are the C library's.
pub const TRAILER_WORDS: usize = 8;
const TRAILER_LIBRARY: usize = 8;
const TRAILER_WORDS_OFFSET: usize = 24;
const TRAILER_MAGIC: u64 = 0x6d61_7266_6769_7373;

/// Where the signal stack's ucontext is, from the frame's start: `a2` of a handler.
pub const UCONTEXT_AT: usize = UC;

/// The bytes of Linux's frame for a machine with vector registers of `vlenb` bytes (0: no vector record).
pub const fn linux_size(vlenb: usize) -> usize {
    if vlenb == 0 {
        FIXED_SIZE
    } else {
        FIXED_SIZE + HDR_SIZE + V_STATE_SIZE + 32 * vlenb
    }
}

/// Linux's frame and the trailer: what is copied to the stack and back.
pub const fn frame_size(vlenb: usize) -> usize {
    trailer_at(vlenb) + TRAILER_SIZE
}

const fn trailer_at(vlenb: usize) -> usize {
    (linux_size(vlenb) + 15) & !15
}

/// The bytes of a `thread_state` VECTOR record: vtype, vl, vstart, vcsr, then the registers.
pub const fn vector_state_len(vlenb: usize) -> usize {
    32 + 32 * vlenb
}

/// What a handler is told of the signal: `siginfo_t`'s head. `value` is the union at offset 16: `si_addr` for a fault, the sender's
/// `si_pid` and `si_uid` for `kill`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Info {
    pub signo: i32,
    pub errno: i32,
    pub code: i32,
    pub value: u64,
    /// The word at offset 24: a timer's `si_value` (SGN5).
    pub sigval: u64,
}

/// The parts of the `ucontext` that are not registers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Context {
    pub flags: u64,
    pub link: u64,
    pub stack_sp: u64,
    pub stack_flags: i32,
    pub stack_size: u64,
    pub sigmask: u64,
}

/// The C library's own words behind the frame: what of the thread's state the return puts back. What they say is its own
/// (`libc`'s `words.rs`).
pub type Trailer = [u64; TRAILER_WORDS];

/// Where the trailer's words lie in a frame.
pub const fn trailer_words_at(vlenb: usize) -> usize {
    trailer_at(vlenb) + TRAILER_WORDS_OFFSET
}

/// The registers, in `thread_read_state`'s layouts: GENERAL is x1 to x31 then pc, FP is f0 to f31 then fcsr.
pub type General = [u64; 32];
pub type Float = [u64; 33];

fn put(to: &mut [u8], at: usize, v: u64) {
    to[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

fn put32(to: &mut [u8], at: usize, v: u32) {
    to[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn get(from: &[u8], at: usize) -> u64 {
    let mut b = [0; 8];
    b.copy_from_slice(&from[at..at + 8]);
    u64::from_le_bytes(b)
}

fn get32(from: &[u8], at: usize) -> u32 {
    let mut b = [0; 4];
    b.copy_from_slice(&from[at..at + 4]);
    u32::from_le_bytes(b)
}

/// Write the frame into `frame`, which will lie at address `base` on the thread's stack. `vector` is a VECTOR state of
/// [`vector_state_len`]`(vlenb)` bytes, or empty. False (nothing to use) if `frame` is shorter than [`frame_size`] or `vector` is of another length.
#[allow(clippy::too_many_arguments)]
pub fn write(
    frame: &mut [u8],
    base: u64,
    info: &Info,
    context: &Context,
    general: &General,
    float: &Float,
    vector: &[u8],
    vlenb: usize,
    library: u64,
    trailer: &Trailer,
) -> bool {
    let size = frame_size(vlenb);
    if frame.len() < size || (vlenb != 0 && vector.len() != vector_state_len(vlenb)) {
        return false;
    }
    let f = &mut frame[..size];
    f.fill(0);
    put32(f, 0, info.signo as u32);
    put32(f, 4, info.errno as u32);
    put32(f, 8, info.code as u32);
    put(f, 16, info.value);
    put(f, 24, info.sigval);
    put(f, UC + UC_FLAGS, context.flags);
    put(f, UC + UC_LINK, context.link);
    put(f, UC + UC_STACK, context.stack_sp);
    put32(f, UC + UC_STACK + 8, context.stack_flags as u32);
    put(f, UC + UC_STACK + 16, context.stack_size);
    put(f, UC + UC_SIGMASK, context.sigmask);
    put(f, UC + UC_REGS, general[31]);
    for (i, &x) in general[..31].iter().enumerate() {
        put(f, UC + UC_REGS + 8 * (i + 1), x);
    }
    for (i, &x) in float[..32].iter().enumerate() {
        put(f, UC + UC_FPREGS + 8 * i, x);
    }
    put32(f, UC + UC_FPREGS + FP_FCSR, float[32] as u32);
    let mut end = UC + UC_EXT_HDR;
    if vlenb != 0 {
        put32(f, end, V_MAGIC);
        put32(f, end + 4, (HDR_SIZE + V_STATE_SIZE + 32 * vlenb) as u32);
        let state = end + HDR_SIZE;
        let data = state + V_STATE_SIZE;
        // (the record's order is vstart, vl, vtype, vcsr; the kernel's is vtype, vl, vstart, vcsr)
        put(f, state, get(vector, 16));
        put(f, state + 8, get(vector, 8));
        put(f, state + 16, get(vector, 0));
        put(f, state + 24, get(vector, 24));
        put(f, state + 32, vlenb as u64);
        put(f, state + 40, base + data as u64);
        f[data..data + 32 * vlenb].copy_from_slice(&vector[32..]);
        end = data + 32 * vlenb;
    }
    put32(f, end, END_MAGIC);
    put32(f, end + 4, 0);
    let t = trailer_at(vlenb);
    put(f, t, TRAILER_MAGIC);
    put(f, t + TRAILER_LIBRARY, library);
    put(f, t + TRAILER_LIBRARY + 8, !library);
    for (i, &x) in trailer.iter().enumerate() {
        put(f, t + TRAILER_WORDS_OFFSET + 8 * i, x);
    }
    true
}

/// Change the trailer's words in a frame that [`write`] made.
pub fn set_trailer(frame: &mut [u8], vlenb: usize, trailer: &Trailer) {
    for (i, &x) in trailer.iter().enumerate() {
        put(frame, trailer_words_at(vlenb) + 8 * i, x);
    }
}

/// Move what a frame made where the system library was elsewhere (a `fork` child's, made in its parent) says of it: each of the
/// context's `pc` and `x1` to `x31` that lie in the `len` bytes from the library's address in the frame is moved as far as `here`
/// is from there; the answer is that address. A frame made where the library is, one that does not say (0), or one with no trailer
/// is left alone (`None`).
pub fn relocate(frame: &mut [u8], vlenb: usize, here: u64, len: u64) -> Option<u64> {
    let t = trailer_at(vlenb);
    if frame.len() < frame_size(vlenb) || get(frame, t) != TRAILER_MAGIC {
        return None;
    }
    let was = get(frame, t + TRAILER_LIBRARY);
    if was == 0 || was == here || get(frame, t + TRAILER_LIBRARY + 8) != !was {
        return None;
    }
    for at in (0..32).map(|i| UC + UC_REGS + 8 * i) {
        let v = get(frame, at);
        if v.wrapping_sub(was) < len {
            put(frame, at, v - was + here);
        }
    }
    put(frame, t + TRAILER_LIBRARY, here);
    put(frame, t + TRAILER_LIBRARY + 8, !here);
    Some(was)
}

/// The trailer of a frame and the `pc` and `sp` its context now says, or `None` if `frame` is short or its trailer is not one.
pub fn left_at(frame: &[u8], vlenb: usize) -> Option<(Trailer, u64, u64)> {
    let t = trailer_at(vlenb);
    if frame.len() < frame_size(vlenb) || get(frame, t) != TRAILER_MAGIC {
        return None;
    }
    Some((
        trailer_of(frame, t),
        get(frame, UC + UC_REGS),
        get(frame, UC + UC_REGS + 8 * 2),
    ))
}

fn trailer_of(f: &[u8], t: usize) -> Trailer {
    core::array::from_fn(|i| get(f, t + TRAILER_WORDS_OFFSET + 8 * i))
}

/// Read a frame back, with whatever a handler changed in it: the registers into `general`, `float` and `vector` (as [`write`] takes them),
/// and the rest returned. `None` for a frame whose records a handler broke (Linux ends such a thread with `SIGSEGV`).
pub fn read(
    frame: &[u8],
    general: &mut General,
    float: &mut Float,
    vector: &mut [u8],
    vlenb: usize,
) -> Option<(Context, Trailer)> {
    let size = frame_size(vlenb);
    if frame.len() < size || (vlenb != 0 && vector.len() != vector_state_len(vlenb)) {
        return None;
    }
    let f = &frame[..size];
    let t = trailer_at(vlenb);
    if get(f, t) != TRAILER_MAGIC || get32(f, UC + UC_EXT_RESERVED) != 0 {
        return None;
    }
    let mut end = UC + UC_EXT_HDR;
    if vlenb != 0 {
        if get32(f, end) != V_MAGIC
            || get32(f, end + 4) as usize != HDR_SIZE + V_STATE_SIZE + 32 * vlenb
        {
            return None;
        }
        let state = end + HDR_SIZE;
        let data = state + V_STATE_SIZE;
        put(vector, 0, get(f, state + 16));
        put(vector, 8, get(f, state + 8));
        put(vector, 16, get(f, state));
        put(vector, 24, get(f, state + 24));
        // (`datap` is where `write` put the registers; a handler changes them there)
        vector[32..].copy_from_slice(&f[data..data + 32 * vlenb]);
        end = data + 32 * vlenb;
    }
    if get32(f, end) != END_MAGIC || get32(f, end + 4) != 0 {
        return None;
    }
    general[31] = get(f, UC + UC_REGS);
    for (i, x) in general[..31].iter_mut().enumerate() {
        *x = get(f, UC + UC_REGS + 8 * (i + 1));
    }
    for (i, x) in float[..32].iter_mut().enumerate() {
        *x = get(f, UC + UC_FPREGS + 8 * i);
    }
    // (fcsr has eight defined bits)
    float[32] = u64::from(get32(f, UC + UC_FPREGS + FP_FCSR) & 0xff);
    let context = Context {
        flags: get(f, UC + UC_FLAGS),
        link: get(f, UC + UC_LINK),
        stack_sp: get(f, UC + UC_STACK),
        stack_flags: get32(f, UC + UC_STACK + 8) as i32,
        stack_size: get(f, UC + UC_STACK + 16),
        sigmask: get(f, UC + UC_SIGMASK),
    };
    Some((context, trailer_of(f, t)))
}
