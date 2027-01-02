//! Strategies written as plain conditions in a TOML file (`kind = "rules"`).
//!
//! ```text
//! condition := value compare value
//! compare   := "<" | "<=" | ">" | ">=" | "crosses above" | "crosses below"
//! value     := numbers, price fields and indicators, with + - * / and parentheses
//! ```
//!
//! A price field or an indicator is that of the traded symbol, or of another one with `of`, as in
//! `sma(200) of ^NSEI`. With `on` it is one of larger bars, as in `sma(30) on 1w` or `sma(30) on 1w of ^NSEI`:
//! see [`larger`].
//!
//! With `at entry`, as in `highest(55) at entry`, it is the value on the bar that gave the signal to open the position
//! that is held. That works in `exit` only.
//!
//! Every condition is judged when a bar has finished, on that bar and earlier ones only.
//! `highest(n)` and `lowest(n)` leave the current bar out, so a close can break them; the averages
//! include it. While an indicator warms up, its condition is false.

mod larger;
mod outside;

use crate::calendar::BarSize;
use crate::error::EngineError;
use crate::figures::{self, Figures};
use crate::fill::first_price_ts_ns;
use crate::indicators::{
    AtrState, BollingerState, EmaState, MacdState, PriorExtremeState, RsiState, SmaState,
    StochasticState,
};
use crate::reason::{Reasons, of_signal};
use crate::short::Direction;
use crate::strategies::{event_high_low_close, market_submit, next_order_id};
use crate::strategy::{HeldOff, Strategy, StrategyContext, saved_state};
use larger::{Larger, Now};
use outside::Outside;
use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::ops::Range;
use std::sync::Arc;
use stockwise_bus::EventEnvelope;
use stockwise_bus::hours::Hours;
use stockwise_types::{
    Bar, Currency, ExecutionEvent, Fill, InstrumentId, MarketEvent, OrderIntent, Qty, Side,
};

/// Longest condition, in characters.
const MAX_CONDITION_CHARS: usize = 200;
/// Most conditions in a file, over `entry`, `exit` and `filter`.
const MAX_CONDITIONS: usize = 20;
/// Most different indicators in a file. Each one adds two replays to a cross-validation.
const MAX_INDICATORS: usize = 32;
/// Deepest nesting of parentheses and minus signs.
const MAX_NESTING: usize = 8;
/// Longest window, in bars.
const MAX_WINDOW: usize = 1000;
/// How many bars `min_turnover` looks at.
pub(crate) const TURNOVER_BARS: usize = 20;
/// Furthest earlier bar offset `[n]`.
const MAX_LAG: usize = 1000;

/// Everything a condition can name, with its arguments. `[, k]` is optional.
const NAMES: &[(&str, &str)] = &[
    ("open", ""),
    ("high", ""),
    ("low", ""),
    ("close", ""),
    ("volume", ""),
    ("sma", "(n)"),
    ("ema", "(n)"),
    ("rsi", "(n)"),
    ("atr", "(n)"),
    ("highest", "(n)"),
    ("lowest", "(n)"),
    ("avg_volume", "(n)"),
    ("turnover", "(n)"),
    ("return", "(n)"),
    ("sharpe", "(n)"),
    ("sortino", "(n)"),
    ("macd", "(fast, slow, signal)"),
    ("macd_signal", "(fast, slow, signal)"),
    ("macd_hist", "(fast, slow, signal)"),
    ("bb_upper", "(n[, k])"),
    ("bb_lower", "(n[, k])"),
    ("stoch_k", "(n, k)"),
    ("stoch_d", "(n, k, d)"),
];

fn allowed_names() -> String {
    let names = NAMES.iter().map(|(n, args)| format!("{n}{args}"));
    let figures = figures::NAMES.iter().map(|n| (*n).to_string());
    let names: Vec<String> = names.chain(figures).collect();
    names.join(", ")
}

/// One item of `entry`, `exit` or `filter`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(
    untagged,
    expecting = "each item must be a condition in quotes, or { any_of = [\"...\", \"...\"] }"
)]
pub enum RuleCondition {
    /// A condition that must hold.
    One(String),
    /// Conditions of which at least one must hold.
    Any(AnyOf),
}

impl RuleCondition {
    pub(crate) fn each(&mut self, change: impl FnMut(&mut String)) {
        match self {
            Self::One(text) => std::slice::from_mut(text),
            Self::Any(any) => any.any_of.as_mut_slice(),
        }
        .iter_mut()
        .for_each(change);
    }
}

/// `{ any_of = [...] }`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnyOf {
    any_of: Vec<String>,
}

impl RuleCondition {
    pub(crate) fn texts(&self) -> &[String] {
        match self {
            Self::One(text) => std::slice::from_ref(text),
            Self::Any(any) => &any.any_of,
        }
    }

    /// As in the file: a string, or `{"any_of": [...]}`.
    pub(crate) fn json(&self) -> serde_json::Value {
        match self {
            Self::One(text) => text.as_str().into(),
            Self::Any(any) => serde_json::json!({ "any_of": any.any_of }),
        }
    }

    pub(crate) fn map(&self, f: impl Fn(&str) -> String) -> Self {
        match self {
            Self::One(text) => Self::One(f(text)),
            Self::Any(any) => Self::Any(AnyOf {
                any_of: any.any_of.iter().map(|t| f(t)).collect(),
            }),
        }
    }
}

/// The three lists of a rules file as written.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct RuleText {
    pub(crate) entry: Vec<RuleCondition>,
    pub(crate) exit: Vec<RuleCondition>,
    pub(crate) filter: Vec<RuleCondition>,
    /// What a symbol needs to be held (`kind = "rebalance"`).
    pub(crate) hold_if: Vec<RuleCondition>,
    /// The value symbols are ranked by (`kind = "rebalance"`).
    pub(crate) rank_by: Option<String>,
    /// The parts of a score and how much each counts, instead of `rank_by` (`kind = "rebalance"`).
    pub(crate) score: Vec<(String, f64)>,
    /// The least turnover a symbol needs to be held, by the currency it trades in (`kind = "rebalance"`).
    pub(crate) min_turnover: BTreeMap<Currency, Decimal>,
    /// The size of the bars that the rules are judged on, once that is known.
    pub(crate) base: Option<BarSize>,
    /// The traded symbols, as far as they are known.
    pub(crate) symbols: Vec<InstrumentId>,
    /// What is known of their companies, once a command has loaded it.
    pub(crate) figures: Option<Arc<Figures>>,
}

impl RuleText {
    /// Whether nothing is written.
    pub(crate) fn is_empty(&self) -> bool {
        let lists = [&self.entry, &self.exit, &self.filter, &self.hold_if];
        lists.iter().all(|list| list.is_empty())
            && self.rank_by.is_none()
            && self.score.is_empty()
            && self.min_turnover.is_empty()
    }
}

/// A price field or an indicator with its arguments, such as `sma(200)`.
#[derive(Debug, Clone, PartialEq)]
struct Indicator {
    name: &'static str,
    windows: Vec<usize>,
    /// Band width of `bb_upper` and `bb_lower`, when written.
    width: Option<f64>,
    /// Finished bars ago from `[n]`, or 0 for the current bar.
    lag: usize,
    /// The larger bars after `on`. Without them it is one of the bars that the rule is judged on.
    on: Option<BarSize>,
    /// The symbol after `of`. Without one it is the traded symbol.
    of: Option<InstrumentId>,
    /// Its value on the bar of the signal that opened the position, and not the one of now.
    at_entry: bool,
}

/// A symbol as it is written: `AUTO:` only means that no venue was given.
fn short_name(symbol: &InstrumentId) -> String {
    symbol.to_string().trim_start_matches("AUTO:").to_string()
}

impl fmt::Display for Indicator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name)?;
        let mut args: Vec<String> = self.windows.iter().map(ToString::to_string).collect();
        args.extend(self.width.map(|k| k.to_string()));
        if !args.is_empty() {
            write!(f, "({})", args.join(", "))?;
        }
        if self.lag > 0 {
            write!(f, "[{}]", self.lag)?;
        }
        if let Some(size) = self.on {
            write!(f, " on {}", size.name())?;
        }
        if let Some(symbol) = &self.of {
            write!(f, " of {}", short_name(symbol))?;
        }
        if self.at_entry {
            f.write_str(" at entry")?;
        }
        Ok(())
    }
}

impl Indicator {
    /// Check the arguments of `name`.
    fn new(name: &str, args: &[f64]) -> Result<Self, String> {
        let figure = figures::NAMES.iter().find(|n| **n == name).copied();
        let known = NAMES.iter().find(|(n, _)| *n == name).copied();
        let Some((name, usage)) = known.or(figure.map(|n| (n, ""))) else {
            return Err(format!("unknown name `{name}`; use {}", allowed_names()));
        };
        let (windows, width) = match (usage, args) {
            ("", []) | ("(n)", [_]) | ("(n[, k])", [_]) => (args, None),
            ("(n, k)", [_, _]) | ("(n, k, d)", [_, _, _]) | ("(fast, slow, signal)", [_, _, _]) => {
                (args, None)
            }
            ("(n[, k])", [n, k]) => (std::slice::from_ref(n), Some(*k)),
            ("", _) => return Err(format!("`{name}` takes no arguments")),
            _ => return Err(format!("`{name}` is written {name}{usage}")),
        };
        if let Some(w) = windows
            .iter()
            .find(|w| w.fract() != 0.0 || !(1.0..=MAX_WINDOW as f64).contains(*w))
        {
            return Err(format!(
                "a window of `{name}` must be a whole number from 1 to {MAX_WINDOW}, got {w}"
            ));
        }
        if matches!(name, "sharpe" | "sortino")
            && let [n] = windows
            && *n < 2.0
        {
            return Err(format!("`{name}` needs at least 2 bars, got {n}"));
        }
        if usage == "(fast, slow, signal)"
            && let [fast, slow, _] = windows
            && fast >= slow
        {
            return Err(format!("`{name}` needs fast < slow, got {fast} and {slow}"));
        }
        if width.is_some_and(|k| !(k > 0.0 && k <= 10.0)) {
            return Err(format!(
                "the band width k of `{name}` must be above 0 and at most 10"
            ));
        }
        Ok(Self {
            name,
            windows: windows.iter().map(|w| *w as usize).collect(),
            width,
            lag: 0,
            on: None,
            of: None,
            at_entry: false,
        })
    }

    /// Bars of size `base` until the first value, in a rule on `symbols`.
    fn warmup(&self, base: BarSize, symbols: &[InstrumentId]) -> usize {
        let own = match (self.name, &self.windows[..]) {
            (name, []) if figures::is_figure(name) => {
                figures::bars_for(name, base, symbols).unwrap_or_default()
            }
            ("rsi" | "highest" | "lowest" | "return" | "sharpe" | "sortino", [n]) => n + 1,
            ("stoch_k", [n, k]) => n + k - 1,
            ("stoch_d", [n, k, d]) => n + k + d - 2,
            (_, [n]) => *n,
            (_, [_, slow, signal]) => slow + signal - 1,
            _ => 1,
        };
        let bars = own + self.lag;
        let Some(size) = self.on else {
            return bars;
        };
        let each = match &self.of {
            Some(symbol) => size.bars_of(base, std::slice::from_ref(symbol)),
            None => size.bars_of(base, symbols),
        };
        // The first one is left out, and the last one counts from the bar after it.
        each.saturating_mul(bars.saturating_add(1))
            .saturating_add(1)
    }

    /// Whether it is no price and no indicator, but something known of the company.
    fn is_figure(&self) -> bool {
        figures::is_figure(self.name)
    }

    /// Whether it is an amount in the currency of the judged symbol, as 1, or not, as 0. One of another symbol is
    /// the same for all.
    fn money(&self) -> i32 {
        let plain = [
            "volume",
            "avg_volume",
            "rsi",
            "return",
            "sharpe",
            "sortino",
            "stoch_k",
            "stoch_d",
        ];
        i32::from(
            self.of.is_none()
                && !plain.contains(&self.name)
                && (!self.is_figure() || self.name == figures::MARKET_CAP),
        )
    }

    /// Whether both are lines of one indicator, such as `macd(12, 26, 9)` and its signal.
    fn belongs_with(&self, other: &Self) -> bool {
        let same_windows = match (self.name, other.name) {
            ("stoch_k", "stoch_d") | ("stoch_d", "stoch_k") => {
                self.windows.get(..2) == other.windows.get(..2)
            }
            _ => self.windows == other.windows,
        };
        self.name.split('_').next() == other.name.split('_').next()
            && same_windows
            && self.on == other.on
            && self.of == other.of
            && self.at_entry == other.at_entry
    }

    /// The same indicator with every window at `quarters / 4`, rounded up.
    fn scaled(&self, quarters: usize) -> Self {
        let mut out = self.clone();
        for w in &mut out.windows {
            *w = (*w * quarters).div_ceil(4);
        }
        out
    }
}

/// One finished bar. A tick or a book has one price and no volume.
#[derive(Debug, Clone)]
struct Sample {
    open_ns: i64,
    end_ns: i64,
    open: f64,
    high: f64,
    low: f64,
    close: f64,
    volume: Option<f64>,
}

impl Sample {
    fn of(event: &MarketEvent) -> Option<Self> {
        let (high, low, close) = event_high_low_close(event)?;
        let (open, volume) = match event {
            MarketEvent::Bar(bar) => (bar.open.as_decimal(), bar.volume.to_f64()),
            _ => (close, None),
        };
        Some(Self {
            open_ns: first_price_ts_ns(event),
            end_ns: event.ts_ns(),
            open: open.to_f64()?,
            high: high.to_f64()?,
            low: low.to_f64()?,
            close: close.to_f64()?,
            volume,
        })
    }

    /// Make this bar longer by the `next` one.
    fn add(&mut self, next: &Self) {
        self.end_ns = next.end_ns;
        self.high = self.high.max(next.high);
        self.low = self.low.min(next.low);
        self.close = next.close;
        self.volume = self.volume.zip(next.volume).map(|(a, b)| a + b);
    }
}

/// Running state behind one [`Indicator`], with an optional buffer for `[lag]`.
struct Running {
    kind: RunningKind,
    lag: usize,
    past: VecDeque<Option<f64>>,
}

enum RunningKind {
    Field,
    Sma(SmaState),
    Ema(EmaState),
    Rsi(RsiState),
    Atr(AtrState),
    Extreme(PriorExtremeState),
    /// The last closes, and over how many bars the return is taken.
    Return(VecDeque<f64>, usize),
    /// Previous close, rolling bar returns, window length, and whether downside deviation is used (Sortino).
    RiskAdjusted {
        prev: Option<f64>,
        returns: VecDeque<f64>,
        window: usize,
        sortino: bool,
    },
    Macd(MacdState),
    Bands(BollingerState),
    Stochastic(StochasticState),
}

impl Running {
    fn new(indicator: &Indicator) -> Self {
        let kind = match (indicator.name, &indicator.windows[..]) {
            ("sma" | "avg_volume" | "turnover", [n]) => RunningKind::Sma(SmaState::new(*n)),
            ("ema", [n]) => RunningKind::Ema(EmaState::new(*n)),
            ("rsi", [n]) => RunningKind::Rsi(RsiState::new(*n)),
            ("atr", [n]) => RunningKind::Atr(AtrState::new(*n)),
            ("highest", [n]) => RunningKind::Extreme(PriorExtremeState::highest(*n)),
            ("lowest", [n]) => RunningKind::Extreme(PriorExtremeState::lowest(*n)),
            ("return", [n]) => RunningKind::Return(VecDeque::new(), *n),
            ("sharpe" | "sortino", [n]) => RunningKind::RiskAdjusted {
                prev: None,
                returns: VecDeque::with_capacity(*n),
                window: *n,
                sortino: indicator.name == "sortino",
            },
            ("stoch_k", [n, k]) => RunningKind::Stochastic(StochasticState::new(*n, *k, 1)),
            ("stoch_d", [n, k, d]) => RunningKind::Stochastic(StochasticState::new(*n, *k, *d)),
            (_, [n]) => RunningKind::Bands(BollingerState::new(*n, indicator.width.unwrap_or(2.0))),
            (_, [fast, slow, signal]) => RunningKind::Macd(MacdState::new(*fast, *slow, *signal)),
            _ => RunningKind::Field,
        };
        Self {
            kind,
            lag: indicator.lag,
            past: VecDeque::new(),
        }
    }

    fn update(&mut self, name: &str, bar: &Sample) -> Option<f64> {
        let value = self.step(name, bar);
        if self.lag == 0 {
            return value;
        }
        // Keep empty slots so a bar without a value (such as a tick's volume) never shifts older bars.
        self.past.push_back(value);
        (self.past.len() > self.lag)
            .then(|| self.past.pop_front())
            .flatten()
            .flatten()
    }

    fn step(&mut self, name: &str, bar: &Sample) -> Option<f64> {
        let input = match name {
            "open" => Some(bar.open),
            "high" | "highest" => Some(bar.high),
            "low" | "lowest" => Some(bar.low),
            "volume" | "avg_volume" => bar.volume,
            "turnover" => bar.volume.map(|volume| volume * bar.close),
            _ => Some(bar.close),
        }?;
        match &mut self.kind {
            RunningKind::Field => Some(input),
            RunningKind::Sma(s) => s.update(input),
            RunningKind::Ema(s) => s.update(input),
            RunningKind::Rsi(s) => s.update(input),
            RunningKind::Atr(s) => s.update(bar.high, bar.low, bar.close),
            RunningKind::Extreme(s) => s.update(input),
            RunningKind::Return(closes, n) => {
                closes.push_back(input);
                if closes.len() <= *n {
                    return None;
                }
                closes.pop_front().map(|then| input / then - 1.0)
            }
            RunningKind::RiskAdjusted {
                prev,
                returns,
                window,
                sortino,
            } => {
                let last = *prev;
                *prev = (input.is_finite() && input > 0.0).then_some(input);
                let prev = last?;
                if !input.is_finite() || input <= 0.0 {
                    returns.clear();
                    return None;
                }
                if returns.len() == *window {
                    returns.pop_front();
                }
                returns.push_back(input / prev - 1.0);
                if returns.len() < *window || *window < 2 {
                    return None;
                }
                let n = returns.len() as f64;
                let mean = returns.iter().sum::<f64>() / n;
                let risk = if *sortino {
                    let sum_sq: f64 = returns
                        .iter()
                        .map(|r| {
                            let d = r.min(0.0);
                            d * d
                        })
                        .sum();
                    (sum_sq / n).sqrt()
                } else {
                    let var =
                        returns.iter().map(|r| (r - mean) * (r - mean)).sum::<f64>() / (n - 1.0);
                    var.sqrt()
                };
                let floor = if *sortino {
                    0.0
                } else {
                    1e-12 * mean.abs().max(1.0)
                };
                if !risk.is_finite() || risk <= floor {
                    return None;
                }
                let ratio = mean / risk;
                ratio.is_finite().then_some(ratio)
            }
            RunningKind::Macd(s) => s.update(input).map(|m| match name {
                "macd" => m.macd,
                "macd_signal" => m.signal,
                _ => m.histogram,
            }),
            RunningKind::Bands(s) => s.update(input).map(|b| match name {
                "bb_upper" => b.upper,
                _ => b.lower,
            }),
            RunningKind::Stochastic(s) => {
                s.update(bar.high, bar.low, bar.close).map(|v| match name {
                    "stoch_k" => v.k,
                    _ => v.d,
                })
            }
        }
    }
}

