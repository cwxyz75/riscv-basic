//! The corpus and the oracle: shared objects and programs built here by the pinned toolchain (`rustc` to an object, `rust-lld` to the image), and what
//! `llvm-readobj --elf-output-style=GNU` (that is `llvm-readelf`) says about them. Nothing of `dynload` is used to read them.
#![allow(dead_code)] // (each test binary uses its own part)

use dynload::{Module, Object, Segment, Words};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

const TARGET: &str = "riscv64gc-unknown-none-elf";

fn run(c: &mut Command) -> String {
    let out = c.output().unwrap_or_else(|e| panic!("run {c:?}: {e}"));
    assert!(
        out.status.success(),
        "{c:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("utf-8")
}

/// The directory of the pinned toolchain's LLVM tools.
fn tools() -> PathBuf {
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let sysroot = run(Command::new(&rustc).args(["--print", "sysroot"]));
    let version = run(Command::new(&rustc).arg("-vV"));
    let host = version
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .expect("host");
    Path::new(sysroot.trim())
        .join("lib/rustlib")
        .join(host)
        .join("bin")
}

/// A directory of this test's own, removed when dropped.
pub struct Dir(pub PathBuf);

impl Dir {
    pub fn new(name: &str) -> Dir {
        static N: AtomicU32 = AtomicU32::new(0);
        let d = std::env::temp_dir().join(format!(
            "dynload-{name}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&d).expect("temp dir");
        Dir(d)
    }

    /// Assemble `asm` and link it as `name`. `args` go to the linker (other images to link against among them); `map` is a version script.
    pub fn link(&self, name: &str, asm: &str, args: &[&str], map: Option<&str>) -> Built {
        let rs = self.0.join(format!("{name}.rs"));
        let obj = self.0.join(format!("{name}.o"));
        let out = self.0.join(name);
        std::fs::write(
            &rs,
            format!("#![no_std]\ncore::arch::global_asm!(r#\"\n{asm}\n\"#);\n"),
        )
        .expect("write");
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
        run(Command::new(rustc)
            .args(["--target", TARGET, "--crate-type", "lib", "--emit=obj"])
            .args(["--crate-name", "corpus", "--edition", "2021"])
            .args(["-C", "relocation-model=pic", "-C", "panic=abort"])
            .arg(&rs)
            .arg("-o")
            .arg(&obj)
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS"));
        let mut lld = Command::new(tools().join("rust-lld"));
        lld.current_dir(&self.0)
            .args(["-flavor", "gnu", "-z", "now", "-z", "relro", "-z", "text"])
            .arg(&obj)
            .args(args)
            .arg("-o")
            .arg(&out);
        if let Some(map) = map {
            let path = self.0.join(format!("{name}.map"));
            std::fs::write(&path, map).expect("write");
            lld.arg(format!("--version-script={}", path.display()));
        }
        run(&mut lld);
        Built::read(&out)
    }

    pub fn shared(&self, name: &str, asm: &str, args: &[&str], map: Option<&str>) -> Built {
        let soname = format!("-soname={name}");
        let mut a = vec!["-shared", soname.as_str()];
        a.extend_from_slice(args);
        self.link(name, asm, &a, map)
    }

    pub fn program(&self, name: &str, asm: &str, args: &[&str]) -> Built {
        let mut a = vec![
            "-pie",
            "-z",
            "nocopyreloc",
            "--dynamic-linker=libos.so",
            "-e",
            "_start",
        ];
        a.extend_from_slice(args);
        self.link(name, asm, &a, None)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

/// A program header, as the oracle prints it.
#[derive(Debug, Clone, Copy)]
pub struct Phdr {
    pub offset: u64,
    pub vaddr: u64,
    pub filesz: u64,
    pub memsz: u64,
    pub align: u64,
    pub write: bool,
}

#[derive(Debug, Clone)]
pub struct Sym {
    pub index: u32,
    pub value: u64,
    pub kind: String,
    pub bind: String,
    pub defined: bool,
    pub name: String,
    /// The version, and whether it is the default one (`@@`).
    pub version: Option<(String, bool)>,
}

#[derive(Debug, Clone)]
pub struct Rel {
    pub offset: u64,
    pub kind: String,
    pub sym: u32,
    pub addend: u64,
}

#[derive(Debug, Clone)]
pub struct Built {
    pub path: PathBuf,
    pub bytes: Vec<u8>,
    pub loads: Vec<Phdr>,
    pub dynamic: Phdr,
    pub tls: Option<Phdr>,
    pub syms: Vec<Sym>,
    pub rels: Vec<Rel>,
}

fn hex(s: &str) -> u64 {
    u64::from_str_radix(s.trim_start_matches("0x"), 16).unwrap_or_else(|_| panic!("hex {s}"))
}

impl Built {
    pub fn read(path: &Path) -> Built {
        let bytes = std::fs::read(path).expect("read");
        let text = run(Command::new(tools().join("llvm-readobj"))
            .args(["--elf-output-style=GNU", "-l", "--dyn-syms", "-r", "-W"])
            .arg(path));
        let (mut loads, mut dynamic, mut tls) = (Vec::new(), None, None);
        let (mut syms, mut rels) = (Vec::new(), Vec::new());
        // (in the `.relr.dyn` listing, which is decoded: "Index: Entry Address Symbol", and the later addresses of a bitmap alone)
        let (mut relr, mut packed) = (false, Vec::new());
        for line in text.lines() {
            let f: Vec<&str> = line.split_whitespace().collect();
            if line.starts_with("Relocation section") {
                relr = line.contains(".relr.dyn");
            } else if relr {
                let at = match f.first() {
                    Some(i) if i.ends_with(':') && i.len() == 5 => f.get(2),
                    Some(a) if a.len() == 16 => Some(a),
                    Some(&"Index:") => None,
                    _ => {
                        relr = false;
                        None
                    }
                };
                if let Some(at) = at {
                    packed.push(hex(at));
                    continue;
                }
            }
            match f.first() {
                Some(&kind @ ("LOAD" | "DYNAMIC" | "TLS")) => {
                    let flags = f[6..f.len() - 1].concat();
                    let p = Phdr {
                        offset: hex(f[1]),
                        vaddr: hex(f[2]),
                        filesz: hex(f[4]),
                        memsz: hex(f[5]),
                        align: hex(f[f.len() - 1]),
                        write: flags.contains('W'),
                    };
                    match kind {
                        "LOAD" => loads.push(p),
                        "TLS" => tls = Some(p),
                        _ => dynamic = Some(p),
                    }
                }
                // "Num: Value Size Type Bind Vis Ndx Name"
                Some(n) if n.ends_with(':') && f.len() >= 7 && f[1].len() == 16 => {
                    let full = f.get(7).copied().unwrap_or("");
                    let (name, version) = match full.split_once('@') {
                        Some((n, v)) => match v.strip_prefix('@') {
                            Some(v) => (n, Some((v.to_string(), true))),
                            None => (n, Some((v.to_string(), false))),
                        },
                        None => (full, None),
                    };
                    syms.push(Sym {
                        index: n.trim_end_matches(':').parse().expect("num"),
                        value: hex(f[1]),
                        kind: f[3].into(),
                        bind: f[4].into(),
                        defined: f[6] != "UND",
                        name: name.into(),
                        version,
                    });
                }
                // "Offset Info Type [Value Name +/- Addend] | [Addend]"
                Some(o) if f.len() >= 3 && o.len() == 16 && f[2].starts_with("R_RISCV_") => {
                    let info = hex(f[1]);
                    let addend = if info >> 32 == 0 {
                        f.get(3).map_or(0, |a| hex(a))
                    } else {
                        let a = hex(f[f.len() - 1]);
                        if f[f.len() - 2] == "-" {
                            a.wrapping_neg()
                        } else {
                            a
                        }
                    };
                    rels.push(Rel {
                        offset: hex(o),
                        kind: f[2].into(),
                        sym: (info >> 32) as u32,
                        addend,
                    });
                }
                _ => {}
            }
        }
        // a packed relocation's addend is the word it names
        for at in packed {
            let p = loads
                .iter()
                .find(|p: &&Phdr| p.vaddr <= at && at < p.vaddr + p.filesz)
                .expect("a relocation in a segment");
            let o = (p.offset + at - p.vaddr) as usize;
            rels.push(Rel {
                offset: at,
                kind: "R_RISCV_RELATIVE".into(),
                sym: 0,
                addend: u64::from_le_bytes(bytes[o..o + 8].try_into().unwrap()),
            });
        }
        Built {
            path: path.into(),
            bytes,
            loads,
            dynamic: dynamic.expect("PT_DYNAMIC"),
            tls,
            syms,
            rels,
        }
    }

    fn at(&self, offset: u64, len: u64) -> &[u8] {
        &self.bytes[offset as usize..(offset + len) as usize]
    }

    /// The read-only segments, as a loader maps them.
    pub fn image(&self) -> Vec<Segment<'_>> {
        self.loads
            .iter()
            .filter(|p| !p.write)
            .map(|p| Segment {
                vaddr: p.vaddr,
                bytes: self.at(p.offset, p.filesz),
            })
            .collect()
    }

    pub fn dynamic_bytes(&self) -> &[u8] {
        self.at(self.dynamic.offset, self.dynamic.filesz)
    }

    pub fn object(&self) -> Object<'_> {
        Object::parse(&self.image(), self.dynamic_bytes())
            .unwrap_or_else(|e| panic!("{}: {e:?}", self.path.display()))
    }

    /// The writable segments, as a loader's copies hold them.
    pub fn memory(&self) -> Memory {
        Memory(
            self.loads
                .iter()
                .filter(|p| p.write)
                .map(|p| {
                    let mut b = self.at(p.offset, p.filesz).to_vec();
                    b.resize(p.memsz as usize, 0);
                    (p.vaddr, b)
                })
                .collect(),
        )
    }
}

/// `(link address, bytes)` of each writable segment.
#[derive(Debug, Clone, PartialEq)]
pub struct Memory(pub Vec<(u64, Vec<u8>)>);

impl Memory {
    /// The segment holding the 8 bytes at `vaddr` (aligned or not), and where they are in it.
    fn find(&self, vaddr: u64) -> Option<(usize, usize)> {
        self.0.iter().enumerate().find_map(|(i, (v, b))| {
            let at = vaddr.checked_sub(*v)? as usize;
            (at.checked_add(8)? <= b.len()).then_some((i, at))
        })
    }
    pub fn word(&self, vaddr: u64) -> u64 {
        self.read(vaddr).expect("a writable word")
    }
}

impl Words for Memory {
    fn read(&self, vaddr: u64) -> Option<u64> {
        let (i, at) = self.find(vaddr)?;
        Some(u64::from_le_bytes(
            self.0[i].1[at..at + 8].try_into().unwrap(),
        ))
    }
    fn write(&mut self, vaddr: u64, value: u64) -> bool {
        let Some((i, at)) = self.find(vaddr) else {
            return false;
        };
        self.0[i].1[at..at + 8].copy_from_slice(&value.to_le_bytes());
        true
    }
}

/// Where the `i`-th module of a test is placed.
pub fn base(i: usize) -> u64 {
    0x4000_0000 + (i as u64) * 0x10_0000
}

/// The oracle's static TLS: each module's id (1 up, in load order, of those with a `PT_TLS`) and offset from `tp`.
pub fn tls_model(built: &[&Built]) -> Vec<Option<(u64, u64)>> {
    let (mut id, mut end) = (0, 0u64);
    built
        .iter()
        .map(|b| {
            let t = b.tls?;
            let align = t.align.max(1);
            let mut at = end;
            while at % align != t.vaddr % align {
                at += 1;
            }
            end = at + t.memsz;
            id += 1;
            Some((id, at))
        })
        .collect()
}

/// The modules a loader would make of `built`, in load order.
pub fn modules<'a>(built: &[&'a Built]) -> Vec<Module<'a>> {
    let objects: Vec<Object<'a>> = built.iter().map(|b| b.object()).collect();
    let tls = dynload::static_tls(built.iter().map(|b| {
        b.tls.map(|t| {
            kshared::tls::Module::new(t.vaddr, t.filesz, t.memsz, t.align).expect("module")
        })
    }))
    .expect("tls");
    objects
        .into_iter()
        .enumerate()
        .map(|(i, object)| Module {
            object,
            base: base(i),
            tls: tls.slots[i],
        })
        .collect()
}

/// The oracle's binding of a reference by module `from` to its symbol `index`: the module and symbol that define it. Breadth-first is the slice's order.
pub fn bind<'a>(built: &[&'a Built], from: usize, index: u32) -> Option<(usize, &'a Sym)> {
    let r = &built[from].syms[index as usize];
    if r.bind == "LOCAL" {
        return Some((from, &built[from].syms[index as usize]));
    }
    let wanted = r.version.as_ref().map(|v| &v.0);
    built.iter().enumerate().find_map(|(i, b)| {
        b.syms
            .iter()
            .find(|s| {
                s.defined
                    && s.bind != "LOCAL"
                    && s.name == r.name
                    && match wanted {
                        Some(w) => s.version.as_ref().is_some_and(|v| v.0 == *w),
                        None => s.version.as_ref().is_none_or(|v| v.1),
                    }
            })
            .map(|s| (i, s))
    })
}

