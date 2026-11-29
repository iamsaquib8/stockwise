//! Paper (shadow) deployments: `backtest ... --deploy-paper NAME` keeps
//! forward-testing a backtested strategy on new daily bars in a paper
//! account of its own, and `sim drift NAME` compares the live results with
//! the backtest's.
//!
//! - **Registering** copies what the backtest used: the strategy's TOML (so
//!   editing the file later changes nothing), the `-P` overrides, symbols,
//!   market, fill rule, cost model, capital, weights and rebalancing, and the
//!   backtest's closed bars as indicator warm-up. It also keeps what drift
//!   needs from the backtest: Sharpe, win rate, drawdown, per-trade returns,
//!   daily returns, decision-to-fill slippage and a bootstrap equity cone.
//! - **Advancing** appends only bars whose session has closed (point in
//!   time: a bar still trading, or dated after now, is never stored), then
//!   runs the deployment's stored bars through the backtest engine with the
//!   same fill rule and costs, trading only bars after the deployment
//!   started. The paper account is a function of the stored bars alone, so a
//!   second run over the same bars changes nothing and can't fill twice;
//!   stored bars are never rewritten, so a later revision at the data source
//!   can't rewrite a past fill.
//! - **Drift** bootstraps the backtest's daily returns (with a fixed seed, so
//!   the bands are the same on every run) to the live sample's length and
//!   flags live results outside the P05–P95 range.
//!
//! Nothing here can place an order. The module uses the backtest engine, the
//! data source and the local store only; a test checks its imports.

use crate::backtest::costs::{CostModel, Side};
use crate::backtest::engine::{
    self, Asset, ExitReason, Fill, Rebalance, SimConfig, SimResult, Weights,
};
use crate::backtest::rules::{self, Signals, StrategyDef};
use crate::backtest::{self, Bars, day};
use crate::market::{AssetClass, Market};
use crate::{clock, money, store, views};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Folder in the data directory with one file per deployment.
const DIR: &str = "shadow";
/// Bar size of every deployment: the backtester trades daily bars.
pub const INTERVAL: &str = "1d";
/// Live bars before `sim drift` gives a verdict.
pub const MIN_LIVE_BARS: usize = 20;
/// Closed live trades (signal fills, for slippage) before win rate
/// (slippage) is compared with the backtest.
pub const MIN_LIVE_TRADES: usize = 5;
/// Bars ahead the registered equity cone covers: a year of daily bars.
pub const CONE_HORIZON: usize = 252;
/// Bootstrap paths behind every band.
pub const PATHS: usize = 2_000;
/// Seed of every bootstrap, so the bands never change between runs.
pub const SEED: u64 = 406;
/// How long the worker waits before looking again when no new bar came.
const RECHECK_SECS: i64 = 30 * 60;
/// Closed backtest bars kept as indicator warm-up: three look-backs, within
/// these bounds.
const WARMUP_BARS: (usize, usize) = (300, 1_000);
const MAX_NAME: usize = 40;
/// A settled close the source now quotes more than this far (as a share of
/// the stored close) from the stored one means a split or bonus issue.
const SPLIT_TOLERANCE: f64 = 0.10;

pub const DISCLAIMER: &str = "Paper results from simulated fills; no order is ever sent to a broker. \
Rule-based educational signals: StockWise is not a SEBI-registered investment adviser or research \
analyst, and simulated or past results do not guarantee future ones.";

// ── What a deployment stores ──

/// When a signal fills (mirrors [`Fill`], which the store needs to read back).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FillRule {
    NextOpen,
    Close,
}

impl From<Fill> for FillRule {
    fn from(f: Fill) -> Self {
        match f {
            Fill::NextOpen => FillRule::NextOpen,
            Fill::Close => FillRule::Close,
        }
    }
}

impl From<FillRule> for Fill {
    fn from(f: FillRule) -> Self {
        match f {
            FillRule::NextOpen => Fill::NextOpen,
            FillRule::Close => Fill::Close,
        }
    }
}

/// How capital is split across symbols (mirrors [`Weights`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WeightSpec {
    Equal,
    InverseVol,
    Fixed(Vec<f64>),
}

impl From<&Weights> for WeightSpec {
    fn from(w: &Weights) -> Self {
        match w {
            Weights::Equal => WeightSpec::Equal,
            Weights::InverseVol => WeightSpec::InverseVol,
            Weights::Fixed(v) => WeightSpec::Fixed(v.clone()),
        }
    }
}

impl From<&WeightSpec> for Weights {
    fn from(w: &WeightSpec) -> Self {
        match w {
            WeightSpec::Equal => Weights::Equal,
            WeightSpec::InverseVol => Weights::InverseVol,
            WeightSpec::Fixed(v) => Weights::Fixed(v.clone()),
        }
    }
}

/// When sleeves go back to their weights (mirrors [`Rebalance`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RebalanceSpec {
    None,
    Monthly,
    Quarterly,
}

impl From<Rebalance> for RebalanceSpec {
    fn from(r: Rebalance) -> Self {
        match r {
            Rebalance::None => RebalanceSpec::None,
            Rebalance::Monthly => RebalanceSpec::Monthly,
            Rebalance::Quarterly => RebalanceSpec::Quarterly,
        }
    }
}

impl From<RebalanceSpec> for Rebalance {
    fn from(r: RebalanceSpec) -> Self {
        match r {
            RebalanceSpec::None => Rebalance::None,
            RebalanceSpec::Monthly => Rebalance::Monthly,
            RebalanceSpec::Quarterly => Rebalance::Quarterly,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Advanced by the worker and `sim deploy run`.
    #[default]
    Active,
    /// Kept for `show` and `drift`, never advanced again.
    Stopped,
}

/// The strategy as it was deployed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StrategyCopy {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// What `-s` was given.
    pub spec: String,
    /// `built-in`, or the file the rules were copied from.
    pub source: String,
    /// The rules as they were when deployed.
    pub toml: String,
    /// `-P` overrides, in the order given.
    #[serde(default)]
    pub overrides: Vec<(String, f64)>,
}

impl StrategyCopy {
    /// Copy the strategy `def` that `-s spec -P overrides` loaded. The copy
    /// must parse back to exactly `def`: a file edited while the backtest ran
    /// is refused rather than deployed in a form that was never tested.
    pub fn from_def(
        spec: &str,
        overrides: &[(String, f64)],
        def: &StrategyDef,
    ) -> Result<StrategyCopy> {
        check_copyable(def)?;
        let toml = if def.source == "built-in" {
            rules::builtin_source(spec)
                .map(|(_, text)| text.to_string())
                .with_context(|| format!("`{spec}` is not a built-in strategy"))?
        } else {
            std::fs::read_to_string(&def.source).with_context(|| {
                format!(
                    "Cannot read {} to copy the strategy into the deployment",
                    def.source
                )
            })?
        };
        let copy = StrategyCopy {
            name: def.name.clone(),
            description: def.description.clone(),
            spec: spec.to_string(),
            source: def.source.clone(),
            toml,
            overrides: overrides.to_vec(),
        };
        if serde_json::to_value(copy.definition()?)? != serde_json::to_value(def)? {
            bail!(
                "{} changed while the backtest ran; run the backtest again to deploy it",
                def.source
            );
        }
        Ok(copy)
    }

    /// The strategy, parsed from the copy.
    pub fn definition(&self) -> Result<StrategyDef> {
        StrategyDef::parse(&self.toml, &self.name, &self.source)?.with_params(&self.overrides)
    }
}

fn check_copyable(def: &StrategyDef) -> Result<()> {
    if def.plugin.is_some() {
        bail!(
            "--deploy-paper takes TOML rule strategies; a WASM plugin ({}) can't be deployed yet",
            def.source
        );
    }
    Ok(())
}

/// One symbol's stored daily bars, oldest first: the warm-up copied from
/// the backtest, then every live bar once its session closed.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SymbolBars {
    pub symbol: String,
    pub time: Vec<i64>,
    pub open: Vec<f64>,
    pub high: Vec<f64>,
    pub low: Vec<f64>,
    pub close: Vec<f64>,
    pub volume: Vec<u64>,
}

impl SymbolBars {
    fn new(symbol: &str, b: &Bars, range: std::ops::Range<usize>) -> Self {
        let s = b.slice(range);
        SymbolBars {
            symbol: symbol.to_string(),
            time: s.time,
            open: s.open,
            high: s.high,
            low: s.low,
            close: s.close,
            volume: s.volume,
        }
    }

    fn bars(&self) -> Bars {
        Bars {
            time: self.time.clone(),
            open: self.open.clone(),
            high: self.high.clone(),
            low: self.low.clone(),
            close: self.close.clone(),
            volume: self.volume.clone(),
        }
    }

    fn push(&mut self, b: &Bars, i: usize) {
        self.time.push(b.time[i]);
        self.open.push(b.open[i]);
        self.high.push(b.high[i]);
        self.low.push(b.low[i]);
        self.close.push(b.close[i]);
        self.volume.push(b.volume[i]);
    }

    /// Restate every stored price at the source's new scale (`factor` = new
    /// price / old price) after a split or bonus issue; volumes the other way.
    fn rescale(&mut self, factor: f64) {
        for p in [
            &mut self.open,
            &mut self.high,
            &mut self.low,
            &mut self.close,
        ] {
            p.iter_mut().for_each(|x| *x *= factor);
        }
        for v in &mut self.volume {
            *v = (*v as f64 / factor).round() as u64;
        }
    }
}

/// A stored history restated after a split or bonus issue.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Adjustment {
    pub symbol: String,
    /// The last stored day, whose close the source now quotes differently.
    pub date: String,
    /// New price / old price (0.5 for a 2-for-1 split).
    pub factor: f64,
}

/// Fifth, fiftieth and ninety-fifth percentiles.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Band {
    pub p05: f64,
    pub p50: f64,
    pub p95: f64,
}

