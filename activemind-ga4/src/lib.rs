//! GA4 (Google Analytics) — read-only REST transport.
//!
//! Auth and the OAuth client are shared in [`activemind_gauth`]: this crate only
//! holds the GA4 specialisation — the minted scope is `analytics.readonly` (so
//! this transport cannot mutate GA4 by construction) and the two REST hosts:
//! Admin API v1beta (account/property metadata) and Data API v1beta (reports).

use activemind_utils::{Error, ErrorCode};
use serde_json::Value;

use activemind_gauth::{GoogleAuth, GoogleRest};

pub mod tools;

/// What a GA4 tool asks of its context.
pub trait Ga4Context {
    /// The GA4 transport of the context (fails when credentials are missing).
    fn ga4(&self) -> Result<&dyn Ga4Transport, Error>;
}

const ADMIN_BASE: &str = "https://analyticsadmin.googleapis.com/v1beta";
/// Admin API v1alpha: resources not yet promoted to beta (GA4 audiences,
/// `properties/{id}/audiences`, exist ONLY here). Same read-only token: listing
/// does not require the edit scope.
const ADMIN_ALPHA_BASE: &str = "https://analyticsadmin.googleapis.com/v1alpha";
const DATA_BASE: &str = "https://analyticsdata.googleapis.com/v1beta";
const READONLY_SCOPE: &str = "https://www.googleapis.com/auth/analytics.readonly";

/// Injectable GA4 transport (stubbed in the tool tests).
pub trait Ga4Transport: Send + Sync {
    /// GET on the Admin API (`path` relative to `/v1beta`, query included).
    fn admin_get(&self, path: &str) -> Result<Value, Error>;
    /// GET on the Admin API v1alpha (`path` relative to `/v1alpha`). Default:
    /// unsupported, so existing stubs stay valid.
    fn admin_get_alpha(&self, path: &str) -> Result<Value, Error> {
        Err(Error::new(
            ErrorCode::PermissionDenied,
            format!("GA4 Admin API v1alpha not supported by this transport ({path})"),
        ))
    }
    /// POST on the Data API (`path` relative to `/v1beta`) with a JSON body.
    fn data_post(&self, path: &str, body: &Value) -> Result<Value, Error>;
}

pub struct Ga4Rest {
    rest: GoogleRest,
}

impl Ga4Rest {
    pub fn new(auth: GoogleAuth) -> Result<Self, Error> {
        Ok(Self {
            rest: GoogleRest::new(auth, READONLY_SCOPE, "GA4")?,
        })
    }
}

impl Ga4Transport for Ga4Rest {
    fn admin_get(&self, path: &str) -> Result<Value, Error> {
        self.rest
            .request(reqwest::Method::GET, &format!("{ADMIN_BASE}/{path}"), None)
    }

    fn admin_get_alpha(&self, path: &str) -> Result<Value, Error> {
        self.rest.request(
            reqwest::Method::GET,
            &format!("{ADMIN_ALPHA_BASE}/{path}"),
            None,
        )
    }

    fn data_post(&self, path: &str, body: &Value) -> Result<Value, Error> {
        self.rest.request(
            reqwest::Method::POST,
            &format!("{DATA_BASE}/{path}"),
            Some(body),
        )
    }
}
