//! The error of a tool or of a transport: a stable code beside the message.
//!
//! Whoever decides on an error (a retry, a hint, a monitor) reads
//! [`Error::code`], never the text: the message is for people and may change.

use std::fmt;

/// Closed list of the error codes, the same for every `activemind-*` crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorCode {
    /// A missing or invalid argument of the call.
    InvalidArgument,
    /// The credentials of the service are not configured.
    NotConnected,
    /// Google refuses the permission the call needs (missing consent).
    ConsentRequired,
    /// Google refused to issue the token: grant revoked or scope not consented.
    TokenRejected,
    /// The request was not authenticated (HTTP 401).
    Unauthenticated,
    /// The account may not do this (HTTP 403).
    PermissionDenied,
    /// The resource does not exist (HTTP 404).
    NotFound,
    /// Too many requests or quota exhausted (HTTP 429).
    RateLimited,
    /// The service did not answer in time (HTTP 408/504, or the request timed out).
    Timeout,
    /// Any other error answered by the service.
    UpstreamError,
    /// A local file or network failure.
    IoError,
    /// An error born as plain text and not classified yet.
    Unclassified,
}

impl ErrorCode {
    /// The stable name of the code, as it is written in a reply.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArgument => "invalid_argument",
            Self::NotConnected => "not_connected",
            Self::ConsentRequired => "consent_required",
            Self::TokenRejected => "token_rejected",
            Self::Unauthenticated => "unauthenticated",
            Self::PermissionDenied => "permission_denied",
            Self::NotFound => "not_found",
            Self::RateLimited => "rate_limited",
            Self::Timeout => "timeout",
            Self::UpstreamError => "upstream_error",
            Self::IoError => "io_error",
            Self::Unclassified => "unclassified",
        }
    }

    /// The code of an HTTP error status answered by a service.
    pub const fn from_http_status(status: u16) -> Self {
        match status {
            400 => Self::InvalidArgument,
            401 => Self::Unauthenticated,
            403 => Self::PermissionDenied,
            404 => Self::NotFound,
            408 | 504 => Self::Timeout,
            429 => Self::RateLimited,
            _ => Self::UpstreamError,
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An error with its code. An error converts into its message, so code that
/// only carries text keeps working; the opposite conversion (a plain text
/// becoming an [`ErrorCode::Unclassified`] error) loses the code in silence and
/// exists only behind the `text-errors` feature, for a host that still carries
/// text. The `activemind-*` crates build without it: there every error names
/// its code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub code: ErrorCode,
    pub message: String,
    /// What the service said in its own structured terms (its error codes,
    /// the field at fault), when it said so: for decisions finer than
    /// [`Error::code`], still without reading the message.
    pub detail: Option<serde_json::Value>,
}

impl Error {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            detail: None,
        }
    }

    /// Attaches the structured detail of the service.
    #[must_use]
    pub fn with_detail(mut self, detail: Option<serde_json::Value>) -> Self {
        self.detail = detail;
        self
    }

    /// A missing or invalid argument.
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidArgument, message)
    }

    /// Credentials missing or unusable as configured.
    pub fn not_connected(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotConnected, message)
    }

    /// The resource asked for does not exist.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }

    /// A local file or network failure.
    pub fn io(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::IoError, message)
    }

    /// An answer of the service that cannot be used (unreadable, incomplete).
    pub fn upstream(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::UpstreamError, message)
    }

    /// An error that has no code of its own yet: said out loud, so it can be counted.
    pub fn unclassified(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Unclassified, message)
    }

    /// Rewrites the message and keeps the code: for whoever adds context.
    #[must_use]
    pub fn map_message(self, f: impl FnOnce(String) -> String) -> Self {
        Self {
            code: self.code,
            message: f(self.message),
            detail: self.detail,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

#[cfg(feature = "text-errors")]
impl From<String> for Error {
    fn from(message: String) -> Self {
        Self::new(ErrorCode::Unclassified, message)
    }
}

#[cfg(feature = "text-errors")]
impl From<&str> for Error {
    fn from(message: &str) -> Self {
        Self::new(ErrorCode::Unclassified, message)
    }
}

impl From<Error> for String {
    fn from(e: Error) -> Self {
        e.message
    }
}

impl PartialEq<str> for Error {
    fn eq(&self, other: &str) -> bool {
        self.message == other
    }
}

impl PartialEq<&str> for Error {
    fn eq(&self, other: &&str) -> bool {
        self.message == *other
    }
}

impl PartialEq<String> for Error {
    fn eq(&self, other: &String) -> bool {
        self.message == *other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "text-errors")]
    #[test]
    fn a_text_becomes_unclassified_and_back() {
        let e: Error = "boom".into();
        assert_eq!(e.code, ErrorCode::Unclassified);
        assert_eq!(String::from(e), "boom");
    }

    #[test]
    fn added_context_keeps_the_code() {
        let e = Error::new(ErrorCode::ConsentRequired, "no consent")
            .map_message(|m| format!("{m} (free containers allow 3 workspaces)"));
        assert_eq!(e.code, ErrorCode::ConsentRequired);
        assert_eq!(e, "no consent (free containers allow 3 workspaces)");
    }

    #[test]
    fn http_statuses_have_their_code() {
        let code = |s| ErrorCode::from_http_status(s).as_str();
        assert_eq!(code(400), "invalid_argument");
        assert_eq!(code(401), "unauthenticated");
        assert_eq!(code(403), "permission_denied");
        assert_eq!(code(404), "not_found");
        assert_eq!(code(429), "rate_limited");
        assert_eq!(code(504), "timeout");
        assert_eq!(code(500), "upstream_error");
    }
}
