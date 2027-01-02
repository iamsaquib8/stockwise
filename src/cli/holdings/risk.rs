//! `stockwise holdings risk`: portfolio risk & concentration radar.
//!
//! Computes per-currency concentration cap breaches, sector/industry exposure, and rolling
//! benchmark beta/correlation against `^NSEI` (INR) and `^GSPC` (USD) using local vault daily bars.
//! Sector metadata is resolved from CSV/TOML overrides and a local cache; unmapped symbols are
//! explicitly reported as `Unclassified`.

use super::{folder, read_json};
use crate::cli::config::WorkspaceConfig;
use crate::cli::error::bail_invalid;
use crate::cli::portfolio;
use crate::cli::{OutputFormat, csv_escape};
use anyhow::{Context, Result};
use chrono::NaiveDate;
use clap::Args;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use stockwise_engine::risk_radar::{
    BreachKind, CurrencyRisk, HoldingInput, MIN_OVERLAP_RETURNS, RiskReport, RiskThresholds,
    SectorInfo, benchmark_for_currency, daily_closes_from_bars, evaluate_risk,
};
use stockwise_types::{Bar, Currency, InstrumentId, Position};
use stockwise_vault::{SegmentKind, Vault};

/// Filename for the local cached sector metadata inside the holdings settings directory.
pub(super) const SECTOR_CACHE: &str = "sector_cache.json";

/// Filename for the user's optional sector CSV override inside the holdings settings directory.
pub(super) const SECTORS_CSV: &str = "sectors.csv";

/// Arguments for `stockwise holdings risk`.
#[derive(Debug, Clone, Args)]
pub struct RiskArgs {
    /// Override maximum single holding weight percentage (e.g. `20`).
    #[arg(long, value_name = "PERCENT")]
    pub max_single: Option<Decimal>,
    /// Override maximum sector weight percentage (e.g. `35`).
    #[arg(long, value_name = "PERCENT")]
    pub max_sector: Option<Decimal>,
    /// Override maximum combined weight percentage for the top 5 holdings (e.g. `65`).
    #[arg(long, value_name = "PERCENT")]
    pub max_top5: Option<Decimal>,
    /// Rolling lookback window in daily return observations (default: 60).
    #[arg(long, value_name = "DAYS")]
    pub window: Option<usize>,
    /// Optional CSV file mapping `symbol,sector[,industry]` to override sector metadata.
    #[arg(long, value_name = "PATH")]
    pub sectors_file: Option<PathBuf>,
}

/// Persisted local sector metadata cache entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CachedSector {
    pub sector: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub industry: Option<String>,
}

/// Resolve sector metadata map from (lowest to highest priority):
/// 1. Local cache (`holdings/sector_cache.json`)
/// 2. User CSV in settings folder (`holdings/sectors.csv`)
/// 3. `[sectors]` table in `stockwise.toml` (or `config.toml` in your settings folder)
/// 4. Explicit `--sectors-file` CSV override
pub(crate) fn load_sectors(
    holdings_dir: Option<&Path>,
    cfg_sectors: &BTreeMap<String, String>,
    explicit_csv: Option<&Path>,
) -> Result<BTreeMap<String, SectorInfo>> {
    let mut map: BTreeMap<String, SectorInfo> = BTreeMap::new();

    if let Some(dir) = holdings_dir {
        let sector_cache_file = dir.join(SECTOR_CACHE);
        if let Ok(Some(cached)) = read_json::<BTreeMap<String, CachedSector>>(&sector_cache_file) {
            for (sym, entry) in cached {
                map.insert(
                    sym.trim().to_ascii_uppercase(),
                    SectorInfo::new(entry.sector, entry.industry),
                );
            }
        }
        let default_csv = dir.join(SECTORS_CSV);
        if default_csv.exists() {
            for (sym, info) in read_sectors_csv(&default_csv)? {
                map.insert(sym, info);
            }
        }
    }

    for (sym, sector) in cfg_sectors {
        map.insert(
            sym.trim().to_ascii_uppercase(),
            SectorInfo::new(sector.clone(), None),
        );
    }

    if let Some(path) = explicit_csv {
        for (sym, info) in read_sectors_csv(path)? {
            map.insert(sym, info);
        }
    }

    Ok(map)
}

