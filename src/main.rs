//! The `dotenv-stripout` command.
//!
//! Exit codes: 0 ok; 1 findings, not protected, or refused; 2 usage error;
//! 3 environment error (not a repository, git missing or too old, I/O, too large).

#![forbid(unsafe_code)]

use std::env;
use std::ffi::OsString;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use dotenv_stripout::check::{self, display_path};
use dotenv_stripout::install::{self, InstallOptions, Scope};
use dotenv_stripout::{emit_out, git, status, strip, Error};

const MAX_INPUT: usize = 64 * 1024 * 1024;
const ISSUES: &str = "https://github.com/harrisonpim/dotenv-stripout/issues";
const VERSION: &str = env!("CARGO_PKG_VERSION");
// Global pathspec settings (Magit's `git --literal-pathspecs` exports one to
// hooks) change what this tool's pathspecs select, and git rejects mixing them.
const PATHSPEC_ENV: &[&str] =
    &["GIT_LITERAL_PATHSPECS", "GIT_GLOB_PATHSPECS", "GIT_NOGLOB_PATHSPECS", "GIT_ICASE_PATHSPECS"];

const USAGE: &str = "usage: dotenv-stripout [-h] [-V] COMMAND ...";
const HELP: &str = "
A git filter that strips values from .env files when they are staged, so the
committed file is a template. Run `dotenv-stripout install` in a repository to
set it up.

positional arguments:
  COMMAND
    clean        filter stdin to stdout (what git runs)
    strip        print FILE without its values (never edits it)
    check        fail if staged (or committed) .env files hold values
    install      set up the filter (default: this repository)
    uninstall    remove the filter (default: this repository)
    status       exit 0 if and only if .env files are protected

options:
  -h, --help     show this help message and exit
  -V, --version  show program's version number and exit

With no command and input on a pipe, filters stdin to stdout (what git runs).
Exit codes: 0 ok, 1 findings / not protected / refused, 2 usage error, 3
environment error.";

/// An option a command accepts. Options sharing a nonzero `group` are
/// mutually exclusive.
struct Spec {
    name: &'static str,
    value: bool,
    group: u8,
}

const fn flag(name: &'static str, group: u8) -> Spec {
    Spec { name, value: false, group }
}

struct Subcommand {
    name: &'static str,
    usage: &'static str,
    help: &'static str,
    options: &'static [Spec],
    positionals: usize,
}

const SCOPE_HELP: &str = "  --local        this repository only (.git/info/attributes; the default)
  --global       all your repositories (global git config and attributes)
  --shared       commit the attributes in .gitattributes for your team (driver
                 stays local)";

const COMMANDS: &[Subcommand] = &[
    Subcommand {
        name: "clean",
        usage: "usage: dotenv-stripout clean [-h]",
        help: "Read a .env file on stdin and write it without values.",
        options: &[],
        positionals: 0,
    },
    Subcommand {
        name: "strip",
        usage: "usage: dotenv-stripout strip [-h] [FILE]",
        help: "Print FILE (or stdin) with every value removed, e.g. to write a template:
dotenv-stripout strip .env > .env.example. Never edits FILE. Warnings go to
stderr.

positional arguments:
  FILE        default: stdin",
        options: &[],
        positionals: 1,
    },
    Subcommand {
        name: "check",
        usage: "usage: dotenv-stripout check [-h] [--staged | --rev REV] [--require-filter]",
        help: "Fail (exit 1) if a .env file in the index, or in the tree of REV, still holds
values. Reads only what git stores, never the working tree. Prints keys and
line numbers, never values.

options:
  --staged          check the index (default)
  --rev REV         check the tree of a commit
  --require-filter  also fail if the filter is not installed for this
                    repository",
        options: &[
            flag("--staged", 1),
            Spec { name: "--rev", value: true, group: 1 },
            flag("--require-filter", 0),
        ],
        positionals: 0,
    },
    Subcommand {
        name: "install",
        usage: "usage: dotenv-stripout install [-h] [--local | --global | --shared]
                               [--portable | --command CMD] [--if-repo]
                               [--dry-run]",
        help: "Define the filter driver in git config and add the managed attribute block.
Idempotent; rolls back if git does not strip a probe. With no scope flag, in a
repository whose committed .gitattributes already has the current block, it
only defines the driver.

options:
SCOPE
  --portable     record the bare name `dotenv-stripout` (found on PATH when git
                 runs)
  --command CMD  record CMD verbatim
  --if-repo      exit 0 when not in a git work tree or git is missing; with
                 --shared, verify .gitattributes instead of rewriting it
  --dry-run      show what would change; change nothing",
        options: &[
            flag("--local", 1),
            flag("--global", 1),
            flag("--shared", 1),
            flag("--portable", 2),
            Spec { name: "--command", value: true, group: 2 },
            flag("--if-repo", 0),
            flag("--dry-run", 0),
        ],
        positionals: 0,
    },
    Subcommand {
        name: "uninstall",
        usage: "usage: dotenv-stripout uninstall [-h] [--local | --global | --shared]",
        help: "Remove the managed attribute block, then the filter driver.

options:
SCOPE",
        options: &[flag("--local", 1), flag("--global", 1), flag("--shared", 1)],
        positionals: 0,
    },
    Subcommand {
        name: "status",
        usage: "usage: dotenv-stripout status [-h] [--global]",
        help: "Check that the filter is effectively installed: a runnable command,
required=true, attributes that select it, and a probe that git strips. Exit 0
if protected, else 1. Never changes anything.

options:
  --global    check your global setup, outside any repository",
        options: &[flag("--global", 0)],
        positionals: 0,
    },
];

