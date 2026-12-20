//! activemind-gads — Google Ads REST client.
//!
//! OAuth auth (refresh token), REST transport (`searchStream` plus generic POST
//! and GET for the non-GAQL services), error shape and GAQL vocabulary; periods,
//! derived metrics and the tools' context ([`AdsContext`]).

pub mod auth;
pub(crate) mod context;
pub mod dates;
pub mod error;
pub mod gaql;
pub mod metrics;
pub mod tools;
pub mod transport;

pub use context::{AdsContext, Context, Market};