/// Parse a `symbol,sector[,industry]` CSV file (header row optional).
///
/// Strips an optional UTF-8 BOM, skips blank and `#` comment lines, and delegates field parsing
/// to the RFC 4180 CSV parser in `holdings::table` so quoted commas and doubled quotes work.
fn read_sectors_csv(path: &Path) -> Result<BTreeMap<String, SectorInfo>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read sector CSV `{}`", path.display()))?;
    let body: String = text
        .trim_start_matches('\u{feff}')
        .lines()
        .filter(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty() && !trimmed.starts_with('#')
        })
        .collect::<Vec<_>>()
        .join("\n");
    if body.is_empty() {
        return Ok(BTreeMap::new());
    }
    let tables = match super::table::parse(body.as_bytes()) {
        Ok(tables) => tables,
        Err(why) => bail_invalid!("cannot parse sector CSV `{}`: {why}", path.display()),
    };
    let rows = tables.into_iter().next().unwrap_or_default();
    let mut out = BTreeMap::new();
    for (idx, row) in rows.iter().enumerate() {
        if row.cells.len() < 2 {
            continue;
        }
        let sym_raw = row.cell(0);
        let sector_raw = row.cell(1);
        if idx == 0 && sym_raw.eq_ignore_ascii_case("symbol") {
            continue;
        }
        let industry = Some(row.cell(2))
            .filter(|s| !s.is_empty())
            .map(String::from);
        if !sym_raw.is_empty() && !sector_raw.is_empty() {
            out.insert(
                sym_raw.to_ascii_uppercase(),
                SectorInfo::new(sector_raw, industry),
            );
        }
    }
    Ok(out)
}

/// Daily closes (`f64` for beta/correlation), exact latest closes (`Decimal` for valuation),
/// and any warnings about damaged vault months or unreadable series.
#[derive(Debug, Default)]
pub(crate) struct VaultData {
    pub closes: BTreeMap<String, Vec<(NaiveDate, f64)>>,
    pub last_prices: BTreeMap<String, Decimal>,
    pub warnings: Vec<String>,
}

/// Return the exact `Decimal` close of the latest session date in `bars`.
fn latest_decimal_close(bars: &[Bar]) -> Option<Decimal> {
    let mut latest: Option<(NaiveDate, Decimal)> = None;
    for bar in bars {
        let close = bar.close.as_decimal();
        if close <= Decimal::ZERO {
            continue;
        }
        let day = stockwise_bus::hours::session_date(&bar.instrument, bar.open_ts_ns);
        match latest {
            Some((prev_day, _)) if day < prev_day => {}
            _ => latest = Some((day, close)),
        }
    }
    latest.map(|(_, close)| close)
}

/// Read daily close series from the local vault (read-only; never creates a vault).
pub(crate) fn load_vault_data(
    vault_root: &Path,
    ids: &[InstrumentId],
    currencies: &BTreeSet<Currency>,
) -> VaultData {
    let mut data = VaultData::default();
    if !vault_root.join("catalog.db").exists() {
        return data;
    }
    let vault = match Vault::open(vault_root) {
        Ok(v) => v,
        Err(err) => {
            data.warnings.push(format!(
                "cannot open vault `{}`: {err}",
                vault_root.display()
            ));
            return data;
        }
    };

    let unique_ids: BTreeSet<InstrumentId> = ids.iter().cloned().collect();
    let mut symbol_counts: BTreeMap<String, usize> = BTreeMap::new();
    for id in &unique_ids {
        *symbol_counts.entry(id.symbol().to_string()).or_default() += 1;
    }

    for id in &unique_ids {
        match vault.read_undamaged(id, SegmentKind::Bars1d) {
            Ok((bars, damaged)) => {
                if !damaged.is_empty() {
                    data.warnings.push(format!(
                        "{id}: skipped {} damaged vault month(s)",
                        damaged.len()
                    ));
                }
                let series = daily_closes_from_bars(&bars);
                let unambiguous = symbol_counts.get(id.symbol()) == Some(&1);
                if !series.is_empty() {
                    if unambiguous {
                        data.closes.insert(id.symbol().to_string(), series.clone());
                    }
                    data.closes.insert(id.to_string(), series);
                }
                if let Some(close) = latest_decimal_close(&bars) {
                    data.last_prices.insert(id.to_string(), close);
                    if unambiguous {
                        data.last_prices.insert(id.symbol().to_string(), close);
                    }
                }
            }
            Err(err) => {
                data.warnings
                    .push(format!("{id}: cannot read vault daily bars: {err}"));
            }
        }
    }

    for &curr in currencies {
        if let Some(bench_sym) = benchmark_for_currency(curr)
            && let Ok(bench_id) = bench_sym.parse::<InstrumentId>()
        {
            match vault.read_undamaged(&bench_id, SegmentKind::Bars1d) {
                Ok((bars, damaged)) => {
                    if !damaged.is_empty() {
                        data.warnings.push(format!(
                            "{bench_sym}: skipped {} damaged vault month(s)",
                            damaged.len()
                        ));
                    }
                    let series = daily_closes_from_bars(&bars);
                    if !series.is_empty() {
                        data.closes.insert(bench_sym.to_string(), series);
                    }
                }
                Err(err) => {
                    data.warnings.push(format!(
                        "{bench_sym}: cannot read benchmark daily bars: {err}"
                    ));
                }
            }
        }
    }

    data
}

