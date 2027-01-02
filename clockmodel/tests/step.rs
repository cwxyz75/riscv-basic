//! The conversion of absolute times over a step, as a pure function.
use clockmodel::page::{Page, Params};

const S: u64 = 1_000_000_000;

fn at(offset: i64, ppb: i64) -> Params {
    Params {
        generation: 1,
        offset,
        ppb,
    }
}

#[test]
fn an_unset_page_is_the_monotonic_clock() {
    let p = Page::new().try_read().unwrap();
    assert_eq!(p, Params::default());
    assert_eq!(p.wall(5 * S), 5 * S);
    assert_eq!(p.mono_of(5 * S), 5 * S);
}

#[test]
fn a_step_forward_brings_a_deadline_near_and_back_puts_it_off() {
    // due at wall 110 s, under an offset of 100 s: monotonic 10 s
    assert_eq!(at(100 * S as i64, 0).mono_of(110 * S), 10 * S);
    assert_eq!(at(105 * S as i64, 0).mono_of(110 * S), 5 * S);
    assert_eq!(at(70 * S as i64, 0).mono_of(110 * S), 40 * S);
    // past it: due at once
    assert_eq!(at(200 * S as i64, 0).mono_of(110 * S), 0);
}

#[test]
fn the_frequency_correction_and_its_inverse_agree() {
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    for _ in 0..20_000 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let p = at((x % (1 << 61)) as i64, (x % 1_000_001) as i64 - 500_000);
        let wall = p.offset as u64 + (x >> 20);
        let m = p.mono_of(wall);
        assert!(p.wall(m) >= wall, "{p:?} {wall}");
        assert!(
            m == 0 || p.wall(m - 1) < wall,
            "{p:?} {wall}: not the first"
        );
    }
    let p = at(0, 500_000);
    assert_eq!(p.wall(1000 * S), 1000 * S + S / 2);
    let o = p.offset_for(2000 * S, 1000 * S);
    assert_eq!(at(o, 500_000).wall(1000 * S), 2000 * S);
}

#[test]
fn extreme_values_saturate() {
    let p = at(i64::MIN, 500_000);
    assert_eq!(p.wall(0), 0);
    assert_eq!(p.wall(u64::MAX), u64::MAX - (1 << 63) + (u64::MAX / 2000));
    assert_eq!(at(i64::MAX, 0).wall(u64::MAX), u64::MAX);
    assert_eq!(at(i64::MAX, 0).mono_of(1), 0);
    assert_eq!(at(i64::MIN, 0).mono_of(u64::MAX - 1), u64::MAX);
}

/// The wall time 0 is reached from the start, whatever the offset: no walk down from `-offset` (the kernel asks under a queue lock).
#[test]
fn the_wall_time_zero_is_reached_at_once_however_far_behind_the_clock_is() {
    let p = clockmodel::page::Params {
        generation: 0,
        offset: i64::MIN,
        ppb: 0,
    };
    assert_eq!(p.mono_of(0), 0);
}
