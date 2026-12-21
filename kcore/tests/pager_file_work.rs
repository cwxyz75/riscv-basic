//! STR3: the work of one round of the dirty query over a file with ten dirty pages is the same at 1 MiB and at 100 GiB of file (`kcore::fmap::visits` counts the entries of any map a walk
//! steps over; a binary search steps over none). Alone in its binary: the counter is the process's, and another test's walk would show in it.
mod common;
use common::FakeMem;
use kcore::aspace::{FileAt, Put, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::Mm;

const PAGE: u64 = 4096;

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
    let small = work(1 << 20);
    let big = work(100 << 30);
    assert_eq!(
        small, big,
        "a round over ten dirty pages costs the same at 1 MiB and at 100 GiB"
    );
}
