//! `stockwise ipo`: experimental IPO analysis & post-listing anchor lock-in tracker.
//!
//! Gated behind `--features personal`. Strictly factual and educational — never emits
//! apply/avoid recommendations, price targets, or unverified GMP claims.

use crate::cli::error::bail_invalid;
use crate::cli::figures;
use crate::cli::{OutputFormat, account, csv_escape};
use anyhow::{Context, Result};
use chrono::{Local, NaiveDate};
use clap::Subcommand;
use rust_decimal::Decimal;
use std::path::{Path, PathBuf};
use stockwise_personal::ipo::{
    self, FACTUAL_DISCLAIMER, IpoAnalysis, IpoRecord, IpoStatus, IpoStore, Market,
    PeerFundamentals, PostListingEntry,
};
use stockwise_types::{Currency, InstrumentId};

/// Subcommands under `stockwise ipo`.
#[derive(Debug, Clone, Subcommand)]
pub enum IpoCommand {
    /// List upcoming, open, closed, and listed IPOs from the local store.
    #[command(after_help = "Example: stockwise ipo list --status open")]
    List {
        /// Filter by lifecycle status (`upcoming`, `open`, `closed`, `listed`).
        #[arg(long)]
        status: Option<String>,
        /// Filter by market (`nse_mainboard`, `bse_mainboard`, `nse_sme`, `bse_sme`, `us`).
        #[arg(long)]
        market: Option<String>,
        /// Flag recently listed IPOs whose 30d/90d anchor lock-in expires within this many days.
        #[arg(long)]
        avoid_lockin_days: Option<u32>,
    },
    /// Show full details for one IPO record.
    #[command(after_help = "Example: stockwise ipo show acme-2026")]
    Show {
        /// IPO identifier (as imported).
        id: String,
    },
    /// Analyze one IPO's valuation vs listed peers and objective structural facts.
    #[command(after_help = "Example: stockwise ipo analyze acme-2026 --peer TCS.NS,INFY.NS")]
    Analyze {
        /// IPO identifier (as imported).
        id: String,
        /// Comma-separated listed peer symbols to look up in StockWise's figures store.
        #[arg(long, value_delimiter = ',')]
        peer: Vec<String>,
        /// Highlight 30d/90d anchor lock-in expiries within this many days.
        #[arg(long)]
        avoid_lockin_days: Option<u32>,
    },
    /// Import IPO records from a local TOML or CSV file.
    #[command(after_help = "Example: stockwise ipo import ipos.toml")]
    Import {
        /// Path to the TOML (`[[ipos]]`) or CSV file.
        path: PathBuf,
        /// Input format (`toml` or `csv`). Inferred from file extension when omitted.
        #[arg(long)]
        format: Option<String>,
    },
}

/// Path to the persistent IPO store inside the StockWise data folder.
pub(in crate::cli) fn store_path() -> PathBuf {
    account::shared("ipos.json")
}

/// Today's local calendar date.
fn today() -> NaiveDate {
    Local::now().date_naive()
}

/// Dispatch `stockwise ipo`.
pub(super) fn run(action: &IpoCommand, format: OutputFormat) -> Result<()> {
    let path = store_path();
    let day = today();
    match action {
        IpoCommand::List {
            status,
            market,
            avoid_lockin_days,
        } => {
            let status_filter = match status.as_deref() {
                None => None,
                Some(s) => match s.parse::<IpoStatus>() {
                    Ok(v) => Some(v),
                    Err(e) => bail_invalid!("{e}"),
                },
            };
            let market_filter = match market.as_deref() {
                None => None,
                Some(m) => match m.parse::<Market>() {
                    Ok(v) => Some(v),
                    Err(e) => bail_invalid!("{e}"),
                },
            };
            let store = load_store(&path)?;
            let records: Vec<&IpoRecord> = store
                .list()
                .into_iter()
                .filter(|rec| status_filter.is_none_or(|s| rec.status(day) == s))
                .filter(|rec| market_filter.is_none_or(|m| rec.market == m))
                .collect();
            emit_list(&records, day, *avoid_lockin_days, format)
        }
        IpoCommand::Show { id } => {
            let store = load_store(&path)?;
            let Some(rec) = store.get(id) else {
                bail_invalid!("IPO `{id}` not found in `{}`", path.display());
            };
            emit_show(rec, day, format)
        }
        IpoCommand::Analyze {
            id,
            peer,
            avoid_lockin_days,
        } => {
            let store = load_store(&path)?;
            let Some(rec) = store.get(id) else {
                bail_invalid!("IPO `{id}` not found in `{}`", path.display());
            };
            let peers = load_peers(rec, peer)?;
            let mut report = ipo::analyze(rec, peers, day);
            let in_guardrail_window = match (*avoid_lockin_days, &report.lockin) {
                (Some(days), Some(sched)) => sched.in_guardrail_window(days, day),
                _ => false,
            };
            if let Some(days) = *avoid_lockin_days
                && in_guardrail_window
            {
                report.facts.push(format!(
                    "Guardrail notice: an anchor lock-in expiry falls within the next {days} day(s)."
                ));
            }
            emit_analysis(&report, in_guardrail_window, format)
        }
        IpoCommand::Import {
            path: input,
            format: input_format,
        } => run_import(&path, input, input_format.as_deref(), format),
    }
}

