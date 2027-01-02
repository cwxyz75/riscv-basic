// The linker script is found by absolute path (cargo runs rustc from the workspace
// root), like the kernels' build scripts.
//
// This script also compiles the C programs, `ctest` (S7c), `forkbomb` and the ports, with a RISC-V-capable clang (OD69) into one static archive
// each, which it leaves in `<target>/<triple>/<profile>/cports/`. It does not link them: they are dynamic programs (DL8), linked with `crt1` and
// `libos.so` by `scripts/build_dynamic.py` once the library is built. The compiler is found from `CC_RISCV` or the usual places; without one there
// are no C programs. A port whose sources were not fetched is a stub that exits 99, so that the suite says what is missing.
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};

/// `cargo:rerun-if-changed` for `path`, or, when it does not exist (a fetched source this job did not fetch), for its nearest existing
/// ancestor: cargo counts a missing path as changed, so a bare line for one reruns this script and recompiles the crate on every build (a second
/// `scripts/user_cargo.sh build` in a job that fetches only some of the sources took 67 to 95 s on the runner). The ancestor still changes when the
/// path is fetched later, which turns the stub into the program.
fn watch(path: &Path) {
    let mut p = path;
    while !p.exists() {
        match p.parent() {
            Some(q) if !q.as_os_str().is_empty() => p = q,
            _ => break,
        }
    }
    println!("cargo:rerun-if-changed={}", p.display());
}

fn works(clang: &str) -> bool {
    Command::new(clang)
        .arg("--print-targets")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("riscv64"))
        .unwrap_or(false)
}

fn find_clang() -> Option<String> {
    let mut candidates: Vec<String> = Vec::new();
    if let Ok(c) = std::env::var("CC_RISCV") {
        if !works(&c) {
            panic!("CC_RISCV={c} is not a clang with a riscv64 target");
        }
        candidates.push(c);
    }
    candidates.extend(
        [
            "/opt/homebrew/opt/llvm/bin/clang",
            "/usr/local/opt/llvm/bin/clang",
            "clang",
        ]
        .map(String::from),
    );
    candidates.into_iter().find(|c| works(c))
}

/// The `-march` for user C code (PL3): the RVA23U64 profile by name where the clang knows it (LLVM 20 and later), else the profile's mandatory
/// extensions spelled out (the same set as `init/.cargo/config.toml`), else the part of that set older clangs (LLVM 17 and later) accept.
/// The first that compiles an empty file wins.
fn march_for(clang: &str) -> String {
    static CHOSEN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CHOSEN.get_or_init(|| probe_march(clang)).clone()
}

fn probe_march(clang: &str) -> String {
    const CANDIDATES: [&str; 3] = [
        "rva23u64",
        "rv64imafdcv_zicsr_zifencei_zba_zbb_zbs_zicond_zcb_zfa_zihintpause_zicbom_zicboz_zkt_zvbb_zimop_zcmop_zawrs",
        "rv64imafdcv_zicsr_zifencei_zba_zbb_zbs_zicond_zcb_zfa_zicbom_zicboz",
    ];
    for m in CANDIDATES {
        let ok = Command::new(clang)
            .args([
                "--target=riscv64-unknown-elf",
                &format!("-march={m}"),
                "-mabi=lp64d",
                "-x",
                "c",
                "-c",
                "-o",
                "/dev/null",
                "-",
            ])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            if m != CANDIDATES[0] {
                println!("cargo:warning=user C is built with -march={m}: this clang does not know rva23u64");
            }
            return m.to_string();
        }
    }
    panic!("{clang} accepts none of the RVA23U64 -march strings; PL3 needs LLVM 17 or later");
}

/// Archivers to try: `llvm-ar` next to `clang`, `llvm-ar` on the path, then plain `ar` (an
/// archive of RISC-V objects is just a file format, any `ar` makes it).
fn archivers(clang: &str) -> Vec<String> {
    let beside = Path::new(clang).with_file_name("llvm-ar");
    let mut v = Vec::new();
    if beside.exists() {
        v.push(beside.to_string_lossy().into_owned());
    }
    v.push("llvm-ar".into());
    v.push("ar".into());
    v
}

