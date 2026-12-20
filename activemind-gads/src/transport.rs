//! Google Ads REST transport: OAuth refresh with a thread-safe cache,
//! developer-token/login-customer-id headers, a single retry on 401.
//!
//! The `AdsTransport` trait is the testability seam: tools receive
//! `Arc<dyn AdsTransport>` and tests stub it.
//! `search_stream` is sugar over `post`: a single place for auth and retry.

use activemind_utils::{Error, ErrorCode};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::auth::Auth;

/// Pinned API version.
pub const API_VERSION: &str = "v25";

const TOKEN_SKEW: Duration = Duration::from_mins(1);

pub trait AdsTransport: Send + Sync {
    fn search_stream(&self, customer_id: &str, gaql: &str) -> Result<Value, Error>;
    /// Customer id of the manager account (login-customer-id), on which
    /// manager-level GAQL runs. Normalized without dashes.
    /// Empty by default for test stubs that do not use it.
    fn login_customer_id(&self) -> String {
        String::new()
    }
    /// POST to a path relative to the base `https://googleads.googleapis.com/{API_VERSION}/`,
    /// e.g. `customers/123:generateKeywordForecastMetrics`.
    fn post(&self, path: &str, body: &Value) -> Result<Value, Error>;
    /// GET on a relative path, e.g. `googleAdsFields/campaign.id`.
    fn get(&self, path: &str) -> Result<Value, Error>;
}

/// Message of every call made without Google Ads credentials.
pub const ADS_NOT_CONNECTED: &str =
    "Google Ads credentials not connected: complete the workspace connection";

/// Transport for a host that has NOT connected Google Ads yet: the host must
/// still start and every tool that talks to Google Ads answers with a clear
/// error instead of failing at startup.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnconfiguredAds;

impl AdsTransport for UnconfiguredAds {
    fn search_stream(&self, _customer_id: &str, _gaql: &str) -> Result<Value, Error> {
        Err(Error::new(ErrorCode::NotConnected, ADS_NOT_CONNECTED))
    }

    fn post(&self, _path: &str, _body: &Value) -> Result<Value, Error> {
        Err(Error::not_connected(ADS_NOT_CONNECTED))
    }

    fn get(&self, _path: &str) -> Result<Value, Error> {
        Err(Error::not_connected(ADS_NOT_CONNECTED))
    }
}

#[derive(Clone)]
pub struct GadsRest {
    http: reqwest::blocking::Client,
    auth: Arc<Auth>,
    token: Arc<Mutex<Option<(String, Instant)>>>,
}

impl GadsRest {
    pub fn new(auth: Auth) -> Result<Self, Error> {
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| Error::io(e.to_string()))?;
        Ok(Self {
            http,
            auth: Arc::new(auth),
            token: Arc::new(Mutex::new(None)),
        })
    }

    fn access_token(&self, force_refresh: bool) -> Result<String, Error> {
        let mut guard = self
            .token
            .lock()
            .map_err(|_| Error::unclassified("token lock poisoned"))?;
        if !force_refresh {
            if let Some((tok, exp)) = guard.as_ref() {
                if Instant::now() < *exp {
                    return Ok(tok.clone());
                }
            }
        }
        let resp: Value = self
            .http
            .post("https://oauth2.googleapis.com/token")
            .form(&[
                ("grant_type", "refresh_token"),
                ("client_id", &self.auth.client_id),
                ("client_secret", &self.auth.client_secret),
                ("refresh_token", &self.auth.refresh_token),
            ])
            .send()
            .map_err(|e| activemind_gauth::net_error("token endpoint", &e))?
            .error_for_status()
            .map_err(|e| {
                Error::new(
                    ErrorCode::TokenRejected,
                    format!("token refresh rejected: {e}"),
                )
            })?
            .json()
            .map_err(|e| Error::upstream(format!("non-JSON token response: {e}")))?;
        let tok = resp["access_token"]
            .as_str()
            .ok_or("access_token missing from the OAuth response")
            .map_err(Error::upstream)?
            .to_string();
        let ttl = resp["expires_in"].as_u64().unwrap_or(3600);
        *guard = Some((
            tok.clone(),
            (Instant::now() + Duration::from_secs(ttl))
                .checked_sub(TOKEN_SKEW)
                .unwrap(),
        ));
        Ok(tok)
    }

    fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, Error> {
        let url = format!("https://googleads.googleapis.com/{API_VERSION}/{path}");
        for attempt in 0..2 {
            let token = self.access_token(attempt > 0)?;
            let mut req = self
                .http
                .request(method.clone(), &url)
                .bearer_auth(&token)
                .header("developer-token", &self.auth.developer_token);
            // Without a manager account (`customers:listAccessibleCustomers` on a
            // first connection) the header is not sent: Google rejects
            // an empty `login-customer-id`.
            if !self.auth.login_customer_id.is_empty() {
                req = req.header("login-customer-id", &self.auth.login_customer_id);
            }
            if let Some(b) = body {
                req = req.json(b);
            }
            let resp = req
                .send()
                .map_err(|e| activemind_gauth::net_error(path, &e))?;
            let status = resp.status();
            if status.as_u16() == 401 && attempt == 0 {
                continue; // token expired under us: force a refresh and retry once
            }
            let payload: Value = resp.json().map_err(|e| {
                Error::upstream(format!("{path}: non-JSON response (HTTP {status}): {e}"))
            })?;
            if !status.is_success() {
                return Err(Error::new(
                    ErrorCode::from_http_status(status.as_u16()),
                    format!("Google Ads API HTTP {status}: {payload}"),
                )
                .with_detail(crate::error::failure_detail(&payload)));
            }
            return Ok(payload);
        }
        unreachable!()
    }
}

