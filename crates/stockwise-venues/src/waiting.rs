//! Waiting paper orders and the prices they missed while no program was watching. The commands, the
//! MCP server and the desk all fill them from here.

use crate::frames::Known;
use crate::history::{leave_out_idle, odd_texts};
use crate::risk::ForWaiting;
use crate::splits::{self, Found};
use crate::{MarketFeed, OddBar, TimeFrame, VenueError, ensure_supported, route_venue};
use anyhow::Context;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use stockwise_bus::hours::session_day;
use stockwise_engine::{
    EngineError, NewPrice, OpenOrder, OrderSize, PaperBackplane, QuoteDate, SplitCheck,
    first_attempt, split_since,
};
use stockwise_types::{
    Bar, Currency, ExecutionEvent, InstrumentId, MarketEvent, Position, Price, Qty, SplitRatio,
    Tick,
};
use stockwise_vault::SegmentKind;

const MINUTE_NS: i64 = 60 * 1_000_000_000;
const DAY_NS: i64 = 86_400 * 1_000_000_000;

/// No session is shorter.
const SHORTEST_SESSION_NS: i64 = 3 * 60 * MINUTE_NS;

/// How far back daily bars are read to tell how much of a share is usually traded: 20 days with trading,
/// also around the longest holidays.
const USUAL_NS: i64 = 45 * DAY_NS;

/// Longest a caller waits for the prices its waiting orders missed, after the look for splits.
const TIMEOUT: Duration = Duration::from_secs(20);

/// Longest an order placed by hand waits for the volumes that its size is judged by.
const SIZE_TIMEOUT: Duration = Duration::from_secs(10);

/// Warning for when [`PaperBackplane::clock_in_doubt`].
pub const CLOCK_IN_DOUBT: &str = "this computer's clock is or was wrong, so the daily loss limit \
     also counts the whole loss since you bought, until a day after the latest day seen";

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
    /// Finished days, weeks or parts of a session of the shares whose orders are limited by the volume of
    /// one, each with its size, oldest first.
    days: Vec<(TimeFrame, Bar)>,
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
        self.days.retain(|(_, bar)| !ids.contains(&bar.instrument));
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

/// The finished daily bars since `from_ns`, without the days that Yahoo makes up for a share that did not
/// trade.
async fn finished_days(
    feed: &dyn MarketFeed,
    id: &InstrumentId,
    from_ns: i64,
    now_ns: i64,
) -> Result<Vec<Bar>, VenueError> {
    let history = feed.fetch_history(id, "1d", from_ns, now_ns).await?;
    let mut bars = history.bars;
    bars.sort_by_key(|bar| bar.open_ts_ns);
    leave_out_idle(id, SegmentKind::Bars1d, &[], &history.odd, &mut bars);
    bars.retain(|bar| bar.close_ts_ns <= now_ns);
    Ok(bars)
}

/// What the size of an order for `id` placed by hand costs, by the days that are over. Without an answer
/// `Err` has what the user has to know: the order fills at the fixed slippage.
pub async fn order_size(
    feed: &dyn MarketFeed,
    id: &InstrumentId,
    now_ns: i64,
) -> Result<OrderSize, String> {
    let days = finished_days(feed, id, now_ns - USUAL_NS, now_ns);
    let why = match tokio::time::timeout(SIZE_TIMEOUT, days).await {
        Ok(Ok(days)) => match OrderSize::from_bars(&days) {
            Some(size) => return Ok(size),
            None => "it is not known how much of it is traded".to_string(),
        },
        Ok(Err(e)) => format!("its daily volume could not be read: {e}"),
        Err(_) => "its daily volume did not come in time".to_string(),
    };
    Err(format!(
        "the size of the order was not checked, so {id} has the usual slippage, whatever the quantity: {why}"
    ))
}

/// What the size of a market order for `qty` adds to its cost at `price`, for the user before it is sent.
/// `None` when it is not known.
#[must_use]
pub fn size_text(size: &OrderSize, price: Price, qty: Qty, currency: Currency) -> Option<String> {
    let bps = size.impact_bps(qty);
    let value = price.as_decimal().checked_mul(qty.as_decimal())?;
    let cost = value.checked_mul(bps)?.checked_div(dec!(10000))?;
    // A cost that would show as nothing.
    let least = Decimal::new(1, currency.minor_scale());
    let cost = if cost < least {
        format!("less than {least}")
    } else {
        format!("about {}", cost.round_dp(currency.minor_scale()))
    };
    Some(format!(
        "for its size the order pays {cost} {} ({}% of its value) on top of the usual slippage",
        currency.code(),
        (bps / dec!(100)).round_dp(4).normalize()
    ))
}

