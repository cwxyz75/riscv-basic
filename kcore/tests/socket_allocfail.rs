//! IPK2: every allocation of a socket write is refused in turn (`failalloc::sweep`, in the single-failure mode and the persistent one, where every allocation from the n-th on
//! fails, as a spent heap does): **an empty socket always takes an ordinary write**: the end's reserve page was made with the end, so a write of up to `PIPE_BUF` bytes to an
//! empty end is taken whole (and a bigger one takes at least a page), whatever the heap says. A refusal with bytes unread is `SHOULD_WAIT` or `NO_MEMORY`, never a panic, a
//! torn write, or a change of the end's contents. (The kernel's own heap for the vectors of a call is reached through the same fallible allocations.)
use abi::status::Status;
use kcore::handle::HandleTable;
use kcore::ipc::*;

mod common;

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

struct W {
    reg: kcore::ipc::KOwned,
    t: HandleTable,
    jobs: kcore::job::Jobs,
    a: abi::Handle,
    b: abi::Handle,
    /// The bytes written (made before the sweep arms the allocator: the test's own allocations are not the code under test).
    data: Vec<u8>,
}

fn world(preload: usize) -> W {
    let mut reg = kcore::ipc::KOwned::new();
    let mut t = HandleTable::new(64);
    let mut jobs = kcore::job::Jobs::new();
    let (a, b) = {
        let mut q = Quota::uncharged(&mut jobs);
        socket_create_in(&mut reg.cx(), &mut t, &mut q).unwrap()
    };
    if preload > 0 {
        socket_write_in(&mut reg.cx(), &t, a, &vec![9u8; preload], 0, &mut jobs).unwrap();
    }
    W {
        reg,
        t,
        jobs,
        a,
        b,
        data: vec![1u8; 70_000],
    }
}

fn write(w: &mut W, n: usize, flags: u64) -> Result<usize, Status> {
    socket_write_in(&mut w.reg.cx(), &w.t, w.a, &w.data[..n], flags, &mut w.jobs)
}

#[test]
fn an_empty_socket_always_takes_an_ordinary_write() {
    for (n, flags) in [
        (1usize, 0u64),
        (100, 0),
        (256, 0),
        (257, 0),
        (1000, 0),
        (4096, 0),
        (4096, abi::socket_write_flags::ATOMIC),
        (3000, abi::socket_write_flags::ATOMIC),
    ] {
        let stats = failalloc::sweep(
            || world(0),
            |w| {
                let r = write(w, n, flags);
                assert_eq!(r, Ok(n), "an empty socket takes {n} bytes (flags {flags})");
                Ok::<usize, ()>(n)
            },
            |_| (),
            |_, _, _, _| {},
        );
        assert!(stats.points > 0);
    }
}

#[test]
fn a_bigger_write_to_an_empty_socket_takes_at_least_the_reserve() {
    for n in [4097usize, 10_000, 65_536] {
        failalloc::sweep(
            || world(0),
            |w| {
                let r = write(w, n, 0);
                match r {
                    Ok(k) => assert!(k >= 4096.min(n), "took {k} of {n}"),
                    Err(e) => panic!("an empty socket refused {n} bytes: {e:?}"),
                }
                Ok::<usize, ()>(n)
            },
            |_| (),
            |_, _, _, _| {},
        );
    }
}

#[test]
fn a_refusal_with_bytes_unread_changes_nothing() {
    for n in [1usize, 300, 4096, 20_000] {
        failalloc::sweep_eq(
            || world(5000),
            |w| match write(w, n, 0) {
                Ok(_) | Err(Status::ShouldWait) => Ok::<(), Status>(()),
                // (with bytes unread a read will give pages back: the heap's refusal is a wait, never NO_MEMORY)
                Err(e) => panic!("{e:?}"),
            },
            // (what the reader can see)
            |w| socket_peek(&w.reg.reg, &w.t, w.b, 1 << 20).unwrap_or(0),
        );
    }
}
