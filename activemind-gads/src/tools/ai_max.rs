//! `gads_get_ai_max_report`: AI Max report for Search campaigns.
//!
//! Reads the three resources introduced with API v25:
//!
//! - `segments.search_term_match_source` on `search_term_view`: the only source that tells apart
//!   advertiser keywords, AI Max broad match (keyword expansion) and keywordless AI Max (site/ads),
//!   besides DSA and PMax. The older `search_term_match_type = AI_MAX` merges the two AI Max
//!   sources: here they stay separate.
//! - `ai_max_search_term_ad_combination_view`: per term, the headline served (including those
//!   written by Google) and the landing page served.
//! - `expanded_landing_page_view.expanded_final_url`: where people actually landed; compared with
//!   the final URLs configured on the ads to count the pages "expanded" by Google.
//!
//! Pitfalls verified against the live API:
//! - selecting `segments.keyword.*` together with the match source drops the keywordless rows → the
//!   terms query NEVER selects the keyword;
//! - the three views do NOT add up (overlap + privacy threshold): the report keeps them in separate
//!   sections and says so in `notes`;
//! - `campaign.ai_max_setting.enable_ai_max` is filterable in GAQL, but here it is read on ALL
//!   active Search campaigns, so campaigns with AI Max off show up with `ai_max_enabled=false` (a
//!   census, not just a report).

use activemind_utils::Error;
use std::collections::{BTreeMap, HashMap, HashSet};

use crate::dates::{DateDefaults, DateWindow};
use crate::gaql;
use crate::metrics::{dec_from_json_number, i64_of, micros_to_decimal, quantize2_f64, round4_f64};
use crate::transport::results_from_chunks;
use activemind_utils::pyish::{enum_name, py_round2};
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

/// Maximum rows read from `search_term_view` (sorted by cost: the truncated tail costs ~0). Beyond
/// that → explicit warning in the payload.
const TERMS_FETCH_LIMIT: usize = 5000;
/// Maximum rows read from the combination / served-URL views.
const VIEW_FETCH_LIMIT: usize = 200;
const DEFAULT_TOP_N: usize = 15;
const MAX_TOP_N: usize = 50;
/// Below this threshold a term counts as "without conversions".
const STERILE_CONV_THRESHOLD: f64 = 0.5;

const SOURCE_KEYWORD: &str = "ADVERTISER_PROVIDED_KEYWORD";
const SOURCE_AI_BROAD: &str = "AI_MAX_BROAD_MATCH";
const SOURCE_AI_KEYWORDLESS: &str = "AI_MAX_KEYWORDLESS";
const SOURCE_DSA: &str = "DYNAMIC_SEARCH_ADS";

/// Fixed order of the sources in the payload (the others follow in first-occurrence order).
const SOURCE_ORDER: [&str; 4] = [
    SOURCE_KEYWORD,
    SOURCE_AI_BROAD,
    SOURCE_AI_KEYWORDLESS,
    SOURCE_DSA,
];

const NOTES: [&str; 4] = [
    "The by_source, top_combinations and served_urls sections come from three different views that overlap and apply privacy thresholds: do not add their totals to each other or to the campaign total.",
    "match_type AI_MAX (legacy report) = AI_MAX_BROAD_MATCH + AI_MAX_KEYWORDLESS: here the two sources stay separate.",
    "served_urls.configured=false = page chosen by Google (final URL expansion) and not among the final URLs of the active ads.",
    "served_urls.dsa=true = DSA ad group: the page is chosen by the dynamic ad, not by URL expansion — never counted among the expanded ones.",
];

fn source_label(source: &str) -> &'static str {
    match source {
        SOURCE_KEYWORD => "advertiser keyword",
        SOURCE_AI_BROAD => "AI Max: keyword expansion (broad)",
        SOURCE_AI_KEYWORDLESS => "AI Max: keywordless (site and ads)",
        SOURCE_DSA => "dynamic ads (DSA)",
        "PERFORMANCE_MAX" => "Performance Max",
        "VERTICAL_ADS_DATA_FEED" => "vertical feeds",
        _ => "unknown source",
    }
}

fn is_ai_max_source(source: &str) -> bool {
    source == SOURCE_AI_BROAD || source == SOURCE_AI_KEYWORDLESS
}

fn is_sterile(cost: f64, conversions: f64) -> bool {
    cost > 0.0 && conversions < STERILE_CONV_THRESHOLD
}

#[derive(Default, Clone)]
struct Bucket {
    rows: i64,
    impressions: i64,
    clicks: i64,
    cost_micros: i64,
    conversions: Decimal,
    conversions_value: Decimal,
}

impl Bucket {
    fn add(&mut self, metrics: &Value) {
        self.rows += 1;
        self.impressions += i64_of(&metrics["impressions"]);
        self.clicks += i64_of(&metrics["clicks"]);
        self.cost_micros += i64_of(&metrics["costMicros"]);
        self.conversions += dec_from_json_number(&metrics["conversions"]);
        self.conversions_value += dec_from_json_number(&metrics["conversionsValue"]);
    }

