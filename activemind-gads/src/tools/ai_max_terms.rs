//! `gads_get_ai_max_search_terms` — search terms of ONE Search campaign, with the source of
//! the term and the origin of the served page.
//! The API does not allow reading `search_term_match_source` and `landing_page_source` in the
//! same query: they are joined here by (ad group, normalized URL).

use activemind_utils::Error;
use std::collections::{BTreeMap, HashMap, HashSet};

use crate::dates::{DateDefaults, DateWindow};
use crate::gaql;
use crate::metrics::{dec_from_json_number, i64_of, micros_to_decimal, quantize2_f64, round4_f64};
use crate::transport::results_from_chunks;
use activemind_utils::pyish::{enum_name, py_round2};
use rust_decimal::prelude::ToPrimitive;
use serde::Serialize;
use serde_json::{json, Value};

use super::ai_max::normalize_url;
use activemind_utils::tool::{RowSink, Tool};

use crate::AdsContext;

pub const TERMS_FETCH_LIMIT: usize = 5000;
pub const KEYWORDS_FETCH_LIMIT: usize = 5000;
pub const COMBOS_FETCH_LIMIT: usize = 5000;
pub const LANDING_FETCH_LIMIT: usize = 2000;
const STERILE_CONV_THRESHOLD: f64 = 0.5;
const MAX_HEADLINES: usize = 5;
pub(crate) const SOURCE_ORDER: [&str; 4] = [
    "ADVERTISER_PROVIDED_KEYWORD",
    "AI_MAX_BROAD_MATCH",
    "AI_MAX_KEYWORDLESS",
    "DYNAMIC_SEARCH_ADS",
];
pub(crate) const LP_ADVERTISER: &str = "ADVERTISER";
pub(crate) const LP_AUTOMATIC: &str = "AUTOMATIC";
pub(crate) const LP_MIXED: &str = "MIXED";
pub(crate) const LP_UNKNOWN: &str = "UNKNOWN";
pub const NOTES: [&str; 4] = [
    "rows (search_term_view), pages (ai_max_search_term_ad_combination_view) and ai_pages (landing_page_view) come from three views with different overlap and privacy thresholds: do not add up their totals.",
    "A term with two sources (AI_MAX_BROAD_MATCH and AI_MAX_KEYWORDLESS) shows the same pages on both rows: the combination view does not carry the source.",
    "lp_source UNKNOWN = page missing from landing_page_view (privacy threshold): configured remains the only clue.",
    "keywords comes from the same search_term_view segmented by keyword: only the sources with a keyword (ADVERTISER_PROVIDED_KEYWORD, AI_MAX_BROAD_MATCH) carry it; AI_MAX_KEYWORDLESS rows have an empty list by definition.",
];

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Metrics {
    pub impressions: i64,
    pub clicks: i64,
    pub cost_micros: i64,
    pub conversions: f64,
    pub conversions_value: f64,
}
impl Metrics {
    fn add(&mut self, o: &Self) {
        self.impressions += o.impressions;
        self.clicks += o.clicks;
        self.cost_micros += o.cost_micros;
        self.conversions += o.conversions;
        self.conversions_value += o.conversions_value;
    }
    fn cost(&self) -> f64 {
        quantize2_f64(micros_to_decimal(self.cost_micros))
    }
    fn conv(&self) -> f64 {
        py_round2(self.conversions)
    }
    fn value(&self) -> f64 {
        py_round2(self.conversions_value)
    }
    /// From a REST row (accepts camelCase or snake_case keys).
    pub fn from_json(m: &Value) -> Self {
        let pick = |a: &str, b: &str| {
            if m[a].is_null() {
                m[b].clone()
            } else {
                m[a].clone()
            }
        };
        Self {
            impressions: i64_of(&m["impressions"]),
            clicks: i64_of(&m["clicks"]),
            cost_micros: i64_of(&pick("costMicros", "cost_micros")),
            conversions: dec_from_json_number(&m["conversions"])
                .to_f64()
                .unwrap_or(0.0),
            conversions_value: dec_from_json_number(&pick("conversionsValue", "conversions_value"))
                .to_f64()
                .unwrap_or(0.0),
        }
    }
}

#[derive(Debug, Clone)]
pub struct TermInput {
    pub ad_group_id: String,
    pub ad_group_name: String,
    pub term: String,
    pub status: String,
    pub source: String,
    pub match_type: String,
    pub metrics: Metrics,
}
#[derive(Debug, Clone)]
pub struct KeywordInput {
    pub ad_group_id: String,
    pub term: String,
    pub source: String,
    pub keyword_text: String,
    pub keyword_match_type: String,
    pub metrics: Metrics,
}
#[derive(Debug, Clone)]
pub struct ComboInput {
    pub ad_group_id: String,
    pub term: String,
    pub headline: String,
    pub landing_page: String,
    pub metrics: Metrics,
}
#[derive(Debug, Clone)]
pub struct LandingInput {
    pub ad_group_id: String,
    pub url: String,
    pub source: String,
    pub metrics: Metrics,
}
#[derive(Debug, Clone, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct TermsInputs {
    pub terms: Vec<TermInput>,
    pub keywords: Vec<KeywordInput>,
    pub combos: Vec<ComboInput>,
    pub landing: Vec<LandingInput>,
    pub final_urls: Vec<String>,
    pub terms_limit_hit: bool,
    pub keywords_limit_hit: bool,
    pub combos_limit_hit: bool,
    pub landing_limit_hit: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PageRow {
    pub url: String,
    pub headlines: Vec<String>,
    pub lp_source: String,
    pub advertiser_clicks: i64,
    pub automatic_clicks: i64,
    pub unknown_clicks: i64,
    pub configured: bool,
    pub impressions: i64,
    pub clicks: i64,
    pub cost: f64,
    pub conversions: f64,
    pub value: f64,
}
#[derive(Debug, Clone, Serialize)]
pub struct TermRow {
    pub term: String,
    pub ad_group_id: String,
    pub ad_group_name: String,
    pub source: String,
    pub match_type: String,
    pub status: String,
    pub top_keyword: Option<String>,
    pub top_keyword_match_type: Option<String>,
    pub impressions: i64,
    pub clicks: i64,
    pub ctr: Option<f64>,
    pub cost: f64,
    pub cpc: Option<f64>,
    pub conversions: f64,
    pub cpa: Option<f64>,
    pub value: f64,
    pub roas: Option<f64>,
    pub sterile: bool,
    pub pages_count: i64,
    pub ai_pages_click_share: Option<f64>,
    pub top_page: Option<String>,
    pub top_page_source: Option<String>,
    pub pages: Vec<PageRow>,
    pub keywords: Vec<KeywordRow>,
}
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KeywordRow {
    pub text: String,
    pub match_type: String,
    pub impressions: i64,
    pub clicks: i64,
    pub cost: f64,
    pub conversions: f64,
    pub value: f64,
}
#[derive(Debug, Clone, Serialize)]
pub struct SourceTotal {
    pub source: String,
    pub terms: i64,
    pub impressions: i64,
    pub clicks: i64,
    pub cost: f64,
    pub conversions: f64,
    pub value: f64,
    pub ctr: Option<f64>,
    pub cpc: Option<f64>,
    pub cpa: Option<f64>,
    pub roas: Option<f64>,
    pub cost_share: Option<f64>,
    pub conv_share: Option<f64>,
}
#[derive(Debug, Clone, Serialize, Default)]
pub struct AiPages {
    pub urls: i64,
    pub clicks: i64,
    pub cost: f64,
    pub conversions: f64,
    pub cost_share: Option<f64>,
}
#[derive(Debug, Clone, Serialize, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct Truncated {
    pub terms: bool,
    pub keywords: bool,
    pub combinations: bool,
    pub landing_pages: bool,
}
#[derive(Debug, Clone, Serialize)]
pub struct TermsOutput {
    pub rows: Vec<TermRow>,
    pub by_source: Vec<SourceTotal>,
    pub ai_pages: AiPages,
    pub terms_with_ai_page: i64,
    pub truncated: Truncated,
}

