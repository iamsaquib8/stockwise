//! The computed `screen` fields: technical setups from a year of daily bars,
//! and the quant frameworks (Piotroski F-score, Altman Z, earnings yield,
//! multi-year returns and growth) from the annual statements
//! `results --annual` reads.
//!
//! Pure functions over data already fetched, so each is tested offline. A
//! value whose inputs are missing is `None`: it is never estimated, and the
//! screen counts the stock as missing data.

use crate::api::DatedBar;
use crate::results::{self, ResultPeriod};
use chrono::NaiveDate;

// ───────────────────────────────────────────────────────────────
// Technical setups
// ───────────────────────────────────────────────────────────────

/// The fast moving average of the golden and death cross, in sessions.
pub const FAST_DMA: usize = 50;
/// The slow moving average of the golden and death cross, in sessions.
pub const SLOW_DMA: usize = 200;
/// How many of the latest sessions `golden_cross` and `death_cross` look at.
pub const CROSS_SESSIONS: usize = 5;
/// Sessions over which `dma200_change_1m` measures the 200-day average (a month).
pub const SLOPE_SESSIONS: usize = 21;
/// NR7: the narrowest range of this many sessions.
pub const NR_SESSIONS: usize = 7;

/// Mean of `closes[end + 1 - period..=end]`.
fn sma_at(closes: &[f64], period: usize, end: usize) -> Option<f64> {
    if period == 0 || end >= closes.len() || end + 1 < period {
        return None;
    }
    Some(closes[end + 1 - period..=end].iter().sum::<f64>() / period as f64)
}

/// Whether the 50-day average of `closes` (oldest first) crossed the
/// 200-day one within the last [`CROSS_SESSIONS`] sessions and is still on
/// the new side: above for `up` (a golden cross), below otherwise (a death
/// cross). A cross is a session where the 50-day is on that side and was not
/// the session before. `None` when `closes` is too short for both averages
/// over that span.
pub fn dma_cross(closes: &[f64], up: bool) -> Option<bool> {
    let n = closes.len();
    if n < SLOW_DMA + CROSS_SESSIONS {
        return None;
    }
    let gap = |i: usize| Some(sma_at(closes, FAST_DMA, i)? - sma_at(closes, SLOW_DMA, i)?);
    let side = |d: f64| if up { d > 0.0 } else { d < 0.0 };
    if !side(gap(n - 1)?) {
        return Some(false);
    }
    for i in n - CROSS_SESSIONS..n {
        if !side(gap(i - 1)?) && side(gap(i)?) {
            return Some(true);
        }
    }
    Some(false)
}

/// Percent change of the 200-day average over the last [`SLOPE_SESSIONS`]
/// sessions of `closes`: above zero while it rises.
pub fn dma200_change(closes: &[f64]) -> Option<f64> {
    let n = closes.len();
    if n < SLOW_DMA + SLOPE_SESSIONS {
        return None;
    }
    let now = sma_at(closes, SLOW_DMA, n - 1)?;
    let then = sma_at(closes, SLOW_DMA, n - 1 - SLOPE_SESSIONS)?;
    (then > 0.0).then(|| (now / then - 1.0) * 100.0)
}

/// High less low of a bar that has both.
fn range(b: &DatedBar) -> Option<f64> {
    let (h, l) = (b.high?, b.low?);
    (h >= l).then_some(h - l)
}

/// NR7: the last bar's high-low range is narrower than each of the six
/// before it. `None` when one of the seven lacks a high or a low.
pub fn nr7(bars: &[DatedBar]) -> Option<bool> {
    let n = bars.len();
    if n < NR_SESSIONS {
        return None;
    }
    let last = range(&bars[n - 1])?;
    let mut narrowest = true;
    for b in &bars[n - NR_SESSIONS..n - 1] {
        narrowest &= last < range(b)?;
    }
    Some(narrowest)
}

/// Inside bar: the last bar's high and low lie within the bar before's, and
/// its range is narrower.
pub fn inside_bar(bars: &[DatedBar]) -> Option<bool> {
    let [.., prev, last] = bars else {
        return None;
    };
    let (h, l, ph, pl) = (last.high?, last.low?, prev.high?, prev.low?);
    Some(h <= ph && l >= pl && h - l < ph - pl)
}

