//! activemind-utils — common pieces of the `activemind-*` crates.
//!
//! The contract of a tool ([`tool::Tool`]), errors with a stable code, the
//! entity cache port, file persistence, JSON key helpers and Python-style
//! formatting.

pub mod cache;
pub(crate) mod error;
pub mod keys;
pub mod persist;
pub mod pyish;
pub mod tool;

pub use error::{Error, ErrorCode};