/// What a command line asks for.
enum Action {
    Filter,
    /// No command, at a terminal: show the help and this repository's status.
    Overview,
    /// Help or the version, to print before exiting 0.
    Print(String),
    Run(Command),
}

enum Command {
    Strip(Option<OsString>),
    Check { rev: Option<String>, require_filter: bool },
    Install(InstallOptions),
    Uninstall(Option<Scope>),
    Status { global: bool },
}

/// A usage error, printed as argparse prints one; exit 2.
struct Usage {
    usage: &'static str,
    prog: String,
    message: String,
}

impl Usage {
    fn top(message: impl Into<String>) -> Usage {
        Usage { usage: USAGE, prog: "dotenv-stripout".into(), message: message.into() }
    }

    fn print(&self) {
        let _ = writeln!(io::stderr(), "{}\n{}: error: {}", self.usage, self.prog, self.message);
    }
}

/// A subcommand's options and positionals, before they mean anything.
struct Parsed {
    command: &'static str,
    options: Vec<(&'static str, Option<String>)>,
    positionals: Vec<OsString>,
}

impl Parsed {
    fn has(&self, name: &str) -> bool {
        self.options.iter().any(|(n, _)| *n == name)
    }

    fn value(&self, name: &str) -> Option<String> {
        self.options.iter().rev().find(|(n, _)| *n == name).and_then(|(_, v)| v.clone())
    }

    fn scope(&self) -> Option<Scope> {
        self.options.iter().rev().find_map(|(name, _)| match *name {
            "--local" => Some(Scope::Local),
            "--global" => Some(Scope::Global),
            "--shared" => Some(Scope::Shared),
            _ => None,
        })
    }

    fn action(self) -> Action {
        let command = match self.command {
            "clean" => return Action::Filter,
            "strip" => Command::Strip(self.positionals.first().cloned()),
            "check" => Command::Check {
                rev: self.value("--rev"),
                require_filter: self.has("--require-filter"),
            },
            "install" => Command::Install(InstallOptions {
                scope: self.scope(),
                portable: self.has("--portable"),
                command: self.value("--command"),
                if_repo: self.has("--if-repo"),
                dry_run: self.has("--dry-run"),
            }),
            "uninstall" => Command::Uninstall(self.scope()),
            "status" => Command::Status { global: self.has("--global") },
            other => unreachable!("{other}"),
        };
        Action::Run(command)
    }
}

fn main() -> ExitCode {
    std::panic::set_hook(Box::new(|_| {
        // No details: a panic message could quote what was being parsed.
        let _ =
            writeln!(io::stderr(), "dotenv-stripout: internal error; please report it at {ISSUES}");
    }));
    run(env::args_os().skip(1).collect())
}

fn run(args: Vec<OsString>) -> ExitCode {
    // git runs the filter once per staged file, so it skips everything else.
    if (args.len() == 1 && args[0] == "clean") || (args.is_empty() && !io::stdin().is_terminal()) {
        return run_filter();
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

/// The clean filter, stdin to stdout. Notices go only to a terminal, to keep
/// them out of IDE git panes.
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
    if !result.notices.is_empty() && io::stderr().is_terminal() {
        for notice in &result.notices {
            say(&format!("line {}: {}", notice.line, notice.message));
        }
    }
    ExitCode::SUCCESS
}

/// The option `arg` names: exact, or a unique prefix (as argparse allows).
fn find_option<'a>(arg: &str, names: &[&'a str]) -> Result<Option<&'a str>, String> {
    if let Some(name) = names.iter().find(|n| **n == arg) {
        return Ok(Some(name));
    }
    if !arg.starts_with("--") {
        return Ok(None);
    }
    let found: Vec<&str> = names.iter().copied().filter(|n| n.starts_with(arg)).collect();
    match found[..] {
        [] => Ok(None),
        [name] => Ok(Some(name)),
        _ => Err(format!("ambiguous option: {arg} could match {}", found.join(", "))),
    }
}

