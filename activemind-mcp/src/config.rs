//! Settings of the stand-alone server.
//!
//! Every setting can come from three places, in this order of precedence:
//! a command-line option, an environment variable, the YAML configuration file.
//! This module only resolves them: reading the process environment is left to
//! the binary, which passes a lookup function.

use activemind_utils::Error;
use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::Deserialize;

/// Environment variable naming the configuration file.
pub const CONFIG_ENV: &str = "ACTIVEMIND_MCP_CONFIG";

/// `(config key, command-line option, environment variable)`.
const KEYS: [(&str, &str, &str); 8] = [
    (
        "google_ads_auth",
        "--google-ads-auth",
        "ACTIVEMIND_GOOGLE_ADS_AUTH",
    ),
    ("ga4_auth", "--ga4-auth", "ACTIVEMIND_GA4_AUTH"),
    ("gsc_auth", "--gsc-auth", "ACTIVEMIND_GSC_AUTH"),
    ("gtm_auth", "--gtm-auth", "ACTIVEMIND_GTM_AUTH"),
    ("merchant_key", "--merchant-key", "ACTIVEMIND_MERCHANT_KEY"),
    ("max_rows", "--max-rows", "ACTIVEMIND_MAX_ROWS"),
    ("persist_dir", "--persist-dir", "ACTIVEMIND_PERSIST_DIR"),
    (
        "row_sink_threshold",
        "--row-sink-threshold",
        "ACTIVEMIND_ROW_SINK_THRESHOLD",
    ),
];

pub const HELP: &str = "activemind-mcp — MCP server (stdio) for Google Ads, GA4, Search Console, \
Tag Manager and Merchant Center.

A service is served only when its credential file is configured. Each setting can
be given as an option, as an environment variable or in the YAML configuration
file; an option wins over the environment, the environment over the file.

  option                   environment                     config key
  --config <file>          ACTIVEMIND_MCP_CONFIG
  --google-ads-auth <file> ACTIVEMIND_GOOGLE_ADS_AUTH      google_ads_auth
  --ga4-auth <file>        ACTIVEMIND_GA4_AUTH             ga4_auth
  --gsc-auth <file>        ACTIVEMIND_GSC_AUTH             gsc_auth
  --gtm-auth <file>        ACTIVEMIND_GTM_AUTH             gtm_auth
  --merchant-key <file>    ACTIVEMIND_MERCHANT_KEY         merchant_key
  --max-rows <n>           ACTIVEMIND_MAX_ROWS             max_rows
  --persist-dir <dir>      ACTIVEMIND_PERSIST_DIR          persist_dir
  --row-sink-threshold <n> ACTIVEMIND_ROW_SINK_THRESHOLD   row_sink_threshold
                                                           row_limits: {tool: n}

Rows: no limit by default. max_rows caps every tool when the caller gives no
limit; row_limits (config file only) sets it per tool and wins over max_rows.
row_sink_threshold (default 0 = off) moves longer row lists to a CSV file.
persist_dir is where exports and persisted payloads are written (default:
activemind-output under the current directory). Any directory is accepted, and a
tool that takes a file path (persist_to) writes where the caller says.

Built-in limits. Some tools carry their own defaults and ceilings, whatever
max_rows says; pass the tool's own parameter to change the default:
  gads_gaql_query                  100 rows, ceiling 1000 (use LIMIT or limit)
  gads_get_keyword_performance     100 per page (limit, offset)
  gads_get_ai_max_search_terms     500, ceiling 5000
  gads_get_product_performance_multiframe  300
  gads_get_shopping_product_performance    200
  gads_generate_keyword_ideas      200, ceiling 1000
  gads_get_pmax_placements         100
  merchant_get_report              page_size 100, ceiling 200 rows
  gads_get_ads, gads_get_assets, gads_list_recommendations   50
  ga4_run_report, gsc_query_search_analytics                 50, ceiling 1000
  ga4_run_realtime_report          20, ceiling 100
  gads_get_ai_max_report           top_n 15, ceiling 50
  gads_get_api_release_notes       10, ceiling 50
