//! What a backtest result means: how it compares with holding, how much of the cash it used,
//! and why orders were refused or never placed.

use crate::calendar::{LONGEST_INTRADAY_BAR_NS, is_long, trading_day, week_start};
use crate::costs::CostModel;
use crate::dividends::{self, DividendBook, DividendSummary, cash_from};
use crate::error::EngineError;
use crate::fill::first_price_ts_ns;
use crate::periods::value_starts;
use crate::replay::{ReplayConfig, ReplayResult, period_returns, push_value, return_moments};
use crate::short::{FORCED_ID, MAINTENANCE_PCT, ShortSummary};
use crate::sim::{NO_CASH, NO_SECURITY, OpenOrder};
use crate::stats::probabilistic_sharpe;
use crate::volume::VolumeEffects;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use stockwise_types::{Bar, Currency, Dividend, InstrumentId, MarketEvent, Price, Qty, Side};

const MINUTE_NS: i64 = 60 * 1_000_000_000;
const DAY_NS: i64 = 86_400 * 1_000_000_000;

/// Money put in at the first price and left alone.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Benchmark {
    /// What was held: the backtest's symbols, or the index.
    pub symbol: String,
    /// Value at the last price, uninvested cash included.
    pub final_equity: Decimal,
    /// Percentage return over the window.
    pub total_return_pct: f64,
    /// Largest peak-to-trough fall in percent (non-negative).
    pub max_drawdown_pct: f64,
    /// Fees paid to buy.
    pub total_fees: Decimal,
    /// Dividends received. They stay in cash and are not reinvested.
    pub dividends_received: Decimal,
    /// Whether the return counts dividends: as cash for a holding, reinvested for an index.
    pub includes_dividends: bool,
    /// Symbols whose share of the cash did not buy one share.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub not_bought: Vec<InstrumentId>,
    /// Value at each time `(ts_ns, equity)`.
    #[serde(skip)]
    pub equity_curve: Vec<(i64, Decimal)>,
}

/// How much of the time and of the money a strategy was invested.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Exposure {
    /// Share of the bars that ended with a position open (percent).
    pub time_in_market_pct: f64,
    /// Average share of the account in positions over every bar, idle ones included (percent).
    pub avg_cash_used_pct: f64,
    /// Positions still open at the end.
    pub open_positions: usize,
}

/// Orders refused for the same reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RefusedOrders {
    /// How many.
    pub count: usize,
    /// Why, in plain words.
    pub reason: String,
    /// The `[risk]` setting that decides it, if there is one.
    pub setting: Option<&'static str>,
}

/// The context a bare return lacks.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Assessment {
    /// The same symbols, cash, dates and costs, bought at the first open and held.
    pub buy_and_hold: Benchmark,
    /// The market index over the same dates, without costs.
    pub index: Option<Benchmark>,
    /// Why `index` is missing.
    pub index_note: Option<String>,
    /// Time and money invested.
    pub exposure: Exposure,
    /// What dividends added. `None` for crypto, which pays none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dividends: Option<DividendSummary>,
    /// [`timing_confidence`] against `buy_and_hold`. `None` when nothing traded after the first buy.
    pub timing_confidence: Option<f64>,
    /// One sentence that compares the returns.
    pub verdict: String,
    /// Refused orders, most frequent reason first.
    pub refused: Vec<RefusedOrders>,
    /// Why nothing was bought, when nothing was.
    pub no_trades_reason: Option<String>,
    /// What the strategy says it could not do, such as a signal too small for one share, and what the
    /// costs take for granted.
    pub warnings: Vec<String>,
}

/// The index to compare `ids` with, or `None` for crypto, other countries, mixed markets and
/// indices themselves.
#[must_use]
pub fn market_index(ids: &[InstrumentId]) -> Option<&'static str> {
    let index_of = |id: &InstrumentId| {
        if id.symbol().starts_with('^') {
            None
        } else if id.is_indian_market() {
            Some("^NSEI")
        } else {
            id.is_us_listing().then_some("^GSPC")
        }
    };
    let first = index_of(ids.first()?)?;
    ids.iter()
        .all(|id| index_of(id) == Some(first))
        .then_some(first)
}

/// The version of an index from [`market_index`] that counts dividends as reinvested, where a
/// free one exists. There is none for the Nifty 50.
#[must_use]
pub fn total_return_index(symbol: &str) -> Option<&'static str> {
    (symbol == "^GSPC").then_some(TOTAL_RETURN_SP500)
}

const TOTAL_RETURN_SP500: &str = "^SP500TR";

/// Everyday name of an index from [`market_index`] or [`total_return_index`], which says whether
/// dividends are in it.
#[must_use]
pub fn index_name(symbol: &str) -> &str {
    match symbol.rsplit(':').next() {
        Some(TOTAL_RETURN_SP500) => "S&P 500 with dividends",
        Some("^GSPC") => "S&P 500 without dividends",
        Some("^NSEI") => "Nifty 50 without dividends",
        _ => symbol,
    }
}

/// Whether `index` has bars for all of the dates of `events`.
#[must_use]
pub fn covers_window(index: &[Bar], events: &[MarketEvent]) -> bool {
    same_window(index.to_vec(), events).is_ok()
}

