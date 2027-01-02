//! AVR3 (OD416): the resumable ELF load, `svc::aload::Machine`, against the one-shot loader, `svc::aload::spawn_sync` (what `rt::spawn_exact` does for a trusted
//! image). Both drive the same steps against a fake kernel that keeps what is made and counts what is given back: for every image of the corpus the machine, which asks for
//! its reads one at a time and is given each, yields the same mappings (address, protection, bytes), entry, stack and startup message; an image the one-shot loader refuses
//! is refused with the same error; and a failure of any read, of any call, or an abort at any step, leaves nothing open.
use abi::version::{note, MAJOR, MINOR};
use falloc::FVec;
use kshared::elf::{self, Backing, Origin, Source};
use proto::startup::{Role, Startup};
use std::collections::BTreeMap;
use svc::aload::{
    spawn_sync, Env, Fed, LoaderRole, Machine, Of, RoleFault, Sink, SpawnError, Step, Want,
};

// ---- the fake kernel ----

#[derive(Debug, Clone, PartialEq, Eq)]
struct Mapping {
    addr: u64,
    len: u64,
    flags: u64,
    bytes: Vec<u8>,
    /// The handle it was mapped from could write (so the mapping's ceiling has write).
    can_write: bool,
}

#[derive(Default)]
struct Fake {
    next: u64,
    /// open handles: kind
    open: BTreeMap<u64, &'static str>,
    vmos: BTreeMap<u64, (u64, bool, Vec<u8>)>, // pages, reserve, bytes
    /// VMO handles narrowed to READ and MAP.
    read_only: std::collections::BTreeSet<u64>,
    procs: BTreeMap<u64, Vec<Mapping>>,
    /// address -> (process, bytes): a reservation goes with its process
    reservations: BTreeMap<u64, (u64, u64)>,
    next_addr: u64,
    /// the startup message sent: (bytes, handles), and the start: (entry, stack_top)
    sent: Option<(Vec<u8>, Vec<u64>)>,
    started: Option<(u64, u64)>,
    /// fail the n-th fallible call (0-based) with `FAIL`
    fail_at: Option<usize>,
    calls: usize,
    /// how many calls were made that could fail
    abi: Option<(u32, u32)>,
    killed: Vec<u64>,
    /// the bytes of the memory `map_image` maps from, and how many times it did
    memory: Vec<u8>,
    shared: usize,
    /// `process_create` answers QUOTA
    quota: bool,
    /// What `before_start` answers (SGN6).
    refuse_start: i32,
    /// `process_start` answers BAD_STATE, and whether someone else may have ended the process (OD493).
    cannot_start: bool,
    ender: bool,
    /// The interpreter's image (DL1), if the spawner holds one.
    interp: Option<Vec<u8>>,
    /// The interpreter in the program's own image (DL8), and the refusal the look for it meets.
    beside: Option<Vec<u8>>,
    beside_refused: bool,
    has_service: bool,
    /// The program views made (handle, offset, len) and the loader-service channels given.
    views: Vec<(u64, u64, u64)>,
    services: Vec<u64>,
    /// The job each was charged to.
    service_jobs: Vec<u64>,
}

/// A program's image held by a handle.
struct Program<'a> {
    bytes: &'a [u8],
    origin: Option<Origin>,
}

impl Source for Program<'_> {
    fn len(&self) -> u64 {
        self.bytes.len() as u64
    }
    fn read(&self, offset: u64, buf: &mut [u8]) -> bool {
        Source::read(self.bytes, offset, buf)
    }
    fn origin(&self) -> Option<Origin> {
        self.origin
    }
}

/// The interpreter as the fake spawner holds it.
struct Interp(Vec<u8>);

impl Source for Interp {
    fn len(&self) -> u64 {
        self.0.len() as u64
    }
    fn read(&self, offset: u64, buf: &mut [u8]) -> bool {
        Source::read(self.0.as_slice(), offset, buf)
    }
}

const FAIL: i32 = -7;
const PROGRAM_VMO: u64 = 5;

impl Fake {
    fn new() -> Fake {
        Fake {
            next: 100,
            next_addr: 0x40_0000_0000,
            abi: Some((MAJOR, MINOR)),
            ..Fake::default()
        }
    }
    fn handle(&mut self, kind: &'static str) -> u64 {
        self.next += 1;
        self.open.insert(self.next, kind);
        self.next
    }
    /// Whether this fallible call fails.
    fn trip(&mut self) -> bool {
        let n = self.calls;
        self.calls += 1;
        self.fail_at == Some(n)
    }
    /// Nothing is open, no process or VMO lives, no reservation stands.
    fn is_clean(&self) -> bool {
        self.open.is_empty()
            && self.procs.is_empty()
            && self.vmos.is_empty()
            && self.reservations.is_empty()
    }
}

fn startup_role(role: LoaderRole) -> Role {
    match role {
        LoaderRole::ProgramImage => Role::ProgramImage,
        LoaderRole::LoaderService => Role::LoaderService,
    }
}

