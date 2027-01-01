//! What a basket file chooses from a list today, and why (`kind = "rebalance"`).
//!
//! The conditions, the ranking and the choice are those of [`crate::RebalanceStrategy`], so a screen shows what
//! `backtest` and `run` would hold after a rebalance on the last finished day.

use crate::error::EngineError;
use crate::rebalance::{by_rank, chosen, places, ranks};
use crate::rules::{self, Check, Screen, TURNOVER_BARS};
use crate::toml_strategy::{StrategyKind, TomlStrategySpec};
use crate::volume::DEFAULT_MAX_VOLUME_PCT;
use crate::{Weights, price_limit};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use stockwise_bus::hours;
use stockwise_types::{Bar, InstrumentId, MarketEvent};

/// What became of a symbol in a screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// It is among the best, or there is no `top` and it passed.
    Chosen,
    /// It was chosen before, and is not below place `keep` yet.
    Stays,
    /// It passed, and others are better.
    NoRoom,
    /// A condition does not hold.
    Out,
    /// Too little is known.
    NoAnswer,
    /// A condition names something that it cannot have, such as the dividends of an index.
    DoesNotApply,
    /// One that a newer StockWise wrote down and this one does not know.
    #[serde(other)]
    NotKnown,
}

impl Status {
    /// Whether the basket would hold it.
    #[must_use]
    pub const fn is_held(self) -> bool {
        matches!(self, Self::Chosen | Self::Stays)
    }

    /// Whether every condition holds.
    #[must_use]
    pub const fn passed(self) -> bool {
        matches!(self, Self::Chosen | Self::Stays | Self::NoRoom)
    }
}

/// One symbol of a screen.
#[derive(Debug, Clone, PartialEq)]
pub struct Judged {
    pub status: Status,
    /// Its place among those that passed, from 1. `None` without a ranking.
    pub place: Option<usize>,
    /// The value of `rank_by`.
    pub rank: Option<f64>,
    /// What it needs to be held, in the order of the file.
    pub checks: Vec<Check>,
    /// With a score, its place among those that passed in each part: from 0 for the last to 100 for the first.
    pub parts: Vec<(String, f64)>,
}

impl Judged {
    /// Why it is not held: the conditions that do not hold, or else what is not known.
    pub fn against(&self) -> impl Iterator<Item = &Check> {
        let holds = match self.status {
            Status::Out => Some(false),
            _ => None,
        };
        let applies = self.status != Status::DoesNotApply;
        let fits =
            move |check: &&Check| check.applies == applies && (!applies || check.holds == holds);
        self.checks.iter().filter(fits)
    }
}

/// Fail when `spec` cannot choose between `ids`.
pub fn check_screen(spec: &TomlStrategySpec, ids: &[InstrumentId]) -> Result<(), EngineError> {
    let invalid = |message: &str| Err(EngineError::InvalidStrategySpec(message.into()));
    if spec.kind != StrategyKind::Rebalance {
        return invalid(
            "a screen needs a basket file, with kind = \"rebalance\"; for the signals of other rules use \
             `stockwise signal check`",
        );
    }
    if matches!(spec.weights, Some(Weights::Table(_))) {
        return invalid("a screen chooses from a list, so the file can't have [weights]");
    }
    let mut spec = spec.clone().with_symbols(ids);
    // A short list is no mistake here: all that pass are held.
    spec.top = spec.top.map(|top| top.min(ids.len().max(1)));
    spec.check_fields()?;
    spec.rebalance_plan()?;
    let text = spec.rule_text();
    if text.is_empty() {
        return invalid(
            "the file has nothing to choose by; add hold_if, min_turnover, or top and rank_by",
        );
    }
    spec.check_symbols()
}

/// The first condition of `spec` that compares an amount of money with a plain number, such as `close > 100`.
/// It means something else in each currency.
pub fn in_one_currency(spec: &TomlStrategySpec) -> Result<Option<String>, EngineError> {
    rules::in_one_currency(&spec.rule_text())
}

/// Judge each of `shares` at the last of its bars, the oldest first, and choose between them. `held` are the symbols
/// that were chosen before. `spec` has the bars of the symbols it looks at from
/// [`TomlStrategySpec::with_references`]. The answer has the order of `shares`.
pub fn judge(
    spec: &TomlStrategySpec,
    shares: &[(&InstrumentId, &[Bar])],
    held: &BTreeSet<InstrumentId>,
) -> Result<Vec<Judged>, EngineError> {
    let text = spec.rule_text();
    let references = spec.known_references()?;
    spec.check_figures()?;
    let mut seen = Vec::with_capacity(shares.len());
    for (id, bars) in shares {
        // One each, because the other symbols are looked up by time, and each share begins anew.
        let mut screen = Screen::new(&text, references)?;
        for bar in *bars {
            screen.update(&MarketEvent::Bar(bar.clone()));
        }
        // The bars know the currency, also where the symbol does not.
        let id = bars.last().map_or(*id, |bar| &bar.instrument);
        seen.push((screen.checks(id), screen.parts(id)));
    }
    let ids: Vec<&InstrumentId> = shares.iter().map(|(id, _)| *id).collect();
    let score = spec.score_parts()?;
    Ok(conclude((&score, spec.top, spec.keep), &ids, seen, held))
}

