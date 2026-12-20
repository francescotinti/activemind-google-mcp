//! Tool context of the stand-alone server: one value that answers for the five
//! services. A service without a credential is not configured: its tools are
//! left out of the registry.

use activemind_utils::{Error, ErrorCode};
use std::collections::BTreeMap;
use std::sync::Arc;

use activemind_ga4::{Ga4Context, Ga4Rest, Ga4Transport};
use activemind_gads::transport::{AdsTransport, GadsRest, UnconfiguredAds};
use activemind_gads::AdsContext;
use activemind_gauth::load_google_auth;
use activemind_gsc::{GscContext, GscRest, GscTransport};
use activemind_gtm::{GtmContext, GtmRest, GtmTransport};
use activemind_merchant::{MerchantContext, MerchantRest, MerchantTransport};
use activemind_utils::cache::{EntityCache, MemoryEntityCache};
use activemind_utils::persist::SinkSettings;
use activemind_utils::tool::Tool;
use chrono::NaiveDate;
use serde_json::Value;

use crate::config::Settings;
use crate::protocol::Host;

static UNCONFIGURED_ADS: UnconfiguredAds = UnconfiguredAds;

pub struct Context {
    pub ads: Option<Arc<dyn AdsTransport>>,
    pub ga4: Option<Arc<dyn Ga4Transport>>,
    pub gsc: Option<Arc<dyn GscTransport>>,
    pub gtm: Option<Arc<dyn GtmTransport>>,
    pub merchant: Option<Arc<dyn MerchantTransport>>,
    pub sink: SinkSettings,
    /// One cache for the life of the process (in memory).
    pub entity_cache: Arc<dyn EntityCache>,
}

fn not_configured(service: &str, key: &str) -> Error {
    Error::new(
        ErrorCode::NotConnected,
        format!(
            "{service} is not configured: set {key} (option, environment variable or config file)"
        ),
    )
}

impl Default for Context {
    fn default() -> Self {
        Self::new()
    }
}

impl Context {
    /// A context with no service configured and no row sink.
    pub fn new() -> Self {
        Self {
            ads: None,
            ga4: None,
            gsc: None,
            gtm: None,
            merchant: None,
            sink: SinkSettings {
                row_sink_threshold: 0,
                ..SinkSettings::default()
            },
            entity_cache: Arc::new(MemoryEntityCache::new()),
        }
    }

    /// Builds the transports of the configured services. A credential file that
    /// is configured but cannot be loaded is an error: nothing is skipped silently.
    pub fn from_settings(settings: &Settings) -> Result<Self, Error> {
        let mut ctx = Self::new();
        ctx.sink = SinkSettings {
            row_sink_threshold: settings.row_sink_threshold.unwrap_or(0),
            auto_persist_dir: settings.persist_dir.clone(),
            ..SinkSettings::default()
        };
        if let Some(path) = &settings.google_ads_auth {
            let auth = activemind_gads::auth::load_auth(&path.to_string_lossy())?;
            ctx.ads = Some(Arc::new(GadsRest::new(auth)?));
        }
        if let Some(path) = &settings.ga4_auth {
            ctx.ga4 = Some(Arc::new(Ga4Rest::new(load_google_auth(path)?)?));
        }
        if let Some(path) = &settings.gsc_auth {
            ctx.gsc = Some(Arc::new(GscRest::new(load_google_auth(path)?)?));
        }
        if let Some(path) = &settings.gtm_auth {
            ctx.gtm = Some(Arc::new(GtmRest::new(load_google_auth(path)?)?));
        }
        if let Some(path) = &settings.merchant_key {
            let key = activemind_merchant::check_auth_ready(path)?;
            ctx.merchant = Some(Arc::new(MerchantRest::new(key)?));
        }
        Ok(ctx)
    }

    /// Names of the configured services, for the start-up log.
    pub fn services(&self) -> Vec<&'static str> {
        [
            ("google-ads", self.ads.is_some()),
            ("ga4", self.ga4.is_some()),
            ("search-console", self.gsc.is_some()),
            ("tag-manager", self.gtm.is_some()),
            ("merchant-center", self.merchant.is_some()),
        ]
        .into_iter()
        .filter_map(|(name, on)| on.then_some(name))
        .collect()
    }

    /// The tools of the configured services only.
    pub fn registry(&self) -> Vec<Tool<Self>> {
        let mut tools = Vec::new();
        if self.ads.is_some() {
            tools.extend(activemind_gads::tools::all());
        }
        if self.merchant.is_some() {
            tools.extend(activemind_merchant::tools::tools());
        }
        if self.ga4.is_some() {
            tools.extend(activemind_ga4::tools::tools());
        }
        if self.gsc.is_some() {
            tools.extend(activemind_gsc::tools::tools());
        }
        if self.gtm.is_some() {
            tools.extend(activemind_gtm::tools::tools());
        }
        tools
    }
}

