//! A git clean filter that removes the values from .env files.

pub mod check;
pub mod git;
pub mod install;
pub mod strip;

use std::io::Write;

/// Why a command failed, and its exit code: 1 refused, 3 environment error.
#[derive(Debug)]
pub struct Error {
    pub message: String,
    pub code: i32,
}

impl Error {
    pub fn env(message: impl Into<String>) -> Error {
        Error { message: message.into(), code: 3 }
    }

    pub fn refused(message: impl Into<String>) -> Error {
        Error { message: message.into(), code: 1 }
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
