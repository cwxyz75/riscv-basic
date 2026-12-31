//! Session profiles (USER-VIEW-SPEC section 10). **A user is a profile**: a table template, a home, a shell, the values the
//! libc synthesizes for `uid`, `gid` and `getpwuid`, the programs that get more than the default confined table, and quotas.
//! Nothing in the kernel or any server knows about users; the session manager reads a profile and builds a session from it.
//!
//! The format is one strict JSON object (the [`json`] reader: the shell's `data::from_json`'s language). Unknown keys are an error: a typo in
//! a profile must not silently drop a grant or a limit.
//!
//! ```json
//! { "name": "alice", "uid": 1000, "gid": 1000,
//!   "home": "homes/alice",
//!   "shell": "sh",
//!   "env": { "EDITOR": "kilo" },
//!   "programs": { "ls": { "root": true, "mounts": [ { "path": "/mnt/store", "volume": "store", "rights": "rw" } ] },
//!                 "untrusted": { "processes": 1 } },
//!   "quota": { "memory_mib": 64, "processes": 32 },
//!   "autologin": true,
//!   "spawn": true,
//!   "escape_key": "^]" }
//! ```
//!
//! `spawn` (default true) says whether the session's programs may ask the shell to start programs (`posix_spawn`, `xargs`,
//! `system`: the spawn grant, OD118); false denies it for the whole session.
//!
//! `escape_key` (default `"^]"`, Ctrl-]) is the terminal's escape key (OD436): typed, it kills the foreground job whatever mode the terminal is in,
//! and no program can see it or change it. `"^X"` names another control key (a letter, or one of `@[\]^_`, but not NUL, backspace, tab, line
//! feed, carriage return or escape, which typing and terminals use); `"none"` leaves the session without one.
//!
//! `home` names the directory of the boot image that is `/home` in the session (until home volumes exist), `programs` replaces
//! `/etc/trusted`: a program listed gets a read-only root if `root` is true and the listed volumes at the listed paths. An entry may also
//! carry `processes` (1 to 65535, the launcher's wire field): how many processes the program's job may hold. A program has no limit of its own
//! (OD406: the session's `apps` job bounds it) and an entry can only set one; 1 keeps a program from ever starting another (`fork`,
//! `posix_spawn`), and what a program starts has no more than it has.
//!
//! `quota` bounds the session's `apps` job, the one job every program of the session runs in (QDEF1, [`apps_limits`]): `memory_mib` its memory
//! (and from it the queued IPC bytes and the kernel's bytes, and what each program may make a file server hold, [`program_account`]),
//! `processes` how many processes it may hold. A missing key is no limit, and so is a missing quota: a session with none is unbounded (the
//! machine bounds it, as it bounds a Linux user).
#![no_std]
#![forbid(unsafe_code)]

pub mod json;

