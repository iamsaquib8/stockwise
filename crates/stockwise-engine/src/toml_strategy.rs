//! Declarative TOML v2 strategy parser and strategy resolver.

use crate::error::EngineError;
use crate::strategies::{BreakoutStrategy, RsiReversionStrategy, SmaCrossStrategy};
use crate::strategy::Strategy;
use rust_decimal::Decimal;
use serde::Deserialize;
use std::path::Path;
use std::str::FromStr;
use stockwise_types::Qty;

/// Supported built-in declarative strategy kinds for TOML v2 files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StrategyKind {
    /// Fast/slow Simple Moving Average crossover.
    SmaCross,
    /// Wilder RSI mean-reversion.
    RsiReversion,
    /// Donchian-style channel breakout.
    Breakout,
}

/// Strictly validated TOML v2 declarative strategy specification (`deny_unknown_fields`).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TomlStrategySpec {
    /// Strategy name used in reports and order ID prefixes.
    pub name: String,
    /// Strategy family.
    pub kind: StrategyKind,
    /// Exact decimal string for order quantity (e.g. `"1.5"`).
    pub order_qty: String,
    /// Fast SMA period (for `sma_cross`).
    pub fast: Option<usize>,
    /// Slow SMA period (for `sma_cross`).
    pub slow: Option<usize>,
    /// RSI period (for `rsi_reversion`).
    pub period: Option<usize>,
    /// RSI oversold buy threshold (for `rsi_reversion`).
    pub oversold: Option<f64>,
    /// RSI overbought sell threshold (for `rsi_reversion`).
    pub overbought: Option<f64>,
    /// Breakout prior lookback bars (for `breakout`).
    pub lookback: Option<usize>,
}

impl TomlStrategySpec {
    /// Built-in preset of `kind`, with every tunable parameter left at its default.
    fn preset(name: &str, kind: StrategyKind, order_qty: Qty) -> Self {
        Self {
            name: name.into(),
            kind,
            order_qty: order_qty.as_decimal().to_string(),
            fast: None,
            slow: None,
            period: None,
            oversold: None,
            overbought: None,
            lookback: None,
        }
    }

    fn fast(&self) -> usize {
        self.fast.unwrap_or(10)
    }

    fn slow(&self) -> usize {
        self.slow.unwrap_or(30)
    }

    fn period(&self) -> usize {
        self.period.unwrap_or(14)
    }

    fn oversold(&self) -> f64 {
        self.oversold.unwrap_or(30.0)
    }

    fn overbought(&self) -> f64 {
        self.overbought.unwrap_or(70.0)
    }

    fn lookback(&self) -> usize {
        self.lookback.unwrap_or(20)
    }

    /// Effective tunable parameters, e.g. `"fast=10 slow=30"`.
    #[must_use]
    pub fn params_label(&self) -> String {
        match self.kind {
            StrategyKind::SmaCross => format!("fast={} slow={}", self.fast(), self.slow()),
            StrategyKind::RsiReversion => format!(
                "period={} oversold={} overbought={}",
                self.period(),
                self.oversold(),
                self.overbought()
            ),
            StrategyKind::Breakout => format!("lookback={}", self.lookback()),
        }
    }

    /// Bars needed before the strategy can emit its first signal.
    #[must_use]
    pub fn warmup_bars(&self) -> usize {
        match self.kind {
            StrategyKind::SmaCross => self.slow(),
            StrategyKind::RsiReversion => self.period(),
            StrategyKind::Breakout => self.lookback(),
        }
    }

    /// This spec (first) plus the valid parameter sets around it: each window at 0.5x, 1x and
    /// 1.5x (`breakout` also 0.75x, 1.25x and 2x), and RSI thresholds 5 points either side.
    #[must_use]
    pub fn parameter_neighbourhood(&self) -> Vec<Self> {
        let scale = |n: usize, quarters: usize| n.saturating_mul(quarters).div_ceil(4);
        let mut out = vec![self.clone()];
        let mut push = |candidate: Self| {
            let label = candidate.params_label();
            if candidate.clone().build().is_ok() && out.iter().all(|s| s.params_label() != label) {
                out.push(candidate);
            }
        };
        match self.kind {
            StrategyKind::SmaCross => {
                for f in [2, 4, 6] {
                    for s in [2, 4, 6] {
                        push(Self {
                            fast: Some(scale(self.fast(), f)),
                            slow: Some(scale(self.slow(), s)),
                            ..self.clone()
                        });
                    }
                }
            }
            StrategyKind::RsiReversion => {
                for p in [2, 4, 6] {
                    for shift in [-5.0, 0.0, 5.0] {
                        push(Self {
                            period: Some(scale(self.period(), p)),
                            oversold: Some(self.oversold() + shift),
                            overbought: Some(self.overbought() - shift),
                            ..self.clone()
                        });
                    }
                }
            }
            StrategyKind::Breakout => {
                for l in [2, 3, 4, 5, 6, 8] {
                    push(Self {
                        lookback: Some(scale(self.lookback(), l)),
                        ..self.clone()
                    });
                }
            }
        }
        out
    }

