//! A git clean filter that removes the values from .env files.

#![deny(unsafe_code)]

pub mod attributes;
pub mod check;
pub mod git;
pub mod install;
pub mod status;
pub mod strip;

use std::fmt;
use std::io::Write;
use std::process::ExitCode;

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
        emit_err(&format!("    {}", check::display_path(path)));
    }
}
