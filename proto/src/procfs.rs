//! One page of `/proc`'s root directory (QDEF3): the pids after a cookie, in order, then the system files, read from an indexed map
//! without formatting or sorting the rest. `procd` keeps its entries in a `BTreeMap` by pid; a listing of `N` pids is read in pages
//! of the client's size, each costing the page, not `N`.
use crate::file::DirEntry;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::ops::Bound::{Excluded, Unbounded};

/// The names of the system files under `/proc`, in the order they are listed (after every pid).
pub const SYS_NAMES: [&[u8]; 5] = [b"meminfo", b"cpuinfo", b"uptime", b"loadavg", b"threads"];

/// One page: the entries and how many map entries and system-file names were visited to make it (for the step-count test).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub entries: Vec<DirEntry>,
    pub visits: u64,
}

/// The entries of `/proc` after `cookie` (the last name the client saw; empty: from the start), at most `max` of them: the pids of
/// `pids` above the cookie's number, then the system files. A cookie that is a number (a process that may have ended since) is
/// followed by the larger pids and every system file; the name of a system file by the system files after it; any other cookie by
/// nothing.
pub fn root_page<E>(pids: &BTreeMap<u32, E>, cookie: &[u8], max: usize) -> Page {
    let mut page = Page {
        entries: Vec::new(),
        visits: 0,
    };
    page.visits = root_visit(pids, cookie, max, &mut |is_dir, name| {
        page.entries.push(DirEntry {
            is_dir,
            is_link: false,
            name: name.to_vec(),
        });
        true
    });
    page
}

/// Call `f(is_dir, name)` for the entries [`root_page`] lists, in order, until `f` answers `false` or `max` have been given; returns how many map
/// entries and system-file names were visited. No allocation: a pid's name is formatted in a stack buffer.
pub fn root_visit<E>(
    pids: &BTreeMap<u32, E>,
    cookie: &[u8],
    max: usize,
    f: &mut dyn FnMut(bool, &[u8]) -> bool,
) -> u64 {
    let mut visits = 0u64;
    let mut given = 0usize;
    let number = core::str::from_utf8(cookie)
        .ok()
        .and_then(|s| s.parse::<u64>().ok());
    let sys_from = if cookie.is_empty() || number.is_some() {
        Some(0)
    } else {
        SYS_NAMES.iter().position(|n| *n == cookie).map(|i| i + 1)
    };
    let Some(sys_from) = sys_from else {
        return visits;
    };
    // (the pids come first, from the cookie's number on; a system file's cookie is past all of them)
    let pids_from = if cookie.is_empty() {
        Some(Unbounded)
    } else {
        match number {
            Some(n) => u32::try_from(n).ok().map(Excluded),
            None => None,
        }
    };
    if let Some(from) = pids_from {
        for (&p, _) in pids.range((from, Unbounded)) {
            if given >= max {
                return visits;
            }
            visits += 1;
            let mut buf = [0u8; 10];
            let mut at = buf.len();
            let mut n = p;
            loop {
                at -= 1;
                buf[at] = b'0' + (n % 10) as u8;
                n /= 10;
                if n == 0 {
                    break;
                }
            }
            given += 1;
            if !f(true, &buf[at..]) {
                return visits;
            }
        }
    }
    for n in &SYS_NAMES[sys_from..] {
        if given >= max {
            return visits;
        }
        visits += 1;
        given += 1;
        if !f(false, n) {
            return visits;
        }
    }
    visits
}

