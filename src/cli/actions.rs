//! `stockwise actions`: read-only calendar of upcoming splits, bonus issues, rights, buybacks,
//! and SEC Form 8-K filing hints.
//!
//! Strictly read-only: never opens the paper database, never calls `book_split`, and never
//! mutates holdings, `holding-splits.json`, `stockwise.toml`, orders, positions, or cash.

use super::config::WorkspaceConfig;
use super::holdings;
use super::{OutputFormat, csv_escape};
use anyhow::Result;
use chrono::{Duration, Utc};
use serde_json::json;
use std::collections::BTreeSet;
use stockwise_engine::actions::{active_on, cache_path, load_cache, manual_paths, save_cache};
use stockwise_types::{InstrumentId, UpcomingAction, folders};
use stockwise_venues::OsKeyring;
use stockwise_venues::actions::{
    ActionQuery, SourceState, SourceStatus, default_sources, fetch_all,
};

/// Default lookahead horizon in calendar days.
pub(super) const DEFAULT_DAYS: u32 = 90;

/// Deduplicated default symbol universe from `stockwise.toml` lots/watchlists and read-only
/// imported holdings snapshots.
pub(super) fn resolve_universe(
    cfg: &WorkspaceConfig,
    explicit: Option<&[String]>,
) -> Vec<InstrumentId> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let mut push_id = |id: &InstrumentId| {
        let canon = id.canonical();
        if seen.insert(canon.to_string()) {
            out.push(canon);
        }
    };

    if let Some(list) = explicit.filter(|l| !l.is_empty()) {
        for sym in list {
            if let Ok(id) = sym.trim().parse::<InstrumentId>() {
                push_id(&id);
            }
        }
        return out;
    }

    for lot in &cfg.lots {
        push_id(&lot.symbol);
    }
    for group in &cfg.groups {
        for sym in &group.watch {
            push_id(sym);
        }
    }
    if let Ok(imported) = holdings::saved_symbols() {
        for sym in imported {
            if let Ok(id) = sym.trim().parse::<InstrumentId>() {
                push_id(&id);
            }
        }
    }
    out
}

pub(super) fn format_csv(actions: &[UpcomingAction]) -> String {
    let mut out = String::from(
        "symbol,kind,ex_date,record_date,payable_date,filed_date,terms,sources,single_source,disputed,url\n",
    );
    for a in actions {
        let ex = a.ex_date.map(|d| d.to_string()).unwrap_or_default();
        let rec = a.record_date.map(|d| d.to_string()).unwrap_or_default();
        let pay = a.payable_date.map(|d| d.to_string()).unwrap_or_default();
        let filed = a.filed_date.map(|d| d.to_string()).unwrap_or_default();
        let terms = a
            .terms
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default();
        let sources = a
            .sources
            .iter()
            .map(|s| s.source.as_str())
            .collect::<Vec<_>>()
            .join("|");
        let url = a
            .sources
            .iter()
            .find_map(|s| s.url.as_deref())
            .unwrap_or_default();
        out.push_str(&format!(
            "{},{},{},{},{},{},{},{},{},{},{}\n",
            csv_escape(&a.instrument.to_string()),
            csv_escape(a.kind.label()),
            ex,
            rec,
            pay,
            filed,
            csv_escape(&terms),
            csv_escape(&sources),
            a.single_source,
            a.disputed,
            csv_escape(url),
        ));
    }
    out
}

pub(super) fn format_json(
    actions: &[UpcomingAction],
    statuses: &[SourceStatus],
    universe: &[InstrumentId],
    days: u32,
    offline: bool,
    include_past: bool,
) -> serde_json::Value {
    let symbols: Vec<String> = universe.iter().map(ToString::to_string).collect();
    json!({
        "universe": symbols,
        "days": days,
        "offline": offline,
        "include_past": include_past,
        "actions": actions,
        "sources": statuses,
    })
}

