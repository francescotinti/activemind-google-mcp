//! Database adapters for the entity cache of `activemind-utils`
//! ([`activemind_utils::cache::EntityCache`]). Each driver sits behind a
//! Cargo feature that is off by default: `sqlite`, `postgres`.

#[cfg(feature = "postgres")]
pub mod postgres;
#[cfg(feature = "sqlite")]
pub mod sqlite;