impl Env for Fake {
    type Interpreter = Interp;
    fn interpreter(&mut self) -> Option<Interp> {
        self.interp.clone().map(Interp)
    }
    fn interpreter_beside(&mut self, program: Origin) -> Result<Option<Interp>, i32> {
        assert_eq!(program.vmo, PROGRAM_VMO);
        if self.beside_refused {
            return Err(FAIL);
        }
        Ok(self.beside.clone().map(Interp))
    }
    fn program_view(&mut self, program: Origin, _job: u64) -> Result<u64, i32> {
        assert_eq!(program.vmo, PROGRAM_VMO);
        if self.trip() {
            return Err(FAIL);
        }
        let h = self.handle("view");
        self.views.push((h, program.offset, program.len));
        Ok(h)
    }
    fn loader_service(&mut self, job: u64) -> Result<Option<u64>, i32> {
        if !self.has_service {
            return Ok(None);
        }
        if self.trip() {
            return Err(FAIL);
        }
        let h = self.handle("ldsvc");
        self.services.push(h);
        self.service_jobs.push(job);
        Ok(Some(h))
    }
    fn names_role(&mut self, startup: &[u8], handles: usize, role: LoaderRole) -> bool {
        Startup::decode_head(startup, handles)
            .is_ok_and(|h| h.handle_of(startup_role(role)).is_some())
    }
    fn with_role(
        &mut self,
        startup: &[u8],
        handles: &[u64],
        role: LoaderRole,
        h: u64,
    ) -> Result<(FVec<u8>, FVec<u64>), RoleFault> {
        if self.trip() {
            return Err(RoleFault::NoMemory);
        }
        match proto::startup::with_required_role(startup, handles, startup_role(role), || Some(h)) {
            Ok((bytes, hs)) if hs.len() > handles.len() => Ok((bytes, hs)),
            Ok(_) | Err(proto::startup::RoleRefused::NoRoom) => Err(RoleFault::NoRoom),
            Err(_) => Err(RoleFault::NoMemory),
        }
    }
    fn running_abi(&mut self) -> Option<(u32, u32)> {
        self.abi
    }
    fn process_create(&mut self, _job: u64) -> Result<u64, i32> {
        if self.quota {
            return Err(abi::status::Status::Quota.code());
        }
        if self.trip() {
            return Err(FAIL);
        }
        let h = self.handle("proc");
        self.procs.insert(h, Vec::new());
        Ok(h)
    }
    fn label(&mut self, _p: u64, _s: &[u8], _h: &[u64]) {}
    fn reserve(&mut self, p: u64, bytes: u64, _j: u64) -> Result<u64, i32> {
        if self.trip() {
            return Err(FAIL);
        }
        let a = self.next_addr;
        self.next_addr += bytes.next_multiple_of(1 << 21) + (1 << 21);
        self.reservations.insert(a, (p, bytes));
        Ok(a)
    }
    fn unmap_range(&mut self, _p: u64, addr: u64, _b: u64) -> i32 {
        if self.trip() {
            return FAIL;
        }
        assert!(
            self.reservations.remove(&addr).is_some(),
            "a reservation given back"
        );
        0
    }
    fn vmo_create(&mut self, pages: u64, _j: u64) -> Result<u64, i32> {
        if self.trip() {
            return Err(FAIL);
        }
        let h = self.handle("vmo");
        self.vmos
            .insert(h, (pages, false, vec![0; (pages * 4096) as usize]));
        Ok(h)
    }
    fn vmo_create_reserve(&mut self, pages: u64, _j: u64) -> Result<u64, i32> {
        if self.trip() {
            return Err(FAIL);
        }
        let h = self.handle("vmo");
        self.vmos.insert(h, (pages, true, Vec::new()));
        Ok(h)
    }
    fn vmo_commit(&mut self, v: u64, _o: u64, _l: u64) -> i32 {
        assert!(self.vmos.contains_key(&v));
        if self.trip() {
            return FAIL;
        }
        0
    }
    fn vmo_write(&mut self, v: u64, at: u64, buf: &[u8]) -> i32 {
        if self.trip() {
            return FAIL;
        }
        let (_, _, bytes) = self
            .vmos
            .get_mut(&v)
            .expect("a write to a VMO that is open");
        bytes[at as usize..at as usize + buf.len()].copy_from_slice(buf);
        0
    }
    fn relocate(
        &mut self,
        v: u64,
        parsed: &elf::Image,
        seg: &elf::Segment,
        _pages: u64,
        lead: u64,
        base: u64,
    ) -> i32 {
        if self.trip() {
            return FAIL;
        }
        let (_, _, bytes) = self.vmos.get_mut(&v).unwrap();
        let (a, b) = (lead as usize, (lead + seg.filesz) as usize);
        parsed.relocate(seg, &mut bytes[a..b], base);
        0
    }
    fn map(&mut self, p: u64, v: u64, addr: u64, len: u64, flags: u64) -> i32 {
        if self.trip() {
            return FAIL;
        }
        let (_, reserve, bytes) = self.vmos.get(&v).expect("a map of an open VMO").clone();
        let snapshot = if reserve { Vec::new() } else { bytes };
        self.procs
            .get_mut(&p)
            .expect("a map into a process")
            .push(Mapping {
                addr,
                len,
                flags,
                bytes: snapshot,
                can_write: !self.read_only.contains(&v),
            });
        0
    }
    fn map_image(
        &mut self,
        p: u64,
        image: Backing,
        offset: u64,
        addr: u64,
        len: u64,
        exec: bool,
    ) -> i32 {
        assert_eq!(image.vmo, IMAGE_VMO);
        assert!(offset.is_multiple_of(4096) && len.is_multiple_of(4096) && len > 0);
        if self.trip() {
            return FAIL;
        }
        self.shared += 1;
        let bytes = self.memory[offset as usize..(offset + len) as usize].to_vec();
        self.procs
            .get_mut(&p)
            .expect("a map into a process")
            .push(Mapping {
                addr,
                len,
                flags: if exec { 5 } else { 1 },
                bytes,
                can_write: false,
            });
        0
    }
    fn channel_create(&mut self) -> Result<(u64, u64), i32> {
        if self.trip() {
            return Err(FAIL);
        }
        Ok((self.handle("chan"), self.handle("chan")))
    }
    fn channel_write(&mut self, _c: u64, bytes: &[u8], handles: &[u64]) -> i32 {
        if self.trip() {
            return FAIL;
        }
        for h in handles {
            assert!(
                self.open.remove(h).is_some(),
                "a handle moved that was open"
            );
        }
        self.sent = Some((bytes.to_vec(), handles.to_vec()));
        0
    }
    fn process_start(&mut self, p: u64, entry: u64, stack_top: u64, arg: u64) -> i32 {
        if self.trip() {
            return FAIL;
        }
        if self.cannot_start {
            return abi::status::Status::BadState.code();
        }
        assert!(self.procs.contains_key(&p) && self.open.remove(&arg).is_some());
        self.started = Some((entry, stack_top));
        0
    }
    fn handle_replace(&mut self, h: u64, r: u32) -> Result<u64, i32> {
        if self.trip() {
            return Err(FAIL);
        }
        if let Some(v) = self.vmos.remove(&h) {
            // (a VMO handle is narrowed to what cannot write and can be mapped)
            assert_eq!(
                r,
                abi::rights::Rights::READ.0 | abi::rights::VmoRights::MAP.bits()
            );
            self.open.remove(&h);
            let n = self.handle("vmo");
            self.vmos.insert(n, v);
            self.read_only.insert(n);
            return Ok(n);
        }
        // (the narrowed handle is a new one: the old goes)
        let procs = self.procs.remove(&h).unwrap();
        self.open.remove(&h);
        let n = self.handle("proc");
        self.procs.insert(n, procs);
        Ok(n)
    }
    fn before_start(&mut self, p: u64) -> i32 {
        assert!(self.procs.contains_key(&p) && self.started.is_none() && self.sent.is_none());
        self.refuse_start
    }
    fn has_an_ender(&mut self, p: u64) -> bool {
        assert!(self.procs.contains_key(&p));
        self.ender
    }
    fn process_kill(&mut self, p: u64) {
        self.killed.push(p);
    }
    fn close(&mut self, h: u64) {
        assert!(
            self.open.remove(&h).is_some(),
            "a close of an open handle: {h}"
        );
        self.vmos.remove(&h);
        // a process that is closed goes with its mappings (it never ran, or is ended)
        self.procs.remove(&h);
        self.reservations.retain(|_, (p, _)| *p != h);
        // (a VMO closed while mapped lives on in the mapping: the fake keeps the bytes in the mapping)
    }
}

/// What a finished spawn left: the process's mappings (sorted), entry, stack, the message.
#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    mappings: Vec<Mapping>,
    started: Option<(u64, u64)>,
    sent: Option<(Vec<u8>, Vec<u64>)>,
    result: Result<(), SpawnError>,
}