// ── Parser ──

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Number(f64),
    Word(String),
    /// The market symbol after `of`.
    Name(String),
    Symbol(&'static str),
    End,
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Number(v) => write!(f, "`{v}`"),
            Self::Word(w) | Self::Name(w) => write!(f, "`{w}`"),
            Self::Symbol(s) => write!(f, "`{s}`"),
            Self::End => f.write_str("the end"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Compare {
    Less,
    LessEq,
    Greater,
    GreaterEq,
    CrossAbove,
    CrossBelow,
}

/// Arithmetic over the indicators, which are numbered in the order they are written.
#[derive(Debug, Clone)]
enum Value {
    Number(f64),
    Indicator(usize),
    Negative(Box<Value>),
    Math(&'static str, Box<Value>, Box<Value>),
}

impl Value {
    /// Whether it needs a bar of a symbol that is not traded.
    fn looks_outside(&self, indicators: &[Indicator]) -> bool {
        match self {
            Self::Number(_) => false,
            Self::Indicator(i) => indicators[*i].of.is_some(),
            Self::Negative(v) => v.looks_outside(indicators),
            Self::Math(_, a, b) => a.looks_outside(indicators) || b.looks_outside(indicators),
        }
    }

    fn eval(&self, indicators: &[Option<f64>]) -> Option<f64> {
        let value = match self {
            Self::Number(v) => *v,
            Self::Indicator(i) => indicators[*i]?,
            Self::Negative(v) => -v.eval(indicators)?,
            Self::Math(op, a, b) => {
                let (a, b) = (a.eval(indicators)?, b.eval(indicators)?);
                match *op {
                    "+" => a + b,
                    "-" => a - b,
                    "*" => a * b,
                    _ => a / b,
                }
            }
        };
        value.is_finite().then_some(value)
    }

    /// The indicators in it, in the order they are written.
    fn used(&self) -> Vec<usize> {
        match self {
            Self::Number(_) => Vec::new(),
            Self::Indicator(i) => vec![*i],
            Self::Negative(v) => v.used(),
            Self::Math(_, a, b) => [a.used(), b.used()].concat(),
        }
    }

    /// How its unit goes with money: 1 for a price, 0 for a plain number or a ratio, 2 for a price times a
    /// price. `None` for a zero, which fits everything. `Err` when it adds money to a plain number.
    fn money(&self, indicators: &[Indicator]) -> Result<Option<i32>, ()> {
        Ok(match self {
            Self::Number(0.0) => None,
            Self::Number(_) => Some(0),
            Self::Indicator(i) => Some(indicators[*i].money()),
            Self::Negative(v) => v.money(indicators)?,
            Self::Math(op, a, b) => {
                let (a, b) = (a.money(indicators)?, b.money(indicators)?);
                match (*op, a, b) {
                    ("+" | "-", Some(a), Some(b)) if a != b => return Err(()),
                    ("+" | "-", a, b) => a.or(b),
                    ("*", a, b) => a.zip(b).map(|(a, b)| a + b),
                    (_, a, b) => a.zip(b).map(|(a, b)| a - b),
                }
            }
        })
    }

    fn renumber(&mut self, to: &[usize]) {
        match self {
            Self::Number(_) => {}
            Self::Indicator(i) => *i = to[*i],
            Self::Negative(v) => v.renumber(to),
            Self::Math(_, a, b) => {
                a.renumber(to);
                b.renumber(to);
            }
        }
    }
}

#[derive(Debug, Clone)]
struct Condition {
    left: Value,
    compare: Compare,
    right: Value,
}

/// Where in the condition something is wrong, and what.
struct ParseError {
    at: usize,
    message: String,
}

type Parsed<T> = Result<T, ParseError>;

/// Indicators and the bytes of the condition each one is written in.
type Found = Vec<(Range<usize>, Indicator)>;

const SYMBOLS: [&str; 13] = [
    "<=", ">=", "<", ">", "(", ")", "[", "]", ",", "+", "-", "*", "/",
];

fn tokens(text: &str) -> Parsed<Vec<(Range<usize>, Token)>> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(c) = text[at..].chars().next() {
        let rest = &text[at..];
        let run = |keep: fn(char) -> bool| rest.find(|c| !keep(c)).unwrap_or(rest.len());
        // Symbols can hold characters that mean something else elsewhere: BTC-USD, GC=F, 7203.T.
        let name = run(|c| !c.is_whitespace() && !"()[]<>,+*/".contains(c));
        let after_of = matches!(out.last(), Some((_, Token::Word(w))) if w == "of");
        let (len, token) = if c.is_whitespace() {
            at += c.len_utf8();
            continue;
        } else if after_of && name > 0 {
            (name, Token::Name(rest[..name].to_string()))
        } else if c.is_ascii_digit() || c == '.' {
            let len = run(|c| c.is_ascii_digit() || c == '.');
            let number = rest[..len].parse().map_err(|_| ParseError {
                at,
                message: format!("`{}` is not a number", &rest[..len]),
            })?;
            (len, Token::Number(number))
        } else if c.is_ascii_alphabetic() || c == '_' {
            let len = run(|c| c.is_ascii_alphanumeric() || c == '_');
            (len, Token::Word(rest[..len].to_ascii_lowercase()))
        } else if let Some(symbol) = SYMBOLS.into_iter().find(|s| rest.starts_with(s)) {
            (symbol.len(), Token::Symbol(symbol))
        } else {
            let message = match c {
                '=' | '!' => "conditions compare with <, <=, >, >=, crosses above or crosses below"
                    .to_string(),
                '%' => "write a percentage as a factor, such as 1.02 * close".to_string(),
                _ => format!("unexpected character `{c}`"),
            };
            return Err(ParseError { at, message });
        };
        out.push((at..at + len, token));
        at += len;
    }
    out.push((text.len()..text.len(), Token::End));
    Ok(out)
}

struct Parser {
    tokens: Vec<(Range<usize>, Token)>,
    next: usize,
    indicators: Found,
}

impl Parser {
    fn peek(&self) -> &Token {
        &self.tokens[self.next].1
    }

    fn at(&self) -> usize {
        self.tokens[self.next].0.start
    }

    fn advance(&mut self) -> Token {
        let token = self.peek().clone();
        // The last token is `End`, which is never passed.
        self.next = (self.next + 1).min(self.tokens.len() - 1);
        token
    }

    fn accept(&mut self, symbols: &[&str]) -> Option<&'static str> {
        match *self.peek() {
            Token::Symbol(s) if symbols.contains(&s) => {
                self.advance();
                Some(s)
            }
            _ => None,
        }
    }

    fn expected<T>(&self, what: &str) -> Parsed<T> {
        let found = self.peek();
        let message = match found {
            Token::Word(w) if matches!(w.as_str(), "and" | "or" | "not") => format!(
                "`{w}` is not supported: conditions in a list must all hold, so give each its own \
                 line, and use {{ any_of = [...] }} for alternatives"
            ),
            _ => format!("expected {what}, found {found}"),
        };
        Err(ParseError {
            at: self.at(),
            message,
        })
    }

    fn condition(&mut self) -> Parsed<Condition> {
        let left = self.value(0)?;
        let compare = self.compare()?;
        let right = self.value(0)?;
        if *self.peek() != Token::End {
            return self.expected("the end of the condition");
        }
        if self.indicators.is_empty() {
            return Err(ParseError {
                at: 0,
                message: format!(
                    "compares two numbers, so it never changes; use {}",
                    allowed_names()
                ),
            });
        }
        Ok(Condition {
            left,
            compare,
            right,
        })
    }

    /// A value to rank by, which must depend on the symbol.
    fn rank(&mut self) -> Parsed<Value> {
        let value = self.value(0)?;
        if *self.peek() != Token::End {
            return self.expected("the end of the value");
        }
        if self.indicators.iter().all(|(_, i)| i.of.is_some()) {
            return Err(ParseError {
                at: 0,
                message: format!("is the same for every symbol; use {}", allowed_names()),
            });
        }
        Ok(value)
    }

    fn compare(&mut self) -> Parsed<Compare> {
        const WHAT: &str = "a comparison (<, <=, >, >=, crosses above, crosses below)";
        if let Some(symbol) = self.accept(&["<", "<=", ">", ">="]) {
            return Ok(match symbol {
                "<" => Compare::Less,
                "<=" => Compare::LessEq,
                ">" => Compare::Greater,
                _ => Compare::GreaterEq,
            });
        }
        let Token::Word(mut word) = self.peek().clone() else {
            return self.expected(WHAT);
        };
        if word == "crosses" {
            self.advance();
            match self.peek() {
                Token::Word(w) if w == "above" || w == "below" => word = format!("crosses_{w}"),
                _ => return self.expected("`above` or `below` after `crosses`"),
            }
        }
        let compare = match word.as_str() {
            "crosses_above" => Compare::CrossAbove,
            "crosses_below" => Compare::CrossBelow,
            _ => return self.expected(WHAT),
        };
        self.advance();
        Ok(compare)
    }

    fn value(&mut self, depth: usize) -> Parsed<Value> {
        let mut left = self.product(depth)?;
        while let Some(op) = self.accept(&["+", "-"]) {
            left = Value::Math(op, Box::new(left), Box::new(self.product(depth)?));
        }
        Ok(left)
    }

    fn product(&mut self, depth: usize) -> Parsed<Value> {
        let mut left = self.factor(depth)?;
        while let Some(op) = self.accept(&["*", "/"]) {
            left = Value::Math(op, Box::new(left), Box::new(self.factor(depth)?));
        }
        Ok(left)
    }

    fn factor(&mut self, depth: usize) -> Parsed<Value> {
        if depth > MAX_NESTING {
            return Err(ParseError {
                at: self.at(),
                message: format!("nested more than {MAX_NESTING} deep"),
            });
        }
        if self.accept(&["-"]).is_some() {
            return Ok(Value::Negative(Box::new(self.factor(depth + 1)?)));
        }
        if self.accept(&["("]).is_some() {
            let value = self.value(depth + 1)?;
            if self.accept(&[")"]).is_none() {
                return self.expected("`)`");
            }
            return Ok(value);
        }
        match self.peek().clone() {
            Token::Number(v) => {
                self.advance();
                Ok(Value::Number(v))
            }
            Token::Word(name) if !matches!(name.as_str(), "and" | "or" | "not") => {
                self.indicator(&name)
            }
            _ => self.expected("a number, a price or an indicator"),
        }
    }

    fn indicator(&mut self, name: &str) -> Parsed<Value> {
        let start = self.at();
        self.advance();
        let mut args = Vec::new();
        if self.accept(&["("]).is_some() {
            loop {
                let Token::Number(v) = *self.peek() else {
                    return self.expected(&format!("a number as argument of `{name}`"));
                };
                args.push(v);
                self.advance();
                if self.accept(&[","]).is_none() {
                    break;
                }
            }
            if self.accept(&[")"]).is_none() {
                return self.expected("`,` or `)`");
            }
        }
        let mut indicator =
            Indicator::new(name, &args).map_err(|message| ParseError { at: start, message })?;
        indicator.lag = self.bar_offset()?;
        indicator.on = self.larger_bars()?;
        indicator.of = self.other_symbol()?;
        if indicator.is_figure()
            && (indicator.lag > 0 || indicator.on.is_some() || indicator.of.is_some())
        {
            return Err(ParseError {
                at: start,
                message: format!(
                    "`{name}` is what is known of the company that day, so it has no `[n]`, `on` or `of`"
                ),
            });
        }
        self.no_bars_here(&indicator)?;
        if indicator.of.is_some() && *self.peek() == Token::Symbol("[") {
            let bracket_at = self.at();
            let lag = self.bar_offset()?;
            let message = if indicator.lag == 0 {
                let mut right = indicator.clone();
                right.lag = lag.max(1);
                format!("write the bar offset before `of`, as in `{right}`")
            } else {
                "write the bar offset once, before `of`".to_string()
            };
            return Err(ParseError {
                at: bracket_at,
                message,
            });
        }
        indicator.at_entry = self.at_entry()?;
        let end = self.tokens[self.next - 1].0.end;
        self.indicators.push((start..end, indicator));
        Ok(Value::Indicator(self.indicators.len() - 1))
    }

    /// The bar offset of `[n]`, or 0 when absent.
    fn bar_offset(&mut self) -> Parsed<usize> {
        if self.accept(&["["]).is_none() {
            return Ok(0);
        }
        let at = self.at();
        if self.accept(&["-"]).is_some() {
            let message = match *self.peek() {
                Token::Number(v) if v > 0.0 => format!(
                    "a bar offset cannot be below zero (got -{v}), because that would be the future"
                ),
                Token::Number(_) => {
                    format!("a bar offset must be a whole number from 0 to {MAX_LAG}, write [0]")
                }
                _ => "a bar offset cannot be below zero, because that would be the future"
                    .to_string(),
            };
            return Err(ParseError { at, message });
        }
        let Token::Number(v) = *self.peek() else {
            return self.expected(&format!("a whole number from 0 to {MAX_LAG}"));
        };
        if v.fract() != 0.0 || !(0.0..=MAX_LAG as f64).contains(&v) {
            return Err(ParseError {
                at,
                message: format!(
                    "a bar offset must be a whole number from 0 to {MAX_LAG}, got {v}"
                ),
            });
        }
        self.advance();
        if self.accept(&["]"]).is_none() {
            return self.expected("`]`");
        }
        Ok(v as usize)
    }

    /// Whether `at entry` comes next.
    fn at_entry(&mut self) -> Parsed<bool> {
        if !matches!(self.peek(), Token::Word(w) if w == "at") {
            return Ok(false);
        }
        self.advance();
        if !matches!(self.peek(), Token::Word(w) if w == "entry") {
            return self.expected("`entry` after `at`");
        }
        self.advance();
        Ok(true)
    }

    /// The size of `on SIZE`, if that comes next.
    fn larger_bars(&mut self) -> Parsed<Option<BarSize>> {
        if !matches!(self.peek(), Token::Word(w) if w == "on") {
            return Ok(None);
        }
        self.advance();
        let at = self.at();
        const WHAT: &str = "a bar size after `on`, such as 1w";
        let Token::Number(count) = *self.peek() else {
            return self.expected(WHAT);
        };
        self.advance();
        let Token::Word(unit) = self.peek().clone() else {
            return self.expected(WHAT);
        };
        let name = format!("{count}{unit}");
        let size = BarSize::parse(&name).ok_or_else(|| ParseError {
            at,
            message: format!(
                "`{name}` is not a bar size: use {}",
                BarSize::SMALLEST.larger_names()
            ),
        })?;
        self.advance();
        Ok(Some(size))
    }

    /// Refuse `on` and `[n]` in the wrong place, which would be read as something else.
    fn no_bars_here(&self, indicator: &Indicator) -> Parsed<()> {
        let mut right = indicator.clone();
        let what = match self.peek() {
            Token::Word(w) if w == "on" && indicator.on.is_none() && indicator.of.is_some() => {
                right.on = Some(BarSize::WEEK);
                "the bar size before `of`"
            }
            Token::Symbol("[") if indicator.on.is_some() && indicator.of.is_none() => {
                right.lag = right.lag.max(1);
                "the bar offset before `on`"
            }
            _ => return Ok(()),
        };
        Err(ParseError {
            at: self.at(),
            message: format!("write {what}, as in `{right}`"),
        })
    }

    /// The symbol of `of SYMBOL`, if that comes next.
    fn other_symbol(&mut self) -> Parsed<Option<InstrumentId>> {
        if !matches!(self.peek(), Token::Word(w) if w == "of") {
            return Ok(None);
        }
        self.advance();
        let Token::Name(name) = self.peek().clone() else {
            return self.expected("a symbol after `of`, such as ^NSEI");
        };
        let symbol = name.parse().map_err(|_| ParseError {
            at: self.at(),
            message: format!("`{name}` is not a symbol"),
        })?;
        self.advance();
        Ok(Some(symbol))
    }
}

/// Parse `text` as whatever `read` reads, with its indicators and where each is written.
fn parse_text<T>(text: &str, read: fn(&mut Parser) -> Parsed<T>) -> Parsed<(T, Found)> {
    if text.chars().count() > MAX_CONDITION_CHARS {
        return Err(ParseError {
            at: 0,
            message: format!("is longer than {MAX_CONDITION_CHARS} characters"),
        });
    }
    let mut parser = Parser {
        tokens: tokens(text)?,
        next: 0,
        indicators: Vec::new(),
    };
    let parsed = read(&mut parser)?;
    Ok((parsed, parser.indicators))
}

fn parse_condition(text: &str) -> Parsed<(Condition, Found)> {
    parse_text(text, Parser::condition)
}

fn parse_rank(text: &str) -> Parsed<(Value, Found)> {
    parse_text(text, Parser::rank)
}

fn invalid_text(place: &str, text: &str, e: &ParseError) -> EngineError {
    let column = text[..e.at].chars().count() + 1;
    EngineError::InvalidStrategySpec(format!(
        "{place} \"{text}\", character {column}: {}",
        e.message
    ))
}

/// Refuse `at entry` in `text`, one of a list that is judged while nothing is held.
fn no_entry_yet(place: &str, text: &str, found: &Found) -> Result<(), EngineError> {
    match found.iter().find(|(_, i)| i.at_entry) {
        Some((at, _)) => Err(invalid_text(
            place,
            text,
            &ParseError {
                at: at.start,
                message: "`at entry` works in `exit` only, because nothing is held before that"
                    .into(),
            },
        )),
        None => Ok(()),
    }
}

// ── Compiled rules ──

/// Parsed rules, ready to run. Each group holds when any of its conditions does; a list holds when
/// all of its groups do.
#[derive(Debug, Clone, Default)]
struct Rules {
    base: Option<BarSize>,
    symbols: Vec<InstrumentId>,
    figures: Option<Arc<Figures>>,
    indicators: Vec<Indicator>,
    conditions: Vec<Condition>,
    /// Each condition as written.
    texts: Vec<String>,
    entry: Vec<Range<usize>>,
    exit: Vec<Range<usize>>,
    filter: Vec<Range<usize>>,
    hold_if: Vec<Range<usize>>,
    rank: Option<Value>,
    /// The parts of a score.
    score: Vec<Value>,
    /// Where `turnover(20)` is in `indicators`, and the least it may be.
    min_turnover: Option<(usize, BTreeMap<Currency, Decimal>)>,
}

impl Rules {
    fn parse(text: &RuleText) -> Result<Self, EngineError> {
        let invalid = |message: String| Err(EngineError::InvalidStrategySpec(message));
        let mut rules = Self {
            base: text.base,
            symbols: text.symbols.clone(),
            figures: text.figures.clone(),
            ..Self::default()
        };
        let basket = !text.hold_if.is_empty()
            || text.rank_by.is_some()
            || !text.score.is_empty()
            || !text.min_turnover.is_empty();
        for (list, items) in [("entry", &text.entry), ("exit", &text.exit)] {
            if items.is_empty() && !basket {
                return invalid(format!(
                    "kind = \"rules\" needs at least one {list} condition, such as {list} = \
                     [\"close {} sma(200)\"]",
                    if list == "entry" { ">" } else { "<" }
                ));
            }
        }
        for (list, items) in [
            ("entry", &text.entry),
            ("exit", &text.exit),
            ("filter", &text.filter),
            ("hold_if", &text.hold_if),
        ] {
            let mut groups = Vec::with_capacity(items.len());
            for (n, item) in (1..).zip(items) {
                let start = rules.conditions.len();
                if item.texts().is_empty() {
                    return invalid(format!(
                        "{list} item {n}: any_of needs at least one condition"
                    ));
                }
                for text in item.texts() {
                    let (condition, found) = parse_condition(text)
                        .map_err(|e| invalid_text(&format!("{list} item {n}"), text, &e))?;
                    if list != "exit" {
                        no_entry_yet(&format!("{list} item {n}"), text, &found)?;
                    }
                    rules.add(condition, found.into_iter().map(|(_, i)| i));
                    rules.texts.push(text.trim().to_string());
                }
                groups.push(start..rules.conditions.len());
            }
            match list {
                "entry" => rules.entry = groups,
                "exit" => rules.exit = groups,
                "filter" => rules.filter = groups,
                _ => rules.hold_if = groups,
            }
        }
        if let Some(text) = &text.rank_by {
            let (mut value, found) =
                parse_rank(text).map_err(|e| invalid_text("rank_by", text, &e))?;
            no_entry_yet("rank_by", text, &found)?;
            value.renumber(&rules.share(found.into_iter().map(|(_, i)| i)));
            rules.rank = Some(value);
        }
        for (part, _) in &text.score {
            let (mut value, found) =
                parse_rank(part).map_err(|e| invalid_text("[score]", part, &e))?;
            no_entry_yet("[score]", part, &found)?;
            value.renumber(&rules.share(found.into_iter().map(|(_, i)| i)));
            rules.score.push(value);
        }
        if !text.min_turnover.is_empty() {
            let turnover = Indicator::new("turnover", &[TURNOVER_BARS as f64])
                .map_err(EngineError::InvalidStrategySpec)?;
            let at = rules.share(std::iter::once(turnover))[0];
            rules.min_turnover = Some((at, text.min_turnover.clone()));
        }
        for (what, have, max) in [
            ("conditions", rules.conditions.len(), MAX_CONDITIONS),
            (
                "different indicators",
                rules.indicators.len(),
                MAX_INDICATORS,
            ),
        ] {
            if have > max {
                return invalid(format!(
                    "the rules use {have} {what}; at most {max} are allowed"
                ));
            }
        }
        Ok(rules)
    }

    /// Where each of `found` is in `self.indicators`, adding the ones not known yet.
    fn share(&mut self, found: impl Iterator<Item = Indicator>) -> Vec<usize> {
        found
            .map(|indicator| {
                let known = self.indicators.iter().position(|i| *i == indicator);
                known.unwrap_or_else(|| {
                    self.indicators.push(indicator);
                    self.indicators.len() - 1
                })
            })
            .collect()
    }

    /// Add a condition whose indicators are `found`.
    fn add(&mut self, mut condition: Condition, found: impl Iterator<Item = Indicator>) {
        let shared = self.share(found);
        condition.left.renumber(&shared);
        condition.right.renumber(&shared);
        self.conditions.push(condition);
    }

    /// The size of the bars that the rules are judged on. Without one it is a day.
    fn base(&self) -> BarSize {
        self.base.unwrap_or(BarSize::DAY)
    }

    /// Fail when the rules look at bars that are not larger than their own.
    fn check_sizes(&self) -> Result<(), EngineError> {
        let base = self.base();
        let hours = |i: &&Indicator| i.on.is_some_and(BarSize::is_intraday);
        if let Some(indicator) = self.indicators.iter().find(hours) {
            let looked_at = indicator.of.as_slice();
            let ids = if looked_at.is_empty() {
                &self.symbols
            } else {
                looked_at
            };
            if let Some(id) = ids.iter().find(|id| Hours::of(id).is_none()) {
                return Err(EngineError::InvalidStrategySpec(format!(
                    "`{indicator}` needs the opening hours of the exchange of {}, which are not known here; use \
                     `1d` or `1w` after `on`",
                    short_name(id)
                )));
            }
        }
        let wrong = self
            .indicators
            .iter()
            .find(|i| i.on.is_some_and(|size| size <= base));
        let Some(wrong) = wrong else {
            return Ok(());
        };
        let (name, larger) = (base.name(), base.larger_names());
        let instead = if larger.is_empty() {
            "leave out `on`".to_string()
        } else {
            format!("use {larger} after `on`, or a test on smaller bars")
        };
        Err(EngineError::InvalidStrategySpec(format!(
            "`{wrong}` looks at bars that are not larger than the `{name}` bars the rules are judged on, and a \
             smaller bar cannot be known from them: {instead}"
        )))
    }

    /// Bars that the indicators need of the traded symbol, or with `outside` of the other ones.
    fn warmup(&self, outside: bool) -> usize {
        let indicators = self.indicators.iter();
        let longest = indicators
            .filter(|i| i.of.is_some() == outside)
            .map(|i| i.warmup(self.base(), &self.symbols))
            .max();
        let crosses = self
            .conditions
            .iter()
            .any(|c| matches!(c.compare, Compare::CrossAbove | Compare::CrossBelow));
        longest.unwrap_or(1) + usize::from(crosses)
    }

    /// Whether the turnover of `id` is enough, where it stands in `values`, and the least it may be. `None` without
    /// such a limit, and for an index, which nobody trades.
    fn turnover(
        &self,
        id: &InstrumentId,
        values: &[Option<f64>],
    ) -> Option<(Option<bool>, usize, Option<Decimal>)> {
        let (at, limits) = self.min_turnover.as_ref()?;
        if id.symbol().starts_with('^') {
            return None;
        }
        let least = id.quote_currency().ok().and_then(|c| limits.get(&c));
        let holds = least
            .zip(values[*at])
            .and_then(|(least, value)| Some(value >= least.to_f64()?));
        Some((holds, *at, least.copied()))
    }

    /// See [`Strategy::held_off`]. `holds` says which conditions hold.
    fn held_off(&self, holds: &[bool]) -> Option<HeldOff> {
        let outside = |n: usize| {
            let Condition { left, right, .. } = &self.conditions[n];
            [left, right]
                .iter()
                .any(|v| v.looks_outside(&self.indicators))
        };
        let mut conditions = Vec::new();
        let mut only = true;
        for any in self.entry.iter().chain(&self.filter) {
            if holds[any.clone()].contains(&true) {
                continue;
            }
            // Where a condition on the share itself would do as well, the other symbol is not the reason.
            if any.clone().all(outside) {
                let texts = any.clone().map(|n| format!("`{}`", self.texts[n]));
                let texts: Vec<_> = texts.collect();
                let verb = if texts.len() > 1 {
                    "hold"
                } else {
                    "does not hold"
                };
                let neither = if texts.len() > 1 { "none of " } else { "" };
                conditions.push(format!("{neither}{} {verb}", texts.join(", ")));
            } else {
                only = false;
            }
        }
        // Nothing is bought on a bar whose exit conditions hold.
        let of_share = |any: &Range<usize>| any.clone().any(|n| holds[n] && !outside(n));
        let exits = self
            .exit
            .iter()
            .all(|any| holds[any.clone()].contains(&true));
        if exits && self.exit.iter().all(of_share) {
            only = false;
        } else if exits {
            let others = self.exit.iter().filter(|any| !of_share(any));
            let others = others.flat_map(|any| any.clone()).filter(|n| holds[*n]);
            conditions.extend(others.map(|n| format!("`{}` holds", self.texts[n])));
        }
        (!conditions.is_empty()).then_some(HeldOff { conditions, only })
    }

    /// The indicators that have a window, in the order they are written.
    fn windowed(&self) -> impl Iterator<Item = &Indicator> {
        self.indicators.iter().filter(|i| !i.windows.is_empty())
    }
}

/// The first condition that compares an amount of money with something that is none, such as `close > 100`.
/// It means something else in each currency.
pub(crate) fn in_one_currency(text: &RuleText) -> Result<Option<String>, EngineError> {
    if text.is_empty() {
        return Ok(None);
    }
    let rules = Rules::parse(text)?;
    let mixes = |c: &Condition| {
        let sides = (c.left.money(&rules.indicators))
            .and_then(|left| Ok((left, c.right.money(&rules.indicators)?)));
        !matches!(sides, Ok((None, _) | (_, None))) && !matches!(sides, Ok((a, b)) if a == b)
    };
    let found = rules.conditions.iter().position(mixes);
    Ok(found.map(|i| rules.texts[i].clone()))
}

/// The figures of a company that the rules look at, such as `dividend_yield`.
pub(crate) fn figure_names(text: &RuleText) -> Result<Vec<&'static str>, EngineError> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let rules = Rules::parse(text)?;
    let figures = rules.indicators.iter().filter(|i| i.is_figure());
    Ok(figures.map(|i| i.name).collect())
}

