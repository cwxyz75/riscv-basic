//! FA4: the shell's line parser, path arithmetic and chain tables under the N-th-allocation-failure sweep.
use failalloc::sweep_eq;
use shell_core::chains::Chains;
use shell_core::{parse, resolve, ParseError};

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

#[test]
fn a_parse_is_the_whole_line_or_no_memory() {
    let s = sweep_eq(
        || (),
        |_| match parse(b"ls -l 'a b' | grep x | wc") {
            Ok(st) => {
                assert_eq!(st.len(), 3);
                assert_eq!(st[0].len(), 3);
                Ok(())
            }
            Err(e) => {
                assert_eq!(e, ParseError::NoMemory);
                Err(e)
            }
        },
        |_| (),
    );
    assert!(s.refusals > 0, "{s:?}");
}

#[test]
fn a_resolve_is_the_whole_path_or_no_memory() {
    let s = sweep_eq(
        || (),
        |_| resolve(b"/a/b", b"../c/./d").map(|p| assert_eq!(&p[..], b"/a/c/d")),
        |_| (),
    );
    assert!(s.refusals > 0, "{s:?}");
}

#[test]
fn the_chain_tables_refuse_whole_and_hand_the_payload_back() {
    let mut c: Chains<u64, u64> = Chains::new();
    for i in 0..40u32 {
        let id = 100 + i;
        if let Err((_, d)) = c.insert_desc(id, 1 + i % 3, u64::from(id)) {
            panic!("an unfailing heap refused {d}");
        }
    }
    let before = c.desc_ids().count();
    // every allocation from the first one on is refused: an insert gives its payload back and changes nothing
    failalloc::start(1);
    failalloc::set_persist(true);
    failalloc::arm();
    let r = c.insert_desc(9_000, 77, 5);
    let b = c.insert_broker(9_000, 6);
    failalloc::disarm();
    failalloc::set_persist(false);
    assert_eq!(r.map_err(|(_, d)| d), Err(5));
    assert_eq!(b.map_err(|(_, v)| v), Err(6));
    assert_eq!(c.desc_ids().count(), before);
    assert!(!c.has_chain(77) && c.broker(9_000).is_none());
}