fn outcome(env: &Fake, r: Result<u64, SpawnError>) -> Outcome {
    let mut mappings = match &r {
        Ok(h) => env.procs.get(h).cloned().unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    mappings.sort_by_key(|m| m.addr);
    Outcome {
        mappings,
        started: env.started,
        sent: env.sent.clone(),
        result: r.map(|_| ()),
    }
}

const STARTUP: &[u8] = b"startup message";

/// The startup handles the caller owns: two, opened in the fake.
fn fv<T: Clone>(xs: &[T]) -> FVec<T> {
    FVec::try_from_slice(xs).unwrap()
}

fn with_handles(env: &mut Fake) -> Vec<u64> {
    vec![env.handle("startup"), env.handle("startup")]
}

fn one_shot(image: &[u8], fail_at: Option<usize>) -> (Fake, Result<u64, SpawnError>) {
    let mut env = Fake::new();
    let hs = with_handles(&mut env);
    env.fail_at = fail_at;
    let r = spawn_sync(&mut env, image, STARTUP, &hs, 7);
    (env, r)
}

/// The reads the machine asked for, in order: `(offset, len, vmo sink)`.
type Reads = Vec<(u64, u64, bool)>;

/// Drive the machine over `image`: each read answered at once, one at a time. `fail_read`: the index of a read that fails; `abort_after`: abort after that many steps.
fn machine(
    image: &[u8],
    fail_at: Option<usize>,
    fail_read: Option<usize>,
    abort_after: Option<usize>,
) -> (Fake, Result<u64, SpawnError>, Reads) {
    let mut env = Fake::new();
    let hs = with_handles(&mut env);
    env.fail_at = fail_at;
    let m = Machine::new(image.len() as u64, 7, fv(STARTUP), fv(&hs));
    drive(env, m, image, fail_read, abort_after)
}

/// [`machine`]'s reads, for a machine already made.
fn drive(
    mut env: Fake,
    mut m: Machine,
    image: &[u8],
    fail_read: Option<usize>,
    abort_after: Option<usize>,
) -> (Fake, Result<u64, SpawnError>, Reads) {
    let mut reads = Reads::new();
    let mut fed = Fed::Start;
    let mut steps = 0usize;
    loop {
        if abort_after == Some(steps) {
            m.abort(&mut env);
            assert!(m.finished());
            return (env, Err(SpawnError::BadElf), reads);
        }
        steps += 1;
        match m.advance(&mut env, fed) {
            Step::Read(Want {
                offset, len, sink, ..
            }) => {
                assert!(
                    len > 0 && offset + len <= image.len() as u64,
                    "a read inside the image"
                );
                reads.push((offset, len, matches!(sink, Sink::Vmo { .. })));
                if fail_read == Some(reads.len() - 1) {
                    fed = Fed::Failed(-9);
                    continue;
                }
                let bytes = &image[offset as usize..(offset + len) as usize];
                fed = match sink {
                    Sink::Vec => Fed::Vec(fv(bytes)),
                    Sink::Vmo { vmo, at } => {
                        // (written in the pieces the one-shot loader writes, so that a failure of the n-th call lands on the same write in both)
                        let mut done = 0;
                        let mut failed = 0;
                        for piece in bytes.chunks(svc::aload::COPY_PIECE) {
                            failed = env.vmo_write(vmo, at + done as u64, piece);
                            if failed != 0 {
                                break;
                            }
                            done += piece.len();
                        }
                        if failed != 0 {
                            Fed::Sink(failed)
                        } else {
                            Fed::Vmo
                        }
                    }
                };
            }
            Step::Done(h) => return (env, Ok(h), reads),
            Step::Failed(e) => {
                assert!(m.finished());
                // (after the end nothing more is done)
                assert!(matches!(m.advance(&mut env, Fed::Start), Step::Failed(_)));
                return (env, Err(e), reads);
            }
        }
    }
}

// ---- images ----

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

const PF_X: u32 = 1;
const PF_W: u32 = 2;
const PF_R: u32 = 4;

struct Seg {
    flags: u32,
    vaddr: u64,
    data: Vec<u8>,
    memsz: u64,
}

/// An ELF64: the header, the program headers (the segments, then `extra` raw ones, then the ABI note's), then the segments' bytes (each at a file offset congruent to
/// its address), then `gap` zero bytes, then the note.
fn image(
    pie: bool,
    entry: u64,
    segs: &[Seg],
    extra: &[[u8; 56]],
    note_bytes: Option<&[u8]>,
    gap: usize,
) -> Vec<u8> {
    let n = segs.len() + extra.len() + usize::from(note_bytes.is_some());
    let mut file = vec![0u8; 64 + 56 * n];
    file[..4].copy_from_slice(b"\x7fELF");
    file[4] = 2;
    file[5] = 1;
    file[6] = 1;
    file[16..18].copy_from_slice(&(if pie { 3u16 } else { 2 }).to_le_bytes());
    file[18..20].copy_from_slice(&243u16.to_le_bytes());
    file[20..24].copy_from_slice(&1u32.to_le_bytes());
    file[24..32].copy_from_slice(&entry.to_le_bytes());
    file[32..40].copy_from_slice(&64u64.to_le_bytes());
    file[52..54].copy_from_slice(&64u16.to_le_bytes());
    file[54..56].copy_from_slice(&56u16.to_le_bytes());
    file[56..58].copy_from_slice(&(n as u16).to_le_bytes());
    let mut at = 0usize;
    let mut cursor = file.len().next_multiple_of(4096);
    let mut body: Vec<(usize, &[u8])> = Vec::new();
    for s in segs {
        let off = cursor + (s.vaddr % 4096) as usize;
        let mut h = [0u8; 56];
        h[0..4].copy_from_slice(&1u32.to_le_bytes());
        h[4..8].copy_from_slice(&s.flags.to_le_bytes());
        h[8..16].copy_from_slice(&(off as u64).to_le_bytes());
        h[16..24].copy_from_slice(&s.vaddr.to_le_bytes());
        h[32..40].copy_from_slice(&(s.data.len() as u64).to_le_bytes());
        h[40..48].copy_from_slice(&s.memsz.to_le_bytes());
        h[48..56].copy_from_slice(&4096u64.to_le_bytes());
        file[64 + 56 * at..64 + 56 * (at + 1)].copy_from_slice(&h);
        at += 1;
        body.push((off, &s.data));
        cursor = (off + s.data.len()).next_multiple_of(4096);
    }
    for e in extra {
        file[64 + 56 * at..64 + 56 * (at + 1)].copy_from_slice(e);
        at += 1;
    }
    let note_off = cursor + gap;
    if let Some(nb) = note_bytes {
        let mut h = [0u8; 56];
        h[0..4].copy_from_slice(&4u32.to_le_bytes());
        h[4..8].copy_from_slice(&PF_R.to_le_bytes());
        h[8..16].copy_from_slice(&(note_off as u64).to_le_bytes());
        h[32..40].copy_from_slice(&(nb.len() as u64).to_le_bytes());
        h[40..48].copy_from_slice(&(nb.len() as u64).to_le_bytes());
        file[64 + 56 * at..64 + 56 * (at + 1)].copy_from_slice(&h);
        body.push((note_off, nb));
    }
    for (off, data) in body {
        if file.len() < off + data.len() {
            file.resize(off + data.len(), 0);
        }
        file[off..off + data.len()].copy_from_slice(data);
    }
    file
}

fn ph(kind: u32, flags: u32, offset: u64, vaddr: u64, filesz: u64, memsz: u64) -> [u8; 56] {
    let mut h = [0u8; 56];
    h[0..4].copy_from_slice(&kind.to_le_bytes());
    h[4..8].copy_from_slice(&flags.to_le_bytes());
    h[8..16].copy_from_slice(&offset.to_le_bytes());
    h[16..24].copy_from_slice(&vaddr.to_le_bytes());
    h[32..40].copy_from_slice(&filesz.to_le_bytes());
    h[40..48].copy_from_slice(&memsz.to_le_bytes());
    h
}

fn the_note() -> Vec<u8> {
    note(MAJOR, MINOR).to_vec()
}

/// An `ET_EXEC` program: text, data with bss, and a bss-only segment (no file bytes); the note after a gap.
fn exec_image(seed: u64, text: usize, data: usize, gap: usize) -> Vec<u8> {
    let mut r = Rng(seed | 1);
    image(
        false,
        0x1_0010,
        &[
            Seg {
                flags: PF_R | PF_X,
                vaddr: 0x1_0000,
                data: r.bytes(text),
                memsz: text as u64,
            },
            Seg {
                flags: PF_R | PF_W,
                vaddr: 0x10_0000 + 0x30,
                data: r.bytes(data),
                memsz: data as u64 + 0x2000,
            },
            Seg {
                flags: PF_R | PF_W,
                vaddr: 0x20_0000,
                data: Vec::new(),
                memsz: 0x5000,
            },
        ],
        &[],
        Some(&the_note()),
        gap,
    )
}

/// A static-PIE: text at 0, data at 0x2000 holding the dynamic section, `n + 1` relocations (all of them in the writable data, DL2: a read-only segment holds none)
/// and the words they patch.
fn pie_image(seed: u64, n: usize, text: usize) -> Vec<u8> {
    let mut r = Rng(seed | 1);
    let (table, nrel) = (0x100usize, n + 1);
    let words = table + 24 * nrel;
    let len = words + 8 * n + 16;
    let mut data = r.bytes(len);
    let dynamic: [(u64, u64); 4] = [
        (7, 0x2000 + table as u64),
        (8, 24 * nrel as u64),
        (9, 24),
        (0, 0),
    ];
    for (i, (t, v)) in dynamic.iter().enumerate() {
        data[i * 16..i * 16 + 8].copy_from_slice(&t.to_le_bytes());
        data[i * 16 + 8..i * 16 + 16].copy_from_slice(&v.to_le_bytes());
    }
    let mut relas: Vec<(u64, u64)> = (0..n as u64)
        .map(|i| (0x2000 + words as u64 + 8 * i, 0x40 + i * 8))
        .collect();
    relas.push((0x2000 + 0x80, 0x800));
    for (i, (off, add)) in relas.iter().enumerate() {
        let at = table + 24 * i;
        data[at..at + 8].copy_from_slice(&off.to_le_bytes());
        data[at + 8..at + 16].copy_from_slice(&3u64.to_le_bytes());
        data[at + 16..at + 24].copy_from_slice(&add.to_le_bytes());
    }
    let text = text.max(0x200);
    let mut img = image(
        true,
        0x10,
        &[
            Seg {
                flags: PF_R | PF_X,
                vaddr: 0,
                data: r.bytes(text),
                memsz: text as u64,
            },
            Seg {
                flags: PF_R | PF_W,
                vaddr: 0x2000,
                data,
                memsz: len as u64 + 0x1000,
            },
        ],
        &[ph(2, PF_R | PF_W, 0, 0x2000, 64, 64)],
        Some(&the_note()),
        0,
    );
    // the PT_DYNAMIC header (the third) is at the data segment's file offset (the second header's)
    let off = u64::from_le_bytes(img[64 + 56 + 8..64 + 56 + 16].try_into().unwrap());
    img[64 + 112 + 8..64 + 112 + 16].copy_from_slice(&off.to_le_bytes());
    img
}

/// A static-PIE like [`pie_image`] whose relocations are a packed table (`DT_RELR`, DL2): the `n` words are consecutive, so the table is an address entry and
/// bitmaps; each word holds its own addend (`0x40 + 8 i`), and one word is set apart (at data offset 0x80) so that a bitmap is followed by a second address entry.
fn pie_packed_image(seed: u64, n: usize, text: usize) -> Vec<u8> {
    let mut r = Rng(seed | 1);
    let table = 0x100usize;
    let words = table + 8 * (n / 63 + 4); // (room for the table: an address entry, one bitmap per 63 words, and the lone word's)
    let len = words + 8 * n + 16;
    let mut data = r.bytes(len);
    let mut at: Vec<u64> = vec![0x2000 + 0x80];
    at.extend((0..n as u64).map(|i| 0x2000 + words as u64 + 8 * i));
    let mut entries: Vec<u64> = Vec::new();
    let mut i = 0;
    while i < at.len() {
        entries.push(at[i]);
        let mut next = at[i] + 8;
        i += 1;
        loop {
            let mut bits = 0u64;
            let mut j = i;
            while j < at.len() && at[j] < next + 63 * 8 {
                bits |= 1 << (1 + (at[j] - next) / 8);
                j += 1;
            }
            if j == i {
                break;
            }
            entries.push(bits | 1);
            next += 63 * 8;
            i = j;
        }
    }
    assert!(
        table + 8 * entries.len() <= words,
        "the table fits before the words"
    );
    let dynamic: [(u64, u64); 4] = [
        (36, 0x2000 + table as u64),
        (35, 8 * entries.len() as u64),
        (37, 8),
        (0, 0),
    ];
    for (k, (t, v)) in dynamic.iter().enumerate() {
        data[k * 16..k * 16 + 8].copy_from_slice(&t.to_le_bytes());
        data[k * 16 + 8..k * 16 + 16].copy_from_slice(&v.to_le_bytes());
    }
    for (k, e) in entries.iter().enumerate() {
        data[table + 8 * k..table + 8 * k + 8].copy_from_slice(&e.to_le_bytes());
    }
    for (k, w) in at.iter().enumerate() {
        let o = (*w - 0x2000) as usize;
        data[o..o + 8].copy_from_slice(&(0x40 + 8 * k as u64).to_le_bytes());
    }
    let text = text.max(0x200);
    let mut img = image(
        true,
        0x10,
        &[
            Seg {
                flags: PF_R | PF_X,
                vaddr: 0,
                data: r.bytes(text),
                memsz: text as u64,
            },
            Seg {
                flags: PF_R | PF_W,
                vaddr: 0x2000,
                data,
                memsz: len as u64 + 0x1000,
            },
        ],
        &[ph(2, PF_R | PF_W, 0, 0x2000, 64, 64)],
        Some(&the_note()),
        0,
    );
    let off = u64::from_le_bytes(img[64 + 56 + 8..64 + 56 + 16].try_into().unwrap());
    img[64 + 112 + 8..64 + 112 + 16].copy_from_slice(&off.to_le_bytes());
    img
}

/// DL2's layout: read-only data, text, a RELRO segment (the dynamic section, the relocations and four words they patch) and data with bss.
fn dl2_image(seed: u64, text: usize) -> Vec<u8> {
    let mut r = Rng(seed | 1);
    let (table, n) = (0x100usize, 4usize);
    let words = table + 24 * n;
    let len = words + 8 * n;
    let mut relro = r.bytes(len);
    let dynamic: [(u64, u64); 4] = [
        (7, 0x4000 + table as u64),
        (8, 24 * n as u64),
        (9, 24),
        (0, 0),
    ];
    for (i, (t, v)) in dynamic.iter().enumerate() {
        relro[i * 16..i * 16 + 8].copy_from_slice(&t.to_le_bytes());
        relro[i * 16 + 8..i * 16 + 16].copy_from_slice(&v.to_le_bytes());
    }
    for i in 0..n {
        let at = table + 24 * i;
        relro[at..at + 8].copy_from_slice(&(0x4000 + (words + 8 * i) as u64).to_le_bytes());
        relro[at + 8..at + 16].copy_from_slice(&3u64.to_le_bytes());
        relro[at + 16..at + 24].copy_from_slice(&(0x2000 + 8 * i as u64).to_le_bytes());
    }
    let seg = |flags, vaddr, data: Vec<u8>, more| Seg {
        flags,
        vaddr,
        memsz: data.len() as u64 + more,
        data,
    };
    let mut img = image(
        true,
        0x2000,
        &[
            seg(PF_R, 0, r.bytes(0x300), 0),
            seg(PF_R | PF_X, 0x2000, r.bytes(text), 0),
            seg(PF_R | PF_W, 0x4000, relro, 0),
            seg(PF_R | PF_W, 0x6000, r.bytes(0x80), 0x2000),
        ],
        &[
            ph(2, PF_R | PF_W, 0, 0x4000, 64, 64),
            ph(0x6474_e552, PF_R, 0, 0x4000, len as u64, len as u64),
        ],
        Some(&the_note()),
        0,
    );
    // PT_DYNAMIC (the fifth header) is at the RELRO segment's file offset (the third header's)
    let off = u64::from_le_bytes(img[64 + 56 * 2 + 8..64 + 56 * 2 + 16].try_into().unwrap());
    img[64 + 56 * 4 + 8..64 + 56 * 4 + 16].copy_from_slice(&off.to_le_bytes());
    img
}

fn corpus() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("exec, small", exec_image(1, 0x800, 0x300, 0)),
        (
            "exec, multi-piece segments",
            exec_image(2, 70_000, 40_000, 0),
        ),
        (
            "exec, the note far from the header",
            exec_image(3, 0x1000, 0x400, 100_000),
        ),
        (
            "exec, the note a megabyte away",
            exec_image(4, 0x1000, 0x400, 1_200_000),
        ),
        ("pie, DL2's layout", dl2_image(11, 0x1800)),
        ("pie, two relocations", pie_image(5, 1, 0x800)),
        (
            "pie, a table of 3,000 relocations",
            pie_image(6, 3_000, 0x800),
        ),
        (
            "pie, a table over the window's growth",
            pie_image(7, 30_000, 0x800),
        ),
        ("pie, a packed table", pie_packed_image(8, 200, 0x800)),
        (
            "pie, a packed table of 3,000 words",
            pie_packed_image(9, 3_000, 0x800),
        ),
        (
            "pie, a packed table over the window's growth",
            pie_packed_image(10, 30_000, 0x800),
        ),
    ]
}

