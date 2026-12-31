use proto::console::owner;
use shell_core::keys::EarlyKeys;

fn sent(k: EarlyKeys, members: &[u32], hung: bool) -> Vec<(u32, u32)> {
    k.resend(members, hung).collect()
}

/// The escape key typed with one program placed: those placed after it are ended by the shell.
#[test]
fn the_escape_key_is_sent_on_to_the_programs_placed_after_it() {
    let mut k = EarlyKeys::default();
    k.hear(owner::ESCAPE, 1);
    // (heard again: the first time counts)
    k.hear(owner::ESCAPE | owner::INTERRUPT, 2);
    assert_eq!(sent(k, &[5, 6, 7], false), [(6, 9), (7, 9)]);
    assert_eq!(sent(k, &[5], false), []);
    // (the group was made anew: nobody has had it)
    k.regrouped();
    assert_eq!(sent(k, &[5, 6], false), [(5, 9), (6, 9)]);
}

#[test]
fn each_key_is_sent_from_where_it_was_typed_and_no_stop_after_a_hang_up() {
    let mut k = EarlyKeys::default();
    k.hear(owner::SUSPEND, 0);
    k.hear(owner::QUIT, 1);
    assert_eq!(sent(k, &[5, 6], false), [(6, 3), (5, 20), (6, 20)]);
    assert_eq!(sent(k, &[5, 6], true), [(6, 3)]);
    assert_eq!(sent(EarlyKeys::default(), &[5, 6], false), []);
}