    fn cost(&self) -> f64 {
        quantize2_f64(micros_to_decimal(self.cost_micros))
    }

    fn conversions_f64(&self) -> f64 {
        quantize2_f64(self.conversions)
    }

    fn value_f64(&self) -> f64 {
        quantize2_f64(self.conversions_value)
    }

    /// Absolute + derived metrics (null on a zero denominator).
    fn to_json(&self) -> Map<String, Value> {
        let cost = self.cost();
        let conv = self.conversions_f64();
        let value = self.value_f64();
        let mut m = Map::new();
        m.insert("impressions".into(), json!(self.impressions));
        m.insert("clicks".into(), json!(self.clicks));
        m.insert("cost".into(), json!(cost));
        m.insert("conversions".into(), json!(conv));
        m.insert("conversions_value".into(), json!(value));
        m.insert(
            "ctr_percent".into(),
            if self.impressions > 0 {
                json!(py_round2(
                    self.clicks as f64 / self.impressions as f64 * 100.0
                ))
            } else {
                Value::Null
            },
        );
        m.insert(
            "cpa".into(),
            if conv > 0.0 {
                json!(py_round2(cost / conv))
            } else {
                Value::Null
            },
        );
        m.insert(
            "roas".into(),
            if cost > 0.0 {
                json!(py_round2(value / cost))
            } else {
                Value::Null
            },
        );
        m
    }
}

fn share(part: f64, total: f64) -> Value {
    if total > 0.0 {
        json!(round4_f64(part / total))
    } else {
        Value::Null
    }
}

/// "Clean" URL for the served ⇄ configured comparison: lowercase host, no query string, fragment or
/// trailing slash.
pub(crate) fn normalize_url(raw: &str) -> String {
    let no_frag = raw.split('#').next().unwrap_or("");
    let no_query = no_frag.split('?').next().unwrap_or("");
    let trimmed = no_query.trim().trim_end_matches('/');
    match trimmed.find("://") {
        Some(idx) => {
            let (scheme, rest) = trimmed.split_at(idx + 3);
            let (host, path) = match rest.find('/') {
                Some(p) => rest.split_at(p),
                None => (rest, ""),
            };
            format!("{}{}{}", scheme.to_lowercase(), host.to_lowercase(), path)
        }
        None => trimmed.to_string(),
    }
}

fn automation_status(settings: &Value, kind: &str) -> Value {
    settings
        .as_array()
        .and_then(|arr| {
            arr.iter()
                .find(|s| enum_name(&s["assetAutomationType"]) == kind)
                .map(|s| json!(enum_name(&s["assetAutomationStatus"])))
        })
        .unwrap_or(Value::Null)
}

struct CampaignInfo {
    id: String,
    name: String,
    ai_max_enabled: bool,
    bundling_required: Value,
    text_automation: Value,
    final_url_expansion: Value,
    ad_groups: Vec<Value>,
}

