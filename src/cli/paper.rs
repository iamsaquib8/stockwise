//! The paper account on the command line: `order buy|sell|cancel|status|positions`, and the
//! waiting orders that these commands and `run` fill.

use crate::cli::config::WorkspaceConfig;
use crate::cli::error::{bail_invalid, bail_rejected};
use crate::cli::orders::{When, open_order_lines, short_note};
use crate::cli::{OutputFormat, csv_escape, output, symbols};
use anyhow::{Context, Result};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::str::FromStr;
use stockwise_bus::{Clock, WallClock};
use stockwise_engine::{CostModel, OpenOrder, PaperBackplane, check_order_pricing};
use stockwise_types::{
    Currency, ExecutionEvent, Fill, InstrumentId, Money, OrderIntent, OrderType, Position, Price,
    Qty, RiskLimits, Side, TimeInForce,
};
use stockwise_venues::{KeylessRouter, MarketFeed, ensure_bookable, ensure_supported, waiting};

pub(super) const DEFAULT_PAPER_CASH: Decimal = dec!(100_000);

pub(super) fn db_path() -> PathBuf {
    dirs::data_local_dir()
        .map(|d| d.join("stockwise").join("paper.db"))
        .or_else(|| dirs::home_dir().map(|h| h.join(".stockwise").join("paper.db")))
        .unwrap_or_else(|| PathBuf::from(".stockwise").join("paper.db"))
}

pub(super) fn open_account(default_currency: Currency) -> Result<PaperBackplane> {
    let path = db_path();
    let mut paper = PaperBackplane::open(&path)
        .with_context(|| format!("failed to open paper ledger at {}", path.display()))?;
    if paper.cash_balances()?.is_empty() {
        paper.deposit(Money::new(DEFAULT_PAPER_CASH, default_currency))?;
    }
    Ok(paper)
}

pub(super) fn new_order_id(prefix: &str) -> String {
    format!("{prefix}-{}", WallClock::new().now_ns())
}

/// Whether an order only shrinks a position, also once the open orders on its side have filled.
/// The risk gate lets such an order through its size limit and its kill switch.
pub(super) fn only_reduces(
    paper: &PaperBackplane,
    instrument: &InstrumentId,
    side: Side,
    qty: Qty,
) -> Result<bool> {
    let Some(held) = paper.ledger().position(instrument) else {
        return Ok(false);
    };
    let working: Decimal = paper
        .open_orders()?
        .iter()
        .filter(|o| o.instrument == *instrument && o.side == side)
        .map(|o| o.qty.as_decimal())
        .sum();
    Ok(qty.as_decimal() <= held.closable_qty(side) - working)
}

/// Signed units of `id` among `positions`.
fn held_qty(positions: &[Position], id: &InstrumentId) -> Decimal {
    let held = positions.iter().find(|p| p.instrument == *id);
    held.map_or(Decimal::ZERO, Position::net_qty)
}

/// What waiting sells of `id` add up to.
fn waiting_sells(orders: &[OpenOrder], id: &InstrumentId) -> Decimal {
    let sells = orders
        .iter()
        .filter(|o| o.side == Side::Sell && o.instrument == *id);
    sells.map(|o| o.qty.as_decimal()).sum()
}

/// Value every holding in `currency` that `marks` lacks at what it cost.
pub(super) fn mark_at_cost(
    positions: &[Position],
    currency: Currency,
    marks: &mut BTreeMap<InstrumentId, Price>,
) {
    for p in positions.iter().filter(|p| p.currency == currency) {
        if let Some(cost) = waiting::average_cost(p) {
            marks.entry(p.instrument.clone()).or_insert(cost);
        }
    }
}

fn warn(notes: &[String]) {
    for note in notes {
        eprintln!("warning: {note}");
    }
}

/// [`waiting::catch_up`] for a command, telling the user on stderr what happened to earlier orders.
async fn refresh(
    feed: &dyn MarketFeed,
    paper: &mut PaperBackplane,
    limits: &RiskLimits,
) -> Result<()> {
    let mut notes = Vec::new();
    let now_ns = WallClock::new().now_ns();
    let events = waiting::catch_up(feed, paper, limits, now_ns, &mut notes).await?;
    warn(&notes);
    for event in events {
        eprintln!("note: waiting order {}", event_line(&event));
    }
    Ok(())
}

