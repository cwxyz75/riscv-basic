//! T195: the host fixtures' ports a boot is told on its kernel line (`hostports=<tcp>,<dns>,<http>,<refused>`), as `debug_stat` 15
//! packs them.
use kcore::testlog::{host_port, host_ports};

#[test]
fn four_ports_are_packed_and_read_back() {
    let p = host_ports("47802,47803,47804,47805");
    assert_eq!(p, 47802 | (47803 << 16) | (47804 << 32) | (47805 << 48));
    assert_eq!(host_port(p, 0), Some(47802));
    assert_eq!(host_port(p, 1), Some(47803));
    assert_eq!(host_port(p, 2), Some(47804));
    assert_eq!(host_port(p, 3), Some(47805));
    let q = host_ports("1,65535,50000,65535");
    assert_eq!(
        (
            host_port(q, 0),
            host_port(q, 1),
            host_port(q, 2),
            host_port(q, 3)
        ),
        (Some(1), Some(65535), Some(50000), Some(65535))
    );
}

#[test]
fn anything_but_four_ports_is_no_fixtures() {
    for bad in [
        "",
        "47802",
        "47802,47803",
        "47802,47803,47804",
        "47802,47803,47804,47805,1",
        "0,47803,47804,47805",
        "47802,0,47804,47805",
        "47802,47803,0,47805",
        "47802,47803,47804,0",
        "65536,1,1,1",
        "1,1,1,65536",
        "a,b,c,d",
        "47802,,47804,47805",
        " 47802,47803,47804,47805",
        "-1,2,3,4",
        "+1,2,3,4",
    ] {
        assert_eq!(host_ports(bad), 0, "{bad:?}");
    }
    for which in 0..4 {
        assert_eq!(host_port(0, which), None);
    }
    assert_eq!(
        host_port(host_ports("1,2,3,4"), 4),
        None,
        "there are four fixtures"
    );
}
