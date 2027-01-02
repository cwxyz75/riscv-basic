//! Lookup through `DT_GNU_HASH` and `DT_HASH`, and version binding, against `llvm-readelf`.
mod common;

use common::*;
use dynload::{relocate, Error};

/// Every symbol the oracle lists is found by name and version with the oracle's value, and nothing else is.
fn check_lookup(b: &Built) {
    let o = b.object();
    let mut found = 0;
    for s in b.syms.iter().filter(|s| !s.name.is_empty()) {
        let o_sym = o.symbol(s.index).unwrap();
        assert_eq!(o_sym.name, s.name.as_bytes(), "{}", s.name);
        assert_eq!(o_sym.value, s.value, "{}", s.name);
        let version = s.version.as_ref().map(|v| v.0.as_bytes());
        let hit = o.lookup(s.name.as_bytes(), version).unwrap();
        if s.defined && s.bind != "LOCAL" {
            assert_eq!(hit.map(|h| h.value), Some(s.value), "{}", s.name);
            found += 1;
            // a version it does not have is not bound
            assert_eq!(o.lookup(s.name.as_bytes(), Some(b"LIBOS_9")).unwrap(), None);
        } else {
            assert_eq!(hit, None, "{} is not defined here", s.name);
        }
    }
    assert!(found > 0 || b.syms.iter().all(|s| !s.defined));
    for name in ["", "cfu", "cfunn", "no_such_symbol", "sys_"] {
        assert_eq!(o.lookup(name.as_bytes(), None).unwrap(), None, "{name}");
    }
}

#[test]
fn lookup_agrees_with_readelf_through_both_hash_tables() {
    for hash in ["gnu", "sysv"] {
        let dir = Dir::new("lookup");
        let d = diamond(&dir, hash);
        for b in d.all() {
            check_lookup(b);
        }
    }
}

#[test]
fn lookup_agrees_with_readelf_on_many_symbols() {
    // (enough names for several buckets and chains, in both tables)
    let mut asm = String::from(".text\n");
    for i in 0..300 {
        asm.push_str(&format!(
            ".globl s{i}\n.type s{i},@function\ns{i}: ret\n.size s{i}, .-s{i}\n"
        ));
    }
    for hash in ["gnu", "sysv"] {
        let dir = Dir::new("many");
        let lib = dir.shared("libmany.so", &asm, &[&format!("--hash-style={hash}")], None);
        assert_eq!(lib.syms.iter().filter(|s| s.defined).count(), 300);
        check_lookup(&lib);
    }
}

#[test]
fn lookup_finds_every_call_of_the_system_library() {
    // libsys has `DT_HASH` only, no versions, and its tables lie in its code segment
    let dir = Dir::new("libsys");
    libsys::build::build(&dir.0).expect("libsys");
    let b = Built::read(&dir.0.join("libsys.so"));
    check_lookup(&b);
    let o = b.object();
    for &(name, _) in abi::syscall::TABLE {
        let n = libsys::symbol_name(name);
        assert!(o.lookup(n.as_bytes(), None).unwrap().is_some(), "{n}");
    }
}

const V1: &str = r#"
.text
.globl dup
.type dup,@function
dup: ret
.size dup, .-dup
"#;

const V2: &str = r#"
.text
.globl dup_old
.type dup_old,@function
dup_old: ret
.size dup_old, .-dup_old
.globl dup_new
.type dup_new,@function
dup_new: ret
ret
.size dup_new, .-dup_new
.symver dup_old, dup@LIBOS_1
.symver dup_new, dup@@LIBOS_2
"#;

const USER: &str = r#"
.data
.balign 8
.dword dup
"#;

struct Versions {
    v1: Built,
    v2: Built,
    plain: Built,
    old_user: Built,
    new_user: Built,
    _dirs: [Dir; 2],
}

fn versions() -> Versions {
    let (old, new) = (Dir::new("v1"), Dir::new("v2"));
    let v1 = old.shared(
        "libv.so",
        V1,
        &[],
        Some("LIBOS_1 { global: dup; local: *; };\n"),
    );
    let v2 = new.shared(
        "libv.so",
        V2,
        &[],
        Some("LIBOS_1 { local: dup_old; dup_new; };\nLIBOS_2 { } LIBOS_1;\n"),
    );
    let plain = new.shared("libplain.so", V1, &[], None);
    let old_user = old.shared("libold.so", USER, &["libv.so"], None);
    let new_user = new.shared("libnew.so", USER, &["libv.so"], None);
    Versions {
        v1,
        v2,
        plain,
        old_user,
        new_user,
        _dirs: [old, new],
    }
}

/// The word that `user`'s one reference is bound to, with `lib` loaded after it.
fn bound(user: &Built, lib: &Built) -> Result<u64, String> {
    let both = [user, lib];
    let m = modules(&both);
    let mut mem = user.memory();
    relocate(&m, 0, &mut mem).map_err(|e| format!("{e:?}"))?;
    assert_eq!(user.rels.len(), 1);
    Ok(mem.0[&user.rels[0].offset])
}

#[test]
fn a_versioned_reference_binds_only_its_version() {
    let v = versions();
    assert_eq!(v.v2.syms.iter().filter(|s| s.name == "dup").count(), 2);
    for (user, want) in [(&v.old_user, "LIBOS_1"), (&v.new_user, "LIBOS_2")] {
        let dup =
            v.v2.syms
                .iter()
                .find(|s| s.name == "dup" && s.version.as_ref().is_some_and(|x| x.0 == want))
                .unwrap();
        assert_eq!(bound(user, &v.v2), Ok(base(1) + dup.value), "{want}");
    }
    // an unversioned reference takes the default version
    let dup =
        v.v2.syms
            .iter()
            .find(|s| s.name == "dup" && s.version.as_ref().is_some_and(|x| x.1))
            .unwrap();
    assert_eq!(
        v.v2.object().lookup(b"dup", None).unwrap().unwrap().value,
        dup.value
    );
}

/// The negative control: the ABI check of a dynamic program.
#[test]
fn a_missing_version_fails_the_load_and_names_it() {
    let v = versions();
    for lib in [&v.v1, &v.plain] {
        let both = [&v.new_user, lib];
        let m = modules(&both);
        let mut mem = v.new_user.memory();
        assert_eq!(
            relocate(&m, 0, &mut mem),
            Err(Error::Missing {
                symbol: b"dup",
                version: Some(b"LIBOS_2")
            })
        );
    }
    // the same program with the library it was linked against loads
    assert!(bound(&v.new_user, &v.v2).is_ok());
    assert!(bound(&v.old_user, &v.v1).is_ok());
}
