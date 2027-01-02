//! Official AMFI daily Direct Mutual Fund NAV feed (experimental, `--features personal`).
//!
//! Parses AMFI's zero-key, semicolon-delimited `NAVAll.txt` feed and caches the parsed catalog
//! locally under [`stockwise_types::folders::cache_dir`]. AMFI publishes once daily after
//! ~23:00 IST (17:30 UTC). All NAVs use exact [`Decimal`] arithmetic.

use crate::feeds::yahoo::SearchMatch;
use crate::http::{DEFAULT_TIMEOUT_SECS, build_http_client, map_reqwest_error, read_checked_body};
use crate::traits::{MarketFeed, VenueError};
use async_trait::async_trait;
use chrono::{Datelike, Duration as ChronoDuration, NaiveDate, NaiveTime, TimeZone, Utc, Weekday};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Once};
use std::time::Duration;
use stockwise_types::{
    Bar, InstrumentId, OrderBookL2, Price, Qty, QuoteUnit, SessionState, Tick, folders, private_fs,
};
use stockwise_vault::{SegmentKind, Vault, series_key};
use tokio::sync::{Mutex, watch};

use crate::traits::History;

/// Canonical venue prefix for AMFI mutual fund scheme identifiers (e.g. `AMFI:120503`).
pub const AMFI_VENUE: &str = "AMFI";

/// Feed identifier used in quote sources and labels.
pub const AMFI_ID: &str = "amfi";

/// Official AMFI daily NAV text endpoint.
pub const AMFI_NAV_URL: &str = "https://portal.amfiindia.com/spages/NAVAll.txt";

/// Official AMFI historical NAV report endpoint (supports ≤90-day windows).
pub const AMFI_HISTORY_URL: &str = "https://portal.amfiindia.com/DownloadNAVHistoryReport_Po.aspx";

/// Maximum inclusive calendar days requested per AMFI history HTTP window.
pub const MAX_HISTORY_CHUNK_DAYS: i64 = 90;

/// Honest label describing weekday gaps in a daily mutual fund NAV series.
pub const MISSING_WEEKDAYS_LABEL: &str = "missing weekdays (may include holidays)";

/// Default polite delay between consecutive chunked AMFI history requests.
const DEFAULT_HISTORY_PACE: Duration = Duration::from_millis(250);

/// Earliest date queried when a caller passes an unbounded lower timestamp.
const MIN_HISTORY_YEAR: i32 = 1995;

/// Relative cache filename inside `folders::cache_dir()`.
const CACHE_FILE: &str = "amfi-nav.json";

/// AMFI publishes daily NAVs after ~23:00 IST = 17:30 UTC.
const PUBLISH_UTC_HOUR: u32 = 17;
const PUBLISH_UTC_MIN: u32 = 30;
const SECS_PER_DAY: i64 = 86_400;
const UNPUBLISHED_RETRY_SECS: i64 = 15 * 60;
const NS_PER_SEC: i64 = 1_000_000_000;

/// Schema version for the local AMFI cache file (v2 adds 8-column `plan` / `option` fields).
const CACHE_FORMAT: u32 = 2;

/// Monotonic counter ensuring temp cache files stay unique even within the same nanosecond.
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Return `true` when `raw` is a valid numeric AMFI scheme code (non-empty ASCII digits).
#[must_use]
pub fn is_valid_scheme_code(raw: &str) -> bool {
    !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit())
}

/// Parse an `AMFI:<scheme_code>` string (case-insensitive prefix) and return the numeric scheme code.
#[must_use]
pub fn parse_amfi_symbol(raw: &str) -> Option<&str> {
    let (prefix, code) = raw.trim().split_once(':')?;
    (prefix.eq_ignore_ascii_case(AMFI_VENUE) && is_valid_scheme_code(code)).then_some(code)
}

/// One mutual fund scheme row parsed from AMFI `NAVAll.txt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmfiScheme {
    /// Numeric AMFI scheme code (e.g. `"120503"`).
    pub scheme_code: String,
    /// ISIN for Dividend Payout / Growth option, when present.
    pub isin_growth: Option<String>,
    /// ISIN for Dividend Reinvestment option, when present.
    pub isin_reinvest: Option<String>,
    /// Full scheme name as published by AMFI.
    pub scheme_name: String,
    /// Plan label from the 8-column AMFI layout (e.g. `"Direct Plan"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// Option label from the 8-column AMFI layout (e.g. `"Growth Option"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option: Option<String>,
    /// Exact daily Net Asset Value in INR.
    pub nav: Decimal,
    /// Date of this NAV as published by AMFI.
    pub date: NaiveDate,
    /// Section category header (e.g. `"Open Ended Schemes(Equity Scheme - ELSS)"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Fund house / AMC header (e.g. `"Axis Mutual Fund"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fund_house: Option<String>,
}

impl AmfiScheme {
    /// Canonical `AMFI:<scheme_code>` symbol string.
    #[must_use]
    pub fn symbol(&self) -> String {
        format!("{AMFI_VENUE}:{}", self.scheme_code)
    }

    /// Human-readable display name combining `scheme_name`, `plan`, and `option` when distinct.
    #[must_use]
    pub fn display_name(&self) -> String {
        let mut out = self.scheme_name.clone();
        let lower = out.to_ascii_lowercase();
        for part in [self.plan.as_deref(), self.option.as_deref()]
            .into_iter()
            .flatten()
        {
            let trimmed = part.trim();
            if !trimmed.is_empty() && !lower.contains(&trimmed.to_ascii_lowercase()) {
                out.push_str(" - ");
                out.push_str(trimmed);
            }
        }
        out
    }

    /// Whether this scheme looks like a Direct Plan scheme.
    #[must_use]
    pub fn is_direct(&self) -> bool {
        self.plan
            .as_deref()
            .is_some_and(|p| p.to_ascii_lowercase().contains("direct"))
            || self.scheme_name.to_ascii_lowercase().contains("direct")
    }

    /// Whether this scheme looks like a Growth option.
    #[must_use]
    pub fn is_growth(&self) -> bool {
        self.option
            .as_deref()
            .is_some_and(|o| o.to_ascii_lowercase().contains("growth"))
            || self.scheme_name.to_ascii_lowercase().contains("growth")
    }

    /// Whether this scheme looks like an IDCW (dividend) option.
    #[must_use]
    pub fn is_idcw(&self) -> bool {
        let has_idcw = |s: &str| {
            let lower = s.to_ascii_lowercase();
            lower.contains("idcw") || lower.contains("dividend")
        };
        self.option.as_deref().is_some_and(has_idcw) || has_idcw(&self.scheme_name)
    }

    /// Whether this scheme belongs to an ETF category (exchange-traded, routed to Yahoo).
    #[must_use]
    pub fn is_etf_category(&self) -> bool {
        self.category
            .as_deref()
            .is_some_and(|c| c.to_ascii_uppercase().contains("ETF"))
    }

    /// Timestamp in nanoseconds corresponding to `self.date` at ~23:00 IST (17:30 UTC).
    #[must_use]
    pub fn ts_ns(&self) -> i64 {
        nav_ts_ns(self.date)
    }
}

/// Distinguishes honest daily mutual fund NAV lines from standard OHLC candlestick bars.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SeriesKind {
    /// Standard OHLCV candlestick series.
    OhlcCandles,
    /// Daily Net Asset Value line (`open = high = low = close = nav`, `volume = 0`).
    NavLine {
        /// Data source identifier (e.g. `"amfi"`).
        source: String,
        /// Date of the latest NAV observation in this series.
        last_date: NaiveDate,
        /// Missing weekdays (`Mon..=Fri`) between first and last NAV date (may include holidays).
        missing_weekdays: usize,
        /// Weekdays elapsed after `last_date` through the expected latest publish window.
        trailing_lag_weekdays: usize,
    },
}

/// One parsed historical NAV point from AMFI `DownloadNAVHistoryReport_Po.aspx` or `NAVAll.txt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavPoint {
    /// Numeric AMFI scheme code (e.g. `"120503"`).
    pub scheme_code: String,
    /// Full scheme name as published by AMFI.
    pub scheme_name: String,
    /// Exact daily Net Asset Value in INR.
    pub nav: Decimal,
    /// Date of this NAV as published by AMFI.
    pub date: NaiveDate,
}

/// Result of parsing an AMFI historical NAV response, tracking skipped malformed or `N.A.` rows.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParsedNavHistory {
    /// Valid parsed NAV points.
    pub points: Vec<NavPoint>,
    /// Data rows skipped for malformed values (bad date, non-positive NAV, missing fields).
    pub skipped_rows: usize,
    /// Data rows skipped because the NAV cell was `N.A.`, `NA`, `-`, or empty.
    pub skipped_na_rows: usize,
}

/// Coverage and weekday-gap report for a daily NAV series.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavCoverage {
    /// First NAV date in the series.
    pub first_date: NaiveDate,
    /// Last NAV date in the series.
    pub last_date: NaiveDate,
    /// Number of unique NAV dates present.
    pub points: usize,
    /// Number of missing weekdays (`Mon..=Fri`) strictly between `first_date` and `last_date`.
    pub missing_weekdays: usize,
    /// Individual missing weekday dates between `first_date` and `last_date`.
    pub missing_dates: Vec<NaiveDate>,
    /// Weekdays elapsed after `last_date` through the expected latest publish date.
    pub trailing_lag_weekdays: usize,
}

impl NavCoverage {
    /// Concise honest summary label for CLI, TUI, and MCP notes.
    #[must_use]
    pub fn format_note(&self) -> String {
        let mut msg = format!("{} {MISSING_WEEKDAYS_LABEL}", self.missing_weekdays);
        if self.trailing_lag_weekdays > 0 {
            let unit = if self.trailing_lag_weekdays == 1 {
                "weekday"
            } else {
                "weekdays"
            };
            msg.push_str(&format!(
                ", {} {unit} behind latest publish window",
                self.trailing_lag_weekdays
            ));
        }
        msg
    }
}

/// Metadata accompanying an AMFI historical NAV fetch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavHistoryStats {
    /// Where the returned bars came from (`"amfi"`, `"vault"`, or `"amfi+vault"`).
    pub source: &'static str,
    /// Total malformed rows skipped across fetched chunks.
    pub skipped_rows: usize,
    /// Total `N.A.` rows skipped across fetched chunks.
    pub skipped_na_rows: usize,
    /// True when a network failure fell back to cached vault history.
    pub used_fallback: bool,
    /// Coverage summary over the returned series.
    pub coverage: Option<NavCoverage>,
    /// Typed series classification (always [`SeriesKind::NavLine`] when non-empty).
    pub series_kind: Option<SeriesKind>,
}

/// Timestamp in nanoseconds corresponding to `date` at ~23:00 IST (17:30 UTC).
#[must_use]
pub fn nav_ts_ns(date: NaiveDate) -> i64 {
    let time =
        NaiveTime::from_hms_opt(PUBLISH_UTC_HOUR, PUBLISH_UTC_MIN, 0).unwrap_or(NaiveTime::MIN);
    let dt = date.and_time(time);
    Utc.from_utc_datetime(&dt)
        .timestamp()
        .saturating_mul(NS_PER_SEC)
}

/// UTC calendar date corresponding to a NAV bar timestamp.
#[must_use]
pub fn nav_date_from_ts(ts_ns: i64) -> NaiveDate {
    chrono::DateTime::from_timestamp_nanos(ts_ns).date_naive()
}

