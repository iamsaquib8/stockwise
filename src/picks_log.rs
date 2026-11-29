//! The track record of `picks`: every run appends its list to
//! `signal_log.json` in the data directory (user data, unlike `cache.db`,
//! which may be deleted at any time), and `picks review` measures each
//! logged pick from the day it was first listed against the market's
//! benchmark.
//!
//! Fundamentals have no point-in-time history, so the scoring cannot be
//! backtested honestly; this forward record is the evidence.

use anyhow::Result;
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

const FILE: &str = "signal_log.json";

fn long() -> String {
    "long".to_string()
}
/// Oldest entries are dropped past this many.
const MAX_ENTRIES: usize = 50_000;

/// One listed stock of one run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// Session date of the run (local date).
    pub date: NaiveDate,
    /// `pick` for `picks`; other kinds may follow.
    pub kind: String,
    /// `long` or `short` (the list's horizon); `long` for older entries.
    #[serde(default = "long")]
    pub horizon: String,
    /// Market code (`in`, `us`).
    pub market: String,
    /// The scan's scope ("India", "NIFTY 50", ...).
    pub universe: String,
    pub symbol: String,
    /// 1 for the highest score.
    pub rank: usize,
    pub score: f64,
    /// Price when listed. A market observation used only for returns
    /// (a ratio), never booked as money, so `f64` like every other quote.
    pub price: f64,
    pub currency: Option<String>,
    /// The benchmark's level at the same moment, so the review compares
    /// matching observations; absent in lists logged before 0.9.
    #[serde(default)]
    pub benchmark_price: Option<f64>,
    /// [`crate::picks::METHODOLOGY`] of the run.
    pub methodology: String,
    /// How long the logged list was (`--top`); absent in lists logged
    /// before 0.9.1. A `--top 0` run logs only the default list
    /// ([`crate::picks::DEFAULT_TOP`]), not every stock of the scan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top: Option<usize>,
}

/// Append `entries`; a stock already logged that day at the same rank for
/// the same kind, horizon, market and scope is not logged again, so
/// re-running a scan does not count a pick twice. A re-run that moves it to
/// another rank is a new observation (`picks review --top 15` must see a
/// stock that reached rank 2 after rank 20); the review still measures each
/// stock once.
pub fn record(entries: Vec<Entry>) -> Result<usize> {
    crate::store::update::<Vec<Entry>, _>(FILE, |log| Ok(merge(log, entries)))
}

fn merge(log: &mut Vec<Entry>, entries: Vec<Entry>) -> usize {
    let mut added = 0;
    for e in entries {
        // A re-run repeats the stock's latest observation in the same run
        // (same day, kind, horizon, market and universe) only when its rank
        // is unchanged: rank 1 → 2 → 1 logs all three, so the latest rank is
        // the one logged last.
        let dup = log
            .iter()
            .rev()
            .find(|o| {
                o.date == e.date
                    && o.kind == e.kind
                    && o.horizon == e.horizon
                    && o.market == e.market
                    && o.universe == e.universe
                    && o.symbol == e.symbol
            })
            .is_some_and(|o| o.rank == e.rank);
        if !dup {
            log.push(e);
            added += 1;
        }
    }
    if log.len() > MAX_ENTRIES {
        let extra = log.len() - MAX_ENTRIES;
        log.drain(..extra);
    }
    added
}

/// Every logged entry, oldest first; empty when nothing was logged yet. An
/// unreadable file is an error: reporting it as "no picks" would hide it,
/// and the next scan could not append to it either.
pub fn load() -> Result<Vec<Entry>> {
    crate::store::load::<Vec<Entry>>(FILE)
}

/// Longest lookback `picks review` accepts: ten years.
pub const MAX_LOOKBACK_DAYS: u32 = 3_650;

/// `90d`, `12w`, `6m`, `1y` or a plain number of days.
pub fn parse_days(s: &str) -> Result<u32, String> {
    let s = s.trim().to_ascii_lowercase();
    let (num, mult) = match s.chars().last() {
        Some('d') => (&s[..s.len() - 1], 1),
        Some('w') => (&s[..s.len() - 1], 7),
        Some('m') => (&s[..s.len() - 1], 30),
        Some('y') => (&s[..s.len() - 1], 365),
        _ => (s.as_str(), 1),
    };
    num.parse::<u32>()
        .ok()
        .filter(|n| *n > 0)
        .and_then(|n| n.checked_mul(mult))
        .filter(|d| *d <= MAX_LOOKBACK_DAYS)
        .ok_or_else(|| format!("'{s}' is not a period like 90d, 12w, 6m or 1y (at most 10 years)"))
}

