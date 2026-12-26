//! Waiting paper orders and the prices they missed while no program was watching. The commands, the
//! MCP server and the desk all fill them from here.

use crate::history::odd_texts;
use crate::risk::ForWaiting;
use crate::splits::{self, Found};
use crate::{MarketFeed, OddBar, VenueError, ensure_supported, route_venue};
use anyhow::Context;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use stockwise_engine::{
    EngineError, NewPrice, OpenOrder, PaperBackplane, QuoteDate, SplitCheck, split_since,
};
use stockwise_types::{
    Bar, Currency, ExecutionEvent, InstrumentId, MarketEvent, Position, Price, SplitRatio, Tick,
};

const MINUTE_NS: i64 = 60 * 1_000_000_000;
const DAY_NS: i64 = 86_400 * 1_000_000_000;

/// Longest a caller waits for the prices its waiting orders missed, after the look for splits.
const TIMEOUT: Duration = Duration::from_secs(20);

/// Warning for when [`PaperBackplane::clock_in_doubt`].
pub const CLOCK_IN_DOUBT: &str = "this computer's clock is or was wrong, so the daily loss limit \
     also counts the whole loss since you bought, until a day after the latest day seen";

/// Why a holding has no price that counts, see [`held_with_unknown_split`].
pub const SPLIT_UNKNOWN: &str =
    "it is not known whether it was split, because the price source gave no answer";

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

/// What to say about an order that was accepted while its market is closed, `None` while it trades. The
/// order waits, because `tick` is left over from the last session.
#[must_use]
pub fn closed_note(tick: &Tick, date: &QuoteDate, now_ns: i64) -> Option<String> {
    let id = &tick.instrument;
    let made = chrono::DateTime::from_timestamp_nanos(tick.ts_ns).format("%Y-%m-%d %H:%M UTC");
    (!date.is_tradable(id, now_ns)).then(|| {
        format!(
            "the market of {id} is closed, and its last price, {}, is from {made}. The order waits for the first \
             price of the next session. It fills while `run` or the desk is open, or with the next `order` \
             command after that",
            tick.last
        )
    })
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
    /// Splits to book before anything else.
    found: Found,
}

impl Missed {
    /// Shares whose splits are known now.
    #[must_use]
    pub fn looked_up(&self) -> &[InstrumentId] {
        &self.found.looked_up
    }

    /// Leave out the prices of `ids`: their orders wait for another look.
    pub fn without(&mut self, ids: &BTreeSet<InstrumentId>) {
        self.events
            .retain(|event| !ids.contains(event.instrument()));
        self.quotes.prices.retain(|id, _| !ids.contains(id));
        self.quotes.dates.retain(|id, _| !ids.contains(id));
    }

    /// Correct `paper` for the splits. Do this first: `self` has prices of new shares. Returns what the
    /// user has to know.
    pub fn book_splits(
        &mut self,
        paper: &mut PaperBackplane,
        now_ns: i64,
    ) -> Result<Vec<String>, EngineError> {
        std::mem::take(&mut self.found).book(paper, now_ns)
    }

    /// Shares that the feed quotes in another unit than they were booked in, for the user. Their
    /// orders go on waiting and their holdings count as unpriced.
    pub fn currency_conflicts(&self, paper: &PaperBackplane) -> Result<Vec<String>, EngineError> {
        let quoted = self.quotes.prices.keys();
        quoted
            .filter_map(|id| paper.currency_conflict(id).transpose())
            .collect()
    }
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
        // A holding the feeds do not support is carried at cost so it does not block other orders.
        if ensure_supported(id).is_err()
            && let Some(cost) = average_cost(pos)
        {
            notes.push(format!("no quote for {id}, valuing it at cost"));
            quotes.prices.insert(id.clone(), cost);
            continue;
        }
        // One whose symbol is gone is not: its loss would be hidden from the daily loss limit.
        match fetch_dated_quote(feed, id, now_ns).await {
            Ok((tick, date)) => quotes.insert(&tick, date),
            Err(e @ VenueError::NotFound(_)) => {
                return Err(e).context(EngineError::unpriced(pos).to_string());
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("failed to fetch live mark price for open position {id}")
                });
            }
        }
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

