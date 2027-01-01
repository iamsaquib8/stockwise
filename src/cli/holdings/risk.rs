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
use crate::cli::statusbar;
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
    CurrencyRisk, HoldingInput, MIN_OVERLAP_RETURNS, RiskReport, RiskThresholds, SectorInfo,
    benchmark_for_currency, daily_closes_from_bars, evaluate_risk,
};
use stockwise_types::{Currency, InstrumentId, Position};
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
/// 3. `[sectors]` table in `stockwise.toml` / `config.toml`
/// 4. Explicit `--sectors-file` CSV override
pub(crate) fn load_sectors(
    holdings_dir: Option<&Path>,
    cfg_sectors: &BTreeMap<String, String>,
    explicit_csv: Option<&Path>,
) -> Result<BTreeMap<String, SectorInfo>> {
    let mut map: BTreeMap<String, SectorInfo> = BTreeMap::new();

    if let Some(dir) = holdings_dir {
        let cache_path = dir.join(SECTOR_CACHE);
        if let Ok(Some(cached)) = read_json::<BTreeMap<String, CachedSector>>(&cache_path) {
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
fn read_sectors_csv(path: &Path) -> Result<BTreeMap<String, SectorInfo>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read sector CSV `{}`", path.display()))?;
    let mut out = BTreeMap::new();
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = trimmed.split(',').map(str::trim).collect();
        if parts.len() < 2 {
            continue;
        }
        let sym_raw = parts[0].trim_matches('"');
        let sector_raw = parts[1].trim_matches('"');
        if idx == 0 && sym_raw.eq_ignore_ascii_case("symbol") {
            continue;
        }
        let industry = parts
            .get(2)
            .map(|s| s.trim_matches('"').trim().to_string())
            .filter(|s| !s.is_empty());
        if !sym_raw.is_empty() && !sector_raw.is_empty() {
            out.insert(
                sym_raw.to_ascii_uppercase(),
                SectorInfo::new(sector_raw, industry),
            );
        }
    }
    Ok(out)
}

/// Read daily close series from the local vault (read-only; never creates a vault).
pub(crate) fn load_vault_closes(
    vault_root: &Path,
    ids: &[InstrumentId],
    currencies: &BTreeSet<Currency>,
) -> BTreeMap<String, Vec<(NaiveDate, f64)>> {
    let mut closes = BTreeMap::new();
    if !vault_root.join("catalog.db").exists() {
        return closes;
    }
    let Ok(vault) = Vault::open(vault_root) else {
        return closes;
    };

    for id in ids {
        if let Ok((bars, _)) = vault.read_undamaged(id, SegmentKind::Bars1d) {
            let series = daily_closes_from_bars(&bars);
            if !series.is_empty() {
                let key = id.symbol().to_string();
                closes.insert(key.clone(), series.clone());
                closes.insert(id.to_string(), series);
            }
        }
    }

    for &curr in currencies {
        if let Some(bench_sym) = benchmark_for_currency(curr)
            && let Ok(bench_id) = bench_sym.parse::<InstrumentId>()
            && let Ok((bars, _)) = vault.read_undamaged(&bench_id, SegmentKind::Bars1d)
        {
            let series = daily_closes_from_bars(&bars);
            if !series.is_empty() {
                closes.insert(bench_sym.to_string(), series);
            }
        }
    }

    closes
}

/// Look up sector info for an instrument using exact or bare-symbol matching.
pub(crate) fn lookup_sector(
    sectors: &BTreeMap<String, SectorInfo>,
    id: &InstrumentId,
) -> Option<SectorInfo> {
    let full = id.to_string().to_ascii_uppercase();
    let sym = id.symbol().to_ascii_uppercase();
    sectors.get(&sym).or_else(|| sectors.get(&full)).cloned()
}

/// Build a [`RiskReport`] from held values using the local vault and configured sectors.
pub(crate) fn report_from_values(
    holdings: &[(InstrumentId, Currency, Decimal)],
    cfg: &WorkspaceConfig,
    vault_root: &Path,
    holdings_dir: Option<&Path>,
) -> RiskReport {
    let sectors = load_sectors(holdings_dir, &cfg.sectors, None).unwrap_or_default();
    let ids: Vec<InstrumentId> = holdings.iter().map(|(id, _, _)| id.clone()).collect();
    let currencies: BTreeSet<Currency> = holdings.iter().map(|(_, c, _)| *c).collect();
    let closes = load_vault_closes(vault_root, &ids, &currencies);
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

/// Price each position offline using vault last close, statusbar cache, or average cost fallback.
fn value_positions(
    positions: &[Position],
    vault_closes: &BTreeMap<String, Vec<(NaiveDate, f64)>>,
) -> (Vec<(InstrumentId, Currency, Decimal)>, Vec<String>) {
    let ids: Vec<InstrumentId> = positions.iter().map(|p| p.instrument.clone()).collect();
    let cached_rows = statusbar::saved(&statusbar::cache_path(&ids));
    let mut cached_price: BTreeMap<String, Decimal> = BTreeMap::new();
    for r in cached_rows {
        if let Some(last) = r.last {
            cached_price.insert(r.id.clone(), last);
            if let Some(inst) = r.instrument() {
                cached_price.insert(inst.symbol().to_string(), last);
            }
        }
    }

    let mut valued = Vec::new();
    let mut cost_fallbacks = Vec::new();

    for pos in positions {
        let qty = pos.net_qty();
        if qty <= Decimal::ZERO {
            continue;
        }
        let currency = pos.instrument.quote_currency().unwrap_or(pos.currency);
        let sym = pos.instrument.symbol().to_string();

        let price = vault_closes
            .get(&sym)
            .or_else(|| vault_closes.get(&pos.instrument.to_string()))
            .and_then(|series| series.last())
            .and_then(|(_, close)| Decimal::from_f64_retain(*close))
            .or_else(|| cached_price.get(&pos.instrument.to_string()).copied())
            .or_else(|| cached_price.get(&sym).copied())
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
            "\nNote: valued at average cost (no vault bar or cached quote): {}\n",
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
        let sector = if h.sector.len() > 20 {
            format!("{}…", &h.sector[..19])
        } else {
            h.sector.clone()
        };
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
            .filter(|b| b.kind == stockwise_engine::risk_radar::BreachKind::SingleHolding)
            .map(|b| b.subject.as_str())
            .collect();
        let breached_sectors: BTreeSet<&str> = section
            .breaches
            .iter()
            .filter(|b| b.kind == stockwise_engine::risk_radar::BreachKind::Sector)
            .map(|b| b.subject.as_str())
            .collect();
        for h in &section.holdings {
            let breach = match (
                breached_syms.contains(h.symbol.as_str()),
                breached_sectors.contains(h.sector.as_str()),
            ) {
                (true, true) => "single+sector",
                (true, false) => "single",
                (false, true) => "sector",
                (false, false) => "",
            };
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
    let closes = load_vault_closes(&vault_root, &ids, &currencies);
    let (valued, cost_fallbacks) = value_positions(&positions, &closes);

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

    let report = evaluate_risk(&inputs, &closes, thresholds);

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
    use stockwise_types::{Bar, Price};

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
        let closes = load_vault_closes(&vault_dir, &[tcs.clone(), small.clone()], &currs);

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

        let report = evaluate_risk(&inputs, &closes, RiskThresholds::default());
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
        let _ = std::fs::remove_dir_all(&base);
    }
}
