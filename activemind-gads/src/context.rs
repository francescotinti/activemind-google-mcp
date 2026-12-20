//! What a Google Ads tool asks of its context.

use std::sync::Arc;

use chrono::NaiveDate;
use serde_json::Value;

use activemind_utils::cache::{EntityCache, MemoryEntityCache};
use activemind_utils::persist::SinkSettings;

use crate::gaql::{CAMPAIGN_ENABLED_CLAUSE, CAMPAIGN_NOT_REMOVED_CLAUSE};
use crate::transport::AdsTransport;

/// The market a tool falls back on when the caller names none. Empty by
/// default: no country filter, all locations, all languages, the account
/// currency.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Market {
    /// ISO-2 country code used by the geographic report when the caller gives
    /// no `country_filter`.
    pub country: Option<String>,
    /// Geo target constant ids for the keyword planner tools.
    pub geo_target_ids: Vec<String>,
    /// Language constant id for the keyword planner tools.
    pub language_id: Option<String>,
    /// ISO currency code for the campaign forecast.
    pub currency_code: Option<String>,
}

/// The context of a Google Ads tool: transport, today's date and the host's
/// definition of a "live" campaign.
pub trait AdsContext {
    /// The REST transport.
    fn ads(&self) -> &dyn AdsTransport;

    /// Today's date (relative periods start from here).
    fn today(&self) -> NaiveDate;

    /// Removes from the `customer_client` rows of a listing the accounts the host
    /// of the tools does not want to show. No default on purpose: a host serving
    /// several users with a single credential must decide here.
    fn retain_visible_accounts(&self, rows: &mut Vec<Value>);

    /// Where and when a tool spills rows to a file (row threshold, directory).
    /// Default: threshold 30, directory `activemind-output`.
    fn sink(&self) -> SinkSettings {
        SinkSettings::default()
    }

    /// The "name ↔ ID" cache of the entities. By default a fresh in-memory cache
    /// on every call: a host that wants it to last across calls returns its own
    /// (file, database).
    fn entity_cache(&self) -> Arc<dyn EntityCache> {
        Arc::new(MemoryEntityCache::new())
    }

    /// The default market of the host (see [`Market`]). By default none.
    fn market(&self) -> Market {
        Market::default()
    }

    /// Lowercase markers that tell a brand campaign from its name (substring
    /// match on the lowercased name). By default just `brand`.
    fn brand_campaign_markers(&self) -> Vec<String> {
        vec!["brand".to_string()]
    }

    /// GAQL clause for a "live" campaign. By default just the `ENABLED` status;
    /// the host of the tools can narrow it with a condition of its own.
    fn live_campaign_clause(&self) -> &str {
        CAMPAIGN_ENABLED_CLAUSE
    }

    /// Clause for the tools' `campaign_status` filter: `ENABLED` = live campaign
    /// ([`Self::live_campaign_clause`]), otherwise enabled and paused (only removed
    /// campaigns are excluded).
    fn campaign_status_clause(&self, campaign_status: Option<&str>) -> &str {
        if campaign_status == Some("ENABLED") {
            self.live_campaign_clause()
        } else {
            CAMPAIGN_NOT_REMOVED_CLAUSE
        }
    }
}

/// Ready-to-use context: a transport and the system clock.
pub struct Context {
    pub ads: Arc<dyn AdsTransport>,
    pub today: Arc<dyn Fn() -> NaiveDate + Send + Sync>,
    pub live_campaign_clause: String,
    pub sink: SinkSettings,
    /// Default market of the tools (none by default).
    pub market: Market,
    /// Markers of a brand campaign name (by default just `brand`).
    pub brand_markers: Vec<String>,
}

impl Context {
    pub fn new(ads: Arc<dyn AdsTransport>) -> Self {
        Self {
            ads,
            today: Arc::new(|| chrono::Local::now().date_naive()),
            live_campaign_clause: CAMPAIGN_ENABLED_CLAUSE.to_string(),
            sink: SinkSettings::default(),
            market: Market::default(),
            brand_markers: vec!["brand".to_string()],
        }
    }
}

impl AdsContext for Context {
    fn ads(&self) -> &dyn AdsTransport {
        self.ads.as_ref()
    }

    fn today(&self) -> NaiveDate {
        (self.today)()
    }

    fn live_campaign_clause(&self) -> &str {
        &self.live_campaign_clause
    }

    fn sink(&self) -> SinkSettings {
        self.sink.clone()
    }

    fn market(&self) -> Market {
        self.market.clone()
    }

    fn brand_campaign_markers(&self) -> Vec<String> {
        self.brand_markers.clone()
    }

    /// A single user with their own credential: sees everything.
    fn retain_visible_accounts(&self, _rows: &mut Vec<Value>) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::UnconfiguredAds;

    #[test]
    fn by_default_live_means_only_the_enabled_status() {
        let c = Context::new(Arc::new(UnconfiguredAds));
        assert_eq!(
            c.campaign_status_clause(Some("ENABLED")),
            "campaign.status = 'ENABLED'"
        );
        assert_eq!(
            c.campaign_status_clause(None),
            "campaign.status != 'REMOVED'"
        );
    }

    #[test]
    fn the_host_can_narrow_the_clause() {
        let mut c = Context::new(Arc::new(UnconfiguredAds));
        c.live_campaign_clause = "campaign.status = 'ENABLED' AND campaign.id > 0".into();
        assert_eq!(
            c.campaign_status_clause(Some("ENABLED")),
            "campaign.status = 'ENABLED' AND campaign.id > 0"
        );
        assert_eq!(
            c.campaign_status_clause(Some("ENABLED_AND_PAUSED")),
            CAMPAIGN_NOT_REMOVED_CLAUSE
        );
    }
}