/// Say which prices an order has not met.
fn note_left_out(id: &InstrumentId, odd: &[OddBar], notes: &mut Vec<String>) {
    let mut texts = odd_texts(id, odd);
    if let Some(first) = texts.first_mut().filter(|_| odd.iter().any(|o| o.left_out)) {
        first.push_str("; waiting orders were not checked against them");
    }
    notes.append(&mut texts);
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
        let daily = feed
            .fetch_history(id, "1d", since_ns, oldest_minute)
            .await?;
        note_left_out(id, &daily.odd, notes);
        bars = daily.bars;
        minutes_from = bars
            .last()
            .map_or(oldest_minute, |b| b.close_ts_ns.max(oldest_minute) + 1);
    }
    let mut minutes = feed.fetch_history(id, "1m", minutes_from, now_ns).await?;
    minutes.odd.retain(|o| o.open_ts_ns % MINUTE_NS == 0);
    note_left_out(id, &minutes.odd, notes);
    // Yahoo stamps the minute still forming with its last trade.
    bars.extend(
        minutes
            .bars
            .into_iter()
            .filter(|b| b.open_ts_ns % MINUTE_NS == 0),
    );
    bars.retain(|b| b.close_ts_ns <= now_ns);
    Ok(bars)
}

/// Ask `feed` for the splits of `checks`, from [`PaperBackplane::split_checks`], and for the prices that
/// `orders` have missed. Problems end up in `notes`; the orders they concern go on waiting.
pub async fn missed_prices(
    feed: &dyn MarketFeed,
    orders: &[OpenOrder],
    positions: &[Position],
    checks: &[SplitCheck],
    now_ns: i64,
    notes: &mut Vec<String>,
) -> Missed {
    if orders.is_empty() && checks.is_empty() {
        return Missed::default();
    }
    let mut found = splits::find(feed, checks, |_| None, now_ns, notes).await;
    notes.extend(found.failure.take());
    // The prices of these can be of new shares, and the orders are for old ones.
    let mut orders = orders.to_vec();
    orders.retain(|o| !found.unsure.contains(&o.instrument));
    // Nor does such a price value the holding, whose quantity can still be that of old shares.
    let mut positions = positions.to_vec();
    positions.retain(|p| !found.unsure.contains(&p.instrument));
    if orders.is_empty() {
        return Missed {
            found,
            ..Missed::default()
        };
    }
    let fetching = fetch_missed(feed, &orders, &positions, now_ns, notes);
    let missed = match tokio::time::timeout(TIMEOUT, fetching).await {
        Ok(missed) => missed,
        Err(_) => {
            notes.push("the price source is slow; waiting orders were not checked".into());
            Missed::default()
        }
    };
    Missed { found, ..missed }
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
            Ok((tick, _)) if opened_since(&tick.instrument, tick.ts_ns, now_ns) => {}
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
    // The look for splits was before this session opened. Until the next one its prices value nothing.
    let dates = &mut quotes.dates;
    quotes.prices.retain(|id, _| {
        let made_ns = dates.get(id).and_then(|date| date.ts_ns);
        !made_ns.is_some_and(|ts_ns| opened_since(id, ts_ns, now_ns))
    });
    dates.retain(|id, _| quotes.prices.contains_key(id));
    events.sort_by_key(|e| (e.ts_ns(), e.instrument().canonical()));
    ticks.sort_by_key(|t| t.ts_ns);
    events.extend(ticks.into_iter().map(MarketEvent::Tick));
    Missed {
        events,
        quotes,
        found: Found::default(),
    }
}

