//! The kernel's direct-map copy (`kernel/src/copy.rs`) against a plain byte copy: every alignment of source and destination, every length up
//! to several words and around a page, ranges that end where their page ends, guard bytes either side. Under Miri the bytes outside the source
//! range are left uninitialised, so a read of one of them, in a word or alone, is an error there.

#[path = "../../kernel/src/copy.rs"]
mod copy;

use std::alloc::{alloc, dealloc, Layout};

const PAGE: usize = 4096;
const GUARD: u8 = 0xa5;

/// Two pages, page-aligned and uninitialised.
struct Pages(*mut u8, Layout);

impl Pages {
    fn new() -> Pages {
        let l = Layout::from_size_align(2 * PAGE, PAGE).unwrap();
        // SAFETY: the layout has a size.
        let p = unsafe { alloc(l) };
        assert!(!p.is_null());
        Pages(p, l)
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        // SAFETY: allocated with this layout.
        unsafe { dealloc(self.0, self.1) }
    }
}

fn pattern(i: usize) -> u8 {
    (i * 31 + 7) as u8
}

/// One copy of `len` bytes from offset `from` of fresh pages to offset `to` of others; 16 guard bytes either side of the destination.
fn one(from: usize, to: usize, len: usize) {
    let (s, d) = (Pages::new(), Pages::new());
    let before = to.min(16);
    let after = (2 * PAGE - to - len).min(16);
    // SAFETY: every offset is within the two pages of its allocation.
    unsafe {
        for i in 0..len {
            s.0.add(from + i).write(pattern(i));
        }
        d.0.add(to - before)
            .write_bytes(GUARD, before + len + after);
        copy::copy_bytes(s.0.add(from), d.0.add(to), len);
        let got = std::slice::from_raw_parts(d.0.add(to - before), before + len + after);
        for (i, &b) in got.iter().enumerate() {
            let want = if i < before || i >= before + len {
                GUARD
            } else {
                pattern(i - before)
            };
            assert_eq!(
                b, want,
                "from {from} to {to} len {len}: byte {i} of {before} + len + {after}"
            );
        }
    }
}

#[test]
fn every_alignment_and_short_length() {
    for from in 0..8 {
        for to in 0..8 {
            for len in 0..=40 {
                one(64 + from, 64 + to, len);
            }
        }
    }
}

#[test]
fn ranges_that_start_or_end_at_a_page_and_lengths_around_one() {
    let lengths: &[usize] = if cfg!(miri) {
        &[1, 7, 8, 9, 17, 25]
    } else {
        &[1, 7, 8, 9, 15, 16, 17, 25, PAGE - 9, PAGE - 1, PAGE]
    };
    for &len in lengths {
        for k in 0..8 {
            // ends at the first page's end, on either side
            one(PAGE - len, 64 + k, len);
            one(64 + k, PAGE - len, len);
            // starts just after it
            if PAGE + k + len <= 2 * PAGE {
                one(PAGE + k, 64, len);
                one(64, PAGE + k, len);
            }
        }
    }
}