/// Look up sector info for an instrument, preferring exact full ID over bare symbol.
pub(crate) fn lookup_sector(
    sectors: &BTreeMap<String, SectorInfo>,
    id: &InstrumentId,
) -> Option<SectorInfo> {
    let full = id.to_string().to_ascii_uppercase();
    let sym = id.symbol().to_ascii_uppercase();
    sectors.get(&full).or_else(|| sectors.get(&sym)).cloned()
}

/// Build a [`RiskReport`] from held values using the local vault (if provided) and configured sectors.
pub(crate) fn report_from_values(
    holdings: &[(InstrumentId, Currency, Decimal)],
    cfg: &WorkspaceConfig,
    vault_root: Option<&Path>,
    holdings_dir: Option<&Path>,
) -> RiskReport {
    let sectors = load_sectors(holdings_dir, &cfg.sectors, None).unwrap_or_default();
    let ids: Vec<InstrumentId> = holdings.iter().map(|(id, _, _)| id.clone()).collect();
    let currencies: BTreeSet<Currency> = holdings.iter().map(|(_, c, _)| *c).collect();
    let closes = vault_root
        .map(|root| load_vault_data(root, &ids, &currencies).closes)
        .unwrap_or_default();
    let inputs: Vec<HoldingInput> = holdings
        .iter()
        .map(|(id, curr, value)| HoldingInput {
            symbol: id.symbol().to_string(),
            instrument: id.clone(),
            currency: *curr,
            value: *value,
            sector: lookup_sector(&sectors, id),
        })
        .collect();
    evaluate_risk(&inputs, &closes, cfg.portfolio_risk)
}

fn validate_thresholds(args: &RiskArgs, base: RiskThresholds) -> Result<RiskThresholds> {
    let check_pct = |v: Option<Decimal>, flag: &str, default: Decimal| -> Result<Decimal> {
        let val = v.unwrap_or(default);
        if val <= Decimal::ZERO || val > Decimal::ONE_HUNDRED {
            bail_invalid!("`{flag}` must be above 0 and at most 100, got {val}");
        }
        Ok(val)
    };
    let max_single_holding_pct =
        check_pct(args.max_single, "--max-single", base.max_single_holding_pct)?;
    let max_sector_pct = check_pct(args.max_sector, "--max-sector", base.max_sector_pct)?;
    let top5_concentration_pct =
        check_pct(args.max_top5, "--max-top5", base.top5_concentration_pct)?;
    let rolling_window_days = args.window.unwrap_or(base.rolling_window_days);
    if rolling_window_days < MIN_OVERLAP_RETURNS {
        bail_invalid!(
            "`--window` must be at least {MIN_OVERLAP_RETURNS}, got {rolling_window_days}"
        );
    }
    Ok(RiskThresholds {
        max_single_holding_pct,
        max_sector_pct,
        top5_concentration_pct,
        rolling_window_days,
    })
}

