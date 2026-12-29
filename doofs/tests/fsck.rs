use doofs::Fs;
use fsfmt::{mkfs, mount, MemDevice};
use memfs::{AttrType, Limits};

/// `check_fs`'s problems, as plain strings.
fn check_fs<D: fsfmt::Device>(f: &mut doofs::Fs<D>) -> Vec<String> {
    let found = doofs::fsck::check_fs(f).expect("memory for the check");
    found.iter().map(|p| p.to_string()).collect()
}

fn fresh() -> Fs<MemDevice> {
    let mut d = MemDevice::new(300);
    mkfs(&mut d, [5; 16], "fsck").unwrap();
    let mut f = Fs::open(mount(d).unwrap(), Limits::default()).unwrap();
    let dir = f.mkdir(0, b"d").unwrap();
    let a = f.create_file(dir, b"a").unwrap();
    f.write(a, 0, &[1u8; 5000]).unwrap();
    f.symlink(dir, b"l", b"a", 0).unwrap();
    f
}

fn key(tag: u8, id: u64, rest: &[u8]) -> Vec<u8> {
    let mut k = vec![tag];
    k.extend_from_slice(&id.to_be_bytes());
    k.extend_from_slice(rest);
    k
}

#[test]
fn a_consistent_filesystem_has_no_problems() {
    let mut f = fresh();
    assert_eq!(check_fs(&mut f), Vec::<String>::new());
}

#[test]
fn each_kind_of_damage_is_reported() {
    // an entry that names a node that does not exist
    let mut f = fresh();
    f.vol
        .tree
        .insert(&mut f.vol.pool, &key(2, 0, b"ghost"), &999u64.to_be_bytes())
        .unwrap();
    assert!(check_fs(&mut f).iter().any(|p| p.contains("missing node")));
    // an orphan record for a linked node
    let mut f = fresh();
    f.vol
        .tree
        .insert(&mut f.vol.pool, &key(5, 1, b""), b"")
        .unwrap();
    assert!(check_fs(&mut f).iter().any(|p| p.contains("orphan record")));
    // an extent past the end of its file
    let mut f = fresh();
    f.vol
        .tree
        .insert(
            &mut f.vol.pool,
            &key(3, 2, &77u64.to_be_bytes()),
            &[0u8; 32],
        )
        .unwrap();
    assert!(check_fs(&mut f).iter().any(|p| p.contains("past its size")));
    // a directory that lost an entry without its size changing
    let mut f = fresh();
    f.vol
        .tree
        .delete(&mut f.vol.pool, &key(2, 1, b"l"))
        .unwrap();
    let p = check_fs(&mut f);
    assert!(p.iter().any(|p| p.contains("entries")), "{p:?}");
    assert!(
        p.iter().any(|p| p.contains("linked but named 0 times")),
        "{p:?}"
    );
    // counters that do not add up
    let mut f = fresh();
    f.vol
        .tree
        .insert(&mut f.vol.pool, &[6], &[0u8; 24])
        .unwrap();
    let p = check_fs(&mut f);
    assert!(p.iter().any(|p| p.contains("counters")), "{p:?}");
}

/// A volume with a 3000-byte link (parts 0, 1, 2) and a 3000-byte attribute `big` on file `a` (the first part and parts 1, 2).
fn with_parts() -> (Fs<MemDevice>, u64, u64) {
    let mut f = fresh();
    let target: Vec<u8> = (0..3000)
        .map(|i| if i % 2 == 0 { b'a' } else { b'/' })
        .collect();
    let mut target = target;
    *target.last_mut().unwrap() = b'a';
    let l = f.symlink(1, b"long", &target, 0).unwrap();
    f.attr_set(2, b"big", AttrType::Bytes, &[7u8; 3000])
        .unwrap();
    assert_eq!(check_fs(&mut f), Vec::<String>::new());
    (f, l, 2)
}

fn more_key(id: u64, name: &[u8], part: u8) -> Vec<u8> {
    let mut k = key(12, id, name);
    k.push(0);
    k.push(part);
    k
}

