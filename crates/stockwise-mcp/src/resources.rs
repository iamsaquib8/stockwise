//! Read-only MCP resources: the server's risk limits and the paper ledger.

use rmcp::ErrorData;
use rmcp::model::{ReadResourceResult, Resource, ResourceContents};
use serde_json::{Value, json};

use crate::server::{DISCLAIMER, McpContext, tool_get_paper_positions};

const RISK_URI: &str = "stockwise://risk/state";
const POSITIONS_URI: &str = "stockwise://paper/positions";
const MIME: &str = "application/json";

pub(crate) fn list() -> Vec<Resource> {
    vec![
        Resource::new(RISK_URI, "risk-state")
            .with_description(
                "Pre-trade risk limits and kill switch this server enforces on paper orders, read \
                 from the settings file now. `error` says why they cannot be read; then only orders \
                 that reduce a position are accepted.",
            )
            .with_mime_type(MIME),
        Resource::new(POSITIONS_URI, "paper-positions")
            .with_description("Cash and open positions in the local paper ledger (paper only).")
            .with_mime_type(MIME),
    ]
}

pub(crate) fn read(ctx: &McpContext, uri: &str) -> Result<ReadResourceResult, ErrorData> {
    let value = match uri {
        RISK_URI => {
            let limits = ctx.limits();
            json!({
                "limits": limits.as_ref().ok(),
                "error": limits.as_ref().err(),
                "backtest_allow_short": ctx.allow_short,
                "disclaimer": DISCLAIMER,
            })
        }
        POSITIONS_URI => positions(ctx).map_err(|e| ErrorData::internal_error(e, None))?,
        _ => {
            return Err(ErrorData::resource_not_found(
                format!("unknown resource `{uri}`"),
                None,
            ));
        }
    };
    Ok(ReadResourceResult::new(vec![
        ResourceContents::text(value.to_string(), uri).with_mime_type(MIME),
    ]))
}

fn positions(ctx: &McpContext) -> Result<Value, String> {
    // Opening the ledger creates it, so a missing one is reported as empty instead.
    let exists = ctx
        .paper_db_path
        .try_exists()
        .map_err(|e| format!("failed to check paper ledger: {e}"))?;
    let mut value = if exists {
        tool_get_paper_positions(ctx)?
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