/// One pick measured since it was first listed.
#[derive(Debug, Clone, Serialize)]
pub struct Row {
    pub symbol: String,
    /// The scope of the list that first listed it ("India", "NIFTY 50",
    /// "India (small cap)").
    pub scope: String,
    pub picked_on: NaiveDate,
    pub days: i64,
    pub rank: usize,
    pub score: f64,
    pub entry_price: f64,
    pub price: f64,
    pub currency: Option<String>,
    /// Price return since listing, as a fraction (dividends not included).
    pub return_pct: f64,
    /// The benchmark's return over the same days.
    pub benchmark_pct: Option<f64>,
    /// `return_pct - benchmark_pct`.
    pub excess_pct: Option<f64>,
    /// Set when the stock has no current quote (delisted, renamed,
    /// suspended): `price` is its last daily close, on this date, and the
    /// return and the benchmark's run to that day.
    pub last_close_on: Option<NaiveDate>,
}

/// One scope's picks within a review.
#[derive(Debug, Clone, Serialize)]
pub struct ScopeSummary {
    pub scope: String,
    /// Stocks of this scope's lists in the window, each from its first
    /// listing there; unpriced and unverified included.
    pub picks: usize,
    /// Of those, the picks without any price (see [`Review::unpriced`]).
    pub unpriced: usize,
    pub hit_rate: Option<f64>,
    pub mean_return: Option<f64>,
    pub median_return: Option<f64>,
}

/// The track record over a window.
#[derive(Debug, Clone, Serialize)]
pub struct Review {
    pub benchmark: Option<String>,
    pub since: NaiveDate,
    /// Only picks ranked this high or better in their list (`--top`).
    pub top: Option<usize>,
    /// Every pick in the window: measured, unpriced or unverified.
    pub picks: usize,
    pub rows: Vec<Row>,
    /// Logged picks with no current price and no daily close since they
    /// were listed (or a logged price of 0). They count in the hit and beat
    /// rates as picks that did not rise or beat, since nothing shows they
    /// did, and stay out of the mean and median, which need a figure; a
    /// missing price is never read as a 100% loss.
    pub unpriced: Vec<String>,
    /// Logged picks whose splits since listing could not be checked: left
    /// out, since a split would read as a loss.
    pub unverified: Vec<String>,
    /// Share of picks that rose, of the measured and the unpriced picks.
    pub hit_rate: Option<f64>,
    /// Share of picks that beat the benchmark, of the picks with a
    /// benchmark comparison and the unpriced picks that would have had one.
    pub beat_rate: Option<f64>,
    pub mean_return: Option<f64>,
    pub median_return: Option<f64>,
    pub mean_excess: Option<f64>,
    pub median_excess: Option<f64>,
    /// The figures by scope (index, cap tier), when the window holds lists
    /// of more than one; empty otherwise. A stock listed in two scopes
    /// counts once in the totals above and in each scope's summary, from its
    /// first listing in that scope.
    pub scopes: Vec<ScopeSummary>,
    pub methodologies: Vec<String>,
}

fn mean(v: &[f64]) -> Option<f64> {
    (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64)
}

fn median(v: &[f64]) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    let n = s.len();
    Some(if n % 2 == 1 {
        s[n / 2]
    } else {
        (s[n / 2 - 1] + s[n / 2]) / 2.0
    })
}

/// What a review compares with: the benchmark's name and its level now.
#[derive(Debug, Clone, Copy)]
pub struct Benchmark<'a> {
    pub name: &'a str,
    pub now: Option<f64>,
}

/// Which logged picks a review takes.
#[derive(Debug, Clone, Copy)]
pub struct Window<'a> {
    pub market: &'a str,
    pub horizon: &'a str,
    /// Lists logged on or after this date.
    pub since: NaiveDate,
    /// Only picks ranked this high or better in their list, each measured
    /// from the first day it was; `None` takes every logged pick.
    pub top: Option<usize>,
}

/// A stock's splits and bonus issues: (date, shares per share).
pub type Splits = Vec<(NaiveDate, f64)>;

/// What a review measures the picks with.
#[derive(Debug, Clone, Copy)]
pub struct Observed<'a> {
    /// Current price by symbol.
    pub prices: &'a HashMap<String, f64>,
    /// The session date of each current price; `today` when absent.
    pub quote_dates: &'a HashMap<String, NaiveDate>,
    /// For a pick without a current price: its last daily close on or after
    /// the day it was listed, with that close's date.
    pub last_closes: &'a HashMap<String, (NaiveDate, f64)>,
    /// Each stock's splits and bonus issues since its first listing in the
    /// window, as (date, shares per share): (d, 2.0) for a 2-for-1 split.
    /// `None` when they could not be checked; a symbol without an entry has
    /// had none. A listing counts the ones after its own date.
    pub splits: &'a HashMap<String, Option<Splits>>,
    /// The benchmark's daily closes, for the picks measured at a last close.
    pub benchmark_closes: &'a [(NaiveDate, f64)],
}