/// Whether a price made at `ts_ns` can be of a session that opened after `looked_ns`, and so of a new share
/// after a split nobody has looked for. Sessions open on a quarter of an hour.
fn opened_since(id: &InstrumentId, ts_ns: i64, looked_ns: i64) -> bool {
    let quarter = |ns: i64| ns.div_euclid(15 * MINUTE_NS);
    !id.is_crypto_pair() && quarter(ts_ns) > quarter(looked_ns)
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
    limits: impl Into<ForWaiting>,
    now_ns: i64,
) -> Result<Vec<ExecutionEvent>, EngineError> {
    let limits = limits.into();
    if !missed.events.is_empty() {
        missed.quotes.date_in(paper);
    }
    let mut marks = missed.quotes.prices;
    let mut out = Vec::new();
    // Bars that end together are shown to the orders before any of their closes counts. The quotes at
    // the end are all current.
    let is_tick = |event: &MarketEvent| matches!(event, MarketEvent::Tick(_));
    for together in missed
        .events
        .chunk_by(|a, b| a.ts_ns() == b.ts_ns() || (is_tick(a) && is_tick(b)))
    {
        marks.extend(together.iter().filter_map(|event| match event {
            MarketEvent::Bar(bar) => Some((bar.instrument.clone(), bar.open)),
            _ => None,
        }));
        let acted_ns = match &together[0] {
            MarketEvent::Bar(bar) => bar.close_ts_ns,
            _ => now_ns,
        };
        let prices = together.iter().cloned().map(NewPrice::from).collect();
        out.extend(on_prices(paper, prices, limits, &marks, acted_ns)?);
        marks.extend(together.iter().filter_map(|event| {
            let last = match event {
                MarketEvent::Bar(bar) => bar.close,
                MarketEvent::Tick(tick) => tick.last,
                MarketEvent::BookSnapshot(_) => return None,
            };
            Some((event.instrument().clone(), last))
        }));
    }
    Ok(out)
}

/// [`missed_prices`], [`Missed::book_splits`] and [`show_missed`] in one go. Without a connection this only adds notes.
///
/// `limits` is asked after the prices are there, which can take a while: a kill switch armed in the
/// meantime has to count.
pub async fn catch_up(
    feed: &dyn MarketFeed,
    paper: &mut PaperBackplane,
    limits: impl FnOnce(&mut Vec<String>) -> ForWaiting,
    now_ns: i64,
    notes: &mut Vec<String>,
) -> Result<Vec<ExecutionEvent>, EngineError> {
    let (orders, positions) = (paper.open_orders()?, paper.positions()?);
    let checks = paper.split_checks(now_ns)?;
    let mut missed = missed_prices(feed, &orders, &positions, &checks, now_ns, notes).await;
    notes.extend(missed.book_splits(paper, now_ns)?);
    notes.extend(missed.currency_conflicts(paper)?);
    let limits = limits(notes);
    show_missed(paper, missed, limits, now_ns)
}

/// Why no order for `id` may be sent after the [`catch_up`] at `looked_ns`: it is held or ordered, and
/// nobody knows whether it was split since. "Sell 10" of ten old shares would go short after a reverse
/// split.
pub fn split_unknown(
    paper: &PaperBackplane,
    id: &InstrumentId,
    looked_ns: i64,
) -> Result<Option<String>, EngineError> {
    let due = paper.split_checks(looked_ns)?;
    Ok(due.iter().any(|check| check.instrument == *id).then(|| {
        let id = id.to_string();
        format!(
            "it is not known whether {} was split since you traded it, because the price source gave no answer. \
             Try again in a moment",
            id.trim_start_matches("AUTO:")
        )
    }))
}

/// Held shares in `currency` of which nobody knows after the [`catch_up`] at `looked_ns` whether they were split.
/// The price of a new share would value the old number of them wrong, so an order that adds risk in that
/// currency has to wait for the answer.
pub fn held_with_unknown_split(
    paper: &PaperBackplane,
    currency: Currency,
    looked_ns: i64,
) -> Result<BTreeSet<InstrumentId>, EngineError> {
    let held = |id: &InstrumentId| {
        let position = paper.ledger().position(id);
        position.is_some_and(|p| p.currency == currency && !p.net_qty().is_zero())
    };
    let due = paper.split_checks(looked_ns)?.into_iter();
    Ok(due.map(|c| c.instrument).filter(held).collect())
}

/// What a [`catch_up`] has just corrected in `id`, when its last split `before` was another one. An order
/// that comes with it was meant for the old number of shares.
pub fn split_just_booked(
    paper: &PaperBackplane,
    id: &InstrumentId,
    before: Option<(i64, SplitRatio)>,
) -> Result<Option<String>, EngineError> {
    let last = paper.last_split(id)?;
    let Some((_, ratio)) = last.filter(|_| last != before) else {
        return Ok(None);
    };
    let held = paper.ledger().position(id).map(Position::net_qty);
    Ok(Some(split_since(id, ratio, held.unwrap_or_default())))
}

