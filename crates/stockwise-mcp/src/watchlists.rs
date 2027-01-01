//! MCP tools to list and change the watchlists shared with the terminal desk and the CLI.

use crate::ToolError;
use crate::server::{DISCLAIMER, McpContext, read_only_local, required_str, schema_obj};
use rmcp::model::{Tool, ToolAnnotations};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use stockwise_types::InstrumentId;
use stockwise_types::watchlists::{
    self, Changed, SavedWatchlists, Watchlist, WatchlistError, change,
};
use stockwise_venues::MarketFeed;

/// Canonical names of the watchlist tools.
pub const TOOL_NAMES: &[&str] = &[
    "list_watchlists",
    "create_watchlist",
    "add_to_watchlist",
    "remove_from_watchlist",
    "delete_watchlist",
];

/// Where the MCP server reads and writes watchlists, and the `[[groups]]` of the settings file.
#[derive(Debug, Clone)]
pub struct WatchlistStore {
    /// Path to `watchlists.json`.
    pub path: PathBuf,
    /// `[[groups]]` from `stockwise.toml`, merged until adopted into the file.
    pub settings: Vec<Watchlist>,
}

impl WatchlistStore {
    /// A store pointing at `path` with the given settings groups.
    #[must_use]
    pub fn new(path: PathBuf, settings: Vec<Watchlist>) -> Self {
        Self { path, settings }
    }

    /// A store beside `db_path` (used as an isolated fallback in tests).
    #[must_use]
    pub fn beside(db_path: &Path) -> Self {
        let path = db_path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .map_or_else(watchlists::path, |dir| dir.join(watchlists::FILE_NAME));
        Self {
            path,
            settings: Vec::new(),
        }
    }
}

fn local_write(destructive: bool, idempotent: bool) -> ToolAnnotations {
    ToolAnnotations::new()
        .read_only(false)
        .destructive(destructive)
        .idempotent(idempotent)
        .open_world(false)
}

/// Tool definitions for all watchlist tools.
pub(crate) fn tool_defs() -> Vec<Tool> {
    vec![
        Tool::new(
            "list_watchlists",
            "Only reads: returns all watchlist names and their symbols (from watchlists.json merged with [[groups]] in stockwise.toml). Works with --read-only.",
            schema_obj(json!({}), &[]),
        )
        .with_annotations(read_only_local()),
        Tool::new(
            "create_watchlist",
            "Changes local data: creates a new named watchlist in watchlists.json, optionally with initial symbols. Validates symbols first; does not modify stockwise.toml.",
            schema_obj(
                json!({
                    "name": {
                        "type": "string",
                        "description": "Watchlist name (up to 40 characters, e.g. bse-smallcaps)."
                    },
                    "symbols": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional initial symbols (e.g. [\"SHILCTECH.BO\", \"NETWEB.BO\"])."
                    }
                }),
                &["name"],
            ),
        )
        .with_annotations(local_write(false, false)),
        Tool::new(
            "add_to_watchlist",
            "Changes local data: validates and adds symbols to the end of an existing watchlist in watchlists.json. Returns clear per-symbol errors if any symbol is unrecognized and leaves the watchlist unchanged.",
            schema_obj(
                json!({
                    "name": {
                        "type": "string",
                        "description": "Existing watchlist name."
                    },
                    "symbols": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "description": "Symbols to add (e.g. [\"SHILCTECH.BO\", \"NETWEB.BO\"])."
                    }
                }),
                &["name", "symbols"],
            ),
        )
        .with_annotations(local_write(false, true)),
        Tool::new(
            "remove_from_watchlist",
            "Changes local data: removes symbols from an existing watchlist in watchlists.json.",
            schema_obj(
                json!({
                    "name": {
                        "type": "string",
                        "description": "Existing watchlist name."
                    },
                    "symbols": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "description": "Symbols to remove."
                    }
                }),
                &["name", "symbols"],
            ),
        )
        .with_annotations(local_write(false, true)),
        Tool::new(
            "delete_watchlist",
            "Changes local data: deletes a watchlist from watchlists.json. Does not modify stockwise.toml.",
            schema_obj(
                json!({
                    "name": {
                        "type": "string",
                        "description": "Watchlist name to delete."
                    }
                }),
                &["name"],
            ),
        )
        .with_annotations(local_write(true, false)),
    ]
}

