//! `failalloc`: the failing allocator of the host tests (FA1, T177, KT9, FA0's "fail the N-th allocation" rule). It is `std` and a **dev-dependency
//! only**: nothing a daemon or the kernel links.
//!
//! A test binary declares the allocator once,
//!
//! ```ignore
//! #[global_allocator]
//! static A: failalloc::Failing = failalloc::Failing;
//! ```
//!
//! and then arms it around the code under test: [`start`]`(n)` says which allocation fails (the `n`-th made while armed; with [`set_persist`], that one
//! and every one after it, as real exhaustion does not recover), [`arm`] begins counting and [`disarm`] ends it and returns the count. The state is
//! **per thread** (the test harness runs tests on threads of one process), [`EXEMPT`] too: a counter of the thread, which a test's fake machine raises while
//! it allocates for itself (the allocations of the fake are not the code under test, and another test's thread is not exempted by it).
//!
//! Two ways to run an operation with every allocation failing in turn:
//!
//! * [`sweep`]: in process. The operation must answer a refusal and leave its state as it was (the check compares the state before and after).
//! * [`Runner`]: each (scenario, N) in a **child process** (the test binary re-executed with `KALLOC_CHILD=name:n[:persist]`). Rust's allocating
//!   APIs that cannot report failure (`Vec::push`, `Box::new`, `format!`, an infallible `reserve`) **abort** the process when the allocator returns
//!   null; a child that aborts has found an infallible allocation on that path, and the parent reports the scenario, N and the allocating site
//!   (`ALLOCSITE`, a backtrace taken when the failing allocation was chosen). `KALLOC_SCENARIO` limits a run to one scenario, `KALLOC_MAX` caps N
//!   (default 4000) and `KALLOC_PERSIST` adds the persistent mode.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::Ordering;

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
    static COUNT: Cell<usize> = const { Cell::new(0) };
    static FAIL_AT: Cell<usize> = const { Cell::new(0) };
    static PERSIST: Cell<bool> = const { Cell::new(false) };
    static SITE: Cell<bool> = const { Cell::new(false) };
}

thread_local! {
    static EXEMPT_N: Cell<usize> = const { Cell::new(0) };
}

/// Non-zero while a test's fake machine allocates for itself: such allocations are neither counted nor failed. **Per thread** (a test thread's fake does
/// not exempt the code under test on another thread). It has the calls of an atomic counter (the `Ordering` is not used), so that a fake's
/// `EXEMPT.fetch_add(1, Relaxed)` reads as it always did.
pub static EXEMPT: Exempt = Exempt;

/// The type of [`EXEMPT`].
pub struct Exempt;

impl Exempt {
    /// Raise this thread's count by `n`; returns the count before.
    pub fn fetch_add(&self, n: usize, _: Ordering) -> usize {
        EXEMPT_N.with(|c| {
            let was = c.get();
            c.set(was.saturating_add(n));
            was
        })
    }
    /// Lower this thread's count by `n`; returns the count before.
    pub fn fetch_sub(&self, n: usize, _: Ordering) -> usize {
        EXEMPT_N.with(|c| {
            let was = c.get();
            c.set(was.saturating_sub(n));
            was
        })
    }
    /// This thread's count.
    pub fn load(&self, _: Ordering) -> usize {
        EXEMPT_N.with(|c| c.get())
    }
}

/// Begin a count: the `n`-th allocation made while armed (across all the armed regions after this call) fails. `n = 0` fails none.
pub fn start(n: usize) {
    COUNT.with(|c| c.set(0));
    FAIL_AT.with(|f| f.set(n));
}

/// Start counting (and failing) this thread's allocations.
pub fn arm() {
    ARMED.with(|a| a.set(true));
}

/// Stop counting for now. Returns the allocations made while armed since [`start`].
pub fn disarm() -> usize {
    ARMED.with(|a| a.set(false));
    count()
}

/// The allocations counted since [`start`].
pub fn count() -> usize {
    COUNT.with(|c| c.get())
}

/// Persistent mode: the `n`-th allocation and every one after it fails. Returns the mode it replaces (so a caller can switch it off for a retry and
/// restore it).
pub fn set_persist(on: bool) -> bool {
    PERSIST.with(|p| p.replace(on))
}

/// The allocator: forwards to the system allocator, or returns null (which `GlobalAlloc` allows) for the allocation chosen to fail.
pub struct Failing;

