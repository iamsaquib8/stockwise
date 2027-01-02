//! Machine-readable (`--json` / `--csv`) shapes.
//!
//! JSON keys are snake_case, with one exception: the variant key of an [`ExecutionEvent`]
//! (`Accepted`, `Filled`, `Cancelled`, `Rejected`). MCP hosts receive the same type, so
//! renaming it would change that contract too.

use crate::cli::error::bail_invalid;
use crate::cli::{OutputFormat, csv_escape};
use anyhow::Result;
use stockwise_types::{ExecutionEvent, Money, Position};

/// Header shared by every execution event row, whatever the event.
pub(super) const EVENT_CSV_HEADER: &str = "event,client_order_id,venue_order_id,instrument,side,fill_price,fill_qty,fee,fee_currency,ts_ns,reason";

/// One execution event as a CSV row under [`EVENT_CSV_HEADER`]; unused cells stay empty.
pub(super) fn execution_event_csv_row(event: &ExecutionEvent) -> String {
    let mut cells: [String; 11] = Default::default();
    cells[1] = event.client_order_id().to_string();
    match event {
        ExecutionEvent::Accepted { venue_order_id, .. } => {
            cells[0] = "accepted".into();
            cells[2].clone_from(venue_order_id);
        }
        ExecutionEvent::Filled(f) => {
            cells[0] = "filled".into();
            cells[2].clone_from(&f.venue_order_id);
            cells[3] = f.instrument.to_string();
            cells[4] = format!("{:?}", f.side);
            cells[5] = f.fill_price.to_string();
            cells[6] = f.fill_qty.as_decimal().to_string();
            cells[7] = f.fee.amount.to_string();
            cells[8] = f.fee.currency.code().to_string();
            cells[9] = f.ts_ns.to_string();
        }
        ExecutionEvent::Cancelled { .. } => cells[0] = "cancelled".into(),
        ExecutionEvent::Rejected { reason, .. } => {
            cells[0] = "rejected".into();
            cells[10].clone_from(reason);
        }
    }
    cells.map(|c| csv_escape(&c)).join(",")
}

/// `order positions --json`.
pub(super) fn positions_json(
    cash: &[Money],
    positions: &[Position],
    watch_lots: usize,
) -> serde_json::Value {
    serde_json::json!({
        "cash": cash,
        "paper_positions": positions,
        "watch_lots_count": watch_lots,
    })
}

/// `order positions --csv`: position rows, then one row per cash balance. Cash rows leave the
/// four position columns empty so that sums over them are unaffected.
pub(super) fn positions_csv(positions: &[Position], cash: &[Money]) -> String {
    let mut out = String::from("instrument,net_qty,avg_unit_cost,realized_pnl,currency,cash\n");
    for p in positions {
        out.push_str(&format!(
            "{},{},{},{},{},\n",
            csv_escape(&p.instrument.to_string()),
            p.net_qty(),
            p.avg_unit_cost().map(|d| d.to_string()).unwrap_or_default(),
            p.realized_pnl,
            p.currency.code(),
        ));
    }
    for c in cash {
        out.push_str(&format!(",,,,{},{}\n", c.currency.code(), c.amount));
    }
    out
}

