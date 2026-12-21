//! FA4: the mount table's parse, discovery and plan under the N-th-allocation-failure sweep: `NoMemory`, or the whole answer.
use failalloc::sweep_eq;
use falloc::FString;
use mounts::*;

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

const U1: &str = "3f2a9c1e-0000-4000-8000-000000000001";
const U2: &str = "3f2a9c1e-0000-4000-8000-000000000002";

fn text() -> Vec<u8> {
    format!("{U1} data\n{U2} scratch ro sub=tmp/work\n").into_bytes()
}

#[test]
fn a_parse_is_all_or_nothing() {
    let text = text();
    let mut kinds = Vec::new();
    let s = sweep_eq(
        || (),
        |_| match parse(&text) {
            Ok(t) => {
                assert_eq!(t.len(), 2);
                Ok(())
            }
            Err(e) => {
                kinds.push(e.kind);
                Err(e.kind)
            }
        },
        |_| (),
    );
    assert!(s.refusals > 0, "{s:?}");
    assert!(kinds.iter().all(|k| *k == ErrorKind::NoMemory), "{kinds:?}");
}

#[test]
fn a_plan_is_all_or_nothing() {
    let table = parse(&text()).unwrap();
    let found = |n: u16, u: &str| Found {
        device: n,
        uuid: parse_uuid(u).unwrap(),
        label: FString::try_from_str("disk").unwrap(),
    };
    let volumes = [found(0, U1), found(1, U2), found(2, U1)];
    let s = sweep_eq(
        || (),
        |_| {
            plan(&table, &volumes).map(|d| {
                assert_eq!(d.len(), 3);
                assert_eq!(d[2], Decision::RefuseDuplicate);
            })
        },
        |_| (),
    );
    assert!(s.refusals > 0, "{s:?}");
}

#[test]
fn a_discovery_is_all_or_nothing() {
    let s = sweep_eq(
        || (),
        |_| {
            discover_all(|i| match i {
                0..=5 => Probe::Volume(Found {
                    device: i,
                    uuid: [i as u8; 16],
                    label: FString::new(),
                }),
                _ => Probe::End,
            })
            .map(|v| assert_eq!(v.len(), 6))
        },
        |_| (),
    );
    assert!(s.refusals > 0, "{s:?}");
}
