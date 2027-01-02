//! `stockwise holdings tax`: experimental opt-in FIFO tax-lot & STCL/LTCG harvester.
//!
//! Built only when `--features personal` is enabled. Output is strictly educational lot math —
//! not tax filing or tax advice.

use super::{Broker, folder, saved_trades, trades};
use crate::cli::error::bail_invalid;
use crate::cli::{OutputFormat, csv_escape};
use anyhow::Result;
use chrono::NaiveDate;
use clap::Args;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::path::Path;
use stockwise_engine::PriceList;
use stockwise_personal::{FinancialYear, TaxReport, TaxRules, TaxSplit, TaxTrade, compute_report};
use stockwise_types::InstrumentId;
use stockwise_venues::{MarketFeed, YahooFeed};

/// Arguments for `stockwise holdings tax` (requires `--features personal`).
#[derive(Debug, Clone, Args)]
pub struct TaxArgs {
    /// Financial year to summarize (e.g. `2026-27`). Defaults to the current Indian FY.
    #[arg(long)]
    pub fy: Option<String>,
    /// Date to evaluate holding periods and unrealized lots against (`YYYY-MM-DD`).
    #[arg(long)]
    pub as_of: Option<String>,
    /// Default broker price list for round-trip charge previews on broker-neutral CSV trades.
    #[arg(long, value_enum)]
    pub broker: Option<Broker>,
    /// Holding days strictly above this threshold classify as long-term (default: 365).
    #[arg(long, default_value = "365")]
    pub long_term_days: i64,
    /// Annual tax-free LTCG exemption amount in INR (default: 125000).
    #[arg(long, default_value = "125000")]
    pub ltcg_exemption: Decimal,
    /// Reference STCG tax rate in percent for educational impact estimates (default: 20).
    #[arg(long, default_value = "20")]
    pub stcg_rate: Decimal,
    /// Reference LTCG tax rate in percent above exemption (default: 12.5).
    #[arg(long, default_value = "12.5")]
    pub ltcg_rate: Decimal,
    /// Skip network quote and split lookups; use last imported trade prices.
    #[arg(long)]
    pub offline: bool,
}

fn parse_date(raw: &str, flag: &str) -> Result<NaiveDate> {
    match NaiveDate::parse_from_str(raw.trim(), "%Y-%m-%d") {
        Ok(date) => Ok(date),
        Err(_) => bail_invalid!("invalid {flag} `{raw}`; expected `YYYY-MM-DD`"),
    }
}

fn load_tax_trades(dir: &Path) -> Result<(Vec<TaxTrade>, Vec<trades::Trade>)> {
    let all = saved_trades(dir)?;
    let mut tax_trades = Vec::new();
    let mut raw_trades = Vec::new();
    for (broker, list) in all {
        let price_list = broker.price_list();
        for t in list {
            tax_trades.push(TaxTrade {
                id: t.id.clone(),
                date: t.date,
                time: t.time,
                side: t.side,
                isin: t.isin.clone(),
                symbol: t.symbol.clone(),
                exchange: t.exchange.clone(),
                quantity: t.quantity,
                price: t.price,
                value: t.value,
                charges: t.charges,
                broker: price_list,
            });
            raw_trades.push(t);
        }
    }
    Ok((tax_trades, raw_trades))
}

fn last_trade_prices(raw: &[trades::Trade], cutoff: NaiveDate) -> BTreeMap<String, Decimal> {
    let mut sorted: Vec<&trades::Trade> = raw.iter().filter(|t| t.date <= cutoff).collect();
    sorted.sort_by(|a, b| (a.date, a.time, &a.id).cmp(&(b.date, b.time, &b.id)));
    let mut prices = BTreeMap::new();
    for t in sorted {
        if t.price > Decimal::ZERO {
            prices.insert(t.symbol.clone(), t.price);
        }
    }
    prices
}

fn convert_splits(raw: &trades::Splits) -> BTreeMap<String, Vec<TaxSplit>> {
    let mut out = BTreeMap::new();
    for (symbol, res) in raw {
        if let Ok(list) = res {
            let converted: Vec<TaxSplit> = list
                .iter()
                .filter_map(|s| {
                    Some(TaxSplit {
                        ex_date: trades::india(s.ex_ns),
                        ratio: s.ratio?,
                    })
                })
                .collect();
            if !converted.is_empty() {
                out.insert(symbol.clone(), converted);
            }
        }
    }
    out
}

