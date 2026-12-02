//! One strategy over an index's members (`backtest --universe`).
//!
//! Each member is backtested on its own with the whole capital, as
//! `backtest SYMBOL` would, giving one row per symbol and a summary of the
//! rows (how many made money, beat buy and hold, the median return and
//! Sharpe). The members together are then run as one equal-weight portfolio
//! through the multi-asset engine, as `backtest portfolio` would with
//! `--weights equal --rebalance none`: every member gets a sleeve of
//! capital ÷ members and trades its own signals.
//!
//! The member list is today's. Stocks that left the index (or were delisted)
//! are not in it, so results lean towards survivors.

use super::engine::{self, Asset, Metrics, Rebalance, SimConfig, SimResult, Weights};
use super::rules::StrategyDef;
use super::{Bars, buy_and_hold_pct, date};
use crate::output::CsvRow;
use anyhow::{Context, Result, bail};
use serde::Serialize;

/// One member's own backtest, after costs.
#[derive(Debug, Clone, Serialize)]
pub struct Row {
    pub symbol: String,
    pub start: String,
    pub end: String,
    pub bars: usize,
    pub total_return_percent: f64,
    pub cagr_percent: Option<f64>,
    pub max_drawdown_percent: f64,
    pub sharpe: Option<f64>,
    pub trade_count: usize,
    pub win_rate_percent: Option<f64>,
    pub buy_hold_return_percent: f64,
    pub alpha_percent: f64,
    pub costs_paid: f64,
    pub skipped_entries: usize,
    /// Entry signals the regime filters turned off.
    pub regime_blocked_entries: usize,
}

/// `--universe --csv`: one row per member.
impl CsvRow for Row {
    const COLUMNS: &'static [&'static str] = &[
        "symbol",
        "start",
        "end",
        "bars",
        "total_return_percent",
        "cagr_percent",
        "max_drawdown_percent",
        "sharpe",
        "trade_count",
        "win_rate_percent",
        "buy_hold_return_percent",
        "alpha_percent",
        "costs_paid",
        "skipped_entries",
        "regime_blocked_entries",
    ];
}

/// The rows at a glance.
#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub symbols: usize,
    /// Members whose own backtest made money, in percent of them.
    pub profitable_percent: f64,
    /// Members whose own backtest beat buy and hold, in percent of them.
    pub beat_buy_hold_percent: f64,
    pub median_return_percent: f64,
    pub mean_return_percent: f64,
    pub median_buy_hold_return_percent: f64,
    /// Over members with a Sharpe ratio.
    pub median_sharpe: Option<f64>,
    pub median_max_drawdown_percent: f64,
    pub trade_count: usize,
}

pub struct UniverseRun {
    pub rows: Vec<Row>,
    pub summary: Summary,
    /// All members as one equal-weight portfolio.
    pub portfolio: SimResult,
    /// Buy and hold of every member with the same starting weights.
    pub portfolio_buy_hold_pct: f64,
}

fn median(mut v: Vec<f64>) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let m = v.len() / 2;
    Some(if v.len().is_multiple_of(2) {
        (v[m - 1] + v[m]) / 2.0
    } else {
        v[m]
    })
}