impl Band {
    fn map(self, f: impl Fn(f64) -> f64) -> Band {
        Band {
            p05: f(self.p05),
            p50: f(self.p50),
            p95: f(self.p95),
        }
    }
}

/// What drift compares the live account with, from the backtest.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BacktestProfile {
    pub start: String,
    pub end: String,
    pub bars: usize,
    pub total_return_pct: f64,
    pub sharpe: Option<f64>,
    pub win_rate_pct: Option<f64>,
    pub max_drawdown_pct: f64,
    /// Closed round trips (positions still open at the end are left out).
    pub trades: usize,
    /// Net return of each closed round trip, in percent.
    pub trade_returns_pct: Vec<f64>,
    /// Bar-to-bar returns of the equity curve after costs.
    pub daily_returns: Vec<f64>,
    /// Decision-to-fill slippage of each signal fill, in basis points
    /// (positive = paid more, or received less, than the signal bar's close).
    pub slippage_bps: Vec<f64>,
    pub seed: u64,
    pub paths: usize,
    /// Equity multiple 1..=[`CONE_HORIZON`] bars ahead, bootstrapped from
    /// `daily_returns`.
    pub cone: Vec<Band>,
}

/// Paper account value at a bar's close, in minor units.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Mark {
    pub date: String,
    pub equity: i64,
    /// Value of open positions (gross, both sides).
    pub invested: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OrderSide {
    Buy,
    Sell,
}

impl From<Side> for OrderSide {
    fn from(s: Side) -> Self {
        match s {
            Side::Buy => OrderSide::Buy,
            Side::Sell => OrderSide::Sell,
        }
    }
}

/// A simulated fill in the paper account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FillRecord {
    pub date: String,
    pub symbol: String,
    pub side: OrderSide,
    /// Opens a position (or closes one).
    pub opens: bool,
    pub qty: f64,
    /// Market price filled at, before slippage.
    pub price: f64,
    /// Price after the cost model's slippage.
    pub fill_price: f64,
    /// `entry`, `signal`, `stop-loss`, `trailing-stop`, `take-profit` or `rebalance`.
    pub reason: String,
    /// Close of the bar whose signal this fill acted on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_close: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slippage_bps: Option<f64>,
}

/// A closed round trip. Money in minor units.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClosedTrade {
    pub symbol: String,
    pub entry_date: String,
    pub exit_date: String,
    pub qty: f64,
    pub entry_price: f64,
    pub exit_price: f64,
    pub net_pnl: i64,
    pub costs: i64,
    pub return_pct: f64,
    pub bars_held: usize,
    pub exit_reason: String,
}

/// A position held at the last close.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenPosition {
    pub symbol: String,
    pub short: bool,
    pub qty: f64,
    pub entry_date: String,
    pub entry_price: f64,
    pub last_close: f64,
    /// Market value at the last close, in minor units.
    pub value: i64,
    /// Price move since entry in the position's favour, before costs.
    pub unrealised_pct: f64,
}

/// An order a signal at the last close queued for the next bar's open.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingOrder {
    pub symbol: String,
    pub side: OrderSide,
    pub opens: bool,
    pub signal_date: String,
}

/// The paper account: derived from the stored bars on every run.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Book {
    /// Last live bar evaluated; `None` before the first one.
    pub through: Option<String>,
    pub live_bars: usize,
    pub equity: i64,
    pub invested: i64,
    /// Charges and slippage on the fills so far.
    pub costs: i64,
    pub skipped_entries: usize,
    pub marks: Vec<Mark>,
    pub fills: Vec<FillRecord>,
    pub trades: Vec<ClosedTrade>,
    pub open: Vec<OpenPosition>,
    pub pending: Vec<PendingOrder>,
}

/// A registered paper deployment and its own paper account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Deployment {
    pub name: String,
    #[serde(default)]
    pub status: Status,
    /// RFC 3339.
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_at: Option<String>,
    /// `-m` value, e.g. `in`.
    pub market: String,
    pub interval: String,
    pub symbols: Vec<String>,
    pub currency: Option<String>,
    /// UTC day (days since the epoch) of the last bar known when deploying:
    /// later bars are live.
    pub live_after_day: i64,
    /// First calendar day the deployment trades.
    pub start_date: String,
    /// Starting capital, in minor units.
    pub capital: i64,
    pub strategy: StrategyCopy,
    pub fill: FillRule,
    pub cost_model: CostModel,
    pub weights: WeightSpec,
    pub rebalance: RebalanceSpec,
    pub periods_per_year: f64,
    pub backtest: BacktestProfile,
    pub bars: Vec<SymbolBars>,
    #[serde(default)]
    pub book: Book,
    /// Unix time the worker or `sim deploy run` last looked for bars.
    #[serde(default)]
    pub last_checked: Option<i64>,
    /// A degradation notice was sent and the drift has not recovered since.
    #[serde(default)]
    pub drift_alerted: bool,
    /// Splits and bonus issues the stored bars were restated for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub adjustments: Vec<Adjustment>,
}

impl Deployment {
    pub fn market(&self) -> Market {
        Market::from_str(&self.market, true).unwrap_or(Market::In)
    }

    pub fn capital(&self) -> f64 {
        money::from_minor(self.capital)
    }

    /// Account value at the last live close (the capital before one).
    pub fn equity(&self) -> f64 {
        self.book
            .marks
            .last()
            .map_or(self.capital(), |m| money::from_minor(m.equity))
    }

    pub fn return_pct(&self) -> f64 {
        let c = self.capital();
        if c > 0.0 {
            (self.equity() / c - 1.0) * 100.0
        } else {
            0.0
        }
    }

    fn sim_config(&self, def: &StrategyDef) -> SimConfig {
        SimConfig {
            capital: self.capital(),
            fill: self.fill.into(),
            costs: self.cost_model.clone(),
            stop_loss_pct: def.stop_loss_pct,
            take_profit_pct: def.take_profit_pct,
            weights: (&self.weights).into(),
            rebalance: self.rebalance.into(),
            periods_per_year: self.periods_per_year,
            execution: def.execution.clone(),
        }
    }

    /// Append `symbol`'s bars from `fetched` that are newer than the last
    /// stored one and whose session closed by `now`. Returns how many.
    ///
    /// Stored bars are never revised, with one exception: when the source
    /// quotes the last stored day's close more than [`SPLIT_TOLERANCE`] away
    /// from the stored one, a split or bonus issue restated its history, and
    /// the stored bars are restated by the same factor (as a broker adjusts
    /// a position), so the account doesn't see a fake crash or jump.
    pub fn ingest(&mut self, symbol: &str, fetched: &Bars, now: i64) -> usize {
        let market = self.market();
        let Some(stored) = self.bars.iter_mut().find(|b| b.symbol == symbol) else {
            return 0;
        };
        if let (Some(&t), Some(&old)) = (stored.time.last(), stored.close.last())
            && let Some(j) = fetched.time.iter().position(|f| day(*f) == day(t))
        {
            let factor = fetched.close[j] / old;
            if factor.is_finite() && factor > 0.0 && (factor - 1.0).abs() > SPLIT_TOLERANCE {
                stored.rescale(factor);
                self.adjustments.push(Adjustment {
                    symbol: symbol.to_string(),
                    date: backtest::date(t),
                    factor,
                });
            }
        }
        let mut last = stored.time.last().map(|t| day(*t));
        let mut added = 0;
        for (i, &t) in fetched.time.iter().enumerate() {
            if last.is_some_and(|l| day(t) <= l) {
                continue;
            }
            // Still trading, or dated after now: not known yet.
            if bar_close(symbol, market, t) > now {
                break;
            }
            stored.push(fetched, i);
            last = Some(day(t));
            added += 1;
        }
        added
    }

    /// Run the stored bars through the backtest engine, trading only the
    /// live ones, and derive the paper account.
    pub fn evaluate(&self) -> Result<Book> {
        let def = self.strategy.definition()?;
        let strategy = def.compile()?;
        let mut live: Vec<(Bars, Signals)> = Vec::with_capacity(self.bars.len());
        for stored in &self.bars {
            let all = stored.bars();
            // Indicators see the warm-up; trading starts after it.
            let signals = strategy
                .signals(&all)
                .with_context(|| format!("signals for {}", stored.symbol))?;
            let from = all
                .time
                .iter()
                .position(|t| day(*t) > self.live_after_day)
                .unwrap_or(all.len());
            live.push((all.slice(from..all.len()), signals.slice(from..all.len())));
        }
        let Some(last_day) = live
            .iter()
            .filter_map(|(b, _)| b.time.last().map(|t| day(*t)))
            .max()
        else {
            return Ok(Book::default());
        };
        // The engine closes every position on its last bar. A placeholder
        // bar the day after the last close (priced at that close, with no
        // signals) keeps the real last close marked to market; whatever
        // happens on it — the order a signal queued for the next open, the
        // closing sale — is reported as pending or open, never as a fill.
        let placeholder = last_day + 1;
        for (b, s) in &mut live {
            let (Some(&t), Some(&c)) = (b.time.last(), b.close.last()) else {
                continue;
            };
            b.time.push(placeholder * 86_400 + t.rem_euclid(86_400));
            b.open.push(c);
            b.high.push(c);
            b.low.push(c);
            b.close.push(c);
            b.volume.push(0);
            s.entry.push(false);
            s.exit.push(false);
        }
        let assets: Vec<Asset> = self
            .bars
            .iter()
            .zip(&live)
            .map(|(stored, (bars, signals))| Asset {
                symbol: &stored.symbol,
                bars,
                signals,
            })
            .collect();
        let result = engine::simulate(&assets, &self.sim_config(&def));
        Ok(self.book_from(&result, &live, placeholder, def.execution.is_short()))
    }

