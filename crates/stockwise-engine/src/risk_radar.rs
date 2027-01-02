//! Portfolio risk and concentration radar: cap-breach alerts, sector exposure, and rolling
//! benchmark beta and correlation.
//!
//! Pure, offline, deterministic: no filesystem, no network, and no clock.
//! Money values and weights use [`Decimal`]; statistical ratios (beta, correlation, risk
//! contribution) use `f64`. Currencies are always isolated (INR vs `^NSEI`, USD vs `^GSPC`).

use chrono::NaiveDate;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use stockwise_bus::hours::session_date;
use stockwise_types::{Bar, Currency, InstrumentId};

/// Label used whenever a holding has no mapped sector metadata.
pub const UNCLASSIFIED: &str = "Unclassified";

/// Default maximum single holding weight percentage.
pub const DEFAULT_MAX_SINGLE_HOLDING_PCT: Decimal = dec!(20);

/// Default maximum single sector weight percentage.
pub const DEFAULT_MAX_SECTOR_PCT: Decimal = dec!(35);

/// Default maximum top-5 holdings combined weight percentage.
pub const DEFAULT_TOP5_CONCENTRATION_PCT: Decimal = dec!(65);

/// Default rolling lookback window in daily return observations.
pub const DEFAULT_ROLLING_WINDOW_DAYS: usize = 60;

/// Minimum overlapping daily return pairs required to compute beta/correlation.
pub const MIN_OVERLAP_RETURNS: usize = 5;

/// Configurable concentration and rolling-window thresholds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskThresholds {
    /// Maximum weight percentage for any single holding (e.g. `20`).
    pub max_single_holding_pct: Decimal,
    /// Maximum weight percentage for any single sector (e.g. `35`).
    pub max_sector_pct: Decimal,
    /// Maximum combined weight percentage for the top 5 holdings (e.g. `65`).
    pub top5_concentration_pct: Decimal,
    /// Number of trailing daily return observations used for beta/correlation.
    pub rolling_window_days: usize,
}

impl Default for RiskThresholds {
    fn default() -> Self {
        Self {
            max_single_holding_pct: DEFAULT_MAX_SINGLE_HOLDING_PCT,
            max_sector_pct: DEFAULT_MAX_SECTOR_PCT,
            top5_concentration_pct: DEFAULT_TOP5_CONCENTRATION_PCT,
            rolling_window_days: DEFAULT_ROLLING_WINDOW_DAYS,
        }
    }
}

/// Sector and optional industry classification for a holding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectorInfo {
    /// Broad sector name (e.g. `"Information Technology"`).
    pub sector: String,
    /// Optional narrower industry name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub industry: Option<String>,
}

impl SectorInfo {
    /// Construct a sector mapping with an optional industry.
    #[must_use]
    pub fn new(sector: impl Into<String>, industry: Option<String>) -> Self {
        let sector = sector.into().trim().to_string();
        let industry = industry
            .map(|i| i.trim().to_string())
            .filter(|i| !i.is_empty());
        Self {
            sector: if sector.is_empty() {
                UNCLASSIFIED.to_string()
            } else {
                sector
            },
            industry,
        }
    }
}

/// Input holding passed into [`evaluate_risk`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldingInput {
    /// Display symbol (e.g. `"RELIANCE.NS"` or `"AAPL"`).
    pub symbol: String,
    /// Canonical instrument identifier.
    pub instrument: InstrumentId,
    /// Native listing currency.
    pub currency: Currency,
    /// Current mark-to-market value in `currency`.
    pub value: Decimal,
    /// Optional sector/industry classification; missing maps to [`UNCLASSIFIED`].
    pub sector: Option<SectorInfo>,
}

/// Type of concentration cap breach.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BreachKind {
    /// A single holding exceeds `max_single_holding_pct`.
    SingleHolding,
    /// A sector exceeds `max_sector_pct`.
    Sector,
    /// Top 5 holdings combined exceed `top5_concentration_pct`.
    Top5,
}

