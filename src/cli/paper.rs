//! The paper account on the command line: `order buy|sell|cancel|status|positions`, and the
//! waiting orders that these commands and `run` fill.

use crate::cli::config::WorkspaceConfig;
use crate::cli::error::{bail_invalid, bail_rejected};
use crate::cli::{OutputFormat, csv_escape, output, symbols};
use anyhow::{Context, Result};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;
use stockwise_bus::{Clock, WallClock};
use stockwise_engine::{CostModel, EngineError, OpenOrder, PaperBackplane, check_order_pricing};
use stockwise_types::{
    Bar, Currency, ExecutionEvent, Fill, InstrumentId, MarketEvent, Money, OrderIntent, OrderType,
    Position, Price, Qty, RiskLimits, Side, Tick, TimeInForce,
};
use stockwise_venues::{
    KeylessRouter, MarketFeed, VenueError, ensure_bookable, ensure_supported, route_venue,
};

pub(super) const DEFAULT_PAPER_CASH: Decimal = dec!(100_000);

const MINUTE_NS: i64 = 60 * 1_000_000_000;
const DAY_NS: i64 = 86_400 * 1_000_000_000;

/// Longest a command waits for the prices its waiting orders missed.
const CATCH_UP_TIMEOUT: Duration = Duration::from_secs(20);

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

/// Value every holding in `currency` that `marks` lacks at what it cost.
pub(super) fn mark_at_cost(
    positions: &[Position],
    currency: Currency,
    marks: &mut BTreeMap<InstrumentId, Price>,
) {
    for p in positions.iter().filter(|p| p.currency == currency) {
        if let Some(lot) = p.lots.last() {
            marks.entry(p.instrument.clone()).or_insert(lot.unit_cost);
        }
    }
}

/// Current prices of the holdings in `currency`, which an order that adds risk is judged by.
async fn fetch_marks(
    feed: &dyn MarketFeed,
    positions: &[Position],
    currency: Currency,
    marks: &mut BTreeMap<InstrumentId, Price>,
) -> Result<()> {
    for pos in positions.iter().filter(|p| p.currency == currency) {
        let id = &pos.instrument;
        if marks.contains_key(id) {
            continue;
        }
        // A holding the feeds cannot price is carried at cost so it does not block other orders.
        if ensure_supported(id).is_err()
            && let Some(lot) = pos.lots.last()
        {
            eprintln!("warning: no quote for {id}, valuing it at cost");
            marks.insert(id.clone(), lot.unit_cost);
            continue;
        }
        let quote = feed
            .fetch_quote(id)
            .await
            .with_context(|| format!("failed to fetch live mark price for open position {id}"))?;
        marks.insert(id.clone(), quote.last);
    }
    Ok(())
}

/// How far back a venue's 1-minute bars are used: Yahoo keeps 29 days, and the crypto venues send
/// so few per request that more would hold up the command.
fn minute_history_ns(instrument: &InstrumentId) -> i64 {
    if route_venue(instrument) == "yahoo" {
        29 * DAY_NS
    } else {
        3 * DAY_NS
    }
}

/// Finished bars since `since_ns`: daily ones as far as minutes no longer reach, then minutes.
async fn bars_since(
    feed: &dyn MarketFeed,
    id: &InstrumentId,
    since_ns: i64,
    now_ns: i64,
) -> Result<Vec<Bar>, VenueError> {
    let oldest_minute = now_ns - minute_history_ns(id);
    let mut bars = Vec::new();
    let mut minutes_from = since_ns;
    if since_ns < oldest_minute {
        eprintln!(
            "note: an order for {id} has waited for longer than 1-minute prices reach back; daily bars stand in for the first part"
        );
        bars = feed
            .fetch_bars_between(id, "1d", since_ns, oldest_minute)
            .await?;
        minutes_from = bars
            .last()
            .map_or(oldest_minute, |b| b.close_ts_ns.max(oldest_minute) + 1);
    }
    let minutes = feed
        .fetch_bars_between(id, "1m", minutes_from, now_ns)
        .await?;
    // Yahoo stamps the minute still forming with its last trade.
    bars.extend(
        minutes
            .into_iter()
            .filter(|b| b.open_ts_ns % MINUTE_NS == 0),
    );
    bars.retain(|b| b.close_ts_ns <= now_ns);
    Ok(bars)
}