    fn book_from(
        &self,
        r: &SimResult,
        live: &[(Bars, Signals)],
        placeholder: i64,
        short: bool,
    ) -> Book {
        let after = backtest::date(placeholder * 86_400);
        let model = &self.cost_model;
        let (open_side, close_side) = sides(short);
        let mut book = Book::default();
        for ((t, e), inv) in r.times.iter().zip(&r.equity).zip(&r.invested) {
            if day(*t) < placeholder {
                book.marks.push(Mark {
                    date: backtest::date(*t),
                    equity: money::to_minor(*e),
                    invested: money::to_minor(*inv),
                });
            }
        }
        let indexes: Vec<HashMap<String, usize>> =
            live.iter().map(|(b, _)| date_index(b)).collect();
        let mut costs = 0.0;
        for t in &r.trades {
            let Some(k) = self.bars.iter().position(|b| b.symbol == t.symbol) else {
                continue;
            };
            let (bars, index) = (&live[k].0, &indexes[k]);
            let last_real = bars.len().checked_sub(2);
            let last_date = last_real
                .map(|i| backtest::date(bars.time[i]))
                .unwrap_or_default();
            if t.entry_date == after {
                book.pending.push(PendingOrder {
                    symbol: t.symbol.clone(),
                    side: open_side.into(),
                    opens: true,
                    signal_date: last_date,
                });
                continue;
            }
            let entry = index.get(&t.entry_date).and_then(|&i| {
                signal_slippage(model, self.fill, open_side, t.entry_price, bars, i)
            });
            book.fills.push(FillRecord {
                date: t.entry_date.clone(),
                symbol: t.symbol.clone(),
                side: open_side.into(),
                opens: true,
                qty: t.qty,
                price: t.entry_price,
                fill_price: model.fill_price(open_side, t.entry_price),
                reason: "entry".into(),
                signal_close: entry.map(|e| e.0),
                slippage_bps: entry.map(|e| e.1),
            });
            if t.exit_date == after {
                let close = last_real.map_or(t.entry_price, |i| bars.close[i]);
                costs += leg_cost(model, open_side, t.qty, t.entry_price);
                let moved = if short {
                    t.entry_price - close
                } else {
                    close - t.entry_price
                };
                book.open.push(OpenPosition {
                    symbol: t.symbol.clone(),
                    short,
                    qty: t.qty,
                    entry_date: t.entry_date.clone(),
                    entry_price: t.entry_price,
                    last_close: close,
                    value: money::to_minor(t.qty * close),
                    unrealised_pct: if t.entry_price > 0.0 {
                        moved / t.entry_price * 100.0
                    } else {
                        0.0
                    },
                });
                if t.exit_reason == ExitReason::Signal {
                    book.pending.push(PendingOrder {
                        symbol: t.symbol.clone(),
                        side: close_side.into(),
                        opens: false,
                        signal_date: last_date,
                    });
                }
                continue;
            }
            let exit = if t.exit_reason == ExitReason::Signal {
                index.get(&t.exit_date).and_then(|&i| {
                    signal_slippage(model, self.fill, close_side, t.exit_price, bars, i)
                })
            } else {
                None
            };
            book.fills.push(FillRecord {
                date: t.exit_date.clone(),
                symbol: t.symbol.clone(),
                side: close_side.into(),
                opens: false,
                qty: t.qty,
                price: t.exit_price,
                fill_price: model.fill_price(close_side, t.exit_price),
                reason: exit_reason(t.exit_reason).into(),
                signal_close: exit.map(|e| e.0),
                slippage_bps: exit.map(|e| e.1),
            });
            costs += t.costs;
            book.trades.push(ClosedTrade {
                symbol: t.symbol.clone(),
                entry_date: t.entry_date.clone(),
                exit_date: t.exit_date.clone(),
                qty: t.qty,
                entry_price: t.entry_price,
                exit_price: t.exit_price,
                net_pnl: money::to_minor(t.net_pnl),
                costs: money::to_minor(t.costs),
                return_pct: t.return_pct,
                bars_held: t.bars_held,
                exit_reason: exit_reason(t.exit_reason).into(),
            });
        }
        // Exits fill before entries at the same open.
        book.fills.sort_by(|a, b| {
            (a.date.as_str(), a.opens, a.symbol.as_str()).cmp(&(
                b.date.as_str(),
                b.opens,
                b.symbol.as_str(),
            ))
        });
        if let Some(m) = book.marks.last() {
            book.through = Some(m.date.clone());
            book.equity = m.equity;
            book.invested = m.invested;
        } else {
            book.equity = self.capital;
        }
        book.live_bars = book.marks.len();
        book.costs = money::to_minor(costs);
        book.skipped_entries = r.skipped_entries;
        book
    }

    /// When the next bar of any symbol can close at the earliest.
    fn next_close(&self) -> Option<i64> {
        let market = self.market();
        self.bars
            .iter()
            .filter_map(|b| Some(next_bar_close(&b.symbol, market, *b.time.last()?)))
            .min()
    }

    /// Whether the worker should look for new bars: active, a new bar may
    /// have closed, and not looked at in the last half hour.
    pub fn due(&self, now: i64) -> bool {
        self.status == Status::Active
            && self.last_checked.is_none_or(|t| now - t >= RECHECK_SECS)
            && self.next_close().is_none_or(|c| now >= c)
    }

    fn last_bar_time(&self, symbol: &str) -> Option<i64> {
        self.bars
            .iter()
            .find(|b| b.symbol == symbol)
            .and_then(|b| b.time.last().copied())
    }
}

/// Opening and closing sides of a position.
fn sides(short: bool) -> (Side, Side) {
    if short {
        (Side::Sell, Side::Buy)
    } else {
        (Side::Buy, Side::Sell)
    }
}

fn exit_reason(r: ExitReason) -> &'static str {
    match r {
        ExitReason::Signal => "signal",
        ExitReason::StopLoss => "stop-loss",
        ExitReason::TrailingStop => "trailing-stop",
        ExitReason::TakeProfit => "take-profit",
        ExitReason::Rebalance => "rebalance",
        ExitReason::EndOfData => "end-of-data",
    }
}

/// Bar index by `YYYY-MM-DD`.
fn date_index(b: &Bars) -> HashMap<String, usize> {
    b.time
        .iter()
        .enumerate()
        .map(|(i, t)| (backtest::date(*t), i))
        .collect()
}

/// Charges and slippage of one leg of `qty` at `raw`.
fn leg_cost(model: &CostModel, side: Side, qty: f64, raw: f64) -> f64 {
    let px = model.fill_price(side, raw);
    model.charges(side, qty * px).total() + qty * (px - raw).abs()
}

/// The signal bar's close and the decision-to-fill slippage, in basis
/// points, of a signal filled at `raw` on bar `i` (positive = adverse).
fn signal_slippage(
    model: &CostModel,
    fill: FillRule,
    side: Side,
    raw: f64,
    bars: &Bars,
    i: usize,
) -> Option<(f64, f64)> {
    let signal = match fill {
        FillRule::NextOpen => *bars.close.get(i.checked_sub(1)?)?,
        FillRule::Close => *bars.close.get(i)?,
    };
    if signal.is_nan() || signal <= 0.0 {
        return None;
    }
    let px = model.fill_price(side, raw);
    let sign = match side {
        Side::Buy => 1.0,
        Side::Sell => -1.0,
    };
    Some((signal, sign * (px - signal) / signal * 10_000.0))
}

// ── Bar clock ──

/// The exchange whose session a symbol's daily bars follow; `None` for
/// round-the-clock instruments (crypto, FX), whose daily bars are UTC days.
fn exchange_market(symbol: &str, market: Market) -> Option<Market> {
    match AssetClass::of(symbol) {
        AssetClass::Crypto | AssetClass::Fx => None,
        _ => matches!(market, Market::In | Market::Us | Market::Global(_)).then_some(market),
    }
}

/// When the daily bar starting at `t` closes (Unix seconds): the exchange's
/// close that session, or 24 hours after the bar starts where there is no
/// exchange session (and never later than that).
pub fn bar_close(symbol: &str, market: Market, t: i64) -> i64 {
    let fallback = t + 86_400;
    let (Some(m), Some(start)) = (
        exchange_market(symbol, market),
        DateTime::<Utc>::from_timestamp(t, 0),
    ) else {
        return fallback;
    };
    match clock::close_at(m, clock::session_date(m, start)) {
        Some(c) if c.timestamp() > t && c.timestamp() <= fallback => c.timestamp(),
        _ => fallback,
    }
}

/// The earliest a bar after the one starting at `last` can close.
fn next_bar_close(symbol: &str, market: Market, last: i64) -> i64 {
    let fallback = last + 2 * 86_400;
    let (Some(m), Some(start)) = (
        exchange_market(symbol, market),
        DateTime::<Utc>::from_timestamp(last, 0),
    ) else {
        return fallback;
    };
    let mut d = clock::session_date(m, start);
    for _ in 0..14 {
        let Some(next) = d.succ_opt() else {
            return fallback;
        };
        d = next;
        if let Some(c) = clock::close_at(m, d) {
            return c.timestamp();
        }
    }
    fallback
}

/// The chart range that reaches back past the last stored bar.
fn fetch_range(last: Option<i64>, now: i64) -> &'static str {
    let days = last.map_or(i64::MAX, |l| (now - l) / 86_400);
    match days {
        ..=20 => "1mo",
        21..=80 => "3mo",
        81..=170 => "6mo",
        171..=350 => "1y",
        351..=700 => "2y",
        _ => "5y",
    }
}

// ── Registering ──

/// What `backtest --deploy-paper` hands over.
pub struct Registration<'a> {
    pub name: &'a str,
    pub market: Market,
    pub symbols: &'a [String],
    pub currency: Option<&'a str>,
    pub strategy: StrategyCopy,
    pub def: &'a StrategyDef,
    /// The configuration the backtest ran with.
    pub cfg: &'a SimConfig,
    /// The backtest's bars, one series per symbol.
    pub bars: Vec<&'a Bars>,
    /// The backtest after costs.
    pub result: &'a SimResult,
}

