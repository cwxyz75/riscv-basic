//! The table of what a call needs when it is entered (WN5, `ksys::entry`): every call of the ABI is in exactly one list here, so a new call must be
//! classified by hand.
use abi::syscall as nr;
use ksys::{entry, Entry};

/// Sleeps: its refusals are WN3's.
const WAITS: &[usize] = &[
    nr::OBJECT_WAIT,
    nr::OBJECT_WAIT_BYTES,
    nr::PORT_WAIT_MANY,
    nr::CHANNEL_CALL_RESUME,
];

/// Makes nothing: never refused at entry, and its body never answers NO_MEMORY.
const NOTHING: &[usize] = &[
    nr::HANDLE_CLOSE,
    nr::OBJECT_SIGNALS,
    nr::OBJECT_SIGNAL,
    nr::OBJECT_SIGNAL_PEER,
    nr::TIMER_CANCEL,
    nr::CLOCK_SET,
    nr::SOCKET_READ,
    nr::SOCKET_READV,
    nr::SOCKET_SHUTDOWN,
    nr::PORT_UNBIND,
    nr::THREAD_SUSPEND,
    nr::THREAD_RESUME,
    nr::THREAD_INTERRUPT,
    nr::PROCESS_SUSPEND,
    nr::PROCESS_RESUME,
    nr::JOB_KILL,
    nr::EXCEPTION_RESUME,
    nr::INTERRUPT_ACK,
    nr::PORT_REARM,
    nr::THREAD_READ_STATE,
    nr::THREAD_WRITE_STATE,
];

/// Everything else, the futex calls included (they take no section, so the table is not asked about them).
#[rustfmt::skip]
const MAKES: &[usize] = &[
    nr::DEBUG_WRITE, nr::PROCESS_EXIT, nr::THREAD_YIELD, nr::DEBUG_STAT, nr::THREAD_SELF, nr::HANDLE_DUPLICATE, nr::HANDLE_REPLACE,
    nr::OBJECT_SET_NAME, nr::CHANNEL_CREATE, nr::CHANNEL_WRITE, nr::CHANNEL_READ, nr::CHANNEL_REPLY, nr::CHANNEL_CALL,
    nr::CHANNEL_REPLY_WAIT, nr::CHANNEL_SET_CAPACITY, nr::EVENT_CREATE, nr::OBJECT_GET_INFO, nr::TIMER_CREATE,
    nr::TIMER_SET, nr::TIMER_TAKE, nr::VMO_CREATE, nr::VMO_READ, nr::VMO_WRITE, nr::VMO_READ_ASYNC, nr::VMO_READ_RESULT,
    nr::VMO_SET_CONTENT_SIZE, nr::FILE_CREATE, nr::FILE_COPY, nr::VMO_CREATE_MAKER, nr::STREAM_CREATE, nr::STREAM_READV, nr::STREAM_WRITEV,
    nr::STREAM_SEEK, nr::STREAM_SET_FLAGS, nr::VMO_CREATE_PHYSICAL, nr::VMO_SEAL, nr::VMO_COMMIT, nr::VMO_DECOMMIT, nr::VMO_SET_SIZE,
    nr::PROCESS_CREATE, nr::PROCESS_SELF, nr::PROCESS_MAP, nr::PROCESS_UNMAP, nr::PROCESS_START, nr::PROCESS_KILL, nr::PROCESS_PROTECT,
    nr::PROCESS_SYNC_ICACHE, nr::THREAD_EXIT, nr::THREAD_SPAWN, nr::THREAD_SET_SCHED, nr::PROCESS_MAP_INFO, nr::VMO_CREATE_CHILD,
    nr::PROCESS_CLONE_REGION, nr::PROCESS_CLONE_HANDLES, nr::PROCESS_EXCEPTION_CHANNEL,
    nr::JOB_EXCEPTION_CHANNEL, nr::PAGER_CREATE, nr::PAGER_CREATE_VMO, nr::PAGER_SUPPLY, nr::PAGER_FAIL, nr::PAGER_QUERY_DIRTY,
    nr::PAGER_WRITEBACK_DONE, nr::PAGER_WRITEBACK_BEGIN, nr::PAGER_WRITEBACK_FAIL, nr::PAGER_ATTACH_GRANTS, nr::PAGER_GRANT,
    nr::PAGER_REVOKE, nr::PAGER_FAIL_GRANT, nr::SOCKET_CREATE, nr::SOCKET_WRITE, nr::SOCKET_SET_CAPACITY, nr::SOCKET_SET_WATERMARK,
    nr::SOCKET_WRITEV, nr::PORT_CREATE, nr::PORT_BIND, nr::PORT_QUEUE, nr::JOB_CREATE, nr::JOB_SET_LIMITS,
    nr::JOB_SET_SCHED, nr::RESOURCE_DTB, nr::FUTEX_WAIT, nr::FUTEX_WAKE, nr::FUTEX_LOCK_PI, nr::FUTEX_UNLOCK_PI, nr::FUTEX_REQUEUE,
    nr::MEMORY_PRESSURE_CREATE, nr::RESOURCE_SWAP, nr::SWAP_ATTACH, nr::SWAP_DONE, nr::JOB_SET_NONPAGED, nr::SYSTEM_SET_PLACEMENT,
    nr::HART_SET_ONLINE, nr::HART_INFO, nr::SYSTEM_SUSPEND, nr::INTERRUPT_CREATE, nr::IODOMAIN_CREATE, nr::IODOMAIN_MAP,
    nr::IODOMAIN_UNMAP, nr::IODOMAIN_DESTROY, nr::IODOMAIN_FAULT_READ, nr::VMO_CREATE_DMA_IN, nr::IODOMAIN_GRANT_VECTOR,
    nr::INTERRUPT_DELIVER_HERE,
    nr::CLOCK_CREATE,
];

#[test]
fn every_call_is_in_one_list_and_the_table_agrees() {
    for &(name, n) in nr::TABLE {
        let lists = [
            (MAKES, Entry::Makes),
            (NOTHING, Entry::Nothing),
            (WAITS, Entry::Waits),
        ];
        let found: Vec<Entry> = lists
            .iter()
            .flat_map(|(l, e)| l.iter().filter(|&&x| x == n).map(move |_| *e))
            .collect();
        assert_eq!(
            found.len(),
            1,
            "{name} must be in exactly one list: {found:?}"
        );
        // (whatever the other registers hold)
        for a in [[0; 6], [u64::MAX; 6]] {
            assert_eq!(entry(n, &a), found[0], "{name}");
        }
    }
    assert_eq!(
        MAKES.len() + NOTHING.len() + WAITS.len(),
        nr::TABLE.len(),
        "a list names a number the ABI has not"
    );
}