fn ratio(n: f64, d: f64) -> Option<f64> {
    if d > 0.0 {
        Some(py_round2(n / d))
    } else {
        None
    }
}
fn share(part: f64, total: f64) -> Option<f64> {
    if total > 0.0 {
        Some(round4_f64(part / total))
    } else {
        None
    }
}
fn derived(m: &Metrics) -> (Option<f64>, Option<f64>, Option<f64>, Option<f64>) {
    let cost = m.cost();
    let conv = m.conv();
    (
        if m.impressions > 0 {
            Some(py_round2(m.clicks as f64 / m.impressions as f64))
        } else {
            None
        },
        ratio(cost, m.clicks as f64),
        ratio(cost, conv),
        ratio(m.value(), cost),
    )
}
fn is_sterile(cost: f64, conversions: f64) -> bool {
    cost > 0.0 && conversions < STERILE_CONV_THRESHOLD
}
const fn sort_key(m: &Metrics) -> (i64, i64) {
    (-m.cost_micros, -m.clicks)
}

/// Key (ad group, term, normalized URL) → metrics + headlines with clicks, for
/// `ai_max_search_term_ad_combination_view` before the pages are sorted.
type ComboKey = (String, String, String);
type ComboAgg = (Metrics, Vec<(String, i64)>);
/// Key (ad group, term, source) → ad group name/status/match_type/metrics, in order
/// of first occurrence before the final sort of the rows.
type TermKey = (String, String, String);
type TermAgg = (TermKey, String, String, String, Metrics);
/// Key (ad group, term, source, keyword text, match_type) → metrics, for the keyword
/// query before grouping by (ad group, term, source).
type KeywordAggKey = (String, String, String, String, String);
/// Key (ad group, term, source) → keywords (text, match_type, metrics) before the
/// final sort of the keywords of each row.
type KeywordByTermKey = (String, String, String);
type KeywordEntry = (String, String, Metrics);

