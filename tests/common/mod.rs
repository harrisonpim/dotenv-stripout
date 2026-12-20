//! A sandbox per test, so git and the binary never touch the developer's git
//! setup.
//!
//! Each [`Sandbox`] is a fresh temporary directory holding HOME, the XDG
//! config and the global git config. Every command a test runs goes through
//! [`Sandbox::cli`] or [`Sandbox::git`], which point HOME, XDG_CONFIG_HOME and
//! GIT_CONFIG_GLOBAL into the sandbox, ignore system config and attributes,
//! drop any inherited `GIT_*` variable and `CI` (which turns saving values
//! off), and put the binary under test first on PATH (git runs the filter by
//! its bare name after `install --portable`).

#![allow(dead_code)] // each test crate uses a different part of this

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const BIN: &str = env!("CARGO_BIN_EXE_dotenv-stripout");

pub struct Sandbox {
    pub root: PathBuf,
    pub home: PathBuf,
    pub xdg: PathBuf,
    pub global_config: PathBuf,
    pub xdg_attributes: PathBuf,
}

impl Sandbox {
    pub fn new() -> Sandbox {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        let name = format!("dotenv-stripout-test-{}-{count}-{nanos}", std::process::id());
        let root = env::temp_dir().join(name);
        fs::create_dir(&root).expect("create the sandbox");
        let root = real_path(&root);
        let home = root.join("home");
        fs::create_dir(&home).expect("create the sandbox HOME");
        let xdg = home.join(".config");
        Sandbox {
            global_config: home.join(".gitconfig"),
            xdg_attributes: xdg.join("git").join("attributes"),
            root,
            home,
            xdg,
        }
    }

    /// The binary under test, run in `cwd` with empty stdin (never a terminal).
    pub fn cli<S: AsRef<OsStr>>(&self, cwd: &Path, args: &[S]) -> Run {
        self.run(BIN, cwd, args)
    }

    pub fn git<S: AsRef<OsStr>>(&self, cwd: &Path, args: &[S]) -> Run {
        self.run("git", cwd, args)
    }

    /// git's trimmed stdout; git must succeed.
    pub fn out<S: AsRef<OsStr>>(&self, cwd: &Path, args: &[S]) -> String {
        self.git(cwd, args).ok().out().trim().to_string()
    }

    pub fn init_repo(&self, name: &str) -> PathBuf {
        let path = self.root.join(name);
        self.git(&self.root, &["init", "-q", "-b", "main"]).arg(&path).ok();
        path
    }

    /// Stage `paths` (everything if empty) and commit, skipping hooks.
    pub fn commit(&self, repo: &Path, paths: &[&str]) {
        let paths = if paths.is_empty() { &["."] } else { paths };
        self.git(repo, &["add", "--"]).args(paths).ok();
        self.git(repo, &["commit", "-q", "--no-verify", "-m", "commit"]).ok();
    }

    fn run<S: AsRef<OsStr>>(&self, program: &str, cwd: &Path, args: &[S]) -> Run {
        let mut command = Command::new(program);
        command.args(args).current_dir(cwd);
        for (name, _) in env::vars_os() {
            if name.to_string_lossy().to_ascii_uppercase().starts_with("GIT_") {
                command.env_remove(name);
            }
        }
        command
            .env_remove("CI")
            .env_remove("GITHUB_ACTIONS")
            .env_remove("npm_lifecycle_event")
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", &self.xdg)
            .env("GIT_CONFIG_GLOBAL", &self.global_config)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test Author")
            .env("GIT_AUTHOR_EMAIL", "author@example.com")
            .env("GIT_COMMITTER_NAME", "Test Committer")
            .env("GIT_COMMITTER_EMAIL", "committer@example.com")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("PATH", path_with(&[]));
        Run { command, stdin: Vec::new() }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// A command to run in a sandbox; `env` overrides the sandbox's settings.
pub struct Run {
    command: Command,
    stdin: Vec<u8>,
}

impl Run {
    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Run {
        self.command.arg(arg);
        self
    }

    pub fn args<S: AsRef<OsStr>>(mut self, args: &[S]) -> Run {
        self.command.args(args);
        self
    }

    pub fn env(mut self, name: &str, value: impl AsRef<OsStr>) -> Run {
        self.command.env(name, value);
        self
    }

    pub fn envs(mut self, vars: &[(&str, &str)]) -> Run {
        self.command.envs(vars.iter().copied());
        self
    }

    pub fn stdin(mut self, data: &[u8]) -> Run {
        self.stdin = data.to_vec();
        self
    }

    pub fn run(mut self) -> Output {
        let mut child = self
            .command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("cannot run {:?}: {e}", self.command));
        let mut pipe = child.stdin.take().expect("stdin is piped");
        let data = std::mem::take(&mut self.stdin);
        // A separate thread, so a large input cannot deadlock against output.
        let writer = std::thread::spawn(move || {
            let _ = pipe.write_all(&data); // the program may exit before reading it all
        });
        let output = child.wait_with_output().expect("wait for the command");
        writer.join().expect("write stdin");
        Output {
            code: output.status.code().unwrap_or(-1),
            stdout: output.stdout,
            stderr: output.stderr,
        }
    }

    /// Run, and fail the test unless the command exits 0.
    pub fn ok(self) -> Output {
        let output = self.run();
        output.assert_exit(0);
        output
    }
}

pub struct Output {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Output {
    pub fn out(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn err(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }

    pub fn assert_exit(&self, code: i32) {
        assert_eq!(
            self.code,
            code,
            "unexpected exit code\n--- stdout\n{}\n--- stderr\n{}",
            self.out(),
            self.err()
        );
    }
}

#[track_caller]
pub fn assert_has(text: &str, needle: &str) {
    assert!(text.contains(needle), "{needle:?} not found in:\n{text}");
}

#[track_caller]
pub fn assert_lacks(text: &str, needle: &str) {
    assert!(!text.contains(needle), "{needle:?} unexpectedly found in:\n{text}");
}

/// Write `data` to `path`, creating its parent directories.
pub fn write(path: &Path, data: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().expect("a parent")).expect("create the parent");
    fs::write(path, data).unwrap_or_else(|e| panic!("cannot write {}: {e}", path.display()));
}

pub fn mkdir(path: PathBuf) -> PathBuf {
    fs::create_dir_all(&path).unwrap_or_else(|e| panic!("cannot create {}: {e}", path.display()));
    path
}

pub fn read(path: &Path) -> Vec<u8> {
    fs::read(path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

/// The sandbox's PATH (the binary's directory, then the inherited PATH),
/// after `dirs`.
pub fn path_with(dirs: &[&Path]) -> OsString {
    let inherited = env::var_os("PATH").unwrap_or_default();
    let dirs = dirs.iter().copied().chain([bin_dir()]).map(Path::to_path_buf);
    env::join_paths(dirs.chain(env::split_paths(&inherited))).expect("a valid PATH")
}

fn bin_dir() -> &'static Path {
    Path::new(BIN).parent().expect("the binary's directory")
}

/// The path as git reports it: macOS's temporary directory is behind a
/// symlink. Windows keeps the path as is (canonical paths there are `\\?\`
/// paths, which git does not print).
fn real_path(path: &Path) -> PathBuf {
    if cfg!(windows) {
        path.to_path_buf()
    } else {
        fs::canonicalize(path).expect("canonicalize the sandbox")
    }
}