/// Measure the `pick` entries of `market` logged on or after `since`, each
/// from its first listing in the window, with `prices` (current price by
/// symbol) and `splits` (see [`Observed::splits`]).
///
/// Each leg compares matching observations: the benchmark's live level
/// logged with the list against its live level now, next to the pick's
/// live prices. A pick without a logged level, or a review without a live
/// level now, has no benchmark comparison rather than a mismatched one.
#[allow(clippy::too_many_arguments)]
pub fn review(
    entries: &[Entry],
    market: &str,
    horizon: &str,
    since: NaiveDate,
    today: NaiveDate,
    prices: &HashMap<String, f64>,
    splits: &HashMap<String, Option<f64>>,
    benchmark: Option<Benchmark>,
) -> Review {
    // A factor "since the listing" applies to every listing of the stock:
    // dated after any of them.
    let splits: HashMap<String, Option<Splits>> = splits
        .iter()
        .map(|(s, f)| (s.clone(), f.map(|f| vec![(NaiveDate::MAX, f)])))
        .collect();
    measure(
        entries,
        Window {
            market,
            horizon,
            since,
            top: None,
        },
        today,
        Observed {
            prices,
            quote_dates: &HashMap::new(),
            last_closes: &HashMap::new(),
            splits: &splits,
            benchmark_closes: &[],
        },
        benchmark,
    )
}

/// What became of one listing in a review.
enum Outcome {
    Measured(Row),
    /// No price at all; `true` when it would have had a benchmark comparison.
    Unpriced(bool),
    /// Splits since listing could not be checked.
    Unverified,
}

/// The first listing of each stock among `entries` (the earliest date; on
/// one date, the first logged).
fn first_listings<'e>(entries: impl Iterator<Item = &'e Entry>) -> Vec<&'e Entry> {
    let mut first: Vec<&Entry> = Vec::new();
    for e in entries {
        match first.iter_mut().find(|f| f.symbol == e.symbol) {
            Some(f) if e.date < f.date => *f = e,
            Some(_) => {}
            None => first.push(e),
        }
    }
    first
}

/// Measure one listing `e` from its own date and logged price.
fn outcome(e: &Entry, today: NaiveDate, seen: &Observed, benchmark: Option<Benchmark>) -> Outcome {
    let bench_now = benchmark.and_then(|b| b.now.filter(|p| *p > 0.0));
    let bench_then = e.benchmark_price.filter(|p| *p > 0.0);
    // The live price now, else the last daily close since listing.
    let live = seen.prices.get(&e.symbol).copied().filter(|p| *p > 0.0);
    let last = seen
        .last_closes
        .get(&e.symbol)
        .copied()
        .filter(|(d, p)| *p > 0.0 && *d >= e.date);
    let (price, last_close_on) = match (live, last) {
        (Some(p), _) => (p, None),
        (None, Some((d, p))) => (p, Some(d)),
        (None, None) => (0.0, None),
    };
    if price <= 0.0 || e.price <= 0.0 {
        return Outcome::Unpriced(bench_then.is_some() && bench_now.is_some());
    }
    // A 2-for-1 split halves the price without a loss: compare on the
    // shares a listed share became after this listing's date.
    let factor = match seen.splits.get(&e.symbol) {
        None => 1.0,
        Some(Some(events)) if events.iter().all(|(_, r)| *r > 0.0) => events
            .iter()
            .filter(|(d, _)| *d > e.date)
            .map(|(_, r)| r)
            .product::<f64>(),
        Some(_) => return Outcome::Unverified,
    };
    let ret = price * factor / e.price - 1.0;
    let bench = match last_close_on {
        // A live price now: the benchmark's live level now.
        None => bench_now
            .zip(bench_then)
            .map(|(now, then)| now / then - 1.0),
        // A last close: the benchmark's close that day (or the session
        // before), never one from before the pick was listed.
        Some(day) => benchmark.and(bench_then).and_then(|then| {
            let &(d, close) = seen
                .benchmark_closes
                .iter()
                .rev()
                .find(|(d, c)| *d <= day && *c > 0.0)?;
            (d >= e.date).then(|| close / then - 1.0)
        }),
    };
    let end_date = last_close_on
        .or_else(|| seen.quote_dates.get(&e.symbol).copied())
        .unwrap_or(today);
    Outcome::Measured(Row {
        symbol: e.symbol.clone(),
        scope: e.universe.clone(),
        picked_on: e.date,
        days: (end_date - e.date).num_days(),
        rank: e.rank,
        score: e.score,
        entry_price: e.price,
        price,
        currency: e.currency.clone(),
        return_pct: ret,
        benchmark_pct: bench,
        excess_pct: bench.map(|b| ret - b),
        last_close_on,
    })
}

