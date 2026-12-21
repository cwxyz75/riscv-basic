//! The ABI version: a major and a minor, from one place (AC1b, SYSCALLS.md "ABI", P10).
//!
//! A program runs only if its major **equals** the kernel's and the kernel's minor is **at least** the minor the program was built against
//! ([`compatible`]). A minor bump is strictly additive (new calls, new `object_get_info` topics, new trailing fields of `(ptr, size)` records,
//! new flag bits); anything that changes or removes something is a major bump. Before the freeze (FZ1) every breaking change bumps the major.
//!
//! Every program carries the pair it was built against in an ELF note (`.note.sysabi`, [`note`]); the kernel's loader, `rt::spawn` and `rt`'s
//! start-up refuse a program whose pair does not fit, and a program with no note.

/// The major version: the layout of the data page and the meaning of every call. It continues the count the single number had (12 at AC1).
pub const MAJOR: u32 = 27;
/// The minor version: additions only, since the major. Reset to 0 by a major bump.
pub const MINOR: u32 = 11;

/// Whether a program built against `built` (major, minor) may run on a kernel whose version is `running`: the same major, and a kernel minor
/// that is at least the program's.
pub const fn compatible(built: (u32, u32), running: (u32, u32)) -> bool {
    built.0 == running.0 && running.1 >= built.1
}

/// The owner of the note: a vendor-style name, as `.note.ABI-tag` uses "GNU" (the OS has no name yet, Q-OS12). Seven bytes: the name and its NUL.
pub const NOTE_OWNER: &[u8; 7] = b"SYSABI\0";
/// The note's type.
pub const NOTE_TYPE: u32 = 1;
/// The note's descriptor: two little-endian `u32`, the major and the minor.
pub const NOTE_DESC_BYTES: usize = 8;
/// The section the note is emitted in (and the linker scripts collect).
pub const NOTE_SECTION: &str = ".note.sysabi";
/// The note's size in the file: the 12-byte header, the owner padded to 4 bytes (8), the descriptor (8).
pub const NOTE_BYTES: usize = 28;

/// The whole note for `(major, minor)`, as the bytes `.note.sysabi` holds: `namesz`, `descsz`, `type` (little-endian `u32`), the owner padded with a
/// zero to 8 bytes, then the descriptor.
pub const fn note(major: u32, minor: u32) -> [u8; NOTE_BYTES] {
    let namesz = (NOTE_OWNER.len() as u32).to_le_bytes();
    let descsz = (NOTE_DESC_BYTES as u32).to_le_bytes();
    let ty = NOTE_TYPE.to_le_bytes();
    let (ma, mi) = (major.to_le_bytes(), minor.to_le_bytes());
    let o = NOTE_OWNER;
    [
        namesz[0], namesz[1], namesz[2], namesz[3], descsz[0], descsz[1], descsz[2], descsz[3],
        ty[0], ty[1], ty[2], ty[3], o[0], o[1], o[2], o[3], o[4], o[5], o[6], 0, ma[0], ma[1],
        ma[2], ma[3], mi[0], mi[1], mi[2], mi[3],
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    const EDGES: [u32; 6] = [0, 1, 11, 12, u32::MAX - 1, u32::MAX];

    /// The rule, written out a second way: every pair of versions around the boundaries.
    #[test]
    fn compatible_is_equal_major_and_kernel_minor_at_least() {
        for &major in &EDGES {
            for &minor in &EDGES {
                let run = (major, minor);
                // the same major: a program built for a lower, an equal and a higher minor
                assert!(compatible((major, 0), run), "{run:?} runs minor 0");
                assert!(
                    compatible((major, minor.saturating_sub(1)), run),
                    "built below"
                );
                assert!(compatible((major, minor), run), "built equal");
                if minor != u32::MAX {
                    assert!(!compatible((major, minor + 1), run), "built above {run:?}");
                }
                // majors one apart, either way, whatever the minors
                for &bm in &EDGES {
                    if major != u32::MAX {
                        assert!(!compatible((major + 1, bm), run), "newer major");
                    }
                    if major != 0 {
                        assert!(!compatible((major - 1, bm), run), "older major");
                    }
                }
            }
        }
        assert!(compatible((u32::MAX, u32::MAX), (u32::MAX, u32::MAX)));
        assert!(compatible((0, 0), (0, 0)));
        assert!(!compatible((0, 0), (u32::MAX, 0)));
        assert!(!compatible((u32::MAX, 0), (0, u32::MAX)));
    }

    #[test]
    fn the_minor_boundary_is_inclusive() {
        assert!(compatible((13, 2), (13, 2)));
        assert!(compatible((13, 2), (13, 3)));
        assert!(!compatible((13, 3), (13, 2)));
    }

    #[test]
    fn this_build_runs_itself() {
        assert!(compatible((MAJOR, MINOR), (MAJOR, MINOR)));
    }

    #[test]
    fn the_note_is_a_standard_elf_note() {
        let n = note(0x0102_0304, 0x0a0b_0c0d);
        assert_eq!(n.len(), NOTE_BYTES);
        assert_eq!(&n[0..4], &7u32.to_le_bytes(), "namesz");
        assert_eq!(&n[4..8], &8u32.to_le_bytes(), "descsz");
        assert_eq!(&n[8..12], &1u32.to_le_bytes(), "type");
        assert_eq!(&n[12..19], b"SYSABI\0", "owner with its NUL");
        assert_eq!(n[19], 0, "padded to 4");
        assert_eq!(&n[20..24], &0x0102_0304u32.to_le_bytes(), "major");
        assert_eq!(&n[24..28], &0x0a0b_0c0du32.to_le_bytes(), "minor");
        assert_eq!(NOTE_BYTES % 4, 0);
    }
}
