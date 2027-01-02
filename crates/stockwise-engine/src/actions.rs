//! Pure merge, deduplication, expiry filtering, cache persistence, and manual TOML overlay
//! loading for upcoming corporate actions.
//!
//! Nothing here mutates holdings, paper positions, orders, cash, or `stockwise.toml`.

use crate::error::EngineError;
use chrono::{Duration, NaiveDate};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use stockwise_bus::holidays::exchange_date;
use stockwise_types::{
    ActionKind, ActionTerms, Currency, InstrumentId, SourceRef, UpcomingAction, folders, private_fs,
};

/// Cache file name stored under [`folders::cache_dir`].
pub const ACTIONS_CACHE_FILE: &str = "corporate-actions.json";

/// Optional manual overlay TOML file checked under [`folders::settings_dir`] and [`folders::data_dir`].
pub const ACTIONS_MANUAL_FILE: &str = "corporate-actions-manual.toml";

/// Current on-disk cache schema version.
pub const ACTIONS_CACHE_VERSION: u32 = 1;

/// How many calendar days undated filing hints (e.g. SEC Form 8-K) remain active.
pub const FILING_HINT_MAX_AGE_DAYS: i64 = 30;

/// Cached records for one source.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedSourceActions {
    /// UTC nanosecond timestamp when this source was last successfully fetched.
    pub fetched_at_ns: i64,
    /// Raw normalized actions returned by this source.
    #[serde(default)]
    pub actions: Vec<UpcomingAction>,
}

/// Persistent per-source corporate actions cache (`corporate-actions.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionCache {
    /// Cache format version.
    pub version: u32,
    /// Map from source identifier to its cached response.
    #[serde(default)]
    pub sources: BTreeMap<String, CachedSourceActions>,
}

impl Default for ActionCache {
    fn default() -> Self {
        Self {
            version: ACTIONS_CACHE_VERSION,
            sources: BTreeMap::new(),
        }
    }
}

/// Canonical cache file path under [`folders::cache_dir`].
#[must_use]
pub fn cache_path() -> Option<PathBuf> {
    folders::cache_dir().map(|dir| dir.join(ACTIONS_CACHE_FILE))
}

/// Candidate manual overlay TOML paths under [`folders::settings_dir`] and [`folders::data_dir`].
#[must_use]
pub fn manual_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(dir) = folders::settings_dir() {
        paths.push(dir.join(ACTIONS_MANUAL_FILE));
    }
    let data = folders::data_dir();
    let candidate = data.join(ACTIONS_MANUAL_FILE);
    if !paths.contains(&candidate) {
        paths.push(candidate);
    }
    paths
}

/// Load [`ActionCache`] from `path`, returning an empty cache if missing or unreadable.
#[must_use]
pub fn load_cache(path: &Path) -> ActionCache {
    let Ok(bytes) = std::fs::read(path) else {
        return ActionCache::default();
    };
    let Ok(cache) = serde_json::from_slice::<ActionCache>(&bytes) else {
        return ActionCache::default();
    };
    if cache.version != ACTIONS_CACHE_VERSION {
        return ActionCache::default();
    }
    cache
}

/// Persist [`ActionCache`] atomically using [`private_fs`].
pub fn save_cache(path: &Path, cache: &ActionCache) -> Result<(), EngineError> {
    let bytes = serde_json::to_vec_pretty(cache).map_err(|e| {
        EngineError::InvalidCorporateEvents(format!("serialize actions cache: {e}"))
    })?;
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    if let Some(parent) = path.parent() {
        private_fs::create_dir_all(parent)
            .map_err(|e| EngineError::InvalidCorporateEvents(format!("create cache dir: {e}")))?;
    }
    private_fs::write(&tmp, &bytes)
        .and_then(|()| std::fs::rename(&tmp, path))
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            EngineError::InvalidCorporateEvents(format!("save actions cache: {e}"))
        })
}

