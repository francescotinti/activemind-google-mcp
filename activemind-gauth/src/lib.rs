//! activemind-gauth — Google OAuth shared by the `activemind-*` crates.
//!
//! Loader for user credentials (`client_id`, `client_secret`,
//! `refresh_token`), REST client with a token cache and one retry on 401,
//! authorization-code exchange and a check of a refresh token.
//! Each [`GoogleRest`] requests its token for ONE scope: the token endpoint
//! narrows it to that, so a client created read-only cannot write even if
//! the refresh token carries wider scopes.

use activemind_utils::{Error, ErrorCode};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;

const TOKEN_SKEW: Duration = Duration::from_mins(1);

/// The error of a request that never got an answer: `timeout` when the wait
/// ran out, `io_error` for any other network failure.
pub fn net_error(what: impl std::fmt::Display, e: &reqwest::Error) -> Error {
    let code = if e.is_timeout() {
        ErrorCode::Timeout
    } else {
        ErrorCode::IoError
    };
    Error::new(code, format!("{what}: {e}"))
}

/// Scalar value (string or number) of a key in a credentials YAML.
pub fn yaml_str(v: &serde_yaml::Value, key: &str) -> Result<String, Error> {
    match &v[key] {
        serde_yaml::Value::String(s) => Ok(s.clone()),
        serde_yaml::Value::Number(n) => Ok(n.to_string()),
        _ => Err(Error::not_connected(format!(
            "key '{key}' missing or not a scalar in auth YAML"
        ))),
    }
}

#[derive(Debug, Clone)]
pub struct GoogleAuth {
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
}

/// Loads the Google OAuth credentials. Extra keys in the file (`account`,
/// `scopes`, ...) are ignored: only the three of the grant are needed here.
pub fn load_google_auth(path: &Path) -> Result<GoogleAuth, Error> {
    let p = path.display();
    if !path.exists() {
        return Err(Error::new(
            ErrorCode::NotConnected,
            format!("Google OAuth credentials (GA4/GTM/GSC) not found in {p}: complete the Google OAuth consent and save the credentials there."),
        ));
    }
    let raw = std::fs::read_to_string(path).map_err(|e| {
        Error::not_connected(format!("cannot read Google OAuth credentials ({p}): {e}"))
    })?;
    let v: serde_yaml::Value = serde_yaml::from_str(&raw).map_err(|e| {
        Error::not_connected(format!("invalid Google OAuth credentials ({p}): {e}"))
    })?;
    Ok(GoogleAuth {
        client_id: yaml_str(&v, "client_id")?,
        client_secret: yaml_str(&v, "client_secret")?,
        refresh_token: yaml_str(&v, "refresh_token")?,
    })
}

/// REST client with the refresh-token grant, a token cache (1 min skew) and a
/// single retry on 401. `scope` is the (read-only) scope minted for every
/// access token; `label` appears in error messages (e.g. "GA4", "GSC").
pub struct GoogleRest {
    auth: GoogleAuth,
    http: reqwest::blocking::Client,
    token: Mutex<Option<(String, Instant)>>,
    scope: &'static str,
    label: &'static str,
}