fn load_store(path: &Path) -> Result<IpoStore> {
    Ok(IpoStore::open(path)?)
}

fn run_import(
    store_path: &Path,
    input: &Path,
    input_format: Option<&str>,
    out_format: OutputFormat,
) -> Result<()> {
    let text = std::fs::read_to_string(input)
        .with_context(|| format!("cannot read `{}`", input.display()))?;
    let detected = match input_format.map(|f| f.trim().to_ascii_lowercase()) {
        Some(f) if f == "toml" || f == "csv" => f,
        Some(other) => {
            bail_invalid!("unsupported IPO import format `{other}`: expected `toml` or `csv`")
        }
        None => match input
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("toml") => "toml".to_string(),
            Some("csv") => "csv".to_string(),
            _ => bail_invalid!(
                "cannot infer format for `{}`; pass `--format toml` or `--format csv`",
                input.display()
            ),
        },
    };
    let records = match detected.as_str() {
        "toml" => ipo::parse_toml(&text),
        _ => ipo::parse_csv(&text),
    };
    let records = match records {
        Ok(r) => r,
        Err(e) => bail_invalid!("{e}"),
    };
    let count = records.len();
    // Serialize concurrent `ipo import` runs from before loading through the atomic rename.
    let _lock = lock_store(store_path)?;
    let mut store = load_store(store_path)?;
    let (added, updated) = match store.upsert_many(records) {
        Ok(counts) => counts,
        Err(e) => bail_invalid!("{e}"),
    };
    store.save(store_path)?;
    drop(_lock);

    match out_format {
        OutputFormat::Json => {
            let payload = serde_json::json!({
                "source": input.display().to_string(),
                "format": detected,
                "imported": count,
                "added": added,
                "updated": updated,
                "disclaimer": FACTUAL_DISCLAIMER,
            });
            println!("{}", serde_json::to_string_pretty(&payload)?);
        }
        OutputFormat::Csv => {
            println!("imported,added,updated,format");
            println!("{count},{added},{updated},{detected}");
        }
        OutputFormat::Human => {
            println!(
                "Imported {count} IPO record(s) from {} ({added} added, {updated} updated).",
                input.display()
            );
            println!("Saved to {}.", store_path.display());
            println!("{FACTUAL_DISCLAIMER}");
        }
    }
    Ok(())
}

/// Load peer fundamentals from StockWise's `figures.json` store.
///
/// Priority: explicit `--peer` flags, then `record.peers`, then shares in the same `sector` / `industry`.
fn load_peers(rec: &IpoRecord, cli_peers: &[String]) -> Result<Vec<PeerFundamentals>> {
    let own = figures::Own::load_all()?;
    let shares = own.shares();
    if shares.is_empty() {
        return Ok(Vec::new());
    }

    let wanted: Vec<String> = if !cli_peers.is_empty() {
        cli_peers
            .iter()
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        rec.peers
            .iter()
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty())
            .collect()
    };

    let ipo_sym = rec.symbol.as_deref().map(str::to_ascii_uppercase);
    let mut out = Vec::new();
    for (id, share) in shares {
        // Inspect the latest entry first; if it is marked `fund`, skip the share rather than
        // falling back to older company figures.
        let Some(latest) = share.entries.last().filter(|e| !e.fund) else {
            continue;
        };
        if let Some(self_sym) = ipo_sym.as_deref()
            && peer_matches(id, self_sym)
        {
            continue;
        }
        let matched = if !wanted.is_empty() {
            wanted.iter().any(|w| peer_matches(id, w))
        } else if let (Some(sector), Some(ind)) = (&rec.sector, &share.industry) {
            sector.trim().eq_ignore_ascii_case(ind.trim())
        } else {
            false
        };
        if matched {
            out.push(PeerFundamentals::from_figures_map(
                id.to_string(),
                share.industry.clone(),
                &latest.figures,
            ));
        }
    }
    out.sort_by(|a, b| a.symbol.cmp(&b.symbol));
    Ok(out)
}

