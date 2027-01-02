//! A basket of symbols held at target weights (`kind = "rebalance"`).
//!
//! A day counts as finished when every symbol that traded in the last [`LIVE_DAYS`] days has
//! finished its first bar of that day. Everything is decided at that moment, once a day, so the
//! order in which symbols arrive does not matter and no decision uses an unfinished bar. A
//! rebalance is due on the first finished day of a new period.
//!
//! Sells go out first and fill at the next open. Buys follow on the next finished day, sized from
//! the cash that is there by then. When the volume lets a sell fill only in part, it goes on at the
//! next opens, and buys go out each day with the cash it brought. A new period starts afresh: a sell
//! that still waits is cancelled, and what is too much by then is sold instead.

use crate::calendar;
use crate::error::EngineError;
use crate::fill::first_price_ts_ns;
use crate::periods::has_coins_and_shares;
use crate::reason::{Reason, ReasonKind, Reasons};
use crate::rules::{self, RuleText, Screen};
use crate::screen::{self, Judged};
use crate::sizing::{CASH_RESERVE_PCT, parse_pct, round_down};
use crate::strategies::{market_submit, next_order_id};
use crate::strategy::{MissedRebalance, Strategy, StrategyContext, saved_state};
use crate::today::session_day;
use crate::toml_strategy::{TomlStrategySpec, is_score};
use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;
use stockwise_bus::EventEnvelope;
use stockwise_types::{
    Bar, Currency, ExecutionEvent, InstrumentId, MarketEvent, OrderIntent, Price, Qty, Side,
};

/// Orders below this percent of the account are left out unless the file says otherwise.
const DEFAULT_MIN_TRADE_PCT: Decimal = dec!(0.5);

/// A symbol without a bar for more than this many days is not waited for and gets no order, except in
/// place of a sell that still waits.
const LIVE_DAYS: i64 = 7;

/// What a basket with `screen = true` chose at a rebalance.
#[derive(Debug, Clone, PartialEq)]
pub struct BasketChoice {
    /// The day, counted from 1970-01-01.
    pub day: i64,
    /// Every symbol of the list.
    pub rows: Vec<Chosen>,
    /// What is sold because it is no longer in the list.
    pub leaving: Vec<InstrumentId>,
}

/// One symbol of a [`BasketChoice`].
#[derive(Debug, Clone, PartialEq)]
pub struct Chosen {
    pub instrument: InstrumentId,
    /// Whether the account held it before.
    pub held: bool,
    /// Its close on that day. `None` when it was left out for want of one.
    pub close: Option<Price>,
    pub judged: Judged,
}

/// How often a basket is rebalanced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Every {
    /// In every week, starting on Monday.
    Week,
    /// In every calendar month.
    Month,
    /// In every calendar quarter.
    Quarter,
    /// In every calendar year.
    Year,
}

impl Every {
    const ALL: [Self; 4] = [Self::Week, Self::Month, Self::Quarter, Self::Year];

    /// The word for one period.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Week => "week",
            Self::Month => "month",
            Self::Quarter => "quarter",
            Self::Year => "year",
        }
    }

    /// Number of the period that `day`, counted from 1970-01-01, falls in.
    pub(crate) fn period(self, day: i64) -> i64 {
        let (year, month) = year_month(day);
        match self {
            // 1970-01-05 was a Monday.
            Self::Week => (day - 4).div_euclid(7),
            Self::Month => year * 12 + month - 1,
            Self::Quarter => year * 4 + (month - 1) / 3,
            Self::Year => year,
        }
    }
}

/// Civil year and month of a day counted from 1970-01-01. Years are taken to start in March, so
/// that the leap day comes last.
fn year_month(day: i64) -> (i64, i64) {
    let days = day + 719_468;
    let (era, d) = (days.div_euclid(146_097), days.rem_euclid(146_097));
    let year = (d - d / 1_460 + d / 36_524 - d / 146_096) / 365;
    let day_of_year = d - (365 * year + year / 4 - year / 100);
    let month = (5 * day_of_year + 2) / 153;
    if month < 10 {
        (era * 400 + year, month + 3)
    } else {
        (era * 400 + year + 1, month - 9)
    }
}

/// The date a bar or quote trades on. Some feeds stamp Indian daily bars at midnight in India,
/// which is still the day before in UTC, and in summer Sydney opens before midnight UTC.
///
/// A weekly bar counts as the Friday that ends it, so that a week that begins in one month and ends in
/// the next is the first of the new month, and holidays do not change how far two weeks are apart.
fn trading_day(event: &MarketEvent) -> i64 {
    const INDIA_OFFSET_NS: i64 = 19_800 * 1_000_000_000;
    if let MarketEvent::Bar(bar) = event
        && calendar::is_long(bar)
    {
        let day = calendar::trading_day(&bar.instrument, bar.open_ts_ns);
        return calendar::week_start(&bar.instrument, day) + 6;
    }
    let offset = if event.instrument().is_indian_market() {
        INDIA_OFFSET_NS
    } else {
        0
    };
    let opened = first_price_ts_ns(event).saturating_add(offset);
    session_day(event.instrument(), opened)
}

/// `weights` of a strategy file.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(
    untagged,
    expecting = "weights must be \"equal\" or a table of percentages such as AAPL = \"40%\"; put \
                 quotes around a symbol with a dot or a colon, as in \"RELIANCE.NS\" = \"40%\""
)]
pub enum Weights {
    /// `"equal"`.
    Word(String),
    /// A percentage for each symbol.
    Table(BTreeMap<String, String>),
}

/// Checked settings of a basket. All numbers are percentages.
#[derive(Debug, Clone)]
pub(crate) struct Plan {
    every: Option<Every>,
    drift: Option<Decimal>,
    min_trade: Decimal,
    /// The weight each symbol gets when it is held.
    weights: BTreeMap<InstrumentId, Decimal>,
    top: Option<usize>,
    /// See [`TomlStrategySpec::keep`].
    keep: Option<usize>,
    /// See [`TomlStrategySpec::score_parts`].
    score: Vec<(String, f64)>,
    /// Symbols that are sold whatever the rules say.
    leaving: BTreeSet<InstrumentId>,
    /// Whether each choice is kept for [`Strategy::take_choice`].
    recorded: bool,
}

