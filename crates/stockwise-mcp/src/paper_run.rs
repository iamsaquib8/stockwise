//! `compare_paper_run`: what `stockwise compare` says, for an AI app. The comparison itself is the one of
//! the command, which the program hands in, so that both always give the same numbers.

use crate::server::{optional_str, required_str};
use crate::{DISCLAIMER, ToolError};
use serde_json::{Map, Value, json};
use std::pin::Pin;
use std::sync::Arc;

/// At most this many trades are listed on each side, the newest ones.
const MAX_TRADES: usize = 50;

/// Which runs to compare. What is left out can be anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompareRun {
    /// The strategy as given to `run`, or its name.
    pub strategy: String,
    /// Whether `strategy` is built in or a strategy file that may be read. Else it only names one.
    pub readable: bool,
    /// The symbols that `run` traded.
    pub symbols: Option<Vec<String>>,
    /// The bar size of `run`.
    pub resolution: Option<String>,
    /// The size given to `run`.
    pub size: Option<String>,
    /// Leave out starts before this day.
    pub from: Option<String>,
}

/// The answer to come: an object as `stockwise compare --json` prints it, or why there is none.
pub type Compared = Pin<Box<dyn Future<Output = Result<Value, ToolError>> + Send>>;

/// Compares a paper run with its backtest.
pub type RunComparer = Arc<dyn Fn(CompareRun) -> Compared + Send + Sync>;

pub(crate) async fn compare(
    comparer: Option<&RunComparer>,
    args: &Map<String, Value>,
) -> Result<Value, ToolError> {
    let comparer =
        comparer.ok_or_else(|| ToolError::new("error", "this server cannot compare paper runs"))?;
    let strategy = required_str(args, "strategy")?;
    // The caller may have no other way to read files, so any other file is not opened, and the answer does
    // not say whether it exists. A strategy file that is gone or damaged can still be compared, because
    // `run` has saved its text.
    let readable = crate::strategy_file::checked(strategy).is_ok();
    let text = |key| optional_str(args, key).map(str::to_string);
    let symbols = optional_str(args, "symbols").map(|list| {
        let symbols = list.split(',').map(str::trim).filter(|s| !s.is_empty());
        symbols.map(str::to_string).collect::<Vec<_>>()
    });
    if symbols.as_ref().is_some_and(Vec::is_empty) {
        return Err(ToolError::invalid("no symbols in `symbols`"));
    }
    let asked = CompareRun {
        strategy: strategy.into(),
        readable,
        symbols,
        resolution: text("resolution"),
        size: text("size"),
        from: text("from"),
    };
    let mut answer = comparer(asked).await?;
    let markets = answer.get_mut("markets").and_then(Value::as_array_mut);
    for market in markets.into_iter().flatten() {
        shorten(market);
    }
    if let Some(answer) = answer.as_object_mut() {
        let note = "Paper trading and backtests are simulations. Neither predicts later results.";
        answer.insert("note".into(), note.into());
        answer.insert("disclaimer".into(), DISCLAIMER.into());
    }
    Ok(answer)
}

/// Keep the newest trades of each side, and say how many there are.
fn shorten(market: &mut Value) {
    for side in ["only_run", "only_backtest"] {
        let Some(trades) = market[side].as_array_mut() else {
            continue;
        };
        let count = trades.len();
        trades.drain(..count.saturating_sub(MAX_TRADES));
        market[format!("{side}_count")] = json!(count);
        if count > MAX_TRADES {
            market[format!("{side}_note")] = json!(format!(
                "Only the newest {MAX_TRADES} of {count} are listed. `stockwise compare` lists all."
            ));
        }
    }
}
