//! The pure half of the shell (S4-SPEC section 8): the line grammar and the lexical path
//! arithmetic of `cd`/`pwd`. `no_std` + `alloc`, no unsafe, no I/O.
//!
//! Grammar: a line is `stage ('|' stage)*`. Blanks (space, tab) separate words; single or
//! double quotes group (no escapes, no expansion, no variables, no globbing; a quoted empty
//! string is an empty word); `|` outside quotes separates stages and needs no blanks around
//! it; `#` at the start of a word (outside quotes) starts a comment that runs to the end of the
//! line. A line with no words at all (empty, blanks, comment) is not an error: it has no stages.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod chains;

use alloc::vec::Vec;

pub const MAX_STAGES: usize = 16;
pub const MAX_WORDS: usize = 64;

/// One stage of a pipeline: the command name followed by its arguments.
pub type Stage = Vec<Vec<u8>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    /// A quote was opened and never closed.
    UnterminatedQuote,
    /// A `|` with no command on one side of it.
    EmptyStage,
    TooManyStages,
    TooManyWords,
}

impl ParseError {
    /// The shell's message for the error (S4-SPEC: printed as `sh: <message>`).
    pub fn message(self) -> &'static str {
        match self {
            ParseError::UnterminatedQuote => "unterminated quote",
            ParseError::EmptyStage => "empty command in pipeline",
            ParseError::TooManyStages => "too many commands in pipeline",
            ParseError::TooManyWords => "too many words",
        }
    }
}

/// Parse one line (without its newline) into pipeline stages.
pub fn parse(line: &[u8]) -> Result<Vec<Stage>, ParseError> {
    let mut stages: Vec<Stage> = Vec::new();
    let mut words: Stage = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    let mut in_word = false; // a word is being built (possibly still empty, if quoted)
    let mut quote: Option<u8> = None;
    let mut seen_pipe = false;
    let mut i = 0;
    let end_word =
        |words: &mut Stage, cur: &mut Vec<u8>, in_word: &mut bool| -> Result<(), ParseError> {
            if *in_word {
                if words.len() >= MAX_WORDS {
                    return Err(ParseError::TooManyWords);
                }
                words.push(core::mem::take(cur));
                *in_word = false;
            }
            Ok(())
        };
    while i < line.len() {
        let b = line[i];
        i += 1;
        if let Some(q) = quote {
            if b == q {
                quote = None;
            } else {
                cur.push(b);
            }
            continue;
        }
        match b {
            b'\'' | b'"' => {
                quote = Some(b);
                in_word = true;
            }
            b' ' | b'\t' => end_word(&mut words, &mut cur, &mut in_word)?,
            b'|' => {
                end_word(&mut words, &mut cur, &mut in_word)?;
                if words.is_empty() {
                    return Err(ParseError::EmptyStage);
                }
                if stages.len() + 1 >= MAX_STAGES {
                    return Err(ParseError::TooManyStages);
                }
                stages.push(core::mem::take(&mut words));
                seen_pipe = true;
            }
            b'#' if !in_word => break, // a comment: the rest of the line is ignored
            _ => {
                cur.push(b);
                in_word = true;
            }
        }
    }
    if quote.is_some() {
        return Err(ParseError::UnterminatedQuote);
    }
    end_word(&mut words, &mut cur, &mut in_word)?;
    if words.is_empty() {
        if seen_pipe {
            return Err(ParseError::EmptyStage); // `a |`
        }
        return Ok(stages); // an empty or comment-only line
    }
    if stages.len() >= MAX_STAGES {
        return Err(ParseError::TooManyStages);
    }
    stages.push(words);
    Ok(stages)
}

