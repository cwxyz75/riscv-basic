//! The relocation engine against an oracle made from `llvm-readelf`'s lists.
mod common;

use common::*;
use dynload::{relocate, static_tls, Error, Place, Relative, Words};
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
        relocate(&m, i, &mut mem, Relative::Apply).unwrap_or_else(|e| panic!("module {i}: {e:?}"));
        // what the oracle names, written over the file's bytes, is all that is written
        let mut want = before;
        for r in &b.rels {
            assert_eq!(
                mem.word(r.offset),
                expected(&all, i, r),
                "module {i}: {r:?}"
            );
            assert!(want.write(r.offset, expected(&all, i, r)));
            kinds.insert(r.kind.clone());
        }
        assert_eq!(mem, want, "module {i}");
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
        .map(|s| s.map(|s| (s.id, s.offset.expect("static"))))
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
    // COPY (4), DTPMOD32 (6), TLSDESC (12), IRELATIVE (58) and a number that means nothing
    for kind in [4, 6, 12, 58, 200] {
        let bad = retyped(&d.exe, 5, kind);
        let all = [&bad, &d.a, &d.b, &d.c];
        let m = modules(&all);
        let mut mem = bad.memory();
        assert_eq!(
            relocate(&m, 0, &mut mem, Relative::Apply),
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
        relocate(&m, 0, &mut mem, Relative::Apply),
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
    let mut mem = Memory(Vec::new());
    for i in 0..all.len() {
        assert!(matches!(
            relocate(&m, i, &mut mem, Relative::Apply),
            Err(Error::Malformed(_))
        ));
    }
}

#[test]
fn the_corpus_has_a_relocated_word_that_is_not_aligned() {
    let dir = Dir::new("unaligned");
    let d = diamond(&dir, "gnu");
    assert!(d.a.rels.iter().any(|r| r.offset % 8 != 0), "{:?}", d.a.rels);
}

#[test]
fn a_none_relocation_writes_nothing() {
    let dir = Dir::new("none");
    let d = diamond(&dir, "gnu");
    let bad = retyped(&d.exe, 5, 0);
    let all = [&bad, &d.a, &d.b, &d.c];
    let m = modules(&all);
    let (mut mem, mut good) = (bad.memory(), bad.memory());
    relocate(&m, 0, &mut mem, Relative::Apply).unwrap();
    relocate(&modules(&d.all()), 0, &mut good, Relative::Apply).unwrap();
    assert_ne!(mem, good, "the retyped word was a jump slot");
}

/// A module whose relative relocations somebody else applied (`libos.so`: the spawner, as for any static PIE).
#[test]
fn relative_relocations_already_applied_are_not_applied_again() {
    let dir = Dir::new("done");
    let d = diamond(&dir, "gnu");
    let all = d.all();
    let m = modules(&all);
    // libc (packed) and libb (`R_RISCV_RELATIVE` or none): what `Apply` does, `Done` does to the memory less the relative words
    for i in [2, 3] {
        let mut once = all[i].memory();
        for r in all[i].rels.iter().filter(|r| r.kind == "R_RISCV_RELATIVE") {
            assert!(once.write(r.offset, base(i) + r.addend));
        }
        let mut done = once;
        relocate(&m, i, &mut done, Relative::Done).unwrap();
        let mut whole = all[i].memory();
        relocate(&m, i, &mut whole, Relative::Apply).unwrap();
        assert_eq!(done, whole, "module {i}");
    }
}

#[test]
fn a_symbol_says_what_its_value_is_relative_to() {
    let dir = Dir::new("place");
    let d = diamond(&dir, "gnu");
    let o = d.c.object();
    let of = |n: &str| o.lookup(n.as_bytes(), Some(b"LIBOS_1")).unwrap().unwrap();
    let value = |n: &str| d.c.syms.iter().find(|s| s.name == n).unwrap().value;
    assert_eq!(of("cfun").place(), Place::Module(value("cfun")));
    assert_eq!(of("ctls").place(), Place::Tls(value("ctls")));
    let abs = dir.shared("libabs.so", ".globl five\n.set five, 5", &[], None);
    let s = abs.object().lookup(b"five", None).unwrap().unwrap();
    assert_eq!(s.place(), Place::Absolute(5));
    let ifn = dir.shared(
        "libifn.so",
        ".text\n.globl ifn\n.type ifn,@gnu_indirect_function\nifn: ret\n.size ifn, .-ifn",
        &[],
        None,
    );
    let s = ifn.object().lookup(b"ifn", None).unwrap().unwrap();
    assert!(matches!(s.place(), Place::Indirect(_)));
}
