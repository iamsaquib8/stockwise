//! Downloading bar history into the vault and loading it, shared by the commands and the MCP
//! server. Callers word the messages themselves through a [`Reporter`].

use crate::backup::{self, Instead};
use crate::currency::{keeps_unit, learn_unit};
use crate::{History, MarketFeed, OddBar, VenueError};
use anyhow::Result;
use chrono::{DateTime, Datelike, NaiveDate, Weekday};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use stockwise_bus::hours;
use stockwise_types::{Bar, Dividend, InstrumentId};
use stockwise_vault::{Damaged, SegmentKind, SetAside, Vault, series_key};

/// Something worth telling the person while history is downloaded.
pub enum Note<'a> {
    Downloading {
        id: &'a InstrumentId,
        resolution: &'static str,
        from_ns: i64,
    },
    /// The venue's prices changed, so the series is downloaded again.
    Rewritten { id: &'a InstrumentId },
    /// The venue no longer offers the oldest saved bars; they were removed.
    Truncated { id: &'a InstrumentId, first_ns: i64 },
    /// The download ended, well or not.
    Finished,
    /// The refresh failed and the saved bars are used.
    Stale {
        id: &'a InstrumentId,
        last_ns: i64,
        error: &'a anyhow::Error,
    },
    /// The bars before `from_ns`, which only get a strategy ready, could not be downloaded; see
    /// [`no_lead_text`].
    NoLead {
        id: &'a InstrumentId,
        from_ns: i64,
        error: &'a anyhow::Error,
    },
    /// The last bar has no official close yet; see [`unofficial_text`].
    Unofficial { bar: &'a Bar },
    /// Another source gave the whole series, because the usual one failed.
    Instead {
        id: &'a InstrumentId,
        instead: &'a Instead,
    },
    /// The usual source failed, and the second one did not help either.
    NotInstead { id: &'a InstrumentId, why: &'a str },
    /// The second source allows few requests a minute, so the next ones start after `wait`.
    Waiting {
        id: &'a InstrumentId,
        wait: Duration,
    },
    /// Downloaded bars whose open or close lies outside their own low and high; see [`odd_texts`].
    Odd {
        id: &'a InstrumentId,
        odd: &'a [OddBar],
    },
}

/// What to tell the person when the bars before a test could not be downloaded.
pub fn no_lead_text(id: &InstrumentId, from_ns: i64, error: &anyhow::Error) -> String {
    format!(
        "could not download the bars of {id} before {}, which the averages and the cost of large orders \
         start from: {error:#}",
        session_date(id, from_ns)
    )
}

/// What to tell the person when the second source did not help. See [`Note::NotInstead`].
pub fn not_instead_text(id: &InstrumentId, why: &str) -> String {
    format!("no other source took over for {id}: {why}")
}

/// What to tell the person while the second source makes them wait. See [`Note::Waiting`].
pub fn waiting_text(id: &InstrumentId, wait: Duration) -> String {
    format!(
        "Massive allows {} requests a minute; {id} is next in {} seconds",
        crate::feeds::massive::REQUESTS_A_MINUTE,
        wait.as_secs() + 1
    )
}

/// What to tell the person about a bar that closes at the venue's last price of the session.
pub fn unofficial_text(bar: &Bar) -> String {
    format!(
        "the official close of {} on {} is not published yet, using Yahoo's last price of that session: {}",
        bar.instrument,
        // Sydney opens on the evening before in UTC, but closes on its own day.
        day_of(bar.close_ts_ns),
        bar.close.as_decimal().normalize()
    )
}

/// What to tell the person about bars whose open or close lies outside their own low and high: one
/// text for those left out and one for those kept, each with every day.
pub fn odd_texts(id: &InstrumentId, odd: &[OddBar]) -> Vec<String> {
    let text = |left_out: bool, before: &str, after: &str| {
        // Many minutes can be on one day.
        let days: BTreeSet<NaiveDate> = odd
            .iter()
            .filter(|o| o.left_out == left_out)
            .map(|o| o.day)
            .collect();
        let days: Vec<String> = days.iter().map(ToString::to_string).collect();
        let days = days.join(", ");
        (!days.is_empty()).then(|| format!("{before} {id} {after}: {days}"))
    };
    let left_out = text(
        true,
        "left out bars of",
        "whose open or close nobody can have traded at, because it is outside the bar's own low and high",
    );
    let widened = text(
        false,
        "widened the range of bars of",
        "by at most 1%, because their open or close is just outside it",
    );
    left_out.into_iter().chain(widened).collect()
}

/// Tell of the `odd` bars of a download that gave `bars`. Of those left out only the ones in `range`
/// that are not among the `saved`, which stay; of the others only those that change what was saved.
fn note_odd(
    id: &InstrumentId,
    kind: SegmentKind,
    (odd, bars): (&[OddBar], &[Bar]),
    saved: &[Bar],
    range: (i64, i64),
    report: &dyn Reporter,
) {
    let find = |bars: &[Bar], open_ts_ns: i64| {
        let day = series_key(kind, open_ts_ns);
        let at = bars.partition_point(|b| series_key(kind, b.open_ts_ns) < day);
        let found = bars.get(at);
        found
            .filter(|b| series_key(kind, b.open_ts_ns) == day)
            .map(|b| [b.open, b.high, b.low, b.close])
    };
    let new = |o: &&OddBar| {
        let before = find(saved, o.open_ts_ns);
        if o.left_out {
            before.is_none() && (range.0..=range.1).contains(&o.open_ts_ns)
        } else {
            before != find(bars, o.open_ts_ns)
        }
    };
    let odd: Vec<OddBar> = odd.iter().filter(new).copied().collect();
    if !odd.is_empty() {
        report.note(Note::Odd { id, odd: &odd });
    }
}

/// Where a caller's messages come from.
pub trait Reporter: Sync {
    fn note(&self, note: Note<'_>);
    /// Text to add to a failed request's message.
    fn hint(&self, _id: &InstrumentId, _error: &VenueError) -> String {
        String::new()
    }
    /// Something the person has to know about their saved prices, ready to show.
    fn warn(&self, text: &str) {
        eprintln!("warning: {text}");
    }
}

/// What to tell the person about a saved file that was moved out of the way.
pub fn set_aside_text(id: &InstrumentId, kind: SegmentKind, aside: &SetAside) -> String {
    let what = match kind {
        SegmentKind::Bars1d => "daily bars",
        SegmentKind::Bars1m => "minute bars",
        SegmentKind::Ticks => "recorded prices",
        SegmentKind::BookL2 => "recorded order book",
    };
    let period = &aside.damaged.period;
    let next = match kind {
        SegmentKind::Bars1d | SegmentKind::Bars1m => "that month is loaded again",
        // Nobody else has these.
        SegmentKind::Ticks | SegmentKind::BookL2 => "it cannot be downloaded again",
    };
    match (&aside.kept_as, &aside.damaged.reason) {
        (Some(path), Some(reason)) => format!(
            "the file with the {what} of {id} for {period} was damaged ({reason}); {next}, and the damaged file is kept as {}",
            path.display()
        ),
        _ => format!("the file with the {what} of {id} for {period} was gone; {next}"),
    }
}

/// Move the damaged files of `range` out of the way and say so.
fn set_aside(
    vault: &Vault,
    id: &InstrumentId,
    kind: SegmentKind,
    range: (i64, i64),
    report: &dyn Reporter,
) -> Result<Vec<SetAside>> {
    let done = vault.set_aside_damaged(id, kind, range)?;
    for aside in &done {
        report.warn(&set_aside_text(id, kind, aside));
    }
    Ok(done)
}

/// Say which months of `aside` did not come back whole, and how many of the `odd` bars that were left
/// out are in them. A month that was saved without those is as long as before.
fn report_lost(
    vault: &Vault,
    id: &InstrumentId,
    kind: SegmentKind,
    aside: &[SetAside],
    odd: &[OddBar],
    report: &dyn Reporter,
) -> Result<()> {
    for Damaged {
        period,
        range,
        records,
        ..
    } in aside.iter().map(|a| &a.damaged)
    {
        let back = vault.read_bars(id, kind, range.0, range.1)?.len();
        // A venue can leave out a day or a minute it listed before.
        if (back as u64).saturating_mul(10) < records.saturating_mul(9) {
            let in_month = |o: &&OddBar| (range.0..=range.1).contains(&o.open_ts_ns);
            let left_out = odd.iter().filter(|o| o.left_out).filter(in_month).count();
            let and = if left_out == 0 {
                String::new()
            } else {
                format!(
                    ", and {left_out} with prices nobody can have traded at, which were left out"
                )
            };
            report.warn(&format!(
                "the price feed has only {back} of the {records} bars that were saved of {id} for {period}{and}"
            ));
        }
    }
    Ok(())
}

pub const DAY_NS: i64 = 86_400 * 1_000_000_000;
const HOUR_NS: i64 = 3_600 * 1_000_000_000;

/// What [`sync`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Synced {
    /// Bars the vault did not have before.
    pub new_bars: usize,
    /// The venue's prices no longer matched the saved ones, so the series was replaced.
    pub redownloaded: bool,
    /// The last day, when its official close is not published yet. It is not saved and stays
    /// uncovered, so that it is asked for again until the official close is there.
    pub unofficial: Option<Bar>,
}

/// The vault series for `1m` or `1d`.
pub fn bar_kind(resolution: &str) -> Result<SegmentKind, String> {
    match resolution.trim().to_ascii_lowercase().as_str() {
        "1m" => Ok(SegmentKind::Bars1m),
        "1d" | "d" => Ok(SegmentKind::Bars1d),
        other => Err(format!(
            "unsupported vault bar resolution `{other}`: expected `1m` or `1d`. Other sizes are not saved; `backtest` and `run` build them from these"
        )),
    }
}

/// Two `YYYY-MM-DD` days as inclusive UTC nanoseconds.
pub fn date_range(
    from: Option<&str>,
    to: Option<&str>,
) -> Result<(Option<i64>, Option<i64>), String> {
    let parse = |raw: &str| -> Result<i64, String> {
        let Ok(date) = NaiveDate::parse_from_str(raw.trim(), "%Y-%m-%d") else {
            return Err(format!("invalid date `{raw}` (expected YYYY-MM-DD)"));
        };
        date.and_hms_opt(0, 0, 0)
            .and_then(|t| t.and_utc().timestamp_nanos_opt())
            .ok_or_else(|| "date out of range".to_string())
    };
    let from = from.map(parse).transpose()?;
    let to = to.map(parse).transpose()?.map(|t| t + DAY_NS - 1);
    if let (Some(a), Some(b)) = (from, to)
        && a > b
    {
        return Err("`--from` is after `--to`".to_string());
    }
    Ok((from, to))
}

/// The range that [`date_range`] gave, for `id`: its days are those of the exchange, and in summer
/// Sydney opens before midnight UTC.
#[must_use]
pub fn range_of(
    id: &InstrumentId,
    (from, to): (Option<i64>, Option<i64>),
) -> (Option<i64>, Option<i64>) {
    let at_exchange = |ts_ns: i64| {
        let day = ts_ns.div_euclid(DAY_NS);
        hours::day_start_ns(id, day).saturating_add(ts_ns.rem_euclid(DAY_NS))
    };
    (from.map(at_exchange), to.map(at_exchange))
}

/// The day of the session of `id` that `ts_ns` falls in.
#[must_use]
pub fn session_date(id: &InstrumentId, ts_ns: i64) -> String {
    hours::session_date(id, ts_ns).to_string()
}

/// The UTC day of `ts_ns`. For the bars of an instrument use [`session_date`].
pub fn day_of(ts_ns: i64) -> String {
    DateTime::from_timestamp_nanos(ts_ns)
        .date_naive()
        .to_string()
}

pub fn now_ns() -> i64 {
    crate::http::now_ts_ns()
}

/// The start to use: the one asked for, else what is already saved, else a default.
pub async fn start_of(
    feed: &dyn MarketFeed,
    vault: &Vault,
    id: &InstrumentId,
    kind: SegmentKind,
    from: Option<i64>,
    end: i64,
    report: &dyn Reporter,
) -> Result<i64> {
    learn_unit(feed, vault, id, report).await?;
    if let Some(from) = from {
        return Ok(from);
    }
    let (saved, damaged) = vault.read_undamaged(id, kind)?;
    let covered = vault.coverage(id, kind)?;
    let first = saved
        .first()
        .map(|b| b.open_ts_ns)
        .into_iter()
        .chain(damaged.first().map(|d| d.span.0))
        .chain(covered.first().map(|r| r.0))
        .min();
    let lookback = if kind == SegmentKind::Bars1m {
        7
    } else {
        1_826
    };
    Ok(first
        .filter(|f| *f <= end)
        .unwrap_or(end - lookback * DAY_NS))
}

/// How far before a test to start loading to get `bars` bars. Holidays and closed hours are allowed for.
#[must_use]
pub fn warmup_lead_ns(bars: usize, kind: SegmentKind) -> i64 {
    const MINUTES_PER_SESSION: usize = 375;
    if bars == 0 {
        return 0;
    }
    let days = if kind == SegmentKind::Bars1m {
        bars.div_ceil(MINUTES_PER_SESSION) * 3 / 2 + 5
    } else {
        bars.saturating_mul(3) / 2 + 15
    };
    i64::try_from(days)
        .unwrap_or(i64::MAX)
        .saturating_mul(DAY_NS)
}

/// Parts of `[from, to]` that `covered` (ascending, disjoint) does not include.
pub fn missing(covered: &[(i64, i64)], from: i64, to: i64) -> Vec<(i64, i64)> {
    let mut gaps = Vec::new();
    let mut next = from;
    for &(a, b) in covered {
        if b < next || a > to {
            continue;
        }
        if a > next {
            gaps.push((next, a - 1));
        }
        next = b.saturating_add(1);
    }
    if next <= to {
        gaps.push((next, to));
    }
    gaps
}

/// `covered` without the months in `damaged`, both ascending.
fn without_damaged(covered: &[(i64, i64)], damaged: &[Damaged]) -> Vec<(i64, i64)> {
    let months: Vec<_> = damaged.iter().map(|d| d.range).collect();
    both(covered, &missing(&months, i64::MIN, i64::MAX))
}

/// Parts that both `a` and `b` (ascending, disjoint) include.
pub(crate) fn both(a: &[(i64, i64)], b: &[(i64, i64)]) -> Vec<(i64, i64)> {
    a.iter()
        .flat_map(|&(from, to)| b.iter().map(move |r| (r.0.max(from), r.1.min(to))))
        .filter(|(from, to)| from <= to)
        .collect()
}

/// Venues with dividends serve minute bars for about this long.
pub(crate) const RECENT_MINUTES_NS: i64 = 29 * DAY_NS;

/// Last nanosecond of the stretch to request from `start` on. Daily history fits a year in few
/// requests, minutes do not. Where only dividends are left to find, one request does for a year.
pub(crate) fn page_end(
    feed: &dyn MarketFeed,
    id: &InstrumentId,
    kind: SegmentKind,
    start: i64,
) -> i64 {
    let year = start.saturating_add(300 * DAY_NS - 1);
    if kind != SegmentKind::Bars1m {
        return year;
    }
    let recent = now_ns() - RECENT_MINUTES_NS;
    // A day of slack: `recent` moves on during a download, and pages must not creep after it.
    if recent - start > DAY_NS && feed.has_dividends(id) {
        year.min(recent - 1)
    } else {
        start.saturating_add(DAY_NS - 1)
    }
}

/// How far a download reaches back into saved bars, to notice rewritten prices.
pub(crate) fn overlap_ns(kind: SegmentKind) -> i64 {
    if kind == SegmentKind::Bars1m {
        HOUR_NS
    } else {
        7 * DAY_NS
    }
}

/// Leave out the days on which an Indian share did not trade. Yahoo lists some holidays, and now and
/// then a missing day, with the close of the day before and no volume. `saved` are earlier bars. A
/// price that moved means that something traded, and where no day has a volume, as for a fund, a
/// price that stands still proves nothing. The day before can be one of `odd` that was left out: its
/// close counts too, or a price that nobody can have traded at would come back as that of the next day.
pub fn leave_out_idle(
    id: &InstrumentId,
    kind: SegmentKind,
    saved: &[Bar],
    odd: &[OddBar],
    bars: &mut Vec<Bar>,
) {
    let traded = |b: &Bar| b.volume > Decimal::ZERO;
    if kind != SegmentKind::Bars1d
        || !id.is_indian_market()
        || id.symbol().starts_with('^')
        || !saved.iter().chain(&*bars).any(traded)
    {
        return;
    }
    let mut before = bars.first().and_then(|first| {
        let day = series_key(kind, first.open_ts_ns);
        let next = saved.partition_point(|b| series_key(kind, b.open_ts_ns) < day);
        let last = saved[..next].last();
        last.map(|b| (b.open_ts_ns, b.close.as_decimal()))
    });
    // A month with a very high price is saved with fewer decimals, so its prices can differ a little
    // from the same ones elsewhere. No real change is that small.
    let same = |a: Decimal, b: Decimal| (a - b).abs() <= a * dec!(0.000000001);
    bars.retain(|b| {
        let close = b.close.as_decimal();
        let repeats_left_out = || {
            let after = before.map_or(i64::MIN, |(open_ts_ns, _)| open_ts_ns);
            let between = |o: &&OddBar| after < o.open_ts_ns && o.open_ts_ns < b.open_ts_ns;
            let mut left_out = odd.iter().filter(|o| o.left_out).filter(between);
            left_out.any(|o| o.close.is_some_and(|c| same(c, close)))
        };
        let idle = !traded(b)
            && b.high == b.low
            && (before.is_some_and(|(_, before)| same(before, close)) || repeats_left_out());
        before = Some((b.open_ts_ns, close));
        !idle
    });
}

/// Whether the venue now gives saved closes multiplied by one ratio, as after a split. Bars
/// that changed each by their own amount, or only some of them, are corrections. One or two
/// bars prove little, so there the change must also be larger than a usual correction.
pub(crate) fn rescaled(saved: &BTreeMap<i64, Decimal>, kind: SegmentKind, fetched: &[Bar]) -> bool {
    let mut ratios: Vec<Decimal> = fetched
        .iter()
        .filter_map(|bar| {
            let old = saved.get(&series_key(kind, bar.open_ts_ns))?;
            Some(bar.close.as_decimal() / *old)
        })
        .collect();
    ratios.sort_unstable();
    let Some(&ratio) = ratios.get(ratios.len() / 2) else {
        return false;
    };
    let least = if ratios.len() < 3 {
        dec!(0.05)
    } else {
        dec!(0.005)
    };
    let alike = |r: &&Decimal| (**r - ratio).abs() <= ratio * dec!(0.005);
    (ratio - Decimal::ONE).abs() > least && ratios.iter().filter(alike).count() * 2 > ratios.len()
}

/// Whether `fetched` is most likely in another unit than `saved`: the two closes nearest in time are
/// ten times apart or more, and pence and pounds are a hundred times. Unlike [`rescaled`] this needs
/// no common day, and the newest saved bar counts as well.
pub(crate) fn far_apart(saved: &[Bar], fetched: &[Bar]) -> bool {
    let nearest = fetched
        .iter()
        .flat_map(|new| {
            let next = saved.partition_point(|old| old.open_ts_ns < new.open_ts_ns);
            let around = &saved[next.saturating_sub(1)..saved.len().min(next + 1)];
            around.iter().map(move |old| (new, old))
        })
        .min_by_key(|(new, old)| new.open_ts_ns.abs_diff(old.open_ts_ns));
    nearest.is_some_and(|(new, old)| {
        let ratio = new.close.as_decimal() / old.close.as_decimal();
        ratio >= dec!(10) || ratio <= dec!(0.1)
    })
}

/// The open of the last of the `saved` daily bars before those `fetched`, when months lie between them. Either
/// the share was halted, or the symbol is another one now.
pub(crate) fn months_before(saved: &[Bar], fetched: &[Bar]) -> Option<i64> {
    const MONTHS_NS: i64 = 60 * DAY_NS;
    let first = fetched.first()?.open_ts_ns;
    let before = saved.partition_point(|b| b.open_ts_ns < first);
    let last = saved[..before].last()?.open_ts_ns;
    (first - last > MONTHS_NS).then_some(last)
}

/// Whether saved minute bars are in the units of the venue's `daily` bars. Minutes too old to
/// download again can only be checked this way. A close must be within its day's range, with
/// some room for the auction; one odd day is a venue correction. Minutes without a daily bar
/// prove nothing, so when no day can be compared the answer is no.
fn minutes_fit(minutes: &[&Bar], daily: &[Bar]) -> bool {
    let mut days: BTreeMap<i64, bool> = BTreeMap::new();
    for minute in minutes {
        let next = daily.partition_point(|d| d.open_ts_ns <= minute.open_ts_ns);
        let Some(day) = next.checked_sub(1).map(|i| &daily[i]) else {
            continue;
        };
        if minute.open_ts_ns - day.open_ts_ns >= DAY_NS {
            continue;
        }
        let close = minute.close.as_decimal();
        // The last minute of the day decides.
        days.insert(
            day.open_ts_ns,
            close >= day.low.as_decimal() * dec!(0.99)
                && close <= day.high.as_decimal() * dec!(1.01),
        );
    }
    let differing = days.values().filter(|fits| !**fits).count();
    minutes.is_empty() || (!days.is_empty() && differing < days.len().min(2))
}

/// Dividends of `[from, to]`, older than the venue's minute bars, or `None` when the minute bars
/// saved there are not known to be in the same units.
async fn old_dividends(
    feed: &dyn MarketFeed,
    id: &InstrumentId,
    saved: &[Bar],
    (from, to): (i64, i64),
    report: &dyn Reporter,
) -> Result<Option<Vec<Dividend>>> {
    // Reach back, so that a stretch added after saved minutes is compared with them.
    let reach = from - overlap_ns(SegmentKind::Bars1d);
    let page = fetch_page(feed, id, SegmentKind::Bars1d, reach, to, report).await?;
    let (daily, mut dividends) = (page.bars, page.dividends);
    dividends.retain(|d| d.ex_ns >= from);
    let minutes: Vec<&Bar> = saved
        .iter()
        .filter(|b| (reach..=to).contains(&b.open_ts_ns))
        .collect();
    Ok(minutes_fit(&minutes, &daily).then_some(dividends))
}

pub(crate) async fn fetch_page(
    feed: &dyn MarketFeed,
    id: &InstrumentId,
    kind: SegmentKind,
    from: i64,
    to: i64,
    report: &dyn Reporter,
) -> Result<History> {
    let resolution = if kind == SegmentKind::Bars1m {
        "1m"
    } else {
        "1d"
    };
    report.note(Note::Downloading {
        id,
        resolution,
        from_ns: from,
    });
    feed.fetch_history(id, resolution, from, to)
        .await
        .map_err(|e| {
            let hint = report.hint(id, &e);
            anyhow::Error::new(e)
                .context(format!("failed to fetch {resolution} bars for {id}{hint}"))
        })
}

/// What of `[from, to]` is now known. A venue can be late with a recent bar, so near
/// the present only what was actually returned counts.
fn settled(from: i64, to: i64, bars: &[Bar]) -> (i64, i64) {
    if to < now_ns() - 7 * DAY_NS {
        return (from, to);
    }
    let last = bars.last().map_or(from - 1, |b| b.open_ts_ns);
    (from, last.min(to))
}

/// [`settled`] for the dividends. Those of a day without an official close are known as well.
pub(crate) fn settled_dividends(from: i64, to: i64, page: &History) -> (i64, i64) {
    settled(
        from,
        to,
        page.unofficial
            .as_ref()
            .map_or(&page.bars, std::slice::from_ref),
    )
}

/// Weekdays between two daily bars that have no bar: holidays, or closes the venue has not
/// published. Opens are moved by four hours, because Sydney and Auckland open the evening before
/// in UTC.
pub fn days_between(before_ns: i64, after_ns: i64) -> Vec<NaiveDate> {
    let day = |open_ns: i64| (open_ns + 4 * HOUR_NS).div_euclid(DAY_NS);
    (day(before_ns) + 1..day(after_ns))
        .map(|d| DateTime::from_timestamp_nanos(d * DAY_NS).date_naive())
        .filter(|d| !matches!(d.weekday(), Weekday::Sat | Weekday::Sun))
        .collect()
}

/// [`settled`] for the bars themselves. Yahoo can list a day for hours without its close, and
/// have the next day's by then, so daily bars only count up to the first recent weekday without
/// one. A holiday is asked for again as well, for a week.
fn settled_bars(kind: SegmentKind, from: i64, to: i64, bars: &[Bar]) -> (i64, i64) {
    let settled = settled(from, to, bars);
    if kind != SegmentKind::Bars1d {
        return settled;
    }
    let recent = DateTime::from_timestamp_nanos(now_ns() - 7 * DAY_NS).date_naive();
    let mut before = from - DAY_NS;
    for bar in bars {
        if days_between(before, bar.open_ts_ns)
            .iter()
            .any(|day| *day > recent)
        {
            return (from, before.max(from - 1));
        }
        before = bar.open_ts_ns;
    }
    settled
}

/// What the venue answered for one stretch.
enum Page {
    Full(Box<History>),
    /// Too old for minute bars; see [`old_dividends`].
    Dividends(Option<Vec<Dividend>>),
}

/// Download what the vault lacks of `[from, to]`, saving page by page so that an
/// interrupted run carries on where it stopped. Dividends come with the bars; a range saved
/// without them is asked for again, which also shows whether a split has changed its prices.
/// A month whose file is damaged or gone counts as missing, and comes back whole, also when only a
/// part of it is asked for. The file is moved out of the way once everything for it is there, and each
/// month is saved in one step: when that is interrupted, the months that are not saved yet stay known as
/// gone.
pub async fn sync(
    feed: &dyn MarketFeed,
    vault: &Vault,
    id: &InstrumentId,
    kind: SegmentKind,
    from: i64,
    to: i64,
    report: &dyn Reporter,
) -> Result<Synced> {
    let mut synced = Synced::default();
    learn_unit(feed, vault, id, report).await?;
    let (saved_bars, damaged) = vault.read_undamaged(id, kind)?;
    let mut aside = Vec::new();
    // Those of all pages. The first `told` were named, or change nothing.
    let (mut odd, mut told) = (Vec::new(), 0);
    // A download reaches into the bars beside it, and so into their month. When that is damaged too, it
    // comes back whole as well, and can reach into the next.
    let pad = overlap_ns(kind);
    let (mut from, mut to, now) = (from, to, now_ns());
    loop {
        let reach = (from.saturating_sub(pad), to.saturating_add(pad));
        let touched = damaged.iter().filter(|d| d.touches(reach));
        let wider = touched.fold((from, to), |(from, to), d| {
            (from.min(d.span.0), to.max(d.span.1.min(now)))
        });
        if wider == (from, to) {
            break;
        }
        (from, to) = wider;
    }
    // The newest saved bar may have been saved while still forming, so it proves nothing.
    let saved: BTreeMap<i64, Decimal> = saved_bars
        .iter()
        .take(saved_bars.len().saturating_sub(1))
        .map(|b| (series_key(kind, b.open_ts_ns), b.close.as_decimal()))
        .collect();
    let mut known: BTreeSet<i64> = saved_bars
        .iter()
        .map(|b| series_key(kind, b.open_ts_ns))
        .collect();
    let mut covered = without_damaged(&vault.coverage(id, kind)?, &damaged);
    let dividends_known = feed.has_dividends(id);
    if dividends_known {
        covered = both(&covered, &vault.dividend_coverage(id, kind)?);
    }
    let mut stretches: Vec<(i64, i64)> = Vec::new();
    for (gap_from, gap_to) in missing(&covered, from, to) {
        // Reach into saved bars on either side so the prices can be compared.
        let start = if saved_bars.first().is_some_and(|b| b.open_ts_ns < gap_from) {
            gap_from - pad
        } else {
            gap_from
        };
        let end = if saved_bars.last().is_some_and(|b| b.open_ts_ns > gap_to) {
            gap_to.saturating_add(pad)
        } else {
            gap_to
        };
        // Two that reach into one damaged month are one download, as its file moves only once.
        match stretches.last_mut() {
            Some(last)
                if damaged
                    .iter()
                    .any(|d| d.touches(*last) && d.touches((start, end))) =>
            {
                last.1 = last.1.max(end);
            }
            _ => stretches.push((start, end)),
        }
    }
    for (mut start, end) in stretches {
        let repairs = damaged.iter().any(|d| d.touches((start, end)));
        let mut waiting = Vec::new();
        let (asked_from, mut answered) = (start, false);
        while start <= end {
            let stop = page_end(feed, id, kind, start).min(end);
            let range = (start, stop);
            start = stop + 1;
            if kind == SegmentKind::Bars1m && dividends_known && stop < now_ns() - RECENT_MINUTES_NS
            {
                let paid = old_dividends(feed, id, &saved_bars, range, report).await?;
                waiting.push((range, Page::Dividends(paid)));
            } else {
                let mut page = fetch_page(feed, id, kind, range.0, range.1, report).await?;
                if kind == SegmentKind::Bars1d
                    && !answered
                    && !id.is_crypto_pair()
                    && let Some(last) = months_before(&saved_bars, &page.bars)
                {
                    // Ask once more, and for the last saved day too. A share that was only halted still has
                    // it. One short answer proves nothing, and years of saved prices depend on it.
                    let since = asked_from.min(last);
                    let again = fetch_page(feed, id, kind, since, range.1, report).await?;
                    let first = |bars: &[Bar]| bars.first().map(|b| series_key(kind, b.open_ts_ns));
                    let same = first(&again.bars) == first(&page.bars);
                    // The first question was not about the last saved day, and the second has it.
                    let halted = last < asked_from
                        && first(&again.bars).is_some_and(|day| day <= series_key(kind, last));
                    anyhow::ensure!(
                        same || halted,
                        "the price feed answered twice about {id}, and the answers do not fit together: its prices \
                         began on {} at first. The saved ones were kept; try again later",
                        session_date(id, page.bars[0].open_ts_ns)
                    );
                    if same {
                        if let Some(aside) = vault.set_aside_listing(id, last)? {
                            report.warn(&format!(
                                "the price feed has nothing of {id} from before {}, although older prices are saved. So \
                                 the symbol is most likely another share now, and what was saved of it is not used any \
                                 more; it is in {}",
                                session_date(id, page.bars[0].open_ts_ns),
                                aside.display()
                            ));
                        }
                        let anew = Box::pin(sync(feed, vault, id, kind, from, to, report)).await?;
                        return Ok(Synced {
                            redownloaded: true,
                            ..anew
                        });
                    }
                }
                answered |= !page.bars.is_empty();
                // Two stretches can reach into the same days.
                page.odd.retain(|o| !odd.contains(o));
                odd.extend(&page.odd);
                leave_out_idle(id, kind, &saved_bars, &odd, &mut page.bars);
                let same_unit = keeps_unit(vault, id, &page)?;
                if !same_unit {
                    // Nothing saved to compare it with, and it is not saved either: wait for the close.
                    page.unofficial = None;
                }
                let split = rescaled(&saved, kind, &page.bars);
                // Not a split: pence taken for pounds, or the other way round.
                anyhow::ensure!(
                    same_unit || !(split || far_apart(&saved_bars, &page.bars)),
                    "the price feed names another unit for {id} than before, and its prices no longer match the saved ones, which were kept"
                );
                if split {
                    let first = saved_bars.first().map_or(from, |b| b.open_ts_ns);
                    let first = damaged.first().map_or(first, |d| first.min(d.span.0));
                    return redownload(feed, vault, id, kind, first.min(from), report).await;
                }
                waiting.push((range, Page::Full(Box::new(page))));
            }
            // Half of a damaged month would be a hole that nothing tells of any more.
            if repairs && start <= end {
                continue;
            }
            let pages = std::mem::take(&mut waiting);
            let whole = (pages[0].0.0, stop);
            let moved = set_aside(vault, id, kind, whole, report)?;
            // Together, so that no month is saved with the bars of one page only.
            let bars: Vec<Bar> = pages
                .iter()
                .filter_map(|(_, page)| match page {
                    Page::Full(page) => Some(&page.bars),
                    Page::Dividends(_) => None,
                })
                .flatten()
                .cloned()
                .collect();
            vault.write_bars(id, kind, &bars)?;
            if !moved.is_empty() {
                vault.forget_gone(id, kind, whole)?;
            }
            aside.extend(moved);
            note_odd(
                id,
                kind,
                (&odd[told..], &bars),
                &saved_bars,
                (from, to),
                report,
            );
            told = odd.len();
            for (range, page) in pages {
                let page = match page {
                    Page::Full(page) => page,
                    Page::Dividends(paid) => {
                        if let Some(paid) = paid {
                            vault.replace_dividends(id, kind, range, &paid, range)?;
                        }
                        vault.add_coverage(id, kind, range.0, range.1)?;
                        continue;
                    }
                };
                let new = |b: &&Bar| known.insert(series_key(kind, b.open_ts_ns));
                synced.new_bars += page.bars.iter().filter(new).count();
                if dividends_known {
                    let known = settled_dividends(range.0, range.1, &page);
                    vault.replace_dividends(id, kind, range, &page.dividends, known)?;
                }
                let (a, b) = settled_bars(kind, range.0, range.1, &page.bars);
                vault.add_coverage(id, kind, a, b)?;
                synced.unofficial = page.unofficial.or(synced.unofficial);
            }
        }
    }
    report_lost(vault, id, kind, &aside, &odd, report)?;
    Ok(synced)
}

/// Replace a whole series. Everything is fetched before the old bars are dropped, so
/// an interrupted run leaves them as they were and tries again.
async fn redownload(
    feed: &dyn MarketFeed,
    vault: &Vault,
    id: &InstrumentId,
    kind: SegmentKind,
    from: i64,
    report: &dyn Reporter,
) -> Result<Synced> {
    report.note(Note::Rewritten { id });
    let to = now_ns();
    let mut all = History::default();
    let mut start = from;
    while start <= to {
        let stop = page_end(feed, id, kind, start).min(to);
        let page = fetch_page(feed, id, kind, start, stop, report).await?;
        all.bars.extend(page.bars);
        all.dividends.extend(page.dividends);
        all.odd.extend(page.odd);
        all.unofficial = page.unofficial.or(all.unofficial);
        start = stop + 1;
    }
    leave_out_idle(id, kind, &[], &all.odd, &mut all.bars);
    let bars = &all.bars;
    let (old, _) = vault.read_undamaged(id, kind)?;
    let (Some(first), Some(old_first)) = (bars.first(), old.first()) else {
        anyhow::bail!("{id}: the venue returned no bars, so the saved ones were kept");
    };
    // Before anything is removed.
    anyhow::ensure!(
        keeps_unit(vault, id, &all)?,
        "the price feed names another unit for {id} than before, so the saved prices were kept"
    );
    if first.open_ts_ns > old_first.open_ts_ns + 7 * DAY_NS {
        report.note(Note::Truncated {
            id,
            first_ns: first.open_ts_ns,
        });
    }
    // Removing the series deletes its files, but a damaged one may hold something that is only there.
    let aside = set_aside(vault, id, kind, (i64::MIN, i64::MAX), report)?;
    vault.remove_series(id, kind)?;
    vault.write_bars(id, kind, bars)?;
    note_odd(id, kind, (&all.odd, bars), &[], (from, to), report);
    if feed.has_dividends(id) {
        let known = settled_dividends(from, to, &all);
        vault.replace_dividends(id, kind, (from, to), &all.dividends, known)?;
    }
    let (a, b) = settled_bars(kind, from, to, bars);
    vault.add_coverage(id, kind, a, b)?;
    report_lost(vault, id, kind, &aside, &all.odd, report)?;
    Ok(Synced {
        new_bars: bars.len(),
        redownloaded: true,
        unofficial: all.unofficial,
    })
}

/// No stock market stays closed for ten days. Minutes come a few days at a time, so a missing page is
/// shorter, but still longer than a long weekend.
fn longest_pause_ns(kind: SegmentKind) -> i64 {
    let days = if kind == SegmentKind::Bars1m { 5 } else { 10 };
    days * DAY_NS
}

/// The opens around the first hole in `bars`, longer than a market stays closed.
fn hole(bars: &[Bar], kind: SegmentKind) -> Option<(i64, i64)> {
    bars.windows(2)
        .map(|w| (w[0].open_ts_ns, w[1].open_ts_ns))
        .find(|(before, after)| after - before > longest_pause_ns(kind))
}

/// Warn of the first hole in the `bars` of a test, see [`Reporter::warn`].
pub fn warn_of_hole(id: &InstrumentId, bars: &[Bar], kind: SegmentKind, report: &dyn Reporter) {
    if let Some((last, next)) = hole(bars, kind) {
        report.warn(&format!(
            "there are no bars of {id} between {} and {}, and what follows goes on across that gap",
            session_date(id, last),
            session_date(id, next)
        ));
    }
}

/// The first of the bars before `from` that lead up to it without a hole. Weekends, holidays and a few
/// days without trading are none.
#[must_use]
pub fn without_hole(bars: &[Bar], from: i64, kind: SegmentKind) -> usize {
    let longest_ns = longest_pause_ns(kind);
    let first = bars.partition_point(|b| b.open_ts_ns < from);
    let mut after = bars.get(first).map_or(from, |b| b.open_ts_ns);
    for i in (0..first).rev() {
        if after - bars[i].open_ts_ns > longest_ns {
            return i + 1;
        }
        after = bars[i].open_ts_ns;
    }
    0
}

/// [`load_bars`] of `[from, to]`, and before them the bars of up to `lead_ns` that get a strategy ready.
/// The days asked for come first: without the earlier ones the test still runs, and a note says so. After
/// a failure only those earlier bars count that reach up to `from`: older ones would give averages of
/// another time. When the feed fails and has a [backup](MarketFeed::backup), the whole series comes from
/// that instead, never a part of it, and a note says so.
pub async fn load_with_lead(
    feed: &dyn MarketFeed,
    vault: &Vault,
    id: &InstrumentId,
    kind: SegmentKind,
    (from, to): (Option<i64>, Option<i64>),
    lead_ns: i64,
    report: &dyn Reporter,
) -> Result<Vec<Bar>> {
    let loaded = load_saved(feed, vault, id, kind, from, to, report).await;
    let failure = match &loaded {
        Ok((_, None)) => None,
        Ok((_, Some(error))) | Err(error) => backup::failure(error),
    };
    if let (Some(error), Some(backup)) = (failure, feed.backup()) {
        let saved = loaded.as_ref().map_or(&[][..], |(bars, _)| bars);
        // Boxed, because the backup loads its own series with this function's parts.
        let other = Box::pin(backup.load(error, saved, id, kind, (from, to), lead_ns, report));
        if let Some(bars) = other.await {
            return Ok(bars);
        }
    }
    let (bars, stale) = loaded?;
    tell_stale(id, kind, &bars, stale, report);
    with_lead(feed, vault, id, kind, (from, to), lead_ns, bars, report).await
}

/// The bars that get a strategy ready, and then `bars`, those of `[from, to]`; see [`load_with_lead`].
#[allow(clippy::too_many_arguments)]
pub(crate) async fn with_lead(
    feed: &dyn MarketFeed,
    vault: &Vault,
    id: &InstrumentId,
    kind: SegmentKind,
    (from, to): (Option<i64>, Option<i64>),
    lead_ns: i64,
    mut bars: Vec<Bar>,
    report: &dyn Reporter,
) -> Result<Vec<Bar>> {
    let Some(from_ns) = from.filter(|_| lead_ns > 0) else {
        return Ok(bars);
    };
    let (start, end) = (from_ns.saturating_sub(lead_ns), from_ns - 1);
    let synced = sync(feed, vault, id, kind, start, end, report).await;
    report.note(Note::Finished);
    let failed = synced.is_err();
    match synced {
        Err(error) => report.note(Note::NoLead {
            id,
            from_ns,
            error: &error,
        }),
        // Every saved price has changed, those of the test included.
        Ok(synced) if synced.redownloaded => {
            bars = load_bars(feed, vault, id, kind, from, to, report).await?;
        }
        Ok(_) => {}
    }
    let mut all = if failed {
        // A damaged month is a hole like any other, and what is before a hole is left out below.
        let (mut readable, _) = vault.read_undamaged(id, kind)?;
        readable.retain(|b| (start..=end).contains(&b.open_ts_ns));
        readable
    } else {
        vault.read_bars(id, kind, start, end)?
    };
    all.extend(bars);
    if failed {
        all.drain(..without_hole(&all, from_ns, kind));
    }
    leave_out_idle(id, kind, &[], &[], &mut all);
    Ok(all)
}

/// Whether a saved bar counts at `now_ns`. An older version can have saved an Indian day before its closing
/// auction was over.
pub(crate) fn has_ended(kind: SegmentKind, bar: &Bar, now_ns: i64) -> bool {
    match kind {
        SegmentKind::Bars1d => hours::is_final_day(bar, now_ns),
        _ => bar.close_ts_ns <= now_ns,
    }
}

/// Bars for a backtest: the saved ones, topped up first. A failed download is only a
/// warning while the vault still has something to work with.
pub async fn load_bars(
    feed: &dyn MarketFeed,
    vault: &Vault,
    id: &InstrumentId,
    kind: SegmentKind,
    from: Option<i64>,
    to: Option<i64>,
    report: &dyn Reporter,
) -> Result<Vec<Bar>> {
    let (bars, stale) = load_saved(feed, vault, id, kind, from, to, report).await?;
    tell_stale(id, kind, &bars, stale, report);
    Ok(bars)
}

/// Say why the saved `bars` could not be topped up.
fn tell_stale(
    id: &InstrumentId,
    kind: SegmentKind,
    bars: &[Bar],
    stale: Option<anyhow::Error>,
    report: &dyn Reporter,
) {
    if let (Some(error), Some(last)) = (&stale, bars.last()) {
        warn_of_hole(id, bars, kind, report);
        report.note(Note::Stale {
            id,
            last_ns: last.open_ts_ns,
            error,
        });
    }
}

/// [`load_bars`] that gives the error of a failed download with the saved bars, for the caller to tell.
pub(crate) async fn load_saved(
    feed: &dyn MarketFeed,
    vault: &Vault,
    id: &InstrumentId,
    kind: SegmentKind,
    from: Option<i64>,
    to: Option<i64>,
    report: &dyn Reporter,
) -> Result<(Vec<Bar>, Option<anyhow::Error>)> {
    let end = to.unwrap_or_else(now_ns);
    let start = start_of(feed, vault, id, kind, from, end, report).await?;
    let mut synced = sync(feed, vault, id, kind, start, end.min(now_ns()), report).await;
    report.note(Note::Finished);
    if let Err(err) = synced {
        // A test across the hole that a damaged month leaves would mislead.
        let damaged = vault.damaged(id, kind)?;
        if let Some(month) = damaged.iter().find(|d| d.touches((start, end))) {
            return Err(err.context(format!(
                "the saved file of {id} for {} is damaged or gone, and could not be downloaded again",
                month.period
            )));
        }
        synced = Err(err);
    }
    let mut bars = vault.read_bars(id, kind, start, end)?;
    bars.retain(|b| has_ended(kind, b, now_ns()));
    // Older versions saved them. The day before the first one can be a week back.
    let before = vault.read_bars(id, kind, start.saturating_sub(10 * DAY_NS), start - 1);
    leave_out_idle(id, kind, &before.unwrap_or_default(), &[], &mut bars);
    if synced.is_ok() {
        warn_of_hole(id, &bars, kind, report);
    }
    match synced {
        Err(err) => {
            if bars.is_empty() {
                return Err(err.context("no local vault bars"));
            }
            return Ok((bars, Some(err)));
        }
        // An official close saved earlier stays, should the venue withdraw it for a while.
        Ok(Synced {
            unofficial: Some(bar),
            ..
        }) if (start..=end).contains(&bar.open_ts_ns)
            && bars.last().is_none_or(|b| {
                series_key(kind, b.open_ts_ns) < series_key(kind, bar.open_ts_ns)
            }) =>
        {
            report.note(Note::Unofficial { bar: &bar });
            bars.push(bar);
        }
        Ok(_) => {}
    }
    Ok((bars, None))
}

/// The dividends saved for `bars`, and whether they are known for all of those dates.
pub fn saved_dividends(
    vault: &Vault,
    id: &InstrumentId,
    kind: SegmentKind,
    bars: &[Bar],
) -> Result<(Vec<Dividend>, bool)> {
    let (Some(first), Some(last)) = (bars.first(), bars.last()) else {
        return Ok((Vec::new(), true));
    };
    let known = vault.dividend_coverage(id, kind)?;
    Ok((
        vault.dividends(id, kind, first.open_ts_ns, last.close_ts_ns)?,
        missing(&known, first.open_ts_ns, last.open_ts_ns).is_empty(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use stockwise_types::Price;

    fn bar(open_ts_ns: i64, low: Decimal, high: Decimal, close: Decimal) -> Bar {
        let price = |p| Price::try_new(p).unwrap();
        Bar {
            instrument: "KO".parse().unwrap(),
            open_ts_ns,
            close_ts_ns: open_ts_ns + 60_000_000_000,
            open: price(low),
            high: price(high),
            low: price(low),
            close: price(close),
            volume: dec!(1),
        }
    }

    #[test]
    fn only_one_ratio_across_most_bars_is_a_split() {
        const MINUTE: i64 = 60_000_000_000;
        // Saved closes of 100, and what the venue now says for them.
        let found = |fetched: &[Decimal]| {
            let bars: Vec<Bar> = (0_i64..)
                .zip(fetched)
                .map(|(m, close)| bar(m * MINUTE, *close, *close, *close))
                .collect();
            let saved = bars.iter().map(|b| (b.open_ts_ns, dec!(100))).collect();
            rescaled(&saved, SegmentKind::Bars1m, &bars)
        };
        let hour = |odd: &[Decimal]| {
            let mut closes = vec![dec!(100); 60 - odd.len()];
            closes.extend(odd);
            closes
        };
        assert!(!found(&hour(&[dec!(100.6); 2])), "two corrected minutes");
        assert!(!found(&hour(&[dec!(100.6); 29])), "less than half");
        assert!(found(&hour(&[dec!(25); 60])), "a split of 4 to 1");
        assert!(found(&hour(&[dec!(90.9); 58])), "with two odd bars");
        let mixed = [dec!(101), dec!(104), dec!(97), dec!(110), dec!(93)];
        assert!(!found(&mixed), "corrections, each its own");
        // A few days around a weekend are enough.
        assert!(found(&[dec!(50), dec!(50.1)]));
        assert!(found(&[dec!(50), dec!(50), dec!(100)]));
        assert!(!found(&[dec!(100.6), dec!(100)]));
        assert!(found(&[dec!(50)]), "one bar, and far off");
        assert!(!found(&[dec!(101)]), "one bar, corrected");
        assert!(!found(&[]));
    }

    #[test]
    fn a_gap_longer_than_a_market_stays_closed_is_a_hole() {
        let at = |day: i64| bar(day * DAY_NS, dec!(1), dec!(1), dec!(1));
        let found = |days: &[i64], kind| {
            let bars: Vec<Bar> = days.iter().map(|d| at(*d)).collect();
            hole(&bars, kind).map(|(a, b)| (a / DAY_NS, b / DAY_NS))
        };
        let (daily, minutes) = (SegmentKind::Bars1d, SegmentKind::Bars1m);
        assert_eq!(found(&[1, 11, 12], daily), None);
        assert_eq!(found(&[1, 2, 13, 40], daily), Some((2, 13)));
        assert_eq!(found(&[1, 6], minutes), None);
        assert_eq!(found(&[1, 7], minutes), Some((1, 7)));
        assert_eq!(found(&[], daily), None);
    }

    #[test]
    fn saved_minutes_are_judged_by_the_range_of_their_day() {
        let day = |d: i64| bar(d * DAY_NS, dec!(98), dec!(102), dec!(100));
        let minute = |d: i64, close| bar(d * DAY_NS + HOUR_NS, close, close, close);
        let daily: Vec<Bar> = (0..5).map(day).collect();
        let fit = |minutes: &[Bar]| minutes_fit(&minutes.iter().collect::<Vec<_>>(), &daily);
        let all = |close| (0..5).map(|d| minute(d, close)).collect::<Vec<_>>();
        assert!(fit(&[]));
        assert!(fit(&all(dec!(102.5))));
        // A bonus of one share for ten.
        assert!(!fit(&all(dec!(110))));
        assert!(!fit(&[minute(0, dec!(400))]));
        let mut one_odd = all(dec!(100));
        one_odd[2] = minute(2, dec!(130));
        assert!(fit(&one_odd));
        // No daily bar for the only minute.
        assert!(!fit(&[minute(9, dec!(100))]));
    }
}