/// Whether `cost_model` is for coins alone, which pay no dividends.
#[must_use]
pub fn is_crypto(cost_model: &CostModel) -> bool {
    cost_model.name == "crypto-bps" && cost_model.others.is_empty()
}

/// The smallest part of a coin that is bought. Shares are bought whole, as every exchange allows.
const COIN_STEP: Decimal = dec!(0.00000001);

fn pct_change(from: Decimal, to: Decimal) -> f64 {
    to.checked_sub(from)
        .and_then(|d| d.checked_div(from))
        .and_then(|r| r.checked_mul(Decimal::ONE_HUNDRED))
        .and_then(|p| p.to_f64())
        .unwrap_or(0.0)
}

/// Percent below the highest value so far, one point per point of `curve` (zero or negative).
#[must_use]
pub fn drawdowns(start: Decimal, curve: &[(i64, Decimal)]) -> Vec<(i64, f64)> {
    let mut peak = start;
    curve
        .iter()
        .map(|&(ts, value)| {
            peak = peak.max(value);
            (ts, pct_change(peak, value).min(0.0))
        })
        .collect()
}

/// Split `cash` equally over the instruments in `events`, buy each at its first price with the
/// costs of `cost_model`, and hold. What does not buy a whole `step` stays in cash, and so do the
/// `dividends`. Without a `step`, coins are bought in fractions and shares whole.
fn hold(
    symbol: String,
    events: &[MarketEvent],
    dividends: &[Dividend],
    cash: Decimal,
    currency: Currency,
    cost_model: &CostModel,
    step: Option<Decimal>,
) -> Result<Benchmark, EngineError> {
    let overflow = || EngineError::Overflow("buy and hold");
    let instruments: BTreeSet<&InstrumentId> = events.iter().map(MarketEvent::instrument).collect();
    let budget = cash
        .checked_div(Decimal::from(instruments.len().max(1)))
        .ok_or_else(overflow)?;
    let mut left = cash;
    let mut total_fees = Decimal::ZERO;
    let mut dividends_received = Decimal::ZERO;
    let mut book = DividendBook::new(dividends);
    let mut held: BTreeMap<&InstrumentId, (Qty, Price)> = BTreeMap::new();
    let mut equity_curve = Vec::with_capacity(events.len());
    let starts = value_starts(&events.iter().collect::<Vec<_>>());
    let mut new = false;
    for (event, starts) in events.iter().zip(starts) {
        new |= starts;
        let id = event.instrument();
        let (first, last) = match event {
            MarketEvent::Bar(bar) => (bar.open, bar.close),
            MarketEvent::Tick(tick) => (tick.last, tick.last),
            MarketEvent::BookSnapshot(book) => {
                match book.mid().and_then(|m| Price::try_new(m).ok()) {
                    Some(mid) => (mid, mid),
                    None => continue,
                }
            }
        };
        let due = book.take_due(event);
        if let Some(entry) = held.get_mut(id) {
            let cash = cash_from(&due, entry.0.as_decimal())?;
            left = dividends::add(left, cash)?;
            dividends_received = dividends::add(dividends_received, cash)?;
            entry.1 = last;
        } else {
            let cost_model = cost_model.of(id).at(first_price_ts_ns(event));
            let coins = is_crypto(&cost_model);
            let step = step.unwrap_or(if coins { COIN_STEP } else { Decimal::ONE });
            let price = cost_model
                .try_fill_price(Side::Buy, first)
                .ok_or_else(overflow)?;
            let qty = cost_model
                .affordable(budget, price, step, currency)
                .ok_or_else(overflow)?;
            let fee = cost_model.compute_fees(Side::Buy, price, qty, Decimal::ONE, currency);
            left -= price.as_decimal() * qty.as_decimal() + fee.amount;
            total_fees += fee.amount;
            held.insert(id, (qty, last));
        }
        let within = cash_from(&book.take_within(event), held[id].0.as_decimal())?;
        left = dividends::add(left, within)?;
        dividends_received = dividends::add(dividends_received, within)?;
        let value = held.values().try_fold(left, |sum, (qty, price)| {
            sum.checked_add(qty.as_decimal().checked_mul(price.as_decimal())?)
        });
        let value = value.ok_or_else(overflow)?;
        push_value(&mut equity_curve, new, event.ts_ns(), value);
        new = false;
    }
    let final_equity = equity_curve.last().map_or(cash, |p| p.1);
    Ok(Benchmark {
        symbol,
        final_equity,
        total_return_pct: pct_change(cash, final_equity),
        max_drawdown_pct: drawdowns(cash, &equity_curve)
            .iter()
            .fold(0.0, |worst, (_, d)| worst.max(-d)),
        total_fees,
        dividends_received,
        includes_dividends: false,
        not_bought: held
            .into_iter()
            .filter(|(_, (qty, _))| qty.is_zero())
            .map(|(id, _)| id.clone())
            .collect(),
        equity_curve,
    })
}

