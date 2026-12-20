//! GTM (Google Tag Manager) — REST transport.
//!
//! Auth and the OAuth client are shared in [`activemind_gauth`]: this crate holds the Tag Manager specialisation. Reads
//! (`api_get`) mint `tagmanager.readonly`: the read path cannot mutate GTM by
//! construction. Writes (`api_send`) go through one client per scope
//! ([`GtmWriteScope`]), which asks for its token on the first write: if the
//! user has not granted edit consent, Google refuses the token and the error
//! says so plainly.
//!
//! A single surface: Tag Manager API v2. ⚠️ Tight quotas (~25 requests/100s
//! per project): tools must stay targeted, never an account×container fan-out.
//! A "too many requests" (HTTP 429) is retried here with growing waits
//! ([`RETRY_WAITS`]), then gives up.

use activemind_utils::{Error, ErrorCode};
use std::time::Duration;

use serde_json::Value;

use activemind_gauth::{GoogleAuth, GoogleRest};

/// Editing the elements of a Tag Manager container (workspaces, tags, triggers,
/// variables…), excluding versions and publishing.
pub const TAGMANAGER_EDIT_SCOPE: &str =
    "https://www.googleapis.com/auth/tagmanager.edit.containers";
/// Creating and managing the versions of a Tag Manager container.
pub const TAGMANAGER_VERSIONS_SCOPE: &str =
    "https://www.googleapis.com/auth/tagmanager.edit.containerversions";
/// Publishing a version of a Tag Manager container.
pub const TAGMANAGER_PUBLISH_SCOPE: &str = "https://www.googleapis.com/auth/tagmanager.publish";

/// "Delete Tag Manager containers": Google requires it even to delete a
/// WORKSPACE. It is used ONLY for workspaces: no tool deletes a container.
pub const TAGMANAGER_DELETE_SCOPE: &str =
    "https://www.googleapis.com/auth/tagmanager.delete.containers";

/// The write scopes of Tag Manager. User and account management is left out on
/// purpose.
pub const TAGMANAGER_WRITE_SCOPES: &[&str] = &[
    TAGMANAGER_EDIT_SCOPE,
    TAGMANAGER_VERSIONS_SCOPE,
    TAGMANAGER_PUBLISH_SCOPE,
    TAGMANAGER_DELETE_SCOPE,
];

pub mod tools;

/// What a Tag Manager tool asks of its context.
pub trait GtmContext {
    /// The transport of the context (fails when credentials are missing).
    fn gtm(&self) -> Result<&dyn GtmTransport, Error>;

    /// Today's date (it goes into the export file name).
    fn today(&self) -> chrono::NaiveDate {
        chrono::Local::now().date_naive()
    }

    /// Where a tool writes its files. By default the `activemind-output`
    /// folder under the current directory.
    fn sink(&self) -> activemind_utils::persist::SinkSettings {
        activemind_utils::persist::SinkSettings::default()
    }
}

const API_BASE: &str = "https://tagmanager.googleapis.com/tagmanager/v2";
const READONLY_SCOPE: &str = "https://www.googleapis.com/auth/tagmanager.readonly";

/// Injectable GTM transport (stubbed in the tool tests).
pub trait GtmTransport: Send + Sync {
    /// GET on the Tag Manager API v2 (relative `path`, query included).
    fn api_get(&self, path: &str) -> Result<Value, Error>;

    /// Write on the Tag Manager API v2 with the given scope. A response with no
    /// body (DELETE) returns `Value::Null`. The default refuses: a read-only
    /// transport never writes.
    fn api_send(
        &self,
        _scope: GtmWriteScope,
        _method: GtmMethod,
        _path: &str,
        _body: Option<&Value>,
    ) -> Result<Value, Error> {
        Err(Error::new(
            ErrorCode::PermissionDenied,
            "read-only Tag Manager transport",
        ))
    }
}

/// The permission a write asks of Google.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GtmWriteScope {
    /// Workspace elements, workspaces, environments, containers.
    Edit,
    /// Creating and deleting versions.
    Versions,
    /// Publishing a version.
    Publish,
    /// Deleting a workspace (Google requires the container scope): used ONLY
    /// for workspaces, never for a container.
    Delete,
}