/// How many compilers may still be started: cargo's `NUM_JOBS` of them at once, over every archive (`main` builds the archives side by side).
static COMPILERS: (Mutex<Option<usize>>, Condvar) = (Mutex::new(None), Condvar::new());

/// Run `f` as one of the `NUM_JOBS` compilers at work.
fn compiling<T>(f: impl FnOnce() -> T) -> T {
    let (lock, freed) = &COMPILERS;
    let jobs = || {
        std::env::var("NUM_JOBS")
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(1)
            .max(1)
    };
    let mut free = lock
        .lock()
        .expect("no compiler thread panics with the lock held");
    while *free.get_or_insert_with(jobs) == 0 {
        free = freed.wait(free).expect("as above");
    }
    *free = free.map(|n| n - 1);
    drop(free);
    let done = f();
    let mut free = lock.lock().expect("as above");
    *free = free.map(|n| n + 1);
    freed.notify_one();
    done
}

/// Compile `sources` with the cross clang (flags shared by every C program here) into objects under
/// `OUT_DIR/<name>/` and archive them as `lib<name>.a`.
fn build_c_archive(name: &str, sources: &[PathBuf], extra: &[String]) -> Option<PathBuf> {
    let clang = find_clang()?;
    let dir = std::env::var("CARGO_MANIFEST_DIR").ok()?;
    let out = PathBuf::from(std::env::var("OUT_DIR").ok()?).join(name);
    std::fs::create_dir_all(&out).ok()?;
    let march = march_for(&clang);
    let compile = |src: &PathBuf| {
        // (named by the whole path: BusyBox has a `time.c` in two directories)
        let stem = src
            .with_extension("")
            .to_string_lossy()
            .replace(['/', '\\', ':'], "_");
        let obj = out.join(format!("{stem}.o"));
        let ok = compiling(|| {
            Command::new(&clang)
                .args(["--target=riscv64-unknown-elf"])
                .arg(format!("-march={march}"))
                .args([
                    "-mabi=lp64d",
                    "-ffreestanding",
                    "-nostdlibinc",
                    "-fPIE",
                    "-fno-stack-protector",
                    // (frame records, so that a walk names the callers: `rt/src/trace.rs`)
                    "-fno-omit-frame-pointer",
                    "-momit-leaf-frame-pointer",
                    "-O2",
                ])
                .args(extra)
                .arg(format!("-I{dir}/../libc/include"))
                .arg("-c")
                .arg(src)
                .arg("-o")
                .arg(&obj)
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        });
        if !ok {
            panic!("{} did not compile", src.display());
        }
        obj
    };
    // (the objects are archived in the order of `sources`, whichever compile ends first)
    let next = AtomicUsize::new(0);
    let objs: Vec<Mutex<Option<PathBuf>>> = sources.iter().map(|_| Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        for _ in 0..sources.len().min(64) {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(src) = sources.get(i) else { break };
                *objs[i].lock().expect("one thread a source") = Some(compile(src));
            });
        }
    });
    let objs: Vec<PathBuf> = objs
        .into_iter()
        .map(|o| {
            o.into_inner()
                .ok()
                .flatten()
                .expect("every source compiled")
        })
        .collect();
    // (a source this script wrote itself, under `OUT_DIR`, is newer than the run that wrote it: watched, it would have the script run and
    // the whole crate compile again on every build. What it is made from is watched.)
    let generated = out.parent()?;
    for src in sources.iter().filter(|s| !s.starts_with(generated)) {
        watch(src);
    }
    let archive = out.join(format!("lib{name}.a"));
    let _ = std::fs::remove_file(&archive);
    let made = archivers(&clang).iter().any(|ar| {
        Command::new(ar)
            .arg("rcs")
            .arg(&archive)
            .args(&objs)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    });
    if !made {
        panic!("no archiver (llvm-ar or ar) could make the C archive");
    }
    Some(archive)
}