/// The prices the open orders have missed, oldest first, and the current price of each holding.
async fn missed_prices(
    feed: &dyn MarketFeed,
    orders: &[OpenOrder],
    positions: &[Position],
    now_ns: i64,
) -> (Vec<MarketEvent>, BTreeMap<InstrumentId, Price>) {
    let mut since: BTreeMap<&InstrumentId, i64> = BTreeMap::new();
    for o in orders {
        let first = since.entry(&o.instrument).or_insert(o.placed_ns);
        *first = o.placed_ns.min(*first);
    }
    let mut events = Vec::new();
    let mut quotes: Vec<Tick> = Vec::new();
    for (id, since_ns) in since {
        if since_ns < now_ns {
            match bars_since(feed, id, since_ns, now_ns).await {
                Ok(bars) => events.extend(bars.into_iter().map(MarketEvent::Bar)),
                Err(e) => {
                    // A later quote on its own could fill an order at a worse price than it missed.
                    eprintln!("warning: could not check the waiting orders for {id}: {e}");
                    continue;
                }
            }
        }
        match feed.fetch_quote(id).await {
            Ok(tick) => quotes.push(tick),
            Err(e) => eprintln!("warning: no quote for {id}: {e}"),
        }
    }
    let mut marks: BTreeMap<_, _> = quotes
        .iter()
        .map(|t| (t.instrument.clone(), t.last))
        .collect();
    for pos in positions {
        // Without its price, orders that add risk in that currency go on waiting.
        if let Err(e) = fetch_marks(feed, std::slice::from_ref(pos), pos.currency, &mut marks).await
        {
            eprintln!("warning: {e:#}");
        }
    }
    events.sort_by_key(|e| (e.ts_ns(), e.instrument().to_string()));
    quotes.sort_by_key(|t| t.ts_ns);
    events.extend(quotes.into_iter().map(MarketEvent::Tick));
    (events, marks)
}

/// [`PaperBackplane::on_market`], where an order of `run` never opens a short, as in a backtest,
/// and one typed by hand may.
pub(super) fn on_price(
    paper: &mut PaperBackplane,
    event: &MarketEvent,
    limits: &RiskLimits,
    marks: &BTreeMap<InstrumentId, Price>,
    now_ns: i64,
) -> Result<Vec<ExecutionEvent>, EngineError> {
    let by_hand = paper.open_orders()?.iter().any(|o| {
        o.side == Side::Sell
            && o.instrument == *event.instrument()
            && strategy_order_id(&o.client_order_id).is_none()
    });
    paper.set_allow_short(by_hand);
    let events = paper.on_market(event, limits, marks, now_ns);
    paper.set_allow_short(true);
    events
}

/// The id a strategy gave an order that `run` stored as `run-<time>-<id>`; `None` for others.
pub(super) fn strategy_order_id(stored: &str) -> Option<&str> {
    let (time, id) = stored.strip_prefix("run-")?.split_once('-')?;
    time.bytes().all(|b| b.is_ascii_digit()).then_some(id)
}