fn key_of(env: &Fake, r: Result<u64, SpawnError>) -> Outcome {
    outcome(env, r)
}

// ---- the tests ----

#[test]
fn the_machine_yields_what_the_one_shot_loader_yields_for_every_image() {
    for (name, img) in corpus() {
        let (e1, r1) = one_shot(&img, None);
        assert!(r1.is_ok(), "{name}: the one-shot loader accepts it: {r1:?}");
        let (e2, r2, reads) = machine(&img, None, None, None);
        assert!(r2.is_ok(), "{name}: the machine accepts it: {r2:?}");
        let (o1, o2) = (key_of(&e1, r1), key_of(&e2, r2));
        assert!(!o1.mappings.is_empty() && o1.started.is_some(), "{name}");
        assert_eq!(
            o1, o2,
            "{name}: the same mappings, protections, entry, stack and message"
        );
        // (one read at a time: each is a header window or a segment's bytes, in order)
        assert!(
            reads.iter().any(|r| r.2),
            "{name}: the segments' bytes are read into VMOs"
        );
        assert!(
            reads.iter().filter(|r| !r.2).count() >= 1,
            "{name}: the header is read into a Vec"
        );
        let firsts: Vec<u64> = reads.iter().filter(|r| r.2).map(|r| r.0).collect();
        assert!(
            firsts.windows(2).all(|w| w[0] < w[1]),
            "{name}: the segments in order"
        );
        // the message moved the startup handles, and nothing else is open but the process
        assert_eq!(
            e2.open.len(),
            1,
            "{name}: only the process handle is ours: {:?}",
            e2.open
        );
        assert_eq!(e1.open.len(), 1, "{name}");
        // the machine read no more than the pieces: a small image's header is one read
        if name == "exec, small" {
            assert_eq!(
                reads.iter().filter(|r| !r.2).count(),
                1,
                "one read for the header, the headers and the note"
            );
        }
    }
}