/// [`review`] over a [`Window`] with everything [`Observed`]: each quote's
/// own session date for that pick's elapsed `days` (else `today`), and for
/// a pick without a current quote its last daily close, the benchmark then
/// measured from its logged level to its close on that day.
pub fn measure(
    entries: &[Entry],
    window: Window,
    today: NaiveDate,
    seen: Observed,
    benchmark: Option<Benchmark>,
) -> Review {
    let qualifying: Vec<&Entry> = entries
        .iter()
        .filter(|e| {
            e.kind == "pick"
                && e.market == window.market
                && e.horizon == window.horizon
                && e.date >= window.since
                && window.top.is_none_or(|n| e.rank <= n)
        })
        .collect();
    // The totals count each stock once, from its first listing in any scope.
    let first = first_listings(qualifying.iter().copied());
    let mut rows = Vec::new();
    // (symbol, whether it would have had a benchmark comparison)
    let mut unpriced: Vec<(String, bool)> = Vec::new();
    let mut unverified: Vec<String> = Vec::new();
    let mut methodologies: Vec<String> = Vec::new();
    for e in &first {
        if !methodologies.contains(&e.methodology) {
            methodologies.push(e.methodology.clone());
        }
        match outcome(e, today, &seen, benchmark) {
            Outcome::Measured(row) => rows.push(row),
            Outcome::Unpriced(comparable) => unpriced.push((e.symbol.clone(), comparable)),
            Outcome::Unverified => unverified.push(e.symbol.clone()),
        }
    }
    rows.sort_by(|a, b| {
        a.picked_on
            .cmp(&b.picked_on)
            .then_with(|| a.rank.cmp(&b.rank))
    });
    let share = |n: usize, d: usize| (d > 0).then(|| n as f64 / d as f64);
    let returns: Vec<f64> = rows.iter().map(|r| r.return_pct).collect();
    let excess: Vec<f64> = rows.iter().filter_map(|r| r.excess_pct).collect();
    // An unpriced pick stays in the denominators: nothing shows it rose.
    let unpriced_benchmarked = unpriced.iter().filter(|u| u.1).count();
    // Each scope's summary counts the stocks of that scope's lists, each
    // from its first listing there: a stock listed in two scopes counts in
    // both, at the price logged with each.
    let mut scope_names: Vec<&str> = qualifying.iter().map(|e| e.universe.as_str()).collect();
    scope_names.sort_unstable();
    scope_names.dedup();
    let scopes = if scope_names.len() > 1 {
        scope_names
            .iter()
            .map(|scope| {
                let listed =
                    first_listings(qualifying.iter().copied().filter(|e| e.universe == *scope));
                let mut r: Vec<f64> = Vec::new();
                let mut none = 0;
                for e in &listed {
                    match outcome(e, today, &seen, benchmark) {
                        Outcome::Measured(row) => r.push(row.return_pct),
                        Outcome::Unpriced(_) => none += 1,
                        Outcome::Unverified => {}
                    }
                }
                ScopeSummary {
                    scope: scope.to_string(),
                    picks: listed.len(),
                    unpriced: none,
                    hit_rate: share(r.iter().filter(|x| **x > 0.0).count(), r.len() + none),
                    mean_return: mean(&r),
                    median_return: median(&r),
                }
            })
            .collect()
    } else {
        Vec::new()
    };
    Review {
        benchmark: benchmark.map(|b| b.name.to_string()),
        since: window.since,
        top: window.top,
        picks: first.len(),
        hit_rate: share(
            returns.iter().filter(|r| **r > 0.0).count(),
            returns.len() + unpriced.len(),
        ),
        beat_rate: share(
            excess.iter().filter(|r| **r > 0.0).count(),
            excess.len() + unpriced_benchmarked,
        ),
        mean_return: mean(&returns),
        median_return: median(&returns),
        mean_excess: mean(&excess),
        median_excess: median(&excess),
        scopes,
        rows,
        unpriced: unpriced.into_iter().map(|u| u.0).collect(),
        unverified,
        methodologies,
    }
}

