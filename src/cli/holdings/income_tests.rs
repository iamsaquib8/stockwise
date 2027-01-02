//! Offline tests for `stockwise holdings income`.

use super::*;
use rust_decimal_macros::dec;

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

fn date_ns(s: &str) -> i64 {
    date(s)
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp_nanos_opt()
        .unwrap()
}

#[test]
fn parses_toml_and_csv_reit_distribution_overrides() {
    let toml_text = r#"
[[distributions]]
symbol = "EMBASSY.NS"
ex_date = "2026-08-14"
dividend = "1.25"
interest = "2.50"
capital_return = "1.75"
"#;
    let parsed = parse_overrides(Path::new("dist.toml"), toml_text).unwrap();
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].total_per_unit(), dec!(5.50));
    assert_eq!(parsed[0].dividend, dec!(1.25));
    assert_eq!(parsed[0].interest, dec!(2.50));
    assert_eq!(parsed[0].capital_return, dec!(1.75));

    let csv_text = "\
symbol,ex_date,dividend,interest,capital_return,currency
PGINVIT.NS,2026-05-15,0.50,2.10,0.40,INR
SCHD,2026-06-25,0.75,0,0,USD
";
    let csv_parsed = parse_overrides(Path::new("dist.csv"), csv_text).unwrap();
    assert_eq!(csv_parsed.len(), 2);
    assert_eq!(csv_parsed[0].total_per_unit(), dec!(3.00));
    assert_eq!(csv_parsed[1].dividend, dec!(0.75));
}

