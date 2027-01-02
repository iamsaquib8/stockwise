//! A connection that can look at everything and change nothing but the saved price history and the list of tests. The paper
//! account stays as it is, so an app cannot disturb a strategy that `stockwise run` trades there.

use crate::ToolError;
use crate::orders;
use crate::server::{DISCLAIMER, McpContext, all_tools, saved_positions};
use rmcp::model::{Tool, ToolAnnotations};
use serde_json::{Value, json};
use std::path::Path;
use std::time::UNIX_EPOCH;

/// They change the saved price history, and a test of a strategy needs it. `run_backtest` also adds to the list of tests:
/// one that is not in there would make a later one look better than it is. `check_signals` saves no signal then.
const DOWNLOADS: [&str; 5] = [
    "vault_pull",
    "run_backtest",
    "compare_paper_run",
    "check_signals",
    "get_saved_signals",
];

const POSITIONS: &str = "get_paper_positions";

/// The tools of such a connection. A new tool that changes something is left out unless it is named here.
pub(crate) fn tools() -> Vec<Tool> {
    let mut tools = all_tools();
    tools.retain(|tool| {
        let hints = tool.annotations.as_ref();
        let reads = hints.is_some_and(|hints| hints.read_only_hint == Some(true));
        reads || tool.name == POSITIONS || DOWNLOADS.contains(&tool.name.as_ref())
    });
    for tool in &mut tools {
        // The usual texts send the model to tools that are not there.
        let about = match tool.name.as_ref() {
            POSITIONS => {
                let reads = ToolAnnotations::new().read_only(true).destructive(false);
                tool.annotations = Some(reads.idempotent(true).open_world(false));
                "Only reads: returns the cash, positions and waiting orders of the paper account as last saved. Waiting orders are not checked against current prices. Say how old it is, see `as_of` and `note`."
            }
            "check_signals" => {
                let mut schema = tool.input_schema.as_ref().clone();
                let arguments = schema.get_mut("properties").and_then(Value::as_object_mut);
                arguments.and_then(|arguments| arguments.remove("save"));
                tool.input_schema = schema.into();
                "Changes local data: downloads daily prices, then says what a rule that the user chose says about each share after its last finished day: `enter`, `hold`, `exit`, `out` or `no_answer` with the reason, and how the rule did on that share. Use it for questions such as \"what does my rule say today?\". This connection saves no signals. The output of a rule, not advice: never turn it into \"buy\" or \"sell\", and never rank shares by it."
            }
            "get_paper_fills" => {
                "Only reads: returns saved fills from the paper ledger, optionally for one order_id."
            }
            "preview_order" => {
                "Only reads: runs a PAPER order on a throw-away copy of the paper ledger and says whether it would be accepted. Nothing is saved. This connection cannot place orders."
            }
            _ => continue,
        };
        tool.description = Some(about.into());
    }
    tools
}

/// Why `name` cannot be called, when it is a tool of other connections only.
pub(crate) fn refusal(name: &str) -> Option<ToolError> {
    let elsewhere = all_tools().iter().any(|tool| tool.name == name)
        || crate::staged::TOOL_NAMES.contains(&name);
    if !elsewhere || tools().iter().any(|tool| tool.name == name) {
        return None;
    }
    Some(ToolError::rejected(format!(
        "`{name}` is not available: the user connected this app with --read-only, so it cannot change the \
         paper account, change watchlists, or prepare orders. Nothing was changed. Do not try another way; \
         only the user can connect it without --read-only"
    )))
}

/// The account as saved, and how old that is.
pub(crate) fn positions(ctx: &McpContext) -> Result<Value, ToolError> {
    // Before the account is read, so that it is never called newer than it is.
    let saved = last_change(&ctx.paper_db_path);
    let Some(paper) = orders::look(ctx)? else {
        return Ok(json!({
            "paper_only": true,
            "ledger_exists": false,
            "open_orders": [],
            "cash_balances": [],
            "positions": [],
            "as_of": null,
            "note": "There is no paper account yet.",
            "disclaimer": DISCLAIMER,
        }));
    };
    let mut answer = saved_positions(&paper)?;
    let age = saved.map(|at| age(stockwise_venues::http::now_ts_ns() - at));
    answer["ledger_exists"] = json!(true);
    answer["as_of"] = json!(saved.map(crate::staged::time));
    answer["note"] = json!(format!(
        "This is the paper account as it was last saved{}. This connection only reads: waiting orders were \
         not checked against current prices, and new share splits were not looked up.",
        age.map(|age| format!(", {age} ago")).unwrap_or_default()
    ));
    Ok(answer)
}

/// When something was last written to the account at `path`.
fn last_change(path: &Path) -> Option<i64> {
    // SQLite keeps the `-wal` beside the file itself, not beside a link to it.
    let path = &path.canonicalize().ok()?;
    let mut newest = path.as_os_str().to_owned();
    newest.push("-wal");
    let changed = |path: &Path| {
        let about = path.metadata().ok().filter(|about| about.len() > 0)?;
        let since = about.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
        i64::try_from(since.as_nanos()).ok()
    };
    changed(path).max(changed(Path::new(&newest)))
}

fn age(ns: i64) -> String {
    let minutes = ns.max(0) / 60_000_000_000;
    let (n, unit) = match minutes {
        0 => return "less than a minute".into(),
        1..=119 => (minutes, "minute"),
        120..=2879 => (minutes / 60, "hour"),
        _ => (minutes / 1440, "day"),
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_age_is_said_in_the_unit_that_fits() {
        const MINUTE: i64 = 60_000_000_000;
        for (minutes, said) in [
            (0, "less than a minute"),
            (1, "1 minute"),
            (119, "119 minutes"),
            (120, "2 hours"),
            (3 * 1440, "3 days"),
        ] {
            assert_eq!(age(minutes * MINUTE), said);
        }
        assert_eq!(age(-5), "less than a minute");
    }
}