/// The bars of `index` that fall in the same window as `events`, or why they do not cover it.
fn same_window(index: Vec<Bar>, events: &[MarketEvent]) -> Result<Vec<MarketEvent>, String> {
    let bars = || {
        events.iter().filter_map(|e| match e {
            MarketEvent::Bar(bar) => Some(bar),
            _ => None,
        })
    };
    let (Some(first_bar), Some(last_bar)) = (
        bars().min_by_key(|b| b.open_ts_ns),
        bars().max_by_key(|b| b.open_ts_ns),
    ) else {
        return Err("there are no bars to compare with".into());
    };
    let (first, last) = (first_bar.open_ts_ns, last_bar.open_ts_ns);
    let too_short = || Err("the saved index bars do not cover all of these dates".into());
    if bars().any(is_long) {
        // A week of a share can begin on another day than that of the index.
        let week = |b: &Bar| week_start(&b.instrument, trading_day(&b.instrument, b.open_ts_ns));
        let weeks = week(first_bar)..=week(last_bar);
        let mut kept = index;
        kept.retain(|b| weeks.contains(&week(b)));
        if kept.is_empty() {
            return Err("no saved index bars for these dates".into());
        }
        // Without one of the weeks a fall in it would not be seen.
        let known: BTreeSet<i64> = kept.iter().map(week).collect();
        if !bars().map(week).all(|week| known.contains(&week)) {
            return too_short();
        }
        return Ok(kept.into_iter().map(MarketEvent::Bar).collect());
    }
    // Exchanges stamp the same session differently, so daily bars are lined up by day.
    let minutes = bars().all(|b| b.close_ts_ns - b.open_ts_ns < LONGEST_INTRADAY_BAR_NS);
    let (unit, slack) = if minutes {
        (MINUTE_NS, DAY_NS)
    } else {
        (DAY_NS, 7 * DAY_NS)
    };
    let period = |ts: i64| ts.div_euclid(unit);
    let kept: Vec<Bar> = index
        .into_iter()
        .filter(|b| (period(first)..=period(last)).contains(&period(b.open_ts_ns)))
        .collect();
    let (Some(from), Some(to)) = (kept.first(), kept.last()) else {
        return Err("no saved index bars for these dates".into());
    };
    if from.open_ts_ns - first > slack || last - to.open_ts_ns > slack {
        return too_short();
    }
    Ok(kept.into_iter().map(MarketEvent::Bar).collect())
}

fn exposure(result: &ReplayResult) -> Exposure {
    let mut cash = result.initial_cash.amount;
    let mut held: BTreeMap<&InstrumentId, Decimal> = BTreeMap::new();
    let mut fills = result.fills.iter().peekable();
    let borrowed = result.short.iter().flat_map(|short| &short.payments);
    let mut paid: Vec<_> = result.dividend_payments.iter().chain(borrowed).collect();
    paid.sort_by_key(|p| p.ts_ns);
    let mut paid = paid.into_iter().peekable();
    let (mut points, mut invested, mut used) = (0_usize, 0_usize, 0.0_f64);
    for (ts, equity) in &result.equity_curve {
        while let Some(fill) = fills.next_if(|f| f.ts_ns <= *ts) {
            let signed = fill.side.sign() * fill.fill_qty.as_decimal();
            cash -= signed * fill.fill_price.as_decimal() + fill.fee.amount;
            *held.entry(&fill.instrument).or_default() += signed;
        }
        while let Some(payment) = paid.next_if(|p| p.ts_ns <= *ts) {
            cash += payment.cash;
        }
        points += 1;
        if held.values().any(|q| !q.is_zero()) {
            invested += 1;
            if *equity > Decimal::ZERO {
                used += ((*equity - cash).abs() / *equity).to_f64().unwrap_or(0.0);
            }
        }
    }
    let share = |n: f64| {
        if points == 0 {
            0.0
        } else {
            n / points as f64 * 100.0
        }
    };
    Exposure {
        time_in_market_pct: share(invested as f64),
        avg_cash_used_pct: share(used),
        open_positions: held.values().filter(|q| !q.is_zero()).count(),
    }
}

/// How sure it is that the timing of `own` was worth something, from 0 to 1.
///
/// In a rising market almost any strategy makes money, so `own` is compared with holding the same
/// average amount of `held` all the time. That amount is the slope of `own` on `held`, so it does
/// not matter how much cash either account keeps. What is left over is the timing, and this is the
/// probability that its Sharpe ratio is above zero. Of strategies without skill, about 4 in 100
/// reached 0.95 when we measured it (docs/methodology.md). It knows about one try only.
///
/// `None` when either never moved, or when the strategy did nearly the same as holding. It cannot tell
/// a decision from idle cash that shrinks beside a share that keeps rising, so ask only about a
/// strategy that decided something after its first buy.
#[must_use]
pub fn timing_confidence(own: &[f64], held: &[f64]) -> Option<f64> {
    /// Below this share of the strategy's own variance, what is left is rounding, not timing.
    const SAME_AS_HOLDING: f64 = 1e-3;
    if own.len() != held.len() || own.is_empty() {
        return None;
    }
    let n = own.len() as f64;
    let (own_mean, held_mean) = (own.iter().sum::<f64>() / n, held.iter().sum::<f64>() / n);
    let (mut own_var, mut held_var, mut both) = (0.0, 0.0, 0.0);
    for (o, h) in own.iter().zip(held) {
        own_var += (o - own_mean).powi(2);
        held_var += (h - held_mean).powi(2);
        both += (o - own_mean) * (h - held_mean);
    }
    if own_var <= 0.0 || held_var <= 0.0 {
        return None;
    }
    let amount = both / held_var;
    if own_var - amount * both < SAME_AS_HOLDING * own_var {
        return None;
    }
    let timing: Vec<f64> = own.iter().zip(held).map(|(o, h)| o - amount * h).collect();
    let m = return_moments(&timing)?;
    probabilistic_sharpe(m.sharpe, 0.0, timing.len(), m.skew, m.kurt)
}

