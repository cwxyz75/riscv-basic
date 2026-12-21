//! Shared start-up and output helpers of the small user programs (`echo`, `cat`, `ls`, `probe`,
//! `spin`): included with `#[path]`, because each program is its own binary.
#![allow(dead_code)]

use alloc::vec::Vec;
use proto::startup::Role;
use rt::io::{self, IoError};
use rt::startup::{self, Env, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};

/// Exit code of a program whose output pipe was closed (128 + SIGPIPE): the shell does not
/// report it.
pub const EXIT_PIPE: i32 = 141;

pub struct Prog {
    pub env: Env,
    pub stdin: Option<u64>,
    pub stdout: Option<u64>,
}

/// Read the startup message; `Err` is the exit code to return.
pub fn start() -> Result<Prog, i32> {
    let env = match startup::read() {
        Ok(e) => e,
        Err(startup::EnvError::NoMessage) => return Err(EXIT_NO_STARTUP),
        Err(_) => return Err(EXIT_BAD_STARTUP),
    };
    let stdin = env.handle(Role::Stdin);
    let stdout = env.handle(Role::Stdout);
    Ok(Prog { env, stdin, stdout })
}

impl Prog {
    /// The arguments after the program name.
    pub fn args(&self) -> &[falloc::FVec<u8>] {
        self.env.startup.args.get(1..).unwrap_or(&[])
    }

    pub fn name(&self) -> &[u8] {
        self.env.startup.args.first().map_or(&b"?"[..], |a| &a[..])
    }

    /// Write to STDOUT. `Err` is the exit code to return (141 when the reader is gone).
    pub fn out(&self, bytes: &[u8]) -> Result<(), i32> {
        let Some(h) = self.stdout else {
            return Err(1);
        };
        match io::write_all(h, bytes) {
            Ok(()) => Ok(()),
            Err(IoError::PeerClosed) => Err(EXIT_PIPE),
            Err(_) => Err(1),
        }
    }

    /// `name: message` on STDOUT (errors go to the same stream as output, S4-SPEC section 8).
    pub fn complain(&self, what: &[u8], why: &str) -> Result<(), i32> {
        let mut line: Vec<u8> = Vec::new();
        line.extend_from_slice(self.name());
        line.extend_from_slice(b": ");
        if !what.is_empty() {
            line.extend_from_slice(what);
            line.extend_from_slice(b": ");
        }
        line.extend_from_slice(why.as_bytes());
        line.push(b'\n');
        self.out(&line)
    }

    /// The whole contents of a file (`Err` is a file-protocol status or `-1` when the path is in no namespace entry).
    pub fn read_file(&self, path: &[u8]) -> Result<Vec<u8>, i32> {
        let (base, rel) = self.base_for(path).ok_or(-1)?;
        let mut dir = rt::fs::Fs::new(base); // borrowed: the program's own connection stays open
        let mut f = dir.open(rel, 0, proto::file::rights::READ)?;
        let data = f.read_all();
        f.close();
        Ok(data?.to_vec())
    }

    /// The entries of a directory.
    pub fn read_dir(&self, path: &[u8]) -> Result<Vec<rt::fs::DirEntry>, i32> {
        let (base, rel) = self.base_for(path).ok_or(-1)?;
        let mut dir = rt::fs::Fs::new(base);
        let want = proto::file::rights::READ | proto::file::rights::ENUMERATE;
        let mut d = if rel.is_empty() {
            dir.clone_conn(want)?
        } else {
            dir.open(rel, proto::file::flags::DIRECTORY, want)?
        };
        let list = d.read_dir();
        d.close();
        Ok(list?.into_iter().collect())
    }

    /// The connection a path is relative to: `/` for absolute paths when the program was given a
    /// root, else the working directory `.`. Returns the connection handle and the path to open
    /// there (an absolute path loses its leading slashes). `None`: nothing to resolve against.
    pub fn base_for<'a>(&self, path: &'a [u8]) -> Option<(u64, &'a [u8])> {
        if path.first() == Some(&b'/') {
            // a path inside a granted volume (`/mnt/store/x`) is relative to that volume's connection
            let mut best: Option<(usize, u64)> = None;
            for (prefix, i) in &self.env.startup.namespace {
                let pre = prefix.as_slice();
                if pre == b"/" || pre == b"." || pre == b"/svc" {
                    continue;
                }
                let inside =
                    path.starts_with(pre) && (path.len() == pre.len() || path[pre.len()] == b'/');
                if inside && best.is_none_or(|(l, _)| pre.len() > l) {
                    if let Some(&h) = self.env.handles.get(*i as usize) {
                        best = Some((pre.len(), h));
                    }
                }
            }
            if let Some((len, h)) = best {
                let mut p = &path[len..];
                while p.first() == Some(&b'/') {
                    p = &p[1..];
                }
                return Some((h, p));
            }
            let h = self.env.namespace(b"/")?;
            let mut p = path;
            while p.first() == Some(&b'/') {
                p = &p[1..];
            }
            Some((h, p))
        } else {
            Some((self.env.namespace(b".")?, path))
        }
    }
}

/// The word for a file-protocol status in the programs' messages.
pub fn why(status: impl Into<i32>) -> &'static str {
    let status = status.into();
    use proto::file::status as st;
    match status {
        st::NOT_FOUND => "not found",
        st::IS_DIRECTORY => "not a file",
        st::NOT_DIRECTORY => "not a directory",
        st::BAD_REQUEST | st::NAME_TOO_LONG => "bad path",
        -3 => "access denied",
        st::NO_SPACE => "no space left",
        st::QUOTA => "over quota",
        _ => "error",
    }
}
