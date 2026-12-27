//! Which files `run_backtest` may read. The caller is an AI app that may have no other way to
//! read files, so this one must not show it any.

use crate::ToolError;
use std::path::Path;
use stockwise_engine::{EngineError, resolve_strategy_spec};
use stockwise_types::Qty;

const MAX_BYTES: u64 = 1 << 20;
const BUILT_IN: &[&str] = &[
    "sma-cross",
    "sma_cross",
    "rsi-reversion",
    "rsi_reversion",
    "breakout",
];

/// `strategy` if it is built in, else the real path of the strategy file it names.
pub(crate) fn checked(strategy: &str) -> Result<String, ToolError> {
    if BUILT_IN.contains(&strategy) {
        return Ok(strategy.to_string());
    }
    let refused = || {
        ToolError::invalid(format!(
            "`{strategy}` is neither a built-in strategy (sma-cross, rsi-reversion, breakout) nor a readable .toml strategy file"
        ))
    };
    let is_toml = |path: &Path| path.extension().is_some_and(|e| e == "toml");
    if !is_toml(Path::new(strategy)) {
        return Err(refused());
    }
    // The real path, because a link or `..` can lead to a file of another kind.
    let real = Path::new(strategy).canonicalize().map_err(|_| refused())?;
    let is_small_file = real
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= MAX_BYTES);
    let path = real.to_str().filter(|_| is_toml(&real) && is_small_file);
    let path = path.ok_or_else(refused)?;
    match resolve_strategy_spec(path, Qty::ZERO) {
        Ok(_) => Ok(path.to_string()),
        Err(EngineError::TomlParse { source, .. }) => Err(ToolError::invalid(format!(
            "`{strategy}` is not a strategy file: {}",
            describe(&source)
        ))),
        Err(EngineError::NewerStrategyFile {
            found, supported, ..
        }) => Err(ToolError::invalid(format!(
            "`{strategy}` has format {found}, but this version of StockWise reads up to {supported}; it has to be updated"
        ))),
        Err(_) => Err(refused()),
    }
}

/// Where the parser stopped and what it wanted there, without what the file says.
fn describe(error: &toml::de::Error) -> String {
    let full = error.to_string();
    let place = full
        .lines()
        .next()
        .and_then(|first| first.strip_prefix("TOML parse error at "))
        .map_or(String::new(), |place| format!("{place}: "));
    let message = error.message();
    let why = if message.starts_with("missing field") {
        message.to_string()
    } else {
        // The part before it can quote a value or a key.
        match message.rsplit_once("expected ") {
            Some((_, wanted)) => format!("expected {wanted}"),
            None => "this cannot be read".to_string(),
        }
    };
    format!("{place}{why}")
}