/// Convert an exact AMFI daily NAV observation into a [`Bar`] for `SegmentKind::Bars1d` storage.
///
/// Sets `open = high = low = close = nav`, `volume = 0`, and quote unit `"INR"`.
pub fn nav_point_to_bar(
    instrument: &InstrumentId,
    date: NaiveDate,
    nav: Decimal,
) -> Result<Bar, VenueError> {
    let price = Price::try_new(nav)
        .map_err(|e| VenueError::Parse(format!("invalid AMFI NAV for `{instrument}`: {e}")))?;
    let unit = QuoteUnit::from_feed("INR")
        .map_err(|e| VenueError::Parse(format!("invalid INR quote unit: {e}")))?;
    let ts_ns = nav_ts_ns(date);
    Ok(Bar {
        instrument: instrument.clone().with_unit(unit),
        open_ts_ns: ts_ns,
        close_ts_ns: ts_ns,
        open: price,
        high: price,
        low: price,
        close: price,
        volume: Decimal::ZERO,
    })
}

/// Split an inclusive date range `[from, to]` into contiguous chunks of at most `max_days`
/// inclusive calendar days.
#[must_use]
pub fn chunk_date_ranges(
    from: NaiveDate,
    to: NaiveDate,
    max_days: i64,
) -> Vec<(NaiveDate, NaiveDate)> {
    if from > to || max_days <= 0 {
        return Vec::new();
    }
    let step = max_days - 1;
    let mut chunks = Vec::new();
    let mut start = from;
    while start <= to {
        let end = start
            .checked_add_signed(ChronoDuration::days(step))
            .map_or(to, |d| d.min(to));
        chunks.push((start, end));
        match end.succ_opt() {
            Some(next) => start = next,
            None => break,
        }
    }
    chunks
}

/// Build an AMFI `DownloadNAVHistoryReport_Po.aspx` URL for one date window.
///
/// Always encodes `frmdt` and `todt` in `DD-Mon-YYYY` format; appends `mf` and `tp` only when known.
#[must_use]
pub fn build_history_url(
    base_url: &str,
    mf: Option<u32>,
    tp: Option<u8>,
    from: NaiveDate,
    to: NaiveDate,
) -> String {
    let mut params = Vec::with_capacity(4);
    if let Some(mf_code) = mf {
        params.push(format!("mf={mf_code}"));
    }
    if let Some(tp_code) = tp {
        params.push(format!("tp={tp_code}"));
    }
    params.push(format!("frmdt={}", from.format("%d-%b-%Y")));
    params.push(format!("todt={}", to.format("%d-%b-%Y")));
    let sep = if base_url.contains('?') { '&' } else { '?' };
    format!("{base_url}{sep}{}", params.join("&"))
}

/// Infer AMFI's `tp` scheme-type query parameter from a `NAVAll.txt` section header.
#[must_use]
pub fn category_to_tp(category: Option<&str>) -> Option<u8> {
    let lower = category?.to_ascii_lowercase();
    if lower.starts_with("open ended") {
        Some(1)
    } else if lower.starts_with("close ended") {
        Some(2)
    } else if lower.starts_with("interval") {
        Some(3)
    } else {
        None
    }
}

/// Most recent weekday date whose 17:30 UTC (23:00 IST) AMFI publication window has elapsed.
#[must_use]
pub fn last_expected_publish_date(now: i64) -> Option<NaiveDate> {
    last_weekday_publish_date(now)
}

/// Compute missing weekdays (`Mon..=Fri`) between the first and last NAV date in `dates`,
/// plus trailing lag weekdays if `expected_latest` is later than the last NAV date.
#[must_use]
pub fn missing_weekdays(
    dates: &[NaiveDate],
    expected_latest: Option<NaiveDate>,
) -> Option<NavCoverage> {
    let present: BTreeSet<NaiveDate> = dates.iter().copied().collect();
    let &first_date = present.first()?;
    let &last_date = present.last()?;
    let mut missing_dates = Vec::new();
    let mut cursor = first_date.succ_opt();
    while let Some(day) = cursor
        && day < last_date
    {
        if !matches!(day.weekday(), Weekday::Sat | Weekday::Sun) && !present.contains(&day) {
            missing_dates.push(day);
        }
        cursor = day.succ_opt();
    }
    let mut trailing_lag_weekdays = 0;
    if let Some(expected) = expected_latest
        && expected > last_date
    {
        let mut lag_cursor = last_date.succ_opt();
        while let Some(day) = lag_cursor
            && day <= expected
        {
            if !matches!(day.weekday(), Weekday::Sat | Weekday::Sun) {
                trailing_lag_weekdays += 1;
            }
            lag_cursor = day.succ_opt();
        }
    }
    Some(NavCoverage {
        first_date,
        last_date,
        points: present.len(),
        missing_weekdays: missing_dates.len(),
        missing_dates,
        trailing_lag_weekdays,
    })
}

/// Compute [`NavCoverage`] from a slice of AMFI daily NAV bars as of Unix timestamp `now` (seconds).
#[must_use]
pub fn nav_coverage_from_bars(bars: &[Bar], now: i64) -> Option<NavCoverage> {
    let dates: Vec<NaiveDate> = bars
        .iter()
        .map(|b| nav_date_from_ts(b.open_ts_ns))
        .collect();
    missing_weekdays(&dates, last_expected_publish_date(now))
}

/// Build honest [`SeriesKind::NavLine`] metadata from a slice of AMFI daily NAV bars.
#[must_use]
pub fn nav_series_kind_from_bars(bars: &[Bar], now: i64) -> Option<SeriesKind> {
    let coverage = nav_coverage_from_bars(bars, now)?;
    Some(SeriesKind::NavLine {
        source: AMFI_ID.to_string(),
        last_date: coverage.last_date,
        missing_weekdays: coverage.missing_weekdays,
        trailing_lag_weekdays: coverage.trailing_lag_weekdays,
    })
}

/// Previous NAV observation kept across daily refreshes for day's change calculation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrevNav {
    /// Previous day's NAV in INR.
    pub nav: Decimal,
    /// Date of the previous NAV.
    pub date: NaiveDate,
}

/// Parsed daily AMFI catalog with fetch metadata and previous-day NAV memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmfiCatalog {
    /// Format version for forward compatibility.
    #[serde(default = "default_format")]
    pub format: u32,
    /// Unix timestamp (seconds) when this catalog was fetched.
    pub fetched_at: i64,
    /// Parsed schemes from `NAVAll.txt`.
    pub schemes: Vec<AmfiScheme>,
    /// Previous NAVs keyed by `scheme_code`, updated when a newer NAV date arrives.
    #[serde(default)]
    pub prev_navs: BTreeMap<String, PrevNav>,
}

const fn default_format() -> u32 {
    CACHE_FORMAT
}

impl AmfiCatalog {
    /// Construct a fresh catalog from parsed schemes and fetch time.
    #[must_use]
    pub fn new(fetched_at: i64, schemes: Vec<AmfiScheme>) -> Self {
        Self {
            format: CACHE_FORMAT,
            fetched_at,
            schemes,
            prev_navs: BTreeMap::new(),
        }
    }

    /// Update `self.prev_navs` using an earlier cached catalog so day's change works across days.
    ///
    /// Only records an older observation as `prev_nav` when its date is the immediately preceding
    /// publication day (1 calendar day on Tue-Fri, or Fri-Sun -> Mon), never across arbitrary
    /// multi-day gaps.
    pub fn carry_forward_prev_navs(&mut self, previous: &Self) {
        let old_by_code: BTreeMap<&str, &AmfiScheme> = previous
            .schemes
            .iter()
            .map(|s| (s.scheme_code.as_str(), s))
            .collect();
        for scheme in &self.schemes {
            if let Some(old) = old_by_code.get(scheme.scheme_code.as_str()) {
                if is_prev_nav_date(old.date, scheme.date) {
                    self.prev_navs.insert(
                        scheme.scheme_code.clone(),
                        PrevNav {
                            nav: old.nav,
                            date: old.date,
                        },
                    );
                } else if old.date == scheme.date
                    && let Some(prev) = previous.prev_navs.get(&scheme.scheme_code)
                    && is_prev_nav_date(prev.date, scheme.date)
                {
                    self.prev_navs
                        .insert(scheme.scheme_code.clone(), prev.clone());
                }
            } else if let Some(prev) = previous.prev_navs.get(&scheme.scheme_code)
                && is_prev_nav_date(prev.date, scheme.date)
            {
                self.prev_navs
                    .insert(scheme.scheme_code.clone(), prev.clone());
            }
        }
    }

    /// Look up a scheme by exact AMFI numeric scheme code.
    #[must_use]
    pub fn by_scheme_code(&self, code: &str) -> Option<&AmfiScheme> {
        let code = code.trim();
        self.schemes.iter().find(|s| s.scheme_code == code)
    }

    /// Look up a scheme by ISIN (matches either Growth/Payout or Reinvestment ISIN).
    #[must_use]
    pub fn by_isin(&self, isin: &str) -> Option<&AmfiScheme> {
        let needle = isin.trim().to_ascii_uppercase();
        if needle.is_empty() {
            return None;
        }
        self.schemes.iter().find(|s| {
            s.isin_growth.as_deref() == Some(needle.as_str())
                || s.isin_reinvest.as_deref() == Some(needle.as_str())
        })
    }

    /// Resolve a scheme code or ISIN string.
    #[must_use]
    pub fn resolve(&self, code_or_isin: &str) -> Option<&AmfiScheme> {
        let key = code_or_isin.trim();
        self.by_scheme_code(key).or_else(|| self.by_isin(key))
    }

    /// Previous NAV for `scheme_code`, if recorded from an earlier date.
    #[must_use]
    pub fn prev_nav(&self, scheme_code: &str) -> Option<&PrevNav> {
        self.prev_navs.get(scheme_code)
    }

    /// Latest NAV date present in the catalog.
    #[must_use]
    pub fn latest_date(&self) -> Option<NaiveDate> {
        self.schemes.iter().map(|s| s.date).max()
    }

    /// Whether the catalog is stale as of Unix timestamp `now` (seconds).
    ///
    /// Returns `true` if `fetched_at` is at least 24 hours old, if a newer 23:00 IST
    /// (17:30 UTC) publication window has elapsed since `fetched_at`, or if the latest NAV date
    /// still lags the latest weekday publication date and at least 15 minutes have elapsed.
    #[must_use]
    pub fn is_stale(&self, now: i64) -> bool {
        if is_stale(self.fetched_at, now) {
            return true;
        }
        if now - self.fetched_at >= UNPUBLISHED_RETRY_SECS
            && let Some(latest) = self.latest_date()
            && let Some(expected) = last_weekday_publish_date(now)
            && latest < expected
        {
            return true;
        }
        false
    }