/// Resolve `arg` against the lexical working directory `cwd` (an absolute path without a
/// trailing slash, `/` for the root). Returns the new absolute path; `..` is resolved lexically and **clamped at the root**
/// (`/..` is `/`: the chroot rule, USER-VIEW-SPEC section 5). `.` and empty components are ignored; the result has no
/// trailing slash.
pub fn resolve(cwd: &[u8], arg: &[u8]) -> Vec<u8> {
    let mut parts: Vec<&[u8]> = Vec::new();
    if arg.first() != Some(&b'/') {
        for c in cwd.split(|&b| b == b'/') {
            if !c.is_empty() {
                parts.push(c);
            }
        }
    }
    for c in arg.split(|&b| b == b'/') {
        match c {
            b"" | b"." => {}
            b".." => {
                parts.pop(); // (at the root: stays there)
            }
            _ => parts.push(c),
        }
    }
    if parts.is_empty() {
        return alloc::vec![b'/'];
    }
    let mut out = Vec::new();
    for p in parts {
        out.push(b'/');
        out.extend_from_slice(p);
    }
    out
}

/// A command name the shell will look up in `/bin`: non-empty, no `/`.
pub fn valid_command_name(name: &[u8]) -> bool {
    !name.is_empty() && !name.contains(&b'/')
}

/// A mount point a policy may not remap: the shell makes these itself (the root, the working directory, the private `/tmp`,
/// the device and process directories), so a trust entry or a profile naming one, or anything below one, is refused.
pub fn reserved_mount(path: &[u8]) -> bool {
    path == b"."
        || path == b"/"
        || [&b"/tmp"[..], b"/dev", b"/proc"]
            .iter()
            .any(|r| path.starts_with(r) && (path.len() == r.len() || path[r.len()] == b'/'))
}

/// One mount in a program's namespace as the shell remembers it: where it appears, whether it is writable, and what it is
/// made from. `source` is empty for the mounts the shell makes itself and the volume's registry name for one a policy
/// granted, so two mounts at the same path over different volumes are different mounts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Held {
    pub name: Vec<u8>,
    pub writable: bool,
    pub source: Vec<u8>,
}

/// May a program that holds `held` pass on the mount `name` made from `source` at these rights? (`None` means the shell is
/// starting it, which may grant anything.) The same object, not the same name: a child starts from what its asker holds.
pub fn may_pass_on(held: Option<&[Held]>, name: &[u8], source: &[u8], writable: bool) -> bool {
    match held {
        None => true,
        Some(h) => h
            .iter()
            .any(|m| m.name == name && m.source == source && (m.writable || !writable)),
    }
}

/// Does a file server's refusal to make a program's account end the start of the program (T294, OD197)? Yes for want of room (`QUOTA`, no
/// memory, no answer in time) and for limits the server found wrong (`BAD_REQUEST`: a request looser than the starter's account, or a
/// file-bytes limit it cannot hold): the program is never run outside the account that was meant for it, and the status is what the
/// user is told. Anything else (`AccessDenied`, `NOT_FOUND`) leaves the connection as it was. Every file server the shell makes accounts on (memfsd, and the volume servers behind `vol-*`) serves `Account`; one that did not would have to answer something other than `BAD_REQUEST`.
pub fn account_refusal_ends_start(status: i32) -> bool {
    status == proto::file::status::QUOTA
        || status == proto::file::status::BAD_REQUEST
        || status == abi::status::Status::NoMemory.code()
        || status == abi::status::Status::TimedOut.code()
}

/// What a starter does with the answer to an account mint on a file server (T297, from T294's review: the launcher treated `BAD_REQUEST` as benign
/// while the shell ended the start).
#[derive(Debug, PartialEq, Eq)]
pub enum Mint<T> {
    /// The account was made: the program's connection is its root.
    Made(T),
    /// The start ends with this status (`account_refusal_ends_start`): the program is never run outside the account meant for it.
    Ends(i32),
    /// The server does not serve accounts (or the connection is not one it accounts): the connection stays as it was.
    Kept,
}