fn build_c_tests(dir: &str) -> Option<PathBuf> {
    build_c_archive(
        "ctests",
        &[
            Path::new(dir).join("../libc/tests/c/transcript.c"),
            // (the headers' layouts, asserted at compile time: `scripts/check_libc_surface.py`)
            Path::new(dir).join("../libc/tests/c/layout.c"),
            Path::new(dir).join("../libc/tests/c/sockets.c"),
            Path::new(dir).join("../libc/tests/c/sockets_threads.c"),
            Path::new(dir).join("../libc/tests/c/mount.c"),
            Path::new(dir).join("../libc/tests/c/signals.c"),
            Path::new(dir).join("../libc/tests/c/posix2.c"),
            Path::new(dir).join("../libc/tests/c/mmap.c"),
            Path::new(dir).join("../libc/tests/c/pts.c"),
            Path::new(dir).join("../libc/tests/c/fork.c"),
            Path::new(dir).join("../libc/tests/c/pshared.c"),
            Path::new(dir).join("../libc/tests/c/malloc.c"),
            Path::new(dir).join("../libc/tests/c/fdthreads.c"),
            Path::new(dir).join("../libc/tests/c/limits.c"),
            Path::new(dir).join("../libc/tests/c/rwlock.c"),
            Path::new(dir).join("../libc/tests/c/sched.c"),
            Path::new(dir).join("../libc/tests/c/trace.c"),
            Path::new(dir).join("../libc/tests/c/tls.c"),
            Path::new(dir).join("../libc/tests/c/args.c"),
            Path::new(dir).join("../libc/tests/c/children.c"),
            Path::new(dir).join("../libc/tests/c/files.c"),
            Path::new(dir).join("../libc/tests/c/locks.c"),
            Path::new(dir).join("../libc/tests/c/udp.c"),
            Path::new(dir).join("../libc/tests/c/epoll.c"),
            Path::new(dir).join("../libc/tests/c/pollmany.c"),
            Path::new(dir).join("../libc/tests/c/fdkinds.c"),
            Path::new(dir).join("../libc/tests/c/cloexec.c"),
            Path::new(dir).join("../libc/tests/c/inherit.c"),
            Path::new(dir).join("../libc/tests/c/deadend.c"),
            Path::new(dir).join("../libc/tests/c/redir.c"),
            Path::new(dir).join("../libc/tests/c/onetable.c"),
            Path::new(dir).join("../libc/tests/c/shareflags.c"),
            Path::new(dir).join("../libc/tests/c/prefork.c"),
            Path::new(dir).join("../libc/tests/c/pidfd.c"),
            Path::new(dir).join("../libc/tests/c/pids.c"),
            Path::new(dir).join("../libc/tests/c/groups.c"),
            Path::new(dir).join("../libc/tests/c/exec.c"),
            Path::new(dir).join("../libc/tests/c/memfd.c"),
            Path::new(dir).join("../libc/tests/c/paths.c"),
            Path::new(dir).join("../libc/tests/c/msgs.c"),
            Path::new(dir).join("../libc/tests/c/pipes.c"),
            Path::new(dir).join("../libc/tests/c/unix.c"),
            Path::new(dir).join("../libc/tests/c/scm.c"),
            Path::new(dir).join("../libc/tests/c/iobench.c"),
            Path::new(dir).join("../libc/tests/c/eintr.c"),
            Path::new(dir).join("../libc/tests/c/sigrestart.c"),
            Path::new(dir).join("../libc/tests/c/faults.c"),
            Path::new(dir).join("../libc/tests/c/sigasync.c"),
            Path::new(dir).join("../libc/tests/c/sigrt.c"),
            Path::new(dir).join("../libc/tests/c/sigctx.c"),
            Path::new(dir).join("../libc/tests/c/cancel.c"),
            Path::new(dir).join("../libc/tests/c/timers.c"),
            Path::new(dir).join("../libc/tests/c/stdiocost.c"),
            Path::new(dir).join("../libc/tests/c/stdiolock.c"),
        ],
        &["-Wall".to_string()],
    )
}

