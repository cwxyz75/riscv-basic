//! AC1b: `kshared::elf::abi_note` reads the ABI version pair from a program's `PT_NOTE`. Hand-built images for the accepted note and every way a note
//! can be wrong, and a mutation fuzz showing it never panics (INVARIANTS M7).
mod common;
use abi::version::{self, note, NOTE_BYTES};
use common::{Rng, SEEDS};
use kshared::elf::*;

/// One program header: type, flags, file offset, file size.
struct Ph(u32, u32, u64, u64);

/// A minimal ELF64 with `phs` right after the header and `body` after them.
fn image(phs: &[Ph], body: &[u8]) -> Vec<u8> {
    let mut b = vec![0u8; 64];
    b[..4].copy_from_slice(b"\x7fELF");
    b[4] = 2;
    b[5] = 1;
    b[6] = 1;
    b[16..18].copy_from_slice(&2u16.to_le_bytes());
    b[18..20].copy_from_slice(&243u16.to_le_bytes());
    b[20..24].copy_from_slice(&1u32.to_le_bytes());
    b[32..40].copy_from_slice(&64u64.to_le_bytes());
    b[52..54].copy_from_slice(&64u16.to_le_bytes());
    b[54..56].copy_from_slice(&56u16.to_le_bytes());
    b[56..58].copy_from_slice(&(phs.len() as u16).to_le_bytes());
    for p in phs {
        let mut h = vec![0u8; 56];
        h[0..4].copy_from_slice(&p.0.to_le_bytes());
        h[4..8].copy_from_slice(&p.1.to_le_bytes());
        h[8..16].copy_from_slice(&p.2.to_le_bytes());
        h[32..40].copy_from_slice(&p.3.to_le_bytes());
        h[40..48].copy_from_slice(&p.3.to_le_bytes());
        b.extend(h);
    }
    b.extend_from_slice(body);
    b
}

/// Where the body starts when there are `n` program headers.
fn body_at(n: usize) -> u64 {
    (64 + 56 * n) as u64
}

/// A program whose single `PT_NOTE` holds `notes` (raw bytes).
fn with_notes(notes: &[u8]) -> Vec<u8> {
    image(&[Ph(4, 4, body_at(1), notes.len() as u64)], notes)
}

/// A note by hand: `namesz`, `descsz`, `type`, then the name and descriptor, each padded to 4.
fn raw_note(namesz: u32, descsz: u32, ty: u32, name: &[u8], desc: &[u8]) -> Vec<u8> {
    let mut n = Vec::new();
    n.extend(namesz.to_le_bytes());
    n.extend(descsz.to_le_bytes());
    n.extend(ty.to_le_bytes());
    n.extend(name);
    n.resize(n.len().next_multiple_of(4), 0);
    n.extend(desc);
    n.resize(n.len().next_multiple_of(4), 0);
    n
}

fn desc(major: u32, minor: u32) -> Vec<u8> {
    [major.to_le_bytes(), minor.to_le_bytes()].concat()
}

/// The ABI note with the owner and type of `abi::version` and the given descriptor.
fn abi_note_with(d: &[u8]) -> Vec<u8> {
    raw_note(7, d.len() as u32, version::NOTE_TYPE, b"SYSABI\0", d)
}

#[test]
fn a_valid_note_gives_its_pair() {
    let img = with_notes(&note(12, 3));
    assert_eq!(abi_note(&img), Ok((12, 3)));
    assert_eq!(abi_note(&with_notes(&note(u32::MAX, 0))), Ok((u32::MAX, 0)));
    // the note abi builds is the note the parser reads, at the pair the build carries
    assert_eq!(
        abi_note(&with_notes(&note(version::MAJOR, version::MINOR))),
        Ok((version::MAJOR, version::MINOR))
    );
    assert_eq!(note(1, 2).len(), NOTE_BYTES);
}

#[test]
fn a_note_among_other_notes_and_segments_is_found() {
    // a note of another owner first (a GNU build id: 4-byte name "GNU\0", 20-byte descriptor), then ours, in two PT_NOTE segments and with other segments around
    let gnu = raw_note(4, 20, 3, b"GNU\0", &[7u8; 20]);
    let mut body = gnu.clone();
    let second = body.len() as u64;
    body.extend(note(12, 1));
    let mut img = image(
        &[
            Ph(1, 4, 0, 0),
            Ph(4, 4, body_at(3), gnu.len() as u64),
            Ph(4, 4, body_at(3) + second, NOTE_BYTES as u64),
        ],
        &body,
    );
    assert_eq!(abi_note(&img), Ok((12, 1)));
    // the same notes in one segment
    img = image(&[Ph(4, 4, body_at(1), body.len() as u64)], &body);
    assert_eq!(abi_note(&img), Ok((12, 1)));
}

