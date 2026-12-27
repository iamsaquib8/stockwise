//! Prices, dividends and splits of the traded shares.
//!
//! All of a share comes from one answer of the feed, up to today. Its prices and dividends are for shares of
//! today, so they only fit together with the splits of the same answer.

use chrono::{DateTime, NaiveDate};
use rust_decimal::Decimal;
use stockwise_engine::returns::{DayPrice, ShareHistory, ShareSplit, drop_odd_days};
use stockwise_types::{Bar, InstrumentId, Split};
use stockwise_venues::history::DAY_NS;
use stockwise_venues::{MarketFeed, VenueError};

/// The day of a time in the Indian session, which lies within one UTC day.
fn day_of(ts_ns: i64) -> NaiveDate {
    DateTime::from_timestamp_nanos(ts_ns).date_naive()
}

/// What the feed knows of a share.
pub(super) struct Loaded {
    pub(super) history: ShareHistory,
    /// Days with a price that cannot be right. They are not in `history`.
    pub(super) odd: Vec<NaiveDate>,
    /// The splits as the feed gave them.
    pub(super) splits: Vec<Split>,
}

/// What `feed` knows of `id` from a little before `from` until now.
pub(super) async fn load(
    feed: &dyn MarketFeed,
    id: &InstrumentId,
    from: NaiveDate,
    now_ns: i64,
) -> Result<Loaded, VenueError> {
    /// So that a first day without a price has an earlier one.
    const LEAD_NS: i64 = 15 * DAY_NS;
    let from_ns = i64::from(from.to_epoch_days()) * DAY_NS - LEAD_NS;
    let answer = feed.fetch_history(id, "1d", from_ns, now_ns).await?;
    // For a halted share Yahoo goes on giving the last price, with a volume of zero.
    let traded = |bar: &&Bar| bar.volume > Decimal::ZERO;
    let any_volume = answer.bars.iter().any(|bar| traded(&bar));
    let finished = answer.bars.iter().filter(|bar| !any_volume || traded(bar));
    let bars = finished.chain(&answer.unofficial);
    let mut history = ShareHistory {
        prices: bars
            .map(|bar| {
                let price = DayPrice {
                    low: bar.low.as_decimal(),
                    high: bar.high.as_decimal(),
                    close: bar.close.as_decimal(),
                };
                (day_of(bar.open_ts_ns), price)
            })
            .collect(),
        dividends: answer
            .dividends
            .iter()
            .map(|d| (day_of(d.ex_ns), d.amount))
            .collect(),
        splits: answer
            .splits
            .iter()
            .map(|s| ShareSplit {
                day: day_of(s.ex_ns),
                ratio: s.ratio.map(|r| (r.new_shares(), r.old_shares())),
            })
            .collect(),
    };
    let mut odd = drop_odd_days(&mut history);
    // The feed leaves out days of its own accord: those at whose prices nobody can have traded.
    let by_feed = answer.odd.iter().filter(|bar| bar.left_out);
    odd.extend(by_feed.map(|bar| day_of(bar.open_ts_ns)));
    odd.sort_unstable();
    odd.dedup();
    Ok(Loaded {
        history,
        odd,
        splits: answer.splits,
    })
}