/// Acquire an exclusive advisory lock on `<store_path>.lock` (never deleted).
fn lock_store(store_path: &Path) -> Result<std::fs::File> {
    if let Some(parent) = store_path.parent()
        && !parent.as_os_str().is_empty()
    {
        stockwise_types::private_fs::create_dir_all(parent)
            .with_context(|| format!("cannot create `{}`", parent.display()))?;
    }
    let mut lock_os = store_path.as_os_str().to_os_string();
    lock_os.push(".lock");
    let lock_path = PathBuf::from(lock_os);
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let file = opts
        .open(&lock_path)
        .with_context(|| format!("cannot open lock file `{}`", lock_path.display()))?;
    file.lock()
        .with_context(|| format!("cannot lock `{}`", lock_path.display()))?;
    Ok(file)
}

/// Match a `figures.json` instrument id against a requested ticker without silently crossing exchanges.
fn peer_matches(id: &InstrumentId, wanted: &str) -> bool {
    let sym = id.symbol().to_ascii_uppercase();
    let full = id.to_string().to_ascii_uppercase();
    if sym == wanted || full == wanted {
        return true;
    }
    let venue = id.venue().to_ascii_uppercase();
    if let Some(base) = wanted.strip_suffix(".NS") {
        return matches!(venue.as_str(), "NSE" | "NSE_EQ") && sym == base;
    }
    if let Some(base) = wanted.strip_suffix(".BO") {
        return matches!(venue.as_str(), "BSE" | "BSE_EQ") && sym == base;
    }
    false
}

