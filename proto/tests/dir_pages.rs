//! A listing read in pages of any size is the whole listing (`READDIR` with the page size the client names, LSC2).

use proto::file::{decode_entries, dir_page, encode_entries, entries_after, DirEntry, MAX_IO};

fn entry(name: &str) -> DirEntry<'_> {
    DirEntry {
        id: 0,
        is_dir: false,
        is_link: false,
        is_socket: false,
        name: name.as_bytes(),
    }
}

fn read_all(dir: &[DirEntry<'_>], b: u64) -> Vec<Vec<u8>> {
    let mut seen: Vec<Vec<u8>> = Vec::new();
    loop {
        let cookie = seen.last().cloned().unwrap_or_default();
        let (bytes, _) = encode_entries(entries_after(dir, &cookie), dir_page(b)).unwrap();
        let page: Vec<_> = decode_entries(&bytes).expect("a page decodes").collect();
        if page.is_empty() {
            return seen;
        }
        seen.extend(page.into_iter().map(|e| e.name.to_vec()));
    }
}

#[test]
fn every_page_size_reads_every_entry() {
    // numbers in numeric order, then names: procd's root
    let numbers: Vec<String> = (1..3000).map(|p| p.to_string()).collect();
    let dir: Vec<DirEntry> = numbers
        .iter()
        .map(|n| entry(n))
        .chain(["cpuinfo", "meminfo"].map(entry))
        .collect();
    let names: Vec<Vec<u8>> = dir.iter().map(|e| e.name.to_vec()).collect();
    for b in [0, 1, 512, 16384, MAX_IO as u64 + 1] {
        assert_eq!(read_all(&dir, b), names, "page size {b}");
    }
}

#[test]
fn a_cookie_that_has_gone() {
    let dir: Vec<DirEntry> = ["3", "7", "cpuinfo"].map(entry).into();
    let after =
        |c: &[u8]| -> Vec<Vec<u8>> { entries_after(&dir, c).map(|e| e.name.to_vec()).collect() };
    assert_eq!(after(b"5"), [b"7".to_vec(), b"cpuinfo".to_vec()]);
    assert!(after(b"gone").is_empty());
}
