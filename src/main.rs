//! The `dotenv-stripout` command.
//!
//! Exit codes: 0 ok; 1 findings, not protected, or refused; 2 usage error;
//! 3 environment error (not a repository, git missing or too old, I/O, too large).

#![deny(unsafe_code)]

use std::env;
use std::ffi::OsString;
use std::fmt;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use dotenv_stripout::strip;

use crate::args::{parse, Action, Command, HELP, USAGE};
use crate::check::display_path;

mod args;
mod attributes;
mod check;
mod git;
mod install;
mod process;
mod status;
mod store;

/// Why a command failed.
#[derive(Debug)]
pub enum Error {
    /// Exit 1: the command refused, as for a conflicting setup.
    Refused(String),
    /// Exit 3: not a repository, git missing or too old, I/O.
    Env(String),
}

impl Error {
    pub fn env(message: impl Into<String>) -> Error {
        Error::Env(message.into())
    }

    pub fn refused(message: impl Into<String>) -> Error {
        Error::Refused(message.into())
    }

    pub fn message(&self) -> &str {
        match self {
            Error::Refused(message) | Error::Env(message) => message,
        }
    }

    pub fn exit_code(&self) -> ExitCode {
        ExitCode::from(match self {
            Error::Refused(_) => 1,
            Error::Env(_) => 3,
        })
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(self.message())
    }
}

/// Print a line to stdout. Both streams are line-buffered, so stdout and
/// stderr stay in order on one pipe.
pub fn emit_out(text: &str) {
    let _ = writeln!(std::io::stdout().lock(), "{text}");
}

pub fn emit_err(text: &str) {
    let _ = writeln!(std::io::stderr().lock(), "{text}");
}

/// Print a warning to stderr, with one path per line under it.
pub fn warn(text: &str, paths: &[Vec<u8>]) {
    emit_err(&format!("warning: {text}"));
    for path in paths {
        emit_err(&format!("    {}", display_path(path)));
    }
}

const MAX_INPUT: usize = 64 * 1024 * 1024;
const ISSUES: &str = "https://github.com/harrisonpim/dotenv-stripout/issues";
// Global pathspec settings (Magit's `git --literal-pathspecs` exports one to
// hooks) change what this tool's pathspecs select, and git rejects mixing them.
const PATHSPEC_ENV: &[&str] =
    &["GIT_LITERAL_PATHSPECS", "GIT_GLOB_PATHSPECS", "GIT_NOGLOB_PATHSPECS", "GIT_ICASE_PATHSPECS"];

fn main() -> ExitCode {
    std::panic::set_hook(Box::new(|_| {
        // No details: a panic message could quote what was being parsed.
        let _ =
            writeln!(io::stderr(), "dotenv-stripout: internal error; please report it at {ISSUES}");
    }));
    run(env::args_os().skip(1).collect())
}

fn run(args: Vec<OsString>) -> ExitCode {
    // git runs the filter once per staged file (or per command, for the
    // process), so it skips everything else.
    if (args.len() == 1 && args[0] == "clean") || (args.is_empty() && !io::stdin().is_terminal()) {
        return run_filter();
    }
    if args.len() == 1 && args[0] == "filter-process" {
        return process::run();
    }
    match parse(&args) {
        Err(usage) => {
            usage.print();
            ExitCode::from(2)
        }
        Ok(Action::Print(text)) => {
            emit_out(&text);
            ExitCode::SUCCESS
        }
        Ok(Action::Overview) => {
            emit_out(&format!("{USAGE}\n{HELP}"));
            emit_out(&format!("\n{}", status_summary()));
            ExitCode::from(2)
        }
        Ok(Action::Filter) => run_filter(),
        Ok(Action::Process) => process::run(),
        Ok(Action::Run(command)) => {
            prepare_git_env();
            run_command(command).unwrap_or_else(|error| {
                say(&format!("error: {error}"));
                error.exit_code()
            })
        }
    }
}

fn say(text: &str) {
    let _ = writeln!(io::stderr(), "dotenv-stripout: {text}");
}

