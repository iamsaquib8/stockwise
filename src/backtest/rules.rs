//! Strategy rules: the TOML strategy format behind `backtest -s` and the
//! intraday bot's `--strategy` signal.
//!
//! ```toml
//! name = "rsi"
//! description = "Buy oversold, sell overbought"
//! entry = "rsi($period) < $oversold"
//! exit = "rsi($period) > $overbought"
//! stop_loss_pct = 8          # optional
//! take_profit_pct = 15       # optional
//! trailing_stop_pct = 10     # optional, also trailing_atr_mult
//!
//! [position]                 # optional: side, sizing, fractional, borrow
//! sizing = "fixed-fraction"
//! fraction_pct = 50
//!
//! [cash]                     # optional: interest on idle cash
//! yield_pct = 6.5
//!
//! [tax]                      # optional: tax on realised gains
//! country = "in"
//!
//! [[regime]]                 # optional: enter only while this holds
//! symbol = "^NSEI"           # another symbol's bars; omit for the traded one
//! condition = "close > sma(200)"
//!
//! [params]                   # defaults, referenced as $name
//! period = 14
//! oversold = 30
//! overbought = 70
//!
//! [grid]                     # values `backtest walkforward` tries
//! oversold = [25, 30, 35]
//! ```
//!
//! `entry` and `exit` are a condition or a list of conditions that must all
//! hold. A condition compares two values with `<`, `<=`, `>`, `>=`,
//! `crosses_above` or `crosses_below`, and combines with `and`, `or`, `not`
//! and parentheses. Values are numbers, `$params`, price fields, the
//! indicators of `technical.rs`, and `+ - * /` between them. The six
//! built-in strategies are bundled from `examples/strategies/`.
//!
//! A WASM plugin (`-s wasm:PATH`, see [`super::plugin`]) is a strategy too:
//! it declares its parameters and grid, and computes the signals itself.

use super::engine::{Direction, Execution, Sizing, TaxDrag};
use super::indicators::{self, Series};
use super::plugin::{self, Plugin};
use super::{Bars, day};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

mod expr;

use expr::{ArithOp, BoolExpr, CmpOp, Expr, parse_condition};

/// Most parameter combinations a `[grid]` may expand to.
pub const MAX_GRID: usize = 500;

/// Built-in strategies: canonical name, aliases, definition.
const BUILTINS: &[(&str, &[&str], &str)] = &[
    (
        "rsi",
        &[],
        include_str!("../../examples/strategies/rsi.toml"),
    ),
    (
        "macd",
        &[],
        include_str!("../../examples/strategies/macd.toml"),
    ),
    (
        "sma",
        &["sma_crossover"],
        include_str!("../../examples/strategies/sma.toml"),
    ),
    (
        "bb",
        &["bollinger"],
        include_str!("../../examples/strategies/bb.toml"),
    ),
    (
        "vwap",
        &[],
        include_str!("../../examples/strategies/vwap.toml"),
    ),
    (
        "mr",
        &["mean_reversion"],
        include_str!("../../examples/strategies/mr.toml"),
    ),
];

/// Indicators a condition can use, with their arguments.
const INDICATORS: &[(&str, &str)] = &[
    ("close", ""),
    ("open", ""),
    ("high", ""),
    ("low", ""),
    ("volume", ""),
    ("sma", "(period)"),
    ("ema", "(period)"),
    ("rsi", "(period)"),
    ("atr", "(period)"),
    ("macd", "[(fast, slow, signal)]"),
    ("macd_signal", "[(fast, slow, signal)]"),
    ("macd_hist", "[(fast, slow, signal)]"),
    ("bb_upper", "(period[, k])"),
    ("bb_middle", "(period)"),
    ("bb_lower", "(period[, k])"),
    ("vwap", ""),
    ("highest", "(period)"),
    ("lowest", "(period)"),
];

/// Comma-separated indicator list for error messages and docs.
pub fn indicator_help() -> String {
    INDICATORS
        .iter()
        .map(|(n, a)| format!("{n}{a}"))
        .collect::<Vec<_>>()
        .join(", ")
}

// ── File format ──

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StrategyFile {
    name: Option<String>,
    description: Option<String>,
    entry: Conditions,
    exit: Option<Conditions>,
    stop_loss_pct: Option<f64>,
    take_profit_pct: Option<f64>,
    trailing_stop_pct: Option<f64>,
    trailing_atr_mult: Option<f64>,
    atr_period: Option<usize>,
    #[serde(default)]
    params: BTreeMap<String, f64>,
    #[serde(default)]
    grid: BTreeMap<String, Vec<f64>>,
    position: Option<PositionFile>,
    cash: Option<CashFile>,
    tax: Option<TaxFile>,
    /// `[regime]` (one table) or `[[regime]]` (several, all must hold).
    regime: Option<toml::Value>,
}

/// `[position]`: direction and sizing.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PositionFile {
    side: Option<String>,
    sizing: Option<String>,
    fraction_pct: Option<f64>,
    risk_pct: Option<f64>,
    atr_mult: Option<f64>,
    fractional: Option<bool>,
    borrow_rate_pct: Option<f64>,
}

/// `[cash]`: interest on idle cash.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CashFile {
    yield_pct: f64,
}

/// `[tax]`: a country's rates, or explicit ones.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaxFile {
    country: Option<String>,
    short_term_pct: Option<f64>,
    long_term_pct: Option<f64>,
    long_term_days: Option<u32>,
}

/// The `[position]`, `[cash]` and `[tax]` tables and the trailing-stop
/// fields as engine settings. Everything left out keeps its default.
fn execution(source: &str, f: &StrategyFile) -> Result<Execution> {
    let mut x = Execution::default();
    let pct = |name: &str, v: f64, max: f64| -> Result<f64> {
        if !(v > 0.0 && v <= max && v.is_finite()) {
            bail!("{source}: `{name}` must be above 0 and at most {max}, got {v}");
        }
        Ok(v)
    };
    if let Some(t) = f.trailing_stop_pct {
        if !(t > 0.0 && t < 100.0) {
            bail!("{source}: `trailing_stop_pct` must be between 0 and 100, got {t}");
        }
        x.trailing_stop_pct = Some(t);
    }
    if let Some(m) = f.trailing_atr_mult {
        x.trailing_atr_mult = Some(pct("trailing_atr_mult", m, 100.0)?);
    }
    if let Some(p) = f.atr_period {
        if !(1..=1_000).contains(&p) {
            bail!("{source}: `atr_period` must be between 1 and 1000, got {p}");
        }
        x.atr_period = p;
    }

    let none = PositionFile::default();
    let p = f.position.as_ref().unwrap_or(&none);
    x.direction = match p.side.as_deref().map(str::to_ascii_lowercase).as_deref() {
        None | Some("long") => Direction::Long,
        Some("short") => Direction::Short,
        Some(o) => bail!("{source}: [position] side `{o}`: use \"long\" or \"short\""),
    };
    let sizing = p.sizing.as_deref().map(str::to_ascii_lowercase);
    x.sizing = match sizing.as_deref() {
        None | Some("all-in") => Sizing::AllIn,
        Some("fixed-fraction") => {
            let Some(f) = p.fraction_pct else {
                bail!("{source}: [position] sizing = \"fixed-fraction\" needs `fraction_pct`");
            };
            Sizing::FixedFraction {
                fraction_pct: pct("fraction_pct", f, 100.0)?,
            }
        }
        Some("atr-risk") => {
            let Some(r) = p.risk_pct else {
                bail!("{source}: [position] sizing = \"atr-risk\" needs `risk_pct`");
            };
            Sizing::AtrRisk {
                risk_pct: pct("risk_pct", r, 100.0)?,
                atr_mult: pct("atr_mult", p.atr_mult.unwrap_or(2.0), 100.0)?,
            }
        }
        Some(o) => bail!(
            "{source}: [position] sizing `{o}`: use \"all-in\", \"fixed-fraction\" or \"atr-risk\""
        ),
    };
    let mode = sizing.as_deref().unwrap_or("all-in");
    if p.fraction_pct.is_some() && mode != "fixed-fraction" {
        bail!("{source}: [position] `fraction_pct` needs sizing = \"fixed-fraction\"");
    }
    if (p.risk_pct.is_some() || p.atr_mult.is_some()) && mode != "atr-risk" {
        bail!("{source}: [position] `risk_pct` and `atr_mult` need sizing = \"atr-risk\"");
    }
    x.fractional = p.fractional.unwrap_or(false);
    if let Some(b) = p.borrow_rate_pct {
        if !(0.0..=100.0).contains(&b) {
            bail!("{source}: [position] `borrow_rate_pct` must be between 0 and 100, got {b}");
        }
        if !x.is_short() {
            bail!("{source}: [position] `borrow_rate_pct` needs side = \"short\"");
        }
        x.borrow_rate_pct = b;
    }

    if let Some(c) = &f.cash {
        let y = c.yield_pct;
        if !(0.0..100.0).contains(&y) {
            bail!("{source}: [cash] `yield_pct` must be between 0 and 100, got {y}");
        }
        x.cash_yield_pct = y;
    }

    if let Some(t) = &f.tax {
        let country = match t.country.as_deref() {
            None => None,
            Some(c) => Some(crate::tax::Country::parse(c).ok_or_else(|| {
                anyhow!("{source}: [tax] country `{c}`: use \"in\", \"us\" or \"uk\"")
            })?),
        };
        let st = t.short_term_pct.or(country.map(|c| c.st_rate()));
        let lt = t.long_term_pct.or(country.map(|c| c.lt_rate()));
        let (Some(st), Some(lt)) = (st, lt) else {
            bail!("{source}: [tax] needs `country`, or both `short_term_pct` and `long_term_pct`");
        };
        for (name, v) in [("short_term_pct", st), ("long_term_pct", lt)] {
            if !(0.0..=100.0).contains(&v) {
                bail!("{source}: [tax] `{name}` must be between 0 and 100, got {v}");
            }
        }
        // A year of months is 365 days; no holding period (UK) means every
        // gain is long-term, which is taxed at the same rate there.
        let days = t.long_term_days.unwrap_or_else(|| {
            country
                .map(|c| c.long_term_months().map_or(0, |m| (m * 365).div_ceil(12)))
                .unwrap_or(365)
        });
        x.tax = Some(TaxDrag {
            short_term_pct: st,
            long_term_pct: lt,
            long_term_days: days,
        });
    }
    Ok(x)
}

