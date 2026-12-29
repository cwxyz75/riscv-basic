//! The consistency check of the filesystem layer (what `fsck.doofs` adds to the volume check): every entry names an existing
//! node whose parent is that directory, every linked node is named exactly once, directory sizes are their entry counts,
//! extents belong to files and lie inside them, symlink targets exist (in whole parts, the text valid, the length the node's),
//! attributes are whole (their parts numbered with no gap, `PART` bytes each but the last, at most `MAX_ATTR_VALUE` in all), the
//! index counter is above every index's number, orphans are unlinked, and the quota counters are what the nodes add up to.
//! Read-only. It collects the whole volume (it is the checking tool's and the tests', never a server's), and says `NoMemory` if it cannot.

use crate::attrs::{
    builtin_keys, parse_entry, ATTR_OVERHEAD, ENTRY_HEAD, IDX_NAME, INDEX_OVERHEAD,
};
use crate::{
    Counters, Fs, Inode, K_ATTR, K_ATTRMORE, K_COUNTERS, K_DIRENT, K_IDXDEF, K_IDXNEXT, K_INDEX,
    K_INODE, K_NAMEOF, K_ORPHAN, K_SYMLINK, MAX_KEY, NODE_OVERHEAD, PART,
};
use core::fmt;
use falloc::{FMap, FString, FVec, NoMemory};
use fsfmt::{Device, Tree, BLOCK, KEY_EXTENT};
use memfs::Kind;

/// The later parts of attributes: (node, name) to (part number, length).
type MoreParts = FMap<(u64, FVec<u8>), FVec<(u8, usize)>>;

/// Add a problem, formatted.
macro_rules! say {
    ($bad:expr, $($t:tt)*) => {{
        let mut line = FString::new();
        falloc::try_format!(&mut line, $($t)*)?;
        $bad.try_push(line)?;
    }};
}

/// A name for a message: its text, with what is not UTF-8 replaced.
struct Lossy<'a>(&'a [u8]);

impl fmt::Debug for Lossy<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("\"")?;
        for c in self.0.utf8_chunks() {
            f.write_str(c.valid())?;
            if !c.invalid().is_empty() {
                f.write_str("\u{fffd}")?;
            }
        }
        f.write_str("\"")
    }
}

/// The count of `k` in `m`, to change; made at the default if it is not there.
fn at<V: Default>(m: &mut FMap<u64, V>, k: u64) -> Result<&mut V, NoMemory> {
    if !m.contains_key(&k) {
        m.try_insert(k, V::default())?;
    }
    m.get_mut(&k).ok_or(NoMemory)
}

fn copy(b: &[u8]) -> Result<FVec<u8>, NoMemory> {
    FVec::try_from_slice(b)
}

fn u64_at(b: &[u8]) -> u64 {
    u64::from_be_bytes(b.try_into().unwrap_or([0; 8]))
}