impl Plan {
    /// Fail when a target is above the position limit `max`, in percent.
    pub(crate) fn check_weight(&self, max: Decimal) -> Result<(), EngineError> {
        // The first symbol among equals.
        let largest = self.weights.iter().rev().max_by_key(|(_, w)| **w);
        match largest {
            Some((instrument, weight)) if *weight > max => invalid(format!(
                "the target weight of {instrument} is {}%, above max_position_weight_pct = {max} \
                 in the risk limits, so its orders would be refused; use more symbols or smaller \
                 weights, or raise the limit",
                weight.round_dp(2).normalize()
            )),
            _ => Ok(()),
        }
    }
}

fn invalid<T>(message: String) -> Result<T, EngineError> {
    Err(EngineError::InvalidStrategySpec(message))
}

fn names<'a>(symbols: impl Iterator<Item = &'a InstrumentId>) -> String {
    let names: Vec<&str> = symbols.map(InstrumentId::symbol).collect();
    names.join(", ")
}

/// The percentages of a `[weights]` table, which add up to at most 100.
fn table_weights(
    table: &BTreeMap<String, String>,
) -> Result<BTreeMap<InstrumentId, Decimal>, EngineError> {
    let mut weights = BTreeMap::new();
    for (symbol, raw) in table {
        let instrument: InstrumentId = symbol.parse()?;
        let weight = parse_pct(&format!("the weight of {symbol}"), raw)
            .map_err(EngineError::InvalidStrategySpec)?;
        if weights.insert(instrument, weight).is_some() {
            return invalid(format!("{symbol} has two weights"));
        }
    }
    let sum: Decimal = weights.values().sum();
    if sum > Decimal::ONE_HUNDRED {
        return invalid(format!(
            "the weights add up to {}%; use at most 100%, and the rest stays in cash",
            sum.normalize()
        ));
    }
    if weights.is_empty() {
        return invalid("[weights] needs at least one symbol".into());
    }
    Ok(weights)
}

/// The parts of a strategy file that only `rebalance` uses.
impl TomlStrategySpec {
    /// The percentages of the `[weights]` table, or `None` for a file without one.
    pub fn weight_table(&self) -> Result<Option<BTreeMap<InstrumentId, Decimal>>, EngineError> {
        match &self.weights {
            Some(Weights::Table(table)) => table_weights(table).map(Some),
            _ => Ok(None),
        }
    }

