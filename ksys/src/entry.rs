//! What a call needs of the heap when it is entered (WN5, S9 wait guarantee): **the single place** that says which calls may be refused there
//! (INVARIANTS.md). A call that only gives back, signals, reads, cancels, suspends, resumes, interrupts or waits makes nothing, so it must not be
//! refused for want of the call context it would run in: the kernel runs it over the thread's own section when the heap has none.

use abi::syscall as nr;

/// How call `n` is entered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    /// The call makes something: NO_MEMORY at entry is its answer as it is its body's.
    Makes,
    /// The call makes nothing: never refused at entry, and its body never answers NO_MEMORY for the heap (SYSCALLS.md names what may).
    Nothing,
    /// The call may sleep: it takes the thread's own section at entry (WN3).
    Waits,
}

/// The entry of call `n` with argument registers `a`. A call not listed makes something. (The futex calls take no section and are not asked about.)
/// `socket_readv`'s flags are in the caller's memory, not in `a`: it is `Nothing`, and one that asks for RIGHTS may still be refused by its body
/// for the handle it makes. `channel_call_resume` waits (it sends nothing): a reply with handles needs a section of its own, and refused one the call
/// stays kept and the answer is NO_MEMORY with its id (WN6).
pub fn entry(n: usize, _a: &[u64; 6]) -> Entry {
    match n {
        nr::OBJECT_WAIT | nr::OBJECT_WAIT_BYTES | nr::PORT_WAIT_MANY | nr::CHANNEL_CALL_RESUME => {
            Entry::Waits
        }
        nr::HANDLE_CLOSE
        | nr::OBJECT_SIGNALS
        | nr::OBJECT_SIGNAL
        | nr::OBJECT_SIGNAL_PEER
        | nr::TIMER_CANCEL
        | nr::CLOCK_SET
        | nr::SOCKET_READ
        | nr::SOCKET_READV
        | nr::SOCKET_SHUTDOWN
        | nr::PORT_UNBIND
        | nr::PORT_REARM
        | nr::THREAD_READ_STATE
        | nr::THREAD_WRITE_STATE
        | nr::THREAD_SUSPEND
        | nr::THREAD_RESUME
        | nr::THREAD_INTERRUPT
        | nr::PROCESS_SUSPEND
        | nr::PROCESS_RESUME
        | nr::JOB_KILL
        | nr::EXCEPTION_RESUME
        | nr::INTERRUPT_ACK => Entry::Nothing,
        _ => Entry::Makes,
    }
}