pub fn build_terms(inputs: TermsInputs) -> TermsOutput {
    let configured: HashSet<String> = inputs.final_urls.iter().map(|u| normalize_url(u)).collect();

    // Origin by (ad group, URL): clicks by source + total for ai_pages.
    let mut lp_clicks: HashMap<(String, String), (i64, i64, i64)> = HashMap::new();
    let mut lp_total = Metrics::default();
    let mut ai_urls: HashSet<String> = HashSet::new();
    let mut ai_pages_m = Metrics::default();
    for l in &inputs.landing {
        let url = normalize_url(&l.url);
        let e = lp_clicks
            .entry((l.ad_group_id.clone(), url.clone()))
            .or_default();
        match l.source.as_str() {
            LP_ADVERTISER => e.0 += l.metrics.clicks,
            LP_AUTOMATIC => e.1 += l.metrics.clicks,
            _ => e.2 += l.metrics.clicks,
        }
        lp_total.add(&l.metrics);
        if l.source == LP_AUTOMATIC {
            ai_pages_m.add(&l.metrics);
            ai_urls.insert(url);
        }
    }

    // Pages by (ad group, term, URL) with headlines.
    let mut pages: BTreeMap<ComboKey, ComboAgg> = BTreeMap::new();
    for c in &inputs.combos {
        let url = normalize_url(&c.landing_page);
        let e = pages
            .entry((c.ad_group_id.clone(), c.term.clone(), url))
            .or_default();
        e.0.add(&c.metrics);
        if let Some(h) = e.1.iter_mut().find(|(h, _)| *h == c.headline) {
            h.1 += c.metrics.clicks;
        } else {
            e.1.push((c.headline.clone(), c.metrics.clicks));
        }
    }
    let mut pages_by_term: HashMap<(String, String), Vec<PageRow>> = HashMap::new();
    for ((ag, term, url), (m, mut heads)) in pages {
        heads.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let (adv, auto, unk) = lp_clicks
            .get(&(ag.clone(), url.clone()))
            .copied()
            .unwrap_or((0, 0, 0));
        let lp_source = match (adv > 0, auto > 0) {
            (true, true) => LP_MIXED,
            (true, false) => LP_ADVERTISER,
            (false, true) => LP_AUTOMATIC,
            (false, false) => LP_UNKNOWN,
        };
        pages_by_term.entry((ag, term)).or_default().push(PageRow {
            configured: configured.contains(&url),
            url,
            headlines: heads
                .into_iter()
                .take(MAX_HEADLINES)
                .map(|(h, _)| h)
                .collect(),
            lp_source: lp_source.to_string(),
            advertiser_clicks: adv,
            automatic_clicks: auto,
            unknown_clicks: unk,
            impressions: m.impressions,
            clicks: m.clicks,
            cost: m.cost(),
            conversions: m.conv(),
            value: m.value(),
        });
    }
    for v in pages_by_term.values_mut() {
        v.sort_by(|a, b| {
            b.clicks
                .cmp(&a.clicks)
                .then_with(|| {
                    b.cost
                        .partial_cmp(&a.cost)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| a.url.cmp(&b.url))
        });
    }

    // Source keywords by (ad group, term, source, text, match_type): sum the metrics
    // of any duplicates, then sort by clicks desc, cost desc, text asc.
    let mut kw_agg: BTreeMap<KeywordAggKey, Metrics> = BTreeMap::new();
    for k in &inputs.keywords {
        kw_agg
            .entry((
                k.ad_group_id.clone(),
                k.term.clone(),
                k.source.clone(),
                k.keyword_text.clone(),
                k.keyword_match_type.clone(),
            ))
            .or_default()
            .add(&k.metrics);
    }
    let mut keywords_by_term: HashMap<KeywordByTermKey, Vec<KeywordEntry>> = HashMap::new();
    for ((ag, term, source, text, match_type), m) in kw_agg {
        keywords_by_term
            .entry((ag, term, source))
            .or_default()
            .push((text, match_type, m));
    }
    for v in keywords_by_term.values_mut() {
        v.sort_by(|a, b| {
            b.2.clicks
                .cmp(&a.2.clicks)
                .then_with(|| b.2.cost_micros.cmp(&a.2.cost_micros))
                .then_with(|| a.0.cmp(&b.0))
        });
    }

    // Rows (ad group, term, source) in order of first occurrence, then sorted.
    let mut acc: Vec<TermAgg> = Vec::new();
    let mut idx: HashMap<TermKey, usize> = HashMap::new();
    let mut total = Metrics::default();
    let mut by_source: Vec<(String, i64, Metrics)> = SOURCE_ORDER
        .iter()
        .map(|s| (s.to_string(), 0, Metrics::default()))
        .collect();
    for t in &inputs.terms {
        let source = if t.source.is_empty() {
            "UNKNOWN".to_string()
        } else {
            t.source.clone()
        };
        let key = (t.ad_group_id.clone(), t.term.clone(), source.clone());
        let i = *idx.entry(key.clone()).or_insert_with(|| {
            acc.push((
                key,
                t.ad_group_name.clone(),
                t.status.clone(),
                t.match_type.clone(),
                Metrics::default(),
            ));
            acc.len() - 1
        });
        acc[i].4.add(&t.metrics);
        total.add(&t.metrics);
    }
    for (key, _, _, _, m) in &acc {
        if let Some(b) = by_source.iter_mut().find(|(s, _, _)| *s == key.2) {
            b.1 += 1;
            b.2.add(m);
        } else {
            let mut mm = Metrics::default();
            mm.add(m);
            by_source.push((key.2.clone(), 1, mm));
        }
    }
    acc.sort_by(|a, b| {
        sort_key(&a.4)
            .cmp(&sort_key(&b.4))
            .then_with(|| a.0.cmp(&b.0))
    });

    let mut terms_with_ai_page = 0i64;
    let rows: Vec<TermRow> = acc
        .into_iter()
        .map(|((ag, term, source), ag_name, status, match_type, m)| {
            let pg = pages_by_term
                .get(&(ag.clone(), term.clone()))
                .cloned()
                .unwrap_or_default();
            let kw: Vec<KeywordRow> = keywords_by_term
                .get(&(ag.clone(), term.clone(), source.clone()))
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|(text, match_type, m)| KeywordRow {
                    text,
                    match_type,
                    impressions: m.impressions,
                    clicks: m.clicks,
                    cost: m.cost(),
                    conversions: m.conv(),
                    value: m.value(),
                })
                .collect();
            let top_keyword = kw.first().map(|k| k.text.clone());
            let top_keyword_match_type = kw.first().map(|k| k.match_type.clone());
            let page_clicks: i64 = pg.iter().map(|p| p.clicks).sum();
            let ai_clicks: i64 = pg
                .iter()
                .filter(|p| p.lp_source == LP_AUTOMATIC || p.lp_source == LP_MIXED)
                .map(|p| p.clicks)
                .sum();
            let ai_share = if page_clicks > 0 {
                Some(round4_f64(ai_clicks as f64 / page_clicks as f64))
            } else {
                None
            };
            if ai_share.is_some_and(|s| s > 0.0) {
                terms_with_ai_page += 1;
            }
            let (ctr, cpc, cpa, roas) = derived(&m);
            let cost = m.cost();
            let conv = m.conv();
            TermRow {
                term,
                ad_group_id: ag,
                ad_group_name: ag_name,
                source,
                match_type,
                status,
                top_keyword,
                top_keyword_match_type,
                impressions: m.impressions,
                clicks: m.clicks,
                ctr,
                cost,
                cpc,
                conversions: conv,
                cpa,
                value: m.value(),
                roas,
                sterile: is_sterile(cost, conv),
                pages_count: pg.len() as i64,
                ai_pages_click_share: ai_share,
                top_page: pg.first().map(|p| p.url.clone()),
                top_page_source: pg.first().map(|p| p.lp_source.clone()),
                pages: pg,
                keywords: kw,
            }
        })
        .collect();

    let total_cost = total.cost();
    let total_conv = total.conv();
    let by_source = by_source
        .into_iter()
        .filter(|(_, n, _)| *n > 0)
        .map(|(source, n, m)| {
            let (ctr, cpc, cpa, roas) = derived(&m);
            SourceTotal {
                source,
                terms: n,
                impressions: m.impressions,
                clicks: m.clicks,
                cost: m.cost(),
                conversions: m.conv(),
                value: m.value(),
                ctr,
                cpc,
                cpa,
                roas,
                cost_share: share(m.cost(), total_cost),
                conv_share: share(m.conv(), total_conv),
            }
        })
        .collect();

    TermsOutput {
        rows,
        by_source,
        ai_pages: AiPages {
            urls: ai_urls.len() as i64,
            clicks: ai_pages_m.clicks,
            cost: ai_pages_m.cost(),
            conversions: ai_pages_m.conv(),
            cost_share: share(ai_pages_m.cost(), lp_total.cost()),
        },
        terms_with_ai_page,
        truncated: Truncated {
            terms: inputs.terms_limit_hit,
            keywords: inputs.keywords_limit_hit,
            combinations: inputs.combos_limit_hit,
            landing_pages: inputs.landing_limit_hit,
        },
    }
}

const DEFAULT_LIMIT: usize = 500;
const MAX_LIMIT: usize = 5000;