    /// The first field in the file that only `rebalance` understands.
    pub(crate) fn rebalance_field(&self) -> Option<&'static str> {
        let fields = [
            ("every", self.every.is_some()),
            ("drift", self.drift.is_some()),
            ("weights", self.weights.is_some()),
            ("hold_if", self.hold_if.is_some()),
            ("top", self.top.is_some()),
            ("keep", self.keep.is_some()),
            ("score", self.score.is_some()),
            ("screen", self.screen.is_some()),
            ("min_turnover", self.min_turnover.is_some()),
            // `max_positions` ranks its symbols too.
            (
                "rank_by",
                self.rank_by.is_some() && self.max_positions.is_none(),
            ),
            ("min_trade", self.min_trade.is_some()),
        ];
        fields.iter().find(|(_, set)| *set).map(|(name, _)| *name)
    }

    /// Fail on fields that `rebalance` would ignore.
    pub(crate) fn check_rebalance_fields(&self) -> Result<(), EngineError> {
        let unused = [
            ("order_qty", self.order_qty.is_some()),
            ("size", self.size.is_some()),
            ("risk_per_trade", self.risk_per_trade.is_some()),
            ("entry", self.entry.is_some()),
            ("exit", self.exit.is_some()),
            ("filter", self.filter.is_some()),
            ("fast", self.fast.is_some()),
            ("slow", self.slow.is_some()),
            ("period", self.period.is_some()),
            ("oversold", self.oversold.is_some()),
            ("overbought", self.overbought.is_some()),
            ("lookback", self.lookback.is_some()),
            ("max_extension_atr", self.max_extension_atr.is_some()),
            ("trailing_stop_pct", self.trailing_stop_pct.is_some()),
            ("atr_stop_mult", self.atr_stop_mult.is_some()),
            ("atr_period", self.atr_period.is_some()),
            ("stop_loss_pct", self.stop_loss_pct.is_some()),
            ("take_profit_pct", self.take_profit_pct.is_some()),
            ("exit_after_bars", self.exit_after_bars.is_some()),
            ("wait_after_exit", self.wait_after_exit.is_some()),
            ("max_positions", self.max_positions.is_some()),
            ("avoid_earnings_days", self.avoid_earnings_days.is_some()),
            (
                "exit_before_earnings_days",
                self.exit_before_earnings_days.is_some(),
            ),
        ];
        match unused.iter().find(|(_, set)| *set) {
            Some((name, _)) => invalid(format!(
                "`{name}` can't be used with kind = \"rebalance\"; it uses weights, every, drift, \
                 hold_if, min_turnover, top, keep, rank_by, score and min_trade"
            )),
            None => Ok(()),
        }
    }

    pub(crate) fn rebalance_plan(&self) -> Result<Plan, EngineError> {
        let pct = |field: &str, raw: &str| {
            parse_pct(field, raw).map_err(EngineError::InvalidStrategySpec)
        };
        let drift = self.drift.as_deref().map(|raw| pct("drift", raw));
        let min_trade = self.min_trade.as_deref().map(|raw| pct("min_trade", raw));

        let screened = self.hold_if.is_some()
            || self.top.is_some()
            || self.rank_by.is_some()
            || self.min_turnover.is_some();
        match self.every {
            None if self.drift.is_none() => {
                return invalid(
                    "kind = \"rebalance\" needs every = \"month\" (or week, quarter, year), \
                     drift = \"5%\", or both"
                        .into(),
                );
            }
            None if screened => {
                return invalid(
                    "hold_if, min_turnover, top and rank_by are judged once in each period, so they need \
                     every = \"month\" (or week, quarter, year)"
                        .into(),
                );
            }
            _ => {}
        }

        if self.is_screen() && (!screened || self.every.is_none()) {
            return invalid(
                "screen = true needs every, and something to choose by: hold_if, min_turnover, or top and rank_by"
                    .into(),
            );
        }
        let mut given: BTreeSet<InstrumentId> = self.symbols.iter().cloned().collect();
        given.retain(|symbol| !self.leaving.contains(symbol));
        let weights = match &self.weights {
            Some(Weights::Table(table)) => {
                if self.top.is_some() {
                    return invalid(
                        "top gives every chosen symbol the same weight; leave out [weights]".into(),
                    );
                }
                let weights = table_weights(table)?;
                let same = given.iter().eq(weights.keys());
                if !given.is_empty() && !same {
                    return invalid(format!(
                        "[weights] names {}, but the run has {}; use the same symbols in both",
                        names(weights.keys()),
                        names(given.iter())
                    ));
                }
                weights
            }
            Some(Weights::Word(word)) if word != "equal" => {
                return invalid(format!(
                    "weights = {word:?} is not known; use \"equal\" or a [weights] table"
                ));
            }
            _ => {
                if given.is_empty() {
                    return invalid(
                        "an equal-weight basket has to know its symbols, and this command does \
                         not name them to the strategy; use a [weights] table or `backtest`"
                            .into(),
                    );
                }
                let held = self.top.unwrap_or(given.len());
                if held == 0 || held > given.len() {
                    return invalid(format!(
                        "top must be from 1 to the number of symbols in the run, {}, got {held}",
                        given.len()
                    ));
                }
                let each = Decimal::ONE_HUNDRED / Decimal::from(held);
                given.into_iter().map(|symbol| (symbol, each)).collect()
            }
        };
        if self.top.is_some() != self.rank_by.is_some() {
            return invalid(
                "top and rank_by belong together, such as top = 5 and rank_by = \"return(126)\""
                    .into(),
            );
        }
        let score = self.score_parts()?;
        match (self.keep, self.top) {
            (None, _) => {}
            (Some(_), None) => {
                return invalid(
                    "keep says below which place a symbol is sold, so it needs top and rank_by"
                        .into(),
                );
            }
            (Some(keep), Some(top)) if keep < top => {
                return invalid(format!(
                    "keep = {keep} is less than top = {top}; a symbol is bought among the best {top} and sold \
                     below place {keep}, so keep has to be {top} or more"
                ));
            }
            _ => {}
        }
        let mut weights = weights;
        // They are followed until they are sold.
        weights.extend(
            self.leaving
                .iter()
                .map(|symbol| (symbol.clone(), Decimal::ZERO)),
        );
        let limits = self.turnover_limits()?;
        let currencies: BTreeSet<Currency> = weights
            .keys()
            // One that is not known yet is compared by the command, once the price feed has named it.
            .filter_map(|i| i.quote_currency().ok())
            .collect();
        if currencies.len() > 1 {
            return invalid("all symbols of a basket must trade in the same currency".into());
        }
        // An index has no turnover to compare.
        let limited = (weights.keys())
            .filter(|i| !i.symbol().starts_with('^'))
            .filter_map(|i| i.quote_currency().ok());
        if let Some(missing) = limited.into_iter().find(|c| !limits.contains_key(c))
            && !limits.is_empty()
        {
            return invalid(format!(
                "min_turnover has no amount for {missing}, in which these symbols trade; add one, such as \
                 {missing} = \"5000000\""
            ));
        }
        Ok(Plan {
            every: self.every,
            drift: drift.transpose()?,
            min_trade: min_trade.transpose()?.unwrap_or(DEFAULT_MIN_TRADE_PCT),
            weights,
            top: self.top,
            keep: self.keep,
            score,
            leaving: self.leaving.iter().cloned().collect(),
            recorded: self.is_screen(),
        })
    }

    /// The parts of the score, each with its weight as a part of 1. Empty when the file ranks by something else.
    pub(crate) fn score_parts(&self) -> Result<Vec<(String, f64)>, EngineError> {
        let part =
            |(part, weight): (String, Decimal)| (part, weight.to_f64().unwrap_or_default() / 100.0);
        Ok(self.score_weights()?.into_iter().map(part).collect())
    }

    /// The same with the weights in percent, as the file has them.
    fn score_weights(&self) -> Result<Vec<(String, Decimal)>, EngineError> {
        let asked = self.rank_by.as_deref().is_some_and(is_score);
        let parts = match (&self.score, asked) {
            (None, false) => return Ok(Vec::new()),
            (Some(parts), true) if !parts.is_empty() => parts,
            (_, true) => {
                return invalid(
                    "rank_by = \"score\" needs a table at the end of the file with its parts, such as\n[score]\n\
                     \"return(126)\" = \"60%\"\n\"-atr(20) / close\" = \"40%\""
                        .into(),
                );
            }
            (Some(_), false) => {
                return invalid("[score] is used only with rank_by = \"score\"".into());
            }
        };
        let mut read = Vec::with_capacity(parts.len());
        let mut sum = Decimal::ZERO;
        for (part, raw) in parts {
            let weight = parse_pct(&format!("the weight of {part:?} in [score]"), raw)
                .map_err(EngineError::InvalidStrategySpec)?;
            sum += weight;
            read.push((part.clone(), weight.normalize()));
        }
        if sum != Decimal::ONE_HUNDRED {
            return invalid(format!(
                "the parts of [score] add up to {}%; they have to be 100% together",
                sum.normalize()
            ));
        }
        Ok(read)
    }

    /// The rank of each symbol from its `parts`, which [`Screen::parts`] gives; `None` for one that takes no part. A
    /// score puts every part on one scale first: the place of the symbol among all others, from 0 to 100. So one extreme
    /// value cannot decide, and percentages can be added to prices.
    pub(crate) fn ranks(&self, parts: &[Option<Vec<f64>>]) -> Vec<Option<f64>> {
        ranks(&self.score_parts().unwrap_or_default(), parts)
    }

    /// `min_turnover` by currency. Empty without one.
    pub(crate) fn turnover_limits(&self) -> Result<BTreeMap<Currency, Decimal>, EngineError> {
        let mut limits = BTreeMap::new();
        for (name, raw) in self.min_turnover.iter().flatten() {
            let currency: Currency = match name.parse() {
                Ok(currency) => currency,
                Err(_) => return invalid(format!("min_turnover: {name:?} is not a currency")),
            };
            let amount = Decimal::from_str(raw.trim()).ok();
            let Some(amount) = amount.filter(|a| *a > Decimal::ZERO) else {
                return invalid(format!(
                    "min_turnover: {name} needs an amount above 0, such as \"5000000\", got {raw:?}"
                ));
            };
            if limits.insert(currency, amount.normalize()).is_some() {
                return invalid(format!("min_turnover has two amounts for {currency}"));
            }
        }
        if self.min_turnover.is_some() && limits.is_empty() {
            return invalid("min_turnover needs a currency, such as { USD = \"5000000\" }".into());
        }
        Ok(limits)
    }

    pub(crate) fn rebalance_label(&self) -> String {
        let mut parts = Vec::new();
        if let Some(every) = self.every {
            parts.push(format!("every={}", every.label()));
        }
        if let Some(drift) = &self.drift {
            parts.push(format!("drift={}", drift.trim()));
        }
        if let Some(top) = self.top {
            parts.push(format!("top={top}"));
        }
        if let Some(keep) = self.keep {
            parts.push(format!("keep={keep}"));
        }
        if let Ok(limits) = self.turnover_limits()
            && !limits.is_empty()
        {
            let limits: Vec<String> = limits
                .iter()
                .map(|(c, a)| format!("{c}:{}", a.normalize()))
                .collect();
            parts.push(format!("min_turnover={}", limits.join(",")));
        }
        if let Ok(score) = self.score_weights()
            && !score.is_empty()
        {
            let score = score.iter().map(|(part, weight)| {
                let part: String = part.split_whitespace().collect();
                // Not rounded, because this text tells one rule from another.
                format!("{part}:{weight}%")
            });
            parts.push(format!("score={}", score.collect::<Vec<_>>().join(",")));
        }
        let text = self.rule_text();
        if !text.is_empty() {
            parts.push(rules::label(&text).unwrap_or_else(|e| e.to_string()));
        }
        parts.join(" ")
    }
}