    /// Search schemes matching all whitespace-separated words in `query`.
    ///
    /// Direct Growth and Direct IDCW schemes are ranked ahead of Regular plans.
    #[must_use]
    pub fn search(&self, query: &str, limit: usize) -> Vec<&AmfiScheme> {
        let terms: Vec<String> = query
            .split_whitespace()
            .map(str::to_ascii_lowercase)
            .filter(|t| !t.is_empty())
            .collect();
        if terms.is_empty() || limit == 0 {
            return Vec::new();
        }
        let mut hits: Vec<(u8, &AmfiScheme)> = self
            .schemes
            .iter()
            .filter(|s| {
                let name = s.display_name().to_ascii_lowercase();
                let code = s.scheme_code.to_ascii_lowercase();
                let isin_g = s.isin_growth.as_deref().unwrap_or("").to_ascii_lowercase();
                let isin_r = s
                    .isin_reinvest
                    .as_deref()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                terms
                    .iter()
                    .all(|t| name.contains(t) || code == *t || isin_g == *t || isin_r == *t)
            })
            .map(|s| {
                let rank = match (s.is_direct(), s.is_growth(), s.is_idcw()) {
                    (true, true, _) => 0,
                    (true, false, true) => 1,
                    (true, false, false) => 2,
                    (false, true, _) => 3,
                    _ => 4,
                };
                (rank, s)
            })
            .collect();
        hits.sort_by(|(ra, a), (rb, b)| ra.cmp(rb).then_with(|| a.scheme_name.cmp(&b.scheme_name)));
        hits.into_iter().take(limit).map(|(_, s)| s).collect()
    }
}

/// Returns `true` when a catalog fetched at `fetched_at` should be refreshed at `now`.
#[must_use]
pub fn is_stale(fetched_at: i64, now: i64) -> bool {
    if now <= fetched_at {
        return false;
    }
    if now - fetched_at >= SECS_PER_DAY {
        return true;
    }
    last_publish_ts(now) > fetched_at
}

/// Whether `prev` is the immediately preceding publication day before `current`.
///
/// Allows 1 calendar day on Tue-Fri, or Fri-Sun (1..=3 days) before Monday; rejects arbitrary
/// multi-day gaps such as Monday -> Thursday.
fn is_prev_nav_date(prev: NaiveDate, current: NaiveDate) -> bool {
    let gap = (current - prev).num_days();
    match current.weekday() {
        Weekday::Mon => (1..=3).contains(&gap),
        _ => gap == 1,
    }
}

/// Most recent weekday date whose 17:30 UTC (23:00 IST) publication window has elapsed.
fn last_weekday_publish_date(now: i64) -> Option<NaiveDate> {
    let pub_ts = last_publish_ts(now);
    let mut date = Utc.timestamp_opt(pub_ts, 0).single()?.date_naive();
    while matches!(date.weekday(), Weekday::Sat | Weekday::Sun) {
        date = date.pred_opt()?;
    }
    Some(date)
}

/// Most recent 17:30 UTC (23:00 IST) publication timestamp at or before `now`.
fn last_publish_ts(now: i64) -> i64 {
    let Some(dt) = Utc.timestamp_opt(now, 0).single() else {
        return now;
    };
    let time =
        NaiveTime::from_hms_opt(PUBLISH_UTC_HOUR, PUBLISH_UTC_MIN, 0).unwrap_or(NaiveTime::MIN);
    let today_pub = dt.date_naive().and_time(time);
    let today_ts = Utc.from_utc_datetime(&today_pub).timestamp();
    if now >= today_ts {
        today_ts
    } else {
        today_ts - SECS_PER_DAY
    }
}

/// Path to the local AMFI NAV cache under [`folders::cache_dir`].
#[must_use]
pub fn cache_path() -> Option<PathBuf> {
    folders::cache_dir().map(|dir| dir.join(CACHE_FILE))
}

/// Load a cached AMFI catalog from disk, returning `None` if missing or unreadable.
#[must_use]
pub fn load_cache(path: &Path) -> Option<AmfiCatalog> {
    let bytes = std::fs::read(path).ok()?;
    let catalog: AmfiCatalog = serde_json::from_slice(&bytes).ok()?;
    (catalog.format == CACHE_FORMAT).then_some(catalog)
}

/// Persist an AMFI catalog atomically to `path` with private file permissions.
pub fn save_cache(path: &Path, catalog: &AmfiCatalog) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    private_fs::create_dir_all(parent)?;
    let body = serde_json::to_vec(catalog)?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(CACHE_FILE);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let unique = crate::http::now_ts_ns();
    let tmp = parent.join(format!(
        ".{file_name}-{}-{unique}-{seq}.tmp",
        std::process::id()
    ));
    let written = (|| {
        let mut file = private_fs::create_new(&tmp)?;
        file.write_all(&body)?;
        file.sync_all()?;
        // Drop the writable handle before rename so Windows can replace `path`.
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// Normalize an optional ISIN cell from AMFI `NAVAll.txt`.
fn clean_isin(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "-" || trimmed.eq_ignore_ascii_case("N.A.") {
        return None;
    }
    Some(trimmed.to_ascii_uppercase())
}

/// Parse an AMFI NAV cell into a strictly positive [`Decimal`].
fn parse_nav(raw: &str) -> Option<Decimal> {
    let trimmed = raw.trim();
    if is_na_cell(trimmed) {
        return None;
    }
    let value = Decimal::from_str(trimmed).ok()?;
    (value > Decimal::ZERO).then_some(value)
}

fn is_na_cell(trimmed: &str) -> bool {
    trimmed.is_empty()
        || trimmed == "-"
        || trimmed.eq_ignore_ascii_case("N.A.")
        || trimmed.eq_ignore_ascii_case("NA")
}

/// Parse an AMFI date cell (e.g. `"31-Dec-2026"`).
fn parse_amfi_date(raw: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(raw.trim(), "%d-%b-%Y").ok()
}

/// Column positions detected from an AMFI historical report header row.
#[derive(Debug, Clone, Copy)]
struct HistoryColumns {
    scheme_name: usize,
    nav: usize,
    date: usize,
}

impl HistoryColumns {
    /// Historical `DownloadNAVHistoryReport_Po.aspx` 8-column layout:
    /// `Scheme Code;Scheme Name;ISIN Div Payout/ISIN Growth;ISIN Div Reinvestment;Net Asset Value;Repurchase Price;Sale Price;Date`
    const REPORT_EIGHT: Self = Self {
        scheme_name: 1,
        nav: 4,
        date: 7,
    };

    /// Live `NAVAll.txt` 8-column layout:
    /// `Scheme Code;ISIN Div Payout/ISIN Growth;ISIN Div Reinvestment;Scheme Name;Plan;Option;Net Asset Value;Date`
    const NAV_ALL_EIGHT: Self = Self {
        scheme_name: 3,
        nav: 6,
        date: 7,
    };

    /// Legacy `NAVAll.txt` 6-column layout.
    const NAV_ALL_SIX: Self = Self {
        scheme_name: 3,
        nav: 4,
        date: 5,
    };

    fn from_header(cols: &[&str]) -> Option<Self> {
        let headers: Vec<String> = cols.iter().map(|c| c.trim().to_ascii_lowercase()).collect();
        let scheme_name = headers.iter().position(|h| h.contains("scheme name"))?;
        let nav = headers.iter().position(|h| h.contains("net asset value"))?;
        let date = headers.iter().position(|h| h == "date")?;
        Some(Self {
            scheme_name,
            nav,
            date,
        })
    }

    fn infer(fields: &[&str]) -> Self {
        if fields.len() >= 8 {
            let third = fields.get(2).map_or("", |s| s.trim());
            let looks_like_report = third == "-"
                || third.is_empty()
                || (third.len() >= 12
                    && third[..3].eq_ignore_ascii_case("INF")
                    && third.bytes().all(|b| b.is_ascii_alphanumeric()));
            if looks_like_report {
                Self::REPORT_EIGHT
            } else {
                Self::NAV_ALL_EIGHT
            }
        } else {
            Self::NAV_ALL_SIX
        }
    }
}

/// Parse AMFI's semicolon-delimited historical NAV report (`DownloadNAVHistoryReport_Po.aspx`)
/// or `NAVAll.txt` text into exact-`Decimal` [`NavPoint`] rows.
///
/// Counts skipped `N.A.` rows and malformed rows separately. When `filter_code` is `Some`,
/// only rows matching that exact numeric AMFI scheme code are kept and counted.
/// Rejects obvious HTML error pages instead of treating them as empty valid history.
pub fn parse_nav_history(
    text: &str,
    filter_code: Option<&str>,
) -> Result<ParsedNavHistory, VenueError> {
    let trimmed = text.trim_start();
    let lower_head: String = trimmed
        .chars()
        .take(64)
        .collect::<String>()
        .to_ascii_lowercase();
    if (lower_head.starts_with("<!doctype html") || lower_head.starts_with("<html"))
        && !text.to_ascii_lowercase().contains("scheme code;")
    {
        return Err(VenueError::Parse(
            "AMFI history endpoint returned HTML instead of semicolon-delimited NAV text".into(),
        ));
    }

    let mut out = ParsedNavHistory::default();
    let mut layout: Option<HistoryColumns> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim_matches('\r').trim();
        if line.is_empty() || !line.contains(';') {
            continue;
        }
        let fields: Vec<&str> = line.split(';').collect();
        let Some(code_raw) = fields.first() else {
            continue;
        };
        let code = code_raw.trim();
        if code.eq_ignore_ascii_case("scheme code") {
            layout = HistoryColumns::from_header(&fields);
            continue;
        }
        if !is_valid_scheme_code(code) {
            continue;
        }
        if let Some(wanted) = filter_code
            && code != wanted
        {
            continue;
        }

        let cols = layout.unwrap_or_else(|| HistoryColumns::infer(&fields));
        let (Some(&name_raw), Some(&nav_raw), Some(&date_raw)) = (
            fields.get(cols.scheme_name),
            fields.get(cols.nav),
            fields.get(cols.date),
        ) else {
            out.skipped_rows += 1;
            continue;
        };
        let nav_trimmed = nav_raw.trim();
        if is_na_cell(nav_trimmed) {
            out.skipped_na_rows += 1;
            continue;
        }
        let Some(nav) = parse_nav(nav_trimmed) else {
            out.skipped_rows += 1;
            continue;
        };
        let Some(date) = parse_amfi_date(date_raw) else {
            out.skipped_rows += 1;
            continue;
        };
        let scheme_name = name_raw.trim();
        if scheme_name.is_empty() {
            out.skipped_rows += 1;
            continue;
        }
        out.points.push(NavPoint {
            scheme_code: code.to_string(),
            scheme_name: scheme_name.to_string(),
            nav,
            date,
        });
    }

    Ok(out)
}

/// Normalize an optional text cell (e.g. plan/option) from AMFI `NAVAll.txt`.
fn clean_opt(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "-" || trimmed.eq_ignore_ascii_case("N.A.") {
        return None;
    }
    Some(trimmed.to_string())
}

/// Column positions detected from an AMFI `NAVAll.txt` header row.
#[derive(Debug, Clone, Copy)]
struct NavColumns {
    isin_growth: usize,
    isin_reinvest: usize,
    scheme_name: usize,
    plan: Option<usize>,
    option: Option<usize>,
    nav: usize,
    date: usize,
}

impl NavColumns {
    const SIX: Self = Self {
        isin_growth: 1,
        isin_reinvest: 2,
        scheme_name: 3,
        plan: None,
        option: None,
        nav: 4,
        date: 5,
    };

    const EIGHT: Self = Self {
        isin_growth: 1,
        isin_reinvest: 2,
        scheme_name: 3,
        plan: Some(4),
        option: Some(5),
        nav: 6,
        date: 7,
    };

    fn from_header(cols: &[&str]) -> Option<Self> {
        let headers: Vec<String> = cols.iter().map(|c| c.trim().to_ascii_lowercase()).collect();
        let find = |pred: &dyn Fn(&str) -> bool| headers.iter().position(|h| pred(h));
        let nav = find(&|h| h.contains("net asset value"))?;
        let date = find(&|h| h == "date")?;
        let scheme_name = find(&|h| h.contains("scheme name"))?;
        let isin_growth = find(&|h| h.contains("isin") && h.contains("growth")).unwrap_or(1);
        let isin_reinvest = find(&|h| h.contains("isin") && h.contains("reinvest")).unwrap_or(2);
        let plan = find(&|h| h == "plan");
        let option = find(&|h| h == "option");
        Some(Self {
            isin_growth,
            isin_reinvest,
            scheme_name,
            plan,
            option,
            nav,
            date,
        })
    }
}

/// Parse AMFI's official semicolon-delimited `NAVAll.txt` response into [`AmfiScheme`] rows.
///
/// Supports both the live 8-column layout (`Scheme Code;...;Plan;Option;Net Asset Value;Date`)
/// and the legacy 6-column layout, detecting columns from the header row when present.
/// Cleanly handles headers, blank lines, CRLF line endings, category/AMC section titles,
/// missing ISINs (`"-"`), and `"N.A."` or non-positive NAVs.
#[must_use]
pub fn parse_nav_all(text: &str) -> Vec<AmfiScheme> {
    let mut schemes = Vec::new();
    let mut category: Option<String> = None;
    let mut fund_house: Option<String> = None;
    let mut layout: Option<NavColumns> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim_matches('\r').trim();
        if line.is_empty() {
            continue;
        }
        if !line.contains(';') {
            let lower = line.to_ascii_lowercase();
            if lower.starts_with("open ended schemes")
                || lower.starts_with("close ended schemes")
                || lower.starts_with("interval fund schemes")
            {
                category = Some(line.to_string());
                fund_house = None;
            } else {
                fund_house = Some(line.to_string());
            }
            continue;
        }

        let fields: Vec<&str> = line.split(';').collect();
        let Some(code_raw) = fields.first() else {
            continue;
        };
        let code = code_raw.trim();
        if code.eq_ignore_ascii_case("scheme code") {
            layout = NavColumns::from_header(&fields);
            continue;
        }
        // Skip non-numeric codes.
        if !is_valid_scheme_code(code) {
            continue;
        }
        let cols = layout.unwrap_or(if fields.len() >= 8 {
            NavColumns::EIGHT
        } else {
            NavColumns::SIX
        });
        let Some(&isin_growth_raw) = fields.get(cols.isin_growth) else {
            continue;
        };
        let Some(&isin_reinvest_raw) = fields.get(cols.isin_reinvest) else {
            continue;
        };
        let Some(&name_raw) = fields.get(cols.scheme_name) else {
            continue;
        };
        let Some(&nav_raw) = fields.get(cols.nav) else {
            continue;
        };
        let Some(&date_raw) = fields.get(cols.date) else {
            continue;
        };
        let plan = cols
            .plan
            .and_then(|idx| fields.get(idx))
            .and_then(|v| clean_opt(v));
        let option = cols
            .option
            .and_then(|idx| fields.get(idx))
            .and_then(|v| clean_opt(v));

        let scheme_name = name_raw.trim();
        if scheme_name.is_empty() {
            continue;
        }
        let Some(nav) = parse_nav(nav_raw) else {
            continue;
        };
        let Some(date) = parse_amfi_date(date_raw) else {
            continue;
        };

        schemes.push(AmfiScheme {
            scheme_code: code.to_string(),
            isin_growth: clean_isin(isin_growth_raw),
            isin_reinvest: clean_isin(isin_reinvest_raw),
            scheme_name: scheme_name.to_string(),
            plan,
            option,
            nav,
            date,
            category: category.clone(),
            fund_house: fund_house.clone(),
        });
    }

    schemes
}