#[test]
fn a_link_target_or_attribute_part_deleted_or_added_by_hand_is_reported() {
    // a link's part deleted (the middle one, then the last one)
    for part in [1u8, 2] {
        let (mut f, l, _) = with_parts();
        f.vol
            .tree
            .delete(&mut f.vol.pool, &key(4, l, &[part]))
            .unwrap();
        let p = check_fs(&mut f);
        assert!(
            p.iter().any(|m| m.contains(&format!("symlink {l}"))),
            "link part {part}: {p:?}"
        );
    }
    // a link's first part deleted
    let (mut f, l, _) = with_parts();
    f.vol
        .tree
        .delete(&mut f.vol.pool, &key(4, l, &[0]))
        .unwrap();
    let p = check_fs(&mut f);
    assert!(
        p.iter()
            .any(|m| m.contains(&format!("symlink {l}: its target's parts are not whole"))),
        "{p:?}"
    );
    // a part added after the last (and one with a gap)
    for part in [3u8, 9] {
        let (mut f, l, _) = with_parts();
        f.vol
            .tree
            .insert(&mut f.vol.pool, &key(4, l, &[part]), b"zz")
            .unwrap();
        let p = check_fs(&mut f);
        assert!(
            p.iter().any(|m| m.contains(&format!("symlink {l}"))),
            "added link part {part}: {p:?}"
        );
    }
    // a part of the wrong size (a short one before the last)
    let (mut f, l, _) = with_parts();
    f.vol
        .tree
        .insert(&mut f.vol.pool, &key(4, l, &[1]), b"short")
        .unwrap();
    let p = check_fs(&mut f);
    assert!(
        p.iter().any(|m| m.contains(&format!("symlink {l}"))),
        "{p:?}"
    );
    // an attribute's part deleted, added past the end, added with a gap, and one whose first part is not full
    // (a deleted middle part leaves a gap; a deleted last part leaves a shorter value, which the node's attribute cost gives away)
    for part in [1u8, 2] {
        let (mut f, _, a) = with_parts();
        f.vol
            .tree
            .delete(&mut f.vol.pool, &more_key(a, b"big", part))
            .unwrap();
        let p = check_fs(&mut f);
        assert!(!p.is_empty(), "attribute part {part} deleted: {p:?}");
        if part == 1 {
            assert!(
                p.iter()
                    .any(|m| m.contains("attribute \"big\"") && m.contains("parts are not whole")),
                "{p:?}"
            );
        }
    }
    for part in [3u8, 7] {
        let (mut f, _, a) = with_parts();
        f.vol
            .tree
            .insert(&mut f.vol.pool, &more_key(a, b"big", part), b"x")
            .unwrap();
        let p = check_fs(&mut f);
        assert!(
            p.iter()
                .any(|m| m.contains("attribute \"big\"") && m.contains("parts are not whole")),
            "attribute part {part} added: {p:?}"
        );
    }
    // a part with no first record at all
    let (mut f, _, a) = with_parts();
    f.vol
        .tree
        .insert(&mut f.vol.pool, &more_key(a, b"ghost", 1), &[1u8; 1024])
        .unwrap();
    let p = check_fs(&mut f);
    assert!(p.iter().any(|m| m.contains("attribute \"ghost\"")), "{p:?}");
    // a first record longer than a part (what `attr_get` calls corrupt) is reported too
    let (mut f, _, a) = with_parts();
    let mut rec = vec![AttrType::Bytes as u8];
    rec.extend_from_slice(&[3u8; 1050]);
    f.vol
        .tree
        .insert(&mut f.vol.pool, &key(8, a, b"fat"), &rec)
        .unwrap();
    let p = check_fs(&mut f);
    assert!(p.iter().any(|m| m.contains("attribute \"fat\"")), "{p:?}");
    // a value over the limit, in parts (3 later parts of 1024 and the first make 4096; one more is too much)
    let (mut f, _, a) = with_parts();
    f.attr_set(a, b"max", AttrType::Bytes, &[1u8; 4096])
        .unwrap();
    assert_eq!(check_fs(&mut f), Vec::<String>::new());
    f.vol
        .tree
        .insert(&mut f.vol.pool, &more_key(a, b"max", 4), &[1u8; 5])
        .unwrap();
    let p = check_fs(&mut f);
    assert!(p.iter().any(|m| m.contains("attribute \"max\"")), "{p:?}");
}

#[test]
fn the_index_counter_and_definitions_are_checked() {
    // the counter below an index's number: the next index would be numbered again
    let mut f = fresh();
    f.make_index(b"x", AttrType::Text).unwrap();
    f.make_index(b"y", AttrType::Text).unwrap();
    assert_eq!(check_fs(&mut f), Vec::<String>::new());
    f.vol
        .tree
        .insert(&mut f.vol.pool, &[13], &4u32.to_be_bytes())
        .unwrap();
    let p = check_fs(&mut f);
    assert!(p.iter().any(|m| m.contains("next index number")), "{p:?}");
    // no counter
    let mut f = fresh();
    f.vol.tree.delete(&mut f.vol.pool, &[13]).unwrap();
    let p = check_fs(&mut f);
    assert!(p.iter().any(|m| m.contains("next index number")), "{p:?}");
    // a definition of two bytes (format 1) is not a definition
    let mut f = fresh();
    f.vol
        .tree
        .insert(&mut f.vol.pool, &[9, b'q'], &[1, 3])
        .unwrap();
    let p = check_fs(&mut f);
    assert!(
        p.iter().any(|m| m.contains("unknown or malformed")),
        "{p:?}"
    );
    // an entry with a one-byte number (format 1): its shape is wrong
    let mut f = fresh();
    f.vol
        .tree
        .insert(
            &mut f.vol.pool,
            &[10, 0, 0x61, 0, 1, 0, 0, 0, 0, 0, 0, 0, 2],
            b"",
        )
        .unwrap();
    let p = check_fs(&mut f);
    assert!(!p.is_empty(), "{p:?}");
}

/// The worst-case index entry key (a 255-byte value of zeros, escaped to 510 bytes and the end mark, the number and the id) fits the tree's
/// key limit, with the byte a query's cursor appends.
#[test]
fn the_longest_index_entry_key_fits_the_tree() {
    let k = doofs::attrs::k_index(u32::MAX, &[0u8; memfs::MAX_INDEX_VALUE], u64::MAX).unwrap();
    assert_eq!(k.len(), 1 + 4 + 2 * 255 + 2 + 8);
    assert!(k.len() < fsfmt::MAX_KEY);
}