fn ids_clause(ids: &[String]) -> String {
    format!("campaign.id IN ({})", ids.join(", "))
}

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let window = DateWindow::from_args(args, &DateDefaults::Preset("LAST_30_DAYS"), ctx.today())?;
    let date_clause = window.gaql_clause();
    let date_label = window.label;
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let top_n = args["top_n"]
        .as_u64()
        .map_or(DEFAULT_TOP_N, |n| (n as usize).clamp(1, MAX_TOP_N));
    let campaign_filter = args["campaign_id"]
        .as_str()
        .map(|s| s.replace('-', "").trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| gaql::numeric_id(&s, "campaign_id"))
        .transpose()?;

    let mut warnings: Vec<String> = Vec::new();

    // 1. Census: ALL active Search campaigns, AI Max flag and automations.
    let mut campaigns_gaql = format!(
        "SELECT campaign.id, campaign.name, campaign.ai_max_setting.enable_ai_max, \
         campaign.ai_max_setting.bundling_required, campaign.asset_automation_settings \
         FROM campaign WHERE campaign.advertising_channel_type = 'SEARCH' \
         AND {}",
        ctx.live_campaign_clause()
    );
    if let Some(cid) = &campaign_filter {
        campaigns_gaql.push_str(&format!(" AND campaign.id = {cid}"));
    }
    campaigns_gaql.push_str(" ORDER BY campaign.id");
    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &campaigns_gaql)?)?;
    let mut campaigns: Vec<CampaignInfo> = rows
        .iter()
        .map(|r| {
            let c = &r["campaign"];
            CampaignInfo {
                id: i64_of(&c["id"]).to_string(),
                name: c["name"].as_str().unwrap_or("").to_string(),
                ai_max_enabled: c["aiMaxSetting"]["enableAiMax"].as_bool().unwrap_or(false),
                bundling_required: match c["aiMaxSetting"]["bundlingRequired"].as_str() {
                    Some(s) if !s.is_empty() => json!(s),
                    _ => Value::Null,
                },
                text_automation: automation_status(
                    &c["assetAutomationSettings"],
                    "TEXT_ASSET_AUTOMATION",
                ),
                final_url_expansion: automation_status(
                    &c["assetAutomationSettings"],
                    "FINAL_URL_EXPANSION_TEXT_ASSET_AUTOMATION",
                ),
                ad_groups: Vec::new(),
            }
        })
        .collect();
    let ai_ids: Vec<String> = campaigns
        .iter()
        .filter(|c| c.ai_max_enabled)
        .map(|c| c.id.clone())
        .collect();
    let name_by_id: HashMap<String, String> = campaigns
        .iter()
        .map(|c| (c.id.clone(), c.name.clone()))
        .collect();

    let period = json!({ "date_range": date_label, "clause": date_clause });

    if ai_ids.is_empty() {
        let msg = if campaign_filter.is_some() {
            "The given campaign is not an active Search campaign with AI Max on."
        } else {
            "No active Search campaign has AI Max on in this account."
        };
        return Ok(json!({
            "customer_id": customer_id,
            "period": period,
            "search_campaign_count": campaigns.len(),
            "ai_max_campaign_count": 0,
            "campaigns": campaigns.iter().map(campaign_json).collect::<Vec<_>>(),
            "by_source": [],
            "by_campaign": [],
            "sterile_ai_max": { "terms": 0, "cost": 0.0 },
            "top_ai_max_terms": [],
            "top_combinations": [],
            "served_urls": { "top": [], "expanded_count": 0, "expanded_cost": 0.0, "expanded_cost_zero_conv": 0.0 },
            "warnings": [msg],
            "notes": NOTES,
        }));
    }
    let in_clause = ids_clause(&ai_ids);

    // 2. Ad groups of the AI Max campaigns: keywordless matching is turned off at ad group level
    //    (`disable_search_term_matching`).
    let adgroups_gaql = format!(
        "SELECT campaign.id, ad_group.id, ad_group.name, ad_group.type, \
         ad_group.ai_max_ad_group_setting.disable_search_term_matching \
         FROM ad_group WHERE {in_clause} AND ad_group.status = 'ENABLED' \
         ORDER BY campaign.id, ad_group.id"
    );
    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &adgroups_gaql)?)?;
    for r in &rows {
        let cid = i64_of(&r["campaign"]["id"]).to_string();
        let ag = &r["adGroup"];
        let disabled = ag["aiMaxAdGroupSetting"]["disableSearchTermMatching"]
            .as_bool()
            .unwrap_or(false);
        if let Some(c) = campaigns.iter_mut().find(|c| c.id == cid) {
            c.ad_groups.push(json!({
                "id": i64_of(&ag["id"]).to_string(),
                "name": ag["name"].as_str().unwrap_or(""),
                "type": enum_name(&ag["type"]),
                "search_term_matching": !disabled,
            }));
        }
    }

    // 3. Terms by source (NEVER select segments.keyword.*: it drops the keywordless rows).
    let terms_gaql = format!(
        "SELECT campaign.id, search_term_view.search_term, \
         segments.search_term_match_source, metrics.impressions, metrics.clicks, \
         metrics.cost_micros, metrics.conversions, metrics.conversions_value \
         FROM search_term_view WHERE segments.date {date_clause} AND {in_clause} \
         ORDER BY metrics.cost_micros DESC LIMIT {TERMS_FETCH_LIMIT}"
    );
    let term_rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &terms_gaql)?)?;
    if term_rows.len() >= TERMS_FETCH_LIMIT {
        warnings.push(format!(
            "Terms truncated to {TERMS_FETCH_LIMIT} rows (sorted by cost): the per-source totals exclude the near-zero-cost tail."
        ));
    }

    let mut total = Bucket::default();
    let mut by_source: Vec<(String, Bucket)> = SOURCE_ORDER
        .iter()
        .map(|s| (s.to_string(), Bucket::default()))
        .collect();
    let mut by_campaign: BTreeMap<String, (Bucket, BTreeMap<String, Bucket>)> = BTreeMap::new();
    let mut ai_terms: Vec<((String, String, String), Bucket)> = Vec::new();
    let mut ai_term_idx: HashMap<(String, String, String), usize> = HashMap::new();

    for r in &term_rows {
        let m = &r["metrics"];
        let cid = i64_of(&r["campaign"]["id"]).to_string();
        let source = enum_name(&r["segments"]["searchTermMatchSource"]).to_string();
        let source = if source.is_empty() {
            "UNKNOWN".to_string()
        } else {
            source
        };
        let term = r["searchTermView"]["searchTerm"]
            .as_str()
            .unwrap_or("")
            .to_string();

        total.add(m);
        if let Some((_, b)) = by_source.iter_mut().find(|(s, _)| *s == source) {
            b.add(m);
        } else {
            let mut b = Bucket::default();
            b.add(m);
            by_source.push((source.clone(), b));
        }
        let entry = by_campaign.entry(cid.clone()).or_default();
        entry.0.add(m);
        entry.1.entry(source.clone()).or_default().add(m);

        if is_ai_max_source(&source) {
            let key = (cid.clone(), term.clone(), source.clone());
            let idx = *ai_term_idx.entry(key.clone()).or_insert_with(|| {
                ai_terms.push((key, Bucket::default()));
                ai_terms.len() - 1
            });
            ai_terms[idx].1.add(m);
        }
    }

    let total_cost = total.cost();
    let total_conv = total.conversions_f64();
    let by_source_json: Vec<Value> = by_source
        .iter()
        .filter(|(_, b)| b.rows > 0)
        .map(|(source, b)| {
            let mut m = b.to_json();
            m.insert("source".into(), json!(source));
            m.insert("label".into(), json!(source_label(source)));
            m.insert("terms".into(), json!(b.rows));
            m.insert("cost_share".into(), share(b.cost(), total_cost));
            m.insert("conv_share".into(), share(b.conversions_f64(), total_conv));
            // Readable key order: source/label/terms before the metrics.
            let mut ordered = Map::new();
            for key in ["source", "label", "terms"] {
                ordered.insert(key.into(), m.remove(key).unwrap_or(Value::Null));
            }
            for (k, v) in m {
                ordered.insert(k, v);
            }
            Value::Object(ordered)
        })
        .collect();

    let by_campaign_json: Vec<Value> = ai_ids
        .iter()
        .map(|cid| {
            let (tot, sources) = by_campaign.get(cid).cloned().unwrap_or_default();
            let pick = |s: &str| sources.get(s).cloned().unwrap_or_default();
            let ai_cost = pick(SOURCE_AI_BROAD).cost() + pick(SOURCE_AI_KEYWORDLESS).cost();
            let ai_conv = pick(SOURCE_AI_BROAD).conversions_f64()
                + pick(SOURCE_AI_KEYWORDLESS).conversions_f64();
            let mut other = Bucket::default();
            for (s, b) in &sources {
                if !SOURCE_ORDER.contains(&s.as_str()) {
                    other.rows += b.rows;
                    other.impressions += b.impressions;
                    other.clicks += b.clicks;
                    other.cost_micros += b.cost_micros;
                    other.conversions += b.conversions;
                    other.conversions_value += b.conversions_value;
                }
            }
            let slim = |b: Bucket| {
                json!({
                    "terms": b.rows,
                    "clicks": b.clicks,
                    "cost": b.cost(),
                    "conversions": b.conversions_f64(),
                    "conversions_value": b.value_f64(),
                })
            };
            json!({
                "campaign_id": cid,
                "campaign_name": name_by_id.get(cid).cloned().unwrap_or_default(),
                "total": slim(tot.clone()),
                "keyword": slim(pick(SOURCE_KEYWORD)),
                "ai_max_broad": slim(pick(SOURCE_AI_BROAD)),
                "ai_max_keywordless": slim(pick(SOURCE_AI_KEYWORDLESS)),
                "dsa": slim(pick(SOURCE_DSA)),
                "other": slim(other),
                "ai_max_cost_share": share(ai_cost, tot.cost()),
                "ai_max_conv_share": share(ai_conv, tot.conversions_f64()),
            })
        })
        .collect();

    let mut sterile_terms = 0i64;
    let mut sterile_cost = 0.0f64;
    for (_, b) in &ai_terms {
        if is_sterile(b.cost(), b.conversions_f64()) {
            sterile_terms += 1;
            sterile_cost += b.cost();
        }
    }
    ai_terms.sort_by(|a, b| {
        b.1.cost_micros
            .cmp(&a.1.cost_micros)
            .then_with(|| b.1.clicks.cmp(&a.1.clicks))
            .then_with(|| a.0.cmp(&b.0))
    });
    let top_ai_max_terms: Vec<Value> = ai_terms
        .iter()
        .take(top_n)
        .map(|((cid, term, source), b)| {
            let cost = b.cost();
            let conv = b.conversions_f64();
            json!({
                "term": term,
                "source": source,
                "campaign_id": cid,
                "campaign_name": name_by_id.get(cid).cloned().unwrap_or_default(),
                "impressions": b.impressions,
                "clicks": b.clicks,
                "cost": cost,
                "conversions": conv,
                "conversions_value": b.value_f64(),
                "sterile": is_sterile(cost, conv),
            })
        })
        .collect();

    // 4. Term × headline × landing page combinations served.
    let combos_gaql = format!(
        "SELECT campaign.id, ai_max_search_term_ad_combination_view.search_term, \
         ai_max_search_term_ad_combination_view.headline, \
         ai_max_search_term_ad_combination_view.landing_page, metrics.impressions, \
         metrics.clicks, metrics.cost_micros, metrics.conversions, metrics.conversions_value \
         FROM ai_max_search_term_ad_combination_view WHERE segments.date {date_clause} \
         AND {in_clause} ORDER BY metrics.clicks DESC LIMIT {VIEW_FETCH_LIMIT}"
    );
    let combo_rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &combos_gaql)?)?;
    let headlines: HashSet<&str> = combo_rows
        .iter()
        .map(|r| {
            r["aiMaxSearchTermAdCombinationView"]["headline"]
                .as_str()
                .unwrap_or("")
        })
        .collect();
    let top_combinations: Vec<Value> = combo_rows
        .iter()
        .take(top_n)
        .map(|r| {
            let v = &r["aiMaxSearchTermAdCombinationView"];
            let mut b = Bucket::default();
            b.add(&r["metrics"]);
            let cid = i64_of(&r["campaign"]["id"]).to_string();
            json!({
                "campaign_id": cid,
                "campaign_name": name_by_id.get(&cid).cloned().unwrap_or_default(),
                "search_term": v["searchTerm"].as_str().unwrap_or(""),
                "headline": v["headline"].as_str().unwrap_or(""),
                "landing_page": v["landingPage"].as_str().unwrap_or(""),
                "impressions": b.impressions,
                "clicks": b.clicks,
                "cost": b.cost(),
                "conversions": b.conversions_f64(),
                "conversions_value": b.value_f64(),
            })
        })
        .collect();

    // 5. Served URLs (final URL expansion) ⇄ URLs configured on the ads.
    let served_gaql = format!(
        "SELECT campaign.id, ad_group.type, expanded_landing_page_view.expanded_final_url, \
         metrics.impressions, metrics.clicks, metrics.cost_micros, metrics.conversions, \
         metrics.conversions_value FROM expanded_landing_page_view \
         WHERE segments.date {date_clause} AND {in_clause} \
         ORDER BY metrics.clicks DESC LIMIT {VIEW_FETCH_LIMIT}"
    );
    let served_rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &served_gaql)?)?;
    let final_urls_gaql = format!(
        "SELECT campaign.id, ad_group_ad.ad.final_urls FROM ad_group_ad \
         WHERE {in_clause} AND ad_group_ad.status = 'ENABLED' AND ad_group.status = 'ENABLED'"
    );
    let ad_rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &final_urls_gaql)?)?;
    let mut configured: HashSet<String> = HashSet::new();
    for r in &ad_rows {
        if let Some(urls) = r["adGroupAd"]["ad"]["finalUrls"].as_array() {
            for u in urls {
                if let Some(s) = u.as_str() {
                    configured.insert(normalize_url(s));
                }
            }
        }
    }
    // Aggregation by (campaign, clean URL, DSA group?): the view tells apart the gclid/gbraid
    // variants of the same page. Pages of DSA groups are chosen by the dynamic ad, not by the AI
    // Max URL expansion: they count as configured and never as "expanded".
    let mut served: Vec<((String, String, bool), Bucket, bool)> = Vec::new();
    let mut served_idx: HashMap<(String, String, bool), usize> = HashMap::new();
    for r in &served_rows {
        let cid = i64_of(&r["campaign"]["id"]).to_string();
        let url = normalize_url(
            r["expandedLandingPageView"]["expandedFinalUrl"]
                .as_str()
                .unwrap_or(""),
        );
        let is_dsa = enum_name(&r["adGroup"]["type"]) == "SEARCH_DYNAMIC_ADS";
        let key = (cid, url.clone(), is_dsa);
        let idx = *served_idx.entry(key.clone()).or_insert_with(|| {
            let is_conf = is_dsa || configured.contains(&url);
            served.push((key, Bucket::default(), is_conf));
            served.len() - 1
        });
        served[idx].1.add(&r["metrics"]);
    }
    served.sort_by(|a, b| {
        b.1.clicks
            .cmp(&a.1.clicks)
            .then_with(|| b.1.cost_micros.cmp(&a.1.cost_micros))
            .then_with(|| a.0.cmp(&b.0))
    });
    let mut expanded_count = 0i64;
    let mut expanded_cost = 0.0f64;
    let mut expanded_cost_zero_conv = 0.0f64;
    for (_, b, is_conf) in &served {
        if !*is_conf {
            expanded_count += 1;
            expanded_cost += b.cost();
            if b.conversions_f64() < STERILE_CONV_THRESHOLD {
                expanded_cost_zero_conv += b.cost();
            }
        }
    }
    let served_top: Vec<Value> = served
        .iter()
        .take(top_n)
        .map(|((cid, url, is_dsa), b, is_conf)| {
            json!({
                "campaign_id": cid,
                "campaign_name": name_by_id.get(cid).cloned().unwrap_or_default(),
                "url": url,
                "configured": is_conf,
                "dsa": is_dsa,
                "impressions": b.impressions,
                "clicks": b.clicks,
                "cost": b.cost(),
                "conversions": b.conversions_f64(),
                "conversions_value": b.value_f64(),
            })
        })
        .collect();

    Ok(json!({
        "customer_id": customer_id,
        "period": period,
        "search_campaign_count": campaigns.len(),
        "ai_max_campaign_count": ai_ids.len(),
        "campaigns": campaigns.iter().map(campaign_json).collect::<Vec<_>>(),
        "by_source": by_source_json,
        "by_campaign": by_campaign_json,
        "sterile_ai_max": { "terms": sterile_terms, "cost": py_round2(sterile_cost) },
        "top_ai_max_terms": top_ai_max_terms,
        "top_combinations": top_combinations,
        "distinct_headlines_served": headlines.len(),
        "served_urls": {
            "top": served_top,
            "expanded_count": expanded_count,
            "expanded_cost": py_round2(expanded_cost),
            "expanded_cost_zero_conv": py_round2(expanded_cost_zero_conv),
        },
        "warnings": warnings,
        "notes": NOTES,
    }))
}