/// The Open POSIX Test Suite's `mmap` and `munmap` cases (S11-MMAP): the fetched sources named by `libc/tests/c/pts.list`, each included by a
/// wrapper that renames its `main`, and the table `libc/tests/c/pts.c` runs. Without the sources `ctest pts` says so and exits 99.
fn build_pts(dir: &str) -> Option<PathBuf> {
    let root =
        Path::new(dir).join("../third_party/fetched/posixtest/src/testcases/open_posix_testsuite");
    let list = Path::new(dir).join("../libc/tests/c/pts.list");
    watch(&list);
    watch(&root.join("include/posixtest.h"));
    if !root.join("include/posixtest.h").exists() {
        return None;
    }
    let mut names: Vec<String> = std::fs::read_to_string(&list)
        .ok()?
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(String::from)
        .collect();
    // OF5: the process-shared group, whose entries are directories of the suite (every `.c` in them but the ones `pts.pshared.skipped` names): `ctest pts pshared`
    let group = Path::new(dir).join("../libc/tests/c/pts.pshared.list");
    let skipped = Path::new(dir).join("../libc/tests/c/pts.pshared.skipped");
    watch(&group);
    watch(&skipped);
    // (only once the group has been run against the fetched suite, which is what commits its transcript: a case that does not compile with the C library's headers would
    // stop the build of every program, and which ones those are is found by that run: `scripts/posix_tests.py --pshared-write`)
    let committed = Path::new(dir).join("../libc/tests/c/pts.pshared.expected");
    watch(&committed);
    if committed.exists() {
        names.extend(pts_group(&root, &group, &skipped));
    }
    // SGN4: the signal and cancellation group, by the same rule: `ctest pts signals`
    let signals = Path::new(dir).join("../libc/tests/c/pts.signals.list");
    let signals_skipped = Path::new(dir).join("../libc/tests/c/pts.signals.skipped");
    watch(&signals);
    watch(&signals_skipped);
    names.extend(pts_group(&root, &signals, &signals_skipped));
    // SGN5: the timer and clock group: `ctest pts timers`
    let timers = Path::new(dir).join("../libc/tests/c/pts.timers.list");
    let timers_skipped = Path::new(dir).join("../libc/tests/c/pts.timers.skipped");
    watch(&timers);
    watch(&timers_skipped);
    names.extend(pts_group(&root, &timers, &timers_skipped));
    // the scheduling group: `ctest pts sched`
    let sched = Path::new(dir).join("../libc/tests/c/pts.sched.list");
    let sched_skipped = Path::new(dir).join("../libc/tests/c/pts.sched.skipped");
    watch(&sched);
    watch(&sched_skipped);
    names.extend(pts_group(&root, &sched, &sched_skipped));
    let out = PathBuf::from(std::env::var("OUT_DIR").ok()?).join("pts_src");
    std::fs::create_dir_all(&out).ok()?;
    let mut files = Vec::new();
    let mut table = String::new();
    let mut rows = String::new();
    for (i, n) in names.iter().enumerate() {
        let src = root.join("conformance/interfaces").join(format!("{n}.c"));
        watch(&src);
        let w = out.join(format!("pts_case_{i}.c"));
        std::fs::write(
            &w,
            format!(
                "{exec}{fix}#include <time.h>\n#define localtime(t) ((struct tm *)0)\n#define tst_process_state_wait3 pts_wait3_{i}\n#define main pts_main_{i}\n#include \"{}\"\n#undef main\n",
                src.display(),
                // (`sigwait/6-1` counts its five woken threads with `n_awaken++` on a `volatile int`, an increment two of them can lose, after which its
                // main thread signals for ever, on Linux too (T423): here the count is atomic and the case checks what it did. The headers come first, so
                // that the word is replaced in the case alone.)
                fix = if n == "sigwait/6-1" {
                    "#include <pthread.h>\n#include <signal.h>\n#include <stdio.h>\n#include <stdlib.h>\n#include <string.h>\n#include <unistd.h>\n#include <errno.h>\n#include <stdarg.h>\n#define volatile _Atomic\n"
                } else {
                    ""
                },
                // (`timer_create/9-1` `exec`s `/bin/sleep`, `sem_unlink/2-2` `/bin/ls`: here the applets are BusyBox's, which takes its name from
                // `argv[0]`. The system's own `ls` is no C program, and takes no `/dev/null` for its output, which is where `pts.c` puts this case's)
                exec = if n == "timer_create/9-1" || n == "sem_unlink/2-2" {
                    "#include <unistd.h>\n#define execl(path, ...) execl(\"/bin/busybox\", __VA_ARGS__)\n"
                } else {
                    ""
                }
            ),
        )
        .ok()?;
        files.push(w);
        table.push_str(&format!("int pts_main_{i}(void);\n"));
        rows.push_str(&format!("    {{\"{n}\", pts_main_{i}}},\n"));
    }
    let t = out.join("pts_table.c");
    std::fs::write(
        &t,
        format!(
            "{table}struct pts_case {{ const char *name; int (*fn)(void); }};\nconst struct pts_case pts_cases[] = {{\n{rows}}};\nconst int pts_ncases = {};\n",
            names.len()
        ),
    )
    .ok()?;
    files.push(t);
    build_c_archive(
        "pts",
        &files,
        &[
            "-w".to_string(),
            format!("-I{}", root.join("include").display()),
        ],
    )
}