/// Cloneable representation of [`VenueError`] shared across coalesced AMFI refresh waiters.
#[derive(Debug, Clone)]
enum SharedVenueError {
    Http(String),
    NotFound(String),
    Parse(String),
    RateLimited {
        venue: String,
        retry_after_ms: Option<u64>,
    },
    Disconnected(String),
    Rejected {
        venue: String,
        reason: String,
    },
    Unsupported(String),
    Timeout(String),
    AuthMissing(String),
    Secret(String),
}

impl SharedVenueError {
    fn from_venue_error(err: &VenueError) -> Self {
        match err {
            VenueError::Http(s) => Self::Http(s.clone()),
            VenueError::NotFound(s) => Self::NotFound(s.clone()),
            VenueError::Parse(s) => Self::Parse(s.clone()),
            VenueError::RateLimited {
                venue,
                retry_after_ms,
            } => Self::RateLimited {
                venue: venue.clone(),
                retry_after_ms: *retry_after_ms,
            },
            VenueError::Disconnected(s) => Self::Disconnected(s.clone()),
            VenueError::Rejected { venue, reason } => Self::Rejected {
                venue: venue.clone(),
                reason: reason.clone(),
            },
            VenueError::Unsupported(s) => Self::Unsupported(s.clone()),
            VenueError::Timeout(s) => Self::Timeout(s.clone()),
            VenueError::AuthMissing(s) => Self::AuthMissing(s.clone()),
            VenueError::Secret(s) => Self::Secret(s.to_string()),
        }
    }

    fn into_venue_error(self) -> VenueError {
        match self {
            Self::Http(s) => VenueError::Http(s),
            Self::NotFound(s) => VenueError::NotFound(s),
            Self::Parse(s) => VenueError::Parse(s),
            Self::RateLimited {
                venue,
                retry_after_ms,
            } => VenueError::RateLimited {
                venue,
                retry_after_ms,
            },
            Self::Disconnected(s) => VenueError::Disconnected(s),
            Self::Rejected { venue, reason } => VenueError::Rejected { venue, reason },
            Self::Unsupported(s) => VenueError::Unsupported(s),
            Self::Timeout(s) => VenueError::Timeout(s),
            Self::AuthMissing(s) => VenueError::AuthMissing(s),
            Self::Secret(s) => VenueError::Http(s),
        }
    }
}

type RefreshOutcome = Result<AmfiCatalog, SharedVenueError>;

#[derive(Debug, Default)]
struct AmfiState {
    catalog: Option<AmfiCatalog>,
    next_gen: u64,
    in_flight: Option<(u64, watch::Receiver<Option<RefreshOutcome>>)>,
}

async fn wait_refresh(
    rx: &mut watch::Receiver<Option<RefreshOutcome>>,
) -> Result<AmfiCatalog, VenueError> {
    loop {
        if let Some(outcome) = rx.borrow_and_update().clone() {
            return outcome.map_err(SharedVenueError::into_venue_error);
        }
        if rx.changed().await.is_err() {
            return Err(VenueError::Http(
                "AMFI refresh task exited unexpectedly".into(),
            ));
        }
    }
}

async fn fetch_raw_from(client: &reqwest::Client, url: &str) -> Result<String, VenueError> {
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| map_reqwest_error(AMFI_ID, e))?;
    read_checked_body(AMFI_ID, resp).await
}

/// Zero-key AMFI daily NAV feed with local disk caching and chunked historical NAV fetching.
#[derive(Debug, Clone)]
pub struct AmfiFeed {
    client: reqwest::Client,
    url: String,
    history_url: String,
    history_pace: Duration,
    cache_path: Option<PathBuf>,
    vault_dir: Option<PathBuf>,
    amc_codes: BTreeMap<String, u32>,
    state: Arc<Mutex<AmfiState>>,
}

impl AmfiFeed {
    /// Construct a feed wired to AMFI's official `NAVAll.txt` and history endpoints.
    pub fn new() -> Result<Self, VenueError> {
        Ok(Self {
            client: build_http_client(DEFAULT_TIMEOUT_SECS)?,
            url: AMFI_NAV_URL.to_string(),
            history_url: AMFI_HISTORY_URL.to_string(),
            history_pace: DEFAULT_HISTORY_PACE,
            cache_path: cache_path(),
            vault_dir: Some(Vault::default_dir()),
            amc_codes: BTreeMap::new(),
            state: Arc::new(Mutex::new(AmfiState::default())),
        })
    }

    /// Construct a feed targeting a custom URL with no disk cache or vault (for offline tests).
    pub fn with_url(url: impl Into<String>) -> Result<Self, VenueError> {
        Ok(Self {
            client: build_http_client(DEFAULT_TIMEOUT_SECS)?,
            url: url.into(),
            history_url: AMFI_HISTORY_URL.to_string(),
            history_pace: DEFAULT_HISTORY_PACE,
            cache_path: None,
            vault_dir: None,
            amc_codes: BTreeMap::new(),
            state: Arc::new(Mutex::new(AmfiState::default())),
        })
    }

    /// Construct a feed targeting a custom URL and explicit cache file (for offline tests).
    pub fn with_cache(url: impl Into<String>, cache_path: PathBuf) -> Result<Self, VenueError> {
        Ok(Self {
            client: build_http_client(DEFAULT_TIMEOUT_SECS)?,
            url: url.into(),
            history_url: AMFI_HISTORY_URL.to_string(),
            history_pace: DEFAULT_HISTORY_PACE,
            cache_path: Some(cache_path),
            vault_dir: None,
            amc_codes: BTreeMap::new(),
            state: Arc::new(Mutex::new(AmfiState::default())),
        })
    }

    /// Override the historical NAV report endpoint (useful for offline tests).
    #[must_use]
    pub fn with_history_url(mut self, history_url: impl Into<String>) -> Self {
        self.history_url = history_url.into();
        self
    }

    /// Override the polite delay between consecutive chunked history requests.
    #[must_use]
    pub const fn with_history_pace(mut self, pace: Duration) -> Self {
        self.history_pace = pace;
        self
    }

    /// Persist and read AMFI daily NAV lines from the specified vault directory.
    #[must_use]
    pub fn with_vault_dir(mut self, vault_dir: PathBuf) -> Self {
        self.vault_dir = Some(vault_dir);
        self
    }

    /// Supply an explicit AMC-code map keyed by scheme code or fund house name.
    #[must_use]
    pub fn with_amc_codes(mut self, amc_codes: BTreeMap<String, u32>) -> Self {
        self.amc_codes = amc_codes;
        self
    }

    /// Configured daily `NAVAll.txt` endpoint URL.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Configured historical NAV report endpoint URL.
    #[must_use]
    pub fn history_url(&self) -> &str {
        &self.history_url
    }

    /// Return `true` if a catalog is already loaded in memory or present on disk.
    pub async fn has_cached_catalog(&self) -> bool {
        let mut guard = self.state.lock().await;
        if guard.catalog.is_none()
            && let Some(path) = &self.cache_path
        {
            guard.catalog = load_cache(path);
        }
        guard.catalog.is_some()
    }