/// Dispatch one of the watchlist tools.
pub(crate) async fn call(
    ctx: &McpContext,
    store: &WatchlistStore,
    name: &str,
    args: &Map<String, Value>,
) -> Result<Value, ToolError> {
    match name {
        "list_watchlists" => list(store),
        "create_watchlist" => create(ctx, store, args).await,
        "add_to_watchlist" => add(ctx, store, args).await,
        "remove_from_watchlist" => remove(store, args),
        "delete_watchlist" => delete(store, args),
        _ => Err(ToolError::invalid(format!(
            "unknown watchlist tool `{name}`"
        ))),
    }
}

fn shown(id: &InstrumentId) -> String {
    if id.venue() == "AUTO" {
        id.symbol().to_string()
    } else {
        id.to_string()
    }
}

fn shown_all(ids: &[InstrumentId]) -> Vec<String> {
    ids.iter().map(shown).collect()
}

fn map_error(err: WatchlistError) -> ToolError {
    match err {
        WatchlistError::NoSuchList { .. }
        | WatchlistError::Exists(_)
        | WatchlistError::BadName { .. }
        | WatchlistError::TooLong { .. } => ToolError::invalid(err.to_string()),
        WatchlistError::Io { .. }
        | WatchlistError::Damaged { .. }
        | WatchlistError::Newer { .. } => ToolError::new("io_error", err.to_string()),
    }
}

fn list(store: &WatchlistStore) -> Result<Value, ToolError> {
    let saved = SavedWatchlists::load(&store.path).map_err(map_error)?;
    let lists = saved.merged(&store.settings);
    let items: Vec<Value> = lists
        .iter()
        .map(|wl| {
            json!({
                "name": wl.name,
                "symbols": shown_all(&wl.symbols),
                "from_settings_file": saved.from_settings_only(&store.settings, &wl.name),
            })
        })
        .collect();
    Ok(json!({
        "file": store.path,
        "watchlists": items,
        "disclaimer": DISCLAIMER,
    }))
}

fn parse_symbols_arg(
    args: &Map<String, Value>,
    required: bool,
) -> Result<Vec<InstrumentId>, ToolError> {
    let Some(raw) = args.get("symbols") else {
        return if required {
            Err(ToolError::invalid(
                "missing required array parameter `symbols`",
            ))
        } else {
            Ok(Vec::new())
        };
    };
    let arr = raw
        .as_array()
        .ok_or_else(|| ToolError::invalid("parameter `symbols` must be an array of strings"))?;
    if required && arr.is_empty() {
        return Err(ToolError::invalid("parameter `symbols` must not be empty"));
    }
    if arr.len() > watchlists::MOST_SYMBOLS {
        return Err(ToolError::invalid(format!(
            "no watchlist was changed; {} symbols given, and a watchlist has {} at most",
            arr.len(),
            watchlists::MOST_SYMBOLS
        )));
    }
    let mut ids = Vec::with_capacity(arr.len());
    let mut bad = Vec::new();
    for item in arr {
        let Some(text) = item.as_str() else {
            bad.push(format!("{item}: must be a string"));
            continue;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            bad.push("empty symbol string".to_string());
            continue;
        }
        match trimmed.parse::<InstrumentId>() {
            Ok(id) => ids.push(id),
            Err(e) => bad.push(format!("`{trimmed}`: {e}")),
        }
    }
    if !bad.is_empty() {
        return Err(ToolError::invalid(format!(
            "no watchlist was changed; invalid symbols: {}",
            bad.join("; ")
        )));
    }
    Ok(InstrumentId::one_per_listing(ids))
}

async fn validate_live(ctx: &McpContext, ids: &[InstrumentId]) -> Result<(), ToolError> {
    let Some(router) = ctx.router.as_ref() else {
        return Ok(());
    };
    let mut bad = Vec::new();
    for id in ids {
        if let Err(err) = router.fetch_quote(id).await {
            bad.push(format!("`{}`: {err}", shown(id)));
        }
    }
    if !bad.is_empty() {
        return Err(ToolError::invalid(format!(
            "no watchlist was changed; unrecognized symbols: {}",
            bad.join("; ")
        )));
    }
    Ok(())
}

