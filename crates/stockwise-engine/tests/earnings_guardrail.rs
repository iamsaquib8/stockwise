//! Offline tests for `avoid_earnings_days`, `exit_before_earnings_days`, and `EarningsCalendar`.

use chrono::{Datelike, NaiveDate, TimeZone, Utc};
use rust_decimal_macros::dec;
use std::sync::Arc;
use stockwise_engine::{
    CorporateEvent, CorporateEventKind, CostModel, DividendSet, EarningsCalendar, FillModel,
    FillTiming, PriceList, ReplayConfig, TomlStrategySpec, run_replay, test_share,
};
use stockwise_types::{Bar, Currency, InstrumentId, MarketEvent, Money, Price, RiskLimits};

fn ts_ns(y: i32, m: u32, d: u32) -> i64 {
    Utc.with_ymd_and_hms(y, m, d, 14, 30, 0)
        .unwrap()
        .timestamp_nanos_opt()
        .unwrap()
}

fn bar(inst: &InstrumentId, y: i32, m: u32, d: u32, px: f64) -> Bar {
    let p = Price::try_new(rust_decimal::Decimal::from_f64_retain(px).unwrap()).unwrap();
    let open_ts_ns = ts_ns(y, m, d);
    Bar {
        instrument: inst.clone(),
        open_ts_ns,
        close_ts_ns: open_ts_ns + 6 * 3_600 * 1_000_000_000,
        open: p,
        high: p,
        low: p,
        close: p,
        volume: dec!(10_000),
    }
}

