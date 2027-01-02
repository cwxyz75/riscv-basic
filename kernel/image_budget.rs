// The boot image's size budget (DL8): `image-budget.txt` holds, for each user-space profile, the most bytes `bootimg.bin` may be. `build.rs` fails a build
// that goes over; `kcore/tests/image_budget.rs` is the check's own test. The whole image is resident memory, so a byte of it is a byte of headroom.

/// `Err` says why a boot image of `size` bytes, built with the user programs' `profile`, does not pass the budget file `text`: over it, or a file that does
/// not give this profile exactly one figure (a check that cannot be made fails).
pub fn check(text: &str, profile: &str, size: u64) -> Result<(), String> {
    let mut budget = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut words = line.split_whitespace();
        let (Some(name), Some(bytes), None) = (words.next(), words.next(), words.next()) else {
            return Err(format!(
                "image-budget.txt: not `<profile> <bytes>`: {line:?}"
            ));
        };
        let bytes: u64 = bytes
            .parse()
            .map_err(|_| format!("image-budget.txt: not a number of bytes: {line:?}"))?;
        if name == profile && budget.replace(bytes).is_some() {
            return Err(format!("image-budget.txt: two figures for {profile}"));
        }
    }
    match budget {
        None => Err(format!("image-budget.txt: no figure for {profile}")),
        Some(b) if size > b => Err(format!(
            "the boot image is {size} bytes, over the {profile} budget of {b} (kernel/image-budget.txt): raise the line with the reason in the same pull \
             request, or make the image smaller (the programs' sizes are in `image-sizes.txt` beside the kernel)"
        )),
        Some(_) => Ok(()),
    }
}