/// The largest fall from a peak over a year of dated closes (oldest first),
/// in percent: 25 is a fall of a quarter. `None` when the closes start later
/// than a year before the last one (a recent listing), as for `change_52w`.
pub fn max_drawdown_year(dated: &[(NaiveDate, f64)]) -> Option<f64> {
    let &(first, _) = dated.first()?;
    let &(last, _) = dated.last()?;
    let year_ago = last - chrono::Duration::days(365);
    if first > year_ago + chrono::Duration::days(super::YEAR_SLACK_DAYS) {
        return None;
    }
    let closes: Vec<f64> = dated.iter().map(|(_, c)| *c).collect();
    crate::technical::max_drawdown(&closes).map(|(dd, _, _)| dd * 100.0)
}

// ───────────────────────────────────────────────────────────────
// Annual statements
// ───────────────────────────────────────────────────────────────

/// What the annual fields need besides the statements.
#[derive(Clone, Copy, Debug)]
pub struct AnnualCtx<'a> {
    pub today: NaiveDate,
    /// Market capitalisation as Yahoo gives it: in the major unit of the
    /// listing currency (a `GBp` stock's cap is in pounds).
    pub market_cap: Option<f64>,
    /// The listing currency (`INR`, `USD`, `GBp`).
    pub currency: Option<&'a str>,
    /// A bank, lender or insurer: no Altman Z and no earnings yield, whose
    /// enterprise value and working capital mean something else there.
    pub financial: bool,
}

/// Two fiscal years in a row: about a year apart, allowing 52/53-week years
/// and a year end moved by a few weeks.
fn consecutive(a: &ResultPeriod, b: &ResultPeriod) -> bool {
    (300..=430).contains(&(b.end - a.end).num_days())
}

/// The last `n` fiscal years of `annual` (oldest first) when they run in a
/// row and the latest ended within 18 months of `today`, as `roce` requires.
pub fn last_years(annual: &[ResultPeriod], n: usize, today: NaiveDate) -> Option<&[ResultPeriod]> {
    if n == 0 || annual.len() < n {
        return None;
    }
    let tail = &annual[annual.len() - n..];
    let last = tail.last()?;
    if (today - last.end).num_days() > results::ROCE_MAX_AGE_DAYS {
        return None;
    }
    tail.windows(2)
        .all(|w| consecutive(&w[0], &w[1]))
        .then_some(tail)
}

/// The lowest ROCE (percent, as `results --annual` computes it) of the last
/// `years` fiscal years; `None` unless every one of them has it.
pub fn roce_min(annual: &[ResultPeriod], years: usize, today: NaiveDate) -> Option<f64> {
    let tail = last_years(annual, years, today)?;
    results::annual_views(tail, years, false)
        .iter()
        .map(|v| v.roce_pct)
        .collect::<Option<Vec<f64>>>()?
        .into_iter()
        .reduce(f64::min)
}

/// Revenue and net-profit CAGR (percent) over three fiscal years, as the
/// `results --annual` CAGR row gives them; `None` for a stale latest year,
/// a history that does not reach three years back, or a non-positive end.
pub fn cagr_3y(annual: &[ResultPeriod], today: NaiveDate) -> (Option<f64>, Option<f64>) {
    if last_years(annual, 1, today).is_none() {
        return (None, None);
    }
    results::cagrs(annual)
        .into_iter()
        .find(|c| c.years == 3)
        .map_or((None, None), |c| (c.revenue_pct, c.pat_pct))
}

/// Fiscal years in a row, up to the latest, in which `value` rose over the
/// year before, among the years the statements reach (about four). `None`
/// when the latest year can't be compared with the one before.
pub fn up_years(
    annual: &[ResultPeriod],
    today: NaiveDate,
    value: impl Fn(&ResultPeriod) -> Option<f64>,
) -> Option<f64> {
    last_years(annual, 2, today)?;
    let mut n = 0u32;
    for w in annual.windows(2).rev() {
        if !consecutive(&w[0], &w[1]) {
            break;
        }
        match (value(&w[0]), value(&w[1])) {
            (Some(a), Some(b)) if b > a => n += 1,
            (Some(_), Some(_)) => break,
            _ if n == 0 => return None,
            _ => break,
        }
    }
    Some(f64::from(n))
}