fn symbols_reply(
    store: &WatchlistStore,
    name: &str,
    verb: &str,
    changed: &Changed,
) -> Result<Value, ToolError> {
    let saved = SavedWatchlists::load(&store.path).map_err(map_error)?;
    let lists = saved.merged(&store.settings);
    let symbols = lists
        .iter()
        .find(|l| l.name == name)
        .map(|l| shown_all(&l.symbols))
        .unwrap_or_default();
    let unchanged_key = if verb == "removed" {
        "not_in_list"
    } else {
        "already_in_list"
    };
    Ok(json!({
        "watchlist": name,
        verb: shown_all(&changed.done),
        unchanged_key: shown_all(&changed.unchanged),
        "symbols": symbols,
        "file": store.path,
        "disclaimer": DISCLAIMER,
    }))
}

async fn create(
    ctx: &McpContext,
    store: &WatchlistStore,
    args: &Map<String, Value>,
) -> Result<Value, ToolError> {
    let name = required_str(args, "name")?;
    let name = watchlists::check_name(name).map_err(map_error)?;
    let ids = parse_symbols_arg(args, false)?;
    validate_live(ctx, &ids).await?;
    change(&store.path, |saved| {
        saved.create(&store.settings, &name, ids.clone())
    })
    .map_err(map_error)?;
    let changed = Changed {
        done: InstrumentId::one_per_listing(ids),
        unchanged: Vec::new(),
    };
    symbols_reply(store, &name, "created", &changed)
}

async fn add(
    ctx: &McpContext,
    store: &WatchlistStore,
    args: &Map<String, Value>,
) -> Result<Value, ToolError> {
    let name = required_str(args, "name")?;
    let ids = parse_symbols_arg(args, true)?;
    // Verify the list exists and validate only symbols not already in it.
    let saved = SavedWatchlists::load(&store.path).map_err(map_error)?;
    let existing = saved
        .merged(&store.settings)
        .into_iter()
        .find(|l| l.name.eq_ignore_ascii_case(name) || l.name.to_lowercase() == name.to_lowercase())
        .ok_or_else(|| {
            let names: Vec<String> = saved
                .merged(&store.settings)
                .into_iter()
                .map(|l| l.name)
                .collect();
            map_error(WatchlistError::NoSuchList {
                name: name.to_string(),
                names,
            })
        })?;
    let new_ids: Vec<InstrumentId> = ids
        .iter()
        .filter(|id| !existing.symbols.contains(id))
        .cloned()
        .collect();
    let total = existing.symbols.len() + new_ids.len();
    if total > watchlists::MOST_SYMBOLS {
        return Err(map_error(WatchlistError::TooLong {
            name: existing.name,
            count: total,
        }));
    }
    validate_live(ctx, &new_ids).await?;
    let (saved_name, changed) =
        change(&store.path, |saved| saved.add(&store.settings, name, &ids)).map_err(map_error)?;
    symbols_reply(store, &saved_name, "added", &changed)
}

fn remove(store: &WatchlistStore, args: &Map<String, Value>) -> Result<Value, ToolError> {
    let name = required_str(args, "name")?;
    let ids = parse_symbols_arg(args, true)?;
    let (saved_name, changed) = change(&store.path, |saved| {
        saved.remove(&store.settings, name, &ids)
    })
    .map_err(map_error)?;
    symbols_reply(store, &saved_name, "removed", &changed)
}