impl GoogleRest {
    pub fn new(auth: GoogleAuth, scope: &'static str, label: &'static str) -> Result<Self, Error> {
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| Error::io(e.to_string()))?;
        Ok(Self {
            auth,
            http,
            token: Mutex::new(None),
            scope,
            label,
        })
    }

    /// The scope this client requests its token for.
    pub const fn scope(&self) -> &'static str {
        self.scope
    }

    fn access_token(&self, force_refresh: bool) -> Result<String, Error> {
        let label = self.label;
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
                // Structural narrowing: a read-only client gets a read-only token.
                ("scope", self.scope),
            ])
            .send()
            .map_err(|e| net_error(format_args!("token endpoint {label}"), &e))?
            .error_for_status()
            .map_err(|e| {
                Error::new(
                    ErrorCode::TokenRejected,
                    format!("token refresh {label} rejected: {e}"),
                )
            })?
            .json()
            .map_err(|e| Error::upstream(format!("token endpoint {label}: non-JSON body: {e}")))?;
        let tok = resp["access_token"]
            .as_str()
            .ok_or_else(|| format!("access_token missing from the OAuth response ({label})"))
            .map_err(Error::upstream)?
            .to_string();
        let ttl = resp["expires_in"].as_u64().unwrap_or(3600);
        let deadline = (Instant::now() + Duration::from_secs(ttl))
            .checked_sub(TOKEN_SKEW)
            .ok_or_else(|| format!("expires_in too short for the token skew {label}"))
            .map_err(Error::upstream)?;
        *guard = Some((tok.clone(), deadline));
        Ok(tok)
    }

    pub fn request(
        &self,
        method: reqwest::Method,
        url: &str,
        body: Option<&Value>,
    ) -> Result<Value, Error> {
        let label = self.label;
        let text = self.request_text(method, url, body)?;
        serde_json::from_str(&text)
            .map_err(|e| Error::upstream(format!("non-JSON {label} response: {e}")))
    }

    /// Like [`Self::request`] but returns the body as it is (text): for endpoints
    /// that answer with a non-JSON body.
    pub fn request_text(
        &self,
        method: reqwest::Method,
        url: &str,
        body: Option<&Value>,
    ) -> Result<String, Error> {
        self.send(method, url, body, None)
    }

    /// Like [`Self::request`] but with an already built body and its content
    /// type (for a request with a non-JSON body).
    pub fn request_raw(
        &self,
        method: reqwest::Method,
        url: &str,
        content_type: &str,
        body: &str,
    ) -> Result<Value, Error> {
        let label = self.label;
        let text = self.send(method, url, None, Some((content_type, body)))?;
        serde_json::from_str(&text)
            .map_err(|e| Error::upstream(format!("non-JSON {label} response: {e}")))
    }

    fn send(
        &self,
        method: reqwest::Method,
        url: &str,
        body: Option<&Value>,
        raw: Option<(&str, &str)>,
    ) -> Result<String, Error> {
        let label = self.label;
        let mut last_err = Error::unclassified("");
        for attempt in 0..2 {
            let token = self.access_token(attempt > 0)?;
            let mut req = self.http.request(method.clone(), url).bearer_auth(&token);
            if let Some(b) = body {
                req = req.json(b);
            }
            if let Some((content_type, text)) = raw {
                req = req
                    .header(reqwest::header::CONTENT_TYPE, content_type)
                    .body(text.to_string());
            }
            let resp = req
                .send()
                .map_err(|e| net_error(format_args!("{label} API"), &e))?;
            let status = resp.status();
            let text = resp.text().map_err(|e| Error::upstream(e.to_string()))?;
            if status.as_u16() == 401 && attempt == 0 {
                last_err = Error::new(
                    ErrorCode::Unauthenticated,
                    format!("{label} API HTTP {status}: {text}"),
                );
                continue;
            }
            if !status.is_success() {
                return Err(Error::new(
                    ErrorCode::from_http_status(status.as_u16()),
                    format!("{label} API HTTP {status}: {text}"),
                ));
            }
            return Ok(text);
        }
        Err(last_err)
    }
}

/// Tokens returned by the authorization-code exchange.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenSet {
    pub refresh_token: String,
    pub access_token: String,
    pub expires_in: u64,
    pub scope: String,
}

/// The `code → token` exchange (`authorization_code` grant): a trait so that
/// tests can stub Google's endpoint (`OAuthCodeExchange` is the real impl).
pub trait OAuthExchange: Send + Sync {
    fn exchange_code(
        &self,
        client_id: &str,
        client_secret: &str,
        code: &str,
        redirect_uri: &str,
    ) -> Result<TokenSet, Error>;
}

/// Percent-encoding of query parameters (RFC 3986 unreserved characters pass through).
pub fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Google consent URL with the chosen scopes, joined by a space
/// (encoded as `%20`).
pub fn authorize_url_for(
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    scopes: &[&str],
) -> String {
    format!(
        "https://accounts.google.com/o/oauth2/v2/auth?client_id={}&redirect_uri={}&response_type=code&scope={}&access_type=offline&prompt=consent&include_granted_scopes=false&state={}",
        url_encode(client_id),
        url_encode(redirect_uri),
        url_encode(&scopes.join(" ")),
        url_encode(state)
    )
}

/// Check of a refresh token against a scope: a trait so that tests can stub
/// Google's endpoint (`OAuthTokenRefresh` is the real impl).
pub trait TokenRefresh: Send + Sync {
    /// Tries a refresh with the given scope; Ok(()) if Google issues an access token.
    fn refresh(
        &self,
        client_id: &str,
        client_secret: &str,
        refresh_token: &str,
        scope: &str,
    ) -> Result<(), Error>;
}

/// Real impl of [`TokenRefresh`]: same POST as `GoogleRest::access_token` but
/// without the cache. The blocking client is created INSIDE `refresh` for the
/// same reason as in [`OAuthCodeExchange`].
#[derive(Debug, Clone, Copy, Default)]
pub struct OAuthTokenRefresh;

impl TokenRefresh for OAuthTokenRefresh {
    fn refresh(
        &self,
        client_id: &str,
        client_secret: &str,
        refresh_token: &str,
        scope: &str,
    ) -> Result<(), Error> {
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| Error::io(format!("HTTP client: {e}")))?;
        let resp = http
            .post("https://oauth2.googleapis.com/token")
            .form(&[
                ("grant_type", "refresh_token"),
                ("client_id", client_id),
                ("client_secret", client_secret),
                ("refresh_token", refresh_token),
                ("scope", scope),
            ])
            .send()
            .map_err(|e| net_error("token endpoint", &e))?;
        let status = resp.status();
        let text = resp
            .text()
            .map_err(|e| Error::upstream(format!("token endpoint: {e}")))?;
        let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status.is_success() && body["access_token"].as_str().is_some() {
            return Ok(());
        }
        let field = |k: &str| body[k].as_str().filter(|s| !s.is_empty());
        Err(Error::new(
            ErrorCode::TokenRejected,
            match (field("error"), field("error_description")) {
                (Some(e), Some(d)) => format!("{e}: {d}"),
                (Some(e), None) => e.to_string(),
                _ => format!("token endpoint HTTP {status}: {text}"),
            },
        ))
    }
}