/// Deduplication key for merging records across sources.
///
/// Dated actions group by `(canonical_instrument, kind, ex_date.or(record_date))`.
/// Undated filing hints include `filed_date` and primary URL so distinct 8-K filings stay separate.
fn dedup_key(action: &UpcomingAction) -> (String, ActionKind, Option<NaiveDate>, String) {
    let canonical = action.instrument.canonical().to_string();
    let anchor = action.anchor_date();
    if anchor.is_some() {
        (canonical, action.kind, anchor, String::new())
    } else {
        let discriminator = action
            .sources
            .first()
            .and_then(|s| s.url.clone())
            .or_else(|| action.terms.as_ref().map(ToString::to_string))
            .unwrap_or_default();
        (canonical, action.kind, action.filed_date, discriminator)
    }
}

/// Merge and deduplicate corporate actions from multiple sources.
///
/// - Deduplicates by `(canonical_instrument, kind, ex_date.or(record_date))` (and preserves
///   distinct undated filing hints).
/// - Deduplicates [`SourceRef`] entries per source name, keeping the latest `fetched_at_ns`.
/// - Sets `single_source = true` when only one distinct source reported the event.
/// - Detects conflicts on `terms`, `ex_date`, `record_date`, or `payable_date`, setting
///   `disputed = true` and recording conflicting details in each [`SourceRef::note`] without
///   discarding any source's report.
#[must_use]
pub fn merge_actions(raw: Vec<UpcomingAction>) -> Vec<UpcomingAction> {
    let mut groups: BTreeMap<(String, ActionKind, Option<NaiveDate>, String), Vec<UpcomingAction>> =
        BTreeMap::new();
    for mut item in raw {
        item.instrument = item.instrument.canonical();
        groups.entry(dedup_key(&item)).or_default().push(item);
    }

    let mut merged = Vec::with_capacity(groups.len());
    for (_, mut items) in groups {
        // Order deterministically: manual first, then newest fetch timestamp.
        items.sort_by(|a, b| {
            b.is_manual()
                .cmp(&a.is_manual())
                .then_with(|| b.fetched_at_ns.cmp(&a.fetched_at_ns))
        });

        let base = &items[0];
        let mut ex_dates = BTreeSet::new();
        let mut record_dates = BTreeSet::new();
        let mut payable_dates = BTreeSet::new();
        let mut terms_list: Vec<&ActionTerms> = Vec::new();
        let mut source_map: BTreeMap<String, SourceRef> = BTreeMap::new();
        let mut latest_fetched = base.fetched_at_ns;

        for item in &items {
            latest_fetched = latest_fetched.max(item.fetched_at_ns);
            if let Some(d) = item.ex_date {
                ex_dates.insert(d);
            }
            if let Some(d) = item.record_date {
                record_dates.insert(d);
            }
            if let Some(d) = item.payable_date {
                payable_dates.insert(d);
            }
            if let Some(t) = item.terms.as_ref() {
                terms_list.push(t);
            }
            for s in &item.sources {
                let mut entry = s.clone();
                // Preserve per-item terms/date context when multiple items merge with conflict.
                if let Some(existing) = source_map.get_mut(&entry.source) {
                    if entry.fetched_at_ns >= existing.fetched_at_ns {
                        if entry.url.is_none() {
                            entry.url = existing.url.take();
                        }
                        if entry.note.is_none() {
                            entry.note = existing.note.take();
                        }
                        *existing = entry;
                    } else {
                        if existing.url.is_none() {
                            existing.url = entry.url;
                        }
                        if existing.note.is_none() {
                            existing.note = entry.note;
                        }
                    }
                } else {
                    source_map.insert(entry.source.clone(), entry);
                }
            }
        }

        let terms_conflict = terms_list.windows(2).any(|w| !w[0].matches(w[1]))
            || (terms_list.len() >= 2
                && terms_list
                    .iter()
                    .enumerate()
                    .any(|(i, a)| terms_list[i + 1..].iter().any(|b| !a.matches(b))));
        let date_conflict = ex_dates.len() > 1 || record_dates.len() > 1 || payable_dates.len() > 1;
        let disputed = terms_conflict || date_conflict;

        if disputed {
            // Ensure each conflicting source's note exposes what that source reported.
            for item in &items {
                for src in &item.sources {
                    if let Some(entry) = source_map.get_mut(&src.source) {
                        let mut parts = Vec::new();
                        if let Some(t) = item.terms.as_ref() {
                            parts.push(format!("terms={t}"));
                        }
                        if date_conflict {
                            if let Some(d) = item.ex_date {
                                parts.push(format!("ex={d}"));
                            }
                            if let Some(d) = item.record_date {
                                parts.push(format!("rec={d}"));
                            }
                        }
                        if !parts.is_empty() {
                            let summary = parts.join(" ");
                            match entry.note.as_mut() {
                                Some(existing) if !existing.contains(&summary) => {
                                    existing.push_str("; ");
                                    existing.push_str(&summary);
                                }
                                None => entry.note = Some(summary),
                                _ => {}
                            }
                        }
                    }
                }
            }
        }

        let preferred_terms = items
            .iter()
            .find_map(|i| match &i.terms {
                Some(ActionTerms::Ratio { .. } | ActionTerms::PricePerShare { .. }) => {
                    i.terms.clone()
                }
                _ => None,
            })
            .or_else(|| items.iter().find_map(|i| i.terms.clone()));

        let sources: Vec<SourceRef> = source_map.into_values().collect();
        let single_source = sources.len() <= 1;

        merged.push(UpcomingAction {
            instrument: base.instrument.clone(),
            kind: base.kind,
            ex_date: base
                .ex_date
                .or_else(|| items.iter().find_map(|i| i.ex_date)),
            record_date: base
                .record_date
                .or_else(|| items.iter().find_map(|i| i.record_date)),
            payable_date: base
                .payable_date
                .or_else(|| items.iter().find_map(|i| i.payable_date)),
            filed_date: base
                .filed_date
                .or_else(|| items.iter().find_map(|i| i.filed_date)),
            terms: preferred_terms,
            sources,
            single_source,
            disputed,
            fetched_at_ns: latest_fetched,
        });
    }

    merged.sort_by(|a, b| {
        let a_dated = a.anchor_date().is_none();
        let b_dated = b.anchor_date().is_none();
        a_dated
            .cmp(&b_dated)
            .then_with(|| match (a.anchor_date(), b.anchor_date()) {
                (Some(da), Some(db)) => da.cmp(&db),
                (None, None) => b.filed_date.cmp(&a.filed_date),
                _ => std::cmp::Ordering::Equal,
            })
            .then_with(|| a.instrument.cmp(&b.instrument))
            .then_with(|| a.kind.cmp(&b.kind))
    });

    merged
}

