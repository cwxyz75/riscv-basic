//! The relocation engine against an oracle made from `llvm-readelf`'s lists.
mod common;

use common::*;
use dynload::{relocate, static_tls, Error};
use std::collections::BTreeSet;

#[test]
fn every_relocation_of_the_diamond_is_as_the_oracle_says() {
    let dir = Dir::new("reloc");
    let d = diamond(&dir, "gnu");
    let all = d.all();
    let m = modules(&all);
    let mut kinds = BTreeSet::new();
    for (i, b) in all.iter().enumerate() {
        let before = b.memory();
        let mut mem = before.clone();
        relocate(&m, i, &mut mem).unwrap_or_else(|e| panic!("module {i}: {e:?}"));
        let mut named = BTreeSet::new();
        for r in &b.rels {
            assert_eq!(mem.0[&r.offset], expected(&all, i, r), "module {i}: {r:?}");
            kinds.insert(r.kind.clone());
            named.insert(r.offset);
        }
        // and nothing else is written
        for (at, w) in &mem.0 {
            assert!(
                named.contains(at) || before.0[at] == *w,
                "module {i}: {at:#x}"
            );
        }
    }
    // (each type the corpus must hold: RISC-V's psABI has no GLOB_DAT, a GOT word is an R_RISCV_64)
    for k in [
        "R_RISCV_RELATIVE",
        "R_RISCV_64",
        "R_RISCV_JUMP_SLOT",
        "R_RISCV_TLS_DTPMOD64",
        "R_RISCV_TLS_DTPREL64",
        "R_RISCV_TLS_TPREL64",
    ] {
        assert!(kinds.contains(k), "no {k} in the corpus: {kinds:?}");
    }
}

#[test]
fn the_oracle_sees_the_packed_relocations() {
    // (libc is linked with RELR: the words it names must be among readelf's list, or the test above says nothing about them)
    let dir = Dir::new("relr");
    let d = diamond(&dir, "gnu");
    let dynamic = d.c.dynamic_bytes();
    assert!(
        dynamic
            .as_chunks::<16>()
            .0
            .iter()
            .any(|e| e[..8] == 36u64.to_le_bytes()),
        "no DT_RELR"
    );
    assert!(
        d.c.rels
            .iter()
            .filter(|r| r.kind == "R_RISCV_RELATIVE")
            .count()
            >= 3
    );
}

#[test]
fn static_tls_is_placed_as_the_oracle_places_it() {
    let dir = Dir::new("tls");
    let d = diamond(&dir, "gnu");
    let all = d.all();
    let model = tls_model(&all);
    let got = static_tls(all.iter().map(|b| {
        b.tls
            .map(|t| kshared::tls::Module::new(t.vaddr, t.filesz, t.memsz, t.align).unwrap())
    }))
    .unwrap();
    let got: Vec<Option<(u64, u64)>> = got
        .slots
        .iter()
        .map(|s| s.map(|s| (s.id, s.offset)))
        .collect();
    assert_eq!(got, model);
    assert_eq!(
        model.iter().flatten().count(),
        3,
        "exe, liba and libc have TLS"
    );
}

#[test]
fn the_program_headers_are_read_as_readelf_reads_them() {
    let dir = Dir::new("phdrs");
    let d = diamond(&dir, "gnu");
    for b in d.all() {
        let h = b.bytes.as_slice();
        let off = u64::from_le_bytes(h[32..40].try_into().unwrap()) as usize;
        let n = u16::from_le_bytes(h[56..58].try_into().unwrap()) as usize;
        let got = dynload::headers(&h[off..off + n * 56]).unwrap();
        assert_eq!(got.dynamic, Some((b.dynamic.vaddr, b.dynamic.filesz)));
        assert_eq!(
            got.tls
                .map(|(m, v)| (v, m.filesz as u64, m.memsz as u64, m.align as u64)),
            b.tls.map(|t| (t.vaddr, t.filesz, t.memsz, t.align))
        );
    }
}

/// `exe`'s bytes with the type of its first relocation of type `from` made `to`.
fn retyped(b: &Built, from: u32, to: u32) -> Built {
    let mut out = b.clone();
    let info = u64::from(from);
    let at = out
        .bytes
        .windows(24)
        .enumerate()
        .step_by(8)
        .find(|(_, w)| {
            w[8..12] == (info as u32).to_le_bytes()
                && b.rels.iter().any(|r| w[..8] == r.offset.to_le_bytes())
        })
        .map(|(i, _)| i)
        .expect("a relocation of that type");
    out.bytes[at + 8..at + 12].copy_from_slice(&to.to_le_bytes());
    out
}

#[test]
fn a_relocation_the_loader_does_not_know_fails_the_load() {
    let dir = Dir::new("unknown");
    let d = diamond(&dir, "gnu");
    // COPY (4), DTPMOD32 (6), TLSDESC (12), IRELATIVE (58), NONE (0) and a number that means nothing
    for kind in [4, 6, 12, 58, 0, 200] {
        let bad = retyped(&d.exe, 5, kind);
        let all = [&bad, &d.a, &d.b, &d.c];
        let m = modules(&all);
        let mut mem = bad.memory();
        assert_eq!(
            relocate(&m, 0, &mut mem),
            Err(Error::Relocation { kind }),
            "{kind}"
        );
    }
}

#[test]
fn a_missing_symbol_fails_the_load_and_names_it() {
    let dir = Dir::new("missing");
    let d = diamond(&dir, "gnu");
    // libb is not loaded: its symbol is not found
    let all = [&d.exe, &d.a, &d.c];
    let m = modules(&all);
    let mut mem = d.exe.memory();
    assert_eq!(
        relocate(&m, 0, &mut mem),
        Err(Error::Missing {
            symbol: b"bfun",
            version: Some(b"LIBOS_1")
        })
    );
}

#[test]
fn a_relocation_outside_the_writable_segments_fails() {
    let dir = Dir::new("outside");
    let d = diamond(&dir, "gnu");
    let all = d.all();
    let m = modules(&all);
    let mut mem = Memory(Default::default());
    for i in 0..all.len() {
        assert!(matches!(
            relocate(&m, i, &mut mem),
            Err(Error::Malformed(_))
        ));
    }
}
