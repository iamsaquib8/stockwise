//! Strategies written as plain conditions in a TOML file (`kind = "rules"`).
//!
//! ```text
//! condition := value compare value
//! compare   := "<" | "<=" | ">" | ">=" | "crosses above" | "crosses below"
//! value     := numbers, price fields and indicators, with + - * / and parentheses
//! ```
//!
//! A price field or an indicator is that of the traded symbol, or of another one with `of`, as in
//! `sma(200) of ^NSEI`.
//!
//! Every condition is judged when a bar has finished, on that bar and earlier ones only.
//! `highest(n)` and `lowest(n)` leave the current bar out, so a close can break them; the averages
//! include it. While an indicator warms up, its condition is false.

mod outside;

use crate::error::EngineError;
use crate::indicators::{
    AtrState, BollingerState, EmaState, MacdState, PriorExtremeState, RsiState, SmaState,
};
use crate::strategies::{event_high_low_close, market_submit, next_order_id};
use crate::strategy::{Strategy, StrategyContext};
use outside::Outside;
use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use serde::Deserialize;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::ops::Range;
use stockwise_bus::EventEnvelope;
use stockwise_types::{Bar, InstrumentId, MarketEvent, OrderIntent, Qty, Side};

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
    ("return", "(n)"),
    ("macd", "(fast, slow, signal)"),
    ("macd_signal", "(fast, slow, signal)"),
    ("macd_hist", "(fast, slow, signal)"),
    ("bb_upper", "(n[, k])"),
    ("bb_lower", "(n[, k])"),
];

fn allowed_names() -> String {
    let names: Vec<String> = NAMES.iter().map(|(n, args)| format!("{n}{args}")).collect();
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
    fn texts(&self) -> &[String] {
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
}

/// A price field or an indicator with its arguments, such as `sma(200)`.
#[derive(Debug, Clone, PartialEq)]
struct Indicator {
    name: &'static str,
    windows: Vec<usize>,
    /// Band width of `bb_upper` and `bb_lower`, when written.
    width: Option<f64>,
    /// The symbol after `of`. Without one it is the traded symbol.
    of: Option<InstrumentId>,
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
        match &self.of {
            Some(symbol) => write!(f, " of {}", short_name(symbol)),
            None => Ok(()),
        }
    }
}

impl Indicator {
    /// Check the arguments of `name`.
    fn new(name: &str, args: &[f64]) -> Result<Self, String> {
        let Some(&(name, usage)) = NAMES.iter().find(|(n, _)| *n == name) else {
            return Err(format!("unknown name `{name}`; use {}", allowed_names()));
        };
        let (windows, width) = match (usage, args) {
            ("", []) | ("(n)", [_]) | ("(n[, k])", [_]) => (args, None),
            ("(fast, slow, signal)", [_, _, _]) => (args, None),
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
        if let [fast, slow, _] = windows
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
            of: None,
        })
    }

    /// Bars until the first value.
    fn warmup(&self) -> usize {
        match (self.name, &self.windows[..]) {
            ("rsi" | "highest" | "lowest" | "return", [n]) => n + 1,
            (_, [n]) => *n,
            (_, [_, slow, signal]) => slow + signal - 1,
            _ => 1,
        }
    }

    /// Whether both are lines of one indicator, such as `macd(12, 26, 9)` and its signal.
    fn belongs_with(&self, other: &Self) -> bool {
        self.name.split('_').next() == other.name.split('_').next()
            && self.windows == other.windows
            && self.of == other.of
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
struct Sample {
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
            end_ns: event.ts_ns(),
            open: open.to_f64()?,
            high: high.to_f64()?,
            low: low.to_f64()?,
            close: close.to_f64()?,
            volume,
        })
    }
}

/// Running state behind one [`Indicator`].
enum Running {
    Field,
    Sma(SmaState),
    Ema(EmaState),
    Rsi(RsiState),
    Atr(AtrState),
    Extreme(PriorExtremeState),
    /// The last closes, and over how many bars the return is taken.
    Return(VecDeque<f64>, usize),
    Macd(MacdState),
    Bands(BollingerState),
}

impl Running {
    fn new(indicator: &Indicator) -> Self {
        match (indicator.name, &indicator.windows[..]) {
            ("sma" | "avg_volume", [n]) => Self::Sma(SmaState::new(*n)),
            ("ema", [n]) => Self::Ema(EmaState::new(*n)),
            ("rsi", [n]) => Self::Rsi(RsiState::new(*n)),
            ("atr", [n]) => Self::Atr(AtrState::new(*n)),
            ("highest", [n]) => Self::Extreme(PriorExtremeState::highest(*n)),
            ("lowest", [n]) => Self::Extreme(PriorExtremeState::lowest(*n)),
            ("return", [n]) => Self::Return(VecDeque::new(), *n),
            (_, [n]) => Self::Bands(BollingerState::new(*n, indicator.width.unwrap_or(2.0))),
            (_, [fast, slow, signal]) => Self::Macd(MacdState::new(*fast, *slow, *signal)),
            _ => Self::Field,
        }
    }

