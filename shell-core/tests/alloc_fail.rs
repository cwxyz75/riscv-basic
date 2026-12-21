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

type Table = Chains<u64, u64>;

fn table(n: u32) -> Table {
    let mut c = Table::new();
    for i in 0..n {
        let id = 100 + i;
        assert!(c.insert_desc(id, 1 + i % 3, u64::from(id)).is_ok());
    }
    assert!(c.insert_broker(1, 1).is_ok());
    c
}

fn state(c: &Table) -> (Vec<u32>, Vec<Vec<u32>>, bool) {
    let mut ids: Vec<u32> = c.desc_ids().collect();
    ids.sort_unstable();
    let chains = (0..5).map(|r| c.chain(r).collect()).collect();
    (ids, chains, c.broker(1).is_some())
}

/// A refused insert hands its payload back and leaves both tables as they were, for a new root, an existing root, a descendant moved to another root
/// and the same chain again; and an insert that is not refused is the whole of it.
#[test]
fn the_chain_tables_refuse_whole_and_hand_the_payload_back() {
    let mut refusals = 0;
    for (n, id, root) in [
        (0u32, 500u32, 4u32),
        (7, 500, 2),
        (7, 500, 4),
        (7, 101, 3),
        (7, 101, 2),
        (40, 900, 1),
    ] {
        let s = sweep_eq(
            || table(n),
            |c| match c.insert_desc(id, root, 5) {
                Ok(()) => {
                    assert_eq!(c.root_of(id), Some(root));
                    assert!(c.chain(root).any(|x| x == id));
                    Ok(())
                }
                Err((_, d)) => {
                    assert_eq!(d, 5);
                    Err(())
                }
            },
            state,
        );
        refusals += s.refusals;
        // (an insert into a table that has room asks the heap for nothing: only the new-root cases must be refused)
        if root == 4 {
            assert!(s.refusals > 0, "{n} {id} {root}: {s:?}");
        }
    }
    assert!(refusals > 0);
    let s = sweep_eq(
        || table(7),
        |c| match c.insert_broker(9_000, 6) {
            Ok(_) => Ok(()),
            Err((_, b)) => {
                assert_eq!(b, 6);
                Err(())
            }
        },
        state,
    );
    assert!(s.refusals > 0, "{s:?}");
}

/// Taking a chain apart allocates nothing, so it cannot be refused.
#[test]
fn ending_a_chain_asks_the_heap_for_nothing() {
    let mut c = table(60);
    failalloc::start(0);
    failalloc::arm();
    let mut n = 0;
    while c.pop_chain(2).is_some() {
        n += 1;
    }
    assert_eq!(failalloc::disarm(), 0);
    assert_eq!(n, 20);
    assert!(!c.has_chain(2) && c.has_chain(1));
}