impl AdsContext for Context {
    fn ads(&self) -> &dyn AdsTransport {
        self.ads.as_deref().unwrap_or(&UNCONFIGURED_ADS)
    }

    fn today(&self) -> NaiveDate {
        chrono::Local::now().date_naive()
    }

    /// A single user with their own credential: sees everything.
    fn retain_visible_accounts(&self, _rows: &mut Vec<Value>) {}

    fn sink(&self) -> SinkSettings {
        self.sink.clone()
    }

    fn entity_cache(&self) -> Arc<dyn EntityCache> {
        self.entity_cache.clone()
    }
}

impl Ga4Context for Context {
    fn ga4(&self) -> Result<&dyn Ga4Transport, Error> {
        self.ga4
            .as_deref()
            .ok_or_else(|| not_configured("Google Analytics 4", "ga4_auth"))
    }
}

impl GscContext for Context {
    fn gsc(&self) -> Result<&dyn GscTransport, Error> {
        self.gsc
            .as_deref()
            .ok_or_else(|| not_configured("Search Console", "gsc_auth"))
    }

    fn today(&self) -> NaiveDate {
        chrono::Local::now().date_naive()
    }
}

impl GtmContext for Context {
    fn gtm(&self) -> Result<&dyn GtmTransport, Error> {
        self.gtm
            .as_deref()
            .ok_or_else(|| not_configured("Tag Manager", "gtm_auth"))
    }

    fn sink(&self) -> SinkSettings {
        self.sink.clone()
    }
}

impl MerchantContext for Context {
    fn merchant(&self) -> Result<&dyn MerchantTransport, Error> {
        self.merchant
            .as_deref()
            .ok_or_else(|| not_configured("Merchant Center", "merchant_key"))
    }
}

/// The host of the stand-alone server: no row cap unless one is configured.
#[derive(Debug, Clone, Default)]
pub struct StandaloneHost {
    pub max_rows: Option<u64>,
    pub row_limits: BTreeMap<String, u64>,
}

impl StandaloneHost {
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            max_rows: settings.max_rows,
            row_limits: settings.row_limits.clone(),
        }
    }
}

impl Host<Context> for StandaloneHost {
    fn sink(&self, ctx: &Context) -> SinkSettings {
        ctx.sink.clone()
    }