/// The cases of the process-shared group (OF5): `list` has one directory of `conformance/interfaces` a line (`?DIR` is optional: a suite that has no such directory has
/// no such case); a case is `DIR/NAME` for each `NAME.c` in it, sorted, that `skipped` (the first word of each line) does not name. The same rule as
/// `scripts/posix_tests.py`'s `pshared_cases`, whose self-test pins it.
fn pts_group(root: &Path, list: &Path, skipped: &Path) -> Vec<String> {
    let lines = |p: &Path| -> Vec<String> {
        std::fs::read_to_string(p)
            .unwrap_or_default()
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(String::from)
            .collect()
    };
    let skip: Vec<String> = lines(skipped)
        .iter()
        .filter_map(|l| l.split_whitespace().next().map(String::from))
        .collect();
    let mut out = Vec::new();
    for entry in lines(list) {
        let d = entry.trim_start_matches('?');
        // (an entry with a `/` is one case)
        if d.contains('/') {
            if !skip.iter().any(|s| s == d)
                && root
                    .join("conformance/interfaces")
                    .join(format!("{d}.c"))
                    .exists()
            {
                out.push(d.to_string());
            }
            continue;
        }
        let Ok(rd) = std::fs::read_dir(root.join("conformance/interfaces").join(d)) else {
            continue;
        };
        let mut found: Vec<String> = rd
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let n = e.file_name().into_string().ok()?;
                n.strip_suffix(".c").map(|b| format!("{d}/{b}"))
            })
            .filter(|n| !skip.contains(n))
            .collect();
        found.sort();
        out.extend(found);
    }
    out
}

/// Lua 5.4 (S7d): every upstream source but the compiler front end `luac.c`, unmodified, built with the
/// settings header the host oracle also uses.
fn build_lua(dir: &str) -> Option<PathBuf> {
    let src = Path::new(dir).join("../third_party/lua/src");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&src)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.extension().is_some_and(|e| e == "c") && p.file_name().is_some_and(|n| n != "luac.c")
        })
        .collect();
    files.sort();
    let conf = Path::new(dir).join("../third_party/lua/os_lua.h");
    watch(&conf);
    build_c_archive(
        "lua",
        &files,
        &[
            "-w".to_string(),
            // (`require` of a C module and `package.loadlib`, by the loader's `dlopen`: DL7)
            "-DOS_LUA_DYNAMIC".to_string(),
            "-O3".to_string(),
            format!("-include{}", conf.display()),
        ],
    )
}