/// Execute `stockwise order buy|sell` against the paper account.
#[allow(clippy::too_many_arguments)]
pub async fn order(
    cfg: &WorkspaceConfig,
    side: Side,
    symbol_raw: &str,
    qty_raw: &str,
    limit_raw: Option<&str>,
    dry_run: bool,
    intraday: bool,
    format: OutputFormat,
) -> Result<()> {
    symbols::refuse_for_order(symbol_raw)?;
    symbols::note_listed(symbol_raw);
    let id: InstrumentId = symbol_raw
        .parse()
        .with_context(|| format!("invalid symbol `{symbol_raw}`"))?;
    ensure_supported(&id)?;
    let Some(cost_model) = CostModel::for_order(&id, intraday) else {
        bail_invalid!("--intraday applies only to Indian (NSE/BSE) symbols, got {id}");
    };
    let qty_dec = Decimal::from_str(qty_raw.trim())
        .with_context(|| format!("invalid decimal quantity `{qty_raw}`"))?;
    if qty_dec <= Decimal::ZERO {
        bail_invalid!("order quantity must be strictly positive, got {qty_dec}");
    }
    let qty = Qty::new(qty_dec);
    // Read the ledger only if there is one: a dry run must not create it.
    let path = db_path();
    let (held, reduces, selling) = if path.exists() {
        let paper = PaperBackplane::open(&path)?;
        (
            paper.positions()?,
            only_reduces(&paper, &id, side, qty)?,
            waiting_sells(&paper.open_orders()?, &id),
        )
    } else {
        (Vec::new(), false, Decimal::ZERO)
    };
    ensure_bookable(&id, side, qty, &held)?;
    let order_type = match limit_raw {
        Some(raw) => {
            let p = Decimal::from_str(raw.trim())
                .with_context(|| format!("invalid limit price `{raw}`"))?;
            OrderType::Limit {
                price: Price::try_new(p)?,
            }
        }
        None => OrderType::Market,
    };
    let feed = KeylessRouter::new()?;
    let now_ns = WallClock::new().now_ns();
    let reference_quote = async || {
        waiting::fetch_dated_quote(&feed, &id, now_ns)
            .await
            .with_context(|| format!("failed to fetch live reference price for {id}"))
    };
    if dry_run {
        // Preview uses explicit limit price if provided, otherwise fetches live reference quote.
        let preview_price = match order_type {
            OrderType::Limit { price } => price,
            _ => reference_quote().await?.0.last,
        };
        let mut preview = crate::cli::validate_order_preview(
            cfg,
            if side == Side::Buy { "buy" } else { "sell" },
            symbol_raw,
            qty_raw,
            Some(&preview_price.to_string()),
            reduces,
        )?;
        if intraday && matches!(order_type, OrderType::Limit { .. }) {
            // Whether the limit fills at once depends on the market, as for the real order.
            let last = reference_quote().await?.0.last;
            check_order_pricing(order_type, side, last, &cost_model)?;
        }
        let costs = cost_model.estimate_order(
            side,
            preview_price,
            qty,
            id.booking_currency(side, qty, &held, cfg.currency),
            matches!(order_type, OrderType::Market),
        );
        if costs.is_none() {
            bail_invalid!("cannot estimate the cost of {qty_dec} {id}: quantity out of range");
        }
        preview.costs = costs;
        crate::cli::emit_order_preview(format, &preview)?;
        let had = held_qty(&held, &id);
        if let Some(note) = short_note(When::DryRun, side, qty_dec, had, selling, &id) {
            eprintln!("{note}");
        }
        return Ok(());
    }

    // Always use a live market quote as reference_price for paper execution so an unmarketable
    // limit order cannot masquerade as market data and self-fill at its own limit price.
    let (tick, date) = reference_quote().await?;
    let reference = tick.last;
    let mut paper = open_account(cfg.currency)?;
    refresh(&feed, &mut paper, &cfg.risk).await?;
    let intent = OrderIntent::Submit {
        client_order_id: new_order_id("cli"),
        instrument: id.clone(),
        side,
        qty,
        order_type,
        tif: TimeInForce::Day,
    };
    let held = paper.positions()?;
    let selling = waiting_sells(&paper.open_orders()?, &id);
    let currency = id.booking_currency(side, qty, &held, cfg.currency);
    paper.ensure_currency_cash(Money::new(DEFAULT_PAPER_CASH, currency))?;
    let mut quotes = waiting::Quotes::default();
    quotes.insert(&tick, date);
    if only_reduces(&paper, &id, side, qty)? {
        // The risk checks do not value the other holdings for an exit, so they must not block it.
        mark_at_cost(&held, currency, &mut quotes.prices);
    } else {
        let mut notes = Vec::new();
        let fetched =
            waiting::fetch_marks(&feed, &held, currency, now_ns, &mut quotes, &mut notes).await;
        warn(&notes);
        fetched?;
    }
    quotes.date_in(&mut paper);
    let event = paper.execute_order_with_marks(
        &intent,
        reference,
        currency,
        &cost_model,
        &cfg.risk,
        &quotes.prices,
    )?;
    if paper.clock_in_doubt() {
        warn(&[waiting::CLOCK_IN_DOUBT.into()]);
    }
    emit_execution_event(format, &event, true)?;
    let when = match event {
        ExecutionEvent::Filled(_) => Some(When::Filled),
        ExecutionEvent::Accepted { .. } => Some(When::Waiting),
        _ => None,
    };
    let had = held_qty(&held, &id);
    if let Some(note) = when.and_then(|w| short_note(w, side, qty_dec, had, selling, &id)) {
        eprintln!("{note}");
    }
    if let ExecutionEvent::Rejected {
        client_order_id,
        reason,
    } = event
    {
        bail_rejected!("order {client_order_id} rejected: {reason}");
    }
    Ok(())
}