/// Whether argparse would read `arg` as a positional (or an option's value)
/// rather than as an option: negative numbers and words with spaces count.
fn looks_positional(arg: &str, names: &[&str]) -> bool {
    if !arg.starts_with('-') || arg == "-" {
        return true;
    }
    let word = arg.split_once('=').map_or(arg, |(word, _)| word);
    if names.contains(&arg) || names.contains(&word) {
        return false;
    }
    if arg.starts_with("--") && names.iter().any(|n| n.starts_with(word)) {
        return false;
    }
    is_negative_number(arg) || arg.contains(' ')
}

/// argparse's `^-\d+$|^-\d*\.\d+$`.
fn is_negative_number(arg: &str) -> bool {
    let Some(number) = arg.strip_prefix('-') else { return false };
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    match number.split_once('.') {
        None => !number.is_empty() && digits(number),
        Some((whole, fraction)) => digits(whole) && !fraction.is_empty() && digits(fraction),
    }
}

fn parse(args: &[OsString]) -> Result<Action, Usage> {
    let mut unrecognized = Vec::new();
    let mut rest = args.iter();
    let top_names = ["--help", "--version", "-h", "-V", "-v"];
    let command = loop {
        let Some(arg) = rest.next() else { break None };
        let text = arg.to_string_lossy();
        if text == "--" {
            break rest.next();
        }
        if looks_positional(&text, &top_names) {
            break Some(arg);
        }
        match find_option(&text, &top_names) {
            Ok(Some("--help" | "-h")) => return Ok(Action::Print(format!("{USAGE}\n{HELP}"))),
            Ok(Some(_)) => return Ok(Action::Print(format!("dotenv-stripout {VERSION}"))),
            Ok(None) => unrecognized.push(text.into_owned()),
            Err(message) => return Err(Usage::top(message)),
        }
    };
    let Some(command) = command else {
        if !unrecognized.is_empty() {
            return Err(Usage::top(format!("unrecognized arguments: {}", unrecognized.join(" "))));
        }
        return Ok(Action::Overview);
    };
    let name = command.to_string_lossy();
    let Some(sub) = COMMANDS.iter().find(|c| c.name == name) else {
        let choices: Vec<String> = COMMANDS.iter().map(|c| format!("'{}'", c.name)).collect();
        return Err(Usage::top(format!(
            "argument COMMAND: invalid choice: '{name}' (choose from {})",
            choices.join(", ")
        )));
    };
    parse_subcommand(sub, rest.cloned().collect(), unrecognized)
}

