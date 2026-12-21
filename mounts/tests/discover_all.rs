//! IOL4: `volmgr` walks every device devmgr lists: no count of its own (the old loop stopped at 16).

use mounts::{discover_all, Found, Probe};
use std::cell::RefCell;

fn vol(n: u16) -> Found {
    let mut uuid = [0u8; 16];
    uuid[0] = n as u8;
    Found {
        device: n,
        uuid,
        label: falloc::FString::try_from_str(&format!("disk{n}")).unwrap(),
    }
}

#[test]
fn forty_devices_are_all_asked_and_the_volumes_all_found() {
    let asked = RefCell::new(Vec::new());
    let r = discover_all(|i| {
        asked.borrow_mut().push(i);
        match i {
            40.. => Probe::End,
            // some are not volumes (every third), the rest are
            i if i % 3 == 0 => Probe::Ignored,
            i => Probe::Volume(vol(i)),
        }
    })
    .unwrap();
    assert_eq!(
        *asked.borrow(),
        (0..=40).collect::<Vec<u16>>(),
        "every index to the End"
    );
    let want: Vec<(u16, Found)> = (0..40)
        .filter(|i| i % 3 != 0)
        .map(|i| (i, vol(i)))
        .collect();
    assert_eq!(r.len(), want.len());
    assert!(r.iter().zip(&want).all(|(a, b)| a == b));
    assert!(
        r.iter().any(|(i, _)| *i == 38),
        "a device past the sixteenth is found"
    );
}

#[test]
fn a_lost_device_manager_ends_the_walk_and_keeps_what_was_found() {
    let r = discover_all(|i| match i {
        0 | 1 => Probe::Volume(vol(i)),
        2 => Probe::Ignored,
        3 => Probe::Lost,
        _ => panic!("nothing is asked after Lost"),
    })
    .unwrap();
    assert_eq!(r.len(), 2);
}

#[test]
fn the_walk_stops_at_the_end_of_the_wires_index_and_never_wraps() {
    let mut n = 0u32;
    let r = discover_all(|i| {
        n += 1;
        assert!(n <= 65_536, "asked {n} times: it wrapped");
        if i == 65_535 {
            Probe::Volume(vol(7))
        } else {
            Probe::Ignored
        }
    })
    .unwrap();
    assert_eq!(n, 65_536);
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].0, 65_535);
}