#[test]
fn no_pt_note_and_no_matching_note_are_missing() {
    assert_eq!(abi_note(&image(&[], &[])), Err(NoteError::Missing));
    assert_eq!(
        abi_note(&image(&[Ph(1, 5, 0, 0)], &[])),
        Err(NoteError::Missing)
    );
    // a PT_NOTE with only a note of another owner
    let gnu = raw_note(4, 4, 3, b"GNU\0", &[1, 2, 3, 4]);
    assert_eq!(abi_note(&with_notes(&gnu)), Err(NoteError::Missing));
    // and an empty one
    assert_eq!(abi_note(&with_notes(&[])), Err(NoteError::Missing));
}

#[test]
fn a_wrong_owner_or_type_is_not_the_note() {
    let wrong_owner = raw_note(7, 8, version::NOTE_TYPE, b"SYSABJ\0", &desc(12, 0));
    assert_eq!(abi_note(&with_notes(&wrong_owner)), Err(NoteError::Missing));
    // the owner without its NUL, and with a longer name
    let short = raw_note(6, 8, version::NOTE_TYPE, b"SYSABI", &desc(12, 0));
    assert_eq!(abi_note(&with_notes(&short)), Err(NoteError::Missing));
    let long = raw_note(8, 8, version::NOTE_TYPE, b"SYSABI\0\0", &desc(12, 0));
    assert_eq!(abi_note(&with_notes(&long)), Err(NoteError::Missing));
    let wrong_type = raw_note(7, 8, version::NOTE_TYPE + 1, b"SYSABI\0", &desc(12, 0));
    assert_eq!(abi_note(&with_notes(&wrong_type)), Err(NoteError::Missing));
}

#[test]
fn a_descriptor_of_the_wrong_size_is_refused() {
    for len in [0usize, 4, 7, 9, 12, 16] {
        let d = vec![1u8; len];
        assert_eq!(
            abi_note(&with_notes(&abi_note_with(&d))),
            Err(NoteError::BadDesc),
            "a {len}-byte descriptor"
        );
    }
}

#[test]
fn two_matching_notes_are_refused() {
    let two = [note(12, 0), note(12, 0)].concat();
    assert_eq!(abi_note(&with_notes(&two)), Err(NoteError::Duplicate));
    // in two segments, and with different pairs
    let body = [note(12, 0), note(13, 0)].concat();
    let img = image(
        &[
            Ph(4, 4, body_at(2), NOTE_BYTES as u64),
            Ph(4, 4, body_at(2) + NOTE_BYTES as u64, NOTE_BYTES as u64),
        ],
        &body,
    );
    assert_eq!(abi_note(&img), Err(NoteError::Duplicate));
}

#[test]
fn a_truncated_note_is_refused() {
    let full = note(12, 0);
    // every cut of the header, the name and the descriptor (the segment ends there)
    for cut in 1..NOTE_BYTES {
        assert_eq!(
            abi_note(&with_notes(&full[..cut])),
            Err(NoteError::Malformed),
            "cut at {cut}"
        );
    }
    // the same, with the file longer than the segment: the bytes after it are not the note's
    let mut img = with_notes(&full);
    let n = img.len();
    img.resize(n + 64, 0);
    let ph_filesz = 64 + 32;
    img[ph_filesz..ph_filesz + 8].copy_from_slice(&((NOTE_BYTES - 8) as u64).to_le_bytes());
    assert_eq!(abi_note(&img), Err(NoteError::Malformed));
}

#[test]
fn a_huge_name_or_descriptor_size_is_refused() {
    for (namesz, descsz) in [
        (u32::MAX, 8),
        (7, u32::MAX),
        (u32::MAX, u32::MAX),
        (u32::MAX - 2, 0),
        (0, u32::MAX - 3),
        (0x8000_0000, 8),
    ] {
        let mut n = raw_note(7, 8, version::NOTE_TYPE, b"SYSABI\0", &desc(12, 0));
        n[0..4].copy_from_slice(&namesz.to_le_bytes());
        n[4..8].copy_from_slice(&descsz.to_le_bytes());
        assert_eq!(
            abi_note(&with_notes(&n)),
            Err(NoteError::Malformed),
            "namesz {namesz:#x} descsz {descsz:#x}"
        );
    }
}

