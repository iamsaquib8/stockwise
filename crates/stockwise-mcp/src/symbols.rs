//! Symbol search by company name and unknown-symbol match hints matching the CLI.

use crate::ToolError;
use crate::server::{DISCLAIMER, McpContext, read_only_remote, required_str, schema_obj};
use rmcp::model::Tool;
use serde_json::{Map, Value, json};
use stockwise_types::{Currency, InstrumentId};
use stockwise_venues::symbols::{
    MOST_MATCHES, Match, SEARCH_LIMIT, bse_scrip_code, did_you_mean, find_alias, is_bse_listing,
    name_of, names_no_market, normalize_bse_scrip, table_matches, table_matches_for_name,
};
use stockwise_venues::{SearchMatch, VenueError, route_venue};

const MAX_QUERY_CHARS: usize = 100;
const MAX_TOOL_MATCHES: usize = 5;
const SYMBOL_TOOLS: &[&str] = &[
    "get_quote",
    "get_bars",
    "vault_pull",
    "run_backtest",
    "preview_order",
    "place_paper_order",
    "stage_practice_order",
];

#[cfg(not(feature = "personal"))]
const FIND_SYMBOL_DESC: &str = "Only reads: searches Yahoo Finance for symbols matching a company name or ticker and returns up to 5 candidates with symbol, name, exchange and currency. Numeric BSE scrip codes are not mapped directly by Yahoo; search by company name or `.BO` ticker (e.g. RELIANCE.BO). Never picks one for you; pass the exact symbol to other tools.";
#[cfg(feature = "personal")]
const FIND_SYMBOL_DESC: &str = "Only reads: searches Yahoo Finance and AMFI Direct mutual fund schemes for symbols matching a company name, ticker, or scheme code and returns up to 5 candidates with symbol, name, exchange and currency. Numeric BSE scrip codes are not mapped directly by Yahoo; search by company name or `.BO` ticker (e.g. RELIANCE.BO). Never picks one for you; pass the exact symbol to other tools.";

#[cfg(not(feature = "personal"))]
const FIND_SYMBOL_QUERY_DESC: &str = "Company name or partial ticker to search (for example: Infosys, Tata Motors, RELIANCE.BO). Yahoo Finance does not map numeric BSE scrip codes directly.";
#[cfg(feature = "personal")]
const FIND_SYMBOL_QUERY_DESC: &str = "Company name, partial ticker, mutual fund name, or AMFI scheme code to search (for example: Infosys, RELIANCE.BO, 120503). Yahoo Finance does not map numeric BSE scrip codes directly.";

pub(crate) fn tool_def() -> Tool {
    Tool::new(
        "find_symbol",
        FIND_SYMBOL_DESC,
        schema_obj(
            json!({
                "query": {
                    "type": "string",
                    "description": FIND_SYMBOL_QUERY_DESC
                }
            }),
            &["query"],
        ),
    )
    .with_annotations(read_only_remote())
}

fn validate_query(raw: &str) -> Result<&str, ToolError> {
    if raw.chars().any(char::is_control) {
        return Err(ToolError::invalid(
            "parameter `query` must not contain control characters",
        ));
    }
    let query = raw.trim();
    if query.is_empty() {
        return Err(ToolError::invalid("parameter `query` must not be empty"));
    }
    if query.chars().count() > MAX_QUERY_CHARS {
        return Err(ToolError::invalid(format!(
            "parameter `query` is too long (at most {MAX_QUERY_CHARS} characters)"
        )));
    }
    Ok(query)
}

fn match_to_json(found: SearchMatch) -> Option<Value> {
    let id = found.symbol.parse::<InstrumentId>().ok()?;
    let (currency, currency_note) = match id.quote_currency() {
        Ok(cur) => (Some(cur.code().to_string()), None),
        Err(reason) => match found.currency.as_deref() {
            Some(raw) if raw.parse::<Currency>().is_ok() => (
                Some(raw.to_ascii_uppercase()),
                Some(
                    "reported by Yahoo search; confirm with get_quote before placing a paper order"
                        .to_string(),
                ),
            ),
            Some(raw) => (
                None,
                Some(format!(
                    "currency is not known ({reason}; Yahoo search reported `{raw}`) — do not assume one"
                )),
            ),
            None => (
                None,
                Some(format!(
                    "currency is not known ({reason}) — do not assume one"
                )),
            ),
        },
    };
    let mut obj = json!({
        "symbol": found.symbol,
        "name": found.name,
        "exchange": found.exchange,
        "currency": currency,
        "currency_note": currency_note,
    });
    if is_bse_listing(&id)
        && let Some(map) = obj.as_object_mut()
    {
        if let Some(scrip) = bse_scrip_code(&id) {
            map.insert("bse_scrip_code".to_string(), json!(scrip));
        }
        map.insert(
            "bse_note".to_string(),
            json!("BSE listing: verify group (T/XT/Z are delivery-only), price band (5%/10% circuits), and daily turnover before trading."),
        );
    }
    Some(obj)
}