fn format_human(
    actions: &[UpcomingAction],
    statuses: &[SourceStatus],
    universe: &[InstrumentId],
    days: u32,
    offline: bool,
) -> String {
    let mut out = String::new();
    if universe.is_empty() {
        out.push_str("No symbols configured or passed via --symbols.\n");
    } else if actions.is_empty() {
        out.push_str(&format!(
            "No upcoming corporate actions found for {} symbol(s) within {days} days{}.\n",
            universe.len(),
            if offline { " (offline)" } else { "" }
        ));
    } else {
        out.push_str(&format!(
            "{:<18} {:<15} {:<12} {:<12} {:<18} {}\n",
            "SYMBOL", "KIND", "EX-DATE", "RECORD", "TERMS", "SOURCES"
        ));
        for a in actions {
            let ex = a
                .ex_date
                .or(a.filed_date)
                .map(|d| d.to_string())
                .unwrap_or_else(|| "-".into());
            let ex_col = if a.ex_date.is_none() && a.filed_date.is_some() {
                format!("{ex}*")
            } else {
                ex
            };
            let rec = a
                .record_date
                .map(|d| d.to_string())
                .unwrap_or_else(|| "-".into());
            let terms = a
                .terms
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| "-".into());
            let mut src_names = a
                .sources
                .iter()
                .map(|s| s.source.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            if a.single_source {
                src_names.push_str(" [single-source]");
            }
            if a.disputed {
                src_names.push_str(" [disputed]");
            }
            out.push_str(&format!(
                "{:<18} {:<15} {:<12} {:<12} {:<18} {}\n",
                a.instrument.symbol(),
                a.kind.label(),
                ex_col,
                rec,
                terms,
                src_names
            ));
        }
        if actions
            .iter()
            .any(|a| a.ex_date.is_none() && a.filed_date.is_some())
        {
            out.push_str("* filing date (SEC Form 8-K hint)\n");
        }
    }

    if !statuses.is_empty() {
        let mut parts = Vec::new();
        for s in statuses {
            let label = match &s.outcome {
                SourceState::Ok => format!("{}={} ok", s.source, s.count),
                SourceState::Cached => format!("{}={} cached", s.source, s.count),
                SourceState::NotConfigured { .. } => format!("{}=off", s.source),
                SourceState::Error { message } => format!("{}=err({})", s.source, message),
            };
            parts.push(label);
        }
        out.push_str(&format!("\nSources: {}\n", parts.join("  ")));
    }
    out
}

