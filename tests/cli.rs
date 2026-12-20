//! The command line: the filter fast path, exit codes and messages.

mod common;

use common::{assert_has, assert_lacks, mkdir, read, write, Sandbox};

const SECRET: &str = "hunter2-very-secret";
const MAX_INPUT: usize = 64 * 1024 * 1024;

/// An unterminated quote on line 3, so the stripper has a notice to give.
fn dotenv() -> Vec<u8> {
    format!("A=1\nTOKEN={SECRET}\nB=\"open\n").into_bytes()
}

// --- version and usage ---------------------------------------------------------

#[test]
fn version() {
    let sandbox = Sandbox::new();
    for flag in ["-V", "--version", "-v"] {
        let proc = sandbox.cli(&sandbox.root, &[flag]).ok();
        assert_eq!(proc.out().trim(), format!("dotenv-stripout {}", env!("CARGO_PKG_VERSION")));
    }
}

#[test]
fn usage_errors_exit_2() {
    let sandbox = Sandbox::new();
    let cases: &[&[&str]] = &[
        &["bogus"],
        &["install", "--local", "--global"],
        &["install", "--portable", "--command", "x"],
        &["check", "--staged", "--rev", "HEAD"],
        &["clean", "extra"],
        &["--stdin"],
        &["strip", "a", "b"],
        &["status"],
        &["uninstall", "--glo"],
        &["strip", "-1"],
        &["install", "--dry-run"],
        &["install", "--", "--local"],
        &["check", "--staged=x"],
    ];
    for args in cases {
        let proc = sandbox.cli(&sandbox.root, args).run();
        assert_eq!(proc.code, 2, "{args:?}: {}", proc.err());
        assert_has(&proc.err(), "usage:");
    }
}

#[test]
fn help_exits_0() {
    let sandbox = Sandbox::new();
    let proc = sandbox.cli(&sandbox.root, &["--help"]).ok();
    for command in ["strip", "check", "install", "uninstall"] {
        assert_has(&proc.out(), &format!("    {command} "));
    }
    assert_lacks(&proc.out(), "status");
    assert_lacks(&proc.out(), "--shared");
    let proc = sandbox.cli(&sandbox.root, &["status"]).run();
    assert_has(&proc.err(), "run `dotenv-stripout install` to check and repair the setup");
}

// --- the filter ----------------------------------------------------------------

#[test]
fn filter_strips_stdin_to_stdout() {
    let sandbox = Sandbox::new();
    for args in [&["clean"][..], &[]] {
        let proc = sandbox.cli(&sandbox.root, args).stdin(&dotenv()).ok();
        assert_eq!(proc.stdout, b"A=\nTOKEN=\nB=\n", "{args:?}");
        assert_eq!(proc.stderr, b"", "{args:?}: notices go only to a terminal");
    }
}

#[test]
fn filter_handles_bytes_crlf_and_no_final_newline() {
    let sandbox = Sandbox::new();
    let data = b"A=caf\xe9\r\nB=\xff\xfe\x00\r\nC=last";
    let proc = sandbox.cli(&sandbox.root, &["clean"]).stdin(data).ok();
    assert_eq!(proc.stdout, b"A=\r\nB=\r\nC=");
}

#[test]
fn filter_refuses_input_over_64_mib() {
    let sandbox = Sandbox::new();
    let mut data = b"A=".to_vec();
    data.resize(MAX_INPUT + 1, b'x');
    let proc = sandbox.cli(&sandbox.root, &["clean"]).stdin(&data).run();
    proc.assert_exit(3);
    assert_eq!(proc.stdout, b"");
    assert_has(&proc.err(), "larger than 64 MiB");
}

// --- strip ---------------------------------------------------------------------

#[test]
fn strip_file_prints_stripped_content_and_never_edits() {
    let sandbox = Sandbox::new();
    let path = sandbox.root.join(".env");
    write(&path, dotenv());
    let proc = sandbox.cli(&sandbox.root, &["strip"]).arg(&path).ok();
    assert_eq!(proc.stdout, b"A=\nTOKEN=\nB=\n");
    assert_eq!(read(&path), dotenv());
    assert_has(&proc.err(), ":3: warning: B: quote is never closed"); // always warns
    assert!(!proc.err().contains(SECRET));
}

#[cfg(unix)] // a backslash in a POSIX file name
#[test]
fn strip_shows_the_path_as_typed() {
    let sandbox = Sandbox::new();
    // every Windows path has backslashes: they are not quoted or doubled
    write(&sandbox.root.join("sub\\.env"), "A=1\nstray\n");
    let proc = sandbox.cli(&sandbox.root, &["strip", "sub\\.env"]).ok();
    assert_eq!(proc.err(), "sub\\.env:2: warning: unrecognised line removed\n");
    // a control character would split the line, so such a path is quoted
    write(&sandbox.root.join("a\tb.env"), "stray\n");
    let proc = sandbox.cli(&sandbox.root, &["strip", "a\tb.env"]).run();
    assert_eq!(proc.err(), "\"a\\tb.env\":1: warning: unrecognised line removed\n");
}

#[test]
fn strip_stdin() {
    let sandbox = Sandbox::new();
    for args in [&["strip"][..], &["strip", "-"]] {
        let proc = sandbox.cli(&sandbox.root, args).stdin(b"export K=v\n").ok();
        assert_eq!(proc.stdout, b"export K=\n", "{args:?}");
    }
}

#[test]
fn strip_missing_file_is_an_environment_error() {
    let sandbox = Sandbox::new();
    let proc = sandbox.cli(&sandbox.root, &["strip"]).arg(sandbox.root.join("missing.env")).run();
    proc.assert_exit(3);
    assert_has(&proc.err(), "cannot read");
}

#[test]
fn strip_refuses_large_input() {
    let sandbox = Sandbox::new();
    let path = sandbox.root.join("big.env");
    write(&path, vec![b'\n'; MAX_INPUT + 1]);
    let proc = sandbox.cli(&sandbox.root, &["strip"]).arg(&path).run();
    proc.assert_exit(3);
    assert_has(&proc.err(), "larger than 64 MiB");
}

// --- errors ----------------------------------------------------------------------

#[test]
fn git_errors_exit_3() {
    let sandbox = Sandbox::new();
    let outside = mkdir(sandbox.root.join("outside"));
    let cases: &[&[&str]] = &[&["uninstall"], &["check"], &["install", "--portable"]];
    for args in cases {
        let proc = sandbox.cli(&outside, args).run();
        assert_eq!(proc.code, 3, "{args:?}: {}", proc.err());
        assert_has(&proc.err(), "not inside a git work tree");
    }
}

#[test]
fn git_missing_exits_3() {
    let sandbox = Sandbox::new();
    let empty = mkdir(sandbox.root.join("no-git"));
    let proc = sandbox.cli(&sandbox.root, &["check"]).env("PATH", &empty).run();
    proc.assert_exit(3);
    assert_has(&proc.err(), "git is not installed");
}

#[cfg(unix)] // the fake git is a shell script
#[test]
fn old_git_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let sandbox = Sandbox::new();
    let fake = sandbox.root.join("old-git").join("git");
    write(&fake, "#!/bin/sh\necho 'git version 2.30.1'\n");
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = common::path_with(&[fake.parent().unwrap()]);
    let proc = sandbox.cli(&sandbox.root, &["check"]).env("PATH", path).run();
    proc.assert_exit(3);
    assert_has(&proc.err(), "git 2.34 or later is required (found 2.30.1)");
}
