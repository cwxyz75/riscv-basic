//! The machine the shell runs on (SHELL-SPEC section 9): processes, byte streams and files, behind one trait, so the
//! evaluator is pure. The OS implementation (SH4) starts programs through the launcher with an explicit table; the tests
//! use [`crate::fake::FakeHost`].

use alloc::string::String;
use alloc::vec::Vec;

/// A byte stream the host owns: a pipe end, a file, or one of the shell's own standard streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Stream(pub u32);

/// A started program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pid(pub u32);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostError {
    NotFound,
    Denied,
    /// The other end of a pipe is gone.
    Closed,
    Other(String),
    /// A start the machine or a server refused: the status a program that asked for the start is answered (a field, not text parsed back; QDEF1) and
    /// the words a user is told.
    Refused(i32, String),
}

impl HostError {
    pub fn message(&self) -> String {
        match self {
            HostError::NotFound => String::from("not found"),
            HostError::Denied => String::from("permission denied"),
            HostError::Closed => String::from("broken pipe"),
            HostError::Other(m) | HostError::Refused(_, m) => m.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenMode {
    Read,
    /// Create or truncate.
    Write,
    Append,
}

/// How a bounded wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitOutcome {
    Done(i32),
    Timeout,
    Interrupted,
}

/// What `wait` answers for a program the terminal stopped (Ctrl-Z): no exit status (the host reports a program that ends with that number as one more). The host has put it in its job table (`jobs`,
/// `fg` and `bg`); the shell neither waits for the rest of the pipeline nor reports a failure.
pub const STOPPED_STATUS: i32 = i32::MIN;

/// One entry of the host's job table: a pipeline the terminal stopped, or that `bg` set running again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobLine {
    pub id: u32,
    pub run: JobRun,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobRun {
    Running,
    Stopped,
    /// Ended while in the background, with this status (listed once, then forgotten).
    Done(i32),
}

/// The three standard streams of a started program.
#[derive(Debug, Clone, Copy)]
pub struct ProcIo {
    pub stdin: Stream,
    pub stdout: Stream,
    pub stderr: Stream,
}

/// What the terminal gave the shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TermIn {
    /// Bytes typed (the terminal is in raw mode while the shell edits a line).
    Bytes(Vec<u8>),
    /// The terminal reported an interrupt (Ctrl-C) while no job was running.
    Interrupt,
    /// The terminal is gone.
    Gone,
}

pub trait Host {
    /// The shell's own standard streams.
    fn stdin(&self) -> Stream;
    fn stdout(&self) -> Stream;
    fn stderr(&self) -> Stream;

    /// Start the program `argv[0]` with the given streams (the host keeps its own copies; the caller still owns its
    /// handles and closes them). `Err(NotFound)` when there is no such program.
    /// `env` is the environment the program starts with (the value of the shell's `$env` at that moment, A2).
    fn spawn(
        &mut self,
        argv: &[String],
        env: &[(String, String)],
        io: ProcIo,
    ) -> Result<Pid, HostError>;
    /// Wait for the program to end; its exit status.
    /// The stages of an external pipeline are about to be spawned: of the foreground one (the terminal is theirs), or of a job
    /// behind it. A host with job control puts them in a process group of their own.
    fn pipeline(&mut self, _foreground: bool) {}
    /// The shell's own code is (`on`) or is no longer consuming the output of the pipeline being run: while it is, the job cannot
    /// be left stopped, since nothing would read it on.
    fn consuming(&mut self, _on: bool) {}

    fn wait(&mut self, pid: Pid) -> i32;
    /// The status of a program that has ended (and forget it), `None` while it runs.
    fn try_wait(&mut self, pid: Pid) -> Option<i32>;
    /// Wait for the first of the programs to end: its index in `pids` and its status (which is forgotten). `None`: an interrupt or a
    /// hang-up ended the wait, and every program is as it was.
    fn wait_any(&mut self, pids: &[Pid]) -> Option<(usize, i32)>;
    /// Wait at most `ms` milliseconds; an interrupt ends the wait early.
    fn wait_timeout(&mut self, pid: Pid, ms: u64) -> WaitOutcome;