fn replay_cfg() -> ReplayConfig {
    ReplayConfig {
        initial_cash: Money::new(dec!(100_000), Currency::USD),
        cost_model: CostModel::none(),
        risk_limits: RiskLimits {
            max_order_notional: dec!(1_000_000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(1_000_000),
            kill_switch_armed: false,
        },
        allow_short: false,
        fill_timing: FillTiming::NextOpen,
        fill_model: FillModel::default(),
        dividends: DividendSet::default(),
    }
}

#[test]
fn toml_validation_rejects_invalid_earnings_guardrails() {
    let base = r#"
name = "test"
kind = "rules"
size = "50%"
entry = ["close > 10"]
exit = ["close < 5"]
"#;

    let zero_avoid = format!("{base}avoid_earnings_days = 0\n");
    let err = TomlStrategySpec::from_toml(&zero_avoid)
        .unwrap()
        .build()
        .err()
        .expect("should reject avoid_earnings_days = 0");
    assert!(err.to_string().contains("avoid_earnings_days"), "{err}");

    let zero_exit = format!("{base}exit_before_earnings_days = 0\n");
    let err = TomlStrategySpec::from_toml(&zero_exit)
        .unwrap()
        .build()
        .err()
        .expect("should reject exit_before_earnings_days = 0");
    assert!(
        err.to_string().contains("exit_before_earnings_days"),
        "{err}"
    );

    let inverted = format!("{base}avoid_earnings_days = 2\nexit_before_earnings_days = 4\n");
    let err = TomlStrategySpec::from_toml(&inverted)
        .unwrap()
        .build()
        .err()
        .expect("should reject exit_before_earnings_days > avoid_earnings_days");
    assert!(
        err.to_string()
            .contains("cannot exceed avoid_earnings_days"),
        "{err}"
    );

    let rebalance = r#"
name = "basket"
kind = "rebalance"
every = "month"
avoid_earnings_days = 2
"#;
    let err = TomlStrategySpec::from_toml(rebalance)
        .unwrap()
        .build()
        .err()
        .expect("should reject avoid_earnings_days on rebalance");
    assert!(err.to_string().contains("rebalance"), "{err}");
}

#[test]
fn avoid_earnings_days_blocks_entry_and_records_explicit_reason() {
    let aapl: InstrumentId = "ALPACA:AAPL".parse().unwrap();
    // 2026-01-14 is Wednesday; 2026-01-12 Mon (2 trading days away), 2026-01-13 Tue (1 trading day away).
    let cal = Arc::new(EarningsCalendar::from_events([CorporateEvent {
        instrument: aapl.clone(),
        date: NaiveDate::from_ymd_opt(2026, 1, 14).unwrap(),
        kind: CorporateEventKind::Earnings,
        source: "local".into(),
        note: Some("Q1".into()),
    }]));

    let toml = r#"
name = "earn-guard"
kind = "rules"
size = "50%"
entry = ["close > 90"]
exit = ["close < 50"]
avoid_earnings_days = 2
"#;
    let spec = TomlStrategySpec::from_toml(toml)
        .unwrap()
        .with_earnings(cal);
    let mut strat = spec.build().unwrap();

    // Bars only inside the 2-trading-day blackout window (Mon, Tue, Wed).
    let events = vec![
        MarketEvent::Bar(bar(&aapl, 2026, 1, 12, 100.0)),
        MarketEvent::Bar(bar(&aapl, 2026, 1, 13, 101.0)),
        MarketEvent::Bar(bar(&aapl, 2026, 1, 14, 102.0)),
    ];
    let result = run_replay(strat.as_mut(), &events, &replay_cfg()).unwrap();
    assert!(result.fills.is_empty(), "expected no entry during blackout");

    let blocks = strat.earnings_blocks();
    assert_eq!(blocks.len(), 3);
    assert_eq!(
        blocks[0].reason,
        "blocked: earnings in 2 trading days (2026-01-14)"
    );
    assert_eq!(
        blocks[1].reason,
        "blocked: earnings in 1 trading day (2026-01-14)"
    );
    assert_eq!(blocks[2].reason, "blocked: earnings today (2026-01-14)");
    assert!(
        strat
            .left_out()
            .iter()
            .any(|line| line.contains("3 entries blocked by avoid_earnings_days"))
    );
}

#[test]
fn exit_before_earnings_days_closes_open_position() {
    let aapl: InstrumentId = "ALPACA:AAPL".parse().unwrap();
    // Earnings on 2026-01-15 (Thursday).
    let cal = Arc::new(EarningsCalendar::from_events([CorporateEvent {
        instrument: aapl.clone(),
        date: NaiveDate::from_ymd_opt(2026, 1, 15).unwrap(),
        kind: CorporateEventKind::Earnings,
        source: "csv".into(),
        note: None,
    }]));

    let toml = r#"
name = "exit-before"
kind = "rules"
size = "50%"
entry = ["close > 90"]
exit = ["close < 50"]
avoid_earnings_days = 2
exit_before_earnings_days = 1
"#;
    let mut strat = TomlStrategySpec::from_toml(toml)
        .unwrap()
        .with_earnings(cal)
        .build()
        .unwrap();

    let events = vec![
        // Mon 12: 3 trading days before Thu 15 -> allowed to enter.
        MarketEvent::Bar(bar(&aapl, 2026, 1, 12, 100.0)),
        // Tue 13: fills buy at open; 2 trading days before Thu 15 -> holds.
        MarketEvent::Bar(bar(&aapl, 2026, 1, 13, 101.0)),
        // Wed 14: 1 trading day before Thu 15 -> triggers pre-earnings exit.
        MarketEvent::Bar(bar(&aapl, 2026, 1, 14, 102.0)),
        // Thu 15: fills sell at open.
        MarketEvent::Bar(bar(&aapl, 2026, 1, 15, 103.0)),
    ];
    let result = run_replay(strat.as_mut(), &events, &replay_cfg()).unwrap();
    assert_eq!(
        result.fills.len(),
        2,
        "expected entry and pre-earnings exit"
    );
    assert_eq!(result.fills[0].side, stockwise_types::Side::Buy);
    assert_eq!(result.fills[1].side, stockwise_types::Side::Sell);
}

#[test]
fn signal_test_share_reports_blocked_reason_and_earnings_badge() {
    let aapl: InstrumentId = "ALPACA:AAPL".parse().unwrap();
    let mut bars = Vec::new();
    let start = NaiveDate::from_ymd_opt(2025, 11, 3).unwrap();
    let mut day = start;
    while bars.len() < 35 {
        let wd = day.format("%u").to_string();
        if wd != "6" && wd != "7" {
            bars.push(bar(
                &aapl,
                day.year(),
                day.month(),
                day.day(),
                100.0 + bars.len() as f64 * 0.5,
            ));
        }
        day = day.succ_opt().unwrap();
    }
    let last_bar = bars.last().unwrap();
    let last_date = stockwise_bus::holidays::exchange_date(&aapl, last_bar.open_ts_ns);
    // Earnings 2 calendar days later (or on last_date + 2, which is within 3 trading days).
    let edate = last_date + chrono::Duration::days(2);
    let cal = Arc::new(EarningsCalendar::from_events([CorporateEvent {
        instrument: aapl.clone(),
        date: edate,
        kind: CorporateEventKind::Earnings,
        source: "toml".into(),
        note: None,
    }]));

    let toml = r#"
name = "sig-earn"
kind = "rules"
size = "100%"
entry = ["close > 90"]
exit = ["close < 50"]
avoid_earnings_days = 3
"#;
    let spec = TomlStrategySpec::from_toml(toml)
        .unwrap()
        .with_earnings(cal);
    let signal = test_share(
        &spec,
        &aapl,
        bars,
        ts_ns(2025, 11, 3),
        DividendSet::default(),
        Err("no index".into()),
        PriceList::default(),
    )
    .unwrap();

    assert!(
        signal
            .blocked_reason
            .as_deref()
            .is_some_and(|r| r.starts_with("blocked: earnings")),
        "unexpected blocked_reason: {:?}",
        signal.blocked_reason
    );
    assert!(
        signal
            .earnings_badge
            .as_deref()
            .is_some_and(|b| b.starts_with("E: ") && b.ends_with('d')),
        "unexpected earnings_badge: {:?}",
        signal.earnings_badge
    );
}
