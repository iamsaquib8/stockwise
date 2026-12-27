//! `check_signals` and `get_saved_signals`: what `stockwise signal` says, for an AI app. The program hands in
//! the commands' own code, so that both always give the same answers.

use crate::ranges::Part;
use crate::server::{optional_str, required_str};
use crate::{Compared, DISCLAIMER, ToolError};
use serde_json::{Map, Value, json};
use std::sync::Arc;

/// More shares than this make an answer that does not fit a chat.
const MAX_SHARES: usize = 50;

/// What an app asks about signals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskSignals {
    /// What a rule says about shares after their last finished day.
    Check {
        /// A built-in name, or the real path of a strategy file that may be read.
        strategy: String,
        /// The shares, or none when `group` names them.
        symbols: Vec<String>,
        /// A group of shares in the settings.
        group: Option<String>,
        /// The most shares to check.
        most: usize,
        /// Whether to save the answers in the signal log, or why not.
        save: Result<(), &'static str>,
    },
    /// The saved signals, newest first.
    Saved {
        /// Only these shares.
        symbols: Vec<String>,
        /// Only this rule with the settings it has now.
        strategy: Option<String>,
        /// Also those that said HOLD or OUT.
        all: bool,
    },
    /// How the saved signals turned out.
    Score {
        /// Only this rule with the settings it has now.
        strategy: Option<String>,
    },
}

/// Answers [`AskSignals`] with what the commands print with `--json`.
pub type SignalReader = Arc<dyn Fn(AskSignals) -> Compared + Send + Sync>;

fn reader(reader: Option<&SignalReader>) -> Result<&SignalReader, ToolError> {
    reader.ok_or_else(|| ToolError::new("error", "this server cannot check signals"))
}

fn list(args: &Map<String, Value>) -> Result<Vec<String>, ToolError> {
    let Some(raw) = optional_str(args, "symbols") else {
        return Ok(Vec::new());
    };
    let symbols = raw.split(',').map(str::trim).filter(|s| !s.is_empty());
    let symbols: Vec<String> = symbols.map(str::to_string).collect();
    if symbols.is_empty() {
        return Err(ToolError::invalid("no symbols in `symbols`"));
    }
    Ok(symbols)
}

/// The strategy of `args`, if there is one. A file is read only when it may be.
fn strategy(args: &Map<String, Value>) -> Result<Option<String>, ToolError> {
    let named = optional_str(args, "strategy").map(crate::strategy_file::checked);
    named.transpose()
}

fn end(mut answer: Value, note: &str) -> Value {
    answer["note"] = note.into();
    answer["disclaimer"] = DISCLAIMER.into();
    answer
}

/// `check_signals`. With `read_only` nothing is saved in the signal log.
pub(crate) async fn check(
    signals: Option<&SignalReader>,
    args: &Map<String, Value>,
    read_only: bool,
) -> Result<Value, ToolError> {
    let signals = reader(signals)?;
    required_str(args, "strategy")?;
    let strategy = strategy(args)?.unwrap_or_default();
    let (symbols, group) = (list(args)?, optional_str(args, "group"));
    if symbols.is_empty() == group.is_none() {
        return Err(ToolError::invalid("give either `symbols` or `group`"));
    }
    let save = match args.get("save").and_then(Value::as_bool) {
        _ if read_only => Err("because this app is connected for reading only"),
        Some(false) => Err("because the app asked not to"),
        _ => Ok(()),
    };
    let asked = AskSignals::Check {
        strategy,
        symbols,
        group: group.map(str::to_string),
        most: MAX_SHARES,
        save,
    };
    Ok(end(
        signals(asked).await?,
        "This is what a rule that the user chose says, not advice. `hold` is not a signal to buy now. The \
         shares are not in the order of their records, and no share is better than another because of them. \
         Records look better than they were, because shares that failed and left the market are missing.",
    ))
}

/// `get_saved_signals`.
pub(crate) async fn saved(
    signals: Option<&SignalReader>,
    args: &Map<String, Value>,
) -> Result<Value, ToolError> {
    let signals = reader(signals)?;
    let (symbols, strategy) = (list(args)?, strategy(args)?);
    let on = |key: &str| args.get(key).and_then(Value::as_bool) == Some(true);
    if on("score") {
        let extra = ["symbols", "all", "limit", "skip"];
        if let Some(key) = extra.iter().find(|key| args.contains_key(**key)) {
            return Err(ToolError::invalid(format!(
                "a `score` is about all saved signals of a rule: leave out `{key}`"
            )));
        }
        return Ok(end(
            signals(AskSignals::Score { strategy }).await?,
            "This is how signals of rules that the user chose turned out, not advice. Say `verdict_text` with \
             the numbers. A result in the past does not predict the next one.",
        ));
    }
    let part = Part::of(args, 100)?;
    let all = on("all");
    let mut answer = signals(AskSignals::Saved {
        symbols,
        strategy,
        all,
    })
    .await?;
    let rows = answer["signals"].as_array_mut().map(std::mem::take);
    let rows = rows.unwrap_or_default();
    let total = rows.len();
    let (rows, cut) = part.take(rows)?;
    answer["signals"] = rows.into();
    answer["total"] = json!(total);
    answer["cut"] = json!(cut);
    Ok(end(
        answer,
        "These are signals of rules that the user chose, as they were saved on their day, newest first. They are \
         not advice. `not_shown` counts those that said HOLD or OUT; `all` shows them.",
    ))
}