/// One `[regime]` table.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RegimeFile {
    symbol: Option<String>,
    timeframe: Option<String>,
    condition: String,
}

/// `[regime]` or `[[regime]]` as filters.
fn regime_filters(source: &str, v: Option<toml::Value>) -> Result<Vec<RegimeFilter>> {
    let tables = match v {
        None => return Ok(Vec::new()),
        Some(toml::Value::Array(a)) => a,
        Some(t @ toml::Value::Table(_)) => vec![t],
        Some(_) => bail!("{source}: `regime` must be a [regime] table or [[regime]] tables"),
    };
    tables
        .into_iter()
        .map(|t| {
            let f = RegimeFile::deserialize(t).map_err(|e| anyhow!("{source}: [regime] {e}"))?;
            RegimeFilter::new(f.symbol.as_deref(), f.timeframe.as_deref(), &f.condition)
                .map_err(|e| anyhow!("{source}: [regime] {e:#}"))
        })
        .collect()
}

/// The bars a regime condition is evaluated on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Timeframe {
    /// Daily bars. A day sees the regime bar of the same date, or the last
    /// one before it.
    Daily,
    /// Weekly bars (Monday to Sunday) built from the daily ones. A day sees
    /// the last week that ended before its own week began, never the week
    /// in progress.
    Weekly,
}

/// A condition that must hold at a bar's close for its entry signal to
/// count (`[regime]` in a strategy file, or `--regime`). It reads another
/// symbol's daily bars (a benchmark index, India VIX) or the traded
/// symbol's own, daily or weekly. Exits are never blocked.
#[derive(Debug, Clone, Serialize)]
pub struct RegimeFilter {
    /// Whose bars the condition reads; `None` for the traded symbol.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    pub timeframe: Timeframe,
    pub condition: String,
    #[serde(skip)]
    ast: BoolExpr,
}

impl RegimeFilter {
    pub fn new(
        symbol: Option<&str>,
        timeframe: Option<&str>,
        condition: &str,
    ) -> Result<RegimeFilter> {
        let symbol = match symbol.map(str::trim) {
            None => None,
            Some("") => bail!("`symbol` is empty; leave it out to read the traded symbol"),
            Some(s) if s.chars().any(char::is_whitespace) => {
                bail!("`symbol` `{s}` contains a space")
            }
            Some(s) => Some(s.to_string()),
        };
        let timeframe = match timeframe.map(|t| t.trim().to_ascii_lowercase()).as_deref() {
            None | Some("daily" | "1d") => Timeframe::Daily,
            Some("weekly" | "1wk") => Timeframe::Weekly,
            Some(o) => bail!("timeframe `{o}`: use \"daily\" or \"weekly\""),
        };
        let condition = condition.trim();
        let ast =
            parse_condition(condition).with_context(|| format!("condition \"{condition}\""))?;
        Ok(RegimeFilter {
            symbol,
            timeframe,
            condition: condition.to_string(),
            ast,
        })
    }

    /// `--regime`: `CONDITION` (the traded symbol, daily), or
    /// `[SYMBOL] [daily|weekly]: CONDITION`, e.g. `^NSEI: close > sma(200)`
    /// or `weekly: close > sma(10)`.
    pub fn parse_cli(s: &str) -> Result<RegimeFilter, String> {
        let usage = || {
            format!(
                "`{s}`: use [SYMBOL] [weekly]: CONDITION, e.g. \"^NSEI: close > sma(200)\" or \
                 \"weekly: close > sma(10)\""
            )
        };
        let (head, condition) = s.split_once(':').unwrap_or(("", s));
        let (mut symbol, mut timeframe) = (None, None);
        for tok in head.split_whitespace() {
            match tok.to_ascii_lowercase().as_str() {
                "daily" | "1d" | "weekly" | "1wk" if timeframe.is_none() => timeframe = Some(tok),
                _ if symbol.is_none() => symbol = Some(tok),
                _ => return Err(usage()),
            }
        }
        if condition.trim().is_empty() {
            return Err(usage());
        }
        RegimeFilter::new(symbol, timeframe, condition).map_err(|e| format!("`{s}`: {e:#}"))
    }

    /// `^NSEI: close > sma(200)`, `weekly: close > sma(10)`.
    pub fn describe(&self) -> String {
        let mut head: Vec<&str> = self.symbol.iter().map(String::as_str).collect();
        if self.timeframe == Timeframe::Weekly {
            head.push("weekly");
        }
        if head.is_empty() {
            self.condition.clone()
        } else {
            format!("{}: {}", head.join(" "), self.condition)
        }
    }
}

/// Week number (weeks start on Monday) of a day since the epoch.
fn week(day: i64) -> i64 {
    // 1970-01-05, day 4, was a Monday.
    (day - 4).div_euclid(7)
}