fn emit_list(
    records: &[&IpoRecord],
    day: NaiveDate,
    avoid_lockin_days: Option<u32>,
    format: OutputFormat,
) -> Result<()> {
    match format {
        OutputFormat::Json => {
            let items: Vec<serde_json::Value> = records
                .iter()
                .map(|r| {
                    let lockin = r.lockin_schedule(day);
                    let in_window = match (avoid_lockin_days, &lockin) {
                        (Some(d), Some(s)) => s.in_guardrail_window(d, day),
                        _ => false,
                    };
                    serde_json::json!({
                        "id": r.id,
                        "name": r.name,
                        "symbol": r.symbol,
                        "market": r.market,
                        "status": r.status(day),
                        "currency": r.effective_currency().code(),
                        "open_date": r.open_date,
                        "close_date": r.close_date,
                        "listing_date": r.listing_date,
                        "price_band_low": r.price_band_low,
                        "price_band_high": r.price_band_high,
                        "lot_size": r.lot_size,
                        "min_retail_investment": r.min_retail_investment(),
                        "min_hni_investment": r.min_hni_investment(),
                        "total_issue_size": r.total_issue_size,
                        "fresh_issue_pct": r.fresh_issue_pct(),
                        "ofs_pct": r.ofs_pct(),
                        "qib_subscription": r.qib_subscription,
                        "nii_subscription": r.nii_subscription,
                        "retail_subscription": r.retail_subscription,
                        "total_subscription": r.total_subscription,
                        "lockin": lockin,
                        "in_guardrail_window": in_window,
                    })
                })
                .collect();
            let payload = serde_json::json!({
                "ipos": items,
                "disclaimer": FACTUAL_DISCLAIMER,
            });
            println!("{}", serde_json::to_string_pretty(&payload)?);
        }
        OutputFormat::Csv => {
            println!(
                "id,name,market,status,currency,open_date,close_date,listing_date,price_band_low,price_band_high,lot_size,min_retail_investment,fresh_issue_pct,ofs_pct,qib_sub,nii_sub,retail_sub,total_sub,lockin_30d,lockin_90d,in_guardrail_window"
            );
            for r in records {
                let lockin = r.lockin_schedule(day);
                let in_window = match (avoid_lockin_days, &lockin) {
                    (Some(d), Some(s)) => s.in_guardrail_window(d, day),
                    _ => false,
                };
                println!(
                    "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
                    csv_escape(&r.id),
                    csv_escape(&r.name),
                    r.market,
                    r.status(day),
                    r.effective_currency().code(),
                    r.open_date,
                    r.close_date,
                    r.listing_date.map(|d| d.to_string()).unwrap_or_default(),
                    r.price_band_low,
                    r.price_band_high,
                    r.lot_size,
                    r.min_retail_investment()
                        .map(|v| v.to_string())
                        .unwrap_or_default(),
                    r.fresh_issue_pct()
                        .map(|v| format!("{v:.2}"))
                        .unwrap_or_default(),
                    r.ofs_pct().map(|v| format!("{v:.2}")).unwrap_or_default(),
                    r.qib_subscription
                        .map(|v| format!("{v:.2}"))
                        .unwrap_or_default(),
                    r.nii_subscription
                        .map(|v| format!("{v:.2}"))
                        .unwrap_or_default(),
                    r.retail_subscription
                        .map(|v| format!("{v:.2}"))
                        .unwrap_or_default(),
                    r.total_subscription
                        .map(|v| format!("{v:.2}"))
                        .unwrap_or_default(),
                    lockin
                        .as_ref()
                        .map(|l| l.day30_expiry.to_string())
                        .unwrap_or_default(),
                    lockin
                        .as_ref()
                        .map(|l| l.day90_expiry.to_string())
                        .unwrap_or_default(),
                    in_window,
                );
            }
        }
        OutputFormat::Human => {
            if records.is_empty() {
                println!(
                    "No IPO records found. Import a TOML or CSV file with `stockwise ipo import <path>`."
                );
                return Ok(());
            }
            println!(
                "{:<20} {:<14} {:<9} {:<10} {:<12} {:>10} {:>7} {:>7}",
                "ID", "MARKET", "STATUS", "OPEN", "BAND", "MIN LOT", "OFS%", "SUB(x)"
            );
            for r in records {
                let band = format!("{}-{}", r.price_band_low, r.price_band_high);
                let ofs = r
                    .ofs_pct()
                    .map(|v| format!("{v:.1}%"))
                    .unwrap_or_else(|| "-".into());
                let sub = r
                    .total_subscription
                    .map(|v| format!("{v:.1}x"))
                    .unwrap_or_else(|| "-".into());
                let lockin_note = r
                    .lockin_schedule(day)
                    .filter(|s| {
                        avoid_lockin_days.is_some_and(|d| s.in_guardrail_window(d, day))
                            || s.alert.is_actionable()
                    })
                    .map(|s| format!(" [{}]", s.alert.label()))
                    .unwrap_or_default();
                let min_lot = r
                    .min_retail_investment()
                    .map(|v| {
                        if r.effective_currency() == Currency::INR {
                            v.round_dp(0).to_string()
                        } else {
                            format!("{:.2}", v.round_dp(2))
                        }
                    })
                    .unwrap_or_else(|| "-".into());
                println!(
                    "{:<20} {:<14} {:<9} {:<10} {:<12} {:>10} {:>7} {:>7}{}",
                    r.id,
                    r.market,
                    r.status(day),
                    r.open_date,
                    band,
                    min_lot,
                    ofs,
                    sub,
                    lockin_note,
                );
            }
            println!("\n{FACTUAL_DISCLAIMER}");
        }
    }
    Ok(())
}