/// Price each position offline using exact `Decimal` vault last closes or average cost fallback.
fn value_positions(
    positions: &[Position],
    last_prices: &BTreeMap<String, Decimal>,
) -> (Vec<(InstrumentId, Currency, Decimal)>, Vec<String>) {
    let mut valued = Vec::new();
    let mut cost_fallbacks = Vec::new();

    for pos in positions {
        let qty = pos.net_qty();
        if qty <= Decimal::ZERO {
            continue;
        }
        let currency = pos.instrument.quote_currency().unwrap_or(pos.currency);
        let sym = pos.instrument.symbol().to_string();

        let price = last_prices
            .get(&pos.instrument.to_string())
            .copied()
            .or_else(|| {
                let cost = pos.checked_avg_unit_cost().ok().flatten()?;
                cost_fallbacks.push(sym.clone());
                Some(cost)
            });

        if let Some(price) = price
            && let Some(val) = qty.checked_mul(price)
            && val > Decimal::ZERO
        {
            valued.push((pos.instrument.clone(), currency, val.round_dp(2)));
        }
    }

    (valued, cost_fallbacks)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() > max_chars {
        let prefix: String = text.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{prefix}…")
    } else {
        text.to_string()
    }
}

fn bar(pct: Decimal, width: usize) -> String {
    let frac = (pct.to_f64().unwrap_or(0.0) / 100.0).clamp(0.0, 1.0);
    let filled = (frac * width as f64).round() as usize;
    let empty = width.saturating_sub(filled);
    format!("{}{}", "█".repeat(filled), "░".repeat(empty))
}

fn format_human(report: &RiskReport, cost_fallbacks: &[String]) -> String {
    if report.by_currency.is_empty() {
        return "No holdings with positive value to analyze.\n\
                Import your broker's file with `stockwise holdings import` or add `[[lots]]` in stockwise.toml."
            .to_string();
    }

    let mut out = String::new();
    for (idx, section) in report.by_currency.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&format_currency_human(section, report.thresholds));
    }

    if !cost_fallbacks.is_empty() {
        out.push_str(&format!(
            "\nNote: valued at average cost (no vault bar): {}\n",
            cost_fallbacks.join(", ")
        ));
    }
    out.push_str("Educational risk metrics computed from local data only; not financial advice.");
    out
}

fn format_currency_human(section: &CurrencyRisk, thresholds: RiskThresholds) -> String {
    let mut out = format!(
        "=== {} Portfolio Risk ({} holdings, total {:.2} {}) ===\n",
        section.currency, section.holding_count, section.total_value, section.currency
    );

    let bench_str = section.benchmark.as_deref().unwrap_or("none");
    let beta_str = section
        .portfolio_beta
        .map_or_else(|| "n/a".to_string(), |b| format!("{b:.2}"));
    let corr_str = section
        .portfolio_correlation
        .map_or_else(|| "n/a".to_string(), |c| format!("{c:.2}"));
    out.push_str(&format!(
        "Top-5: {:.2}% (cap {:.2}%) | Benchmark: {} | Beta: {} | Corr: {} (n={})\n",
        section.top5_pct,
        thresholds.top5_concentration_pct,
        bench_str,
        beta_str,
        corr_str,
        section.sample_days
    ));

    if !section.breaches.is_empty() {
        out.push_str("\nCap-Breach Alerts:\n");
        for b in &section.breaches {
            out.push_str(&format!("  [!] {}\n", b.message));
        }
    } else {
        out.push_str("\nCap-Breach Alerts: none\n");
    }

    out.push_str("\nSector Exposure:\n");
    for s in &section.sectors {
        let flag = if s.breached { " [!]" } else { "" };
        out.push_str(&format!(
            "  {:<24} {} {:>6.2}% ({:>2}){}\n",
            s.sector,
            bar(s.weight_pct, 16),
            s.weight_pct,
            s.count,
            flag
        ));
    }

    out.push_str(&format!(
        "\n{:<14} {:>8}  {:<20} {:>6} {:>6} {:>8}\n",
        "SYMBOL", "WEIGHT%", "SECTOR", "BETA", "CORR", "W*BETA"
    ));
    for h in &section.holdings {
        let b = h.beta.map_or_else(|| "n/a".into(), |v| format!("{v:.2}"));
        let c = h
            .correlation
            .map_or_else(|| "n/a".into(), |v| format!("{v:.2}"));
        let rc = h
            .risk_contribution
            .map_or_else(|| "n/a".into(), |v| format!("{v:.3}"));
        let sector = truncate_chars(&h.sector, 20);
        out.push_str(&format!(
            "{:<14} {:>7.2}%  {:<20} {:>6} {:>6} {:>8}\n",
            h.symbol, h.weight_pct, sector, b, c, rc
        ));
    }

    if !section.top_contributors.is_empty() {
        out.push_str(&format!(
            "\nTop risk contributors (weight x beta): {}\n",
            section.top_contributors.join(", ")
        ));
    }

    out
}