/// Backtest `def` on every member in `data` with the settings in `cfg`
/// (its capital is each member's in the per-symbol rows, and the whole
/// portfolio's).
pub fn run(def: &StrategyDef, data: &[(&str, &Bars)], cfg: &SimConfig) -> Result<UniverseRun> {
    if data.is_empty() {
        bail!("no members with enough price history to backtest");
    }
    let strategy = def.compile()?;
    let mut signals = Vec::with_capacity(data.len());
    let mut rows = Vec::with_capacity(data.len());
    for (symbol, bars) in data {
        let (s, blocked) = strategy
            .signals_counted(bars)
            .with_context(|| format!("signals for {symbol}"))?;
        let r = engine::simulate(
            &[Asset {
                symbol,
                bars,
                signals: &s,
            }],
            cfg,
        );
        let m: Metrics = r.metrics();
        let bh = buy_and_hold_pct(bars).unwrap_or(0.0);
        rows.push(Row {
            symbol: symbol.to_string(),
            start: date(bars.time[0]),
            end: date(bars.time[bars.len() - 1]),
            bars: bars.len(),
            total_return_percent: m.total_return_pct,
            cagr_percent: m.cagr_pct,
            max_drawdown_percent: m.max_drawdown_pct,
            sharpe: m.sharpe,
            trade_count: m.trades,
            win_rate_percent: m.win_rate_pct,
            buy_hold_return_percent: bh,
            alpha_percent: m.total_return_pct - bh,
            costs_paid: m.costs,
            skipped_entries: r.skipped_entries,
            regime_blocked_entries: blocked,
        });
        signals.push(s);
    }

    let n = rows.len() as f64;
    let share = |f: &dyn Fn(&Row) -> bool| rows.iter().filter(|r| f(r)).count() as f64 / n * 100.0;
    let returns: Vec<f64> = rows.iter().map(|r| r.total_return_percent).collect();
    let summary = Summary {
        symbols: rows.len(),
        profitable_percent: share(&|r| r.total_return_percent > 0.0),
        beat_buy_hold_percent: share(&|r| r.alpha_percent > 0.0),
        median_return_percent: median(returns.clone()).unwrap_or(0.0),
        mean_return_percent: returns.iter().sum::<f64>() / n,
        median_buy_hold_return_percent: median(
            rows.iter().map(|r| r.buy_hold_return_percent).collect(),
        )
        .unwrap_or(0.0),
        median_sharpe: median(rows.iter().filter_map(|r| r.sharpe).collect()),
        median_max_drawdown_percent: median(rows.iter().map(|r| r.max_drawdown_percent).collect())
            .unwrap_or(0.0),
        trade_count: rows.iter().map(|r| r.trade_count).sum(),
    };

    let assets: Vec<Asset> = data
        .iter()
        .zip(&signals)
        .map(|((symbol, bars), signals)| Asset {
            symbol,
            bars,
            signals,
        })
        .collect();
    let pcfg = SimConfig {
        weights: Weights::Equal,
        rebalance: Rebalance::None,
        ..cfg.clone()
    };
    let portfolio = engine::simulate(&assets, &pcfg);
    let portfolio_buy_hold_pct = rows.iter().map(|r| r.buy_hold_return_percent).sum::<f64>() / n;
    Ok(UniverseRun {
        rows,
        summary,
        portfolio,
        portfolio_buy_hold_pct,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backtest::costs::CostModel;
    use crate::backtest::engine::Fill;

    fn trend(n: usize, slope: f64) -> Bars {
        let closes: Vec<f64> = (0..n)
            .map(|i| 100.0 + slope * i as f64 + (i as f64 * 0.3).sin() * 4.0)
            .collect();
        Bars::from_closes(&closes)
    }

    #[test]
    fn every_member_alone_and_all_together() {
        let def = StrategyDef::parse(
            r#"entry = "close > sma(10)"
               exit = "close < sma(10)""#,
            "t",
            "t.toml",
        )
        .unwrap();
        let (up, down, flat) = (trend(200, 0.5), trend(200, -0.3), trend(150, 0.0));
        let data = [("UP.NS", &up), ("DOWN.NS", &down), ("FLAT.NS", &flat)];
        let cfg = SimConfig::single(300_000.0, Fill::NextOpen, CostModel::in_delivery());
        let u = run(&def, &data, &cfg).unwrap();

        assert_eq!(u.rows.len(), 3);
        assert_eq!(u.summary.symbols, 3);
        // Each row is the member's own single-symbol backtest.
        let s = def.compile().unwrap().signals(&up).unwrap();
        let alone = engine::simulate(
            &[Asset {
                symbol: "UP.NS",
                bars: &up,
                signals: &s,
            }],
            &cfg,
        )
        .metrics();
        assert_eq!(u.rows[0].total_return_percent, alone.total_return_pct);
        assert_eq!(u.rows[0].trade_count, alone.trades);
        assert_eq!(u.rows[2].bars, 150);
        assert!(u.rows[0].buy_hold_return_percent > 0.0);
        assert!(u.rows[1].buy_hold_return_percent < 0.0);

        // The summary agrees with the rows.
        let made = u
            .rows
            .iter()
            .filter(|r| r.total_return_percent > 0.0)
            .count();
        assert!((u.summary.profitable_percent - made as f64 / 3.0 * 100.0).abs() < 1e-9);
        let mut rets: Vec<f64> = u.rows.iter().map(|r| r.total_return_percent).collect();
        rets.sort_by(f64::total_cmp);
        assert_eq!(u.summary.median_return_percent, rets[1]);
        assert_eq!(
            u.summary.trade_count,
            u.rows.iter().map(|r| r.trade_count).sum::<usize>()
        );

        // The portfolio gives each member a third of the capital.
        assert_eq!(u.portfolio.assets.len(), 3);
        assert!(
            u.portfolio
                .assets
                .iter()
                .all(|a| (a.initial_weight - 1.0 / 3.0).abs() < 1e-12)
        );
        let contrib: f64 = u.portfolio.assets.iter().map(|a| a.contribution_pct).sum();
        assert!((contrib - u.portfolio.metrics().total_return_pct).abs() < 1e-9);
    }

    #[test]
    fn an_empty_universe_is_an_error() {
        let def = crate::backtest::rules::load("sma").unwrap();
        let cfg = SimConfig::single(100_000.0, Fill::NextOpen, CostModel::none());
        assert!(run(&def, &[], &cfg).is_err());
    }

    #[test]
    fn csv_columns_match_the_json_fields() {
        let row = Row {
            symbol: "X.NS".into(),
            start: "2024-01-01".into(),
            end: "2024-06-01".into(),
            bars: 100,
            total_return_percent: 1.0,
            cagr_percent: None,
            max_drawdown_percent: 2.0,
            sharpe: Some(0.5),
            trade_count: 3,
            win_rate_percent: Some(66.7),
            buy_hold_return_percent: 0.5,
            alpha_percent: 0.5,
            costs_paid: 10.0,
            skipped_entries: 0,
            regime_blocked_entries: 0,
        };
        let (missing, extra) = crate::output::missing_columns(&row);
        assert!(
            missing.is_empty() && extra.is_empty(),
            "{missing:?} {extra:?}"
        );
    }
}
