//! A file an open made, was refused and could not take back for want of memory: no request is handed it, so nothing it holds is removed later.

use doofs::unmade::Unmade;
use doofs::{Error, Fs, FsError, Limits, ROOT};
use fsfmt::{mkfs, mount, DevError, Device, MemDevice, BLOCK};

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

fn short<T>(f: impl FnOnce() -> T) -> T {
    failalloc::start(1);
    failalloc::set_persist(true);
    failalloc::arm();
    let r = f();
    failalloc::disarm();
    failalloc::set_persist(false);
    r
}

#[test]
fn a_file_still_to_be_taken_back_is_handed_to_no_request() {
    let mut dev = MemDevice::new(600);
    mkfs(&mut dev, *b"unmade-test-uuid", "u").unwrap();
    let mut fs = Fs::open(mount(dev).unwrap(), Limits::default()).unwrap();
    let mut unmade = Unmade::new();
    unmade.prepare(b"x").unwrap();
    let node = fs.create_file(ROOT, b"x").unwrap();
    assert_eq!(
        short(|| fs.unlink(ROOT, b"x")),
        Err(FsError::Fs(Error::NoMemory))
    );
    unmade.keep(ROOT, node);
    assert!(!short(|| unmade.retry(&mut fs)), "still no memory");
    // another open of the name, while there is no memory to take it back
    assert_eq!(
        short(|| unmade.admit(&mut fs, ROOT, b"x")),
        Err(FsError::Fs(Error::NoMemory)),
        "the request is refused, not handed the file"
    );
    assert_eq!(unmade.admit(&mut fs, ROOT, b"other"), Ok(()));
    // with memory, it is gone before the request looks
    assert_eq!(unmade.admit(&mut fs, ROOT, b"x"), Ok(()));
    assert_eq!(fs.lookup(ROOT, b"x"), Err(FsError::Fs(Error::NotFound)));
    // and a new file of that name is nobody's to remove
    fs.create_file(ROOT, b"x").unwrap();
    assert!(!unmade.retry(&mut fs));
    assert!(fs.lookup(ROOT, b"x").is_ok());
}

/// A disk that answers `Io` while told to: a block that is not there yet, inside a request's attempt.
struct Flaky(MemDevice, std::rc::Rc<std::cell::Cell<bool>>);

impl Device for Flaky {
    fn blocks(&self) -> u64 {
        self.0.blocks()
    }
    fn read(&mut self, a: u64, b: &mut [u8; BLOCK]) -> Result<(), DevError> {
        if self.1.get() {
            return Err(DevError::Io);
        }
        self.0.read(a, b)
    }
    fn write(&mut self, a: u64, d: &[u8; BLOCK]) -> Result<(), DevError> {
        self.0.write(a, d)
    }
    fn flush(&mut self) -> Result<(), DevError> {
        self.0.flush()
    }
}

/// `x`, made by a refused open and listed.
fn listed<D: Device>(fs: &mut Fs<D>) -> Unmade {
    let mut unmade = Unmade::new();
    unmade.prepare(b"x").unwrap();
    let node = fs.create_file(ROOT, b"x").unwrap();
    unmade.keep(ROOT, node);
    unmade
}

#[test]
fn an_entry_is_kept_through_an_error_that_answers_nothing() {
    let mut dev = MemDevice::new(600);
    mkfs(&mut dev, *b"unmade-test-uuid", "u").unwrap();
    let bad = std::rc::Rc::new(std::cell::Cell::new(false));
    let vol = mount(Flaky(dev, bad.clone())).unwrap();
    let mut fs = Fs::open(vol, Limits::default()).unwrap();
    let mut unmade = listed(&mut fs);
    bad.set(true);
    assert_eq!(unmade.admit(&mut fs, ROOT, b"x"), Err(FsError::Io));
    assert!(!unmade.retry(&mut fs));
    bad.set(false);
    assert!(unmade.retry(&mut fs), "still listed, and now taken back");
    assert_eq!(fs.lookup(ROOT, b"x"), Err(FsError::Fs(Error::NotFound)));
}

/// A rename must not carry the file to a name the gate does not watch: it could be written there and renamed back.
#[test]
fn a_rename_of_or_onto_a_listed_name_waits_for_it_to_be_gone() {
    let mut dev = MemDevice::new(600);
    mkfs(&mut dev, *b"unmade-test-uuid", "u").unwrap();
    let mut fs = Fs::open(mount(dev).unwrap(), Limits::default()).unwrap();
    let mut unmade = listed(&mut fs);
    let short_of = Err(FsError::Fs(Error::NoMemory));
    assert_eq!(
        short(|| unmade.admit_rename(&mut fs, (ROOT, b"x"), (ROOT, b"y"))),
        short_of
    );
    assert_eq!(
        short(|| unmade.admit_rename(&mut fs, (ROOT, b"y"), (ROOT, b"x"))),
        short_of
    );
    assert_eq!(
        unmade.admit_rename(&mut fs, (ROOT, b"x"), (ROOT, b"y")),
        Ok(())
    );
    assert_eq!(fs.lookup(ROOT, b"x"), Err(FsError::Fs(Error::NotFound)));
}