/// A detected concentration cap breach.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapBreach {
    /// Breach category.
    pub kind: BreachKind,
    /// Currency bucket in which the breach occurred.
    pub currency: Currency,
    /// Offending symbol, sector name, or `"Top 5 holdings"`.
    pub subject: String,
    /// Actual weight percentage (rounded to 2 decimal places for display).
    pub actual_pct: Decimal,
    /// Configured threshold percentage.
    pub limit_pct: Decimal,
    /// Plain-language warning sentence.
    pub message: String,
}

/// Risk breakdown for a single holding within its currency bucket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HoldingRisk {
    /// Display symbol.
    pub symbol: String,
    /// Native currency.
    pub currency: Currency,
    /// Current value in `currency`.
    pub value: Decimal,
    /// Weight as a percentage of total positive holdings in this currency.
    pub weight_pct: Decimal,
    /// Mapped sector name, or [`UNCLASSIFIED`].
    pub sector: String,
    /// Optional industry name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub industry: Option<String>,
    /// Benchmark symbol used (`^NSEI` for INR, `^GSPC` for USD).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub benchmark: Option<String>,
    /// Rolling beta against the currency benchmark.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub beta: Option<f64>,
    /// Rolling Pearson correlation against the currency benchmark.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub correlation: Option<f64>,
    /// Number of overlapping daily return pairs used.
    pub sample_days: usize,
    /// `weight_fraction * beta` (higher means larger contribution to benchmark risk).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub risk_contribution: Option<f64>,
}

/// Aggregated sector weight within one currency bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectorExposure {
    /// Sector name or [`UNCLASSIFIED`].
    pub sector: String,
    /// Total value of holdings in this sector in the bucket's currency.
    pub value: Decimal,
    /// Percentage weight within the bucket's currency.
    pub weight_pct: Decimal,
    /// Number of holdings in this sector.
    pub count: usize,
    /// Symbols belonging to this sector.
    pub symbols: Vec<String>,
    /// Whether this sector breached `max_sector_pct`.
    pub breached: bool,
}

/// Per-currency portfolio risk analysis.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CurrencyRisk {
    /// Native currency of all values in this section.
    pub currency: Currency,
    /// Total positive mark-to-market value in `currency`.
    pub total_value: Decimal,
    /// Number of positive-value holdings in `currency`.
    pub holding_count: usize,
    /// Combined weight percentage of the top 5 holdings.
    pub top5_pct: Decimal,
    /// Benchmark symbol for this currency (`^NSEI` or `^GSPC`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub benchmark: Option<String>,
    /// Value-weighted portfolio rolling beta vs `benchmark`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub portfolio_beta: Option<f64>,
    /// Value-weighted portfolio rolling correlation vs `benchmark`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub portfolio_correlation: Option<f64>,
    /// Overlapping daily return observations used for portfolio beta/correlation.
    pub sample_days: usize,
    /// Holdings sorted descending by weight.
    pub holdings: Vec<HoldingRisk>,
    /// Sectors sorted descending by weight.
    pub sectors: Vec<SectorExposure>,
    /// Concentration cap breaches detected in this currency.
    pub breaches: Vec<CapBreach>,
    /// Symbols ranked descending by `weight * beta` (at most 5).
    pub top_contributors: Vec<String>,
}

/// Complete risk radar report, strictly isolated by currency.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RiskReport {
    /// Thresholds applied to generate alerts.
    pub thresholds: RiskThresholds,
    /// Per-currency sections (never mixes currencies silently).
    pub by_currency: Vec<CurrencyRisk>,
    /// Flattened list of all cap breaches across currencies.
    pub all_breaches: Vec<CapBreach>,
}

/// Return the default benchmark symbol for a given currency.
#[must_use]
pub const fn benchmark_for_currency(currency: Currency) -> Option<&'static str> {
    match currency {
        Currency::INR => Some("^NSEI"),
        Currency::USD => Some("^GSPC"),
        _ => None,
    }
}