/// Filter `actions` using each instrument's **exchange-local** calendar date at `now_ns`.
///
/// - Dated actions (`ex_date.or(record_date)`): expire the day after their anchor date in their
///   exchange's local timezone (IST for NSE/BSE, ET for US), unless `include_past` is true.
/// - If `horizon_days` is `Some(days)`, dated actions further than `days` ahead are excluded.
/// - Undated hints (e.g. SEC Form 8-K): stay active for [`FILING_HINT_MAX_AGE_DAYS`] days after
///   `filed_date`, unless `include_past` is true.
#[must_use]
pub fn active_on(
    actions: Vec<UpcomingAction>,
    now_ns: i64,
    include_past: bool,
    horizon_days: Option<i64>,
) -> Vec<UpcomingAction> {
    actions
        .into_iter()
        .filter(|action| {
            let today = exchange_date(&action.instrument, now_ns);
            if let Some(anchor) = action.anchor_date() {
                if !include_past && anchor < today {
                    return false;
                }
                if let Some(days) = horizon_days
                    && anchor > today + Duration::days(days.max(0))
                {
                    return false;
                }
                true
            } else if let Some(filed) = action.filed_date {
                include_past || (today - filed).num_days() <= FILING_HINT_MAX_AGE_DAYS
            } else {
                include_past
            }
        })
        .collect()
}

