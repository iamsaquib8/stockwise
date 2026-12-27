use super::*;
use rust_decimal_macros::dec;

pub(crate) const NOW: i64 = 1_700_000_000;

fn config(lots: &str) -> WorkspaceConfig {
    WorkspaceConfig::load_from_str(lots).unwrap()
}

fn lot(symbol: &str, qty: &str, cost: &str, fee: &str) -> String {
    format!(
        "[[lots]]\nsymbol = \"{symbol}\"\nqty = \"{qty}\"\nunit_cost = \"{cost}\"\nfee = \"{fee}\"\n"
    )
}

fn row(symbol: &str, last: Decimal, prev: Option<Decimal>) -> Row {
    let id: InstrumentId = symbol.parse().unwrap();
    Row {
        id: id.to_string(),
        symbol: symbol.into(),
        last: Some(last),
        prev,
        ts_ns: Some(NOW * NS_PER_SEC),
        fetched_at: NOW,
        ..Row::default()
    }
}

/// 10 AAPL at 180 (fee 5), now 200 from 198; 100 RELIANCE.NS at 1200, now 1235 from 1240.
pub(crate) fn holdings() -> (Vec<Position>, Vec<Row>) {
    let cfg = config(&format!(
        "{}{}",
        lot("AAPL", "10", "180", "5"),
        lot("RELIANCE.NS", "100", "1200", "0")
    ));
    let rows = vec![
        row("AAPL", dec!(200), Some(dec!(198))),
        row("RELIANCE.NS", dec!(1235), Some(dec!(1240))),
        row("USDINR=X", dec!(80), None),
    ];
    (declared_positions(&cfg), rows)
}

fn missing(report: &Report) -> Vec<(&str, &str)> {
    report
        .left_out
        .iter()
        .map(|(s, why)| (s.as_str(), *why))
        .collect()
}

#[test]
fn dollars_and_rupees_add_up_through_the_rate() {
    let (positions, rows) = holdings();
    assert_eq!(
        quote_ids(&positions, Currency::USD),
        ["AAPL", "RELIANCE.NS", "USDINR=X"].map(|s| s.parse::<InstrumentId>().unwrap())
    );
    let report = report(&positions, &rows, Currency::USD, NOW);
    let [inr, usd] = report.by_currency.as_slice() else {
        panic!("{report:?}")
    };
    // 10 * 200, 10 * (200 - 198), 10 * (200 - 180) - 5.
    assert_eq!(
        (usd.value, usd.day, usd.gain),
        (dec!(2000), Some(dec!(20)), dec!(195))
    );
    // 100 * 1235, 100 * -5, 100 * 35.
    assert_eq!(
        (inr.value, inr.day, inr.gain),
        (dec!(123500), Some(dec!(-500)), dec!(3500))
    );
    // At 80: 2000 + 1543.75; 20 - 6.25; 195 + 43.75; previous value 1980 + 1550.
    let total = report.total.unwrap();
    assert_eq!(total.value, dec!(3543.75));
    assert_eq!(total.day, Some(dec!(13.75)));
    assert_eq!(total.gain, dec!(238.75));
    assert_eq!(signed(total.day_pct().unwrap(), 2), "+0.39");
    assert_eq!(report.rates[0].rate, dec!(80));
    assert!(report.left_out.is_empty());

    // The other way round: 123500 + 2000 * 80.
    let report = super::report(&positions, &rows, Currency::INR, NOW);
    assert_eq!(report.total.unwrap().value, dec!(283500));
}

#[test]
fn whatever_cannot_be_added_is_named() {
    let (positions, mut rows) = holdings();
    let rate = rows.pop().unwrap();
    let no_rate = report(&positions, &rows, Currency::USD, NOW);
    assert_eq!(no_rate.total.unwrap().value, dec!(2000));
    assert_eq!(
        missing(&no_rate),
        [("RELIANCE.NS", "no current exchange rate")]
    );

    rows.push(rate);
    rows[0].last = None;
    rows[1].prev = None;
    let report = report(&positions, &rows, Currency::USD, NOW);
    assert_eq!(
        missing(&report),
        [
            ("AAPL", "no price"),
            ("RELIANCE.NS", "no previous close, not in today's change")
        ]
    );
    let total = report.total.unwrap();
    assert_eq!((total.value, total.day), (dec!(1543.75), None));
}

