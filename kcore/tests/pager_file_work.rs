//! STR3, STR16: the work of one round of the dirty query over a file with ten dirty pages is the same at 1 MiB and at 100 GiB of file (`kcore::fmap::visits` counts the entries of any map a walk
//! steps over; a binary search steps over none). Alone in its binary: the counter is the process's, and another test's walk would show in it.
mod common;
use common::FakeMem;
use kcore::aspace::{FileAt, Put, VmoError, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::Mm;

const PAGE: u64 = 4096;

/// The counter is the process's: the tests of this file take turns.
static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The map entries one `dirty_query` round steps over, for a file of `content` bytes with ten dirty pages.
fn work(content: u64) -> u64 {
    let mut mm = Mm {
        db: FrameDb::new(4000, 3000),
        mem: FakeMem::default(),
    };
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut vmos = Vmos::new();
    vmos.reserve_one().unwrap();
    let pv = vmos
        .create_pager_file_in(
            &mut jobs,
            job,
            (7, None),
            0x77,
            (content, 3),
            vmos.host_uids(1),
            0,
        )
        .unwrap();
    let last = content.div_ceil(PAGE);
    for p in 0..10u64 {
        let src = vmos.create(&mut jobs, 1).id;
        vmos.write(&mut mm, &mut jobs, src, 0, &[1u8; 4096])
            .unwrap();
        assert_eq!(
            vmos.supply(&mut mm, &mut jobs, pv.id, p * 3, 1, src, 0),
            Ok(1)
        );
        let mut at = FileAt::NEW;
        let put = Put {
            off: Some(p * 3 * PAGE),
            data: &[1],
            now: 2,
            more: 0,
        };
        while vmos
            .file_write_step(&mut mm, &mut jobs, pv.id, put, &mut at)
            .unwrap()
            .is_none()
        {}
    }
    let mut out = [(0, 0); 64];
    let before = kcore::fmap::visits();
    let (_, runs) = vmos
        .dirty_query(pv.id, 0, last.min(16_384), &mut out)
        .unwrap();
    let steps = kcore::fmap::visits() - before;
    assert_eq!(runs, 10);
    steps
}

#[test]
fn the_work_of_a_query_does_not_depend_on_the_size_of_the_file() {
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let small = work(1 << 20);
    let big = work(100 << 30);
    assert_eq!(
        small, big,
        "a round over ten dirty pages costs the same at 1 MiB and at 100 GiB"
    );
}

/// STR16: the work of a growth to `size`, of a read of one page and of ten pages in the hole, and of a `writeback_done` of ten pages above the hole: **(sections of the growth, entries stepped over by
/// the reads, sections of the reads, requests, entries stepped over by the writeback_done)**.
fn hole_work(size: u64) -> (u64, u64, u64, u64, u64) {
    let mut mm = Mm {
        db: FrameDb::new(4000, 3000),
        mem: FakeMem::default(),
    };
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut vmos = Vmos::new();
    vmos.reserve_one().unwrap();
    let pv = vmos
        .create_pager_file_in(
            &mut jobs,
            job,
            (7, None),
            0x77,
            (PAGE, 3),
            vmos.host_uids(1),
            0,
        )
        .unwrap();
    // the growth
    let mut at = FileAt::NEW;
    let mut grow = 0;
    loop {
        grow += 1;
        if vmos
            .set_content_size_step(&mut mm, &mut jobs, pv.id, size, 4, &mut at)
            .unwrap()
        {
            break;
        }
    }
    // reads in the middle of the hole
    let mid = (size / 2 / PAGE) * PAGE;
    let mut sections = 0;
    let requests = 0; // (a request is a failure of this test: the read below panics at one)
    let before = kcore::fmap::visits();
    for (off, n) in [(mid, PAGE as usize), (mid + 20 * PAGE, 10 * PAGE as usize)] {
        let mut buf = vec![0xeeu8; n];
        let mut at = FileAt::NEW;
        loop {
            sections += 1;
            match vmos.file_read_step(&mut mm, pv.id, off, &mut buf, &mut at) {
                Ok(Some(_)) => break,
                Ok(None) => {}
                Err(VmoError::NeedPager) => panic!("a request in a hole"),
                Err(e) => panic!("{e:?}"),
            }
        }
        assert!(buf.iter().all(|&b| b == 0));
    }
    let reads = kcore::fmap::visits() - before;
    // ten dirty pages above the hole's start (a write makes each), and their writeback_done
    for p in 0..10u64 {
        let mut at = FileAt::NEW;
        let put = Put {
            off: Some(mid + 40 * PAGE + p * PAGE),
            data: &[1],
            now: 5,
            more: 0,
        };
        while vmos
            .file_write_step(&mut mm, &mut jobs, pv.id, put, &mut at)
            .unwrap()
            .is_none()
        {}
    }
    vmos.writeback_begin(pv.id, mid / PAGE + 40, 10).unwrap();
    let before = kcore::fmap::visits();
    assert_eq!(
        vmos.writeback_done(&mut jobs, pv.id, mid / PAGE + 40, 10),
        Ok(10)
    );
    let done = kcore::fmap::visits() - before;
    (grow, reads, sections, requests, done)
}

#[test]
fn a_hole_costs_the_same_at_a_mebibyte_a_gibibyte_and_the_top() {
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let small = hole_work(1 << 20);
    let gib = hole_work(1 << 30);
    let top = hole_work(abi::user::TOP);
    assert_eq!(
        small, gib,
        "growth, reads and the writeback_done above the hole: a MiB and a GiB"
    );
    assert_eq!(small, top, "and TOP");
    assert_eq!(small.0, 1, "a growth is one section, at any size");
    assert_eq!(small.3, 0, "no request");
}