use falloc::{try_format, FString, FVec, NoMemory};
use json::Json as Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rights {
    Read,
    ReadWrite,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Mount {
    /// Where it appears in the program's table (`/mnt/store`).
    pub path: FString,
    /// The volume's name in the mount table.
    pub volume: FString,
    pub rights: Rights,
}

#[derive(Debug, PartialEq, Eq, Default)]
pub struct Grant {
    /// Gets a read-only root (`/`).
    pub root: bool,
    pub mounts: FVec<Mount>,
    /// How many processes the program's job may hold (OD247): none is no limit of its own; an entry can only set one (1 keeps the program from
    /// ever starting another). Never 0; at most 65535, the launcher's wire field.
    pub processes: Option<u16>,
}

/// A profile's quota. A missing key is no limit (OD406), not a default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quota {
    /// The `apps` job's memory, in MiB (1 to `u64::MAX >> 20`, so the pages fit).
    pub memory_mib: Option<u64>,
    /// The processes the `apps` job may hold (at least 1).
    pub processes: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Profile {
    pub name: FString,
    pub uid: u32,
    pub gid: u32,
    /// The boot-image directory that is `/home` in the session.
    pub home: FString,
    /// The program started as the session's shell (`bin/<shell>`).
    pub shell: FString,
    pub env: FVec<(FString, FString)>,
    pub programs: FVec<(FString, Grant)>,
    /// Limits for the programs of the session; `None` leaves them unbounded (the machine bounds them).
    pub quota: Option<Quota>,
    pub autologin: bool,
    /// The terminal's escape key (OD436), a control code; `None`: the session has none.
    pub escape_key: Option<u8>,
    /// May the session's programs ask the shell to start programs for them (the spawn grant, OD118)? On unless the profile says `false`.
    pub spawn: bool,
}

/// Ctrl-].
pub const DEFAULT_ESCAPE_KEY: u8 = 0x1d;

/// `"^X"` or `"none"`.
fn escape_key(s: &str) -> Result<Option<u8>, ProfileError> {
    let bad = ProfileError::Bad(
        "escape_key",
        "\"none\", or \"^X\" for a control key that typing and terminals do not use",
    );
    if s == "none" {
        return Ok(None);
    }
    let &[b'^', c] = s.as_bytes() else {
        return Err(bad);
    };
    let key = match c.to_ascii_uppercase() {
        c @ b'@'..=b'_' => c & 0x1f,
        _ => return Err(bad),
    };
    // (NUL, BS, TAB, LF, CR, ESC)
    if matches!(key, 0 | 8 | 9 | 10 | 13 | 27) {
        return Err(bad);
    }
    Ok(Some(key))
}

#[derive(Debug, PartialEq, Eq)]
pub enum ProfileError {
    /// Not valid JSON.
    Syntax(json::Error),
    /// Valid JSON that is not an object.
    NotAnObject,
    UnknownKey(FString),
    Missing(&'static str),
    /// A value of the wrong kind or out of range: (key, why).
    Bad(&'static str, &'static str),
    /// The heap refused the room to read it.
    NoMemory,
}

impl From<NoMemory> for ProfileError {
    fn from(_: NoMemory) -> ProfileError {
        ProfileError::NoMemory
    }
}

impl core::fmt::Display for ProfileError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            ProfileError::Syntax(m) => write!(f, "profile is not valid JSON: {m}"),
            ProfileError::NotAnObject => f.write_str("profile is not valid JSON: not an object"),
            ProfileError::UnknownKey(k) => write!(f, "unknown profile key `{k}`"),
            ProfileError::Missing(k) => write!(f, "profile lacks `{k}`"),
            ProfileError::Bad(k, why) => write!(f, "profile `{k}`: {why}"),
            ProfileError::NoMemory => f.write_str("profile: out of memory"),
        }
    }
}

/// A user (profile) name: lower-case letters, digits, `-` and `_`, starting with a letter, at most 32 long (Linux's `useradd` and `UT_NAMESIZE`).
pub fn valid_user_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 32
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-' || *c == b'_')
}

/// A program or shell name: a file name of the boot image (`names::validate`, at most 255 bytes).
fn valid_program_name(s: &str) -> bool {
    names::validate(s.as_bytes()).is_ok()
}

/// A path in the image or a table: absolute (`/mnt/x`) or relative (`homes/alice`), components of printable non-slash text
/// that are not empty, `.` or `..`.
fn valid_path_components(s: &str) -> bool {
    let body = s.strip_prefix('/').unwrap_or(s);
    !body.is_empty()
        && body
            .split('/')
            .all(|c| !c.is_empty() && c != "." && c != ".." && c.chars().all(|ch| !ch.is_control()))
}

fn str_of<'a>(key: &'static str, v: &'a Value) -> Result<&'a str, ProfileError> {
    match v {
        Value::Str(s) => Ok(s),
        _ => Err(ProfileError::Bad(key, "must be a string")),
    }
}

fn uint_of(key: &'static str, v: &Value, max: u64) -> Result<u64, ProfileError> {
    match v {
        Value::Int(i) if *i >= 0 && (*i as u64) <= max => Ok(*i as u64),
        _ => Err(ProfileError::Bad(key, "must be a whole number in range")),
    }
}

fn parse_rights(key: &'static str, v: &Value) -> Result<Rights, ProfileError> {
    match str_of(key, v)? {
        "r" => Ok(Rights::Read),
        "rw" => Ok(Rights::ReadWrite),
        _ => Err(ProfileError::Bad(key, "must be \"r\" or \"rw\"")),
    }
}

type Members = FVec<(FString, Value)>;

fn get<'a>(m: &'a Members, key: &str) -> Option<&'a Value> {
    m.iter().find(|(k, _)| *k == key).map(|(_, v)| v)
}

fn only_keys(m: &Members, allowed: &[&str]) -> Result<(), ProfileError> {
    for (k, _) in m {
        if !allowed.contains(&k.as_str()) {
            return Err(ProfileError::UnknownKey(k.try_clone()?));
        }
    }
    Ok(())
}

fn owned(s: &str) -> Result<FString, NoMemory> {
    FString::try_from_str(s)
}

