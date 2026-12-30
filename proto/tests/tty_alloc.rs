//! FA8: the console server's line discipline reserves its rings when it is made (a refusal there is an answer), and nothing it does afterwards asks for
//! memory: every operation runs with the allocator refusing everything.

use failalloc::{arm, disarm, set_persist, start, sweep};
use proto::console::mode;
use proto::tty::{Ring, Tty};

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

#[test]
fn making_the_terminal_and_a_ring_is_refused_not_aborted() {
    let s = sweep(
        || (),
        |()| Tty::new(1024).map(drop),
        |()| (),
        |_, _, _, _| (),
    );
    assert!(s.points > 0 && s.refusals > 0, "{s:?}");
    let s = sweep(
        || (),
        |()| Ring::try_new(1024).map(drop),
        |()| (),
        |_, _, _, _| (),
    );
    assert!(s.points > 0 && s.refusals > 0, "{s:?}");
}

#[test]
fn no_operation_of_a_made_terminal_allocates() {
    let mut t = Tty::new(64).unwrap();
    let mut deliver = Ring::try_new(64).unwrap();
    let mut keep = Ring::try_new(32).unwrap();
    let mut out = [0u8; 512];
    start(1);
    set_persist(true);
    arm();
    for m in 0..=mode::ALL {
        t.set_mode(m, &mut deliver);
        for _ in 0..3 {
            // more than the queue and the delivery ring hold, so bytes are dropped and the notice is made
            t.client_out(b"a line of output that fills the queue and then some more of it\n\n");
            let _ = t.serial_in(b"typed\x7f line\r\x04\x1ab\x1c\x03\x1d", &mut deliver);
            let _ = t.serial_in(&[b'x'; 100], &mut deliver);
            let _ = t.serial_in(b"\r", &mut deliver);
            t.query_size();
            let _ = t.serial_in(b"\x1b[24;80R", &mut deliver);
            t.query_size();
            let _ = t.serial_in(b"\x1b[2", &mut deliver);
            let _ = t.cancel_query(&mut deliver);
            while t.has_output() {
                let n = t.take_out(&mut out[..7]);
                keep.push_newest(&out[..n]);
            }
            deliver.consume(deliver.len());
        }
    }
    let made = disarm();
    set_persist(false);
    start(0);
    assert_eq!(made, 0);
}