fn emit_show(rec: &IpoRecord, day: NaiveDate, format: OutputFormat) -> Result<()> {
    let lockin = rec.lockin_schedule(day);
    match format {
        OutputFormat::Json => {
            let payload = serde_json::json!({
                "ipo": rec,
                "status": rec.status(day),
                "currency": rec.effective_currency().code(),
                "min_retail_investment": rec.min_retail_investment(),
                "min_hni_investment": rec.min_hni_investment(),
                "fresh_issue_pct": rec.fresh_issue_pct(),
                "ofs_pct": rec.ofs_pct(),
                "lockin": lockin,
                "disclaimer": FACTUAL_DISCLAIMER,
            });
            println!("{}", serde_json::to_string_pretty(&payload)?);
        }
        OutputFormat::Csv => emit_list(&[rec], day, None, OutputFormat::Csv)?,
        OutputFormat::Human => {
            println!("{} ({})", rec.name, rec.id);
            println!("Market:       {}", rec.market);
            println!("Status:       {}", rec.status(day));
            if let Some(sym) = &rec.symbol {
                println!("Symbol:       {sym}");
            }
            if let Some(sector) = &rec.sector {
                println!("Sector:       {sector}");
            }
            println!(
                "Dates:        open {}  close {}  allotment {}  listing {}",
                rec.open_date,
                rec.close_date,
                rec.allotment_date
                    .map(|d| d.to_string())
                    .unwrap_or_else(|| "-".into()),
                rec.listing_date
                    .map(|d| d.to_string())
                    .unwrap_or_else(|| "-".into())
            );
            let min_retail = rec
                .min_retail_investment()
                .map(|v| format!("{} {v}", rec.effective_currency().code()))
                .unwrap_or_else(|| "-".into());
            println!(
                "Price band:   {} {} - {}  (lot: {}, min retail: {min_retail})",
                rec.effective_currency().code(),
                rec.price_band_low,
                rec.price_band_high,
                rec.lot_size,
            );
            if let Some(hni) = rec.min_hni_investment() {
                println!("Min HNI:      {} {hni}", rec.effective_currency().code());
            }
            match (
                rec.total_issue_size.filter(|t| *t > Decimal::ZERO),
                rec.fresh_issue_pct(),
                rec.ofs_pct(),
            ) {
                (Some(total), Some(fresh), Some(ofs)) => println!(
                    "Issue size:   {} {total}  (fresh {fresh:.1}% / OFS {ofs:.1}%)",
                    rec.effective_currency().code(),
                ),
                (Some(total), Some(fresh), None) => println!(
                    "Issue size:   {} {total}  (fresh {fresh:.1}%)",
                    rec.effective_currency().code(),
                ),
                (Some(total), None, Some(ofs)) => println!(
                    "Issue size:   {} {total}  (OFS {ofs:.1}%)",
                    rec.effective_currency().code(),
                ),
                (Some(total), None, None) => {
                    println!("Issue size:   {} {total}", rec.effective_currency().code(),)
                }
                (None, Some(fresh), Some(ofs)) => {
                    println!("Issue split:  fresh {fresh:.1}% / OFS {ofs:.1}%");
                }
                (None, Some(fresh), None) => {
                    println!("Issue split:  fresh {fresh:.1}%");
                }
                (None, None, Some(ofs)) => {
                    println!("Issue split:  OFS {ofs:.1}%");
                }
                (None, None, None) => {}
            }
            if rec.qib_subscription.is_some()
                || rec.nii_subscription.is_some()
                || rec.retail_subscription.is_some()
                || rec.total_subscription.is_some()
            {
                let fmt_sub =
                    |v: Option<f64>| v.map(|x| format!("{x:.2}x")).unwrap_or_else(|| "-".into());
                println!(
                    "Subscription: QIB {}  NII {}  Retail {}  Total {}",
                    fmt_sub(rec.qib_subscription),
                    fmt_sub(rec.nii_subscription),
                    fmt_sub(rec.retail_subscription),
                    fmt_sub(rec.total_subscription),
                );
            }
            if let Some(sched) = lockin {
                let basis = if sched.allotment_date_estimated {
                    " [estimated from listing date]"
                } else {
                    ""
                };
                println!(
                    "Anchor lock-in: 30d {} ({}d)  90d {} ({}d)  [{}]{basis}",
                    sched.day30_expiry,
                    sched.day30_days_remaining,
                    sched.day90_expiry,
                    sched.day90_days_remaining,
                    sched.alert.label(),
                );
            }
            if let Some(notes) = &rec.notes {
                println!("Notes:        {notes}");
            }
            println!("\n{FACTUAL_DISCLAIMER}");
        }
    }
    Ok(())
}