/// What [`timing_confidence`] means, in one sentence.
#[must_use]
pub fn timing_sentence(confidence: f64) -> String {
    let chance = (1.0 - confidence) * 100.0;
    if confidence < 0.95 {
        return format!(
            "no proof that it beats holding the same average amount (score {:.0}, needs 95)",
            (confidence * 100.0).floor()
        );
    }
    let how_many = if chance < 1.0 {
        "fewer than 1".to_string()
    } else {
        format!("about {chance:.0}")
    };
    format!(
        "better than holding the same average amount; {how_many} in 100 strategies without skill \
         score this well (one try)"
    )
}

/// Plain words for a key of [`ReplayResult::reject_reasons`], and the setting behind it.
fn explain(rule: &str) -> (String, Option<&'static str>) {
    if let Some(limit) = rule.strip_prefix("order notional exceeds limit ") {
        (
            format!(
                "the order was worth more than the {} limit for one order",
                group_thousands(limit)
            ),
            Some("max_order_notional"),
        )
    } else if let Some(limit) = rule.strip_prefix("projected position weight exceeds limit ") {
        (
            format!("the position would have been over {limit} of the account"),
            Some("max_position_weight_pct"),
        )
    } else if let Some(limit) = rule.strip_prefix("daily P&L breached max daily loss ") {
        (
            format!(
                "the account had already lost {} or more that day",
                group_thousands(limit)
            ),
            Some("max_daily_loss"),
        )
    } else if rule == "kill switch is armed" {
        ("the kill switch was on".into(), Some("kill_switch_armed"))
    } else if rule == NO_CASH {
        (
            "the account did not have the cash; use a smaller size or fewer symbols".into(),
            None,
        )
    } else if rule == NO_SECURITY {
        (
            "the account was not worth enough to owe more shares; use a smaller size or fewer symbols".into(),
            None,
        )
    } else if rule == "short selling disabled" {
        (
            "it would have sold more than was held, and short selling is off".into(),
            None,
        )
    } else {
        (rule.to_string(), None)
    }
}

fn refused(result: &ReplayResult) -> Vec<RefusedOrders> {
    let mut out: Vec<RefusedOrders> = result
        .reject_reasons
        .iter()
        .map(|(rule, &count)| {
            let (reason, setting) = explain(rule);
            RefusedOrders {
                count,
                reason,
                setting,
            }
        })
        .collect();
    out.sort_by_key(|r| std::cmp::Reverse(r.count));
    out
}

fn no_trades_reason(
    result: &ReplayResult,
    refused: &[RefusedOrders],
    events: &[MarketEvent],
    warmup: usize,
    ready: usize,
    warnings: &[String],
) -> Option<String> {
    if !result.fills.is_empty() {
        return None;
    }
    let mut bars: BTreeMap<&InstrumentId, usize> = BTreeMap::new();
    for event in events {
        *bars.entry(event.instrument()).or_default() += 1;
    }
    let most = bars.values().max().copied().unwrap_or(0);
    Some(if let Some(top) = refused.first() {
        format!(
            "no order was filled and {} refused{} because {}",
            if result.rejected_orders == 1 {
                "1 was".to_string()
            } else {
                format!("{} were", result.rejected_orders)
            },
            if refused.len() > 1 { ", mostly" } else { "" },
            top.reason
        )
    } else if !result.volume.cut.is_empty() {
        "no order was filled: the bars traded too little for the volume limit to let one through"
            .into()
    } else if !result.open_orders.is_empty() {
        format!(
            "no order was filled; {} still waited for a price when the data ended",
            result.open_orders.len()
        )
    } else if ready + most <= warmup {
        format!(
            "too few bars: the strategy needs {warmup} before its first signal and there were {}",
            ready + most
        )
    } else if let Some(first) = warnings.first() {
        first.clone()
    } else {
        let signal = if result.short.is_some() {
            "signal to sell short"
        } else {
            "buy signal"
        };
        format!("the strategy's rules gave no {signal} in this period")
    })
}

fn gap(points: f64, name: &str) -> String {
    if points.abs() < 0.05 {
        format!("level with {name}")
    } else if points > 0.0 {
        format!("ahead of {name} by {points:.1} points")
    } else {
        format!("behind {name} by {:.1} points", -points)
    }
}

fn verdict(result: &ReplayResult, held: &Benchmark, index: Option<&Benchmark>) -> String {
    let own = result.total_return_pct;
    let mut parts = Vec::new();
    // Nothing bought would read as a holding that returned 0%.
    if held.symbol.split(',').count() > held.not_bought.len() {
        parts.push(gap(own - held.total_return_pct, "buy and hold"));
    }
    if let Some(index) = index {
        let name = format!("the {}", index_name(&index.symbol));
        parts.push(gap(own - index.total_return_pct, &name));
    }
    let text = parts.join(", ");
    let mut chars = text.chars();
    chars.next().map_or_else(
        || "Nothing to compare with.".into(),
        |first| format!("{}{}.", first.to_uppercase(), chars.as_str()),
    )
}