/// Weekly bars from daily ones (Monday to Sunday), with each one's week
/// number: the first open, the highest high, the lowest low, the last close
/// and the summed volume. A week's bar is dated by its first day.
pub(crate) fn weekly_bars(b: &Bars) -> (Bars, Vec<i64>) {
    let (mut w, mut keys) = (Bars::default(), Vec::new());
    for i in 0..b.len() {
        let k = week(day(b.time[i]));
        if keys.last() == Some(&k) {
            let j = w.len() - 1;
            w.high[j] = w.high[j].max(b.high[i]);
            w.low[j] = w.low[j].min(b.low[i]);
            w.close[j] = b.close[i];
            w.volume[j] = w.volume[j].saturating_add(b.volume[i]);
        } else {
            w.push(
                b.time[i],
                b.open[i],
                b.high[i],
                b.low[i],
                b.close[i],
                b.volume[i],
            );
            keys.push(k);
        }
    }
    (w, keys)
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Conditions {
    One(String),
    All(Vec<String>),
}

impl Conditions {
    fn into_vec(self) -> Vec<String> {
        match self {
            Conditions::One(s) => vec![s],
            Conditions::All(v) => v,
        }
    }
}

/// A validated strategy definition, before parameters are bound.
#[derive(Debug, Clone, Serialize)]
pub struct StrategyDef {
    pub name: String,
    pub description: String,
    /// "built-in" or the file it was loaded from.
    pub source: String,
    pub entry: Vec<String>,
    pub exit: Vec<String>,
    pub stop_loss_pct: Option<f64>,
    pub take_profit_pct: Option<f64>,
    pub params: BTreeMap<String, f64>,
    pub grid: BTreeMap<String, Vec<f64>>,
    /// Sizing, direction, trailing stops, cash interest and tax; shown only
    /// when the file sets any of them.
    #[serde(skip_serializing_if = "Execution::is_default")]
    pub execution: Execution,
    /// Entry filters (`[regime]`, `--regime`): all must hold for an entry.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub regime: Vec<RegimeFilter>,
    /// Set for a WASM plugin, whose signals replace `entry` and `exit`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin: Option<Plugin>,
    /// Daily bars of the symbols the regime filters read, by symbol as
    /// written ([`StrategyDef::attach_regime_bars`]).
    #[serde(skip)]
    regime_bars: BTreeMap<String, Arc<Bars>>,
    #[serde(skip)]
    entry_ast: Vec<BoolExpr>,
    #[serde(skip)]
    exit_ast: Vec<BoolExpr>,
}

impl StrategyDef {
    /// Parse and fully validate a strategy file: syntax, parameters, the grid,
    /// and every indicator for the defaults and each grid combination.
    pub fn parse(text: &str, default_name: &str, source: &str) -> Result<StrategyDef> {
        let mut file: StrategyFile = toml::from_str(text).map_err(|e| anyhow!("{source}: {e}"))?;
        let execution = execution(source, &file)?;
        let regime = regime_filters(source, file.regime.take())?;
        let name = file
            .name
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| default_name.to_string());
        let entry = file.entry.into_vec();
        let exit = file.exit.map(Conditions::into_vec).unwrap_or_default();
        if entry.is_empty() {
            bail!("{source}: `entry` needs at least one condition");
        }
        check_stops(source, file.stop_loss_pct, file.take_profit_pct)?;

        let parse_all = |label: &str, conds: &[String]| -> Result<Vec<BoolExpr>> {
            conds
                .iter()
                .map(|c| parse_condition(c).with_context(|| format!("{source}: {label} \"{c}\"")))
                .collect()
        };
        let entry_ast = parse_all("entry", &entry)?;
        let exit_ast = parse_all("exit", &exit)?;
        if exit.is_empty()
            && file.stop_loss_pct.is_none()
            && file.take_profit_pct.is_none()
            && execution.trailing_stop_pct.is_none()
            && execution.trailing_atr_mult.is_none()
        {
            bail!(
                "{source}: add an `exit` condition, `stop_loss_pct`, `take_profit_pct` or a \
                 trailing stop — otherwise a position never closes"
            );
        }

        check_params(source, &file.params, &file.grid)?;
        let mut used = Vec::new();
        for e in entry_ast
            .iter()
            .chain(&exit_ast)
            .chain(regime.iter().map(|r| &r.ast))
        {
            e.params(&mut used);
        }
        for p in &used {
            if !file.params.contains_key(p) {
                bail!("{source}: `${p}` is used in a condition but not defined under [params]");
            }
        }

        StrategyDef {
            name,
            description: file.description.unwrap_or_default(),
            source: source.to_string(),
            entry,
            exit,
            stop_loss_pct: file.stop_loss_pct,
            take_profit_pct: file.take_profit_pct,
            params: file.params,
            grid: file.grid,
            execution,
            regime,
            plugin: None,
            regime_bars: BTreeMap::new(),
            entry_ast,
            exit_ast,
        }
        .checked()
    }

    /// A WASM plugin as a strategy, from what it declares about itself.
    /// The plugin is started with the defaults and every grid combination,
    /// so it can refuse values up front.
    pub fn from_plugin(
        meta: plugin::Meta,
        plugin: Plugin,
        default_name: &str,
        source: &str,
    ) -> Result<StrategyDef> {
        let name = meta
            .name
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| default_name.to_string());
        check_stops(source, meta.stop_loss_pct, meta.take_profit_pct)?;
        check_params(source, &meta.params, &meta.grid)?;
        StrategyDef {
            name,
            description: meta.description.unwrap_or_default(),
            source: source.to_string(),
            entry: Vec::new(),
            exit: Vec::new(),
            stop_loss_pct: meta.stop_loss_pct,
            take_profit_pct: meta.take_profit_pct,
            params: meta.params,
            grid: meta.grid,
            execution: Execution::default(),
            regime: Vec::new(),
            plugin: Some(plugin),
            regime_bars: BTreeMap::new(),
            entry_ast: Vec::new(),
            exit_ast: Vec::new(),
        }
        .checked()
    }

    /// `self`, once the defaults and each grid combination compile.
    fn checked(self) -> Result<StrategyDef> {
        self.compile()?;
        for combo in self.grid_combos() {
            self.compile_with(&combo)
                .with_context(|| format!("[grid] combination {}", format_params(&combo)))?;
        }
        Ok(self)
    }

    /// The same strategy with some default parameters replaced. A replaced
    /// parameter is also pinned in the grid, so walk-forward keeps it fixed.
    pub fn with_params(&self, overrides: &[(String, f64)]) -> Result<StrategyDef> {
        let mut def = self.clone();
        for (k, v) in overrides {
            if def.params.is_empty() {
                bail!("strategy `{}` has no parameters to set", def.name);
            }
            if !def.params.contains_key(k) {
                bail!(
                    "strategy `{}` has no parameter `{k}` (it has: {})",
                    def.name,
                    def.params.keys().cloned().collect::<Vec<_>>().join(", ")
                );
            }
            def.params.insert(k.clone(), *v);
            if let Some(values) = def.grid.get_mut(k) {
                *values = vec![*v];
            }
        }
        def.compile()?;
        Ok(def)
    }

    /// The same strategy with more entry filters (`--regime`), checked like
    /// the file's own.
    pub fn with_regime(&self, filters: &[RegimeFilter]) -> Result<StrategyDef> {
        let mut def = self.clone();
        for f in filters {
            let mut used = Vec::new();
            f.ast.params(&mut used);
            if let Some(p) = used.iter().find(|p| !def.params.contains_key(*p)) {
                bail!(
                    "--regime \"{}\": `${p}` is not a parameter of strategy `{}`",
                    f.condition,
                    def.name
                );
            }
            def.regime.push(f.clone());
        }
        def.checked()
    }

    /// Symbols the regime filters read, other than the traded one, each once.
    pub fn regime_symbols(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        for s in self.regime.iter().filter_map(|r| r.symbol.as_deref()) {
            if !out.contains(&s) {
                out.push(s);
            }
        }
        out
    }

    /// Give the regime filters that read `symbol` its daily bars. Until
    /// they are attached, computing signals fails rather than ignoring the
    /// filter.
    pub fn attach_regime_bars(&mut self, symbol: &str, bars: Bars) {
        self.regime_bars.insert(symbol.to_string(), Arc::new(bars));
    }

    /// Every parameter set in the grid (the defaults when there is no grid).
    pub fn grid_combos(&self) -> Vec<BTreeMap<String, f64>> {
        let mut combos = vec![self.params.clone()];
        for (k, values) in &self.grid {
            combos = combos
                .into_iter()
                .flat_map(|c| {
                    values.iter().map(move |v| {
                        let mut c = c.clone();
                        c.insert(k.clone(), *v);
                        c
                    })
                })
                .collect();
        }
        combos
    }

    pub fn compile(&self) -> Result<Strategy> {
        self.compile_with(&self.params)
    }

    /// Bind `params` into the conditions, or start the plugin with them.
    pub fn compile_with(&self, params: &BTreeMap<String, f64>) -> Result<Strategy> {
        let regime = self
            .regime
            .iter()
            .map(|r| {
                let mut inds = Vec::new();
                let cond = bind_cond(&r.ast, params, &mut inds)
                    .with_context(|| format!("{}: [regime] \"{}\"", self.source, r.condition))?;
                Ok(BoundRegime {
                    symbol: r.symbol.clone(),
                    timeframe: r.timeframe,
                    bars: r
                        .symbol
                        .as_ref()
                        .and_then(|s| self.regime_bars.get(s).cloned()),
                    inds,
                    cond,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        if let Some(p) = &self.plugin {
            p.check(params)?;
            return Ok(Strategy {
                name: self.name.clone(),
                params: params.clone(),
                stop_loss_pct: self.stop_loss_pct,
                take_profit_pct: self.take_profit_pct,
                execution: self.execution.clone(),
                inds: Vec::new(),
                entry: Vec::new(),
                exit: Vec::new(),
                regime,
                plugin: Some(p.clone()),
            });
        }
        let mut inds = Vec::new();
        let mut bind_all = |label: &str, src: &[String], asts: &[BoolExpr]| -> Result<Vec<Cond>> {
            src.iter()
                .zip(asts)
                .map(|(s, e)| {
                    bind_cond(e, params, &mut inds)
                        .with_context(|| format!("{}: {label} \"{s}\"", self.source))
                })
                .collect()
        };
        let entry = bind_all("entry", &self.entry, &self.entry_ast)?;
        let exit = bind_all("exit", &self.exit, &self.exit_ast)?;
        Ok(Strategy {
            name: self.name.clone(),
            params: params.clone(),
            stop_loss_pct: self.stop_loss_pct,
            take_profit_pct: self.take_profit_pct,
            execution: self.execution.clone(),
            inds,
            entry,
            exit,
            regime,
            plugin: None,
        })
    }
}

/// `stop_loss_pct` and `take_profit_pct`, when set, are sensible.
fn check_stops(source: &str, stop_loss: Option<f64>, take_profit: Option<f64>) -> Result<()> {
    if let Some(sl) = stop_loss
        && !(sl > 0.0 && sl < 100.0)
    {
        bail!("{source}: `stop_loss_pct` must be between 0 and 100, got {sl}");
    }
    if let Some(tp) = take_profit
        && !(tp > 0.0 && tp.is_finite())
    {
        bail!("{source}: `take_profit_pct` must be above 0, got {tp}");
    }
    Ok(())
}

/// Parameter names and defaults, and a grid over known parameters that
/// stays under [`MAX_GRID`] combinations.
fn check_params(
    source: &str,
    params: &BTreeMap<String, f64>,
    grid: &BTreeMap<String, Vec<f64>>,
) -> Result<()> {
    for (k, v) in params {
        if !is_identifier(k) {
            bail!("{source}: parameter name `{k}` must be letters, digits and _");
        }
        if !v.is_finite() {
            bail!("{source}: parameter `{k}` must be a number");
        }
    }
    let mut combos = 1usize;
    for (k, values) in grid {
        if !params.contains_key(k) {
            bail!("{source}: [grid] `{k}` is not a parameter — add a default under [params]");
        }
        if values.is_empty() {
            bail!("{source}: [grid] `{k}` needs at least one value");
        }
        combos = combos.saturating_mul(values.len());
    }
    if combos > MAX_GRID {
        bail!("{source}: [grid] expands to {combos} combinations; keep it under {MAX_GRID}");
    }
    Ok(())
}

/// A condition with its `$params` replaced by their values, for display:
/// `rsi($period) < $oversold` → `rsi(14) < 30`.
pub fn render(cond: &str, params: &BTreeMap<String, f64>) -> String {
    let mut out = String::new();
    let mut rest = cond;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        let tail = &rest[i + 1..];
        let end = tail
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(tail.len());
        match params.get(&tail[..end]) {
            Some(v) => out.push_str(&v.to_string()),
            None => out.push_str(&rest[i..i + 1 + end]),
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// `period=14 oversold=30`
pub fn format_params(params: &BTreeMap<String, f64>) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parse a `-P name=value` override.
pub fn parse_param_override(s: &str) -> Result<(String, f64), String> {
    let (k, v) = s
        .split_once('=')
        .ok_or_else(|| format!("`{s}` should look like name=value, e.g. oversold=25"))?;
    let v: f64 = v
        .trim()
        .parse()
        .ok()
        .filter(|v: &f64| v.is_finite())
        .ok_or_else(|| format!("`{}` is not a number", v.trim()))?;
    Ok((k.trim().to_string(), v))
}

fn is_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

// ── Loading ──

/// Where `-s NAME` looks for your own strategies: `strategies/` next to the
/// config file (`stockwise config path`), or `$STOCKWISE_HOME/strategies`
/// when STOCKWISE_HOME is set, so a scratch home stays self-contained.
pub fn strategies_dir() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("STOCKWISE_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(home).join("strategies"));
    }
    Some(crate::config::path()?.parent()?.join("strategies"))
}

/// Canonical names of the built-in strategies.
pub fn builtin_names() -> Vec<&'static str> {
    BUILTINS.iter().map(|(n, ..)| *n).collect()
}

/// Built-in strategies with their aliases.
pub fn builtins() -> Vec<(StrategyDef, &'static [&'static str])> {
    BUILTINS
        .iter()
        .map(|(name, aliases, text)| {
            let def = StrategyDef::parse(text, name, "built-in")
                .expect("bundled strategies are tested to parse");
            (def, *aliases)
        })
        .collect()
}

fn builtin(spec: &str) -> Option<(&'static str, &'static str)> {
    let spec = spec.to_ascii_lowercase();
    BUILTINS
        .iter()
        .find(|(n, aliases, _)| *n == spec || aliases.contains(&spec.as_str()))
        .map(|(n, _, text)| (*n, *text))
}

/// The bundled TOML of the built-in strategy `spec` (a name or an alias),
/// with its canonical name. A paper deployment keeps a copy of it.
pub fn builtin_source(spec: &str) -> Option<(&'static str, &'static str)> {
    builtin(spec.trim())
}

/// Resolve `-s`: a built-in name, `file:PATH`, `wasm:PATH`, a path to a
/// `.toml` or `.wasm` file, or the name of a file in [`strategies_dir`]
/// (`NAME.toml`, else `NAME.wasm`).
pub fn load(spec: &str) -> Result<StrategyDef> {
    let spec = spec.trim();
    if let Some((name, text)) = builtin(spec) {
        return StrategyDef::parse(text, name, "built-in");
    }
    if let Some(path) = spec.strip_prefix("file:") {
        return load_file(Path::new(path));
    }
    if let Some(path) = spec.strip_prefix("wasm:") {
        return load_plugin(&plugin_path(path));
    }
    if spec.ends_with(".toml")
        || spec.ends_with(".wasm")
        || spec.contains('/')
        || spec.contains('\\')
    {
        return load_file(Path::new(spec));
    }
    let dir = strategies_dir();
    if let Some(dir) = &dir {
        for ext in ["toml", "wasm"] {
            let path = dir.join(format!("{spec}.{ext}"));
            if path.is_file() {
                return load_file(&path);
            }
        }
    }
    let mut msg = format!(
        "Unknown strategy '{spec}'. Built-in: {}",
        builtin_names().join(", ")
    );
    if let Some(dir) = &dir {
        let mine: Vec<String> = user_strategy_files(dir)
            .iter()
            .filter_map(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
            .collect();
        if mine.is_empty() {
            msg.push_str(&format!(". No strategy files in {}", dir.display()));
        } else {
            msg.push_str(&format!(". Yours ({}): {}", dir.display(), mine.join(", ")));
        }
    }
    msg.push_str(". Or pass -s file:path/to/strategy.toml");
    if plugin::SUPPORTED {
        msg.push_str(" or -s wasm:path/to/plugin.wasm");
    }
    bail!(msg)
}

/// A strategy file: TOML rules, or a WASM plugin (`.wasm`, or `.wat` text).
pub fn load_file(path: &Path) -> Result<StrategyDef> {
    if is_plugin_file(path) {
        return load_plugin(path);
    }
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("Cannot read strategy file {}", path.display()))?;
    StrategyDef::parse(&text, &file_stem(path), &path.display().to_string())
}

fn load_plugin(path: &Path) -> Result<StrategyDef> {
    let (meta, plugin) = plugin::load(path)?;
    StrategyDef::from_plugin(meta, plugin, &file_stem(path), &path.display().to_string())
}

/// `wasm:NAME` is `NAME.wasm` in [`strategies_dir`] when no file `NAME`
/// exists here.
fn plugin_path(spec: &str) -> PathBuf {
    let path = PathBuf::from(spec);
    if path.exists() || path.extension().is_some() || path.components().count() != 1 {
        return path;
    }
    strategies_dir()
        .map(|d| d.join(format!("{spec}.wasm")))
        .filter(|p| p.is_file())
        .unwrap_or(path)
}

pub fn is_plugin_file(path: &Path) -> bool {
    path.extension()
        .is_some_and(|x| x.eq_ignore_ascii_case("wasm") || x.eq_ignore_ascii_case("wat"))
}

fn file_stem(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "custom".into())
}

/// `*.toml` strategy files and `*.wasm` plugins in `dir`, sorted. A missing
/// directory has none.
pub fn user_strategy_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.extension().is_some_and(|x| x == "toml" || x == "wasm") && p.is_file()
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}