pub fn gaql_terms(campaign_id: &str, date_clause: &str) -> String {
    format!(
        "SELECT campaign.id, ad_group.id, ad_group.name, search_term_view.search_term, search_term_view.status, \
         segments.search_term_match_source, segments.search_term_match_type, metrics.impressions, metrics.clicks, \
         metrics.cost_micros, metrics.conversions, metrics.conversions_value FROM search_term_view \
         WHERE segments.date {date_clause} AND campaign.id = {campaign_id} \
         ORDER BY metrics.cost_micros DESC LIMIT {TERMS_FETCH_LIMIT}"
    )
}
/// The ONLY query where `segments.keyword.*` is deliberately selected together
/// with `search_term_match_source`: the API then returns only the rows that have a
/// keyword (`ADVERTISER_PROVIDED_KEYWORD`, `AI_MAX_BROAD_MATCH`) and drops the
/// `AI_MAX_KEYWORDLESS` rows — which is why the terms query (`gaql_terms`) NEVER
/// selects `segments.keyword.*`.
pub fn gaql_keywords(campaign_id: &str, date_clause: &str) -> String {
    format!(
        "SELECT campaign.id, ad_group.id, search_term_view.search_term, segments.search_term_match_source, \
         segments.keyword.info.text, segments.keyword.info.match_type, metrics.impressions, metrics.clicks, \
         metrics.cost_micros, metrics.conversions, metrics.conversions_value FROM search_term_view \
         WHERE segments.date {date_clause} AND campaign.id = {campaign_id} \
         ORDER BY metrics.clicks DESC LIMIT {KEYWORDS_FETCH_LIMIT}"
    )
}
pub fn gaql_combos(campaign_id: &str, date_clause: &str) -> String {
    format!(
        "SELECT campaign.id, ad_group.id, ai_max_search_term_ad_combination_view.search_term, \
         ai_max_search_term_ad_combination_view.headline, ai_max_search_term_ad_combination_view.landing_page, \
         metrics.impressions, metrics.clicks, metrics.cost_micros, metrics.conversions, metrics.conversions_value \
         FROM ai_max_search_term_ad_combination_view WHERE segments.date {date_clause} AND campaign.id = {campaign_id} \
         ORDER BY metrics.clicks DESC LIMIT {COMBOS_FETCH_LIMIT}"
    )
}
pub fn gaql_landing(campaign_id: &str, date_clause: &str) -> String {
    format!(
        "SELECT campaign.id, ad_group.id, landing_page_view.unexpanded_final_url, segments.landing_page_source, \
         metrics.impressions, metrics.clicks, metrics.cost_micros, metrics.conversions, metrics.conversions_value \
         FROM landing_page_view WHERE segments.date {date_clause} AND campaign.id = {campaign_id} \
         ORDER BY metrics.clicks DESC LIMIT {LANDING_FETCH_LIMIT}"
    )
}
pub fn gaql_final_urls(campaign_id: &str) -> String {
    format!(
        "SELECT campaign.id, ad_group_ad.ad.final_urls FROM ad_group_ad \
         WHERE campaign.id = {campaign_id} AND ad_group_ad.status = 'ENABLED' AND ad_group.status = 'ENABLED'"
    )
}