    fn row_cap(&self, tool: &str) -> Option<u64> {
        self.row_limits.get(tool).copied().or(self.max_rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Ads;
    impl AdsTransport for Ads {
        fn search_stream(&self, _cid: &str, _gaql: &str) -> Result<Value, Error> {
            let results: Vec<Value> = (0..80)
                .map(|i| serde_json::json!({ "campaign": { "id": i.to_string() } }))
                .collect();
            Ok(serde_json::json!([{ "results": results }]))
        }
        fn post(&self, _p: &str, _b: &Value) -> Result<Value, Error> {
            Err("not used".into())
        }
        fn get(&self, _p: &str) -> Result<Value, Error> {
            Err("not used".into())
        }
    }

    struct Google;
    impl Ga4Transport for Google {
        fn admin_get(&self, _p: &str) -> Result<Value, Error> {
            Err("not used".into())
        }
        fn data_post(&self, _p: &str, _b: &Value) -> Result<Value, Error> {
            Err("not used".into())
        }
    }
    impl GscTransport for Google {
        fn api_get(&self, _p: &str) -> Result<Value, Error> {
            Err("not used".into())
        }
        fn api_post(&self, _p: &str, _b: &Value) -> Result<Value, Error> {
            Err("not used".into())
        }
        fn inspect(&self, _b: &Value) -> Result<Value, Error> {
            Err("not used".into())
        }
    }
    impl GtmTransport for Google {
        fn api_get(&self, _p: &str) -> Result<Value, Error> {
            Err("not used".into())
        }
    }
    impl MerchantTransport for Google {
        fn post(&self, _p: &str, _b: &Value) -> Result<Value, Error> {
            Err("not used".into())
        }
        fn get(&self, _p: &str) -> Result<Value, Error> {
            Err("not used".into())
        }
    }

    fn full() -> Context {
        let mut ctx = Context::new();
        ctx.ads = Some(Arc::new(Ads));
        ctx.ga4 = Some(Arc::new(Google));
        ctx.gsc = Some(Arc::new(Google));
        ctx.gtm = Some(Arc::new(Google));
        ctx.merchant = Some(Arc::new(Google));
        ctx
    }

    #[test]
    fn nothing_configured_serves_no_tool() {
        let ctx = Context::from_settings(&Settings::default()).unwrap();
        assert!(ctx.registry().is_empty());
        assert!(ctx.services().is_empty());
    }

    #[test]
    fn a_service_is_served_only_when_configured() {
        let mut ctx = Context::new();
        ctx.gsc = Some(Arc::new(Google));
        let names: Vec<_> = ctx.registry().iter().map(|t| t.name).collect();
        assert!(!names.is_empty());
        assert!(names.iter().all(|n| n.starts_with("gsc_")), "{names:?}");
        assert_eq!(ctx.services(), ["search-console"]);
    }

    #[test]
    fn tool_names_are_unique_across_the_services() {
        let names: Vec<_> = full().registry().iter().map(|t| t.name).collect();
        let mut unique = names.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(names.len(), unique.len(), "duplicate tool names");
        assert!(names.len() > 50, "{}", names.len());
    }

    #[test]
    fn a_configured_file_that_does_not_load_is_an_error() {
        let settings = Settings {
            ga4_auth: Some("/nonexistent/ga4.yaml".into()),
            ..Settings::default()
        };
        assert!(Context::from_settings(&settings).is_err());
    }

    #[test]
    fn no_row_cap_unless_configured_and_the_tool_limit_wins() {
        let host = StandaloneHost::default();
        assert_eq!(host.row_cap("gads_gaql_query"), None);
        let host = StandaloneHost {
            max_rows: Some(100),
            row_limits: [("gads_gaql_query".to_string(), 5)].into(),
        };
        assert_eq!(host.row_cap("gads_gaql_query"), Some(5));
        assert_eq!(host.row_cap("gads_get_search_terms"), Some(100));
    }

    /// End to end on a real tool: without a cap every row comes back, with a
    /// configured cap the default of `limit` is filled.
    #[test]
    fn a_real_tool_returns_every_row_by_default() {
        let ctx = full();
        let registry = ctx.registry();
        let tool = registry
            .iter()
            .find(|t| t.name == "gads_gaql_query")
            .unwrap();
        let args = serde_json::json!({
            "customer_id": "1234567890",
            "gaql": "SELECT campaign.id FROM campaign"
        });
        let rows = |host: &StandaloneHost| -> usize {
            let text = crate::protocol::dispatch_tool(tool, &ctx, host, &args).unwrap();
            let out: Value = serde_json::from_str(&text).unwrap();
            out["rows"].as_array().map_or(0, Vec::len)
        };
        assert_eq!(rows(&StandaloneHost::default()), 80);
        let capped = StandaloneHost {
            max_rows: Some(7),
            ..StandaloneHost::default()
        };
        assert_eq!(rows(&capped), 7);
    }

    /// Every tool, called with no argument at all, either works or names its
    /// code: a refusal born as bare text would come out `unclassified`. The
    /// stubs above fail with the text "not used", the only one allowed here.
    #[test]
    fn a_tool_called_with_no_arguments_never_fails_without_a_code() {
        // The release-notes tool caches what it fetches: keep it out of the crate.
        let tmp = tempfile::tempdir().unwrap();
        let mut ctx = full();
        ctx.sink.auto_persist_dir = Some(tmp.path().to_path_buf());
        let mut refused = 0;
        for tool in ctx.registry() {
            if let Err(e) = (tool.handler)(&ctx, &serde_json::json!({})) {
                if e.message == "not used" {
                    continue;
                }
                refused += 1;
                assert_ne!(
                    e.code,
                    activemind_utils::ErrorCode::Unclassified,
                    "{}: {}",
                    tool.name,
                    e.message
                );
            }
        }
        assert!(refused > 50, "only {refused} tools refused empty arguments");
    }
}
