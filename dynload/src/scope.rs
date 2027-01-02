//! `dlopen`'s scopes (DL7): the dependency graph of the loaded modules by index, and what a symbol search goes through.
//!
//! * the **global scope** is a list of modules: the program, its `DT_NEEDED` closure and what is preloaded, then each module that an `RTLD_GLOBAL`
//!   load brought, in the order they became global;
//! * a **handle's scope** is the module and what it needs, breadth-first ([`closure`]);
//! * `RTLD_NEXT` is what follows the caller ([`after`]): in the global scope if the caller is in it, else in the scope of the load that brought the
//!   caller in;
//! * the **init order** of a load is depth-first, a module after everything it needs ([`postorder`]).
use falloc::{FSet, FVec, NoMemory};

/// `root` and what it needs, breadth-first, each once. `deps(i)` is what module `i` needs, in its `DT_NEEDED` order.
pub fn closure<'a>(
    root: usize,
    deps: impl Fn(usize) -> &'a [usize],
) -> Result<FVec<usize>, NoMemory> {
    let mut seen = FSet::new();
    let mut out = FVec::new();
    seen.try_insert(root)?;
    out.try_push(root)?;
    let mut at = 0;
    while let Some(&m) = out.get(at) {
        at = at.saturating_add(1);
        for &d in deps(m) {
            if !seen.contains(&d) {
                seen.try_insert(d)?;
                out.try_push(d)?;
            }
        }
    }
    Ok(out)
}

/// `root` and what it needs, each after what it needs (a cycle is broken where it is met again): the order the init arrays run in.
pub fn postorder<'a>(
    root: usize,
    deps: impl Fn(usize) -> &'a [usize],
) -> Result<FVec<usize>, NoMemory> {
    let mut seen = FSet::new();
    let mut out = FVec::new();
    // (a walk on a list, not on the stack: how deep the needs go is the files' choice)
    let mut walk: FVec<(usize, usize)> = FVec::new();
    seen.try_insert(root)?;
    walk.try_push((root, 0))?;
    while let Some((m, at)) = walk.pop() {
        let Some(&d) = deps(m).get(at) else {
            out.try_push(m)?;
            continue;
        };
        walk.try_push((m, at.saturating_add(1)))?;
        if !seen.contains(&d) {
            seen.try_insert(d)?;
            walk.try_push((d, 0))?;
        }
    }
    Ok(out)
}

/// What `RTLD_NEXT` of module `caller` searches: what follows it in `global` if it is there, else what follows it in `group`.
pub fn after<'s>(caller: usize, global: &'s [usize], group: &'s [usize]) -> &'s [usize] {
    let rest = |list: &'s [usize]| {
        list.iter()
            .position(|&m| m == caller)
            .and_then(|at| list.get(at.checked_add(1)?..))
    };
    rest(global).or_else(|| rest(group)).unwrap_or(&[])
}
