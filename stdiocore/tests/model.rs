//! A descriptor that moves a few bytes at a time and waits when it likes, with a handler at every wait that writes, flushes, reads, closes
//! the stream or jumps out. Every byte of a script is a different number, so a repeat or a hole is seen.

use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use stdiocore::{fill, flush, put, write, Buf, Op, Step, Stream};

const CAP: usize = 8;
const SCRIPTS: u64 = 4000;

#[derive(Debug, PartialEq, Clone, Copy)]
enum E {
    Interrupted,
    Closed,
}

struct Jump;

struct Fake {
    data: [u8; CAP],
    rpos: usize,
    rlen: usize,
    wlen: usize,
    open: bool,
    /// What the descriptor was given.
    out: Vec<u8>,
    /// What it has to give, from `next_in` on.
    input: Vec<u8>,
    next_in: usize,
    /// What `getc` answered, the handler's included.
    read: Vec<u8>,
    seed: u64,
    /// The next byte of output a script makes: each once.
    next_byte: u8,
    /// Every write call's bytes, in the order the calls began, and whether it returned.
    calls: Vec<(Vec<u8>, Option<usize>)>,
    depth: u32,
    waits: u32,
    reader: bool,
}

impl Fake {
    fn new(seed: u64) -> Fake {
        Fake {
            data: [0; CAP],
            rpos: 0,
            rlen: 0,
            wlen: 0,
            open: true,
            out: Vec::new(),
            input: (1..=120).collect(),
            next_in: 0,
            read: Vec::new(),
            seed,
            next_byte: 1,
            calls: Vec::new(),
            depth: 0,
            waits: 0,
            reader: seed & 1 == 0,
        }
    }

    fn rnd(&mut self, n: u64) -> u64 {
        self.seed = self
            .seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.seed >> 33) % n
    }

    fn bytes(&mut self) -> Vec<u8> {
        let n = (self.rnd(14) as u8).min(200 - self.next_byte.min(200));
        let v = (self.next_byte..self.next_byte + n).collect();
        self.next_byte += n;
        v
    }

    /// One call of the program's (or the handler's) on the stream: a script writes or reads, C wanting a positioning call between.
    fn call(&mut self) {
        let what = if self.reader { 4 } else { self.rnd(4) };
        match what {
            0 | 1 => {
                let v = self.bytes();
                let line = self.rnd(3) == 0;
                let at = self.calls.len();
                self.calls.push((v.clone(), None));
                let (n, _) = put(self, &v, line);
                self.calls[at].1 = Some(n);
            }
            2 => {
                let v = self.bytes();
                // (an unbuffered write: nothing of the buffer's is ahead of it)
                if self.wlen == 0 {
                    let at = self.calls.len();
                    self.calls.push((v.clone(), None));
                    let (n, _) = write(self, &v);
                    self.calls[at].1 = Some(n);
                }
            }
            3 => {
                let _ = flush(self);
            }
            _ => {
                let _ = self.getc();
            }
        }
    }

    fn getc(&mut self) -> Option<u8> {
        if !fill(self).ok()? {
            return None;
        }
        let c = self.data[self.rpos];
        self.rpos += 1;
        self.read.push(c);
        Some(c)
    }

    fn check(&self, what: &str) {
        let mut all = self.out.clone();
        all.extend_from_slice(&self.data[..self.wlen]);
        let mut seen = [false; 256];
        for &b in &all {
            assert!(!seen[b as usize], "{what}: byte {b} twice in {all:?}");
            seen[b as usize] = true;
        }
        for (v, took) in &self.calls {
            // the call's bytes that are there are its first ones, in order: all it said it took (a closed stream took what it had)
            let at: Vec<usize> = v
                .iter()
                .filter_map(|b| all.iter().position(|x| x == b))
                .collect();
            assert!(
                v[..at.len()].iter().all(|b| seen[*b as usize]),
                "{what}: a hole in {v:?}: {all:?}"
            );
            assert!(
                at.windows(2).all(|w| w[0] < w[1]),
                "{what}: out of order {v:?}: {all:?}"
            );
            if let (Some(n), true) = (*took, self.open) {
                assert!(at.len() >= n, "{what}: {n} taken of {v:?}, there: {all:?}");
            }
        }
        // what was read is the input's, each once, in order
        assert_eq!(
            self.read[..],
            self.input[..self.read.len()],
            "{what}: input"
        );
    }
}

impl Stream for Fake {
    type Wait = ();
    type Error = E;

    fn buf(&mut self) -> Option<Buf<'_>> {
        self.open.then_some(Buf {
            data: &mut self.data,
            rpos: &mut self.rpos,
            rlen: &mut self.rlen,
            wlen: &mut self.wlen,
        })
    }

    fn prepare(&mut self, _write: bool) -> Result<(), E> {
        if self.rnd(8) == 0 {
            self.wait(())?;
        }
        Ok(())
    }

    fn step(&mut self, op: Op<'_>) -> Step<(), E> {
        // (after enough waits the descriptor only moves: the scripts end)
        if self.waits < 30 && self.rnd(3) == 0 {
            return Step::Would(());
        }
        let most = self.rnd(5) as usize + 1;
        match op {
            Op::Buffered(n) => {
                let k = n.min(most);
                self.out.extend_from_slice(&self.data[..k]);
                Step::Moved(k)
            }
            Op::Write(d) => {
                let k = d.len().min(most);
                self.out.extend_from_slice(&d[..k]);
                Step::Moved(k)
            }
            Op::Fill => {
                assert!(self.rpos == self.rlen, "a fill over input not taken");
                let k = most.min(CAP).min(self.input.len() - self.next_in);
                self.data[..k].copy_from_slice(&self.input[self.next_in..self.next_in + k]);
                self.next_in += k;
                Step::Moved(k)
            }
        }
    }

    fn wait(&mut self, (): ()) -> Result<(), E> {
        self.waits += 1;
        if self.depth >= 3 {
            return Ok(());
        }
        self.depth += 1;
        let r = match self.rnd(10) {
            0 => Err(E::Interrupted),
            1 => {
                self.open = false;
                Ok(())
            }
            2 => {
                self.depth -= 1;
                resume_unwind(Box::new(Jump));
            }
            3..=6 => {
                if self.open {
                    self.call();
                }
                Ok(())
            }
            _ => Ok(()),
        };
        self.depth -= 1;
        r
    }

    fn keeps(e: &E) -> bool {
        *e == E::Interrupted
    }

    fn closed() -> E {
        E::Closed
    }
}

#[test]
fn every_byte_once_whatever_a_handler_does_at_a_wait() {
    for seed in 0..SCRIPTS {
        let mut f = Fake::new(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (seed >> 1));
        for _ in 0..12 {
            // (a jump out lands here, with the stream as it was left)
            let r = catch_unwind(AssertUnwindSafe(|| f.call()));
            if let Err(p) = r {
                if !p.is::<Jump>() {
                    resume_unwind(p);
                }
                f.depth = 0;
            }
            f.check(&format!("seed {seed}"));
            if !f.open {
                break;
            }
        }
    }
}