fn campaign_json(c: &CampaignInfo) -> Value {
    json!({
        "campaign_id": c.id,
        "campaign_name": c.name,
        "ai_max_enabled": c.ai_max_enabled,
        "bundling_required": c.bundling_required,
        "text_automation": c.text_automation,
        "final_url_expansion": c.final_url_expansion,
        "ad_groups": c.ad_groups,
    })
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_get_ai_max_report",
        description: "AI Max report for Search campaigns: census (ai_max_enabled, bundling_required, text_automation, final_url_expansion, matching per ad group), traffic by source via segments.search_term_match_source (keyword | AI Max broad | AI Max keywordless | DSA), by_campaign with the AI Max share, top AI Max terms with the sterile flag, term×headline×landing combinations served (ai_max_search_term_ad_combination_view) and served vs configured URLs (expanded_landing_page_view). The sections come from different views: do not add them up. Optional campaign_id filter, top_n default 15. Period: date_range or start_date/end_date.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes" },
                    "date_range": { "type": "string", "default": "LAST_30_DAYS" },
                    "start_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" },
                    "end_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" },
                    "campaign_id": { "type": ["string", "null"], "description": "Restrict to one Search campaign" },
                    "top_n": { "type": "integer", "default": 15, "description": "Rows per top section (max 50)" }
                },
                "required": ["customer_id"]
            })
        },
        handler,
        cap: None,
        row_sink: None,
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
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 9, 6).unwrap());
        (c, stub)
    }

    fn metrics(imp: i64, clicks: i64, cost_micros: i64, conv: f64, value: f64) -> Value {
        json!({
            "impressions": imp.to_string(),
            "clicks": clicks.to_string(),
            "costMicros": cost_micros.to_string(),
            "conversions": conv,
            "conversionsValue": value,
        })
    }

    fn campaign_row(id: &str, name: &str, enabled: bool) -> Value {
        json!({ "campaign": {
            "id": id, "name": name,
            "aiMaxSetting": { "enableAiMax": enabled, "bundlingRequired": "REQUIRED" },
            "assetAutomationSettings": [
                { "assetAutomationType": "TEXT_ASSET_AUTOMATION", "assetAutomationStatus": "OPTED_IN" },
                { "assetAutomationType": "FINAL_URL_EXPANSION_TEXT_ASSET_AUTOMATION", "assetAutomationStatus": "OPTED_OUT" }
            ]
        }})
    }

    fn term_row(cid: &str, term: &str, source: &str, m: Value) -> Value {
        json!({
            "campaign": { "id": cid },
            "searchTermView": { "searchTerm": term },
            "segments": { "searchTermMatchSource": source },
            "metrics": m,
        })
    }

    fn full_fixture() -> Vec<Value> {
        vec![
            chunks(vec![
                campaign_row("10", "Brand", true),
                campaign_row("11", "Generic off", false),
            ]),
            chunks(vec![json!({
                "campaign": { "id": "10" },
                "adGroup": { "id": "100", "name": "AG brand", "type": "SEARCH_STANDARD",
                             "aiMaxAdGroupSetting": { "disableSearchTermMatching": true } }
            })]),
            chunks(vec![
                term_row(
                    "10",
                    "acme",
                    SOURCE_KEYWORD,
                    metrics(100, 50, 10_000_000, 5.0, 500.0),
                ),
                term_row(
                    "10",
                    "acme",
                    SOURCE_AI_BROAD,
                    metrics(10, 3, 3_000_000, 0.0, 0.0),
                ),
                term_row(
                    "10",
                    "acme",
                    SOURCE_AI_BROAD,
                    metrics(5, 1, 1_000_000, 0.0, 0.0),
                ),
                term_row(
                    "10",
                    "widget",
                    SOURCE_AI_KEYWORDLESS,
                    metrics(20, 4, 2_000_000, 1.0, 80.0),
                ),
                term_row(
                    "10",
                    "gadgets",
                    SOURCE_DSA,
                    metrics(30, 2, 500_000, 0.0, 0.0),
                ),
                term_row("10", "x", "PERFORMANCE_MAX", metrics(1, 0, 0, 0.0, 0.0)),
            ]),
            chunks(vec![json!({
                "campaign": { "id": "10" },
                "aiMaxSearchTermAdCombinationView": {
                    "searchTerm": "acme", "headline": "Acme Vacuums", "landingPage": "https://example.com/acme/" },
                "metrics": metrics(10, 4, 4_000_000, 0.0, 0.0),
            })]),
            chunks(vec![
                json!({ "campaign": { "id": "10" },
                        "expandedLandingPageView": { "expandedFinalUrl": "https://EXAMPLE.com/?gad_source=1&gad_campaignid=10" },
                        "metrics": metrics(50, 30, 6_000_000, 4.0, 300.0) }),
                json!({ "campaign": { "id": "10" },
                        "expandedLandingPageView": { "expandedFinalUrl": "https://example.com/?gbraid=abc" },
                        "metrics": metrics(5, 2, 1_000_000, 0.0, 0.0) }),
                json!({ "campaign": { "id": "10" },
                        "expandedLandingPageView": { "expandedFinalUrl": "https://example.com/blog/colors/?gad_source=1" },
                        "metrics": metrics(40, 20, 9_000_000, 0.0, 0.0) }),
                json!({ "campaign": { "id": "10" },
                        "adGroup": { "type": "SEARCH_DYNAMIC_ADS" },
                        "expandedLandingPageView": { "expandedFinalUrl": "https://example.com/product/gadget/" },
                        "metrics": metrics(30, 10, 5_000_000, 0.0, 0.0) }),
            ]),
            chunks(vec![json!({
                "campaign": { "id": "10" },
                "adGroupAd": { "ad": { "finalUrls": ["https://example.com/", "https://example.com/brand/acme/"] } }
            })]),
        ]
    }

    #[test]
    fn without_ai_max_campaigns_one_query_and_census() {
        let (c, stub) = ctx_with(vec![chunks(vec![campaign_row("11", "Generic", false)])]);
        let out = handler(&c, &json!({"customer_id": "123"})).unwrap();
        assert_eq!(stub.2.lock().unwrap().len(), 1);
        assert_eq!(out["search_campaign_count"], 1);
        assert_eq!(out["ai_max_campaign_count"], 0);
        assert_eq!(out["campaigns"][0]["ai_max_enabled"], false);
        assert_eq!(out["campaigns"][0]["text_automation"], "OPTED_IN");
        assert_eq!(out["campaigns"][0]["final_url_expansion"], "OPTED_OUT");
        assert_eq!(out["by_source"].as_array().unwrap().len(), 0);
        assert!(out["warnings"][0]
            .as_str()
            .unwrap()
            .starts_with("No active Search campaign has AI Max on"));
        assert_eq!(out["notes"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn separate_sources_shares_and_barren_terms() {
        let (c, stub) = ctx_with(full_fixture());
        let out = handler(&c, &json!({"customer_id": "123", "top_n": 2})).unwrap();
        let gaqls = stub.2.lock().unwrap().clone();
        assert_eq!(gaqls.len(), 6);
        assert!(gaqls[2].contains("segments.search_term_match_source"));
        assert!(
            !gaqls[2].contains("segments.keyword"),
            "never the keyword together with the match source"
        );
        assert!(gaqls[2].contains("campaign.id IN (10)"));
        assert!(gaqls[2].contains("segments.date DURING LAST_30_DAYS"));

        assert_eq!(out["ai_max_campaign_count"], 1);
        assert_eq!(
            out["campaigns"][0]["ad_groups"][0]["search_term_matching"],
            false
        );
        assert_eq!(
            out["campaigns"][1]["ad_groups"].as_array().unwrap().len(),
            0
        );

        let by_source = out["by_source"].as_array().unwrap();
        let sources: Vec<&str> = by_source
            .iter()
            .map(|s| s["source"].as_str().unwrap())
            .collect();
        assert_eq!(
            sources,
            vec![
                SOURCE_KEYWORD,
                SOURCE_AI_BROAD,
                SOURCE_AI_KEYWORDLESS,
                SOURCE_DSA,
                "PERFORMANCE_MAX"
            ]
        );
        assert_eq!(by_source[1]["terms"], 2);
        assert_eq!(by_source[1]["cost"], 4.0);
        assert_eq!(by_source[1]["cpa"], Value::Null);
        assert_eq!(by_source[0]["cost_share"], round4_f64(10.0 / 16.5));
        assert_eq!(by_source[2]["roas"], 40.0);

        let bc = &out["by_campaign"][0];
        assert_eq!(bc["campaign_name"], "Brand");
        assert_eq!(bc["total"]["cost"], 16.5);
        assert_eq!(bc["ai_max_broad"]["cost"], 4.0);
        assert_eq!(bc["ai_max_keywordless"]["conversions"], 1.0);
        assert_eq!(bc["other"]["terms"], 1);
        assert_eq!(bc["ai_max_cost_share"], round4_f64(6.0 / 16.5));

        // "acme" re-aggregated over 2 rows → 4.0 sterile; "widget" converts.
        assert_eq!(out["sterile_ai_max"]["terms"], 1);
        assert_eq!(out["sterile_ai_max"]["cost"], 4.0);
        let top = out["top_ai_max_terms"].as_array().unwrap();
        assert_eq!(top.len(), 2);
        assert_eq!(top[0]["term"], "acme");
        assert_eq!(top[0]["source"], SOURCE_AI_BROAD);
        assert_eq!(top[0]["clicks"], 4);
        assert_eq!(top[0]["sterile"], true);
        assert_eq!(top[1]["term"], "widget");
        assert_eq!(top[1]["sterile"], false);
    }

    #[test]
    fn combinations_and_url_served_vs_configured() {
        let (c, _) = ctx_with(full_fixture());
        let out = handler(&c, &json!({"customer_id": "123"})).unwrap();
        let combos = out["top_combinations"].as_array().unwrap();
        assert_eq!(combos.len(), 1);
        assert_eq!(combos[0]["headline"], "Acme Vacuums");
        assert_eq!(combos[0]["cost"], 4.0);
        assert_eq!(out["distinct_headlines_served"], 1);

        // The two tracking variants of the home page collapse into one configured row.
        let served = &out["served_urls"];
        let top = served["top"].as_array().unwrap();
        assert_eq!(top.len(), 3);
        assert_eq!(top[0]["url"], "https://example.com");
        assert_eq!(top[0]["configured"], true);
        assert_eq!(top[0]["dsa"], false);
        assert_eq!(top[0]["clicks"], 32);
        assert_eq!(top[0]["cost"], 7.0);
        assert_eq!(top[1]["url"], "https://example.com/blog/colors");
        assert_eq!(top[1]["configured"], false);
        // DSA group: page chosen by the dynamic ad → configured, not expanded.
        assert_eq!(top[2]["url"], "https://example.com/product/gadget");
        assert_eq!(top[2]["dsa"], true);
        assert_eq!(top[2]["configured"], true);
        assert_eq!(served["expanded_count"], 1);
        assert_eq!(served["expanded_cost"], 9.0);
        assert_eq!(served["expanded_cost_zero_conv"], 9.0);
    }

    #[test]
    fn filter_campaign_and_date_custom_in_the_gaql() {
        let (c, stub) = ctx_with(vec![chunks(vec![])]);
        let out = handler(
            &c,
            &json!({"customer_id": "1-2-3", "campaign_id": "22-9",
                     "start_date": "2026-08-01", "end_date": "2026-08-31"}),
        )
        .unwrap();
        let gaqls = stub.2.lock().unwrap().clone();
        assert!(gaqls[0].contains("AND campaign.id = 229"));
        assert_eq!(out["customer_id"], "123");
        assert!(out["period"]["clause"]
            .as_str()
            .unwrap()
            .contains("2026-08-01"));
        assert!(out["warnings"][0]
            .as_str()
            .unwrap()
            .starts_with("The given campaign"));
    }

    #[test]
    fn period_preset_new_and_range_custom() {
        // the period reaches the envelope even with no AI Max campaigns
        let (c, _) = ctx_with(vec![chunks(vec![])]);
        let out = handler(
            &c,
            &json!({"customer_id": "1", "date_range": "LAST_BUSINESS_WEEK"}),
        )
        .unwrap();
        assert_eq!(
            out["period"],
            json!({"date_range": "LAST_BUSINESS_WEEK", "clause": "DURING LAST_BUSINESS_WEEK"})
        );
        let (c, _) = ctx_with(vec![chunks(vec![])]);
        let out = handler(
            &c,
            &json!({"customer_id": "1", "start_date": "2026-08-01", "end_date": "2026-08-31"}),
        )
        .unwrap();
        assert_eq!(
            out["period"],
            json!({"date_range": "2026-08-01_to_2026-08-31",
                   "clause": "BETWEEN '2026-08-01' AND '2026-08-31'"})
        );
    }

    #[test]
    fn normalize_url_strips_tracking_and_slash() {
        assert_eq!(
            normalize_url("https://EXAMPLE.com/A/?gad_source=1#top"),
            "https://example.com/A"
        );
        assert_eq!(
            normalize_url("https://example.com?gbraid=1"),
            "https://example.com"
        );
        assert_eq!(normalize_url("example.com/a/"), "example.com/a");
    }
}
