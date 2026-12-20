//! Strip the values from .env files, as the `dotenv-stripout` git filter does.
//!
//! The command itself (install, check, status) is in the binary; this
//! library is the stripper, and the restore that puts saved values back.

#![deny(unsafe_code)]

pub mod restore;
pub mod strip;