impl Profile {
    pub fn parse(text: &str) -> Result<Profile, ProfileError> {
        // (no size of its own: the text bounds itself; the depth limit bounds the recursion)
        let v = json::parse(text.as_bytes(), 8).map_err(|e| {
            if e.kind == json::ErrorKind::NoMemory {
                ProfileError::NoMemory
            } else {
                ProfileError::Syntax(e)
            }
        })?;
        let Value::Map(m) = v else {
            return Err(ProfileError::NotAnObject);
        };
        only_keys(
            &m,
            &[
                "name",
                "uid",
                "gid",
                "home",
                "shell",
                "env",
                "programs",
                "quota",
                "autologin",
                "spawn",
                "escape_key",
            ],
        )?;
        let name = str_of(
            "name",
            get(&m, "name").ok_or(ProfileError::Missing("name"))?,
        )?;
        if !valid_user_name(name) {
            return Err(ProfileError::Bad(
                "name",
                "lower-case letters, digits, - and _, starting with a letter",
            ));
        }
        let uid = uint_of(
            "uid",
            get(&m, "uid").ok_or(ProfileError::Missing("uid"))?,
            u32::MAX as u64,
        )? as u32;
        let gid = match get(&m, "gid") {
            Some(g) => uint_of("gid", g, u32::MAX as u64)? as u32,
            None => uid,
        };
        let home = str_of(
            "home",
            get(&m, "home").ok_or(ProfileError::Missing("home"))?,
        )?;
        if home.starts_with('/') || !valid_path_components(home) {
            return Err(ProfileError::Bad(
                "home",
                "a relative image path such as homes/alice",
            ));
        }
        let shell = match get(&m, "shell") {
            Some(s) => str_of("shell", s)?,
            None => "sh",
        };
        if !valid_program_name(shell) {
            return Err(ProfileError::Bad("shell", "a program name"));
        }
        let mut env = FVec::new();
        if let Some(e) = get(&m, "env") {
            let Value::Map(em) = e else {
                return Err(ProfileError::Bad("env", "must be an object"));
            };
            for (k, v) in em {
                let k = k.as_str();
                let ok = !k.is_empty()
                    && k.chars()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
                if !ok
                    || matches!(
                        k,
                        "PWD" | "STDIN" | "STDOUT" | "USER" | "HOME" | "UID" | "GID"
                    )
                {
                    return Err(ProfileError::Bad(
                        "env",
                        "names are upper case and not ones the session sets itself",
                    ));
                }
                env.try_push((owned(k)?, owned(str_of("env", v)?)?))?;
            }
        }
        let mut programs = FVec::new();
        if let Some(p) = get(&m, "programs") {
            let Value::Map(pm) = p else {
                return Err(ProfileError::Bad("programs", "must be an object"));
            };
            for (prog, g) in pm {
                if !valid_program_name(prog) {
                    return Err(ProfileError::Bad("programs", "a program name"));
                }
                let Value::Map(gm) = g else {
                    return Err(ProfileError::Bad("programs", "each program is an object"));
                };
                only_keys(gm, &["root", "mounts", "processes"])?;
                let mut grant = Grant::default();
                if let Some(r) = get(gm, "root") {
                    match r {
                        Value::Bool(b) => grant.root = *b,
                        _ => return Err(ProfileError::Bad("root", "true or false")),
                    }
                }
                if let Some(n) = get(gm, "processes") {
                    let n = uint_of("processes", n, u64::from(u16::MAX))?;
                    if n == 0 {
                        return Err(ProfileError::Bad(
                            "processes",
                            "at least 1 (1 keeps a program from starting another)",
                        ));
                    }
                    grant.processes = Some(n as u16);
                }
                if let Some(ms) = get(gm, "mounts") {
                    let Value::List(list) = ms else {
                        return Err(ProfileError::Bad("mounts", "must be a list"));
                    };
                    for item in list {
                        let Value::Map(mm) = item else {
                            return Err(ProfileError::Bad("mounts", "each mount is an object"));
                        };
                        only_keys(mm, &["path", "volume", "rights"])?;
                        let volume = str_of(
                            "volume",
                            get(mm, "volume").ok_or(ProfileError::Missing("volume"))?,
                        )?;
                        if !mounts::valid_name(volume) {
                            return Err(ProfileError::Bad("volume", "a volume name"));
                        }
                        let path = match get(mm, "path") {
                            Some(p) => owned(str_of("path", p)?)?,
                            None => {
                                let mut s = FString::new();
                                try_format!(&mut s, "/mnt/{volume}")?;
                                s
                            }
                        };
                        if !path.starts_with('/')
                            || shell_core::reserved_mount(path.as_bytes())
                            || !valid_path_components(&path)
                        {
                            return Err(ProfileError::Bad(
                                "path",
                                "an absolute path below /, not /tmp, /dev or /proc",
                            ));
                        }
                        let rights = match get(mm, "rights") {
                            Some(r) => parse_rights("rights", r)?,
                            None => Rights::Read,
                        };
                        grant.mounts.try_push(Mount {
                            path,
                            volume: owned(volume)?,
                            rights,
                        })?;
                    }
                }
                programs.try_push((owned(prog)?, grant))?;
            }
        }
        let mut quota = None;
        if let Some(q) = get(&m, "quota") {
            let mut qq = Quota {
                memory_mib: None,
                processes: None,
            };
            let Value::Map(qm) = q else {
                return Err(ProfileError::Bad("quota", "must be an object"));
            };
            only_keys(qm, &["memory_mib", "processes"])?;
            if let Some(v) = get(qm, "memory_mib") {
                let n = uint_of("memory_mib", v, u64::MAX >> 20)?;
                if n == 0 {
                    return Err(ProfileError::Bad("memory_mib", "at least 1"));
                }
                qq.memory_mib = Some(n);
            }
            if let Some(v) = get(qm, "processes") {
                let n = uint_of("processes", v, u64::MAX)?;
                if n == 0 {
                    return Err(ProfileError::Bad("processes", "at least 1"));
                }
                qq.processes = Some(n);
            }
            quota = Some(qq);
        }
        let autologin = match get(&m, "autologin") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(ProfileError::Bad("autologin", "true or false")),
        };
        let spawn = match get(&m, "spawn") {
            None => true,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(ProfileError::Bad("spawn", "true or false")),
        };
        let escape_key = match get(&m, "escape_key") {
            None => Some(DEFAULT_ESCAPE_KEY),
            Some(k) => escape_key(str_of("escape_key", k)?)?,
        };
        Ok(Profile {
            escape_key,
            name: owned(name)?,
            uid,
            gid,
            home: owned(home)?,
            shell: owned(shell)?,
            env,
            programs,
            quota,
            autologin,
            spawn,
        })
    }

    /// The grant for a program (none if it is not listed: it gets the default confined table).
    pub fn grant(&self, program: &str) -> Option<&Grant> {
        self.programs
            .iter()
            .find(|(p, _)| *p == program)
            .map(|(_, g)| g)
    }

    /// The environment every program of the session starts with, in order: the profile's own, then the identity the libc
    /// synthesizes `getpwuid` from.
    pub fn session_env(&self) -> Result<FVec<(FString, FString)>, NoMemory> {
        let mut v = FVec::try_with_capacity(self.env.len() + 4)?;
        for (k, x) in &self.env {
            v.try_push((k.try_clone()?, x.try_clone()?))?;
        }
        v.try_push((owned("USER")?, self.name.try_clone()?))?;
        v.try_push((owned("HOME")?, owned("/home")?))?;
        for (k, n) in [("UID", self.uid), ("GID", self.gid)] {
            let mut s = FString::new();
            try_format!(&mut s, "{n}")?;
            v.try_push((owned(k)?, s))?;
        }
        Ok(v)
    }

    /// The `/etc/passwd` line the libc would synthesize (a stand-in until the session manager serves the file).
    pub fn passwd_line(&self) -> Result<FString, NoMemory> {
        let mut s = FString::new();
        try_format!(
            &mut s,
            "{}:x:{}:{}:{}:/home:/bin/{}\n",
            self.name,
            self.uid,
            self.gid,
            self.name,
            self.shell
        )?;
        Ok(s)
    }
}