fn emit_analysis(
    report: &IpoAnalysis,
    in_guardrail_window: bool,
    format: OutputFormat,
) -> Result<()> {
    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(report)?);
        }
        OutputFormat::Csv => {
            println!(
                "id,name,market,band_low_pe,band_high_pe,band_low_pb,band_high_pb,peer_count,peer_median_pe,pe_premium_pct_high,fresh_issue_pct,ofs_pct,in_guardrail_window"
            );
            let cmp = report.peer_comparison.as_ref();
            println!(
                "{},{},{},{},{},{},{},{},{},{},{},{},{}",
                csv_escape(&report.id),
                csv_escape(&report.name),
                report.market,
                report
                    .valuation
                    .low
                    .pe
                    .map(|v| format!("{v:.2}"))
                    .unwrap_or_default(),
                report
                    .valuation
                    .high
                    .pe
                    .map(|v| format!("{v:.2}"))
                    .unwrap_or_default(),
                report
                    .valuation
                    .low
                    .pb
                    .map(|v| format!("{v:.2}"))
                    .unwrap_or_default(),
                report
                    .valuation
                    .high
                    .pb
                    .map(|v| format!("{v:.2}"))
                    .unwrap_or_default(),
                cmp.map(|c| c.peer_count).unwrap_or(0),
                cmp.and_then(|c| c.median_pe)
                    .map(|v| format!("{v:.2}"))
                    .unwrap_or_default(),
                cmp.and_then(|c| c.pe_premium_pct_high)
                    .map(|v| format!("{v:.2}"))
                    .unwrap_or_default(),
                report
                    .fresh_issue_pct
                    .map(|v| format!("{v:.2}"))
                    .unwrap_or_default(),
                report
                    .ofs_pct
                    .map(|v| format!("{v:.2}"))
                    .unwrap_or_default(),
                in_guardrail_window,
            );
        }
        OutputFormat::Human => {
            println!("{} ({}) — {}", report.name, report.id, report.market);
            let fmt_opt = |v: Option<f64>, suffix: &str| {
                v.map(|x| format!("{x:.2}{suffix}"))
                    .unwrap_or_else(|| "-".into())
            };
            println!(
                "Implied valuation (low -> high): P/E {} -> {}, P/B {} -> {}",
                fmt_opt(report.valuation.low.pe, "x"),
                fmt_opt(report.valuation.high.pe, "x"),
                fmt_opt(report.valuation.low.pb, "x"),
                fmt_opt(report.valuation.high.pb, "x"),
            );
            if let (Some(lcap), Some(hcap)) = (
                report.valuation.low.market_cap,
                report.valuation.high.market_cap,
            ) {
                println!(
                    "Implied market cap: {} {lcap} -> {hcap}",
                    report.currency.code()
                );
            }
            match (report.fresh_issue_pct, report.ofs_pct) {
                (Some(fresh), Some(ofs)) => {
                    println!("Issue split: fresh {fresh:.1}% / OFS {ofs:.1}%");
                }
                (Some(fresh), None) => println!("Issue split: fresh {fresh:.1}%"),
                (None, Some(ofs)) => println!("Issue split: OFS {ofs:.1}%"),
                (None, None) => {}
            }
            if let Some(cmp) = &report.peer_comparison {
                println!(
                    "Peer comparison ({} peer(s)): median P/E {}, median P/B {}",
                    cmp.peer_count,
                    fmt_opt(cmp.median_pe, "x"),
                    fmt_opt(cmp.median_pb, "x"),
                );
                for peer in &cmp.peers {
                    println!(
                        "  - {}  P/E {}  P/B {}  RevGr {}  EarnGr {}",
                        peer.symbol,
                        fmt_opt(peer.pe, "x"),
                        fmt_opt(peer.pb, "x"),
                        fmt_opt(peer.revenue_growth_pct, "%"),
                        fmt_opt(peer.earnings_growth_pct, "%"),
                    );
                }
            } else {
                println!("Peer comparison: no matching peers found in figures store.");
            }
            if !report.facts.is_empty() {
                println!("\nObjective facts:");
                for fact in &report.facts {
                    println!("  * {fact}");
                }
            }
            println!("\n{FACTUAL_DISCLAIMER}");
        }
    }
    Ok(())
}

/// Post-listing & anchor lock-in entries for `dashboard`.
pub(in crate::cli) fn post_listing_radar_entries() -> Vec<PostListingEntry> {
    let Ok(store) = IpoStore::open(&store_path()) else {
        return Vec::new();
    };
    let recs: Vec<IpoRecord> = store.list().into_iter().cloned().collect();
    ipo::post_listing_radar(&recs, today(), Some(15))
}

/// Short one-line lock-in alert summary for the TUI status bar.
pub(in crate::cli) fn tui_lockin_summary() -> Option<String> {
    let entries = post_listing_radar_entries();
    let active: Vec<String> = entries
        .into_iter()
        .filter_map(|e| {
            let sched = e.lockin?;
            sched.alert.is_actionable().then(|| {
                format!(
                    "{}: {}",
                    e.symbol.as_deref().unwrap_or(&e.id),
                    sched.alert.label()
                )
            })
        })
        .collect();
    if active.is_empty() {
        None
    } else {
        Some(format!("IPO lock-in: {}", active.join(", ")))
    }
}
