//! The list of holdings: its order, its groups, the weights, and what the imported trades earned.

use super::facts::{Own, Share, View};
use crate::cli::returns::Report;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::cmp::Ordering;
use std::sync::Arc;
use stockwise_types::{Currency, InstrumentId};

/// What the list can be sorted by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum By {
    Name,
    #[default]
    Part,
    Day,
    Price,
    Cost,
    Gain,
    Earned,
    Index,
}

impl By {
    /// With the head of its column.
    pub(super) const EACH: [(Self, &'static str, &'static str); 8] = [
        (Self::Name, "name", "Share"),
        (Self::Part, "part", "Part"),
        (Self::Day, "day", "Latest day"),
        (Self::Price, "price", "Price"),
        (Self::Cost, "cost", "Average cost"),
        (Self::Gain, "gain", "Against cost"),
        (Self::Earned, "earned", "After charges"),
        (Self::Index, "index", "Same money in the index"),
    ];

    /// Whether the order tells which amount is larger, also while the amounts are hidden.
    pub(super) fn is_amount(self) -> bool {
        matches!(self, Self::Cost | Self::Gain | Self::Earned | Self::Index)
    }

    fn key(self) -> &'static str {
        let each = Self::EACH.iter().find(|(by, ..)| *by == self);
        each.map_or("part", |(_, key, _)| key)
    }
}

/// The lines that the weights can be compared with, in percent.
pub(super) const LINES: std::ops::RangeInclusive<u32> = 5..=50;

/// What an address of the list asks for. Nothing else gets further than this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Listed {
    pub by: By,
    /// The largest first.
    pub down: bool,
    /// The place in [`View::groups`], from 1. 0 is every share.
    pub group: usize,
    pub line: u32,
}

impl Default for Listed {
    fn default() -> Self {
        Self {
            by: By::default(),
            down: true,
            group: 0,
            line: 25,
        }
    }
}

impl Listed {
    /// From what follows the `?`. `None` unless every part is known and there once.
    pub(super) fn parse(query: &str) -> Option<Self> {
        let number = |text: &str| -> Option<u32> {
            let short = (1..=4).contains(&text.len());
            let digits = text.bytes().all(|b| b.is_ascii_digit());
            (short && digits).then(|| text.parse().ok())?
        };
        let (mut sort, mut group, mut line) = (None, None, None);
        for part in query.split('&') {
            let (name, value) = part.split_once('=')?;
            let again = match name {
                "sort" => {
                    let (key, down) = match value.strip_prefix('-') {
                        Some(key) => (key, true),
                        None => (value, false),
                    };
                    let (by, ..) = By::EACH.iter().find(|(_, each, _)| *each == key)?;
                    sort.replace((*by, down)).is_some()
                }
                "group" => group.replace(number(value)? as usize).is_some(),
                "line" => {
                    let chosen = number(value).filter(|line| LINES.contains(line))?;
                    line.replace(chosen).is_some()
                }
                _ => return None,
            };
            if again {
                return None;
            }
        }
        let usual = Self::default();
        let (by, down) = sort.unwrap_or((usual.by, usual.down));
        Some(Self {
            by,
            down,
            group: group.unwrap_or(usual.group),
            line: line.unwrap_or(usual.line),
        })
    }

    pub(super) fn address(self) -> String {
        format!(
            "holdings?sort={}{}&group={}&line={}",
            if self.down { "-" } else { "" },
            self.by.key(),
            self.group,
            self.line
        )
    }
}

/// An answer that arrives after the page.
#[derive(Debug, Default)]
pub(super) enum Later<T> {
    #[default]
    Asking,
    Known(Arc<T>),
    /// Why there is none.
    Failed(String),
}

// By hand, because `T` itself is never copied.
impl<T> Clone for Later<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Asking => Self::Asking,
            Self::Known(known) => Self::Known(Arc::clone(known)),
            Self::Failed(why) => Self::Failed(why.clone()),
        }
    }
}

/// What the imported trades earned.
pub(super) enum Earned {
    /// No trades are imported.
    NoTrades,
    Later(Later<Report>),
    /// From before, and why it could not be worked out again.
    Older(Arc<Report>, String),
}

/// One line of the list.
pub(super) struct Line<'a> {
    pub share: &'a Share,
    pub own: &'a Own,
    /// Profit after charges, as in `holdings returns`.
    pub earned: Option<Decimal>,
    /// Profit of the same money in the index fund.
    pub index: Option<Decimal>,
}