/// Sort the answer to an `Account` request: made, ends the start, or leaves the connection as it was. The shell and the launcher share it.
pub fn mint_outcome<T>(answer: Result<T, i32>) -> Mint<T> {
    match answer {
        Ok(a) => Mint::Made(a),
        Err(e) if account_refusal_ends_start(e) => Mint::Ends(e),
        Err(_) => Mint::Kept,
    }
}

/// File bytes a program may hold at a file server unless it is known to write more.
pub const FILE_BYTES_DEFAULT: u32 = 1024 * 1024;
/// File bytes of the programs that write files (`busybox`, `ctest`, `sqlite3`).
pub const FILE_BYTES_WRITER: u32 = 4 * 1024 * 1024;

/// The limits the shell sets on a program's account at each file server (T293, OD191, R-SPEC section 4): R-SPEC's default of 16
/// connections, 64 KiB held and 16 requests in flight, and a larger account for the few programs that are known to open many
/// files at once. `cap` is the account of the program that starts this one (a program started by a program), the outer cap: nothing
/// in it is more than the starter's, so what all a program starts holds together stays within the program's own limit.
///
/// Every program also gets an explicit file-bytes limit (OD197, the `c` of the Account request): 1 MiB by default, 2 MiB for `lua`, 4 MiB
/// for the programs that write files (`busybox`, `ctest`, `sqlite3`). It is never none, so a program is always below its starter in
/// the file server's pool, and the starter keeps room to write after it. (A file is charged to the account that made it, so the limit binds the files a program creates, not ones it grows that its starter made.)
pub fn program_limits(prog: &[u8], cap: Option<svc::Limits>) -> svc::Limits {
    let mut l = svc::DEFAULT_LIMITS;
    l.file_bytes = FILE_BYTES_DEFAULT;
    match prog {
        b"busybox" | b"ctest" => {
            l.conns = 64;
            l.file_bytes = FILE_BYTES_WRITER;
        }
        b"sqlite3" => {
            l.conns = 32;
            l.file_bytes = FILE_BYTES_WRITER;
        }
        b"lua" => {
            l.conns = 32;
            l.file_bytes = 2 * 1024 * 1024;
        }
        _ => {}
    }
    if let Some(c) = cap {
        l.conns = l.conns.min(c.conns);
        l.held_bytes = l.held_bytes.min(c.held_bytes);
        l.inflight = l.inflight.min(c.inflight);
        l.file_bytes = l.file_bytes.min(c.file_bytes);
    }
    l
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::string::String;
    use std::vec;

    fn p(line: &str) -> Result<std::vec::Vec<std::vec::Vec<String>>, ParseError> {
        parse(line.as_bytes()).map(|stages| {
            stages
                .into_iter()
                .map(|s| {
                    s.into_iter()
                        .map(|w| String::from_utf8(w).unwrap())
                        .collect()
                })
                .collect()
        })
    }

    fn st(v: &[&[&str]]) -> std::vec::Vec<std::vec::Vec<String>> {
        v.iter()
            .map(|s| s.iter().map(|w| String::from(*w)).collect())
            .collect()
    }

    #[test]
    fn program_limits_are_the_default_but_for_the_programs_known_to_need_more() {
        let d = svc::Limits {
            file_bytes: FILE_BYTES_DEFAULT,
            ..svc::DEFAULT_LIMITS
        };
        assert_eq!(program_limits(b"ls", None), d);
        assert_eq!(program_limits(b"probe", None), d);
        // the larger accounts of the programs that open many files at once
        assert_eq!(program_limits(b"busybox", None).conns, 64);
        assert_eq!(program_limits(b"ctest", None).conns, 64);
        assert_eq!(program_limits(b"sqlite3", None).conns, 32);
        assert_eq!(program_limits(b"lua", None).conns, 32);
        // and nothing else is larger (the held bytes and the requests in flight stay the default)
        assert_eq!(program_limits(b"busybox", None).held_bytes, d.held_bytes);
        assert_eq!(program_limits(b"busybox", None).inflight, d.inflight);
    }

    #[test]
    fn a_started_program_gets_no_more_than_its_starter_has() {
        let starter = svc::Limits {
            conns: 16,
            held_bytes: 32 * 1024,
            inflight: 8,
            stream_bytes: 0,
            file_bytes: u32::MAX,
        };
        let l = program_limits(b"busybox", Some(starter));
        assert_eq!((l.conns, l.held_bytes, l.inflight), (16, 32 * 1024, 8));
        // a starter with more than the default does not give its child more than the child's own limit
        let big = svc::Limits {
            conns: 64,
            held_bytes: 1 << 20,
            inflight: 64,
            stream_bytes: 0,
            file_bytes: u32::MAX,
        };
        assert_eq!(
            program_limits(b"ls", Some(big)),
            svc::Limits {
                file_bytes: FILE_BYTES_DEFAULT,
                ..svc::DEFAULT_LIMITS
            }
        );
    }

    #[test]
    fn an_account_refusal_for_room_or_for_bad_limits_ends_the_start() {
        use proto::file::status as fs;
        for e in [
            fs::QUOTA,
            fs::BAD_REQUEST,
            abi::status::Status::NoMemory.code(),
            abi::status::Status::TimedOut.code(),
        ] {
            assert!(account_refusal_ends_start(e), "{e}");
        }
        for e in [
            0,
            fs::NOT_FOUND,
            abi::status::Status::AccessDenied.code(),
            fs::IO_ERROR,
        ] {
            assert!(!account_refusal_ends_start(e), "{e}");
        }
    }

    #[test]
    fn a_mint_the_server_refuses_for_room_or_bad_limits_ends_the_start_in_the_launcher_as_in_the_shell(
    ) {
        use proto::file::status as fs;
        assert_eq!(mint_outcome::<u8>(Ok(7)), Mint::Made(7));
        for e in [
            fs::QUOTA,
            fs::BAD_REQUEST,
            abi::status::Status::NoMemory.code(),
            abi::status::Status::TimedOut.code(),
        ] {
            assert_eq!(mint_outcome::<u8>(Err(e)), Mint::Ends(e), "{e}");
        }
        // a server that does not serve accounts, or does not know the connection, leaves it as it was
        for e in [
            abi::status::Status::NotSupported.code(),
            fs::NOT_FOUND,
            abi::status::Status::AccessDenied.code(),
        ] {
            assert_eq!(mint_outcome::<u8>(Err(e)), Mint::Kept, "{e}");
        }
    }

    #[test]
    fn every_program_has_an_explicit_file_bytes_limit_and_the_writers_have_more() {
        for prog in [
            &b"ls"[..],
            b"probe",
            b"cat",
            b"busybox",
            b"ctest",
            b"sqlite3",
            b"lua",
        ] {
            let l = program_limits(prog, None);
            assert_ne!(l.file_bytes, u32::MAX, "{prog:?} has a limit of its own");
            assert_ne!(l.file_bytes_wire(), 0);
        }
        let d = program_limits(b"ls", None).file_bytes;
        assert_eq!(d, FILE_BYTES_DEFAULT);
        for w in [&b"busybox"[..], b"ctest", b"sqlite3"] {
            assert!(program_limits(w, None).file_bytes > d, "{w:?} writes files");
        }
        assert_eq!(
            program_limits(b"sqlite3", None).file_bytes,
            FILE_BYTES_WRITER
        );
    }

    #[test]
    fn a_started_programs_file_bytes_are_never_more_than_its_starters() {
        let mut starter = svc::DEFAULT_LIMITS;
        starter.file_bytes = 256 * 1024;
        for prog in [&b"ls"[..], b"busybox", b"sqlite3"] {
            assert_eq!(program_limits(prog, Some(starter)).file_bytes, 256 * 1024);
        }
        // a starter with none of its own does not loosen the child's
        starter.file_bytes = u32::MAX;
        assert_eq!(
            program_limits(b"busybox", Some(starter)).file_bytes,
            FILE_BYTES_WRITER
        );
    }

    #[test]
    fn simple_commands() {
        assert_eq!(p("echo hi"), Ok(st(&[&["echo", "hi"]])));
        assert_eq!(p("  ls\t -l   dir "), Ok(st(&[&["ls", "-l", "dir"]])));
        assert_eq!(p(""), Ok(vec![]));
        assert_eq!(p("   \t "), Ok(vec![]));
    }

    #[test]
    fn pipelines() {
        assert_eq!(p("a | b | c"), Ok(st(&[&["a"], &["b"], &["c"]])));
        assert_eq!(p("a|b"), Ok(st(&[&["a"], &["b"]])));
        assert_eq!(
            p("cat x|echo y z"),
            Ok(st(&[&["cat", "x"], &["echo", "y", "z"]]))
        );
    }

    #[test]
    fn quotes_group_and_hide_syntax() {
        assert_eq!(p("echo 'a b' \"c d\""), Ok(st(&[&["echo", "a b", "c d"]])));
        assert_eq!(p("echo 'a|b' \"#x\""), Ok(st(&[&["echo", "a|b", "#x"]])));
        assert_eq!(
            p("echo \"it's\" 'say \"hi\"'"),
            Ok(st(&[&["echo", "it's", "say \"hi\""]]))
        );
        // adjacent quoted and bare text is one word; a quoted empty string is an empty word
        assert_eq!(p("echo a'b c'd"), Ok(st(&[&["echo", "ab cd"]])));
        assert_eq!(p("echo '' x"), Ok(st(&[&["echo", "", "x"]])));
        assert_eq!(p("echo \"\""), Ok(st(&[&["echo", ""]])));
        // no escapes: a backslash is an ordinary byte
        assert_eq!(p("echo a\\b"), Ok(st(&[&["echo", "a\\b"]])));
    }

    #[test]
    fn comments() {
        assert_eq!(p("# nothing"), Ok(vec![]));
        assert_eq!(p("echo a # b | c"), Ok(st(&[&["echo", "a"]])));
        assert_eq!(p("echo a#b"), Ok(st(&[&["echo", "a#b"]])));
        assert_eq!(p("echo a | # b"), Err(ParseError::EmptyStage));
    }

    #[test]
    fn errors() {
        assert_eq!(p("echo 'x"), Err(ParseError::UnterminatedQuote));
        assert_eq!(p("echo \"x"), Err(ParseError::UnterminatedQuote));
        assert_eq!(p("| a"), Err(ParseError::EmptyStage));
        assert_eq!(p("a |"), Err(ParseError::EmptyStage));
        assert_eq!(p("a || b"), Err(ParseError::EmptyStage));
        assert_eq!(p("|"), Err(ParseError::EmptyStage));
    }

    #[test]
    fn limits() {
        let ok = vec!["a"; MAX_STAGES].join("|");
        assert_eq!(p(&ok).unwrap().len(), MAX_STAGES);
        let too_many = vec!["a"; MAX_STAGES + 1].join("|");
        assert_eq!(p(&too_many), Err(ParseError::TooManyStages));
        let words = vec!["w"; MAX_WORDS].join(" ");
        assert_eq!(p(&words).unwrap()[0].len(), MAX_WORDS);
        let too_many_words = vec!["w"; MAX_WORDS + 1].join(" ");
        assert_eq!(p(&too_many_words), Err(ParseError::TooManyWords));
        // the word limit is per stage
        let two = std::format!("{} | {}", words, words);
        assert_eq!(p(&two).unwrap().len(), 2);
    }

    #[test]
    fn every_input_is_handled_without_panicking() {
        // all strings over a small alphabet up to length 6
        let alphabet = [b'a', b' ', b'|', b'\'', b'"', b'#', b'\t'];
        let mut buf = std::vec::Vec::new();
        fn go(buf: &mut std::vec::Vec<u8>, alphabet: &[u8], depth: usize) {
            let _ = parse(buf);
            if depth == 0 {
                return;
            }
            for &c in alphabet {
                buf.push(c);
                go(buf, alphabet, depth - 1);
                buf.pop();
            }
        }
        go(&mut buf, &alphabet, 6);
    }

    fn r(cwd: &str, arg: &str) -> Option<String> {
        Some(String::from_utf8(resolve(cwd.as_bytes(), arg.as_bytes())).unwrap())
    }

    #[test]
    fn lexical_paths() {
        assert_eq!(r("/home", "sub"), Some("/home/sub".into()));
        assert_eq!(r("/home", "sub/"), Some("/home/sub".into()));
        assert_eq!(r("/home", "."), Some("/home".into()));
        assert_eq!(r("/home", ".."), Some("/".into()));
        assert_eq!(r("/home/sub", "../.."), Some("/".into()));
        assert_eq!(r("/home/sub", "../x/./y"), Some("/home/x/y".into()));
        assert_eq!(r("/home", "/bin"), Some("/bin".into()));
        assert_eq!(r("/home", "/"), Some("/".into()));
        assert_eq!(r("/home", "//a//b"), Some("/a/b".into()));
        assert_eq!(r("/home", ""), Some("/home".into()));
        // `..` above the root stays at the root (the chroot rule)
        assert_eq!(r("/", ".."), Some("/".into()));
        assert_eq!(r("/home", "../.."), Some("/".into()));
        assert_eq!(r("/home", "/.."), Some("/".into()));
        assert_eq!(r("/", "a/../.."), Some("/".into()));
        assert_eq!(r("/home", "../../x"), Some("/x".into()));
    }

    #[test]
    fn command_names() {
        assert!(valid_command_name(b"ls"));
        assert!(!valid_command_name(b""));
        assert!(!valid_command_name(b"bin/ls"));
        assert!(!valid_command_name(b"/ls"));
        assert!(!valid_command_name(b"../x"));
    }

    #[test]
    fn reserved_mounts_cannot_be_remapped() {
        for r in [
            &b"/"[..],
            b".",
            b"/tmp",
            b"/dev",
            b"/proc",
            b"/tmp/x",
            b"/dev/y/z",
            b"/proc/1",
        ] {
            assert!(reserved_mount(r), "{:?}", r);
        }
        for ok in [
            &b"/mnt/store"[..],
            b"/tmpx",
            b"/devices",
            b"/procs",
            b"/data",
            b"/mnt/tmp",
        ] {
            assert!(!reserved_mount(ok), "{:?}", ok);
        }
    }

    fn held(name: &str, w: bool, src: &str) -> Held {
        Held {
            name: name.into(),
            writable: w,
            source: src.into(),
        }
    }

    #[test]
    fn a_child_gets_the_same_object_not_the_same_name() {
        let a = [
            held("/data", true, "vol-x"),
            held("/", false, ""),
            held("/mnt/ro", false, "vol-r"),
        ];
        // the shell starting a program may grant anything
        assert!(may_pass_on(None, b"/data", b"vol-y", true));
        // the same name over the same volume, at no more than the asker's rights
        assert!(may_pass_on(Some(&a), b"/data", b"vol-x", true));
        assert!(may_pass_on(Some(&a), b"/data", b"vol-x", false));
        assert!(may_pass_on(Some(&a), b"/", b"", false));
        // the same name over another volume is not what the asker holds
        assert!(!may_pass_on(Some(&a), b"/data", b"vol-y", false));
        // a shell-made mount is not a volume of the same name, and the other way round
        assert!(!may_pass_on(Some(&a), b"/", b"vol-x", false));
        assert!(!may_pass_on(Some(&a), b"/data", b"", false));
        // never more rights than the asker has, and nothing the asker lacks
        assert!(!may_pass_on(Some(&a), b"/mnt/ro", b"vol-r", true));
        assert!(!may_pass_on(Some(&a), b"/mnt/other", b"vol-x", false));
    }
}
