//! Load order, search order and init order.
mod common;

use common::*;
use dynload::{LoadOrder, Loaded};

/// A library's name, soname and needed names.
type Lib<'a> = (&'a [u8], Option<&'a [u8]>, Vec<&'a [u8]>);

/// Drive a `LoadOrder` as a loader does, over a table of `(name, soname, needed)`.
fn load<'a>(
    exe: &[&'a [u8]],
    preloaded: &[&'a [u8]],
    libs: &[Lib<'a>],
) -> (Vec<String>, Vec<usize>) {
    let mut o = LoadOrder::new(exe, preloaded).unwrap();
    let mut seen = Vec::new();
    while let Some(name) = o.next() {
        assert!(seen.len() <= libs.len(), "asked for too many: {seen:?}");
        let lib = libs
            .iter()
            .find(|l| l.0 == name)
            .expect("asked for a library nobody names");
        seen.push(String::from_utf8_lossy(name).into_owned());
        assert_eq!(o.loaded(lib.1, &lib.2).unwrap(), Loaded::New);
    }
    (seen, o.init_order().unwrap().to_vec())
}

#[test]
fn a_diamond_loads_breadth_first_and_initialises_dependencies_first() {
    let dir = Dir::new("order");
    let d = diamond(&dir, "gnu");
    let (a, b, c) = (d.a.object(), d.b.object(), d.c.object());
    let exe = d.exe.object();
    assert_eq!(exe.needed(), [b"liba.so".as_slice(), b"libb.so"]);
    let libs = [
        (b"liba.so".as_slice(), a.soname(), a.needed().to_vec()),
        (b"libb.so".as_slice(), b.soname(), b.needed().to_vec()),
        (b"libc.so".as_slice(), c.soname(), c.needed().to_vec()),
    ];
    let (seen, init) = load(exe.needed(), &[], &libs);
    assert_eq!(seen, ["liba.so", "libb.so", "libc.so"]);
    // indices in load order (0 the program): libc, liba, libb, the program
    assert_eq!(init, [3, 1, 2, 0]);
}

#[test]
fn a_preloaded_module_is_not_asked_for() {
    let libs = [(b"a".as_slice(), None, vec![b"libsys.so".as_slice(), b"a"])];
    let (seen, init) = load(&[b"libsys.so", b"a", b"a"], &[b"libsys.so"], &libs);
    assert_eq!(seen, ["a"]);
    assert_eq!(init, [1, 0]);
}

#[test]
fn a_cycle_ends() {
    let libs = [
        (b"a".as_slice(), None, vec![b"b".as_slice()]),
        (b"b".as_slice(), None, vec![b"a".as_slice()]),
    ];
    let (seen, init) = load(&[b"a"], &[], &libs);
    assert_eq!(seen, ["a", "b"]);
    assert_eq!(init, [2, 1, 0]);
}

#[test]
fn a_soname_satisfies_a_later_need() {
    let libs = [
        (b"x".as_slice(), Some(b"libx.so".as_slice()), vec![]),
        (b"y".as_slice(), None, vec![b"libx.so".as_slice()]),
    ];
    let (seen, init) = load(&[b"x", b"y"], &[], &libs);
    assert_eq!(seen, ["x", "y"]);
    assert_eq!(init, [1, 2, 0]);
}

#[test]
fn the_first_definition_in_breadth_first_order_wins() {
    // `shared_name` is in liba and libb: the program's and liba's own references both bind to liba's
    let dir = Dir::new("first");
    let d = diamond(&dir, "gnu");
    let all = d.all();
    let m = modules(&all);
    let (module, sym) = dynload::resolve(&m, b"shared_name", Some(b"LIBOS_1"))
        .unwrap()
        .unwrap();
    assert_eq!(module, 1);
    let want =
        d.a.syms
            .iter()
            .find(|s| s.name == "shared_name" && s.defined)
            .unwrap();
    assert_eq!(sym.value, want.value);
}

#[test]
fn the_init_arrays_are_where_readelf_would_find_them() {
    let dir = Dir::new("arrays");
    let d = diamond(&dir, "gnu");
    let (exe, a) = (d.exe.object(), d.a.object());
    assert_eq!(exe.preinit_array().map(|x| x.count), Some(1));
    assert_eq!(exe.init_array().map(|x| x.count), Some(1));
    assert_eq!(exe.fini_array(), None);
    assert_eq!(a.init_array().map(|x| x.count), Some(1));
    assert_eq!(a.fini_array().map(|x| x.count), Some(2));
    // the words, once relocated, are the functions
    let all = d.all();
    let m = modules(&all);
    let mut mem = d.a.memory();
    dynload::relocate(&m, 1, &mut mem, dynload::Relative::Apply).unwrap();
    let value = |n: &str| {
        d.a.syms
            .iter()
            .find(|s| s.name == n && s.defined)
            .unwrap()
            .value
    };
    let fini = a.fini_array().unwrap();
    assert_eq!(mem.word(fini.vaddr), base(1) + value("afun"));
    assert_eq!(mem.word(fini.vaddr + 8), base(1) + value("shared_name"));
}

/// The same library asked for under two names (its `DT_SONAME` says so once it is there) is one module.
#[test]
fn a_library_under_two_names_is_one_module() {
    let so = Some(b"libf.so.1".as_slice());
    for exe in [
        [b"libf.so.1".as_slice(), b"libf.so"],
        [b"libf.so", b"libf.so.1"],
    ] {
        let mut o = LoadOrder::new(&[exe[0], exe[1], b"g"], &[]).unwrap();
        assert_eq!(o.next(), Some(exe[0]));
        assert_eq!(o.loaded(so, &[]).unwrap(), Loaded::New);
        assert_eq!(o.next(), Some(exe[1]));
        // the loader drops what it just mapped: it is module 1
        assert_eq!(o.loaded(so, &[b"h"]).unwrap(), Loaded::Library(1));
        assert_eq!(o.next(), Some(b"g".as_slice()));
        assert_eq!(o.loaded(None, &[exe[1]]).unwrap(), Loaded::New);
        assert_eq!(o.next(), None);
        assert_eq!(*o.init_order().unwrap(), [1, 2, 0]);
    }
}

#[test]
fn another_name_of_a_preloaded_module_is_not_a_second_copy() {
    let mut o = LoadOrder::new(&[b"x"], &[b"libsys.so"]).unwrap();
    assert_eq!(
        o.loaded(Some(b"libsys.so"), &[b"h"]).unwrap(),
        Loaded::Preloaded
    );
    assert_eq!(o.next(), None);
    assert_eq!(*o.init_order().unwrap(), [0]);
}

#[test]
fn a_name_another_library_has_outgrown_does_not_hide_one() {
    // `x` says it is `y`; `z` says it is `x`: they are two libraries
    let libs: [Lib; 3] = [
        (b"x", Some(b"y"), vec![]),
        (b"z", Some(b"x"), vec![b"dep"]),
        (b"dep", None, vec![]),
    ];
    let (seen, _) = load(&[b"x", b"z"], &[], &libs);
    assert_eq!(seen, ["x", "z", "dep"]);
}

#[test]
fn the_name_asked_for_wins_over_a_soname() {
    // `a` needs `f2`, which turns out to be `f1`; `q` says it is `f2`: `a` was given `f1`
    let mut o = LoadOrder::new(&[b"a", b"f1", b"q"], &[]).unwrap();
    assert_eq!(o.loaded(None, &[b"f2"]).unwrap(), Loaded::New);
    assert_eq!(o.loaded(Some(b"f1"), &[]).unwrap(), Loaded::New);
    assert_eq!(o.loaded(Some(b"f2"), &[]).unwrap(), Loaded::New);
    assert_eq!(o.next(), Some(b"f2".as_slice()));
    assert_eq!(o.loaded(Some(b"f1"), &[]).unwrap(), Loaded::Library(2));
    assert_eq!(*o.init_order().unwrap(), [2, 1, 3, 0]);
}
