//! The `cpcv` option of `run_backtest`: the same report as `backtest --cpcv`.

use crate::ToolError;
use crate::tool_error::saying;
use serde_json::{Map, Value};
use stockwise_engine::{CpcvReport, ReplayConfig, TomlStrategySpec, run_cpcv};
use stockwise_types::MarketEvent;

/// Read the optional `cpcv` argument. A non-boolean is an error rather than `false`, so a
/// caller who asked for the overfitting check never gets a result without it.
pub(crate) fn requested(args: &Map<String, Value>) -> Result<bool, ToolError> {
    match args.get("cpcv") {
        None | Some(Value::Null) => Ok(false),
        Some(v) => v
            .as_bool()
            .ok_or_else(|| ToolError::invalid("parameter `cpcv` must be true or false")),
    }
}

/// Cross-validate the parameter neighbourhood of `spec`, read from `strategy`, over `events`.
pub(crate) fn report(
    strategy: &str,
    spec: &TomlStrategySpec,
    earlier: &[MarketEvent],
    events: &[MarketEvent],
    cfg: &ReplayConfig,
) -> Result<CpcvReport, ToolError> {
    run_cpcv(spec, earlier, events, cfg)
        .map_err(saying(format!("cross-validation failed for `{strategy}`")))
}