/// Specs around `spec`: the other periods, the drift at 0.5x and 1.5x, and other windows in
/// `hold_if` and `rank_by`.
pub(crate) fn neighbours(spec: &TomlStrategySpec) -> Vec<TomlStrategySpec> {
    let mut out = Vec::new();
    if spec.every.is_some() {
        out.extend(Every::ALL.map(|every| TomlStrategySpec {
            every: Some(every),
            ..spec.clone()
        }));
    }
    if let Some(Ok(drift)) = spec.drift.as_deref().map(|raw| parse_pct("drift", raw)) {
        out.extend([dec!(0.5), dec!(1.5)].map(|factor| TomlStrategySpec {
            drift: Some(format!("{}%", (drift * factor).normalize())),
            ..spec.clone()
        }));
    }
    for text in rules::neighbours(&spec.rule_text()).unwrap_or_default() {
        out.push(TomlStrategySpec {
            hold_if: spec.hold_if.as_ref().map(|_| text.hold_if),
            rank_by: text.rank_by.or_else(|| spec.rank_by.clone()),
            score: spec.score.as_ref().map(|original| {
                text.score
                    .iter()
                    .zip(original.values())
                    .map(|((part, _), weight)| (part.clone(), weight.clone()))
                    .collect()
            }),
            ..spec.clone()
        });
    }
    out.extend(other_weights(spec));
    out
}

/// The score with each part in turn counting half as much and half as much again, and the others making up for it.
fn other_weights(spec: &TomlStrategySpec) -> Vec<TomlStrategySpec> {
    let parts = spec.score_parts().unwrap_or_default();
    if parts.len() < 2 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for changed in 0..parts.len() {
        for factor in [0.5, 1.5] {
            let weight = parts[changed].1 * factor;
            if weight >= 1.0 {
                continue;
            }
            let others = (1.0 - weight) / (1.0 - parts[changed].1);
            let mut left = Decimal::ONE_HUNDRED;
            let mut score = BTreeMap::new();
            let mut valid = true;
            for (n, (part, old)) in parts.iter().enumerate() {
                let new = if n == changed { weight } else { old * others };
                let new = Decimal::from_f64(new * 100.0)
                    .unwrap_or_default()
                    .round_dp(2);
                // The last one takes what rounding left, so that they are 100% together.
                let new = if n + 1 == parts.len() { left } else { new };
                if new <= Decimal::ZERO || new >= Decimal::ONE_HUNDRED {
                    valid = false;
                    break;
                }
                left -= new;
                score.insert(part.clone(), format!("{}%", new.normalize()));
            }
            if valid {
                out.push(TomlStrategySpec {
                    score: Some(score),
                    ..spec.clone()
                });
            }
        }
    }
    out
}

/// An order that has not been answered yet.
#[derive(Clone, Serialize, Deserialize)]
struct Pending {
    client_order_id: String,
    /// Quantity not filled yet.
    left: Decimal,
    /// What a buy of `left` is expected to cost; zero for a sell.
    cost: Decimal,
    /// Whether some of it filled.
    begun: bool,
    /// Whether it is a sell that was still open when the buys went out.
    late: bool,
}

/// What [`RebalanceStrategy`] cannot work out again from past bars: they are shown to it without an
/// account.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Memory {
    /// Number of the last order.
    seq: u64,
    period: Option<i64>,
    /// Weights from the last rebalance, for every symbol. Empty before the first one.
    targets: BTreeMap<InstrumentId, Decimal>,
    /// Sells went out, and the buys that they pay for did not.
    owes_buys: bool,
    /// A late sell brought cash that no buy has used yet.
    late_cash: bool,
    /// Symbols whose last buy was refused or cancelled, whole or in part. They alone are tried again
    /// on the next finished day: the others keep to the schedule.
    refused: BTreeSet<InstrumentId>,
    pending: BTreeMap<InstrumentId, Pending>,
    /// The first day of a period on which there was no account to rebalance.
    due: Option<i64>,
}