/// `GET customers:listAccessibleCustomers`: the customer ids directly
/// accessible with the user's refresh token (manager accounts included),
/// WITHOUT `login-customer-id`. Returns the numeric ids (from `customers/<id>`).
pub fn list_accessible_customers(t: &dyn AdsTransport) -> Result<Vec<String>, Error> {
    let body = t.get("customers:listAccessibleCustomers")?;
    let mut ids: Vec<String> = body["resourceNames"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| s.strip_prefix("customers/").unwrap_or(s).to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    ids.sort();
    ids.dedup();
    Ok(ids)
}

/// Flattens the searchStream chunks into the vector of RAW `results` (REST
/// camelCase, no key conversion). Handles an array of chunks, a single
/// object (`search` shape) and a null body.
pub fn results_from_chunks(body: &Value) -> Result<Vec<Value>, Error> {
    let chunks: Vec<&Value> = match body {
        Value::Array(a) => a.iter().collect(),
        Value::Object(_) => vec![body],
        Value::Null => vec![],
        _ => return Err(Error::upstream("unexpected searchStream response")),
    };
    let mut rows: Vec<Value> = Vec::new();
    for chunk in chunks {
        if let Some(results) = chunk["results"].as_array() {
            rows.extend(results.iter().cloned());
        }
    }
    Ok(rows)
}

impl AdsTransport for GadsRest {
    fn search_stream(&self, customer_id: &str, gaql: &str) -> Result<Value, Error> {
        self.post(
            &format!("customers/{customer_id}/googleAds:searchStream"),
            &json!({ "query": gaql }),
        )
    }

    fn login_customer_id(&self) -> String {
        self.auth.login_customer_id.replace('-', "")
    }

    fn post(&self, path: &str, body: &Value) -> Result<Value, Error> {
        self.request(reqwest::Method::POST, path, Some(body))
    }

    fn get(&self, path: &str) -> Result<Value, Error> {
        self.request(reqwest::Method::GET, path, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fake transport that records the GET paths and answers with a fixed body
    /// (`list_accessible_customers`).
    struct FakeGet {
        body: Value,
        calls: std::sync::Mutex<Vec<String>>,
    }

    impl AdsTransport for FakeGet {
        fn search_stream(&self, _c: &str, _g: &str) -> Result<Value, Error> {
            Ok(serde_json::json!([]))
        }
        fn post(&self, _p: &str, _b: &Value) -> Result<Value, Error> {
            Err("no post".into())
        }
        fn get(&self, path: &str) -> Result<Value, Error> {
            self.calls.lock().unwrap().push(path.to_string());
            if self.body.is_null() {
                Err("401 UNAUTHENTICATED".into())
            } else {
                Ok(self.body.clone())
            }
        }
    }

    #[test]
    fn list_accessible_customers_without_mcc_sorts_and_dedups() {
        let t = FakeGet {
            body: serde_json::json!({
                "resourceNames": ["customers/9999999999", "customers/1234567890",
                                   "customers/1234567890", "", "customers/"]
            }),
            calls: std::sync::Mutex::new(vec![]),
        };
        let ids = list_accessible_customers(&t).unwrap();
        assert_eq!(ids, vec!["1234567890", "9999999999"]);
        assert_eq!(
            t.calls.lock().unwrap().as_slice(),
            ["customers:listAccessibleCustomers"]
        );
        // Body without `resourceNames` → empty list, not an error.
        let empty = FakeGet {
            body: serde_json::json!({}),
            calls: std::sync::Mutex::new(vec![]),
        };
        assert!(list_accessible_customers(&empty).unwrap().is_empty());
        // Transport error propagated.
        let broken = FakeGet {
            body: Value::Null,
            calls: std::sync::Mutex::new(vec![]),
        };
        assert!(list_accessible_customers(&broken)
            .unwrap_err()
            .message
            .contains("UNAUTHENTICATED"));
    }
}