/// Execute `stockwise order cancel`.
pub async fn cancel(cfg: &WorkspaceConfig, order_id: &str, format: OutputFormat) -> Result<()> {
    let mut paper = open_account(cfg.currency)?;
    refresh(&KeylessRouter::new()?, &mut paper, &cfg.risk).await?;
    let event = paper.cancel_order(order_id)?;
    emit_execution_event(format, &event, true)?;
    if let ExecutionEvent::Rejected {
        client_order_id,
        reason,
    } = event
    {
        bail_rejected!("cancel {client_order_id} rejected: {reason}");
    }
    Ok(())
}

/// Execute `stockwise order status`.
pub async fn status(
    cfg: &WorkspaceConfig,
    order_id: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    let mut paper = open_account(cfg.currency)?;
    refresh(&KeylessRouter::new()?, &mut paper, &cfg.risk).await?;
    let fills = paper.recent_fills_filtered(order_id, 25)?;
    let mut waiting = paper.open_orders()?;
    waiting.retain(|o| order_id.is_none_or(|id| o.client_order_id == id));
    match format {
        OutputFormat::Json => {
            let rows = status_json(&fills, &waiting)?;
            println!("{}", serde_json::to_string_pretty(&rows)?);
        }
        OutputFormat::Csv => print!("{}", status_csv(&fills, &waiting)),
        OutputFormat::Human => {
            if fills.is_empty() && waiting.is_empty() {
                println!("no paper fills yet ({})", db_path().display());
            }
            for line in open_order_lines(&waiting) {
                println!("{line}");
            }
            for f in &fills {
                println!(
                    "{} {:?} {} {} @ {} (fee {} {})",
                    f.client_order_id,
                    f.side,
                    f.fill_qty.as_decimal(),
                    f.instrument,
                    f.fill_price,
                    f.fee.amount,
                    f.fee.currency.code()
                );
            }
        }
    }
    Ok(())
}

/// Kind, limit price and trigger price of an order.
fn order_terms(order_type: OrderType) -> (&'static str, Option<Price>, Option<Price>) {
    match order_type {
        OrderType::Market => ("market", None, None),
        OrderType::Limit { price } => ("limit", Some(price), None),
        OrderType::Stop { trigger } => ("stop", None, Some(trigger)),
        OrderType::StopLimit { trigger, limit } => ("stop_limit", Some(limit), Some(trigger)),
    }
}

/// `order status --json`: the fills, newest first, then the waiting orders, told apart by `status`.
fn status_json(fills: &[Fill], waiting: &[OpenOrder]) -> Result<Vec<serde_json::Value>> {
    let mut rows = Vec::new();
    for f in fills {
        let mut row = serde_json::to_value(f)?;
        row["status"] = "filled".into();
        rows.push(row);
    }
    for o in waiting {
        let (kind, limit, trigger) = order_terms(o.order_type);
        rows.push(serde_json::json!({
            "client_order_id": o.client_order_id,
            "instrument": o.instrument,
            "side": o.side,
            "qty": o.qty,
            "order_type": kind,
            "limit_price": limit,
            "trigger_price": trigger,
            "tif": o.tif,
            "placed_ns": o.placed_ns,
            "status": "waiting",
        }));
    }
    Ok(rows)
}

