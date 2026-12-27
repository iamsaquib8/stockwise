//! The MCP resources: the live ones of [`crate::streams`] and the paper ledger. All are read-only.

use rmcp::ErrorData;
use rmcp::model::{ReadResourceResult, Resource, ResourceContents, ResourceTemplate};
use serde_json::{Value, json};

use crate::server::{DISCLAIMER, McpContext, tool_get_paper_positions};
use crate::streams::{BOOK_URI, QUOTES_URI, RISK_URI, RUNS_URI};

const POSITIONS_URI: &str = "stockwise://paper/positions";
const MIME: &str = "application/json";

pub(crate) fn list() -> Vec<Resource> {
    [
        (
            RISK_URI,
            "risk-state",
            "Pre-trade risk limits and kill switch this server enforces on paper orders, read from the \
             settings file now. `error` says why they cannot be read; then only orders that reduce a \
             position are accepted. Subscribe to hear of changes.",
        ),
        (
            POSITIONS_URI,
            "paper-positions",
            "Cash and open positions in the local paper ledger (paper only).",
        ),
        (
            QUOTES_URI,
            "quotes",
            "Last prices of the user's watch list. Add `?symbols=AAPL,INFY.NS` for others. When `late` is \
             true, say so with the price. Subscribe to hear of changes. Market data only, not advice.",
        ),
        (
            RUNS_URI,
            "running-strategies",
            "Strategies that `stockwise run` trades on the paper account now, with their last decision, \
             order and warning. Subscribe to hear of changes.",
        ),
    ]
    .into_iter()
    .map(|(uri, name, about)| {
        Resource::new(uri, name)
            .with_description(about)
            .with_mime_type(MIME)
    })
    .collect()
}

pub(crate) fn templates() -> Vec<ResourceTemplate> {
    vec![
        ResourceTemplate::new(format!("{QUOTES_URI}{{?symbols}}"), "quotes-of")
            .with_description(
                "Last prices of up to 25 symbols, separated by commas, such as AAPL,INFY.NS.",
            )
            .with_mime_type(MIME),
        ResourceTemplate::new(format!("{BOOK_URI}{{symbol}}"), "order-book")
            .with_description(
                "The 10 best bids and asks of a coin on Binance or Coinbase, such as BTCUSDT. Shares \
                 have no order book here, and the answer says so.",
            )
            .with_mime_type(MIME),
    ]
}

/// Whether `uri` is a resource that can only be read.
pub(crate) fn known(uri: &str) -> bool {
    uri == POSITIONS_URI
}

pub(crate) fn unknown(uri: &str) -> ErrorData {
    ErrorData::resource_not_found(format!("unknown resource `{uri}`"), None)
}

pub(crate) fn contents(uri: &str, value: &Value) -> ReadResourceResult {
    ReadResourceResult::new(vec![
        ResourceContents::text(value.to_string(), uri).with_mime_type(MIME),
    ])
}

pub(crate) fn read(ctx: &McpContext, uri: &str) -> Result<ReadResourceResult, ErrorData> {
    if !known(uri) {
        return Err(unknown(uri));
    }
    let value = positions(ctx).map_err(|e| ErrorData::internal_error(e, None))?;
    Ok(contents(uri, &value))
}

fn positions(ctx: &McpContext) -> Result<Value, String> {
    // Opening the ledger creates it, so a missing one is reported as empty instead.
    let exists = ctx
        .paper_db_path
        .try_exists()
        .map_err(|e| format!("failed to check paper ledger: {e}"))?;
    let mut value = if exists {
        tool_get_paper_positions(ctx).map_err(|e| e.message)?
    } else {
        json!({
            "paper_only": true,
            "cash_balances": [],
            "positions": [],
            "disclaimer": DISCLAIMER,
        })
    };
    value["ledger_exists"] = json!(exists);
    Ok(value)
}
