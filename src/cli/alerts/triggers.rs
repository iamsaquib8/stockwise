//! Alerts on more than the last price: an indicator of the finished bars, the spread and the
//! order book.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;
use stockwise_bus::notice;
use stockwise_engine::Watched;
use stockwise_types::{Bar, InstrumentId, OrderBookL2, Tick};
use stockwise_vault::SegmentKind;
use stockwise_venues::history::{leave_out_idle, odd_texts};
use stockwise_venues::{History, KeylessRouter, MarketFeed, VenueError};
use tokio::sync::mpsc;

/// Levels on each side that imbalance counts.
const DEPTH: usize = 10;
const DAY_NS: i64 = 86_400 * 1_000_000_000;

/// An indicator condition such as `rsi(14) > 70`, on daily bars or, after `1m`, on minute bars.
#[derive(Debug, Clone)]
pub(super) struct Indicator {
    pub(super) minute: bool,
    pub(super) text: String,
    pub(super) watched: Watched,
}

impl Indicator {
    /// `rest` is the condition without its symbol.
    pub(super) fn parse(rest: &str) -> Result<Self, String> {
        let rest = rest.trim();
        let (minute, text) = match rest.split_once(char::is_whitespace) {
            Some(("1m", text)) => (true, text.trim()),
            Some(("1d", text)) => (false, text.trim()),
            _ => (false, rest),
        };
        let watched = Watched::new(text).map_err(|e| e.to_string())?;
        Ok(Self {
            minute,
            text: text.to_string(),
            watched,
        })
    }

    fn resolution(&self) -> &'static str {
        if self.minute { "1m" } else { "1d" }
    }

    /// The bars of `history` that count: without the Indian days on which nothing was traded, as in
    /// `run` and in a backtest.
    pub(super) fn bars(&self, id: &InstrumentId, history: History) -> Vec<Bar> {
        let kind = if self.minute {
            SegmentKind::Bars1m
        } else {
            SegmentKind::Bars1d
        };
        let mut bars = history.bars;
        leave_out_idle(id, kind, &[], &history.odd, &mut bars);
        bars
    }

    /// How far back to ask: enough for averages to settle, and past weekends and holidays.
    fn lookback_ns(&self) -> i64 {
        if self.minute {
            5 * DAY_NS
        } else {
            (self.watched.warmup() as i64 * 3).max(730) * DAY_NS
        }
    }
}

/// What a trigger needs besides the quotes.
pub(super) enum Data {
    Bars(Vec<Bar>),
    Book(OrderBookL2),
    Failed(VenueError),
}

/// Which data to keep fetching for one alert.
pub(super) enum Need {
    Bars(Box<Indicator>),
    Book,
}

/// The finished bars that `indicator` is judged on. What is in `told` was said before.
pub(super) async fn bars(
    feed: &dyn MarketFeed,
    id: &InstrumentId,
    indicator: &Indicator,
    told: &mut BTreeSet<String>,
) -> Result<Vec<Bar>, VenueError> {
    let now = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
    let from = now - indicator.lookback_ns();
    let history = feed
        .fetch_history(id, indicator.resolution(), from, now)
        .await?;
    for text in odd_texts(id, &history.odd) {
        if told.insert(text.clone()) {
            notice::warn(format!("note: alert on {}: {text}", indicator.text));
        }
    }
    Ok(indicator.bars(id, history))
}

/// Fetch what alert `index` needs, again and again, away from the drawing loop.
pub(super) async fn follow(
    router: Arc<KeylessRouter>,
    index: usize,
    id: InstrumentId,
    need: Need,
    every: Duration,
    send: mpsc::Sender<(usize, Data)>,
) {
    // Bars that are left out are asked for, and left out, again and again.
    let mut told = BTreeSet::new();
    loop {
        let (data, wait) = match &need {
            Need::Bars(indicator) => {
                let bars = bars(router.as_ref(), &id, indicator, &mut told)
                    .await
                    .map_or_else(Data::Failed, Data::Bars);
                let wait = if indicator.minute { 30 } else { 300 };
                (bars, every.max(Duration::from_secs(wait)))
            }
            Need::Book => {
                let book = router
                    .fetch_book(&id, DEPTH)
                    .await
                    .map_or_else(Data::Failed, Data::Book);
                (book, every.max(Duration::from_secs(2)))
            }
        };
        let hopeless = matches!(
            data,
            Data::Failed(VenueError::Unsupported(_) | VenueError::NotFound(_))
        );
        if send.send((index, data)).await.is_err() || hopeless {
            return;
        }
        tokio::time::sleep(wait).await;
    }
}

/// How much more is bid than offered near the top of the book, from -1 (all offers) to 1
/// (all bids), with both sizes. `None` for an empty book.
pub(super) fn imbalance(book: &OrderBookL2) -> Option<(Decimal, Decimal, Decimal)> {
    let size = |levels: &[stockwise_types::BookLevel]| -> Option<Decimal> {
        let mut top = levels.iter().take(DEPTH);
        top.try_fold(Decimal::ZERO, |sum, l| sum.checked_add(l.qty.as_decimal()))
    };
    let (bids, asks) = (size(&book.bids)?, size(&book.asks)?);
    let ratio = (bids - asks).checked_div(bids.checked_add(asks)?)?;
    Some((ratio, bids, asks))
}

/// The gap between bid and ask, in percent of their middle. `None` without both.
pub(super) fn spread_pct(tick: &Tick) -> Option<Decimal> {
    let (bid, ask) = (tick.bid?.as_decimal(), tick.ask?.as_decimal());
    let mid = bid.checked_add(ask)?.checked_div(dec!(2))?;
    let gap = ask.checked_sub(bid).filter(|g| !g.is_sign_negative())?;
    gap.checked_mul(dec!(100))?.checked_div(mid)
}