/// Operating cash flow over net profit (percent), each summed over the last
/// `years` fiscal years; `None` unless every year has both and the profits
/// sum above zero.
pub fn cfo_to_profit(annual: &[ResultPeriod], years: usize, today: NaiveDate) -> Option<f64> {
    let tail = last_years(annual, years, today)?;
    let ocf: f64 = tail.iter().map(|p| p.ocf).sum::<Option<f64>>()?;
    let pat: f64 = tail.iter().map(|p| p.pat).sum::<Option<f64>>()?;
    (pat > 0.0).then(|| ocf / pat * 100.0)
}

/// The nine signals of Piotroski (2000), in the paper's order.
pub const PIOTROSKI_SIGNALS: [&str; 9] = [
    "ROA > 0",
    "CFO > 0",
    "ROA up",
    "CFO > net profit",
    "debt / assets down",
    "current ratio up",
    "no new shares",
    "margin up",
    "asset turnover up",
];

/// A share count up to this much higher than the year before still counts as
/// "no new shares" (employee stock options), as `scorecard` allows.
const DILUTION_TOLERANCE: f64 = 0.005;

/// The nine Piotroski signals of the latest fiscal year against the one
/// before; `None` where the statements lack an input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Piotroski {
    pub signals: [Option<bool>; 9],
}

impl Piotroski {
    /// The F-score (0-9), only when every signal has its data: a partial
    /// count is not comparable with a full one.
    pub fn score(&self) -> Option<u8> {
        self.signals.iter().map(|s| s.map(u8::from)).sum()
    }

    /// The signals that lack data.
    pub fn missing(&self) -> Vec<&'static str> {
        self.signals
            .iter()
            .zip(PIOTROSKI_SIGNALS)
            .filter(|(s, _)| s.is_none())
            .map(|(_, name)| name)
            .collect()
    }
}

fn both(a: Option<f64>, b: Option<f64>) -> Option<(f64, f64)> {
    Some((a?, b?))
}

/// The Piotroski signals of the last two fiscal years of `annual` (in a row,
/// the latest within 18 months of `today`). Ratios use year-end total assets
/// (the paper uses the start of the year), leverage is total debt over
/// assets (the paper's long-term debt is not reported apart), a firm with no
/// debt in either year keeps the leverage point, and the margin is the gross
/// margin when both years report gross profit, else the operating margin of
/// both, as `stockwise scorecard` reads them.
pub fn piotroski(annual: &[ResultPeriod], today: NaiveDate) -> Option<Piotroski> {
    let [prev, cur] = last_years(annual, 2, today)? else {
        return None;
    };
    let per_assets =
        |p: &ResultPeriod, x: Option<f64>| Some(x? / p.total_assets.filter(|a| *a > 0.0)?);
    let roa = |p: &ResultPeriod| per_assets(p, p.pat);
    let leverage = |p: &ResultPeriod| per_assets(p, p.total_debt);
    let turnover = |p: &ResultPeriod| per_assets(p, p.revenue);
    let current =
        |p: &ResultPeriod| Some(p.current_assets? / p.current_liabilities.filter(|l| *l > 0.0)?);
    let gross = |p: &ResultPeriod| Some(p.gross_profit? / p.revenue.filter(|r| *r > 0.0)?);
    let signals = [
        roa(cur).map(|r| r > 0.0),
        cur.ocf.map(|c| c > 0.0),
        both(roa(cur), roa(prev)).map(|(c, p)| c > p),
        both(cur.ocf, cur.pat).map(|(c, n)| c > n),
        match (cur.total_debt, prev.total_debt) {
            (Some(c), Some(p)) if c == 0.0 && p == 0.0 => Some(true),
            _ => both(leverage(cur), leverage(prev)).map(|(c, p)| c < p),
        },
        both(current(cur), current(prev)).map(|(c, p)| c > p),
        match (cur.shares, prev.shares) {
            (Some(c), Some(p)) if p > 0.0 => Some(c <= p * (1.0 + DILUTION_TOLERANCE)),
            _ => None,
        },
        both(gross(cur), gross(prev))
            .or_else(|| both(cur.opm(), prev.opm()))
            .map(|(c, p)| c > p),
        both(turnover(cur), turnover(prev)).map(|(c, p)| c > p),
    ];
    Some(Piotroski { signals })
}

