//! The command line.
//!
//! Options are spelled in full, as `--opt value` or `--opt=value`; anything
//! else that starts with `-` is an error, so a FILE that does needs `--` first.

use std::ffi::OsString;
use std::io::{self, Write};

use crate::check::{Format, Target};
use crate::install::{InstallOptions, Scope};

const VERSION: &str = env!("CARGO_PKG_VERSION");

pub const USAGE: &str = "usage: dotenv-stripout [-h] [-V] COMMAND ...";
pub const HELP: &str = "
A git filter that strips values from .env files when they are staged, so the
committed file is a template. Run `dotenv-stripout install` in a repository to
set it up.

positional arguments:
  COMMAND
    clean        filter stdin to stdout (what git runs)
    filter-process
                 clean and restore over git's filter protocol (what git runs)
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
/// mutually exclusive. A value must be one of `choices`, unless it is empty.
struct Spec {
    name: &'static str,
    value: bool,
    group: u8,
    choices: &'static [&'static str],
}

const fn flag(name: &'static str, group: u8) -> Spec {
    Spec { name, value: false, group, choices: &[] }
}

const fn takes_value(name: &'static str, group: u8) -> Spec {
    Spec { name, value: true, group, choices: &[] }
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
        name: "filter-process",
        usage: "usage: dotenv-stripout filter-process [-h]",
        help: "Speak git's long-running filter protocol on stdin and stdout: clean as `clean`
does, saving the working file in .git/dotenv-stripout/, and put those values
back when git checks the file out.",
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
        usage: "usage: dotenv-stripout check [-h] [--staged | --rev REV | --range A..B]
                             [--require-filter] [--format FORMAT]",
        help: "Fail (exit 1) if a .env file in the index, in the tree of REV, or in any
commit in a range still holds values. Reads only what git stores, never the
working tree. Prints keys and line numbers, never values.

options:
  --staged          check the index (default)
  --rev REV         check the tree of a commit
  --range A..B      check every .env file that the commits in A..B added or
                    changed (as `git log A..B` lists them)
  --require-filter  also fail if the filter is not installed for this
                    repository
  --format FORMAT   text (default), or github: GitHub Actions annotations",
        options: &[
            flag("--staged", 1),
            takes_value("--rev", 1),
            takes_value("--range", 1),
            flag("--require-filter", 0),
            Spec { name: "--format", value: true, group: 0, choices: &["text", "github"] },
        ],
        positionals: 0,
    },
    Subcommand {
        name: "install",
        usage: "usage: dotenv-stripout install [-h] [--local | --global | --shared]
                               [--portable | --command CMD] [--no-restore]
                               [--if-repo] [--dry-run]",
        help: "Define the filter driver in git config and add the managed attribute block.
Idempotent; rolls back if git does not strip a probe. With no scope flag, in a
repository whose committed .gitattributes already has the current block, it
only defines the driver.

The driver saves your .env files in .git/dotenv-stripout/ when they are
staged, and puts your values back when git checks them out (a pull, switch,
stash or reset), since the committed files have none.

options:
SCOPE
  --portable     record the bare name `dotenv-stripout` (found on PATH when git
                 runs)
  --command CMD  record CMD verbatim
  --no-restore   don't save values or put them back (git then writes the
                 committed template over your .env files)
  --if-repo      exit 0 when not in a git work tree or git is missing; with
                 --shared, verify .gitattributes instead of rewriting it
  --dry-run      show what would change; change nothing",
        options: &[
            flag("--local", 1),
            flag("--global", 1),
            flag("--shared", 1),
            flag("--portable", 2),
            takes_value("--command", 2),
            flag("--no-restore", 0),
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
pub enum Action {
    Filter,
    Process,
    /// No command, at a terminal: show the help and this repository's status.
    Overview,
    /// Help or the version, to print before exiting 0.
    Print(String),
    Run(Command),
}

pub enum Command {
    Strip(Option<OsString>),
    Check { target: Target, format: Format, require_filter: bool },
    Install(InstallOptions),
    Uninstall(Option<Scope>),
    Status { global: bool },
}

/// A usage error: the usage line, then `PROG: error: MESSAGE`; exit 2.
pub struct Usage {
    usage: &'static str,
    prog: String,
    message: String,
}

impl Usage {
    fn top(message: impl Into<String>) -> Usage {
        Usage { usage: USAGE, prog: "dotenv-stripout".into(), message: message.into() }
    }

    pub fn print(&self) {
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

    fn target(&self) -> Target {
        match (self.value("--rev"), self.value("--range")) {
            (Some(rev), _) => Target::Rev(rev),
            (_, Some(range)) => Target::Range(range),
            _ => Target::Staged,
        }
    }

    fn action(self) -> Action {
        let command = match self.command {
            "clean" => return Action::Filter,
            "filter-process" => return Action::Process,
            "strip" => Command::Strip(self.positionals.first().cloned()),
            "check" => Command::Check {
                target: self.target(),
                format: match self.value("--format").as_deref() {
                    Some("github") => Format::Github,
                    _ => Format::Text,
                },
                require_filter: self.has("--require-filter"),
            },
            "install" => Command::Install(InstallOptions {
                scope: self.scope(),
                portable: self.has("--portable"),
                command: self.value("--command"),
                restore: !self.has("--no-restore"),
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

/// Whether `arg` is a positional (or an option's value) rather than an option.
fn is_positional(arg: &str) -> bool {
    arg == "-" || !arg.starts_with('-')
}

fn unrecognized(args: &[String]) -> Usage {
    Usage::top(format!("unrecognized arguments: {}", args.join(" ")))
}

pub fn parse(args: &[OsString]) -> Result<Action, Usage> {
    let mut unknown = Vec::new();
    let mut rest = args.iter();
    let command = loop {
        let Some(arg) = rest.next() else { break None };
        let text = arg.to_string_lossy();
        match &*text {
            "--" => break rest.next(),
            "-h" | "--help" => return Ok(Action::Print(format!("{USAGE}\n{HELP}"))),
            "-V" | "-v" | "--version" => {
                return Ok(Action::Print(format!("dotenv-stripout {VERSION}")))
            }
            _ if is_positional(&text) => break Some(arg),
            _ => unknown.push(text.into_owned()),
        }
    };
    let Some(command) = command else {
        if !unknown.is_empty() {
            return Err(unrecognized(&unknown));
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
    parse_subcommand(sub, rest.cloned().collect(), unknown)
}

fn parse_subcommand(
    sub: &'static Subcommand,
    args: Vec<OsString>,
    mut unknown: Vec<String>,
) -> Result<Action, Usage> {
    let fail = |message: String| Usage {
        usage: sub.usage,
        prog: format!("dotenv-stripout {}", sub.name),
        message,
    };
    let mut parsed = Parsed { command: sub.name, options: Vec::new(), positionals: Vec::new() };
    let mut args = args.into_iter();
    let mut only_positionals = false;
    while let Some(arg) = args.next() {
        let text = arg.to_string_lossy().into_owned();
        if only_positionals || is_positional(&text) {
            if parsed.positionals.len() < sub.positionals {
                parsed.positionals.push(arg);
            } else {
                unknown.push(text);
            }
            continue;
        }
        if text == "--" {
            only_positionals = true;
            continue;
        }
        if text == "-h" || text == "--help" {
            let help = sub.help.replace("SCOPE", SCOPE_HELP);
            return Ok(Action::Print(format!("{}\n\n{help}", sub.usage)));
        }
        let (word, inline) = match text.split_once('=') {
            Some((word, value)) => (word, Some(value.to_string())),
            None => (&*text, None),
        };
        let Some(spec) = sub.options.iter().find(|s| s.name == word) else {
            unknown.push(text);
            continue;
        };
        let name = spec.name;
        let value = match (spec.value, inline) {
            (false, None) => None,
            (false, Some(value)) => {
                return Err(fail(format!("argument {name}: ignored explicit argument '{value}'")))
            }
            (true, Some(value)) => Some(value),
            (true, None) => match args.next().map(|next| next.to_string_lossy().into_owned()) {
                Some(next) if is_positional(&next) => Some(next),
                _ => return Err(fail(format!("argument {name}: expected one argument"))),
            },
        };
        if let Some(value) = value.as_deref().filter(|_| !spec.choices.is_empty()) {
            if !spec.choices.contains(&value) {
                let choices: Vec<String> = spec.choices.iter().map(|c| format!("'{c}'")).collect();
                return Err(fail(format!(
                    "argument {name}: invalid choice: '{value}' (choose from {})",
                    choices.join(", ")
                )));
            }
        }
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
    if !unknown.is_empty() {
        return Err(unrecognized(&unknown));
    }
    Ok(parsed.action())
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
        assert!(matches!(parse_args(&["filter-process"]), Ok(Action::Process)));
        assert!(matches!(
            parse_args(&["install"]),
            Ok(Action::Run(Command::Install(InstallOptions { restore: true, .. })))
        ));
        assert!(matches!(
            parse_args(&["install", "--no-restore"]),
            Ok(Action::Run(Command::Install(InstallOptions { restore: false, .. })))
        ));
        assert!(matches!(parse_args(&["-V"]), Ok(Action::Print(v)) if v.ends_with(VERSION)));
        assert!(matches!(
            parse_args(&["check", "--rev", "HEAD"]),
            Ok(Action::Run(Command::Check { target: Target::Rev(rev), format: Format::Text, require_filter: false }))
                if rev == "HEAD"
        ));
        assert!(matches!(
            parse_args(&["check", "--range=main..HEAD", "--format", "github"]),
            Ok(Action::Run(Command::Check { target: Target::Range(range), format: Format::Github, .. }))
                if range == "main..HEAD"
        ));
        assert!(matches!(
            parse_args(&["check"]),
            Ok(Action::Run(Command::Check { target: Target::Staged, .. }))
        ));
        assert!(matches!(
            parse_args(&["install", "--command=dotenv-stripout --x", "--shared"]),
            Ok(Action::Run(Command::Install(InstallOptions { scope: Some(Scope::Shared), command: Some(c), .. })))
                if c == "dotenv-stripout --x"
        ));
    }

    #[test]
    fn options_are_spelled_in_full() {
        assert_eq!(usage_message(&["uninstall", "--glo"]), "unrecognized arguments: --glo");
        assert_eq!(usage_message(&["--vers"]), "unrecognized arguments: --vers");
    }

    #[test]
    fn a_file_that_starts_with_a_dash_follows_double_dash() {
        assert_eq!(usage_message(&["strip", "-1"]), "unrecognized arguments: -1");
        for name in ["-1", "-x", "--", "-"] {
            assert!(matches!(
                parse_args(&["strip", "--", name]),
                Ok(Action::Run(Command::Strip(Some(path)))) if path == name
            ));
        }
        assert!(matches!(
            parse_args(&["strip", "-"]),
            Ok(Action::Run(Command::Strip(Some(path)))) if path == "-"
        ));
    }

    #[test]
    fn usage_errors() {
        assert!(matches!(parse_args(&["status", "--"]), Ok(Action::Run(Command::Status { .. }))));
        assert_eq!(usage_message(&["status", "x"]), "unrecognized arguments: x");
        assert_eq!(
            usage_message(&["install", "--local", "--global"]),
            "argument --global: not allowed with argument --local"
        );
        assert_eq!(
            usage_message(&["check", "--staged=x"]),
            "argument --staged: ignored explicit argument 'x'"
        );
        assert_eq!(usage_message(&["check", "--rev"]), "argument --rev: expected one argument");
        assert_eq!(
            usage_message(&["check", "--rev", "--staged"]),
            "argument --rev: expected one argument"
        );
        assert!(usage_message(&["frob"]).starts_with("argument COMMAND: invalid choice: 'frob'"));
        assert_eq!(
            usage_message(&["check", "--rev", "HEAD", "--range", "a..b"]),
            "argument --range: not allowed with argument --rev"
        );
        assert_eq!(
            usage_message(&["check", "--format", "json"]),
            "argument --format: invalid choice: 'json' (choose from 'text', 'github')"
        );
    }
}