/// The encoded page of `/proc`'s root after `cookie` (`file::encode_entries` of [`root_page`] for at most `page_bytes`), built entry by entry
/// with `reserve` and no vector of entries: `None` if a reservation is refused (the caller answers NO_MEMORY), else the bytes and the count.
pub fn try_root_listing<E>(
    pids: &BTreeMap<u32, E>,
    cookie: &[u8],
    page_bytes: usize,
    reserve: crate::Reserve<'_>,
) -> Option<(Vec<u8>, usize)> {
    let mut out = Vec::new();
    let (mut n, mut refused) = (0usize, false);
    root_visit(
        pids,
        cookie,
        page_bytes / 4,
        &mut |is_dir, name| match crate::file::push_entry(
            &mut out,
            page_bytes,
            is_dir,
            false,
            name,
            &mut *reserve,
        ) {
            None => {
                refused = true;
                false
            }
            Some(false) => false,
            Some(true) => {
                n += 1;
                true
            }
        },
    );
    (!refused).then_some((out, n))
}

/// Where a listing of the fixed `names` (none of them a number) resumes after `cookie`: from the start for an empty cookie or a number, after
/// the name that is the cookie, and nowhere for any other (`file::entries_after`).
pub fn static_from(names: &[&[u8]], cookie: &[u8]) -> Option<usize> {
    if cookie.is_empty() {
        return Some(0);
    }
    if let Some(i) = names.iter().position(|n| *n == cookie) {
        return Some(i + 1);
    }
    let number = core::str::from_utf8(cookie)
        .ok()
        .and_then(|s| s.parse::<u64>().ok());
    number.map(|_| 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;
    use alloc::string::String;

    fn map(n: u32) -> BTreeMap<u32, ()> {
        // (every third pid is gone, as ended programs leave gaps)
        (1..=n * 3 / 2 + 1)
            .filter(|p| p % 3 != 0)
            .take(n as usize)
            .map(|p| (p, ()))
            .collect()
    }

    fn names(p: &Page) -> Vec<String> {
        p.entries
            .iter()
            .map(|e| String::from_utf8(e.name.clone()).unwrap())
            .collect()
    }

    #[test]
    fn a_proc_page_reads_one_page() {
        for n in [300u32, 30_000] {
            let pids = map(n);
            let mid = *pids.keys().nth(n as usize / 2).unwrap();
            let p = root_page(&pids, format!("{mid}").as_bytes(), 64);
            assert_eq!(p.entries.len(), 64);
            assert!(p.visits <= 65, "{n}: {} visits", p.visits);
            assert_eq!(
                names(&p)[0],
                format!("{}", pids.range(mid + 1..).next().unwrap().0)
            );
            // the pages in a loop from an empty cookie: every pid in order, then every system file once
            let mut got: Vec<String> = Vec::new();
            let mut cookie: Vec<u8> = Vec::new();
            loop {
                let p = root_page(&pids, &cookie, 64);
                if p.entries.is_empty() {
                    break;
                }
                assert!(p.visits <= 65);
                cookie = p.entries.last().unwrap().name.clone();
                got.extend(names(&p));
            }
            let mut want: Vec<String> = pids.keys().map(|p| format!("{p}")).collect();
            want.extend(
                SYS_NAMES
                    .iter()
                    .map(|n| String::from_utf8(n.to_vec()).unwrap()),
            );
            assert_eq!(got, want);
        }
    }

    #[test]
    fn a_cookie_that_has_left_continues_and_an_unknown_one_ends() {
        let pids = map(10);
        // a pid that ended since: the larger ones follow
        let gone = 3u32;
        assert!(!pids.contains_key(&gone));
        let p = root_page(&pids, b"3", 100);
        assert_eq!(names(&p)[0], "4");
        assert_eq!(p.entries.len(), pids.range(4..).count() + SYS_NAMES.len());
        // inside the system files
        assert_eq!(
            names(&root_page(&pids, b"uptime", 100)),
            ["loadavg", "threads"]
        );
        assert!(root_page(&pids, b"nonsense", 100).entries.is_empty());
        assert!(root_page(&pids, b"threads", 100).entries.is_empty());
        // past the last pid number
        assert_eq!(
            root_page(&pids, b"99999999999", 100).entries.len(),
            SYS_NAMES.len()
        );
    }
}
