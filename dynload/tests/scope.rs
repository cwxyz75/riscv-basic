//! `dlopen`'s scope rules (DL7: GLOBAL, LOCAL, NEXT) over the resolver, and `dladdr`'s nearest symbol against `llvm-readelf`.
mod common;

use common::*;
use dynload::{after, closure, postorder, resolve, Module, Place};

const VERSIONLESS: &[&str] = &["--hash-style=gnu"];

fn lib(dir: &Dir, name: &str, value: u32, extra: &str) -> Built {
    dir.shared(
        name,
        &format!(
            ".text\n.globl who\n.type who,@function\nwho:\n li a0, {value}\n ret\n.size who, . - who\n{extra}"
        ),
        VERSIONLESS,
        None,
    )
}

/// The module of `list` that `who` binds to.
fn found(all: &[Module<'_>], list: &[usize]) -> Option<usize> {
    let scope: Vec<&Module<'_>> = list.iter().map(|&i| &all[i]).collect();
    resolve(&scope, b"who", None)
        .unwrap()
        .map(|(at, _)| list[at])
}

#[test]
fn global_local_and_next_find_what_the_rules_say() {
    let dir = Dir::new("scope");
    // 0: the program (no `who`); 1: a global load; 2: a local load that needs 3; 3: the dependency
    let prog = dir.program("prog", ".text\n.globl _start\n_start:\n ret\n", VERSIONLESS);
    let g = lib(&dir, "g.so", 1, "");
    let l = lib(&dir, "l.so", 2, "");
    let d = lib(&dir, "d.so", 3, "");
    let built = [&prog, &g, &l, &d];
    let all = modules(&built);
    let deps: [&[usize]; 4] = [&[], &[], &[3], &[]];
    let mut global = vec![0];
    // RTLD_LOCAL: `l` is not in the global scope, and its handle finds its own before its dependency's
    let l_scope = closure(2, |i| deps[i]).unwrap();
    assert_eq!(&l_scope[..], &[2, 3]);
    assert_eq!(found(&all, &global), None);
    assert_eq!(found(&all, &l_scope), Some(2));
    // RTLD_GLOBAL: `g` joins it
    global.extend(closure(1, |i| deps[i]).unwrap().iter());
    assert_eq!(found(&all, &global), Some(1));
    // RTLD_NEXT from `g`: nothing follows it; from `l`, which is local: what follows it in the load that brought it
    assert_eq!(found(&all, after(1, &global, &[1])), None);
    assert_eq!(found(&all, after(2, &global, &l_scope)), Some(3));
    // `l` becomes global after `g`: RTLD_DEFAULT still finds `g`'s, and NEXT from `g` now finds `l`'s
    global.extend(l_scope.iter());
    assert_eq!(found(&all, &global), Some(1));
    assert_eq!(found(&all, after(1, &global, &[1])), Some(2));
    assert_eq!(found(&all, after(2, &global, &l_scope)), Some(3));
    assert_eq!(after(7, &global, &l_scope), &[] as &[usize]);
}

#[test]
fn a_loads_init_order_has_each_module_after_what_it_needs() {
    // a diamond with a cycle back to the root
    let deps: [&[usize]; 4] = [&[1, 2], &[3], &[3], &[0]];
    assert_eq!(&postorder(0, |i| deps[i]).unwrap()[..], &[3, 1, 2, 0]);
    assert_eq!(&closure(0, |i| deps[i]).unwrap()[..], &[0, 1, 2, 3]);
}

#[test]
fn the_nearest_symbol_is_the_one_the_oracle_says() {
    let dir = Dir::new("nearest");
    for hash in ["gnu", "sysv"] {
        let d = diamond(&dir, hash);
        for b in d.all() {
            let object = b.object();
            let code: Vec<&Sym> = b
                .syms
                .iter()
                .filter(|s| {
                    s.defined
                        && s.bind != "LOCAL"
                        && (s.kind == "FUNC" || s.kind == "OBJECT" || s.kind == "NOTYPE")
                })
                .filter(|s| !s.name.is_empty() && !s.name.starts_with("LIBOS"))
                .collect();
            for s in &code {
                for at in [s.value, s.value + 1] {
                    let best = code.iter().map(|c| c.value).filter(|&v| v <= at).max();
                    let got = object.nearest(at).unwrap();
                    assert_eq!(got.map(|g| g.value), best, "{hash} {} at {at:#x}", s.name);
                    if let Some(g) = got {
                        assert!(matches!(g.place(), Place::Module(_)));
                    }
                }
            }
            assert_eq!(object.nearest(0).unwrap(), None);
        }
    }
}
