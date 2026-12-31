//! `drain` (T52): what a handler adds while the descriptor is waited for is written too, where `flush` leaves it.

use stdiocore::{drain, flush, Buf, Op, Step, Stream};

/// A descriptor that waits before every write and moves two bytes at a time; a handler in each wait adds one byte, `adds` times.
struct Slow {
    data: [u8; 64],
    rpos: usize,
    rlen: usize,
    wlen: usize,
    ready: bool,
    adds: usize,
    out: Vec<u8>,
}

impl Stream for Slow {
    type Wait = ();
    type Error = ();

    fn buf(&mut self) -> Option<Buf<'_>> {
        Some(Buf {
            data: &mut self.data,
            rpos: &mut self.rpos,
            rlen: &mut self.rlen,
            wlen: &mut self.wlen,
        })
    }

    fn prepare(&mut self, _: bool) -> Result<(), ()> {
        Ok(())
    }

    fn step(&mut self, op: Op<'_>) -> Step<(), ()> {
        if !std::mem::take(&mut self.ready) {
            return Step::Would(());
        }
        let Op::Buffered(n) = op else { unreachable!() };
        let n = n.min(2);
        self.out.extend_from_slice(&self.data[..n]);
        Step::Moved(n)
    }

    fn wait(&mut self, (): ()) -> Result<(), ()> {
        self.ready = true;
        if self.adds > 0 {
            self.adds -= 1;
            self.data[self.wlen] = b'y';
            self.wlen += 1;
        }
        Ok(())
    }

    fn keeps((): &()) -> bool {
        false
    }

    fn closed() {}
}

fn slow() -> Slow {
    let mut s = Slow {
        data: [0; 64],
        rpos: 0,
        rlen: 0,
        wlen: 3,
        ready: false,
        adds: 4,
        out: Vec::new(),
    };
    s.data[..3].copy_from_slice(b"abc");
    s
}

#[test]
fn drain_writes_what_is_added_while_it_waits_and_flush_does_not() {
    let mut s = slow();
    drain(&mut s).unwrap();
    assert_eq!((s.wlen, s.out.as_slice()), (0, &b"abcyyy"[..]));
    let mut s = slow();
    flush(&mut s).unwrap();
    assert_eq!(s.out, b"abc");
    assert!(s.wlen > 0);
}
