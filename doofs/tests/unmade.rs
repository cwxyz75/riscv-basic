//! A file an open made, was refused and could not take back for want of memory: no request is handed it, so nothing it holds is removed later.

use doofs::unmade::Unmade;
use doofs::{Error, Fs, FsError, Limits, ROOT};
use fsfmt::{mkfs, mount, MemDevice};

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