/// Real impl of the code exchange (same endpoint as the refresh grant).
/// The blocking HTTP client is created inside `exchange_code` (safe to call from a
/// blocking thread of an async runtime): building it at startup inside an async runtime would
/// make the drop of the internal runtime of `reqwest::blocking` panic.
#[derive(Debug, Clone, Copy, Default)]
pub struct OAuthCodeExchange;

impl OAuthCodeExchange {
    pub const fn new() -> Self {
        Self
    }
}

impl OAuthExchange for OAuthCodeExchange {
    fn exchange_code(
        &self,
        client_id: &str,
        client_secret: &str,
        code: &str,
        redirect_uri: &str,
    ) -> Result<TokenSet, Error> {
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| Error::io(format!("HTTP client: {e}")))?;
        let resp: Value = http
            .post("https://oauth2.googleapis.com/token")
            .form(&[
                ("grant_type", "authorization_code"),
                ("client_id", client_id),
                ("client_secret", client_secret),
                ("code", code),
                ("redirect_uri", redirect_uri),
            ])
            .send()
            .map_err(|e| net_error("token endpoint", &e))?
            .error_for_status()
            .map_err(|e| {
                Error::new(
                    ErrorCode::TokenRejected,
                    format!("code exchange rejected: {e}"),
                )
            })?
            .json()
            .map_err(|e| Error::upstream(format!("token endpoint: non-JSON body: {e}")))?;
        parse_token_set(&resp)
    }
}

/// Extracts the `TokenSet` from the token endpoint's response; a missing
/// `refresh_token` (consent already given without `prompt=consent`) is an
/// explicit error: without a refresh token the connection does not outlive
/// the hour.
pub fn parse_token_set(resp: &Value) -> Result<TokenSet, Error> {
    let refresh_token = resp["refresh_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Error::new(
                ErrorCode::ConsentRequired,
                "refresh_token missing from the OAuth response: repeat the connection (consent required)",
            )
        })?
        .to_string();
    Ok(TokenSet {
        refresh_token,
        access_token: resp["access_token"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        expires_in: resp["expires_in"].as_u64().unwrap_or(3600),
        scope: resp["scope"].as_str().unwrap_or_default().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn yaml_str_accepts_strings_and_numbers() {
        let v: serde_yaml::Value = serde_yaml::from_str("a: '123'\nb: 456\n").unwrap();
        assert_eq!(yaml_str(&v, "a").unwrap(), "123");
        assert_eq!(yaml_str(&v, "b").unwrap(), "456");
        assert!(yaml_str(&v, "missing").is_err());
    }

    #[test]
    fn authorize_url_for_joins_the_scope_with_space_encoded() {
        let u = authorize_url_for("cid", "https://x/cb", "s", &["a", "b"]);
        assert!(u.contains("&scope=a%20b&"), "{u}");
    }

    #[test]
    fn token_set_requires_the_refresh_token() {
        let ok = parse_token_set(&serde_json::json!({"refresh_token": "r", "access_token": "a", "expires_in": 10, "scope": "https://www.googleapis.com/auth/adwords"})).unwrap();
        assert_eq!(ok.refresh_token, "r");
        assert_eq!(ok.expires_in, 10);
        let err = parse_token_set(&serde_json::json!({"access_token": "a"})).unwrap_err();
        assert!(err.message.contains("refresh_token"), "{err}");
    }

    fn write_tmp(name: &str, content: &str) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join(name);
        std::fs::write(&p, content).unwrap();
        (tmp, p)
    }

    #[test]
    fn missing_file_names_the_path_and_the_consent() {
        let err = load_google_auth(Path::new("/nonexistent/ga4.yaml")).unwrap_err();
        assert!(err.message.contains("/nonexistent/ga4.yaml"), "{err}");
        assert!(err.message.contains("OAuth consent"), "{err}");
    }

    #[test]
    fn yaml_valid_ignores_keys_extra() {
        let (_tmp, p) = write_tmp(
            "ok.yaml",
            "account: a@b.c\nclient_id: cid\nclient_secret: cs\nrefresh_token: rt\nscopes:\n- s1\n",
        );
        let auth = load_google_auth(&p).unwrap();
        assert_eq!(auth.client_id, "cid");
        assert_eq!(auth.client_secret, "cs");
        assert_eq!(auth.refresh_token, "rt");
    }

    #[test]
    fn yaml_without_refresh_token_error_explicit() {
        let (_tmp, p) = write_tmp("incomplete.yaml", "client_id: cid\nclient_secret: cs\n");
        let err = load_google_auth(&p).unwrap_err();
        assert!(err.message.contains("refresh_token"), "{err}");
    }
}
