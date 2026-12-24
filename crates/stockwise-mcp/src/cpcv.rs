//! The `cpcv` option of `run_backtest`: the same report as `backtest --cpcv`.

use serde_json::{Map, Value};
use stockwise_engine::{CpcvReport, ReplayConfig, resolve_strategy_spec, run_cpcv};
use stockwise_types::{MarketEvent, Qty};

/// Read the optional `cpcv` argument. A non-boolean is an error rather than `false`, so a
/// caller who asked for the overfitting check never gets a result without it.
pub(crate) fn requested(args: &Map<String, Value>) -> Result<bool, String> {
    match args.get("cpcv") {
        None | Some(Value::Null) => Ok(false),
        Some(v) => v
            .as_bool()
            .ok_or_else(|| "parameter `cpcv` must be true or false".to_string()),
    }
}

/// Cross-validate the parameter neighbourhood of `strategy` over `events`.
pub(crate) fn report(
    strategy: &str,
    qty: Qty,
    earlier: &[MarketEvent],
    events: &[MarketEvent],
    cfg: &ReplayConfig,
) -> Result<CpcvReport, String> {
    resolve_strategy_spec(strategy, qty)
        .and_then(|spec| run_cpcv(&spec, earlier, events, cfg))
        .map_err(|e| format!("cross-validation failed for `{strategy}`: {e}"))
}