#[test]
fn padding_past_the_segment_is_refused() {
    // a note whose descriptor is 5 bytes of another owner: its padding (3 bytes) is not in the segment
    let mut n = raw_note(4, 5, 9, b"ABC\0", &[1, 2, 3, 4, 5]);
    n.truncate(n.len() - 3);
    assert_eq!(abi_note(&with_notes(&n)), Err(NoteError::Malformed));
    // a name whose padding is not in the segment (name of 5 bytes ends at 17, the padded end is 20, the descriptor is empty and the segment stops at 17)
    let mut n = raw_note(5, 0, 9, b"ABCDE", &[]);
    n.truncate(17);
    assert_eq!(abi_note(&with_notes(&n)), Err(NoteError::Malformed));
    // ours with the final padding cut: there is none to cut (28 is a multiple of 4), so a 27-byte segment is the truncated descriptor
    assert_eq!(
        abi_note(&with_notes(&note(12, 0)[..27])),
        Err(NoteError::Malformed)
    );
}

#[test]
fn a_pt_note_outside_the_file_is_refused() {
    let n = note(12, 0);
    for (offset, filesz) in [
        (body_at(1), NOTE_BYTES as u64 + 1),
        (body_at(1) + 1, NOTE_BYTES as u64),
        (u64::MAX, 1),
        (u64::MAX - 4, 16),
        (body_at(1), u64::MAX),
        (1 << 40, 28),
    ] {
        let img = image(&[Ph(4, 4, offset, filesz)], &n);
        assert_eq!(
            abi_note(&img),
            Err(NoteError::BadSegment),
            "offset {offset:#x} size {filesz:#x}"
        );
    }
}

/// KLIM4: no cap on a `PT_NOTE` segment: the notes are walked in place, one header at a time, and nothing is copied (the old limit was 64 KiB). A segment of 1 MiB:
/// a note of another owner repeated, then ours, last.
#[test]
fn a_large_note_segment_is_read_in_place() {
    let gnu = raw_note(4, 20, 3, b"GNU\0", &[7u8; 20]);
    let mut notes = Vec::new();
    while notes.len() + gnu.len() + NOTE_BYTES <= 1024 * 1024 {
        notes.extend_from_slice(&gnu);
    }
    notes.extend(note(12, 5));
    assert!(notes.len() > 1000 * 1024, "a segment of about 1 MiB");
    assert_eq!(abi_note(&with_notes(&notes)), Ok((12, 5)));
    // a second ABI note at the very end is still a duplicate, and a note that runs past the segment is still malformed
    let mut twice = notes.clone();
    twice.extend(note(12, 5));
    assert_eq!(abi_note(&with_notes(&twice)), Err(NoteError::Duplicate));
    let mut cut = notes.clone();
    cut.truncate(cut.len() - 4);
    assert_eq!(abi_note(&with_notes(&cut)), Err(NoteError::Malformed));
}

#[test]
fn a_bad_header_is_refused() {
    let ok = with_notes(&note(12, 0));
    assert_eq!(abi_note(&ok[..63]), Err(NoteError::BadElf));
    assert_eq!(abi_note(&[]), Err(NoteError::BadElf));
    let mut b = ok.clone();
    b[0] = 0;
    assert_eq!(abi_note(&b), Err(NoteError::BadElf));
    let mut b = ok.clone();
    b[4] = 1;
    assert_eq!(abi_note(&b), Err(NoteError::BadElf));
    let mut b = ok.clone();
    b[5] = 2;
    assert_eq!(abi_note(&b), Err(NoteError::BadElf));
    let mut b = ok.clone();
    b[54] = 57;
    assert_eq!(abi_note(&b), Err(NoteError::BadElf));
    let mut b = ok.clone();
    b[56] = 17; // too many program headers
    assert_eq!(abi_note(&b), Err(NoteError::BadElf));
    let mut b = ok.clone();
    b[56] = 16; // a table that runs off the file
    assert_eq!(abi_note(&b), Err(NoteError::BadElf));
    let mut b = ok.clone();
    b[32..40].copy_from_slice(&u64::MAX.to_le_bytes()); // phoff overflows
    assert_eq!(abi_note(&b), Err(NoteError::BadElf));
}