    /// Ensure a single shared background refresh task is running when the catalog is missing or
    /// stale, wait for it, and return both any previously cached catalog and the refresh result.
    ///
    /// Because the download runs in a spawned task, a caller that times out drops only its own
    /// wait handle; the refresh continues and populates the memory and disk cache.
    async fn refresh_catalog(
        &self,
        now: i64,
    ) -> (Option<AmfiCatalog>, Result<AmfiCatalog, VenueError>) {
        let (stale, mut rx) = {
            let mut guard = self.state.lock().await;
            if guard.catalog.is_none()
                && let Some(path) = &self.cache_path
            {
                guard.catalog = load_cache(path);
            }
            if let Some(cached) = guard.catalog.as_ref()
                && !cached.is_stale(now)
            {
                let fresh = cached.clone();
                return (Some(fresh.clone()), Ok(fresh));
            }
            let stale = guard.catalog.clone();
            if let Some((_, existing_rx)) = guard.in_flight.as_ref() {
                (stale, existing_rx.clone())
            } else {
                let (tx, rx) = watch::channel(None);
                let gen_id = guard.next_gen.wrapping_add(1);
                guard.next_gen = gen_id;
                guard.in_flight = Some((gen_id, rx.clone()));

                let client = self.client.clone();
                let url = self.url.clone();
                let cache_path = self.cache_path.clone();
                let state = Arc::clone(&self.state);
                let fallback_old = stale.clone();

                tokio::spawn(async move {
                    let result = match fetch_raw_from(&client, &url).await {
                        Ok(body) => {
                            let schemes = parse_nav_all(&body);
                            if schemes.is_empty() {
                                Err(VenueError::Parse(
                                    "AMFI NAVAll.txt returned no parseable schemes".into(),
                                ))
                            } else {
                                let mut fresh = AmfiCatalog::new(now, schemes);
                                if let Some(old) = fallback_old.as_ref() {
                                    fresh.carry_forward_prev_navs(old);
                                }
                                if let Some(path) = &cache_path
                                    && let Err(err) = save_cache(path, &fresh)
                                {
                                    static WARNED: Once = Once::new();
                                    WARNED.call_once(|| {
                                        eprintln!(
                                            "warning: cannot save AMFI NAV cache to `{}`: {err}",
                                            path.display()
                                        );
                                    });
                                }
                                Ok(fresh)
                            }
                        }
                        Err(err) => Err(err),
                    };

                    let outcome = match &result {
                        Ok(fresh) => Ok(fresh.clone()),
                        Err(err) => Err(SharedVenueError::from_venue_error(err)),
                    };

                    {
                        let mut guard = state.lock().await;
                        if let Ok(fresh) = result {
                            guard.catalog = Some(fresh);
                        }
                        if guard
                            .in_flight
                            .as_ref()
                            .is_some_and(|(active_gen, _)| *active_gen == gen_id)
                        {
                            guard.in_flight = None;
                        }
                    }

                    let _ = tx.send(Some(outcome));
                });

                (stale, rx)
            }
        };

        let result = wait_refresh(&mut rx).await;
        (stale, result)
    }

    /// Return a fresh [`AmfiCatalog`], refreshing from AMFI if the cache is missing or stale.
    ///
    /// Concurrent callers share one in-flight background download that survives caller timeouts.
    /// If the network fetch fails and a stale cached catalog exists, returns the stale catalog
    /// rather than failing hard (quote calls use [`Self::refresh_catalog`] directly so refresh
    /// failures still propagate stale status).
    pub async fn catalog(&self, now: i64) -> Result<AmfiCatalog, VenueError> {
        let (stale, result) = self.refresh_catalog(now).await;
        match result {
            Ok(fresh) => Ok(fresh),
            Err(err) => stale.ok_or(err),
        }
    }

    /// Search AMFI mutual fund schemes, prioritizing Direct Growth and Direct IDCW options.
    pub async fn search_matches(&self, query: &str) -> Result<Vec<SearchMatch>, VenueError> {
        let now = Utc::now().timestamp();
        let catalog = self.catalog(now).await?;
        let search_query = parse_amfi_symbol(query).unwrap_or(query);
        let matches = catalog
            .search(search_query, 10)
            .into_iter()
            .map(|s| SearchMatch {
                symbol: s.symbol(),
                name: Some(s.display_name()),
                exchange: Some(AMFI_VENUE.to_string()),
                currency: Some("INR".to_string()),
            })
            .collect();
        Ok(matches)
    }

    /// Resolve a mutual fund ISIN (e.g. `INF846K01EW2`) to its canonical `AMFI:<scheme_code>`.
    pub async fn resolve_isin(&self, isin: &str) -> Result<Option<AmfiScheme>, VenueError> {
        let now = Utc::now().timestamp();
        let catalog = self.catalog(now).await?;
        Ok(catalog.by_isin(isin).cloned())
    }

    fn read_vault_bars(
        &self,
        instrument: &InstrumentId,
        from: NaiveDate,
        to: NaiveDate,
    ) -> Vec<Bar> {
        let Some(dir) = &self.vault_dir else {
            return Vec::new();
        };
        let Ok(vault) = Vault::open(dir) else {
            return Vec::new();
        };
        let from_ns = nav_ts_ns(from).saturating_sub(SECS_PER_DAY * NS_PER_SEC);
        let to_ns = nav_ts_ns(to).saturating_add(SECS_PER_DAY * NS_PER_SEC);
        let Ok(mut bars) = vault.read_bars(instrument, SegmentKind::Bars1d, from_ns, to_ns) else {
            return Vec::new();
        };
        bars.retain(|b| {
            let day = nav_date_from_ts(b.open_ts_ns);
            day >= from && day <= to
        });
        bars
    }

    fn write_vault_bars(&self, instrument: &InstrumentId, bars: &[Bar]) {
        if bars.is_empty() {
            return;
        }
        let Some(dir) = &self.vault_dir else {
            return;
        };
        if let Ok(vault) = Vault::open(dir)
            && let Err(err) = vault.write_bars(instrument, SegmentKind::Bars1d, bars)
        {
            static WARNED: Once = Once::new();
            WARNED.call_once(|| {
                eprintln!(
                    "warning: cannot save AMFI NAV history to `{}`: {err}",
                    dir.display()
                );
            });
        }
    }

    fn lookup_amc_code(&self, scheme_code: &str, fund_house: Option<&str>) -> Option<u32> {
        self.amc_codes.get(scheme_code).copied().or_else(|| {
            let house = fund_house?;
            self.amc_codes.get(house).copied()
        })
    }

    /// Fetch daily NAV bars for `instrument` over inclusive `[from_date, to_date]`,
    /// combining cached vault `Bars1d` segments, chunked ≤90-day AMFI history requests,
    /// and forward appends from daily `NAVAll.txt`.
    ///
    /// Never caches errors: if a network fetch fails and cached vault bars exist, falls back
    /// to those cached bars and marks `stats.used_fallback = true`.
    pub async fn fetch_nav_history_report(
        &self,
        instrument: &InstrumentId,
        from_date: NaiveDate,
        to_date: NaiveDate,
    ) -> Result<(Vec<Bar>, NavHistoryStats), VenueError> {
        let now = Utc::now().timestamp();
        if from_date > to_date {
            return Ok((
                Vec::new(),
                NavHistoryStats {
                    source: AMFI_ID,
                    skipped_rows: 0,
                    skipped_na_rows: 0,
                    used_fallback: false,
                    coverage: None,
                    series_kind: None,
                },
            ));
        }

        let raw_key = instrument.symbol();
        let catalog_opt = self.catalog(now).await.ok();
        let scheme_opt = catalog_opt.as_ref().and_then(|c| c.resolve(raw_key));
        let scheme_code = if is_valid_scheme_code(raw_key) {
            raw_key.to_string()
        } else if let Some(s) = scheme_opt {
            s.scheme_code.clone()
        } else {
            return Err(VenueError::NotFound(format!(
                "AMFI scheme `{raw_key}` not found in NAVAll.txt"
            )));
        };
        let canonical_id =
            InstrumentId::try_new(AMFI_VENUE, &scheme_code).unwrap_or_else(|_| instrument.clone());

        let existing = self.read_vault_bars(&canonical_id, from_date, to_date);
        let mut by_day: BTreeMap<i64, Bar> = existing
            .iter()
            .map(|b| (series_key(SegmentKind::Bars1d, b.open_ts_ns), b.clone()))
            .collect();
        let existing_dates: Vec<NaiveDate> = existing
            .iter()
            .map(|b| nav_date_from_ts(b.open_ts_ns))
            .collect();
        let first_vault = existing_dates.iter().copied().min();
        let last_vault = existing_dates.iter().copied().max();

        let expected_latest = last_weekday_publish_date(now);
        let effective_to = expected_latest.map_or(to_date, |exp| to_date.min(exp));
        let effective_to = effective_to.max(from_date);

        let mut missing_spans: Vec<(NaiveDate, NaiveDate)> = Vec::new();
        match (first_vault, last_vault) {
            (Some(fv), Some(lv)) => {
                if from_date < fv
                    && let Some(prev) = fv.pred_opt()
                {
                    missing_spans.push((from_date, prev.min(to_date)));
                }
                if lv < effective_to
                    && let Some(next) = lv.succ_opt()
                {
                    missing_spans.push((next, effective_to));
                }
            }
            _ => {
                missing_spans.push((from_date, to_date));
            }
        }

        // Forward-append today's point from NAVAll.txt when available and inside range.
        let mut appended_from_catalog: Vec<Bar> = Vec::new();
        if let Some(scheme) = scheme_opt
            && scheme.date >= from_date
            && scheme.date <= to_date
            && let Ok(bar) = nav_point_to_bar(&canonical_id, scheme.date, scheme.nav)
        {
            let key = series_key(SegmentKind::Bars1d, bar.open_ts_ns);
            by_day.entry(key).or_insert_with(|| {
                appended_from_catalog.push(bar.clone());
                bar
            });
        }

        // Drop a trailing 1-day span already filled by the forward append from NAVAll.txt.
        missing_spans.retain(|(start, end)| {
            if start > end {
                return false;
            }
            if let Some(scheme) = scheme_opt
                && *start == *end
                && scheme.date == *start
            {
                return false;
            }
            if start == end
                && by_day.contains_key(&series_key(SegmentKind::Bars1d, nav_ts_ns(*start)))
            {
                return false;
            }
            true
        });

        let mut chunks = Vec::new();
        for (start, end) in missing_spans {
            chunks.extend(chunk_date_ranges(start, end, MAX_HISTORY_CHUNK_DAYS));
        }

        let mf = self.lookup_amc_code(
            &scheme_code,
            scheme_opt.and_then(|s| s.fund_house.as_deref()),
        );
        let tp = category_to_tp(scheme_opt.and_then(|s| s.category.as_deref()));

        let mut skipped_rows = 0;
        let mut skipped_na_rows = 0;
        let mut fetched_bars: Vec<Bar> = Vec::new();
        let mut fetch_err: Option<VenueError> = None;

        for (idx, (chunk_start, chunk_end)) in chunks.iter().enumerate() {
            if idx > 0 && !self.history_pace.is_zero() {
                tokio::time::sleep(self.history_pace).await;
            }
            let url = build_history_url(&self.history_url, mf, tp, *chunk_start, *chunk_end);
            match fetch_raw_from(&self.client, &url).await {
                Ok(body) => match parse_nav_history(&body, Some(&scheme_code)) {
                    Ok(parsed) => {
                        skipped_rows += parsed.skipped_rows;
                        skipped_na_rows += parsed.skipped_na_rows;
                        for pt in parsed.points {
                            if pt.date < from_date || pt.date > to_date {
                                continue;
                            }
                            match nav_point_to_bar(&canonical_id, pt.date, pt.nav) {
                                Ok(bar) => fetched_bars.push(bar),
                                Err(_) => skipped_rows += 1,
                            }
                        }
                    }
                    Err(err) => {
                        fetch_err = Some(err);
                        break;
                    }
                },
                Err(err) => {
                    fetch_err = Some(err);
                    break;
                }
            }
        }

        let (used_fallback, source) = match fetch_err {
            Some(err) => {
                if by_day.is_empty() {
                    return Err(err);
                }
                // Only persist valid NAVAll.txt forward-appends, never failed chunk data.
                self.write_vault_bars(&canonical_id, &appended_from_catalog);
                (true, "vault")
            }
            None => {
                let mut to_store = appended_from_catalog.clone();
                to_store.extend(fetched_bars.iter().cloned());
                for bar in fetched_bars {
                    by_day.insert(series_key(SegmentKind::Bars1d, bar.open_ts_ns), bar);
                }
                let had_existing = !existing.is_empty();
                let had_network = !chunks.is_empty() || !appended_from_catalog.is_empty();
                self.write_vault_bars(&canonical_id, &to_store);
                let src = match (had_existing, had_network) {
                    (true, false) => "vault",
                    (true, true) => "amfi+vault",
                    _ => AMFI_ID,
                };
                (false, src)
            }
        };

        let mut bars: Vec<Bar> = by_day.into_values().collect();
        bars.sort_by_key(|b| b.open_ts_ns);
        // Re-stamp requested instrument if caller passed canonical/matching id.
        if instrument != &canonical_id
            && let Ok(unit) = QuoteUnit::from_feed("INR")
        {
            for b in &mut bars {
                b.instrument = instrument.clone().with_unit(unit);
            }
        }
        let coverage = nav_coverage_from_bars(&bars, now);
        let series_kind = nav_series_kind_from_bars(&bars, now);
        Ok((
            bars,
            NavHistoryStats {
                source,
                skipped_rows,
                skipped_na_rows,
                used_fallback,
                coverage,
                series_kind,
            },
        ))
    }
}