/// SQLite 3.45.1: the amalgamation and the shell, one thread, with loadable extensions (`.load`, DL7). The write-ahead log is built in since T317: its index (the
/// `-shm` file) is a writable shared mapping of a file, which the kernel and fsd now serve.
/// Memory mapping of the database (`PRAGMA mmap_size`, off unless asked) is built in since S11-MMAP: a shared mapping of the file's VMO.
fn build_sqlite(dir: &str) -> Option<PathBuf> {
    let src = Path::new(dir).join("../third_party/fetched/sqlite/src/sqlite-amalgamation-3450100");
    watch(&src.join("sqlite3.c"));
    if !src.join("sqlite3.c").exists() {
        return build_stub("sqlite3");
    }
    let mut flags: Vec<String> = [
        "-w",
        "-O2",
        "-DSQLITE_THREADSAFE=0",
        "-DSQLITE_OMIT_SHARED_CACHE",
        "-DSQLITE_DEFAULT_MEMSTATUS=0",
        // (its own default is 0 on a system it does not know; this one maps files: S11-MMAP)
        "-DSQLITE_MAX_MMAP_SIZE=0x7fff0000",
        "-DSQLITE_OS_UNIX=1",
        "-DHAVE_READLINE=0",
        "-DSQLITE_TEMP_STORE=3",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    flags.push(format!("-I{}", src.display()));
    build_c_archive(
        "sqlite",
        &[src.join("sqlite3.c"), src.join("shell.c")],
        &flags,
    )
}

/// GNU gzip 1.13: the fetched sources, built without `configure` against the small shims in `third_party/compat` (a
/// hand-written `config.h`, the gnulib interfaces it uses; `getopt_long` is the libc's). Without the sources `gzip` is a stub.
fn build_gzip(dir: &str) -> Option<PathBuf> {
    let root = Path::new(dir).join("../third_party");
    let src = root.join("fetched/gzip/src");
    watch(&src.join("gzip.c"));
    watch(&root.join("compat"));
    if !src.join("gzip.c").exists() {
        return build_stub("gzip");
    }
    let mut files: Vec<PathBuf> = [
        "gzip", "util", "bits", "deflate", "inflate", "trees", "unlzh", "unlzw", "unpack", "unzip",
        "zip",
    ]
    .iter()
    .map(|f| src.join(format!("{f}.c")))
    .collect();
    for f in [
        "gzip/xalloc.c",
        "gzip/yesno.c",
        "gzip/utimens.c",
        "gzip/savedir.c",
    ] {
        files.push(root.join("compat").join(f));
    }
    let flags = vec![
        "-w".to_string(),
        "-O2".to_string(),
        "-DHAVE_CONFIG_H".to_string(),
        format!("-I{}", root.join("compat/gzip").display()),
        format!("-I{}", root.join("compat").display()),
        format!("-I{}", src.display()),
    ];
    build_c_archive("gzip", &files, &flags)
}

/// What stands for a port whose sources were not fetched: a program that exits 99.
fn build_stub(name: &str) -> Option<PathBuf> {
    let out = PathBuf::from(std::env::var("OUT_DIR").ok()?);
    let src = out.join(format!("stub_{name}.c"));
    std::fs::write(&src, "int main(void) { return 99; }\n").ok()?;
    build_c_archive(&format!("stub_{name}"), &[src], &["-w".to_string()])
}

/// `forkbomb`: one small C file of ours (`libc/tests/c/forkbomb.c`).
fn build_forkbomb(dir: &str) -> Option<PathBuf> {
    let src = Path::new(dir).join("../libc/tests/c/forkbomb.c");
    watch(&src);
    build_c_archive("forkbomb", &[src], &["-w".to_string(), "-O2".to_string()])
}

/// kilo (a 1300-line editor): the single file fetched by `make fetch-third-party`; without it `kilo` is a stub.
fn build_kilo(dir: &str) -> Option<PathBuf> {
    let src = Path::new(dir).join("../third_party/fetched/kilo/src/kilo.c");
    watch(&src);
    if !src.exists() {
        return build_stub("kilo");
    }
    build_c_archive("kilo", &[src], &["-w".to_string(), "-O2".to_string()])
}

/// BusyBox 1.36.1 (UV8): the sources fetched by `make fetch-third-party` (not committed), built for the configuration in
/// `third_party/busybox/config` from the file list and generated headers committed next to it (`scripts/busybox_configure.sh`
/// makes them). Without the fetched sources, or without a RISC-V C compiler, `busybox` is a stub that exits 99.
fn build_busybox(dir: &str) -> Option<PathBuf> {
    let root = Path::new(dir).join("../third_party");
    let src = root.join("fetched/busybox/src");
    // (so that fetching the sources later turns the stub into the program)
    watch(&src.join("libbb/appletlib.c"));
    if !src.join("libbb/appletlib.c").exists() {
        return build_stub("busybox");
    }
    let list = std::fs::read_to_string(root.join("busybox/files.txt")).ok()?;
    let files: Vec<PathBuf> = list
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| src.join(l))
        .collect();
    watch(&root.join("busybox/files.txt"));
    watch(&root.join("busybox/gen"));
    // BusyBox must measure intervals on CLOCK_MONOTONIC, not on the wall clock, which steps (`clockd`, `clock_settime`): a regenerated
    // configuration that lost the option is refused here.
    let autoconf = std::fs::read_to_string(root.join("busybox/gen/autoconf.h")).ok()?;
    assert!(
        autoconf.contains("#define ENABLE_MONOTONIC_SYSCALL 1"),
        "BusyBox without CONFIG_MONOTONIC_SYSCALL: see scripts/busybox_configure.sh"
    );
    // objects of different directories can share a file name (`md5_sha1_sum`, `ls`): build_c_archive names objects by stem
    let _ = &files;
    build_c_archive(
        "busybox",
        &files,
        &[
            "-w".to_string(),
            "-Os".to_string(),
            "-std=gnu99".to_string(),
            "-funsigned-char".to_string(),
            "-ffunction-sections".to_string(),
            "-fdata-sections".to_string(),
            "-fno-builtin-strlen".to_string(),
            "-D_GNU_SOURCE".to_string(),
            "-DNDEBUG".to_string(),
            // clang puts an uninitialised `const` object in .rodata (gcc in .bss); BusyBox writes `ptr_to_globals` once at start
            "-DBB_GLOBAL_CONST=".to_string(),
            "-DBB_VER=\"1.36.1\"".to_string(),
            "-DBB_BT=\"os\"".to_string(),
            "-DKBUILD_STR(s)=#s".to_string(),
            "-DKBUILD_BASENAME=KBUILD_STR(bb)".to_string(),
            "-DKBUILD_MODNAME=KBUILD_STR(bb)".to_string(),
            format!("-I{}", root.join("busybox/gen").display()),
            format!("-I{}", src.join("include").display()),
            format!("-I{}", src.join("libbb").display()),
            format!("-include{}", root.join("busybox/gen/autoconf.h").display()),
        ],
    )
}

fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR");
    // Every program is a static-PIE (HD2, DL2): lld's default layout (no linker script) with `-pie`, no interpreter, `-z relro -z now` (a PT_GNU_RELRO that
    // covers `.data.rel.ro`, `.got` and `.dynamic`; nothing is lazily bound), `-z pack-relative-relocs` (`.relr.dyn`; the target spec passes it too) and
    // `-z text`: **the link fails if anything would relocate read-only memory**, a permanent check that no program has a text relocation. `-z separate-code`
    // keeps text and the headers on pages of their own, which the loader (`kcore::elf`: no two segments share a page) needs. The loader applies the
    // `R_RISCV_RELATIVE` relocations itself, to its copy of each writable segment's bytes, so the program needs no startup code of its own. The programs are
    // built for the target of `targets/` (`relocation-model: pic`, `init/.cargo/config.toml`), with a `core` and `alloc` of the same kind (`-Z build-std`).
    for arg in [
        "-pie",
        "--no-dynamic-linker",
        "-zrelro",
        "-znow",
        "-ztext",
        "-zseparate-code",
        "-zpack-relative-relocs",
    ] {
        println!("cargo:rustc-link-arg={arg}");
    }
    println!("cargo:rustc-link-arg=--no-relax");
    // The programs are embedded in the boot image: leave out the debug info of the standard
    // library that would otherwise make each one over a megabyte.
    // (no symbol tables either: the image is held in several copies, so each program's 1 MiB of symbols cost several; on CI's machine
    // the tables were twice the size and the hog test found 26 MiB of heap left instead of 120)
    println!("cargo:rustc-link-arg=--strip-all");
    link_maps();
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=CC_RISCV");
    println!("cargo:rerun-if-changed=../libc/include");
    println!("cargo:rustc-check-cfg=cfg(have_c)");
    println!("cargo:rustc-check-cfg=cfg(have_pts)");
    println!("cargo:rustc-check-cfg=cfg(have_sqlite)");
    // (the archives are built side by side, the compilers of all of them bounded by `compiling`; what cargo is told is told in this order)
    let (tests, pts, lua, sqlite, forkbomb, gzip, kilo, busybox) = std::thread::scope(|s| {
        let dir = dir.as_str();
        let pts = s.spawn(move || build_pts(dir));
        let lua = s.spawn(move || build_lua(dir));
        let sqlite = s.spawn(move || build_sqlite(dir));
        let forkbomb = s.spawn(move || build_forkbomb(dir));
        let gzip = s.spawn(move || build_gzip(dir));
        let kilo = s.spawn(move || build_kilo(dir));
        let busybox = s.spawn(move || build_busybox(dir));
        let tests = build_c_tests(dir);
        let join = |h: std::thread::ScopedJoinHandle<'_, Option<PathBuf>>| {
            h.join().unwrap_or_else(|e| std::panic::resume_unwind(e))
        };
        (
            tests,
            join(pts),
            join(lua),
            join(sqlite),
            join(forkbomb),
            join(gzip),
            join(kilo),
            join(busybox),
        )
    });
    // (what `suite` is compiled for: which of the C programs are the real ones)
    let have_c = tests.is_some();
    if have_c {
        println!("cargo:rustc-cfg=have_c");
        if pts.is_some() {
            println!("cargo:rustc-cfg=have_pts");
        }
        let sqlite = Path::new(&dir)
            .join("../third_party/fetched/sqlite/src/sqlite-amalgamation-3450100/sqlite3.c");
        if sqlite.exists() {
            println!("cargo:rustc-cfg=have_sqlite");
        }
    } else {
        println!(
            "cargo:warning=no RISC-V C compiler found (set CC_RISCV): there are no C programs"
        );
    }
    // DL9: the one C program this script links, statically, into a Rust one: `probe dyncat` is the negative control of the stored `dyncat`, the same source
    // with its `main` renamed (a program of its own would be 800 KB more of the boot image)
    let dyncat = Path::new(&dir).join("../tests/dyncat/dyncat.c");
    watch(&dyncat);
    let flags = ["-O2".to_string(), "-Dmain=dyncat_main".to_string()];
    if let Some(a) = build_c_archive("dyncat", &[dyncat], &flags) {
        println!("cargo:rustc-link-arg-bin=probe={}", a.display());
    }
    let cports = profile_dir().join("cports");
    std::fs::create_dir_all(&cports).expect("make cports/");
    for (name, archive) in [
        ("ctest", tests),
        ("pts", pts),
        ("lua", lua),
        ("sqlite3", sqlite),
        ("forkbomb", forkbomb),
        ("gzip", gzip),
        ("kilo", kilo),
        ("busybox", busybox),
    ] {
        publish(&cports.join(format!("{name}.a")), archive);
    }
}