    fn update(&mut self, name: &str, bar: &Sample) -> Option<f64> {
        let input = match name {
            "open" => Some(bar.open),
            "high" | "highest" => Some(bar.high),
            "low" | "lowest" => Some(bar.low),
            "volume" | "avg_volume" => bar.volume,
            _ => Some(bar.close),
        }?;
        match self {
            Self::Field => Some(input),
            Self::Sma(s) => s.update(input),
            Self::Ema(s) => s.update(input),
            Self::Rsi(s) => s.update(input),
            Self::Atr(s) => s.update(bar.high, bar.low, bar.close),
            Self::Extreme(s) => s.update(input),
            Self::Return(closes, n) => {
                closes.push_back(input);
                if closes.len() <= *n {
                    return None;
                }
                closes.pop_front().map(|then| input / then - 1.0)
            }
            Self::Macd(s) => s.update(input).map(|m| match name {
                "macd" => m.macd,
                "macd_signal" => m.signal,
                _ => m.histogram,
            }),
            Self::Bands(s) => s.update(input).map(|b| match name {
                "bb_upper" => b.upper,
                _ => b.lower,
            }),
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

const SYMBOLS: [&str; 11] = ["<=", ">=", "<", ">", "(", ")", ",", "+", "-", "*", "/"];

fn tokens(text: &str) -> Parsed<Vec<(Range<usize>, Token)>> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(c) = text[at..].chars().next() {
        let rest = &text[at..];
        let run = |keep: fn(char) -> bool| rest.find(|c| !keep(c)).unwrap_or(rest.len());
        // Symbols can hold characters that mean something else elsewhere: BTC-USD, GC=F, 7203.T.
        let name = run(|c| !c.is_whitespace() && !"()<>,+*/".contains(c));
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
        indicator.of = self.other_symbol()?;
        let end = self.tokens[self.next - 1].0.end;
        self.indicators.push((start..end, indicator));
        Ok(Value::Indicator(self.indicators.len() - 1))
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

// ── Compiled rules ──

/// Parsed rules, ready to run. Each group holds when any of its conditions does; a list holds when
/// all of its groups do.
#[derive(Debug, Clone, Default)]
struct Rules {
    indicators: Vec<Indicator>,
    conditions: Vec<Condition>,
    entry: Vec<Range<usize>>,
    exit: Vec<Range<usize>>,
    filter: Vec<Range<usize>>,
    hold_if: Vec<Range<usize>>,
    rank: Option<Value>,
}

impl Rules {
    fn parse(text: &RuleText) -> Result<Self, EngineError> {
        let invalid = |message: String| Err(EngineError::InvalidStrategySpec(message));
        let mut rules = Self::default();
        let basket = !text.hold_if.is_empty() || text.rank_by.is_some();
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
                    rules.add(condition, found.into_iter().map(|(_, i)| i));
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
            value.renumber(&rules.share(found.into_iter().map(|(_, i)| i)));
            rules.rank = Some(value);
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

    /// Bars that the indicators need of the traded symbol, or with `outside` of the other ones.
    fn warmup(&self, outside: bool) -> usize {
        let indicators = self.indicators.iter();
        let longest = indicators
            .filter(|i| i.of.is_some() == outside)
            .map(Indicator::warmup)
            .max();
        let crosses = self
            .conditions
            .iter()
            .any(|c| matches!(c.compare, Compare::CrossAbove | Compare::CrossBelow));
        longest.unwrap_or(1) + usize::from(crosses)
    }

    /// The indicators that have a window, in the order they are written.
    fn windowed(&self) -> impl Iterator<Item = &Indicator> {
        self.indicators.iter().filter(|i| !i.windows.is_empty())
    }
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
    if *text == RuleText::default() {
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
                (a.name, &a.of) != (b.name, &b.of)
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
        });
    }
    Ok(out)
}

/// Indicators and the last side of every cross, for one instrument.
struct RuleState {
    running: Vec<Running>,
    /// `left - right` of each condition at the previous bar.
    gaps: Vec<Option<f64>>,
    /// The value to rank by at the last bar.
    rank: Option<f64>,
}

impl RuleState {
    fn new(rules: &Rules) -> Self {
        Self {
            running: rules.indicators.iter().map(Running::new).collect(),
            gaps: vec![None; rules.conditions.len()],
            rank: None,
        }
    }

    /// Whether each condition holds at `bar`. Always works through all of them, so no indicator or
    /// cross misses a bar.
    fn update(&mut self, rules: &Rules, bar: &Sample, outside: &Outside) -> Vec<bool> {
        let own = self.running.iter_mut().zip(&rules.indicators).enumerate();
        let values: Vec<Option<f64>> = own
            .map(|(i, (running, indicator))| match indicator.of {
                Some(_) => outside.at(i, bar.end_ns),
                None => running.update(indicator.name, bar),
            })
            .collect();
        self.rank = rules.rank.as_ref().and_then(|v| v.eval(&values));
        rules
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
                let Some(gap) = gap else { return false };
                match c.compare {
                    Compare::Less => gap < 0.0,
                    Compare::LessEq => gap <= 0.0,
                    Compare::Greater => gap > 0.0,
                    Compare::GreaterEq => gap >= 0.0,
                    Compare::CrossAbove => gap > 0.0 && before.is_some_and(|b| b <= 0.0),
                    Compare::CrossBelow => gap < 0.0 && before.is_some_and(|b| b >= 0.0),
                }
            })
            .collect()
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
        let longest = self.rules.indicators.iter().map(Indicator::warmup).max();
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
        let (mut state, outside) = (RuleState::new(&self.rules), Outside::default());
        let judge = |(n, bar): (usize, &Bar)| {
            let sample = Sample::of(&MarketEvent::Bar(bar.clone()))?;
            let holds = state.update(&self.rules, &sample, &outside).contains(&true);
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
        let rules = if *text == RuleText::default() {
            Rules::default()
        } else {
            Rules::parse(text)?
        };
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
        let holds = state.update(rules, &bar, &self.outside);
        *passes = rules
            .hold_if
            .iter()
            .all(|any| holds[any.clone()].contains(&true));
        true
    }

    /// Whether there is a `hold_if` to pass.
    pub(crate) fn has_conditions(&self) -> bool {
        !self.rules.hold_if.is_empty()
    }

    /// Whether `hold_if` held at the last bar. Without conditions, every symbol passes.
    pub(crate) fn passes(&self, instrument: &InstrumentId) -> bool {
        !self.has_conditions() || self.states.get(instrument).is_some_and(|(_, p)| *p)
    }

    /// `rank_by` at the last bar, unless it is still warming up.
    pub(crate) fn rank(&self, instrument: &InstrumentId) -> Option<f64> {
        self.states.get(instrument)?.0.rank
    }
}

/// Long-only strategy that buys when its entry and filter conditions hold, and sells the whole
/// position when its exit conditions hold.
///
/// Exits win: nothing is bought on a bar whose exit conditions hold. The filter only guards
/// entries.
pub struct RulesStrategy {
    name: String,
    rules: Rules,
    outside: Outside,
    order_qty: Qty,
    seq: u64,
    states: BTreeMap<InstrumentId, RuleState>,
}

impl RulesStrategy {
    pub(crate) fn new(
        name: impl Into<String>,
        text: &RuleText,
        references: &[Bar],
        order_qty: Qty,
    ) -> Result<Self, EngineError> {
        let rules = Rules::parse(text)?;
        Ok(Self {
            name: name.into(),
            outside: Outside::new(&rules, references),
            rules,
            order_qty,
            seq: 0,
            states: BTreeMap::new(),
        })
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
        let Some(bar) = Sample::of(&env.payload) else {
            return Vec::new();
        };
        let instrument = env.payload.instrument().clone();
        let holds = self
            .states
            .entry(instrument.clone())
            .or_insert_with(|| RuleState::new(&self.rules))
            .update(&self.rules, &bar, &self.outside);
        let all = |list: &[Range<usize>]| list.iter().all(|any| holds[any.clone()].contains(&true));

        let held = ctx
            .ledger
            .position(&instrument)
            .map_or(Decimal::ZERO, |p| p.net_qty());
        let exit = all(&self.rules.exit);
        let (side, qty) = if held > Decimal::ZERO && exit {
            (Side::Sell, Qty::new(held))
        } else if held.is_zero() && !exit && all(&self.rules.entry) && all(&self.rules.filter) {
            (Side::Buy, self.order_qty)
        } else {
            return Vec::new();
        };
        let id = next_order_id(&self.name, &mut self.seq);
        vec![market_submit(id, instrument, side, qty)]
    }

    fn on_reference(&mut self, bar: &Bar) {
        self.outside.push(bar);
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
    use stockwise_types::{Currency, Money, Price, RiskLimits};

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
            message.contains("^NSEI") && message.contains("backtest"),
            "{message}"
        );
        let alert = Watched::new("close of ^NSEI > 1").unwrap_err().to_string();
        assert!(alert.contains("another symbol"), "{alert}");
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
        assert!(error(&format!("{lists}side = 'short'")).contains("long only"));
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
}