fn format_csv(report: &RiskReport) -> String {
    let mut out = String::from(
        "currency,symbol,value,weight_pct,sector,industry,benchmark,beta,correlation,sample_days,risk_contribution,breach",
    );
    for section in &report.by_currency {
        let breached_syms: BTreeSet<&str> = section
            .breaches
            .iter()
            .filter(|b| b.kind == BreachKind::SingleHolding)
            .map(|b| b.subject.as_str())
            .collect();
        let breached_sectors: BTreeSet<&str> = section
            .breaches
            .iter()
            .filter(|b| b.kind == BreachKind::Sector)
            .map(|b| b.subject.as_str())
            .collect();
        let has_top5_breach = section.breaches.iter().any(|b| b.kind == BreachKind::Top5);
        for (idx, h) in section.holdings.iter().enumerate() {
            let mut flags = Vec::with_capacity(3);
            if breached_syms.contains(h.symbol.as_str()) {
                flags.push("single");
            }
            if breached_sectors.contains(h.sector.as_str()) {
                flags.push("sector");
            }
            if has_top5_breach && idx < 5 {
                flags.push("top5");
            }
            let breach = flags.join("+");
            let row = [
                h.currency.to_string(),
                h.symbol.clone(),
                h.value.to_string(),
                h.weight_pct.to_string(),
                h.sector.clone(),
                h.industry.clone().unwrap_or_default(),
                h.benchmark.clone().unwrap_or_default(),
                h.beta.map_or_else(String::new, |v| format!("{v:.4}")),
                h.correlation
                    .map_or_else(String::new, |v| format!("{v:.4}")),
                h.sample_days.to_string(),
                h.risk_contribution
                    .map_or_else(String::new, |v| format!("{v:.4}")),
                breach.to_string(),
            ];
            out.push('\n');
            out.push_str(
                &row.iter()
                    .map(|c| csv_escape(c))
                    .collect::<Vec<_>>()
                    .join(","),
            );
        }
    }
    out
}