/// Whether anything traded that was decided after the first buy. Buying once and holding is no timing,
/// also when the volume of the bars delays that buy or spreads it over several days.
fn decided_after_first_buy(result: &ReplayResult) -> bool {
    let VolumeEffects { cut, due, .. } = &result.volume;
    let due = |id: &str, ts_ns: i64| due.get(id).copied().unwrap_or(ts_ns);
    let orders = result.fills.iter().map(|f| due(&f.venue_order_id, f.ts_ns));
    let first = orders.clone().min().unwrap_or_default();
    // A strategy that sells short opens with a sale.
    let opens = result.fills.first().map_or(Side::Buy, |f| f.side);
    // A basket orders again what is missing of a cut buy.
    let unfinished: BTreeSet<&InstrumentId> = cut
        .iter()
        .filter(|c| c.side == opens && c.filled < c.qty)
        .filter(|c| due(&c.venue_order_id, i64::MAX) == first)
        .map(|c| &c.instrument)
        .collect();
    let mut fills = result.fills.iter().zip(orders);
    fills.any(|(f, at)| at != first && !(f.side == opens && unfinished.contains(&f.instrument)))
}

/// What [`assess`] says about every test of several symbols. StockWise does not know who was in an index
/// in the past, and has no list of today's members either, so it says the same about every list.
pub const CHOSEN_TODAY: &str = "this list of symbols was chosen today, most likely without those that did \
     badly since and left an index or the market. The strategy and buy and hold then look better than \
     they were, above all with today's members of an index";

/// Put `result`, a replay of `events` with `cfg`, in context.
///
/// `index` holds the bars of the market index, or says why there are none. `warmup` is the number
/// of bars the strategy needs before its first signal, `ready` how many of them it got before
/// `events`, and `warnings` what the strategy reported after the replay.
pub fn assess(
    result: &ReplayResult,
    events: &[MarketEvent],
    cfg: &ReplayConfig,
    index: Result<Vec<Bar>, String>,
    warmup: usize,
    ready: usize,
    mut warnings: Vec<String>,
) -> Result<Assessment, EngineError> {
    let cost_model = &cfg.cost_model;
    let cash = result.initial_cash.amount;
    let currency = result.initial_cash.currency;
    let symbols: BTreeSet<String> = events.iter().map(|e| e.instrument().to_string()).collect();
    let is_list = symbols.len() > 1;
    let mut buy_and_hold = hold(
        Vec::from_iter(symbols).join(","),
        events,
        cfg.dividends.payable(),
        cash,
        currency,
        cost_model,
        None,
    )?;
    buy_and_hold.includes_dividends = cfg.dividends.is_total_return() && !is_crypto(cost_model);
    let index = index
        .and_then(|bars| same_window(bars, events))
        .and_then(|bars| {
            let symbol = bars[0].instrument().to_string();
            hold(
                symbol,
                &bars,
                &[],
                cash,
                currency,
                &CostModel::none(),
                Some(COIN_STEP),
            )
            .map(|b| Benchmark {
                includes_dividends: b.symbol.ends_with(TOTAL_RETURN_SP500),
                ..b
            })
            .map_err(|e| e.to_string())
        });
    let (index, index_note) = match index {
        Ok(index) => (Some(index), None),
        Err(note) => (None, Some(note)),
    };
    let timing_confidence = decided_after_first_buy(result)
        .then(|| {
            timing_confidence(
                &result.period_returns(),
                &period_returns(cash, &buy_and_hold.equity_curve, &result.coins_only),
            )
        })
        .flatten();
    let refused = refused(result);
    let dividends = (!is_crypto(cost_model)).then(|| {
        dividends::summarize(
            &cfg.dividends,
            result.total_dividends,
            buy_and_hold.dividends_received,
            result.initial_cash,
            result.short.is_some(),
        )
    });
    let no_trades_reason = no_trades_reason(result, &refused, events, warmup, ready, &warnings);
    // After the reason, which can be the first warning of the strategy.
    let assumed: BTreeSet<&str> = (cost_model.each().into_iter())
        .filter_map(CostModel::assumption)
        .collect();
    warnings.extend(assumed.into_iter().map(String::from));
    warnings.extend(
        result
            .short
            .iter()
            .flat_map(|s| about_short(s, &result.open_orders, currency)),
    );
    if result.short.is_some() && !cfg.dividends.is_total_return() && !is_crypto(cost_model) {
        warnings.push(
            "not all dividends are counted. The strategy would have had to pay them, so its result can look \
             better than it was"
                .into(),
        );
    }
    if is_list {
        warnings.push(CHOSEN_TODAY.into());
    }
    Ok(Assessment {
        dividends,
        verdict: verdict(result, &buy_and_hold, index.as_ref()),
        exposure: exposure(result),
        timing_confidence,
        no_trades_reason,
        warnings,
        buy_and_hold,
        index,
        index_note,
        refused,
    })
}