/// `name` is safe as a file name and fits in a table.
pub fn validate_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= MAX_NAME
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !ok {
        bail!(
            "Deployment name {name:?}: use 1 to {MAX_NAME} letters, digits, `-` or `_`, starting \
             with a letter or digit"
        );
    }
    Ok(())
}

/// Checks before a backtest runs, so `--deploy-paper` fails fast: the name
/// is valid and free, and the strategy can be copied.
pub fn check_new(name: &str, def: &StrategyDef) -> Result<()> {
    check_new_in(&dir()?, name, def)
}

fn check_new_in(dir: &Path, name: &str, def: &StrategyDef) -> Result<()> {
    validate_name(name)?;
    check_copyable(def)?;
    if load_in(dir, name)?.is_some() {
        bail!(
            "A paper deployment named `{name}` exists. Pick another name, or remove it first: \
             stockwise sim deploy remove {name}"
        );
    }
    Ok(())
}

/// The deployment for a backtest that just ran, before saving.
pub fn build(reg: Registration, now: DateTime<Utc>) -> Result<Deployment> {
    validate_name(reg.name)?;
    if reg.symbols.is_empty() || reg.symbols.len() != reg.bars.len() {
        bail!("a deployment needs one bar series per symbol");
    }
    let now_ts = now.timestamp();
    let lookback = reg.def.compile()?.lookback();
    let keep = (lookback * 3).clamp(WARMUP_BARS.0, WARMUP_BARS.1);
    let mut stored = Vec::with_capacity(reg.symbols.len());
    let mut live_after_day = i64::MIN;
    for (symbol, b) in reg.symbols.iter().zip(&reg.bars) {
        let closed = b
            .time
            .iter()
            .take_while(|t| bar_close(symbol, reg.market, **t) <= now_ts)
            .count();
        if closed == 0 {
            bail!("{symbol} has no closed bar yet; deploy after its first session closes");
        }
        stored.push(SymbolBars::new(
            symbol,
            b,
            closed.saturating_sub(keep)..closed,
        ));
        live_after_day = live_after_day.max(day(b.time[closed - 1]));
    }
    let cfg = reg.cfg;
    let short = reg.def.execution.is_short();
    Ok(Deployment {
        name: reg.name.to_string(),
        status: Status::Active,
        created_at: now.to_rfc3339(),
        stopped_at: None,
        market: crate::value_name(reg.market),
        interval: INTERVAL.to_string(),
        symbols: reg.symbols.to_vec(),
        currency: reg.currency.map(str::to_string),
        live_after_day,
        start_date: backtest::date((live_after_day + 1) * 86_400),
        capital: money::to_minor(cfg.capital),
        strategy: reg.strategy,
        fill: cfg.fill.into(),
        cost_model: cfg.costs.clone(),
        weights: (&cfg.weights).into(),
        rebalance: cfg.rebalance.into(),
        periods_per_year: cfg.periods_per_year,
        backtest: profile(reg.result, reg.symbols, &reg.bars, cfg, short),
        bars: stored,
        book: Book::default(),
        last_checked: None,
        drift_alerted: false,
        adjustments: Vec::new(),
    })
}

/// The backtest's distribution, for drift.
fn profile(
    r: &SimResult,
    symbols: &[String],
    bars: &[&Bars],
    cfg: &SimConfig,
    short: bool,
) -> BacktestProfile {
    let m = r.metrics();
    let daily_returns = returns(&backtest::stats::curve(r));
    let fill = FillRule::from(cfg.fill);
    let (open_side, close_side) = sides(short);
    let indexes: Vec<HashMap<String, usize>> = bars.iter().map(|b| date_index(b)).collect();
    let mut slippage_bps = Vec::new();
    let mut trade_returns_pct = Vec::new();
    for t in &r.trades {
        let Some(k) = symbols.iter().position(|s| *s == t.symbol) else {
            continue;
        };
        let at = |date: &str, side: Side, raw: f64| {
            let i = *indexes[k].get(date)?;
            signal_slippage(&cfg.costs, fill, side, raw, bars[k], i)
        };
        if let Some((_, bps)) = at(&t.entry_date, open_side, t.entry_price) {
            slippage_bps.push(bps);
        }
        if t.exit_reason == ExitReason::Signal
            && let Some((_, bps)) = at(&t.exit_date, close_side, t.exit_price)
        {
            slippage_bps.push(bps);
        }
        if t.exit_reason != ExitReason::EndOfData {
            trade_returns_pct.push(t.return_pct);
        }
    }
    let wins = trade_returns_pct.iter().filter(|r| **r > 0.0).count();
    BacktestProfile {
        start: r
            .times
            .first()
            .map(|t| backtest::date(*t))
            .unwrap_or_default(),
        end: r
            .times
            .last()
            .map(|t| backtest::date(*t))
            .unwrap_or_default(),
        bars: r.times.len(),
        total_return_pct: m.total_return_pct,
        sharpe: m.sharpe,
        win_rate_pct: (!trade_returns_pct.is_empty())
            .then(|| wins as f64 / trade_returns_pct.len() as f64 * 100.0),
        max_drawdown_pct: m.max_drawdown_pct,
        trades: trade_returns_pct.len(),
        cone: equity_cone(&daily_returns, CONE_HORIZON, SEED),
        trade_returns_pct,
        daily_returns,
        slippage_bps,
        seed: SEED,
        paths: PATHS,
    }
}

// ── Storage: one file per deployment under `shadow/` ──

/// The deployments folder (not created by reading).
fn dir() -> Result<PathBuf> {
    Ok(store::data_dir_location()?.join(DIR))
}

fn path_in(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{}.json", name.to_ascii_lowercase()))
}

fn load_in(dir: &Path, name: &str) -> Result<Option<Deployment>> {
    validate_name(name)?;
    store::load_from(&path_in(dir, name))
}