A result cut by one of these says so in its own fields (truncated, has_more,
hard_cap_hit).

Errors. A failed call ends its text with a stable code, as in [code: <code>],
and carries the same code alone in _meta.error_code: invalid_argument,
not_connected, consent_required, token_rejected, unauthenticated,
permission_denied, not_found, rate_limited, timeout, upstream_error,
io_error, unclassified. Decide on the code: the wording of a message may
change.

  --help, --version
";

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub google_ads_auth: Option<PathBuf>,
    pub ga4_auth: Option<PathBuf>,
    pub gsc_auth: Option<PathBuf>,
    pub gtm_auth: Option<PathBuf>,
    pub merchant_key: Option<PathBuf>,
    /// Row cap of every tool when the caller gives no `limit`. `None` = no cap.
    pub max_rows: Option<u64>,
    /// Row cap per tool name: wins over `max_rows`.
    #[serde(default)]
    pub row_limits: BTreeMap<String, u64>,
    /// Directory of exports and persisted payloads.
    pub persist_dir: Option<PathBuf>,
    /// Rows above which a row list is moved to a CSV file. `None` or 0 = off.
    pub row_sink_threshold: Option<usize>,
}

/// What the command line asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Serve(Settings),
    Help,
    Version,
}

fn number<T: std::str::FromStr>(key: &str, raw: &str) -> Result<T, Error> {
    raw.trim().parse().map_err(|_| {
        Error::invalid(format!(
            "{key}: expected a non-negative integer, got '{raw}'"
        ))
    })
}

impl Settings {
    fn set(&mut self, key: &str, raw: &str) -> Result<(), Error> {
        let path = || Some(PathBuf::from(raw));
        match key {
            "google_ads_auth" => self.google_ads_auth = path(),
            "ga4_auth" => self.ga4_auth = path(),
            "gsc_auth" => self.gsc_auth = path(),
            "gtm_auth" => self.gtm_auth = path(),
            "merchant_key" => self.merchant_key = path(),
            "persist_dir" => self.persist_dir = path(),
            "max_rows" => self.max_rows = Some(number(key, raw)?),
            "row_sink_threshold" => self.row_sink_threshold = Some(number(key, raw)?),
            other => return Err(Error::invalid(format!("unknown setting: {other}"))),
        }
        Ok(())
    }

    /// Parses the YAML configuration file. An empty file is an empty configuration.
    pub fn from_yaml(text: &str) -> Result<Self, Error> {
        if text.trim().is_empty() {
            return Ok(Self::default());
        }
        serde_yaml::from_str(text)
            .map_err(|e| Error::upstream(format!("invalid configuration file: {e}")))
    }
}