fn looks_like_bse_scrip_query(query: &str) -> bool {
    if normalize_bse_scrip(query).is_some() {
        return true;
    }
    let upper = query.trim().to_ascii_uppercase();
    let without_prefix = upper
        .strip_prefix("BSE:")
        .or_else(|| upper.strip_prefix("BSE_EQ:"))
        .unwrap_or(&upper);
    let stem = without_prefix.strip_suffix(".BO").unwrap_or(without_prefix);
    matches!(stem.len(), 5 | 6) && stem.bytes().all(|b| b.is_ascii_digit())
}

pub(crate) async fn tool_find_symbol(
    ctx: &McpContext,
    args: &Map<String, Value>,
) -> Result<Value, ToolError> {
    let query = validate_query(required_str(args, "query")?)?;
    let router = ctx.router.as_ref().ok_or_else(|| {
        ToolError::offline(
            "cannot search symbols without a connection: live keyless router is not enabled (offline mode)",
        )
    })?;
    let bse_scrip = normalize_bse_scrip(query);
    let search_query = bse_scrip.as_deref().unwrap_or(query);
    let (found, warning) =
        match tokio::time::timeout(SEARCH_LIMIT, router.search_symbols_with_note(search_query))
            .await
        {
            Err(_) => {
                return Err(ToolError::offline(
                    "symbol search timed out after 4 seconds",
                ));
            }
            Ok(Err(err)) => {
                let message = match &err {
                    VenueError::Disconnected(_) | VenueError::Timeout(_) => {
                        format!("symbol search failed (no connection): {err}")
                    }
                    _ => {
                        format!(
                            "symbol search failed: Yahoo search returned no usable answer: {err}"
                        )
                    }
                };
                return Err(ToolError::caused_by(&err, message));
            }
            Ok(Ok(result)) => result,
        };
    let matches: Vec<Value> = found
        .into_iter()
        .filter_map(match_to_json)
        .take(MAX_TOOL_MATCHES)
        .collect();
    let base_note = if matches.is_empty() {
        if looks_like_bse_scrip_query(query) {
            "No matching symbols were found on Yahoo search. Yahoo Finance does not map numeric BSE scrip codes directly; search by company name or use the company's `.BO` ticker (for example: `RELIANCE.BO`)."
        } else {
            "No matching symbols were found. Try another name or check the spelling."
        }
    } else {
        "Pass an exact `symbol` to other tools. This tool never picks a match for you."
    };
    let note = match warning {
        Some(warn) => format!("{warn} {base_note}"),
        None => base_note.to_string(),
    };
    Ok(json!({
        "query": query,
        "count": matches.len(),
        "matches": matches,
        "note": note,
        "disclaimer": DISCLAIMER,
    }))
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '^')
}

fn contains_whole_name(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    haystack.match_indices(needle).any(|(start, _)| {
        let before = &haystack[..start];
        let after = &haystack[start + needle.len()..];
        let prev_ok = match before.chars().next_back() {
            None => true,
            Some('.' | ':') => !before.chars().rev().nth(1).is_some_and(is_word_char),
            Some(c) => !is_word_char(c),
        };
        let next_ok = match after.chars().next() {
            None => true,
            Some('.' | ':') => !after.chars().nth(1).is_some_and(is_word_char),
            Some(c) => !is_word_char(c),
        };
        prev_ok && next_ok
    })
}

fn failing_symbol(tool: &str, args: &Map<String, Value>, err: &ToolError) -> Option<InstrumentId> {
    if let Some(raw) = args.get("symbol").and_then(Value::as_str) {
        return raw.parse::<InstrumentId>().ok();
    }
    if tool == "run_backtest"
        && err.code == "not_found"
        && let Some(list) = args.get("symbols").and_then(Value::as_str)
    {
        let ids: Vec<InstrumentId> = list
            .split(',')
            .filter_map(|s| s.trim().parse::<InstrumentId>().ok())
            .collect();
        return ids
            .iter()
            .find(|id| contains_whole_name(&err.message, &id.to_string()))
            .or_else(|| {
                ids.iter()
                    .find(|id| contains_whole_name(&err.message, id.symbol()))
            })
            .cloned();
    }
    None
}