/// The market cap of `cx` when `p` is reported in the listing currency (its
/// major unit); amounts in another currency are not converted, so the
/// fields that mix the two are left out.
fn listing_cap(p: &ResultPeriod, cx: &AnnualCtx<'_>) -> Option<f64> {
    let listing = crate::market::to_major(1.0, cx.currency?).1;
    let stated = crate::market::to_major(1.0, p.currency.as_deref()?).1;
    if !stated.eq_ignore_ascii_case(&listing) {
        return None;
    }
    cx.market_cap.filter(|m| *m > 0.0)
}

/// Altman Z (1968, public manufacturers) of the latest fiscal year:
/// `1.2 X1 + 1.4 X2 + 3.3 X3 + 0.6 X4 + 0.999 X5`, with X1 working capital,
/// X2 retained earnings, X3 EBIT and X5 revenue over total assets, and X4 the
/// market cap over total liabilities (as reported, else assets less equity).
/// Above 2.99 is the safe zone, below 1.81 distress. `None` without all five
/// ratios, for a bank or insurer, or for statements in another currency than
/// the listing's.
pub fn altman_z(annual: &[ResultPeriod], cx: &AnnualCtx<'_>) -> Option<f64> {
    if cx.financial {
        return None;
    }
    let [cur] = last_years(annual, 1, cx.today)? else {
        return None;
    };
    let mcap = listing_cap(cur, cx)?;
    let assets = cur.total_assets.filter(|a| *a > 0.0)?;
    let liabilities = cur
        .total_liabilities
        .or_else(|| cur.equity.filter(|e| assets > *e).map(|e| assets - e))
        .filter(|l| *l > 0.0)?;
    let x1 = (cur.current_assets? - cur.current_liabilities?) / assets;
    let x2 = cur.retained_earnings? / assets;
    let x3 = cur.ebit? / assets;
    let x4 = mcap / liabilities;
    let x5 = cur.revenue? / assets;
    Some(1.2 * x1 + 1.4 * x2 + 3.3 * x3 + 0.6 * x4 + 0.999 * x5)
}