/// The oracle's expected word for a relocation of module `m`.
pub fn expected(built: &[&Built], m: usize, r: &Rel) -> u64 {
    let tls = tls_model(built);
    let def = |sym: u32| {
        if sym == 0 {
            Some((m, 0))
        } else {
            bind(built, m, sym).map(|(d, s)| (d, s.value))
        }
    };
    match r.kind.as_str() {
        "R_RISCV_RELATIVE" => base(m).wrapping_add(r.addend),
        "R_RISCV_64" | "R_RISCV_JUMP_SLOT" => match def(r.sym) {
            Some((d, v)) => base(d).wrapping_add(v).wrapping_add(r.addend),
            None => r.addend,
        },
        // (an undefined weak thread-local symbol: every word about it is 0)
        k if k.starts_with("R_RISCV_TLS") && def(r.sym).is_none() => 0,
        "R_RISCV_TLS_DTPMOD64" => tls[def(r.sym).expect("defined").0].expect("tls").0,
        "R_RISCV_TLS_DTPREL64" => def(r.sym)
            .expect("defined")
            .1
            .wrapping_add(r.addend)
            .wrapping_sub(0x800),
        "R_RISCV_TLS_TPREL64" => {
            let (d, v) = def(r.sym).expect("defined");
            tls[d]
                .expect("tls")
                .1
                .wrapping_add(v)
                .wrapping_add(r.addend)
        }
        k => panic!("the corpus has a relocation the oracle does not know: {k}"),
    }
}