/// The clean filter, stdin to stdout.
fn run_filter() -> ExitCode {
    let failed = |message: &str| {
        say(message);
        ExitCode::from(3)
    };
    let mut data = Vec::new();
    if io::stdin().lock().take(MAX_INPUT as u64 + 1).read_to_end(&mut data).is_err() {
        return failed("cannot read standard input");
    }
    if data.len() > MAX_INPUT {
        return failed(&format!(
            "input is larger than {} MiB; refusing to filter it",
            MAX_INPUT >> 20
        ));
    }
    let result = strip::strip(&data);
    let mut out = io::stdout().lock();
    if out.write_all(&result.output).and_then(|()| out.flush()).is_err() {
        return failed("cannot write standard output");
    }
    report_notices(None, &result.notices);
    ExitCode::SUCCESS
}

/// Notices go only to a terminal, to keep them out of IDE git panes. They
/// name the file when the process filter cleans several.
fn report_notices(path: Option<&str>, notices: &[strip::Notice]) {
    if notices.is_empty() || !io::stderr().is_terminal() {
        return;
    }
    for notice in notices {
        let place = match path {
            Some(path) => format!("{path}:{}", notice.line),
            None => format!("line {}", notice.line),
        };
        say(&format!("{place}: {}", notice.message));
    }
}

fn prepare_git_env() {
    // Hooks may set these relative to where they started; git resolves them
    // against its cwd, and we run git from the top, so make them absolute.
    // git resolves a relative GIT_INDEX_FILE against the top already (`git
    // commit` passes `.git/index`), so leave it.
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR"] {
        if let Some(value) = env::var_os(name).filter(|v| !v.is_empty()) {
            let path = PathBuf::from(&value);
            if !path.is_absolute() {
                if let Ok(cwd) = env::current_dir() {
                    env::set_var(name, git::normpath(&cwd.join(path)));
                }
            }
        }
    }
    for name in PATHSPEC_ENV {
        env::remove_var(name);
    }
}

fn run_command(command: Command) -> Result<ExitCode, Error> {
    match command {
        Command::Strip(path) => strip_command(path),
        Command::Check { target, format, require_filter } => {
            check::run_check(&target, format, require_filter)
        }
        Command::Install(options) => install::install(&options).map(|()| ExitCode::SUCCESS),
        Command::Uninstall(scope) => install::uninstall(scope).map(|()| ExitCode::SUCCESS),
        Command::Status { global } => status::status(global),
    }
}

fn strip_command(path: Option<OsString>) -> Result<ExitCode, Error> {
    let path = path.filter(|p| p != "-");
    let name = match &path {
        Some(path) => path.to_string_lossy().into_owned(),
        None => "<stdin>".to_string(),
    };
    let mut data = Vec::new();
    let read = match &path {
        None => io::stdin().lock().take(MAX_INPUT as u64 + 1).read_to_end(&mut data),
        Some(path) => std::fs::File::open(Path::new(path))
            .and_then(|file| file.take(MAX_INPUT as u64 + 1).read_to_end(&mut data)),
    };
    if let Err(error) = read {
        return Err(Error::env(format!("cannot read {name}: {}", git::strerror(&error))));
    }
    if data.len() > MAX_INPUT {
        return Err(Error::env(format!("{name} is larger than 64 MiB")));
    }
    let result = strip::strip(&data);
    let mut out = io::stdout().lock();
    if let Err(error) = out.write_all(&result.output).and_then(|()| out.flush()) {
        return Err(Error::env(git::strerror(&error)));
    }
    drop(out);
    // Shown as typed, since a backslash is a path character on Windows; only
    // control characters would split the line.
    let name = if name.chars().any(|c| (c as u32) < 0x20 || c == '\x7f') {
        display_path(&git::path_bytes(Path::new(&name)))
    } else {
        name
    };
    let mut err = io::stderr().lock();
    for notice in &result.notices {
        let _ = writeln!(err, "{name}:{}: warning: {}", notice.line, notice.message);
    }
    Ok(ExitCode::SUCCESS)
}

fn status_summary() -> String {
    let diagnosis = match git::find_repo(None) {
        Ok(None) => {
            return "Status: not inside a git repository (see `dotenv-stripout status --global`)."
                .into()
        }
        Ok(Some(_)) => status::diagnose(false),
        Err(error) => Err(error),
    };
    match diagnosis {
        Err(error) => format!("Status: unavailable ({error})."),
        Ok(d) if d.protected => "Status: this repository is protected.".into(),
        Ok(d) => format!(
            "Status: this repository is NOT protected: {}\nRun `dotenv-stripout status` for details.",
            d.problems.first().map(String::as_str).unwrap_or_default()
        ),
    }
}