    /// Validate and instantiate this declarative spec as a boxed [`Strategy`].
    pub fn build(self) -> Result<Box<dyn Strategy>, EngineError> {
        let trimmed_name = self.name.trim();
        if trimmed_name.is_empty() {
            return Err(EngineError::InvalidStrategySpec(
                "strategy name must not be empty".into(),
            ));
        }
        let qty_dec = Decimal::from_str(self.order_qty.trim()).map_err(|e| {
            EngineError::InvalidStrategySpec(format!(
                "invalid exact decimal order_qty {:?}: {e}",
                self.order_qty
            ))
        })?;
        if qty_dec <= Decimal::ZERO {
            return Err(EngineError::InvalidStrategySpec(format!(
                "order_qty must be strictly positive, got {qty_dec}"
            )));
        }
        let qty = Qty::new(qty_dec);

        match self.kind {
            StrategyKind::SmaCross => {
                let fast = self.fast();
                let slow = self.slow();
                if fast == 0 || slow == 0 || fast >= slow {
                    return Err(EngineError::InvalidStrategySpec(format!(
                        "sma_cross requires 0 < fast < slow, got fast={fast}, slow={slow}"
                    )));
                }
                Ok(Box::new(SmaCrossStrategy::new(
                    trimmed_name,
                    fast,
                    slow,
                    qty,
                )))
            }
            StrategyKind::RsiReversion => {
                let period = self.period();
                let oversold = self.oversold();
                let overbought = self.overbought();
                if period == 0 {
                    return Err(EngineError::InvalidStrategySpec(
                        "rsi_reversion requires period > 0".into(),
                    ));
                }
                if !oversold.is_finite()
                    || !overbought.is_finite()
                    || oversold <= 0.0
                    || overbought >= 100.0
                    || oversold >= overbought
                {
                    return Err(EngineError::InvalidStrategySpec(format!(
                        "rsi_reversion requires 0 < oversold < overbought < 100, got ({oversold}, {overbought})"
                    )));
                }
                Ok(Box::new(RsiReversionStrategy::new(
                    trimmed_name,
                    period,
                    oversold,
                    overbought,
                    qty,
                )))
            }
            StrategyKind::Breakout => {
                let lookback = self.lookback();
                if lookback == 0 {
                    return Err(EngineError::InvalidStrategySpec(
                        "breakout requires lookback > 0".into(),
                    ));
                }
                Ok(Box::new(BreakoutStrategy::new(trimmed_name, lookback, qty)))
            }
        }
    }
}

/// Parse an inline TOML v2 strategy definition into a boxed [`Strategy`].
pub fn parse_toml_strategy(toml_str: &str) -> Result<Box<dyn Strategy>, EngineError> {
    let spec: TomlStrategySpec = toml::from_str(toml_str)?;
    spec.build()
}

fn load_toml_spec(path: &Path) -> Result<TomlStrategySpec, EngineError> {
    let text = std::fs::read_to_string(path).map_err(|source| EngineError::Io {
        path: path.display().to_string(),
        source,
    })?;
    toml::from_str(&text).map_err(|source| EngineError::TomlParse {
        path: path.display().to_string(),
        source,
    })
}

/// Read and parse a TOML v2 strategy definition from `path`.
pub fn load_toml_strategy(path: &Path) -> Result<Box<dyn Strategy>, EngineError> {
    load_toml_spec(path)?.build()
}