/// `order status --csv`. Waiting orders leave the fill columns empty.
fn status_csv(fills: &[Fill], waiting: &[OpenOrder]) -> String {
    let mut out = String::from(
        "client_order_id,venue_order_id,instrument,side,fill_price,fill_qty,fee,ts_ns,status,qty,order_type,limit_price,trigger_price,placed_ns\n",
    );
    for f in fills {
        out.push_str(&format!(
            "{},{},{},{:?},{},{},{},{},filled,,,,,\n",
            csv_escape(&f.client_order_id),
            csv_escape(&f.venue_order_id),
            csv_escape(&f.instrument.to_string()),
            f.side,
            f.fill_price,
            f.fill_qty.as_decimal(),
            f.fee.amount,
            f.ts_ns
        ));
    }
    let cell = |p: Option<Price>| p.map(|p| p.to_string()).unwrap_or_default();
    for o in waiting {
        let (kind, limit, trigger) = order_terms(o.order_type);
        out.push_str(&format!(
            "{},,{},{:?},,,,,waiting,{},{kind},{},{},{}\n",
            csv_escape(&o.client_order_id),
            csv_escape(&o.instrument.to_string()),
            o.side,
            o.qty.as_decimal(),
            cell(limit),
            cell(trigger),
            o.placed_ns
        ));
    }
    out
}

/// Execute `stockwise order positions`.
pub async fn positions(cfg: &WorkspaceConfig, format: OutputFormat) -> Result<()> {
    let mut paper = open_account(cfg.currency)?;
    refresh(&KeylessRouter::new()?, &mut paper, &cfg.risk).await?;
    let positions = paper.positions()?;
    let cash = paper.cash_balances()?;
    match format {
        OutputFormat::Json => {
            let val = output::positions_json(&cash, &positions, cfg.lots.len());
            println!("{}", serde_json::to_string_pretty(&val)?);
        }
        OutputFormat::Csv => print!("{}", output::positions_csv(&positions, &cash)),
        OutputFormat::Human => {
            println!("Paper Cash:");
            for c in &cash {
                println!("  {} {}", c.amount, c.currency.code());
            }
            println!("Paper Positions ({}):", positions.len());
            for p in &positions {
                println!(
                    "  {:<20} qty={} avg={} realized={}",
                    p.instrument,
                    p.net_qty(),
                    p.avg_unit_cost()
                        .map(|d| d.to_string())
                        .unwrap_or_else(|| "-".into()),
                    p.realized_pnl
                );
            }
            if !cfg.lots.is_empty() {
                println!("Declarative Watch Lots (config): {}", cfg.lots.len());
            }
        }
    }
    Ok(())
}

/// One execution event for people.
fn event_line(event: &ExecutionEvent) -> String {
    match event {
        ExecutionEvent::Filled(f) => format!(
            "[FILLED] {} {:?} {} {} @ {} (fee {} {})",
            f.client_order_id,
            f.side,
            f.fill_qty.as_decimal(),
            f.instrument,
            f.fill_price,
            f.fee.amount,
            f.fee.currency.code()
        ),
        ExecutionEvent::Accepted {
            client_order_id,
            venue_order_id,
        } => format!("[ACCEPTED] {client_order_id} -> {venue_order_id}"),
        ExecutionEvent::Cancelled { client_order_id } => format!("[CANCELLED] {client_order_id}"),
        ExecutionEvent::Rejected {
            client_order_id,
            reason,
        } => format!("[REJECTED] {client_order_id}: {reason}"),
    }
}

pub(super) fn emit_execution_event(
    format: OutputFormat,
    event: &ExecutionEvent,
    include_csv_header: bool,
) -> Result<()> {
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(event)?),
        OutputFormat::Csv => {
            if include_csv_header {
                println!("{}", output::EVENT_CSV_HEADER);
            }
            println!("{}", output::execution_event_csv_row(event));
        }
        OutputFormat::Human => println!("{}", event_line(event)),
    }
    Ok(())
}

/// Instruments the account needs prices for: those it holds and those with an open order.
pub(super) fn priced_instruments(paper: &PaperBackplane) -> Result<BTreeSet<InstrumentId>> {
    let held = paper.positions()?.into_iter().map(|p| p.instrument);
    let ordered = paper.open_orders()?.into_iter().map(|o| o.instrument);
    Ok(held.chain(ordered).collect())
}

#[cfg(test)]
#[path = "paper_tests.rs"]
mod tests;