async fn search_hints(ctx: &McpContext, query: &str, typed: Option<&InstrumentId>) -> Vec<Match> {
    let Ok(query) = validate_query(query) else {
        return Vec::new();
    };
    let Some(router) = &ctx.router else {
        return Vec::new();
    };
    let Ok(Ok(found)) = tokio::time::timeout(SEARCH_LIMIT, router.search_symbols(query)).await
    else {
        return Vec::new();
    };
    found
        .into_iter()
        .filter(|m| {
            m.symbol
                .parse::<InstrumentId>()
                .is_ok_and(|id| Some(&id) != typed)
        })
        .take(MOST_MATCHES)
        .map(|m| {
            // Match the CLI: typed alone, an alias like `TCS` means the Indian share.
            let symbol = match find_alias(&m.symbol) {
                Some(_) => format!("AUTO:{}", m.symbol),
                None => m.symbol,
            };
            Match {
                symbol,
                name: m.name.unwrap_or_default(),
            }
        })
        .collect()
}

/// Append CLI-matching `(did you mean ...?)` hints when a symbol tool fails because a symbol is
/// unknown or ambiguous. Leaves all other errors untouched and never picks a match.
pub(crate) async fn enrich_error(
    ctx: &McpContext,
    tool: &str,
    args: &Map<String, Value>,
    err: ToolError,
) -> ToolError {
    if !SYMBOL_TOOLS.contains(&tool) {
        return err;
    }
    let Some(id) = failing_symbol(tool, args, &err) else {
        if err.code != "invalid_input" {
            return err;
        }
        let Some(raw) = args.get("symbol").and_then(Value::as_str) else {
            return err;
        };
        if !raw.trim().contains(char::is_whitespace) || raw.contains(':') {
            return err;
        }
        let mut matches = table_matches_for_name(raw);
        if matches.is_empty()
            && let Ok(query) = validate_query(raw)
        {
            matches = search_hints(ctx, query, None).await;
        }
        return if matches.is_empty() {
            err
        } else {
            err.reworded(|msg| format!("{msg} {}", did_you_mean(&matches)))
        };
    };
    if route_venue(&id) != "yahoo" {
        return err;
    }
    let unknown_market = err.code == "invalid_input"
        && names_no_market(&id)
        && err.message.contains("quote currency");
    if err.code != "not_found" && !unknown_market {
        return err;
    }
    let mut matches = table_matches(&id);
    if matches.is_empty() {
        matches = search_hints(ctx, name_of(&id), Some(&id)).await;
    }
    if matches.is_empty() {
        err
    } else {
        err.reworded(|msg| format!("{msg} {}", did_you_mean(&matches)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list_args(symbols: &str) -> Map<String, Value> {
        let mut map = Map::new();
        map.insert("symbols".to_string(), json!(symbols));
        map
    }

    #[test]
    fn failing_symbol_matches_whole_names_with_venue_before_bare_words() {
        for single in ["A", "F", "T", "V"] {
            let args = list_args(&format!("{single},SUZLON"));
            let err = ToolError::new(
                "not_found",
                "failed to fetch 1d bars for AUTO:SUZLON: not found: Yahoo 404",
            );
            assert_eq!(
                failing_symbol("run_backtest", &args, &err).map(|id| id.to_string()),
                Some("AUTO:SUZLON".to_string()),
                "{single},SUZLON"
            );

            let bare_err = ToolError::new("not_found", "NOT FOUND: SUZLON CALLED UNKNOWN");
            assert_eq!(
                failing_symbol("run_backtest", &args, &bare_err).map(|id| id.to_string()),
                Some("AUTO:SUZLON".to_string()),
                "{single},SUZLON bare"
            );
        }

        // Full venue-qualified name wins across the whole list before any bare symbol word.
        let args = list_args("A,SUZLON");
        let err = ToolError::new("not_found", "no data for AUTO:SUZLON (note: A is fine)");
        assert_eq!(
            failing_symbol("run_backtest", &args, &err).map(|id| id.to_string()),
            Some("AUTO:SUZLON".to_string())
        );

        // Dotted and venue-prefixed symbols do not let a shorter prefix match.
        let dotted_args = list_args("F,F.NS");
        let dotted_err = ToolError::new("not_found", "no data for F.NS: not found");
        assert_eq!(
            failing_symbol("run_backtest", &dotted_args, &dotted_err).map(|id| id.to_string()),
            Some("AUTO:F.NS".to_string())
        );

        let venue_args = list_args("AUTO:HDFC,NSE:HDFC");
        let venue_err = ToolError::new("not_found", "failed for NSE:HDFC.");
        assert_eq!(
            failing_symbol("run_backtest", &venue_args, &venue_err).map(|id| id.to_string()),
            Some("NSE:HDFC".to_string())
        );
        let other_venue_args = list_args("AUTO:HDFC");
        assert_eq!(
            failing_symbol("run_backtest", &other_venue_args, &venue_err),
            None
        );

        // A standalone one-letter symbol still matches when it is the failing symbol.
        let one_err = ToolError::new("not_found", "failed to fetch 1d bars for A: not found");
        assert_eq!(
            failing_symbol("run_backtest", &list_args("A,SUZLON"), &one_err)
                .map(|id| id.to_string()),
            Some("AUTO:A".to_string())
        );
    }
}