#[test]
fn a_long_table_is_read_in_growing_windows() {
    let img = pie_image(7, 30_000, 0x800);
    let (_, r, reads) = machine(&img, None, None, None);
    assert!(r.is_ok());
    let vec_reads: Vec<u64> = reads.iter().filter(|r| !r.2).map(|r| r.1).collect();
    assert!(vec_reads.len() >= 3, "{vec_reads:?}");
    assert!(vec_reads.iter().all(|&l| l <= 1 << 20), "{vec_reads:?}");
    assert!(
        vec_reads.windows(2).any(|w| w[1] > w[0]),
        "the window grows as the misses go on: {vec_reads:?}"
    );
    // (a table of 720 KiB is read in a handful of pieces, not one per 16 KiB)
    assert!(vec_reads.len() <= 12, "{vec_reads:?}");
}

/// Bad images: the refusal is the one-shot loader's, with the same error, and nothing is left made.
#[test]
fn a_bad_image_fails_with_the_same_error_as_the_one_shot_loader() {
    let good = exec_image(11, 0x800, 0x300, 0);
    let pie = pie_image(12, 4, 0x800);
    let mut bad: Vec<(String, Vec<u8>)> = Vec::new();
    for (name, f) in [
        ("magic", (0usize, 0x00u8)),
        ("class", (4, 1)),
        ("endian", (5, 2)),
        ("type", (16, 9)),
        ("machine", (18, 0)),
        ("version", (20, 7)),
        ("phentsize", (54, 8)),
        ("phnum zero", (56, 0)),
    ] {
        let mut b = good.clone();
        b[f.0] = f.1;
        bad.push((name.to_string(), b));
    }
    bad.push(("empty".into(), Vec::new()));
    bad.push(("short header".into(), good[..40].to_vec()));
    bad.push(("table cut".into(), good[..64 + 56].to_vec()));
    bad.push((
        "a segment outside the file".into(),
        good[..good.len() - 400].to_vec(),
    ));
    // no note, a note for another ABI
    let mut r = Rng(5);
    let no_note = image(
        false,
        0x1_0010,
        &[Seg {
            flags: PF_R | PF_X,
            vaddr: 0x1_0000,
            data: r.bytes(0x400),
            memsz: 0x400,
        }],
        &[],
        None,
        0,
    );
    bad.push(("no note".into(), no_note));
    let other = image(
        false,
        0x1_0010,
        &[Seg {
            flags: PF_R | PF_X,
            vaddr: 0x1_0000,
            data: r.bytes(0x400),
            memsz: 0x400,
        }],
        &[],
        Some(&note(MAJOR + 1, 0)),
        0,
    );
    bad.push(("another major".into(), other));
    let newer = image(
        false,
        0x1_0010,
        &[Seg {
            flags: PF_R | PF_X,
            vaddr: 0x1_0000,
            data: r.bytes(0x400),
            memsz: 0x400,
        }],
        &[],
        Some(&note(MAJOR, MINOR + 1)),
        0,
    );
    bad.push(("a newer minor".into(), newer));
    // a write+exec segment, an interpreter, a dynamic section in a fixed image
    let wx = image(
        false,
        0x1_0010,
        &[Seg {
            flags: PF_R | PF_X | PF_W,
            vaddr: 0x1_0000,
            data: r.bytes(0x400),
            memsz: 0x400,
        }],
        &[],
        Some(&the_note()),
        0,
    );
    bad.push(("write and execute".into(), wx));
    let interp = image(
        false,
        0x1_0010,
        &[Seg {
            flags: PF_R | PF_X,
            vaddr: 0x1_0000,
            data: r.bytes(0x400),
            memsz: 0x400,
        }],
        &[ph(3, PF_R, 0, 0, 0, 0)],
        Some(&the_note()),
        0,
    );
    bad.push(("an interpreter".into(), interp));
    // a relocation table that is not RELATIVE
    let mut badrel = pie.clone();
    let off = u64::from_le_bytes(badrel[64 + 56 + 8..64 + 56 + 16].try_into().unwrap()) as usize;
    badrel[off + 0x100 + 8] = 9;
    bad.push(("a symbol relocation".into(), badrel));
    // seeded single and double byte flips of the headers and of the tables
    for seed in 1..=300u64 {
        let mut r = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let base = if seed % 2 == 0 { &good } else { &pie };
        let mut b = base.clone();
        for _ in 0..1 + seed % 3 {
            let i = (r.next() % 400) as usize;
            b[i] ^= 1 << (r.next() % 8);
        }
        bad.push((format!("flip {seed}"), b));
    }
    let mut refused = 0;
    for (name, img) in &bad {
        let (e1, r1) = one_shot(img, None);
        let (e2, r2, _) = machine(img, None, None, None);
        assert_eq!(r1.map(|_| ()), r2.map(|_| ()), "{name}: the same verdict");
        if let (Err(a), Err(b)) = (r1, r2) {
            assert_eq!(a, b, "{name}");
            refused += 1;
            assert!(
                e1.is_clean(),
                "{name}: the one-shot loader left something: {:?}",
                e1.open
            );
            assert!(
                e2.is_clean(),
                "{name}: the machine left something: {:?} {:?}",
                e2.open,
                e2.procs.keys()
            );
        } else {
            assert_eq!(key_of(&e1, r1), key_of(&e2, r2), "{name}: accepted alike");
        }
    }
    assert!(refused > 150, "the corpus of refusals is real: {refused}");
}

#[test]
fn a_failure_of_any_read_ends_the_load_with_nothing_left() {
    for (name, img) in corpus() {
        let (_, r, reads) = machine(&img, None, None, None);
        assert!(r.is_ok());
        for k in 0..reads.len() {
            let (env, r, _) = machine(&img, None, Some(k), None);
            assert_eq!(r, Err(SpawnError::BadElf), "{name}: read {k} failed");
            assert!(
                env.is_clean(),
                "{name}: read {k}: left {:?} {:?}",
                env.open,
                env.procs.keys()
            );
            assert!(
                env.sent.is_none() && env.started.is_none(),
                "{name}: nothing was started"
            );
        }
    }
}

#[test]
fn an_abort_at_any_step_leaves_nothing() {
    for (name, img) in corpus() {
        let (_, r, reads) = machine(&img, None, None, None);
        assert!(r.is_ok());
        // (every step: the start, each read, up to the one that completes)
        for k in 0..=reads.len() {
            let (env, _, _) = machine(&img, None, None, Some(k));
            assert!(
                env.is_clean(),
                "{name}: abort after {k} steps: left {:?} {:?} {:?}",
                env.open,
                env.procs.keys(),
                env.vmos.keys()
            );
        }
    }
}

/// A call of the kernel that fails, at each point in turn: the machine and the one-shot loader fail with the same error, and neither leaves anything.
#[test]
fn a_failure_of_any_call_ends_both_loaders_alike_with_nothing_left() {
    for (name, img) in corpus().into_iter().take(5) {
        let (e0, r0) = one_shot(&img, None);
        assert!(r0.is_ok());
        let total = e0.calls;
        assert!(total > 10, "{name}: {total} fallible calls");
        for k in 0..total {
            let (e1, r1) = one_shot(&img, Some(k));
            let (e2, r2, _) = machine(&img, Some(k), None, None);
            assert_eq!(r1.map(|_| ()), r2.map(|_| ()), "{name}: call {k}");
            assert!(r1.is_err(), "{name}: call {k} fails the spawn");
            assert!(
                e1.is_clean(),
                "{name}: call {k}: the one-shot loader left {:?} {:?}",
                e1.open,
                e1.procs.keys()
            );
            assert!(
                e2.is_clean(),
                "{name}: call {k}: the machine left {:?} {:?}",
                e2.open,
                e2.procs.keys()
            );
        }
    }
}

/// SGN6: a program that cannot be bound to the process server is not started, and nothing of it is left.
#[test]
fn a_refused_start_gate_starts_nothing_and_leaves_nothing() {
    let img = exec_image(22, 0x800, 0x100, 0);
    let mut env = Fake::new();
    env.refuse_start = -13;
    let hs = with_handles(&mut env);
    let r = spawn_sync(&mut env, &img[..], STARTUP, &hs, 7);
    assert_eq!(r, Err(SpawnError::Sys(-13)));
    assert!(env.started.is_none() && env.sent.is_none());
    assert!(env.is_clean());
}