impl crate::output::CsvRow for Row {
    const COLUMNS: &'static [&'static str] = &[
        "symbol",
        "scope",
        "picked_on",
        "days",
        "rank",
        "score",
        "entry_price",
        "price",
        "currency",
        "return_pct",
        "benchmark_pct",
        "excess_pct",
        "last_close_on",
    ];
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    fn entry(date: &str, sym: &str, price: f64) -> Entry {
        Entry {
            date: d(date),
            kind: "pick".into(),
            horizon: "long".into(),
            market: "in".into(),
            universe: "India".into(),
            symbol: sym.into(),
            rank: 1,
            score: 80.0,
            price,
            currency: Some("INR".into()),
            benchmark_price: None,
            methodology: "2".into(),
            top: Some(15),
        }
    }

    #[test]
    fn a_rerun_on_the_same_day_is_not_logged_twice() {
        let mut log = vec![entry("2026-01-05", "A.NS", 100.0)];
        let added = merge(
            &mut log,
            vec![
                entry("2026-01-05", "A.NS", 101.0),
                entry("2026-01-06", "A.NS", 102.0),
            ],
        );
        assert_eq!(added, 1);
        assert_eq!(log.len(), 2);
    }

    /// A same-day re-run that moves a stock from rank 20 to rank 2 is a new
    /// observation: `picks review --top 15` must see the rank-2 listing.
    #[test]
    fn a_return_to_an_earlier_rank_is_logged_last() {
        let at = |rank: u32| {
            let mut e = entry("2026-01-05", "A.NS", 100.0 + rank as f64);
            e.rank = rank as _;
            e
        };
        let mut log = Vec::new();
        assert_eq!(merge(&mut log, vec![at(1)]), 1);
        assert_eq!(merge(&mut log, vec![at(2)]), 1);
        // Back at rank 1: a new observation, so the latest rank is 1.
        assert_eq!(merge(&mut log, vec![at(1)]), 1);
        assert_eq!(log.last().map(|e| e.rank), Some(1));
        // Repeating the latest rank is still a duplicate.
        assert_eq!(merge(&mut log, vec![at(1)]), 0);
        assert_eq!(log.len(), 3);
    }

    #[test]
    fn a_same_day_observation_at_another_rank_is_kept() {
        let mut deep = entry("2026-01-05", "A.NS", 100.0);
        deep.rank = 20;
        let mut log = vec![deep];
        let mut high = entry("2026-01-05", "A.NS", 101.0);
        high.rank = 2;
        assert_eq!(merge(&mut log, vec![high.clone()]), 1);
        // The identical re-run is still not logged twice.
        assert_eq!(merge(&mut log, vec![high]), 0);
        assert_eq!(log.len(), 2);
        let prices = HashMap::from([("A.NS".to_string(), 111.1)]);
        let r = measure(
            &log,
            Window {
                market: "in",
                horizon: "long",
                since: d("2026-01-01"),
                top: Some(15),
            },
            d("2026-03-02"),
            Observed {
                prices: &prices,
                quote_dates: &HashMap::new(),
                last_closes: &HashMap::new(),
                splits: &HashMap::new(),
                benchmark_closes: &[],
            },
            None,
        );
        assert_eq!(r.rows.len(), 1, "{r:?}");
        assert_eq!((r.rows[0].rank, r.rows[0].entry_price), (2, 101.0));
    }

    #[test]
    fn review_measures_each_pick_from_its_first_listing() {
        let log = vec![
            entry("2026-01-05", "A.NS", 100.0),
            entry("2026-02-02", "A.NS", 130.0),
            entry("2026-01-05", "B.NS", 50.0),
            entry("2026-01-05", "GONE.NS", 10.0),
            // Before the window: ignored.
            entry("2025-06-01", "OLD.NS", 10.0),
        ];
        let prices = HashMap::from([
            ("A.NS".to_string(), 120.0),
            ("B.NS".to_string(), 45.0),
            ("OLD.NS".to_string(), 20.0),
        ]);
        // Each list was logged with the index at 20,000; it is 21,000 now.
        let log: Vec<Entry> = log
            .into_iter()
            .map(|mut e| {
                e.benchmark_price = Some(20_000.0);
                e
            })
            .collect();
        let r = review(
            &log,
            "in",
            "long",
            d("2026-01-01"),
            d("2026-03-02"),
            &prices,
            &HashMap::new(),
            Some(Benchmark {
                name: "NIFTY 50",
                now: Some(21_000.0),
            }),
        );
        assert_eq!(r.rows.len(), 2);
        assert_eq!(r.unpriced, ["GONE.NS"]);
        let a = &r.rows[0];
        assert_eq!(a.symbol, "A.NS");
        assert_eq!(a.picked_on, d("2026-01-05"));
        assert!((a.return_pct - 0.20).abs() < 1e-9);
        assert!((a.benchmark_pct.unwrap() - 0.05).abs() < 1e-9);
        assert!((a.excess_pct.unwrap() - 0.15).abs() < 1e-9);
        assert_eq!(a.days, 56);
        // A up 20%, B down 10%, GONE unpriced: one of three rose and beat
        // the index (GONE is not known to have done either).
        assert_eq!(r.picks, 3);
        assert!((r.hit_rate.unwrap() - 1.0 / 3.0).abs() < 1e-9);
        assert!((r.beat_rate.unwrap() - 1.0 / 3.0).abs() < 1e-9);
        // The mean and median are of the two measured picks.
        assert!((r.mean_return.unwrap() - 0.05).abs() < 1e-9);
        assert!((r.median_excess.unwrap() - 0.0).abs() < 1e-9);
    }

    #[test]
    fn a_split_is_not_a_loss_and_an_unknown_split_is_left_out() {
        let log = vec![
            entry("2026-01-05", "SPLIT.NS", 100.0),
            entry("2026-01-05", "UNKNOWN.NS", 100.0),
        ];
        let prices = HashMap::from([
            ("SPLIT.NS".to_string(), 55.0),
            ("UNKNOWN.NS".to_string(), 55.0),
        ]);
        let splits = HashMap::from([
            ("SPLIT.NS".to_string(), Some(2.0)),
            ("UNKNOWN.NS".to_string(), None),
        ]);
        let r = review(
            &log,
            "in",
            "long",
            d("2026-01-01"),
            d("2026-03-02"),
            &prices,
            &splits,
            None,
        );
        assert_eq!(r.rows.len(), 1);
        assert!((r.rows[0].return_pct - 0.10).abs() < 1e-9);
        assert_eq!(r.unverified, ["UNKNOWN.NS"]);
    }

    #[test]
    fn the_benchmark_leg_uses_the_level_logged_with_the_pick() {
        let mut e = entry("2026-03-02", "A.NS", 100.0);
        e.benchmark_price = Some(20_000.0);
        let prices = HashMap::from([("A.NS".to_string(), 101.0)]);
        // Same day: the daily close would compare with itself (0%); the
        // levels logged and now show the index's own move.
        let r = review(
            &[e],
            "in",
            "long",
            d("2026-03-01"),
            d("2026-03-02"),
            &prices,
            &HashMap::new(),
            Some(Benchmark {
                name: "NIFTY 50",
                now: Some(20_200.0),
            }),
        );
        assert!((r.rows[0].benchmark_pct.unwrap() - 0.01).abs() < 1e-9);
        assert!(r.rows[0].excess_pct.unwrap().abs() < 1e-9);
    }

    #[test]
    fn no_benchmark_comparison_without_matched_levels() {
        // Logged without the index level: no mismatched comparison.
        let prices = HashMap::from([("A.NS".to_string(), 110.0)]);
        let r = review(
            &[entry("2026-01-05", "A.NS", 100.0)],
            "in",
            "long",
            d("2026-01-01"),
            d("2026-03-02"),
            &prices,
            &HashMap::new(),
            Some(Benchmark {
                name: "NIFTY 50",
                now: Some(21_000.0),
            }),
        );
        assert_eq!(r.rows[0].benchmark_pct, None);
        assert!((r.rows[0].return_pct - 0.10).abs() < 1e-9);
    }

    /// Nine picks up 5% and one without a price: the record does not read
    /// 100% rose.
    #[test]
    fn an_unpriced_pick_stays_in_the_hit_rate() {
        let mut log: Vec<Entry> = (0..9)
            .map(|n| entry("2026-01-05", &format!("UP{n}.NS"), 100.0))
            .collect();
        log.push(entry("2026-01-05", "GONE.NS", 100.0));
        let prices: HashMap<String, f64> = (0..9).map(|n| (format!("UP{n}.NS"), 105.0)).collect();
        let r = review(
            &log,
            "in",
            "long",
            d("2026-01-01"),
            d("2026-03-02"),
            &prices,
            &HashMap::new(),
            None,
        );
        assert_eq!(r.unpriced, ["GONE.NS"]);
        assert_eq!(r.picks, 10);
        assert_eq!(r.hit_rate, Some(0.9), "{r:?}");
        // The mean and median need a figure: the nine measured picks.
        assert!((r.mean_return.unwrap() - 0.05).abs() < 1e-9);
        assert!((r.median_return.unwrap() - 0.05).abs() < 1e-9);
    }

    /// A delisted pick with daily history is measured at its last close, and
    /// the benchmark at its close the same day.
    #[test]
    fn a_pick_without_a_quote_is_measured_at_its_last_close() {
        let mut log: Vec<Entry> = (0..9)
            .map(|n| entry("2026-01-05", &format!("UP{n}.NS"), 100.0))
            .collect();
        log.push(entry("2026-01-05", "GONE.NS", 100.0));
        for e in &mut log {
            e.benchmark_price = Some(20_000.0);
        }
        let prices: HashMap<String, f64> = (0..9).map(|n| (format!("UP{n}.NS"), 105.0)).collect();
        let last_closes = HashMap::from([("GONE.NS".to_string(), (d("2026-02-10"), 10.0))]);
        let bench = [
            (d("2026-02-09"), 20_100.0),
            (d("2026-02-10"), 20_200.0),
            (d("2026-02-11"), 20_300.0),
        ];
        let r = measure(
            &log,
            Window {
                market: "in",
                horizon: "long",
                since: d("2026-01-01"),
                top: None,
            },
            d("2026-03-02"),
            Observed {
                prices: &prices,
                quote_dates: &HashMap::new(),
                last_closes: &last_closes,
                splits: &HashMap::new(),
                benchmark_closes: &bench,
            },
            Some(Benchmark {
                name: "NIFTY 50",
                now: Some(21_000.0),
            }),
        );
        assert!(r.unpriced.is_empty());
        assert_eq!(r.rows.len(), 10);
        assert_eq!(r.hit_rate, Some(0.9));
        // Nine at +5%, one at −90%: mean −4.5%, not +5%.
        assert!((r.mean_return.unwrap() + 0.045).abs() < 1e-9, "{r:?}");
        let gone = r.rows.iter().find(|r| r.symbol == "GONE.NS").unwrap();
        assert_eq!(gone.last_close_on, Some(d("2026-02-10")));
        assert_eq!(gone.days, 36);
        assert!((gone.return_pct + 0.9).abs() < 1e-9);
        // The index from its logged level to its close on 10 Feb: +1%.
        assert!((gone.benchmark_pct.unwrap() - 0.01).abs() < 1e-9);
        // The others run to the live level now: +5%, no excess.
        let up = r.rows.iter().find(|r| r.symbol == "UP0.NS").unwrap();
        assert_eq!(up.last_close_on, None);
        assert!(up.excess_pct.unwrap().abs() < 1e-9);
        assert_eq!(r.beat_rate, Some(0.0));
        assert!(r.scopes.is_empty());
    }

    /// The unpriced pick counts against the beat rate only when it would
    /// have had a benchmark comparison.
    #[test]
    fn an_unpriced_pick_counts_in_the_beat_rate_when_comparable() {
        let mut log = vec![
            entry("2026-01-05", "UP.NS", 100.0),
            entry("2026-01-05", "GONE.NS", 100.0),
        ];
        for e in &mut log {
            e.benchmark_price = Some(20_000.0);
        }
        let prices = HashMap::from([("UP.NS".to_string(), 110.0)]);
        let bench = Some(Benchmark {
            name: "NIFTY 50",
            now: Some(20_200.0),
        });
        let r = review(
            &log,
            "in",
            "long",
            d("2026-01-01"),
            d("2026-03-02"),
            &prices,
            &HashMap::new(),
            bench,
        );
        assert_eq!((r.hit_rate, r.beat_rate), (Some(0.5), Some(0.5)));
        // No benchmark level now: no beat rate at all, unpriced or not.
        let r = review(
            &log,
            "in",
            "long",
            d("2026-01-01"),
            d("2026-03-02"),
            &prices,
            &HashMap::new(),
            None,
        );
        assert_eq!((r.hit_rate, r.beat_rate), (Some(0.5), None));
    }

    /// `--top N` keeps the picks ranked N or better, each from the first day
    /// it was; scopes are summarised apart.
    #[test]
    fn review_filters_by_rank_and_groups_by_scope() {
        let mut deep = entry("2026-01-05", "DEEP.NS", 100.0);
        deep.rank = 40;
        deep.top = None;
        let mut later = entry("2026-01-05", "LATER.NS", 100.0);
        later.rank = 30;
        let mut later_top = entry("2026-02-02", "LATER.NS", 120.0);
        later_top.rank = 2;
        let mut small = entry("2026-01-05", "SMALL.NS", 100.0);
        small.universe = "India (small cap)".into();
        let log = vec![
            entry("2026-01-05", "TOP.NS", 100.0),
            deep,
            later,
            later_top,
            small,
            entry("2026-01-05", "GONE.NS", 100.0),
        ];
        let prices = HashMap::from([
            ("TOP.NS".to_string(), 110.0),
            ("DEEP.NS".to_string(), 90.0),
            ("LATER.NS".to_string(), 126.0),
            ("SMALL.NS".to_string(), 80.0),
        ]);
        let window = |top| Window {
            market: "in",
            horizon: "long",
            since: d("2026-01-01"),
            top,
        };
        let seen = Observed {
            prices: &prices,
            quote_dates: &HashMap::new(),
            last_closes: &HashMap::new(),
            splits: &HashMap::new(),
            benchmark_closes: &[],
        };
        let all = measure(&log, window(None), d("2026-03-02"), seen, None);
        assert_eq!(all.picks, 5);
        let later = all.rows.iter().find(|r| r.symbol == "LATER.NS").unwrap();
        assert_eq!((later.rank, later.entry_price), (30, 100.0));

        let top = measure(&log, window(Some(15)), d("2026-03-02"), seen, None);
        assert_eq!(top.top, Some(15));
        assert_eq!(top.picks, 4);
        assert!(top.rows.iter().all(|r| r.symbol != "DEEP.NS"));
        // LATER made the top 15 on 2 Feb: measured from there (+5%).
        let later = top.rows.iter().find(|r| r.symbol == "LATER.NS").unwrap();
        assert_eq!(later.picked_on, d("2026-02-02"));
        assert!((later.return_pct - 0.05).abs() < 1e-9);

        assert_eq!(top.scopes.len(), 2);
        let india = &top.scopes[0];
        assert_eq!(india.scope, "India");
        assert_eq!((india.picks, india.unpriced), (3, 1));
        // TOP +10%, LATER +5%, GONE unpriced: two of three rose.
        assert!((india.hit_rate.unwrap() - 2.0 / 3.0).abs() < 1e-9);
        assert!((india.mean_return.unwrap() - 0.075).abs() < 1e-9);
        let small = &top.scopes[1];
        assert_eq!(small.scope, "India (small cap)");
        assert_eq!((small.picks, small.hit_rate), (1, Some(0.0)));
    }

    /// A stock listed first in one scope and later in another counts once in
    /// the totals, but in each scope's summary from that scope's own first
    /// listing.
    #[test]
    fn a_stock_in_two_scopes_counts_in_each_scope_summary() {
        let mut later = entry("2026-02-02", "A.NS", 120.0);
        later.universe = "NIFTY 50".into();
        let log = vec![
            entry("2026-01-05", "A.NS", 100.0),
            entry("2026-01-05", "B.NS", 100.0),
            later,
        ];
        let prices = HashMap::from([("A.NS".to_string(), 132.0), ("B.NS".to_string(), 90.0)]);
        let r = review(
            &log,
            "in",
            "long",
            d("2026-01-01"),
            d("2026-03-02"),
            &prices,
            &HashMap::new(),
            None,
        );
        // Totals: two stocks, A from its first listing (+32%).
        assert_eq!(r.picks, 2);
        let a = r.rows.iter().find(|r| r.symbol == "A.NS").unwrap();
        assert_eq!((a.scope.as_str(), a.entry_price), ("India", 100.0));
        assert_eq!(r.scopes.len(), 2, "{r:?}");
        let india = r.scopes.iter().find(|s| s.scope == "India").unwrap();
        assert_eq!(india.picks, 2);
        // A +32%, B −10%.
        assert!(
            (india.mean_return.unwrap() - 0.11).abs() < 1e-9,
            "{india:?}"
        );
        let nifty = r.scopes.iter().find(|s| s.scope == "NIFTY 50").unwrap();
        assert_eq!((nifty.picks, nifty.unpriced), (1, 0));
        // A from its NIFTY 50 listing at 120: +10%.
        assert!(
            (nifty.mean_return.unwrap() - 0.10).abs() < 1e-9,
            "{nifty:?}"
        );
        assert_eq!(nifty.hit_rate, Some(1.0));
    }

    /// Each listing counts only the splits after its own date: a 2-for-1
    /// split between a stock's India and NIFTY 50 listings doubles the first
    /// and leaves the second alone.
    #[test]
    fn each_listing_counts_the_splits_after_its_own_date() {
        let mut later = entry("2026-02-02", "A.NS", 60.0);
        later.universe = "NIFTY 50".into();
        let log = vec![
            entry("2026-01-05", "A.NS", 100.0),
            entry("2026-01-05", "B.NS", 100.0),
            later,
        ];
        let prices = HashMap::from([("A.NS".to_string(), 66.0), ("B.NS".to_string(), 100.0)]);
        let splits = HashMap::from([("A.NS".to_string(), Some(vec![(d("2026-01-20"), 2.0)]))]);
        let r = measure(
            &log,
            Window {
                market: "in",
                horizon: "long",
                since: d("2026-01-01"),
                top: None,
            },
            d("2026-03-02"),
            Observed {
                prices: &prices,
                quote_dates: &HashMap::new(),
                last_closes: &HashMap::new(),
                splits: &splits,
                benchmark_closes: &[],
            },
            None,
        );
        // Totals: A from 100 on 5 Jan, two shares now at 66: +32%.
        let a = r.rows.iter().find(|r| r.symbol == "A.NS").unwrap();
        assert!((a.return_pct - 0.32).abs() < 1e-9, "{a:?}");
        let india = r.scopes.iter().find(|s| s.scope == "India").unwrap();
        // A +32%, B 0%.
        assert!(
            (india.mean_return.unwrap() - 0.16).abs() < 1e-9,
            "{india:?}"
        );
        // A from 60 on 2 Feb, after the split: +10%, not +120%.
        let nifty = r.scopes.iter().find(|s| s.scope == "NIFTY 50").unwrap();
        assert!(
            (nifty.mean_return.unwrap() - 0.10).abs() < 1e-9,
            "{nifty:?}"
        );
        // A split that could not be checked leaves the stock out of every
        // figure but its count.
        let unknown = HashMap::from([("A.NS".to_string(), None)]);
        let r = measure(
            &log,
            Window {
                market: "in",
                horizon: "long",
                since: d("2026-01-01"),
                top: None,
            },
            d("2026-03-02"),
            Observed {
                prices: &prices,
                quote_dates: &HashMap::new(),
                last_closes: &HashMap::new(),
                splits: &unknown,
                benchmark_closes: &[],
            },
            None,
        );
        assert_eq!(r.unverified, ["A.NS"]);
        let nifty = r.scopes.iter().find(|s| s.scope == "NIFTY 50").unwrap();
        assert_eq!((nifty.picks, nifty.mean_return), (1, None));
    }

    #[test]
    fn rows_serialize_every_csv_column() {
        let r = review(
            &[entry("2026-01-05", "A.NS", 100.0)],
            "in",
            "long",
            d("2026-01-01"),
            d("2026-03-02"),
            &HashMap::from([("A.NS".to_string(), 110.0)]),
            &HashMap::new(),
            None,
        );
        let (missing, extra) = crate::output::missing_columns(&r.rows[0]);
        assert!(
            missing.is_empty() && extra.is_empty(),
            "{missing:?} {extra:?}"
        );
    }

    #[test]
    fn entries_logged_before_the_top_field_still_load() {
        let old = r#"[{"date":"2026-01-05","kind":"pick","market":"in","universe":"India",
            "symbol":"A.NS","rank":1,"score":80.0,"price":100.0,"currency":"INR",
            "methodology":"2"}]"#;
        let log: Vec<Entry> = serde_json::from_str(old).unwrap();
        assert_eq!(log[0].top, None);
        assert_eq!(log[0].horizon, "long");
        let json = serde_json::to_string(&log[0]).unwrap();
        assert!(!json.contains("\"top\""), "{json}");
    }

    #[test]
    fn periods_parse() {
        assert_eq!(parse_days("90d"), Ok(90));
        assert_eq!(parse_days("12w"), Ok(84));
        assert_eq!(parse_days("6m"), Ok(180));
        assert_eq!(parse_days("1y"), Ok(365));
        assert_eq!(parse_days("30"), Ok(30));
        assert!(parse_days("0d").is_err());
        assert!(parse_days("soon").is_err());
        assert!(parse_days("11767034y").is_err(), "overflow is rejected");
        assert!(parse_days("1000000000d").is_err());
        assert_eq!(parse_days("10y"), Ok(3_650));
    }
}
