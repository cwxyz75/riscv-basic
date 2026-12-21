//! Helpers the svc tests share.
#![allow(dead_code)]
use svc::{Directory, View};

/// One page of a directory's names, as plain vectors (the oracle form of `Directory::visit_after`).
pub fn list_after<L: Ord + Copy>(
    d: &Directory<L>,
    view: &View,
    after: &[u8],
    n: usize,
) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    d.visit_after(view, after, n, &mut |k| {
        out.push(k.to_vec());
        true
    });
    out
}