/// The sizes of the larger bars that the rules look at.
pub(crate) fn larger_sizes(text: &RuleText) -> Vec<BarSize> {
    if text.is_empty() {
        return Vec::new();
    }
    let indicators = Rules::parse(text).map(|rules| rules.indicators);
    indicators
        .unwrap_or_default()
        .iter()
        .filter_map(|i| i.on)
        .collect()
}

/// Fail when the rules look at bars that are not larger than their own.
pub(crate) fn check_sizes(text: &RuleText) -> Result<(), EngineError> {
    if text.is_empty() {
        return Ok(());
    }
    Rules::parse(text)?.check_sizes()
}

/// Bars needed before every condition can hold. A cross adds one bar to the longest indicator, even
/// when it does not use that one.
pub(crate) fn warmup_bars(text: &RuleText) -> Result<usize, EngineError> {
    Rules::parse(text).map(|r| r.warmup(false))
}

/// A condition that looks at `new` where it looked at `old`. One that cannot be read stays as it is.
pub(crate) fn renamed(text: &str, old: &InstrumentId, new: &InstrumentId) -> String {
    let mut out = text.to_string();
    let found = tokens(text).unwrap_or_default().into_iter().rev();
    for (at, token) in found {
        if let Token::Name(name) = token
            && name.parse().is_ok_and(|id: InstrumentId| id == *old)
        {
            out.replace_range(at, &new.to_string());
        }
    }
    out
}

/// The other symbols that the rules look at, and how many of their bars are needed before every
/// condition can hold.
pub(crate) fn references(text: &RuleText) -> Result<(Vec<InstrumentId>, usize), EngineError> {
    if text.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let rules = Rules::parse(text)?;
    let symbols = rules.indicators.iter().filter_map(|i| i.of.clone());
    let symbols = InstrumentId::one_per_listing(symbols.collect());
    let warmup = if symbols.is_empty() {
        0
    } else {
        rules.warmup(true)
    };
    Ok((symbols, warmup))
}

/// The indicators with a window, such as `"sma(200) rsi(14)"`.
pub(crate) fn label(text: &RuleText) -> Result<String, EngineError> {
    let names: Vec<String> = Rules::parse(text)?
        .windowed()
        .map(ToString::to_string)
        .collect();
    Ok(if names.is_empty() {
        "no windows".into()
    } else {
        names.join(" ")
    })
}

/// The rules with other windows: each indicator alone at 0.5x and 1.5x wherever it is used (with
/// its other lines, as for `macd` and `macd_signal`), then
/// all together at 0.5x, 0.75x, 1.25x and 1.5x. Sets that turn a shorter window of an indicator into
/// the longer one (or the same) are left out: they are a different strategy.
pub(crate) fn neighbours(text: &RuleText) -> Result<Vec<RuleText>, EngineError> {
    let rules = Rules::parse(text)?;
    let base: Vec<&Indicator> = rules.windowed().collect();
    let alone = (0..base.len()).flat_map(|i| [(Some(i), 2), (Some(i), 6)]);
    let together = [2, 3, 5, 6].map(|quarters| (None, quarters));
    let mut out = Vec::new();
    for (only, quarters) in alone.chain(together) {
        let changed: Vec<Indicator> = base
            .iter()
            .map(|indicator| {
                if only.is_none_or(|o| indicator.belongs_with(base[o])) {
                    indicator.scaled(quarters)
                } else {
                    (*indicator).clone()
                }
            })
            .collect();
        let keeps_order = base.iter().zip(&changed).all(|(a, a2)| {
            base.iter().zip(&changed).all(|(b, b2)| {
                (a.name, a.on, &a.of, a.at_entry) != (b.name, b.on, &b.of, b.at_entry)
                    || a.windows.cmp(&b.windows) == a2.windows.cmp(&b2.windows)
            })
        });
        if !keeps_order {
            continue;
        }
        let rewrite = |condition: &str| {
            let mut text = condition.to_string();
            let found = parse_condition(condition)
                .map(|(_, found)| found)
                .or_else(|_| parse_rank(condition).map(|(_, found)| found))
                .unwrap_or_default();
            for (place, indicator) in found.into_iter().rev() {
                if let Some(i) = base.iter().position(|b| **b == indicator) {
                    text.replace_range(place, &changed[i].to_string());
                }
            }
            text
        };
        let list = |items: &[RuleCondition]| items.iter().map(|c| c.map(rewrite)).collect();
        out.push(RuleText {
            entry: list(&text.entry),
            exit: list(&text.exit),
            filter: list(&text.filter),
            hold_if: list(&text.hold_if),
            rank_by: text.rank_by.as_deref().map(rewrite),
            score: (text.score.iter())
                .map(|(part, weight)| (rewrite(part), *weight))
                .collect(),
            min_turnover: text.min_turnover.clone(),
            base: text.base,
            symbols: text.symbols.clone(),
            figures: text.figures.clone(),
        });
    }
    Ok(out)
}

/// An indicator of the traded symbol, on its bars or on larger ones.
enum Own {
    Each(Running),
    Larger(Larger),
}

/// Indicators and the last side of every cross, for one instrument.
struct RuleState {
    /// The size of the bars, when the rules also look at larger ones.
    base: Option<BarSize>,
    running: Vec<Own>,
    /// `left - right` of each condition at the previous bar.
    gaps: Vec<Option<f64>>,
    /// The value to rank by at the last bar.
    rank: Option<f64>,
    /// Each indicator at the last bar.
    values: Vec<Option<f64>>,
    /// For `at entry`: each indicator now, and on the bar of the last signal to open a position. Both are empty when no
    /// rule looks at it.
    now: Vec<Option<f64>>,
    entry: Vec<Option<f64>>,
    /// The `venue_order_id` of the order that opened the position whose `entry` values are stored.
    entry_order: Option<String>,
    /// Whether a position was held at the last bar.
    held: bool,
    /// Whether each condition held at the last bar. `None` when too little was known.
    judged: Vec<Option<bool>>,
}

type CrossGaps = Vec<(usize, Option<f64>)>;

/// Indicator values and signal-bar cross gaps captured when an entry order is generated.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct EntrySnapshot {
    values: Vec<Option<f64>>,
    #[serde(default)]
    cross_gaps: CrossGaps,
}

/// Persisted `at entry` state for restart reconstruction.
#[derive(Debug, Serialize, Deserialize)]
struct SavedEntries {
    seq: u64,
    #[serde(default)]
    entries: Vec<(InstrumentId, Vec<Option<f64>>)>,
    #[serde(default)]
    entry_orders: Vec<(InstrumentId, String)>,
    #[serde(default)]
    entry_gaps: Vec<(InstrumentId, CrossGaps)>,
    #[serde(default)]
    pending: BTreeMap<String, (InstrumentId, EntrySnapshot)>,
    #[serde(default)]
    staged: Vec<(InstrumentId, (String, EntrySnapshot))>,
}

impl RuleState {
    fn new(rules: &Rules) -> Self {
        let larger = rules.indicators.iter().any(|i| i.on.is_some());
        Self {
            base: larger.then(|| rules.base()),
            running: (rules.indicators.iter())
                .map(|indicator| match indicator.on {
                    Some(size) => Own::Larger(Larger::new(indicator, size, rules.base())),
                    None => Own::Each(Running::new(indicator)),
                })
                .collect(),
            gaps: vec![None; rules.conditions.len()],
            rank: None,
            values: Vec::new(),
            now: Vec::new(),
            entry: Vec::new(),
            entry_order: None,
            held: false,
            judged: Vec::new(),
        }
    }

    /// Say whether a position is held at the next bar. The values of its entry end with it.
    fn set_held(&mut self, held: bool) {
        if self.held && !held {
            self.entry.clear();
            self.entry_order = None;
        }
        self.held = held;
    }

    /// Clear any stored `at entry` state and its cross gaps when the position is flat or owned by
    /// a different order.
    fn clear_entry(&mut self, rules: &Rules) {
        self.entry.clear();
        self.entry_order = None;
        for (idx, condition) in rules.conditions.iter().enumerate() {
            if is_at_entry_cross(rules, condition) {
                self.gaps[idx] = None;
            }
        }
        self.held = false;
    }

    /// Capture the raw values of the last bar and the signal-bar gaps of `crosses ... at entry`
    /// conditions so a cross can fire on the first held bar once the order fills.
    fn snapshot_entry(&self, rules: &Rules) -> EntrySnapshot {
        let cross_gaps = rules
            .conditions
            .iter()
            .enumerate()
            .filter(|(_, c)| is_at_entry_cross(rules, c))
            .map(|(idx, c)| {
                let gap = c
                    .left
                    .eval(&self.now)
                    .zip(c.right.eval(&self.now))
                    .map(|(l, r)| l - r);
                (idx, gap)
            })
            .collect();
        EntrySnapshot {
            values: self.now.clone(),
            cross_gaps,
        }
    }

    /// Activate an entry snapshot once its opening order fills.
    fn activate_entry(&mut self, snapshot: EntrySnapshot, venue_order_id: String) {
        self.entry = snapshot.values;
        self.entry_order = Some(venue_order_id);
        self.apply_gaps(&snapshot.cross_gaps);
        self.held = true;
    }

    fn apply_gaps(&mut self, gaps: &[(usize, Option<f64>)]) {
        for &(idx, gap) in gaps {
            if let Some(slot) = self.gaps.get_mut(idx) {
                *slot = gap;
            }
        }
    }

    fn current_entry_cross_gaps(&self, rules: &Rules) -> Vec<(usize, Option<f64>)> {
        rules
            .conditions
            .iter()
            .enumerate()
            .filter(|(_, c)| is_at_entry_cross(rules, c))
            .filter_map(|(idx, _)| self.gaps.get(idx).map(|&gap| (idx, gap)))
            .collect()
    }

    /// Whether each condition holds at `bar`. Always works through all of them, so no indicator or
    /// cross misses a bar.
    fn update(
        &mut self,
        rules: &Rules,
        id: &InstrumentId,
        bar: &Sample,
        outside: &mut Outside,
    ) -> Vec<bool> {
        let now = Now::new(id, bar, self.base);
        let own = self.running.iter_mut().zip(&rules.indicators).enumerate();
        let mut values: Vec<Option<f64>> = own
            .map(|(i, (running, indicator))| match running {
                _ if indicator.of.is_some() => outside.at(i, now),
                _ if indicator.is_figure() => {
                    let figures = rules.figures.as_ref();
                    figures.and_then(|f| f.value(id, indicator.name, bar.end_ns, bar.close))
                }
                Own::Each(running) => running.update(indicator.name, bar),
                Own::Larger(larger) => larger.own(id, bar, now),
            })
            .collect();
        if rules.indicators.iter().any(|i| i.at_entry) {
            self.now.clone_from(&values);
            for (i, indicator) in rules.indicators.iter().enumerate() {
                if indicator.at_entry {
                    let noted = self.entry.get(i).copied().flatten();
                    values[i] = noted.filter(|_| self.held);
                }
            }
        }
        self.rank = rules.rank.as_ref().and_then(|v| v.eval(&values));
        self.judged = rules
            .conditions
            .iter()
            .zip(&mut self.gaps)
            .map(|(c, last_gap)| {
                let gap = c
                    .left
                    .eval(&values)
                    .zip(c.right.eval(&values))
                    .map(|(l, r)| l - r);
                let before = std::mem::replace(last_gap, gap);
                let gap = gap?;
                Some(match c.compare {
                    Compare::Less => gap < 0.0,
                    Compare::LessEq => gap <= 0.0,
                    Compare::Greater => gap > 0.0,
                    Compare::GreaterEq => gap >= 0.0,
                    Compare::CrossAbove => gap > 0.0 && before? <= 0.0,
                    Compare::CrossBelow => gap < 0.0 && before? >= 0.0,
                })
            })
            .collect();
        self.values = values;
        let held = self.judged.iter().map(|holds| holds.unwrap_or(false));
        held.collect()
    }
}

/// One condition of the rule language, such as `rsi(14) crosses above 70`, judged on the finished
/// bars of one instrument. Alerts use it.
#[derive(Debug, Clone)]
pub struct Watched {
    rules: Rules,
}