fn load_all_in(dir: &Path) -> Result<Vec<Deployment>> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for path in entries.filter_map(|e| e.ok().map(|e| e.path())) {
        if path.extension().is_none_or(|x| x != "json") {
            continue;
        }
        match store::load_from::<Option<Deployment>>(&path) {
            Ok(Some(d)) => out.push(d),
            Ok(None) => {}
            Err(e) => eprintln!("  warning: skipping {}: {e:#}", path.display()),
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

fn register_in(dir: &Path, reg: Registration, now: DateTime<Utc>) -> Result<Deployment> {
    let dep = build(reg, now)?;
    store::update_at(&path_in(dir, &dep.name), |slot: &mut Option<Deployment>| {
        if slot.is_some() {
            bail!("A paper deployment named `{}` exists", dep.name);
        }
        *slot = Some(dep.clone());
        Ok(())
    })?;
    Ok(dep)
}

/// Change one deployment under its file lock.
fn update_in<R>(
    dir: &Path,
    name: &str,
    change: impl FnOnce(&mut Deployment) -> Result<R>,
) -> Result<R> {
    validate_name(name)?;
    store::update_at(&path_in(dir, name), |slot: &mut Option<Deployment>| {
        let dep = slot.as_mut().with_context(|| not_found(name))?;
        change(dep)
    })
}

fn not_found(name: &str) -> String {
    format!("No paper deployment named `{name}`. `stockwise sim deploy list` shows them")
}

/// Save a new deployment; refuses a name in use.
pub fn register(reg: Registration, now: DateTime<Utc>) -> Result<Deployment> {
    register_in(&dir()?, reg, now)
}

pub fn load(name: &str) -> Result<Deployment> {
    load_in(&dir()?, name)?.with_context(|| not_found(name))
}

pub fn load_all() -> Result<Vec<Deployment>> {
    load_all_in(&dir()?)
}

/// Whether any deployment is due for a run (the worker checks before it
/// opens a data connection).
pub fn any_due(now: i64) -> bool {
    load_all().is_ok_and(|all| all.iter().any(|d| d.due(now)))
}

pub fn update<R>(name: &str, change: impl FnOnce(&mut Deployment) -> Result<R>) -> Result<R> {
    update_in(&dir()?, name, change)
}

/// Delete a deployment and its paper account.
pub fn remove(name: &str) -> Result<()> {
    validate_name(name)?;
    remove_in(&dir()?, name)
}

/// Under the file lock, so a worker run that has already loaded the
/// deployment saves before the file goes and cannot bring it back. The
/// `.lock` file stays: deleting it while another process waits on it would
/// let a third one take a second lock on a new file.
fn remove_in(dir: &Path, name: &str) -> Result<()> {
    let path = path_in(dir, name);
    let _lock = store::lock(&path)?;
    if !path.exists() {
        bail!(not_found(name));
    }
    std::fs::remove_file(&path).with_context(|| format!("Cannot remove {}", path.display()))?;
    Ok(())
}

// ── Advancing ──

/// What one run did to one deployment.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Advance {
    pub name: String,
    pub new_bars: usize,
    pub new_fills: usize,
    pub through: Option<String>,
    pub live_bars: usize,
    pub equity: f64,
    pub return_percent: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Add the closed bars from `fetched` (symbol, daily bars) and re-derive the
/// paper account. Running it again over the same bars changes nothing.
pub fn apply(dep: &mut Deployment, fetched: &[(String, Bars)], now: i64) -> Result<Advance> {
    let fills_before = dep.book.fills.len();
    let new_bars = fetched
        .iter()
        .map(|(symbol, bars)| dep.ingest(symbol, bars, now))
        .sum();
    dep.book = dep.evaluate()?;
    dep.last_checked = Some(now);
    Ok(Advance {
        name: dep.name.clone(),
        new_bars,
        new_fills: dep.book.fills.len().saturating_sub(fills_before),
        through: dep.book.through.clone(),
        live_bars: dep.book.live_bars,
        equity: dep.equity(),
        return_percent: dep.return_pct(),
        error: None,
    })
}

/// Fetch new daily bars and advance deployments: `only` that one (forced),
/// else every active one that is due (all active ones with `force`).
pub async fn advance(
    src: &impl views::DataSource,
    now: DateTime<Utc>,
    only: Option<&str>,
    force: bool,
) -> Result<Vec<Advance>> {
    advance_in(&dir()?, src, now, only, force).await
}

async fn advance_in(
    dir: &Path,
    src: &impl views::DataSource,
    now: DateTime<Utc>,
    only: Option<&str>,
    force: bool,
) -> Result<Vec<Advance>> {
    let now_ts = now.timestamp();
    let targets: Vec<Deployment> = match only {
        Some(name) => {
            let dep = load_in(dir, name)?.with_context(|| not_found(name))?;
            if dep.status == Status::Stopped {
                bail!("`{name}` is stopped; its paper account is kept as it was");
            }
            vec![dep]
        }
        None => load_all_in(dir)?
            .into_iter()
            .filter(|d| d.status == Status::Active && (force || d.due(now_ts)))
            .collect(),
    };
    let mut out = Vec::with_capacity(targets.len());
    for dep in targets {
        // Fetch outside the file lock; a symbol that fails skips the whole
        // deployment this time, so its symbols never drift apart.
        let mut fetched = Vec::with_capacity(dep.symbols.len());
        let mut error = None;
        for symbol in &dep.symbols {
            let range = fetch_range(dep.last_bar_time(symbol), now_ts);
            match src.chart(symbol, range, INTERVAL).await {
                // As traded: live fills are at real prices.
                Ok(chart) => fetched.push((symbol.clone(), Bars::from_chart(&chart))),
                Err(e) => {
                    error = Some(format!("{symbol}: {e:#}"));
                    break;
                }
            }
        }
        let result = match error {
            Some(e) => Err(anyhow::anyhow!(e)),
            None => update_in(dir, &dep.name, |d| {
                if d.status == Status::Stopped {
                    bail!("stopped");
                }
                apply(d, &fetched, now_ts)
            }),
        };
        out.push(result.unwrap_or_else(|e| Advance {
            name: dep.name.clone(),
            through: dep.book.through.clone(),
            live_bars: dep.book.live_bars,
            equity: dep.equity(),
            return_percent: dep.return_pct(),
            error: Some(format!("{e:#}")),
            ..Advance::default()
        }));
    }
    Ok(out)
}

// ── Drift ──

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Every live metric is inside the backtest's range.
    Ok,
    /// A live metric is outside it on the bad side.
    Degraded,
    /// Fewer than [`MIN_LIVE_BARS`] live bars: no verdict.
    InsufficientData,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Check {
    Ok,
    BelowP05,
    AboveP95,
    NotEnoughData,
}

/// One live metric against the backtest.
#[derive(Debug, Clone, Serialize)]
pub struct MetricDrift {
    pub metric: &'static str,
    pub live: Option<f64>,
    /// The whole backtest's value.
    pub backtest: Option<f64>,
    /// The backtest's range over the live sample's length.
    pub band: Option<Band>,
    pub check: Check,
}

#[derive(Debug, Clone, Serialize)]
pub struct Drift {
    pub name: String,
    pub verdict: Verdict,
    pub through: Option<String>,
    pub live_bars: usize,
    pub live_trades: usize,
    pub signal_fills: usize,
    pub min_bars: usize,
    pub min_trades: usize,
    pub metrics: Vec<MetricDrift>,
    pub reasons: Vec<String>,
    pub seed: u64,
    pub paths: usize,
}

/// Compare the live paper account with the backtest's distribution.
pub fn drift(dep: &Deployment) -> Drift {
    let bt = &dep.backtest;
    let book = &dep.book;
    let n = book.marks.len();
    let mut curve = Vec::with_capacity(n + 1);
    curve.push(dep.capital());
    curve.extend(book.marks.iter().map(|m| money::from_minor(m.equity)));
    let live_return = dep.return_pct();
    let live_sharpe = engine::sharpe(&curve, dep.periods_per_year);
    let live_dd = max_drawdown_pct(&curve);
    let wins: Vec<f64> = book
        .trades
        .iter()
        .map(|t| f64::from(u8::from(t.net_pnl > 0)))
        .collect();
    let live_win = mean(&wins).map(|w| w * 100.0);
    let slips: Vec<f64> = book.fills.iter().filter_map(|f| f.slippage_bps).collect();
    let live_slip = mean(&slips);
    let bt_wins: Vec<f64> = bt
        .trade_returns_pct
        .iter()
        .map(|r| f64::from(u8::from(*r > 0.0)))
        .collect();

    let enough = n >= MIN_LIVE_BARS && bt.daily_returns.len() >= 2;
    let paths = bt.paths.max(1);
    let mut metrics = Vec::new();
    let mut reasons = Vec::new();
    let bands =
        enough.then(|| path_bands(&bt.daily_returns, n, bt.seed, paths, dep.periods_per_year));
    // The registered cone where it reaches; the same bootstrap beyond it.
    let equity_band = bands
        .as_ref()
        .map(|b| bt.cone.get(n - 1).copied().unwrap_or(b.equity));
    let ret_band = equity_band.map(|b| b.map(|m| (m - 1.0) * 100.0));
    metrics.push(judge(
        "return_percent",
        Some(live_return),
        Some(bt.total_return_pct),
        ret_band,
        Bad::Low,
    ));
    metrics.push(judge(
        "sharpe",
        live_sharpe,
        bt.sharpe,
        bands.as_ref().map(|b| b.sharpe),
        Bad::Low,
    ));
    metrics.push(judge(
        "max_drawdown_percent",
        Some(live_dd),
        Some(bt.max_drawdown_pct),
        bands.as_ref().map(|b| b.drawdown),
        Bad::High,
    ));
    let win_band = (enough && wins.len() >= MIN_LIVE_TRADES && bt_wins.len() >= MIN_LIVE_TRADES)
        .then(|| mean_band(&bt_wins, wins.len(), bt.seed, 1, paths).map(|w| w * 100.0));
    metrics.push(judge(
        "win_rate_percent",
        live_win,
        bt.win_rate_pct,
        win_band,
        Bad::Low,
    ));
    let slip_band =
        (enough && slips.len() >= MIN_LIVE_TRADES && bt.slippage_bps.len() >= MIN_LIVE_TRADES)
            .then(|| mean_band(&bt.slippage_bps, slips.len(), bt.seed, 2, paths));
    metrics.push(judge(
        "avg_slippage_bps",
        live_slip,
        mean(&bt.slippage_bps),
        slip_band,
        Bad::High,
    ));

    let verdict = if !enough {
        reasons.push(format!(
            "Not enough live data: {n} of {MIN_LIVE_BARS} live bars. No verdict until then."
        ));
        Verdict::InsufficientData
    } else {
        for m in &metrics {
            let (Some(live), Some(band)) = (m.live, m.band) else {
                continue;
            };
            let label = metric_label(m.metric);
            match m.check {
                Check::BelowP05 => reasons.push(format!(
                    "{label} {} is below the backtest's P05 of {} over {n} bars",
                    fmt_metric(m.metric, live),
                    fmt_metric(m.metric, band.p05)
                )),
                Check::AboveP95 => reasons.push(format!(
                    "{label} {} is above the backtest's P95 of {} over {n} bars",
                    fmt_metric(m.metric, live),
                    fmt_metric(m.metric, band.p95)
                )),
                _ => {}
            }
        }
        if reasons.is_empty() {
            Verdict::Ok
        } else {
            Verdict::Degraded
        }
    };
    Drift {
        name: dep.name.clone(),
        verdict,
        through: book.through.clone(),
        live_bars: n,
        live_trades: wins.len(),
        signal_fills: slips.len(),
        min_bars: MIN_LIVE_BARS,
        min_trades: MIN_LIVE_TRADES,
        metrics,
        reasons,
        seed: bt.seed,
        paths,
    }
}

/// Which side of the band means degradation.
#[derive(Clone, Copy)]
enum Bad {
    Low,
    High,
}

fn judge(
    metric: &'static str,
    live: Option<f64>,
    backtest: Option<f64>,
    band: Option<Band>,
    bad: Bad,
) -> MetricDrift {
    let check = match (live, band) {
        (Some(v), Some(b)) => match bad {
            Bad::Low if v < b.p05 => Check::BelowP05,
            Bad::High if v > b.p95 => Check::AboveP95,
            _ => Check::Ok,
        },
        _ => Check::NotEnoughData,
    };
    MetricDrift {
        metric,
        live,
        backtest,
        band,
        check,
    }
}

pub fn metric_label(metric: &str) -> &'static str {
    match metric {
        "return_percent" => "Return",
        "sharpe" => "Sharpe",
        "max_drawdown_percent" => "Max drawdown",
        "win_rate_percent" => "Win rate",
        "avg_slippage_bps" => "Avg slippage",
        _ => "Metric",
    }
}

/// A metric's value as text: percent, bps or a ratio.
pub fn fmt_metric(metric: &str, v: f64) -> String {
    match metric {
        "return_percent" => format!("{v:+.2}%"),
        "max_drawdown_percent" => format!("-{v:.2}%"),
        "win_rate_percent" => format!("{v:.0}%"),
        "avg_slippage_bps" => format!("{v:.1} bps"),
        _ => format!("{v:.2}"),
    }
}

// ── Bootstrap ──

/// SplitMix64: small, fast, and the same sequence on every platform and
/// release (a library generator may change its algorithm).
struct Rng(u64);

impl Rng {
    /// Stream `stream` of `seed`: path `p` draws the same returns whatever
    /// the horizon, so a band at `n` bars matches the cone at `n`.
    fn new(seed: u64, stream: u64) -> Rng {
        Rng(seed ^ stream.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15))
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `0..n` (`n` > 0).
    fn index(&mut self, n: usize) -> usize {
        ((u128::from(self.next_u64()) * n as u128) >> 64) as usize
    }
}

/// Linear-interpolated percentile `q` (0–1) of sorted values.
fn percentile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let pos = q * (sorted.len() - 1) as f64;
    let (lo, hi) = (pos.floor() as usize, pos.ceil() as usize);
    sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo as f64)
}