#[test]
fn computes_exact_decimal_ttm_income_yoc_current_yield_and_separates_currencies() {
    let as_of = date("2026-12-31");
    let positions = vec![
        LotPosition {
            symbol: "EMBASSY.NS".into(),
            instrument: "EMBASSY.NS".parse().unwrap(),
            currency: Currency::INR,
            qty: dec!(100),
            cost_basis: dec!(35_000),
        },
        LotPosition {
            symbol: "SCHD".into(),
            instrument: "SCHD".parse().unwrap(),
            currency: Currency::USD,
            qty: dec!(50),
            cost_basis: dec!(3_750),
        },
    ];

    let feed_divs = vec![
        Dividend {
            instrument: "EMBASSY.NS".parse().unwrap(),
            ex_ns: date_ns("2026-02-10"),
            amount: dec!(4.00), // will be overridden!
        },
        Dividend {
            instrument: "SCHD".parse().unwrap(),
            ex_ns: date_ns("2026-03-25"),
            amount: dec!(0.75),
        },
        Dividend {
            instrument: "SCHD".parse().unwrap(),
            ex_ns: date_ns("2026-09-25"),
            amount: dec!(0.75),
        },
        // Future ex-date within 90 days
        Dividend {
            instrument: "SCHD".parse().unwrap(),
            ex_ns: date_ns("2027-02-15"),
            amount: dec!(0.80),
        },
        // Outside TTM window (too old)
        Dividend {
            instrument: "SCHD".parse().unwrap(),
            ex_ns: date_ns("2025-12-20"),
            amount: dec!(9.99),
        },
    ];
    let overrides = vec![
        DistributionOverride {
            symbol: "EMBASSY.NS".into(),
            ex_date: date("2026-02-10"),
            dividend: dec!(1.50),
            interest: dec!(2.50),
            capital_return: dec!(1.00),
            currency: Some("INR".into()),
        },
        DistributionOverride {
            symbol: "EMBASSY.NS".into(),
            ex_date: date("2027-01-20"),
            dividend: dec!(1.00),
            interest: dec!(3.00),
            capital_return: dec!(1.50),
            currency: Some("INR".into()),
        },
    ];
    let payouts = merge_payouts(&feed_divs, &overrides).unwrap();
    let mut prices = BTreeMap::new();
    prices.insert(
        "EMBASSY.NS".into(),
        (
            dec!(400),
            "openalgo".into(),
            Some("Yahoo Finance quote was stale; using OpenAlgo".into()),
        ),
    );
    prices.insert("SCHD".into(), (dec!(80), "yahoo".into(), None));

    let report = build_report(&positions, &payouts, &prices, as_of, 90, vec![]).unwrap();
    assert_eq!(report.currencies.len(), 2);

    let inr = report
        .currencies
        .iter()
        .find(|c| c.currency == "INR")
        .unwrap();
    assert_eq!(inr.totals.ttm_dividend, dec!(150.00));
    assert_eq!(inr.totals.ttm_interest, dec!(250.00));
    assert_eq!(inr.totals.ttm_capital_return, dec!(100.00));
    assert_eq!(inr.totals.ttm_income, dec!(500.00));
    assert_eq!(inr.totals.market_value, Some(dec!(40_000)));
    // YOC = 500 / 35000 * 100 = 1.42857...%
    let yoc = inr.totals.yield_on_cost_pct.unwrap();
    assert!((yoc - (500.0 / 35_000.0 * 100.0)).abs() < 1e-6);
    // Current yield = 500 / 40000 * 100 = 1.25%
    assert!((inr.totals.current_yield_pct.unwrap() - 1.25).abs() < 1e-6);
    assert_eq!(inr.upcoming.len(), 1);
    assert_eq!(inr.upcoming[0].ex_date, date("2027-01-20"));
    assert_eq!(inr.upcoming[0].estimated_payout, dec!(550.00));
    assert_eq!(inr.monthly.get("2026-02"), Some(&dec!(500.00)));

    let usd = report
        .currencies
        .iter()
        .find(|c| c.currency == "USD")
        .unwrap();
    assert_eq!(usd.totals.ttm_income, dec!(75.00)); // 50 * (0.75 + 0.75)
    // YOC = 75 / 3750 * 100 = 2.0%
    assert!((usd.totals.yield_on_cost_pct.unwrap() - 2.0).abs() < 1e-6);
    // Current yield = 75 / 4000 * 100 = 1.875%
    assert!((usd.totals.current_yield_pct.unwrap() - 1.875).abs() < 1e-6);
    assert_eq!(usd.upcoming.len(), 1);
    assert_eq!(usd.upcoming[0].ex_date, date("2027-02-15"));
    assert_eq!(usd.upcoming[0].estimated_payout, dec!(40.00));

    let human = render_human(&report);
    assert!(human.contains("=== INR ==="));
    assert!(human.contains("=== USD ==="));
    assert!(human.contains("openalgo"));
    assert!(human.contains("Upcoming ex-dividend dates:"));

    let csv = render_csv(&report);
    assert!(csv.contains("INR,EMBASSY.NS,100,35000,400,40000"));
    assert!(csv.contains("USD,SCHD,50,3750,80,4000"));
    assert!(csv.contains("2027-01-20"));
    assert!(csv.contains("2027-02-15"));
}

#[test]
fn parses_quoted_csv_with_utf8_bom_and_reports_invalid_inputs_as_invalid_input() {
    use crate::cli::error::CliError;

    let bom_csv = "\u{feff}# distribution note\n\
\"symbol\",\"ex_date\",\"dividend\",\"interest\",\"capital_return\",\"currency\"\n\
\"EMBASSY.NS\",\"2026-08-14\",\"1.25\",\"2.50\",\"1.75\",\"INR\"\n";
    let parsed = parse_overrides(Path::new("dist.csv"), bom_csv).unwrap();
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].symbol, "EMBASSY.NS");
    assert_eq!(parsed[0].total_per_unit(), dec!(5.50));
    assert_eq!(parsed[0].currency.as_deref(), Some("INR"));

    let assert_invalid = |err: anyhow::Error| {
        assert!(
            matches!(
                err.downcast_ref::<CliError>(),
                Some(CliError::InvalidInput(_))
            ),
            "expected CliError::InvalidInput, got {err:?}"
        );
    };

    assert_invalid(parse_overrides(Path::new("bad.toml"), "[[distributions]\nbad").unwrap_err());
    assert_invalid(
        parse_overrides(
            Path::new("bad.csv"),
            "symbol,ex_date,dividend\nSCHD,2026-08-14,not-a-number\n",
        )
        .unwrap_err(),
    );
    assert_invalid(
        parse_overrides(
            Path::new("bad.csv"),
            "symbol,ex_date,dividend\nSCHD,14-08-2026,1.00\n",
        )
        .unwrap_err(),
    );
    assert_invalid(
        parse_overrides(
            Path::new("bad.csv"),
            "symbol,ex_date,dividend,currency\nSCHD,2026-08-14,1.00,GBX\n",
        )
        .unwrap_err(),
    );
}