impl Watched {
    pub fn new(text: &str) -> Result<Self, EngineError> {
        let (condition, found) =
            parse_condition(text).map_err(|e| invalid_text("condition", text, &e))?;
        if found.iter().any(|(_, i)| i.of.is_some()) {
            return Err(EngineError::InvalidStrategySpec(format!(
                "condition \"{text}\" looks at another symbol with `of`, which only strategy files can"
            )));
        }
        if let Some((_, figure)) = found.iter().find(|(_, i)| i.is_figure()) {
            return Err(EngineError::InvalidStrategySpec(format!(
                "condition \"{text}\" looks at `{figure}`, which only strategy files can"
            )));
        }
        if found.iter().any(|(_, i)| i.on.is_some()) {
            return Err(EngineError::InvalidStrategySpec(format!(
                "condition \"{text}\" looks at larger bars with `on`, which only strategy files can"
            )));
        }
        if found.iter().any(|(_, i)| i.at_entry) {
            return Err(EngineError::InvalidStrategySpec(format!(
                "condition \"{text}\" looks at a purchase with `at entry`, which only the `exit` of a strategy file can"
            )));
        }
        let mut rules = Rules::default();
        rules.add(condition, found.into_iter().map(|(_, i)| i));
        Ok(Self { rules })
    }

    /// The number that a price is compared with, such as 126 in `close < 126` and `126 > sma(50)`.
    /// `None` for a condition on anything else, such as the volume or the RSI.
    #[must_use]
    pub fn price_level(&self) -> Option<Decimal> {
        const PRICES: [&str; 10] = [
            "open", "high", "low", "close", "sma", "ema", "highest", "lowest", "bb_upper",
            "bb_lower",
        ];
        let condition = self.rules.conditions.first()?;
        let (level, of) = match (&condition.left, &condition.right) {
            (Value::Number(level), Value::Indicator(of))
            | (Value::Indicator(of), Value::Number(level)) => (*level, *of),
            _ => return None,
        };
        let known = PRICES.contains(&self.rules.indicators.get(of)?.name);
        Decimal::from_f64(level).filter(|_| known)
    }

    /// Bars needed before it can hold.
    #[must_use]
    pub fn warmup(&self) -> usize {
        let warmup = |i: &Indicator| i.warmup(BarSize::DAY, &[]);
        let longest = self.rules.indicators.iter().map(warmup).max();
        // A cross also needs the bar before.
        let cross = matches!(
            self.rules.conditions[0].compare,
            Compare::CrossAbove | Compare::CrossBelow
        );
        longest.unwrap_or(1) + usize::from(cross)
    }

    /// Whether it holds at each of `bars`, oldest first. `None` where too few bars came before to
    /// know.
    #[must_use]
    pub fn at_each(&self, bars: &[Bar]) -> Vec<Option<bool>> {
        let (mut state, mut outside) = (RuleState::new(&self.rules), Outside::default());
        let judge = |(n, bar): (usize, &Bar)| {
            let sample = Sample::of(&MarketEvent::Bar(bar.clone()))?;
            let holds = state.update(&self.rules, &bar.instrument, &sample, &mut outside);
            let holds = holds.contains(&true);
            (n + 1 >= self.warmup()).then_some(holds)
        };
        bars.iter().enumerate().map(judge).collect()
    }
}

/// `hold_if` and `rank_by` of a basket, judged for each symbol on its own bars.
pub(crate) struct Screen {
    rules: Rules,
    outside: Outside,
    states: BTreeMap<InstrumentId, (RuleState, bool)>,
}

impl Screen {
    /// `references` are the finished bars of the other symbols that the rules look at.
    pub(crate) fn new(text: &RuleText, references: &[Bar]) -> Result<Self, EngineError> {
        let rules = if text.is_empty() {
            Rules::default()
        } else {
            Rules::parse(text)?
        };
        rules.check_sizes()?;
        Ok(Self {
            outside: Outside::new(&rules, references),
            rules,
            states: BTreeMap::new(),
        })
    }

    /// See [`Strategy::on_reference`].
    pub(crate) fn on_reference(&mut self, bar: &Bar) {
        self.outside.push(bar);
    }

    /// Take in a finished bar. Returns false for an event without a price.
    pub(crate) fn update(&mut self, event: &MarketEvent) -> bool {
        let Some(bar) = Sample::of(event) else {
            return false;
        };
        let rules = &self.rules;
        let (state, passes) = self
            .states
            .entry(event.instrument().clone())
            .or_insert_with(|| (RuleState::new(rules), false));
        let holds = state.update(rules, event.instrument(), &bar, &mut self.outside);
        *passes = rules
            .hold_if
            .iter()
            .all(|any| holds[any.clone()].contains(&true))
            && rules
                .turnover(event.instrument(), &state.values)
                .is_none_or(|(holds, ..)| holds == Some(true));
        true
    }

    /// Whether there is a `hold_if` to pass.
    pub(crate) fn has_conditions(&self) -> bool {
        !self.rules.hold_if.is_empty() || self.rules.min_turnover.is_some()
    }

    /// Whether `hold_if` held at the last bar. Without conditions, every symbol passes.
    pub(crate) fn passes(&self, instrument: &InstrumentId) -> bool {
        !self.has_conditions() || self.states.get(instrument).is_some_and(|(_, p)| *p)
    }

    /// `rank_by` at the last bar, unless it is still warming up.
    pub(crate) fn rank(&self, instrument: &InstrumentId) -> Option<f64> {
        self.states.get(instrument)?.0.rank
    }

    /// What its rank is made of at the last bar: the parts of the score, or only the value of `rank_by`. `None` while
    /// one of them is not known, and without a ranking.
    pub(crate) fn parts(&self, instrument: &InstrumentId) -> Option<Vec<f64>> {
        let state = &self.states.get(instrument)?.0;
        if self.rules.score.is_empty() {
            return state.rank.map(|rank| vec![rank]);
        }
        let parts = self.rules.score.iter().map(|part| part.eval(&state.values));
        parts.collect()
    }

    /// What each thing a symbol needs to be held said at its last bar: the conditions of `hold_if` in the order
    /// of the file, then `min_turnover`, then `rank_by`, which only has to be known. `None` without any bar. An index can
    /// have nothing to check, because it has no turnover.
    pub(crate) fn checks(&self, instrument: &InstrumentId) -> Option<Vec<Check>> {
        let (state, _) = self.states.get(instrument)?;
        let rules = &self.rules;
        let seen = |used: Vec<usize>| -> Vec<(String, Option<f64>)> {
            let mut once = Vec::new();
            for i in used {
                let one = (rules.indicators[i].to_string(), state.values[i]);
                if !once.contains(&one) {
                    once.push(one);
                }
            }
            once
        };
        // Without figures, nothing says that one does not apply.
        let applies = |used: &[usize]| {
            used.iter().all(|i| {
                let name = rules.indicators[*i].name;
                let known = rules
                    .figures
                    .as_ref()
                    .filter(|_| rules.indicators[*i].is_figure());
                known.is_none_or(|figures| figures.applies(instrument, name))
            })
        };
        let mut checks: Vec<Check> = (rules.hold_if.iter())
            .map(|any| {
                let used = (rules.conditions[any.clone()].iter())
                    .map(|c| [c.left.used(), c.right.used()].concat());
                let used: Vec<Vec<usize>> = used.collect();
                // One condition of several is enough, so those that cannot apply do not count while another does.
                let judged = state.judged[any.clone()].iter().zip(&used);
                let judged: Vec<Option<bool>> = judged
                    .filter(|(_, used)| applies(used))
                    .map(|(holds, _)| *holds)
                    .collect();
                Check {
                    applies: !judged.is_empty(),
                    text: rules.texts[any.clone()].join(" OR "),
                    holds: if judged.contains(&Some(true)) {
                        Some(true)
                    } else if judged.contains(&None) {
                        None
                    } else {
                        Some(false)
                    },
                    seen: seen(used.concat()),
                }
            })
            .collect();
        if let Some((holds, at, least)) = rules.turnover(instrument, &state.values) {
            let least = least.map_or("?".to_string(), |least| least.normalize().to_string());
            checks.push(Check {
                text: format!("turnover({TURNOVER_BARS}) >= {least}"),
                applies: true,
                holds,
                seen: seen(vec![at]),
            });
        }
        if let Some(rank) = &rules.rank {
            checks.push(Check {
                text: "rank_by".into(),
                applies: applies(&rank.used()),
                holds: state.rank.map(|_| true),
                seen: seen(rank.used()),
            });
        }
        if !rules.score.is_empty() {
            let used: Vec<usize> = rules.score.iter().flat_map(Value::used).collect();
            checks.push(Check {
                text: "score".into(),
                applies: applies(&used),
                holds: self.parts(instrument).map(|_| true),
                seen: seen(used),
            });
        }
        Some(checks)
    }
}

/// One thing that a symbol needs to be held, and what was known about it.
#[derive(Debug, Clone, PartialEq)]
pub struct Check {
    /// The condition as it is written, several with `OR` between them.
    pub text: String,
    /// `None` when too little is known to say.
    pub holds: Option<bool>,
    /// Whether the symbol can have what the condition names. An index, for example, pays no dividends.
    pub applies: bool,
    /// Each price and indicator in it, with its value.
    pub seen: Vec<(String, Option<f64>)>,
}

fn is_at_entry_cross(rules: &Rules, condition: &Condition) -> bool {
    matches!(condition.compare, Compare::CrossAbove | Compare::CrossBelow)
        && (condition.left.used().into_iter())
            .chain(condition.right.used())
            .any(|idx| rules.indicators.get(idx).is_some_and(|i| i.at_entry))
}

/// The `venue_order_id` of the fill that opened the position currently held in `direction` for
/// `instrument`, if any. Uses `venue_order_id` so multiple partial fills from one opening order
/// share the same owner, while a position opened first by a different order (such as a manual buy)
/// has a different id.
fn opening_venue_order_id<'a>(
    ctx: &'a StrategyContext<'_>,
    direction: Direction,
    instrument: &InstrumentId,
) -> Option<&'a str> {
    let entry_sign = direction.entry().sign();
    let mut net = Decimal::ZERO;
    let mut opening: Option<&Fill> = None;
    for seen in &ctx.ledger.fills {
        if seen.instrument != *instrument {
            continue;
        }
        let prev = net;
        let delta = seen.fill_qty.as_decimal();
        net = match seen.side {
            Side::Buy => net + delta,
            Side::Sell => net - delta,
        };
        if prev * entry_sign <= Decimal::ZERO && net * entry_sign > Decimal::ZERO {
            opening = Some(seen);
        } else if net * entry_sign <= Decimal::ZERO {
            opening = None;
        }
    }
    opening
        .filter(|first| net * entry_sign > Decimal::ZERO && first.side == direction.entry())
        .map(|first| first.venue_order_id.as_str())
}

/// Long-only strategy that buys when its entry and filter conditions hold, and sells the whole
/// position when its exit conditions hold.
///
/// It buys on the entry conditions, or sells short with [`Direction::Short`].
///
/// Exits win: nothing is bought on a bar whose exit conditions hold. The filter only guards
/// entries.
pub struct RulesStrategy {
    name: String,
    rules: Rules,
    outside: Outside,
    order_qty: Qty,
    direction: Direction,
    seq: u64,
    reasons: Reasons,
    states: BTreeMap<InstrumentId, RuleState>,
    /// Entry snapshots bound to the client order id that generated them, until that order fills
    /// (activating the snapshot if it opens the position) or is cancelled/rejected.
    pending_entries: BTreeMap<String, (InstrumentId, EntrySnapshot)>,
    /// The order of each share that waits for a person to approve it, and its snapshot. A signal that goes on is
    /// staged on every bar, so there is only the one that an approval would send.
    staged_entries: BTreeMap<InstrumentId, (String, EntrySnapshot)>,
    /// Which conditions held on the last bar, and of which symbol it was.
    last: Option<(InstrumentId, Vec<bool>)>,
}

impl RulesStrategy {
    pub(crate) fn new(
        name: impl Into<String>,
        text: &RuleText,
        references: &[Bar],
        order_qty: Qty,
    ) -> Result<Self, EngineError> {
        let rules = Rules::parse(text)?;
        rules.check_sizes()?;
        Ok(Self {
            name: name.into(),
            outside: Outside::new(&rules, references),
            rules,
            order_qty,
            direction: Direction::Long,
            seq: 0,
            reasons: Reasons::new(),
            states: BTreeMap::new(),
            pending_entries: BTreeMap::new(),
            staged_entries: BTreeMap::new(),
            last: None,
        })
    }

    fn has_at_entry(&self) -> bool {
        self.rules.indicators.iter().any(|i| i.at_entry)
    }

    /// The snapshot of the order that `fill` belongs to, if it is one to open a position. It is given once.
    fn take_snapshot(&mut self, fill: &Fill) -> Option<EntrySnapshot> {
        if fill.side != self.direction.entry() {
            return None;
        }
        let id = &fill.client_order_id;
        // After a restart, an old fill of another share can have the id of a new order.
        let sent = self.pending_entries.get(id);
        if sent.is_some_and(|(instrument, _)| *instrument == fill.instrument) {
            return self.pending_entries.remove(id).map(|(_, seen)| seen);
        }
        let staged = self.staged_entries.get(&fill.instrument);
        if staged.is_some_and(|(waiting, _)| waiting == id) {
            let staged = self.staged_entries.remove(&fill.instrument);
            return staged.map(|(_, seen)| seen);
        }
        None
    }

    /// Sell short on the entry conditions and buy back on those to exit.
    pub(crate) const fn with_direction(mut self, direction: Direction) -> Self {
        self.direction = direction;
        self
    }
}

impl Strategy for RulesStrategy {
    fn name(&self) -> &str {
        &self.name
    }

    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        self.reasons.clear();
        let Some(bar) = Sample::of(&env.payload) else {
            return Vec::new();
        };
        let instrument = env.payload.instrument().clone();
        let held = self.direction.held(ctx, &instrument);
        let has_at_entry = self.has_at_entry();
        let state = self
            .states
            .entry(instrument.clone())
            .or_insert_with(|| RuleState::new(&self.rules));
        if has_at_entry
            && !state.entry.is_empty()
            && (held <= Decimal::ZERO
                || opening_venue_order_id(ctx, self.direction, &instrument)
                    != state.entry_order.as_deref())
        {
            state.clear_entry(&self.rules);
        }
        state.set_held(held > Decimal::ZERO);
        let holds = state.update(&self.rules, &instrument, &bar, &mut self.outside);
        let all = |list: &[Range<usize>]| list.iter().all(|any| holds[any.clone()].contains(&true));