fn delete(store: &WatchlistStore, args: &Map<String, Value>) -> Result<Value, ToolError> {
    let name = required_str(args, "name")?;
    let removed =
        change(&store.path, |saved| saved.delete(&store.settings, name)).map_err(map_error)?;
    Ok(json!({
        "deleted": removed.name,
        "symbols": shown_all(&removed.symbols),
        "file": store.path,
        "disclaimer": DISCLAIMER,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use stockwise_types::{Currency, RiskLimits};

    fn scratch_store(name: &str, settings: Vec<Watchlist>) -> WatchlistStore {
        let dir = std::env::temp_dir().join(format!(
            "stockwise-mcp-watchlists-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        WatchlistStore::new(dir.join(watchlists::FILE_NAME), settings)
    }

    fn offline_ctx(store: &WatchlistStore) -> McpContext {
        McpContext {
            vault_dir: store.path.parent().unwrap().to_path_buf(),
            paper_db_path: store.path.parent().unwrap().join("paper.db"),
            default_currency: Currency::USD,
            starting_cash: Default::default(),
            charges: Default::default(),
            risk_limits: RiskLimits {
                max_order_notional: rust_decimal_macros::dec!(50000),
                max_position_weight_pct: rust_decimal_macros::dec!(100),
                max_daily_loss: rust_decimal_macros::dec!(10000),
                kill_switch_armed: false,
            },
            risk_source: None,
            test_log: None,
            max_drawdown_pct: None,
            allow_short: false,
            router: None,
        }
    }

    fn map(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[tokio::test]
    async fn full_watchlist_crud_roundtrip() {
        let settings = vec![Watchlist::new("core", vec!["AAPL".parse().unwrap()])];
        let store = scratch_store("crud", settings);
        let ctx = offline_ctx(&store);

        let initial = call(&ctx, &store, "list_watchlists", &Map::new())
            .await
            .unwrap();
        assert_eq!(initial["watchlists"].as_array().unwrap().len(), 1);
        assert_eq!(initial["watchlists"][0]["name"], "core");
        assert_eq!(initial["watchlists"][0]["from_settings_file"], true);

        let created = call(
            &ctx,
            &store,
            "create_watchlist",
            &map(json!({ "name": "bse-smallcaps", "symbols": ["SHILCTECH.BO"] })),
        )
        .await
        .unwrap();
        assert_eq!(created["watchlist"], "bse-smallcaps");
        assert_eq!(created["symbols"], json!(["SHILCTECH.BO"]));

        let added = call(
            &ctx,
            &store,
            "add_to_watchlist",
            &map(json!({ "name": "bse-smallcaps", "symbols": ["NETWEB.BO", "SHILCTECH.BO"] })),
        )
        .await
        .unwrap();
        assert_eq!(added["added"], json!(["NETWEB.BO"]));
        assert_eq!(added["already_in_list"], json!(["SHILCTECH.BO"]));

        let removed = call(
            &ctx,
            &store,
            "remove_from_watchlist",
            &map(json!({ "name": "bse-smallcaps", "symbols": ["SHILCTECH.BO", "MSFT"] })),
        )
        .await
        .unwrap();
        assert_eq!(removed["removed"], json!(["SHILCTECH.BO"]));
        assert_eq!(removed["not_in_list"], json!(["MSFT"]));

        let deleted = call(
            &ctx,
            &store,
            "delete_watchlist",
            &map(json!({ "name": "bse-smallcaps" })),
        )
        .await
        .unwrap();
        assert_eq!(deleted["deleted"], "bse-smallcaps");

        let _ = std::fs::remove_dir_all(store.path.parent().unwrap());
    }

    #[tokio::test]
    async fn invalid_symbol_does_not_modify_watchlist() {
        let store = scratch_store("invalid", vec![]);
        let ctx = offline_ctx(&store);
        let err = call(
            &ctx,
            &store,
            "create_watchlist",
            &map(json!({ "name": "bad", "symbols": ["AAPL", "A:B:C"] })),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "invalid_input");
        assert!(err.message.contains("A:B:C"), "{}", err.message);
        assert!(!store.path.exists());
    }

    #[tokio::test]
    async fn caps_and_deduplicates_symbols_before_validation() {
        let too_many: Vec<Value> = (0..=watchlists::MOST_SYMBOLS)
            .map(|i| json!(format!("S{i}")))
            .collect();
        let store = scratch_store("cap", vec![]);
        let ctx = offline_ctx(&store);
        let err = call(
            &ctx,
            &store,
            "create_watchlist",
            &map(json!({ "name": "huge", "symbols": too_many })),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "invalid_input");
        assert!(
            err.message.contains(&watchlists::MOST_SYMBOLS.to_string()),
            "{}",
            err.message
        );
        assert!(!store.path.exists());

        let deduped = parse_symbols_arg(
            &map(json!({ "symbols": ["TCS.NS", "NSE:TCS", "AAPL", "AAPL"] })),
            true,
        )
        .unwrap();
        assert_eq!(shown_all(&deduped), ["TCS.NS", "AAPL"]);

        // Overflowing MOST_SYMBOLS on add fails before any live quote lookup.
        let full: Vec<Value> = (0..watchlists::MOST_SYMBOLS)
            .map(|i| json!(format!("S{i}")))
            .collect();
        call(
            &ctx,
            &store,
            "create_watchlist",
            &map(json!({ "name": "full", "symbols": full })),
        )
        .await
        .unwrap();
        let err = call(
            &ctx,
            &store,
            "add_to_watchlist",
            &map(json!({ "name": "full", "symbols": ["EXTRA"] })),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "invalid_input");
        assert!(err.message.contains("201"), "{}", err.message);
        let _ = std::fs::remove_dir_all(store.path.parent().unwrap());
    }
}
