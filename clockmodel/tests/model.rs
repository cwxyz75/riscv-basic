use clockmodel::{ClockModel, Quality, STEP_MIN};

const T: u64 = 1_700_000_000_000_000_000;

#[test]
fn unset_is_the_monotonic_clock() {
    let c = ClockModel::unset();
    assert_eq!(c.quality(), Quality::Unset);
    assert_eq!(c.now(5_000), 5_000);
    assert_eq!(c.params().generation, 0);
}

#[test]
fn a_reading_sets_the_time_and_it_advances_with_the_monotonic_clock() {
    let mut c = ClockModel::unset();
    assert!(c.sync(T, 10, 10));
    assert_eq!(c.quality(), Quality::FromRtc);
    assert_eq!(c.now(10), T);
    assert_eq!(c.now(1_010), T + 1_000);
    assert_eq!(c.params().generation, 1);
}

#[test]
fn a_reading_close_to_the_clock_changes_nothing() {
    let mut c = ClockModel::unset();
    c.sync(T, 0, 0);
    let before = c.params();
    assert!(!c.sync(T + 1_000 + STEP_MIN - 1, 1_000, 1_000));
    assert!(!c.sync(T + 1_000 - (STEP_MIN - 1), 1_000, 1_000));
    assert_eq!(c.params(), before);
}

#[test]
fn a_correction_either_way_is_a_step() {
    let mut c = ClockModel::unset();
    c.sync(T, 0, 0);
    assert!(c.sync(T + STEP_MIN, 0, 0));
    assert_eq!(c.now(0), T + STEP_MIN);
    assert!(c.sync(T - STEP_MIN, 0, 0));
    assert_eq!(c.now(0), T - STEP_MIN);
    assert_eq!(c.params().generation, 3);
}

#[test]
fn a_set_is_a_step_and_outranks_the_device() {
    let mut c = ClockModel::unset();
    c.sync(T, 0, 0);
    c.set(1_000, 500);
    assert_eq!(c.quality(), Quality::Synced);
    assert_eq!(c.now(500), 1_000);
    assert_eq!(c.params().generation, 2);
    // (the device is not read back over it)
    assert!(!c.sync(T, 600, 600));
    assert_eq!(c.now(600), 1_100);
    // a set to the same time is still a step: the program asked
    c.set(1_100, 600);
    assert_eq!(c.params().generation, 3);
}

#[test]
fn a_reading_held_up_between_the_two_clocks_does_not_step() {
    let mut c = ClockModel::unset();
    c.sync(T, 0, 0);
    // the device is read at once, the monotonic clock again only a second later (or the other way round)
    assert!(!c.sync(T + 1_000, 1_000, 1_000 + 10 * STEP_MIN));
    assert!(!c.sync(T + 10 * STEP_MIN, 1_000, 1_000 + 10 * STEP_MIN));
    // outside the whole span it is still a step, to the middle of the span
    assert!(c.sync(T + 100 * STEP_MIN, 1_000, 3_000));
    assert_eq!(c.now(2_000), T + 100 * STEP_MIN);
}

#[test]
fn an_older_reading_is_not_kept_over_a_newer_one() {
    use clockmodel::page::{Last, Params};
    let p = |g| Params {
        generation: g,
        offset: g as i64,
        ppb: 0,
    };
    let last = Last::new();
    assert_eq!(last.get(), Params::default());
    last.keep(4, p(2));
    last.keep(2, p(1));
    assert_eq!(last.get(), p(2));
    // a restarted writer counts its generations again, but the page's sequence count goes on
    last.keep(6, p(1));
    assert_eq!(last.get(), p(1));
}