/// A program that a signal ended between its binding and its start was started: its caller is handed the process, and finds it ended.
/// A process that would not start for any other reason is still a failed start.
#[test]
fn a_program_a_signal_ended_before_it_ran_was_started() {
    let img = exec_image(22, 0x800, 0x100, 0);
    for ender in [true, false] {
        let mut env = Fake::new();
        (env.cannot_start, env.ender) = (true, ender);
        let hs = with_handles(&mut env);
        let r = spawn_sync(&mut env, &img[..], STARTUP, &hs, 7);
        assert!(env.started.is_none());
        match r {
            Ok(p) => {
                assert!(ender);
                assert!(env.killed.is_empty());
                env.close(p);
            }
            Err(e) => {
                assert!(!ender);
                assert_eq!(e, SpawnError::Sys(abi::status::Status::BadState.code()));
            }
        }
        assert!(env.is_clean());
    }
}

#[test]
fn a_process_limit_is_the_limit_not_a_sys_error() {
    let img = exec_image(21, 0x800, 0x100, 0);
    for machine_driver in [false, true] {
        let mut env = Fake::new();
        env.quota = true;
        let hs = with_handles(&mut env);
        let r = if machine_driver {
            let mut m = Machine::new(img.len() as u64, 7, fv(STARTUP), fv(&hs));
            let mut fed = Fed::Start;
            loop {
                match m.advance(&mut env, fed) {
                    Step::Read(w) => {
                        let bytes = img[w.offset as usize..(w.offset + w.len) as usize].to_vec();
                        fed = Fed::Vec(fv(&bytes));
                    }
                    Step::Done(h) => break Ok(h),
                    Step::Failed(e) => break Err(e),
                }
            }
        } else {
            spawn_sync(&mut env, &img[..], STARTUP, &hs, 7)
        };
        assert_eq!(
            r,
            Err(SpawnError::ProcessLimit),
            "machine: {machine_driver}"
        );
        assert!(env.is_clean());
    }
}

#[test]
fn the_resident_source_refuses_what_it_has_not_and_says_where() {
    use svc::aload::Resident;
    let r = Resident::new(100);
    let mut b = [0u8; 4];
    assert!(!r.read(10, &mut b));
    assert_eq!(r.take_missing(), Some(10));
    assert_eq!(r.take_missing(), None);
    assert!(!r.read(98, &mut b), "past the end is a refusal and no hole");
    assert_eq!(r.take_missing(), None);
    assert_eq!(Source::len(&r), 100);
}

/// A hostile image: a note segment the size of the file, filled with empty notes (each well formed), would have the machine hold and re-walk the whole image. The
/// header region it holds is bounded: the load is `TooBig` after at most `MAX_RESIDENT` bytes read, in a handful of reads, and leaves nothing.
#[test]
fn a_header_region_the_size_of_the_image_is_too_big_after_a_bounded_read() {
    let mut r = Rng(9);
    let img = image(
        false,
        0x1_0010,
        &[Seg {
            flags: PF_R | PF_X,
            vaddr: 0x1_0000,
            data: r.bytes(0x400),
            memsz: 0x400,
        }],
        &[],
        Some(&vec![0u8; 40 << 20]),
        0,
    );
    let (env, res, reads) = machine(&img, None, None, None);
    assert_eq!(res, Err(SpawnError::TooBig));
    let total: u64 = reads.iter().map(|r| r.1).sum();
    assert!(total <= svc::aload::MAX_RESIDENT, "{total} bytes read");
    assert!(reads.len() <= 20, "{} reads", reads.len());
    assert!(env.is_clean());
}

// ---- DL4: text and plain read-only data mapped from the image's own memory ----

const IMAGE_VMO: u64 = 999;

/// `bytes` as memory nobody can write, `at` bytes into a VMO.
struct Sealed<'a> {
    bytes: &'a [u8],
    exec: bool,
}

const AT: u64 = 3 * 4096;

impl Source for Sealed<'_> {
    fn len(&self) -> u64 {
        self.bytes.len() as u64
    }
    fn read(&self, offset: u64, buf: &mut [u8]) -> bool {
        Source::read(self.bytes, offset, buf)
    }
    fn backing(&self) -> Option<Backing> {
        Some(Backing {
            vmo: IMAGE_VMO,
            at: AT,
            exec: self.exec,
            held: false,
        })
    }
}

fn from_memory(
    image: &[u8],
    exec: bool,
    fail_at: Option<usize>,
) -> (Fake, Result<u64, SpawnError>) {
    let mut env = Fake::new();
    // (what is around the image in the VMO is not zero: a mapping that reached outside it would show)
    env.memory = vec![0xa5; AT as usize];
    env.memory.extend_from_slice(image);
    env.memory.resize(env.memory.len() + 8192, 0xa5);
    let hs = with_handles(&mut env);
    env.fail_at = fail_at;
    let src = Sealed { bytes: image, exec };
    let r = spawn_sync(&mut env, &src, STARTUP, &hs, 7);
    (env, r)
}

#[test]
fn every_image_of_the_corpus_is_the_same_program_mapped_or_copied() {
    for (name, img) in corpus() {
        let parsed = elf::parse_source(img.as_slice()).unwrap();
        // (what may be shared: every segment with no write of its own and all its bytes in the file)
        let want = parsed
            .segments
            .iter()
            .filter(|s| !s.perms.write && s.memsz == s.filesz)
            .count();
        assert!(want > 0, "{name}: the corpus has text");
        let (e1, r1) = one_shot(&img, None);
        for exec in [true, false] {
            let (e2, r2) = from_memory(&img, exec, None);
            let (a, b) = (outcome(&e1, r1), outcome(&e2, r2));
            assert_eq!((a.result, a.started), (b.result, b.started), "{name}");
            let shared = parsed
                .segments
                .iter()
                .filter(|s| !s.perms.write && s.memsz == s.filesz && (exec || !s.perms.exec))
                .count();
            assert_eq!(e2.shared, shared, "{name}, exec {exec}");
            assert_eq!(a.mappings.len(), b.mappings.len(), "{name}");
            for (i, (x, y)) in a.mappings.iter().zip(&b.mappings).enumerate() {
                assert_eq!((x.addr, x.len, x.flags), (y.addr, y.len, y.flags), "{name}");
                // (the copy's bytes, where the segment has bytes: after them in the last page a mapping shows the file's next ones, a copy zeros; the
                // mappings are the segments in order and then the stack)
                let end = parsed
                    .segments
                    .get(i)
                    .map_or(x.bytes.len(), |s| (s.vaddr % 4096 + s.filesz) as usize);
                let end = end.min(x.bytes.len());
                assert_eq!(x.bytes[..end], y.bytes[..end], "{name} at {:#x}", x.addr);
                assert!(
                    y.flags & 2 == 0 || y.bytes == x.bytes,
                    "{name}: what can be written is a copy"
                );
                // (never a byte from outside the image)
                assert!(
                    !y.bytes.windows(64).any(|w| w.iter().all(|&c| c == 0xa5)),
                    "{name} at {:#x}",
                    y.addr
                );
            }
        }
    }
}

#[test]
fn what_a_mapping_would_show_of_another_file_is_copied() {
    let img = exec_image(1, 0x800, 0x300, 0);
    let parsed = elf::parse_source(img.as_slice()).unwrap();
    let text = parsed.segments[0];
    let memory = Backing {
        vmo: IMAGE_VMO,
        at: AT,
        exec: true,
        held: false,
    };
    let end = (text.offset + text.filesz).next_multiple_of(4096);
    assert_eq!(
        svc::aload::shared_at(&parsed, &text, memory, end),
        Some(AT + text.offset)
    );
    // the image ends inside the segment's last page: the rest of that page is some other file's
    assert_eq!(svc::aload::shared_at(&parsed, &text, memory, end - 1), None);
    // an image that does not start a page
    let odd = Backing {
        at: AT + 8,
        ..memory
    };
    assert_eq!(svc::aload::shared_at(&parsed, &text, odd, end), None);
    // data, and bytes the loader has to zero
    assert_eq!(
        svc::aload::shared_at(&parsed, &parsed.segments[1], memory, 1 << 30),
        None
    );
    let mut bss = text;
    bss.memsz += 1;
    assert_eq!(svc::aload::shared_at(&parsed, &bss, memory, 1 << 30), None);
}

