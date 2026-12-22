//! Waiting paper orders and the prices they missed while no program was watching. The commands, the
//! MCP server and the desk all fill them from here.

use crate::{MarketFeed, VenueError, ensure_supported, route_venue};
use anyhow::Context;
use std::collections::BTreeMap;
use std::time::Duration;
use stockwise_engine::{EngineError, OpenOrder, PaperBackplane};
use stockwise_types::{
    Bar, Currency, ExecutionEvent, InstrumentId, MarketEvent, Position, Price, RiskLimits, Side,
    Tick,
};

const MINUTE_NS: i64 = 60 * 1_000_000_000;
const DAY_NS: i64 = 86_400 * 1_000_000_000;

/// Longest a caller waits for the prices its waiting orders missed.
const TIMEOUT: Duration = Duration::from_secs(20);

/// What waiting orders have to be shown before any newer price, from [`missed_prices`].
#[derive(Debug, Default)]
pub struct Missed {
    /// Finished bars since the orders were placed and then the current quotes, oldest first.
    events: Vec<MarketEvent>,
    /// Current price of each holding and ordered instrument.
    marks: BTreeMap<InstrumentId, Price>,
}

/// Current prices of the holdings in `currency` that `marks` lacks, which an order that adds risk
/// is judged by.
pub async fn fetch_marks(
    feed: &dyn MarketFeed,
    positions: &[Position],
    currency: Currency,
    marks: &mut BTreeMap<InstrumentId, Price>,
    notes: &mut Vec<String>,
) -> anyhow::Result<()> {
    for pos in positions.iter().filter(|p| p.currency == currency) {
        let id = &pos.instrument;
        if marks.contains_key(id) {
            continue;
        }
        // A holding the feeds cannot price is carried at cost so it does not block other orders.
        if ensure_supported(id).is_err()
            && let Some(lot) = pos.lots.last()
        {
            notes.push(format!("no quote for {id}, valuing it at cost"));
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
/// so few per request that more would hold up the caller.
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
    notes: &mut Vec<String>,
) -> Result<Vec<Bar>, VenueError> {
    let oldest_minute = now_ns - minute_history_ns(id);
    let mut bars = Vec::new();
    let mut minutes_from = since_ns;
    if since_ns < oldest_minute {
        notes.push(format!(
            "an order for {id} has waited for longer than 1-minute prices reach back; daily bars stand in for the first part"
        ));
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

/// Ask `feed` for the prices that `orders` have missed. Problems end up in `notes`; the orders they
/// concern go on waiting.
pub async fn missed_prices(
    feed: &dyn MarketFeed,
    orders: &[OpenOrder],
    positions: &[Position],
    now_ns: i64,
    notes: &mut Vec<String>,
) -> Missed {
    if orders.is_empty() {
        return Missed::default();
    }
    let fetching = fetch_missed(feed, orders, positions, now_ns, notes);
    match tokio::time::timeout(TIMEOUT, fetching).await {
        Ok(missed) => missed,
        Err(_) => {
            notes.push("the price source is slow; waiting orders were not checked".into());
            Missed::default()
        }
    }
}

async fn fetch_missed(
    feed: &dyn MarketFeed,
    orders: &[OpenOrder],
    positions: &[Position],
    now_ns: i64,
    notes: &mut Vec<String>,
) -> Missed {
    let mut since: BTreeMap<&InstrumentId, i64> = BTreeMap::new();
    for o in orders {
        let first = since.entry(&o.instrument).or_insert(o.placed_ns);
        *first = o.placed_ns.min(*first);
    }
    let mut events = Vec::new();
    let mut quotes: Vec<Tick> = Vec::new();
    for (id, since_ns) in since {
        if since_ns < now_ns {
            match bars_since(feed, id, since_ns, now_ns, notes).await {
                Ok(bars) => events.extend(bars.into_iter().map(MarketEvent::Bar)),
                Err(e) => {
                    // A later quote on its own could fill an order at a worse price than it missed.
                    notes.push(format!("could not check the waiting orders for {id}: {e}"));
                    continue;
                }
            }
        }
        match feed.fetch_quote(id).await {
            Ok(tick) => quotes.push(tick),
            Err(e) => notes.push(format!("no quote for {id}: {e}")),
        }
    }
    let mut marks: BTreeMap<_, _> = quotes
        .iter()
        .map(|t| (t.instrument.clone(), t.last))
        .collect();
    for pos in positions {
        // Without its price, orders that add risk in that currency go on waiting.
        let one = std::slice::from_ref(pos);
        if let Err(e) = fetch_marks(feed, one, pos.currency, &mut marks, notes).await {
            notes.push(format!("{e:#}"));
        }
    }
    events.sort_by_key(|e| (e.ts_ns(), e.instrument().to_string()));
    quotes.sort_by_key(|t| t.ts_ns);
    events.extend(quotes.into_iter().map(MarketEvent::Tick));
    Missed { events, marks }
}

/// Show `missed` to the waiting orders: fill those that a price has reached, and end those whose
/// day is over.
///
/// Every price since an order was placed is shown again each time. That is harmless: a price that
/// did not reach a market, limit or stop order does not reach it the second time.
// ponytail: a triggered stop-limit is stored as a limit, so a bar from before the trigger could
// fill it here. Nothing can place one; store the time last checked before something can.
pub fn show_missed(
    paper: &mut PaperBackplane,
    missed: Missed,
    limits: &RiskLimits,
    now_ns: i64,
) -> Result<Vec<ExecutionEvent>, EngineError> {
    let mut marks = missed.marks;
    let mut out = Vec::new();
    for event in &missed.events {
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

/// [`missed_prices`] and [`show_missed`] in one go. Without a connection this only adds notes.
pub async fn catch_up(
    feed: &dyn MarketFeed,
    paper: &mut PaperBackplane,
    limits: &RiskLimits,
    now_ns: i64,
    notes: &mut Vec<String>,
) -> Result<Vec<ExecutionEvent>, EngineError> {
    let (orders, positions) = (paper.open_orders()?, paper.positions()?);
    let missed = missed_prices(feed, &orders, &positions, now_ns, notes).await;
    show_missed(paper, missed, limits, now_ns)
}

/// [`PaperBackplane::on_market`], where an order of `run` never opens a short, as in a backtest,
/// and one placed by hand may.
pub fn on_price(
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
pub fn strategy_order_id(stored: &str) -> Option<&str> {
    let (time, id) = stored.strip_prefix("run-")?.split_once('-')?;
    time.bytes().all(|b| b.is_ascii_digit()).then_some(id)
}