fn band(values: &mut [f64]) -> Band {
    values.sort_by(f64::total_cmp);
    Band {
        p05: percentile(values, 0.05),
        p50: percentile(values, 0.50),
        p95: percentile(values, 0.95),
    }
}

fn mean(v: &[f64]) -> Option<f64> {
    (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64)
}

fn returns(curve: &[f64]) -> Vec<f64> {
    curve
        .windows(2)
        .filter(|w| w[0] != 0.0)
        .map(|w| w[1] / w[0] - 1.0)
        .collect()
}

/// Largest fall from a peak, in percent (positive).
fn max_drawdown_pct(curve: &[f64]) -> f64 {
    let mut peak = f64::NEG_INFINITY;
    let mut worst = 0.0_f64;
    for &v in curve {
        peak = peak.max(v);
        if peak > 0.0 {
            worst = worst.max((peak - v) / peak);
        }
    }
    worst * 100.0
}

/// Equity multiple 1..=`horizon` bars ahead: [`PATHS`] paths that draw the
/// backtest's daily returns with replacement.
pub fn equity_cone(daily_returns: &[f64], horizon: usize, seed: u64) -> Vec<Band> {
    if daily_returns.is_empty() {
        return Vec::new();
    }
    let mut cols = vec![Vec::with_capacity(PATHS); horizon];
    for p in 0..PATHS {
        let mut rng = Rng::new(seed, p as u64);
        let mut eq = 1.0;
        for col in &mut cols {
            eq *= 1.0 + daily_returns[rng.index(daily_returns.len())];
            col.push(eq);
        }
    }
    cols.iter_mut().map(|c| band(c)).collect()
}

/// Bootstrap bands of a live sample of `n` bars.
struct PathBands {
    equity: Band,
    sharpe: Band,
    drawdown: Band,
}

fn path_bands(daily_returns: &[f64], n: usize, seed: u64, paths: usize, ppy: f64) -> PathBands {
    let (mut eq, mut sh, mut dd) = (
        Vec::with_capacity(paths),
        Vec::with_capacity(paths),
        Vec::with_capacity(paths),
    );
    let mut curve = Vec::with_capacity(n + 1);
    for p in 0..paths {
        let mut rng = Rng::new(seed, p as u64);
        curve.clear();
        curve.push(1.0);
        let mut v = 1.0;
        for _ in 0..n {
            v *= 1.0 + daily_returns[rng.index(daily_returns.len())];
            curve.push(v);
        }
        eq.push(v);
        sh.push(engine::sharpe(&curve, ppy).unwrap_or(0.0));
        dd.push(max_drawdown_pct(&curve));
    }
    PathBands {
        equity: band(&mut eq),
        sharpe: band(&mut sh),
        drawdown: band(&mut dd),
    }
}