/// The profile that is logged in without asking: the single one marked `autologin` (an error if there are two, so that
/// "who is logged in at boot" is never a matter of file order).
pub fn pick_autologin<'a>(
    profiles: impl IntoIterator<Item = &'a Profile>,
) -> Result<Option<&'a Profile>, ProfileError> {
    let mut it = profiles.into_iter().filter(|p| p.autologin);
    let first = it.next();
    if it.next().is_some() {
        return Err(ProfileError::Bad(
            "autologin",
            "more than one profile is marked",
        ));
    }
    Ok(first)
}

/// Is `x` the directory `y` or one inside it?
fn within(x: &str, y: &str) -> bool {
    x.strip_prefix(y)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The boot-image directories that are some profile's home must be distinct, so one profile's home is never another's.
pub fn check_homes_distinct<'a, I>(profiles: I) -> Result<(), ProfileError>
where
    I: IntoIterator<Item = &'a Profile>,
    I::IntoIter: Clone,
{
    let mut it = profiles.into_iter();
    while let Some(a) = it.next() {
        for b in it.clone() {
            let (x, y) = (a.home.trim_end_matches('/'), b.home.trim_end_matches('/'));
            if within(x, y) || within(y, x) {
                return Err(ProfileError::Bad(
                    "home",
                    "two profiles share a home (or one is inside the other)",
                ));
            }
        }
    }
    Ok(())
}

/// The largest finite figure: a quota that overflows is a huge limit, never "none" (`u64::MAX`).
const FINITE_MAX: u64 = u64::MAX - 1;

fn finite(x: u64) -> u64 {
    x.min(FINITE_MAX)
}

/// The first-version limits record of the session's `apps` job (QDEF1): `[processes, threads, pages, jobs, objects, ipc_bytes, kernel_bytes,
/// large_pages]`, from the profile's quota. Threads, jobs, objects and large pages are never limited (OD406: counts go; memory is the quota). With
/// `M` MiB of memory and `P` processes:
///
/// | quota | processes | pages | IPC bytes | kernel bytes |
/// |---|---|---|---|---|
/// | none | none | none | none | 0 (derived: none without a page limit) |
/// | `M` | none | `M * 256` | `M` MiB / 8 | `M` MiB / 8 |
/// | `P` | `P` | none | none | `P` MiB (a start's kernel stack, tables and records: about 1 MiB, T254) |
/// | both | `P` | `M * 256` | `M` MiB / 8 | the larger of the two |
///
/// The kernel's bytes follow OD213 (8) (an eighth of the memory), applied to queued data as well because it is kernel memory. Products saturate
/// below `u64::MAX`.
pub fn apps_limits(q: Option<&Quota>) -> [u64; 8] {
    const NONE: u64 = u64::MAX;
    let (m, p) = q.map_or((None, None), |q| (q.memory_mib, q.processes));
    let mem_eighth = m.map(|m| finite(m.saturating_mul(1 << 20) / 8));
    let procs_bytes = p.map(|p| finite(p.saturating_mul(1 << 20)));
    let kernel = match (mem_eighth, procs_bytes) {
        (Some(a), Some(b)) => a.max(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => 0,
    };
    [
        p.map_or(NONE, finite),
        NONE,
        m.map_or(NONE, |m| finite(m.saturating_mul(256))),
        NONE,
        NONE,
        mem_eighth.unwrap_or(NONE),
        kernel,
        NONE,
    ]
}

/// The account every program of a session is made under at its memory file server (`sessiond` makes it, the shell mints each program's account
/// from it): no count of connections or requests (QDEF2, OD409: it was 150 connections, and a program of the session stopped at 146 clones of
/// its working directory), 1 MiB of held replies, and 6 MiB of file bytes (of the server's 8 MiB pool, OD197): all the programs together can
/// never take the room the shell needs for its own files. A server refuses an account looser than the one it is made under (`BAD_REQUEST`),
/// so [`program_account`] never asks for more.
pub const PROGRAMS_POOL: svc::Limits = svc::Limits {
    conns: u32::MAX,
    held_bytes: 1024 * 1024,
    inflight: u32::MAX,
    stream_bytes: 0,
    file_bytes: 6 * 1024 * 1024,
};

/// What each program's account on a file server may use (QDEF1; QDEF2 reads it when the launcher and the shell mint accounts): no limit of its own
/// without a memory quota, and with one `memory_mib` MiB of file bytes and an eighth of it in held bytes (replies and queued data a server keeps for
/// the account), neither above what the session's programs share ([`PROGRAMS_POOL`]: a limit looser than the account a program's is made under
/// could never bind, and the server refuses it). Every other field is none. A quota of processes only sets none.
pub fn program_account(q: Option<&Quota>) -> svc::Limits {
    let mut l = svc::Limits::NONE;
    if let Some(m) = q.and_then(|q| q.memory_mib) {
        let bytes = m.saturating_mul(1 << 20);
        let cap = u64::from(u32::MAX - 1);
        l.held_bytes = ((bytes / 8).min(cap) as u32).min(PROGRAMS_POOL.held_bytes);
        l.file_bytes = (bytes.min(cap) as u32).min(PROGRAMS_POOL.file_bytes);
    }
    l
}