/// The diamond: a program needs `liba.so` and `libb.so`, each of which needs `libc.so`.
pub struct Diamond {
    pub exe: Built,
    pub a: Built,
    pub b: Built,
    pub c: Built,
}

impl Diamond {
    /// In load order.
    pub fn all(&self) -> [&Built; 4] {
        [&self.exe, &self.a, &self.b, &self.c]
    }
}

const LIBC: &str = r#"
.text
.globl cfun
.type cfun,@function
cfun: ret
.size cfun, .-cfun
.data
.balign 8
.globl cdata
.type cdata,@object
cdata: .dword cdata
       .dword cfun
.size cdata, .-cdata
loc: .dword loc
     .dword loc+8
     .dword loc+16
     .dword cfun
.section .tdata,"awT",@progbits
.balign 64
.globl ctls
.type ctls,@object
ctls: .dword 7
.size ctls, 8
.section .tbss,"awT",@nobits
.globl ctls_zero
.type ctls_zero,@object
ctls_zero: .zero 24
.size ctls_zero, 24
.section .init_array,"aw",@init_array
.balign 8
.dword cfun
"#;

const LIBA: &str = r#"
.text
.globl afun
.type afun,@function
afun: call cfun@plt
      la a0, cdata
      la.tls.gd a0, ctls
      la.tls.ie a0, ctls_zero
      la.tls.gd a0, a_local
      la.tls.ie a0, a_local
      la.tls.gd a0, no_tls
      la.tls.ie a0, no_tls
      ret