/// Band of the mean of `k` draws from `samples` (stream `tag` of `seed`).
fn mean_band(samples: &[f64], k: usize, seed: u64, tag: u64, paths: usize) -> Band {
    let mut means: Vec<f64> = (0..paths)
        .map(|p| {
            let mut rng = Rng::new(seed, (tag << 32) | p as u64);
            (0..k)
                .map(|_| samples[rng.index(samples.len())])
                .sum::<f64>()
                / k as f64
        })
        .collect();
    band(&mut means)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{ChartData, Indicators, QuoteIndicator, SearchResult};
    use chrono::{Datelike, NaiveDate, TimeZone};

    const LEVEL: &str = "name = \"level\"\n\
        entry = \"close > $high\"\n\
        exit = \"close < $low\"\n\
        [params]\nhigh = 105\nlow = 95\n";

    /// Weekday dates from 2026-01-05 (a Monday), `n` of them.
    fn weekdays(n: usize) -> Vec<NaiveDate> {
        let mut d = NaiveDate::from_ymd_opt(2026, 1, 5).unwrap();
        let mut out = Vec::new();
        while out.len() < n {
            if d.weekday().num_days_from_monday() < 5 {
                out.push(d);
            }
            d = d.succ_opt().unwrap();
        }
        out
    }

    /// NSE daily bars stamped at the 09:15 IST open; each opens 1 below its close.
    fn nse_bars(dates: &[NaiveDate], closes: &[f64]) -> Bars {
        let mut b = Bars::default();
        for (d, c) in dates.iter().zip(closes) {
            b.time.push(
                Utc.from_utc_datetime(&d.and_hms_opt(3, 45, 0).unwrap())
                    .timestamp(),
            );
            b.open.push(c - 1.0);
            b.high.push(c + 1.0);
            b.low.push(c - 2.0);
            b.close.push(*c);
            b.volume.push(1_000);
        }
        b
    }

    /// 10:00 UTC (15:30 IST) on `d`: the NSE close.
    fn close_of(d: NaiveDate) -> DateTime<Utc> {
        Utc.from_utc_datetime(&d.and_hms_opt(10, 0, 0).unwrap())
    }

    fn copy() -> StrategyCopy {
        StrategyCopy {
            name: "level".into(),
            description: String::new(),
            spec: "file:level.toml".into(),
            source: "level.toml".into(),
            toml: LEVEL.into(),
            overrides: Vec::new(),
        }
    }

    /// A deployment registered after the close of the last of `warm` flat
    /// bars, with India delivery costs.
    fn deployment(warm: usize, dates: &[NaiveDate]) -> Deployment {
        let bars = nse_bars(&dates[..warm], &vec![100.0; warm]);
        let def = copy().definition().unwrap();
        let signals = def.compile().unwrap().signals(&bars).unwrap();
        let cfg = SimConfig::single(100_000.0, Fill::NextOpen, CostModel::in_delivery());
        let result = engine::simulate(
            &[Asset {
                symbol: "TEST.NS",
                bars: &bars,
                signals: &signals,
            }],
            &cfg,
        );
        let symbols = vec!["TEST.NS".to_string()];
        build(
            Registration {
                name: "level-test",
                market: Market::In,
                symbols: &symbols,
                currency: Some("INR"),
                strategy: copy(),
                def: &def,
                cfg: &cfg,
                bars: vec![&bars],
                result: &result,
            },
            close_of(dates[warm - 1]) + chrono::Duration::hours(1),
        )
        .unwrap()
    }

    #[test]
    fn registration_keeps_only_closed_bars_as_warm_up() {
        let dates = weekdays(40);
        let dep = deployment(30, &dates);
        assert_eq!(dep.bars[0].time.len(), 30);
        assert_eq!(
            dep.start_date,
            (dates[29] + chrono::Duration::days(1)).to_string()
        );
        assert_eq!(dep.interval, "1d");
        assert_eq!(dep.market, "in");
        assert_eq!(dep.capital, 10_000_000);
        assert_eq!(dep.book, Book::default());
        // The backtest distribution came along, with its cone.
        assert_eq!(dep.backtest.cone.len(), CONE_HORIZON);
        assert_eq!(dep.backtest.seed, SEED);
        assert_eq!(dep.backtest.daily_returns.len(), 30);

        // A bar still trading at registration is left for the live run.
        let bars = nse_bars(&dates[..31], &[100.0; 31]);
        let def = copy().definition().unwrap();
        let signals = def.compile().unwrap().signals(&bars).unwrap();
        let cfg = SimConfig::single(100_000.0, Fill::NextOpen, CostModel::none());
        let r = engine::simulate(
            &[Asset {
                symbol: "TEST.NS",
                bars: &bars,
                signals: &signals,
            }],
            &cfg,
        );
        let symbols = vec!["TEST.NS".to_string()];
        let mid_session = close_of(dates[30]) - chrono::Duration::hours(3);
        let dep = build(
            Registration {
                name: "x",
                market: Market::In,
                symbols: &symbols,
                currency: None,
                strategy: copy(),
                def: &def,
                cfg: &cfg,
                bars: vec![&bars],
                result: &r,
            },
            mid_session,
        )
        .unwrap();
        assert_eq!(dep.bars[0].time.len(), 30);
        assert_eq!(dep.live_after_day, day(bars.time[29]));
    }

    #[test]
    fn evaluation_is_point_in_time_and_fills_at_the_next_open() {
        let dates = weekdays(40);
        let mut dep = deployment(30, &dates);
        // Live closes: day 32 closes above 105 (entry signal), day 36 below
        // 95 (exit signal).
        let mut closes = vec![100.0; 40];
        closes[32] = 110.0;
        closes[33] = 108.0;
        closes[34] = 104.0;
        closes[35] = 100.0;
        closes[36] = 90.0;
        let all = nse_bars(&dates, &closes);

        // Before day 32's close: its bar is still trading, so it is not seen
        // even though the source already returns it (and bars after it).
        let now = close_of(dates[32]) - chrono::Duration::minutes(5);
        let adv = apply(
            &mut dep,
            &[("TEST.NS".into(), all.clone())],
            now.timestamp(),
        )
        .unwrap();
        assert_eq!(adv.new_bars, 2);
        assert_eq!(dep.bars[0].time.len(), 32);
        assert!(dep.book.fills.is_empty() && dep.book.pending.is_empty());

        // After day 32's close the signal is known; it waits for the next open.
        let now = close_of(dates[32]) + chrono::Duration::minutes(5);
        apply(
            &mut dep,
            &[("TEST.NS".into(), all.clone())],
            now.timestamp(),
        )
        .unwrap();
        assert!(dep.book.fills.is_empty());
        assert_eq!(dep.book.pending.len(), 1);
        assert_eq!(dep.book.pending[0].side, OrderSide::Buy);
        assert_eq!(dep.book.pending[0].signal_date, dates[32].to_string());

        // Day 33 closed: filled at day 33's open (t + 1), with slippage and
        // India delivery charges from the backtest's cost model.
        let now = close_of(dates[33]) + chrono::Duration::minutes(5);
        apply(
            &mut dep,
            &[("TEST.NS".into(), all.clone())],
            now.timestamp(),
        )
        .unwrap();
        assert!(dep.book.pending.is_empty());
        let f = &dep.book.fills[0];
        assert_eq!(f.date, dates[33].to_string());
        assert_eq!((f.side, f.opens), (OrderSide::Buy, true));
        assert_eq!(f.price, all.open[33]);
        assert_eq!(
            f.fill_price,
            CostModel::in_delivery().fill_price(Side::Buy, all.open[33])
        );
        assert_eq!(f.signal_close, Some(110.0));
        assert_eq!(dep.book.open.len(), 1);
        assert_eq!(dep.book.open[0].last_close, 108.0);
        assert!(dep.book.costs > 0);

        // A source that returns a bar dated after now: ignored.
        let now = close_of(dates[37]) + chrono::Duration::minutes(5);
        apply(
            &mut dep,
            &[("TEST.NS".into(), all.clone())],
            now.timestamp(),
        )
        .unwrap();
        assert_eq!(dep.bars[0].time.len(), 38);
        assert_eq!(
            dep.book.through.as_deref(),
            Some(dates[37].to_string().as_str())
        );
        // Exit signal at day 36's close, filled at day 37's open.
        let exit = dep.book.fills.last().unwrap();
        assert_eq!((exit.side, exit.opens), (OrderSide::Sell, false));
        assert_eq!(exit.date, dates[37].to_string());
        assert_eq!(exit.price, all.open[37]);
        assert_eq!(exit.reason, "signal");
        assert_eq!(dep.book.trades.len(), 1);
        assert!(dep.book.open.is_empty());
        // Marks cover the live bars only, each at its close.
        assert_eq!(dep.book.marks.len(), 8);
        assert_eq!(dep.book.marks[0].date, dates[30].to_string());
    }

    #[test]
    fn running_twice_over_the_same_bars_changes_nothing() {
        let dates = weekdays(60);
        let mut closes = vec![100.0; 60];
        for (i, c) in closes.iter_mut().enumerate().skip(30) {
            *c = 100.0 + 12.0 * ((i as f64) / 2.0).sin();
        }
        let all = nse_bars(&dates, &closes);
        let now = (close_of(dates[59]) + chrono::Duration::hours(1)).timestamp();

        let mut once = deployment(30, &dates);
        apply(&mut once, &[("TEST.NS".into(), all.clone())], now).unwrap();
        assert!(once.book.fills.len() >= 4, "{:?}", once.book.fills);

        let mut twice = once.clone();
        let adv = apply(&mut twice, &[("TEST.NS".into(), all.clone())], now).unwrap();
        assert_eq!((adv.new_bars, adv.new_fills), (0, 0));
        assert_eq!(
            serde_json::to_string(&twice).unwrap(),
            serde_json::to_string(&once).unwrap()
        );

        // Overlapping windows, bar by bar: the same account, no fill twice.
        let mut stepped = deployment(30, &dates);
        for k in 31..=60 {
            let t = (close_of(dates[k - 1]) + chrono::Duration::hours(1)).timestamp();
            apply(&mut stepped, &[("TEST.NS".into(), all.slice(0..k))], t).unwrap();
            apply(&mut stepped, &[("TEST.NS".into(), all.slice(0..k))], t).unwrap();
        }
        stepped.last_checked = once.last_checked;
        assert_eq!(stepped.book, once.book);
        let mut keys: Vec<(String, bool)> = once
            .book
            .fills
            .iter()
            .map(|f| (f.date.clone(), f.opens))
            .collect();
        keys.dedup();
        assert_eq!(keys.len(), once.book.fills.len());
    }

    #[test]
    fn a_split_restates_the_stored_bars_once() {
        let dates = weekdays(40);
        let mut dep = deployment(30, &dates);
        // 2-for-1: the source now quotes every day at half the price.
        let mut all = nse_bars(&dates, &[100.0; 40]);
        for p in [&mut all.open, &mut all.high, &mut all.low, &mut all.close] {
            p.iter_mut().for_each(|x| *x /= 2.0);
        }
        let now = (close_of(dates[35]) + chrono::Duration::hours(1)).timestamp();
        apply(&mut dep, &[("TEST.NS".into(), all.clone())], now).unwrap();
        assert_eq!(dep.adjustments.len(), 1);
        assert_eq!(dep.adjustments[0].factor, 0.5);
        assert_eq!(dep.adjustments[0].date, dates[29].to_string());
        assert_eq!(dep.bars[0].close, vec![50.0; 36]);
        assert_eq!(dep.bars[0].volume[0], 2_000);
        // Running again finds nothing to restate; a small revision isn't a split.
        apply(&mut dep, &[("TEST.NS".into(), all.clone())], now).unwrap();
        all.close[35] *= 1.02;
        apply(&mut dep, &[("TEST.NS".into(), all)], now).unwrap();
        assert_eq!(dep.adjustments.len(), 1);
        assert_eq!(dep.bars[0].close[35], 50.0);
    }

    #[test]
    fn later_bars_never_change_earlier_fills() {
        let dates = weekdays(70);
        let closes: Vec<f64> = (0..70)
            .map(|i| {
                if i < 30 {
                    100.0
                } else {
                    100.0 + 12.0 * ((i as f64) / 4.0).sin()
                }
            })
            .collect();
        let all = nse_bars(&dates, &closes);
        let mut short = deployment(30, &dates);
        let t = (close_of(dates[49]) + chrono::Duration::hours(1)).timestamp();
        apply(&mut short, &[("TEST.NS".into(), all.slice(0..50))], t).unwrap();
        let mut long = short.clone();
        let t = (close_of(dates[69]) + chrono::Duration::hours(1)).timestamp();
        apply(&mut long, &[("TEST.NS".into(), all.clone())], t).unwrap();
        assert!(long.book.fills.len() > short.book.fills.len());
        assert_eq!(
            long.book.fills[..short.book.fills.len()],
            short.book.fills[..]
        );
        assert_eq!(long.book.marks[..20], short.book.marks[..]);
    }

    /// A deployment whose backtest returned +0.5% and -0.3% on alternate
    /// bars, with a live account that has `live` bar returns.
    fn drifted(live: &[f64]) -> Deployment {
        let mut dep = deployment(30, &weekdays(40));
        let returns: Vec<f64> = (0..400)
            .map(|i| if i % 2 == 0 { 0.005 } else { -0.003 })
            .collect();
        dep.backtest.daily_returns = returns.clone();
        dep.backtest.cone = equity_cone(&returns, CONE_HORIZON, SEED);
        dep.backtest.sharpe = engine::sharpe(
            &std::iter::once(1.0)
                .chain(returns.iter().scan(1.0, |v, r| {
                    *v *= 1.0 + r;
                    Some(*v)
                }))
                .collect::<Vec<_>>(),
            252.0,
        );
        let mut v = dep.capital();
        dep.book.marks = live
            .iter()
            .enumerate()
            .map(|(i, r)| {
                v *= 1.0 + r;
                Mark {
                    date: format!("2026-03-{:02}", i % 28 + 1),
                    equity: money::to_minor(v),
                    invested: 0,
                }
            })
            .collect();
        dep.book.live_bars = live.len();
        dep
    }

    #[test]
    fn drift_flags_a_live_curve_below_the_p05_cone() {
        // Inside the bands: the live account behaves like the backtest.
        let like: Vec<f64> = (0..30)
            .map(|i| if i % 2 == 0 { 0.005 } else { -0.003 })
            .collect();
        let d = drift(&drifted(&like));
        assert_eq!(d.verdict, Verdict::Ok, "{:?}", d.reasons);
        assert!(d.reasons.is_empty());
        let ret = &d.metrics[0];
        assert_eq!(ret.metric, "return_percent");
        assert_eq!(ret.check, Check::Ok);
        let b = ret.band.unwrap();
        assert!(
            b.p05 < ret.live.unwrap() && ret.live.unwrap() < b.p95,
            "{b:?}"
        );
        // No closed trades or signal fills yet: not compared.
        assert_eq!(d.metrics[3].check, Check::NotEnoughData);
        assert_eq!(d.metrics[4].check, Check::NotEnoughData);

        // Steady losses: below the P05 cone, and the drawdown too deep.
        let d = drift(&drifted(&[-0.003; 30]));
        assert_eq!(d.verdict, Verdict::Degraded);
        assert_eq!(d.metrics[0].check, Check::BelowP05);
        assert_eq!(d.metrics[2].check, Check::AboveP95);
        assert!(
            d.reasons[0].contains("below the backtest's P05"),
            "{:?}",
            d.reasons
        );
    }

    #[test]
    fn drift_waits_for_enough_live_bars() {
        let d = drift(&drifted(&[-0.003; MIN_LIVE_BARS - 1]));
        assert_eq!(d.verdict, Verdict::InsufficientData);
        assert!(
            d.reasons[0].starts_with("Not enough live data"),
            "{:?}",
            d.reasons
        );
        assert!(d.metrics.iter().all(|m| m.band.is_none()));
        assert!(d.metrics.iter().all(|m| m.check == Check::NotEnoughData));
        // Before the first live bar.
        let d = drift(&deployment(30, &weekdays(40)));
        assert_eq!((d.verdict, d.live_bars), (Verdict::InsufficientData, 0));
    }

    #[test]
    fn bootstrap_bands_are_deterministic() {
        let returns: Vec<f64> = (0..300)
            .map(|i| ((i * 37 % 23) as f64 - 11.0) / 1_000.0)
            .collect();
        let a = equity_cone(&returns, 60, SEED);
        assert_eq!(a, equity_cone(&returns, 60, SEED));
        assert_ne!(a, equity_cone(&returns, 60, SEED + 1));
        assert!(a.iter().all(|b| b.p05 <= b.p50 && b.p50 <= b.p95));
        // A longer cone starts with the shorter one, and the drift bands at
        // n bars agree with the cone at n.
        let long = equity_cone(&returns, 120, SEED);
        assert_eq!(long[..60], a[..]);
        let pb = path_bands(&returns, 45, SEED, PATHS, 252.0);
        assert_eq!(pb.equity, a[44]);
        let again = path_bands(&returns, 45, SEED, PATHS, 252.0);
        assert_eq!((pb.sharpe, pb.drawdown), (again.sharpe, again.drawdown));
        let m = mean_band(&returns, 10, SEED, 2, PATHS);
        assert_eq!(m, mean_band(&returns, 10, SEED, 2, PATHS));
        // The cone in a registered deployment is this same bootstrap.
        let dep = deployment(30, &weekdays(40));
        assert_eq!(
            dep.backtest.cone,
            equity_cone(&dep.backtest.daily_returns, CONE_HORIZON, SEED)
        );
    }

    #[test]
    fn the_shadow_path_never_reaches_broker_order_code() {
        // The deployment core and its command handlers import only these
        // modules: no broker, no live `trade` command, no daemon.
        const ALLOWED: &[&str] = &[
            "api",
            "backtest",
            "clock",
            "display",
            "market",
            "money",
            "notify",
            "output",
            "shadow",
            "store",
            "value_name",
            "views",
        ];
        const FORBIDDEN: &[&str] = &[
            "brokers",
            "place_order",
            "OrderRequest",
            "trade::",
            "cmd_trade",
            "daemon",
            "simulator",
            "super::",
        ];
        for (file, src) in [
            ("src/shadow.rs", include_str!("shadow.rs")),
            (
                "src/commands/paper_deploy.rs",
                include_str!("commands/paper_deploy.rs"),
            ),
        ] {
            // Production code only: the tests module is last in each file.
            let code = src.split("#[cfg(test)]").next().unwrap();
            let code: String = code
                .lines()
                .map(|l| l.split("//").next().unwrap_or(""))
                .collect::<Vec<_>>()
                .join("\n");
            for bad in FORBIDDEN {
                assert!(!code.contains(bad), "{file} mentions `{bad}`");
            }
            for (i, _) in code.match_indices("crate::") {
                let module: String = code[i + 7..]
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if module.is_empty() {
                    continue; // a `crate::{...}` list, checked below
                }
                assert!(
                    ALLOWED.contains(&module.as_str()),
                    "{file} uses crate::{module}"
                );
            }
            // `use crate::{a, b}` lists.
            for (i, _) in code.match_indices("crate::{") {
                let list = &code[i + 8..];
                let list = &list[..list.find('}').unwrap()];
                for module in list
                    .split(',')
                    .map(|m| m.trim().split("::").next().unwrap())
                {
                    assert!(
                        module.is_empty() || ALLOWED.contains(&module),
                        "{file} uses crate::{module}"
                    );
                }
            }
        }
    }

    #[test]
    fn names_are_checked() {
        for ok in ["rsi-tcs", "A1", "my_strat_2"] {
            assert!(validate_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", "-x", "../x", "a b", "x.json", &"x".repeat(41)] {
            assert!(validate_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_strategy_copy_ignores_later_edits_to_the_file() {
        let dir = std::env::temp_dir().join(format!("sw-shadow-copy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("level.toml");
        std::fs::write(&path, LEVEL).unwrap();
        let spec = format!("file:{}", path.display());
        let overrides = vec![("high".to_string(), 107.0)];
        let def = rules::load(&spec).unwrap().with_params(&overrides).unwrap();
        let copy = StrategyCopy::from_def(&spec, &overrides, &def).unwrap();
        std::fs::write(&path, LEVEL.replace("low = 95", "low = 80")).unwrap();
        let again = copy.definition().unwrap();
        assert_eq!((again.params["high"], again.params["low"]), (107.0, 95.0));
        assert_eq!(
            serde_json::to_value(&again).unwrap(),
            serde_json::to_value(&def).unwrap()
        );
        // Edited between the backtest and the copy: refused.
        assert!(StrategyCopy::from_def(&spec, &overrides, &def).is_err());
        let _ = std::fs::remove_dir_all(&dir);

        // A built-in, by alias.
        let def = rules::load("sma_crossover").unwrap();
        let copy = StrategyCopy::from_def("sma_crossover", &[], &def).unwrap();
        assert_eq!(copy.source, "built-in");
        assert!(copy.toml.contains("crosses_above"));
    }

    #[test]
    fn bar_closes_follow_the_exchange_clock() {
        let d = NaiveDate::from_ymd_opt(2026, 1, 6).unwrap();
        let open = Utc
            .from_utc_datetime(&d.and_hms_opt(3, 45, 0).unwrap())
            .timestamp();
        assert_eq!(
            bar_close("TCS.NS", Market::In, open),
            close_of(d).timestamp()
        );
        // Round-the-clock instruments: the UTC day.
        let midnight = Utc
            .from_utc_datetime(&d.and_hms_opt(0, 0, 0).unwrap())
            .timestamp();
        assert_eq!(
            bar_close("BTC-USD", Market::Crypto, midnight),
            midnight + 86_400
        );
        // Friday's bar: the next one closes on Monday.
        let fri = NaiveDate::from_ymd_opt(2026, 1, 9).unwrap();
        let fri_open = Utc
            .from_utc_datetime(&fri.and_hms_opt(3, 45, 0).unwrap())
            .timestamp();
        let mon = NaiveDate::from_ymd_opt(2026, 1, 12).unwrap();
        assert_eq!(
            next_bar_close("TCS.NS", Market::In, fri_open),
            close_of(mon).timestamp()
        );
        assert_eq!(fetch_range(Some(0), 5 * 86_400), "1mo");
        assert_eq!(fetch_range(Some(0), 100 * 86_400), "6mo");
    }

    #[test]
    fn due_waits_for_the_next_close_and_backs_off() {
        let dates = weekdays(40);
        let mut dep = deployment(30, &dates);
        let next = close_of(dates[30]).timestamp();
        assert!(!dep.due(next - 60));
        assert!(dep.due(next));
        dep.last_checked = Some(next);
        assert!(!dep.due(next + 60));
        assert!(dep.due(next + RECHECK_SECS));
        dep.status = Status::Stopped;
        assert!(!dep.due(next + RECHECK_SECS));
    }

    /// Daily bars served as a Yahoo chart.
    struct Source(Bars);

    impl views::DataSource for Source {
        async fn quotes(&self, _: &[&str]) -> Result<Vec<crate::api::Quote>> {
            Ok(Vec::new())
        }
        async fn chart(&self, _: &str, _: &str, _: &str) -> Result<ChartData> {
            let b = &self.0;
            let some = |v: &[f64]| Some(v.iter().map(|x| Some(*x)).collect());
            Ok(ChartData {
                meta: None,
                events: None,
                timestamp: Some(b.time.clone()),
                indicators: Indicators {
                    quote: vec![QuoteIndicator {
                        open: some(&b.open),
                        high: some(&b.high),
                        low: some(&b.low),
                        close: some(&b.close),
                        volume: Some(b.volume.iter().map(|v| Some(*v)).collect()),
                    }],
                    adjclose: None,
                },
            })
        }
        async fn search(&self, _: &str) -> Result<Vec<SearchResult>> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn remove_waits_for_a_run_that_holds_the_lock() {
        let dir = std::env::temp_dir().join(format!("sw-shadow-rm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let dep = deployment(30, &weekdays(40));
        let path = path_in(&dir, &dep.name);
        store::save_to(&path, &Some(dep.clone())).unwrap();

        // A worker run holds the lock and saves the deployment again before
        // releasing it; the removal waits and then deletes the saved copy.
        let held = store::lock(&path).unwrap();
        let name = dep.name.clone();
        let rm_dir = dir.clone();
        let rm = std::thread::spawn(move || remove_in(&rm_dir, &name));
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!rm.is_finished(), "removal must wait for the lock");
        store::save_to(&path, &Some(dep.clone())).unwrap();
        drop(held);
        rm.join().unwrap().unwrap();
        assert!(load_in(&dir, &dep.name).unwrap().is_none());
        assert!(remove_in(&dir, &dep.name).is_err(), "already gone");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn advance_fetches_saves_and_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("sw-shadow-adv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let dates = weekdays(50);
        let dep = deployment(30, &dates);
        store::save_to(&path_in(&dir, &dep.name), &Some(dep.clone())).unwrap();
        assert!(check_new_in(&dir, "level-test", &copy().definition().unwrap()).is_err());
        assert!(check_new_in(&dir, "other", &copy().definition().unwrap()).is_ok());

        let mut closes = vec![100.0; 50];
        closes[35] = 110.0;
        let src = Source(nse_bars(&dates, &closes));
        let now = close_of(dates[45]) + chrono::Duration::hours(1);
        // Not due yet an hour after registering? It is: bars closed since.
        let first = advance_in(&dir, &src, now, None, false).await.unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].error, None);
        assert_eq!((first[0].new_bars, first[0].new_fills), (16, 1));
        let saved = load_in(&dir, "LEVEL-TEST").unwrap().unwrap();
        assert_eq!(saved.book.fills.len(), 1);
        assert_eq!(saved.book.fills[0].date, dates[36].to_string());

        // Not due again so soon; forced, it finds nothing new.
        assert!(
            advance_in(&dir, &src, now, None, false)
                .await
                .unwrap()
                .is_empty()
        );
        let again = advance_in(&dir, &src, now, Some("level-test"), true)
            .await
            .unwrap();
        assert_eq!((again[0].new_bars, again[0].new_fills), (0, 0));
        assert_eq!(
            load_in(&dir, "level-test").unwrap().unwrap().book,
            saved.book
        );

        // A stopped deployment is never advanced.
        update_in(&dir, "level-test", |d| {
            d.status = Status::Stopped;
            Ok(())
        })
        .unwrap();
        assert!(
            advance_in(&dir, &src, now, Some("level-test"), true)
                .await
                .is_err()
        );
        assert!(
            advance_in(&dir, &src, now, None, true)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(load_all_in(&dir).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
