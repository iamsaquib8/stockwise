//! Shape tests for the pure builders behind `--json` and `--csv`. The key
//! lists here are the documented shapes in docs/commands.md: a failing test
//! means the docs (and anyone's scripts) need to change too.

use super::backtests::{BacktestOpts, single_json};
use super::fundamentals::{CompareRow, dividend_json};
use super::holdings::{alert_check_rows, tax_report, watch_rows};
use super::markets::{MoverRow, mover_rows};
use super::overview::QuoteRow;
use super::portfolio::{Valuation, portfolio_report};
use super::risk::{correlation_csv, correlation_matrix, return_row, risk_json};
use super::sim::sim_history_json;
use super::technicals::technical_json;
use super::*;
use crate::api::Quote;
use crate::output::{missing_columns, to_csv};
use crate::portfolio::{Lot, Portfolio};
use crate::tax::{self, Country};

fn quote(symbol: &str, price: Option<f64>, change_pct: Option<f64>) -> Quote {
    Quote {
        symbol: Some(symbol.into()),
        regular_market_price: price,
        regular_market_change_percent: change_pct,
        currency: Some("INR".into()),
        ..Default::default()
    }
}

/// A portfolio with one lot per (symbol, shares, price, date).
fn lots(entries: &[(&str, f64, f64, &str)]) -> Portfolio {
    let mut p = Portfolio::default();
    for (symbol, qty, price, date) in entries {
        p.add_lot(symbol, Lot::new(*qty, *price, *date, "test"));
    }
    p
}