/// Show one price to the waiting orders. Whether one of them may open a short was settled when it
/// was placed: an order of `run` never does, as in a backtest, and one placed by hand may.
pub fn on_price(
    paper: &mut PaperBackplane,
    event: &MarketEvent,
    limits: impl Into<ForWaiting>,
    marks: &BTreeMap<InstrumentId, Price>,
    now_ns: i64,
) -> Result<Vec<ExecutionEvent>, EngineError> {
    on_prices(paper, vec![event.clone().into()], limits, marks, now_ns)
}

/// [`on_price`] for prices that count at the same moment, see [`PaperBackplane::on_prices`].
pub fn on_prices(
    paper: &mut PaperBackplane,
    prices: Vec<NewPrice>,
    limits: impl Into<ForWaiting>,
    marks: &BTreeMap<InstrumentId, Price>,
    now_ns: i64,
) -> Result<Vec<ExecutionEvent>, EngineError> {
    let ForWaiting { limits, exits_only } = limits.into();
    if !exits_only {
        return paper.on_prices(prices, &limits, marks, now_ns);
    }
    // Exits need no cash, so their order does not matter.
    let mut out = Vec::new();
    for price in prices {
        out.extend(paper.on_market_for_exits(&price.event, &limits, marks, now_ns)?);
    }
    Ok(out)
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
    use stockwise_engine::{CostModel, StartPrice};
    use stockwise_types::{
        Fill, Money, OrderIntent, OrderType, Qty, RiskLimits, SessionState, Side, TimeInForce,
    };

    const LIMITS: RiskLimits = RiskLimits {
        max_order_notional: dec!(100000),
        max_position_weight_pct: dec!(100),
        max_daily_loss: dec!(100000),
        kill_switch_armed: false,
    };

    fn px(price: i64) -> Price {
        Price::try_new(price.into()).unwrap()
    }

    fn tick(symbol: &str, price: i64, ts_ns: i64) -> Tick {
        Tick {
            instrument: symbol.parse().unwrap(),
            ts_ns,
            last: px(price),
            size: Qty::new(dec!(1)),
            bid: None,
            ask: None,
            session: SessionState::Regular,
        }
    }

    fn buy(symbol: &str, qty: i64) -> OrderIntent {
        OrderIntent::Submit {
            client_order_id: format!("buy-{symbol}"),
            instrument: symbol.parse().unwrap(),
            side: Side::Buy,
            qty: Qty::new(qty.into()),
            order_type: OrderType::Market,
            tif: TimeInForce::Gtc,
        }
    }

    /// An account that bought 10 AAPL at 100 three weeks ago.
    fn old_holding(now_ns: i64) -> PaperBackplane {
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        paper
            .deposit(Money::new(dec!(100000), Currency::USD))
            .unwrap();
        let (then, none, free) = (now_ns - 21 * DAY_NS, BTreeMap::new(), CostModel::none());
        let (order, usd) = (buy("AAPL", 10), Currency::USD);
        paper
            .submit_for_next_price(&order, px(100), usd, &free, &LIMITS, &none, then)
            .unwrap();
        let event = MarketEvent::Tick(tick("AAPL", 100, then));
        paper.on_market(&event, &LIMITS, &none, then).unwrap();
        assert_eq!(paper.positions().unwrap().len(), 1);
        paper
    }

    fn now() -> i64 {
        use stockwise_bus::Clock;
        stockwise_bus::WallClock::new().now_ns()
    }

    #[test]
    fn a_holding_carried_at_cost_has_no_market_price() {
        let mut paper = old_holding(now());
        let mut quotes = Quotes::default();
        quotes.prices.insert("AAPL".parse().unwrap(), px(150));
        let msft = tick("MSFT", 10, now());
        quotes.insert(&msft, QuoteDate::of(&msft, None, now()));
        quotes.date_in(&mut paper);
        let (order, free) = (buy("MSFT", 1), CostModel::none());
        paper
            .execute_order_with_marks(
                &order,
                px(10),
                Currency::USD,
                &free,
                &LIMITS,
                &quotes.prices,
            )
            .unwrap();
        // Had 150 been a price of today, 100 would be a loss of 500.
        let result = paper.ledger().today_pnl(Currency::USD, |i| {
            Some(px(if i.symbol() == "AAPL" { 100 } else { 10 }))
        });
        assert_eq!(result.unwrap().0, dec!(0));
    }

    #[test]
    fn missed_prices_come_with_the_start_of_the_day() {
        let mut paper = old_holding(now());
        let (msft, now_ns) = (tick("MSFT", 10, now()), now());
        let mut missed = Missed {
            events: vec![MarketEvent::Tick(msft)],
            ..Missed::default()
        };
        let start = StartPrice {
            price: px(70),
            day: now_ns.div_euclid(DAY_NS),
            made_ns: 0,
        };
        let date = QuoteDate {
            ts_ns: Some(now_ns),
            start: Some(start),
        };
        missed.quotes.insert(&tick("AAPL", 69, now_ns), date);
        show_missed(&mut paper, missed, &LIMITS, now_ns).unwrap();
        let (today, unsure) = paper
            .ledger()
            .today_pnl(Currency::USD, |_| Some(px(69)))
            .unwrap();
        assert_eq!((today, unsure), (dec!(-10), Vec::new()));
    }

    #[test]
    fn a_missed_open_is_judged_without_the_closes_of_its_minute() {
        // AAPL opens a minute at 100 and loses 500 by its end; MSFT was due at that open.
        let mut paper = old_holding(now());
        let limits = RiskLimits {
            max_daily_loss: dec!(400),
            ..LIMITS
        };
        let open_ts_ns = (now() / MINUTE_NS - 5) * MINUTE_NS;
        let bar = |symbol: &str, open, close| {
            MarketEvent::Bar(Bar {
                instrument: symbol.parse().unwrap(),
                open_ts_ns,
                close_ts_ns: open_ts_ns + MINUTE_NS - 1,
                open: px(open),
                high: px(open.max(close)),
                low: px(open.min(close)),
                close: px(close),
                volume: dec!(1),
            })
        };
        let marks = BTreeMap::from([("AAPL".parse().unwrap(), px(100))]);
        let free = CostModel::none();
        let (order, usd) = (buy("MSFT", 1), Currency::USD);
        paper
            .submit_for_next_price(&order, px(10), usd, &free, &limits, &marks, open_ts_ns)
            .unwrap();
        let mut missed = Missed {
            events: vec![bar("AAPL", 100, 50), bar("MSFT", 10, 10)],
            ..Missed::default()
        };
        missed.quotes.prices = marks;
        let out = show_missed(&mut paper, missed, &limits, now()).unwrap();
        assert!(matches!(out[..], [ExecutionEvent::Filled(_)]), "{out:?}");
    }

    /// Has one odd minute and nothing else.
    struct OddMinute(OddBar);

    #[async_trait::async_trait]
    impl MarketFeed for OddMinute {
        fn id(&self) -> &str {
            "odd"
        }

        async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
            Err(VenueError::NotFound(id.to_string()))
        }

        async fn fetch_bars(
            &self,
            _: &InstrumentId,
            _: &str,
            _: usize,
        ) -> Result<Vec<Bar>, VenueError> {
            Ok(Vec::new())
        }

        async fn fetch_history(
            &self,
            _: &InstrumentId,
            _: &str,
            _: i64,
            _: i64,
        ) -> Result<crate::History, VenueError> {
            Ok(crate::History {
                odd: vec![self.0],
                ..crate::History::default()
            })
        }
    }

    #[tokio::test]
    async fn a_minute_that_is_left_out_is_named_for_the_waiting_orders() {
        let open_ts_ns = (now() / MINUTE_NS - 5) * MINUTE_NS;
        let odd = OddBar::new(open_ts_ns, open_ts_ns + MINUTE_NS - 1, 0, true);
        let id = "VOD.L".parse().unwrap();
        let mut notes = Vec::new();
        let bars = bars_since(&OddMinute(odd), &id, open_ts_ns, now(), &mut notes)
            .await
            .unwrap();
        assert!(bars.is_empty());
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains(&odd.day.to_string()), "{notes:?}");
        assert!(notes[0].ends_with("were not checked against them"));

        // The same through the whole look, which starts with the splits.
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        let (none, free, usd) = (BTreeMap::new(), CostModel::none(), Currency::USD);
        paper.deposit(Money::new(dec!(1000), usd)).unwrap();
        paper
            .submit_for_next_price(
                &buy("AAPL", 1),
                px(100),
                usd,
                &free,
                &LIMITS,
                &none,
                open_ts_ns,
            )
            .unwrap();
        let orders = paper.open_orders().unwrap();
        let check = SplitCheck {
            instrument: "AAPL".parse().unwrap(),
            since_ns: open_ts_ns,
            seen: Some((px(100), open_ts_ns)),
        };
        notes.clear();
        let feed = OddMinute(odd);
        let missed = missed_prices(&feed, &orders, &[], &[check], now(), &mut notes).await;
        assert!(missed.events.is_empty());
        assert!(missed.found.splits.is_empty() && missed.found.restated.is_empty());
        let said = notes
            .iter()
            .filter(|n| n.contains("were not checked against them"));
        assert_eq!(said.count(), 1, "{notes:?}");
    }

    #[test]
    fn too_little_cash_goes_to_the_order_that_was_placed_first() {
        let usd = Currency::USD;
        let start = (now() / MINUTE_NS - 5) * MINUTE_NS;
        let quote = |symbol| MarketEvent::Tick(tick(symbol, 100, start));
        let bar = |symbol: &str| {
            MarketEvent::Bar(Bar {
                instrument: symbol.parse().unwrap(),
                open_ts_ns: start,
                close_ts_ns: start + MINUTE_NS - 1,
                open: px(100),
                high: px(100),
                low: px(100),
                close: px(100),
                volume: dec!(1),
            })
        };
        // The prices come in the order of the names, the orders do not.
        for events in [
            vec![bar("AAPL"), bar("MSFT")],
            vec![quote("AAPL"), quote("MSFT")],
        ] {
            let mut paper = PaperBackplane::open_in_memory().unwrap();
            paper.deposit(Money::new(dec!(1500), usd)).unwrap();
            let (none, free) = (BTreeMap::new(), CostModel::none());
            for symbol in ["MSFT", "AAPL"] {
                paper
                    .submit_for_next_price(
                        &buy(symbol, 10),
                        px(100),
                        usd,
                        &free,
                        &LIMITS,
                        &none,
                        start,
                    )
                    .unwrap();
            }
            let missed = Missed {
                events,
                ..Missed::default()
            };
            show_missed(&mut paper, missed, &LIMITS, now()).unwrap();
            let held = paper.positions().unwrap();
            let held: Vec<_> = held
                .iter()
                .map(|p| (p.instrument.symbol(), p.net_qty()))
                .collect();
            assert_eq!(held, [("AAPL", dec!(5)), ("MSFT", dec!(10))]);
        }
    }

    fn sell(id: &str, qty: i64, order_type: OrderType) -> OrderIntent {
        OrderIntent::Submit {
            client_order_id: id.into(),
            instrument: "AAPL".parse().unwrap(),
            side: Side::Sell,
            qty: Qty::new(qty.into()),
            order_type,
            tif: TimeInForce::Gtc,
        }
    }

    #[test]
    fn an_order_of_run_does_not_go_short_beside_a_sell_placed_by_hand() {
        let mut paper = old_holding(now());
        let (none, free, usd) = (BTreeMap::new(), CostModel::none(), Currency::USD);
        let by_hand = sell("cli-1", 10, OrderType::Limit { price: px(120) });
        paper
            .execute_order(&by_hand, px(100), usd, &free, &LIMITS)
            .unwrap();
        let later = now() + 1_000_000_000;
        paper.set_allow_short(false);
        let exit = sell("run-1-s", 10, OrderType::Market);
        paper
            .submit_for_next_price(&exit, px(100), usd, &free, &LIMITS, &none, later)
            .unwrap();
        paper.set_allow_short(true);
        let event = MarketEvent::Tick(tick("AAPL", 121, later));
        let out = on_price(&mut paper, &event, &LIMITS, &none, later).unwrap();
        assert!(paper.positions().unwrap().is_empty(), "{out:?}");
    }

    /// Fails every quote in the same way.
    struct NoQuotes(fn() -> VenueError);

    #[async_trait::async_trait]
    impl MarketFeed for NoQuotes {
        fn id(&self) -> &str {
            "none"
        }
        async fn fetch_quote(&self, _: &InstrumentId) -> Result<Tick, VenueError> {
            Err((self.0)())
        }
        async fn fetch_bars(
            &self,
            _: &InstrumentId,
            _: &str,
            _: usize,
        ) -> Result<Vec<Bar>, VenueError> {
            Err((self.0)())
        }
    }

    #[tokio::test]
    async fn a_holding_without_a_price_is_an_error_and_never_counts_at_cost() {
        let held = old_holding(now()).positions().unwrap();
        let gone = NoQuotes(|| VenueError::NotFound("no such symbol".into()));
        let offline = NoQuotes(|| VenueError::Http("no connection".into()));
        for (feed, clears) in [(gone, true), (offline, false)] {
            let (mut quotes, mut notes) = (Quotes::default(), Vec::new());
            let marks = fetch_marks(&feed, &held, Currency::USD, now(), &mut quotes, &mut notes);
            let why = format!("{:#}", marks.await.unwrap_err());
            assert!(quotes.prices.is_empty() && notes.is_empty(), "{notes:?}");
            assert!(why.contains("AAPL"), "{why}");
            let command = "`stockwise order sell AAPL 10 --limit PRICE`";
            assert_eq!(why.contains(command), clears, "{why}");
        }
    }

    /// Quotes every share at 100, made at the given time, and has no bars.
    struct QuotedAt(i64);

    #[async_trait::async_trait]
    impl MarketFeed for QuotedAt {
        fn id(&self) -> &str {
            "quoted"
        }
        async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
            Ok(tick(id.symbol(), 100, self.0))
        }
        async fn fetch_bars(
            &self,
            _: &InstrumentId,
            _: &str,
            _: usize,
        ) -> Result<Vec<Bar>, VenueError> {
            Ok(Vec::new())
        }
        async fn fetch_bars_between(
            &self,
            _: &InstrumentId,
            _: &str,
            _: i64,
            _: i64,
        ) -> Result<Vec<Bar>, VenueError> {
            Ok(Vec::new())
        }
    }

    /// The price can be of a new share, and the holding is still of old ones.
    #[tokio::test]
    async fn a_price_from_a_session_that_opened_during_the_look_values_nothing() {
        let quarter = 15 * MINUTE_NS;
        let looked_ns = now() / quarter * quarter - 1;
        // AAPL is held, and ordered or not. MSFT is only ordered.
        for ordered in [&["AAPL", "MSFT"][..], &["MSFT"]] {
            let mut paper = old_holding(looked_ns);
            let (free, usd) = (CostModel::none(), Currency::USD);
            let marks = BTreeMap::from([("AAPL".parse().unwrap(), px(100))]);
            for symbol in ordered {
                let mut order = buy(symbol, 1);
                if let OrderIntent::Submit {
                    client_order_id, ..
                } = &mut order
                {
                    client_order_id.push_str("-waits");
                }
                let then = looked_ns - MINUTE_NS;
                paper
                    .submit_for_next_price(&order, px(100), usd, &free, &LIMITS, &marks, then)
                    .unwrap();
            }
            let (orders, held) = (paper.open_orders().unwrap(), paper.positions().unwrap());
            for (made_ns, prices) in [(looked_ns - 1, 2), (looked_ns + 1, 0)] {
                let feed = QuotedAt(made_ns);
                let missed = fetch_missed(&feed, &orders, &held, looked_ns, &mut Vec::new()).await;
                assert_eq!(missed.quotes.prices.len(), prices, "{ordered:?}");
                assert_eq!(missed.quotes.dates.len(), prices, "{ordered:?}");
            }
        }
    }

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