/// Parse an exact ratio string such as `"4:1"`, `"4.000000/1.000000"`, or `"4 for 1"`.
#[must_use]
pub fn parse_ratio_terms(raw: &str) -> Option<ActionTerms> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    let (left, right) = if let Some(pair) = lower.split_once(" for ") {
        pair
    } else if let Some(pair) = trimmed.split_once(':') {
        pair
    } else {
        trimmed.split_once('/')?
    };
    let new = Decimal::from_str(left.trim()).ok()?;
    let old = Decimal::from_str(right.trim()).ok()?;
    if new <= Decimal::ZERO || old <= Decimal::ZERO {
        return None;
    }
    Some(ActionTerms::Ratio { new, old })
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManualActionsFile {
    #[serde(default)]
    actions: Vec<ManualActionEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManualActionEntry {
    symbol: String,
    kind: String,
    #[serde(default)]
    ex_date: Option<String>,
    #[serde(default)]
    record_date: Option<String>,
    #[serde(default)]
    payable_date: Option<String>,
    #[serde(default)]
    filed_date: Option<String>,
    #[serde(default)]
    terms: Option<String>,
    #[serde(default)]
    ratio_new: Option<String>,
    #[serde(default)]
    ratio_old: Option<String>,
    #[serde(default)]
    price: Option<String>,
    #[serde(default)]
    currency: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    note: Option<String>,
}

fn parse_opt_date(raw: Option<&str>, field: &str) -> Result<Option<NaiveDate>, EngineError> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .map(Some)
        .map_err(|e| EngineError::InvalidCorporateEvents(format!("invalid {field} {s:?}: {e}")))
}

fn parse_opt_decimal(raw: Option<&str>, field: &str) -> Result<Option<Decimal>, EngineError> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    Decimal::from_str(s)
        .map(Some)
        .map_err(|e| EngineError::InvalidCorporateEvents(format!("invalid {field} {s:?}: {e}")))
}