/// All the problems found (empty if the filesystem is consistent).
pub fn check_fs<D: Device>(fs: &mut Fs<D>) -> Result<FVec<FString>, NoMemory> {
    let mut bad: FVec<FString> = FVec::new();
    let root = fs.vol.tree.root();
    let all = match Tree::range_at(&mut fs.vol.pool, root, None, None) {
        Ok(a) => a,
        Err(e) => {
            say!(bad, "the tree cannot be read: {e:?}");
            return Ok(bad);
        }
    };
    let mut inodes: FMap<u64, Inode> = FMap::new();
    let mut dirents: FVec<(u64, FVec<u8>, u64)> = FVec::new();
    let mut extents: FVec<(u64, u64)> = FVec::new();
    // a link's parts: part number and bytes, in key order
    let mut symlinks: FMap<u64, FVec<(u8, FVec<u8>)>> = FMap::new();
    let mut orphans: FVec<u64> = FVec::new();
    let mut stored: Option<Counters> = None;
    // an attribute: node, name, type and the first part
    let mut attrs: FVec<(u64, FVec<u8>, u8, FVec<u8>)> = FVec::new();
    // the later parts of attributes: (node, name) to part number and length
    let mut more: MoreParts = FMap::new();
    let mut idx_next: Option<u32> = None;
    let mut defs: FMap<FVec<u8>, (u8, u32)> = FMap::new();
    let mut entries: FVec<(u32, FVec<u8>, u64)> = FVec::new();
    let mut names: FMap<u64, FVec<u8>> = FMap::new();
    for (k, v) in &all {
        match k[0] {
            K_INODE if k.len() == 9 => match Inode::decode(v) {
                Ok(n) => {
                    inodes.try_insert(u64_at(&k[1..9]), n)?;
                }
                Err(_) => say!(bad, "inode {} is malformed", u64_at(&k[1..9])),
            },
            K_DIRENT if k.len() > 9 && v.len() == 8 => {
                dirents.try_push((u64_at(&k[1..9]), copy(&k[9..])?, u64_at(v)))?
            }
            KEY_EXTENT if k.len() == 17 => {
                extents.try_push((u64_at(&k[1..9]), u64_at(&k[9..17])))?
            }
            K_SYMLINK if k.len() == 10 => {
                at(&mut symlinks, u64_at(&k[1..9]))?.try_push((k[9], copy(v)?))?;
            }
            K_ORPHAN if k.len() == 9 => orphans.try_push(u64_at(&k[1..9]))?,
            K_COUNTERS if k.len() == 1 && v.len() == 24 => {
                stored = Some(Counters {
                    nodes: u64_at(&v[..8]),
                    bytes: u64_at(&v[8..16]),
                    meta: u64_at(&v[16..]),
                });
            }
            crate::K_NEXTID if k.len() == 1 => {}
            K_ATTR if k.len() > 9 && !v.is_empty() => {
                attrs.try_push((u64_at(&k[1..9]), copy(&k[9..])?, v[0], copy(&v[1..])?))?;
            }
            K_ATTRMORE if k.len() > 11 && k[k.len() - 2] == 0 => {
                let key = (u64_at(&k[1..9]), copy(&k[9..k.len() - 2])?);
                let part = (k[k.len() - 1], v.len());
                match more.get_mut(&key) {
                    Some(parts) => parts.try_push(part)?,
                    None => {
                        let mut parts = FVec::new();
                        parts.try_push(part)?;
                        more.try_insert(key, parts)?;
                    }
                }
            }
            K_IDXNEXT if k.len() == 1 && v.len() == 4 => {
                idx_next = Some(u32::from_be_bytes(v[..4].try_into().unwrap_or([0; 4])));
            }
            K_IDXDEF if k.len() > 1 && v.len() == 5 => {
                let n = u32::from_be_bytes(v[1..5].try_into().unwrap_or([0; 4]));
                defs.try_insert(copy(&k[1..])?, (v[0], n))?;
            }
            K_INDEX if k.len() > ENTRY_HEAD => {
                let mut key = [0u8; MAX_KEY];
                match parse_entry(k, &mut key) {
                    Some((len, id)) => entries.try_push((
                        u32::from_be_bytes(k[1..ENTRY_HEAD].try_into().unwrap_or([0; 4])),
                        copy(&key[..len])?,
                        id,
                    ))?,
                    None => say!(bad, "a malformed index entry"),
                }
            }
            K_NAMEOF if k.len() == 9 => {
                names.try_insert(u64_at(&k[1..9]), copy(v)?)?;
            }
            _ => say!(bad, "an unknown or malformed record, key type {}", k[0]),
        }
    }
    if !inodes.contains_key(&0) {
        say!(bad, "no root inode");
    }
    // entries
    let mut named: FMap<u64, u32> = FMap::new();
    let mut counts: FMap<u64, u64> = FMap::new();
    for (dir, name, child) in &dirents {
        match inodes.get(dir) {
            Some(d) if d.kind == Kind::Dir => *at(&mut counts, *dir)? += 1,
            _ => say!(bad, "entry {name:?} is in {dir}, which is not a directory"),
        }
        match inodes.get(child) {
            None => say!(bad, "entry {name:?} of {dir} names a missing node {child}"),
            Some(c) => {
                if c.parent != *dir {
                    say!(
                        bad,
                        "node {child} has parent {} but is named in {dir}",
                        c.parent
                    );
                }
                if c.links != 1 {
                    say!(bad, "node {child} is named but has {} links", c.links);
                }
                *at(&mut named, *child)? += 1;
            }
        }
    }
    let (mut nodes, mut bytes, mut meta) = (0u64, 0u64, 0u64);
    for (id, n) in inodes.iter() {
        nodes += 1;
        meta += n.cost as u64 + n.attr_cost as u64;
        if n.kind == Kind::File {
            bytes += n.size;
        }
        let times = named.get(id).copied().unwrap_or(0);
        if *id == 0 {
            if times != 0 || n.kind != Kind::Dir || n.parent != 0 {
                say!(bad, "the root is malformed");
            }
        } else if n.links == 1 && times != 1 {
            say!(bad, "node {id} is linked but named {times} times");
        } else if n.links == 0 && !orphans.contains(id) {
            say!(bad, "node {id} is unlinked but has no orphan record");
        }
        if n.kind == Kind::Dir && n.size != counts.get(id).copied().unwrap_or(0) {
            say!(
                bad,
                "directory {id} says {} entries, has {}",
                n.size,
                counts.get(id).copied().unwrap_or(0)
            );
        }
        if n.kind == Kind::Symlink {
            match symlinks.get(id) {
                None => say!(bad, "symlink {id} has no matching target record"),
                Some(parts) => {
                    // parts numbered from 0 with no gap, `PART` bytes each but the last (which is not empty)
                    let whole = parts.iter().enumerate().all(|(i, (p, v))| {
                        usize::from(*p) == i
                            && if i + 1 == parts.len() {
                                !v.is_empty() && v.len() <= PART
                            } else {
                                v.len() == PART
                            }
                    });
                    if !whole {
                        say!(bad, "symlink {id}: its target's parts are not whole");
                    } else {
                        let mut text: FVec<u8> = FVec::new();
                        for (_, v) in parts.iter() {
                            text.try_extend_from_slice(v)?;
                        }
                        if text.len() as u64 != n.size {
                            say!(bad, "symlink {id} has no matching target record");
                        } else if proto::file::check_link_target(&text, text.len()).is_err() {
                            say!(bad, "symlink {id}: its target is not a valid link target");
                        }
                    }
                }
            }
        }
        if *id != 0 && (n.cost as usize) < NODE_OVERHEAD {
            say!(bad, "node {id} has a cost below the overhead");
        }
    }
    for id in &orphans {
        if inodes.get(id).is_none_or(|n| n.links != 0) {
            say!(bad, "orphan record for {id}, which is missing or linked");
        }
    }
    for id in symlinks.keys() {
        if inodes.get(id).is_none_or(|n| n.kind != Kind::Symlink) {
            say!(bad, "a symlink record for {id}, which is not a symlink");
        }
    }
    // every parent chain ends at the root (a cycle detached from it would loop a walk forever)
    for id in inodes.keys() {
        let mut at = *id;
        let mut steps = 0usize;
        while at != 0 {
            steps += 1;
            match inodes.get(&at) {
                Some(n) if steps <= inodes.len() => at = n.parent,
                _ => {
                    say!(
                        bad,
                        "node {id} has a parent chain that does not end at the root"
                    );
                    break;
                }
            }
        }
    }
    for (id, block) in &extents {
        match inodes.get(id) {
            Some(n) if n.kind == Kind::File => {
                if block.saturating_mul(BLOCK as u64) >= n.size {
                    say!(
                        bad,
                        "file {id} has an extent at block {block} past its size {}",
                        n.size
                    );
                }
            }
            _ => say!(bad, "an extent of {id}, which is not a file"),
        }
    }
    // attributes: each belongs to a node, and a node's attribute cost is what they add up to
    let mut attr_cost: FMap<u64, u64> = FMap::new();
    for (id, name, _, first) in &attrs {
        if !inodes.contains_key(id) {
            say!(bad, "an attribute of the missing node {id}");
        }
        // the parts after the first: numbered from 1 with no gap, `PART` bytes each but the last, only after a first part that is full
        let rest = more.remove(&(*id, copy(name)?)).unwrap_or_default();
        let whole = rest.iter().enumerate().all(|(i, (p, len))| {
            usize::from(*p) == i + 1
                && if i + 1 == rest.len() {
                    *len >= 1 && *len <= PART
                } else {
                    *len == PART
                }
        }) && first.len() <= PART
            && (rest.is_empty() || first.len() == PART);
        let total = first.len() + rest.iter().map(|(_, l)| l).sum::<usize>();
        if !whole || total > memfs::MAX_ATTR_VALUE {
            say!(
                bad,
                "attribute {:?} of {id}: its parts are not whole",
                Lossy(name)
            );
        }
        *at(&mut attr_cost, *id)? += (name.len() + total + ATTR_OVERHEAD) as u64;
    }
    for (id, name) in more.keys() {
        say!(
            bad,
            "attribute {:?} of {id}: its parts are not whole",
            Lossy(name)
        );
    }
    for (id, n) in inodes.iter() {
        if n.attr_cost as u64 != attr_cost.get(id).copied().unwrap_or(0) {
            say!(
                bad,
                "node {id} says {} bytes of attributes, has {}",
                n.attr_cost,
                attr_cost.get(id).copied().unwrap_or(0)
            );
        }
    }
    for name in defs.keys() {
        meta += (name.len() + INDEX_OVERHEAD) as u64;
    }
    // numbers are user numbers and each is given once
    let mut numbers: FVec<u32> = FVec::new();
    for (_, n) in defs.values() {
        numbers.try_push(*n)?;
    }
    numbers.sort_unstable();
    if numbers
        .first()
        .is_some_and(|n| *n < crate::attrs::FIRST_USER)
        || numbers.windows(2).any(|w| w[0] == w[1])
    {
        say!(
            bad,
            "an index number is below the first user number or is given twice"
        );
    }
    // the counter is above every index's number (so no number is ever given twice)
    match idx_next {
        Some(next) if defs.values().all(|(_, n)| *n < next) => {}
        _ => say!(
            bad,
            "the next index number is missing or not above every index's"
        ),
    }
    // names: every node but the root has one record
    for id in inodes.keys() {
        if *id != 0 && !names.contains_key(id) {
            say!(bad, "node {id} has no name record");
        }
    }
    for id in names.keys() {
        if !inodes.contains_key(id) {
            say!(bad, "a name record for the missing node {id}");
        }
    }
    // index entries: exactly the ones the nodes and attributes call for
    let mut want: FVec<(u32, FVec<u8>, u64)> = FVec::new();
    for (id, n) in inodes.iter() {
        if *id == 0 {
            continue;
        }
        for (idx, key) in builtin_keys(n).iter().flatten() {
            want.try_push((*idx, copy(key)?, *id))?;
        }
        if n.links == 1 {
            if let Some(name) = names.get(id) {
                want.try_push((IDX_NAME, copy(name)?, *id))?;
            }
        }
    }
    for (id, name, ty, first) in &attrs {
        if let Some((dty, idx)) = defs.get(name) {
            if dty == ty {
                // (an indexed value is at most `MAX_INDEX_VALUE`: it is all in the first part)
                if let Some(t) = memfs::AttrType::from_code(*ty) {
                    if let Ok(key) = t.key(first) {
                        want.try_push((*idx, copy(&key)?, *id))?;
                    }
                }
            }
        }
    }
    want.sort_unstable();
    entries.sort_unstable();
    if want != entries {
        let missing = want.iter().filter(|w| !entries.contains(w)).count();
        let extra = entries.iter().filter(|e| !want.contains(e)).count();
        say!(bad, "the index entries differ from what the nodes and attributes call for ({missing} missing, {extra} extra)");
    }
    let have = Counters { nodes, bytes, meta };
    if stored != Some(have) || have != fs.counters() {
        say!(
            bad,
            "counters say {stored:?} (memory {:?}), the nodes add up to {have:?}",
            fs.counters()
        );
    }
    Ok(bad)
}