/// Whether a file stem is shadowed by a built-in name or alias.
pub fn is_builtin_name(name: &str) -> bool {
    builtin(name).is_some()
}

// ── Compiled strategy ──

/// Entry and exit signals, one per bar, evaluated at the bar's close.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Signals {
    pub entry: Vec<bool>,
    pub exit: Vec<bool>,
}

impl Signals {
    pub fn slice(&self, range: std::ops::Range<usize>) -> Signals {
        Signals {
            entry: self.entry[range.clone()].to_vec(),
            exit: self.exit[range].to_vec(),
        }
    }
}

/// A strategy with its parameters bound, ready to evaluate.
#[derive(Debug, Clone)]
pub struct Strategy {
    pub name: String,
    pub params: BTreeMap<String, f64>,
    pub stop_loss_pct: Option<f64>,
    pub take_profit_pct: Option<f64>,
    pub execution: Execution,
    inds: Vec<Ind>,
    entry: Vec<Cond>,
    exit: Vec<Cond>,
    regime: Vec<BoundRegime>,
    plugin: Option<Plugin>,
}

impl Strategy {
    /// Evaluate entry and exit at every bar. A condition is false while any
    /// indicator it uses is still warming up. An entry also needs every
    /// regime filter to hold. Fails for a plugin error, or a regime filter
    /// whose symbol's bars were not attached.
    pub fn signals(&self, bars: &Bars) -> Result<Signals> {
        self.signals_counted(bars).map(|(s, _)| s)
    }

    /// [`Strategy::signals`], and how many entry signals the regime filters
    /// turned off.
    pub fn signals_counted(&self, bars: &Bars) -> Result<(Signals, usize)> {
        let mut signals = if let Some(p) = &self.plugin {
            p.signals(&self.params, bars)?
        } else {
            let data: Vec<Series> = self.inds.iter().map(|i| i.compute(bars)).collect();
            let all = |conds: &[Cond], i: usize| {
                !conds.is_empty() && conds.iter().all(|c| c.eval(i, &data) == Some(true))
            };
            let n = bars.len();
            Signals {
                entry: (0..n).map(|i| all(&self.entry, i)).collect(),
                exit: (0..n).map(|i| all(&self.exit, i)).collect(),
            }
        };
        if self.regime.is_empty() {
            return Ok((signals, 0));
        }
        let mut open = vec![true; bars.len()];
        for r in &self.regime {
            r.apply(bars, &mut open)?;
        }
        let mut blocked = 0;
        for (e, ok) in signals.entry.iter_mut().zip(open) {
            if *e && !ok {
                *e = false;
                blocked += 1;
            }
        }
        Ok((signals, blocked))
    }

    /// Bars of history the slowest indicator (or the plugin) needs before
    /// its first value, counting regime filters on the traded symbol's own
    /// bars (a week as five bars).
    pub fn lookback(&self) -> usize {
        let own = self
            .regime
            .iter()
            .filter(|r| r.symbol.is_none())
            .map(|r| {
                let n = r.inds.iter().map(Ind::lookback).max().unwrap_or(0);
                match r.timeframe {
                    Timeframe::Daily => n,
                    Timeframe::Weekly => (n + 1) * 5,
                }
            })
            .max()
            .unwrap_or(0);
        if let Some(p) = &self.plugin {
            return p.lookback().max(own);
        }
        self.inds
            .iter()
            .map(Ind::lookback)
            .max()
            .unwrap_or(0)
            .max(own)
    }
}