/// Holds a basket at its target weights.
///
/// Weights are shares of the account: cash plus open positions at their last closes. The weight of
/// a symbol that is not held (no price yet, `hold_if` fails, not among the `top`) stays in cash.
pub struct RebalanceStrategy {
    name: String,
    plan: Plan,
    screen: Screen,
    memory: Memory,
    /// The day of the latest event.
    day: Option<i64>,
    /// Symbols this day has to wait for. Only they can be traded on it.
    live: BTreeSet<InstrumentId>,
    /// Symbols of `live` without a finished bar on this day.
    awaited: BTreeSet<InstrumentId>,
    last_day: BTreeMap<InstrumentId, i64>,
    closes: BTreeMap<InstrumentId, Price>,
    /// The day of a rebalance that was made later.
    made_up: Option<i64>,
    warnings: BTreeMap<InstrumentId, String>,
    reasons: Reasons,
    /// What the newest rebalance chose.
    choice: Option<BasketChoice>,
    /// The days from the first one on are decided without these symbols.
    without: (i64, BTreeSet<InstrumentId>),
}

impl RebalanceStrategy {
    pub(crate) fn new(
        name: impl Into<String>,
        plan: Plan,
        text: &RuleText,
        references: &[Bar],
    ) -> Result<Self, EngineError> {
        Ok(Self {
            name: name.into(),
            plan,
            screen: Screen::new(text, references)?,
            memory: Memory::default(),
            day: None,
            live: BTreeSet::new(),
            awaited: BTreeSet::new(),
            last_day: BTreeMap::new(),
            closes: BTreeMap::new(),
            made_up: None,
            warnings: BTreeMap::new(),
            reasons: Reasons::new(),
            choice: None,
            without: (i64::MAX, BTreeSet::new()),
        })
    }

    fn start_day(&mut self, day: i64) {
        self.day = Some(day);
        self.live = self
            .last_day
            .iter()
            .filter(|(_, last)| day - **last <= LIVE_DAYS)
            .map(|(instrument, _)| instrument.clone())
            .collect();
        if self.live.is_empty() {
            self.live = self.plan.weights.keys().cloned().collect();
        }
        if day >= self.without.0 {
            self.live.retain(|symbol| !self.without.1.contains(symbol));
        }
        self.awaited.clone_from(&self.live);
    }

    /// Whether the basket has shares, and this day has none of them.
    fn only_coins_trade(&self) -> bool {
        has_coins_and_shares(self.plan.weights.keys())
            && self.live.iter().all(InstrumentId::is_crypto_pair)
    }

    /// Weight of every symbol until the next rebalance.
    fn choose(&self, ctx: &StrategyContext<'_>) -> BTreeMap<InstrumentId, Decimal> {
        let mut targets = self.plan.weights.clone();
        for (instrument, weight) in &mut targets {
            // Without conditions a symbol keeps its target before it is listed, so that the drift
            // rule buys it as soon as it trades.
            let held = !self.screen.has_conditions()
                || (self.live.contains(instrument) && self.screen.passes(instrument));
            if self.plan.top.is_some() || !held {
                *weight = Decimal::ZERO;
            }
        }
        if let Some(top) = self.plan.top {
            let passed: Vec<&InstrumentId> = self
                .live
                .iter()
                .filter(|i| !self.plan.leaving.contains(*i) && self.screen.passes(i))
                .collect();
            let parts: Vec<_> = passed.iter().map(|i| self.screen.parts(i)).collect();
            let ranks = ranks(&self.plan.score, &parts).into_iter().zip(passed);
            let mut ranked: Vec<(f64, &InstrumentId)> =
                ranks.filter_map(|(rank, i)| Some((rank?, i))).collect();
            by_rank(&mut ranked);
            let held = ranked.iter().map(|(_, i)| {
                let position = ctx.ledger.position(i);
                position.is_some_and(|p| p.net_qty() > Decimal::ZERO)
            });
            let chosen = chosen(&held.collect::<Vec<_>>(), top, self.plan.keep);
            for ((_, instrument), _) in ranked.iter().zip(chosen).filter(|(_, chosen)| *chosen) {
                targets.insert((*instrument).clone(), self.plan.weights[*instrument]);
            }
        }
        targets
    }

    /// The choice that was just made, with every symbol and its reason.
    fn record(&self, ctx: &StrategyContext<'_>) -> BasketChoice {
        let held = |id: &&InstrumentId| {
            let position = ctx.ledger.position(id);
            position.is_some_and(|p| p.net_qty() > Decimal::ZERO)
        };
        let (leaving, listed): (Vec<_>, Vec<_>) =
            (self.plan.weights.keys()).partition(|id| self.plan.leaving.contains(*id));
        // One without a price of this day is not judged on an older one.
        let seen = listed.iter().map(|id| {
            if self.live.contains(*id) {
                (self.screen.checks(id), self.screen.parts(id))
            } else {
                (None, None)
            }
        });
        let owned = listed.iter().copied().filter(held).cloned().collect();
        let ground = (&self.plan.score[..], self.plan.top, self.plan.keep);
        let judged = screen::conclude(ground, &listed, seen.collect(), &owned);
        let rows = listed.iter().zip(judged).map(|(id, judged)| Chosen {
            instrument: (*id).clone(),
            held: owned.contains(*id),
            close: self
                .closes
                .get(*id)
                .copied()
                .filter(|_| self.live.contains(*id)),
            judged,
        });
        BasketChoice {
            day: self.day.unwrap_or_default(),
            rows: rows.collect(),
            leaving: leaving.into_iter().filter(held).cloned().collect(),
        }
    }

