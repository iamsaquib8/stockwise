//! The user's real shares, for an app that the user allows to read them. The tools exist only then, never
//! over HTTP. They only read, so they are there for a connection that is for reading only too. While they are
//! off nothing here is named, so that an app cannot tell whether there is anything to read.

use crate::ranges::Part;
use crate::server::{optional_str, required_str, schema_obj};
use crate::{Compared, DISCLAIMER, ToolError};
use rmcp::model::{Tool, ToolAnnotations};
use serde_json::{Map, Value, json};
use std::sync::Arc;

/// What an app asks about the user's real shares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskReal {
    /// What is held now.
    Holdings,
    /// The dated trades of one share.
    Trades {
        /// The share as the app named it.
        symbol: String,
    },
    /// What the imported trades earned.
    Returns {
        /// The last day to count, `YYYY-MM-DD`.
        to: Option<String>,
    },
}

/// Reads the user's real shares, for a server whose user has switched that on.
#[derive(Clone)]
pub struct RealShares {
    /// Whether the user still allows it. Asked for each list of tools and each call.
    pub allowed: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Answers without names of persons, client codes, order ids, files or folders, also in errors.
    pub read: Arc<dyn Fn(AskReal) -> Compared + Send + Sync>,
}

/// Names of the tools that exist only when the user switched them on.
pub const TOOL_NAMES: &[&str] = &["get_real_holdings", "get_real_trades", "get_real_returns"];

const NOTE: &str = "These are the user's real shares, which the user allows you to read. Use them only to answer what \
the user asked, and do not save them or pass them on. They are a record of the past, not advice: never tell the user to buy, \
sell or keep a share because of them.";

pub(crate) fn tools() -> Vec<Tool> {
    let hints = || {
        ToolAnnotations::new()
            .read_only(true)
            .destructive(false)
            .idempotent(true)
            .open_world(true)
    };
    vec![
        Tool::new(
            TOOL_NAMES[0],
            "Only reads: the user's REAL shares now, with quantity, cost, value and gain. If `splits` names a share to check or one that is not known, say so. Use it only when the user asks about their real shares; the paper account is get_paper_positions. A record, not advice.",
            schema_obj(json!({}), &[]),
        )
        .with_annotations(hints()),
        Tool::new(
            TOOL_NAMES[1],
            "Only reads: the user's REAL buys and sales of one share with their days, newest first, as traded and not adjusted for later splits. Use it only when the user asks about their real trades; those of the paper account are in get_paper_fills. A record, not advice.",
            schema_obj(
                json!({
                    "symbol": { "type": "string", "description": "One share, such as INFY.NS." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 5000, "description": "Most trades in the answer. Default: 100." },
                    "skip": { "type": "integer", "minimum": 0, "description": "For the next part of a cut answer: the number that `cut` names." }
                }),
                &["symbol"],
            ),
        )
        .with_annotations(hints()),
        Tool::new(
            TOOL_NAMES[2],
            "Only reads: what the user's REAL shares earned after charges, in total and for each share, next to the same money in an index fund. Say the `verdict` with the numbers, also when it is too early to tell, and what is in `left_out` and `notes`. A record of the past, not advice.",
            schema_obj(
                json!({
                    "to": { "type": "string", "description": "Last day to count, YYYY-MM-DD. Default: the last day with a closing price." }
                }),
                &[],
            ),
        )
        .with_annotations(hints()),
    ]
}

pub(crate) async fn call(
    real: &RealShares,
    name: &str,
    args: &Map<String, Value>,
) -> Result<Value, ToolError> {
    let asked = match name {
        "get_real_holdings" => AskReal::Holdings,
        "get_real_trades" => AskReal::Trades {
            symbol: required_str(args, "symbol")?.to_string(),
        },
        _ => AskReal::Returns {
            to: optional_str(args, "to").map(str::to_string),
        },
    };
    let part = Part::of(args, 100)?;
    let mut answer = (real.read)(asked).await?;
    if let Some(trades) = answer.get_mut("trades").and_then(Value::as_array_mut) {
        let trades = std::mem::take(trades);
        let total = trades.len();
        let (trades, cut) = part.take(trades)?;
        answer["trades"] = trades.into();
        answer["total"] = json!(total);
        answer["cut"] = json!(cut);
    }
    answer["about"] = NOTE.into();
    answer["disclaimer"] = DISCLAIMER.into();
    Ok(answer)
}
