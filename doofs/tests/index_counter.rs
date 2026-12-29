//! IOL2 step 4: index numbers are `u32` and come from a counter record (`0d`), never counted from the definitions. After 20 `make_index`
//! calls the counter holds 23 (the built-ins are 0, 1, 2); the 21st index is numbered 23, and what it reads to number it does not depend
//! on how many definitions there are (a device-read counter, equal at 0 and at 20).

use doofs::attrs::{index_def_number_for_tests, FIRST_USER_NUMBER};
use doofs::Fs;
use fsfmt::{mkfs, mount, DevError, Device, MemDevice, BLOCK};
use memfs::{AttrType, Limits};
use std::cell::Cell;
use std::rc::Rc;

/// `check_fs`'s problems, as plain strings.
fn check_fs<D: fsfmt::Device>(f: &mut doofs::Fs<D>) -> Vec<String> {
    let found = doofs::fsck::check_fs(f).expect("memory for the check");
    found.iter().map(|p| p.to_string()).collect()
}

struct Counting {
    dev: MemDevice,
    reads: Rc<Cell<u64>>,
}

impl Device for Counting {
    fn blocks(&self) -> u64 {
        self.dev.blocks()
    }
    fn read(&mut self, a: u64, b: &mut [u8; BLOCK]) -> Result<(), DevError> {
        self.reads.set(self.reads.get() + 1);
        self.dev.read(a, b)
    }
    fn write(&mut self, a: u64, d: &[u8; BLOCK]) -> Result<(), DevError> {
        self.dev.write(a, d)
    }
    fn flush(&mut self) -> Result<(), DevError> {
        self.dev.flush()
    }
}

fn counter<D: Device>(f: &mut Fs<D>) -> u32 {
    let v = f.vol.tree.get(&mut f.vol.pool, &[13]).unwrap().unwrap();
    u32::from_be_bytes(v[..].try_into().unwrap())
}

fn number<D: Device>(f: &mut Fs<D>, name: &[u8]) -> u32 {
    index_def_number_for_tests(f, name)
}

#[test]
fn index_numbers_come_from_the_counter_record() {
    let reads = Rc::new(Cell::new(0));
    let mut d = MemDevice::new(400);
    mkfs(&mut d, [2; 16], "counter").unwrap();
    let dev = Counting {
        dev: d,
        reads: reads.clone(),
    };
    let mut f = Fs::open(mount(dev).unwrap(), Limits::default()).unwrap();
    assert_eq!(counter(&mut f), FIRST_USER_NUMBER);
    // the reads one `make_index` takes with no definition at all
    let before = reads.get();
    f.make_index(b"i00", AttrType::Text).unwrap();
    let first = reads.get() - before;
    for i in 1..20 {
        f.make_index(format!("i{i:02}").as_bytes(), AttrType::Text)
            .unwrap();
    }
    assert_eq!(counter(&mut f), 23, "three built-ins and twenty indexes");
    // the 21st: numbered 23 by the counter, with as many reads as the first (a read of the 20 definitions would show)
    let before = reads.get();
    f.make_index(b"i20", AttrType::Text).unwrap();
    let twenty_first = reads.get() - before;
    assert_eq!(number(&mut f, b"i20"), 23);
    assert_eq!(counter(&mut f), 24);
    assert_eq!(
        twenty_first, first,
        "the work does not grow with the definitions: {first} then {twenty_first} reads"
    );
    // the numbers are 3..=23, each once
    let numbers: Vec<u32> = (0..21)
        .map(|i| number(&mut f, format!("i{i:02}").as_bytes()))
        .collect();
    assert_eq!(numbers, (3..=23).collect::<Vec<u32>>());
    // a failed `make_index` (the name exists) takes no number
    assert!(f.make_index(b"i05", AttrType::Text).is_err());
    assert_eq!(counter(&mut f), 24);
    // the counter survives a remount
    f.commit().unwrap();
    let dev = f.into_volume().into_device();
    let mut f = Fs::open(mount(dev).unwrap(), Limits::default()).unwrap();
    assert_eq!(counter(&mut f), 24);
    f.make_index(b"i21", AttrType::Text).unwrap();
    assert_eq!(number(&mut f, b"i21"), 24);
    assert_eq!(check_fs(&mut f), Vec::<String>::new());
}