#[test]
fn a_mutated_image_never_panics_and_an_accepted_pair_is_in_the_file() {
    let base = with_notes(
        &[
            raw_note(4, 4, 3, b"GNU\0", &[1, 2, 3, 4]),
            note(12, 1).to_vec(),
        ]
        .concat(),
    );
    assert_eq!(abi_note(&base), Ok((12, 1)));
    for seed in 0..SEEDS * 10 {
        let mut rng = Rng::new(seed ^ 0x5eed);
        let mut b = base.clone();
        for _ in 0..1 + rng.below(6) {
            if b.is_empty() {
                break;
            }
            match rng.below(4) {
                0 => {
                    let i = rng.below(b.len() as u64) as usize;
                    b[i] = rng.next() as u8;
                }
                1 => {
                    let i = rng.below(b.len() as u64) as usize;
                    b[i] ^= 1 << rng.below(8);
                }
                2 => b.truncate(rng.below(b.len() as u64 + 1) as usize),
                _ => {
                    let i = rng.below(b.len().saturating_sub(8).max(1) as u64) as usize;
                    if i + 8 <= b.len() {
                        b[i..i + 8].copy_from_slice(&rng.next().to_le_bytes());
                    }
                }
            }
        }
        if let Ok((ma, mi)) = abi_note(&b) {
            let want = [ma.to_le_bytes(), mi.to_le_bytes()].concat();
            assert!(
                b.windows(8).any(|w| w == &want[..]),
                "seed {seed}: the pair is not in the file"
            );
            assert!(
                b.windows(7).any(|w| w == b"SYSABI\0"),
                "seed {seed}: no owner in the file"
            );
        }
    }
}

#[test]
fn abi_fits_is_the_rule_over_the_note() {
    let img = |ma, mi| with_notes(&note(ma, mi));
    let run = (12, 3);
    assert!(abi_fits(&img(12, 3), run), "equal");
    assert!(abi_fits(&img(12, 0), run), "built for a lower minor");
    assert!(!abi_fits(&img(12, 4), run), "built for a higher minor");
    assert!(!abi_fits(&img(11, 3), run), "an older major");
    assert!(!abi_fits(&img(13, 0), run), "a newer major");
    // no note, a broken note, and not an ELF: none fit
    assert!(!abi_fits(&image(&[], &[]), run));
    assert!(!abi_fits(&with_notes(&note(12, 0)[..20]), run));
    assert!(!abi_fits(b"not an elf", run));
}

/// KLIM4: the notes of all the `PT_NOTE` headers together are at most the file's size: a table of headers that each name the whole file is refused at the
/// second, instead of being read 1,170 times over.
#[test]
fn note_segments_that_overlap_are_refused() {
    let notes = raw_note(5, 4000, 9, b"OTHER", &[0; 4000]);
    let n = 3usize;
    let body_at = body_at(n);
    let phs: Vec<Ph> = (0..n)
        .map(|_| Ph(4, 4, body_at, notes.len() as u64))
        .collect();
    let b = image(&phs, &notes);
    assert!(matches!(abi_note(&b), Err(NoteError::Malformed)));
}

// ---- FA3: the note reader's one allocation (its window) is refused: `NoteError::NoMemory`, and `abi_fits` is then false ----

#[global_allocator]
static ALLOC: failalloc::Failing = failalloc::Failing;

#[test]
fn a_refused_window_is_no_memory_and_does_not_fit() {
    let img = with_notes(&note(version::MAJOR, version::MINOR));
    assert_eq!(abi_note(&img), Ok((version::MAJOR, version::MINOR)));
    let s = failalloc::sweep(
        || (),
        |_| abi_note(&img),
        |_| (),
        |n, _, _, e| {
            assert_eq!(
                *e,
                NoteError::NoMemory,
                "allocation {n}: a refusal is NoMemory"
            )
        },
    );
    assert!(s.refusals > 0 && s.points >= 1, "{s:?}");
    failalloc::start(1);
    failalloc::arm();
    let fits = abi_fits(&img, (version::MAJOR, version::MINOR));
    failalloc::disarm();
    failalloc::start(0);
    assert!(!fits, "a program whose note could not be read does not fit");
    assert!(abi_fits(&img, (version::MAJOR, version::MINOR)));
}