/// Fill the waiting orders that a price since they were placed has reached, and end those whose
/// day is over. Without a connection this only warns.
///
/// Every price since an order was placed is shown again each time. That is harmless: a price that
/// did not reach a market, limit or stop order does not reach it the second time.
// ponytail: a triggered stop-limit is stored as a limit, so a bar from before the trigger could
// fill it here. No command can place one; store the time last checked before one can.
pub(super) async fn catch_up(
    feed: &dyn MarketFeed,
    paper: &mut PaperBackplane,
    limits: &RiskLimits,
    now_ns: i64,
) -> Result<Vec<ExecutionEvent>> {
    let orders = paper.open_orders()?;
    if orders.is_empty() {
        return Ok(Vec::new());
    }
    let positions = paper.positions()?;
    let fetching = missed_prices(feed, &orders, &positions, now_ns);
    let Ok((events, mut marks)) = tokio::time::timeout(CATCH_UP_TIMEOUT, fetching).await else {
        eprintln!("warning: the price source is slow; waiting orders were not checked");
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for event in &events {
        let (acted_ns, last) = match event {
            MarketEvent::Bar(bar) => (bar.close_ts_ns, bar.close),
            MarketEvent::Tick(tick) => (now_ns.max(tick.ts_ns), tick.last),
            MarketEvent::BookSnapshot(_) => continue,
        };
        out.extend(on_price(paper, event, limits, &marks, acted_ns)?);
        marks.insert(event.instrument().clone(), last);
    }
    Ok(out)
}

/// [`catch_up`] for a command, telling the user on stderr what happened to earlier orders.
async fn refresh(
    feed: &dyn MarketFeed,
    paper: &mut PaperBackplane,
    limits: &RiskLimits,
) -> Result<()> {
    for event in catch_up(feed, paper, limits, WallClock::new().now_ns()).await? {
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
    let (held, reduces) = if path.exists() {
        let paper = PaperBackplane::open(&path)?;
        (paper.positions()?, only_reduces(&paper, &id, side, qty)?)
    } else {
        (Vec::new(), false)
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
    let reference_price = async || -> Result<Price> {
        let quote = feed
            .fetch_quote(&id)
            .await
            .with_context(|| format!("failed to fetch live reference price for {id}"))?;
        Ok(quote.last)
    };
    if dry_run {
        // Preview uses explicit limit price if provided, otherwise fetches live reference quote.
        let preview_price = match order_type {
            OrderType::Limit { price } => price,
            _ => reference_price().await?,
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
            check_order_pricing(order_type, side, reference_price().await?, &cost_model)?;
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
        return crate::cli::emit_order_preview(format, &preview);
    }

    // Always use a live market quote as reference_price for paper execution so an unmarketable
    // limit order cannot masquerade as market data and self-fill at its own limit price.
    let reference = reference_price().await?;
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
    let currency = id.booking_currency(side, qty, &held, cfg.currency);
    paper.ensure_currency_cash(Money::new(DEFAULT_PAPER_CASH, currency))?;
    let mut marks = BTreeMap::from([(id.clone(), reference)]);
    if only_reduces(&paper, &id, side, qty)? {
        // The risk checks do not value the other holdings for an exit, so they must not block it.
        mark_at_cost(&held, currency, &mut marks);
    } else {
        fetch_marks(&feed, &held, currency, &mut marks).await?;
    }
    let event = paper.execute_order_with_marks(
        &intent,
        reference,
        currency,
        &cost_model,
        &cfg.risk,
        &marks,
    )?;
    emit_execution_event(format, &event, true)?;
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

/// Waiting orders for people, one line each.
fn open_order_lines(orders: &[OpenOrder]) -> Vec<String> {
    let line = |o: &OpenOrder| {
        format!(
            "{} {:?} {} {} {} (waiting)",
            o.client_order_id,
            o.side,
            o.qty.as_decimal(),
            o.instrument,
            price_terms(o.order_type),
        )
    };
    orders.iter().map(line).collect()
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

/// `at market`, `limit 200`, `stop 180` or `stop 180 limit 179`.
pub(super) fn price_terms(order_type: OrderType) -> String {
    match order_type {
        OrderType::Market => "at market".into(),
        OrderType::Limit { price } => format!("limit {price}"),
        OrderType::Stop { trigger } => format!("stop {trigger}"),
        OrderType::StopLimit { trigger, limit } => format!("stop {trigger} limit {limit}"),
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