fn ensure_daily_resolution(instrument: &InstrumentId, resolution: &str) -> Result<(), VenueError> {
    if resolution.trim().eq_ignore_ascii_case("1d") {
        Ok(())
    } else {
        Err(VenueError::Unsupported(format!(
            "`{instrument}` is an AMFI mutual fund (daily NAV only); `{resolution}` bars are not supported"
        )))
    }
}

fn clamp_ns_to_date(ts_ns: i64, fallback: NaiveDate) -> NaiveDate {
    let min_date = NaiveDate::from_ymd_opt(MIN_HISTORY_YEAR, 1, 1).unwrap_or(fallback);
    let max_date = Utc::now().date_naive();
    if ts_ns == i64::MIN {
        return min_date;
    }
    if ts_ns == i64::MAX {
        return max_date;
    }
    let dt = chrono::DateTime::from_timestamp_nanos(ts_ns).date_naive();
    dt.clamp(min_date, max_date)
}

#[async_trait]
impl MarketFeed for AmfiFeed {
    fn id(&self) -> &str {
        AMFI_ID
    }

    async fn fetch_quote(&self, instrument: &InstrumentId) -> Result<Tick, VenueError> {
        let (tick, _) = self.fetch_quote_with_prev_close(instrument).await?;
        Ok(tick)
    }

    async fn fetch_quote_with_prev_close(
        &self,
        instrument: &InstrumentId,
    ) -> Result<(Tick, Option<Price>), VenueError> {
        let now = Utc::now().timestamp();
        let (_, result) = self.refresh_catalog(now).await;
        let catalog = result?;
        let key = instrument.symbol();
        let scheme = catalog.resolve(key).ok_or_else(|| {
            VenueError::NotFound(format!("AMFI scheme `{key}` not found in NAVAll.txt"))
        })?;
        let nav = Price::try_new(scheme.nav)
            .map_err(|e| VenueError::Parse(format!("invalid AMFI NAV for `{key}`: {e}")))?;
        let prev = catalog
            .prev_nav(&scheme.scheme_code)
            .filter(|p| is_prev_nav_date(p.date, scheme.date))
            .and_then(|p| Price::try_new(p.nav).ok());
        let unit = QuoteUnit::from_feed("INR")
            .map_err(|e| VenueError::Parse(format!("invalid INR quote unit: {e}")))?;
        let tick = Tick {
            instrument: instrument.clone().with_unit(unit),
            bid: None,
            ask: None,
            last: nav,
            size: Qty::new(Decimal::ZERO),
            ts_ns: scheme.ts_ns(),
            session: SessionState::Closed,
        };
        Ok((tick, prev))
    }

    async fn fetch_bars(
        &self,
        instrument: &InstrumentId,
        resolution: &str,
        limit: usize,
    ) -> Result<Vec<Bar>, VenueError> {
        ensure_daily_resolution(instrument, resolution)?;
        let today = Utc::now().date_naive();
        let lookback_days = (limit.max(1) as i64).saturating_mul(2).max(120);
        let from_date = today
            .checked_sub_signed(ChronoDuration::days(lookback_days))
            .unwrap_or(today);
        let (mut bars, _) = self
            .fetch_nav_history_report(instrument, from_date, today)
            .await?;
        if bars.len() > limit {
            bars = bars.split_off(bars.len() - limit);
        }
        Ok(bars)
    }