#[test]
fn an_old_cached_price_is_shown_but_not_added_for_long() {
    let (positions, mut rows) = holdings();
    rows[0].stale = true;
    let soon = report(&positions, &rows, Currency::USD, NOW + 60);
    let text = table(&soon, Currency::USD, &[], &chrono::Utc);
    assert!(text.contains("USD  (stale, 1m old)\n"), "{text}");
    let json = report_json(&soon, Currency::USD, false, &[]);
    assert_eq!(json["holdings"][0]["age_seconds"], 60);
    assert_eq!(soon.stale_since, Some(NOW));
    assert!(soon.left_out.is_empty());
    let late = report(&positions, &rows, Currency::USD, NOW + 301);
    assert!(missing(&late).contains(&("AAPL", "price is stale")));
    // The rate has been silent as long, so nothing is left to convert with.
    assert!(late.total.is_none());
}

#[test]
fn a_rate_that_could_not_be_refreshed_is_flagged() {
    let (positions, mut rows) = holdings();
    rows[2].stale = true;
    let report = report(&positions, &rows, Currency::USD, NOW + 60);
    assert_eq!(report.stale_since, Some(NOW));
    assert!(report.total.is_some());
}

#[test]
fn unknown_currencies_shorts_and_long_lists() {
    let cfg = config(&lot("VWRL.L", "1", "1", "0"));
    let rows = [row("VWRL.L", dec!(100), Some(dec!(99)))];
    let report = report(&declared_positions(&cfg), &rows, Currency::USD, NOW);
    assert_eq!(missing(&report), [("VWRL.L", "currency unknown")]);
    assert!(report.total.is_none());

    let cfg = config(&lot("AAPL", "-2", "100", "0"));
    let rows = [row("AAPL", dec!(110), Some(dec!(100)))];
    let short = super::report(&declared_positions(&cfg), &rows, Currency::USD, NOW);
    let total = short.total.unwrap();
    assert_eq!(
        (total.value, total.day, total.gain, total.day_pct()),
        (dec!(-220), Some(dec!(-20)), dec!(-20), None)
    );

    let many: String = ["A", "B", "C", "D", "E", "F", "G", "H"]
        .iter()
        .map(|s| lot(s, "1", "1", "0"))
        .collect();
    assert_eq!(
        quote_ids(&declared_positions(&config(&many)), Currency::USD).len(),
        8
    );
}

#[test]
fn every_output_names_the_source_and_the_oldest_price() {
    let (positions, mut rows) = holdings();
    rows[1].ts_ns = Some((NOW - 3600) * NS_PER_SEC);
    let report = report(&positions, &rows, Currency::USD, NOW);
    let text = table(&report, Currency::USD, &[], &chrono::Utc);
    assert!(
        text.contains("\nPrices: Yahoo Finance, oldest price 14 Nov 21:13"),
        "{text}"
    );
    let json = report_json(&report, Currency::USD, false, &[]);
    assert_eq!(json["holdings"][0]["source"], "yahoo");
    assert_eq!(json["holdings"][0]["time"], "2023-11-14T22:13:20Z");
    assert_eq!(json["holdings"][1]["time"], "2023-11-14T21:13:20Z");
    let csv = report_csv(&report, None);
    assert!(
        csv.lines()
            .next()
            .unwrap()
            .ends_with(",note,source,time,pct_of_total")
    );
    assert!(
        csv.lines()
            .nth(1)
            .unwrap()
            .ends_with(",yahoo,2023-11-14T22:13:20Z,56.44"),
        "{csv}"
    );
    // The last row quotes a note with a comma.
    let columns: Vec<usize> = csv.lines().map(|l| l.split(',').count()).collect();
    assert_eq!(columns, [13, 13, 13, 13, 13, 14], "{csv}");
}

