//! Waiting paper orders and the prices they missed while no program was watching. The commands, the
//! MCP server and the desk all fill them from here.

use crate::{MarketFeed, VenueError, ensure_supported, route_venue};
use anyhow::Context;
use std::collections::BTreeMap;
use std::time::Duration;
use stockwise_engine::{EngineError, OpenOrder, PaperBackplane, QuoteDate};
use stockwise_types::{
    Bar, Currency, ExecutionEvent, InstrumentId, MarketEvent, Position, Price, RiskLimits, Side,
    Tick,
};

const MINUTE_NS: i64 = 60 * 1_000_000_000;
const DAY_NS: i64 = 86_400 * 1_000_000_000;

/// Longest a caller waits for the prices its waiting orders missed.
const TIMEOUT: Duration = Duration::from_secs(20);

/// Warning for when [`PaperBackplane::clock_in_doubt`].
pub const CLOCK_IN_DOUBT: &str = "this computer's clock is or was wrong, so the daily loss limit \
     also counts the whole loss since you bought, until a day after the clock is right";

/// Prices for the risk checks. A holding carried at cost has no date.
#[derive(Debug, Default)]
pub struct Quotes {
    pub prices: BTreeMap<InstrumentId, Price>,
    pub dates: BTreeMap<InstrumentId, QuoteDate>,
}

impl Quotes {
    pub fn insert(&mut self, tick: &Tick, date: QuoteDate) {
        self.prices.insert(tick.instrument.clone(), tick.last);
        self.dates.insert(tick.instrument.clone(), date);
    }

    /// Tell `paper` when the prices were made and which of them are none of the market's.
    pub fn date_in(&self, paper: &mut PaperBackplane) {
        let undated = self.prices.keys().filter(|i| !self.dates.contains_key(i));
        paper.set_not_current(undated.cloned().collect());
        paper.set_quote_dates(&self.dates);
    }
}

/// A quote with its date and what its day began at, in no more requests than a plain quote needs.
pub async fn fetch_dated_quote(
    feed: &dyn MarketFeed,
    id: &InstrumentId,
    now_ns: i64,
) -> Result<(Tick, QuoteDate), VenueError> {
    // Crypto venues have no previous close, and some need a second request to say so.
    let (tick, prev) = if id.is_crypto_pair() {
        (feed.fetch_quote(id).await?, None)
    } else {
        feed.fetch_quote_with_prev_close(id).await?
    };
    let date = QuoteDate::of(&tick, prev, now_ns);
    Ok((tick, date))
}

/// What a holding cost per unit. Every lot counts, because the daily loss limit does too.
#[must_use]
pub fn average_cost(position: &Position) -> Option<Price> {
    Price::try_new(position.avg_unit_cost()?).ok()
}

/// What waiting orders have to be shown before any newer price, from [`missed_prices`].
#[derive(Debug, Default)]
pub struct Missed {
    /// Finished bars since the orders were placed and then the current quotes, oldest first.
    events: Vec<MarketEvent>,
    /// Current price of each holding and ordered instrument.
    quotes: Quotes,
}

/// Current prices of the holdings in `currency` that `quotes` lacks, which an order that adds risk
/// is judged by.
pub async fn fetch_marks(
    feed: &dyn MarketFeed,
    positions: &[Position],
    currency: Currency,
    now_ns: i64,
    quotes: &mut Quotes,
    notes: &mut Vec<String>,
) -> anyhow::Result<()> {
    for pos in positions.iter().filter(|p| p.currency == currency) {
        let id = &pos.instrument;
        if quotes.prices.contains_key(id) {
            continue;
        }
        // A holding the feeds cannot price is carried at cost so it does not block other orders.
        if ensure_supported(id).is_err()
            && let Some(cost) = average_cost(pos)
        {
            notes.push(format!("no quote for {id}, valuing it at cost"));
            quotes.prices.insert(id.clone(), cost);
            continue;
        }
        let (tick, date) = fetch_dated_quote(feed, id, now_ns)
            .await
            .with_context(|| format!("failed to fetch live mark price for open position {id}"))?;
        quotes.insert(&tick, date);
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
    let mut ticks: Vec<Tick> = Vec::new();
    let mut quotes = Quotes::default();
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
        match fetch_dated_quote(feed, id, now_ns).await {
            Ok((tick, date)) => {
                quotes.insert(&tick, date);
                ticks.push(tick);
            }
            Err(e) => notes.push(format!("no quote for {id}: {e}")),
        }
    }
    for pos in positions {
        // Without its price, orders that add risk in that currency go on waiting.
        let one = std::slice::from_ref(pos);
        if let Err(e) = fetch_marks(feed, one, pos.currency, now_ns, &mut quotes, notes).await {
            notes.push(format!("{e:#}"));
        }
    }
    events.sort_by_key(|e| (e.ts_ns(), e.instrument().to_string()));
    ticks.sort_by_key(|t| t.ts_ns);
    events.extend(ticks.into_iter().map(MarketEvent::Tick));
    Missed { events, quotes }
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
    if !missed.events.is_empty() {
        missed.quotes.date_in(paper);
    }
    let mut marks = missed.quotes.prices;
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

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use stockwise_types::{Fill, Money, Qty};

    #[test]
    fn a_holding_that_cannot_be_priced_is_carried_at_the_cost_of_all_its_lots() {
        let id: InstrumentId = "AAPL".parse().unwrap();
        let mut held = Position::new(id.clone(), Currency::USD, dec!(1));
        for (n, price) in [dec!(1000), dec!(500)].into_iter().enumerate() {
            held.apply_fill(&Fill {
                client_order_id: n.to_string(),
                venue_order_id: n.to_string(),
                instrument: id.clone(),
                side: Side::Buy,
                fill_price: Price::try_new(price).unwrap(),
                fill_qty: Qty::new(dec!(10)),
                fee: Money::zero(Currency::USD),
                ts_ns: 0,
            })
            .unwrap();
        }
        let cost = average_cost(&held).unwrap();
        assert_eq!(cost.as_decimal(), dec!(750));
        assert_eq!(held.checked_unrealized_pnl(cost).unwrap(), dec!(0));
    }
}
