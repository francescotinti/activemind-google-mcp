//! GSC (Google Search Console) — read-only REST transport.
//!
//! Auth and the OAuth client are shared in [`activemind_gauth`]: this crate holds the Search Console specialisation — the
//! minted scope is `webmasters.readonly`, so this transport cannot mutate GSC by
//! construction.
//!
//! Two surfaces: Webmasters API v3 (sites, sitemaps, search analytics) and URL
//! Inspection API v1 (single endpoint `urlInspection/index:inspect`).

use activemind_utils::Error;
use std::fmt::Write as _;

use serde_json::Value;

use activemind_gauth::{GoogleAuth, GoogleRest};

pub mod tools;

/// What a Search Console tool asks of its context.
pub trait GscContext {
    /// The transport of the context (fails when credentials are missing).
    fn gsc(&self) -> Result<&dyn GscTransport, Error>;
    /// Today's date (relative periods start from here).
    fn today(&self) -> chrono::NaiveDate;
}

const API_BASE: &str = "https://searchconsole.googleapis.com/webmasters/v3";
const INSPECT_URL: &str = "https://searchconsole.googleapis.com/v1/urlInspection/index:inspect";
const READONLY_SCOPE: &str = "https://www.googleapis.com/auth/webmasters.readonly";

/// FULL percent-encoding of `siteUrl` for use in paths (no character is left
/// as safe): GSC properties are `sc-domain:example.com` or
/// `https://www.example.com/`, and `:`/`/` must be encoded too.
pub(crate) fn percent_encode_site(site: &str) -> String {
    let mut out = String::with_capacity(site.len() * 3);
    for b in site.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(b));
            }
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

/// Injectable GSC transport (stubbed in the tool tests).
pub trait GscTransport: Send + Sync {
    /// GET on the Webmasters API (`path` relative to `/webmasters/v3`).
    fn api_get(&self, path: &str) -> Result<Value, Error>;
    /// POST on the Webmasters API (`path` relative to `/webmasters/v3`).
    fn api_post(&self, path: &str, body: &Value) -> Result<Value, Error>;
    /// POST on the URL Inspection v1 endpoint.
    fn inspect(&self, body: &Value) -> Result<Value, Error>;
}

pub struct GscRest {
    rest: GoogleRest,
}

impl GscRest {
    pub fn new(auth: GoogleAuth) -> Result<Self, Error> {
        Ok(Self {
            rest: GoogleRest::new(auth, READONLY_SCOPE, "GSC")?,
        })
    }
}

impl GscTransport for GscRest {
    fn api_get(&self, path: &str) -> Result<Value, Error> {
        self.rest
            .request(reqwest::Method::GET, &format!("{API_BASE}/{path}"), None)
    }

    fn api_post(&self, path: &str, body: &Value) -> Result<Value, Error> {
        self.rest.request(
            reqwest::Method::POST,
            &format!("{API_BASE}/{path}"),
            Some(body),
        )
    }

    fn inspect(&self, body: &Value) -> Result<Value, Error> {
        self.rest
            .request(reqwest::Method::POST, INSPECT_URL, Some(body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_sc_domain() {
        assert_eq!(
            percent_encode_site("sc-domain:example.com"),
            "sc-domain%3Aexample.com"
        );
    }

    #[test]
    fn encode_url_property() {
        assert_eq!(
            percent_encode_site("https://www.example.com/"),
            "https%3A%2F%2Fwww.example.com%2F"
        );
    }

    #[test]
    fn encode_preserves_unreserved() {
        assert_eq!(percent_encode_site("Ab9-_.~"), "Ab9-_.~");
    }
}
