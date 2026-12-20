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
#[derive(Debug, Clone, Deserialize)]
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
                let fast = self.fast.unwrap_or(10);
                let slow = self.slow.unwrap_or(30);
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
                let period = self.period.unwrap_or(14);
                let oversold = self.oversold.unwrap_or(30.0);
                let overbought = self.overbought.unwrap_or(70.0);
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
                let lookback = self.lookback.unwrap_or(20);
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

/// Read and parse a TOML v2 strategy definition from `path`.
pub fn load_toml_strategy(path: &Path) -> Result<Box<dyn Strategy>, EngineError> {
    let text = std::fs::read_to_string(path).map_err(|source| EngineError::Io {
        path: path.display().to_string(),
        source,
    })?;
    let spec: TomlStrategySpec =
        toml::from_str(&text).map_err(|source| EngineError::TomlParse {
            path: path.display().to_string(),
            source,
        })?;
    spec.build()
}

/// Resolve a strategy by built-in identifier or TOML v2 file path.
pub fn resolve_strategy(spec: &str, default_qty: Qty) -> Result<Box<dyn Strategy>, EngineError> {
    let trimmed = spec.trim();
    match trimmed {
        "sma-cross" | "sma_cross" => Ok(Box::new(SmaCrossStrategy::default_with_qty(default_qty))),
        "rsi-reversion" | "rsi_reversion" => Ok(Box::new(RsiReversionStrategy::default_with_qty(
            default_qty,
        ))),
        "breakout" => Ok(Box::new(BreakoutStrategy::default_with_qty(default_qty))),
        _ => load_toml_strategy(Path::new(trimmed)),
    }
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
}