fn should_fail() -> bool {
    if !ARMED.with(|a| a.get()) || EXEMPT.load(Ordering::Relaxed) != 0 {
        return false;
    }
    let c = COUNT.with(|c| {
        c.set(c.get() + 1);
        c.get()
    });
    let at = FAIL_AT.with(|f| f.get());
    if at == 0 {
        return false;
    }
    let fail = if PERSIST.with(|p| p.get()) {
        c >= at
    } else {
        c == at
    };
    if fail && c == at && SITE.with(|s| s.get()) {
        // (the backtrace allocates: stop failing while it is made) say where the failing allocation was, for the parent's report
        ARMED.with(|a| a.set(false));
        eprintln!("ALLOCSITE\n{}", std::backtrace::Backtrace::force_capture());
        ARMED.with(|a| a.set(true));
    }
    fail
}

// SAFETY: every method forwards to the system allocator, or returns null (which the contract allows) for the allocation chosen to fail.
unsafe impl GlobalAlloc for Failing {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if should_fail() {
            return std::ptr::null_mut();
        }
        System.alloc(l)
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        if should_fail() {
            return std::ptr::null_mut();
        }
        System.alloc_zeroed(l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        if should_fail() {
            return std::ptr::null_mut();
        }
        System.realloc(p, l, n)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
}

/// What a sweep ran: the allocation points the operation has (the count of the run that reached none of the failures), and how many of the runs
/// were refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SweepStats {
    /// Allocations the operation makes when none fails.
    pub points: usize,
    /// Runs (of the single-failure mode and the persistent one) whose operation answered a refusal.
    pub refusals: usize,
}

/// Run `op` with a failure at each of its allocation points in turn, in process. For `n = 1, 2, ...` (until a run makes fewer allocations than `n`):
/// `make` builds a fresh world (unarmed), `state` reads it, `op` runs armed with the `n`-th allocation failing, `state` reads it again, and if `op`
/// answered `Err`, `check(before, after, err)` runs (it asserts they are equal: **a refusal leaves the state as it was**). Each `n` is run in both
/// modes, the one failure and the persistent one (every allocation from the `n`-th on fails). An `op` that succeeds although its `n`-th allocation
/// failed is allowed (a best-effort step), and is not checked. An `op` that allocates infallibly aborts the process: use [`Runner`] for that.
pub fn sweep<W, S, T, E>(
    mut make: impl FnMut() -> W,
    mut op: impl FnMut(&mut W) -> Result<T, E>,
    mut state: impl FnMut(&W) -> S,
    mut check: impl FnMut(usize, &S, &S, &E),
) -> SweepStats {
    let mut stats = SweepStats {
        points: 0,
        refusals: 0,
    };
    for n in 1usize.. {
        let mut reached = false;
        for persist in [false, true] {
            let mut w = make();
            let before = state(&w);
            start(n);
            set_persist(persist);
            arm();
            let r = op(&mut w);
            let made = disarm();
            set_persist(false);
            start(0);
            reached |= made >= n;
            if made >= n && !persist {
                stats.points = stats.points.max(made);
            }
            if let Err(e) = &r {
                stats.refusals += 1;
                let after = state(&w);
                check(n, &before, &after, e);
            }
        }
        if !reached {
            // (no allocation point left: the run made fewer allocations than n, so every one has been failed in turn)
            break;
        }
    }
    stats
}

/// `sweep` for a state that is `PartialEq + Debug`: a refusal must leave it equal.
pub fn sweep_eq<W, S: PartialEq + std::fmt::Debug, T, E: std::fmt::Debug>(
    make: impl FnMut() -> W,
    op: impl FnMut(&mut W) -> Result<T, E>,
    state: impl FnMut(&W) -> S,
) -> SweepStats {
    sweep(make, op, state, |n, before, after, e| {
        assert_eq!(
            before, after,
            "allocation {n}: the refusal ({e:?}) changed the state"
        );
    })
}

/// A child's job, from `KALLOC_CHILD=name:n[:persist]`; `None` outside a child (a plain `cargo test` skips the child entry). In a child it also
/// turns on the `ALLOCSITE` report (a backtrace printed when the failing allocation is chosen).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildSpec {
    pub name: String,
    pub n: usize,
    pub persist: bool,
}

pub fn child_spec() -> Option<ChildSpec> {
    let v = std::env::var("KALLOC_CHILD").ok()?;
    let mut parts = v.split(':');
    let name = parts.next()?.to_string();
    let n = parts.next()?.parse().ok()?;
    // (a child says where its failing allocation was: the parent's report names the site of an abort)
    SITE.with(|s| s.set(true));
    Some(ChildSpec {
        name,
        n,
        persist: parts.next() == Some("persist"),
    })
}

/// What a child prints when it ends: the allocations its scenario made (the parent stops raising N when this is below N).
pub fn report_count() {
    println!("ALLOCS={}", count());
}

/// The parent's half: runs each scenario in a child process, N = 1, 2, ... until the scenario finishes without reaching allocation N.
pub struct Runner {
    child_test: String,
    sites: Vec<String>,
    only: Option<String>,
    max: usize,
    persist: bool,
}