/// Leave `archive` at `at`, where `scripts/build_dynamic.py` takes it, or nothing there. The copy is given an old time: a build script reruns when a
/// path it watches is missing or newer than its last run, and this one is to rerun for the first alone.
fn publish(at: &Path, archive: Option<PathBuf>) {
    let Some(archive) = archive else {
        let _ = std::fs::remove_file(at);
        return;
    };
    std::fs::copy(&archive, at).expect("copy a C archive to cports/");
    std::fs::File::options()
        .write(true)
        .open(at)
        .and_then(|f| f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1)))
        .expect("date a C archive");
    println!("cargo:rerun-if-changed={}", at.display());
}

/// `<target>/<triple>/<profile>/`: how deep `OUT_DIR` is under it is cargo's to choose.
fn profile_dir() -> PathBuf {
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let profile = out
        .ancestors()
        .find(|p| p.file_name().is_some_and(|n| n == "build"))
        .and_then(|p| p.parent())
        .unwrap();
    profile.to_path_buf()
}

/// A linker map beside each program (`<profile>/<name>.map`): the programs have no symbol tables, and `kernel/build.rs` takes from the maps the
/// names that a `##TRACE` line is resolved with.
fn link_maps() {
    let profile = profile_dir();
    for entry in std::fs::read_dir("src/bin").unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_stem().unwrap().to_str().unwrap();
        println!(
            "cargo:rustc-link-arg-bin={name}=-Map={}",
            profile.join(format!("{name}.map")).display()
        );
    }
}