fn parse_subcommand(
    sub: &'static Subcommand,
    args: Vec<OsString>,
    mut unrecognized: Vec<String>,
) -> Result<Action, Usage> {
    let fail = |message: String| Usage {
        usage: sub.usage,
        prog: format!("dotenv-stripout {}", sub.name),
        message,
    };
    let mut names: Vec<&str> = sub.options.iter().map(|s| s.name).collect();
    names.extend(["--help", "-h"]);
    let mut parsed = Parsed { command: sub.name, options: Vec::new(), positionals: Vec::new() };
    let mut args = args.into_iter();
    let mut only_positionals = false;
    while let Some(arg) = args.next() {
        let text = arg.to_string_lossy().into_owned();
        if only_positionals || looks_positional(&text, &names) {
            if parsed.positionals.len() < sub.positionals {
                parsed.positionals.push(arg);
            } else {
                unrecognized.push(text);
            }
            continue;
        }
        if text == "--" {
            only_positionals = true;
            if sub.positionals == 0 {
                unrecognized.push(text); // as argparse reports it
            }
            continue;
        }
        if text == "-h" || find_option(&text, &["--help"]) == Ok(Some("--help")) {
            let help = sub.help.replace("SCOPE", SCOPE_HELP);
            return Ok(Action::Print(format!("{}\n\n{help}", sub.usage)));
        }
        let (word, inline) = match text.split_once('=') {
            Some((word, value)) if word.starts_with("--") => {
                (word.to_string(), Some(value.to_string()))
            }
            _ => (text.clone(), None),
        };
        let name = match find_option(&word, &names[..sub.options.len()]) {
            Ok(Some(name)) => name,
            Ok(None) => {
                unrecognized.push(text);
                continue;
            }
            Err(message) => return Err(fail(message)),
        };
        let spec = sub.options.iter().find(|s| s.name == name).expect("known option");
        let value = match (spec.value, inline) {
            (false, None) => None,
            (false, Some(value)) => {
                return Err(fail(format!("argument {name}: ignored explicit argument '{value}'")))
            }
            (true, Some(value)) => Some(value),
            (true, None) => match args.next() {
                Some(next) if looks_positional(&next.to_string_lossy(), &names) => {
                    Some(next.to_string_lossy().into_owned())
                }
                _ => return Err(fail(format!("argument {name}: expected one argument"))),
            },
        };
        if spec.group != 0 {
            let clash = parsed.options.iter().find(|(other, _)| {
                *other != name
                    && sub.options.iter().any(|s| s.name == *other && s.group == spec.group)
            });
            if let Some((other, _)) = clash {
                return Err(fail(format!("argument {name}: not allowed with argument {other}")));
            }
        }
        parsed.options.push((name, value));
    }
    if !unrecognized.is_empty() {
        return Err(Usage::top(format!("unrecognized arguments: {}", unrecognized.join(" "))));
    }
    Ok(parsed.action())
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
        Command::Check { rev, require_filter } => check::run_check(rev.as_deref(), require_filter),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<Action, Usage> {
        parse(&args.iter().map(OsString::from).collect::<Vec<_>>())
    }

    fn usage_message(args: &[&str]) -> String {
        match parse_args(args) {
            Err(usage) => usage.message,
            Ok(_) => panic!("{args:?} parsed"),
        }
    }

    #[test]
    fn commands_and_options() {
        assert!(matches!(parse_args(&[]), Ok(Action::Overview)));
        assert!(matches!(parse_args(&["clean"]), Ok(Action::Filter)));
        assert!(matches!(parse_args(&["-V"]), Ok(Action::Print(v)) if v.ends_with(VERSION)));
        assert!(matches!(
            parse_args(&["check", "--rev", "HEAD"]),
            Ok(Action::Run(Command::Check { rev: Some(rev), require_filter: false })) if rev == "HEAD"
        ));
        // a unique prefix names an option, as in argparse
        assert!(matches!(
            parse_args(&["uninstall", "--glo"]),
            Ok(Action::Run(Command::Uninstall(Some(Scope::Global))))
        ));
    }

    #[test]
    fn arguments_that_look_like_options() {
        for name in ["-1", "-.5", "- spaced"] {
            assert!(matches!(
                parse_args(&["strip", name]),
                Ok(Action::Run(Command::Strip(Some(path)))) if path == name
            ));
        }
        assert!(matches!(
            parse_args(&["strip", "--", "-x"]),
            Ok(Action::Run(Command::Strip(Some(path)))) if path == "-x"
        ));
        assert_eq!(usage_message(&["strip", "-1."]), "unrecognized arguments: -1.");
    }

    #[test]
    fn usage_errors() {
        assert_eq!(usage_message(&["status", "--"]), "unrecognized arguments: --");
        assert_eq!(
            usage_message(&["install", "--local", "--global"]),
            "argument --global: not allowed with argument --local"
        );
        assert_eq!(
            usage_message(&["check", "--staged=x"]),
            "argument --staged: ignored explicit argument 'x'"
        );
        assert_eq!(usage_message(&["check", "--rev"]), "argument --rev: expected one argument");
        assert!(usage_message(&["frob"]).starts_with("argument COMMAND: invalid choice: 'frob'"));
    }
}