/// Convert vault daily [`Bar`]s into sorted, deduplicated `(session_date, close)` pairs.
#[must_use]
pub fn daily_closes_from_bars(bars: &[Bar]) -> Vec<(NaiveDate, f64)> {
    let mut by_day: BTreeMap<NaiveDate, f64> = BTreeMap::new();
    for bar in bars {
        if let Some(close) = bar.close.as_decimal().to_f64()
            && close.is_finite()
            && close > 0.0
        {
            let day = session_date(&bar.instrument, bar.open_ts_ns);
            by_day.insert(day, close);
        }
    }
    by_day.into_iter().collect()
}

/// Compute simple daily returns `(prev_date -> date)` keyed by `date`.
fn daily_returns(closes: &[(NaiveDate, f64)]) -> BTreeMap<NaiveDate, f64> {
    let mut sorted = closes.to_vec();
    sorted.sort_by_key(|(d, _)| *d);
    sorted.dedup_by_key(|(d, _)| *d);

    let mut returns = BTreeMap::new();
    for pair in sorted.windows(2) {
        let (_, prev) = pair[0];
        let (date, curr) = pair[1];
        if prev.is_finite() && prev > 0.0 && curr.is_finite() && curr > 0.0 {
            let r = (curr - prev) / prev;
            if r.is_finite() {
                returns.insert(date, r);
            }
        }
    }
    returns
}

/// Compute rolling beta, Pearson correlation, and sample count on aligned return series.
fn beta_and_correlation(
    asset: &BTreeMap<NaiveDate, f64>,
    bench: &BTreeMap<NaiveDate, f64>,
    window_days: usize,
) -> (Option<f64>, Option<f64>, usize) {
    let mut pairs: Vec<(f64, f64)> = asset
        .iter()
        .filter_map(|(day, &ra)| bench.get(day).map(|&rb| (ra, rb)))
        .collect();
    if window_days > 0 && pairs.len() > window_days {
        let start = pairs.len() - window_days;
        pairs.drain(0..start);
    }
    let n = pairs.len();
    if n < MIN_OVERLAP_RETURNS {
        return (None, None, n);
    }
    let nf = n as f64;
    let mean_a = pairs.iter().map(|(a, _)| *a).sum::<f64>() / nf;
    let mean_b = pairs.iter().map(|(_, b)| *b).sum::<f64>() / nf;
    let mut cov = 0.0;
    let mut var_a = 0.0;
    let mut var_b = 0.0;
    for (a, b) in &pairs {
        let da = *a - mean_a;
        let db = *b - mean_b;
        cov += da * db;
        var_a += da * da;
        var_b += db * db;
    }
    let beta = if var_b > 1e-18 {
        Some(cov / var_b)
    } else {
        None
    };
    let corr = if var_a > 1e-18 && var_b > 1e-18 {
        Some((cov / (var_a.sqrt() * var_b.sqrt())).clamp(-1.0, 1.0))
    } else {
        None
    };
    (beta, corr, n)
}

fn format_breach_pct(raw: Decimal, rounded: Decimal, limit: Decimal) -> String {
    if rounded <= limit {
        format!("{}%", raw.round_dp(4).normalize())
    } else {
        format!("{rounded:.2}%")
    }
}

fn round2(val: Decimal) -> Decimal {
    val.round_dp(2)
}