/// Earnings yield (percent): EBIT of the latest fiscal year over enterprise
/// value, the market cap plus total debt less cash. `None` without debt or
/// cash on the statements, for a non-positive enterprise value, a bank or
/// insurer, or statements in another currency than the listing's.
pub fn earnings_yield(annual: &[ResultPeriod], cx: &AnnualCtx<'_>) -> Option<f64> {
    if cx.financial {
        return None;
    }
    let [cur] = last_years(annual, 1, cx.today)? else {
        return None;
    };
    let mcap = listing_cap(cur, cx)?;
    let ev = mcap + cur.total_debt? - cur.cash?;
    let ebit = cur.ebit?;
    (ev > 0.0).then(|| ebit / ev * 100.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    fn bar(high: f64, low: f64) -> DatedBar {
        DatedBar {
            high: Some(high),
            low: Some(low),
            close: (high + low) / 2.0,
            ..Default::default()
        }
    }

    // ── Technical setups ──

    /// 230 closes falling from 200 to 85, then a sharp rise: the 50-day
    /// average climbs through the falling 200-day.
    fn v_shape(rise: usize) -> Vec<f64> {
        let mut c: Vec<f64> = (0..230).map(|i| 200.0 - i as f64 * 0.5).collect();
        let bottom = *c.last().unwrap();
        c.extend((1..=rise).map(|i| bottom + i as f64 * 4.0));
        c
    }

    /// Session (index) of the first golden cross of `closes`.
    fn first_golden(closes: &[f64]) -> usize {
        (SLOW_DMA..closes.len())
            .find(|&i| {
                let g =
                    |j| sma_at(closes, FAST_DMA, j).unwrap() - sma_at(closes, SLOW_DMA, j).unwrap();
                g(i - 1) <= 0.0 && g(i) > 0.0
            })
            .expect("the series crosses")
    }

    #[test]
    fn a_golden_cross_counts_for_five_sessions() {
        let long = v_shape(60);
        let cross = first_golden(&long);
        // The cross is `cross`; the series cut just after it, and later.
        for (len, want) in [
            (cross, Some(false)),
            (cross + 1, Some(true)),
            (cross + CROSS_SESSIONS, Some(true)),
            (cross + CROSS_SESSIONS + 1, Some(false)),
        ] {
            assert_eq!(
                dma_cross(&long[..len], true),
                want,
                "{len} vs cross {cross}"
            );
            if len > cross {
                assert_eq!(dma_cross(&long[..len], false), Some(false));
            }
        }
        // Falling only: the 50-day has been below for long, no recent cross.
        let falling: Vec<f64> = (0..260).map(|i| 300.0 - i as f64).collect();
        assert_eq!(dma_cross(&falling, false), Some(false));
        assert_eq!(dma_cross(&falling, true), Some(false));
        // Too short for the 200-day average over five sessions.
        assert_eq!(dma_cross(&falling[..204], true), None);
        assert!(dma_cross(&falling[..205], true).is_some());
    }

    #[test]
    fn a_death_cross_is_the_mirror_image() {
        let up: Vec<f64> = v_shape(60).iter().map(|c| 400.0 - c).collect();
        let cross = first_golden(&v_shape(60));
        assert_eq!(dma_cross(&up[..cross + 2], false), Some(true));
        assert_eq!(dma_cross(&up[..cross + 2], true), Some(false));
    }

    #[test]
    fn the_200_day_slope_needs_a_month_of_it() {
        let rising: Vec<f64> = (0..240).map(|i| 100.0 + i as f64).collect();
        // The 200-day mean moves by the same 21 points as the closes.
        let now = (40..240).map(|i| 100.0 + i as f64).sum::<f64>() / 200.0;
        let then = now - 21.0;
        let want = (now / then - 1.0) * 100.0;
        assert!((dma200_change(&rising).unwrap() - want).abs() < 1e-9);
        assert_eq!(dma200_change(&rising[..220]), None);
        let falling: Vec<f64> = rising.iter().rev().copied().collect();
        assert!(dma200_change(&falling).unwrap() < 0.0);
    }

    #[test]
    fn nr7_and_inside_bars_read_highs_and_lows() {
        let mut bars: Vec<DatedBar> = [10.0, 8.0, 9.0, 7.0, 6.0, 5.0]
            .iter()
            .map(|r| bar(100.0 + r / 2.0, 100.0 - r / 2.0))
            .collect();
        bars.push(bar(101.0, 99.0)); // range 2: the narrowest, and inside the 5 before
        assert_eq!(nr7(&bars), Some(true));
        assert_eq!(inside_bar(&bars), Some(true));
        // As wide as one of the six before: not NR7.
        let mut tie = bars.clone();
        tie[3] = bar(101.0, 99.0);
        assert_eq!(nr7(&tie), Some(false));
        // Above the bar before: not inside.
        let mut out = bars.clone();
        *out.last_mut().unwrap() = bar(103.0, 101.0);
        assert_eq!(inside_bar(&out), Some(false));
        // A bar without a high: unknown, never guessed.
        let mut gap = bars.clone();
        gap[2].high = None;
        assert_eq!(nr7(&gap), None);
        assert_eq!(nr7(&bars[..6]), None, "six bars are not seven");
        assert_eq!(inside_bar(&bars[..1]), None);
    }

    #[test]
    fn the_drawdown_spans_a_year() {
        let start = d("2025-11-27");
        let closes = [100.0, 120.0, 90.0, 110.0, 130.0, 117.0];
        let dated: Vec<(NaiveDate, f64)> = closes
            .iter()
            .enumerate()
            .map(|(i, c)| (start + chrono::Duration::days(i as i64 * 73), *c))
            .collect();
        // 120 to 90 is a quarter.
        assert!((max_drawdown_year(&dated).unwrap() - 25.0).abs() < 1e-9);
        // A recent listing has no one-year drawdown.
        assert_eq!(max_drawdown_year(&dated[2..]), None);
    }

    // ── Annual statements ──

    /// A fiscal year ending 31 March `year`.
    fn year(year: i32) -> ResultPeriod {
        ResultPeriod::new(d(&format!("{year}-03-31")))
    }

    /// Two fiscal years where every Piotroski signal passes but "no new
    /// shares" (the share count rose 5%) and "current ratio up" (it fell):
    /// a known F-score of 7.
    fn piotroski_pair() -> Vec<ResultPeriod> {
        let mut prev = year(2025);
        prev.revenue = Some(1_000.0);
        prev.pat = Some(80.0);
        prev.ocf = Some(90.0);
        prev.total_assets = Some(1_000.0);
        prev.total_debt = Some(300.0);
        prev.current_assets = Some(400.0);
        prev.current_liabilities = Some(200.0);
        prev.shares = Some(100.0);
        prev.gross_profit = Some(400.0);
        let mut cur = year(2026);
        cur.revenue = Some(1_200.0); // turnover 1.2 > 1.0
        cur.pat = Some(110.0); // ROA 11% > 8%
        cur.ocf = Some(150.0); // above profit
        cur.total_assets = Some(1_000.0);
        cur.total_debt = Some(250.0); // 25% < 30%
        cur.current_assets = Some(380.0); // 1.9 < 2.0: fails
        cur.current_liabilities = Some(200.0);
        cur.shares = Some(105.0); // 5% more: fails
        cur.gross_profit = Some(504.0); // 42% > 40%
        vec![prev, cur]
    }

    #[test]
    fn piotroski_scores_a_known_statement_set() {
        let today = d("2026-11-30");
        let p = piotroski(&piotroski_pair(), today).unwrap();
        assert_eq!(
            p.signals,
            [
                Some(true),
                Some(true),
                Some(true),
                Some(true),
                Some(true),
                Some(false),
                Some(false),
                Some(true),
                Some(true)
            ]
        );
        assert_eq!(p.score(), Some(7));
        assert!(p.missing().is_empty());

        // A share count within half a percent is no dilution: 8.
        let mut a = piotroski_pair();
        a[1].shares = Some(100.4);
        assert_eq!(piotroski(&a, today).unwrap().score(), Some(8));

        // No debt in either year keeps the leverage point.
        let mut free = piotroski_pair();
        free[0].total_debt = Some(0.0);
        free[1].total_debt = Some(0.0);
        assert_eq!(piotroski(&free, today).unwrap().signals[4], Some(true));

        // Without gross profit in one year, the operating margin of both.
        let mut op = piotroski_pair();
        op[0].gross_profit = None;
        op[0].operating_profit = Some(150.0); // 15%
        op[1].operating_profit = Some(170.0); // 14.2%: down
        assert_eq!(piotroski(&op, today).unwrap().signals[7], Some(false));
    }

    #[test]
    fn piotroski_is_reported_missing_not_guessed() {
        let today = d("2026-11-30");
        let mut a = piotroski_pair();
        a[1].current_assets = None;
        a[0].shares = None;
        let p = piotroski(&a, today).unwrap();
        assert_eq!(p.score(), None, "a partial count is no F-score");
        assert_eq!(p.missing(), ["current ratio up", "no new shares"]);
        // One year is not two; a stale latest year or a gap is not a pair.
        assert_eq!(piotroski(&a[1..], today), None);
        assert_eq!(piotroski(&piotroski_pair(), d("2027-12-31")), None);
        let mut gap = piotroski_pair();
        gap[0].end = d("2024-03-31");
        assert_eq!(piotroski(&gap, today), None);
    }

    fn ctx(currency: &'static str, mcap: f64) -> AnnualCtx<'static> {
        AnnualCtx {
            today: d("2026-11-30"),
            market_cap: Some(mcap),
            currency: Some(currency),
            financial: false,
        }
    }

    fn altman_year() -> ResultPeriod {
        let mut p = year(2026);
        p.currency = Some("INR".into());
        p.total_assets = Some(1_000.0);
        p.current_assets = Some(500.0);
        p.current_liabilities = Some(300.0);
        p.retained_earnings = Some(300.0);
        p.ebit = Some(150.0);
        p.total_liabilities = Some(400.0);
        p.revenue = Some(1_500.0);
        p.total_debt = Some(200.0);
        p.cash = Some(50.0);
        p
    }

    #[test]
    fn altman_z_needs_all_five_ratios_in_one_currency() {
        let a = [altman_year()];
        // X1 0.2, X2 0.3, X3 0.15, X4 1600/400 = 4, X5 1.5.
        let want = 1.2 * 0.2 + 1.4 * 0.3 + 3.3 * 0.15 + 0.6 * 4.0 + 0.999 * 1.5;
        let z = altman_z(&a, &ctx("INR", 1_600.0)).unwrap();
        assert!((z - want).abs() < 1e-9, "{z} vs {want}");
        // Liabilities from the balance-sheet identity when not reported.
        let mut b = altman_year();
        b.total_liabilities = None;
        b.equity = Some(600.0);
        assert!((altman_z(&[b], &ctx("INR", 1_600.0)).unwrap() - want).abs() < 1e-9);
        // A missing ratio, another currency, a bank: no Z.
        let mut c = altman_year();
        c.retained_earnings = None;
        assert_eq!(altman_z(&[c], &ctx("INR", 1_600.0)), None);
        assert_eq!(altman_z(&a, &ctx("USD", 1_600.0)), None);
        let bank = AnnualCtx {
            financial: true,
            ..ctx("INR", 1_600.0)
        };
        assert_eq!(altman_z(&a, &bank), None);
    }

    #[test]
    fn earnings_yield_is_ebit_over_enterprise_value() {
        let a = [altman_year()];
        // EV = 1600 + 200 - 50 = 1750.
        let ey = earnings_yield(&a, &ctx("INR", 1_600.0)).unwrap();
        assert!((ey - 150.0 / 1_750.0 * 100.0).abs() < 1e-9);
        // London: pence listing, pound statements and cap.
        let mut gb = altman_year();
        gb.currency = Some("GBP".into());
        assert!(earnings_yield(&[gb], &ctx("GBp", 1_600.0)).is_some());
        // No cash line: unknown, never taken as zero.
        let mut c = altman_year();
        c.cash = None;
        assert_eq!(earnings_yield(&[c], &ctx("INR", 1_600.0)), None);
    }

    /// Four fiscal years, 2023-2026.
    fn four_years() -> Vec<ResultPeriod> {
        [
            (1_000.0, 100.0, 90.0),
            (1_100.0, 120.0, 130.0),
            (1_250.0, 115.0, 120.0),
            (1_400.0, 140.0, 150.0),
        ]
        .iter()
        .enumerate()
        .map(|(i, &(rev, pat, ocf))| {
            let mut p = year(2023 + i as i32);
            p.revenue = Some(rev);
            p.pat = Some(pat);
            p.ocf = Some(ocf);
            p.ebit = Some(rev * 0.2);
            p.total_assets = Some(1_000.0);
            p.current_liabilities = Some(200.0);
            p
        })
        .collect()
    }

    #[test]
    fn multi_year_fields_use_consecutive_recent_years() {
        let today = d("2026-11-30");
        let a = four_years();
        // ROCE = EBIT / 800: 25%, 27.5%, 31.25%, 35%; the last three's least.
        assert_eq!(roce_min(&a, 3, today), Some(27.5));
        let (rev, pat) = cagr_3y(&a, today);
        assert!((rev.unwrap() - 11.87).abs() < 0.01, "{rev:?}");
        assert!((pat.unwrap() - 11.87).abs() < 0.01, "{pat:?}");
        // Revenue rose all three years; profit fell in FY25.
        assert_eq!(up_years(&a, today, |p| p.revenue), Some(3.0));
        assert_eq!(up_years(&a, today, |p| p.pat), Some(1.0));
        // (130 + 120 + 150) / (120 + 115 + 140)
        let cfo = cfo_to_profit(&a, 3, today).unwrap();
        assert!((cfo - 400.0 / 375.0 * 100.0).abs() < 1e-9);
        // Stale, or a year short.
        assert_eq!(roce_min(&a, 3, d("2027-12-31")), None);
        assert_eq!(roce_min(&a[2..], 3, today), None);
        assert_eq!(cagr_3y(&a[1..], today), (None, None));
        // A missing latest value can't be compared.
        let mut m = four_years();
        m[3].revenue = None;
        assert_eq!(up_years(&m, today, |p| p.revenue), None);
    }
}