/// The shares of the chosen group in the chosen order. One without the number stands at the end.
pub(super) fn lines<'a>(view: &'a View, asked: Listed, report: Option<&Report>) -> Vec<Line<'a>> {
    let group = asked.group.checked_sub(1).and_then(|n| view.groups.get(n));
    let fits = |id: &InstrumentId| group.is_none_or(|(_, ids)| ids.contains(id));
    let held = view.shares.iter().filter(|s| fits(&s.id));
    let mut lines: Vec<Line<'_>> = held
        .filter_map(|share| {
            let own = share.held.as_ref()?;
            let result = report.and_then(|r| {
                let mut shares = r.returns.shares.iter();
                shares.find(|one| one.instrument == share.id)
            });
            let daily = report.and_then(|r| r.daily.as_ref());
            Some(Line {
                share,
                own,
                earned: result.map(|one| one.profit),
                index: result.and_then(|_| daily?.in_index.get(&share.id).copied()),
            })
        })
        .collect();
    let number = |line: &Line<'_>| match asked.by {
        By::Name => None,
        By::Part => line.own.part,
        By::Day => line.share.day_pct,
        By::Price => line.share.last,
        By::Cost => line.own.cost,
        By::Gain => line.own.gain,
        By::Earned => line.earned,
        By::Index => line.index,
    };
    let turn = |order: Ordering| if asked.down { order.reverse() } else { order };
    lines.sort_by(|a, b| {
        let first = match (number(a), number(b)) {
            (Some(a), Some(b)) => turn(a.cmp(&b)),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) if asked.by == By::Name => turn(a.share.symbol.cmp(&b.share.symbol)),
            (None, None) => Ordering::Equal,
        };
        first.then_with(|| a.share.symbol.cmp(&b.share.symbol))
    });
    lines
}

/// What `lines` are worth in each currency. Two currencies are never added here.
pub(super) fn worth(lines: &[Line<'_>]) -> Vec<(Currency, Decimal)> {
    let mut sums: Vec<(Currency, Decimal)> = Vec::new();
    for line in lines {
        let Some((currency, value)) = line.share.currency.zip(line.own.value) else {
            continue;
        };
        match sums.iter_mut().find(|(known, _)| *known == currency) {
            Some((_, sum)) => *sum = sum.saturating_add(value),
            None => sums.push((currency, value)),
        }
    }
    sums
}

/// How much is in each share, and what a limit for the largest would change.
#[derive(Debug, PartialEq)]
pub(super) struct Weights {
    /// Symbol, number, part now, and part when nothing could be over the line. The largest first.
    pub shares: Vec<(String, usize, Decimal, Option<f64>)>,
    /// How much is over the line, in percent of everything.
    pub over: Decimal,
}

pub(super) fn weights(view: &View, line: u32) -> Weights {
    let mut shares: Vec<(String, usize, Decimal, Option<f64>)> = view
        .shares
        .iter()
        .filter_map(|s| Some((s.symbol.clone(), s.number, s.held.as_ref()?.part?, None)))
        .collect();
    shares.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    let limit = Decimal::from(line);
    let over = shares
        .iter()
        .map(|s| (s.2 - limit).max(Decimal::ZERO))
        .sum();
    let parts: Vec<f64> = shares.iter().filter_map(|s| s.2.to_f64()).collect();
    if over > Decimal::ZERO && parts.len() == shares.len() {
        for (share, part) in shares.iter_mut().zip(kept_to(&parts, f64::from(line))) {
            share.3 = Some(part);
        }
    }
    Weights { shares, over }
}

/// `parts` when none is over `line` and what is taken off goes to the others in proportion. Empty when there are
/// too few of them for that.
fn kept_to(parts: &[f64], line: f64) -> Vec<f64> {
    let whole: f64 = parts.iter().sum();
    if line * parts.len() as f64 + 1e-9 < whole {
        return Vec::new();
    }
    let mut out = parts.to_vec();
    // Each round puts at least one more share on the line.
    for _ in 0..parts.len() {
        let extra: f64 = out.iter().map(|p| (p - line).max(0.0)).sum();
        if extra < 1e-9 {
            break;
        }
        let free: f64 = out.iter().filter(|p| **p < line).sum();
        if free <= 0.0 {
            return Vec::new();
        }
        for part in &mut out {
            *part = if *part >= line {
                line
            } else {
                *part + extra * *part / free
            };
        }
    }
    out
}

#[cfg(test)]
#[path = "list_tests.rs"]
pub(crate) mod tests;