/// Optional pre-March 31 awareness note for the dashboard (offline, never fails the page).
pub(in crate::cli) fn fy_close_note(dir: &Path, today: NaiveDate) -> Option<String> {
    let (tax_trades, raw_trades) = load_tax_trades(dir).ok()?;
    if tax_trades.is_empty() {
        return None;
    }
    let rules = TaxRules::india_listed_equity();
    let fy = FinancialYear::containing(today, rules.fy_start_month, rules.fy_start_day);
    let prices = last_trade_prices(&raw_trades, today.min(fy.end));
    let report = compute_report(
        &tax_trades,
        &BTreeMap::new(),
        &prices,
        fy,
        today,
        &rules,
        Some(PriceList::Groww),
    );
    report.alert.map(|a| a.message)
}

/// Execute `stockwise holdings tax`.
pub(super) async fn run(args: &TaxArgs, format: OutputFormat) -> Result<()> {
    let now_ns = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
    let as_of = match args.as_of.as_deref() {
        Some(raw) => parse_date(raw, "--as-of")?,
        None => trades::india(now_ns),
    };
    let rules = TaxRules {
        jurisdiction: "in-listed-equity".into(),
        long_term_days: args.long_term_days,
        ltcg_exemption: args.ltcg_exemption,
        stcg_rate: args.stcg_rate / Decimal::ONE_HUNDRED,
        ltcg_rate: args.ltcg_rate / Decimal::ONE_HUNDRED,
        fy_start_month: 4,
        fy_start_day: 1,
    };
    if let Err(err) = rules.validate() {
        bail_invalid!("{err}");
    }
    let fy = match args.fy.as_deref() {
        Some(raw) => match FinancialYear::parse(raw) {
            Ok(fy) => fy,
            Err(err) => bail_invalid!("{err}"),
        },
        None => FinancialYear::containing(as_of, rules.fy_start_month, rules.fy_start_day),
    };
    let default_broker = args.broker.and_then(Broker::price_list);

    let dir = folder()?;
    let (tax_trades, raw_trades) = load_tax_trades(&dir)?;
    let mut prices = last_trade_prices(&raw_trades, as_of.min(fy.end));
    let mut splits_map = BTreeMap::new();
    let mut extra_notes = Vec::new();

    if args.offline {
        extra_notes.push(
            "Offline mode: using last imported trade prices and skipping live split checks.".into(),
        );
    } else if !tax_trades.is_empty() {
        match YahooFeed::new() {
            Ok(feed) => {
                let raw_splits = trades::splits(&feed, &raw_trades, now_ns).await;
                let failed = raw_splits.values().filter(|v| v.is_err()).count();
                if failed > 0 {
                    extra_notes.push(format!(
                        "Could not fetch split history for {failed} symbol(s); continuing with available data."
                    ));
                }
                splits_map = convert_splits(&raw_splits);
                let mut symbols: Vec<String> =
                    raw_trades.iter().map(|t| t.symbol.clone()).collect();
                symbols.sort();
                symbols.dedup();
                let mut quote_failures = Vec::new();
                for symbol in symbols {
                    match symbol.parse::<InstrumentId>() {
                        Ok(id) => match feed.fetch_quote(&id).await {
                            Ok(quote) => {
                                prices.insert(symbol, quote.last.as_decimal());
                            }
                            Err(_) => quote_failures.push(symbol),
                        },
                        Err(_) => quote_failures.push(symbol),
                    }
                }
                if !quote_failures.is_empty() {
                    extra_notes.push(format!(
                        "Could not fetch live quote for: {} (falling back to last trade price if available).",
                        quote_failures.join(", ")
                    ));
                }
            }
            Err(err) => {
                extra_notes.push(format!(
                    "Could not reach price feed ({err}); falling back to last trade prices."
                ));
            }
        }
    }

    let mut report = compute_report(
        &tax_trades,
        &splits_map,
        &prices,
        fy,
        as_of,
        &rules,
        default_broker,
    );
    report.notes.extend(extra_notes);

    match format {
        OutputFormat::Human => println!("{}", format_human(&report)),
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        OutputFormat::Csv => {
            println!("{}", format_csv(&report));
            eprintln!("note: {}", report.disclaimer);
            for note in &report.notes {
                eprintln!("note: {note}");
            }
        }
    }
    Ok(())
}