/// Resolve a built-in identifier or TOML v2 file path to its declarative spec.
pub fn resolve_strategy_spec(
    spec: &str,
    default_qty: Qty,
) -> Result<TomlStrategySpec, EngineError> {
    let trimmed = spec.trim();
    let (name, kind) = match trimmed {
        "sma-cross" | "sma_cross" => ("sma-cross", StrategyKind::SmaCross),
        "rsi-reversion" | "rsi_reversion" => ("rsi-reversion", StrategyKind::RsiReversion),
        "breakout" => ("breakout", StrategyKind::Breakout),
        _ => return load_toml_spec(Path::new(trimmed)),
    };
    Ok(TomlStrategySpec::preset(name, kind, default_qty))
}

/// Resolve a strategy by built-in identifier or TOML v2 file path.
pub fn resolve_strategy(spec: &str, default_qty: Qty) -> Result<Box<dyn Strategy>, EngineError> {
    resolve_strategy_spec(spec, default_qty)?.build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn resolves_builtin_strategies_and_parses_toml_v2() {
        let s1 = resolve_strategy("sma-cross", Qty::new(dec!(2))).unwrap();
        assert_eq!(s1.name(), "sma-cross");
        let s2 = resolve_strategy("rsi-reversion", Qty::new(dec!(2))).unwrap();
        assert_eq!(s2.name(), "rsi-reversion");
        let s3 = resolve_strategy("breakout", Qty::new(dec!(2))).unwrap();
        assert_eq!(s3.name(), "breakout");

        let parsed = parse_toml_strategy(
            r#"
            name = "my-fast-sma"
            kind = "sma_cross"
            order_qty = "1.25"
            fast = 5
            slow = 15
            "#,
        )
        .unwrap();
        assert_eq!(parsed.name(), "my-fast-sma");

        let rsi = parse_toml_strategy(
            r#"
            name = "my-rsi"
            kind = "rsi_reversion"
            order_qty = "0.5"
            period = 7
            oversold = 25.0
            overbought = 75.0
            "#,
        )
        .unwrap();
        assert_eq!(rsi.name(), "my-rsi");

        let bo = parse_toml_strategy(
            r#"
            name = "my-bo"
            kind = "breakout"
            order_qty = "10"
            lookback = 12
            "#,
        )
        .unwrap();
        assert_eq!(bo.name(), "my-bo");
    }

    #[test]
    fn rejects_unknown_fields_and_invalid_params() {
        let unknown = parse_toml_strategy(
            r#"
            name = "bad"
            kind = "sma_cross"
            order_qty = "1"
            mystery_flag = true
            "#,
        );
        assert!(matches!(unknown, Err(EngineError::TomlInlineParse(_))));

        let bad_periods = parse_toml_strategy(
            r#"
            name = "bad"
            kind = "sma_cross"
            order_qty = "1"
            fast = 20
            slow = 10
            "#,
        );
        assert!(matches!(
            bad_periods,
            Err(EngineError::InvalidStrategySpec(_))
        ));

        let bad_qty = parse_toml_strategy(
            r#"
            name = "bad"
            kind = "breakout"
            order_qty = "0"
            "#,
        );
        assert!(matches!(bad_qty, Err(EngineError::InvalidStrategySpec(_))));

        let bad_rsi = parse_toml_strategy(
            r#"
            name = "bad"
            kind = "rsi_reversion"
            order_qty = "1"
            oversold = 80.0
            overbought = 20.0
            "#,
        );
        assert!(matches!(bad_rsi, Err(EngineError::InvalidStrategySpec(_))));
    }

    #[test]
    fn parameter_neighbourhood_starts_with_base_and_holds_only_valid_unique_sets() {
        for name in ["sma-cross", "rsi-reversion", "breakout"] {
            let base = resolve_strategy_spec(name, Qty::new(dec!(1))).unwrap();
            let sets = base.parameter_neighbourhood();
            assert_eq!(sets[0], base);
            assert!(sets.len() >= 6, "{name}: {}", sets.len());
            let labels: std::collections::BTreeSet<String> =
                sets.iter().map(TomlStrategySpec::params_label).collect();
            assert_eq!(labels.len(), sets.len(), "{name} has duplicate sets");
            assert!(sets.into_iter().all(|s| s.build().is_ok()));
        }

        // fast=1.5x would reach or pass slow=0.5x here, so those pairs are dropped.
        let tight: TomlStrategySpec =
            toml::from_str("name = 't'\nkind = 'sma_cross'\norder_qty = '1'\nfast = 8\nslow = 10")
                .unwrap();
        assert!(
            tight
                .parameter_neighbourhood()
                .iter()
                .all(|s| s.fast() < s.slow())
        );
    }
}