/// Run `stockwise actions`.
pub(super) async fn run(
    cfg: &WorkspaceConfig,
    symbols: Option<&[String]>,
    days: u32,
    offline: bool,
    include_past: bool,
    format: OutputFormat,
) -> Result<()> {
    let universe = resolve_universe(cfg, symbols);
    let now = Utc::now();
    let now_ns = now.timestamp_nanos_opt().unwrap_or(0);
    let today = now.date_naive();
    let from = if include_past {
        today - Duration::days(365)
    } else {
        today - Duration::days(30)
    };
    let to = today + Duration::days(i64::from(days));
    let query = ActionQuery {
        symbols: universe.clone(),
        from,
        to,
        now_ns,
    };

    let cpath = cache_path();
    let mut cache = cpath.as_deref().map(load_cache).unwrap_or_default();
    let cache_dir = folders::cache_dir().unwrap_or_else(|| folders::data_dir().join("cache"));
    let keyring = OsKeyring;
    let sources = default_sources(
        &keyring,
        cfg.sec_contact.as_deref(),
        &cache_dir,
        manual_paths(),
    );

    let report = fetch_all(&sources, &query, &mut cache, offline).await;
    if !offline && let Some(path) = cpath.as_deref() {
        let _ = save_cache(path, &cache);
    }

    let horizon = if include_past {
        None
    } else {
        Some(i64::from(days))
    };
    let visible = active_on(report.actions, now_ns, include_past, horizon);

    match format {
        OutputFormat::Human => print!(
            "{}",
            format_human(&visible, &report.statuses, &universe, days, offline)
        ),
        OutputFormat::Json => {
            let value = format_json(
                &visible,
                &report.statuses,
                &universe,
                days,
                offline,
                include_past,
            );
            println!("{}", serde_json::to_string_pretty(&value)?);
        }
        OutputFormat::Csv => print!("{}", format_csv(&visible)),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::config::WorkspaceConfig;
    use chrono::NaiveDate;
    use rust_decimal_macros::dec;
    use stockwise_engine::PaperBackplane;
    use stockwise_types::{ActionKind, ActionTerms, SourceRef};

    fn sample_action() -> UpcomingAction {
        UpcomingAction {
            instrument: "AAPL".parse::<InstrumentId>().unwrap().canonical(),
            kind: ActionKind::Split,
            ex_date: Some(NaiveDate::from_ymd_opt(2027, 2, 10).unwrap()),
            record_date: Some(NaiveDate::from_ymd_opt(2027, 2, 9).unwrap()),
            payable_date: None,
            filed_date: None,
            terms: Some(ActionTerms::Ratio {
                new: dec!(4),
                old: dec!(1),
            }),
            sources: vec![SourceRef {
                source: "manual".into(),
                url: Some("https://example.com/split".into()),
                fetched_at_ns: 1234,
                note: None,
            }],
            single_source: true,
            disputed: false,
            fetched_at_ns: 1234,
        }
    }

    #[test]
    fn json_and_csv_outputs_use_snake_case_and_expected_columns() {
        let actions = vec![sample_action()];
        let statuses = vec![SourceStatus {
            source: "manual".into(),
            market: "local".into(),
            outcome: SourceState::Ok,
            count: 1,
            fetched_at_ns: Some(1234),
            cache_ttl_secs: 0,
        }];
        let universe = vec!["AAPL".parse::<InstrumentId>().unwrap().canonical()];

        let json_val = format_json(&actions, &statuses, &universe, 90, true, false);
        assert_eq!(json_val["include_past"], false);
        assert_eq!(json_val["actions"][0]["single_source"], true);
        assert_eq!(json_val["sources"][0]["state"], "ok");

        let csv = format_csv(&actions);
        assert!(csv.starts_with(
            "symbol,kind,ex_date,record_date,payable_date,filed_date,terms,sources,single_source,disputed,url\n"
        ));
        assert!(csv.contains("AUTO:AAPL,split,2027-02-10,2027-02-09,,"));
        assert!(csv.contains("4 for 1,manual,true,false,https://example.com/split"));
    }

    #[tokio::test]
    async fn actions_run_never_mutates_paper_db_holdings_or_holding_splits() {
        let dir = std::env::temp_dir().join(format!(
            "stockwise-actions-ro-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();

        // Seed a paper DB and sentinel files.
        let paper_db = dir.join("paper.db");
        let _paper = PaperBackplane::open(&paper_db).unwrap();
        let holdings_file = dir.join("groww.json");
        let splits_file = dir.join("holding-splits.json");
        let paper_before = std::fs::read(&paper_db).unwrap();
        std::fs::write(&holdings_file, r#"{"sentinel":"holdings"}"#).unwrap();
        std::fs::write(&splits_file, r#"{"sentinel":"splits"}"#).unwrap();

        let cfg = WorkspaceConfig::default();
        let syms = vec!["AAPL".to_string()];
        // Strictly offline so no network is touched.
        run(&cfg, Some(&syms), 90, true, false, OutputFormat::Json)
            .await
            .unwrap();

        assert_eq!(std::fs::read(&paper_db).unwrap(), paper_before);
        assert_eq!(
            std::fs::read_to_string(&holdings_file).unwrap(),
            r#"{"sentinel":"holdings"}"#
        );
        assert_eq!(
            std::fs::read_to_string(&splits_file).unwrap(),
            r#"{"sentinel":"splits"}"#
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