#[test]
fn a_failure_of_any_call_leaves_nothing_when_text_is_mapped() {
    for (name, img) in corpus().into_iter().take(5) {
        let (e0, r0) = from_memory(&img, true, None);
        assert!(r0.is_ok() && e0.shared > 0);
        for k in 0..e0.calls {
            let (e, r) = from_memory(&img, true, Some(k));
            assert!(r.is_err(), "{name}: call {k}");
            assert!(e.is_clean(), "{name}: call {k}: {:?}", e.open);
        }
    }
}

/// DL4: which segments of a program share the image's memory, which are copied, and which end read-only.
#[test]
fn the_plan_of_dl2s_layout() {
    let img = dl2_image(21, 0x1800);
    let parsed = elf::parse_source(img.as_slice()).unwrap();
    let plans = |backing: Option<Backing>, len: u64| -> Vec<(bool, bool, bool)> {
        let backing = svc::aload::usable(&parsed, backing, len);
        parsed
            .segments
            .iter()
            .map(|s| {
                let p = svc::aload::segment_plan(&parsed, s, backing, len);
                (p.from.is_some(), p.write, p.exec)
            })
            .collect()
    };
    let whole = img.len().next_multiple_of(4096) as u64;
    for held in [false, true] {
        let b = Backing {
            vmo: IMAGE_VMO,
            at: AT,
            exec: true,
            held,
        };
        assert_eq!(
            plans(Some(b), whole),
            [
                (true, false, false),
                (true, false, true),
                (false, false, false),
                (false, true, false)
            ],
            "held {held}"
        );
    }
    assert_eq!(
        plans(None, whole),
        [
            (false, false, false),
            (false, false, true),
            (false, false, false),
            (false, true, false)
        ]
    );
    // a File keeps its bytes only while something maps them to execute: with no text mapped from it, nothing is
    let text = parsed.segments[1];
    let short = text.offset + text.filesz;
    let held = Backing {
        vmo: IMAGE_VMO,
        at: AT,
        exec: true,
        held: true,
    };
    assert!(plans(Some(held), short).iter().all(|p| !p.0), "held");
    let sealed = Backing {
        held: false,
        ..held
    };
    assert!(plans(Some(sealed), short)[0].0, "sealed memory");
}

/// DL4 item 3: a segment that is neither written nor run is mapped from a handle that cannot write (RELRO among them); what is written keeps its handle.
#[test]
fn what_ends_read_only_cannot_be_made_writable() {
    for (name, img) in corpus() {
        for (env, r) in [one_shot(&img, None), {
            let (e, r, _) = machine(&img, None, None, None);
            (e, r)
        }] {
            let o = outcome(&env, r);
            assert!(o.result.is_ok(), "{name}");
            for m in &o.mappings {
                let read_only = m.flags & 7 == 1;
                if read_only {
                    assert!(!m.can_write, "{name}: {:#x} could be made writable", m.addr);
                }
            }
        }
    }
}

/// DL4: a load that waits for its image, given the memory it can be mapped from, maps what the one-shot loader maps and reads nothing of a shared
/// segment into a VMO.
#[test]
fn the_machine_maps_what_can_be_shared_and_reads_none_of_it() {
    for (name, img) in corpus() {
        let parsed = elf::parse_source(img.as_slice()).unwrap();
        let (e1, r1) = from_memory(&img, true, None);
        let want = outcome(&e1, r1);
        for held in [false, true] {
            let b = backing(true, held);
            let (env, r2, reads) = backed_machine(&img, b, None);
            assert_eq!(env.shared, e1.shared, "{name}, held {held}");
            assert!(env.shared > 0, "{name}");
            assert_eq!(want, outcome(&env, r2), "{name}, held {held}");
            for s in &parsed.segments {
                if svc::aload::segment_plan(&parsed, s, Some(b), img.len() as u64)
                    .from
                    .is_some()
                {
                    assert!(
                        !reads.iter().any(|x| x.2 && x.0 == s.offset),
                        "{name}: a shared segment was read"
                    );
                }
            }
        }
    }
}

/// DL4: nothing of a held File is mapped, its read-only data included, if its text cannot be (here: no EXECUTE), by the machine as by the plan; of
/// sealed memory the read-only data still is.
#[test]
fn the_machine_copies_all_of_a_held_file_whose_text_it_cannot_map() {
    let img = dl2_image(31, 0x1800);
    let (sealed, r, _) = backed_machine(&img, backing(false, false), None);
    assert!(r.is_ok() && sealed.shared > 0);
    let (held, r, _) = backed_machine(&img, backing(false, true), None);
    assert!(r.is_ok());
    assert_eq!(held.shared, 0);
}

#[test]
fn a_failure_of_any_call_of_a_machine_that_maps_leaves_nothing() {
    for (name, img) in corpus().into_iter().take(5) {
        let (e0, r0, _) = backed_machine(&img, backing(true, true), None);
        assert!(r0.is_ok() && e0.shared > 0);
        for k in 0..e0.calls {
            let (e, r, _) = backed_machine(&img, backing(true, true), Some(k));
            assert!(r.is_err(), "{name}: call {k}");
            assert!(e.is_clean(), "{name}: call {k}: {:?}", e.open);
        }
    }
}

fn backing(exec: bool, held: bool) -> Backing {
    Backing {
        vmo: IMAGE_VMO,
        at: AT,
        exec,
        held,
    }
}

/// [`machine`] for an image that `b` may be mapped from.
fn backed_machine(
    img: &[u8],
    b: Backing,
    fail_at: Option<usize>,
) -> (Fake, Result<u64, SpawnError>, Reads) {
    let mut env = Fake::new();
    env.memory = vec![0xa5; AT as usize];
    env.memory.extend_from_slice(img);
    env.memory.resize(env.memory.len() + 8192, 0xa5);
    let hs = with_handles(&mut env);
    env.fail_at = fail_at;
    let m = Machine::new(img.len() as u64, 7, fv(STARTUP), fv(&hs)).backed(Some(b));
    drive(env, m, img, None, None)
}

// ---- a program with an interpreter (DL1, slice 1B) ----

/// A dynamic program: a static-PIE's shape with a `PT_INTERP` naming `interp` (with its NUL, in the text) and **no ABI note** (the ABI-note rule: the
/// interpreter's is the one checked).
fn dynamic_image(interp: &[u8]) -> Vec<u8> {
    let mut text = interp.to_vec();
    text.push(0);
    text.resize(0x400, 0x13);
    let n = interp.len() as u64 + 1;
    let mut img = image(
        true,
        0x10,
        &[Seg {
            flags: PF_R | PF_X,
            vaddr: 0,
            memsz: text.len() as u64,
            data: text,
        }],
        &[ph(3, PF_R, 0, 0, n, n)],
        None,
        0,
    );
    let off: [u8; 8] = img[64 + 8..64 + 16].try_into().unwrap();
    img[64 + 56 + 8..64 + 56 + 16].copy_from_slice(&off);
    img
}

/// The startup message of a program given one directory and nothing else, and its handle.
fn real_startup(env: &mut Fake, roles: &[Role]) -> (Vec<u8>, Vec<u64>) {
    let mut st = Startup::of(&[b"prog", b"arg"], &[]).unwrap();
    let mut hs = Vec::new();
    for (i, &r) in roles.iter().enumerate() {
        st.push_role(r, i as u32).unwrap();
        hs.push(env.handle("startup"));
    }
    (st.encode_inline().unwrap().to_vec(), hs)
}

struct Dyn {
    env: Fake,
    result: Result<u64, SpawnError>,
    given: Vec<u64>,
}

/// Spawn the dynamic program `program` with both drivers' choice (`machine`), `set` preparing the fake.
fn spawn_dynamic(program: &[u8], machine: bool, roles: &[Role], set: impl Fn(&mut Fake)) -> Dyn {
    let mut env = Fake::new();
    env.interp = Some(exec_or_pie_interpreter());
    env.has_service = true;
    set(&mut env);
    let (startup, given) = real_startup(&mut env, roles);
    let origin = Origin {
        vmo: PROGRAM_VMO,
        offset: 0x3000,
        len: program.len() as u64,
    };
    let result = if machine {
        let m =
            Machine::new(program.len() as u64, 7, fv(&startup), fv(&given)).program(Some(origin));
        drive_dynamic(&mut env, m, program)
    } else {
        spawn_sync(
            &mut env,
            &Program {
                bytes: program,
                origin: Some(origin),
            },
            &startup,
            &given,
            7,
        )
    };
    Dyn { env, result, given }
}