/// Pick the `vault export` file format from the global flags and the command's own `--format`.
pub(super) fn export_format(global: OutputFormat, flag: Option<&str>) -> Result<&'static str> {
    let own = match flag.map(|f| (f, f.trim().to_ascii_lowercase())) {
        None => None,
        Some((_, norm)) if norm == "csv" => Some("csv"),
        Some((_, norm)) if norm == "json" => Some("json"),
        Some((raw, _)) => {
            bail_invalid!("unsupported vault export format `{raw}`: expected `csv` or `json`")
        }
    };
    let global = match global {
        OutputFormat::Human => None,
        OutputFormat::Json => Some("json"),
        OutputFormat::Csv => Some("csv"),
    };
    match (global, own) {
        (Some(g), Some(o)) if g != o => {
            bail_invalid!("`--{g}` contradicts `--format {o}`; pass only one of them")
        }
        _ => Ok(global.or(own).unwrap_or("csv")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::quotes::QuoteRow;
    use crate::cli::report::BacktestOutput;
    use crate::cli::{Cli, CommandStatus, OrderPreview, VenueStatus};
    use clap::{CommandFactory, Parser};
    use rust_decimal_macros::dec;
    use serde::Serialize;
    use serde_json::Value;
    use std::collections::BTreeSet;
    use stockwise_engine::{
        CostModel, ReplayConfig, benchmark::assess, breakdown, monte_carlo_bootstrap,
        resolve_strategy, resolve_strategy_spec, run_cpcv, run_replay, run_walk_forward,
    };
    use stockwise_mcp::ConnectReport;
    use stockwise_types::{Bar, Currency, Fill, InstrumentId, Lot, MarketEvent, Price, Qty, Side};
    use stockwise_vault::{SegmentKind, Vault};

    fn fill() -> Fill {
        Fill {
            client_order_id: "c1".into(),
            venue_order_id: "v1".into(),
            instrument: "BINANCE:BTCUSDT".parse().unwrap(),
            side: Side::Buy,
            fill_price: Price::try_new(dec!(100.5)).unwrap(),
            fill_qty: Qty::new(dec!(2)),
            fee: Money::new(dec!(0.20), Currency::USD),
            ts_ns: 7,
        }
    }

    fn events() -> [ExecutionEvent; 4] {
        [
            ExecutionEvent::Accepted {
                client_order_id: "c1".into(),
                venue_order_id: "v1".into(),
            },
            ExecutionEvent::Filled(fill()),
            ExecutionEvent::Cancelled {
                client_order_id: "c1".into(),
            },
            ExecutionEvent::Rejected {
                client_order_id: "c1".into(),
                reason: "=too big, sorry".into(),
            },
        ]
    }

    fn position() -> Position {
        Position {
            instrument: "BINANCE:BTCUSDT".parse().unwrap(),
            currency: Currency::USD,
            multiplier: dec!(1),
            lots: vec![Lot {
                qty: Qty::new(dec!(2)),
                unit_cost: Price::try_new(dec!(100)).unwrap(),
                fee: dec!(0),
                opened_ts_ns: 1,
            }],
            realized_pnl: dec!(-3.5),
        }
    }

    #[test]
    fn every_execution_event_fits_the_one_csv_header() {
        let rows: Vec<String> = events().iter().map(execution_event_csv_row).collect();
        assert_eq!(
            rows,
            [
                "accepted,c1,v1,,,,,,,,",
                "filled,c1,v1,BINANCE:BTCUSDT,Buy,100.5,2,0.20,USD,7,",
                "cancelled,c1,,,,,,,,,",
                "rejected,c1,,,,,,,,,\"'=too big, sorry\"",
            ]
        );
        assert_eq!(EVENT_CSV_HEADER.split(',').count(), 11);
    }

    #[test]
    fn positions_csv_lists_cash_after_positions() {
        let cash = [Money::new(dec!(99000.25), Currency::USD)];
        assert_eq!(
            positions_csv(&[position()], &cash),
            "instrument,net_qty,avg_unit_cost,realized_pnl,currency,cash\n\
             BINANCE:BTCUSDT,2,100,-3.5,USD,\n\
             ,,,,USD,99000.25\n"
        );
    }

    #[test]
    fn vault_export_format_follows_global_flags() {
        use OutputFormat::{Csv, Human, Json};
        assert_eq!(export_format(Human, None).unwrap(), "csv");
        assert_eq!(export_format(Human, Some(" JSON ")).unwrap(), "json");
        assert_eq!(export_format(Json, None).unwrap(), "json");
        assert_eq!(export_format(Csv, None).unwrap(), "csv");
        assert_eq!(export_format(Json, Some("json")).unwrap(), "json");
        assert!(export_format(Json, Some("csv")).is_err());
        assert!(export_format(Csv, Some("json")).is_err());
        assert!(export_format(Human, Some("xml")).is_err());
    }

    /// What each command does with `--json` / `--csv`. A new subcommand must be added here.
    const MACHINE_OUTPUT: &[(&str, &str)] = &[
        ("", "desk has no machine format: prints one-shot quotes"),
        ("tui", "desk has no machine format: prints one-shot quotes"),
        ("watch", "json, csv"),
        ("statusbar", "json, csv"),
        ("holdings import", "json, csv"),
        ("holdings trades", "json, csv"),
        ("vault pull", "json, csv"),
        ("vault record", "json, csv"),
        ("vault import", "json, csv"),
        ("vault ls", "json, csv"),
        ("vault verify", "json, csv"),
        ("vault check", "json, csv"),
        ("vault export", "json, csv (selects the file format)"),
        ("backtest", "json, csv"),
        ("tested", "json, csv"),
        ("screen check", "json, csv"),
        ("screen list", "json, csv"),
        ("screen score", "json, csv (one row per group)"),
        ("screen figures import", "json, csv"),
        ("screen figures list", "json, csv"),
        ("signal check", "json, csv"),
        ("signal list", "json, csv"),
        ("signal score", "json, csv (one row per signal)"),
        ("run", "json, csv (one record per execution event)"),
        ("pause", "json; csv is refused"),
        ("resume", "json; csv is refused"),
        (
            "compare",
            "json, csv (one row per trade that only one of them made)",
        ),
        ("order buy", "json, csv"),
        ("order sell", "json, csv"),
        ("order cancel", "json, csv"),
        ("order status", "json, csv"),
        ("order positions", "json, csv"),
        ("order note", "json, csv"),
        ("order account new", "json; csv is refused"),
        ("order trades", "json, csv (one row per trade)"),
        ("order check", "json, csv"),
        ("alert check", "json, csv"),
        (
            "alert set",
            "none: reads the address from stdin, prints text",
        ),
        ("alert forget", "none: prints text"),
        ("alert test", "none: prints text"),
        ("order currency", "json, csv"),
        ("order rename", "json, csv"),
        ("order queue list", "json, csv"),
        ("order queue approve", "json, csv"),
        ("order queue reject", "json, csv"),
        ("order confirm", "refused: it is for a person at a terminal"),
        ("venue ls", "json, csv"),
        ("watchlist ls", "json, csv"),
        ("watchlist show", "json, csv"),
        ("watchlist note", "json, csv"),
        ("watchlist create", "json, csv"),
        ("watchlist add", "json, csv"),
        ("watchlist remove", "json, csv"),
        ("watchlist delete", "json, csv"),
        ("watchlist rename", "json, csv"),
        ("watchlist move", "json, csv"),
        (
            "venue login",
            "none: reads credentials from stdin, prints text",
        ),
        ("venue status", "json, csv"),
        ("venue test", "json, csv"),
        ("options expiries", "json, csv"),
        ("options chain", "json, csv"),
        ("options future", "json, csv"),
        ("dashboard", "json (once, then it exits); csv is refused"),
        ("holdings returns", "json; csv is refused"),
        ("holdings rebalance", "json; csv is refused"),
        ("holdings risk", "json, csv"),
        #[cfg(feature = "personal")]
        ("holdings tax", "json, csv"),
        ("holdings income", "json, csv"),
        #[cfg(feature = "personal")]
        ("ipo list", "json, csv"),
        #[cfg(feature = "personal")]
        ("ipo show", "json, csv"),
        #[cfg(feature = "personal")]
        ("ipo analyze", "json, csv"),
        #[cfg(feature = "personal")]
        ("ipo import", "json, csv"),
        ("report", "json (saves and opens no page); csv is refused"),
        ("mcp", "none: stdout carries the MCP protocol"),
        ("connect", "json, csv"),
        ("folder", "json, csv"),
        ("folder copy", "json; csv is refused"),
    ];

    fn leaves(cmd: &clap::Command, path: &str, out: &mut BTreeSet<String>) {
        let mut subs = cmd.get_subcommands().peekable();
        // Some also do something without a subcommand.
        if subs.peek().is_none() || !cmd.is_subcommand_required_set() {
            out.insert(path.to_string());
        }
        for sub in subs {
            let child = format!("{path} {}", sub.get_name());
            leaves(sub, child.trim_start(), out);
        }
    }

    #[test]
    fn every_command_declares_its_machine_output() {
        let mut actual = BTreeSet::new();
        leaves(&Cli::command(), "", &mut actual);
        let listed: BTreeSet<String> = MACHINE_OUTPUT.iter().map(|(c, _)| c.to_string()).collect();
        assert_eq!(listed, actual, "update MACHINE_OUTPUT");
        assert_eq!(listed.len(), MACHINE_OUTPUT.len(), "duplicate row");
    }

    #[test]
    fn every_command_has_a_working_example_in_plain_words() {
        fn check(cmd: &mut clap::Command, path: &str) {
            let help = cmd.render_long_help().to_string();
            for term in ["WASM", "backplane", "Phase"] {
                assert!(!help.contains(term), "`{path}` help says {term}");
            }
            let example = cmd.get_after_help().map(ToString::to_string);
            let example = example.unwrap_or_default();
            let line = example.strip_prefix("Example: ").unwrap_or_default();
            assert!(line.starts_with("stockwise"), "`{path}` has no example");
            assert!(
                line.contains(path),
                "`{path}` example is for another command"
            );
            let parsed = Cli::try_parse_from(line.split_whitespace());
            assert!(parsed.is_ok(), "{line}: {parsed:?}");
            for sub in cmd.get_subcommands_mut() {
                if sub.get_name() != "help" {
                    let child = format!("{path} {}", sub.get_name());
                    check(sub, child.trim_start());
                }
            }
        }
        check(&mut Cli::command(), "");
    }

    fn odd_keys(value: &Value, out: &mut BTreeSet<String>) {
        match value {
            Value::Object(map) => {
                for (key, inner) in map {
                    let snake = key
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
                    if !snake {
                        out.insert(key.clone());
                    }
                    odd_keys(inner, out);
                }
            }
            Value::Array(items) => items.iter().for_each(|v| odd_keys(v, out)),
            _ => {}
        }
    }

    fn json<T: Serialize>(value: &T) -> Value {
        serde_json::to_value(value).unwrap()
    }

    fn bars() -> Vec<Bar> {
        let id: InstrumentId = "NASDAQ:AAPL".parse().unwrap();
        let px = |v: i64| Price::try_new(v.into()).unwrap();
        (0..300_i64)
            .map(|i| {
                let close = 100 + (i % 40 - 20).abs() + i / 30;
                Bar {
                    instrument: id.clone(),
                    open_ts_ns: i * 86_400_000_000_000,
                    close_ts_ns: (i + 1) * 86_400_000_000_000 - 1,
                    open: px(close),
                    high: px(close + 1),
                    low: px(close - 1),
                    close: px(close),
                    volume: dec!(1000),
                }
            })
            .collect()
    }

    fn backtest() -> BacktestOutput {
        let events: Vec<MarketEvent> = bars().into_iter().map(MarketEvent::Bar).collect();
        let cfg = ReplayConfig {
            initial_cash: Money::new(dec!(100_000), Currency::USD),
            cost_model: CostModel::us_zero(),
            risk_limits: crate::cli::config::WorkspaceConfig::default().risk,
            allow_short: false,
            fill_timing: stockwise_engine::FillTiming::default(),
            fill_model: stockwise_engine::FillModel::Fixed,
            dividends: Default::default(),
        };
        let qty = Qty::new(dec!(1));
        let strategy = || resolve_strategy("sma-cross", qty).unwrap();
        let result = run_replay(strategy().as_mut(), &events, &cfg).unwrap();
        let spec = resolve_strategy_spec("sma-cross", qty).unwrap();
        BacktestOutput {
            symbol: "NASDAQ:AAPL".into(),
            symbols_file: None,
            source: "yahoo".into(),
            last_bar: "2026-12-23".into(),
            missing_days: Vec::new(),
            bars: events.len(),
            unofficial_closes: Vec::new(),
            instead: Vec::new(),
            monte_carlo: monte_carlo_bootstrap(&[0.01, -0.01, 0.02], 10, 42),
            walk_forward: Some(
                run_walk_forward(&events, 0, 150, 60, 60, &cfg, |_| Ok(strategy())).unwrap(),
            ),
            cpcv: Some(run_cpcv(&spec, &[], &events, &cfg).unwrap()),
            tested_before: None,
            breakdown: breakdown(&result, &[], &events).unwrap(),
            loss_limit: None,
            assessment: assess(&result, &events, &cfg, Ok(bars()), 30, 0, Vec::new()).unwrap(),
            result,
        }
    }

    #[test]
    fn emitted_json_keys_are_snake_case() {
        let dir = std::env::temp_dir().join(format!("stockwise-keys-{}", std::process::id()));
        let vault = Vault::open(&dir).unwrap();
        let bars = bars();
        let segments = vault
            .write_bars(&bars[0].instrument, SegmentKind::Bars1d, &bars)
            .unwrap();
        let verified = vault.verify_all(None).unwrap();
        // Windows cannot delete the catalog while it is open.
        drop(vault);
        std::fs::remove_dir_all(&dir).unwrap();

        let price = Price::try_new(dec!(100)).unwrap();
        let preview = OrderPreview {
            side: "buy".into(),
            symbol: "NSE:INFY".into(),
            qty: "1".into(),
            limit: Some("100".into()),
            stop: None,
            estimated_notional: Some("100".into()),
            status: "ok".into(),
            dry_run: true,
            costs: CostModel::us_zero().estimate_order(
                Side::Buy,
                price,
                Qty::new(dec!(1)),
                Currency::USD,
                true,
            ),
        };
        assert!(preview.costs.is_some());
        let backtest = backtest();
        assert!(backtest.monte_carlo.is_some());

        let emitted = [
            json(&vec![QuoteRow {
                symbol: "NASDAQ:AAPL".into(),
                venue: "yahoo".into(),
                last: Some("1".into()),
                bid: Some("1".into()),
                ask: Some("1".into()),
                spread: Some("0".into()),
                size: Some("1".into()),
                ts_ns: Some(1),
                currency: Some("USD".into()),
                prev_close: Some("1".into()),
                change_pct: Some("0.00".into()),
                error: Some("x".into()),
                source: "yahoo".into(),
                time: Some("2026-12-23T21:00:00Z".into()),
                last_good: Some(crate::cli::quotes::LastGood {
                    price: "1".into(),
                    currency: Some("USD".into()),
                    time: Some("2026-12-23T21:00:00Z".into()),
                    age_seconds: 60,
                    aged_at: 0,
                }),
                source_note: None,
            }]),
            json(&backtest),
            json(&segments),
            json(&verified),
            json(&bars),
            json(&preview),
            json(&vec![fill()]),
            positions_json(&[Money::new(dec!(1), Currency::USD)], &[position()], 1),
            json(&VenueStatus {
                id: "alpaca",
                market: "us",
                auth_required: true,
                status: "unconfigured".into(),
                backend: "memory",
                login: None,
                login_expires_at: None,
                quotes: None,
            }),
            json(&ConnectReport {
                client: "cursor".into(),
                status: "connected".into(),
                config_path: Some("a".into()),
                backup_path: Some("b".into()),
                skill_path: Some("c".into()),
                detail: "d".into(),
            }),
            json(&CommandStatus {
                command: "venue",
                status: "ok",
                mode: "paper".into(),
                detail: "d".into(),
                symbols: vec!["AAPL".into()],
            }),
            serde_json::from_str(&crate::cli::error::json_error(&anyhow::anyhow!("x"))).unwrap(),
            json(&events()),
            json(&crate::cli::options::ExpiriesOutput {
                source: "openalgo".into(),
                underlying: "NSE_INDEX:NIFTY".into(),
                instrument_type: "options".into(),
                expiries: vec!["2025-12-30".into()],
            }),
            json(&crate::cli::options::ChainOutput {
                source: "openalgo".into(),
                underlying: "NSE_INDEX:NIFTY".into(),
                expiry: "2025-12-30".into(),
                underlying_ltp: Some("26215.55".into()),
                underlying_prev_close: Some("26150.30".into()),
                atm_strike: Some("26200.00".into()),
                expiry_ts_ns: Some(1),
                server_ts_ns: Some(1),
                fetched_ts_ns: 2,
                expiry_time: Some("1970-01-01T00:00:00Z".into()),
                server_time: Some("1970-01-01T00:00:00Z".into()),
                fetched_time: "1970-01-01T00:00:00Z".into(),
                rows: vec![crate::cli::options::ChainRowOutput {
                    strike: "26200.00".into(),
                    call: Some(crate::cli::options::ContractQuoteOutput {
                        symbol: "NFO:NIFTY30DEC2526200CE".into(),
                        underlying: "NSE_INDEX:NIFTY".into(),
                        right: "call".into(),
                        expiry: Some("2025-12-30".into()),
                        strike: Some("26200.00".into()),
                        currency: "INR".into(),
                        lot_size: "65".into(),
                        tick_size: "0.05".into(),
                        label: Some("ATM".into()),
                        ltp: Some("120.35".into()),
                        bid: Some("120.20".into()),
                        ask: Some("120.50".into()),
                        spread: Some("0.30".into()),
                        bid_qty: Some("130".into()),
                        ask_qty: Some("65".into()),
                        open: Some("115.00".into()),
                        high: Some("130.00".into()),
                        low: Some("110.00".into()),
                        prev_close: Some("118.00".into()),
                        volume: Some("5000".into()),
                        open_interest: Some("12000".into()),
                        quoted_ts_ns: None,
                        server_ts_ns: Some(1),
                        fetched_ts_ns: 2,
                        quoted_time: None,
                        server_time: Some("1970-01-01T00:00:00Z".into()),
                        fetched_time: "1970-01-01T00:00:00Z".into(),
                    }),
                    put: None,
                }],
            }),
            json(&crate::cli::options::FutureOutput {
                source: "openalgo".into(),
                quote: crate::cli::options::ContractQuoteOutput {
                    symbol: "NFO:NIFTY30DEC25FUT".into(),
                    underlying: "NSE_INDEX:NIFTY".into(),
                    right: "future".into(),
                    expiry: Some("2025-12-30".into()),
                    strike: None,
                    currency: "INR".into(),
                    lot_size: "65".into(),
                    tick_size: "0.10".into(),
                    label: None,
                    ltp: Some("26310.75".into()),
                    bid: None,
                    ask: None,
                    spread: None,
                    bid_qty: None,
                    ask_qty: None,
                    open: None,
                    high: None,
                    low: None,
                    prev_close: None,
                    volume: Some("9000".into()),
                    open_interest: Some("45000".into()),
                    quoted_ts_ns: None,
                    server_ts_ns: None,
                    fetched_ts_ns: 2,
                    quoted_time: None,
                    server_time: None,
                    fetched_time: "1970-01-01T00:00:00Z".into(),
                },
            }),
        ];
        let mut odd = BTreeSet::new();
        emitted.iter().for_each(|v| odd_keys(v, &mut odd));
        let documented = ["Accepted", "Cancelled", "Filled", "Rejected"];
        assert_eq!(odd, documented.map(String::from).into());
    }
}