/// What the reader of a test that sells short has to know.
fn about_short(short: &ShortSummary, open_orders: &[OpenOrder], currency: Currency) -> Vec<String> {
    let mut about = vec![
        "this strategy sells short and gains when prices fall. Buy and hold gains when they rise, so most of the \
         difference is the direction of the market. The test takes for granted that the shares could always be \
         borrowed at the rate in the file, and that nobody asked for them back"
            .to_string(),
    ];
    let mut covers: Vec<_> = short.forced_covers.iter().map(|c| c.ts_ns).collect();
    covers.dedup();
    if let Some(first) = short.forced_covers.first() {
        about.push(format!(
            "the account could no longer cover its losses {}: it was worth {} {} and owed shares for {}. Below \
             {MAINTENANCE_PCT}% everything is bought back, from the next open on",
            match covers.len() {
                1 => "once".to_string(),
                n => format!("{n} times, first"),
            },
            display_money(first.equity, currency),
            currency.code(),
            display_money(first.owed, currency),
        ));
    }
    if short.ends_uncovered {
        about.push(format!(
            "at the last close the account was worth less than {MAINTENANCE_PCT}% of the shares it owed. A broker would \
             buy everything back at the next open, which the data does not have"
        ));
    }
    let stuck = |o: &&OpenOrder| o.client_order_id.starts_with(FORCED_ID);
    for order in open_orders.iter().filter(stuck) {
        about.push(format!(
            "{} of {} could not be bought back before the data ended, for example because its prices stop earlier. \
             They count at the last price",
            order.qty.as_decimal().normalize(),
            order.instrument.to_string().trim_start_matches("AUTO:")
        ));
    }
    about
}

/// Money rounded for people: the currency's own digits but at most two, with thousands separators.
#[must_use]
pub fn display_money(amount: Decimal, currency: Currency) -> String {
    let digits = currency.minor_scale().min(2);
    let rounded = amount.round_dp_with_strategy(digits, RoundingStrategy::MidpointAwayFromZero);
    group_thousands(&format!("{rounded:.*}", digits as usize))
}