impl GtmWriteScope {
    const fn url(self) -> &'static str {
        match self {
            Self::Edit => TAGMANAGER_EDIT_SCOPE,
            Self::Versions => TAGMANAGER_VERSIONS_SCOPE,
            Self::Publish => TAGMANAGER_PUBLISH_SCOPE,
            Self::Delete => TAGMANAGER_DELETE_SCOPE,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GtmMethod {
    Post,
    Put,
    Delete,
}

/// Message returned when Google refuses the
/// write token: the user has not granted edit consent.
pub const WRITE_NOT_GRANTED: &str =
    "Tag Manager changes are not allowed: the credentials lack the Tag Manager edit consent";

pub struct GtmRest {
    rest: GoogleRest,
    // One client per write scope: they are built with `new` (no network), the
    // token is requested from Google only on the first write.
    edit: GoogleRest,
    versions: GoogleRest,
    publish: GoogleRest,
    delete: GoogleRest,
}

impl GtmRest {
    pub fn new(auth: GoogleAuth) -> Result<Self, Error> {
        let writer = |scope: GtmWriteScope| GoogleRest::new(auth.clone(), scope.url(), "GTM");
        Ok(Self {
            edit: writer(GtmWriteScope::Edit)?,
            versions: writer(GtmWriteScope::Versions)?,
            publish: writer(GtmWriteScope::Publish)?,
            delete: writer(GtmWriteScope::Delete)?,
            rest: GoogleRest::new(auth, READONLY_SCOPE, "GTM")?,
        })
    }

    const fn writer(&self, scope: GtmWriteScope) -> &GoogleRest {
        match scope {
            GtmWriteScope::Edit => &self.edit,
            GtmWriteScope::Versions => &self.versions,
            GtmWriteScope::Publish => &self.publish,
            GtmWriteScope::Delete => &self.delete,
        }
    }
}

/// A refused write token becomes the message that asks for edit consent; any
/// other error is left as is.
fn explain_write_error(e: Error) -> Error {
    if e.code == ErrorCode::TokenRejected {
        Error::new(ErrorCode::ConsentRequired, WRITE_NOT_GRANTED)
    } else {
        e
    }
}

/// Waits before each new attempt after an HTTP 429 (the quota window is 100
/// seconds).
pub(crate) const RETRY_WAITS: [Duration; 3] = [
    Duration::from_secs(5),
    Duration::from_secs(20),
    Duration::from_secs(45),
];

/// Retries `call` while it answers "too many requests", sleeping each time for
/// the next wait of [`RETRY_WAITS`]; any other error returns immediately.
pub(crate) fn retry_on_quota(
    mut call: impl FnMut() -> Result<Value, Error>,
    sleep: impl Fn(Duration),
) -> Result<Value, Error> {
    let mut waits = RETRY_WAITS.iter();
    loop {
        match call() {
            Err(e) if e.code == ErrorCode::RateLimited => match waits.next() {
                Some(wait) => sleep(*wait),
                None => return Err(e),
            },
            other => return other,
        }
    }
}

impl GtmTransport for GtmRest {
    fn api_get(&self, path: &str) -> Result<Value, Error> {
        retry_on_quota(
            || {
                self.rest
                    .request(reqwest::Method::GET, &format!("{API_BASE}/{path}"), None)
            },
            std::thread::sleep,
        )
    }

    fn api_send(
        &self,
        scope: GtmWriteScope,
        method: GtmMethod,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, Error> {
        let rest = self.writer(scope);
        let method = match method {
            GtmMethod::Post => reqwest::Method::POST,
            GtmMethod::Put => reqwest::Method::PUT,
            GtmMethod::Delete => reqwest::Method::DELETE,
        };
        let url = format!("{API_BASE}/{path}");
        // A POST/PUT with no body (`:sync`, `:revert`, built-in variables,
        // gallery…) is sent with an empty object: without it, Google answers
        // "411 Length Required".
        let empty = Value::Object(serde_json::Map::new());
        let body = match (method.as_str(), body) {
            ("DELETE", None) => None,
            (_, None) => Some(&empty),
            (_, some) => some,
        };
        retry_on_quota(
            || {
                let text = rest
                    .request_text(method.clone(), &url, body)
                    .map_err(explain_write_error)?;
                if text.trim().is_empty() {
                    return Ok(Value::Null);
                }
                serde_json::from_str(&text)
                    .map_err(|e| Error::upstream(format!("non-JSON GTM response: {e}")))
            },
            std::thread::sleep,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use serde_json::json;

    use super::*;

    #[test]
    fn a_refused_write_token_becomes_consent_required() {
        let e = explain_write_error(Error::new(
            ErrorCode::TokenRejected,
            "token refresh GTM rejected: HTTP 400",
        ));
        assert_eq!(e.code, ErrorCode::ConsentRequired);
        assert_eq!(e, WRITE_NOT_GRANTED);
        let e = explain_write_error(Error::new(
            ErrorCode::PermissionDenied,
            "GTM API HTTP 403: no",
        ));
        assert_eq!(e.code, ErrorCode::PermissionDenied);
        assert!(e.message.contains("403"));
    }

    #[test]
    fn every_write_scope_is_listed() {
        for scope in [
            GtmWriteScope::Edit,
            GtmWriteScope::Versions,
            GtmWriteScope::Publish,
            GtmWriteScope::Delete,
        ] {
            assert!(TAGMANAGER_WRITE_SCOPES.contains(&scope.url()));
        }
        assert_eq!(TAGMANAGER_WRITE_SCOPES.len(), 4);
    }

    #[test]
    fn a_429_is_retried_with_growing_waits_then_succeeds() {
        let mut answers = vec![
            Err(Error::new(
                ErrorCode::RateLimited,
                "GTM API HTTP 429: quota",
            )),
            Err(Error::new(
                ErrorCode::RateLimited,
                "GTM API HTTP 429: quota",
            )),
            Ok(json!({"ok": true})),
        ]
        .into_iter();
        let slept = RefCell::new(Vec::new());
        let out = retry_on_quota(|| answers.next().unwrap(), |d| slept.borrow_mut().push(d));
        assert_eq!(out.unwrap()["ok"], true);
        assert_eq!(*slept.borrow(), RETRY_WAITS[..2]);
    }

    #[test]
    fn after_the_waits_the_error_returns_and_other_errors_are_not_retried() {
        let slept = RefCell::new(0);
        let out = retry_on_quota(
            || {
                Err(Error::new(
                    ErrorCode::RateLimited,
                    "GTM API HTTP 429: quota",
                ))
            },
            |_| *slept.borrow_mut() += 1,
        );
        assert!(out.unwrap_err().message.contains("429"));
        assert_eq!(*slept.borrow(), RETRY_WAITS.len());

        let calls = RefCell::new(0);
        let out = retry_on_quota(
            || {
                *calls.borrow_mut() += 1;
                Err(Error::new(
                    ErrorCode::PermissionDenied,
                    "GTM API HTTP 403: no",
                ))
            },
            |_| panic!("a 403 is not retried"),
        );
        assert!(out.unwrap_err().message.contains("403"));
        assert_eq!(*calls.borrow(), 1);
    }
}