.size afun, .-afun
.globl shared_name
.type shared_name,@function
shared_name: ret
.size shared_name, .-shared_name
.weak nobody
.weak no_tls
.type no_tls,@tls_object
.data
.balign 8
.globl adata
.type adata,@object
adata: .dword cdata+4
       .dword nobody
       .dword nobody+16
       .dword shared_name
       .byte 1
       .dword shared_name
       .byte 2
       .dword loc
.size adata, .-adata
loc: .dword loc
.section .tbss,"awT",@nobits
.balign 8
.zero 8
a_local: .zero 8
.section .init_array,"aw",@init_array
.balign 8
.dword afun
.section .fini_array,"aw",@fini_array
.balign 8
.dword afun
.dword shared_name
"#;

const LIBB: &str = r#"
.text
.globl bfun
.type bfun,@function
bfun: call cfun@plt
      ret
.size bfun, .-bfun
.globl shared_name
.type shared_name,@function
shared_name: ret
.size shared_name, .-shared_name
.section .init_array,"aw",@init_array
.balign 8
.dword bfun
"#;

const EXE: &str = r#"
.text
.globl _start
.type _start,@function
_start: call afun@plt
        call bfun@plt
        call shared_name@plt
        la.tls.ie a0, exe_tls
        ret
.size _start, .-_start
.data
.balign 8
.dword adata+8
.dword _start
.section .tdata,"awT",@progbits
.balign 32
.zero 8
.globl exe_tls
.type exe_tls,@object
exe_tls: .dword 1
.size exe_tls, 8
.section .preinit_array,"aw",@preinit_array
.balign 8
.dword _start
.section .init_array,"aw",@init_array
.balign 8
.dword _start
"#;

pub fn diamond(dir: &Dir, hash: &str) -> Diamond {
    let hash = format!("--hash-style={hash}");
    let map = |n: &str| format!("LIBOS_1 {{ global: {n}; local: *; }};\n");
    let args = [hash.as_str(), "-z", "pack-relative-relocs"];
    let c = dir.shared(
        "libc.so",
        LIBC,
        &args,
        Some(&map("cfun; cdata; ctls; ctls_zero")),
    );
    let with_c = [hash.as_str(), "-z", "pack-relative-relocs", "libc.so"];
    let a = dir.shared(
        "liba.so",
        LIBA,
        &with_c,
        Some(&map("afun; adata; shared_name")),
    );
    // (libb without packed relocations: its relative ones are `R_RISCV_RELATIVE` entries)
    let b = dir.shared(
        "libb.so",
        LIBB,
        &[hash.as_str(), "libc.so"],
        Some(&map("bfun; shared_name")),
    );
    let exe = dir.program("exe", EXE, &[hash.as_str(), "liba.so", "libb.so"]);
    Diamond { exe, a, b, c }
}
