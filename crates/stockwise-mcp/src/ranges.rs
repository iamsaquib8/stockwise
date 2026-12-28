//! Prices of certain days, in answers that fit a chat: which rows an answer has, what it says about the
//! rest, and a summary in place of rows.

use crate::ToolError;
use crate::server::{McpContext, optional_str, optional_usize};
use crate::tool_error::saying;
use serde_json::{Map, Value, json};
use stockwise_types::{Bar, InstrumentId};
use stockwise_vault::{SegmentKind, Vault, VaultError};
use stockwise_venues::history::{self, missing, odd_texts, session_date, warmup_lead_ns};
use stockwise_venues::{KeylessRouter, MarketFeed, TimeFrame};

/// The most rows an app can ask for in one answer. Some apps cut an answer of 50,000 characters, which
/// is about 200 rows, so the tools send fewer when nothing is asked.
pub(crate) const MAX_ROWS: usize = 5000;

/// Which rows of a period go into one answer.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Part {
    pub(crate) skip: usize,
    pub(crate) limit: usize,
}

impl Part {
    pub(crate) fn of(args: &Map<String, Value>, default: usize) -> Result<Self, ToolError> {
        Ok(Self {
            skip: optional_usize(args, "skip", 0, 0, usize::MAX)?,
            limit: optional_usize(args, "limit", default, 1, MAX_ROWS)?,
        })
    }

    /// The part of `rows`, and what to say when it is not all of them.
    pub(crate) fn take<T>(self, mut rows: Vec<T>) -> Result<(Vec<T>, Option<String>), ToolError> {
        let total = rows.len();
        if self.skip > 0 && self.skip >= total {
            return Err(ToolError::invalid(format!(
                "`skip` is {}, but there are only {total} rows",
                self.skip
            )));
        }
        rows.drain(..self.skip);
        rows.truncate(self.limit);
        let end = self.skip + rows.len();
        if rows.len() == total {
            return Ok((rows, None));
        }
        let mut cut = format!("These are rows {} to {end} of {total}.", self.skip + 1);
        if end < total {
            cut.push_str(&format!(
                " {} are left: for the next ones, ask again with the same arguments and `skip` {end}.",
                total - end
            ));
        }
        Ok((rows, Some(cut)))
    }
}

/// What to say when an answer has the newest `limit` bars, and there can be older ones.
pub(crate) fn newest_only(limit: usize) -> String {
    format!(
        "These are the newest {limit} bars. For older ones, or for certain days, give `from` and `to`."
    )
}

/// Refuse the sizes that only a test builds, and say which ones there are.
pub(crate) fn ensure_offered(resolution: &str) -> Result<(), ToolError> {
    let instead = match TimeFrame::parse(resolution) {
        Ok(TimeFrame::W1) => "1d",
        Ok(TimeFrame::M30) => "15m",
        _ => return Ok(()),
    };
    Err(ToolError::invalid(format!(
        "get_bars has no {resolution} bars, only 1m, 5m, 15m, 1h and 1d: ask for {instead}. run_backtest builds {resolution} \
         bars itself"
    )))
}

/// The bars of a period, and where they are from.
pub(crate) struct Found {
    pub(crate) bars: Vec<Bar>,
    pub(crate) source: &'static str,
    pub(crate) notes: Vec<String>,
}

/// The most bars that are asked of a venue for one answer. For minutes that is about a month of a coin, and
/// more would be thousands of requests.
const MAX_FETCHED: i64 = 50_000;

const MINUTE_NS: i64 = 60_000_000_000;
const DAY_NS: i64 = 1440 * MINUTE_NS;

/// What to say when the prices begin later or end earlier than asked. Weekends and holidays are no reason.
pub(crate) fn what_is_missing(
    instrument: &InstrumentId,
    resolution: &str,
    (from, to): (Option<i64>, Option<i64>),
    bars: &[Bar],
) -> Vec<String> {
    const PAUSE_NS: i64 = 6 * DAY_NS;
    let source = if minutes(resolution).is_some() {
        "free sources keep prices within a day for weeks only"
    } else {
        "the source has none"
    };
    let (Some(first), Some(last)) = (bars.first(), bars.last()) else {
        return vec![format!(
            "there are no prices of {instrument} on these days: the market was closed, or {source}"
        )];
    };
    let day = |bar: &Bar| session_date(&bar.instrument, bar.open_ts_ns);
    let mut missing = Vec::new();
    if from.is_some_and(|from| first.open_ts_ns.saturating_sub(from) > PAUSE_NS) {
        missing.push(format!(
            "the prices begin on {}, later than asked: {source} before",
            day(first)
        ));
    }
    let to = to.unwrap_or(i64::MAX).min(history::now_ns());
    if to.saturating_sub(last.close_ts_ns) > PAUSE_NS {
        missing.push(format!(
            "the prices end on {}, earlier than asked",
            day(last)
        ));
    }
    missing
}

/// The minutes of one bar, when it is shorter than a day.
fn minutes(resolution: &str) -> Option<usize> {
    let resolution = resolution.trim().to_ascii_lowercase();
    let (number, unit) = resolution.split_at_checked(resolution.len().checked_sub(1)?)?;
    let number = number.parse::<usize>().ok()?;
    match unit {
        "m" => Some(number),
        "h" => Some(number.saturating_mul(60)),
        _ => None,
    }
}