/// A regime filter with its parameters bound.
#[derive(Debug, Clone)]
struct BoundRegime {
    symbol: Option<String>,
    timeframe: Timeframe,
    /// The symbol's daily bars; `None` until attached, or for the traded
    /// symbol.
    bars: Option<Arc<Bars>>,
    inds: Vec<Ind>,
    cond: Cond,
}

impl BoundRegime {
    /// Clear `open[i]` for each bar of `target` at whose close the filter
    /// did not hold, or had no value yet.
    fn apply(&self, target: &Bars, open: &mut [bool]) -> Result<()> {
        let source: &Bars = match (&self.symbol, &self.bars) {
            (None, _) => target,
            (Some(_), Some(b)) => b,
            (Some(s), None) => bail!("[regime] reads {s}, but its price history was not loaded"),
        };
        let weekly = self.timeframe == Timeframe::Weekly;
        let (resampled, keys) = if weekly {
            let (w, keys) = weekly_bars(source);
            (Some(w), keys)
        } else {
            (None, source.time.iter().map(|t| day(*t)).collect())
        };
        let series = resampled.as_ref().unwrap_or(source);
        let data: Vec<Series> = self.inds.iter().map(|i| i.compute(series)).collect();
        let state: Vec<Option<bool>> = (0..series.len())
            .map(|i| self.cond.eval(i, &data))
            .collect();
        // As-of join: the last regime bar that had closed by the target
        // bar's close.
        let (mut j, mut last) = (0, None);
        for (i, t) in target.time.iter().enumerate() {
            let d = day(*t);
            let closed = |key: i64| if weekly { key < week(d) } else { key <= d };
            while j < keys.len() && closed(keys[j]) {
                last = Some(j);
                j += 1;
            }
            open[i] &= last.is_some_and(|k| state[k] == Some(true));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Ind {
    Open,
    High,
    Low,
    Close,
    Volume,
    Sma(usize),
    Ema(usize),
    Rsi(usize),
    Atr(usize),
    Macd(usize, usize, usize),
    MacdSignal(usize, usize, usize),
    MacdHist(usize, usize, usize),
    BbUpper(usize, f64),
    BbMiddle(usize),
    BbLower(usize, f64),
    Vwap,
    Highest(usize),
    Lowest(usize),
}

impl Ind {
    fn compute(&self, b: &Bars) -> Series {
        let wrap = |v: &[f64]| v.iter().map(|x| Some(*x)).collect();
        match *self {
            Ind::Open => wrap(&b.open),
            Ind::High => wrap(&b.high),
            Ind::Low => wrap(&b.low),
            Ind::Close => wrap(&b.close),
            Ind::Volume => b.volume.iter().map(|v| Some(*v as f64)).collect(),
            Ind::Sma(p) => indicators::sma(&b.close, p),
            Ind::Ema(p) => indicators::ema(&b.close, p),
            Ind::Rsi(p) => indicators::rsi(&b.close, p),
            Ind::Atr(p) => indicators::atr(&b.high, &b.low, &b.close, p),
            Ind::Macd(f, s, g) => indicators::macd(&b.close, f, s, g).0,
            Ind::MacdSignal(f, s, g) => indicators::macd(&b.close, f, s, g).1,
            Ind::MacdHist(f, s, g) => indicators::macd(&b.close, f, s, g).2,
            Ind::BbUpper(p, k) => indicators::bollinger(&b.close, p, k).0,
            Ind::BbMiddle(p) => indicators::bollinger(&b.close, p, 2.0).1,
            Ind::BbLower(p, k) => indicators::bollinger(&b.close, p, k).2,
            Ind::Vwap => indicators::vwap(&b.high, &b.low, &b.close, &b.volume),
            Ind::Highest(p) => indicators::highest(&b.high, p),
            Ind::Lowest(p) => indicators::lowest(&b.low, p),
        }
    }

    fn lookback(&self) -> usize {
        match *self {
            Ind::Sma(p) | Ind::Ema(p) | Ind::BbUpper(p, _) | Ind::BbMiddle(p) => p,
            Ind::BbLower(p, _) => p,
            Ind::Rsi(p) | Ind::Atr(p) | Ind::Highest(p) | Ind::Lowest(p) => p + 1,
            Ind::Macd(f, s, _) => f.max(s),
            Ind::MacdSignal(f, s, g) | Ind::MacdHist(f, s, g) => f.max(s) + g,
            _ => 1,
        }
    }

    fn make(name: &str, args: &[f64]) -> Result<Ind> {
        let period = |v: f64| -> Result<usize> {
            if v.fract() != 0.0 || !(1.0..=1000.0).contains(&v) {
                bail!("`{name}` period must be a whole number from 1 to 1000, got {v}");
            }
            Ok(v as usize)
        };
        let k = |v: f64| -> Result<f64> {
            if !(v > 0.0 && v <= 10.0) {
                bail!("`{name}` band width k must be between 0 and 10, got {v}");
            }
            Ok(v)
        };
        let macd = |a: &[f64]| -> Result<(usize, usize, usize)> {
            match a {
                [] => Ok((12, 26, 9)),
                [f, s, g] => Ok((period(*f)?, period(*s)?, period(*g)?)),
                _ => bail!("`{name}` takes no arguments or (fast, slow, signal)"),
            }
        };
        Ok(match (name, args) {
            ("close", []) => Ind::Close,
            ("open", []) => Ind::Open,
            ("high", []) => Ind::High,
            ("low", []) => Ind::Low,
            ("volume", []) => Ind::Volume,
            ("vwap", []) => Ind::Vwap,
            ("sma", [p]) => Ind::Sma(period(*p)?),
            ("ema", [p]) => Ind::Ema(period(*p)?),
            ("rsi", [p]) => Ind::Rsi(period(*p)?),
            ("atr", [p]) => Ind::Atr(period(*p)?),
            ("highest", [p]) => Ind::Highest(period(*p)?),
            ("lowest", [p]) => Ind::Lowest(period(*p)?),
            ("macd", a) => {
                let (f, s, g) = macd(a)?;
                Ind::Macd(f, s, g)
            }
            ("macd_signal", a) => {
                let (f, s, g) = macd(a)?;
                Ind::MacdSignal(f, s, g)
            }
            ("macd_hist", a) => {
                let (f, s, g) = macd(a)?;
                Ind::MacdHist(f, s, g)
            }
            ("bb_middle", [p]) => Ind::BbMiddle(period(*p)?),
            ("bb_upper", [p]) => Ind::BbUpper(period(*p)?, 2.0),
            ("bb_upper", [p, w]) => Ind::BbUpper(period(*p)?, k(*w)?),
            ("bb_lower", [p]) => Ind::BbLower(period(*p)?, 2.0),
            ("bb_lower", [p, w]) => Ind::BbLower(period(*p)?, k(*w)?),
            _ => match INDICATORS.iter().find(|(n, _)| *n == name) {
                Some((n, "")) => bail!("`{n}` takes no arguments"),
                Some((n, usage)) => bail!("`{n}` is used as {n}{usage}"),
                None => bail!(
                    "unknown indicator `{name}`. Available: {}",
                    indicator_help()
                ),
            },
        })
    }
}

// ── Expressions ──

/// A value with parameters bound and indicators resolved to slots.
#[derive(Debug, Clone)]
enum Value {
    Const(f64),
    Ind(usize),
    Neg(Box<Value>),
    Bin(ArithOp, Box<Value>, Box<Value>),
}

#[derive(Debug, Clone)]
enum Cond {
    Cmp(CmpOp, Value, Value),
    And(Box<Cond>, Box<Cond>),
    Or(Box<Cond>, Box<Cond>),
    Not(Box<Cond>),
}

fn arith(op: ArithOp, a: f64, b: f64) -> f64 {
    match op {
        ArithOp::Add => a + b,
        ArithOp::Sub => a - b,
        ArithOp::Mul => a * b,
        ArithOp::Div => a / b,
    }
}

fn const_eval(e: &Expr, params: &BTreeMap<String, f64>) -> Result<f64> {
    Ok(match e {
        Expr::Num(v) => *v,
        Expr::Param(p) => *params
            .get(p)
            .ok_or_else(|| anyhow!("`${p}` is not defined under [params]"))?,
        Expr::Neg(e) => -const_eval(e, params)?,
        Expr::Bin(op, a, b) => arith(*op, const_eval(a, params)?, const_eval(b, params)?),
        Expr::Call(name, _) => {
            bail!("indicator arguments must be numbers or $parameters, not `{name}`")
        }
    })
}

fn bind_value(e: &Expr, params: &BTreeMap<String, f64>, inds: &mut Vec<Ind>) -> Result<Value> {
    Ok(match e {
        Expr::Num(_) | Expr::Param(_) => Value::Const(const_eval(e, params)?),
        Expr::Neg(e) => match bind_value(e, params, inds)? {
            Value::Const(v) => Value::Const(-v),
            v => Value::Neg(Box::new(v)),
        },
        Expr::Bin(op, a, b) => match (bind_value(a, params, inds)?, bind_value(b, params, inds)?) {
            (Value::Const(x), Value::Const(y)) => Value::Const(arith(*op, x, y)),
            (x, y) => Value::Bin(*op, Box::new(x), Box::new(y)),
        },
        Expr::Call(name, args) => {
            let args = args
                .iter()
                .map(|a| const_eval(a, params))
                .collect::<Result<Vec<_>>>()?;
            let ind = Ind::make(name, &args)?;
            let slot = match inds.iter().position(|i| *i == ind) {
                Some(slot) => slot,
                None => {
                    inds.push(ind);
                    inds.len() - 1
                }
            };
            Value::Ind(slot)
        }
    })
}

fn bind_cond(e: &BoolExpr, params: &BTreeMap<String, f64>, inds: &mut Vec<Ind>) -> Result<Cond> {
    Ok(match e {
        BoolExpr::Cmp(op, a, b) => {
            let (a, b) = (bind_value(a, params, inds)?, bind_value(b, params, inds)?);
            if let (Value::Const(_), Value::Const(_)) = (&a, &b) {
                bail!("compares two constants — it is always true or always false");
            }
            Cond::Cmp(*op, a, b)
        }
        BoolExpr::And(a, b) => Cond::And(
            Box::new(bind_cond(a, params, inds)?),
            Box::new(bind_cond(b, params, inds)?),
        ),
        BoolExpr::Or(a, b) => Cond::Or(
            Box::new(bind_cond(a, params, inds)?),
            Box::new(bind_cond(b, params, inds)?),
        ),
        BoolExpr::Not(a) => Cond::Not(Box::new(bind_cond(a, params, inds)?)),
    })
}

impl Value {
    fn at(&self, i: usize, data: &[Series]) -> Option<f64> {
        let v = match self {
            Value::Const(c) => *c,
            Value::Ind(slot) => data[*slot].get(i).copied().flatten()?,
            Value::Neg(v) => -v.at(i, data)?,
            Value::Bin(op, a, b) => arith(*op, a.at(i, data)?, b.at(i, data)?),
        };
        v.is_finite().then_some(v)
    }
}

impl Cond {
    /// Three-valued: `None` while an indicator has no value yet.
    fn eval(&self, i: usize, data: &[Series]) -> Option<bool> {
        match self {
            Cond::Cmp(op, a, b) => {
                let (x, y) = (a.at(i, data)?, b.at(i, data)?);
                Some(match op {
                    CmpOp::Lt => x < y,
                    CmpOp::Le => x <= y,
                    CmpOp::Gt => x > y,
                    CmpOp::Ge => x >= y,
                    CmpOp::CrossAbove | CmpOp::CrossBelow => {
                        let j = i.checked_sub(1)?;
                        let (px, py) = (a.at(j, data)?, b.at(j, data)?);
                        if *op == CmpOp::CrossAbove {
                            x > y && px <= py
                        } else {
                            x < y && px >= py
                        }
                    }
                })
            }
            Cond::And(a, b) => match (a.eval(i, data), b.eval(i, data)) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            },
            Cond::Or(a, b) => match (a.eval(i, data), b.eval(i, data)) {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (Some(false), Some(false)) => Some(false),
                _ => None,
            },
            Cond::Not(a) => a.eval(i, data).map(|v| !v),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::backtest::engine::{Direction, Sizing, TaxDrag};

    fn def(toml: &str) -> Result<StrategyDef> {
        StrategyDef::parse(toml, "test", "test.toml")
    }

    fn err(toml: &str) -> String {
        format!("{:#}", def(toml).unwrap_err())
    }

    fn bars(closes: &[f64]) -> Bars {
        Bars::from_closes(closes)
    }

    #[test]
    fn execution_options_parse_with_defaults_left_alone() {
        let plain = def(r#"entry = "close > 1"
                           exit = "close < 1""#)
        .unwrap();
        assert!(plain.execution.is_default());

        let d = def(r#"entry = "close > 1"
                       trailing_stop_pct = 12
                       atr_period = 10
                       [position]
                       side = "short"
                       sizing = "fixed-fraction"
                       fraction_pct = 25
                       fractional = true
                       borrow_rate_pct = 3
                       [cash]
                       yield_pct = 6.5
                       [tax]
                       country = "in""#)
        .unwrap();
        let x = &d.execution;
        assert_eq!(x.direction, Direction::Short);
        assert_eq!(x.sizing, Sizing::FixedFraction { fraction_pct: 25.0 });
        assert!(x.fractional);
        assert_eq!((x.borrow_rate_pct, x.cash_yield_pct), (3.0, 6.5));
        assert_eq!((x.trailing_stop_pct, x.atr_period), (Some(12.0), 10));
        // India's rates come from the tax engine: 20% / 12.5% after a year.
        assert_eq!(
            x.tax,
            Some(TaxDrag {
                short_term_pct: 20.0,
                long_term_pct: 12.5,
                long_term_days: 365
            })
        );
        // The compiled strategy carries the same settings.
        assert_eq!(d.compile().unwrap().execution, *x);

        let d = def(r#"entry = "close > 1"
                       exit = "close < 1"
                       [position]
                       sizing = "atr-risk"
                       risk_pct = 1
                       [tax]
                       country = "us"
                       short_term_pct = 30"#)
        .unwrap();
        assert_eq!(
            d.execution.sizing,
            Sizing::AtrRisk {
                risk_pct: 1.0,
                atr_mult: 2.0
            }
        );
        let t = d.execution.tax.unwrap();
        assert_eq!((t.short_term_pct, t.long_term_pct), (30.0, 20.0));
    }

    /// The annotated example in docs/backtesting.md is a valid file.
    #[test]
    fn documented_execution_example_parses() {
        // Packaging builds (nix, the crate tarball) ship without docs/:
        // nothing to check there; the repository's CI still checks it.
        let Ok(doc) = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/backtesting.md"),
        ) else {
            return;
        };
        let section = &doc[doc
            .find("### Position sizing, shorts, cash and tax")
            .unwrap()..];
        let start = section.find("```toml\n").unwrap() + "```toml\n".len();
        let block = &section[start..start + section[start..].find("```").unwrap()];
        let d = def(&format!(
            "entry = \"close > 1\"\nexit = \"close < 1\"\n{block}"
        ))
        .unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!(d.execution.direction, Direction::Short);
        assert_eq!(d.execution.borrow_rate_pct, 3.0);
    }

    #[test]
    fn execution_options_are_validated() {
        let base = "entry = \"close > 1\"\nexit = \"close < 1\"\n";
        let e = |rest: &str| err(&format!("{base}{rest}"));
        assert!(e("[position]\nside = \"sideways\"").contains("\"long\" or \"short\""));
        assert!(e("[position]\nsizing = \"kelly\"").contains("sizing `kelly`"));
        assert!(e("[position]\nsizing = \"fixed-fraction\"").contains("needs `fraction_pct`"));
        assert!(e("[position]\nfraction_pct = 10").contains("needs sizing"));
        assert!(e("[position]\nborrow_rate_pct = 2").contains("needs side = \"short\""));
        assert!(
            e("[position]\nsizing = \"fixed-fraction\"\nfraction_pct = 150")
                .contains("at most 100")
        );
        assert!(e("[position]\nsize = 1").contains("unknown field `size`"));
        assert!(e("trailing_stop_pct = 100").contains("between 0 and 100"));
        assert!(e("[cash]\nyield_pct = -1").contains("between 0 and 100"));
        assert!(e("[tax]\nshort_term_pct = 20").contains("needs `country`"));
        assert!(e("[tax]\ncountry = \"fr\"").contains("country `fr`"));
        // A trailing stop is an exit on its own.
        assert!(def("entry = \"close > 1\"\ntrailing_stop_pct = 5").is_ok());
    }

    #[test]
    fn every_bundled_strategy_parses() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/strategies");
        let files = user_strategy_files(&dir);
        assert!(files.len() >= BUILTINS.len());
        for f in files {
            let d = load_file(&f).unwrap_or_else(|e| panic!("{}: {e:#}", f.display()));
            assert!(!d.description.is_empty(), "{} needs a description", d.name);
        }
        for (name, ..) in BUILTINS {
            let d = load(name).unwrap();
            assert_eq!(d.name, *name);
            assert_eq!(d.source, "built-in");
        }
    }

    #[test]
    fn aliases_and_case_resolve_to_builtins() {
        assert_eq!(load("bollinger").unwrap().name, "bb");
        assert_eq!(load("MEAN_REVERSION").unwrap().name, "mr");
        assert_eq!(load("sma_crossover").unwrap().name, "sma");
        assert!(format!("{:#}", load("nope").unwrap_err()).contains("Built-in: rsi, macd"));
    }

    #[test]
    fn parses_operators_and_precedence() {
        let d = def(r#"
            entry = "close > sma(20) and (rsi(14) < 30 or not macd_hist > 0)"
            exit = ["(close - sma(20)) / sma(20) > 0.05", "close crosses below ema(10)"]
        "#)
        .unwrap();
        assert_eq!(d.entry.len(), 1);
        assert_eq!(d.exit.len(), 2);
        // Keywords and indicators are case-insensitive; && and || work too.
        def(r#"entry = "CLOSE > SMA(5) && (RSI(14) < 30 || close < 1)"
               exit = "close crosses_above bb_upper(20, 2.5)""#)
        .unwrap();
    }

    #[test]
    fn helpful_errors() {
        assert!(
            err(r#"entry = "rsx(14) < 30"
                       exit = "close > 1""#)
            .contains("unknown indicator `rsx`")
        );
        assert!(
            err(r#"entry = "rsi < 30"
                       exit = "close > 1""#)
            .contains("rsi(period)")
        );
        assert!(
            err(r#"entry = "rsi(14.5) < 30"
                       exit = "close > 1""#)
            .contains("whole number")
        );
        assert!(
            err(r#"entry = "rsi(14) = 30"
                       exit = "close > 1""#)
            .contains("not supported")
        );
        assert!(
            err(r#"entry = "rsi(14) 30"
                       exit = "close > 1""#)
            .contains("expected <, <=, >, >=")
        );
        assert!(
            err(r#"entry = "rsi($n) < 30"
                       exit = "close > 1""#)
            .contains("`$n` is used in a condition but not defined")
        );
        assert!(err(r#"entry = "close > 1""#).contains("never closes"));
        assert!(
            err(r#"entry = "close > 1"
                       exit = "close < 1"
                       stop_loss = 5"#)
            .contains("unknown field `stop_loss`")
        );
        assert!(
            err(r#"entry = "close > 1"
                       exit = "close < 1"
                       [grid]
                       x = [1, 2]"#)
            .contains("[grid] `x` is not a parameter")
        );
        assert!(
            err(r#"entry = "1 < 2"
                       exit = "close < 1""#)
            .contains("two constants")
        );
        assert!(
            err(r#"entry = "sma($p) < close"
                       exit = "close < 1"
                       [params]
                       p = 10
                       [grid]
                       p = [5, 0]"#)
            .contains("p=0")
        );
        // TOML syntax errors carry the file name.
        assert!(err("entry = ").contains("test.toml"));
    }

    #[test]
    fn crosses_need_both_bars() {
        let s = def(r#"entry = "close crosses_above 10"
                       exit = "close crosses_below 10""#)
        .unwrap()
        .compile()
        .unwrap();
        let sig = s
            .signals(&bars(&[9.0, 11.0, 12.0, 9.0, 10.0, 10.5]))
            .unwrap();
        assert_eq!(sig.entry, vec![false, true, false, false, false, true]);
        assert_eq!(sig.exit, vec![false, false, false, true, false, false]);
    }

    #[test]
    fn warmup_is_false_even_under_not() {
        let s = def(r#"entry = "not sma(3) > 100"
                       stop_loss_pct = 5"#)
        .unwrap()
        .compile()
        .unwrap();
        let sig = s.signals(&bars(&[1.0, 2.0, 3.0, 4.0])).unwrap();
        assert_eq!(sig.entry, vec![false, false, true, true]);
        assert!(sig.exit.iter().all(|e| !e));
        assert_eq!(s.lookback(), 3);
    }

    #[test]
    fn params_overrides_and_grid() {
        let d = load("rsi").unwrap();
        let combos = d.grid_combos();
        assert_eq!(combos.len(), 9);
        assert!(combos.iter().all(|c| c["period"] == 14.0));
        let d2 = d.with_params(&[("oversold".into(), 25.0)]).unwrap();
        assert_eq!(d2.params["oversold"], 25.0);
        assert_eq!(d2.grid["oversold"], vec![25.0]);
        assert_eq!(d2.grid_combos().len(), 3);
        assert!(d.with_params(&[("nope".into(), 1.0)]).is_err());
        assert!(d.with_params(&[("period".into(), 0.0)]).is_err());
        assert_eq!(
            render("rsi($period) < $oversold and $nope", &d2.params),
            "rsi(14) < 25 and $nope"
        );
        assert_eq!(
            parse_param_override("oversold = 25").unwrap(),
            ("oversold".into(), 25.0)
        );
        assert!(parse_param_override("oversold").is_err());
        assert!(parse_param_override("x=abc").is_err());
    }

    // ── Regime filters (#394) ──

    const ALWAYS: &str = "entry = \"close > 0\"\nexit = \"close < 0\"\n";

    #[test]
    fn regime_tables_parse_one_or_many() {
        let one = def(&format!(
            "{ALWAYS}[regime]\nsymbol = \"^NSEI\"\ncondition = \"close > sma(200)\""
        ))
        .unwrap();
        assert_eq!(one.regime.len(), 1);
        assert_eq!(one.regime[0].symbol.as_deref(), Some("^NSEI"));
        assert_eq!(one.regime[0].timeframe, Timeframe::Daily);
        assert_eq!(one.regime_symbols(), ["^NSEI"]);
        let many = def(&format!(
            "{ALWAYS}[[regime]]\nsymbol = \"^NSEI\"\ncondition = \"close > sma(200)\"\n\
             [[regime]]\nsymbol = \"^INDIAVIX\"\ncondition = \"close < 25\"\n\
             [[regime]]\ntimeframe = \"weekly\"\ncondition = \"close > sma($len)\"\n\
             [params]\nlen = 10"
        ))
        .unwrap();
        assert_eq!(many.regime.len(), 3);
        assert_eq!(many.regime[2].symbol, None);
        assert_eq!(many.regime[2].timeframe, Timeframe::Weekly);
        assert_eq!(many.regime_symbols(), ["^NSEI", "^INDIAVIX"]);
        // Shown in JSON only when set.
        let json = serde_json::to_value(&many).unwrap();
        assert_eq!(json["regime"][2]["timeframe"], "weekly");
        assert!(serde_json::to_value(load("rsi").unwrap()).unwrap()["regime"].is_null());
        assert_eq!(
            many.regime[0].describe(),
            "^NSEI: close > sma(200)".to_string()
        );
        assert_eq!(many.regime[2].describe(), "weekly: close > sma($len)");
    }

    /// The `[[regime]]` example in docs/backtesting.md is a valid file.
    #[test]
    fn documented_regime_example_parses() {
        let Ok(doc) = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/backtesting.md"),
        ) else {
            return;
        };
        let section = &doc[doc.find("### Regime filters").unwrap()..];
        let start = section.find("```toml\n").unwrap() + "```toml\n".len();
        let block = &section[start..start + section[start..].find("```").unwrap()];
        let d = def(&format!("{ALWAYS}[params]\nweeks = 10\n{block}"))
            .unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!(d.regime.len(), 3);
        assert_eq!(d.regime_symbols(), ["^NSEI", "^INDIAVIX"]);
    }

    #[test]
    fn regime_errors_name_the_problem() {
        let e = |rest: &str| err(&format!("{ALWAYS}{rest}"));
        assert!(e("[regime]\ncondition = \"rsx(3) > 1\"").contains("unknown indicator `rsx`"));
        assert!(e("[regime]\nconditon = \"close > 1\"").contains("unknown field `conditon`"));
        assert!(
            e("[regime]\ntimeframe = \"monthly\"\ncondition = \"close > 1\"").contains("monthly")
        );
        assert!(e("[regime]\nsymbol = \"\"\ncondition = \"close > 1\"").contains("empty"));
        assert!(e("[regime]\ncondition = \"close > $x\"").contains("`$x` is used"));
        assert!(e("regime = 5").contains("[[regime]]"));
    }

    #[test]
    fn regime_flags_parse() {
        let r = RegimeFilter::parse_cli("^NSEI: close > sma(200)").unwrap();
        assert_eq!(
            (r.symbol.as_deref(), r.timeframe),
            (Some("^NSEI"), Timeframe::Daily)
        );
        let r = RegimeFilter::parse_cli("weekly: close > sma(10)").unwrap();
        assert_eq!((r.symbol, r.timeframe), (None, Timeframe::Weekly));
        let r = RegimeFilter::parse_cli("NIFTY Weekly: close > sma(40)").unwrap();
        assert_eq!(
            (r.symbol.as_deref(), r.timeframe),
            (Some("NIFTY"), Timeframe::Weekly)
        );
        let r = RegimeFilter::parse_cli("close > sma(50)").unwrap();
        assert_eq!((r.symbol, r.condition.as_str()), (None, "close > sma(50)"));
        assert!(RegimeFilter::parse_cli("A B: close > 1").is_err());
        assert!(RegimeFilter::parse_cli("^NSEI:").is_err());
        assert!(RegimeFilter::parse_cli("^NSEI: close >").is_err());
        // A `$param` must belong to the strategy.
        let rsi = load("rsi").unwrap();
        let f = RegimeFilter::parse_cli("rsi($period) > 40").unwrap();
        assert_eq!(rsi.with_regime(&[f]).unwrap().regime.len(), 1);
        let f = RegimeFilter::parse_cli("close > sma($nope)").unwrap();
        assert!(format!("{:#}", rsi.with_regime(&[f]).unwrap_err()).contains("`$nope`"));
    }

    #[test]
    fn a_regime_on_another_symbol_blocks_entries_while_it_is_off() {
        // The traded symbol wants in on every bar; the index is above 100
        // on days 0-4 and 10-14 only.
        let traded = bars(&[50.0; 15]);
        let index: Vec<f64> = (0..15)
            .map(|i| if (5..10).contains(&i) { 90.0 } else { 110.0 })
            .collect();
        let mut d = def(&format!(
            "{ALWAYS}[regime]\nsymbol = \"IDX\"\ncondition = \"close > 100\""
        ))
        .unwrap();
        // Until the index's bars are attached, signals fail loudly.
        let e = d.compile().unwrap().signals(&traded).unwrap_err();
        assert!(format!("{e:#}").contains("IDX"));
        d.attach_regime_bars("IDX", bars(&index));
        let (s, blocked) = d.compile().unwrap().signals_counted(&traded).unwrap();
        let want: Vec<bool> = (0..15).map(|i| !(5..10).contains(&i)).collect();
        assert_eq!(s.entry, want);
        assert_eq!(blocked, 5);
        assert!(s.exit.iter().all(|x| !x)); // exits are never touched

        // A day without an index bar sees the last one before it; a day
        // before the index's first bar sees nothing, so it can't enter.
        let late = Bars::from_closes(&[110.0; 3]).slice(1..3);
        let mut d2 = d.clone();
        d2.attach_regime_bars("IDX", late);
        let s = d2.compile().unwrap().signals(&traded).unwrap();
        assert_eq!(&s.entry[..3], [false, true, true]);
        assert!(s.entry[3..].iter().all(|e| *e));

        // In the engine: the same rules trade without the filter, and never
        // with one that is always off.
        use crate::backtest::costs::CostModel;
        use crate::backtest::engine::{Asset, Fill, SimConfig, simulate};
        let rising = bars(&(0..15).map(|i| 50.0 + i as f64).collect::<Vec<_>>());
        let cfg = SimConfig::single(10_000.0, Fill::NextOpen, CostModel::none());
        let trades = |d: &StrategyDef| {
            let s = d.compile().unwrap().signals(&rising).unwrap();
            let assets = [Asset {
                symbol: "T",
                bars: &rising,
                signals: &s,
            }];
            simulate(&assets, &cfg).trades.len()
        };
        let base = "entry = \"close > 0\"\nexit = \"close > 1000\"\nstop_loss_pct = 50\n";
        assert_eq!(trades(&def(base).unwrap()), 1);
        let mut off = def(&format!(
            "{base}[regime]\nsymbol = \"IDX\"\ncondition = \"close < 0\""
        ))
        .unwrap();
        off.attach_regime_bars("IDX", bars(&index));
        assert_eq!(trades(&off), 0);
    }

    #[test]
    fn weekly_bars_aggregate_by_monday_week() {
        // 2024-01-01 is a Monday: ten daily bars span two weeks (Mon-Sun,
        // Mon-Wed).
        let mut b = bars(&(1..=10).map(f64::from).collect::<Vec<_>>());
        b.high = b.close.iter().map(|c| c + 0.5).collect();
        let (w, keys) = weekly_bars(&b);
        assert_eq!(w.len(), 2);
        assert_eq!(keys[1], keys[0] + 1);
        assert_eq!(w.open, [1.0, 8.0]);
        assert_eq!(w.close, [7.0, 10.0]);
        assert_eq!(w.high, [7.5, 10.5]);
        assert_eq!(w.low, [1.0, 8.0]);
        assert_eq!(w.volume, [7_000, 3_000]);
        assert_eq!(w.time[1], b.time[7]);
    }

    #[test]
    fn a_weekly_regime_sees_only_finished_weeks() {
        // Weekly closes of 1 for two weeks, then 100 from week 3 (Jan 15).
        let closes: Vec<f64> = (0..28).map(|i| if i < 14 { 1.0 } else { 100.0 }).collect();
        let d = def(&format!(
            "{ALWAYS}[regime]\ntimeframe = \"weekly\"\ncondition = \"close > 50\""
        ))
        .unwrap();
        let s = d.compile().unwrap().signals(&bars(&closes)).unwrap();
        // Week 3's own bars can't know week 3's close: they see week 2 (1).
        // Week 4 sees week 3 (100). The first week sees nothing at all.
        let want: Vec<bool> = (0..28).map(|i| i >= 21).collect();
        assert_eq!(s.entry, want);
        // A weekly look-back counts five daily bars a week.
        let slow = def(&format!(
            "{ALWAYS}[regime]\ntimeframe = \"weekly\"\ncondition = \"close > sma(10)\""
        ))
        .unwrap();
        assert_eq!(slow.compile().unwrap().lookback(), 55);
        // Another symbol's regime does not count towards the look-back.
        let other = def(&format!(
            "{ALWAYS}[regime]\nsymbol = \"X\"\ncondition = \"close > sma(200)\""
        ))
        .unwrap();
        assert_eq!(other.compile().unwrap().lookback(), 1);
    }

    /// The original hard-coded strategies, kept to prove the bundled TOML
    /// versions signal on the same bars.
    mod legacy {
        use crate::technical;

        pub fn rsi(c: &[f64]) -> Vec<i8> {
            let mut s = vec![0; c.len()];
            for i in 15..c.len() {
                if let Some(r) = technical::rsi(&c[..=i], 14) {
                    s[i] = if r < 30.0 {
                        1
                    } else if r > 70.0 {
                        -1
                    } else {
                        0
                    };
                }
            }
            s
        }

        pub fn macd(c: &[f64]) -> Vec<i8> {
            let mut s = vec![0; c.len()];
            let mut prev = 0.0;
            for i in 35..c.len() {
                if let Some((_, _, h)) = technical::macd(&c[..=i]) {
                    if h > 0.0 && prev <= 0.0 {
                        s[i] = 1;
                    } else if h < 0.0 && prev >= 0.0 {
                        s[i] = -1;
                    }
                    prev = h;
                }
            }
            s
        }

        pub fn sma(c: &[f64]) -> Vec<i8> {
            let mut s = vec![0; c.len()];
            let mut prev = false;
            for i in 50..c.len() {
                if let (Some(a), Some(b)) =
                    (technical::sma(&c[..=i], 20), technical::sma(&c[..=i], 50))
                {
                    let above = a > b;
                    if above && !prev {
                        s[i] = 1;
                    } else if !above && prev {
                        s[i] = -1;
                    }
                    prev = above;
                }
            }
            s
        }

        pub fn bb(c: &[f64]) -> Vec<i8> {
            let mut s = vec![0; c.len()];
            for i in 20..c.len() {
                if let Some((u, _, l)) = technical::bollinger_bands(&c[..=i], 20) {
                    s[i] = if c[i] < l {
                        1
                    } else if c[i] > u {
                        -1
                    } else {
                        0
                    };
                }
            }
            s
        }

        pub fn vwap(c: &[f64], h: &[f64], l: &[f64], v: &[u64]) -> Vec<i8> {
            let mut s = vec![0; c.len()];
            let mut prev = false;
            for i in 10..c.len() {
                if let Some(w) = technical::vwap(&h[..=i], &l[..=i], &c[..=i], &v[..=i]) {
                    let above = c[i] > w;
                    if above && !prev {
                        s[i] = 1;
                    } else if !above && prev {
                        s[i] = -1;
                    }
                    prev = above;
                }
            }
            s
        }

        pub fn mr(c: &[f64]) -> Vec<i8> {
            let mut s = vec![0; c.len()];
            for i in 20..c.len() {
                if let Some(m) = technical::sma(&c[..=i], 20) {
                    let dev = (c[i] - m) / m * 100.0;
                    s[i] = if dev < -3.0 {
                        1
                    } else if dev > 3.0 {
                        -1
                    } else {
                        0
                    };
                }
            }
            s
        }
    }

    #[test]
    fn bundled_strategies_match_the_original_hard_coded_ones() {
        let closes: Vec<f64> = (0..400)
            .map(|i| {
                let t = i as f64;
                100.0 + (t * 0.07).sin() * 12.0 + (t * 0.31).sin() * 4.0 + t * 0.02
            })
            .collect();
        let mut b = bars(&closes);
        b.high = closes.iter().map(|c| c * 1.01).collect();
        b.low = closes.iter().map(|c| c * 0.99).collect();
        b.volume = (0..400).map(|i| 1_000 + (i * 53 % 700) as u64).collect();

        // Legacy loops seeded their "previous" state with a guess on the first
        // bar; compare from the bar after that.
        let cases: [(&str, Vec<i8>, usize); 6] = [
            ("rsi", legacy::rsi(&closes), 15),
            ("macd", legacy::macd(&closes), 36),
            ("sma", legacy::sma(&closes), 51),
            ("bb", legacy::bb(&closes), 20),
            (
                "vwap",
                legacy::vwap(&closes, &b.high, &b.low, &b.volume),
                11,
            ),
            ("mr", legacy::mr(&closes), 20),
        ];
        for (name, expected, from) in cases {
            let sig = load(name).unwrap().compile().unwrap().signals(&b).unwrap();
            let mut signals = 0;
            for i in from..closes.len() {
                let got = if sig.entry[i] && !sig.exit[i] {
                    1
                } else if sig.exit[i] {
                    -1
                } else {
                    0
                };
                assert_eq!(got, expected[i], "{name} differs at bar {i}");
                signals += (got != 0) as usize;
            }
            assert!(signals > 2, "{name}: test series should trigger signals");
        }
    }
}
