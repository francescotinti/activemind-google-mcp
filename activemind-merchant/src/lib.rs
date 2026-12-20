//! Merchant API v1 — service-account auth and read-only REST transport.
//!
//! The auth gate is strict: it is NOT enough for the file to exist, it must be a
//! valid service-account key (scope `https://www.googleapis.com/auth/content`).
//! Requests go over REST to `https://merchantapi.googleapis.com`; the tools then
//! map the JSON keys from camelCase to snake_case.
//!
//! Auth: JWT bearer grant (RFC 7523) signed RS256 with the private key of the
//! service-account key; the token is cached with an expiry skew.

use activemind_utils::{Error, ErrorCode};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

pub mod tools;

/// What a Merchant Center tool asks of its context.
pub trait MerchantContext {
    /// The transport of the context (fails when credentials are missing).
    fn merchant(&self) -> Result<&dyn MerchantTransport, Error>;

    /// Language of the issue messages when the caller names none (BCP-47).
    fn language_code(&self) -> String {
        "en".to_string()
    }

    /// Time zone of the time fields when the caller names none (IANA).
    fn time_zone(&self) -> String {
        "UTC".to_string()
    }
}

const MERCHANT_SCOPE: &str = "https://www.googleapis.com/auth/content";
const MERCHANT_BASE: &str = "https://merchantapi.googleapis.com";
const TOKEN_SKEW: Duration = Duration::from_mins(1);

/// Quoted form of a JSON value in the auth gate messages (`None`, `'text'`).
fn py_repr_opt(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::String(s)) => format!("'{s}'"),
        Some(other) => other.to_string(),
    }
}

/// The error of a request that never got an answer: `timeout` when the wait
/// ran out, `io_error` for any other network failure.
fn net_error(what: &str, e: &reqwest::Error) -> Error {
    let code = if e.is_timeout() {
        ErrorCode::Timeout
    } else {
        ErrorCode::IoError
    };
    Error::new(code, format!("{what}: {e}"))
}

/// Auth gate: `Ok(key)` or `Err(reason)` with a message that includes the path
/// (the text of I/O errors depends on the runtime). A BOM and whitespace around
/// the JSON are tolerated.
pub fn check_auth_ready(path: &Path) -> Result<SaKey, Error> {
    let p = path.display();
    if !path.exists() {
        return Err(Error::new(
            ErrorCode::NotConnected,
            format!("Service-account JSON not found at {p}."),
        ));
    }
    let raw = std::fs::read_to_string(path).map_err(|e| {
        Error::not_connected(format!("Unreadable Merchant Center credentials ({p}): {e}"))
    })?;
    parse_sa_key(&raw, &p.to_string())
}

/// Public data of a valid service-account key (never the private key).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceAccountInfo {
    pub client_email: String,
}

/// Checks the TEXT of a service-account key (given as text): same checks
/// and same messages as [`check_auth_ready`], with a fixed label in place of
/// the path. A BOM and leading/trailing whitespace are tolerated.
pub fn check_service_account_json(text: &str) -> Result<ServiceAccountInfo, Error> {
    let key = parse_sa_key(text, "the uploaded key")?;
    Ok(ServiceAccountInfo {
        client_email: key.client_email,
    })
}