/// What a [`Runner`] found.
#[derive(Debug, Default)]
pub struct Report {
    /// One line per scenario that ran to its end: "name: N allocations, each failed in turn".
    pub summary: Vec<String>,
    /// One line per (scenario, N) whose child failed or aborted.
    pub findings: Vec<String>,
}

impl Runner {
    /// A runner whose children are `child_test` of the current test binary (a test that calls [`child_spec`] and runs the scenario). Reads
    /// `KALLOC_SCENARIO`, `KALLOC_MAX` and `KALLOC_PERSIST`.
    pub fn from_env(child_test: &str) -> Runner {
        Runner {
            child_test: child_test.to_string(),
            sites: Vec::new(),
            only: std::env::var("KALLOC_SCENARIO").ok(),
            max: std::env::var("KALLOC_MAX")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(4000),
            persist: std::env::var("KALLOC_PERSIST").is_ok(),
        }
    }

    /// The path prefixes (`"kcore::"`, `"falloc::"`) whose first frames in the failing allocation's backtrace name the site in a finding.
    pub fn site_crates(mut self, sites: &[&str]) -> Runner {
        self.sites = sites.iter().map(|s| s.to_string()).collect();
        self
    }

    pub fn max(mut self, max: usize) -> Runner {
        self.max = max;
        self
    }

    pub fn persist(mut self, on: bool) -> Runner {
        self.persist = on;
        self
    }

    pub fn only(mut self, name: Option<String>) -> Runner {
        self.only = name;
        self
    }

    fn site_of(&self, stderr: &str) -> String {
        let frames: Vec<&str> = stderr
            .lines()
            .skip_while(|l| !l.starts_with("ALLOCSITE"))
            .collect();
        let mut site: Vec<String> = Vec::new();
        for (k, l) in frames.iter().enumerate() {
            let name = l.trim().split_once(": ").map(|x| x.1).unwrap_or("");
            if self.sites.iter().any(|s| name.contains(s.as_str()))
                && !name.contains("alloc::")
                && !name.contains("failalloc")
                && site.len() < 2
            {
                let at = frames
                    .get(k + 1)
                    .map(|a| {
                        a.trim()
                            .trim_start_matches("at ")
                            .rsplit("riscv-basic/")
                            .next()
                            .unwrap_or("")
                    })
                    .unwrap_or("");
                site.push(format!(
                    "{} at {at}",
                    name.split("::<").next().unwrap_or(name)
                ));
            }
        }
        site.join(" <- ")
    }

    /// Run every named scenario (each in the single-failure mode, and in the persistent mode when asked for).
    pub fn run(&self, names: &[&str]) -> Report {
        let exe = std::env::current_exe().expect("the test binary's path");
        let modes: &[&str] = if self.persist {
            &["", ":persist"]
        } else {
            &[""]
        };
        let mut rep = Report::default();
        for mode in modes {
            for name in names {
                if self.only.as_deref().is_some_and(|o| o != *name) {
                    continue;
                }
                let mut n = 1;
                loop {
                    let out = std::process::Command::new(&exe)
                        .args([
                            self.child_test.as_str(),
                            "--exact",
                            "--nocapture",
                            "--test-threads=1",
                        ])
                        .env("KALLOC_CHILD", format!("{name}:{n}{mode}"))
                        .output()
                        .expect("the child starts");
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    if !out.status.success() {
                        let why = if out.status.code().is_none() {
                            format!(
                                "the process aborted: an allocation on this path cannot fail ({})",
                                self.site_of(&stderr)
                            )
                        } else {
                            stderr
                                .lines()
                                .find(|l| l.starts_with("scenario "))
                                .unwrap_or("the child failed")
                                .to_string()
                        };
                        rep.findings
                            .push(format!("scenario {name}, failing allocation {n}: {why}"));
                        n += 1;
                        if n > self.max {
                            break;
                        }
                        continue;
                    }
                    // (libtest prints "test child_entry ... " before what the test prints, on the same line)
                    let made: usize = stdout
                        .lines()
                        .find_map(|l| l.split_once("ALLOCS=").map(|(_, v)| v.trim().to_string()))
                        .and_then(|v| v.parse().ok())
                        .expect("the child reports how many allocations the scenario made");
                    if made < n {
                        // the scenario finished without reaching allocation n: every one of its allocations has been failed in turn
                        rep.summary
                            .push(format!("{name}: {made} allocations, each failed in turn"));
                        break;
                    }
                    n += 1;
                    if !mode.is_empty() && n > 14 {
                        rep.summary.push(format!(
                            "{name}{mode}: the first 14 allocations, each failed from there on"
                        ));
                        break;
                    }
                    assert!(
                        n <= self.max,
                        "scenario {name} still allocating at {}",
                        self.max
                    );
                }
            }
        }
        rep
    }
}
