//! WN7: a wait or a read that *fails* is a defect with its own ending, never "the terminal is gone" and never a spin. The daemons have no host
//! tests of their own, so what they decide is here and they call it.
use abi::status::Status;
use supervise::console::{LineReader, ReadEnd, Serial};
use supervise::wait::{woken, Woken};

/// A serial line that answers each read with the next of `reads`, and then repeats the last for ever. It counts the reads.
struct Fake {
    reads: Vec<Result<&'static [u8], i32>>,
    calls: usize,
    echoed: String,
}

impl Fake {
    fn new(reads: &[Result<&'static [u8], i32>]) -> Fake {
        Fake {
            reads: reads.to_vec(),
            calls: 0,
            echoed: String::new(),
        }
    }
}

impl Serial for Fake {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, i32> {
        let r = self.reads[self.calls.min(self.reads.len() - 1)];
        self.calls += 1;
        assert!(self.calls <= 8, "the reader goes round on a failed read");
        r.map(|b| {
            buf[..b.len()].copy_from_slice(b);
            b.len()
        })
    }

    fn echo(&mut self, text: &str) {
        self.echoed.push_str(text);
    }
}

fn line(fake: &mut Fake, secret: bool) -> Result<Vec<u8>, ReadEnd> {
    let mut out = [0u8; 16];
    let n = LineReader::new().read_line(fake, secret, &mut out)?;
    Ok(out[..n].to_vec())
}

#[test]
fn a_failed_console_read_is_not_terminal_gone() {
    let mut failed = Fake::new(&[Ok(b"ab"), Err(Status::AccessDenied.code())]);
    let end = line(&mut failed, false).unwrap_err();
    assert_eq!(end, ReadEnd::Failed(Status::AccessDenied.code()));
    assert_eq!(end.exit_code(), 48);
    assert_eq!(failed.calls, 2);

    // (the peer's close, as the status and as `rt::io::read` gives it)
    for gone in [Err(Status::PeerClosed.code()), Ok(&b""[..])] {
        let mut fake = Fake::new(&[gone]);
        let end = line(&mut fake, false).unwrap_err();
        assert_eq!(end, ReadEnd::Gone);
        assert_eq!(end.exit_code(), 47);
    }
}

#[test]
fn a_line_is_edited_and_echoed_as_before() {
    let mut fake = Fake::new(&[Ok(b"ax\x7fb\r\nnext\n")]);
    let mut reader = LineReader::new();
    let mut out = [0u8; 16];
    let n = reader.read_line(&mut fake, false, &mut out).unwrap();
    assert_eq!(&out[..n], b"ab");
    assert_eq!(fake.echoed, "ax\x08 \x08b\r\n");
    // (what was read and not used is the next line, with no read)
    let n = reader.read_line(&mut fake, true, &mut out).unwrap();
    assert_eq!(&out[..n], b"next");
    assert_eq!(fake.calls, 1);
    assert_eq!(fake.echoed, "ax\x08 \x08b\r\n\r\n");

    // (no more than the room given)
    let mut long = Fake::new(&[Ok(b"0123456789abcdefgh\r")]);
    assert_eq!(line(&mut long, true).unwrap(), b"0123456789abcdef");
}

/// The shape of every supervisor's loop: round on what the wait brought, out on a wait that failed.
fn supervise_until_failed(wait: impl FnMut() -> i32) -> (i32, usize) {
    let mut wait = wait;
    let mut calls = 0;
    loop {
        calls += 1;
        assert!(calls <= 8, "the supervisor goes round on a failed wait");
        if let Err(status) = woken(wait()) {
            return (status, calls);
        }
    }
}

#[test]
fn netsup_ends_on_a_failed_wait() {
    // a closed port handle: the first wait is the last
    let closed = Status::BadHandle.code();
    assert_eq!(supervise_until_failed(|| closed), (closed, 1));
    // what a wait is for goes on
    assert_eq!(woken(Status::Ok.code()), Ok(Woken::Ready));
    assert_eq!(woken(Status::TimedOut.code()), Ok(Woken::TimedOut));
    let mut answers = [0, Status::TimedOut.code(), 0, Status::NoMemory.code()].into_iter();
    assert_eq!(
        supervise_until_failed(|| answers.next().unwrap()),
        (Status::NoMemory.code(), 4)
    );
}