fn day(s: &str) -> chrono::NaiveDate {
    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

fn valued(p: &Portfolio, quotes: Vec<Quote>) -> Valuation {
    let symbols: Vec<String> = p.holdings.iter().map(|h| h.symbol.clone()).collect();
    Valuation::new(quotes, &symbols, Market::In, None)
}

fn keys(v: &serde_json::Value) -> Vec<&str> {
    v.as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect()
}

fn assert_columns<R: CsvRow>(row: &R) {
    let (missing, extra) = missing_columns(row);
    assert!(
        missing.is_empty() && extra.is_empty(),
        "{}: columns not in the row {:?}, fields not in the columns {:?}",
        std::any::type_name::<R>(),
        missing,
        extra
    );
}

/// A rising-then-falling series long enough for every indicator.
fn closes(n: usize) -> Vec<f64> {
    (0..n)
        .map(|i| 100.0 + (i as f64 / 7.0).sin() * 10.0 + i as f64 * 0.1)
        .collect()
}

#[test]
fn portfolio_totals_skip_holdings_without_a_price() {
    let p = lots(&[
        ("TCS.NS", 10.0, 3000.0, "2025-01-02"),
        ("GONE.NS", 5.0, 100.0, "2025-01-02"),
    ]);
    let val = valued(&p, vec![quote("TCS.NS", Some(3300.0), Some(1.0))]);
    let report = portfolio_report(&p, &val, day("2026-01-02"));
    let rows = &report.holdings;
    let totals = &report.totals;

    assert_eq!(rows.len(), 2, "unpriced holdings stay in the rows");
    assert_eq!(rows[0].value, Some(33000.0));
    assert_eq!(rows[0].pnl, Some(3000.0));
    assert_eq!(rows[0].pnl_percent, Some(10.0));
    assert_eq!(rows[0].weight_percent, Some(100.0));
    let xirr = rows[0].xirr_percent.unwrap();
    assert!((xirr - 10.0).abs() < 0.1, "one year at +10%: {xirr}");
    assert_eq!(rows[1].price, None);
    assert_eq!(rows[1].value, None, "a missing price is never valued at 0");
    assert_eq!(totals.cost_basis, 30000.0);
    assert_eq!(totals.value, 33000.0);
    assert_eq!(totals.pnl_percent, 10.0);
    assert_eq!(totals.currency.as_deref(), Some("INR"));
    assert_eq!(report.unpriced, ["GONE.NS"]);

    let row = serde_json::to_value(&rows[0]).unwrap();
    assert_eq!(
        keys(&row),
        [
            "symbol",
            "shares",
            "avg_cost",
            "cost_basis",
            "price",
            "value",
            "pnl",
            "pnl_percent",
            "weight_percent",
            "xirr_percent",
            "currency",
            "name",
            "price_source",
            "nav_date",
            "cap_tier",
            "cost_basis_base",
            "value_base",
            "fx_effect",
            "action"
        ]
    );
    assert_eq!(row["price_source"], "quote");
    assert!(row["action"]["kind"].is_string(), "{row}");
    crate::action::testing::check_action(&row["action"]);
    crate::action::testing::assert_action_well_formed(&row.to_string());
    let row1 = serde_json::to_value(&rows[1]).unwrap();
    assert!(row1["price_source"].is_null());
    assert_eq!(row1["action"]["kind"], "NO_CALL", "{row1}");
    crate::action::testing::check_action(&row1["action"]);
    crate::action::testing::assert_action_well_formed(&row1.to_string());
    assert_eq!(
        keys(&serde_json::to_value(totals).unwrap()),
        [
            "cost_basis",
            "value",
            "pnl",
            "pnl_percent",
            "currency",
            "fx_effect",
            "cost_at_today_fx"
        ]
    );
    assert_eq!(
        keys(&serde_json::to_value(&report).unwrap()),
        [
            "holdings",
            "totals",
            "unpriced",
            "unconverted",
            "notes",
            "warnings"
        ]
    );
    assert_columns(&rows[0]);
}

#[test]
fn portfolio_csv_leaves_missing_prices_empty() {
    let p = lots(&[("GONE.NS", 5.0, 100.0, "2025-01-02")]);
    let report = portfolio_report(&p, &valued(&p, Vec::new()), day("2026-01-02"));
    let expected = format!(
        "GONE.NS,5.0,100.0,500.0,,,,,,,INR,,,,unknown,500.0,,0.0,\"NO CALL — No price ({})\"",
        crate::action::DISCLAIMER
    );
    assert_eq!(
        to_csv(&report.holdings).unwrap().lines().nth(1),
        Some(expected.as_str())
    );
}

#[test]
fn watch_rows_follow_the_watchlist_order() {
    let rows = watch_rows(
        &["INFY.NS".into(), "GONE.NS".into(), "TCS.NS".into()],
        &[
            quote("TCS.NS", Some(1.0), Some(0.5)),
            quote("INFY.NS", Some(2.0), None),
        ],
    );
    let syms: Vec<&str> = rows.iter().map(|r| r.symbol.as_str()).collect();
    assert_eq!(syms, ["INFY.NS", "GONE.NS", "TCS.NS"]);
    assert_eq!(rows[1].price, None);
    assert_columns(&rows[0]);
}

#[test]
fn alert_check_never_triggers_without_a_price() {
    let mut store = AlertStore::default();
    store.add("TCS.NS", AlertCondition::Above, 3000.0);
    store.add("INFY.NS", AlertCondition::Below, 1000.0);
    store.add("GONE.NS", AlertCondition::Below, 1e9);
    store.add("TCS.NS", AlertCondition::RsiBelow, 30.0);
    let data: std::collections::HashMap<String, crate::alerts::MarketData> = [
        quote("TCS.NS", Some(3100.0), None),
        quote("INFY.NS", Some(1500.0), None),
    ]
    .iter()
    .map(|q| {
        let d = crate::alerts::MarketData {
            price: q.regular_market_price,
            currency: q.currency.clone(),
            ..Default::default()
        };
        (q.symbol.clone().unwrap(), d)
    })
    .collect();
    let rows = alert_check_rows(&store.alerts, &data);
    let status: Vec<&str> = rows.iter().map(|r| r.status).collect();
    // A technical alert without bars has no data rather than a reading.
    assert_eq!(status, ["triggered", "waiting", "no_price", "no_data"]);
    assert_eq!(rows[2].index, 2);
    assert_eq!(rows[0].value, Some(3100.0));
    assert_eq!(rows[3].period, Some(14));
    assert_eq!(rows[3].description, "RSI(14) below 30");
    assert_columns(&rows[0]);
}

#[test]
fn tax_report_splits_terms_and_skips_unpriced() {
    let p = lots(&[
        ("OLD.NS", 10.0, 100.0, "2024-01-01"),
        ("NEW.NS", 10.0, 100.0, "2026-05-01"),
        ("GONE.NS", 10.0, 100.0, "2026-05-01"),
    ]);
    let quotes = vec![
        quote("OLD.NS", Some(150.0), None),
        quote("NEW.NS", Some(80.0), None),
    ];
    let r = tax_report(Country::India, &p, &valued(&p, quotes), day("2026-06-01"));
    assert_eq!(r.unpriced, ["GONE.NS"]);
    assert_eq!(r.holdings[0].long_term_gain, 500.0);
    assert_eq!(r.holdings[0].short_term_gain, 0.0);
    assert_eq!(r.holdings[1].short_term_gain, -200.0);
    assert_eq!(r.unrealized.lt_gain, 500.0);
    assert_eq!(r.unrealized.st_loss, 200.0);
    assert!(r.sales.is_empty());
    // ₹500 LTCG is under the ₹1.25L exemption.
    assert_eq!(tax::estimate(Country::India, r.unrealized).total(), 0.0);

    assert_eq!(
        keys(&serde_json::to_value(&r.holdings[0]).unwrap()),
        [
            "symbol",
            "cost",
            "value",
            "short_term_gain",
            "long_term_gain",
            "estimated_dates"
        ]
    );
    assert_columns(&r.holdings[0]);
}

#[test]
fn tax_report_realized_gains_net_deductible_charges() {
    // A US sale at $110 of a $100 lot with $15 of charges is a $5 loss.
    let mut p = Portfolio::default();
    p.add_lot("AAPL", Lot::new(1.0, 100.0, "2026-02-01", "manual"));
    p.sell_fifo("AAPL", 1.0, 110.0, "2026-03-01", "manual")
        .unwrap();
    p.realized[0].charges = Some(15.0);
    let r = tax_report(Country::Us, &p, &valued(&p, vec![]), day("2026-06-01"));
    assert!((r.realized.st_loss - 5.0).abs() < 1e-9, "{:?}", r.realized);
    assert_eq!(r.realized.st_gain, 0.0);
    assert!((r.sales[0].gain + 5.0).abs() < 1e-9);

    // An Indian delivery sale stays before charges (they include STT).
    let mut p = Portfolio::default();
    p.add_lot("TCS.NS", Lot::new(1.0, 100.0, "2026-05-01", "manual"));
    p.sell_fifo("TCS.NS", 1.0, 110.0, "2026-06-01", "manual")
        .unwrap();
    p.realized[0].charges = Some(3.0);
    let r = tax_report(Country::India, &p, &valued(&p, vec![]), day("2026-07-01"));
    assert_eq!(r.realized.st_gain, 10.0);
}

#[test]
fn tax_report_totals_add_up_exactly() {
    // Three sales each 10 cents up: the bucket is exactly 0.30, which a
    // plain f64 sum (0.1 + 0.1 + 0.1) is not.
    let mut p = Portfolio::default();
    for (i, d) in ["2026-02-02", "2026-02-03", "2026-02-04"]
        .iter()
        .enumerate()
    {
        p.add_lot("AAPL", Lot::new(1.0, 10.0, *d, "manual"));
        p.sell_fifo("AAPL", 1.0, 10.1, &format!("2026-03-0{}", i + 1), "manual")
            .unwrap();
    }
    let r = tax_report(Country::Us, &p, &valued(&p, vec![]), day("2026-06-01"));
    assert_ne!(0.1 + 0.1 + 0.1, 0.3);
    assert_eq!(r.realized.st_gain, 0.3, "{:?}", r.realized);
    assert_eq!(r.sales[0].gain, 0.1);
}

#[test]
fn tax_in_reports_intraday_apart_from_111a_and_112a() {
    use crate::portfolio::{ImportOptions, ImportRow};
    let row = |date: &str, sell: bool, qty: f64, price: f64| ImportRow {
        symbol: "TCS.NS".into(),
        qty,
        price,
        date: Some(date.into()),
        sell,
        units_as_of: None,
    };
    // The issue's tradebook: 100 held since 2023, 50 bought and sold on 2025-06-02.
    let mut p = Portfolio::default();
    p.apply_import(
        &[
            row("2023-01-10", false, 100.0, 3000.0),
            row("2025-06-02", false, 50.0, 4000.0),
            row("2025-06-02", true, 50.0, 4010.0),
        ],
        ImportOptions {
            source: "import:kite",
            replace: false,
            tradebook: true,
            splits: &[],
            account: None,
        },
    );
    let quotes = vec![quote("TCS.NS", Some(4000.0), None)];
    let r = tax_report(Country::India, &p, &valued(&p, quotes), day("2025-07-01"));
    // The ₹500 is speculative income: not a 111A/112A gain.
    assert!(r.sales.is_empty());
    assert_eq!(r.realized.st_gain + r.realized.lt_gain, 0.0);
    assert_eq!(r.intraday.len(), 1);
    assert_eq!(r.intraday_gain, 500.0);
    assert_eq!(r.intraday[0].term, Some("intraday"));
    // The 2023 lot is untouched: 100 shares, long-term.
    assert_eq!(r.holdings[0].long_term_gain, 100_000.0);

    // `tax advance` leaves it out too.
    let s = super::planning::advance_tax_schedule(
        &p,
        Some("2025-26"),
        &[],
        &Default::default(),
        &Default::default(),
    )
    .unwrap();
    assert_eq!((s.total_stcg, s.total_ltcg), (0.0, 0.0));
}

#[test]
fn tax_in_counts_a_same_day_gold_etf_trade_as_intraday() {
    // 100 GOLDBEES bought at 60 and sold at 62 on one day: ₹200 of
    // speculative income, as `tax export in` reports it, in neither the
    // listed-share nor the other-rules section.
    let mut p = Portfolio::default();
    p.add_lot("GOLDBEES.NS", Lot::new(100.0, 60.0, "2026-06-02", "manual"));
    p.sell_fifo("GOLDBEES.NS", 100.0, 62.0, "2026-06-02", "manual")
        .unwrap();
    let today = day("2026-07-01");
    let r = tax_report(Country::India, &p, &valued(&p, vec![]), today);
    assert!(r.sales.is_empty());
    assert_eq!(r.intraday.len(), 1);
    assert_eq!(r.intraday_gain, 200.0);
    assert_eq!(r.intraday[0].symbol, "GOLDBEES.NS");
    let (rows, _) = super::tax_season::other_gains(&p, |_| None, today);
    assert!(rows.is_empty());
    let export = crate::tax_export::india_schedule_with_fmv(
        &p.realized,
        today,
        |_| None,
        &Default::default(),
        |_| None,
    );
    assert_eq!(export.intraday_gain, r.intraday_gain);
}

/// The issue's repro for each ETF: 1000 units bought 2026-05-04 at 60, 600 sold
/// 2026-09-10 at 75 (₹9,000 gain), 400 still held and priced at 80.
fn etf_portfolio(symbol: &str) -> Portfolio {
    let mut p = Portfolio::default();
    p.add_lot(symbol, Lot::new(1000.0, 60.0, "2026-05-04", "manual"));
    p.sell_fifo(symbol, 600.0, 75.0, "2026-09-10", "manual")
        .unwrap();
    p
}

#[test]
fn tax_in_leaves_gold_and_liquid_etfs_out_of_111a_and_112a() {
    for symbol in ["GOLDBEES.NS", "SILVERBEES.NS", "LIQUIDBEES.NS", "MON100.NS"] {
        let p = etf_portfolio(symbol);
        let quotes = vec![quote(symbol, Some(80.0), None)];
        let r = tax_report(Country::India, &p, &valued(&p, quotes), day("2026-11-01"));
        assert!(r.sales.is_empty(), "{symbol}");
        assert!(r.holdings.is_empty(), "{symbol}");
        assert_eq!(r.realized.st_gain + r.realized.lt_gain, 0.0, "{symbol}");
        assert_eq!(r.other_rules.len(), 1, "{symbol}");
        assert_eq!(r.other_rules[0].symbol, symbol);
        assert!(r.other_rules[0].reason.contains("ETF"), "{symbol}");
    }
    // An equity ETF is still a listed share: ₹9,000 short-term at 20%.
    let p = etf_portfolio("NIFTYBEES.NS");
    let quotes = vec![quote("NIFTYBEES.NS", Some(80.0), None)];
    let r = tax_report(Country::India, &p, &valued(&p, quotes), day("2026-11-01"));
    assert!(r.other_rules.is_empty());
    assert_eq!(r.realized.st_gain, 9_000.0);
    assert_eq!(tax::estimate(Country::India, r.realized).st_tax, 1_800.0);
}

#[test]
fn harvest_does_not_offer_non_equity_etfs_for_the_exemption() {
    // Held since 2024: a long-term gain a listed share could harvest tax-free.
    let mut p = Portfolio::default();
    for sym in ["GOLDBEES.NS", "NIFTYBEES.NS", "LIQUIDBEES.NS"] {
        p.add_lot(sym, Lot::new(100.0, 50.0, "2024-01-10", "manual"));
    }
    let quotes = vec![
        quote("GOLDBEES.NS", Some(80.0), None),
        quote("NIFTYBEES.NS", Some(80.0), None),
        quote("LIQUIDBEES.NS", Some(40.0), None),
    ];
    let h =
        super::holdings::compute_harvest(&p, &valued(&p, quotes), Market::In, day("2026-11-01"));
    let names = |rows: &[super::holdings::HarvestRow]| {
        rows.iter().map(|r| r.symbol.clone()).collect::<Vec<_>>()
    };
    assert_eq!(names(&h.gain_harvest_candidates), ["NIFTYBEES.NS"]);
    // The liquid ETF's loss is not a 111A/112A loss either.
    assert!(h.loss_candidates.is_empty());
    let mut left_out: Vec<&str> = h.other_rules.iter().map(|o| o.symbol.as_str()).collect();
    left_out.sort();
    assert_eq!(left_out, ["GOLDBEES.NS", "LIQUIDBEES.NS"]);
}

#[test]
fn tax_export_and_advance_tax_skip_non_equity_etfs() {
    let mut p = etf_portfolio("GOLDBEES.NS");
    p.add_lot(
        "NIFTYBEES.NS",
        Lot::new(100.0, 60.0, "2026-05-04", "manual"),
    );
    p.sell_fifo("NIFTYBEES.NS", 100.0, 75.0, "2026-09-10", "manual")
        .unwrap();
    let schedule = crate::tax_export::india_schedule(
        &p.realized,
        day("2026-04-01"),
        |_| None,
        &Default::default(),
    );
    assert_eq!(schedule.sales.len(), 1);
    assert_eq!(schedule.sales[0].symbol, "NIFTYBEES.NS");
    assert_eq!(schedule.other_rules, ["GOLDBEES.NS"]);
    assert_eq!(schedule.summary.stcg_gains, 1_500.0);
    assert!(schedule.notes.iter().any(|n| n.contains("GOLDBEES.NS")));
    // Only the NIFTYBEES gain is in the advance-tax base.
    let adv = super::planning::advance_tax_schedule(
        &p,
        Some("2026-27"),
        &[],
        &Default::default(),
        &Default::default(),
    )
    .unwrap();
    assert_eq!((adv.total_stcg, adv.total_ltcg), (1_500.0, 0.0));
}

#[test]
fn movers_leave_out_quotes_without_a_change() {
    let quotes = [
        quote("A", Some(1.0), Some(3.0)),
        quote("B", Some(1.0), None),
        quote("C", Some(1.0), Some(-2.0)),
        quote("D", None, Some(9.0)),
        quote("E", Some(1.0), Some(0.5)),
    ];
    let (gainers, losers) = mover_rows(&quotes, 2);
    let g: Vec<&str> = gainers.iter().map(|r| r.symbol.as_str()).collect();
    let l: Vec<&str> = losers.iter().map(|r| r.symbol.as_str()).collect();
    assert_eq!(g, ["A", "E"]);
    assert_eq!(l, ["C"]);
    assert_eq!((gainers[0].side, gainers[0].rank), ("gainer", 1));
    assert_eq!((losers[0].side, losers[0].rank), ("loser", 1));
    assert_columns::<MoverRow>(&gainers[0]);
}

#[test]
fn movers_never_mix_rising_and_falling_sides() {
    // Broad up day: the smallest changes are still positive — they must not
    // appear under losers.
    let up_day = [
        quote("UP1", Some(1.0), Some(2.0)),
        quote("UP2", Some(1.0), Some(1.0)),
        quote("UP3", Some(1.0), Some(0.1)),
        quote("FLAT", Some(1.0), Some(0.0)),
    ];
    let (gainers, losers) = mover_rows(&up_day, 10);
    assert!(losers.is_empty(), "no negative changes → no losers");
    assert!(gainers.iter().all(|r| r.change_percent > 0.0));
    assert_eq!(
        gainers
            .iter()
            .map(|r| r.symbol.as_str())
            .collect::<Vec<_>>(),
        ["UP1", "UP2", "UP3"]
    );

    let down_day = [
        quote("DN1", Some(1.0), Some(-0.1)),
        quote("DN2", Some(1.0), Some(-1.0)),
        quote("DN3", Some(1.0), Some(-2.0)),
    ];
    let (gainers, losers) = mover_rows(&down_day, 10);
    assert!(gainers.is_empty(), "no positive changes → no gainers");
    assert_eq!(
        losers.iter().map(|r| r.symbol.as_str()).collect::<Vec<_>>(),
        ["DN3", "DN2", "DN1"]
    );
    assert!(losers.iter().all(|r| r.change_percent < 0.0));
}

#[test]
fn return_row_needs_two_closes() {
    let d = |s: &str, p: f64| (day(s), p);
    assert!(return_row("5d", "1 Week", &[d("2026-01-01", 100.0)]).is_none());
    let r = return_row(
        "1mo",
        "1 Month",
        &[
            d("2026-01-01", 100.0),
            d("2026-01-15", 105.0),
            d("2026-02-01", 110.0),
        ],
    )
    .unwrap();
    assert_eq!(r.return_percent, 10.0);
    assert_eq!(r.growth_of_100000, 110000.0);
    // A month is too short to annualize.
    assert_eq!(r.annualized_percent, None);
    assert_columns(&r);
}

#[test]
fn annualized_return_uses_calendar_time_for_stocks_and_crypto() {
    // 366 daily crypto closes (one per calendar day) from 100 to 200: the
    // span is 365 days, so the annualized return is the return, +100%.
    let crypto: Vec<(chrono::NaiveDate, f64)> = (0..366)
        .map(|i| {
            let t = i as f64 / 365.0;
            (
                day("2025-01-01") + chrono::Duration::days(i),
                100.0 * 2.0_f64.powf(t),
            )
        })
        .collect();
    let r = return_row("1y", "1 Year", &crypto).unwrap();
    assert!((r.annualized_percent.unwrap() - 100.0).abs() < 0.5, "{r:?}");
    // 252 stock sessions over the same 365 days give the same answer: the
    // number of bars no longer matters.
    let stock: Vec<(chrono::NaiveDate, f64)> = (0..253)
        .map(|i| {
            let t = i as f64 / 252.0;
            let days = (i as f64 / 252.0 * 365.0).round() as i64;
            (
                day("2025-01-01") + chrono::Duration::days(days),
                100.0 * 2.0_f64.powf(t),
            )
        })
        .collect();
    let r = return_row("1y", "1 Year", &stock).unwrap();
    assert!((r.annualized_percent.unwrap() - 100.0).abs() < 0.5, "{r:?}");
    // +300% over about five years (1,826 days): CAGR = 4^(1/5) - 1 = 31.95%.
    let five = [(day("2021-01-01"), 100.0), (day("2026-01-01"), 400.0)];
    let r = return_row("5y", "5 Years", &five).unwrap();
    assert!((r.annualized_percent.unwrap() - 31.95).abs() < 0.1, "{r:?}");
}

#[test]
fn correlation_matrix_has_a_unit_diagonal_and_nulls_for_gaps() {
    let start = day("2026-01-01");
    let dated = |v: Vec<f64>| -> Vec<(chrono::NaiveDate, f64)> {
        v.into_iter()
            .enumerate()
            .map(|(i, x)| (start + chrono::Duration::days(i as i64), x))
            .collect()
    };
    let a = closes(60);
    let series = vec![
        ("A".to_string(), dated(a.clone())),
        ("B".to_string(), dated(a.iter().map(|x| x * 2.0).collect())),
        ("EMPTY".to_string(), Vec::new()),
    ];
    let m = correlation_matrix(&series);
    assert_eq!(m[0][0], Some(1.0));
    assert_eq!(m[0][1], Some(1.0));
    assert_eq!(m[0][2], None);
    assert_eq!(
        correlation_csv(&["A", "B", "EMPTY"], &m),
        "symbol,A,B,EMPTY\nA,1.0,1.0,\nB,1.0,1.0,\nEMPTY,,,1.0\n"
    );
}

#[test]
fn technical_json_has_the_documented_keys() {
    let c = closes(250);
    let v = technical_json("TCS.NS", Some("INR"), "1y", "1d", &c, &c, &c, &[1000; 250]);
    assert_eq!(
        keys(&v),
        [
            "symbol",
            "currency",
            "period",
            "interval",
            "bars",
            "price",
            "sma_10",
            "sma_20",
            "sma_50",
            "sma_100",
            "sma_200",
            "ema_12",
            "ema_26",
            "rsi_14",
            "rsi_signal",
            "macd",
            "bollinger",
            "atr_14",
            "atr_percent",
            "vwap",
            "bias"
        ]
    );
    assert_eq!(keys(&v["macd"]), ["line", "signal", "histogram", "trend"]);
    assert_eq!(
        keys(&v["bollinger"]),
        ["upper", "middle", "lower", "position"]
    );
    assert_eq!(keys(&v["bias"]), ["verdict", "bullish", "bearish"]);
    assert!(v["sma_200"].is_number());
    // Every string in the output describes data; none reads as advice.
    crate::action::testing::assert_action_well_formed(&v.to_string());

    // A steep rise and a steep fall give both extreme RSI readings.
    let up: Vec<f64> = (0..250).map(|i| 100.0 + i as f64).collect();
    let down: Vec<f64> = (0..250).map(|i| 500.0 - i as f64).collect();
    for c in [&up, &down] {
        let v = technical_json("X", None, "1y", "1d", c, c, c, &[1000; 250]);
        assert!(v["rsi_signal"].is_string());
        assert!(
            matches!(
                v["bias"]["verdict"].as_str(),
                Some("bullish" | "bearish" | "neutral")
            ),
            "unexpected bias.verdict: {}",
            v["bias"]["verdict"]
        );
        crate::action::testing::assert_action_well_formed(&v.to_string());
    }

    // Too few bars for the long averages: null, not 0.
    let short = closes(40);
    let v = technical_json("X", None, "3mo", "1d", &short, &short, &short, &[1; 40]);
    assert!(v["sma_200"].is_null());
}

#[test]
fn risk_json_has_the_documented_keys() {
    let v = risk_json("TCS.NS", Some("INR"), "1y", &closes(250));
    assert_eq!(
        keys(&v),
        [
            "symbol",
            "currency",
            "period",
            "interval",
            "bars",
            "price",
            "return_percent",
            "volatility_percent",
            "risk_level",
            "risk_free_rate_percent",
            "sharpe",
            "sortino",
            "calmar",
            "max_drawdown",
            "var_95_percent",
            "var_99_percent"
        ]
    );
    assert_eq!(
        keys(&v["max_drawdown"]),
        ["percent", "peak_price", "trough_price", "trading_days"]
    );
}

#[test]
fn risk_ratios_use_the_risk_free_rate_of_the_currency() {
    let c = closes(250);
    let inr = risk_json("TCS.NS", Some("INR"), "1y", &c);
    assert_eq!(inr["risk_free_rate_percent"], 7.0);
    let want = crate::technical::sharpe_ratio_with(&c, 0.07, 252.0).unwrap();
    assert!((inr["sharpe"].as_f64().unwrap() - want).abs() < 1e-3);
    let usd = risk_json("AAPL", Some("USD"), "1y", &c);
    assert_eq!(usd["risk_free_rate_percent"], 4.5);
    assert_ne!(inr["sharpe"], usd["sharpe"]);
}

#[test]
fn dividend_json_without_a_dividend_has_no_projections() {
    let v = dividend_json("X.NS", Some("INR"), 100.0, 0.0);
    assert_eq!(v["pays_dividend"], false);
    assert_eq!(v["income"].as_array().unwrap().len(), 0);

    let v = dividend_json("X.NS", Some("INR"), 100.0, 0.05);
    assert_eq!(
        keys(&v),
        [
            "symbol",
            "currency",
            "price",
            "pays_dividend",
            "dividend_yield_percent",
            "annual_dividend_per_share",
            "income",
            "drip"
        ]
    );
    assert_eq!(v["dividend_yield_percent"], 5.0);
    assert_eq!(v["income"][0]["annual_income"], 5000.0);
    let years: Vec<i64> = v["drip"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["year"].as_i64().unwrap())
        .collect();
    assert_eq!(years, [1, 5, 10]);
}

#[test]
fn backtest_json_and_trade_rows() {
    use crate::backtest::costs::{CostModel, CostPreset};
    use crate::backtest::engine::{self, Fill, SimConfig};
    use crate::backtest::{Bars, rules};

    let closes: Vec<f64> = (0..120)
        .map(|i| 100.0 + (i as f64 * 0.2).sin() * 10.0)
        .collect();
    let bars = Bars::from_closes(&closes);
    let def = rules::load("rsi").unwrap();
    let signals = def.compile().unwrap().signals(&bars).unwrap();
    let costs = CostModel::in_delivery();
    let cfg = SimConfig::single(100_000.0, Fill::NextOpen, costs.clone());
    let asset = engine::Asset {
        symbol: "X.NS",
        bars: &bars,
        signals: &signals,
    };
    let net = engine::simulate(std::slice::from_ref(&asset), &cfg);
    let gross = engine::simulate(
        &[asset],
        &SimConfig {
            costs: CostModel::none(),
            ..cfg
        },
    )
    .metrics();
    assert!(!net.trades.is_empty());
    assert_columns(&net.trades[0]);

    let opts = BacktestOpts {
        strategy: "rsi".into(),
        params: vec![],
        costs: CostPreset::Auto,
        brokerage: None,
        slippage_bps: None,
        fill: Fill::NextOpen,
        capital: 100_000.0,
        fmt: Format::Json,
        deploy_paper: None,
        cash_sweep_pct: None,
        regime: Vec::new(),
        monte_carlo: false,
    };
    let v = single_json(
        "X.NS",
        Some("INR"),
        "2y",
        &bars,
        &def,
        &opts,
        &costs,
        &net,
        &gross,
        5.0,
        None,
    )
    .unwrap();
    assert_eq!(
        keys(&v),
        [
            "symbol",
            "currency",
            "strategy",
            "period",
            "interval",
            "bars",
            "start",
            "end",
            "fill",
            "capital",
            "start_value",
            "end_value",
            "total_return_percent",
            "cagr_percent",
            "max_drawdown_percent",
            "sharpe",
            "sortino",
            "exposure_percent",
            "trade_count",
            "win_rate_percent",
            "avg_win_percent",
            "avg_loss_percent",
            "profit_factor",
            "costs_paid",
            "gross_return_percent",
            "buy_hold_return_percent",
            "alpha_percent",
            "skipped_entries",
            "costs",
            "cost_model",
            "rules",
            "trades",
            "equity"
        ]
    );
    assert_eq!(v["strategy"], "rsi");
    assert_eq!(v["fill"], "next-open");
    assert_eq!(v["trade_count"], net.trades.len());
    assert_eq!(v["trades"][0]["exit_reason"], "signal");
    assert_eq!(v["equity"][0]["date"], "2024-01-01");
}

#[test]
fn empty_sim_history_is_not_an_error() {
    let history = SimHistory::default();
    let v = sim_history_json(&history, Market::In, &history.stats("IN"));
    assert_eq!(keys(&v), ["stats", "confidence", "sessions"]);
    assert_eq!(v["stats"]["days"], 0);
    assert!(v["confidence"].is_null());
    assert_eq!(v["sessions"].as_array().unwrap().len(), 0);
}

#[test]
fn quote_and_compare_rows_match_their_columns() {
    let q = quote("TCS.NS", Some(1.0), Some(1.0));
    assert_columns(&QuoteRow::from(&q));
    assert_columns(&CompareRow::from(&q));
}

#[test]
fn inline_rows_match_their_columns() {
    assert_columns(&crate::views::IndexRow {
        region: "Indian Markets".into(),
        symbol: "^NSEI".into(),
        name: "NIFTY 50".into(),
        price: None,
        change: None,
        change_percent: None,
        currency: None,
    });
    assert_columns(&super::overview::SearchRow {
        symbol: None,
        name: None,
        quote_type: None,
        exchange: None,
    });
    assert_columns(&super::markets::SectorRow {
        sector: "IT".into(),
        symbol: "^CNXIT".into(),
        price: None,
        change_percent: None,
        currency: None,
    });
    assert_columns(&super::markets::ScreenRow {
        symbol: "TCS.NS".into(),
        name: None,
        price: None,
        change_percent: None,
        pe: None,
        market_cap: None,
        dividend_yield: None,
        currency: None,
        cap_tier: "unknown",
    });
    let quote = crate::api::Quote {
        symbol: Some("TCS.NS".into()),
        regular_market_price: Some(3_500.0),
        two_hundred_day_average: Some(3_400.0),
        ..Default::default()
    };
    assert_columns(&crate::screen_query::Match::new(
        &quote,
        &crate::screen_query::Row::from_quote(&quote, 1e7),
    ));
    for row in crate::screen_query::field_rows(crate::market::Market::In) {
        assert_columns(&row);
    }
    assert_columns(&super::holdings::AlertRow {
        index: 0,
        symbol: "TCS.NS".into(),
        condition: "above".into(),
        target: 1.0,
        period: None,
        description: "above 1.00".into(),
        created_at: "2026-01-01 09:15".into(),
    });
    assert_columns(&crate::views::Bar {
        time: None,
        open: None,
        high: None,
        low: None,
        close: None,
        volume: None,
        ts: 0,
    });
}

#[test]
fn benchmark_json_and_csv_shapes() {
    use super::planning::{BenchmarkRow, Flagged, benchmark_json};
    use crate::benchmark::{HoldingDays, analyze};
    let row = BenchmarkRow {
        symbol: "TCS.NS".into(),
        sector: "Technology".into(),
        avg_weight: 100.0,
        end_weight: 100.0,
        return_pct: 2.0,
        contribution: 2.0,
        active_contribution: 1.0,
        days_held: 2,
        days_unpriced: 0,
        flag: None,
    };
    assert_columns(&row);
    let calendar: Vec<chrono::NaiveDate> = (0..3)
        .map(|i| day("2026-01-01") + chrono::Days::new(i))
        .collect();
    let holdings = vec![HoldingDays {
        symbol: "TCS.NS".into(),
        sector: "Technology".into(),
        qty: vec![10.0; 3],
        price: vec![Some(100.0), Some(101.0), Some(102.0)],
    }];
    let a = analyze(&calendar, &[Some(1.0), Some(1.0), Some(1.01)], &holdings).unwrap();
    let flagged = [Flagged {
        symbol: "X.NS".into(),
        reason: "no price history — left out".into(),
    }];
    let v = benchmark_json(
        Some(&a),
        ("^NSEI", "NIFTY 50", Some("INR")),
        "INR",
        "1y",
        &[row],
        &flagged,
    );
    assert_eq!(
        keys(&v),
        [
            "benchmark",
            "base_currency",
            "period",
            "start",
            "end",
            "trading_days",
            "portfolio_return",
            "benchmark_return",
            "excess_return",
            "portfolio_annualized",
            "benchmark_annualized",
            "metrics",
            "holdings",
            "sectors",
            "flagged",
            "series"
        ]
    );
    assert_eq!(
        keys(&v["benchmark"]),
        ["symbol", "name", "currency", "converted_to_base"]
    );
    assert_eq!(
        keys(&v["metrics"]),
        [
            "observations",
            "alpha",
            "beta",
            "tracking_error",
            "information_ratio",
            "correlation"
        ]
    );
    assert_eq!(
        keys(&v["sectors"][0]),
        [
            "sector",
            "holdings",
            "avg_weight",
            "end_weight",
            "return_pct",
            "contribution",
            "active_contribution"
        ]
    );
    assert_eq!(keys(&v["series"][0]), ["date", "portfolio", "benchmark"]);
    assert_eq!(v["portfolio_return"], 2.0);
    assert_eq!(v["benchmark_return"], 1.0);
    assert_eq!(keys(&v["flagged"][0]), ["symbol", "reason"]);
    // Nothing held: the same keys with nulls and empty lists.
    let empty = benchmark_json(None, ("^NSEI", "NIFTY 50", None), "INR", "1y", &[], &[]);
    assert_eq!(keys(&empty), keys(&v));
    assert!(empty["portfolio_return"].is_null());
}

#[test]
fn goal_and_tax_export_json_shapes() {
    // Existing keys stay; new ones are only added (docs/commands.md lists both).
    let has = |v: &serde_json::Value, wanted: &[&str]| {
        let have = keys(v);
        for w in wanted {
            assert!(have.contains(w), "missing `{w}` in {have:?}");
        }
    };
    let plan = serde_json::to_value(crate::goals::plan_sip(1e7, 2, 12.0, 10.0, 0.0)).unwrap();
    has(
        &plan,
        &[
            "target",
            "years",
            "months",
            "annual_return_pct",
            "effective_annual_pct",
            "step_up_pct",
            "savings",
            "savings_future_value",
            "monthly_sip",
            "final_monthly_sip",
            "total_invested",
            "gains",
            "lump_sum_today",
            "schedule",
        ],
    );
    assert_eq!(
        keys(&plan["schedule"][0]),
        ["year", "monthly_sip", "invested", "value"]
    );
    let report = serde_json::to_value(crate::goals::report_sip(&crate::goals::SipRequest::new(
        1e6,
        12,
        crate::goals::Region::India,
    )))
    .unwrap();
    has(
        &report,
        &[
            "target",
            "monthly_sip",
            "total_invested",
            "gains",
            "lump_sum_today",
            "schedule",
            "monthly_schedule",
            "regime",
            "tax",
            "net_after_tax",
            "monthly_sip_for_net_target",
            "percentiles",
            "sensitivity",
            "warnings",
        ],
    );
    has(
        &report["percentiles"],
        &["p10", "p50", "p90", "success_prob_pct"],
    );
    assert_eq!(
        keys(&report["sensitivity"][0]),
        ["return_pct", "monthly_sip"]
    );
    let retire = serde_json::to_value(crate::goals::plan_retirement(
        80_000.0, 20, 30, 6.0, 12.0, 7.0, 0.0, 0.0,
    ))
    .unwrap();
    has(
        &retire,
        &[
            "monthly_expense_today",
            "years_to_retire",
            "years_in_retirement",
            "inflation_pct",
            "return_pre_pct",
            "return_post_pct",
            "monthly_expense_at_retirement",
            "corpus",
            "sip",
            "initial_withdrawal_rate_pct",
            "crash_survival_years",
        ],
    );
    let mut req = crate::goals::SipRequest::new(0.0, 0, crate::goals::Region::India);
    req.return_pct = Some(12.0);
    let edu = serde_json::to_value(crate::goals::plan_education(25e5, 120, 8.0, req)).unwrap();
    has(
        &edu,
        &["cost_today", "years", "inflation_pct", "future_cost", "sip"],
    );

    let sale = crate::portfolio::Sale {
        symbol: "TCS.NS".into(),
        qty: 1.0,
        buy_date: "2024-01-10".into(),
        buy_price: 3500.0,
        sell_date: "2025-06-02".into(),
        sell_price: 4100.0,
        buy_date_estimated: false,
        source: "manual".into(),
        order_id: None,
        intraday: false,
        account: None,
        origin: None,
        bonuses: Vec::new(),
        bonus_shares: false,
        charges: None,
        fx_currency: None,
        buy_fx_rate: None,
    };
    let india = serde_json::to_value(crate::tax_export::india_schedule(
        std::slice::from_ref(&sale),
        day("2025-04-01"),
        |_| None,
        &Default::default(),
    ))
    .unwrap();
    let schedule_keys = [
        "country",
        "tax_year",
        "period_start",
        "period_end",
        "currency",
        "disclaimer",
        "sales",
        "summary",
        "other_currency",
        "virtual_digital_assets",
        "intraday_sales",
        "intraday_gain",
        "other_rules",
        "notes",
    ];
    assert_eq!(keys(&india), schedule_keys);
    assert_eq!(
        keys(&india["sales"][0]),
        [
            "section",
            "term",
            "isin",
            "scrip",
            "symbol",
            "quantity",
            "sale_date",
            "sale_price",
            "sale_value",
            "purchase_date",
            "purchase_price",
            "cost",
            "actual_cost",
            "holding_days",
            "gain",
            "grandfathered",
            "purchase_date_estimated"
        ]
    );
    let us_sale = crate::portfolio::Sale {
        symbol: "AAPL".into(),
        ..sale
    };
    let us = serde_json::to_value(crate::tax_export::us_schedule(
        &[us_sale],
        &[],
        day("2025-01-01"),
    ))
    .unwrap();
    let us_keys: Vec<&str> = schedule_keys
        .iter()
        .copied()
        .filter(|k| {
            ![
                "virtual_digital_assets",
                "intraday_sales",
                "intraday_gain",
                "other_rules",
            ]
            .contains(k)
        })
        .flat_map(|k| {
            // The US schedule lists its wash sales after the summary.
            if k == "summary" {
                vec![k, "wash_sales"]
            } else {
                vec![k]
            }
        })
        .collect();
    assert_eq!(keys(&us), us_keys);
    assert_eq!(
        keys(&us["sales"][0]),
        [
            "part",
            "description",
            "symbol",
            "quantity",
            "date_acquired",
            "date_sold",
            "proceeds",
            "cost_basis",
            "code",
            "adjustment",
            "gain_or_loss",
            "date_acquired_estimated",
            "holding_days_added"
        ]
    );
}

/// One portfolio with a listed share, an equity fund, a liquid fund, crypto,
/// an SGB and a gold ETF: every India tax command must put the same two
/// sales in Sec. 111A/112A.
#[test]
fn india_tax_commands_classify_the_same_portfolio_alike() {
    use crate::offmarket::{Mark, PriceSource};
    // (symbol, AMFI category, gain on the sale, quote used for the open lots)
    let rows: [(&str, Option<&str>, f64); 6] = [
        ("TCS.NS", None, 1_000.0),
        ("MF:100001", Some("Equity Scheme - Flexi Cap Fund"), 3_000.0),
        ("MF:100002", Some("Debt Scheme - Liquid Fund"), 2_000.0),
        ("BTC-INR", None, 4_000.0),
        ("SGBNOV26.NS", None, 5_000.0),
        ("GOLDBEES.NS", None, 6_000.0),
    ];
    // 20 units bought at 100, 10 sold at 100 + gain/10, 10 left at 100 and priced at 90.
    let mut p = Portfolio::default();
    for (symbol, _, gain) in rows {
        p.add_lot(symbol, Lot::new(20.0, 100.0, "2026-05-04", "manual"));
        p.sell_fifo(symbol, 10.0, 100.0 + gain / 10.0, "2026-09-10", "manual")
            .unwrap();
    }
    let quotes: Vec<Quote> = rows
        .iter()
        .map(|(s, _, _)| quote(s, Some(90.0), None))
        .collect();
    let mut val = valued(&p, quotes);
    for (symbol, category, _) in rows {
        val.off.marks.push(Mark {
            symbol: symbol.into(),
            name: None,
            source: PriceSource::AmfiNav,
            as_of: None,
            category: category.map(String::from),
        });
    }
    let today = day("2026-11-01");

    // `tax in`: ₹1,000 + ₹3,000 short-term gain.
    let report = tax_report(Country::India, &p, &val, today);
    assert_eq!(report.realized.st_gain, 4_000.0);
    assert_eq!(report.sales.len(), 2);
    let left_out: Vec<&str> = report
        .other_rules
        .iter()
        .map(|o| o.symbol.as_str())
        .collect();
    for symbol in ["MF:100002", "BTC-INR", "SGBNOV26.NS", "GOLDBEES.NS"] {
        assert!(left_out.contains(&symbol), "tax in leaves out {symbol}");
    }

    // `tax export in`.
    let schedule =
        crate::tax_export::india_schedule(&p.realized, day("2026-04-01"), |_| None, &val.off);
    let mut exported: Vec<&str> = schedule.sales.iter().map(|r| r.symbol.as_str()).collect();
    exported.sort();
    assert_eq!(exported, ["MF:100001", "TCS.NS"]);
    assert_eq!(schedule.summary.stcg_gains, 4_000.0);
    assert_eq!(schedule.virtual_digital_assets, ["BTC-INR"]);

    // `tax advance`.
    let s = super::planning::advance_tax_schedule(
        &p,
        Some("2026-27"),
        &[],
        &val.off,
        &Default::default(),
    )
    .unwrap();
    assert_eq!((s.total_stcg, s.total_ltcg), (4_000.0, 0.0));

    // `harvest`: only the open lots of the same two symbols are candidates.
    let h = super::holdings::compute_harvest(&p, &val, Market::In, today);
    let mut candidates: Vec<&str> = h
        .loss_candidates
        .iter()
        .map(|c| c.symbol.as_str())
        .collect();
    candidates.sort();
    assert_eq!(candidates, ["MF:100001", "TCS.NS"]);
    let skipped: Vec<&str> = h.other_rules.iter().map(|o| o.symbol.as_str()).collect();
    assert!(skipped.contains(&"BTC-INR"), "harvest leaves out crypto");
}

#[tokio::test]
async fn harvest_counts_the_sale_of_a_fund_no_longer_held() {
    use crate::views::fixtures::Fixture;
    // PPFAS Flexi Cap (equity fund, AMFI 122639): 100 units bought at 100 in
    // January 2024, all sold at 180 on 2026-06-10, so it is no longer held.
    // Long term: gain 100 × (180 - 100) = ₹8,000 of the ₹1,25,000 exemption.
    let mut p = Portfolio::default();
    p.add_lot("TCS.NS", Lot::new(10.0, 3500.0, "2024-01-10", "manual"));
    p.add_lot("MF:122639", Lot::new(100.0, 100.0, "2024-01-10", "manual"));
    p.sell_fifo("MF:122639", 100.0, 180.0, "2026-06-10", "manual")
        .unwrap();
    assert!(p.holding("MF:122639").is_none());
    let mut src = Fixture::default();
    src.navall = Some(crate::offmarket::tests::navall());

    let (h, _) = super::holdings::harvest_summary(&src, &p, Market::In, day("2026-11-01"))
        .await
        .unwrap();
    assert_eq!(h.ltcg_exemption_limit, 125_000.0);
    assert_eq!(h.ltcg_exemption_remaining, 117_000.0);

    // Valuing only what is held (the old `harvest`) loses the mark, so the
    // sale drops out and the whole exemption looks unused.
    let held = valued(&p, vec![quote("TCS.NS", Some(4100.0), None)]);
    let old = super::holdings::compute_harvest(&p, &held, Market::In, day("2026-11-01"));
    assert_eq!(old.ltcg_exemption_remaining, 125_000.0);
}

#[tokio::test]
async fn harvest_counts_a_split_the_lots_have_not_taken_yet() {
    use crate::views::fixtures::Fixture;
    // 100 TCS at 3,000 (2023); a 2:1 split went ex on 2026-10-01 and is not
    // applied to the lot. At 1,550 the 200 shares are a gain of 10,000, not
    // a 1,45,000 loss on 100.
    let p = lots(&[("TCS.NS", 100.0, 3000.0, "2023-01-02")]);
    let mut src = Fixture::default();
    src.quotes = vec![crate::views::fixtures::quote(
        "TCS.NS",
        Some(1550.0),
        0.0,
        "INR",
    )];
    src.splits = vec![(
        "TCS.NS".into(),
        vec![crate::portfolio::Split::new("2026-10-01", 2.0, 1.0)],
    )];
    let (h, _) = super::holdings::harvest_summary(&src, &p, Market::In, day("2026-11-01"))
        .await
        .unwrap();
    assert!(h.loss_candidates.is_empty(), "{:?}", h.loss_candidates);
    assert_eq!(h.total_lt_loss_harvestable, 0.0);
    assert!(
        h.notes.iter().any(|n| n.contains("TCS.NS split pending")),
        "{:?}",
        h.notes
    );

    // A price from before the ex-date is still in the old share count: the
    // lot is valued as recorded, so its real loss is offered.
    src.quotes[0].regular_market_price = Some(2900.0);
    src.quotes[0].regular_market_time = Some(
        day("2026-09-30")
            .and_hms_opt(10, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp(),
    );
    let (h, _) = super::holdings::harvest_summary(&src, &p, Market::In, day("2026-11-01"))
        .await
        .unwrap();
    assert_eq!(h.loss_candidates.len(), 1);
    assert_eq!(h.loss_candidates[0].shares, 100.0);
    assert_eq!(h.total_lt_loss_harvestable, 10_000.0);
}

#[tokio::test]
async fn a_planned_sell_takes_the_lots_portfolio_sell_records() {
    // 100 TCS since 2023 and 50 bought on the plan day, one account: the
    // recorded sale nets the day's buy first (intraday), so the plan's lots
    // and gain must be that buy's too.
    let mut p = Portfolio::default();
    p.add_lot("TCS.NS", Lot::new(100.0, 3000.0, "2023-01-02", "manual"));
    p.add_lot("TCS.NS", Lot::new(50.0, 4000.0, "2026-11-02", "manual"));
    let mut src = crate::views::fixtures::Fixture::default();
    src.quotes = vec![crate::views::fixtures::quote(
        "TCS.NS",
        Some(4050.0),
        0.0,
        "INR",
    )];
    let args = super::portfolio::RebalanceArgs {
        raise: Some(80_000.0),
        ..Default::default()
    };
    let (plan, _) =
        super::portfolio::rebalance_plan_on(&src, &p, &args, Market::In, None, day("2026-11-02"))
            .await
            .unwrap();
    let tcs = plan.items.iter().find(|i| i.symbol == "TCS.NS").unwrap();
    assert!(tcs.diff_shares > 0.0 && tcs.diff_shares <= 50.0);
    assert_eq!(tcs.lots[0].lot_no, 2, "{:?}", tcs.lots);
    let planned: f64 = tcs.lots.iter().map(|l| l.gain).sum();
    let mut q = p.clone();
    let sales = q
        .sell_fifo("TCS.NS", tcs.diff_shares, 4050.0, "2026-11-02", "manual")
        .unwrap();
    let recorded: f64 = sales.iter().map(|s| s.gain()).sum();
    assert!((planned - recorded).abs() < 1e-6, "{planned} vs {recorded}");
    assert!(sales.iter().all(|s| s.intraday));
}

#[tokio::test]
async fn the_rebalance_tax_baseline_counts_a_pending_demerger_in_this_years_sales() {
    // RELIANCE held through the Jio Financial demerger (record date
    // 2023-07-20, 4.68% of the cost to the new company) not applied yet; 10
    // of the 20 sold this year. The plan's tax so far counts that sale at
    // its reduced cost, as its inputs count the lots.
    let mut p = Portfolio::default();
    p.add_lot(
        "RELIANCE.NS",
        Lot::new(20.0, 2000.0, "2022-01-10", "manual"),
    );
    p.sell_fifo("RELIANCE.NS", 10.0, 3000.0, "2026-06-01", "manual")
        .unwrap();
    let src = crate::views::fixtures::Fixture::default();
    let got = super::portfolio::plan_inputs(
        &src,
        &p,
        &Default::default(),
        Market::In,
        day("2026-11-01"),
        None,
    )
    .await
    .unwrap();
    assert!(
        (got.portfolio.realized[0].buy_price - 1906.4).abs() < 1e-6,
        "{}",
        got.portfolio.realized[0].buy_price
    );
    assert_eq!(p.realized[0].buy_price, 2000.0);
}

#[tokio::test]
async fn rebalance_leaves_elss_units_in_their_lock_in_alone() {
    use crate::views::fixtures::Fixture;
    // An ELSS fund at NAV 100: 100 units bought 2022-06-01 (free since
    // 2025-06-01), 300 bought 2025-01-10 (locked until 2028-01-10) and 50
    // with only an estimated date (counted as locked), next to 100 units of
    // a flexi-cap fund. A 10/90 target would sell about 400 units of the
    // ELSS fund: only the 100 free ones are sold.
    let elss = "Open Ended Schemes(Equity Scheme - ELSS)\r
Axis Mutual Fund\r
120503;INF846K01EW2;-;Axis ELSS Tax Saver Fund;Direct Plan;Growth;100.0000;19-Oct-2026\r
";
    let mut p = Portfolio::default();
    p.add_lot("MF:120503", Lot::new(100.0, 50.0, "2022-06-01", "manual"));
    p.add_lot("MF:120503", Lot::new(300.0, 80.0, "2025-01-10", "manual"));
    let mut guessed = Lot::new(50.0, 90.0, "2025-02-10", "manual");
    guessed.date_estimated = true;
    p.add_lot("MF:120503", guessed);
    p.add_lot("MF:122639", Lot::new(100.0, 80.0, "2024-01-10", "manual"));
    let mut src = Fixture::default();
    src.navall = Some(format!("{}{elss}", crate::offmarket::tests::navall()));
    let args = super::portfolio::RebalanceArgs {
        targets: vec![("MF:120503".into(), 10.0), ("MF:122639".into(), 90.0)],
        ..Default::default()
    };
    // A fixed day between the unlocks of 2025-06-01 and 2028-01-10.
    let (plan, _) =
        super::portfolio::rebalance_plan_on(&src, &p, &args, Market::In, None, day("2026-11-01"))
            .await
            .unwrap();
    let fund = plan.items.iter().find(|i| i.symbol == "MF:120503").unwrap();
    assert_eq!(fund.current_value, 45_000.0);
    assert_eq!(fund.diff_shares, 100.0);
    assert!(fund.lots.iter().all(|l| l.lot_no == 1), "{:?}", fund.lots);
    assert!(
        plan.warnings
            .iter()
            .any(|w| w.contains("MF:120503: 350.000 units are in the ELSS three-year lock-in")),
        "{:?}",
        plan.warnings
    );
}

#[test]
fn tax_advance_for_an_old_year_uses_that_years_rate() {
    // Bought 2023-05-01 at 100, sold 2023-08-10 at 200: STCG ₹1,00,000 before
    // the July 2024 change, so 15% + 4% cess = ₹15,600 (not ₹20,800).
    let mut p = Portfolio::default();
    p.add_lot("TCS.NS", Lot::new(1000.0, 100.0, "2023-05-01", "manual"));
    p.sell_fifo("TCS.NS", 1000.0, 200.0, "2023-08-10", "manual")
        .unwrap();
    let off = crate::offmarket::OffMarket::default();
    let old =
        super::planning::advance_tax_schedule(&p, Some("2023-24"), &[], &off, &Default::default())
            .unwrap();
    assert_eq!(old.total_stcg, 100_000.0);
    assert!((old.total_tax_estimated - 15_600.0).abs() < 1e-6);
}

/// Hand-calculated `harvest` cases (India, today is 2026-11-01).
mod harvest_math {
    use super::*;
    use crate::commands::holdings::compute_harvest;

    fn harvest(p: &Portfolio, quotes: Vec<Quote>) -> crate::commands::holdings::HarvestSummary {
        compute_harvest(p, &valued(p, quotes), Market::In, day("2026-11-01"))
    }

    #[test]
    fn a_losing_lot_behind_older_gains_is_not_offered_as_a_loss() {
        // TCS: 100 @ 500 (2020) and 100 @ 1,500 (2026), price 1,200. Selling 100
        // (FIFO) books +70,000 LTCG; selling 200 books +70,000 - 30,000 = +40,000.
        let p = lots(&[
            ("TCS.NS", 100.0, 500.0, "2020-01-01"),
            ("TCS.NS", 100.0, 1500.0, "2026-05-04"),
        ]);
        let h = harvest(&p, vec![quote("TCS.NS", Some(1200.0), None)]);
        assert!(h.loss_candidates.is_empty());
        assert_eq!(h.estimated_loss_tax_saved, 0.0);
        let b = &h.fifo_blocked[0];
        assert_eq!(b.symbol, "TCS.NS");
        assert_eq!(b.shares_to_sell, 200.0);
        assert_eq!(b.net_result, 40_000.0);
        assert_eq!(b.lot_loss, 30_000.0);
    }

    #[test]
    fn a_loss_behind_a_bigger_loss_is_sold_through_fifo() {
        // 100 @ 2,000 then 100 @ 1,000 (both this year), price 1,500: the first
        // lot loses 50,000, the second gains 50,000. Selling 100 books -50,000.
        let p = lots(&[
            ("A.NS", 100.0, 2000.0, "2026-04-10"),
            ("A.NS", 100.0, 1000.0, "2026-05-04"),
        ]);
        let h = harvest(&p, vec![quote("A.NS", Some(1500.0), None)]);
        let c = &h.loss_candidates[0];
        assert_eq!((c.shares, c.st_pnl, c.pnl), (100.0, -50_000.0, -50_000.0));
        assert!(h.fifo_blocked.is_empty());
    }

    #[test]
    fn tax_saved_comes_from_the_estimate_with_this_years_gains() {
        // STCG 60,000 already realized this year; a 50,000 short-term loss
        // harvested. Tax goes 12,000 + 480 cess = 12,480 -> 2,000 + 80 = 2,080.
        let mut p = lots(&[("LOSER.NS", 100.0, 2000.0, "2026-05-04")]);
        p.add_lot("WINNER.NS", Lot::new(100.0, 1000.0, "2026-05-04", "manual"));
        p.sell_fifo("WINNER.NS", 100.0, 1600.0, "2026-09-10", "manual")
            .unwrap();
        let h = harvest(&p, vec![quote("LOSER.NS", Some(1500.0), None)]);
        assert_eq!(h.total_st_loss_harvestable, 50_000.0);
        assert_eq!(h.estimated_loss_tax_saved, 10_400.0);
        assert_eq!(h.loss_candidates[0].estimated_tax_saved, 10_400.0);
    }

    #[test]
    fn a_loss_with_nothing_to_offset_saves_nothing() {
        let p = lots(&[("LOSER.NS", 100.0, 2000.0, "2026-05-04")]);
        let h = harvest(&p, vec![quote("LOSER.NS", Some(1500.0), None)]);
        assert_eq!(h.loss_candidates.len(), 1);
        assert_eq!(h.total_st_loss_harvestable, 50_000.0);
        assert_eq!(h.estimated_loss_tax_saved, 0.0);
    }

    #[test]
    fn candidates_share_the_remaining_exemption() {
        // Three long-term winners with 1,00,000 gain each; ₹1.25 lakh is exempt.
        // The first takes 1,00,000 (saves 12.5% + 4% cess = 13,000), the second
        // the last 25,000 (3,250), the third nothing.
        let p = lots(&[
            ("A.NS", 100.0, 1000.0, "2024-01-10"),
            ("B.NS", 100.0, 1000.0, "2024-01-10"),
            ("C.NS", 100.0, 1000.0, "2024-01-10"),
        ]);
        let quotes = ["A.NS", "B.NS", "C.NS"]
            .map(|s| quote(s, Some(2000.0), None))
            .to_vec();
        let h = harvest(&p, quotes);
        assert_eq!(h.gain_harvest_candidates.len(), 2);
        let saved: Vec<f64> = h
            .gain_harvest_candidates
            .iter()
            .map(|c| c.estimated_tax_saved)
            .collect();
        assert_eq!(saved, [13_000.0, 3_250.0]);
        assert_eq!(h.ltcg_exemption_remaining, 125_000.0);
    }

    #[test]
    fn us_holdings_are_not_counted_as_rupees() {
        let mut p = Portfolio::default();
        p.add_lot("AAPL", Lot::new(10.0, 200.0, "2025-01-02", "manual"));
        p.add_lot("OLD.NS", Lot::new(10.0, 100.0, "2025-01-02", "manual"));
        let mut aapl = quote("AAPL", Some(140.0), None);
        aapl.currency = Some("USD".into());
        let h = harvest(&p, vec![aapl, quote("OLD.NS", Some(90.0), None)]);
        assert_eq!(h.other_currency, ["AAPL"]);
        let names: Vec<&str> = h
            .loss_candidates
            .iter()
            .map(|c| c.symbol.as_str())
            .collect();
        assert_eq!(names, ["OLD.NS"]);
        // Only the rupee holding's loss: 10 x 10 = 100.
        assert_eq!(
            h.total_lt_loss_harvestable + h.total_st_loss_harvestable,
            100.0
        );
    }
}

/// 100 shares bought in 2015 at 800: 60 sold on 2026-06-10 at 2,000, 40 held
/// and priced at 2,000. The 31 Jan 2018 price was 1,000.
fn grandfathered_portfolio() -> Portfolio {
    let mut p = Portfolio::default();
    p.add_lot("TCS.NS", Lot::new(100.0, 800.0, "2015-03-02", "manual"));
    p.sell_fifo("TCS.NS", 60.0, 2000.0, "2026-06-10", "manual")
        .unwrap();
    p
}

#[test]
fn tax_in_uses_the_grandfathered_cost_for_sales_and_open_lots() {
    let p = grandfathered_portfolio();
    let today = day("2026-11-01");
    let quotes = || vec![quote("TCS.NS", Some(2000.0), None)];

    let plain = tax_report(Country::India, &p, &valued(&p, quotes()), today);
    assert_eq!(plain.sales[0].gain, 72_000.0);
    assert!(!plain.sales[0].grandfathered);
    assert_eq!(plain.holdings[0].long_term_gain, 48_000.0);

    let mut val = valued(&p, quotes());
    val.fmv_2018 = crate::tax_export::Fmvs::flat(&[("TCS.NS", 1000.0)]);
    let r = tax_report(Country::India, &p, &val, today);
    assert_eq!(r.sales[0].gain, 60_000.0, "60 × (2,000 − 1,000)");
    assert!(r.sales[0].grandfathered);
    assert_eq!(r.realized.lt_gain, 60_000.0);
    assert_eq!(r.holdings[0].long_term_gain, 40_000.0);
}

#[test]
fn tax_in_puts_the_31_jan_2018_price_in_the_share_count_of_each_lot() {
    // 100 X bought at 500 in 2017; a 1:1 bonus in 2019 (Yahoo: 2:1) left
    // that lot at 100 and added 100 at 0. Yahoo's 31 Jan 2018 high, 1,000,
    // is in today's count: 2,000 a share of the 2017 lot. At 2,500 its cost
    // is max(500, min(2,000, 2,500)) = 2,000: +50,000, and the bonus lot
    // +2,50,000, all long term.
    use crate::portfolio::Split;
    use crate::tax_export::{Fmv2018, Fmvs};
    let mut p = Portfolio::default();
    p.add_lot("X.NS", Lot::new(100.0, 500.0, "2017-05-01", "manual"));
    let bonus = Split {
        bonus: Some("2019-06-12".into()),
        ..Split::new("2019-06-10", 2.0, 1.0)
    };
    p.apply_split("X.NS", &bonus);
    let today = day("2026-11-01");
    let quotes = || vec![quote("X.NS", Some(2500.0), None)];
    let mut val = valued(&p, quotes());
    let yahoo = Fmv2018::from_adjusted(1000.0, &[Split::new("2019-06-10", 2.0, 1.0)], "2026-11-01");
    val.fmv_2018 = Fmvs::new(&p, vec![("X.NS".into(), yahoo)], &[]);
    let r = tax_report(Country::India, &p, &val, today);
    assert_eq!(r.holdings[0].long_term_gain, 300_000.0);

    // Yahoo's price used as it is (the old way) counts the 2017 lot from
    // 1,000: a gain 1,00,000 too high.
    let mut old = valued(&p, quotes());
    old.fmv_2018 = Fmvs::flat(&[("X.NS", 1000.0)]);
    let r = tax_report(Country::India, &p, &old, today);
    assert_eq!(r.holdings[0].long_term_gain, 400_000.0);
}

#[test]
fn harvest_and_advance_tax_use_the_grandfathered_cost() {
    let p = grandfathered_portfolio();
    let fmvs = crate::tax_export::Fmvs::flat(&[("TCS.NS", 1000.0)]);

    let s =
        super::planning::advance_tax_schedule(&p, Some("2026-27"), &[], &Default::default(), &fmvs)
            .unwrap();
    assert_eq!(s.total_ltcg, 60_000.0);
    let s = super::planning::advance_tax_schedule(
        &p,
        Some("2026-27"),
        &[],
        &Default::default(),
        &Default::default(),
    )
    .unwrap();
    assert_eq!(s.total_ltcg, 72_000.0);

    let mut val = valued(&p, vec![quote("TCS.NS", Some(2000.0), None)]);
    val.fmv_2018 = fmvs;
    let h = super::holdings::compute_harvest(&p, &val, Market::In, day("2026-11-01"));
    // Exemption left: 1,25,000 − 60,000, the part of the held 40 shares' gain
    // (40,000) that fits is all of it.
    assert_eq!(h.ltcg_exemption_remaining, 65_000.0);
    assert_eq!(h.gain_harvest_candidates[0].lt_pnl, 40_000.0);
}

#[test]
fn pme_csv_row_columns_match_fields() {
    let row = super::planning::PmeRow {
        symbol: "AAPL".into(),
        actual_value: 1200.0,
        twin_value: 1100.0,
        value_added: 100.0,
        pme_ratio: Some(1.0909),
        direct_alpha_percent: Some(4.25),
        actual_xirr_percent: Some(18.5),
        twin_xirr_percent: Some(14.0),
    };
    assert_columns(&row);
}

#[tokio::test]
async fn pme_empty_portfolio_returns_zero_report() {
    let p = Portfolio::default();
    let src = views::fixtures::Fixture::default();
    let report =
        super::planning::portfolio_pme_report(&src, &p, Some("SPY"), Market::Us, Some("USD"))
            .await
            .unwrap();
    assert_eq!(report.summary.total_invested, 0.0);
    assert_eq!(report.summary.actual_value, 0.0);
    assert_eq!(report.summary.twin_value, 0.0);
    assert!(report.holdings.is_empty());
}

#[test]
fn income_holding_csv_row_columns_match_fields() {
    let row = crate::income::IncomeHoldingCsvRow {
        symbol: "ITC.NS".into(),
        shares: 100.0,
        current_price: 450.0,
        avg_cost: 200.0,
        annual_dividend_per_share: 15.0,
        annual_gross_income: 1500.0,
        current_yield_pct: 3.33,
        yoc_pct: 7.5,
        net_yield_pct: 6.75,
        annual_wht: 150.0,
        annual_net_income: 1350.0,
        payout_ratio_pct: "65.0%".into(),
        safety_badge: "SAFE".into(),
    };
    assert_columns(&row);
}

#[test]
fn monthly_income_csv_row_columns_match_fields() {
    let row = crate::income::MonthlyIncomeCsvRow {
        month: "2026-11".into(),
        label: "Nov 2026".into(),
        is_projected: true,
        gross_amount: 1500.0,
        wht_amount: 150.0,
        net_amount: 1350.0,
    };
    assert_columns(&row);
}

#[test]
fn upcoming_income_csv_row_columns_match_fields() {
    let row = crate::commands::UpcomingIncomeCsvRow {
        date: "2026-11-20".into(),
        symbol: "TCS.NS".into(),
        when: "in 12 days".into(),
        event: "Ex-Dividend Date".into(),
        held_shares: 50.0,
        detail: "Interim Dividend Rs 10".into(),
    };
    assert_columns(&row);
}

#[test]
fn portfolio_analyze_csv_has_one_flat_row_per_holding() {
    use crate::portfolio_analysis::{self as pa, LotInput, PositionInput};
    let day = |s: &str| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap();
    let holding = |sym: &str, price: f64| PositionInput {
        symbol: sym.into(),
        market: "India".into(),
        currency: Some("INR".into()),
        shares: 10.0,
        cost: 1000.0,
        value: Some(10.0 * price),
        fx_to_base: Some(1.0),
        price: Some(price),
        lots: vec![LotInput {
            qty: 10.0,
            price: 100.0,
            date: Some(day("2025-12-01")),
            estimated: false,
            cost_base: None,
        }],
        tax_country: Some(crate::tax::Country::India),
        ..Default::default()
    };
    let ctx = pa::Context {
        today: day("2026-11-15"),
        base_currency: "INR".into(),
        ..Default::default()
    };
    let a = pa::analyze(&[holding("A.NS", 80.0), holding("B.NS", 150.0)], &ctx);
    let rows = super::portfolio_analyze::csv_rows(&a);
    assert_eq!(rows.len(), 2);
    assert_columns(&rows[0]);
    let csv = crate::output::to_csv(&rows).unwrap();
    let mut lines = csv.lines();
    assert!(
        lines
            .next()
            .unwrap()
            .starts_with("symbol,name,market,currency,cap_tier")
    );
    // Largest first; the next lot turns long-term on 2 Dec 2026.
    let first = lines.next().unwrap();
    assert!(first.starts_with("B.NS,,India,INR,unknown"), "{first}");
    assert!(first.contains(",2026-12-02,17,"), "{first}");
    // The breakdowns, one table: a row per group in each grouping.
    let groups = super::portfolio_analyze::group_csv_rows(&a);
    assert_columns(&groups[0]);
    let kinds: Vec<&str> = groups.iter().map(|g| g.grouping_name()).collect();
    assert_eq!(kinds, ["market", "currency", "cap_tier", "sector"]);
    let csv = crate::output::to_csv(&groups).unwrap();
    assert!(
        csv.lines().nth(1).unwrap().starts_with("market,India,2,"),
        "{csv}"
    );
}

/// `harvest -m us` flags a loss candidate bought in the last 30 days.
#[test]
fn us_harvest_flags_a_recent_buy_inside_the_wash_sale_window() {
    // AAPL: 10 @ 200 (2026-01-05) and 5 @ 140 (2026-10-20), price 150. The
    // first lot is the loss; the second, a gain bought 12 days ago, stays
    // held and would replace it. MSFT has no recent buy.
    let p = lots(&[
        ("AAPL", 10.0, 200.0, "2026-01-05"),
        ("AAPL", 5.0, 140.0, "2026-10-20"),
        ("MSFT", 10.0, 400.0, "2026-02-02"),
    ]);
    let usd = |symbol: &str, price: f64| Quote {
        currency: Some("USD".into()),
        ..quote(symbol, Some(price), None)
    };
    let symbols: Vec<String> = p.holdings.iter().map(|h| h.symbol.clone()).collect();
    let val = Valuation::new(
        vec![usd("AAPL", 150.0), usd("MSFT", 350.0)],
        &symbols,
        Market::Us,
        None,
    );
    let h = super::holdings::compute_harvest(&p, &val, Market::Us, day("2026-11-01"));
    let row = |s: &str| h.loss_candidates.iter().find(|r| r.symbol == s).unwrap();
    assert_eq!(row("AAPL").shares, 10.0);
    assert_eq!(row("AAPL").recent_buy.as_deref(), Some("2026-10-20"));
    assert_eq!(row("MSFT").recent_buy, None);
    assert_eq!(
        row("MSFT").wash_sale_window_end.as_deref(),
        Some("2026-12-01")
    );
    let json = serde_json::to_value(&h.loss_candidates[0]).unwrap();
    assert!(json.get("recent_buy").is_some() && json.get("wash_sale_window_end").is_some());
}

#[test]
fn us_harvest_does_not_count_recent_bonus_shares_as_a_buy() {
    // MSFT: 10 @ 400 (2026-02-02) at a loss, plus 5 bonus shares at zero
    // cost allotted 2026-10-20. Bonus shares are not bought, so no flag.
    let mut p = lots(&[
        ("MSFT", 10.0, 400.0, "2026-02-02"),
        ("MSFT", 5.0, 0.0, "2026-10-20"),
    ]);
    p.holdings[0].lots[1].source = crate::portfolio::BONUS_SOURCE.into();
    let symbols: Vec<String> = p.holdings.iter().map(|h| h.symbol.clone()).collect();
    let val = Valuation::new(
        vec![Quote {
            currency: Some("USD".into()),
            ..quote("MSFT", Some(350.0), None)
        }],
        &symbols,
        Market::Us,
        None,
    );
    let h = super::holdings::compute_harvest(&p, &val, Market::Us, day("2026-11-01"));
    let row = h
        .loss_candidates
        .iter()
        .find(|r| r.symbol == "MSFT")
        .unwrap();
    assert_eq!(row.recent_buy, None);
}

/// `harvest -m us` sells only the losing lots: the row names them, and
/// recording the sale with `portfolio sell --lots` books exactly that loss.
#[test]
fn us_harvest_is_recordable_with_lots() {
    // AAPL: 10 @ 100 (2025-01-06, a gain) and 8 @ 200 (2026-03-02, the
    // loss), price 150. FIFO would sell the gain first.
    let mut p = lots(&[
        ("AAPL", 10.0, 100.0, "2025-01-06"),
        ("AAPL", 8.0, 200.0, "2026-03-02"),
    ]);
    let symbols: Vec<String> = p.holdings.iter().map(|h| h.symbol.clone()).collect();
    let val = Valuation::new(
        vec![Quote {
            currency: Some("USD".into()),
            ..quote("AAPL", Some(150.0), None)
        }],
        &symbols,
        Market::Us,
        None,
    );
    let h = super::holdings::compute_harvest(&p, &val, Market::Us, day("2026-11-01"));
    let row = &h.loss_candidates[0];
    assert_eq!(row.shares, 8.0);
    assert_eq!(row.pnl, -400.0);
    assert_eq!(row.lots.as_deref(), Some("2"));
    assert_eq!(
        row.record.as_deref(),
        Some("stockwise portfolio sell AAPL 8 --lots 2")
    );
    // Record it as the row says.
    let sales = p
        .sell_specific("AAPL", row.shares, 150.0, "2026-11-01", "manual", &[2])
        .unwrap();
    let booked: f64 = sales.iter().map(|s| s.gain()).sum();
    assert!((booked - row.pnl).abs() < 1e-9);
    // The gain lot is still held.
    let left = p.holding("AAPL").unwrap();
    assert_eq!(left.lots.len(), 1);
    assert_eq!(left.lots[0].price, 100.0);
}

/// The LTCG step-up sells the exact share count whose gain fits the ₹1.25
/// lakh exemption left, oldest lots first, and labels the rate with cess.
#[test]
fn ltcg_step_up_sells_the_exact_share_count() {
    // TCS: 100 @ 500 (2020) and 100 @ 900 (2024-01), price 1,500; both
    // long-term on 2026-11-01. Lot 1: 100 × 1,000 = ₹1,00,000. The ₹25,000
    // left fits floor(25,000 / 600) = 41 shares of lot 2 (₹24,600).
    let p = lots(&[
        ("TCS.NS", 100.0, 500.0, "2020-01-01"),
        ("TCS.NS", 100.0, 900.0, "2024-01-15"),
    ]);
    let h = super::holdings::compute_harvest(
        &p,
        &valued(&p, vec![quote("TCS.NS", Some(1500.0), None)]),
        Market::In,
        day("2026-11-01"),
    );
    let r = &h.gain_harvest_candidates[0];
    assert_eq!(r.shares, 141.0);
    assert_eq!(r.lt_pnl, 124_600.0);
    // 12.5% + 4% cess = 13%.
    assert_eq!(r.estimated_tax_saved, 16_198.0);
    assert_eq!(
        r.record.as_deref(),
        Some("stockwise portfolio sell TCS.NS 141")
    );
    assert!(h.notes.iter().any(|n| n.contains("next trading day")));
}

/// Losses brought forward set off first, so more long-term gain fits.
#[test]
fn carried_forward_losses_widen_the_tax_free_room() {
    let p = lots(&[("TCS.NS", 200.0, 500.0, "2020-01-01")]);
    let val = valued(&p, vec![quote("TCS.NS", Some(1500.0), None)]);
    let carry = super::holdings::CarriedForward {
        short_term: 0.0,
        long_term: 20_000.0,
    };
    let h = super::holdings::compute_harvest_with(&p, &val, Market::In, day("2026-11-01"), carry);
    assert!((h.tax_free_gain_room - 145_000.0).abs() < 0.02);
    assert_eq!(h.gain_harvest_candidates[0].shares, 145.0);
    assert_eq!(h.carried_forward.long_term, 20_000.0);
}

// ── Lot methods and pooled countries (#390) ──

fn us_valued(p: &Portfolio, quotes: Vec<Quote>) -> Valuation {
    let symbols: Vec<String> = p.holdings.iter().map(|h| h.symbol.clone()).collect();
    let quotes = quotes
        .into_iter()
        .map(|q| Quote {
            currency: Some("USD".into()),
            ..q
        })
        .collect();
    Valuation::new(quotes, &symbols, Market::Us, None)
}

/// `harvest --lot-method`: a US loss sale takes its lots in the method's
/// order, so only a loss that order reaches is shown. FIFO here sells the
/// gain first and books a net gain (shown as blocked); HIFO sells the
/// losing lot first; no method sells each losing lot by number, unchanged.
#[test]
fn us_harvest_follows_the_lot_method() {
    use crate::lot_method::LotMethod;
    // AAPL: 10 @ 100 (a gain) and 8 @ 200 (the loss), price 150.
    let p = lots(&[
        ("AAPL", 10.0, 100.0, "2025-01-06"),
        ("AAPL", 8.0, 200.0, "2026-03-02"),
    ]);
    let val = us_valued(&p, vec![quote("AAPL", Some(150.0), None)]);
    let today = day("2026-11-01");
    let carry = super::holdings::CarriedForward::default();
    let by = |m| super::holdings::compute_harvest_in_by(&p, &val, Country::Us, today, carry, m);

    let fifo = by(Some(LotMethod::Fifo));
    assert!(fifo.loss_candidates.is_empty());
    assert_eq!(fifo.fifo_blocked.len(), 1);
    assert_eq!(fifo.fifo_blocked[0].net_result, 100.0);
    assert_eq!(fifo.lot_method, Some("fifo"));

    let hifo = by(Some(LotMethod::Hifo));
    let row = &hifo.loss_candidates[0];
    assert_eq!((row.shares, row.pnl), (8.0, -400.0));
    assert_eq!(row.lots.as_deref(), Some("2"));
    assert_eq!(
        row.record.as_deref(),
        Some("stockwise portfolio sell AAPL 8 --lots 2")
    );
    assert!(hifo.notes.iter().any(|n| n.contains("highest-cost")));

    // No method: as before, and nothing new in the JSON.
    let none = by(None);
    let plain = super::holdings::compute_harvest(&p, &val, Market::Us, today);
    assert_eq!(
        serde_json::to_value(&none).unwrap(),
        serde_json::to_value(&plain).unwrap()
    );
    assert!(
        serde_json::to_value(&none)
            .unwrap()
            .get("lot_method")
            .is_none()
    );
}

/// India sells first-in, first-out whatever method is passed in.
#[test]
fn indian_harvest_ignores_a_lot_method() {
    use crate::lot_method::LotMethod;
    let p = lots(&[
        ("TCS.NS", 10.0, 3000.0, "2025-01-06"),
        ("TCS.NS", 8.0, 4500.0, "2026-03-02"),
    ]);
    let val = valued(&p, vec![quote("TCS.NS", Some(3500.0), None)]);
    let today = day("2026-11-01");
    let carry = super::holdings::CarriedForward::default();
    let with = super::holdings::compute_harvest_in_by(
        &p,
        &val,
        Country::India,
        today,
        carry,
        Some(LotMethod::Hifo),
    );
    let plain = super::holdings::compute_harvest(&p, &val, Market::In, today);
    assert_eq!(
        serde_json::to_value(&with).unwrap(),
        serde_json::to_value(&plain).unwrap()
    );
}

/// `sell --preview --lot-method`: the lots come in the method's order, and
/// the tax is lower than oldest-first; recording the sale with the lot
/// numbers the method picks books the same gain.
#[test]
fn preview_with_a_lot_method_takes_its_lots_and_records_the_same() {
    use crate::lot_method::{self as lm, LotMethod};
    use crate::sellpreview::{TaxContext, preview_sell, preview_sell_in};
    let mut p = lots(&[
        ("MSFT", 10.0, 100.0, "2024-01-08"),
        ("MSFT", 10.0, 400.0, "2026-02-02"),
        ("MSFT", 10.0, 250.0, "2026-05-04"),
    ]);
    let h = p.holding("MSFT").unwrap().clone();
    let sold = day("2026-11-02");
    let ctx = TaxContext::listed(Country::Us, tax::Buckets::default());
    let order = lm::order(&h.lots, LotMethod::Hifo, sold, 300.0, Some(Country::Us));
    let hifo = preview_sell_in(&h, 15.0, 300.0, sold, &ctx, Some(&order)).unwrap();
    let lot_nos: Vec<usize> = hifo.lines.iter().map(|l| l.lot_no).collect();
    assert_eq!(lot_nos, [2, 3]);
    // 10 × (300 − 400) + 5 × (300 − 250) = −750: a loss, no tax.
    assert_eq!(hifo.gain, -750.0);
    let fifo = preview_sell(&h, 15.0, 300.0, sold, &ctx).unwrap();
    assert_eq!(fifo.lines[0].lot_no, 1);
    assert!(fifo.tax.unwrap().total > hifo.tax.unwrap().total);
    // Plain FIFO JSON has no `pooled` key.
    assert!(serde_json::to_value(&fifo).unwrap().get("pooled").is_none());
    // Record it the way `portfolio sell --lot-method hifo` does.
    let picked = lm::lots_for(
        &h.lots,
        15.0,
        LotMethod::Hifo,
        sold,
        300.0,
        Some(Country::Us),
    );
    assert_eq!(picked, [2, 3]);
    let sales = p
        .sell_specific("MSFT", 15.0, 300.0, "2026-11-02", "manual", &picked)
        .unwrap();
    let booked: f64 = sales.iter().map(|s| s.gain()).sum();
    assert!((booked - hifo.gain).abs() < 1e-9);
    // Named lots preview in the order given.
    let named = preview_sell_in(&h, 12.0, 300.0, sold, &ctx, Some(&[2, 0])).unwrap();
    let lot_nos: Vec<usize> = named.lines.iter().map(|l| l.lot_no).collect();
    assert_eq!(lot_nos, [3, 1]);
    assert!(preview_sell_in(&h, 12.0, 300.0, sold, &ctx, Some(&[2, 2])).is_err());
    assert!(preview_sell_in(&h, 25.0, 300.0, sold, &ctx, Some(&[2])).is_err());
}

/// `sell --preview` of a London share costs the sale at the Section 104
/// holding, not the FIFO lot: HS284 Example 3's first sale, recorded as
/// lots in pence. The 700 shares cost £2,930.67 of the £6,280 pool (the
/// FIFO lot would say £2,905), gain £329.33 after £100 of costs; under the
/// £3,000 exempt amount there is no tax.
#[test]
fn pooled_preview_uses_the_section_104_cost() {
    let mut p = Portfolio::default();
    let mut a = Lot::new(1_000.0, 400.0, "2016-04-15", "test");
    a.charges = Some(15_000.0);
    let mut b = Lot::new(500.0, 410.0, "2019-09-16", "test");
    b.charges = Some(8_000.0);
    p.add_lot("LOB.L", a);
    p.add_lot("LOB.L", b);
    let (sale, realized) = super::tax_pooled::pooled_sale(
        &p,
        Country::Uk,
        "LOB.L",
        "GBp",
        700.0,
        480.0,
        day("2024-05-20"),
    )
    .unwrap();
    assert_eq!(sale.proceeds, 3_360.0);
    assert_eq!(sale.cost, 2_930.67);
    assert_eq!(sale.gain, 429.33);
    assert!(realized.is_empty());
    // With the £100 of costs recorded on the sale itself, the gain is
    // HS284's £329.33.
    let mut recorded = p.clone();
    recorded
        .sell_fifo("LOB.L", 700.0, 480.0, "2024-05-20", "manual")
        .unwrap();
    recorded.realized[0].add_charges(10_000.0);
    let ledger = crate::tax_pool::trades_for(&recorded, Country::Uk, |_| Some("GBp".into()));
    let s = crate::tax_uk::schedule(&ledger, day("2024-04-06")).unwrap();
    assert_eq!(s.sales[0].gain, 329.33);
    assert_eq!(s.pools[0].cost, 3_349.33);
    // The preview's tax goes through the UK estimate with the pooled gain.
    let mut ctx = crate::sellpreview::TaxContext::listed(Country::Uk, realized);
    ctx.scale = 0.01;
    ctx.pooled = Some(sale);
    let h = p.holding("LOB.L").unwrap();
    let pv = crate::sellpreview::preview_sell(h, 700.0, 480.0, day("2024-05-20"), &ctx).unwrap();
    let t = pv.tax.unwrap();
    assert_eq!(t.st_gain, 429.33);
    assert_eq!(t.total, 0.0);
    assert!(pv.pooled.is_some());
}

/// `sell --preview` of a Toronto share: a loss with the same shares bought
/// in the 30 days before is partly superficial.
#[test]
fn pooled_preview_flags_a_superficial_loss() {
    let p = lots(&[
        ("RY.TO", 40.0, 100.0, "2026-01-05"),
        ("RY.TO", 30.0, 100.0, "2026-10-20"),
    ]);
    let (sale, _) = super::tax_pooled::pooled_sale(
        &p,
        Country::Ca,
        "RY.TO",
        "CAD",
        50.0,
        80.0,
        day("2026-11-02"),
    )
    .unwrap();
    // $1,000 loss; S 50, P 30, B 20: 20/50 of it ($400) is superficial.
    assert_eq!(sale.superficial_loss, 400.0);
    assert_eq!(sale.gain, -600.0);
    assert_eq!(sale.cost, 5_000.0);
}

// ── Shapes of the research, derivatives and tax-planning `--json` outputs ──
//
// The same objects are what the MCP and `ask` tools return (`verdict`,
// `scorecard`, `insights`, `events`, `options_oi`, `harvest`, `rebalance`),
// so a renamed, added or retyped field must fail here and be documented in
// the Shapes table of docs/commands.md.

/// The JSON type of a value, for [`assert_shape`].
#[derive(Clone, Copy, Debug, PartialEq)]
enum J {
    Str,
    Num,
    Bool,
    Arr,
    Obj,
    Null,
}

fn json_type(v: &serde_json::Value) -> J {
    match v {
        serde_json::Value::String(_) => J::Str,
        serde_json::Value::Number(_) => J::Num,
        serde_json::Value::Bool(_) => J::Bool,
        serde_json::Value::Array(_) => J::Arr,
        serde_json::Value::Object(_) => J::Obj,
        serde_json::Value::Null => J::Null,
    }
}

const STR: &[J] = &[J::Str];
const NUM: &[J] = &[J::Num];
const BOOL: &[J] = &[J::Bool];
const ARR: &[J] = &[J::Arr];
const OBJ: &[J] = &[J::Obj];
const STR_OR_NULL: &[J] = &[J::Str, J::Null];
const NUM_OR_NULL: &[J] = &[J::Num, J::Null];
const OBJ_OR_NULL: &[J] = &[J::Obj, J::Null];

/// Checks that `v` is an object with exactly the documented keys, in their
/// order, each of one of the allowed types. A key ending in `?` may be left
/// out (the serializer skips it when empty); every other key must be there,
/// and a key not in the list fails as undocumented.
fn assert_shape(what: &str, v: &serde_json::Value, fields: &[(&str, &[J])]) {
    let obj = v
        .as_object()
        .unwrap_or_else(|| panic!("{what}: not an object: {v}"));
    let documented: Vec<&str> = fields
        .iter()
        .map(|(k, _)| k.trim_end_matches('?'))
        .collect();
    for key in obj.keys() {
        assert!(
            documented.contains(&key.as_str()),
            "{what}: `{key}` is not in the documented shape {documented:?}"
        );
    }
    for (key, types) in fields {
        let name = key.trim_end_matches('?');
        match obj.get(name) {
            Some(value) => assert!(
                types.contains(&json_type(value)),
                "{what}.{name}: {value} is not one of {types:?}"
            ),
            None => assert!(key.ends_with('?'), "{what}: `{name}` is missing"),
        }
    }
    let order: Vec<&str> = documented
        .iter()
        .copied()
        .filter(|k| obj.contains_key(*k))
        .collect();
    assert_eq!(keys(v), order, "{what}: keys out of the documented order");
}

/// The first element of the array at `v[key]`, which must not be empty.
fn first<'a>(v: &'a serde_json::Value, key: &str) -> &'a serde_json::Value {
    v[key]
        .as_array()
        .and_then(|a| a.first())
        .unwrap_or_else(|| panic!("`{key}` is empty or not an array: {}", v[key]))
}