/// Resolves the settings from the arguments (program name excluded), the
/// environment lookup and the file reader, in this order of precedence.
pub fn resolve(
    args: &[String],
    env: &dyn Fn(&str) -> Option<String>,
    read_file: &dyn Fn(&str) -> Result<String, Error>,
) -> Result<Command, Error> {
    let mut options: Vec<(&str, String)> = Vec::new();
    let mut config: Option<String> = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (arg.as_str(), None),
        };
        match name {
            "--help" | "-h" => return Ok(Command::Help),
            "--version" | "-V" => return Ok(Command::Version),
            _ => {}
        }
        let value = match inline {
            Some(v) => v,
            None => it
                .next()
                .cloned()
                .ok_or_else(|| format!("{name} requires a value"))
                .map_err(Error::invalid)?,
        };
        if name == "--config" {
            config = Some(value);
        } else if let Some((key, _, _)) = KEYS.iter().find(|(_, flag, _)| *flag == name) {
            options.push((key, value));
        } else {
            return Err(Error::invalid(format!(
                "unknown option: {name} (see --help)"
            )));
        }
    }

    let config = config.or_else(|| env(CONFIG_ENV).filter(|v| !v.trim().is_empty()));
    let mut settings = match config {
        Some(path) => Settings::from_yaml(&read_file(&path)?)?,
        None => Settings::default(),
    };
    for (key, _, var) in KEYS {
        if let Some(value) = env(var).filter(|v| !v.trim().is_empty()) {
            settings.set(key, &value)?;
        }
    }
    for (key, value) in options {
        settings.set(key, &value)?;
    }
    Ok(Command::Serve(settings))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(ToString::to_string).collect()
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn no_file(path: &str) -> Result<String, Error> {
        Err(format!("unexpected read of {path}").into())
    }

    fn serve(cmd: Command) -> Settings {
        match cmd {
            Command::Serve(s) => s,
            other => panic!("expected Serve, got {other:?}"),
        }
    }

    #[test]
    fn nothing_configured_is_an_empty_configuration() {
        let s = serve(resolve(&[], &no_env, &no_file).unwrap());
        assert_eq!(s, Settings::default());
        assert_eq!(s.max_rows, None);
    }

    #[test]
    fn option_wins_over_environment_and_environment_over_file() {
        let env = |k: &str| match k {
            "ACTIVEMIND_MCP_CONFIG" => Some("conf.yaml".to_string()),
            "ACTIVEMIND_GA4_AUTH" => Some("env-ga4.yaml".to_string()),
            "ACTIVEMIND_GSC_AUTH" => Some("env-gsc.yaml".to_string()),
            _ => None,
        };
        let file = |p: &str| {
            assert_eq!(p, "conf.yaml");
            Ok(
                "ga4_auth: file-ga4.yaml\ngtm_auth: file-gtm.yaml\nmax_rows: 10\nrow_limits:\n  gads_gaql_query: 50\n"
                    .to_string(),
            )
        };
        let s = serve(
            resolve(
                &args(&["--gsc-auth", "flag-gsc.yaml", "--max-rows=20"]),
                &env,
                &file,
            )
            .unwrap(),
        );
        assert_eq!(s.gsc_auth, Some(PathBuf::from("flag-gsc.yaml")));
        assert_eq!(s.ga4_auth, Some(PathBuf::from("env-ga4.yaml")));
        assert_eq!(s.gtm_auth, Some(PathBuf::from("file-gtm.yaml")));
        assert_eq!(s.max_rows, Some(20));
        assert_eq!(s.row_limits.get("gads_gaql_query"), Some(&50));
    }

    #[test]
    fn config_option_wins_over_the_environment_variable() {
        let env = |k: &str| (k == CONFIG_ENV).then(|| "env.yaml".to_string());
        let file = |p: &str| {
            assert_eq!(p, "flag.yaml");
            Ok(String::new())
        };
        let s = serve(resolve(&args(&["--config", "flag.yaml"]), &env, &file).unwrap());
        assert_eq!(s, Settings::default());
    }

    #[test]
    fn unknown_option_missing_value_and_bad_number_are_errors() {
        let e = resolve(&args(&["--nope", "x"]), &no_env, &no_file).unwrap_err();
        assert!(e.message.contains("unknown option: --nope"), "{e}");
        let e = resolve(&args(&["--ga4-auth"]), &no_env, &no_file).unwrap_err();
        assert!(e.message.contains("requires a value"), "{e}");
        let e = resolve(&args(&["--max-rows", "many"]), &no_env, &no_file).unwrap_err();
        assert!(e.message.contains("max_rows"), "{e}");
    }

    #[test]
    fn unknown_key_in_the_file_is_an_error() {
        let e = Settings::from_yaml("gads_auth: x.yaml\n").unwrap_err();
        assert!(e.message.contains("invalid configuration file"), "{e}");
    }

    #[test]
    fn help_and_version_stop_before_any_read() {
        assert_eq!(
            resolve(&args(&["--help"]), &no_env, &no_file).unwrap(),
            Command::Help
        );
        assert_eq!(
            resolve(&args(&["--config", "x", "-V"]), &no_env, &no_file).unwrap(),
            Command::Version
        );
    }

    #[test]
    fn every_setting_is_listed_in_the_help() {
        for (key, flag, var) in KEYS {
            for needle in [key, flag, var] {
                assert!(HELP.contains(needle), "{needle} missing from the help");
            }
        }
    }
}