fn exec_or_pie_interpreter() -> Vec<u8> {
    pie_image(77, 3, 0x800)
}

fn drive_dynamic(env: &mut Fake, mut m: Machine, program: &[u8]) -> Result<u64, SpawnError> {
    let interp = env.interp.clone().unwrap_or_default();
    let mut fed = Fed::Start;
    loop {
        match m.advance(env, fed) {
            Step::Read(w) => {
                let from = match w.of {
                    Of::Program => program,
                    Of::Interpreter => &interp[..],
                };
                let bytes = &from[w.offset as usize..(w.offset + w.len) as usize];
                fed = match w.sink {
                    Sink::Vec => Fed::Vec(fv(bytes)),
                    Sink::Vmo { vmo, at } => match env.vmo_write(vmo, at, bytes) {
                        0 => Fed::Vmo,
                        s => Fed::Sink(s),
                    },
                };
            }
            Step::Done(h) => return Ok(h),
            Step::Failed(e) => return Err(e),
        }
    }
}

#[test]
fn a_program_with_an_interpreter_starts_the_interpreter_with_two_more_roles() {
    let program = dynamic_image(b"libos.so");
    // (what starting the interpreter alone maps: the dynamic program's start maps exactly that)
    let (alone, r) = one_shot(&exec_or_pie_interpreter(), None);
    let alone = outcome(&alone, r);
    for machine in [false, true] {
        let d = spawn_dynamic(&program, machine, &[Role::ServiceFs], |_| {});
        let o = outcome(&d.env, d.result);
        assert_eq!(o.result, Ok(()), "machine {machine}");
        assert_eq!(o.mappings, alone.mappings, "machine {machine}");
        assert_eq!(o.started, alone.started, "machine {machine}");
        let (bytes, moved) = o.sent.unwrap();
        let st = Startup::decode(&bytes, moved.len()).unwrap();
        assert_eq!(st.args.len(), 2, "the program's arguments are as they were");
        let at = |r| moved[st.handle_of(r).unwrap() as usize];
        assert_eq!(at(Role::ServiceFs), d.given[0]);
        assert_eq!(
            d.env.views,
            vec![(at(Role::ProgramImage), 0x3000, program.len() as u64)]
        );
        assert_eq!(d.env.services, vec![at(Role::LoaderService)]);
        assert_eq!(d.env.service_jobs, vec![7], "the program's job pays");
        assert_eq!(moved.len(), 3, "machine {machine}");
        assert_eq!(
            d.env.open.len(),
            1,
            "only the process is ours: {:?}",
            d.env.open
        );
    }
}

#[test]
fn a_loader_service_the_message_names_is_kept_and_none_is_none() {
    let program = dynamic_image(b"libos.so");
    for machine in [false, true] {
        // the asker named one (a sandbox): it is the one the program is given
        let d = spawn_dynamic(&program, machine, &[Role::LoaderService], |_| {});
        let (bytes, moved) = d.env.sent.clone().unwrap();
        let st = Startup::decode(&bytes, moved.len()).unwrap();
        assert_eq!(
            moved[st.handle_of(Role::LoaderService).unwrap() as usize],
            d.given[0]
        );
        assert!(d.env.services.is_empty() && moved.len() == 2);
        // a spawner with no service gives none
        let d = spawn_dynamic(&program, machine, &[], |e| e.has_service = false);
        let (bytes, moved) = d.env.sent.clone().unwrap();
        let st = Startup::decode(&bytes, moved.len()).unwrap();
        assert!(st.handle_of(Role::LoaderService).is_none());
        assert!(st.handle_of(Role::ProgramImage).is_some() && moved.len() == 1);
    }
}

#[test]
fn an_unknown_interpreter_is_refused() {
    for machine in [false, true] {
        for other in [&b"ld.so"[..], b"/lib/libos.so", b"libos.s", b"libos.so.1"] {
            let d = spawn_dynamic(&dynamic_image(other), machine, &[Role::ServiceFs], |_| {});
            assert_eq!(d.result, Err(SpawnError::BadElf), "{other:?}");
            assert!(
                d.env.is_clean() && d.env.views.is_empty(),
                "{other:?}: {:?}",
                d.env.open
            );
        }
    }
}

#[test]
fn a_dynamic_program_that_cannot_be_started_leaves_nothing() {
    let program = dynamic_image(b"libos.so");
    for machine in [false, true] {
        // a spawner that holds no interpreter
        let d = spawn_dynamic(&program, machine, &[Role::ServiceFs], |e| e.interp = None);
        assert_eq!(d.result, Err(SpawnError::BadElf));
        assert!(d.env.is_clean(), "{:?}", d.env.open);
        // the program's handle is the spawner's to give, never the asker's
        let d = spawn_dynamic(&program, machine, &[Role::ProgramImage], |_| {});
        assert_eq!(d.result, Err(SpawnError::BadElf));
        assert!(d.env.is_clean(), "{:?}", d.env.open);
        // the ABI note is the interpreter's
        let d = spawn_dynamic(&program, machine, &[], |e| e.abi = Some((MAJOR + 1, 0)));
        assert_eq!(d.result, Err(SpawnError::AbiMismatch));
        assert!(d.env.is_clean(), "{:?}", d.env.open);
        // every call that can fail, failed
        let calls = spawn_dynamic(&program, machine, &[Role::ServiceFs], |_| {})
            .env
            .calls;
        for k in 0..calls {
            let d = spawn_dynamic(&program, machine, &[Role::ServiceFs], |e| {
                e.fail_at = Some(k)
            });
            let no_memory = abi::status::Status::NoMemory.code();
            // (`TooBig`: a reservation that cannot be given back, as `place` says it)
            assert!(
                d.result == Err(SpawnError::Sys(FAIL))
                    || d.result == Err(SpawnError::Sys(no_memory))
                    || d.result == Err(SpawnError::TooBig),
                "machine {machine}, call {k}: {:?}",
                d.result
            );
            assert!(
                d.env.is_clean(),
                "machine {machine}, call {k}: {:?}",
                d.env.open
            );
        }
    }
    // a program read from memory alone has no handle to give
    let mut env = Fake::new();
    env.interp = Some(exec_or_pie_interpreter());
    let (startup, hs) = real_startup(&mut env, &[]);
    let r = spawn_sync(&mut env, program.as_slice(), &startup, &hs, 7);
    assert_eq!(r, Err(SpawnError::BadElf));
    assert!(env.is_clean());
}

/// DL8: a trusted image's start by a spawner that holds no interpreter takes the one beside the program; the one held comes first; a client's image
/// ([`Machine`]) is never a source of one; and a look that is refused is that refusal, with nothing left.
#[test]
fn a_one_shot_start_takes_the_interpreter_beside_the_program() {
    let program = dynamic_image(b"libos.so");
    let (alone, r) = one_shot(&exec_or_pie_interpreter(), None);
    let alone = outcome(&alone, r);
    let d = spawn_dynamic(&program, false, &[], |e| {
        e.interp = None;
        e.beside = Some(exec_or_pie_interpreter());
    });
    assert_eq!(outcome(&d.env, d.result).mappings, alone.mappings);
    // (the held one wins: the one beside is no ELF at all)
    let d = spawn_dynamic(&program, false, &[], |e| e.beside = Some(vec![0; 64]));
    assert_eq!(outcome(&d.env, d.result).mappings, alone.mappings);
    let d = spawn_dynamic(&program, true, &[], |e| {
        e.interp = None;
        e.beside = Some(exec_or_pie_interpreter());
    });
    assert_eq!(d.result, Err(SpawnError::BadElf));
    assert!(d.env.is_clean(), "{:?}", d.env.open);
    let d = spawn_dynamic(&program, false, &[], |e| {
        e.interp = None;
        e.beside_refused = true;
    });
    assert_eq!(d.result, Err(SpawnError::Sys(FAIL)));
    assert!(d.env.is_clean(), "{:?}", d.env.open);
}