/// Put a comma between each three digits before the decimal point.
#[must_use]
pub fn group_thousands(number: &str) -> String {
    let (sign, rest) = number
        .strip_prefix('-')
        .map_or(("", number), |rest| ("-", rest));
    let (whole, fraction) = rest.find('.').map_or((rest, ""), |dot| rest.split_at(dot));
    let mut out = String::from(sign);
    for (i, digit) in whole.chars().enumerate() {
        if i > 0 && (whole.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out.push_str(fraction);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::RiskRejectReason;
    use crate::replay::{ReplayConfig, run_replay};
    use crate::sim::FillTiming;
    use crate::toml_strategy::parse_toml_strategy;
    use stockwise_types::{Money, RiskLimits};

    fn id(s: &str) -> InstrumentId {
        s.parse().unwrap()
    }

    /// Daily bars from `(open, close)`, one a day from day `from`.
    fn bars(symbol: &str, from: i64, prices: &[(Decimal, Decimal)]) -> Vec<Bar> {
        prices
            .iter()
            .enumerate()
            .map(|(i, &(open, close))| {
                let px = |v| Price::try_new(v).unwrap();
                let open_ts_ns = (from + i as i64) * DAY_NS + 14 * 60 * MINUTE_NS;
                Bar {
                    instrument: id(symbol),
                    open_ts_ns,
                    close_ts_ns: open_ts_ns + 390 * MINUTE_NS - 1,
                    open: px(open),
                    high: px(open.max(close)),
                    low: px(open.min(close)),
                    close: px(close),
                    volume: dec!(1000),
                }
            })
            .collect()
    }

    fn flat(symbol: &str, closes: &[Decimal]) -> Vec<Bar> {
        let prices: Vec<_> = closes.iter().map(|&c| (c, c)).collect();
        bars(symbol, 0, &prices)
    }

    fn events(bars: Vec<Bar>) -> Vec<MarketEvent> {
        bars.into_iter().map(MarketEvent::Bar).collect()
    }

    fn limits() -> RiskLimits {
        RiskLimits {
            max_order_notional: dec!(100000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(100000),
            kill_switch_armed: false,
        }
    }

    fn config(cash: Decimal, risk_limits: RiskLimits) -> ReplayConfig {
        ReplayConfig {
            initial_cash: Money::new(cash, Currency::USD),
            cost_model: CostModel::none(),
            risk_limits,
            allow_short: false,
            fill_timing: FillTiming::SameClose,
            fill_model: crate::FillModel::Fixed,
            dividends: Default::default(),
        }
    }

    fn replay(
        events: &[MarketEvent],
        cash: Decimal,
        qty: &str,
        lookback: usize,
        risk_limits: RiskLimits,
    ) -> ReplayResult {
        let cfg = config(cash, risk_limits);
        let toml = format!(
            "name = \"b\"\nkind = \"breakout\"\norder_qty = \"{qty}\"\nlookback = {lookback}"
        );
        run_replay(parse_toml_strategy(&toml).unwrap().as_mut(), events, &cfg).unwrap()
    }

    #[test]
    fn a_test_of_london_shares_says_that_it_counts_stamp_duty() {
        let id: InstrumentId = "VOD.L".parse().unwrap();
        let closes = [10, 10, 10, 11, 12, 13].map(Decimal::from);
        let events = events(flat("VOD.L", &closes));
        let r = replay(&events, dec!(1000), "1", 2, limits());
        for (cost_model, told) in [
            (CostModel::for_instrument(&id), true),
            (CostModel::us_zero(), false),
        ] {
            let mut cfg = config(dec!(1000), limits());
            cfg.cost_model = cost_model;
            let a = assess(&r, &events, &cfg, Err("none".into()), 0, 0, Vec::new()).unwrap();
            assert_eq!(a.warnings.len(), usize::from(told), "{:?}", a.warnings);
            assert!(a.warnings.iter().all(|w| w.contains("stamp duty")));
        }
    }

    #[test]
    fn buy_and_hold_pays_costs_and_buys_whole_shares() {
        // 100 + 5 bps = 100.05 a share: 99 cost 9904.95 and 100 would cost 10005.
        let ev = events(bars(
            "AAPL",
            0,
            &[
                (dec!(100), dec!(102)),
                (dec!(102), dec!(120)),
                (dec!(119), dec!(90)),
                (dec!(90), dec!(110)),
            ],
        ));
        let cost = CostModel::us_zero();
        let b = hold(
            "x".into(),
            &ev,
            &[],
            dec!(10000),
            Currency::USD,
            &cost,
            Some(dec!(1)),
        )
        .unwrap();
        // 95.05 cash + 99 x 110
        assert_eq!(b.final_equity, dec!(10985.05));
        assert!((b.total_return_pct - 9.8505).abs() < 1e-9);
        // From 95.05 + 99 x 120 = 11975.05 down to 95.05 + 99 x 90 = 9005.05.
        let want = (11975.05 - 9005.05) / 11975.05 * 100.0;
        assert!((b.max_drawdown_pct - want).abs() < 1e-9);
        assert_eq!(b.equity_curve.len(), 4);
        assert!(b.not_bought.is_empty());
    }

    #[test]
    fn indian_buy_fees_come_out_of_the_cash() {
        let ev = events(flat("RELIANCE.NS", &[dec!(1000), dec!(1100)]));
        let mut cost = CostModel::in_delivery();
        cost.slippage_bps = Decimal::ZERO;
        let b = hold(
            "x".into(),
            &ev,
            &[],
            dec!(10000),
            Currency::INR,
            &cost,
            Some(dec!(1)),
        )
        .unwrap();
        // Ten shares need the whole 10000, so fees leave nine. On 9000: brokerage 9, STT 9,
        // exchange 0.2673, SEBI 0.009, stamp 1.35, GST 18% of 9.2763 = 1.669734. Sum 21.30.
        assert_eq!(b.total_fees, dec!(21.30));
        assert_eq!(b.final_equity, dec!(10000) - dec!(9021.30) + dec!(9900));
    }

    #[test]
    fn cash_is_split_and_a_late_symbol_waits_for_its_first_bar() {
        let mut all = flat("AAPL", &[dec!(10), dec!(10), dec!(20)]);
        all.extend(bars(
            "NVDA",
            1,
            &[(dec!(50), dec!(50)), (dec!(50), dec!(25))],
        ));
        all.sort_by_key(|b| (b.close_ts_ns, b.instrument.clone()));
        let none = CostModel::none();
        let b = hold(
            "x".into(),
            &events(all),
            &[],
            dec!(1000),
            Currency::USD,
            &none,
            Some(dec!(1)),
        )
        .unwrap();
        let curve: Vec<Decimal> = b.equity_curve.iter().map(|p| p.1).collect();
        assert_eq!(curve, [dec!(1000), dec!(1000), dec!(1250)]);
    }

    #[test]
    fn a_share_dearer_than_the_cash_is_named_and_not_compared() {
        let ev = events(flat("BRK.A", &[dec!(700000), dec!(800000)]));
        let result = replay(&ev, dec!(1000), "1", 1, limits());
        let a = assess(
            &result,
            &ev,
            &config(dec!(1000), limits()),
            Err("no".into()),
            1,
            0,
            Vec::new(),
        )
        .unwrap();
        assert_eq!(a.buy_and_hold.not_bought, [id("BRK.A")]);
        assert_eq!(a.verdict, "Nothing to compare with.");
        assert_eq!(a.index_note.as_deref(), Some("no"));
    }

    #[test]
    fn assess_compares_returns_and_shows_how_little_was_invested() {
        let ev = events(flat("AAPL", &[dec!(100), dec!(110), dec!(120), dec!(150)]));
        // Buys one share at 110 on the second bar: 40 of profit on 1000.
        let result = replay(&ev, dec!(1000), "1", 1, limits());
        assert_eq!(result.final_equity, dec!(1040));
        // The index opens a day early and ends a day late; both are cut off.
        let index = bars(
            "^GSPC",
            -1,
            &[
                (dec!(1), dec!(1)),
                (dec!(4000), dec!(4100)),
                (dec!(4100), dec!(4100)),
                (dec!(4100), dec!(4100)),
                (dec!(4100), dec!(4400)),
                (dec!(9999), dec!(9999)),
            ],
        );
        let a = assess(
            &result,
            &ev,
            &config(dec!(1000), limits()),
            Ok(index),
            1,
            0,
            Vec::new(),
        )
        .unwrap();
        assert_eq!(a.buy_and_hold.final_equity, dec!(1500));
        assert_eq!(a.index.as_ref().unwrap().final_equity, dec!(1100));
        assert_eq!(
            a.verdict,
            "Behind buy and hold by 46.0 points, behind the S&P 500 without dividends by 6.0 points."
        );
        assert!((a.exposure.time_in_market_pct - 75.0).abs() < 1e-9);
        let used = (110.0 / 1000.0 + 120.0 / 1010.0 + 150.0 / 1040.0) / 4.0 * 100.0;
        assert!((a.exposure.avg_cash_used_pct - used).abs() < 1e-9);
        assert_eq!(a.exposure.open_positions, 1);
        assert_eq!(a.no_trades_reason, None);
    }

    #[test]
    fn an_index_that_misses_part_of_the_window_is_left_out() {
        let ev = events(flat("AAPL", &[dec!(100); 30]));
        let result = replay(&ev, dec!(1000), "1", 1, limits());
        for (from, len) in [(0, 10), (15, 15), (100, 5)] {
            let index = bars("^GSPC", from, &vec![(dec!(1), dec!(1)); len]);
            let a = assess(
                &result,
                &ev,
                &config(dec!(1000), limits()),
                Ok(index),
                1,
                0,
                Vec::new(),
            )
            .unwrap();
            assert!(a.index.is_none() && a.index_note.is_some(), "{from}+{len}");
        }
    }

    #[test]
    fn a_test_of_several_shares_says_that_the_list_is_from_today() {
        let warnings = |ev: &[MarketEvent]| {
            let result = replay(ev, dec!(1000), "1", 1, limits());
            let cfg = config(dec!(1000), limits());
            let own = vec!["an own warning".to_string()];
            assess(&result, ev, &cfg, Err("none".into()), 1, 0, own)
                .unwrap()
                .warnings
        };
        let aapl = flat("AAPL", &[dec!(100), dec!(110)]);
        assert_eq!(warnings(&events(aapl.clone())), ["an own warning"]);
        let both = [aapl, flat("MSFT", &[dec!(100), dec!(90)])].concat();
        assert_eq!(warnings(&events(both)), ["an own warning", CHOSEN_TODAY]);
    }

    #[test]
    fn no_trades_come_with_the_reason() {
        let up = events(flat("AAPL", &[dec!(100), dec!(110), dec!(120), dec!(150)]));
        let flat = events(flat("AAPL", &[dec!(100); 4]));
        let why = |ev: &[MarketEvent], lookback, risk| {
            let result = replay(ev, dec!(1000), "1", lookback, risk);
            assess(
                &result,
                ev,
                &config(dec!(1000), risk),
                Err(String::new()),
                lookback,
                0,
                Vec::new(),
            )
            .unwrap()
            .no_trades_reason
            .unwrap()
        };
        let tight = RiskLimits {
            max_order_notional: dec!(50),
            ..limits()
        };
        assert_eq!(
            why(&up, 1, tight),
            "no order was filled and 3 were refused because the order was worth more than \
             the 50 limit for one order"
        );
        assert!(why(&up, 20, limits()).starts_with("too few bars: the strategy needs 20"));
        assert!(why(&flat, 1, limits()).contains("no buy signal"));
    }

    #[test]
    fn every_risk_limit_is_explained_with_its_setting() {
        let limit = dec!(25);
        let rules = [
            (
                RiskRejectReason::OrderNotionalExceeded {
                    notional: limit,
                    limit,
                },
                "max_order_notional",
            ),
            (
                RiskRejectReason::PositionWeightExceeded {
                    projected_weight_pct: limit,
                    limit_pct: limit,
                },
                "max_position_weight_pct",
            ),
            (
                RiskRejectReason::DailyLossExceeded {
                    daily_pnl: limit,
                    limit,
                    unsure: Vec::new(),
                },
                "max_daily_loss",
            ),
            (RiskRejectReason::KillSwitchArmed, "kill_switch_armed"),
        ];
        for (reason, setting) in rules {
            assert_eq!(explain(&reason.rule()).1, Some(setting), "{reason}");
        }
        assert_eq!(explain("odd"), ("odd".to_string(), None));
    }

    #[test]
    fn index_follows_the_market() {
        let of = |ids: &[&str]| market_index(&ids.iter().map(|s| id(s)).collect::<Vec<_>>());
        assert_eq!(of(&["AAPL", "NYSE:KO"]), Some("^GSPC"));
        assert_eq!(of(&["RELIANCE.NS", "BSE:TCS"]), Some("^NSEI"));
        for none in [
            &["BTC-USD"][..],
            &["AAPL", "RELIANCE.NS"],
            &["AAPL", "BTC-USD"],
            &["^GSPC"],
            &[],
        ] {
            assert_eq!(of(none), None, "{none:?}");
        }
    }

    #[test]
    fn money_is_rounded_for_people() {
        let usd = |d| display_money(d, Currency::USD);
        assert_eq!(usd(dec!(100039.7150000000001)), "100,039.72");
        assert_eq!(usd(dec!(-1234567.891)), "-1,234,567.89");
        assert_eq!(usd(dec!(999)), "999.00");
        assert_eq!(display_money(dec!(1234.5678), Currency::USDT), "1,234.57");
        let jpy = Currency::try_new("JPY", 0).unwrap();
        assert_eq!(display_money(dec!(1234.5), jpy), "1,235");
    }
}