        if self.rules.indicators.iter().any(|i| i.of.is_some()) {
            self.last = Some((instrument.clone(), holds.clone()));
        }
        let exit = all(&self.rules.exit);
        let (side, qty, list, entry_snapshot) = if held > Decimal::ZERO && exit {
            (
                self.direction.exit(),
                Qty::new(held),
                &self.rules.exit,
                None,
            )
        } else if held.is_zero() && !exit && all(&self.rules.entry) && all(&self.rules.filter) {
            let snapshot = self
                .rules
                .indicators
                .iter()
                .any(|i| i.at_entry)
                .then(|| state.snapshot_entry(&self.rules));
            (
                self.direction.entry(),
                self.order_qty,
                &self.rules.entry,
                snapshot,
            )
        } else {
            return Vec::new();
        };
        let id = next_order_id(&self.name, &mut self.seq);
        if let Some(snapshot) = entry_snapshot {
            self.pending_entries
                .insert(id.clone(), (instrument.clone(), snapshot));
        }
        let orders = vec![market_submit(id, instrument, side, qty)];
        // Of the conditions of which one is enough, those that hold.
        let held = list.iter().flat_map(|any| any.clone());
        let text: Vec<&str> = held
            .filter(|n| holds[*n])
            .map(|n| self.rules.texts[n].as_str())
            .collect();
        self.reasons = of_signal(&orders, self.direction, &text.join(" and "));
        orders
    }

    fn on_execution(&mut self, env: &EventEnvelope<ExecutionEvent>, ctx: &StrategyContext<'_>) {
        match &env.payload {
            ExecutionEvent::Cancelled { client_order_id } => {
                self.pending_entries.remove(client_order_id);
                self.staged_entries
                    .retain(|_, (id, _)| id != client_order_id);
            }
            // Also the answer to an order that was staged. What waits for an approval keeps its snapshot.
            ExecutionEvent::Rejected {
                client_order_id, ..
            } => {
                self.pending_entries.remove(client_order_id);
            }
            ExecutionEvent::Filled(fill) => {
                let snapshot = self.take_snapshot(fill);
                let held = self.direction.held(ctx, &fill.instrument);
                let opening = self
                    .has_at_entry()
                    .then(|| opening_venue_order_id(ctx, self.direction, &fill.instrument))
                    .flatten();
                if let Some(snapshot) = snapshot
                    && held > Decimal::ZERO
                    && opening == Some(fill.venue_order_id.as_str())
                {
                    let state = self
                        .states
                        .entry(fill.instrument.clone())
                        .or_insert_with(|| RuleState::new(&self.rules));
                    state.activate_entry(snapshot, fill.venue_order_id.clone());
                } else if self.has_at_entry()
                    && let Some(state) = self.states.get_mut(&fill.instrument)
                    && !state.entry.is_empty()
                    && (held <= Decimal::ZERO || opening != state.entry_order.as_deref())
                {
                    state.clear_entry(&self.rules);
                }
            }
            ExecutionEvent::Accepted { .. } => {}
        }
    }

    fn on_staged(&mut self, id: &str, waits_as: &str) {
        // One to close a position has no snapshot, and says nothing about one to open it.
        let Some((instrument, snapshot)) = self.pending_entries.remove(id) else {
            return;
        };
        if waits_as == id {
            self.staged_entries
                .insert(instrument, (id.to_string(), snapshot));
        } else if (self.staged_entries.get(&instrument))
            .is_some_and(|(waiting, _)| waiting != waits_as)
        {
            self.staged_entries.remove(&instrument);
        }
    }

    fn save(&self) -> Option<JsonValue> {
        if !self.has_at_entry() {
            return None;
        }
        let entries: Vec<_> = self
            .states
            .iter()
            .filter(|(_, state)| !state.entry.is_empty())
            .map(|(inst, state)| (inst.clone(), state.entry.clone()))
            .collect();
        let entry_orders: Vec<_> = self
            .states
            .iter()
            .filter(|(_, state)| !state.entry.is_empty())
            .filter_map(|(inst, state)| {
                state
                    .entry_order
                    .as_ref()
                    .map(|order| (inst.clone(), order.clone()))
            })
            .collect();
        let entry_gaps: Vec<_> = self
            .states
            .iter()
            .filter(|(_, state)| !state.entry.is_empty())
            .map(|(inst, state)| (inst.clone(), state.current_entry_cross_gaps(&self.rules)))
            .filter(|(_, gaps)| !gaps.is_empty())
            .collect();
        if entries.is_empty() && self.pending_entries.is_empty() && self.staged_entries.is_empty() {
            return None;
        }
        let saved = SavedEntries {
            seq: self.seq,
            entries,
            entry_orders,
            entry_gaps,
            pending: self.pending_entries.clone(),
            staged: self.staged_entries.clone().into_iter().collect(),
        };
        serde_json::to_value(saved).ok()
    }

    fn restore(&mut self, saved: &JsonValue) -> Result<(), EngineError> {
        if !self.has_at_entry() {
            return Ok(());
        }
        let saved: SavedEntries = saved_state(saved)?;
        self.seq = saved.seq;
        self.pending_entries = saved.pending;
        self.staged_entries = saved.staged.into_iter().collect();
        for state in self.states.values_mut() {
            state.clear_entry(&self.rules);
        }
        for (inst, values) in saved.entries {
            let state = self
                .states
                .entry(inst)
                .or_insert_with(|| RuleState::new(&self.rules));
            state.entry = values;
            state.held = true;
        }
        for (inst, order_id) in saved.entry_orders {
            if let Some(state) = self.states.get_mut(&inst)
                && !state.entry.is_empty()
            {
                state.entry_order = Some(order_id);
            }
        }
        for (inst, gaps) in saved.entry_gaps {
            if let Some(state) = self.states.get_mut(&inst) {
                state.apply_gaps(&gaps);
            }
        }
        Ok(())
    }

    fn reasons(&self) -> Reasons {
        self.reasons.clone()
    }

    fn on_reference(&mut self, bar: &Bar) {
        self.outside.push(bar);
    }

    fn held_off(&self, instrument: &InstrumentId) -> Option<HeldOff> {
        let (_, holds) = self.last.as_ref().filter(|(last, _)| last == instrument)?;
        self.rules.held_off(holds)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::costs::CostModel;
    use crate::replay::{ReplayConfig, ReplayResult, run_replay};
    use crate::sim::FillTiming;
    use crate::toml_strategy::{TomlStrategySpec, load_toml_strategy, resolve_strategy_spec};
    use crate::validation::run_cpcv;
    use rust_decimal_macros::dec;
    use stockwise_types::{Currency, Money, Price, RiskLimits, Side};

    const DAY: i64 = 86_400_000_000_000;

    fn cfg() -> ReplayConfig {
        ReplayConfig {
            initial_cash: Money::new(dec!(100_000), Currency::USD),
            cost_model: CostModel::none(),
            risk_limits: RiskLimits {
                max_order_notional: dec!(1_000_000),
                max_position_weight_pct: dec!(100),
                max_daily_loss: dec!(1_000_000),
                kill_switch_armed: false,
            },
            allow_short: false,
            // Fills on the bar that gave the signal, so fill times are signal times.
            fill_timing: FillTiming::SameClose,
            fill_model: crate::FillModel::Fixed,
            dividends: Default::default(),
        }
    }

    /// `(close, volume)` bars, one a day; high and low are 1 either side.
    fn bars(rows: &[(f64, i64)]) -> Vec<MarketEvent> {
        let px = |v: f64| Price::try_new(Decimal::try_from(v).unwrap().round_dp(4)).unwrap();
        (0..)
            .zip(rows)
            .map(|(day, &(close, volume))| {
                MarketEvent::Bar(Bar {
                    instrument: "AAPL".parse().unwrap(),
                    open_ts_ns: day * DAY,
                    close_ts_ns: day * DAY,
                    open: px(close),
                    high: px(close + 1.0),
                    low: px(close - 1.0),
                    close: px(close),
                    volume: Decimal::from(volume),
                })
            })
            .collect()
    }

    fn closes(values: &[f64]) -> Vec<MarketEvent> {
        bars(&values.iter().map(|c| (*c, 100)).collect::<Vec<_>>())
    }

    /// A trend with waves of two lengths, so every kind of signal appears.
    fn waves(n: usize) -> Vec<MarketEvent> {
        let rows: Vec<(f64, i64)> = (0..n)
            .map(|i| {
                let x = i as f64;
                let close = 100.0 + x * 0.05 + 12.0 * (x / 17.0).sin() + 5.0 * (x / 4.3).cos();
                (close, 100 + (i as i64 * 37) % 90)
            })
            .collect();
        bars(&rows)
    }

    fn spec(rules: &str) -> TomlStrategySpec {
        toml::from_str(&format!(
            "name = 'r'\nkind = 'rules'\norder_qty = '1'\n{rules}"
        ))
        .unwrap()
    }

    fn replay(spec: &TomlStrategySpec, events: &[MarketEvent]) -> ReplayResult {
        run_replay(spec.clone().build().unwrap().as_mut(), events, &cfg()).unwrap()
    }

    /// `(day, side)` of every order.
    fn signals(rules: &str, events: &[MarketEvent]) -> Vec<(i64, Side)> {
        let result = replay(&spec(rules), events);
        assert_eq!(result.rejected_orders, 0);
        result
            .fills
            .iter()
            .map(|f| (f.ts_ns / DAY, f.side))
            .collect()
    }

    fn error(rules: &str) -> String {
        match spec(rules).build() {
            Err(EngineError::InvalidStrategySpec(msg)) => msg,
            Err(e) => panic!("{rules}: unexpected error {e}"),
            Ok(_) => panic!("{rules}: accepted"),
        }
    }

    #[test]
    fn hand_computed_signals() {
        use Side::{Buy, Sell};
        // sma(2): -, 10, 10, 10.5, 12, 12, 10
        let series = closes(&[10.0, 10.0, 10.0, 11.0, 13.0, 11.0, 9.0]);
        let level = "entry = ['close > sma(2)']\nexit = ['close < sma(2)']";
        assert_eq!(signals(level, &series), [(3, Buy), (5, Sell)]);
        let cross = "entry = ['close crosses above sma(2)']\nexit = ['close crosses_below sma(2)']";
        assert_eq!(signals(cross, &series), [(3, Buy), (5, Sell)]);
        // Highs are close + 1, lows close - 1. The highest high of the two bars before day 4 is 12.
        let channel = "entry = ['close > highest(2)']\nexit = ['close < lowest(2)']";
        assert_eq!(signals(channel, &series), [(4, Buy), (6, Sell)]);
        let math = "entry = ['close >= 2 * (sma(1) - 5) + -1']\nexit = ['close <= 9']";
        assert_eq!(
            signals(math, &closes(&[12.0, 11.0, 9.0])),
            [(1, Buy), (2, Sell)]
        );
    }

    #[test]
    fn volume_filter_and_alternatives() {
        use Side::{Buy, Sell};
        let series = bars(&[
            (10.0, 100),
            (11.0, 100),
            (12.0, 400),
            (9.0, 100),
            (9.0, 100),
        ]);
        // The average of day 2 includes it: (100 + 400) / 2 = 250, and 400 > 1.5 * 250.
        let rules = "entry = ['close > 10']\nfilter = ['volume > 1.5 * avg_volume(2)']\n\
                     exit = [{ any_of = ['close > 100', 'close < 10'] }]";
        assert_eq!(signals(rules, &series), [(2, Buy), (3, Sell)]);
    }

    #[test]
    fn a_cross_behind_a_false_filter_is_still_followed() {
        // The close crosses its average on day 2, while the filter is false. It is above on day 3
        // too, but that is no new cross.
        let series = bars(&[(10.0, 1), (10.0, 1), (12.0, 1), (15.0, 9), (19.0, 9)]);
        let rules = "entry = ['close crosses above sma(2)']\nfilter = ['volume > 5']\n\
                     exit = ['close < 1']";
        assert_eq!(signals(rules, &series), []);
    }

    #[test]
    fn exits_win_over_entries() {
        let rules = "entry = ['close > 1']\nexit = ['close > 11']";
        let series = closes(&[12.0, 12.0, 10.0, 12.0]);
        assert_eq!(signals(rules, &series), [(2, Side::Buy), (3, Side::Sell)]);
    }

    #[test]
    fn same_signals_as_the_built_in_strategies() {
        let events = waves(400);
        for (builtin, rules) in [
            (
                "sma-cross",
                "entry = ['sma(10) crosses above sma(30)']\nexit = ['sma(10) crosses below sma(30)']",
            ),
            (
                "rsi-reversion",
                "entry = ['rsi(14) <= 30']\nexit = ['rsi(14) >= 70']",
            ),
            (
                "breakout",
                "entry = ['close > highest(20)']\nexit = ['close < lowest(20)']",
            ),
        ] {
            let builtin = resolve_strategy_spec(builtin, Qty::new(dec!(1))).unwrap();
            let want = replay(&builtin, &events);
            let got = replay(&spec(rules), &events);
            assert!(want.fills.len() >= 4, "{}", want.strategy);
            assert_eq!(got.equity_curve, want.equity_curve, "{}", want.strategy);
        }
    }

    #[test]
    fn later_bars_never_change_earlier_signals() {
        let rules = "entry = ['close > highest(10)', 'ema(5) > sma(20)', 'macd_hist(3, 8, 4) > 0']\n\
                     filter = ['volume > avg_volume(5)', 'atr(5) > 0']\n\
                     exit = [{ any_of = ['close < lowest(5)', 'close > bb_upper(20, 2.5)'] }]";
        let events = waves(300);
        let all = signals(rules, &events);
        assert!(all.len() > 4);
        for cut in [50, 120, 233] {
            let early: Vec<_> = all.iter().copied().filter(|(d, _)| *d < cut).collect();
            assert_eq!(signals(rules, &events[..cut as usize]), early);
        }
    }

    /// Daily bars of `symbol` from `open` to `end` o'clock UTC, one for each close; 0 means no bar.
    fn session(symbol: &str, (open, end): (i64, i64), closes: &[i64]) -> Vec<Bar> {
        const HOUR: i64 = DAY / 24;
        let days = (0..).zip(closes).filter(|(_, close)| **close > 0);
        days.map(|(day, close)| {
            let price = Price::try_new(Decimal::from(*close)).unwrap();
            Bar {
                instrument: symbol.parse().unwrap(),
                open_ts_ns: day * DAY + open * HOUR,
                close_ts_ns: day * DAY + end * HOUR - 1,
                open: price,
                high: price,
                low: price,
                close: price,
                volume: dec!(100),
            }
        })
        .collect()
    }

    const TOKYO: (i64, i64) = (0, 6);
    const LONDON: (i64, i64) = (8, 16);
    const NEW_YORK: (i64, i64) = (14, 21);

    /// `(day, side)` of every order in a share that never moves, by rules that look at `other`.
    fn signals_with(rules: &str, hours: (i64, i64), other: &[Bar]) -> Vec<(i64, Side)> {
        let share = session("AAPL", hours, &[10; 9]);
        let events: Vec<_> = share.into_iter().map(MarketEvent::Bar).collect();
        let result = replay(&spec(rules).with_references(other.to_vec()), &events);
        let fills = result.fills.iter();
        fills.map(|f| (f.ts_ns / DAY, f.side)).collect()
    }

    const INDEX_ABOVE_150: &str =
        "entry = ['close of ^GSPC > 150']\nexit = ['close of ^GSPC < 150']";

    #[test]
    fn a_bar_of_another_symbol_counts_only_once_it_has_ended() {
        use Side::{Buy, Sell};
        // New York rises on day 3 and falls on day 6.
        let index = session(
            "^GSPC",
            NEW_YORK,
            &[100, 100, 100, 200, 200, 200, 100, 100, 100],
        );
        // A share that closes with it knows the same day's close.
        assert_eq!(
            signals_with(INDEX_ABOVE_150, NEW_YORK, &index),
            [(3, Buy), (6, Sell)]
        );
        // Tokyo and London close before New York does, so there the same date is still the future.
        for hours in [TOKYO, LONDON] {
            assert_eq!(
                signals_with(INDEX_ABOVE_150, hours, &index),
                [(4, Buy), (7, Sell)],
                "{hours:?}"
            );
        }
        // A share in New York knows how London closed that day, and Tokyo.
        for hours in [TOKYO, LONDON] {
            let index = session(
                "^GSPC",
                hours,
                &[100, 100, 100, 200, 200, 200, 100, 100, 100],
            );
            assert_eq!(
                signals_with(INDEX_ABOVE_150, NEW_YORK, &index),
                [(3, Buy), (6, Sell)]
            );
        }
    }

    #[test]
    fn later_bars_of_another_symbol_never_change_earlier_signals() {
        let rules = "entry = ['sma(2) of ^GSPC > sma(3) of ^GSPC', 'close of ^GSPC > lowest(2) of ^GSPC']\n\
                     exit = ['rsi(2) of ^GSPC < 40']";
        let index = session("^GSPC", NEW_YORK, &[10, 12, 11, 14, 9, 13, 15, 12, 16]);
        for hours in [TOKYO, LONDON, NEW_YORK] {
            let all = signals_with(rules, hours, &index);
            assert!(all.len() > 1, "{all:?}");
            let share = session("AAPL", hours, &[10; 9]);
            for (day, bar) in (0..).zip(&share) {
                // Only what had ended when this bar of the share did.
                let known = index.iter().filter(|b| b.close_ts_ns <= bar.close_ts_ns);
                let known: Vec<_> = known.cloned().collect();
                let until = |list: Vec<(i64, Side)>| -> Vec<_> {
                    list.into_iter().filter(|(d, _)| *d <= day).collect()
                };
                assert_eq!(
                    until(signals_with(rules, hours, &known)),
                    until(all.clone()),
                    "day {day}, {hours:?}"
                );
            }
        }
    }

    #[test]
    fn conditions_on_another_symbol_are_named_when_they_stop_a_buy() {
        let held_off = |rules: &str, close: i64| {
            let text = format!("name = 't'\nkind = 'rules'\norder_qty = '1'\n{rules}");
            let spec: TomlStrategySpec = toml::from_str(&text).unwrap();
            let index = session("^GSPC", NEW_YORK, &[100]);
            let mut strategy = spec.with_references(index).build().unwrap();
            let share = session("AAPL", NEW_YORK, &[close]);
            let id = share[0].instrument.clone();
            let share: Vec<_> = share.into_iter().map(MarketEvent::Bar).collect();
            run_replay(strategy.as_mut(), &share, &cfg()).unwrap();
            strategy
                .held_off(&id)
                .map(|why| (why.conditions.join(" and "), why.only))
        };
        let filter =
            "entry = ['close > 5']\nfilter = ['close of ^GSPC > 150']\nexit = ['close < 2']";
        let why = "`close of ^GSPC > 150` does not hold";
        assert_eq!(held_off(filter, 10), Some((why.into(), true)));
        // The share itself gives no signal either.
        assert_eq!(held_off(filter, 4), Some((why.into(), false)));
        assert_eq!(held_off(filter, 1), Some((why.into(), false)));
        assert_eq!(held_off(&filter.replace("150", "50"), 10), None);
        assert_eq!(held_off(&filter.replace(" of ^GSPC", ""), 10), None);
        // Another condition of the same item would do.
        let any =
            "entry = [{ any_of = ['close > 50', 'close of ^GSPC > 150'] }]\nexit = ['close < 2']";
        assert_eq!(held_off(any, 10), None);
        // The rule sells on it, so it does not buy.
        let sells =
            "entry = ['close > 5']\nexit = [{ any_of = ['close < 2', 'close of ^GSPC < 150'] }]";
        let why = "`close of ^GSPC < 150` holds";
        assert_eq!(held_off(sells, 10), Some((why.into(), true)));
        assert_eq!(held_off(sells, 1), None);
    }

    #[test]
    fn a_day_without_a_bar_of_the_other_symbol_keeps_its_last_value() {
        use Side::{Buy, Sell};
        let index = session("^GSPC", NEW_YORK, &[100, 200, 0, 0, 100, 100, 0, 200, 200]);
        assert_eq!(
            signals_with(INDEX_ABOVE_150, NEW_YORK, &index),
            [(1, Buy), (4, Sell), (7, Buy)]
        );
        // Without any bar yet, no condition holds.
        assert_eq!(signals_with(INDEX_ABOVE_150, NEW_YORK, &[]), []);
        // Indicators of the other symbol count its own bars.
        let average = "entry = ['close of ^GSPC > sma(3) of ^GSPC']\nexit = ['close < 1']";
        assert_eq!(signals_with(average, NEW_YORK, &index), [(7, Buy)]);
    }

    #[test]
    fn rules_mix_own_and_other_values() {
        let rules = "entry = ['close > 3 * (close of BTC-USD - 1)', 'close crosses above close of M&M.NS']\n\
                     exit = ['close < 1']";
        let rules = spec(rules);
        let symbols = rules.reference_symbols().unwrap();
        assert_eq!(symbols, ["BTC-USD", "M&M.NS"].map(|s| s.parse().unwrap()));
        let mut bars = session("BTC-USD", (0, 24), &[4, 4, 4, 4]);
        bars.extend(session("M&M.NS", (3, 10), &[11, 11, 9, 9]));
        let share = session("AAPL", NEW_YORK, &[10; 5]);
        let events: Vec<_> = share.into_iter().map(MarketEvent::Bar).collect();
        let fills = replay(&rules.with_references(bars), &events).fills;
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].ts_ns / DAY, 2);
    }

    #[test]
    fn other_symbols_have_a_warm_up_of_their_own() {
        let rules = spec(
            "entry = ['close > sma(5)']\nfilter = ['close of ^NSEI > sma(200) of ^NSEI']\n\
             exit = ['close < sma(5)']",
        );
        assert_eq!(
            (rules.warmup_bars(), rules.reference_warmup_bars()),
            (5, 200)
        );
        assert_eq!(rules.params_label(), "sma(5) sma(200) of ^NSEI");
        let rules = rules.with_references(Vec::new());
        let labels: Vec<String> = rules
            .parameter_neighbourhood()
            .iter()
            .map(TomlStrategySpec::params_label)
            .collect();
        assert_eq!(labels.len(), 9, "{labels:?}");
        assert_eq!(labels[3], "sma(5) sma(100) of ^NSEI");
        let plain = spec("entry = ['close > sma(5)']\nexit = ['close < sma(5)']");
        assert_eq!(plain.reference_warmup_bars(), 0);
        assert!(plain.reference_symbols().unwrap().is_empty());
    }

    #[test]
    fn rules_that_look_at_another_symbol_need_its_prices() {
        let message = error("entry = ['close of ^NSEI > 1']\nexit = ['close < 1']");
        assert!(
            message.contains("^NSEI") && message.contains("not loaded"),
            "{message}"
        );
        let alert = Watched::new("close of ^NSEI > 1").unwrap_err().to_string();
        assert!(alert.contains("another symbol"), "{alert}");
        let alert = Watched::new("close on 1w > 1").unwrap_err().to_string();
        assert!(alert.contains("larger bars"), "{alert}");
    }

    #[test]
    fn warm_up_is_the_first_bar_a_condition_can_hold() {
        let events = waves(80);
        for (condition, bars) in [
            ("close > 0", 1),
            ("sma(20) > 0", 20),
            ("ema(20) > 0", 20),
            ("atr(20) > 0", 20),
            ("avg_volume(20) > 0", 20),
            ("bb_upper(20) > 0", 20),
            ("bb_lower(20, 1) > 0", 20),
            ("rsi(20) >= 0", 21),
            ("highest(20) > 0", 21),
            ("lowest(20) > 0", 21),
            ("macd(5, 10, 4) > -99", 13),
            ("macd_signal(5, 10, 4) > -99", 13),
        ] {
            let rules = format!("entry = ['{condition}']\nexit = ['close < 0']");
            assert_eq!(spec(&rules).warmup_bars(), bars, "{condition}");
            // Day 0 is the first bar.
            assert_eq!(
                signals(&rules, &events)[0].0,
                bars as i64 - 1,
                "{condition}"
            );
        }
        let cross = spec("entry = ['close crosses above sma(20)']\nexit = ['close < lowest(5)']");
        assert_eq!(cross.warmup_bars(), 21);
        let sized =
            spec("entry = ['close > sma(3)']\nexit = ['close < sma(3)']\natr_stop_mult = 3.0");
        assert_eq!(sized.warmup_bars(), 3);
        // A size from the risk needs the ATR of the stop, 14 bars by default.
        let by_risk = TomlStrategySpec {
            order_qty: None,
            risk_per_trade: Some("1%".into()),
            ..sized
        };
        assert_eq!(by_risk.warmup_bars(), 14);
    }

    #[test]
    fn errors_say_what_is_wrong_and_where() {
        let entry = |c: &str| error(&format!("entry = [\"{c}\"]\nexit = ['close < 1']"));
        for (condition, column, needle) in [
            (
                "close >",
                8,
                "expected a number, a price or an indicator, found the end",
            ),
            (
                "close",
                6,
                "expected a comparison (<, <=, >, >=, crosses above, crosses below)",
            ),
            ("close >> 5", 8, "found `>`"),
            ("close = 5", 7, "conditions compare with"),
            ("rsi(14) < 30%", 13, "write a percentage as a factor"),
            ("foo(3) > 1", 1, "unknown name `foo`; use open, high"),
            ("close > sma", 9, "`sma` is written sma(n)"),
            ("close(5) > 1", 1, "`close` takes no arguments"),
            ("sma(0) > 1", 1, "whole number from 1 to 1000, got 0"),
            ("sma(2.5) > 1", 1, "whole number from 1 to 1000, got 2.5"),
            ("sma(1001) > 1", 1, "whole number from 1 to 1000, got 1001"),
            (
                "sma(close) > 1",
                5,
                "expected a number as argument of `sma`",
            ),
            ("sma(5 > 1", 7, "expected `,` or `)`"),
            ("macd(26, 12, 9) > 0", 1, "needs fast < slow"),
            ("bb_upper(20, 0) > 1", 1, "band width"),
            ("close crosses 5", 15, "expected `above` or `below`"),
            ("close > 1 and close < 5", 11, "`and` is not supported"),
            ("not close > 1", 1, "`not` is not supported"),
            ("1 < 2", 1, "compares two numbers"),
            ("(close > 5)", 8, "expected `)`"),
            ("1.2.3 < close", 1, "`1.2.3` is not a number"),
            ("close > ₹5", 9, "unexpected character `₹`"),
            ("₹ < 5", 1, "unexpected character"),
            (
                "close of > 5",
                10,
                "expected a symbol after `of`, such as ^NSEI, found `>`",
            ),
            ("5 of ^NSEI > 5", 3, "expected a comparison"),
            ("close of A:B:C > 5", 10, "`A:B:C` is not a symbol"),
        ] {
            let msg = entry(condition);
            assert!(msg.contains(needle), "{condition}: {msg}");
            let place = format!("entry item 1 \"{condition}\", character {column}:");
            assert!(msg.starts_with(&place), "{condition}: {msg}");
        }
        let deep = format!("{}close{} > 1", "(".repeat(9), ")".repeat(9));
        assert!(entry(&deep).contains("nested more than 8 deep"));
        assert!(entry(&"-".repeat(150)).contains("nested more than 8 deep"));
        assert!(entry(&format!("close > {}1", " ".repeat(200))).contains("longer than 200"));
        let many = "'close > 1', ".repeat(20);
        assert!(
            error(&format!("entry = [{many}]\nexit = ['close < 1']")).contains("21 conditions")
        );
    }

    #[test]
    fn the_file_layout_is_checked() {
        let lists = "entry = ['close > 1']\nexit = ['close < 1']\n";
        assert!(error("exit = ['close < 1']").contains("at least one entry"));
        assert!(error("entry = ['close > 1']").contains("at least one exit"));
        assert!(error("entry = ['close > 1']\nexit = [{ any_of = [] }]").contains("exit item 1"));
        assert!(error(&format!("{lists}lookback = 5")).contains("`lookback`"));
        assert!(error(&format!("{lists}side = 'short'")).contains("needs borrow_rate"));
        assert!(spec(&format!("{lists}side = 'long'")).build().is_ok());
        let other = "name = 't'\nkind = 'breakout'\norder_qty = '1'\nfilter = ['close > 1']";
        let other: TomlStrategySpec = toml::from_str(other).unwrap();
        let err = other.build().err().unwrap().to_string();
        assert!(err.contains("kind = \"rules\""), "{err}");
        let shape = "name = 't'\nkind = 'rules'\norder_qty = '1'\nentry = [{ all = ['x'] }]";
        let err = toml::from_str::<TomlStrategySpec>(shape).unwrap_err();
        assert!(err.to_string().contains("any_of"), "{err}");
    }

    #[test]
    fn neighbours_move_a_window_everywhere_and_keep_the_order() {
        let base = spec(
            "entry = ['sma(20) crosses above sma(30)']\nfilter = ['close > 1.5 * sma(30)']\n\
             exit = ['sma(20) crosses below sma(30)', 'rsi(14) > 60']",
        );
        assert_eq!(base.params_label(), "sma(20) sma(30) rsi(14)");
        let sets = base.parameter_neighbourhood();
        assert_eq!(sets[0], base);
        let labels: Vec<String> = sets.iter().map(TomlStrategySpec::params_label).collect();
        // sma(20) alone at 1.5x meets sma(30), and sma(30) alone at 0.5x passes sma(20).
        assert_eq!(
            labels,
            [
                "sma(20) sma(30) rsi(14)",
                "sma(10) sma(30) rsi(14)",
                "sma(20) sma(45) rsi(14)",
                "sma(20) sma(30) rsi(7)",
                "sma(20) sma(30) rsi(21)",
                "sma(10) sma(15) rsi(7)",
                "sma(15) sma(23) rsi(11)",
                "sma(25) sma(38) rsi(18)",
                "sma(30) sma(45) rsi(21)",
            ]
        );
        assert!(sets.into_iter().all(|s| s.build().is_ok()));
        let macd = spec(
            "entry = ['macd(12, 26, 9) crosses above macd_signal(12, 26, 9)', 'close > sma(200)']\n\
             exit = ['close < 1']",
        );
        let labels: Vec<String> = macd
            .parameter_neighbourhood()
            .iter()
            .map(TomlStrategySpec::params_label)
            .collect();
        assert_eq!(labels.len(), 9);
        assert_eq!(labels[1], "macd(6, 13, 5) macd_signal(6, 13, 5) sma(200)");
        for label in labels {
            let (line, rest) = label.split_once(") macd_signal").unwrap();
            assert!(rest.starts_with(&line["macd".len()..]), "{label}");
        }
        let fixed = spec("entry = ['close > open']\nexit = ['close < open']");
        assert_eq!(fixed.params_label(), "no windows");
        assert_eq!(fixed.parameter_neighbourhood().len(), 1);
    }

    #[test]
    fn cpcv_works_on_a_rules_file() {
        let spec = spec(
            "entry = ['close > highest(20)']\nfilter = ['close > sma(40)']\n\
             exit = ['close < lowest(10)']\ntrailing_stop_pct = '20'",
        )
        .with_size("25%")
        .unwrap();
        let report = run_cpcv(&spec, &[], &waves(400), &cfg()).unwrap();
        assert_eq!(report.trials.len(), spec.parameter_neighbourhood().len());
        assert_eq!(report.trials.len(), 11);
        assert_eq!(
            report.trials[0].params,
            "highest(20) lowest(10) sma(40) trailing_stop_pct=20"
        );
        // The longest window is sma(60).
        assert_eq!(report.periods, 340);
        assert!((0.0..=1.0).contains(&report.pbo.pbo));
    }

    #[test]
    fn the_example_files_load_and_trade() {
        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/strategies");
        // Rising waves, with a burst of volume whenever the price is climbing.
        let rows: Vec<(f64, i64)> = (0..900)
            .map(|i| {
                let x = f64::from(i);
                let close = 100.0 + x * 0.12 + 14.0 * (x / 25.0).sin() + 3.0 * (x / 3.0).sin();
                (close, if i % 7 == 0 { 900 } else { 100 })
            })
            .collect();
        for file in ["trend_trail", "trend_pullback", "breakout"] {
            let path = dir.join(format!("{file}.toml"));
            let mut strategy = load_toml_strategy(&path).unwrap();
            assert_eq!(strategy.name(), file);
            let result = run_replay(strategy.as_mut(), &bars(&rows), &cfg()).unwrap();
            assert!(result.trades >= 1, "{file} closed no trade");
            assert_eq!(strategy.warnings(), Vec::<String>::new(), "{file}");
        }
    }

    fn ohlc_bars(rows: &[(f64, f64, f64, i64)]) -> Vec<MarketEvent> {
        let px = |v: f64| Price::try_new(Decimal::try_from(v).unwrap().round_dp(4)).unwrap();
        (0..)
            .zip(rows)
            .map(|(day, &(high, low, close, volume))| {
                MarketEvent::Bar(Bar {
                    instrument: "AAPL".parse().unwrap(),
                    open_ts_ns: day * DAY,
                    close_ts_ns: day * DAY,
                    open: px(close),
                    high: px(high),
                    low: px(low),
                    close: px(close),
                    volume: Decimal::from(volume),
                })
            })
            .collect()
    }

    fn ohlc_only(rows: &[(f64, f64, f64, i64)]) -> Vec<Bar> {
        ohlc_bars(rows)
            .into_iter()
            .filter_map(|e| match e {
                MarketEvent::Bar(b) => Some(b),
                _ => None,
            })
            .collect()
    }

    fn tick(day: i64, price: f64) -> MarketEvent {
        let price = Price::try_new(Decimal::try_from(price).unwrap().round_dp(4)).unwrap();
        MarketEvent::Tick(stockwise_types::Tick {
            instrument: "AAPL".parse().unwrap(),
            ts_ns: day * DAY,
            last: price,
            size: Qty::new(dec!(1)),
            bid: None,
            ask: None,
            session: stockwise_types::SessionState::Regular,
        })
    }

    #[test]
    fn earlier_bar_values_and_lag_zero() {
        use Side::{Buy, Sell};
        // Closes: 10, 12, 11, 15, 10, 9
        // close[3]: -, -, -, 10, 12, 11
        // close > close[3]: day 3 (15 > 10), day 4 (10 > 12 false), day 5 (9 > 11 false)
        // close < close[3]: day 4 (10 < 12)
        let series = closes(&[10.0, 12.0, 11.0, 15.0, 10.0, 9.0]);
        assert_eq!(
            signals(
                "entry = ['close > close[3]']\nexit = ['close < close[3]']",
                &series
            ),
            [(3, Buy), (4, Sell)]
        );
        // [0] is the current bar, same as omitting it.
        assert_eq!(
            signals(
                "entry = ['close[0] > close[3]']\nexit = ['close[0] < close[3]']",
                &series
            ),
            [(3, Buy), (4, Sell)]
        );
        // sma(2): -, 11, 11.5, 13, 12.5, 9.5
        // sma(2)[1]: -, -, 11, 11.5, 13, 12.5
        // sma(2) > sma(2)[1]: day 2 (11.5 > 11), day 3 (13 > 11.5)
        // sma(2) < sma(2)[1]: day 4 (12.5 < 13)
        assert_eq!(
            signals(
                "entry = ['sma(2) > sma(2)[1]']\nexit = ['sma(2) < sma(2)[1]']",
                &series
            ),
            [(2, Buy), (4, Sell)]
        );
        // lows (close - 1): 9, 11, 10, 14, 9, 8
        // low[1]: -, 9, 11, 10, 14, 9
        // low > low[1]: day 1 (11 > 9), day 3 (14 > 10)
        // low < low[1]: day 2 (10 < 11), day 4 (9 < 14)
        assert_eq!(
            signals("entry = ['low > low[1]']\nexit = ['low < low[1]']", &series),
            [(1, Buy), (2, Sell), (3, Buy), (4, Sell)]
        );
        // highest(2) leaves the current bar out.
        // highs (close + 1): 11, 13, 12, 16, 11, 10
        // highest(2): -, -, 13, 13, 16, 16
        // highest(2)[1]: -, -, -, 13, 13, 16
        // day 3: close 15 > highest(2)[1] (13) -> Buy
        // day 4: close 10 < highest(2)[1] (13) -> Sell
        assert_eq!(
            signals(
                "entry = ['close > highest(2)[1]']\nexit = ['close < highest(2)[1]']",
                &series
            ),
            [(3, Buy), (4, Sell)]
        );
        // Boundary lag values 0 and 1000 parse cleanly.
        assert!(
            spec("entry = ['close[0] > 0']\nexit = ['close[1000] < 0']")
                .build()
                .is_ok()
        );
        assert_eq!(
            spec("entry = ['close[0] > open']\nexit = ['close < open']").params_label(),
            "no windows"
        );
        assert_eq!(
            spec("entry = ['close > sma(20)[0]']\nexit = ['close < 1']").params_label(),
            "sma(20)"
        );
    }

    #[test]
    fn bar_without_volume_keeps_its_empty_place_for_volume_lag() {
        // Day 0: bar vol 100
        // Day 1: tick (no volume)
        // Day 2: bar vol 300 -> volume[1] MUST be empty (day 1), NOT 100 (day 0)!
        // Day 3: bar vol 400 -> volume[1] is 300 (day 2)
        let mut events = bars(&[(10.0, 100)]);
        events.push(tick(1, 10.0));
        events.push(MarketEvent::Bar(Bar {
            instrument: "AAPL".parse().unwrap(),
            open_ts_ns: 2 * DAY,
            close_ts_ns: 2 * DAY,
            open: Price::try_new(dec!(10)).unwrap(),
            high: Price::try_new(dec!(11)).unwrap(),
            low: Price::try_new(dec!(9)).unwrap(),
            close: Price::try_new(dec!(10)).unwrap(),
            volume: dec!(300),
        }));
        events.push(MarketEvent::Bar(Bar {
            instrument: "AAPL".parse().unwrap(),
            open_ts_ns: 3 * DAY,
            close_ts_ns: 3 * DAY,
            open: Price::try_new(dec!(10)).unwrap(),
            high: Price::try_new(dec!(11)).unwrap(),
            low: Price::try_new(dec!(9)).unwrap(),
            close: Price::try_new(dec!(10)).unwrap(),
            volume: dec!(400),
        }));
        // Day 1 has volume[1] == 100 (from day 0), so test a condition only true on day 2 if it slipped:
        // volume[1] == 100 -> false on day 2 if slot preserved, true on day 2 if slipped!
        let check = "entry = ['volume[1] <= 150']\nfilter = ['close >= 10']\nexit = ['close < 1']";
        // Day 0: warmup. Day 1: tick (volume[1] = 100 <= 150 -> Buy on day 1).
        assert_eq!(signals(check, &events), [(1, Side::Buy)]);
        // Use a rule that waits until day 2 (volume >= 200 filter) so day 1 cannot buy:
        // If day 2 saw day 0's volume (100), it would buy on day 2; keeping day 1's empty slot
        // means volume[1] is unknown on day 2, and 300 (> 150) on day 3, so zero buys!
        let no_slip =
            "entry = ['volume[1] <= 150']\nfilter = ['volume >= 200']\nexit = ['close < 1']";
        assert_eq!(signals(no_slip, &events), []);
        // And on day 3 volume[1] IS 300 (from day 2), proving the queue stayed aligned.
        let aligned = "entry = ['volume[1] >= 250']\nexit = ['close < 1']";
        assert_eq!(signals(aligned, &events), [(3, Side::Buy)]);
    }

    #[test]
    fn stochastic_matches_hand_computed_values_and_flat_ranges() {
        use Side::{Buy, Sell};
        // Bars (high, low, close, volume) for stoch_k(3, 2) and stoch_d(3, 2, 2):
        // Bar 0: (12, 10, 11) -> raw None, k None, d None
        // Bar 1: (14, 10, 12) -> raw None, k None, d None
        // Bar 2: (15, 11, 14) -> HH=15, LL=10 -> raw = 100*(14-10)/(15-10) = 80.0
        // Bar 3: (18, 10, 12) -> HH=18, LL=10 -> raw = 100*(12-10)/(18-10) = 25.0
        //        k = (80 + 25) / 2 = 52.5, d = None
        // Bar 4: (20, 12, 18) -> HH=20, LL=10 -> raw = 100*(18-10)/(20-10) = 80.0
        //        k = (25 + 80) / 2 = 52.5, d = (52.5 + 52.5) / 2 = 52.5
        // Bar 5: (20, 10, 10) -> HH=20, LL=10 -> raw = 100*(10-10)/(20-10) = 0.0
        //        k = (80 + 0) / 2 = 40.0, d = (52.5 + 40.0) / 2 = 46.25
        // Bar 6: (20, 12, 20) -> HH=20, LL=10 -> raw = 100*(20-10)/(20-10) = 100.0
        //        k = (0 + 100) / 2 = 50.0, d = (40.0 + 50.0) / 2 = 45.0
        // Bar 7: (16, 12, 15) -> HH=20, LL=10 -> raw = 100*(15-10)/(20-10) = 50.0
        //        k = (100 + 50) / 2 = 75.0, d = (50.0 + 75.0) / 2 = 62.5
        let rows = [
            (12.0, 10.0, 11.0, 100),
            (14.0, 10.0, 12.0, 100),
            (15.0, 11.0, 14.0, 100),
            (18.0, 10.0, 12.0, 100),
            (20.0, 12.0, 18.0, 100),
            (20.0, 10.0, 10.0, 100),
            (20.0, 12.0, 20.0, 100),
            (16.0, 12.0, 15.0, 100),
        ];
        let series = ohlc_bars(&rows);
        let k_rules = "entry = ['stoch_k(3, 2) > 60']\nexit = ['stoch_k(3, 2) < 45']";
        // k values from bar 3: 52.5, 52.5, 40.0, 50.0, 75.0 -> Buy on bar 7
        assert_eq!(signals(k_rules, &series), [(7, Buy)]);
        let k_exact = "entry = ['stoch_k(3, 2) <= 40']\nexit = ['stoch_k(3, 2) >= 75']";
        assert_eq!(signals(k_exact, &series), [(5, Buy), (7, Sell)]);
        // d values from bar 4: 52.5, 46.25, 45.0, 62.5
        let d_rules = "entry = ['stoch_d(3, 2, 2) <= 45']\nexit = ['stoch_d(3, 2, 2) >= 62.5']";
        assert_eq!(signals(d_rules, &series), [(6, Buy), (7, Sell)]);
        // stoch_k(3, 2) crosses above stoch_d(3, 2, 2): bar 5 (40 < 46.25), bar 6 (50 > 45) -> Buy bar 6
        let cross =
            "entry = ['stoch_k(3, 2) crosses above stoch_d(3, 2, 2)']\nexit = ['close < 0']";
        assert_eq!(signals(cross, &series), [(6, Buy)]);
        // HH == LL on bar 5 makes raw unknown, and any average containing it unknown (condition false).
        // For n=2, k=2, d=2: bar 4 k=100, bar 5 raw=None -> k=None, bar 6 k=None, bar 7 k=62.5.
        let flat = ohlc_only(&[
            (10.0, 10.0, 10.0, 100),
            (10.0, 10.0, 10.0, 100),
            (14.0, 10.0, 12.0, 100),
            (14.0, 12.0, 14.0, 100),
            (14.0, 14.0, 14.0, 100),
            (14.0, 14.0, 14.0, 100),
            (18.0, 14.0, 15.0, 100),
            (18.0, 16.0, 18.0, 100),
            (20.0, 16.0, 16.0, 100),
        ]);
        let wk = Watched::new("stoch_k(2, 2) >= 0").unwrap();
        assert_eq!(
            wk.at_each(&flat),
            vec![
                None,
                None,
                Some(false),
                Some(true),
                Some(true),
                Some(false),
                Some(false),
                Some(true),
                Some(true),
            ]
        );
        let wd = Watched::new("stoch_d(2, 2, 2) >= 0").unwrap();
        assert_eq!(
            wd.at_each(&flat),
            vec![
                None,
                None,
                None,
                Some(false),
                Some(true),
                Some(false),
                Some(false),
                Some(false),
                Some(true),
            ]
        );
        // stoch_d does not apply MACD's fast < slow check.
        assert!(
            spec("entry = ['stoch_d(14, 3, 3) > 20']\nexit = ['stoch_d(14, 3, 3) < 80']")
                .build()
                .is_ok()
        );
        assert!(
            spec("entry = ['stoch_d(3, 14, 3) > 20']\nexit = ['close < 0']")
                .build()
                .is_ok()
        );
    }

    #[test]
    fn warmup_counts_earlier_bars_stochastic_crosses_and_other_symbols() {
        let events = waves(60);
        let raw_bars: Vec<Bar> = events
            .iter()
            .filter_map(|e| match e {
                MarketEvent::Bar(b) => Some(b.clone()),
                _ => None,
            })
            .collect();
        for (condition, bars) in [
            ("close[3] > 0", 4),
            ("sma(20)[1] > 0", 21),
            ("low[1] > 0", 2),
            ("highest(5)[1] > 0", 7),
            ("volume[1] > 0", 2),
            ("stoch_k(14, 3) >= 0", 16),
            ("stoch_d(14, 3, 3) >= 0", 18),
            ("stoch_k(3, 2)[1] >= 0", 5),
            ("stoch_d(3, 2, 2)[2] >= 0", 7),
            ("close crosses above sma(20)[1]", 22),
            ("stoch_k(3, 2) crosses above stoch_d(3, 2, 2)", 6),
        ] {
            let rules = format!("entry = ['{condition}']\nexit = ['close < 0']");
            assert_eq!(spec(&rules).warmup_bars(), bars, "{condition}");
            let watched = Watched::new(condition).unwrap();
            assert_eq!(watched.warmup(), bars, "{condition}");
            let judged = watched.at_each(&raw_bars);
            // Unknown one bar before warmup, known at warmup.
            assert_eq!(judged[bars - 2], None, "{condition} before warmup");
            assert!(judged[bars - 1].is_some(), "{condition} at warmup");
            // In a strategy, non-cross conditions fire on bar (bars - 1).
            if !condition.contains("crosses") {
                assert_eq!(
                    signals(&rules, &events)[0].0,
                    bars as i64 - 1,
                    "{condition}"
                );
            }
        }
        // Other symbol warmup includes lag and stochastic periods.
        let other = spec(
            "entry = ['close > sma(5)']\nfilter = ['stoch_d(4, 2, 2)[3] of ^NSEI >= 0']\n\
             exit = ['close < sma(5)']",
        );
        // 4 + 2 + 2 - 2 + 3 = 9
        assert_eq!((other.warmup_bars(), other.reference_warmup_bars()), (5, 9));
        let index = ohlc_only(&[
            (12.0, 10.0, 11.0, 100),
            (14.0, 10.0, 12.0, 100),
            (15.0, 11.0, 14.0, 100),
            (18.0, 10.0, 12.0, 100),
            (20.0, 12.0, 18.0, 100),
            (20.0, 10.0, 10.0, 100),
            (20.0, 12.0, 20.0, 100),
            (16.0, 12.0, 15.0, 100),
            (18.0, 12.0, 17.0, 100),
            (19.0, 13.0, 16.0, 100),
        ]);
        let index: Vec<Bar> = index
            .into_iter()
            .map(|b| Bar {
                instrument: "^NSEI".parse().unwrap(),
                ..b
            })
            .collect();
        let share = session("AAPL", (0, 24), &[10; 10]);
        let share_events: Vec<_> = share.into_iter().map(MarketEvent::Bar).collect();
        let s = spec("entry = ['stoch_d(4, 2, 2)[3] of ^NSEI >= 0']\nexit = ['close < 0']")
            .with_references(index);
        let fills = replay(&s, &share_events).fills;
        // Day 8 is the 9th bar (warmup = 9).
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].ts_ns / DAY, 8);
    }

    #[test]
    fn earlier_bars_and_stochastic_work_with_of_symbol_hold_if_rank_by_and_alerts() {
        use Side::{Buy, Sell};
        // Counts finished bars of ^GSPC, not the traded symbol (day 2 and 3 missing in ^GSPC).
        let index = session("^GSPC", NEW_YORK, &[100, 120, 0, 0, 90, 140, 150, 160, 170]);
        // ^GSPC bars received: day0=100, day1=120, day4=90, day5=140, day6=150, day7=160, day8=170
        // close[1] of ^GSPC seen by NEW_YORK: -, 100, 100, 100, 120, 90, 140, 150, 160
        let r = "entry = ['close[1] of ^GSPC >= 120']\nexit = ['close[1] of ^GSPC < 100']";
        assert_eq!(
            signals_with(r, NEW_YORK, &index),
            [(4, Buy), (5, Sell), (6, Buy)]
        );
        // Tokyo closes before New York, so it sees each ^GSPC bar one day later.
        assert_eq!(
            signals_with(r, TOKYO, &index),
            [(5, Buy), (6, Sell), (7, Buy)]
        );
        // hold_if and rank_by in Screen.
        let text = RuleText {
            hold_if: vec![RuleCondition::One("stoch_k(3, 2) > 50".into())],
            rank_by: Some("close / close[2] + stoch_d(3, 2, 2) / 1000".into()),
            ..RuleText::default()
        };
        let mut screen = Screen::new(&text, &[]).unwrap();
        let aapl = "AAPL".parse().unwrap();
        let msft: InstrumentId = "MSFT".parse().unwrap();
        let a_rows = ohlc_bars(&[
            (12.0, 10.0, 11.0, 100),
            (14.0, 10.0, 12.0, 100),
            (15.0, 11.0, 14.0, 100),
            (18.0, 10.0, 12.0, 100),
            (20.0, 12.0, 18.0, 100), // k=52.5 (>50), d=52.5, close/close[2] = 18/14
        ]);
        let m_rows = ohlc_bars(&[
            (12.0, 10.0, 11.0, 100),
            (14.0, 10.0, 12.0, 100),
            (15.0, 11.0, 14.0, 100),
            (18.0, 10.0, 12.0, 100),
            (20.0, 10.0, 10.0, 100), // raw=(10-10)/(20-10)=0, k=(25+0)/2=12.5 (<=50)
        ])
        .into_iter()
        .map(|e| match e {
            MarketEvent::Bar(b) => MarketEvent::Bar(Bar {
                instrument: msft.clone(),
                ..b
            }),
            other => other,
        });
        for e in a_rows {
            screen.update(&e);
        }
        for e in m_rows {
            screen.update(&e);
        }
        assert!(screen.passes(&aapl));
        assert!(!screen.passes(&msft));
        let expected_rank = 18.0 / 14.0 + 52.5 / 1000.0;
        assert!((screen.rank(&aapl).unwrap() - expected_rank).abs() < 1e-12);
        // Alerts: stochastic is not a price level; close[1] is.
        assert_eq!(
            Watched::new("stoch_k(14, 3) < 20").unwrap().price_level(),
            None
        );
        assert_eq!(
            Watched::new("stoch_d(14, 3, 3) > 80")
                .unwrap()
                .price_level(),
            None
        );
        assert_eq!(
            Watched::new("close[1] < 126").unwrap().price_level(),
            Some(dec!(126))
        );
    }

    #[test]
    fn later_bars_never_change_new_features_in_strategies_or_alerts() {
        let events = waves(120);
        let raw: Vec<Bar> = events
            .iter()
            .filter_map(|e| match e {
                MarketEvent::Bar(b) => Some(b.clone()),
                _ => None,
            })
            .collect();
        for (entry, exit) in [
            ("close > close[3]", "close < close[3]"),
            ("close > sma(20)[1]", "close < sma(20)[1]"),
            ("stoch_k(14, 3) < 25", "stoch_k(14, 3) > 75"),
            ("stoch_d(14, 3, 3) < 30", "stoch_d(14, 3, 3) > 70"),
        ] {
            let rules = format!("entry = ['{entry}']\nexit = ['{exit}']");
            let all = signals(&rules, &events);
            assert!(all.len() >= 2, "{entry}: {all:?}");
            let watched = Watched::new(entry).unwrap();
            let all_alert = watched.at_each(&raw);
            for cut in [25, 55, 90] {
                let early: Vec<_> = all.iter().copied().filter(|(d, _)| *d < cut).collect();
                assert_eq!(
                    signals(&rules, &events[..cut as usize]),
                    early,
                    "{entry} cut {cut}"
                );
                assert_eq!(
                    watched.at_each(&raw[..cut as usize]),
                    all_alert[..cut as usize].to_vec(),
                    "alert {entry} cut {cut}"
                );
            }
        }
    }

    #[test]
    fn display_round_trip_and_neighbours_preserve_lag_and_group_stochastic() {
        for text in [
            "close[3]",
            "sma(20)[1]",
            "low[1]",
            "highest(5)[1]",
            "close[1] of ^NSEI",
            "sma(20)[1] of ^NSEI",
            "stoch_k(14, 3)",
            "stoch_d(14, 3, 3)",
            "stoch_k(14, 3)[2] of ^NSEI",
            "stoch_d(14, 3, 3)[1] of ^NSEI",
        ] {
            let cond = format!("{text} > 0");
            let (_, found) = parse_condition(&cond).map_err(|e| e.message).unwrap();
            let printed = found[0].1.to_string();
            assert_eq!(printed, text, "display mismatch for {text}");
            let (_, reparsed) = parse_condition(&format!("{printed} > 0"))
                .map_err(|e| e.message)
                .unwrap();
            assert_eq!(reparsed[0].1, found[0].1, "round-trip mismatch for {text}");
        }
        // [0] prints as omitting the offset and parses equal.
        for (with_zero, plain) in [("close[0]", "close"), ("sma(20)[0]", "sma(20)")] {
            let (_, a) = parse_condition(&format!("{with_zero} > 0"))
                .map_err(|e| e.message)
                .unwrap();
            let (_, b) = parse_condition(&format!("{plain} > 0"))
                .map_err(|e| e.message)
                .unwrap();
            assert_eq!(a[0].1, b[0].1);
            assert_eq!(a[0].1.to_string(), plain);
        }
        // sma(20) and sma(20)[1] change together, keeping [1].
        let lagged = spec(
            "entry = ['sma(20) > sma(20)[1]']\nfilter = ['sma(20)[1] of ^NSEI > 0']\n\
             exit = ['close < 1']",
        )
        .with_references(Vec::new());
        let labels: Vec<String> = lagged
            .parameter_neighbourhood()
            .iter()
            .map(TomlStrategySpec::params_label)
            .collect();
        assert_eq!(labels[0], "sma(20) sma(20)[1] sma(20)[1] of ^NSEI");
        assert_eq!(labels[1], "sma(10) sma(10)[1] sma(20)[1] of ^NSEI");
        assert_eq!(labels[2], "sma(30) sma(30)[1] sma(20)[1] of ^NSEI");
        assert_eq!(labels[3], "sma(20) sma(20)[1] sma(10)[1] of ^NSEI");
        // stoch_k(14, 3) and stoch_d(14, 3, 3) change together.
        let stoch = spec(
            "entry = ['stoch_k(14, 3) crosses above stoch_d(14, 3, 3)', 'close > sma(200)']\n\
             exit = ['close < 1']",
        );
        let labels: Vec<String> = stoch
            .parameter_neighbourhood()
            .iter()
            .map(TomlStrategySpec::params_label)
            .collect();
        assert_eq!(labels[0], "stoch_k(14, 3) stoch_d(14, 3, 3) sma(200)");
        assert_eq!(labels[1], "stoch_k(7, 2) stoch_d(7, 2, 2) sma(200)");
        assert_eq!(labels[2], "stoch_k(21, 5) stoch_d(21, 5, 5) sma(200)");
        for label in labels {
            let (k_part, rest) = label.split_once(") stoch_d(").unwrap();
            let nk = &k_part["stoch_k(".len()..];
            assert!(rest.starts_with(&format!("{nk}, ")), "{label}");
        }
    }

    #[test]
    fn errors_for_earlier_bars_and_stochastic_list_names_and_right_order() {
        let entry = |c: &str| error(&format!("entry = [\"{c}\"]\nexit = ['close < 1']"));
        for (condition, needle) in [
            ("close[-1] > 0", "future"),
            ("sma(20)[-3] > 0", "future"),
            ("close[-0] > 0", "write [0]"),
            ("close[1001] > 0", "0 to 1000"),
            ("close[1.5] > 0", "0 to 1000"),
            ("close[] > 0", "0 to 1000"),
            ("close[foo] > 0", "0 to 1000"),
            ("close[1 > 0", "`]`"),
            ("close of ^NSEI[1] > 0", "close[1] of ^NSEI"),
            ("sma(20) of ^NSEI[2] > 0", "sma(20)[2] of ^NSEI"),
            ("close[1] of ^NSEI[2] > 0", "before `of`"),
            ("close of ^NSEI[-1] > 0", "future"),
            ("stoch_k(14) > 20", "stoch_k(n, k)"),
            ("stoch_k(14, 3, 3) > 20", "stoch_k(n, k)"),
            ("stoch_d(14, 3) > 20", "stoch_d(n, k, d)"),
            ("stoch_d(0, 3, 3) > 20", "1 to 1000"),
            ("stoch_k(14, 1001) > 20", "1 to 1000"),
            ("foo(3) > 1", "stoch_k(n, k), stoch_d(n, k, d)"),
            ("1 < 2", "stoch_k(n, k), stoch_d(n, k, d)"),
        ] {
            let msg = entry(condition);
            assert!(msg.contains(needle), "{condition}: {msg}");
        }
        let rank_err = parse_rank("close[1] of ^NSEI").err().unwrap().message;
        assert!(
            rank_err.contains("stoch_k(n, k), stoch_d(n, k, d)"),
            "{rank_err}"
        );
    }

    #[test]
    fn crosses_at_entry_fires_on_first_held_bar() {
        let px = |v: i64| Price::try_new(Decimal::from(v)).unwrap();
        let make = |day: i64, high: i64, low: i64, close: i64| {
            MarketEvent::Bar(Bar {
                instrument: "AAPL".parse().unwrap(),
                open_ts_ns: day * DAY,
                close_ts_ns: day * DAY + DAY / 2,
                open: px(close),
                high: px(high),
                low: px(low),
                close: px(close),
                volume: dec!(1_000),
            })
        };
        let events = vec![
            make(0, 100, 99, 100),
            make(1, 100, 99, 100),
            // Signal bar closes at 102 > highest(2) = 100.
            make(2, 102, 100, 102),
            // First held bar closes at 99 < 100 (cross below highest(2) at entry).
            make(3, 102, 99, 99),
            // Stays below 100 so a missed cross on day 3 would never fire later.
            make(4, 99, 98, 98),
        ];
        let spec = TomlStrategySpec::from_toml(
            r#"
name = "cross"
kind = "rules"
order_qty = "10"
entry = ["close > highest(2)"]
exit = ["close crosses below highest(2) at entry"]
"#,
        )
        .unwrap();
        for timing in [FillTiming::NextOpen, FillTiming::SameClose] {
            let mut config = cfg();
            config.fill_timing = timing;
            let result =
                run_replay(spec.clone().build().unwrap().as_mut(), &events, &config).unwrap();
            let got: Vec<(i64, Side)> = result
                .fills
                .iter()
                .map(|f| (f.ts_ns / DAY, f.side))
                .collect();
            let want = match timing {
                FillTiming::NextOpen => vec![(3, Side::Buy), (4, Side::Sell)],
                FillTiming::SameClose => vec![(2, Side::Buy), (3, Side::Sell)],
            };
            assert_eq!(got, want, "{timing:?}");
        }
    }

    #[test]
    fn manual_position_does_not_inherit_discarded_entry_snapshot() {
        use crate::ledger::PortfolioLedger;
        use stockwise_bus::{EventPriority, MonotonicSeq, SimulatedClock};
        use stockwise_types::Fill;

        let px = |v: i64| Price::try_new(Decimal::from(v)).unwrap();
        let inst: InstrumentId = "AAPL".parse().unwrap();
        let make = |day: i64, high: i64, low: i64, close: i64| {
            EventEnvelope::new(
                MonotonicSeq(day as u64),
                day * DAY,
                EventPriority::Market,
                MarketEvent::Bar(Bar {
                    instrument: inst.clone(),
                    open_ts_ns: day * DAY,
                    close_ts_ns: day * DAY + DAY / 2,
                    open: px(close),
                    high: px(high),
                    low: px(low),
                    close: px(close),
                    volume: dec!(1_000),
                }),
            )
        };
        let mut strat = TomlStrategySpec::from_toml(
            r#"
name = "level"
kind = "rules"
order_qty = "10"
entry = ["close > highest(2)"]
exit = ["close < highest(2) at entry"]
"#,
        )
        .unwrap()
        .build()
        .unwrap();
        let mut ledger = PortfolioLedger::new();
        ledger.set_cash(Money::new(dec!(100_000), Currency::USD));
        let prices = BTreeMap::new();
        let clock = SimulatedClock::new(0);

        for day in [make(0, 100, 99, 100), make(1, 100, 99, 100)] {
            let ctx = StrategyContext::new(&clock, &ledger, &prices);
            assert!(strat.on_event(&day, &ctx).is_empty());
        }

        // Signal bar emits an order whose snapshot is cancelled (as in warm-up).
        let ctx = StrategyContext::new(&clock, &ledger, &prices);
        let intents = strat.on_event(&make(2, 102, 100, 102), &ctx);
        assert_eq!(intents.len(), 1);
        let cancel = EventEnvelope::new(
            MonotonicSeq(10),
            2 * DAY + DAY / 2,
            EventPriority::Execution,
            ExecutionEvent::Cancelled {
                client_order_id: intents[0].client_order_id().to_string(),
            },
        );
        strat.on_execution(&cancel, &ctx);

        // A manual buy fills afterward without any matching strategy execution event.
        ledger
            .apply_fill(
                &Fill {
                    client_order_id: "cli-manual-1".into(),
                    venue_order_id: "v-1".into(),
                    instrument: inst.clone(),
                    side: Side::Buy,
                    fill_price: px(101),
                    fill_qty: Qty::new(dec!(5)),
                    fee: Money::new(dec!(0), Currency::USD),
                    ts_ns: 3 * DAY,
                },
                Currency::USD,
                Decimal::ONE,
            )
            .unwrap();

        // Closing below the discarded signal's level (100) must not sell the manual position.
        let ctx = StrategyContext::new(&clock, &ledger, &prices);
        assert!(strat.on_event(&make(3, 101, 98, 99), &ctx).is_empty());
    }

    #[test]
    fn strategy_fill_after_manual_position_does_not_overwrite_snapshot() {
        use crate::ledger::PortfolioLedger;
        use stockwise_bus::{EventPriority, MonotonicSeq, SimulatedClock};
        use stockwise_types::Fill;

        let px = |v: i64| Price::try_new(Decimal::from(v)).unwrap();
        let inst: InstrumentId = "AAPL".parse().unwrap();
        let make = |day: i64, high: i64, low: i64, close: i64| {
            EventEnvelope::new(
                MonotonicSeq(day as u64),
                day * DAY,
                EventPriority::Market,
                MarketEvent::Bar(Bar {
                    instrument: inst.clone(),
                    open_ts_ns: day * DAY,
                    close_ts_ns: day * DAY + DAY / 2,
                    open: px(close),
                    high: px(high),
                    low: px(low),
                    close: px(close),
                    volume: dec!(1_000),
                }),
            )
        };
        let mut strat = TomlStrategySpec::from_toml(
            r#"
name = "level"
kind = "rules"
order_qty = "10"
entry = ["close > highest(2)"]
exit = ["close < highest(2) at entry"]
"#,
        )
        .unwrap()
        .build()
        .unwrap();
        let mut ledger = PortfolioLedger::new();
        ledger.set_cash(Money::new(dec!(100_000), Currency::USD));
        let prices = BTreeMap::new();
        let clock = SimulatedClock::new(0);

        for day in [make(0, 100, 99, 100), make(1, 100, 99, 100)] {
            let ctx = StrategyContext::new(&clock, &ledger, &prices);
            assert!(strat.on_event(&day, &ctx).is_empty());
        }

        // Strategy emits a buy order that rests open.
        let ctx = StrategyContext::new(&clock, &ledger, &prices);
        let intents = strat.on_event(&make(2, 102, 100, 102), &ctx);
        let order_id = intents[0].client_order_id().to_string();

        // A manual buy opens 5 shares first, then the strategy order fills 10 more shares (15 != 10).
        let manual = Fill {
            client_order_id: "cli-manual-1".into(),
            venue_order_id: "v-1".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            fill_price: px(101),
            fill_qty: Qty::new(dec!(5)),
            fee: Money::new(dec!(0), Currency::USD),
            ts_ns: 3 * DAY,
        };
        let strat_fill = Fill {
            client_order_id: order_id,
            venue_order_id: "v-2".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            fill_price: px(101),
            fill_qty: Qty::new(dec!(10)),
            fee: Money::new(dec!(0), Currency::USD),
            ts_ns: 3 * DAY + 1,
        };
        ledger
            .apply_fill(&manual, Currency::USD, Decimal::ONE)
            .unwrap();
        ledger
            .apply_fill(&strat_fill, Currency::USD, Decimal::ONE)
            .unwrap();
        let ctx = StrategyContext::new(&clock, &ledger, &prices);
        let filled = EventEnvelope::new(
            MonotonicSeq(11),
            3 * DAY + 1,
            EventPriority::Execution,
            ExecutionEvent::Filled(strat_fill),
        );
        strat.on_execution(&filled, &ctx);

        // Because the manual fill opened the position, `at entry` remains unknown.
        assert!(strat.on_event(&make(3, 101, 98, 99), &ctx).is_empty());
    }

    #[test]
    fn entry_snapshot_and_cross_gap_survive_save_and_restore() {
        use crate::ledger::PortfolioLedger;
        use stockwise_bus::{EventPriority, MonotonicSeq, SimulatedClock};
        use stockwise_types::Fill;

        let px = |v: i64| Price::try_new(Decimal::from(v)).unwrap();
        let inst: InstrumentId = "AAPL".parse().unwrap();
        let make = |day: i64, high: i64, low: i64, close: i64| {
            EventEnvelope::new(
                MonotonicSeq(day as u64),
                day * DAY,
                EventPriority::Market,
                MarketEvent::Bar(Bar {
                    instrument: inst.clone(),
                    open_ts_ns: day * DAY,
                    close_ts_ns: day * DAY + DAY / 2,
                    open: px(close),
                    high: px(high),
                    low: px(low),
                    close: px(close),
                    volume: dec!(1_000),
                }),
            )
        };
        let build = || {
            TomlStrategySpec::from_toml(
                r#"
name = "level"
kind = "rules"
order_qty = "10"
entry = ["close > highest(2)"]
exit = ["close crosses below highest(2) at entry"]
"#,
            )
            .unwrap()
            .build()
            .unwrap()
        };
        let mut ledger = PortfolioLedger::new();
        ledger.set_cash(Money::new(dec!(100_000), Currency::USD));
        let prices = BTreeMap::new();
        let clock = SimulatedClock::new(0);

        let mut first = build();
        for day in [make(0, 100, 99, 100), make(1, 100, 99, 100)] {
            let ctx = StrategyContext::new(&clock, &ledger, &prices);
            assert!(first.on_event(&day, &ctx).is_empty());
        }
        let ctx = StrategyContext::new(&clock, &ledger, &prices);
        let intents = first.on_event(&make(2, 102, 100, 102), &ctx);
        let order_id = intents[0].client_order_id().to_string();
        let saved = first.save().expect("pending entry snapshot must be saved");

        // Fresh restarted strategy warms up without fills, then restores saved state.
        let mut second = build();
        for day in [
            make(0, 100, 99, 100),
            make(1, 100, 99, 100),
            make(2, 102, 100, 102),
        ] {
            let ctx = StrategyContext::new(&clock, &ledger, &prices);
            let _ = second.on_event(&day, &ctx);
        }
        second.restore(&saved).unwrap();

        // Pending order fills after restart -> activates snapshot and cross gap -> day 3 sells.
        let fill = Fill {
            client_order_id: order_id,
            venue_order_id: "v-1".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            fill_price: px(102),
            fill_qty: Qty::new(dec!(10)),
            fee: Money::new(dec!(0), Currency::USD),
            ts_ns: 3 * DAY,
        };
        ledger
            .apply_fill(&fill, Currency::USD, Decimal::ONE)
            .unwrap();
        let ctx = StrategyContext::new(&clock, &ledger, &prices);
        second.on_execution(
            &EventEnvelope::new(
                MonotonicSeq(10),
                3 * DAY,
                EventPriority::Execution,
                ExecutionEvent::Filled(fill),
            ),
            &ctx,
        );
        let exits = second.on_event(&make(3, 101, 98, 99), &ctx);
        assert_eq!(exits.len(), 1);
        assert!(matches!(
            exits[0],
            OrderIntent::Submit {
                side: Side::Sell,
                ..
            }
        ));
    }

    #[test]
    fn two_partial_fills_delivered_together_activate_entry_snapshot() {
        use crate::ledger::PortfolioLedger;
        use stockwise_bus::{EventPriority, MonotonicSeq, SimulatedClock};
        use stockwise_types::Fill;

        let px = |v: i64| Price::try_new(Decimal::from(v)).unwrap();
        let inst: InstrumentId = "AAPL".parse().unwrap();
        let make = |day: i64, high: i64, low: i64, close: i64| {
            EventEnvelope::new(
                MonotonicSeq(day as u64),
                day * DAY,
                EventPriority::Market,
                MarketEvent::Bar(Bar {
                    instrument: inst.clone(),
                    open_ts_ns: day * DAY,
                    close_ts_ns: day * DAY + DAY / 2,
                    open: px(close),
                    high: px(high),
                    low: px(low),
                    close: px(close),
                    volume: dec!(1_000),
                }),
            )
        };
        let mut strat = TomlStrategySpec::from_toml(
            r#"
name = "level"
kind = "rules"
order_qty = "10"
entry = ["close > highest(2)"]
exit = ["close < highest(2) at entry"]
"#,
        )
        .unwrap()
        .build()
        .unwrap();
        let mut ledger = PortfolioLedger::new();
        ledger.set_cash(Money::new(dec!(100_000), Currency::USD));
        let prices = BTreeMap::new();
        let clock = SimulatedClock::new(0);

        for day in [make(0, 100, 99, 100), make(1, 100, 99, 100)] {
            let ctx = StrategyContext::new(&clock, &ledger, &prices);
            assert!(strat.on_event(&day, &ctx).is_empty());
        }

        // Strategy emits a buy order for 10 shares that fills in two 5-share parts before delivery.
        let ctx = StrategyContext::new(&clock, &ledger, &prices);
        let intents = strat.on_event(&make(2, 102, 100, 102), &ctx);
        let order_id = intents[0].client_order_id().to_string();
        let part1_ledger = Fill {
            client_order_id: format!("run-123-{order_id}"),
            venue_order_id: "paper-7".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            fill_price: px(101),
            fill_qty: Qty::new(dec!(5)),
            fee: Money::new(dec!(0), Currency::USD),
            ts_ns: 3 * DAY,
        };
        let part2_ledger = Fill {
            client_order_id: format!("run-123-{order_id}"),
            venue_order_id: "paper-7".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            fill_price: px(102),
            fill_qty: Qty::new(dec!(5)),
            fee: Money::new(dec!(0), Currency::USD),
            ts_ns: 4 * DAY,
        };
        ledger
            .apply_fill(&part1_ledger, Currency::USD, Decimal::ONE)
            .unwrap();
        ledger
            .apply_fill(&part2_ledger, Currency::USD, Decimal::ONE)
            .unwrap();

        let part1 = Fill {
            client_order_id: order_id.clone(),
            ..part1_ledger
        };
        let part2 = Fill {
            client_order_id: order_id,
            ..part2_ledger
        };

        // Both fills are delivered together while the ledger already holds all 10 shares,
        // and with `run-<ts>-` prefixed ids stored in the ledger.
        let ctx = StrategyContext::new(&clock, &ledger, &prices);
        strat.on_execution(
            &EventEnvelope::new(
                MonotonicSeq(10),
                4 * DAY,
                EventPriority::Execution,
                ExecutionEvent::Filled(part1),
            ),
            &ctx,
        );
        strat.on_execution(
            &EventEnvelope::new(
                MonotonicSeq(11),
                4 * DAY,
                EventPriority::Execution,
                ExecutionEvent::Filled(part2),
            ),
            &ctx,
        );

        let exits = strat.on_event(&make(4, 101, 98, 99), &ctx);
        assert_eq!(exits.len(), 1);
        assert!(matches!(
            exits[0],
            OrderIntent::Submit {
                side: Side::Sell,
                qty,
                ..
            } if qty.as_decimal() == dec!(10)
        ));
    }

    /// After a restart an old fill of another share can have the id of a new order.
    #[test]
    fn a_fill_of_another_share_with_the_same_id_leaves_the_entry_snapshot() {
        use crate::ledger::PortfolioLedger;
        use stockwise_bus::{EventPriority, MonotonicSeq, SimulatedClock};
        use stockwise_types::Fill;

        let px = |v: i64| Price::try_new(Decimal::from(v)).unwrap();
        let envelope = |day: i64, event: MarketEvent| {
            EventEnvelope::new(
                MonotonicSeq(day as u64),
                day * DAY,
                EventPriority::Market,
                event,
            )
        };
        let bar = |day: i64, high: i64, low: i64, close: i64| {
            let bar = Bar {
                instrument: "AAPL".parse().unwrap(),
                open_ts_ns: day * DAY,
                close_ts_ns: day * DAY + DAY / 2,
                open: px(close),
                high: px(high),
                low: px(low),
                close: px(close),
                volume: dec!(1_000),
            };
            envelope(day, MarketEvent::Bar(bar))
        };
        let mut strat = TomlStrategySpec::from_toml(
            r#"
name = "level"
kind = "rules"
order_qty = "10"
entry = ["close > highest(2)"]
exit = ["close < highest(2) at entry"]
"#,
        )
        .unwrap()
        .build()
        .unwrap();
        let mut ledger = PortfolioLedger::new();
        ledger.set_cash(Money::new(dec!(100_000), Currency::USD));
        let prices = BTreeMap::new();
        let clock = SimulatedClock::new(0);
        let mut intents = Vec::new();
        for event in [
            bar(0, 100, 99, 100),
            bar(1, 100, 99, 100),
            bar(2, 102, 100, 102),
        ] {
            let ctx = StrategyContext::new(&clock, &ledger, &prices);
            intents.extend(strat.on_event(&event, &ctx));
        }
        assert_eq!(intents.len(), 1);

        for symbol in ["MSFT", "AAPL"] {
            let fill = Fill {
                client_order_id: intents[0].client_order_id().into(),
                venue_order_id: "v".into(),
                instrument: symbol.parse().unwrap(),
                side: Side::Buy,
                fill_price: px(101),
                fill_qty: Qty::new(dec!(10)),
                fee: Money::new(dec!(0), Currency::USD),
                ts_ns: 3 * DAY,
            };
            ledger
                .apply_fill(&fill, Currency::USD, Decimal::ONE)
                .unwrap();
            let ctx = StrategyContext::new(&clock, &ledger, &prices);
            let filled = EventEnvelope::new(
                MonotonicSeq(10),
                3 * DAY,
                EventPriority::Execution,
                ExecutionEvent::Filled(fill),
            );
            strat.on_execution(&filled, &ctx);
        }

        let ctx = StrategyContext::new(&clock, &ledger, &prices);
        assert_eq!(strat.on_event(&bar(3, 101, 98, 99), &ctx).len(), 1);
    }

    #[test]
    fn manual_close_and_reopen_between_bars_clears_entry_level() {
        use crate::ledger::PortfolioLedger;
        use stockwise_bus::{EventPriority, MonotonicSeq, SimulatedClock};
        use stockwise_types::Fill;

        let px = |v: i64| Price::try_new(Decimal::from(v)).unwrap();
        let inst: InstrumentId = "AAPL".parse().unwrap();
        let make = |day: i64, high: i64, low: i64, close: i64| {
            EventEnvelope::new(
                MonotonicSeq(day as u64),
                day * DAY,
                EventPriority::Market,
                MarketEvent::Bar(Bar {
                    instrument: inst.clone(),
                    open_ts_ns: day * DAY,
                    close_ts_ns: day * DAY + DAY / 2,
                    open: px(close),
                    high: px(high),
                    low: px(low),
                    close: px(close),
                    volume: dec!(1_000),
                }),
            )
        };
        let build = || {
            TomlStrategySpec::from_toml(
                r#"
name = "level"
kind = "rules"
order_qty = "10"
entry = ["close > highest(2)"]
exit = ["close < highest(2) at entry"]
"#,
            )
            .unwrap()
            .build()
            .unwrap()
        };
        let mut ledger = PortfolioLedger::new();
        ledger.set_cash(Money::new(dec!(100_000), Currency::USD));
        let prices = BTreeMap::new();
        let clock = SimulatedClock::new(0);

        let mut strat = build();
        for day in [make(0, 100, 99, 100), make(1, 100, 99, 100)] {
            let ctx = StrategyContext::new(&clock, &ledger, &prices);
            assert!(strat.on_event(&day, &ctx).is_empty());
        }
        let ctx = StrategyContext::new(&clock, &ledger, &prices);
        let intents = strat.on_event(&make(2, 102, 100, 102), &ctx);
        assert_eq!(intents.len(), 1);
        let strat_fill = Fill {
            client_order_id: intents[0].client_order_id().into(),
            venue_order_id: "paper-1".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            fill_price: px(102),
            fill_qty: Qty::new(dec!(10)),
            fee: Money::new(dec!(0), Currency::USD),
            ts_ns: 2 * DAY + DAY / 2,
        };
        ledger
            .apply_fill(&strat_fill, Currency::USD, Decimal::ONE)
            .unwrap();
        let ctx = StrategyContext::new(&clock, &ledger, &prices);
        strat.on_execution(
            &EventEnvelope::new(
                MonotonicSeq(10),
                2 * DAY + DAY / 2,
                EventPriority::Execution,
                ExecutionEvent::Filled(strat_fill),
            ),
            &ctx,
        );
        let saved = strat.save().expect("active entry state must be saved");

        // Control: restoring without a manual close/reopen keeps the entry level and exits at 99.
        let empty_ledger = PortfolioLedger::new();
        let mut unchanged = build();
        for day in [
            make(0, 100, 99, 100),
            make(1, 100, 99, 100),
            make(2, 102, 100, 102),
        ] {
            let ctx = StrategyContext::new(&clock, &empty_ledger, &prices);
            let _ = unchanged.on_event(&day, &ctx);
        }
        unchanged.restore(&saved).unwrap();
        let ctx = StrategyContext::new(&clock, &ledger, &prices);
        assert_eq!(unchanged.on_event(&make(3, 101, 98, 99), &ctx).len(), 1);

        // User sells the whole position manually and buys again manually between bars.
        // No bar observes the account flat and neither manual fill is delivered to on_execution.
        let manual_sell = Fill {
            client_order_id: "cli-manual-sell".into(),
            venue_order_id: "paper-2".into(),
            instrument: inst.clone(),
            side: Side::Sell,
            fill_price: px(101),
            fill_qty: Qty::new(dec!(10)),
            fee: Money::new(dec!(0), Currency::USD),
            ts_ns: 2 * DAY + DAY / 2 + 1,
        };
        let manual_buy = Fill {
            client_order_id: "cli-manual-buy".into(),
            venue_order_id: "paper-3".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            fill_price: px(101),
            fill_qty: Qty::new(dec!(10)),
            fee: Money::new(dec!(0), Currency::USD),
            ts_ns: 2 * DAY + DAY / 2 + 2,
        };
        ledger
            .apply_fill(&manual_sell, Currency::USD, Decimal::ONE)
            .unwrap();
        ledger
            .apply_fill(&manual_buy, Currency::USD, Decimal::ONE)
            .unwrap();
        let ctx = StrategyContext::new(&clock, &ledger, &prices);

        // Live instance clears the stale entry level on the next bar.
        assert!(strat.on_event(&make(3, 101, 98, 99), &ctx).is_empty());

        // Restarted instance restored from before the manual round-trip also clears it.
        let mut restarted = build();
        for day in [
            make(0, 100, 99, 100),
            make(1, 100, 99, 100),
            make(2, 102, 100, 102),
        ] {
            let empty = StrategyContext::new(&clock, &empty_ledger, &prices);
            let _ = restarted.on_event(&day, &empty);
        }
        restarted.restore(&saved).unwrap();
        assert!(restarted.on_event(&make(3, 101, 98, 99), &ctx).is_empty());
    }

    #[test]
    fn sharpe_and_sortino_compute_rolling_risk_adjusted_returns() {
        let sharpe_ind = Indicator::new("sharpe", &[3.0]).unwrap();
        let sortino_ind = Indicator::new("sortino", &[3.0]).unwrap();
        assert_eq!(sharpe_ind.warmup(BarSize::DAY, &[]), 4);
        assert_eq!(sortino_ind.warmup(BarSize::DAY, &[]), 4);
        assert_eq!(sharpe_ind.money(), 0);
        assert_eq!(sortino_ind.money(), 0);
        assert!(Indicator::new("sharpe", &[1.0]).is_err());
        assert!(Indicator::new("sortino", &[1.0]).is_err());

        let mut sharpe = Running::new(&sharpe_ind);
        let mut sortino = Running::new(&sortino_ind);
        // Returns: +10%, -10%, +20% (after 4 closes).
        let closes = [100.0, 110.0, 99.0, 118.8];
        let mut last_s = None;
        let mut last_d = None;
        for close in closes {
            let sample = Sample {
                open_ns: 0,
                end_ns: 0,
                open: close,
                high: close,
                low: close,
                close,
                volume: Some(1.0),
            };
            last_s = sharpe.update("sharpe", &sample);
            last_d = sortino.update("sortino", &sample);
        }
        let rs = [0.1_f64, -0.1, 0.2];
        let mean = rs.iter().sum::<f64>() / 3.0;
        let std = (rs.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / 2.0).sqrt();
        let down = (rs.iter().map(|r| r.min(0.0).powi(2)).sum::<f64>() / 3.0).sqrt();
        assert!((last_s.unwrap() - mean / std).abs() < 1e-12);
        assert!((last_d.unwrap() - mean / down).abs() < 1e-12);

        // Flat prices yield None (zero volatility / downside deviation).
        let mut flat_s = Running::new(&sharpe_ind);
        let mut flat_d = Running::new(&sortino_ind);
        for _ in 0..4 {
            let sample = Sample {
                open_ns: 0,
                end_ns: 0,
                open: 50.0,
                high: 50.0,
                low: 50.0,
                close: 50.0,
                volume: Some(1.0),
            };
            assert_eq!(flat_s.update("sharpe", &sample), None);
            assert_eq!(flat_d.update("sortino", &sample), None);
        }

        // Constant non-zero compounding returns (+10% each bar) also yield None
        // despite floating-point rounding in the sample deviation.
        let mut const_s = Running::new(&sharpe_ind);
        let mut const_d = Running::new(&sortino_ind);
        for close in [100.0, 110.0, 121.0, 133.1] {
            let sample = Sample {
                open_ns: 0,
                end_ns: 0,
                open: close,
                high: close,
                low: close,
                close,
                volume: Some(1.0),
            };
            assert_eq!(const_s.update("sharpe", &sample), None);
            assert_eq!(const_d.update("sortino", &sample), None);
        }
    }

    #[test]
    fn rank_by_supports_relative_strength_vs_benchmark_and_risk_adjusted_slope() {
        let (parsed, found) = parse_rank("sharpe(63) + (return(126) - return(126) of ^NSEI)")
            .map_err(|e| e.message)
            .unwrap();
        assert_eq!(found.len(), 3);
        let text = format!("{parsed:?}");
        assert!(!text.is_empty());
    }
}