/// Execute `stockwise holdings risk`.
pub(super) fn run(args: &RiskArgs, cfg: &WorkspaceConfig, format: OutputFormat) -> Result<()> {
    let thresholds = validate_thresholds(args, cfg.portfolio_risk)?;
    let holdings_dir = folder().ok();
    let sectors = load_sectors(
        holdings_dir.as_deref(),
        &cfg.sectors,
        args.sectors_file.as_deref(),
    )?;
    let merged_cfg = super::imported_so_far(cfg)?.cfg;
    let positions = portfolio::declared_positions(&merged_cfg);
    let ids: Vec<InstrumentId> = positions.iter().map(|p| p.instrument.clone()).collect();
    let currencies: BTreeSet<Currency> = positions
        .iter()
        .map(|p| p.instrument.quote_currency().unwrap_or(p.currency))
        .collect();
    let vault_root = stockwise_vault::Vault::default_dir();
    let vault_data = load_vault_data(&vault_root, &ids, &currencies);
    for warning in &vault_data.warnings {
        eprintln!("warning: {warning}");
    }
    let (valued, cost_fallbacks) = value_positions(&positions, &vault_data.last_prices);

    let inputs: Vec<HoldingInput> = valued
        .into_iter()
        .map(|(id, currency, value)| HoldingInput {
            symbol: id.symbol().to_string(),
            sector: lookup_sector(&sectors, &id),
            instrument: id,
            currency,
            value,
        })
        .collect();

    let report = evaluate_risk(&inputs, &vault_data.closes, thresholds);

    match format {
        OutputFormat::Human => println!("{}", format_human(&report, &cost_fallbacks)),
        OutputFormat::Json => {
            let mut value = serde_json::to_value(&report)?;
            if !cost_fallbacks.is_empty()
                && let Some(obj) = value.as_object_mut()
            {
                obj.insert(
                    "cost_fallback_symbols".into(),
                    serde_json::to_value(&cost_fallbacks)?,
                );
            }
            println!("{}", serde_json::to_string_pretty(&value)?);
        }
        OutputFormat::Csv => println!("{}", format_csv(&report)),
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use stockwise_types::{Lot, Price, Qty};

    fn make_bar(id: &InstrumentId, day_offset: i64, close: Decimal) -> Bar {
        let base_ns = 1_767_225_600_000_000_000_i64; // 2026-01-01T00:00:00Z
        let open_ns = base_ns + day_offset * 86_400_000_000_000;
        let close_ns = open_ns + 21_600_000_000_000;
        let p = Price::try_new(close).unwrap();
        Bar {
            instrument: id.clone(),
            open_ts_ns: open_ns,
            close_ts_ns: close_ns,
            open: p,
            high: p,
            low: p,
            close: p,
            volume: dec!(1000),
        }
    }

    #[test]
    fn vault_bars_and_sector_csv_drive_offline_risk_report() {
        let base = std::env::temp_dir().join(format!("sw-risk-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let vault_dir = base.join("vault");
        std::fs::create_dir_all(&vault_dir).unwrap();
        let vault = Vault::open(&vault_dir).unwrap();

        let nifty: InstrumentId = "^NSEI".parse().unwrap();
        let tcs: InstrumentId = "TCS.NS".parse().unwrap();
        let small: InstrumentId = "SMALL.BO".parse().unwrap();

        let returns = [
            0.01, -0.02, 0.015, 0.005, -0.01, 0.02, -0.005, 0.012, -0.008, 0.004,
        ];
        let mut p_n = 100.0_f64;
        let mut p_t = 1000.0_f64;
        let mut bars_n = vec![make_bar(&nifty, 0, Decimal::from_f64_retain(p_n).unwrap())];
        let mut bars_t = vec![make_bar(&tcs, 0, Decimal::from_f64_retain(p_t).unwrap())];
        for (i, r) in returns.iter().enumerate() {
            p_n *= 1.0 + r;
            p_t *= 1.0 + r * 1.5;
            bars_n.push(make_bar(
                &nifty,
                (i + 1) as i64,
                Decimal::from_f64_retain(p_n).unwrap().round_dp(4),
            ));
            bars_t.push(make_bar(
                &tcs,
                (i + 1) as i64,
                Decimal::from_f64_retain(p_t).unwrap().round_dp(4),
            ));
        }
        vault
            .write_bars(&nifty, SegmentKind::Bars1d, &bars_n)
            .unwrap();
        vault
            .write_bars(&tcs, SegmentKind::Bars1d, &bars_t)
            .unwrap();

        let csv_path = base.join("sectors.csv");
        std::fs::write(&csv_path, "symbol,sector,industry\nTCS.NS,IT,Software\n").unwrap();

        let sectors = load_sectors(None, &BTreeMap::new(), Some(&csv_path)).unwrap();
        let mut currs = BTreeSet::new();
        currs.insert(Currency::INR);
        let vault_data = load_vault_data(&vault_dir, &[tcs.clone(), small.clone()], &currs);
        assert!(vault_data.warnings.is_empty(), "{:?}", vault_data.warnings);

        let inputs = vec![
            HoldingInput {
                symbol: "TCS.NS".into(),
                sector: lookup_sector(&sectors, &tcs),
                instrument: tcs,
                currency: Currency::INR,
                value: dec!(800),
            },
            HoldingInput {
                symbol: "SMALL.BO".into(),
                sector: lookup_sector(&sectors, &small),
                instrument: small,
                currency: Currency::INR,
                value: dec!(200),
            },
        ];

        let report = evaluate_risk(&inputs, &vault_data.closes, RiskThresholds::default());
        assert_eq!(report.by_currency.len(), 1);
        let inr = &report.by_currency[0];
        assert!(inr.portfolio_beta.unwrap() > 1.4);
        assert!(inr.breaches.iter().any(|b| b.subject == "TCS.NS"));
        assert!(inr.sectors.iter().any(|s| s.sector == "IT"));
        assert!(inr.sectors.iter().any(|s| s.sector == "Unclassified"));

        let csv = format_csv(&report);
        assert!(csv.contains("currency,symbol,value,weight_pct,sector"));
        assert!(csv.contains("TCS.NS"));
        assert!(csv.contains("Unclassified"));
        assert!(csv.contains("single+sector+top5"), "{csv}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn sectors_csv_handles_bom_comments_and_quoted_fields() {
        let base = std::env::temp_dir().join(format!("sw-risk-csv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let csv_path = base.join("sectors.csv");
        std::fs::write(
            &csv_path,
            "\u{feff}# User sector overrides\n\
             symbol,sector,industry\n\
             \"NSE:TCS\",\"Information Technology, Cloud\",\"\"\"Enterprise\"\" IT\"\n\
             TCS,WrongBareSector\n",
        )
        .unwrap();

        let sectors = load_sectors(None, &BTreeMap::new(), Some(&csv_path)).unwrap();
        let nse_tcs: InstrumentId = "NSE:TCS".parse().unwrap();
        let looked_up = lookup_sector(&sectors, &nse_tcs).unwrap();
        assert_eq!(looked_up.sector, "Information Technology, Cloud");
        assert_eq!(looked_up.industry.as_deref(), Some("\"Enterprise\" IT"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn human_formatting_handles_multibyte_utf8_sector_names_without_panicking() {
        let utf8_sector = "प्रौद्योगिकी और सूचना सेवाएं";
        let inputs = vec![HoldingInput {
            symbol: "TCS.NS".into(),
            instrument: "TCS.NS".parse().unwrap(),
            currency: Currency::INR,
            value: dec!(1000),
            sector: Some(SectorInfo::new(utf8_sector, None)),
        }];
        let report = evaluate_risk(&inputs, &BTreeMap::new(), RiskThresholds::default());
        let rendered = format_human(&report, &[]);
        assert!(rendered.contains("TCS.NS"), "{rendered}");
        assert!(rendered.contains('…'), "{rendered}");
    }

    #[test]
    fn exact_decimal_valuation_and_cross_venue_isolation() {
        let base = std::env::temp_dir().join(format!("sw-risk-dec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let vault_dir = base.join("vault");
        std::fs::create_dir_all(&vault_dir).unwrap();
        let vault = Vault::open(&vault_dir).unwrap();

        let nse_tcs: InstrumentId = "NSE:TCS".parse().unwrap();
        let bse_tcs: InstrumentId = "BSE:TCS".parse().unwrap();
        vault
            .write_bars(
                &nse_tcs,
                SegmentKind::Bars1d,
                &[make_bar(&nse_tcs, 0, dec!(3999.9999))],
            )
            .unwrap();
        vault
            .write_bars(
                &bse_tcs,
                SegmentKind::Bars1d,
                &[make_bar(&bse_tcs, 0, dec!(4005.1234))],
            )
            .unwrap();

        let currs = BTreeSet::from([Currency::INR]);
        let data = load_vault_data(&vault_dir, &[nse_tcs.clone(), bse_tcs.clone()], &currs);
        assert_eq!(data.last_prices.get("NSE:TCS"), Some(&dec!(3999.9999)));
        assert_eq!(data.last_prices.get("BSE:TCS"), Some(&dec!(4005.1234)));
        assert_eq!(data.last_prices.get("TCS"), None);

        let positions = vec![
            Position {
                instrument: nse_tcs.clone(),
                currency: Currency::INR,
                multiplier: Decimal::ONE,
                lots: vec![Lot {
                    qty: Qty::new(dec!(1)),
                    unit_cost: Price::try_new(dec!(1000)).unwrap(),
                    fee: Decimal::ZERO,
                    opened_ts_ns: 0,
                }],
                realized_pnl: Decimal::ZERO,
            },
            Position {
                instrument: bse_tcs.clone(),
                currency: Currency::INR,
                multiplier: Decimal::ONE,
                lots: vec![Lot {
                    qty: Qty::new(dec!(1)),
                    unit_cost: Price::try_new(dec!(1000)).unwrap(),
                    fee: Decimal::ZERO,
                    opened_ts_ns: 0,
                }],
                realized_pnl: Decimal::ZERO,
            },
        ];
        let (valued, fallbacks) = value_positions(&positions, &data.last_prices);
        assert!(fallbacks.is_empty());
        assert_eq!(valued[0].2, dec!(4000.00));
        assert_eq!(valued[1].2, dec!(4005.12));

        let _ = std::fs::remove_dir_all(&base);
    }
}