fn format_human(r: &TaxReport) -> String {
    let mut out = String::new();
    out.push_str(&format!("Note: {}\n\n", r.disclaimer));
    if let Some(alert) = &r.alert {
        out.push_str(&format!("ALERT: {}\n\n", alert.message));
    }
    out.push_str(&format!(
        "Financial Year {} ({} to {}) — as of {}\n",
        r.fy.fy, r.fy.start, r.fy.end, r.as_of
    ));
    out.push_str(&format!(
        "  Realized STCG: ₹{}   STCL: ₹{}   Net ST: ₹{}\n",
        r.fy.realized_stcg, r.fy.realized_stcl, r.fy.net_st
    ));
    out.push_str(&format!(
        "  Realized LTCG: ₹{}   LTCL: ₹{}   Net LT: ₹{}\n",
        r.fy.realized_ltcg, r.fy.realized_ltcl, r.fy.net_lt
    ));
    out.push_str(&format!(
        "  LTCG Exemption: ₹{}   Used: ₹{}   Remaining Headroom: ₹{}\n",
        r.fy.ltcg_exemption, r.fy.ltcg_exemption_used, r.fy.ltcg_headroom
    ));
    out.push_str(&format!(
        "  Reference Tax (educational): STCG ₹{}   LTCG ₹{}\n",
        r.fy.estimated_stcg_tax, r.fy.estimated_ltcg_tax
    ));

    if !r.stcl_candidates.is_empty() {
        out.push_str("\nSTCL Harvest Candidates (ranked by harvestable loss):\n");
        for c in &r.stcl_candidates {
            out.push_str(&format!(
                "  {}  acquired {} ({}d)  qty {}  cost ₹{}  now ₹{}  loss ₹{}  est. impact ₹{}  round-trip ₹{} ({})  net ₹{}\n",
                c.symbol,
                c.acquired_date,
                c.holding_days,
                c.quantity.normalize(),
                c.unit_cost,
                c.market_price,
                c.harvestable_loss,
                c.estimated_tax_impact,
                c.round_trip_charges.total,
                c.round_trip_charges.broker,
                c.net_benefit
            ));
        }
    }

    if !r.ltcg_candidates.is_empty() {
        out.push_str("\nLTCG Exemption Headroom Candidates:\n");
        for c in &r.ltcg_candidates {
            out.push_str(&format!(
                "  {}  acquired {} ({}d)  suggest {}/{}  cost ₹{}  now ₹{}  est. gain ₹{}  est. saved ₹{}  round-trip ₹{} ({})  net ₹{}\n",
                c.symbol,
                c.acquired_date,
                c.holding_days,
                c.suggested_quantity.normalize(),
                c.available_quantity.normalize(),
                c.unit_cost,
                c.market_price,
                c.estimated_gain,
                c.estimated_tax_saved,
                c.round_trip_charges.total,
                c.round_trip_charges.broker,
                c.net_benefit
            ));
        }
    }

    if r.closed_lots.is_empty() && r.open_lots.is_empty() {
        out.push_str(
            "\nNo imported trades found. Import trades with `stockwise holdings trades` first.\n",
        );
    }

    if !r.notes.is_empty() {
        out.push_str("\nNotes:\n");
        for note in &r.notes {
            out.push_str(&format!("  - {note}\n"));
        }
    }
    out.trim_end().to_string()
}

fn format_csv(r: &TaxReport) -> String {
    let mut out = String::from(
        "kind,symbol,isin,acquired_date,sold_date,holding_days,term,quantity,unit_cost,market_or_proceeds,gain_or_loss,round_trip_charges,broker,net_benefit",
    );
    let mut push = |cells: [&str; 14]| {
        out.push('\n');
        out += &cells.map(csv_escape).join(",");
    };
    for l in &r.closed_lots {
        push([
            "closed",
            &l.symbol,
            &l.isin,
            &l.acquired_date.to_string(),
            &l.sold_date.to_string(),
            &l.holding_days.to_string(),
            l.term.short_label(),
            &l.quantity.to_string(),
            &l.cost_basis.to_string(),
            &l.proceeds.to_string(),
            &l.gain.to_string(),
            &(l.buy_charges + l.sell_charges).to_string(),
            "",
            "",
        ]);
    }
    for c in &r.stcl_candidates {
        push([
            "stcl_candidate",
            &c.symbol,
            &c.isin,
            &c.acquired_date.to_string(),
            "",
            &c.holding_days.to_string(),
            "ST",
            &c.quantity.to_string(),
            &c.unit_cost.to_string(),
            &c.market_price.to_string(),
            &(-c.harvestable_loss).to_string(),
            &c.round_trip_charges.total.to_string(),
            &c.round_trip_charges.broker,
            &c.net_benefit.to_string(),
        ]);
    }
    for c in &r.ltcg_candidates {
        push([
            "ltcg_candidate",
            &c.symbol,
            &c.isin,
            &c.acquired_date.to_string(),
            "",
            &c.holding_days.to_string(),
            "LT",
            &c.suggested_quantity.to_string(),
            &c.unit_cost.to_string(),
            &c.market_price.to_string(),
            &c.estimated_gain.to_string(),
            &c.round_trip_charges.total.to_string(),
            &c.round_trip_charges.broker,
            &c.net_benefit.to_string(),
        ]);
    }
    out
}
