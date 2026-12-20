//! Google Ads credentials read from a YAML file.

use activemind_gauth::authorize_url_for;
pub use activemind_gauth::yaml_str;
use activemind_utils::Error;

pub struct Auth {
    pub developer_token: String,
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
    pub login_customer_id: String,
}

/// Reads a credentials YAML file.
pub fn read_yaml(path: &str) -> Result<serde_yaml::Value, Error> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| Error::not_connected(format!("cannot read auth YAML ({path}): {e}")))?;
    serde_yaml::from_str(&raw).map_err(|e| Error::not_connected(format!("invalid auth YAML: {e}")))
}

pub fn load_auth(path: &str) -> Result<Auth, Error> {
    let v = read_yaml(path)?;
    Ok(Auth {
        developer_token: yaml_str(&v, "developer_token")?,
        client_id: yaml_str(&v, "client_id")?,
        client_secret: yaml_str(&v, "client_secret")?,
        refresh_token: yaml_str(&v, "refresh_token")?,
        login_customer_id: yaml_str(&v, "login_customer_id")?,
    })
}

/// OAuth scope required by the Google Ads API.
pub const ADWORDS_SCOPE: &str = "https://www.googleapis.com/auth/adwords";

/// Google consent URL for the Google Ads scope: `access_type=offline` +
/// `prompt=consent` so a refresh token is ALWAYS returned, without incremental
/// scopes (`include_granted_scopes=false`).
pub fn authorize_url(client_id: &str, redirect_uri: &str, state: &str) -> String {
    authorize_url_for(client_id, redirect_uri, state, &[ADWORDS_SCOPE])
}