#[test]
fn every_output_names_the_rate_and_what_was_left_out() {
    let (positions, rows) = holdings();
    let report = report(&positions, &rows, Currency::USD, NOW);
    let text = table(&report, Currency::USD, &[], &chrono::Utc);
    assert!(
        text.contains(
            "All in USD: value 3543.75  today +13.75 (+0.39%)  total gain +238.75\n\
             Prices: Yahoo Finance, 14 Nov 22:13\n\
             Rate: USDINR=X 80, 0s old (yahoo)"
        ),
        "{text}"
    );
    let json = report_json(&report, Currency::USD, false, &[]);
    assert_eq!(json["converted"]["value"], "3543.75");
    assert_eq!(json["rates"][0]["source"], "yahoo");
    assert_eq!(json["holdings"][1]["currency"], "INR");
    let csv = report_csv(&report, None);
    assert!(
        csv.contains("converted,,USD,,,3543.75,13.75,0.39,238.75,"),
        "{csv}"
    );
}

#[test]
fn the_example_for_a_missing_lot_is_valid() {
    let example = &NO_LOTS[NO_LOTS.find("[[lots]]").unwrap()..];
    assert_eq!(config(example).lots.len(), 1);
}

#[test]
fn lots_under_two_names_of_a_share_are_one_holding() {
    let lot = |symbol: &str, qty: u32| {
        format!("[[lots]]\nsymbol = \"{symbol}\"\nqty = \"{qty}\"\nunit_cost = \"100\"\n")
    };
    let text = lot("NSE:INFY", 10) + &lot("INFY.NS", 5) + &lot("INFY.BO", 3);
    let held = declared_positions(&WorkspaceConfig::load_from_str(&text).unwrap());
    let qty: Vec<_> = held.iter().map(Position::net_qty).collect();
    assert_eq!(qty, [dec!(15), dec!(3)]);
}

#[test]
fn a_holding_carries_the_time_the_market_made_its_price() {
    let (positions, mut rows) = holdings();
    rows[0].ts_ns = Some((NOW - 900) * NS_PER_SEC);
    rows[1].last = None;
    let report = report(&positions, &rows, Currency::USD, NOW);
    let [apple, reliance] = report.holdings.as_slice() else {
        panic!("{report:?}")
    };
    assert_eq!(apple.price_ts_ns, Some((NOW - 900) * NS_PER_SEC));
    assert_eq!(
        apple.as_of,
        Some(NOW),
        "fetched just now, made 15 minutes ago"
    );
    assert_eq!(reliance.price_ts_ns, None);
}

#[test]
fn pounds_and_pence_are_one_sum_and_a_cost_in_pence_is_left_out() {
    let unit = |code| Some(stockwise_types::QuoteUnit::from_feed(code).unwrap());
    let quoted = |symbol, last, code| Row {
        unit: unit(code),
        ..row(symbol, last, Some(last))
    };
    let lots = format!(
        "{}{}{}",
        lot("VOD.L", "1000", "1.20", "0"),
        lot("LON:VWRL", "10", "130", "0"),
        lot("BP.L", "100", "560", "0"),
    );
    let positions = declared_positions(&config(&lots));
    // Before the first price the rates of every currency they may be in are asked for.
    let asked = quote_ids(&positions, Currency::GBP);
    for rate in ["USDGBP=X", "USDEUR=X"] {
        assert!(asked.contains(&rate.parse().unwrap()), "{asked:?}");
    }
    let mut rows = vec![
        quoted("VOD.L", dec!(1.267), "GBp"),
        quoted("LON:VWRL", dec!(137.35), "GBP"),
        quoted("BP.L", dec!(5.641), "GBp"),
    ];
    let sums = report(&positions, &rows, Currency::GBP, NOW);
    assert_eq!(sums.by_currency.len(), 1);
    assert_eq!(sums.by_currency[0].currency, Currency::GBP);
    assert_eq!(sums.by_currency[0].value, dec!(2640.5));
    assert_eq!(sums.by_currency[0].gain, dec!(140.5));
    assert_eq!(missing(&sums), [("BP.L", COST_IN_PENCE)]);
    // Without the feed's word nothing is assumed.
    rows[0].unit = None;
    let sums = report(&positions, &rows, Currency::GBP, NOW);
    assert_eq!(missing(&sums)[0], ("VOD.L", "currency unknown"));
}