/// The `action` object every stock call carries.
const ACTION: &[(&str, &[J])] = &[
    ("kind", STR),
    ("label", STR),
    ("confidence", STR),
    ("reasons", ARR),
    ("invalidation_price", NUM_OR_NULL),
    ("review_by", STR_OR_NULL),
    ("size_hint", OBJ_OR_NULL),
    ("tax_note", STR_OR_NULL),
    ("horizon", STR),
    ("held", BOOL),
    ("coverage", NUM),
    ("missing?", ARR),
    ("currency", STR),
    ("methodology", STR),
    ("disclaimer", STR),
];

/// `meta`: where the data came from (`provenance::Meta`).
const META: &[(&str, &[J])] = &[
    ("sources", ARR),
    ("as_of?", STR),
    ("history_as_of?", STR),
    ("missing", ARR),
    ("warnings", ARR),
    ("coverage", NUM),
    ("field_sources?", OBJ),
];

const INSIGHT_CARD: &[(&str, &[J])] = &[
    ("impact", STR),
    ("category", STR),
    ("title", STR),
    ("description", STR),
    ("metric", STR_OR_NULL),
    ("importance", NUM),
];

/// A listed Indian stock with every input the verdict, insights, events and
/// scorecard read: quote, ratios, two years of statements, two quarters of
/// shareholding, an insider buy, 80 daily bars (and the index's), a news
/// item during the session of 2026-10-27, and results due in ten days.
fn research_fixture() -> crate::research::Research {
    use crate::research::{Headline, Holding, InsiderTxn, Period, Research};
    let mut r = Research::default();
    r.symbol = "TCS.NS".into();
    r.base = "TCS".into();
    r.is_india = true;
    r.name = "Tata Consultancy Services Limited".into();
    r.short_name = "Tata Consultancy Services".into();
    r.currency = Some("INR".into());
    r.sector = Some("Technology".into());
    r.industry = Some("Information Technology Services".into());
    r.quote.symbol = Some("TCS.NS".into());
    r.quote.regular_market_price = Some(3_200.0);
    r.quote.fifty_day_average = Some(3_100.0);
    r.quote.two_hundred_day_average = Some(3_000.0);
    r.quote.market_cap = Some(11_600_000_000_000.0);
    r.quote.currency = Some("INR".into());
    r.fin.peg = Some(1.1);
    r.fin.trailing_pe = Some(24.0);
    r.fin.forward_pe = Some(22.0);
    r.fin.pb = Some(12.0);
    r.fin.revenue_growth = Some(0.08);
    r.fin.earnings_growth = Some(0.10);
    r.fin.profit_margin = Some(0.19);
    r.fin.gross_margin = Some(0.42);
    r.fin.roe = Some(0.50);
    r.fin.roa = Some(0.25);
    r.fin.de = Some(9.0);
    r.fin.current_ratio = Some(2.4);
    r.fin.inst_pct = Some(0.24);
    r.fin.rec_mean = Some(2.1);
    r.fin.target_mean = Some(3_600.0);
    r.fin.shares = Some(3_620_000_000.0);
    r.fin.ocf = Some(480_000_000_000.0);
    let year = |end: &str, scale: f64| Period {
        end: day(end),
        revenue: Some(2_400_000_000_000.0 * scale),
        net_income: Some(460_000_000_000.0 * scale),
        operating_income: Some(600_000_000_000.0 * scale),
        ebit: Some(610_000_000_000.0 * scale),
        ocf: Some(480_000_000_000.0 * scale),
        equity: Some(900_000_000_000.0 * scale),
        total_debt: Some(80_000_000_000.0),
        total_assets: Some(1_500_000_000_000.0 * scale),
        gross_profit: Some(1_000_000_000_000.0 * scale),
        current_assets: Some(1_000_000_000_000.0 * scale),
        current_liabilities: Some(420_000_000_000.0 * scale),
        retained_earnings: Some(800_000_000_000.0 * scale),
        working_capital: Some(580_000_000_000.0 * scale),
        shares_outstanding: Some(3_620_000_000.0),
        total_liabilities: Some(600_000_000_000.0 * scale),
        ..Default::default()
    };
    r.annual = vec![year("2025-03-31", 0.92), year("2026-03-31", 1.0)];
    let holding = |date: &str, fii: f64| Holding {
        date: day(date),
        promoter: Some(71.8),
        fii: Some(fii),
        dii: Some(10.4),
        mf: Some(5.1),
        retail: Some(5.6),
        pledged: Some(false),
    };
    r.holdings = vec![holding("2026-06-30", 11.9), holding("2026-09-30", 12.6)];
    let at = |date: &str, hour: u32| {
        day(date)
            .and_hms_opt(hour, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp()
    };
    r.insiders = vec![InsiderTxn {
        ts: at("2026-10-01", 6),
        name: "A Director".into(),
        relation: "Director".into(),
        is_buy: true,
        shares: 1_000.0,
        value: 3_000_000.0,
    }];
    // 80 weekdays up to Friday 2026-10-30, a steady climb with a jump on the 27th.
    let mut dates = Vec::new();
    let mut d = day("2026-10-30");
    while dates.len() < 80 {
        if !matches!(
            chrono::Datelike::weekday(&d),
            chrono::Weekday::Sat | chrono::Weekday::Sun
        ) {
            dates.push(d);
        }
        d -= chrono::Duration::days(1);
    }
    dates.reverse();
    let close: Vec<f64> = dates
        .iter()
        .enumerate()
        .map(|(i, d)| 2_900.0 + i as f64 * 3.0 + if *d >= day("2026-10-27") { 60.0 } else { 0.0 })
        .collect();
    r.prices.dates = dates.clone();
    r.prices.open = close.clone();
    r.prices.high = close.iter().map(|c| c + 10.0).collect();
    r.prices.low = close.iter().map(|c| c - 10.0).collect();
    r.prices.volume = vec![2_000_000.0; close.len()];
    r.prices.close = close;
    r.bench.dates = dates;
    r.bench.close = (0..80).map(|i| 24_000.0 + i as f64 * 5.0).collect();
    r.bench_name = "NIFTY 50".into();
    r.news = vec![Headline {
        ts: at("2026-10-27", 5),
        title: "TCS bags mega order from a European insurer".into(),
        summary: Some("The multi-year deal is worth about $1 billion.".into()),
        publisher: "Business Line".into(),
        link: Some("https://example.com/tcs-order".into()),
        official: false,
        category: None,
    }];
    r.now = at("2026-10-30", 12);
    r.days = 60;
    r.calendar.next_earnings = Some(r.now + 10 * 86_400);
    r.calendar.eps_estimate = Some(34.5);
    r.meta = crate::provenance::Meta::from_source("Yahoo Finance");
    r.meta.as_of = Some("2026-10-30T10:00:00Z".into());
    r.meta.history_as_of = Some("2026-10-30".into());
    r.meta.record("Shareholding", "NSE");
    r.meta.coverage = 100.0;
    r
}

#[test]
fn verdict_json_has_the_documented_keys() {
    let r = research_fixture();
    let cards = crate::insights::generate_rich_insights(&r);
    let v = crate::verdict::generate_verdict_for(
        &r,
        &cards,
        &crate::config::EffectiveProfile::default(),
        crate::action::Horizon::Long,
    );
    let json = serde_json::to_value(&v).unwrap();
    assert_shape(
        "verdict",
        &json,
        &[
            ("symbol", STR),
            ("name", STR),
            ("price", NUM),
            ("currency", STR),
            ("overall_score", NUM_OR_NULL),
            ("action_score?", NUM),
            ("data_coverage", NUM),
            ("pillar_bands", OBJ),
            ("pillars", ARR),
            ("note", STR_OR_NULL),
            ("bull_points", ARR),
            ("bear_points", ARR),
            ("next_catalyst", STR_OR_NULL),
            ("warnings", ARR),
            ("profile_notes?", ARR),
            ("meta", OBJ),
            ("action", OBJ),
            ("disclaimer", STR),
        ],
    );
    assert_shape(
        "verdict.pillar_bands",
        &json["pillar_bands"],
        &[
            ("strong", NUM),
            ("moderate", NUM),
            ("weak", NUM),
            ("no_data", NUM),
        ],
    );
    assert_eq!(json["pillars"].as_array().unwrap().len(), 6);
    assert_shape(
        "verdict.pillars[0]",
        first(&json, "pillars"),
        &[
            ("name", STR),
            ("score", NUM_OR_NULL),
            ("weight", NUM),
            ("band", STR),
            ("inputs_present", NUM),
            ("inputs_possible", NUM),
            ("summary", STR),
        ],
    );
    for p in json["pillars"].as_array().unwrap() {
        let band = p["band"].as_str().unwrap();
        assert!(
            ["strong", "moderate", "weak", "no_data"].contains(&band),
            "{band}"
        );
    }
    assert_shape("verdict.meta", &json["meta"], META);
    assert_shape("verdict.action", &json["action"], ACTION);
    crate::action::testing::assert_action_well_formed(&json.to_string());
}

#[test]
fn insights_json_has_the_documented_keys() {
    let r = research_fixture();
    let cards = crate::insights::generate_rich_insights(&r);
    let json = super::research::insights_json(&r, &cards);
    assert_shape(
        "insights",
        &json,
        &[
            ("symbol", STR),
            ("name", STR),
            ("price", NUM_OR_NULL),
            ("currency", STR_OR_NULL),
            ("shareholding", ARR),
            ("insights", ARR),
        ],
    );
    assert_shape(
        "insights.shareholding[0]",
        first(&json, "shareholding"),
        &[
            ("date", STR),
            ("promoter", NUM_OR_NULL),
            ("fii", NUM_OR_NULL),
            ("dii", NUM_OR_NULL),
            ("mf", NUM_OR_NULL),
            ("retail", NUM_OR_NULL),
            ("pledged", &[J::Bool, J::Null]),
        ],
    );
    for card in json["insights"].as_array().unwrap() {
        assert_shape("insights.insights[]", card, INSIGHT_CARD);
        let impact = card["impact"].as_str().unwrap();
        assert!(["positive", "negative", "neutral"].contains(&impact));
        let category = card["category"].as_str().unwrap();
        assert!(
            category.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
            "{category}"
        );
        assert!((1..=5).contains(&card["importance"].as_u64().unwrap()));
    }
    assert!(json["insights"].as_array().unwrap().len() > 3);
}

#[test]
fn events_json_has_the_documented_keys() {
    let r = research_fixture();
    let evts = crate::events::build_events(&r);
    let upcoming = crate::events::upcoming(&r);
    let json = super::research::events_json(&r, 60, &evts, &upcoming);
    assert_shape(
        "events",
        &json,
        &[
            ("symbol", STR),
            ("name", STR),
            ("days", NUM),
            ("digest", OBJ),
            ("upcoming", ARR),
            ("events", ARR),
        ],
    );
    assert_shape(
        "events.digest",
        &json["digest"],
        &[
            ("positive", NUM),
            ("negative", NUM),
            ("neutral", NUM),
            ("flow", NUM),
        ],
    );
    assert_shape(
        "events.upcoming[0]",
        first(&json, "upcoming"),
        &[("ts", NUM), ("label", STR)],
    );
    let event_fields: &[(&str, &[J])] = &[
        ("ts", NUM),
        ("kind", STR),
        ("sentiment", NUM),
        ("headline", STR),
        ("summary", STR_OR_NULL),
        ("facts", ARR),
        ("supporting", ARR),
        ("publishers", ARR),
        ("official", BOOL),
        ("figures", ARR),
        ("reaction", OBJ_OR_NULL),
        ("importance", NUM),
        ("link", STR_OR_NULL),
    ];
    for e in json["events"].as_array().unwrap() {
        assert_shape("events.events[]", e, event_fields);
    }
    let order = json["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "orders")
        .expect("the order win is an event");
    assert_shape(
        "events.events[].reaction",
        &order["reaction"],
        &[
            ("session", STR),
            ("stock", NUM),
            ("bench", NUM_OR_NULL),
            ("excess", NUM_OR_NULL),
            ("volume_x", NUM_OR_NULL),
            ("since", NUM_OR_NULL),
        ],
    );
    assert_eq!(order["reaction"]["session"], "2026-10-27");
}

const SCORECARD: &[(&str, &[J])] = &[
    ("symbol", STR),
    ("name", STR),
    ("currency", STR_OR_NULL),
    ("price", NUM_OR_NULL),
    ("market_cap", NUM_OR_NULL),
    ("sector", STR_OR_NULL),
    ("industry", STR_OR_NULL),
    ("piotroski", OBJ),
    ("altman", OBJ),
    ("evaluation_date", STR),
];

fn assert_scorecard_shape(what: &str, json: &serde_json::Value) {
    assert_shape(what, json, SCORECARD);
    let p = &json["piotroski"];
    assert_shape(
        &format!("{what}.piotroski"),
        p,
        &[
            ("score", NUM),
            ("max_score", NUM),
            ("evaluated", NUM),
            ("rating", STR_OR_NULL),
            ("rating_label", STR),
            ("profitability_score", NUM),
            ("leverage_score", NUM),
            ("efficiency_score", NUM),
            ("criteria", ARR),
        ],
    );
    assert_eq!(p["criteria"].as_array().unwrap().len(), 9);
    assert_shape(
        &format!("{what}.piotroski.criteria[0]"),
        first(p, "criteria"),
        &[
            ("id", STR),
            ("category", STR),
            ("name", STR),
            ("formula", STR),
            ("formatted_value", STR),
            ("passed", BOOL),
            ("points", NUM),
            ("explanation", STR),
            ("evaluated", BOOL),
        ],
    );
    let a = &json["altman"];
    assert_shape(
        &format!("{what}.altman"),
        a,
        &[
            ("z_score", NUM_OR_NULL),
            ("zone", STR_OR_NULL),
            ("zone_label", STR_OR_NULL),
            ("formula_str", STR),
            ("is_financial", BOOL),
            ("note", STR_OR_NULL),
            ("missing_factors", ARR),
            ("components", ARR),
            ("z_double_prime", NUM_OR_NULL),
            ("z_double_prime_zone", STR_OR_NULL),
            ("z_double_prime_components", ARR),
            ("z_double_prime_formula_str", STR),
        ],
    );
    let component: &[(&str, &[J])] = &[
        ("factor", STR),
        ("name", STR),
        ("formula", STR),
        ("weight", NUM),
        ("raw_value", NUM_OR_NULL),
        ("weighted_value", NUM_OR_NULL),
        ("formatted_value", STR),
    ];
    assert_shape(
        &format!("{what}.altman.components[0]"),
        first(a, "components"),
        component,
    );
    assert_shape(
        &format!("{what}.altman.z_double_prime_components[0]"),
        first(a, "z_double_prime_components"),
        component,
    );
}

#[test]
fn scorecard_json_has_the_documented_keys() {
    let r = research_fixture();
    let report = crate::scorecard::generate_scorecard_report(&r);
    let json = serde_json::to_value(&report).unwrap();
    assert_scorecard_shape("score", &json);
    // Every signal ran: a rating, in the enum's own spelling (documented).
    assert_eq!(json["piotroski"]["evaluated"], 9);
    let rating = json["piotroski"]["rating"].as_str().unwrap();
    assert!(
        ["VeryStrong", "Moderate", "Weak"].contains(&rating),
        "{rating}"
    );
    let zone = json["altman"]["zone"].as_str().unwrap();
    assert!(["Safe", "Grey", "Distress"].contains(&zone), "{zone}");
}

#[test]
fn analyze_and_deep_json_have_the_documented_keys() {
    let r = research_fixture();
    let cards = crate::insights::generate_rich_insights(&r);
    let v = crate::verdict::generate_verdict_for(
        &r,
        &cards,
        &crate::config::EffectiveProfile::default(),
        crate::action::Horizon::Long,
    );
    let q = r.quote.clone();
    let analyze = super::fundamentals::analyze_json("TCS.NS", &q, Some(&v), Some(&r), &cards);
    let top: &[(&str, &[J])] = &[
        ("symbol", STR),
        ("action", OBJ_OR_NULL),
        ("quote", OBJ),
        ("verdict", OBJ_OR_NULL),
        ("scorecard", OBJ_OR_NULL),
        ("insights", ARR),
        ("meta", OBJ_OR_NULL),
    ];
    assert_shape("analyze", &analyze, top);
    assert_shape("analyze.action", &analyze["action"], ACTION);
    assert_eq!(analyze["verdict"], serde_json::to_value(&v).unwrap());
    assert_scorecard_shape("analyze.scorecard", &analyze["scorecard"]);
    assert_shape("analyze.meta", &analyze["meta"], META);
    // `quote` is Yahoo's quote object (camelCase) plus `cap_tier`.
    assert_eq!(analyze["quote"]["regularMarketPrice"], 3_200.0);
    assert!(analyze["quote"]["cap_tier"].is_string());
    crate::action::testing::assert_action_well_formed(&analyze.to_string());

    // Without research data: the quote only, everything else null.
    let bare = super::fundamentals::analyze_json("TCS.NS", &q, None, None, &[]);
    assert_shape("analyze (no research)", &bare, top);
    for k in ["action", "verdict", "scorecard", "meta"] {
        assert!(bare[k].is_null(), "{k}: {}", bare[k]);
    }

    let deep = super::fundamentals::deep_json(
        "TCS.NS",
        "3mo",
        &q,
        &v.action,
        Some(&v),
        Some(&r),
        &cards,
        &r.meta,
    );
    let deep_top: &[(&str, &[J])] = &[
        ("symbol", STR),
        ("action", OBJ),
        ("period", STR),
        ("quote", OBJ),
        ("verdict", OBJ_OR_NULL),
        ("scorecard", OBJ_OR_NULL),
        ("insights", ARR),
        ("meta", OBJ),
    ];
    assert_shape("deep", &deep, deep_top);
    assert_shape("deep.action", &deep["action"], ACTION);
    assert_scorecard_shape("deep.scorecard", &deep["scorecard"]);
    assert_shape("deep.meta", &deep["meta"], META);
    for card in deep["insights"].as_array().unwrap() {
        assert_shape("deep.insights[]", card, INSIGHT_CARD);
    }
    crate::action::testing::assert_action_well_formed(&deep.to_string());

    // Without research data `deep` still carries an action: a NO CALL.
    let none = crate::action::Action::undecided("INR");
    let bare = super::fundamentals::deep_json(
        "TCS.NS",
        "3mo",
        &q,
        &none,
        None,
        None,
        &[],
        &crate::provenance::Meta::default(),
    );
    assert_shape("deep (no research)", &bare, deep_top);
    assert_eq!(bare["action"]["kind"], "NO_CALL");
}

#[test]
fn options_oi_json_has_the_documented_keys() {
    let raw: serde_json::Value =
        serde_json::from_str(include_str!("../fixtures/bse_sensex_chain.json")).unwrap();
    let chain = crate::derivatives::parse_bse_chain(&raw, "SENSEX", day("2026-10-29")).unwrap();
    let json = super::oi_json(&chain, 3);
    assert_shape(
        "options oi",
        &json,
        &[
            ("symbol", STR),
            ("source", STR),
            ("underlying", NUM_OR_NULL),
            ("currency", STR_OR_NULL),
            ("expiry", STR),
            ("expiries", ARR),
            ("lot_size", NUM_OR_NULL),
            ("pcr", OBJ),
            ("pcr_sentiment", STR_OR_NULL),
            ("max_pain", NUM_OR_NULL),
            ("top_calls", ARR),
            ("top_puts", ARR),
            ("breakdown", OBJ),
            ("calls_sentiment", STR),
            ("puts_sentiment", STR),
        ],
    );
    assert_eq!(json["source"], "bse");
    assert_shape(
        "options oi.pcr",
        &json["pcr"],
        &[
            ("call_oi", NUM),
            ("put_oi", NUM),
            ("call_volume", NUM),
            ("put_volume", NUM),
            ("oi_ratio", NUM_OR_NULL),
            ("volume_ratio", NUM_OR_NULL),
        ],
    );
    let wall: &[(&str, &[J])] = &[
        ("strike", NUM),
        ("open_interest", NUM),
        ("share_pct", NUM),
        ("oi_change", NUM_OR_NULL),
        ("price_change", NUM_OR_NULL),
        ("last_price", NUM_OR_NULL),
        ("buildup", STR_OR_NULL),
    ];
    assert_shape("options oi.top_calls[0]", first(&json, "top_calls"), wall);
    assert_shape("options oi.top_puts[0]", first(&json, "top_puts"), wall);
    let side: &[(&str, &[J])] = &[
        ("long_buildup_oi", NUM),
        ("short_covering_oi", NUM),
        ("short_buildup_oi", NUM),
        ("long_unwinding_oi", NUM),
        ("neutral_oi", NUM),
        ("long_buildup_count", NUM),
        ("short_covering_count", NUM),
        ("short_buildup_count", NUM),
        ("long_unwinding_count", NUM),
    ];
    assert_shape(
        "options oi.breakdown",
        &json["breakdown"],
        &[("calls", OBJ), ("puts", OBJ)],
    );
    assert_shape(
        "options oi.breakdown.calls",
        &json["breakdown"]["calls"],
        side,
    );
    assert_shape(
        "options oi.breakdown.puts",
        &json["breakdown"]["puts"],
        side,
    );
}

#[test]
fn harvest_json_has_the_documented_keys() {
    // TCS: an old lot at a gain before a new one at a loss (FIFO-blocked);
    // INFY: a short-term loss; HDFCBANK: a long-term gain to step up;
    // GOLDBEES: taxed under other rules; AAPL: in dollars; GONE: no price.
    let p = lots(&[
        ("TCS.NS", 10.0, 1_000.0, "2020-01-01"),
        ("TCS.NS", 2.0, 5_000.0, "2026-06-01"),
        ("INFY.NS", 20.0, 2_000.0, "2026-05-01"),
        ("HDFCBANK.NS", 50.0, 1_000.0, "2021-01-04"),
        ("GOLDBEES.NS", 100.0, 50.0, "2024-01-02"),
        ("AAPL", 5.0, 150.0, "2024-01-02"),
        ("GONE.NS", 5.0, 100.0, "2024-01-02"),
    ]);
    let mut aapl = quote("AAPL", Some(200.0), Some(0.0));
    aapl.currency = Some("USD".into());
    let val = valued(
        &p,
        vec![
            quote("TCS.NS", Some(3_000.0), Some(0.0)),
            quote("INFY.NS", Some(1_500.0), Some(0.0)),
            quote("HDFCBANK.NS", Some(1_600.0), Some(0.0)),
            quote("GOLDBEES.NS", Some(80.0), Some(0.0)),
            aapl,
        ],
    );
    let h = super::holdings::compute_harvest(&p, &val, Market::In, day("2026-11-01"));
    let json = serde_json::to_value(&h).unwrap();
    assert_shape(
        "harvest",
        &json,
        &[
            ("country", STR),
            ("currency", STR),
            ("total_st_loss_harvestable", NUM),
            ("total_lt_loss_harvestable", NUM),
            ("estimated_loss_tax_saved", NUM),
            ("ltcg_exemption_limit", NUM),
            ("ltcg_exemption_remaining", NUM),
            ("loss_candidates", ARR),
            ("gain_harvest_candidates", ARR),
            ("fifo_blocked", ARR),
            ("unpriced", ARR),
            ("other_rules", ARR),
            ("other_currency", ARR),
            ("carried_forward", OBJ),
            ("tax_free_gain_room", NUM),
            ("notes", ARR),
        ],
    );
    let row: &[(&str, &[J])] = &[
        ("symbol", STR),
        ("shares", NUM),
        ("avg_cost", NUM),
        ("price", NUM),
        ("pnl", NUM),
        ("pnl_pct", NUM),
        ("st_pnl", NUM),
        ("lt_pnl", NUM),
        ("estimated_tax_saved", NUM),
        ("harvest_type", STR),
        ("recent_buy", STR_OR_NULL),
        ("wash_sale_window_end", STR_OR_NULL),
        ("lots", STR_OR_NULL),
    ];
    let loss = first(&json, "loss_candidates");
    assert_shape("harvest.loss_candidates[0]", loss, row);
    assert_eq!(loss["harvest_type"], "tax_loss");
    let gain = first(&json, "gain_harvest_candidates");
    assert_shape("harvest.gain_harvest_candidates[0]", gain, row);
    assert_eq!(gain["harvest_type"], "ltcg_exemption_step_up");
    assert_shape(
        "harvest.fifo_blocked[0]",
        first(&json, "fifo_blocked"),
        &[
            ("symbol", STR),
            ("shares_to_sell", NUM),
            ("net_result", NUM),
            ("lot_loss", NUM),
        ],
    );
    assert_shape(
        "harvest.other_rules[0]",
        first(&json, "other_rules"),
        &[("symbol", STR), ("reason", STR)],
    );
    assert_eq!(json["unpriced"], serde_json::json!(["GONE.NS"]));
    assert_eq!(json["other_currency"], serde_json::json!(["AAPL"]));
    assert_shape(
        "harvest.carried_forward",
        &json["carried_forward"],
        &[("short_term", NUM), ("long_term", NUM)],
    );
}

#[tokio::test]
async fn rebalance_json_has_the_documented_keys() {
    use crate::views::fixtures::{Fixture, quote as fixture_quote};
    // TCS is 80% of the portfolio against a 30% target: with new cash and
    // sells allowed, the plan sells TCS (the old lot first, so a long-term
    // gain and its tax) and buys INFY.
    let p = lots(&[
        ("TCS.NS", 100.0, 1_000.0, "2021-01-04"),
        ("TCS.NS", 20.0, 2_500.0, "2026-02-02"),
        ("INFY.NS", 50.0, 1_500.0, "2024-01-02"),
    ]);
    let mut src = Fixture::default();
    src.quotes = vec![
        fixture_quote("TCS.NS", Some(3_000.0), 0.0, "INR"),
        fixture_quote("INFY.NS", Some(1_600.0), 0.0, "INR"),
    ];
    let args = super::portfolio::RebalanceArgs {
        targets: vec![("TCS.NS".into(), 30.0), ("INFY.NS".into(), 70.0)],
        inflow: Some(10_000.0),
        with_sells: true,
        ..Default::default()
    };
    let (plan, _) =
        super::portfolio::rebalance_plan_on(&src, &p, &args, Market::In, None, day("2026-11-02"))
            .await
            .unwrap();
    let json = serde_json::to_value(&plan).unwrap();
    assert_shape(
        "rebalance",
        &json,
        &[
            ("total_value", NUM),
            ("projected_value", NUM),
            ("currency", STR),
            ("inflow?", NUM),
            ("drift_tolerance", NUM),
            ("items", ARR),
            ("warnings?", ARR),
            ("mode", STR),
            ("raise?", NUM),
            ("cash_buffer?", NUM),
            ("sell_proceeds", NUM),
            ("buy_cost", NUM),
            ("costs", NUM),
            ("net_cash", NUM),
            ("cash_left", NUM),
            ("tax?", OBJ),
            ("excluded?", ARR),
            ("max_stock_weight?", NUM),
        ],
    );
    assert_eq!(json["mode"], "rebalance");
    assert!(json["tax"].is_object(), "{json}");
    assert_shape(
        "rebalance.tax",
        &json["tax"],
        &[
            ("st_gain", NUM),
            ("lt_gain", NUM),
            ("tax", NUM),
            ("fifo_tax?", NUM),
            ("saved_vs_fifo?", NUM),
            ("untaxed_gain?", NUM),
        ],
    );
    let item: &[(&str, &[J])] = &[
        ("symbol", STR),
        ("current_value", NUM),
        ("current_pct", NUM),
        ("target_pct", NUM),
        ("projected_value", NUM),
        ("projected_pct", NUM),
        ("price", NUM),
        ("diff_value", NUM),
        ("diff_shares", NUM),
        ("action_type", STR),
        ("action_display", STR),
        ("is_fund", BOOL),
        ("sector?", STR),
        ("held", BOOL),
        ("is_etf", BOOL),
        ("asset_class", STR),
        ("lots?", ARR),
        ("st_gain?", NUM),
        ("lt_gain?", NUM),
        ("tax?", NUM),
        ("costs", OBJ),
        ("record?", STR),
        ("notes?", ARR),
    ];
    let items = json["items"].as_array().unwrap();
    for i in items {
        assert_shape("rebalance.items[]", i, item);
        assert!(["buy", "sell", "ok"].contains(&i["action_type"].as_str().unwrap()));
    }
    let sell = items
        .iter()
        .find(|i| i["action_type"] == "sell")
        .expect("TCS is sold");
    assert_shape(
        "rebalance.items[].costs",
        &sell["costs"],
        &[
            ("stt", NUM),
            ("stamp", NUM),
            ("exchange", NUM),
            ("brokerage", NUM),
            ("dp", NUM),
            ("fx_spread", NUM),
            ("total", NUM),
        ],
    );
    assert_shape(
        "rebalance.items[].lots[0]",
        first(sell, "lots"),
        &[
            ("lot_no", NUM),
            ("qty", NUM),
            ("bought", STR),
            ("unit_cost", NUM),
            ("gain", NUM),
            ("long_term", BOOL),
            ("long_term_on?", STR),
            ("intraday?", BOOL),
        ],
    );
    assert!(items.iter().any(|i| i["action_type"] == "buy"));

    // An empty portfolio: the same top-level shape, nothing in it.
    let empty = serde_json::to_value(crate::rebalance::RebalancePlan::empty("INR")).unwrap();
    assert_eq!(
        keys(&empty),
        [
            "total_value",
            "projected_value",
            "currency",
            "drift_tolerance",
            "items",
            "mode",
            "sell_proceeds",
            "buy_cost",
            "costs",
            "net_cash",
            "cash_left",
        ]
    );
}