/// Evaluate concentration cap breaches, sector exposure, and rolling beta/correlation.
///
/// Holdings with non-positive values are excluded from long-side concentration weights so
/// percentages remain meaningful. Each currency is analyzed independently.
#[must_use]
pub fn evaluate_risk(
    holdings: &[HoldingInput],
    daily_closes: &BTreeMap<String, Vec<(NaiveDate, f64)>>,
    thresholds: RiskThresholds,
) -> RiskReport {
    let mut by_curr: BTreeMap<Currency, Vec<&HoldingInput>> = BTreeMap::new();
    for h in holdings {
        if h.value > Decimal::ZERO {
            by_curr.entry(h.currency).or_default().push(h);
        }
    }

    // Precompute return maps for benchmarks and symbols.
    let returns_cache: BTreeMap<String, BTreeMap<NaiveDate, f64>> = daily_closes
        .iter()
        .map(|(sym, closes)| (sym.clone(), daily_returns(closes)))
        .collect();

    let mut sections = Vec::with_capacity(by_curr.len());
    let mut all_breaches = Vec::new();

    for (currency, items) in by_curr {
        let total_value: Decimal = items.iter().map(|h| h.value).sum();
        if total_value <= Decimal::ZERO {
            continue;
        }
        let benchmark = benchmark_for_currency(currency);
        let bench_returns = benchmark.and_then(|b| returns_cache.get(b));

        let mut holding_risks_with_raw: Vec<(Decimal, HoldingRisk)> =
            Vec::with_capacity(items.len());
        let mut sector_map: BTreeMap<String, (Decimal, usize, BTreeSet<String>)> = BTreeMap::new();

        // For portfolio-level daily return series: (weight_f64, &returns_map)
        let mut weighted_series: Vec<(f64, &BTreeMap<NaiveDate, f64>)> = Vec::new();

        for item in &items {
            let raw_weight_pct = (item.value / total_value) * dec!(100);
            let weight_f64 = (item.value / total_value).to_f64().unwrap_or(0.0);
            let sector_name = item
                .sector
                .as_ref()
                .map_or_else(|| UNCLASSIFIED.to_string(), |s| s.sector.clone());
            let industry = item.sector.as_ref().and_then(|s| s.industry.clone());

            let entry = sector_map
                .entry(sector_name.clone())
                .or_insert_with(|| (Decimal::ZERO, 0, BTreeSet::new()));
            entry.0 += item.value;
            entry.1 += 1;
            entry.2.insert(item.symbol.clone());

            let asset_returns = returns_cache
                .get(&item.instrument.to_string())
                .or_else(|| returns_cache.get(&item.symbol))
                .or_else(|| returns_cache.get(item.instrument.symbol()));

            if let Some(ar) = asset_returns {
                weighted_series.push((weight_f64, ar));
            }

            let (beta, correlation, sample_days) = match (asset_returns, bench_returns) {
                (Some(ar), Some(br)) => {
                    beta_and_correlation(ar, br, thresholds.rolling_window_days)
                }
                _ => (None, None, 0),
            };
            let risk_contribution = beta.map(|b| weight_f64 * b);

            holding_risks_with_raw.push((
                raw_weight_pct,
                HoldingRisk {
                    symbol: item.symbol.clone(),
                    currency,
                    value: item.value,
                    weight_pct: round2(raw_weight_pct),
                    sector: sector_name,
                    industry,
                    benchmark: benchmark.map(String::from),
                    beta,
                    correlation,
                    sample_days,
                    risk_contribution,
                },
            ));
        }

        // Sort holdings descending by unrounded weight, tie-breaking alphabetically.
        holding_risks_with_raw
            .sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.symbol.cmp(&b.1.symbol)));

        let raw_top5_pct: Decimal = holding_risks_with_raw
            .iter()
            .take(5)
            .map(|(raw, _)| *raw)
            .sum();
        let top5_pct = round2(raw_top5_pct);

        // Sector breakdown (compare unrounded weight against cap before rounding for display).
        let mut sectors_with_raw: Vec<(Decimal, SectorExposure)> = sector_map
            .into_iter()
            .map(|(sector, (value, count, syms))| {
                let raw_weight_pct = (value / total_value) * dec!(100);
                let weight_pct = round2(raw_weight_pct);
                let breached = raw_weight_pct > thresholds.max_sector_pct;
                (
                    raw_weight_pct,
                    SectorExposure {
                        sector,
                        value,
                        weight_pct,
                        count,
                        symbols: syms.into_iter().collect(),
                        breached,
                    },
                )
            })
            .collect();
        sectors_with_raw.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.sector.cmp(&b.1.sector)));

        // Cap-breach alerts (evaluated on unrounded weights).
        let mut breaches = Vec::new();
        for (raw_weight_pct, h) in &holding_risks_with_raw {
            if *raw_weight_pct > thresholds.max_single_holding_pct {
                let shown = format_breach_pct(
                    *raw_weight_pct,
                    h.weight_pct,
                    thresholds.max_single_holding_pct,
                );
                breaches.push(CapBreach {
                    kind: BreachKind::SingleHolding,
                    currency,
                    subject: h.symbol.clone(),
                    actual_pct: h.weight_pct,
                    limit_pct: thresholds.max_single_holding_pct,
                    message: format!(
                        "{} is {} of {} holdings (cap {:.2}%).",
                        h.symbol, shown, currency, thresholds.max_single_holding_pct
                    ),
                });
            }
        }
        for (raw_weight_pct, s) in &sectors_with_raw {
            if s.breached {
                let shown =
                    format_breach_pct(*raw_weight_pct, s.weight_pct, thresholds.max_sector_pct);
                breaches.push(CapBreach {
                    kind: BreachKind::Sector,
                    currency,
                    subject: s.sector.clone(),
                    actual_pct: s.weight_pct,
                    limit_pct: thresholds.max_sector_pct,
                    message: format!(
                        "Sector {} is {} of {} holdings (cap {:.2}%).",
                        s.sector, shown, currency, thresholds.max_sector_pct
                    ),
                });
            }
        }
        if raw_top5_pct > thresholds.top5_concentration_pct {
            let shown =
                format_breach_pct(raw_top5_pct, top5_pct, thresholds.top5_concentration_pct);
            breaches.push(CapBreach {
                kind: BreachKind::Top5,
                currency,
                subject: "Top 5 holdings".to_string(),
                actual_pct: top5_pct,
                limit_pct: thresholds.top5_concentration_pct,
                message: format!(
                    "Top 5 holdings are {} of {} holdings (cap {:.2}%).",
                    shown, currency, thresholds.top5_concentration_pct
                ),
            });
        }

        let holding_risks: Vec<HoldingRisk> =
            holding_risks_with_raw.into_iter().map(|(_, h)| h).collect();
        let sectors: Vec<SectorExposure> = sectors_with_raw.into_iter().map(|(_, s)| s).collect();

        // Value-weighted portfolio daily returns on benchmark dates
        let (portfolio_beta, portfolio_correlation, sample_days) = if let Some(br) = bench_returns {
            let mut port_returns = BTreeMap::new();
            for day in br.keys() {
                let mut w_sum = 0.0;
                let mut wr_sum = 0.0;
                for (w, ar) in &weighted_series {
                    if let Some(&r) = ar.get(day) {
                        w_sum += *w;
                        wr_sum += *w * r;
                    }
                }
                if w_sum > 1e-12 {
                    port_returns.insert(*day, wr_sum / w_sum);
                }
            }
            beta_and_correlation(&port_returns, br, thresholds.rolling_window_days)
        } else {
            (None, None, 0)
        };

        // Top risk contributors ranked by descending weight * beta
        let mut contributors: Vec<(&str, f64)> = holding_risks
            .iter()
            .filter_map(|h| h.risk_contribution.map(|rc| (h.symbol.as_str(), rc)))
            .collect();
        contributors.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        let top_contributors = contributors
            .into_iter()
            .take(5)
            .map(|(sym, _)| sym.to_string())
            .collect();

        all_breaches.extend(breaches.iter().cloned());

        sections.push(CurrencyRisk {
            currency,
            total_value,
            holding_count: holding_risks.len(),
            top5_pct,
            benchmark: benchmark.map(String::from),
            portfolio_beta,
            portfolio_correlation,
            sample_days,
            holdings: holding_risks,
            sectors,
            breaches,
            top_contributors,
        });
    }

    RiskReport {
        thresholds,
        by_currency: sections,
        all_breaches,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(raw: &str) -> InstrumentId {
        raw.parse().unwrap()
    }

    fn series_from_returns(start: NaiveDate, returns: &[f64]) -> Vec<(NaiveDate, f64)> {
        let mut out = Vec::with_capacity(returns.len() + 1);
        let mut price = 100.0;
        out.push((start, price));
        let mut day = start;
        for &r in returns {
            day = day.succ_opt().unwrap();
            price *= 1.0 + r;
            out.push((day, price));
        }
        out
    }

    #[test]
    fn beta_and_correlation_match_exact_linear_relationship() {
        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let bench_r = vec![
            0.01, -0.02, 0.015, 0.005, -0.01, 0.02, -0.005, 0.012, -0.008, 0.003,
        ];
        // Asset A has exact beta = 2.0, corr = 1.0
        let asset_a_r: Vec<f64> = bench_r.iter().map(|r| r * 2.0).collect();
        // Asset B has exact beta = -0.5, corr = -1.0
        let asset_b_r: Vec<f64> = bench_r.iter().map(|r| r * -0.5).collect();

        let mut closes = BTreeMap::new();
        closes.insert("^NSEI".to_string(), series_from_returns(start, &bench_r));
        closes.insert(
            "HIGHBETA.NS".to_string(),
            series_from_returns(start, &asset_a_r),
        );
        closes.insert(
            "HEDGE.NS".to_string(),
            series_from_returns(start, &asset_b_r),
        );

        let holdings = vec![
            HoldingInput {
                symbol: "HIGHBETA.NS".into(),
                instrument: id("HIGHBETA.NS"),
                currency: Currency::INR,
                value: dec!(600),
                sector: Some(SectorInfo::new("Financials", Some("Banking".into()))),
            },
            HoldingInput {
                symbol: "HEDGE.NS".into(),
                instrument: id("HEDGE.NS"),
                currency: Currency::INR,
                value: dec!(400),
                sector: None,
            },
        ];

        let report = evaluate_risk(&holdings, &closes, RiskThresholds::default());
        assert_eq!(report.by_currency.len(), 1);
        let inr = &report.by_currency[0];
        assert_eq!(inr.benchmark.as_deref(), Some("^NSEI"));
        // Portfolio beta = 0.6 * 2.0 + 0.4 * (-0.5) = 1.0
        let port_beta = inr.portfolio_beta.unwrap();
        assert!((port_beta - 1.0).abs() < 1e-9, "got {port_beta}");
        let port_corr = inr.portfolio_correlation.unwrap();
        assert!((port_corr - 1.0).abs() < 1e-9, "got {port_corr}");
        assert_eq!(inr.top_contributors[0], "HIGHBETA.NS");

        let hb = inr
            .holdings
            .iter()
            .find(|h| h.symbol == "HIGHBETA.NS")
            .unwrap();
        assert!((hb.beta.unwrap() - 2.0).abs() < 1e-9);
        assert!((hb.correlation.unwrap() - 1.0).abs() < 1e-9);

        let hedge = inr
            .holdings
            .iter()
            .find(|h| h.symbol == "HEDGE.NS")
            .unwrap();
        assert!((hedge.beta.unwrap() + 0.5).abs() < 1e-9);
        assert!((hedge.correlation.unwrap() + 1.0).abs() < 1e-9);
        assert_eq!(hedge.sector, UNCLASSIFIED);
    }

    #[test]
    fn cap_breaches_and_per_currency_isolation() {
        let holdings = vec![
            HoldingInput {
                symbol: "TCS.NS".into(),
                instrument: id("TCS.NS"),
                currency: Currency::INR,
                value: dec!(400),
                sector: Some(SectorInfo::new("IT", None)),
            },
            HoldingInput {
                symbol: "INFY.NS".into(),
                instrument: id("INFY.NS"),
                currency: Currency::INR,
                value: dec!(100),
                sector: Some(SectorInfo::new("IT", None)),
            },
            HoldingInput {
                symbol: "AAPL".into(),
                instrument: id("AAPL"),
                currency: Currency::USD,
                value: dec!(100),
                sector: None,
            },
        ];

        let thresholds = RiskThresholds {
            max_single_holding_pct: dec!(20),
            max_sector_pct: dec!(35),
            top5_concentration_pct: dec!(65),
            rolling_window_days: 60,
        };

        let report = evaluate_risk(&holdings, &BTreeMap::new(), thresholds);
        assert_eq!(report.by_currency.len(), 2);

        let inr = report
            .by_currency
            .iter()
            .find(|c| c.currency == Currency::INR)
            .unwrap();
        assert_eq!(inr.benchmark.as_deref(), Some("^NSEI"));
        assert_eq!(inr.sectors.len(), 1);
        assert_eq!(inr.sectors[0].sector, "IT");
        assert_eq!(inr.sectors[0].weight_pct, dec!(100));
        assert!(inr.sectors[0].breached);
        assert!(
            inr.breaches
                .iter()
                .any(|b| b.kind == BreachKind::SingleHolding && b.subject == "TCS.NS")
        );
        assert!(
            inr.breaches
                .iter()
                .any(|b| b.kind == BreachKind::Sector && b.subject == "IT")
        );
        assert!(inr.breaches.iter().any(|b| b.kind == BreachKind::Top5));

        let usd = report
            .by_currency
            .iter()
            .find(|c| c.currency == Currency::USD)
            .unwrap();
        assert_eq!(usd.benchmark.as_deref(), Some("^GSPC"));
        assert_eq!(usd.sectors[0].sector, UNCLASSIFIED);
        assert_eq!(usd.total_value, dec!(100));
    }

    #[test]
    fn rolling_window_truncates_older_observations() {
        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        // First 5 days negatively correlated, last 6 days positively correlated.
        let bench_r = vec![
            0.01, -0.02, 0.01, -0.01, 0.02, 0.01, -0.02, 0.015, 0.005, -0.01, 0.02,
        ];
        let mut asset_r = Vec::new();
        for (i, &r) in bench_r.iter().enumerate() {
            asset_r.push(if i < 5 { -r } else { r });
        }
        let mut closes = BTreeMap::new();
        closes.insert("^GSPC".to_string(), series_from_returns(start, &bench_r));
        closes.insert("TEST".to_string(), series_from_returns(start, &asset_r));

        let holdings = vec![HoldingInput {
            symbol: "TEST".into(),
            instrument: id("TEST"),
            currency: Currency::USD,
            value: dec!(1000),
            sector: None,
        }];
        let report = evaluate_risk(
            &holdings,
            &closes,
            RiskThresholds {
                rolling_window_days: 6,
                ..RiskThresholds::default()
            },
        );
        let h = &report.by_currency[0].holdings[0];
        assert_eq!(h.sample_days, 6);
        assert!((h.beta.unwrap() - 1.0).abs() < 1e-9);
        assert!((h.correlation.unwrap() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn insufficient_overlap_returns_none_not_nan() {
        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let mut closes = BTreeMap::new();
        closes.insert(
            "^NSEI".to_string(),
            series_from_returns(start, &[0.01, 0.02, -0.01]),
        );
        closes.insert(
            "NEW.NS".to_string(),
            series_from_returns(start, &[0.02, 0.01, 0.0]),
        );
        let holdings = vec![HoldingInput {
            symbol: "NEW.NS".into(),
            instrument: id("NEW.NS"),
            currency: Currency::INR,
            value: dec!(100),
            sector: None,
        }];
        let report = evaluate_risk(&holdings, &closes, RiskThresholds::default());
        let h = &report.by_currency[0].holdings[0];
        assert_eq!(h.beta, None);
        assert_eq!(h.correlation, None);
        assert_eq!(h.sample_days, 3);
    }

    #[test]
    fn unrounded_weights_trigger_cap_breaches_even_when_rounded_matches_cap() {
        let holdings = vec![
            HoldingInput {
                symbol: "EDGE".into(),
                instrument: id("EDGE"),
                currency: Currency::USD,
                value: dec!(20004),
                sector: Some(SectorInfo::new("Tech", None)),
            },
            HoldingInput {
                symbol: "PEER".into(),
                instrument: id("PEER"),
                currency: Currency::USD,
                value: dec!(15000),
                sector: Some(SectorInfo::new("Tech", None)),
            },
            HoldingInput {
                symbol: "S3".into(),
                instrument: id("S3"),
                currency: Currency::USD,
                value: dec!(10000),
                sector: Some(SectorInfo::new("Health", None)),
            },
            HoldingInput {
                symbol: "S4".into(),
                instrument: id("S4"),
                currency: Currency::USD,
                value: dec!(10000),
                sector: Some(SectorInfo::new("Energy", None)),
            },
            HoldingInput {
                symbol: "S5".into(),
                instrument: id("S5"),
                currency: Currency::USD,
                value: dec!(10000),
                sector: Some(SectorInfo::new("Utilities", None)),
            },
            HoldingInput {
                symbol: "R1".into(),
                instrument: id("R1"),
                currency: Currency::USD,
                value: dec!(8749),
                sector: Some(SectorInfo::new("Cash", None)),
            },
            HoldingInput {
                symbol: "R2".into(),
                instrument: id("R2"),
                currency: Currency::USD,
                value: dec!(8749),
                sector: Some(SectorInfo::new("Cash", None)),
            },
            HoldingInput {
                symbol: "R3".into(),
                instrument: id("R3"),
                currency: Currency::USD,
                value: dec!(8749),
                sector: Some(SectorInfo::new("Cash", None)),
            },
            HoldingInput {
                symbol: "R4".into(),
                instrument: id("R4"),
                currency: Currency::USD,
                value: dec!(8749),
                sector: Some(SectorInfo::new("Cash", None)),
            },
        ];

        let report = evaluate_risk(&holdings, &BTreeMap::new(), RiskThresholds::default());
        let usd = &report.by_currency[0];
        // EDGE is 20.004%, Tech is 35.004%, Top 5 is 65.004% (all round to cap at 2dp).
        assert_eq!(usd.holdings[0].symbol, "EDGE");
        assert_eq!(usd.holdings[0].weight_pct, dec!(20.00));
        assert_eq!(usd.top5_pct, dec!(65.00));
        let edge_breach = usd
            .breaches
            .iter()
            .find(|b| b.kind == BreachKind::SingleHolding && b.subject == "EDGE")
            .expect("20.004% must breach 20% cap");
        assert!(edge_breach.message.contains("20.004%"), "{edge_breach:?}");

        let tech_breach = usd
            .breaches
            .iter()
            .find(|b| b.kind == BreachKind::Sector && b.subject == "Tech")
            .expect("35.004% must breach 35% sector cap");
        assert!(tech_breach.message.contains("35.004%"), "{tech_breach:?}");

        let top5_breach = usd
            .breaches
            .iter()
            .find(|b| b.kind == BreachKind::Top5)
            .expect("65.004% must breach 65% top5 cap");
        assert!(top5_breach.message.contains("65.004%"), "{top5_breach:?}");
    }

    #[test]
    fn exact_instrument_id_takes_precedence_over_bare_symbol_in_returns_cache() {
        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let bench_r = vec![0.01, -0.02, 0.015, 0.005, -0.01, 0.02];
        let full_r: Vec<f64> = bench_r.iter().map(|r| r * 2.0).collect();
        let bare_r: Vec<f64> = bench_r.iter().map(|r| r * -1.0).collect();

        let mut closes = BTreeMap::new();
        closes.insert("^NSEI".to_string(), series_from_returns(start, &bench_r));
        closes.insert("NSE:TCS".to_string(), series_from_returns(start, &full_r));
        closes.insert("TCS".to_string(), series_from_returns(start, &bare_r));

        let holdings = vec![HoldingInput {
            symbol: "TCS".into(),
            instrument: id("NSE:TCS"),
            currency: Currency::INR,
            value: dec!(1000),
            sector: None,
        }];
        let report = evaluate_risk(&holdings, &closes, RiskThresholds::default());
        let beta = report.by_currency[0].holdings[0].beta.unwrap();
        assert!((beta - 2.0).abs() < 1e-9, "expected beta 2.0, got {beta}");
    }
}