    /// Decide what to do at the end of `day`.
    fn finish_day(&mut self, day: i64, ctx: &StrategyContext<'_>) -> Vec<OrderIntent> {
        let Some(currency) = self.plan.weights.keys().next().map(|i| ctx.currency_of(i)) else {
            return Vec::new();
        };
        // Symbols outside the basket belong to the account too.
        let mut marks = self.closes.clone();
        for instrument in ctx.ledger.positions.keys() {
            if let Some(price) = ctx.last_price(instrument) {
                marks.entry(instrument.clone()).or_insert(price);
            }
        }
        let period = self.plan.every.map(|every| every.period(day));
        // An unknown equity leaves the rebalance due, so the next day tries again.
        let equity = match ctx.ledger.equity(currency, &marks) {
            Ok(equity) if equity > Decimal::ZERO => equity,
            _ => {
                if !self.memory.targets.is_empty() && period != self.memory.period {
                    self.memory.due.get_or_insert(day);
                }
                return Vec::new();
            }
        };

        let mut out;
        let mut unsold = BTreeSet::new();
        if self.memory.targets.is_empty() || period != self.memory.period {
            self.memory.targets = self.choose(ctx);
            if self.plan.recorded {
                self.choice = Some(self.record(ctx));
            }
            self.memory.period = period;
            self.made_up = self.memory.due.take();
            (out, unsold) = self.cancel_outdated();
        } else {
            out = self.sell_leaving(ctx);
            if self.memory.owes_buys {
                out.extend(self.buys(ctx, currency, equity, false));
                return out;
            }
            if !self.drifted(ctx, equity) {
                out.extend(self.buys(ctx, currency, equity, !self.memory.late_cash));
                return out;
            }
        }

        let sells = self.sells(ctx, equity, &unsold);
        if sells.is_empty() {
            out.extend(self.buys(ctx, currency, equity, false));
            return out;
        }
        self.memory.owes_buys = true;
        out.extend(sells);
        out
    }

    /// Sell what is no longer in the user's list, without a new choice between the others. The cash stays until then.
    fn sell_leaving(&mut self, ctx: &StrategyContext<'_>) -> Vec<OrderIntent> {
        let leaving = self.live.intersection(&self.plan.leaving);
        let held = self.open_to_orders(ctx, leaving).into_iter();
        let held: Vec<_> = held
            .filter(|(_, _, held, _)| *held > Decimal::ZERO)
            .collect();
        held.into_iter()
            .map(|(id, _, held, _)| self.order(id, Side::Sell, held, Decimal::ZERO))
            .collect()
    }

    /// Cancel the sells and what is left of partly filled buys, whose quantities are from before this
    /// rebalance. Also returns the symbols of the sells.
    fn cancel_outdated(&mut self) -> (Vec<OrderIntent>, BTreeSet<InstrumentId>) {
        let (mut out, mut unsold) = (Vec::new(), BTreeSet::new());
        self.memory.pending.retain(|instrument, order| {
            let sell = order.cost.is_zero();
            if !sell && !order.begun {
                return true;
            }
            out.push(OrderIntent::Cancel {
                client_order_id: order.client_order_id.clone(),
                instrument: instrument.clone(),
            });
            if sell {
                unsold.insert(instrument.clone());
            }
            false
        });
        (out, unsold)
    }

    /// Symbols that can be traded now, with their close, holding and target weight.
    fn tradable(
        &self,
        ctx: &StrategyContext<'_>,
    ) -> Vec<(InstrumentId, Decimal, Decimal, Decimal)> {
        self.open_to_orders(ctx, self.live.iter())
    }

    /// Those of `symbols` that have a price and no order, as [`Self::tradable`] lists them.
    fn open_to_orders<'a>(
        &self,
        ctx: &StrategyContext<'_>,
        symbols: impl Iterator<Item = &'a InstrumentId>,
    ) -> Vec<(InstrumentId, Decimal, Decimal, Decimal)> {
        symbols
            .filter(|i| !self.memory.pending.contains_key(i))
            .filter_map(|i| {
                let close = self.closes.get(i)?.as_decimal();
                let held = ctx
                    .ledger
                    .position(i)
                    .map_or(Decimal::ZERO, |p| p.net_qty());
                let target = self.memory.targets.get(i).copied()?;
                (close > Decimal::ZERO).then(|| (i.clone(), close, held, target))
            })
            .collect()
    }

    /// Whether a holding is too far from the whole shares that fit its target. Against the target
    /// itself, a share that costs more than its weight would trigger every day, as would one whose
    /// buy is refused every day.
    fn drifted(&self, ctx: &StrategyContext<'_>, equity: Decimal) -> bool {
        let Some(limit) = self.plan.drift else {
            return false;
        };
        self.tradable(ctx).iter().any(|(i, close, held, target)| {
            let off = (held - goal(i, *close, *target, equity)).abs();
            !self.memory.refused.contains(i) && off * close / equity * Decimal::ONE_HUNDRED > limit
        })
    }

    fn worth_it(&self, qty: Decimal, close: Decimal, equity: Decimal) -> bool {
        qty > Decimal::ZERO && qty * close * Decimal::ONE_HUNDRED >= self.plan.min_trade * equity
    }

    /// Sell what is above the targets, also of the `unsold` symbols that no longer trade.
    fn sells(
        &mut self,
        ctx: &StrategyContext<'_>,
        equity: Decimal,
        unsold: &BTreeSet<InstrumentId>,
    ) -> Vec<OrderIntent> {
        let mut out = Vec::new();
        let symbols = self.live.union(unsold);
        for (instrument, close, held, target) in self.open_to_orders(ctx, symbols) {
            let goal = goal(&instrument, close, target, equity);
            let qty = held - goal;
            if self.worth_it(qty, close, equity) {
                out.push(self.order(instrument, Side::Sell, qty, Decimal::ZERO));
            }
        }
        out
    }

    /// Buy up to the targets with the cash that is there, or only what was refused before. When it
    /// is not enough for all, every buy shrinks by the same factor.
    fn buys(
        &mut self,
        ctx: &StrategyContext<'_>,
        currency: Currency,
        equity: Decimal,
        only_refused: bool,
    ) -> Vec<OrderIntent> {
        (self.memory.owes_buys, self.memory.late_cash) = (false, false);
        for (instrument, order) in &mut self.memory.pending {
            order.late = order.cost.is_zero()
                && self.live.contains(instrument)
                // What this one brings waits for the next choice.
                && !self.plan.leaving.contains(instrument);
        }
        let mut wanted = Vec::new();
        for (instrument, close, held, target) in self.tradable(ctx) {
            if !self.memory.refused.remove(&instrument) && only_refused {
                continue;
            }
            let goal = goal(&instrument, close, target, equity);
            if goal.is_zero() && target > Decimal::ZERO {
                self.warnings.entry(instrument.clone()).or_insert_with(|| {
                    format!(
                        "{instrument}: {}% of the account was not enough for one share at {close}",
                        target.round_dp(2).normalize()
                    )
                });
            }
            if self.worth_it(goal - held, close, equity) {
                wanted.push((instrument, close, goal - held));
            }
        }
        let promised: Decimal = self.memory.pending.values().map(|p| p.cost).sum();
        let spendable = (ctx.ledger.cash_balance(currency).amount - promised)
            * (Decimal::ONE - CASH_RESERVE_PCT / Decimal::ONE_HUNDRED);
        let cost: Decimal = wanted.iter().map(|(_, close, qty)| close * qty).sum();
        let mut out = Vec::new();
        for (instrument, close, mut qty) in wanted {
            if cost > spendable {
                qty = round_down(&instrument, qty * spendable.max(Decimal::ZERO) / cost);
            }
            if self.worth_it(qty, close, equity) {
                out.push(self.order(instrument, Side::Buy, qty, qty * close));
            }
        }
        out
    }

    fn order(
        &mut self,
        instrument: InstrumentId,
        side: Side,
        qty: Decimal,
        cost: Decimal,
    ) -> OrderIntent {
        let id = next_order_id(&self.name, &mut self.memory.seq);
        let pending = Pending {
            client_order_id: id.clone(),
            left: qty,
            cost,
            begun: false,
            late: false,
        };
        self.memory.pending.insert(instrument.clone(), pending);
        let reason = Reason::new(ReasonKind::Rebalance, "rebalance");
        self.reasons.push((id.clone(), reason));
        market_submit(id, instrument, side, Qty::new(qty))
    }
}

