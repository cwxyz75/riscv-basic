//! OT4 (SHELL-SPEC, the amendment of 2026-12-30 (second)): the shell opens a redirection's file before it starts the command, does not start it if it cannot, and
//! keeps no copy of the file open once the command has started.

use ish::fake::FakeHost;
use ish::Shell;

#[test]
fn no_redirection_is_held_while_its_program_runs() {
    let mut sh = Shell::new(FakeHost::new().with_file("/in", "x\n"));
    // (`hang` is still running when the line is done)
    assert_eq!(sh.run_line("spawn hang < /in > /out >[2] /err"), 0);
    assert_eq!(sh.host.log.len(), 1);
    assert_eq!(sh.host.open_files(), 0);
}

#[test]
fn an_unopened_redirection_starts_nothing_and_holds_nothing() {
    let mut sh = Shell::new(FakeHost::new());
    let before = sh.host.open_streams();
    assert_ne!(sh.run_line("echo hi > /out < /missing"), 0);
    assert!(sh.host.log.is_empty());
    assert_eq!(sh.host.open_streams(), before);
}

/// The forms the machine's test of the redirections uses.
#[test]
fn a_shell_callee_and_a_stream_stage_redirect() {
    let mut sh = Shell::new(FakeHost::new());
    for line in [
        "print callee > /w3",
        "seq 2 | each @ l do print $l end > /w4",
        "x = take 1 < /w3; print $x",
        "y = take 1 < /dev/null; print (len $y)",
        "print more >> /w3",
        "fn three do print one; echo two; print three end",
        "three > /sh",
    ] {
        assert_eq!(sh.run_line(line), 0, "{line}: {}", sh.host.stderr_text());
    }
    assert_eq!(sh.host.file_text("/w3").as_deref(), Some("callee\nmore\n"));
    assert_eq!(sh.host.file_text("/w4").as_deref(), Some("1\n2\n"));
    assert_eq!(
        sh.host.file_text("/sh").as_deref(),
        Some("one\ntwo\nthree\n")
    );
    assert_eq!(sh.host.stdout_text(), "[\"callee\"]\n0\n");
}