/// Validation shared by file and text; `p` is the label used in the messages.
fn parse_sa_key(raw: &str, p: &str) -> Result<SaKey, Error> {
    let data: Value =
        serde_json::from_str(raw.trim_start_matches('\u{feff}').trim()).map_err(|e| {
            Error::not_connected(format!("Unreadable Merchant Center credentials ({p}): {e}"))
        })?;

    let is_sa = data.get("type").and_then(Value::as_str) == Some("service_account");
    if !data.is_object() || !is_sa {
        let kind = if data.get("installed").is_some() || data.get("web").is_some() {
            "OAuth client-secrets (installed/web app)".to_string()
        } else if data.is_object() {
            format!("type={}", py_repr_opt(data.get("type")))
        } else {
            "non-object JSON".to_string()
        };
        return Err(Error::not_connected(format!(
            "{p} is not a service-account key (found {kind}). A JSON \
             key with type=service_account is required. The file must be replaced."
        )));
    }

    let field = |k: &str| {
        data.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let (client_email, private_key, token_uri) = (
        field("client_email"),
        field("private_key"),
        field("token_uri"),
    );
    let missing: Vec<&str> = [
        ("client_email", &client_email),
        ("private_key", &private_key),
        ("token_uri", &token_uri),
    ]
    .iter()
    .filter(|(_, v)| v.is_none())
    .map(|(k, _)| *k)
    .collect();
    if !missing.is_empty() {
        let repr = format!(
            "[{}]",
            missing
                .iter()
                .map(|m| format!("'{m}'"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        return Err(Error::not_connected(format!(
            "Incomplete service-account key in {p}: missing fields {repr}."
        )));
    }
    Ok(SaKey {
        client_email: client_email.unwrap(),
        private_key: private_key.unwrap(),
        token_uri: token_uri.unwrap(),
    })
}

#[derive(Debug)]
pub struct SaKey {
    pub client_email: String,
    pub private_key: String,
    pub token_uri: String,
}

/// Injectable Merchant API transport (stubbed in the tool tests).
pub trait MerchantTransport: Send + Sync {
    /// POST on `path` (relative to the base) with a JSON body.
    fn post(&self, path: &str, body: &Value) -> Result<Value, Error>;
    /// GET on `path` (relative to the base, query included).
    fn get(&self, path: &str) -> Result<Value, Error>;
}

pub struct MerchantRest {
    key: SaKey,
    http: reqwest::blocking::Client,
    token: Mutex<Option<(String, Instant)>>,
}

impl MerchantRest {
    pub fn new(key: SaKey) -> Result<Self, Error> {
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_mins(1))
            .build()
            .map_err(|e| Error::io(e.to_string()))?;
        Ok(Self {
            key,
            http,
            token: Mutex::new(None),
        })
    }

    fn token(&self) -> Result<String, Error> {
        let mut guard = self
            .token
            .lock()
            .map_err(|_| Error::unclassified("token lock poisoned"))?;
        if let Some((tok, deadline)) = guard.as_ref() {
            if Instant::now() < *deadline {
                return Ok(tok.clone());
            }
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| Error::io(e.to_string()))?
            .as_secs();
        let claims = json!({
            "iss": self.key.client_email,
            "scope": MERCHANT_SCOPE,
            "aud": self.key.token_uri,
            "iat": now,
            "exp": now + 3600,
        });
        let enc_key = jsonwebtoken::EncodingKey::from_rsa_pem(self.key.private_key.as_bytes())
            .map_err(|e| {
                Error::not_connected(format!("invalid service-account private_key: {e}"))
            })?;
        let assertion = jsonwebtoken::encode(
            &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256),
            &claims,
            &enc_key,
        )
        .map_err(|e| Error::not_connected(format!("service-account JWT signing: {e}")))?;

        let resp: Value = self
            .http
            .post(&self.key.token_uri)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                ("assertion", &assertion),
            ])
            .send()
            .map_err(|e| net_error("token endpoint merchant", &e))?
            .error_for_status()
            .map_err(|e| {
                Error::new(
                    ErrorCode::TokenRejected,
                    format!("merchant token rejected: {e}"),
                )
            })?
            .json()
            .map_err(|e| Error::upstream(format!("token endpoint merchant: non-JSON body: {e}")))?;
        let tok = resp["access_token"]
            .as_str()
            .ok_or("access_token missing from the OAuth response (merchant)")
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

    fn parse(resp: reqwest::blocking::Response) -> Result<Value, Error> {
        let status = resp.status();
        let text = resp.text().map_err(|e| Error::upstream(e.to_string()))?;
        if !status.is_success() {
            return Err(Error::new(
                ErrorCode::from_http_status(status.as_u16()),
                format!("Merchant API HTTP {status}: {text}"),
            ));
        }
        serde_json::from_str(&text)
            .map_err(|e| Error::upstream(format!("non-JSON Merchant response: {e}")))
    }
}

impl MerchantTransport for MerchantRest {
    fn post(&self, path: &str, body: &Value) -> Result<Value, Error> {
        let tok = self.token()?;
        let resp = self
            .http
            .post(format!("{MERCHANT_BASE}/{path}"))
            .bearer_auth(tok)
            .json(body)
            .send()
            .map_err(|e| net_error("Merchant API", &e))?;
        Self::parse(resp)
    }

    fn get(&self, path: &str) -> Result<Value, Error> {
        let tok = self.token()?;
        let resp = self
            .http
            .get(format!("{MERCHANT_BASE}/{path}"))
            .bearer_auth(tok)
            .send()
            .map_err(|e| net_error("Merchant API", &e))?;
        Self::parse(resp)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn write_tmp(name: &str, content: &str) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join(name);
        std::fs::write(&p, content).unwrap();
        (tmp, p)
    }

    #[test]
    fn file_missing_message_python() {
        let p = PathBuf::from("/nonexistent/sa.json");
        let err = check_auth_ready(&p).unwrap_err();
        assert!(err
            .message
            .starts_with("Service-account JSON not found at /nonexistent/sa.json."));
    }

    #[test]
    fn oauth_client_secrets_detected() {
        let (_tmp, p) = write_tmp("oauth.json", r#"{"installed": {"client_id": "x"}}"#);
        let err = check_auth_ready(&p).unwrap_err();
        assert!(err
            .message
            .contains("found OAuth client-secrets (installed/web app)"));
        assert!(err.message.contains("type=service_account"));
    }

    #[test]
    fn type_wrong_repr_python() {
        let (_tmp, p) = write_tmp("wrong.json", r#"{"type": "authorized_user"}"#);
        let err = check_auth_ready(&p).unwrap_err();
        assert!(
            err.message.contains("found type='authorized_user'"),
            "{err}"
        );
    }

    #[test]
    fn fields_missing_repr_list() {
        let (_tmp, p) = write_tmp(
            "incomplete.json",
            r#"{"type": "service_account", "client_email": "a@b.c"}"#,
        );
        let err = check_auth_ready(&p).unwrap_err();
        assert!(
            err.message
                .ends_with("missing fields ['private_key', 'token_uri']."),
            "{err}"
        );
    }

    #[test]
    fn json_with_bom_and_spaces_accepted() {
        let text = "\u{feff}  \n{\"type\": \"service_account\", \"client_email\": \"a@b.c\", \
                    \"private_key\": \"k\", \"token_uri\": \"https://t\"}";
        let info = check_service_account_json(text).unwrap();
        assert_eq!(info.client_email, "a@b.c");
    }

    #[test]
    fn oauth_client_secrets_rejected_by_its_text() {
        let err = check_service_account_json(r#"{"web": {"client_id": "x"}}"#).unwrap_err();
        assert!(err
            .message
            .contains("found OAuth client-secrets (installed/web app)"));
    }

    #[test]
    fn authorized_user_rejected_by_its_text() {
        let err = check_service_account_json(r#"{"type": "authorized_user"}"#).unwrap_err();
        assert!(
            err.message.contains("found type='authorized_user'"),
            "{err}"
        );
    }

    #[test]
    fn key_valid_ok() {
        let (_tmp, p) = write_tmp(
            "ok.json",
            r#"{"type": "service_account", "client_email": "a@b.c",
                "private_key": "-----BEGIN PRIVATE KEY-----",
                "token_uri": "https://oauth2.googleapis.com/token"}"#,
        );
        let key = check_auth_ready(&p).unwrap();
        assert_eq!(key.client_email, "a@b.c");
        assert_eq!(key.token_uri, "https://oauth2.googleapis.com/token");
    }
}