/// Parse a `corporate-actions-manual.toml` overlay document.
pub fn parse_manual_toml(
    text: &str,
    fetched_at_ns: i64,
) -> Result<Vec<UpcomingAction>, EngineError> {
    let parsed: ManualActionsFile = toml::from_str(text).map_err(|e| {
        EngineError::InvalidCorporateEvents(format!("invalid manual corporate actions TOML: {e}"))
    })?;
    let mut out = Vec::with_capacity(parsed.actions.len());
    for entry in parsed.actions {
        let instrument: InstrumentId = entry
            .symbol
            .trim()
            .parse::<InstrumentId>()
            .map_err(|e| {
                EngineError::InvalidCorporateEvents(format!(
                    "invalid symbol {:?} in manual corporate actions: {e}",
                    entry.symbol
                ))
            })?
            .canonical();
        let kind = ActionKind::parse_loose(&entry.kind).ok_or_else(|| {
            EngineError::InvalidCorporateEvents(format!(
                "unknown action kind {:?} in manual corporate actions",
                entry.kind
            ))
        })?;
        let ex_date = parse_opt_date(entry.ex_date.as_deref(), "ex_date")?;
        let record_date = parse_opt_date(entry.record_date.as_deref(), "record_date")?;
        let payable_date = parse_opt_date(entry.payable_date.as_deref(), "payable_date")?;
        let filed_date = parse_opt_date(entry.filed_date.as_deref(), "filed_date")?;

        let terms = if let (Some(n), Some(o)) = (
            parse_opt_decimal(entry.ratio_new.as_deref(), "ratio_new")?,
            parse_opt_decimal(entry.ratio_old.as_deref(), "ratio_old")?,
        ) {
            if n <= Decimal::ZERO || o <= Decimal::ZERO {
                return Err(EngineError::InvalidCorporateEvents(
                    "ratio_new and ratio_old must be positive".into(),
                ));
            }
            Some(ActionTerms::Ratio { new: n, old: o })
        } else if let Some(amount) = parse_opt_decimal(entry.price.as_deref(), "price")? {
            if amount <= Decimal::ZERO {
                return Err(EngineError::InvalidCorporateEvents(
                    "price must be positive".into(),
                ));
            }
            let currency = match entry
                .currency
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(code) => Some(Currency::from_str(code).map_err(|e| {
                    EngineError::InvalidCorporateEvents(format!("invalid currency {code:?}: {e}"))
                })?),
                None => None,
            };
            Some(ActionTerms::PricePerShare { amount, currency })
        } else {
            entry
                .terms
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|raw_terms| {
                    parse_ratio_terms(raw_terms).unwrap_or_else(|| ActionTerms::Text {
                        value: raw_terms.to_string(),
                    })
                })
        };

        out.push(UpcomingAction {
            instrument,
            kind,
            ex_date,
            record_date,
            payable_date,
            filed_date,
            terms,
            sources: vec![SourceRef {
                source: "manual".into(),
                url: entry
                    .url
                    .map(|u| u.trim().to_string())
                    .filter(|u| !u.is_empty()),
                fetched_at_ns,
                note: entry
                    .note
                    .map(|n| n.trim().to_string())
                    .filter(|n| !n.is_empty()),
            }],
            single_source: true,
            disputed: false,
            fetched_at_ns,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use rust_decimal_macros::dec;

    #[allow(clippy::too_many_arguments)]
    fn make_action(
        symbol: &str,
        kind: ActionKind,
        ex_date: Option<&str>,
        record_date: Option<&str>,
        filed_date: Option<&str>,
        terms: Option<ActionTerms>,
        source: &str,
        fetched_at_ns: i64,
    ) -> UpcomingAction {
        UpcomingAction {
            instrument: symbol.parse::<InstrumentId>().unwrap().canonical(),
            kind,
            ex_date: ex_date.map(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()),
            record_date: record_date.map(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()),
            payable_date: None,
            filed_date: filed_date.map(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()),
            terms,
            sources: vec![SourceRef {
                source: source.into(),
                url: None,
                fetched_at_ns,
                note: None,
            }],
            single_source: true,
            disputed: false,
            fetched_at_ns,
        }
    }

    #[test]
    fn merge_deduplicates_matching_actions_and_clears_single_source() {
        let a = make_action(
            "NASDAQ:AAPL",
            ActionKind::Split,
            Some("2027-02-10"),
            Some("2027-02-09"),
            None,
            Some(ActionTerms::Ratio {
                new: dec!(4.0),
                old: dec!(1.0),
            }),
            "alpaca",
            100,
        );
        let b = make_action(
            "AAPL",
            ActionKind::Split,
            Some("2027-02-10"),
            None,
            None,
            Some(ActionTerms::Ratio {
                new: dec!(4),
                old: dec!(1),
            }),
            "massive",
            200,
        );
        let merged = merge_actions(vec![a, b]);
        assert_eq!(merged.len(), 1);
        assert!(!merged[0].single_source);
        assert!(!merged[0].disputed);
        assert_eq!(merged[0].sources.len(), 2);
        assert_eq!(
            merged[0].record_date,
            Some(NaiveDate::from_ymd_opt(2027, 2, 9).unwrap())
        );
    }

    #[test]
    fn merge_marks_disputed_and_preserves_conflicting_terms() {
        let a = make_action(
            "NVDA",
            ActionKind::Split,
            Some("2027-03-01"),
            None,
            None,
            Some(ActionTerms::Ratio {
                new: dec!(10),
                old: dec!(1),
            }),
            "alpaca",
            100,
        );
        let b = make_action(
            "NVDA",
            ActionKind::Split,
            Some("2027-03-01"),
            None,
            None,
            Some(ActionTerms::Ratio {
                new: dec!(5),
                old: dec!(1),
            }),
            "fmp",
            200,
        );
        let merged = merge_actions(vec![a, b]);
        assert_eq!(merged.len(), 1);
        assert!(merged[0].disputed);
        assert!(!merged[0].single_source);
        let notes: Vec<&str> = merged[0]
            .sources
            .iter()
            .filter_map(|s| s.note.as_deref())
            .collect();
        assert!(notes.iter().any(|n| n.contains("10 for 1")), "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("5 for 1")), "{notes:?}");
    }

    #[test]
    fn active_on_uses_exchange_local_date_for_ist_vs_et() {
        // 2027-01-10 21:00 UTC is:
        // - 2027-01-11 02:30 IST (so 2027-01-10 is PAST in India!)
        // - 2027-01-10 16:00 ET  (so 2027-01-10 is STILL TODAY in New York!)
        let now_ns = chrono::Utc
            .with_ymd_and_hms(2027, 1, 10, 21, 0, 0)
            .unwrap()
            .timestamp_nanos_opt()
            .unwrap();
        let india = make_action(
            "TCS.NS",
            ActionKind::Bonus,
            Some("2027-01-10"),
            None,
            None,
            None,
            "dalalos",
            now_ns,
        );
        let us = make_action(
            "AAPL",
            ActionKind::Split,
            Some("2027-01-10"),
            None,
            None,
            None,
            "alpaca",
            now_ns,
        );
        let active = active_on(vec![india, us], now_ns, false, Some(90));
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].instrument.symbol(), "AAPL");
    }

    #[test]
    fn active_on_keeps_undated_8k_hints_for_30_days() {
        let now_ns = chrono::Utc
            .with_ymd_and_hms(2027, 2, 10, 15, 0, 0)
            .unwrap()
            .timestamp_nanos_opt()
            .unwrap();
        let fresh = make_action(
            "MSFT",
            ActionKind::FilingHint,
            None,
            None,
            Some("2027-01-20"),
            Some(ActionTerms::Text {
                value: "8-K items 8.01".into(),
            }),
            "sec_edgar",
            now_ns,
        );
        let stale = make_action(
            "MSFT",
            ActionKind::FilingHint,
            None,
            None,
            Some("2027-01-01"),
            Some(ActionTerms::Text {
                value: "8-K items 5.03".into(),
            }),
            "sec_edgar",
            now_ns,
        );
        let active = active_on(vec![fresh, stale], now_ns, false, Some(90));
        assert_eq!(active.len(), 1);
        assert_eq!(
            active[0].filed_date,
            Some(NaiveDate::from_ymd_opt(2027, 1, 20).unwrap())
        );
    }

    #[test]
    fn parse_manual_toml_reads_ratios_prices_and_notes() {
        let text = r#"
[[actions]]
symbol = "RELIANCE.NS"
kind = "bonus"
ex_date = "2027-03-15"
record_date = "2027-03-16"
terms = "1:1"
url = "https://example.com/notice"
note = "Board approved"

[[actions]]
symbol = "TCS.NS"
kind = "buyback"
record_date = "2027-04-01"
price = "4150.50"
currency = "INR"
"#;
        let parsed = parse_manual_toml(text, 12345).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].kind, ActionKind::Bonus);
        assert_eq!(
            parsed[0].terms,
            Some(ActionTerms::Ratio {
                new: dec!(1),
                old: dec!(1),
            })
        );
        assert!(parsed[0].is_manual());
        assert_eq!(
            parsed[1].terms,
            Some(ActionTerms::PricePerShare {
                amount: dec!(4150.50),
                currency: Some(Currency::INR),
            })
        );
    }

    #[test]
    fn action_insights_emits_look_and_notes_single_source() {
        let now_ns = chrono::Utc
            .with_ymd_and_hms(2027, 1, 15, 12, 0, 0)
            .unwrap()
            .timestamp_nanos_opt()
            .unwrap();
        let single = make_action(
            "AAPL",
            ActionKind::Split,
            Some("2027-01-20"),
            None,
            None,
            Some(ActionTerms::Ratio {
                new: dec!(4),
                old: dec!(1),
            }),
            "alpaca",
            now_ns,
        );
        let insights = crate::insights::action_insights(&[single], now_ns);
        assert_eq!(insights.len(), 1);
        assert_eq!(insights[0].kind, crate::insights::Kind::Look);
        assert!(insights[0].detail.contains("Reported by one source only."));
        assert_eq!(insights[0].age, "in 5 days");
    }
}