/// See [`TomlStrategySpec::ranks`].
pub(crate) fn ranks(score: &[(String, f64)], parts: &[Option<Vec<f64>>]) -> Vec<Option<f64>> {
    if score.is_empty() {
        return parts
            .iter()
            .map(|one| one.as_ref()?.first().copied())
            .collect();
    }
    let sum = |places: &Vec<f64>| {
        places
            .iter()
            .zip(score)
            .map(|(place, (_, w))| place * w)
            .sum()
    };
    places(parts)
        .iter()
        .map(|one| one.as_ref().map(sum))
        .collect()
}

/// The place of each symbol in each part, from 0 for the lowest to 100 for the highest value. Equal values share the
/// middle of their places. A symbol on its own is in the middle.
pub(crate) fn places(parts: &[Option<Vec<f64>>]) -> Vec<Option<Vec<f64>>> {
    let known: Vec<&Vec<f64>> = parts.iter().flatten().collect();
    let place = |part: usize, value: f64| {
        let of_part = || known.iter().filter_map(|one| one.get(part));
        let below = of_part().filter(|other| **other < value).count() as f64;
        let equal = of_part().filter(|other| **other == value).count() as f64 - 1.0;
        match known.len() {
            0 | 1 => 50.0,
            n => (below + equal / 2.0) / (n - 1) as f64 * 100.0,
        }
    };
    let all = |one: &Vec<f64>| {
        one.iter()
            .enumerate()
            .map(|(n, value)| place(n, *value))
            .collect()
    };
    parts.iter().map(|one| one.as_ref().map(all)).collect()
}

/// Put the highest rank first, and equal ones in the order of their names.
pub(crate) fn by_rank(ranked: &mut [(f64, &InstrumentId)]) {
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
}

/// Which places are held after a choice. `held` says for each place, the best first, whether it is held now.
/// What is held stays down to place `keep`, and the best of the others fill up to `top`.
pub(crate) fn chosen(held: &[bool], top: usize, keep: Option<usize>) -> Vec<bool> {
    let keep = keep.unwrap_or(0).min(held.len());
    let mut chosen = vec![false; held.len()];
    let stay = (0..keep).filter(|place| held[*place]);
    let others = (0..held.len()).filter(|place| *place >= keep || !held[*place]);
    for place in stay.chain(others).take(top) {
        chosen[place] = true;
    }
    chosen
}

/// Quantity that makes up `target` percent of `equity`, rounded down.
fn goal(instrument: &InstrumentId, close: Decimal, target: Decimal, equity: Decimal) -> Decimal {
    round_down(instrument, equity * target / Decimal::ONE_HUNDRED / close)
}

impl Strategy for RebalanceStrategy {
    fn reasons(&self) -> Reasons {
        self.reasons.clone()
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        self.reasons.clear();
        let event = &env.payload;
        let instrument = event.instrument();
        if !self.plan.weights.contains_key(instrument) || !self.screen.update(event) {
            return Vec::new();
        }
        let day = trading_day(event);
        if self.day.is_none_or(|current| day > current) {
            self.start_day(day);
        }
        self.last_day.insert(instrument.clone(), day);
        // A symbol that just appeared, or came back, takes part from its next day on. Until then
        // nothing may depend on whether its bar arrived before or after the others.
        if !self.live.contains(instrument) {
            return Vec::new();
        }
        if let Some(close) = ctx.last_price(instrument) {
            self.closes.insert(instrument.clone(), close);
        }
        if self.awaited.remove(instrument) && self.awaited.is_empty() {
            // Prices that begin on a weekend would let a coin make the first rebalance without the shares.
            if self.memory.targets.is_empty() && self.only_coins_trade() {
                return Vec::new();
            }
            return self.finish_day(day, ctx);
        }
        Vec::new()
    }

