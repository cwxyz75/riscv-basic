//! The pieces a loader maps, over the linker's own output (what `llvm-readobj` says of it) and over hostile headers.
mod common;

use common::*;
use dynload::{ehdr, layout, Error, Source};

/// A program header table of the corpus file.
fn table(b: &Built) -> Vec<u8> {
    let h = ehdr(&b.bytes).expect("a header");
    b.bytes[h.phoff as usize..h.phoff as usize + h.phdr_bytes()].to_vec()
}

#[test]
fn the_linkers_segments_become_pieces() {
    let dir = Dir::new("layout");
    for d in [diamond(&dir, "gnu")] {
        for b in d.all() {
            let l = layout(&table(b), b.bytes.len() as u64).expect("a layout");
            // every PT_LOAD is covered, with its protection, and RELRO is apart
            for seg in &b.loads {
                let p = l.piece_at(seg.vaddr, 1).expect("covered");
                assert_eq!(p.write, seg.write, "{:?}", b.path);
                assert!(l.piece_at(seg.vaddr + seg.memsz - 1, 1).is_some());
            }
            for p in l.pieces.iter() {
                assert!(p.vaddr % 4096 == 0 && p.pages > 0);
                assert!(!(p.write && p.exec));
                assert!(!p.relro || p.write);
                match p.source {
                    Source::Image { offset } => {
                        assert!(!p.write && offset % 4096 == 0);
                    }
                    Source::Fill { lead, offset, len } => {
                        assert!(lead + len <= p.bytes());
                        assert!(offset + len <= b.bytes.len() as u64);
                    }
                }
            }
            for w in l.pieces.windows(2) {
                assert!(w[0].vaddr + w[0].bytes() <= w[1].vaddr);
            }
            // the dynamic section is in RELRO, which `.data` is not
            let (at, size) = l.headers.dynamic.expect("PT_DYNAMIC");
            assert!(l.piece_at(at, size).expect("in a piece").relro);
            assert!(l.writable(at, 8));
            // every relocated word is writable
            for r in &b.rels {
                assert!(l.writable(r.offset, 8), "{:?} {r:?}", b.path);
            }
            assert!(!l.writable(l.start, 8), "the header's page");
            assert!(!l.writable(l.end, 8));
            assert!(!l.writable(u64::MAX - 3, 8));
        }
    }
}

/// `p_type`, `p_flags`, `p_offset`, `p_vaddr`, `p_filesz`, `p_memsz`.
fn phdr(kind: u32, flags: u32, offset: u64, vaddr: u64, filesz: u64, memsz: u64) -> Vec<u8> {
    let mut p = kind.to_le_bytes().to_vec();
    p.extend_from_slice(&flags.to_le_bytes());
    for w in [offset, vaddr, vaddr, filesz, memsz, 4096] {
        p.extend_from_slice(&w.to_le_bytes());
    }
    p
}
const LOAD: u32 = 1;
const RELRO: u32 = 0x6474_e552;

#[test]
fn hostile_segments_are_refused() {
    let refused = |parts: &[Vec<u8>]| {
        let t: Vec<u8> = parts.concat();
        matches!(layout(&t, 0x3000), Err(Error::Malformed(_)))
    };
    let text = phdr(LOAD, 5, 0, 0, 0x100, 0x100);
    assert!(layout(&text, 0x3000).is_ok());
    assert!(refused(&[]), "nothing to load");
    assert!(
        refused(&[phdr(LOAD, 7, 0, 0, 1, 1)]),
        "writable and executable"
    );
    assert!(refused(&[phdr(LOAD, 1, 0, 0, 1, 1)]), "not readable");
    assert!(refused(&[phdr(LOAD, 4, 0, 0, 2, 1)]), "filesz over memsz");
    assert!(
        refused(&[phdr(LOAD, 4, 0x3000, 0x3000, 1, 1)]),
        "past the image"
    );
    assert!(
        refused(&[phdr(LOAD, 4, 8, 0, 1, 1)]),
        "offset and address differ"
    );
    assert!(
        refused(&[phdr(LOAD, 4, 0, u64::MAX - 0xfff, 0, 0x2000)]),
        "wraps"
    );
    assert!(
        refused(&[text.clone(), phdr(LOAD, 6, 0x800, 0x800, 8, 8)]),
        "one page twice"
    );
    assert!(
        refused(&[text.clone(), phdr(RELRO, 4, 0x1000, 0x1000, 0, 0x1000)]),
        "RELRO alone"
    );
    let data = phdr(LOAD, 6, 0x1000, 0x1000, 0x1100, 0x2000);
    let relro = |at, size| phdr(RELRO, 4, at, at, size, size);
    assert!(
        refused(&[data.clone(), relro(0x1000, 0x800)]),
        "ends within a page"
    );
    assert!(
        refused(&[data.clone(), relro(0x1008, 0xff8)]),
        "starts within it"
    );
    let l = layout(&[data.clone(), relro(0x1000, 0x1000)].concat(), 0x3000).unwrap();
    assert_eq!(l.pieces.len(), 2);
    assert_eq!(
        l.pieces[0].source,
        Source::Fill {
            lead: 0,
            offset: 0x1000,
            len: 0x1000
        }
    );
    assert!(l.pieces[0].relro && !l.pieces[1].relro);
    assert_eq!(
        l.pieces[1].source,
        Source::Fill {
            lead: 0,
            offset: 0x2000,
            len: 0x100
        }
    );
    assert!(l.writable(0x1ffc, 8), "across the two");
    // a read-only segment with zeros to add is copied
    let l = layout(&phdr(LOAD, 4, 0, 0, 8, 16), 0x3000).unwrap();
    assert!(matches!(l.pieces[0].source, Source::Fill { len: 8, .. }));
    assert!(ehdr(&[0; 64]).is_err());
}