#[test]
fn a_cost_too_large_to_multiply_is_no_crash() {
    let huge = lot("ABC", "40000000000000000000000000000", "2", "0");
    let positions = declared_positions(&config(&huge));
    // What it cost is out of range; its value is not.
    let sums = report(&positions, &[row("ABC", dec!(1), None)], Currency::USD, NOW);
    let value = dec!(40000000000000000000000000000);
    assert_eq!(sums.by_currency[0].value, value);
}

#[test]
fn the_rate_of_a_counter_in_yuan_is_asked_for() {
    let positions = declared_positions(&config(&lot("80700.HK", "100", "400", "0")));
    let asked = quote_ids(&positions, Currency::USD);
    assert!(asked.contains(&"USDCNY=X".parse().unwrap()), "{asked:?}");
}

#[test]
fn every_output_has_the_part_of_the_total() {
    let (positions, mut rows) = holdings();
    let all = report(&positions, &rows, Currency::USD, NOW);
    // 2,000 and 1,543.75 dollars of 3,543.75.
    let shown = |r: &Report| -> Vec<_> {
        (r.holdings.iter())
            .map(|h| h.pct_of_total.map(|p| round(p, 2)))
            .collect()
    };
    assert_eq!(shown(&all), [Some(dec!(56.44)), Some(dec!(43.56))]);
    // The same in rupees.
    let rupees = report(&positions, &rows, Currency::INR, NOW);
    assert_eq!(shown(&rupees), shown(&all));
    let text = table(&all, Currency::USD, &[], &chrono::Utc);
    assert!(text.contains(" 2000.00    56.4%"), "{text}");
    assert!(!text.contains("OF TOTAL is"), "{text}");
    let json = report_json(&all, Currency::USD, false, &[]);
    assert_eq!(json["holdings"][1]["pct_of_total"], "43.56");

    // Without a rate the rupees are no part, and the text says so.
    rows.pop();
    let no_rate = report(&positions, &rows, Currency::USD, NOW);
    assert_eq!(shown(&no_rate), [Some(dec!(100)), None]);
    let text = table(&no_rate, Currency::USD, &[], &chrono::Utc);
    let note = "OF TOTAL is the part of all holdings without RELIANCE.NS\n";
    assert!(text.contains(note), "{text}");
    let json = report_json(&no_rate, Currency::USD, false, &[]);
    assert_eq!(json["holdings"][1]["pct_of_total"], Value::Null);
}

#[test]
fn lots_of_one_share_are_one_part_and_a_short_one_is_none() {
    // The price is asked for by the first name that was typed.
    let lots = lot("INFY.NS", "10", "100", "0")
        + &lot("NSE:INFY", "5", "110", "0")
        + &lot("TCS.NS", "5", "100", "0")
        + &lot("SBIN.NS", "-7", "100", "0");
    let price = |symbol| row(symbol, dec!(100), None);
    let rows = ["INFY.NS", "TCS.NS", "SBIN.NS"].map(price);
    let positions = declared_positions(&config(&lots));
    let found = report(&positions, &rows, Currency::INR, NOW);
    let parts: Vec<_> = found.holdings.iter().map(|h| h.pct_of_total).collect();
    assert_eq!(parts, [Some(dec!(75)), Some(dec!(25)), None]);
    // The total still counts what is owed.
    assert_eq!(found.total.unwrap().value, dec!(1300));
    let text = table(&found, Currency::INR, &[], &chrono::Utc);
    assert!(
        text.contains("A short position is no part of them: SBIN.NS"),
        "{text}"
    );
}