    async fn fetch_bars_between(
        &self,
        instrument: &InstrumentId,
        resolution: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<Vec<Bar>, VenueError> {
        ensure_daily_resolution(instrument, resolution)?;
        let today = Utc::now().date_naive();
        let from_date = clamp_ns_to_date(from_ns, today);
        let to_date = clamp_ns_to_date(to_ns, today);
        if from_date > to_date {
            return Ok(Vec::new());
        }
        let (bars, _) = self
            .fetch_nav_history_report(instrument, from_date, to_date)
            .await?;
        Ok(bars)
    }

    async fn fetch_history(
        &self,
        instrument: &InstrumentId,
        resolution: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<History, VenueError> {
        let bars = self
            .fetch_bars_between(instrument, resolution, from_ns, to_ns)
            .await?;
        Ok(History {
            bars,
            ..History::default()
        })
    }

    async fn fetch_book(
        &self,
        instrument: &InstrumentId,
        _depth: usize,
    ) -> Result<OrderBookL2, VenueError> {
        Err(VenueError::Unsupported(format!(
            "`{instrument}` is an AMFI mutual fund (daily NAV only); order books are not supported"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const SAMPLE_NAV_ALL: &str = "\
Scheme Code;ISIN Div Payout/ ISIN Growth;ISIN Div Reinvestment;Scheme Name;Net Asset Value;Date\r\n\
\r\n\
Open Ended Schemes(Equity Scheme - ELSS)\r\n\
\r\n\
Axis Mutual Fund\r\n\
120503;INF846K01EW2;-;Axis ELSS Tax Saver Fund - Direct Plan - Growth;105.4321;31-Dec-2026\r\n\
120502;INF846K01EX0;INF846K01EY8;Axis ELSS Tax Saver Fund - Direct Plan - IDCW;32.1500;31-Dec-2026\r\n\
112323;INF846K01131;-;Axis ELSS Tax Saver Fund - Regular Plan - Growth;92.8700;31-Dec-2026\r\n\
199999;-;-;Axis Mystery Fund - Missing ISIN;N.A.;31-Dec-2026\r\n\
199998;-;-;Axis Zero NAV Fund;0.0000;31-Dec-2026\r\n\
199997;INF000000001;-;Axis Missing Date Fund;12.34;not-a-date\r\n\
\r\n\
Open Ended Schemes(Other Scheme - Index Funds)\r\n\
\r\n\
UTI Mutual Fund\r\n\
120716;INF789F01XA0;-;UTI Nifty 50 Index Fund - Direct Plan - Growth;172.9045;31-Dec-2026\r\n\
120717;-;-;UTI Nifty 50 Index Fund - Direct Plan - IDCW;45.1200;31-Dec-2026\r\n";

    #[test]
    fn parses_real_nav_all_format_with_edge_cases() {
        let schemes = parse_nav_all(SAMPLE_NAV_ALL);
        assert_eq!(schemes.len(), 5);

        let axis = &schemes[0];
        assert_eq!(axis.scheme_code, "120503");
        assert_eq!(axis.isin_growth.as_deref(), Some("INF846K01EW2"));
        assert_eq!(axis.isin_reinvest, None);
        assert_eq!(
            axis.scheme_name,
            "Axis ELSS Tax Saver Fund - Direct Plan - Growth"
        );
        assert_eq!(axis.nav, dec!(105.4321));
        assert_eq!(
            axis.date,
            NaiveDate::from_ymd_opt(2026, 12, 31).expect("valid date")
        );
        assert_eq!(
            axis.category.as_deref(),
            Some("Open Ended Schemes(Equity Scheme - ELSS)")
        );
        assert_eq!(axis.fund_house.as_deref(), Some("Axis Mutual Fund"));
        assert_eq!(axis.symbol(), "AMFI:120503");

        let axis_idcw = &schemes[1];
        assert_eq!(axis_idcw.isin_reinvest.as_deref(), Some("INF846K01EY8"));
        assert!(axis_idcw.is_direct());
        assert!(axis_idcw.is_idcw());

        let uti = &schemes[3];
        assert_eq!(uti.scheme_code, "120716");
        assert_eq!(uti.fund_house.as_deref(), Some("UTI Mutual Fund"));
        assert_eq!(uti.nav, dec!(172.9045));
    }

    #[test]
    fn lookup_and_search_prioritize_direct_growth() {
        let catalog = AmfiCatalog::new(1000, parse_nav_all(SAMPLE_NAV_ALL));
        assert_eq!(
            catalog.by_scheme_code("120503").map(|s| s.nav),
            Some(dec!(105.4321))
        );
        assert_eq!(
            catalog
                .by_isin("inf846k01ey8")
                .map(|s| s.scheme_code.as_str()),
            Some("120502")
        );
        assert!(catalog.by_isin("INF999999999").is_none());

        let hits = catalog.search("axis elss", 10);
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0].scheme_code, "120503"); // Direct Growth first
        assert_eq!(hits[1].scheme_code, "120502"); // Direct IDCW second
        assert_eq!(hits[2].scheme_code, "112323"); // Regular Growth third
    }

    #[test]
    fn staleness_respects_daily_2300_ist_window() {
        // 2026-12-31 16:00 UTC (21:30 IST) -> before 23:00 IST publish
        let before = Utc
            .with_ymd_and_hms(2026, 12, 31, 16, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        // 2026-12-31 17:00 UTC (22:30 IST) -> same window, not stale
        let same = before + 3600;
        assert!(!is_stale(before, same));
        // 2026-12-31 18:00 UTC (23:30 IST) -> past publish window, stale
        let after = before + 2 * 3600;
        assert!(is_stale(before, after));
        // 2027-01-01 05:00 UTC (10:30 IST) -> still fresh relative to `after`
        let next_morning = after + 11 * 3600;
        assert!(!is_stale(after, next_morning));
        // 25 hours later -> stale regardless
        assert!(is_stale(after, after + 25 * 3600));
    }

    #[test]
    fn cache_roundtrip_and_prev_nav_carry_forward() {
        let dir = std::env::temp_dir().join(format!("stockwise-amfi-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("amfi-nav.json");

        let day1 = AmfiCatalog::new(1000, parse_nav_all(SAMPLE_NAV_ALL));
        save_cache(&path, &day1).expect("save cache");
        let loaded = load_cache(&path).expect("load cache");
        assert_eq!(loaded, day1);

        let day2_text = SAMPLE_NAV_ALL
            .replace("105.4321;31-Dec-2026", "107.1234;01-Jan-2027")
            .replace("172.9045;31-Dec-2026", "174.0000;01-Jan-2027");
        let mut day2 = AmfiCatalog::new(100_000, parse_nav_all(&day2_text));
        day2.carry_forward_prev_navs(&loaded);

        assert_eq!(day2.prev_nav("120503").map(|p| p.nav), Some(dec!(105.4321)));
        assert_eq!(day2.prev_nav("120716").map(|p| p.nav), Some(dec!(172.9045)));
        // Same-date scheme should not invent a prev NAV
        assert!(day2.prev_nav("120502").is_none());

        // Multi-day gap (Monday -> Thursday) must not be treated as previous daily NAV.
        let monday_text = SAMPLE_NAV_ALL.replace("105.4321;31-Dec-2026", "110.0000;04-Jan-2027");
        let monday = AmfiCatalog::new(200_000, parse_nav_all(&monday_text));
        let thursday_text = SAMPLE_NAV_ALL.replace("105.4321;31-Dec-2026", "112.0000;07-Jan-2027");
        let mut thursday = AmfiCatalog::new(500_000, parse_nav_all(&thursday_text));
        thursday.carry_forward_prev_navs(&monday);
        assert!(
            thursday.prev_nav("120503").is_none(),
            "Monday->Thursday gap must not become prev_nav"
        );

        // Weekend gap (Friday -> Monday) is adjacent.
        let friday_text = SAMPLE_NAV_ALL.replace("105.4321;31-Dec-2026", "108.0000;01-Jan-2027");
        let friday = AmfiCatalog::new(150_000, parse_nav_all(&friday_text));
        let mut next_monday = AmfiCatalog::new(250_000, parse_nav_all(&monday_text));
        next_monday.carry_forward_prev_navs(&friday);
        assert_eq!(
            next_monday.prev_nav("120503").map(|p| p.nav),
            Some(dec!(108.0000))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_live_eight_column_nav_all_layout() {
        const LIVE_EIGHT_COL: &str = "\
Scheme Code;ISIN Div Payout/ ISIN Growth;ISIN Div Reinvestment;Scheme Name;Plan;Option;Net Asset Value;Date\r\n\
\r\n\
Open Ended Schemes(Solution Oriented Scheme - Children's Fund)\r\n\
\r\n\
Axis Mutual Fund\r\n\
135762;INF846K01WO1;-;Axis Children's Fund;Direct Plan;Growth Option;31.3281;01-Jan-2027\r\n\
135763;INF846K01WP8;-;Axis Children's Fund;Regular Plan;IDCW Option;28.5000;01-Jan-2027\r\n\
\r\n\
Open Ended Schemes(Other Scheme - ETFs)\r\n\
\r\n\
Nippon India Mutual Fund\r\n\
140084;INF204KB14I2;-;Nippon India ETF Nifty 50 BeES;-;-;265.1200;01-Jan-2027\r\n";

        let schemes = parse_nav_all(LIVE_EIGHT_COL);
        assert_eq!(schemes.len(), 3);

        let direct = &schemes[0];
        assert_eq!(direct.scheme_code, "135762");
        assert_eq!(direct.isin_growth.as_deref(), Some("INF846K01WO1"));
        assert_eq!(direct.scheme_name, "Axis Children's Fund");
        assert_eq!(direct.plan.as_deref(), Some("Direct Plan"));
        assert_eq!(direct.option.as_deref(), Some("Growth Option"));
        assert_eq!(direct.nav, dec!(31.3281));
        assert!(direct.is_direct());
        assert!(direct.is_growth());
        assert!(!direct.is_idcw());
        assert!(!direct.is_etf_category());

        let regular = &schemes[1];
        assert!(!regular.is_direct());
        assert!(regular.is_idcw());

        let etf = &schemes[2];
        assert!(etf.is_etf_category());

        let catalog = AmfiCatalog::new(1000, schemes);
        let hits = catalog.search("axis direct growth", 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].scheme_code, "135762");
        assert_eq!(
            hits[0].display_name(),
            "Axis Children's Fund - Direct Plan - Growth Option"
        );
    }

    #[test]
    fn unpublished_weekday_nav_retries_after_short_backoff() {
        let schemes = parse_nav_all(SAMPLE_NAV_ALL); // latest date: 2026-12-31 (Thu)
        // 2027-01-01 18:00 UTC (Fri, after 23:00 IST publish)
        let fri_after = Utc
            .with_ymd_and_hms(2027, 1, 1, 18, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        let catalog = AmfiCatalog::new(fri_after, schemes);
        assert!(!catalog.is_stale(fri_after + 60));
        assert!(catalog.is_stale(fri_after + UNPUBLISHED_RETRY_SECS));
    }

    #[tokio::test]
    async fn fetch_raw_returns_rate_limited_with_retry_after() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0_u8; 1024];
                let _ = socket.read(&mut buf).await;
                let resp = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 42\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        let feed = AmfiFeed::with_url(format!("http://{addr}/NAVAll.txt")).expect("feed");
        let err = feed.catalog(1000).await.unwrap_err();
        match err {
            VenueError::RateLimited {
                venue,
                retry_after_ms,
            } => {
                assert_eq!(venue, AMFI_ID);
                assert_eq!(retry_after_ms, Some(42_000));
            }
            other => panic!("expected RateLimited, got {other:?}"),
        }
        server.abort();
    }

    #[test]
    fn scheme_code_and_amfi_symbol_validation() {
        assert!(is_valid_scheme_code("120503"));
        assert!(!is_valid_scheme_code(""));
        assert!(!is_valid_scheme_code("abc"));
        assert!(!is_valid_scheme_code("12a3"));

        assert_eq!(parse_amfi_symbol("AMFI:120503"), Some("120503"));
        assert_eq!(parse_amfi_symbol("amfi:120503"), Some("120503"));
        assert_eq!(parse_amfi_symbol("  AMFI:120503  "), Some("120503"));
        assert_eq!(parse_amfi_symbol("AMFI:abc"), None);
        assert_eq!(parse_amfi_symbol("AMFI:"), None);
        assert_eq!(parse_amfi_symbol("120503"), None);
        assert_eq!(parse_amfi_symbol("NSE:120503"), None);
    }

    #[test]
    fn save_cache_is_atomic_and_cleans_up_temp_files() {
        let dir =
            std::env::temp_dir().join(format!("stockwise-amfi-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create dir");
        let path = dir.join("amfi-nav.json");

        let day1 = AmfiCatalog::new(1000, parse_nav_all(SAMPLE_NAV_ALL));
        save_cache(&path, &day1).expect("save day1");
        assert_eq!(load_cache(&path), Some(day1.clone()));

        let day2 = AmfiCatalog::new(2000, parse_nav_all(SAMPLE_NAV_ALL));
        save_cache(&path, &day2).expect("save day2");
        assert_eq!(load_cache(&path), Some(day2));

        let temps: Vec<_> = std::fs::read_dir(&dir)
            .expect("read dir")
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(temps.is_empty(), "leftover temp files: {temps:?}");

        // Renaming a file over an existing directory fails cleanly and leaves no `.tmp` behind.
        let bad_target = dir.join("dir-target");
        std::fs::create_dir_all(&bad_target).expect("create target dir");
        let err = save_cache(&bad_target, &day1).expect_err("saving over directory must fail");
        assert!(err.kind() != std::io::ErrorKind::NotFound, "{err}");
        let temps_after: Vec<_> = std::fs::read_dir(&dir)
            .expect("read dir")
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            temps_after.is_empty(),
            "leftover temp files: {temps_after:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn market_feed_quotes_from_mock_server_and_refuses_bars() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0_u8; 1024];
                let _ = socket.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{SAMPLE_NAV_ALL}",
                    SAMPLE_NAV_ALL.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });

        let feed = AmfiFeed::with_url(format!("http://{addr}/NAVAll.txt")).expect("feed");
        let by_code: InstrumentId = "AMFI:120503".parse().expect("id");
        let (tick, prev) = feed
            .fetch_quote_with_prev_close(&by_code)
            .await
            .expect("quote by code");
        assert_eq!(tick.last.as_decimal(), dec!(105.4321));
        assert!(prev.is_none());
        assert_eq!(tick.instrument.quote_currency().unwrap().code(), "INR");

        let by_isin: InstrumentId = "AMFI:INF789F01XA0".parse().expect("isin id");
        let tick_isin = feed.fetch_quote(&by_isin).await.expect("quote by isin");
        assert_eq!(tick_isin.last.as_decimal(), dec!(172.9045));

        let bars_err = feed.fetch_bars(&by_code, "1m", 10).await.unwrap_err();
        assert!(matches!(bars_err, VenueError::Unsupported(_)));

        let book_err = feed.fetch_book(&by_code, 5).await.unwrap_err();
        assert!(matches!(book_err, VenueError::Unsupported(_)));

        let found = feed.search_matches("uti nifty").await.expect("search");
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].symbol, "AMFI:120716");
        assert_eq!(found[0].currency.as_deref(), Some("INR"));

        server.abort();
    }

    #[tokio::test]
    async fn concurrent_catalog_requests_coalesce_to_single_download() {
        use std::sync::atomic::AtomicUsize;

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0_u8; 1024];
                let _ = socket.read(&mut buf).await;
                tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{SAMPLE_NAV_ALL}",
                    SAMPLE_NAV_ALL.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });

        let feed = AmfiFeed::with_url(format!("http://{addr}/NAVAll.txt")).expect("feed");
        let mut tasks = Vec::new();
        for _ in 0..5 {
            let f = feed.clone();
            tasks.push(tokio::spawn(async move { f.catalog(1_000_000).await }));
        }
        for t in tasks {
            let cat = t.await.expect("join").expect("catalog");
            assert_eq!(cat.schemes.len(), 5);
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        server.abort();
    }

    #[tokio::test]
    async fn fetch_quote_returns_error_on_refresh_failure_with_stale_cache() {
        let dir =
            std::env::temp_dir().join(format!("stockwise-amfi-stale-err-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create dir");
        let cache = dir.join("amfi-nav.json");
        let stale = AmfiCatalog::new(1000, parse_nav_all(SAMPLE_NAV_ALL));
        save_cache(&cache, &stale).expect("save stale");

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0_u8; 1024];
                let _ = socket.read(&mut buf).await;
                let resp = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });

        let feed = AmfiFeed::with_cache(format!("http://{addr}/NAVAll.txt"), cache).expect("feed");
        let id: InstrumentId = "AMFI:120503".parse().expect("id");
        assert!(feed.fetch_quote_with_prev_close(&id).await.is_err());

        // `catalog()` still serves the stale catalog for search/ISIN lookup.
        let cat = feed
            .catalog(Utc::now().timestamp())
            .await
            .expect("stale ok");
        assert_eq!(cat.schemes.len(), 5);

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn dropped_caller_does_not_cancel_in_flight_refresh() {
        use std::sync::atomic::AtomicUsize;

        let dir = std::env::temp_dir().join(format!("stockwise-amfi-bg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create dir");
        let cache = dir.join("amfi-nav.json");

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0_u8; 1024];
                let _ = socket.read(&mut buf).await;
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{SAMPLE_NAV_ALL}",
                    SAMPLE_NAV_ALL.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });

        let feed =
            AmfiFeed::with_cache(format!("http://{addr}/NAVAll.txt"), cache.clone()).expect("feed");
        let now = Utc::now().timestamp();
        let timed_out =
            tokio::time::timeout(std::time::Duration::from_millis(40), feed.catalog(now)).await;
        assert!(timed_out.is_err(), "first caller should time out");

        // Wait briefly for the detached refresh task to complete and populate the cache.
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        assert!(
            load_cache(&cache).is_some(),
            "background refresh must save cache"
        );
        let cat = feed.catalog(now).await.expect("warm catalog");
        assert_eq!(cat.schemes.len(), 5);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chunk_date_ranges_caps_each_window_at_90_inclusive_days() {
        let from = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let to = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        let chunks = chunk_date_ranges(from, to, MAX_HISTORY_CHUNK_DAYS);
        assert_eq!(chunks.len(), 5);
        assert_eq!(chunks[0].0, from);
        assert_eq!(chunks.last().unwrap().1, to);
        for (i, (s, e)) in chunks.iter().enumerate() {
            let inclusive_days = (*e - *s).num_days() + 1;
            assert!((1..=90).contains(&inclusive_days), "{s}..={e}");
            if i > 0 {
                assert_eq!(chunks[i - 1].1.succ_opt(), Some(*s));
            }
        }
        assert!(chunk_date_ranges(to, from, 90).is_empty());
        assert_eq!(chunk_date_ranges(from, from, 90), vec![(from, from)]);
    }

    #[test]
    fn parse_nav_history_handles_report_layout_na_malformed_and_html() {
        const REPORT: &str = "\
Scheme Code;Scheme Name;ISIN Div Payout/ISIN Growth;ISIN Div Reinvestment;Net Asset Value;Repurchase Price;Sale Price;Date\r\n\
\r\n\
Open Ended Schemes ( Equity Scheme - ELSS )\r\n\
Axis Mutual Fund\r\n\
120503;Axis ELSS Tax Saver Fund - Direct Plan - Growth;INF846K01EW2;-;105.4321;105.4321;105.4321;01-Jan-2026\r\n\
120503;Axis ELSS Tax Saver Fund - Direct Plan - Growth;INF846K01EW2;-;N.A.;-;-;02-Jan-2026\r\n\
120503;Axis ELSS Tax Saver Fund - Direct Plan - Growth;INF846K01EW2;-;bad-num;-;-;03-Jan-2026\r\n\
120503;Axis ELSS Tax Saver Fund - Direct Plan - Growth;INF846K01EW2;-;0.0000;-;-;04-Jan-2026\r\n\
120503;Axis ELSS Tax Saver Fund - Direct Plan - Growth;INF846K01EW2;-;106.1005;-;-;bad-date\r\n\
120503;Axis ELSS Tax Saver Fund - Direct Plan - Growth;INF846K01EW2;-;106.9876;-;-;05-Jan-2026\r\n\
120716;UTI Nifty 50 Index Fund;INF789F01XA0;-;172.9045;-;-;05-Jan-2026\r\n";

        let parsed = parse_nav_history(REPORT, Some("120503")).expect("parse ok");
        assert_eq!(parsed.points.len(), 2);
        assert_eq!(parsed.points[0].nav, dec!(105.4321));
        assert_eq!(
            parsed.points[0].date,
            NaiveDate::from_ymd_opt(2026, 1, 1).unwrap()
        );
        assert_eq!(parsed.points[1].nav, dec!(106.9876));
        assert_eq!(parsed.skipped_na_rows, 1);
        assert_eq!(parsed.skipped_rows, 3);

        let all = parse_nav_history(REPORT, None).expect("parse all");
        assert_eq!(all.points.len(), 3);

        let html = "<!DOCTYPE html><html><body>503 Service Unavailable</body></html>";
        assert!(matches!(
            parse_nav_history(html, Some("120503")),
            Err(VenueError::Parse(_))
        ));
    }

    #[test]
    fn missing_weekdays_excludes_weekends_and_tracks_trailing_lag() {
        let d = |m, day| NaiveDate::from_ymd_opt(2026, m, day).unwrap();
        // Thu 1 Oct, Fri 2 Oct, (Sat 3, Sun 4 ignored), (Mon 5 missing), Tue 6 Oct
        let dates = vec![d(10, 1), d(10, 2), d(10, 6)];
        // Expected latest Thu 8 Oct -> trailing Wed 7, Thu 8 = 2 weekdays
        let cov = missing_weekdays(&dates, Some(d(10, 8))).expect("coverage");
        assert_eq!(cov.first_date, d(10, 1));
        assert_eq!(cov.last_date, d(10, 6));
        assert_eq!(cov.points, 3);
        assert_eq!(cov.missing_weekdays, 1);
        assert_eq!(cov.missing_dates, vec![d(10, 5)]);
        assert_eq!(cov.trailing_lag_weekdays, 2);
        let note = cov.format_note();
        assert!(note.contains(MISSING_WEEKDAYS_LABEL), "{note}");
        assert!(note.contains("2 weekdays behind"), "{note}");
    }

    #[tokio::test]
    async fn history_fetch_chunks_persists_vault_appends_daily_and_falls_back_offline() {
        use std::sync::atomic::AtomicUsize;

        let dir = std::env::temp_dir().join(format!("stockwise-amfi-hist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create dir");
        let vault_dir = dir.join("vault");
        let cache = dir.join("amfi-nav.json");

        let history_hits = Arc::new(AtomicUsize::new(0));
        let seen_queries = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let fail_history = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let hits_srv = Arc::clone(&history_hits);
        let queries_srv = Arc::clone(&seen_queries);
        let fail_srv = Arc::clone(&fail_history);

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0_u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("");

                let (status, body) = if path.starts_with("/NAVAll.txt") {
                    let daily = "\
Scheme Code;ISIN Div Payout/ ISIN Growth;ISIN Div Reinvestment;Scheme Name;Plan;Option;Net Asset Value;Date\r\n\
Open Ended Schemes(Equity Scheme - ELSS)\r\n\
Axis Mutual Fund\r\n\
120503;INF846K01EW2;-;Axis ELSS Tax Saver Fund;Direct Plan;Growth Option;110.2575;01-Jan-2027\r\n";
                    ("200 OK", daily.to_string())
                } else if fail_srv.load(Ordering::SeqCst) {
                    ("503 Service Unavailable", "down".to_string())
                } else {
                    hits_srv.fetch_add(1, Ordering::SeqCst);
                    queries_srv.lock().unwrap().push(path.to_string());
                    let body = if path.contains("frmdt=01-Sep-2026") {
                        "\
Scheme Code;Scheme Name;ISIN Div Payout/ISIN Growth;ISIN Div Reinvestment;Net Asset Value;Repurchase Price;Sale Price;Date\r\n\
120503;Axis ELSS Tax Saver Fund;INF846K01EW2;-;101.1234;-;-;01-Sep-2026\r\n\
120503;Axis ELSS Tax Saver Fund;INF846K01EW2;-;N.A.;-;-;02-Sep-2026\r\n\
120503;Axis ELSS Tax Saver Fund;INF846K01EW2;-;102.5678;-;-;03-Sep-2026\r\n"
                    } else {
                        "\
Scheme Code;Scheme Name;ISIN Div Payout/ISIN Growth;ISIN Div Reinvestment;Net Asset Value;Repurchase Price;Sale Price;Date\r\n\
120503;Axis ELSS Tax Saver Fund;INF846K01EW2;-;108.9999;-;-;31-Dec-2026\r\n"
                    };
                    ("200 OK", body.to_string())
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });

        let mut amc_codes = BTreeMap::new();
        amc_codes.insert("Axis Mutual Fund".to_string(), 53_u32);

        let feed = AmfiFeed::with_cache(format!("http://{addr}/NAVAll.txt"), cache.clone())
            .expect("feed")
            .with_history_url(format!("http://{addr}/DownloadNAVHistoryReport_Po.aspx"))
            .with_history_pace(Duration::ZERO)
            .with_vault_dir(vault_dir.clone())
            .with_amc_codes(amc_codes);

        let id: InstrumentId = "AMFI:120503".parse().expect("id");
        let from = NaiveDate::from_ymd_opt(2026, 9, 1).unwrap();
        let to = NaiveDate::from_ymd_opt(2027, 1, 1).unwrap();

        let (bars, stats) = feed
            .fetch_nav_history_report(&id, from, to)
            .await
            .expect("history fetch");
        assert_eq!(
            history_hits.load(Ordering::SeqCst),
            2,
            "must chunk >90 days into 2 requests"
        );
        let queries = seen_queries.lock().unwrap().clone();
        assert!(queries[0].contains("mf=53"), "{queries:?}");
        assert!(queries[0].contains("tp=1"), "{queries:?}");
        assert!(queries[0].contains("frmdt=01-Sep-2026"), "{queries:?}");
        assert_eq!(stats.skipped_na_rows, 1);
        assert!(!stats.used_fallback);
        assert_eq!(bars.len(), 4);
        assert_eq!(bars[0].close.as_decimal(), dec!(101.1234));
        assert_eq!(bars[0].open, bars[0].close);
        assert_eq!(bars[0].high, bars[0].close);
        assert_eq!(bars[0].low, bars[0].close);
        assert_eq!(bars[0].volume, Decimal::ZERO);
        // Forward-appended from NAVAll.txt!
        assert_eq!(bars[3].close.as_decimal(), dec!(110.2575));
        assert!(matches!(
            stats.series_kind,
            Some(SeriesKind::NavLine { .. })
        ));

        // Verify exact 4-dp Decimal round-trip directly from Vault (SCHEMA_VERSION = 1, Bars1d).
        let vault = Vault::open(&vault_dir).expect("open vault");
        let stored = vault
            .read_bars(&id, SegmentKind::Bars1d, i64::MIN, i64::MAX)
            .expect("read vault bars");
        assert_eq!(stored.len(), 4);
        assert_eq!(stored[0].close.as_decimal(), dec!(101.1234));
        assert_eq!(stored[1].close.as_decimal(), dec!(102.5678));
        assert_eq!(stored[2].close.as_decimal(), dec!(108.9999));
        assert_eq!(stored[3].close.as_decimal(), dec!(110.2575));
        assert!(stored.iter().all(|b| b.volume == Decimal::ZERO));

        // When history endpoint fails, cached vault bars are returned with used_fallback = true.
        fail_history.store(true, Ordering::SeqCst);
        let wider_from = NaiveDate::from_ymd_opt(2026, 8, 1).unwrap();
        let (fallback_bars, fb_stats) = feed
            .fetch_nav_history_report(&id, wider_from, to)
            .await
            .expect("fallback ok");
        assert!(fb_stats.used_fallback);
        assert_eq!(fb_stats.source, "vault");
        assert_eq!(fallback_bars.len(), 4);

        // Errors are never cached: requesting a fresh scheme with no vault data returns Err.
        let missing_id: InstrumentId = "AMFI:999999".parse().expect("id");
        assert!(
            feed.fetch_nav_history_report(&missing_id, from, to)
                .await
                .is_err()
        );

        // Order refusal remains intact even with vault history present!
        let book_err =
            crate::ensure_bookable(&id, stockwise_types::Side::Buy, Qty::new(dec!(1)), &[])
                .unwrap_err();
        assert!(matches!(book_err, VenueError::Unsupported(_)));
        assert!(matches!(
            feed.fetch_book(&id, 5).await,
            Err(VenueError::Unsupported(_))
        ));

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