    /// A pipe: (read end, write end).
    fn pipe(&mut self) -> Result<(Stream, Stream), HostError>;
    /// Read up to `buf.len()` bytes; `Ok(0)` is end of input.
    fn read(&mut self, s: Stream, buf: &mut [u8]) -> Result<usize, HostError>;
    /// Write all of `bytes`; `Err(Closed)` when the reader is gone.
    fn write(&mut self, s: Stream, bytes: &[u8]) -> Result<(), HostError>;
    /// Block until one of `streams` has data (or is at end), read it into `buf`: `(index into streams, bytes)`, where 0
    /// bytes means that stream is at end. This lets the shell drain a program's stdout and stderr without deadlock.
    fn poll_read(
        &mut self,
        streams: &[Stream],
        buf: &mut [u8],
    ) -> Result<(usize, usize), HostError>;
    fn close(&mut self, s: Stream);
    fn open(&mut self, path: &str, mode: OpenMode) -> Result<Stream, HostError>;

    /// Whole-file helpers.
    fn read_file(&mut self, path: &str) -> Result<Vec<u8>, HostError>;
    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), HostError>;
    /// Expand a pattern with `*` and `?` (per path component) into sorted matches.
    fn glob(&mut self, pattern: &str) -> Vec<String>;

    /// All stages of a pipeline are running: make them the foreground job (so an interrupt reaches them). `false` if that
    /// could not be done (the shell then kills them and reports it).
    fn started(&mut self, _pids: &[Pid]) -> bool {
        true
    }
    /// The pipeline is over (every stage waited for): release the foreground job and what was made for it.
    fn finished(&mut self) {}
    /// End a started program that is no longer wanted.
    fn kill(&mut self, _pid: Pid) {}
    /// End a job behind the foreground (J6 to J8): its programs, and on a host with job control whatever else is in the group the
    /// job was given when it started. Never the group of a program that joined another pipeline's.
    fn kill_job(&mut self, pids: &[Pid]) {
        for &p in pids {
            self.kill(p);
        }
    }
    /// The `halt` builtin: ask the system to end the session.
    fn halt(&mut self) {}

    /// The job table: stopped jobs and jobs `bg` set running (oldest first). Done jobs are listed once and forgotten.
    fn job_list(&mut self) -> Vec<JobLine> {
        Vec::new()
    }
    /// The shell is about to prompt: say what has happened to jobs behind since it last did (a job that ended is said once and
    /// forgotten).
    fn notices(&mut self) {}
    /// Forget job `id` (the newest if `None`): it is no longer listed or told of; its programs run on.
    fn job_disown(&mut self, _id: Option<u32>) -> Result<(), String> {
        Err(String::from("no job control here"))
    }
    /// Let job `id` (the newest if `None`) go on. For the foreground the host takes the terminal back for it and returns its
    /// stages: the shell waits for them. For the background it returns them too, and does not wait.
    fn job_continue(
        &mut self,
        _id: Option<u32>,
        _foreground: bool,
    ) -> Result<Vec<(Pid, String)>, String> {
        Err(String::from("no job control here"))
    }

    /// The namespace table the shell holds: `(path, rights)` with rights written `r`, `rw`.
    fn table(&self) -> Vec<(String, String)> {
        Vec::new()
    }
    /// Narrow what programs started from now on may reach to exactly these grants (`confine`): each is a path in the shell's
    /// table and a rights string. Nested confinement can only narrow (SHELL-SPEC SHI2): a grant the current confinement
    /// does not cover is `Err(Denied)`.
    fn confine(&mut self, _grants: &[(String, String)]) -> Result<(), HostError> {
        Err(HostError::Other(String::from(
            "confine is not supported here",
        )))
    }
    /// End the innermost `confine`.
    fn unconfine(&mut self) {}
    /// The innermost `confine` block in force, by a number no other block is given (0: none). A function remembers the one it
    /// was made in.
    fn block(&self) -> u64 {
        0
    }
    /// Is that block still in force? A function made in one that has ended is not run: its caller's table is wider.
    fn in_force(&self, block: u64) -> bool {
        block == 0
    }

    /// Wait for the terminal (interactive hosts only).
    fn term_read(&mut self) -> TermIn {
        TermIn::Gone
    }
    /// The entries of a directory, `(name, is_directory)`, for completion.
    fn list_dir(&mut self, _path: &str) -> Result<Vec<(String, bool)>, HostError> {
        Err(HostError::NotFound)
    }
    /// Has the user interrupted (Ctrl-C) since the last call? Polled between statements and loop iterations, so a loop
    /// made of shell code can be stopped.
    fn interrupted(&mut self) -> bool {
        false
    }

    /// The environment the shell starts with: it becomes the binding `$env` (A2).
    fn environ(&self) -> Vec<(String, String)>;
    fn cwd(&self) -> String;
    fn chdir(&mut self, path: &str) -> Result<(), HostError>;
}