/// What was seen of a symbol: what it needs to be held, `None` without a price, and the parts of its rank.
type Seen = (Option<Vec<Check>>, Option<Vec<f64>>);

/// Choose between `ids` by what was `seen` of each. `held` are those
/// that are held now. The first value has the parts of the score, `top` and `keep`.
pub(crate) fn conclude(
    (score, top, keep): (&[(String, f64)], Option<usize>, Option<usize>),
    ids: &[&InstrumentId],
    seen: Vec<Seen>,
    held: &BTreeSet<InstrumentId>,
) -> Vec<Judged> {
    let (mut judged, mut parts) = (
        Vec::with_capacity(seen.len()),
        Vec::with_capacity(seen.len()),
    );
    for (found, of_rank) in seen {
        let has_prices = found.is_some();
        let checks = found.unwrap_or_default();
        let status = if checks.iter().any(|check| !check.applies) {
            Status::DoesNotApply
        } else if checks.iter().any(|check| check.holds == Some(false)) {
            Status::Out
        } else if !has_prices || checks.iter().any(|check| check.holds.is_none()) {
            Status::NoAnswer
        } else {
            Status::NoRoom
        };
        judged.push(Judged {
            status,
            place: None,
            rank: None,
            checks,
            parts: Vec::new(),
        });
        // A score compares the symbols that passed with each other. Any other value is that of the symbol alone.
        parts.push(of_rank.filter(|_| score.is_empty() || status.passed()));
    }
    for (one, rank) in judged.iter_mut().zip(ranks(score, &parts)) {
        one.rank = rank;
    }
    if !score.is_empty() {
        for (one, places) in judged.iter_mut().zip(places(&parts)) {
            let names = score.iter().map(|(part, _)| part.clone());
            one.parts = names.zip(places.into_iter().flatten()).collect();
        }
    }
    let Some(top) = top else {
        for one in judged.iter_mut().filter(|j| j.status.passed()) {
            one.status = Status::Chosen;
        }
        return judged;
    };
    let passed = ids
        .iter()
        .zip(&judged)
        .filter(|(_, one)| one.status.passed());
    let mut ranked: Vec<(f64, &InstrumentId)> = passed
        .filter_map(|(id, one)| Some((one.rank?, *id)))
        .collect();
    by_rank(&mut ranked);
    let held: Vec<bool> = ranked.iter().map(|(_, id)| held.contains(*id)).collect();
    let chosen = chosen(&held, top, keep);
    for (place, (_, id)) in ranked.iter().enumerate() {
        let Some(at) = ids.iter().position(|share| share == id) else {
            continue;
        };
        judged[at].place = Some(place + 1);
        if chosen[place] {
            judged[at].status = if place < top {
                Status::Chosen
            } else {
                Status::Stays
            };
        }
    }
    judged
}

/// The average of price times volume of the last 20 `bars`. `None` when there are fewer or none was traded, and for
/// an index, which nobody can sell.
#[must_use]
pub fn usual_turnover(bars: &[Bar]) -> Option<Decimal> {
    if bars.last()?.instrument.symbol().starts_with('^') {
        return None;
    }
    let last = bars.get(bars.len().checked_sub(TURNOVER_BARS)?..)?;
    let sum = last.iter().try_fold(Decimal::ZERO, |sum, bar| {
        sum.checked_add(bar.close.as_decimal().checked_mul(bar.volume)?)
    })?;
    Some(sum / Decimal::from(TURNOVER_BARS)).filter(|usual| *usual > Decimal::ZERO)
}

/// How many days it takes to sell `amount` of a symbol with this turnover, at the part of the volume that a backtest
/// lets an order have.
#[must_use]
pub fn days_to_sell(amount: Decimal, turnover: Decimal) -> Option<f64> {
    let each_day = turnover * DEFAULT_MAX_VOLUME_PCT / Decimal::ONE_HUNDRED;
    amount.checked_div(each_day)?.to_f64()
}

/// Whether the last of `bars` is a day on which an Indian share was locked at its price limit, and the side on which
/// nobody could trade.
#[must_use]
pub fn locked(bars: &[Bar]) -> price_limit::LimitDay {
    let [.., before, last] = bars else {
        return price_limit::LimitDay::Free;
    };
    let day = hours::session_day(&before.instrument, before.open_ts_ns);
    price_limit::LimitDay::of(Some((before.close.as_decimal(), day)), last)
}
