//! The boot image's size budget (DL8, `kernel/image_budget.rs`), which `kernel/build.rs` applies.

#[path = "../../kernel/image_budget.rs"]
mod image_budget;

const FILE: &str = "# a comment\n\ndebug 1000\nrelease 500\n";

#[test]
fn an_image_within_its_profiles_figure_passes() {
    assert_eq!(image_budget::check(FILE, "debug", 1000), Ok(()));
    assert_eq!(image_budget::check(FILE, "release", 500), Ok(()));
}

#[test]
fn an_image_over_its_profiles_figure_fails() {
    assert!(image_budget::check(FILE, "debug", 1001).is_err());
    assert!(image_budget::check(FILE, "release", 501).is_err());
}

#[test]
fn a_budget_file_that_gives_no_figure_fails() {
    for file in [
        "",
        "release 500\n",
        "debug\n",
        "debug lots\n",
        "debug 1 2\n",
        "debug 9\ndebug 9\n",
    ] {
        assert!(image_budget::check(file, "debug", 1).is_err(), "{file:?}");
    }
}

/// The file in the tree has a figure for both profiles.
#[test]
fn the_trees_budget_file_reads() {
    let file = include_str!("../../kernel/image-budget.txt");
    for profile in ["debug", "release"] {
        assert_eq!(image_budget::check(file, profile, 0), Ok(()));
    }
}