/// Where to begin so that `count` bars end at `to`.
fn begin(to: i64, count: usize, resolution: &str) -> i64 {
    let before = match minutes(resolution) {
        Some(each) => warmup_lead_ns(count.saturating_mul(each), SegmentKind::Bars1m),
        None => warmup_lead_ns(count, SegmentKind::Bars1d),
    };
    to.saturating_sub(before)
}

/// The finished bars between `from` and `to`: the saved ones when they are all there, else those of the
/// venue. Nothing is saved. Without `from`, it is early enough for `count` bars.
pub(crate) async fn bars(
    ctx: &McpContext,
    instrument: &InstrumentId,
    resolution: &str,
    kind: Option<SegmentKind>,
    (from, to): (Option<i64>, Option<i64>),
    count: usize,
) -> Result<Found, ToolError> {
    let now = history::now_ns();
    let to = to.unwrap_or(now).min(now);
    let from = from.unwrap_or_else(|| begin(to, count, resolution));
    let read = |kind| -> Result<(Vec<Bar>, bool), VaultError> {
        let vault = Vault::open(&ctx.vault_dir)?;
        let mut bars = vault.read_bars(instrument, kind, from, to)?;
        bars.retain(|bar| bar.close_ts_ns <= now);
        let whole = missing(&vault.coverage(instrument, kind)?, from, to).is_empty();
        Ok((bars, whole))
    };
    let (saved, unread) = match kind.map(read) {
        Some(Ok((bars, true))) => {
            return Ok(Found {
                bars,
                source: "vault",
                notes: Vec::new(),
            });
        }
        Some(Ok((bars, false))) => (bars, None),
        Some(Err(why)) => (Vec::new(), Some(why)),
        None => (Vec::new(), None),
    };
    let length = minutes(resolution).map_or(DAY_NS, |n| MINUTE_NS.saturating_mul(n as i64));
    let too_long = to.saturating_sub(from) / length.max(1) > MAX_FETCHED;
    if too_long && saved.is_empty() {
        return Err(ToolError::invalid(format!(
            "these are too many {resolution} bars for one answer: ask for a shorter period, or for a longer \
             `resolution`, such as 1d"
        )));
    }
    let why = match &ctx.router {
        _ if too_long => ToolError::invalid(format!(
            "the period is too long to ask the venue for its {resolution} bars"
        )),
        Some(router) => match live(router, instrument, resolution, (from, to)).await {
            // Free sources keep minutes for about a month, and the vault can have older ones.
            Ok(found) if found.bars.len() >= saved.len() => return Ok(found),
            Ok(_) => ToolError::new("venue", "the venue has fewer bars of these days"),
            Err(why) => why,
        },
        None => ToolError::offline("the live router is not enabled (offline mode)"),
    };
    if saved.is_empty() {
        return Err(match unread {
            Some(newer) if newer.is_newer() => crate::tool_error::plain(newer),
            _ => why.reworded(|why| {
                format!("no bars found for {instrument} ({resolution}) on these days: {why}")
            }),
        });
    }
    let note = format!("these are saved bars, and some of these days can be missing: {why}");
    Ok(Found {
        bars: saved,
        source: "vault",
        notes: vec![note],
    })
}

async fn live(
    router: &KeylessRouter,
    instrument: &InstrumentId,
    resolution: &str,
    (from, to): (i64, i64),
) -> Result<Found, ToolError> {
    let fetched = router.fetch_history(instrument, resolution, from, to).await;
    let history = fetched.map_err(saying(format!("failed to fetch bars for {instrument}")))?;
    let mut notes = odd_texts(instrument, &history.odd);
    let mut bars = history.bars;
    if let Some(bar) = history.unofficial {
        notes.push(history::unofficial_text(&bar));
        bars.push(bar);
    }
    Ok(Found {
        bars,
        source: "live",
        notes,
    })
}

/// A period in a few numbers, in place of its bars.
pub(crate) fn summary(bars: &[Bar]) -> Option<Value> {
    let (first, last) = (bars.first()?, bars.last()?);
    let day = |bar: &Bar| session_date(&bar.instrument, bar.open_ts_ns);
    // The earlier day of two with the same price.
    let highest = bars.iter().rev().max_by_key(|bar| bar.high)?;
    let lowest = bars.iter().min_by_key(|bar| bar.low)?;
    let days: std::collections::BTreeSet<String> = bars.iter().map(day).collect();
    Some(json!({
        "days": days.len(),
        "first_day": day(first),
        "last_day": day(last),
        "first_close": first.close.as_decimal().to_string(),
        "last_close": last.close.as_decimal().to_string(),
        "highest": { "price": highest.high.as_decimal().to_string(), "day": day(highest) },
        "lowest": { "price": lowest.low.as_decimal().to_string(), "day": day(lowest) },
    }))
}

/// Whether the app asked for [`summary`].
pub(crate) fn wants_summary(args: &Map<String, Value>) -> Result<bool, ToolError> {
    if args.get("summary").and_then(Value::as_bool) != Some(true) {
        return Ok(false);
    }
    if optional_str(args, "from").is_none() {
        return Err(ToolError::invalid(
            "a `summary` needs `from`, the first day of the period, YYYY-MM-DD",
        ));
    }
    if args.contains_key("limit") || args.contains_key("skip") {
        return Err(ToolError::invalid(
            "a `summary` is about the whole period: leave out `limit` and `skip`",
        ));
    }
    Ok(true)
}