/// `source` filter of the argument → set of allowed enums (None = all).
fn source_filter(arg: Option<&str>) -> Result<Option<Vec<&'static str>>, Error> {
    Ok(match arg.unwrap_or("all") {
        "all" => None,
        "ai_max" => Some(vec!["AI_MAX_BROAD_MATCH", "AI_MAX_KEYWORDLESS"]),
        "keywordless" => Some(vec!["AI_MAX_KEYWORDLESS"]),
        "broad" => Some(vec!["AI_MAX_BROAD_MATCH"]),
        "keyword" => Some(vec!["ADVERTISER_PROVIDED_KEYWORD"]),
        "dsa" => Some(vec!["DYNAMIC_SEARCH_ADS"]),
        other => {
            return Err(Error::invalid(format!(
                "invalid source: {other} (allowed: all, ai_max, keywordless, broad, keyword, dsa)"
            )))
        }
    })
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or("").to_string()
}

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let window = DateWindow::from_args(args, &DateDefaults::Preset("LAST_30_DAYS"), ctx.today())?;
    let date_clause = window.gaql_clause();
    let date_label = window.label;
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let campaign_id = args["campaign_id"]
        .as_str()
        .map(|c| c.replace('-', "").trim().to_string())
        .filter(|c| !c.is_empty() && c.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(|| {
            "missing or non-numeric campaign_id (required: a Search campaign)".to_string()
        })
        .map_err(Error::invalid)?;
    let sources = source_filter(args["source"].as_str())?;
    let min_clicks = match &args["min_clicks"] {
        Value::Null => 0,
        v => v
            .as_i64()
            .filter(|n| *n >= 0)
            .ok_or_else(|| "min_clicks must be an integer ≥ 0".to_string())
            .map_err(Error::invalid)?,
    };
    let limit = match &args["limit"] {
        Value::Null => DEFAULT_LIMIT,
        v => v
            .as_u64()
            .filter(|n| *n > 0)
            .map(|n| (n as usize).clamp(1, MAX_LIMIT))
            .ok_or_else(|| "limit must be an integer between 1 and 5000".to_string())
            .map_err(Error::invalid)?,
    };
    let mut warnings: Vec<String> = Vec::new();

    let meta_gaql = format!(
        "SELECT campaign.id, campaign.name, campaign.ai_max_setting.enable_ai_max FROM campaign WHERE campaign.id = {campaign_id}"
    );
    let meta = results_from_chunks(&ctx.ads().search_stream(&customer_id, &meta_gaql)?)?;
    let Some(c) = meta.first() else {
        return Err(Error::not_found(format!(
            "campaign {campaign_id} not found on account {customer_id}"
        )));
    };
    let ai_max_enabled = c["campaign"]["aiMaxSetting"]["enableAiMax"]
        .as_bool()
        .unwrap_or(false);
    let campaign = json!({ "id": i64_of(&c["campaign"]["id"]).to_string(), "name": s(&c["campaign"]["name"]), "ai_max_enabled": ai_max_enabled });
    if !ai_max_enabled {
        warnings.push("AI Max is off on the campaign: only keyword/DSA sources expected.".into());
    }

    let term_rows = results_from_chunks(
        &ctx.ads()
            .search_stream(&customer_id, &gaql_terms(&campaign_id, &date_clause))?,
    )?;
    let keyword_rows = results_from_chunks(
        &ctx.ads()
            .search_stream(&customer_id, &gaql_keywords(&campaign_id, &date_clause))?,
    )?;
    let combo_rows = results_from_chunks(
        &ctx.ads()
            .search_stream(&customer_id, &gaql_combos(&campaign_id, &date_clause))?,
    )?;
    let lp_rows = results_from_chunks(
        &ctx.ads()
            .search_stream(&customer_id, &gaql_landing(&campaign_id, &date_clause))?,
    )?;
    let ad_rows = results_from_chunks(
        &ctx.ads()
            .search_stream(&customer_id, &gaql_final_urls(&campaign_id))?,
    )?;

    let inputs = TermsInputs {
        terms: term_rows
            .iter()
            .map(|r| TermInput {
                ad_group_id: i64_of(&r["adGroup"]["id"]).to_string(),
                ad_group_name: s(&r["adGroup"]["name"]),
                term: s(&r["searchTermView"]["searchTerm"]),
                status: enum_name(&r["searchTermView"]["status"]).to_string(),
                source: enum_name(&r["segments"]["searchTermMatchSource"]).to_string(),
                match_type: enum_name(&r["segments"]["searchTermMatchType"]).to_string(),
                metrics: Metrics::from_json(&r["metrics"]),
            })
            .collect(),
        keywords: keyword_rows
            .iter()
            .map(|r| KeywordInput {
                ad_group_id: i64_of(&r["adGroup"]["id"]).to_string(),
                term: s(&r["searchTermView"]["searchTerm"]),
                source: enum_name(&r["segments"]["searchTermMatchSource"]).to_string(),
                keyword_text: s(&r["segments"]["keyword"]["info"]["text"]),
                keyword_match_type: enum_name(&r["segments"]["keyword"]["info"]["matchType"])
                    .to_string(),
                metrics: Metrics::from_json(&r["metrics"]),
            })
            .collect(),
        combos: combo_rows
            .iter()
            .map(|r| {
                let v = &r["aiMaxSearchTermAdCombinationView"];
                ComboInput {
                    ad_group_id: i64_of(&r["adGroup"]["id"]).to_string(),
                    term: s(&v["searchTerm"]),
                    headline: s(&v["headline"]),
                    landing_page: s(&v["landingPage"]),
                    metrics: Metrics::from_json(&r["metrics"]),
                }
            })
            .collect(),
        landing: lp_rows
            .iter()
            .map(|r| LandingInput {
                ad_group_id: i64_of(&r["adGroup"]["id"]).to_string(),
                url: s(&r["landingPageView"]["unexpandedFinalUrl"]),
                source: enum_name(&r["segments"]["landingPageSource"]).to_string(),
                metrics: Metrics::from_json(&r["metrics"]),
            })
            .collect(),
        final_urls: ad_rows
            .iter()
            .filter_map(|r| r["adGroupAd"]["ad"]["finalUrls"].as_array())
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        terms_limit_hit: term_rows.len() >= TERMS_FETCH_LIMIT,
        keywords_limit_hit: keyword_rows.len() >= KEYWORDS_FETCH_LIMIT,
        combos_limit_hit: combo_rows.len() >= COMBOS_FETCH_LIMIT,
        landing_limit_hit: lp_rows.len() >= LANDING_FETCH_LIMIT,
    };
    let out = build_terms(inputs);
    if out.truncated.terms {
        warnings.push(format!(
            "Terms truncated to {TERMS_FETCH_LIMIT} rows (sorted by cost)."
        ));
    }
    if out.truncated.keywords {
        warnings.push(format!(
            "Keywords truncated to {KEYWORDS_FETCH_LIMIT} rows: some terms may not show the source keyword."
        ));
    }
    if out.truncated.combinations {
        warnings.push(format!(
            "Combinations truncated to {COMBOS_FETCH_LIMIT} rows: some served pages may be missing."
        ));
    }
    if out.truncated.landing_pages {
        warnings.push(format!(
            "Landing pages truncated to {LANDING_FETCH_LIMIT} rows: some origins show as UNKNOWN."
        ));
    }

    let filtered: Vec<&TermRow> = out
        .rows
        .iter()
        .filter(|r| {
            sources
                .as_ref()
                .is_none_or(|set| set.contains(&r.source.as_str()))
        })
        .filter(|r| r.clicks >= min_clicks)
        .collect();
    let total_rows = filtered.len();
    let rows: Vec<Value> = filtered
        .iter()
        .take(limit)
        .map(|r| serde_json::to_value(r).unwrap_or(Value::Null))
        .collect();
    Ok(json!({
        "customer_id": customer_id, "campaign": campaign,
        "period": { "date_range": date_label, "clause": date_clause },
        "summary": { "by_source": out.by_source, "ai_pages": out.ai_pages, "terms_with_ai_page": out.terms_with_ai_page, "rows_total": out.rows.len() },
        "returned": rows.len(), "rows": rows, "total_rows": total_rows,
        "truncated": out.truncated, "warnings": warnings, "notes": NOTES,
    }))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_get_ai_max_search_terms",
        description: "Search terms of ONE Search campaign with the source that triggered them (segments.search_term_match_source: keyword | AI Max broad | AI Max keywordless | DSA), status (added/excluded), the purchased keyword or keywords the term came from (keywords[]/top_keyword — empty for AI_MAX_KEYWORDLESS terms, which by definition have no source keyword), metrics and, for each term, the pages served (ai_max_search_term_ad_combination_view) with their origin (landing_page_view + segments.landing_page_source: ADVERTISER | AUTOMATIC=chosen by Google AI | MIXED | UNKNOWN) and the configured flag. The views do not add up. campaign_id required; filters source (all|ai_max|keywordless|broad|keyword|dsa), min_clicks, limit (default 500, max 5000). Period: date_range or start_date/end_date.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes" },
                    "campaign_id": { "type": "string", "description": "Search campaign (required)" },
                    "date_range": { "type": "string", "default": "LAST_30_DAYS" },
                    "start_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" },
                    "end_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" },
                    "source": { "type": ["string", "null"], "description": "all | ai_max | keywordless | broad | keyword | dsa" },
                    "min_clicks": { "type": "integer", "default": 0 },
                    "limit": { "type": "integer", "default": 500, "description": "Rows returned (max 5000)" }
                },
                "required": ["customer_id", "campaign_id"]
            })
        },
        handler,
        cap: None,
        row_sink: Some(RowSink::auto("rows", "aimax-terms", "ai-max-terms")),
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::AdsTransport;
    use crate::Context;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::sync::{Arc, Mutex};

    struct SeqStub(Vec<Value>, AtomicUsize, Mutex<Vec<String>>);
    impl AdsTransport for SeqStub {
        fn search_stream(&self, _cid: &str, gaql: &str) -> Result<Value, Error> {
            self.2.lock().unwrap().push(gaql.to_string());
            let i = self.1.fetch_add(1, AtomicOrdering::SeqCst);
            self.0
                .get(i)
                .cloned()
                .ok_or_else(|| "stub exhausted".to_string())
                .map_err(Into::into)
        }
        fn post(&self, _p: &str, _b: &Value) -> Result<Value, Error> {
            unimplemented!()
        }
        fn get(&self, _p: &str) -> Result<Value, Error> {
            unimplemented!()
        }
    }
    fn chunks(rows: Vec<Value>) -> Value {
        json!([{ "results": rows }])
    }
    fn ctx_with(responses: Vec<Value>) -> (Context, Arc<SeqStub>) {
        let stub = Arc::new(SeqStub(responses, AtomicUsize::new(0), Mutex::new(vec![])));
        let mut c = Context::new(stub.clone());
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 9, 15).unwrap());
        (c, stub)
    }
    fn jm(imp: i64, clicks: i64, cost_micros: i64, conv: f64) -> Value {
        json!({ "impressions": imp.to_string(), "clicks": clicks.to_string(), "costMicros": cost_micros.to_string(), "conversions": conv, "conversionsValue": conv * 50.0 })
    }
    fn tool_fixture() -> Vec<Value> {
        vec![
            chunks(vec![
                json!({ "campaign": { "id": "22900000001", "name": "Search | Category A", "aiMaxSetting": { "enableAiMax": true } } }),
            ]),
            chunks(vec![
                json!({ "adGroup": { "id": "1", "name": "Group A" }, "searchTermView": { "searchTerm": "boot lacing", "status": "NONE" },
                        "segments": { "searchTermMatchSource": "AI_MAX_BROAD_MATCH", "searchTermMatchType": "AI_MAX" }, "metrics": jm(37, 8, 550_988, 0.0) }),
                json!({ "adGroup": { "id": "1", "name": "Group A" }, "searchTermView": { "searchTerm": "winter boots", "status": "ADDED" },
                        "segments": { "searchTermMatchSource": "ADVERTISER_PROVIDED_KEYWORD", "searchTermMatchType": "BROAD" }, "metrics": jm(500, 100, 60_000_000, 4.0) }),
            ]),
            chunks(vec![
                json!({ "adGroup": { "id": "1" }, "searchTermView": { "searchTerm": "boot lacing" },
                        "segments": { "searchTermMatchSource": "AI_MAX_BROAD_MATCH", "keyword": { "info": { "text": "winter trail boot off road", "matchType": "EXACT" } } }, "metrics": jm(20, 4, 300_000, 0.0) }),
                json!({ "adGroup": { "id": "1" }, "searchTermView": { "searchTerm": "winter boots" },
                        "segments": { "searchTermMatchSource": "ADVERTISER_PROVIDED_KEYWORD", "keyword": { "info": { "text": "winter boots", "matchType": "BROAD" } } }, "metrics": jm(500, 100, 60_000_000, 4.0) }),
            ]),
            chunks(vec![
                json!({ "adGroup": { "id": "1" }, "aiMaxSearchTermAdCombinationView": { "searchTerm": "boot lacing", "headline": "How to lace", "landingPage": "https://example.com/en/how-to-lace-boots1" }, "metrics": jm(36, 9, 639_241, 0.0) }),
            ]),
            chunks(vec![
                json!({ "adGroup": { "id": "1" }, "landingPageView": { "unexpandedFinalUrl": "https://example.com/en/how-to-lace-boots1" }, "segments": { "landingPageSource": "AUTOMATIC" }, "metrics": jm(2818, 290, 34_075_602, 0.0) }),
            ]),
            chunks(vec![
                json!({ "adGroupAd": { "ad": { "finalUrls": ["https://example.com/en/boots/winter-boots.html"] } } }),
            ]),
        ]
    }

    #[test]
    fn tool_period_preset_new_and_range_custom_in_the_gaql() {
        let (c, stub) = ctx_with(tool_fixture());
        handler(
            &c,
            &json!({"customer_id": "1", "campaign_id": "22900000001",
                     "date_range": "LAST_WEEK_SUN_SAT"}),
        )
        .unwrap();
        assert!(stub.2.lock().unwrap()[1].contains("segments.date DURING LAST_WEEK_SUN_SAT"));
        let (c, stub) = ctx_with(tool_fixture());
        let out = handler(
            &c,
            &json!({"customer_id": "1", "campaign_id": "22900000001",
                     "start_date": "2026-09-01", "end_date": "2026-09-14"}),
        )
        .unwrap();
        assert!(stub.2.lock().unwrap()[1]
            .contains("segments.date BETWEEN '2026-09-01' AND '2026-09-14'"));
        assert_eq!(out["period"]["date_range"], "2026-09-01_to_2026-09-14");
    }

    #[test]
    fn tool_campaign_id_required() {
        let (c, _) = ctx_with(vec![]);
        let err = handler(&c, &json!({"customer_id": "123"})).unwrap_err();
        assert!(err.message.contains("campaign_id"));
    }

    #[test]
    fn tool_six_query_rows_and_pages() {
        let (c, stub) = ctx_with(tool_fixture());
        let out = handler(
            &c,
            &json!({"customer_id": "123-456-7890", "campaign_id": "22900000001"}),
        )
        .unwrap();
        let gaqls = stub.2.lock().unwrap().clone();
        assert_eq!(gaqls.len(), 6);
        assert!(
            gaqls[1].contains("FROM search_term_view")
                && gaqls[1].contains("segments.search_term_match_source")
                && gaqls[1].contains("search_term_view.status")
        );
        assert!(!gaqls[1].contains("segments.keyword"));
        assert!(
            gaqls[1].contains("campaign.id = 22900000001")
                && gaqls[1].contains("DURING LAST_30_DAYS")
        );
        assert!(gaqls[2].contains("FROM search_term_view"));
        assert!(gaqls[2].contains("segments.keyword.info.text"));
        assert!(gaqls[3].contains("FROM ai_max_search_term_ad_combination_view"));
        assert!(
            gaqls[4].contains("FROM landing_page_view")
                && gaqls[4].contains("segments.landing_page_source")
        );
        assert!(gaqls[5].contains("FROM ad_group_ad WHERE"));
        assert_eq!(out["campaign"]["name"], "Search | Category A");
        assert_eq!(out["campaign"]["ai_max_enabled"], true);
        assert_eq!(out["total_rows"], 2);
        assert_eq!(out["returned"], 2);
        assert_eq!(out["rows"][0]["term"], "winter boots");
        assert_eq!(out["rows"][0]["top_keyword"], "winter boots");
        assert_eq!(out["rows"][1]["source"], "AI_MAX_BROAD_MATCH");
        assert_eq!(out["rows"][1]["top_keyword"], "winter trail boot off road");
        assert_eq!(out["rows"][1]["top_keyword_match_type"], "EXACT");
        assert_eq!(out["rows"][1]["pages"][0]["lp_source"], "AUTOMATIC");
        assert_eq!(out["rows"][1]["pages"][0]["automatic_clicks"], 290);
        assert_eq!(out["summary"]["ai_pages"]["urls"], 1);
        assert_eq!(out["truncated"]["terms"], false);
        assert_eq!(out["truncated"]["keywords"], false);
        assert_eq!(out["warnings"].as_array().unwrap().len(), 0);
        assert_eq!(out["notes"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn tool_filters_source_min_clicks_limit_and_ai_max_off() {
        let mut fx = tool_fixture();
        fx[0] = chunks(vec![
            json!({ "campaign": { "id": "22900000001", "name": "Off", "aiMaxSetting": { "enableAiMax": false } } }),
        ]);
        let (c, _) = ctx_with(fx);
        let out = handler(
            &c,
            &json!({"customer_id": "123", "campaign_id": "22900000001", "source": "ai_max", "min_clicks": 5, "limit": 1}),
        )
        .unwrap();
        assert_eq!(out["total_rows"], 1, "only the AI Max row with >=5 clicks");
        assert_eq!(out["returned"], 1);
        assert_eq!(out["rows"][0]["source"], "AI_MAX_BROAD_MATCH");
        assert!(out["warnings"][0]
            .as_str()
            .unwrap()
            .contains("AI Max is off"));
    }

    #[test]
    fn tool_campaign_nonexistent() {
        let (c, _) = ctx_with(vec![chunks(vec![])]);
        let err = handler(&c, &json!({"customer_id": "123", "campaign_id": "1"})).unwrap_err();
        assert!(err.message.contains("not found"));
    }

    fn meta_only_fixture() -> Vec<Value> {
        vec![chunks(vec![
            json!({ "campaign": { "id": "22900000001", "name": "Search | Category A", "aiMaxSetting": { "enableAiMax": true } } }),
        ])]
    }

    #[test]
    fn tool_source_not_valid_error() {
        let (c, _) = ctx_with(meta_only_fixture());
        let err = handler(
            &c,
            &json!({"customer_id": "123", "campaign_id": "22900000001", "source": "bogus"}),
        )
        .unwrap_err();
        assert!(err.message.contains("invalid source"));
    }

    #[test]
    fn tool_min_clicks_and_limit_malformed_error() {
        let (c, _) = ctx_with(meta_only_fixture());
        let err = handler(
            &c,
            &json!({"customer_id": "123", "campaign_id": "22900000001", "min_clicks": -1}),
        )
        .unwrap_err();
        assert!(err.message.contains("min_clicks must be an integer"));

        let (c2, _) = ctx_with(meta_only_fixture());
        let err2 = handler(
            &c2,
            &json!({"customer_id": "123", "campaign_id": "22900000001", "limit": "abc"}),
        )
        .unwrap_err();
        assert!(err2.message.contains("limit must be an integer"));
    }

    fn m(imp: i64, clicks: i64, cost_micros: i64, conv: f64) -> Metrics {
        Metrics {
            impressions: imp,
            clicks,
            cost_micros,
            conversions: conv,
            conversions_value: conv * 50.0,
        }
    }
    fn term(ag: &str, t: &str, source: &str, status: &str, mm: Metrics) -> TermInput {
        TermInput {
            ad_group_id: ag.into(),
            ad_group_name: format!("AG {ag}"),
            term: t.into(),
            status: status.into(),
            source: source.into(),
            match_type: if source.starts_with("AI_MAX") {
                "AI_MAX".into()
            } else {
                "BROAD".into()
            },
            metrics: mm,
        }
    }
    fn kw(
        ag: &str,
        t: &str,
        source: &str,
        text: &str,
        match_type: &str,
        mm: Metrics,
    ) -> KeywordInput {
        KeywordInput {
            ad_group_id: ag.into(),
            term: t.into(),
            source: source.into(),
            keyword_text: text.into(),
            keyword_match_type: match_type.into(),
            metrics: mm,
        }
    }
    fn combo(ag: &str, t: &str, h: &str, url: &str, mm: Metrics) -> ComboInput {
        ComboInput {
            ad_group_id: ag.into(),
            term: t.into(),
            headline: h.into(),
            landing_page: url.into(),
            metrics: mm,
        }
    }
    fn lp(ag: &str, url: &str, source: &str, mm: Metrics) -> LandingInput {
        LandingInput {
            ad_group_id: ag.into(),
            url: url.into(),
            source: source.into(),
            metrics: mm,
        }
    }
    fn fixture() -> TermsInputs {
        TermsInputs {
            terms: vec![
                term(
                    "1",
                    "boot lacing",
                    "AI_MAX_BROAD_MATCH",
                    "NONE",
                    m(37, 8, 550_988, 0.0),
                ),
                term(
                    "1",
                    "boot lacing",
                    "AI_MAX_KEYWORDLESS",
                    "NONE",
                    m(3, 2, 110_486, 0.0),
                ),
                term(
                    "1",
                    "rubber sole",
                    "AI_MAX_KEYWORDLESS",
                    "EXCLUDED",
                    m(3, 2, 1_146_287, 0.0),
                ),
                term(
                    "1",
                    "winter boots",
                    "ADVERTISER_PROVIDED_KEYWORD",
                    "ADDED",
                    m(500, 100, 60_000_000, 4.0),
                ),
                term(
                    "2",
                    "boot laces",
                    "AI_MAX_BROAD_MATCH",
                    "NONE",
                    m(34, 7, 8_413_477, 1.0),
                ),
            ],
            keywords: vec![
                kw(
                    "1",
                    "boot lacing",
                    "AI_MAX_BROAD_MATCH",
                    "winter trail boot off road",
                    "EXACT",
                    m(10, 4, 300_000, 0.0),
                ),
                kw(
                    "1",
                    "boot lacing",
                    "AI_MAX_BROAD_MATCH",
                    "waterproof winter boot",
                    "PHRASE",
                    m(6, 2, 150_000, 0.0),
                ),
                kw(
                    "1",
                    "winter boots",
                    "ADVERTISER_PROVIDED_KEYWORD",
                    "winter boots",
                    "EXACT",
                    m(500, 100, 60_000_000, 4.0),
                ),
            ],
            combos: vec![
                combo(
                    "1",
                    "boot lacing",
                    "How to lace trail boots",
                    "https://example.com/en/how-to-lace-boots1",
                    m(36, 9, 639_241, 0.0),
                ),
                combo(
                    "1",
                    "boot lacing",
                    "How to lace | The closure",
                    "https://example.com/en/how-to-lace-boots1",
                    m(10, 3, 200_000, 0.0),
                ),
                combo(
                    "1",
                    "boot lacing",
                    "Scarpe invernali",
                    "https://example.com/en/boots/winter-boots.html",
                    m(5, 1, 50_000, 0.0),
                ),
                combo(
                    "1",
                    "winter boots",
                    "Scarpe invernali",
                    "https://example.com/en/boots/winter-boots.html?gad_source=1",
                    m(400, 90, 50_000_000, 4.0),
                ),
                combo(
                    "2",
                    "boot laces",
                    "Tubular draft stoppers",
                    "https://example.com/en/draft-stoppers.html",
                    m(30, 7, 8_000_000, 1.0),
                ),
            ],
            landing: vec![
                lp(
                    "1",
                    "https://example.com/en/how-to-lace-boots1",
                    "AUTOMATIC",
                    m(2818, 290, 34_075_602, 0.0),
                ),
                lp(
                    "1",
                    "https://example.com/en/boots/winter-boots.html",
                    "ADVERTISER",
                    m(11111, 1061, 678_945_317, 10.2),
                ),
                lp(
                    "1",
                    "https://example.com/en/boots/winter-boots.html",
                    "AUTOMATIC",
                    m(100, 20, 1_000_000, 0.0),
                ),
            ],
            final_urls: vec!["https://example.com/en/boots/winter-boots.html".into()],
            terms_limit_hit: false,
            keywords_limit_hit: false,
            combos_limit_hit: false,
            landing_limit_hit: true,
        }
    }

    #[test]
    fn one_row_per_term_and_source_sorted_by_cost() {
        let out = build_terms(fixture());
        let keys: Vec<(String, String, String)> = out
            .rows
            .iter()
            .map(|r| (r.ad_group_id.clone(), r.term.clone(), r.source.clone()))
            .collect();
        assert_eq!(
            keys[0],
            (
                "1".into(),
                "winter boots".into(),
                "ADVERTISER_PROVIDED_KEYWORD".into()
            )
        );
        assert_eq!(
            keys[1],
            ("2".into(), "boot laces".into(), "AI_MAX_BROAD_MATCH".into())
        );
        assert_eq!(out.rows.len(), 5);
        let r = &out.rows[0];
        assert_eq!(r.cost, 60.0);
        assert_eq!(r.ctr, Some(0.2));
        assert_eq!(r.cpa, Some(15.0));
        assert_eq!(r.status, "ADDED");
        assert!(!r.sterile);
        assert_eq!(r.top_keyword.as_deref(), Some("winter boots"));
        assert_eq!(r.top_keyword_match_type.as_deref(), Some("EXACT"));
        assert_eq!(r.keywords.len(), 1);
        let sterile = out.rows.iter().find(|r| r.term == "rubber sole").unwrap();
        assert!(sterile.sterile);
        assert_eq!(sterile.status, "EXCLUDED");
        assert_eq!(sterile.pages_count, 0);
        assert_eq!(sterile.ai_pages_click_share, None);
        assert!(
            sterile.keywords.is_empty(),
            "AI_MAX_KEYWORDLESS without keyword"
        );
        assert_eq!(sterile.top_keyword, None);
    }

    #[test]
    fn pages_joined_with_origin_and_same_on_both_sources() {
        let out = build_terms(fixture());
        let broad = out
            .rows
            .iter()
            .find(|r| r.term == "boot lacing" && r.source == "AI_MAX_BROAD_MATCH")
            .unwrap();
        let kwless = out
            .rows
            .iter()
            .find(|r| r.term == "boot lacing" && r.source == "AI_MAX_KEYWORDLESS")
            .unwrap();
        assert_eq!(broad.pages.len(), 2);
        assert_eq!(
            broad.pages, kwless.pages,
            "same pages for the two sources of the same term"
        );
        let p0 = &broad.pages[0];
        assert_eq!(p0.url, "https://example.com/en/how-to-lace-boots1");
        assert_eq!(p0.lp_source, LP_AUTOMATIC);
        assert_eq!(p0.automatic_clicks, 290);
        assert_eq!(p0.advertiser_clicks, 0);
        assert!(!p0.configured);
        assert_eq!(p0.clicks, 12);
        assert_eq!(
            p0.headlines,
            vec!["How to lace trail boots", "How to lace | The closure"]
        );
        let p1 = &broad.pages[1];
        assert_eq!(p1.lp_source, LP_MIXED);
        assert!(p1.configured);
        assert_eq!(broad.pages_count, 2);
        assert_eq!(broad.ai_pages_click_share, Some(1.0));
        assert_eq!(
            broad.top_page.as_deref(),
            Some("https://example.com/en/how-to-lace-boots1")
        );
        assert_eq!(broad.top_page_source.as_deref(), Some(LP_AUTOMATIC));
        assert_eq!(broad.keywords.len(), 2, "sorted by clicks desc");
        assert_eq!(broad.keywords[0].text, "winter trail boot off road");
        assert_eq!(broad.keywords[0].match_type, "EXACT");
        assert_eq!(broad.keywords[0].clicks, 4);
        assert_eq!(broad.keywords[1].text, "waterproof winter boot");
        assert_eq!(broad.keywords[1].match_type, "PHRASE");
        assert_eq!(broad.keywords[1].clicks, 2);
        assert_eq!(
            broad.top_keyword.as_deref(),
            Some("winter trail boot off road")
        );
        assert_eq!(broad.top_keyword_match_type.as_deref(), Some("EXACT"));
        assert!(
            kwless.keywords.is_empty(),
            "AI_MAX_KEYWORDLESS carries no keyword even when the broad source of the same term has some"
        );
        assert_eq!(kwless.top_keyword, None);
        let kw = out.rows.iter().find(|r| r.term == "winter boots").unwrap();
        assert_eq!(
            kw.pages[0].url, "https://example.com/en/boots/winter-boots.html",
            "tracking parameters stripped"
        );
        let stoppers = out.rows.iter().find(|r| r.term == "boot laces").unwrap();
        assert_eq!(
            stoppers.pages[0].lp_source, LP_UNKNOWN,
            "URL missing from landing_page_view"
        );
        assert_eq!(stoppers.ai_pages_click_share, Some(0.0));
        assert!(
            stoppers.keywords.is_empty(),
            "no keyword in the fixture for this term"
        );
    }

    #[test]
    fn summary_of_sources_ai_pages_and_truncation() {
        let out = build_terms(fixture());
        let sources: Vec<&str> = out.by_source.iter().map(|s| s.source.as_str()).collect();
        assert_eq!(
            sources,
            vec![
                "ADVERTISER_PROVIDED_KEYWORD",
                "AI_MAX_BROAD_MATCH",
                "AI_MAX_KEYWORDLESS"
            ]
        );
        assert_eq!(out.by_source[1].terms, 2);
        // total terms cost = 60 + 0.55 + 0.11 + 1.15 + 8.41 = 70.22 (ADVERTISER 60.0).
        assert_eq!(out.by_source[0].cost_share, Some(round4_f64(60.0 / 70.22)));
        assert_eq!(out.ai_pages.urls, 2);
        assert_eq!(out.ai_pages.clicks, 310);
        assert_eq!(out.ai_pages.cost, 35.08);
        // total landing cost = sum of raw micros (34_075_602+678_945_317+1_000_000=714_020_919)
        // then ONE quantize (like the Bucket of ai_max.rs) = 714.02, not round-then-sum (714.03).
        assert_eq!(out.ai_pages.cost_share, Some(round4_f64(35.08 / 714.02)));
        // pages_by_term is keyed by (ad_group_id, term) WITHOUT the source (by design, see
        // the test above: same pages on AI_MAX_BROAD_MATCH and AI_MAX_KEYWORDLESS of
        // "boot lacing"). "winter boots" (ADVERTISER_PROVIDED_KEYWORD) shares
        // its URL with the MIXED page (adv=1061>0 and auto=20>0): its combo (90 clicks)
        // is therefore all on an AUTOMATIC|MIXED page → ai_pages_click_share=1.0 even for
        // a term whose source is the advertiser.
        // Counted: "boot lacing"/BROAD, "boot lacing"/KEYWORDLESS,
        // "winter boots"/ADVERTISER = 3. "rubber sole" has 0 pages (None, not
        // counted) and "boot laces" has share 0.0 (UNKNOWN page, not counted).
        assert_eq!(out.terms_with_ai_page, 3);
        assert!(!out.truncated.terms);
        assert!(!out.truncated.keywords);
        assert!(out.truncated.landing_pages);
        assert_eq!(NOTES.len(), 4);
    }
}