/// Say which prices an order has not met.
fn note_left_out(id: &InstrumentId, odd: &[OddBar], notes: &mut Vec<String>) {
    let mut texts = odd_texts(id, odd);
    if let Some(first) = texts.first_mut().filter(|_| odd.iter().any(|o| o.left_out)) {
        first.push_str("; waiting orders were not checked against them");
    }
    notes.append(&mut texts);
}

/// The finished bars of `frame` that `bars` hold, which are all since `since_ns`. Those longer than a minute
/// stand in for times without minutes and are none of them.
fn finished_parts(frame: TimeFrame, bars: &[Bar], since_ns: i64, now_ns: i64) -> Vec<Bar> {
    let minutes = bars
        .iter()
        .filter(|bar| bar.close_ts_ns - bar.open_ts_ns < MINUTE_NS);
    let known = Known {
        from: Some(since_ns),
        to: i64::MAX,
        now: now_ns,
    };
    let built = frame.build(minutes.cloned().collect(), known);
    built.unwrap_or_default()
}

/// The finished weeks of `days`, which are all since `since_ns`.
fn finished_weeks(days: Vec<Bar>, since_ns: i64, now_ns: i64) -> Vec<Bar> {
    let known = Known {
        from: Some(since_ns),
        to: i64::MAX,
        now: now_ns,
    };
    TimeFrame::W1.build(days, known).unwrap_or_default()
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
    if orders.is_empty() {
        return Missed {
            found,
            ..Missed::default()
        };
    }
    let fetching = fetch_missed(feed, &orders, positions, now_ns, notes);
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
    // Since when an order can have been waiting for the volume of a longer bar, for each size of it.
    let mut by_bar: BTreeMap<(&InstrumentId, TimeFrame), i64> = BTreeMap::new();
    for o in orders {
        let by = o.by_volume.map(|by| (TimeFrame::of(by.limited_by), by));
        if let Some((Some(frame), by)) = by {
            let from_ns = by.priced.map_or(o.placed_ns, |(_, ts_ns)| ts_ns);
            let first = by_bar.entry((&o.instrument, frame)).or_insert(from_ns);
            *first = from_ns.min(*first);
        }
    }
    let mut events = Vec::new();
    let mut days = Vec::new();
    let mut ticks: Vec<Tick> = Vec::new();
    let mut quotes = Quotes::default();
    for (id, since_ns) in since {
        if since_ns < now_ns {
            match bars_since(feed, id, since_ns, now_ns, notes).await {
                Ok(bars) => {
                    let sizes = by_bar
                        .keys()
                        .filter(|(of, frame)| *of == id && frame.is_intraday());
                    for (_, frame) in sizes {
                        let parts = finished_parts(*frame, &bars, since_ns, now_ns);
                        days.extend(parts.into_iter().map(|bar| (*frame, bar)));
                    }
                    events.extend(bars.into_iter().map(MarketEvent::Bar));
                }
                Err(e) => {
                    // A later quote on its own could fill an order at a worse price than it missed.
                    notes.push(format!("could not check the waiting orders for {id}: {e}"));
                    continue;
                }
            }
        }
        // No session that began since then can be over earlier, and a coin's day ends at midnight.
        let over = |from_ns: &i64| {
            now_ns - from_ns >= SHORTEST_SESSION_NS
                || session_day(id, *from_ns) < session_day(id, now_ns)
        };
        for frame in [TimeFrame::D1, TimeFrame::W1] {
            let Some(from_ns) = by_bar.get(&(id, frame)).copied().filter(over) else {
                continue;
            };
            // The bar of the time before has ended, and settles nothing.
            let from_ns = from_ns - frame.span_ns();
            match finished_days(feed, id, from_ns, now_ns).await {
                Ok(bars) => {
                    let bars = if frame == TimeFrame::W1 {
                        finished_weeks(bars, from_ns, now_ns)
                    } else {
                        bars
                    };
                    days.extend(bars.into_iter().map(|bar| (frame, bar)));
                }
                Err(e) => notes.push(format!(
                    "the volume of {id} could not be read, so its orders wait for that: {e}"
                )),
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
    days.sort_by_key(|(_, bar)| bar.close_ts_ns);
    Missed {
        events,
        days,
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
/// did not reach a market, limit or stop order does not reach it the second time. A stop-limit whose stop
/// was reached is a limit from then on, and the account leaves out the prices from before that.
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
    let mut days = missed.days.into_iter().peekable();
    let whole = |(frame, bar): (TimeFrame, Bar)| NewPrice::whole(bar, frame.limited_by());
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
        // A day that was over by then has all its minutes, and an order takes what that day let through
        // before it meets the next one.
        while let Some(first) = days.peek().map(|(_, day)| day.close_ts_ns)
            && (first < together[0].ts_ns() || is_tick(&together[0]))
        {
            let ended = std::iter::from_fn(|| days.next_if(|(_, day)| day.close_ts_ns == first));
            let ended = ended.map(whole).collect();
            out.extend(on_volume(paper, ended, limits, &marks, first)?);
        }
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
    let days: Vec<_> = days.collect();
    for ended in days.chunk_by(|a, b| a.1.close_ts_ns == b.1.close_ts_ns) {
        let ended_ns = ended[0].1.close_ts_ns;
        let ended = ended.iter().cloned().map(whole).collect();
        out.extend(on_volume(paper, ended, limits, &marks, ended_ns)?);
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
    paper.set_looked_for_splits(now_ns);
    notes.extend(missed.currency_conflicts(paper)?);
    let limits = limits(notes);
    let shown = show_missed(paper, missed, limits, now_ns);
    notes.extend(paper.take_size_notes());
    shown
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
        out.extend(paper.on_price_for_exits(&price, &limits, marks, now_ns)?);
    }
    Ok(out)
}

/// Show finished `bars` to the orders that the volume limits, see [`PaperBackplane::on_volume`].
pub fn on_volume(
    paper: &mut PaperBackplane,
    bars: Vec<NewPrice>,
    limits: impl Into<ForWaiting>,
    marks: &BTreeMap<InstrumentId, Price>,
    now_ns: i64,
) -> Result<Vec<ExecutionEvent>, EngineError> {
    let ForWaiting { limits, exits_only } = limits.into();
    paper.on_volume(bars, exits_only, &limits, marks, now_ns)
}

/// The id a strategy gave an order that `run` stored as `run-<time>-<id>`; `None` for others. An order that was
/// approved at a later try has more digits at its end, which are not the strategy's.
pub fn strategy_order_id(stored: &str) -> Option<&str> {
    let (time, id) = stored.strip_prefix("run-")?.split_once('-')?;
    let of_run = time.bytes().all(|b| b.is_ascii_digit());
    of_run.then(|| first_attempt(id))
}

/// The strategy that asked for the order `id`: `run-<time>-<name>-<number>`, or `-stop-<number>` for its stop.
/// A name in `known` can end in `-stop` itself.
#[must_use]
pub fn strategy_of<'a>(id: &'a str, known: &BTreeSet<String>) -> Option<&'a str> {
    let (name, number) = strategy_order_id(id)?.rsplit_once('-')?;
    let numbered = !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit());
    let shorter = || name.strip_suffix("-stop").unwrap_or(name);
    numbered.then(|| {
        if known.contains(name) {
            name
        } else {
            shorter()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use stockwise_engine::LimitedBy;
    use stockwise_engine::{CostModel, StartPrice};
    use stockwise_types::{
        Fill, Money, OrderIntent, OrderType, RiskLimits, SessionState, Side, TimeInForce,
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
            looked: None,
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

    /// 1,000 shares trade a day: 300 in each of the first three minutes, and 100 later.
    struct Traded {
        first_open_ns: i64,
        days: i64,
    }

    impl Traded {
        const LEN_NS: i64 = 390 * MINUTE_NS;

        fn bar(&self, open_ts_ns: i64, len_ns: i64, price: i64, volume: Decimal) -> Bar {
            Bar {
                instrument: "AAPL".parse().unwrap(),
                open_ts_ns,
                close_ts_ns: open_ts_ns + len_ns - 1,
                open: px(price),
                high: px(price),
                low: px(price),
                close: px(price),
                volume,
            }
        }
    }

    #[async_trait::async_trait]
    impl MarketFeed for Traded {
        fn id(&self) -> &str {
            "traded"
        }

        async fn fetch_quote(&self, _: &InstrumentId) -> Result<Tick, VenueError> {
            // The close of the last day, which fills nothing at night.
            let open_ns = self.first_open_ns + (self.days - 1) * DAY_NS;
            let mut last = tick("AAPL", 100, open_ns + Self::LEN_NS);
            last.session = SessionState::PostMarket;
            Ok(last)
        }

        async fn fetch_bars(
            &self,
            _: &InstrumentId,
            _: &str,
            _: usize,
        ) -> Result<Vec<Bar>, VenueError> {
            unreachable!()
        }

        async fn fetch_history(
            &self,
            _: &InstrumentId,
            resolution: &str,
            from_ns: i64,
            to_ns: i64,
        ) -> Result<crate::History, VenueError> {
            let opens = (0..self.days).map(|n| self.first_open_ns + n * DAY_NS);
            let all: Vec<_> = if resolution == "1d" {
                opens
                    .map(|open| self.bar(open, Self::LEN_NS, 100, dec!(1000)))
                    .collect()
            } else {
                let minutes = opens.flat_map(|open| (0..3).map(move |n| open + n * MINUTE_NS));
                minutes
                    .map(|open| self.bar(open, MINUTE_NS, 100, dec!(300)))
                    .collect()
            };
            let asked = |b: &Bar| (from_ns..=to_ns).contains(&b.open_ts_ns);
            Ok(crate::History {
                bars: all.into_iter().filter(asked).collect(),
                ..crate::History::default()
            })
        }
    }

    /// `run` was off for two days. The next command fills what those days let through, and only once.
    #[tokio::test]
    async fn a_large_order_of_run_that_nobody_watched_gets_a_part_of_each_day() {
        let today_ns = now().div_euclid(DAY_NS) * DAY_NS;
        let first_open_ns = today_ns - 30 * DAY_NS + 14 * 60 * MINUTE_NS;
        let feed = Traded {
            first_open_ns,
            days: 25,
        };
        let id = "AAPL".parse().unwrap();
        let held_ns = first_open_ns + 22 * DAY_NS;
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        let (usd, none) = (Currency::USD, BTreeMap::new());
        paper.deposit(Money::new(dec!(100000), usd)).unwrap();
        let day = |n: i64| first_open_ns + n * DAY_NS;
        let send = |paper: &mut PaperBackplane, side, qty: i64, at_ns, limited| {
            let size = OrderSize::from_bars(&[feed.bar(day(0), DAY_NS / 2, 100, dec!(1000))]);
            let costs = CostModel {
                size: size.filter(|_| limited).map(|s| s.limited(LimitedBy::Day)),
                ..CostModel::none()
            };
            let mut order = buy("AAPL", qty);
            if let OrderIntent::Submit {
                side: s,
                tif,
                client_order_id,
                ..
            } = &mut order
            {
                (*s, *tif) = (side, TimeInForce::Ioc);
                *client_order_id = format!("run-1-{side:?}");
            }
            paper
                .submit_for_next_price(&order, px(100), usd, &costs, &LIMITS, &none, at_ns)
                .unwrap()
        };
        // 250 shares are held, bought without a limit.
        send(&mut paper, Side::Buy, 250, held_ns, false);
        let bought = MarketEvent::Bar(feed.bar(held_ns, MINUTE_NS, 100, dec!(1)));
        paper
            .on_market(&bought, &LIMITS, &none, held_ns + MINUTE_NS)
            .unwrap();
        send(
            &mut paper,
            Side::Sell,
            250,
            day(22) + 12 * 60 * MINUTE_NS,
            true,
        );

        let mut parts = Vec::new();
        for _ in 0..2 {
            let mut notes = Vec::new();
            let limits = |_: &mut Vec<String>| ForWaiting::from(&LIMITS);
            // Not today, so that the time of day this test runs at does not matter.
            let now_ns = day(24) + 13 * 60 * MINUTE_NS;
            let events = catch_up(&feed, &mut paper, limits, now_ns, &mut notes)
                .await
                .unwrap();
            for event in events {
                let ExecutionEvent::Filled(fill) = event else {
                    panic!("{event:?} {notes:?}");
                };
                parts.push((fill.ts_ns, fill.fill_qty.as_decimal()));
            }
        }
        assert_eq!(parts, [(day(23), dec!(100)), (day(24), dec!(100))]);
        let left = paper.open_orders().unwrap();
        assert_eq!(left[0].qty.as_decimal(), dec!(50));
        assert_eq!(paper.ledger().position(&id).unwrap().net_qty(), dec!(50));
    }

    #[tokio::test]
    async fn the_size_of_an_order_by_hand_is_judged_by_the_days_before_it() {
        let day_ns = now().div_euclid(DAY_NS) * DAY_NS;
        let feed = Traded {
            first_open_ns: day_ns - 30 * DAY_NS,
            days: 25,
        };
        let id: InstrumentId = "AAPL".parse().unwrap();
        // A price that never moves costs nothing more, whatever the size.
        let size = order_size(&feed, &id, now()).await.unwrap();
        assert_eq!(size.impact_bps(Qty::new(dec!(500))), dec!(0));
        let nothing = Traded { days: 0, ..feed };
        let why = order_size(&nothing, &id, now()).await.unwrap_err();
        assert!(why.contains("was not checked"), "{why}");

        let bars = [(100, 1), (102, 2)].map(|(price, n)| {
            let mut bar = nothing.bar(n * DAY_NS, DAY_NS / 2, price, dec!(10000));
            bar.open = px(100);
            bar
        });
        // Moves of 0% and 2%: the usual one is 1.4142%. 100 shares are 1% of the volume, so a tenth of that.
        let size = OrderSize::from_bars(&bars).unwrap();
        let text = size_text(&size, px(102), Qty::new(dec!(100)), Currency::USD).unwrap();
        assert_eq!(
            text,
            "for its size the order pays about 14.42 USD (0.1414% of its value) on top of the usual slippage"
        );
        let small = size_text(&size, px(1), Qty::new(dec!(1)), Currency::USD).unwrap();
        assert!(small.contains("less than 0.01 USD"), "{small}");
    }
}