    fn on_execution(&mut self, env: &EventEnvelope<ExecutionEvent>, _ctx: &StrategyContext<'_>) {
        let answered = match &env.payload {
            ExecutionEvent::Accepted { .. } => return,
            ExecutionEvent::Filled(fill) => &fill.client_order_id,
            ExecutionEvent::Cancelled { client_order_id }
            | ExecutionEvent::Rejected {
                client_order_id, ..
            } => client_order_id,
        };
        let refused = &mut self.memory.refused;
        self.memory.pending.retain(|instrument, order| {
            if order.client_order_id != *answered {
                return true;
            }
            if let ExecutionEvent::Filled(fill) = &env.payload {
                self.memory.late_cash |= order.late;
                let left = order.left - fill.fill_qty.as_decimal();
                if left > Decimal::ZERO {
                    order.cost = order.cost * left / order.left;
                    (order.left, order.begun) = (left, true);
                    return true;
                }
                return false;
            }
            // What the cash did not pay for is not tried again once a part was bought. Sells cost
            // nothing.
            let no_cash = order.begun && matches!(env.payload, ExecutionEvent::Rejected { .. });
            if !no_cash && !order.cost.is_zero() {
                refused.insert(instrument.clone());
            }
            false
        });
    }

    fn on_reference(&mut self, bar: &Bar) {
        self.screen.on_reference(bar);
    }

    fn take_choice(&mut self) -> Option<BasketChoice> {
        self.choice.take()
    }

    fn leave_out(&mut self, symbols: &[InstrumentId], newest: &Bar) {
        let day = trading_day(&MarketEvent::Bar(newest.clone()));
        self.without = (day, symbols.iter().cloned().collect());
    }

    fn save(&self) -> Option<Value> {
        serde_json::to_value(&self.memory).ok()
    }

    fn restore(&mut self, saved: &Value) -> Result<(), EngineError> {
        self.memory = saved_state(saved)?;
        if self.plan.recorded && !self.memory.targets.is_empty() {
            // The list can have changed since. What left it is sold, and what is new has no target until the next choice.
            let (memory, plan) = (&mut self.memory, &self.plan);
            memory.targets.retain(|id, _| plan.weights.contains_key(id));
            memory.pending.retain(|id, _| plan.weights.contains_key(id));
            memory.refused.retain(|id| plan.weights.contains_key(id));
            let leaving = plan.leaving.iter();
            memory
                .targets
                .extend(leaving.map(|id| (id.clone(), Decimal::ZERO)));
        }
        Ok(())
    }

    fn missed_rebalance(&self) -> Option<MissedRebalance> {
        let missed = |day, made_up| MissedRebalance { day, made_up };
        let due = self.memory.due.map(|day| missed(day, false));
        due.or(self.made_up.map(|day| missed(day, true)))
    }

    fn clear_warnings(&mut self) {
        self.warnings.clear();
    }

    fn warnings(&self) -> Vec<String> {
        let mut all: Vec<String> = self.warnings.values().cloned().collect();
        if self.memory.targets.is_empty() {
            all.push(
                "nothing was decided: there was no day on which all symbols of the basket traded"
                    .into(),
            );
        }
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn periods_follow_the_calendar() {
        // 2023-12-31 (a Sunday), 2024-01-01, 02-29, 03-01, 04-01 and 12-31.
        let days = [19_722, 19_723, 19_782, 19_783, 19_814, 20_088];
        let dates = days.map(year_month);
        assert_eq!(
            dates,
            [
                (2023, 12),
                (2024, 1),
                (2024, 2),
                (2024, 3),
                (2024, 4),
                (2024, 12)
            ]
        );
        assert_eq!(year_month(-1), (1969, 12));
        let periods = |every: Every| days.map(|d| every.period(d) - every.period(days[1]));
        assert_eq!(periods(Every::Month), [-1, 0, 1, 2, 3, 11]);
        assert_eq!(periods(Every::Quarter), [-1, 0, 0, 0, 1, 3]);
        assert_eq!(periods(Every::Year), [-1, 0, 0, 0, 0, 0]);
        assert_eq!(periods(Every::Week), [-1, 0, 8, 8, 13, 52]);
    }

    #[test]
    fn neighbours_keep_exact_score_weights_and_skip_degenerate_rounding() {
        let toml = r#"
name = "s"
kind = "rebalance"
every = "month"
top = 2
rank_by = "score"
[score]
"return(20)" = "33.333%"
"return(60)" = "33.333%"
"return(120)" = "33.334%"
"#;
        let spec = TomlStrategySpec::from_toml(toml).unwrap();
        let found = neighbours(&spec);
        // Any neighbour created by scaling rule windows preserves the original 3-decimal weights summing to 100%.
        let window_scaled: Vec<_> = found
            .iter()
            .filter(|s| {
                s.score.as_ref().is_some_and(|m| {
                    m.keys()
                        .any(|k| k != "return(20)" && k != "return(60)" && k != "return(120)")
                })
            })
            .collect();
        assert!(!window_scaled.is_empty());
        for s in window_scaled {
            let mut weights: Vec<&str> = s
                .score
                .as_ref()
                .unwrap()
                .values()
                .map(String::as_str)
                .collect();
            weights.sort_unstable();
            assert_eq!(weights, ["33.333%", "33.333%", "33.334%"]);
            assert!(s.score_weights().is_ok());
        }

        // Degenerate rounding (99.9975% -> 100%, leaving 0% for the other part) is skipped.
        let extreme = TomlStrategySpec::from_toml(
            r#"
name = "e"
kind = "rebalance"
every = "month"
top = 2
rank_by = "score"
[score]
"return(20)" = "99.995%"
"return(60)" = "0.005%"
"#,
        )
        .unwrap();
        for s in other_weights(&extreme) {
            let weights = s.score_weights().unwrap();
            assert!(
                weights
                    .iter()
                    .all(|(_, w)| *w > Decimal::ZERO && *w < Decimal::ONE_HUNDRED)
            );
        }
    }

    #[test]
    fn rebalance_rejects_max_extension_atr() {
        let spec = TomlStrategySpec::from_toml(
            r#"
name = "r"
kind = "rebalance"
every = "month"
max_extension_atr = 3.0
[weights]
AAPL = "100%"
"#,
        )
        .unwrap();
        let err = spec.check_rebalance_fields().unwrap_err().to_string();
        assert!(err.contains("max_extension_atr"), "{err}");
    }
}
