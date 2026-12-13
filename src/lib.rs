//! Strip the values from .env files, as the `dotenv-stripout` git filter does.
//!
//! The command itself (install, check, status) is in the binary; this
//! library is the stripper alone.

#![deny(unsafe_code)]

pub mod strip;