#[test]
fn rejects_override_currency_mismatch_and_excludes_unquoted_holdings_from_current_yield() {
    let as_of = date("2026-12-31");
    let positions = vec![
        LotPosition {
            symbol: "AAPL".into(),
            instrument: "AAPL".parse().unwrap(),
            currency: Currency::USD,
            qty: dec!(10),
            cost_basis: dec!(1_000),
        },
        LotPosition {
            symbol: "UNQUOTED".into(),
            instrument: "UNQUOTED".parse().unwrap(),
            currency: Currency::USD,
            qty: dec!(100),
            cost_basis: dec!(5_000),
        },
    ];
    let feed_divs = vec![
        Dividend {
            instrument: "AAPL".parse().unwrap(),
            ex_ns: date_ns("2026-06-01"),
            amount: dec!(2.00), // $20 income on $1,000 MV -> 2%
        },
        Dividend {
            instrument: "UNQUOTED".parse().unwrap(),
            ex_ns: date_ns("2026-06-01"),
            amount: dec!(5.00), // $500 income with NO quote -> must NOT inflate current_yield_pct!
        },
    ];
    let payouts = merge_payouts(&feed_divs, &[]).unwrap();
    let mut prices = BTreeMap::new();
    prices.insert("AAPL".into(), (dec!(100), "yahoo".into(), None));

    let report = build_report(&positions, &payouts, &prices, as_of, 90, vec![]).unwrap();
    let usd = &report.currencies[0];
    assert_eq!(usd.totals.ttm_income, dec!(520.00));
    assert_eq!(usd.totals.market_value, Some(dec!(1_000)));
    assert!((usd.totals.current_yield_pct.unwrap() - 2.0).abs() < 1e-6);

    // Multiple upcoming ex-dates appear pipe-separated in render_csv.
    let future_divs = vec![
        Dividend {
            instrument: "AAPL".parse().unwrap(),
            ex_ns: date_ns("2027-01-15"),
            amount: dec!(0.50),
        },
        Dividend {
            instrument: "AAPL".parse().unwrap(),
            ex_ns: date_ns("2027-02-15"),
            amount: dec!(0.50),
        },
    ];
    let future_payouts = merge_payouts(&future_divs, &[]).unwrap();
    let future_report =
        build_report(&positions[..1], &future_payouts, &prices, as_of, 90, vec![]).unwrap();
    let csv = render_csv(&future_report);
    assert!(csv.contains(",2027-01-15,5.00,2027-01-15|2027-02-15\n"));

    // Currency mismatch between override and position is rejected.
    let bad_override = vec![DistributionOverride {
        symbol: "AAPL".into(),
        ex_date: date("2026-06-01"),
        dividend: dec!(1.00),
        interest: Decimal::ZERO,
        capital_return: Decimal::ZERO,
        currency: Some("INR".into()),
    }];
    let bad_payouts = merge_payouts(&[], &bad_override).unwrap();
    assert!(build_report(&positions[..1], &bad_payouts, &prices, as_of, 90, vec![]).is_err());
}

#[test]
fn aggregate_positions_errors_on_decimal_overflow() {
    let snap = Snapshot {
        format: 1,
        broker: Broker::Csv,
        as_of: None,
        holdings: vec![super::super::Holding {
            isin: "US0378331005".into(),
            symbol: "AAPL".into(),
            name: "Apple".into(),
            quantity: Decimal::MAX,
            average_price: dec!(2),
        }],
        left_out: vec![],
    };
    assert!(aggregate_positions(&[snap], &[], Currency::USD).is_err());
}
