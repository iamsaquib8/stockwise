use super::*;

/// The parsed expression in prefix form.
fn sx(q: &str) -> String {
    Query::parse(q)
        .unwrap_or_else(|e| panic!("{q:?} should parse: {e}"))
        .expr
        .sexpr()
}

fn err(q: &str) -> QueryError {
    match Query::parse(q) {
        Ok(p) => panic!("{q:?} should not parse, got {}", p.expr.sexpr()),
        Err(e) => e,
    }
}

fn d(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

/// A row with only the given number fields.
fn row(values: &[(Field, f64)]) -> Row {
    let mut r = Row::default();
    for (f, v) in values {
        r.set_num(*f, Some(*v));
    }
    r
}

// ── Precedence and parentheses ──

#[test]
fn not_binds_tighter_than_and_which_binds_tighter_than_or() {
    assert_eq!(
        sx("roce > 20 or pe < 25 and roe > 15"),
        "(or (> roce 20) (and (< pe 25) (> roe 15)))"
    );
    assert_eq!(
        sx("roce > 20 and pe < 25 or roe > 15"),
        "(or (and (> roce 20) (< pe 25)) (> roe 15))"
    );
    assert_eq!(
        sx("not above_200dma and pe < 25"),
        "(and (not above_200dma) (< pe 25))"
    );
    assert_eq!(
        sx("not pe < 25 or roe > 1"),
        "(or (not (< pe 25)) (> roe 1))"
    );
    assert_eq!(
        sx("pe < 1 or not pb < 2 and roe > 3"),
        "(or (< pe 1) (and (not (< pb 2)) (> roe 3)))"
    );
    assert_eq!(sx("not not above_50dma"), "(not (not above_50dma))");
}

#[test]
fn chains_of_one_operator_are_flat() {
    assert_eq!(
        sx("pe < 1 and pb < 2 and roe > 3"),
        "(and (< pe 1) (< pb 2) (> roe 3))"
    );
    assert_eq!(
        sx("pe < 1 or pb < 2 or roe > 3"),
        "(or (< pe 1) (< pb 2) (> roe 3))"
    );
    // A long chain is no deeper than a short one.
    let long = vec!["pe < 1"; 2_000].join(" and ");
    assert_eq!(Query::parse(&long).unwrap().fields(), &[Field::Pe]);
}

#[test]
fn parentheses_override_precedence() {
    assert_eq!(
        sx("(roce > 20 or pe < 25) and roe > 15"),
        "(and (or (> roce 20) (< pe 25)) (> roe 15))"
    );
    assert_eq!(
        sx("roce > 20 and (pe < 25 or not (roe > 15 and above_200dma))"),
        "(and (> roce 20) (or (< pe 25) (not (and (> roe 15) above_200dma))))"
    );
    assert_eq!(sx("((pe < 25))"), "(< pe 25)");
    assert_eq!(
        sx("not (pe < 25 or pb < 2)"),
        "(not (or (< pe 25) (< pb 2)))"
    );
}

#[test]
fn keywords_and_fields_ignore_case() {
    assert_eq!(
        sx("ROCE > 20 AND Pe < 25 Or NOT Above_200DMA"),
        "(or (and (> roce 20) (< pe 25)) (not above_200dma))"
    );
    assert_eq!(sx("above_200dma = FALSE"), "(= above_200dma false)");
}

// ── Values and operators ──

#[test]
fn numbers_take_a_sign_decimals_and_a_percent_sign() {
    assert_eq!(sx("from_52w_high > -10"), "(> from_52w_high -10)");
    assert_eq!(sx("from_52w_high > - 10.5"), "(> from_52w_high -10.5)");
    assert_eq!(sx("debt_to_equity < .5"), "(< debt_to_equity 0.5)");
    assert_eq!(sx("roe >= 15%"), "(>= roe 15)");
    assert_eq!(sx("dividend_yield>2"), "(> dividend_yield 2)");
    assert_eq!(sx("mcap>5000 and(pe<25)"), "(and (> mcap 5000) (< pe 25))");
    // A number runs into the letters after it: `5000and` is neither.
    assert!(err("mcap > 5000and pe < 25").message.contains("`5000and`"));
}

#[test]
fn every_operator_compares_as_written() {
    let r = row(&[(Field::Pe, 20.0)]);
    for (q, want) in [
        ("pe < 20", Truth::No),
        ("pe < 21", Truth::Yes),
        ("pe <= 20", Truth::Yes),
        ("pe <= 19.99", Truth::No),
        ("pe > 20", Truth::No),
        ("pe > 19", Truth::Yes),
        ("pe >= 20", Truth::Yes),
        ("pe >= 20.01", Truth::No),
        ("pe = 20", Truth::Yes),
        ("pe == 20", Truth::Yes),
        ("pe = 21", Truth::No),
        ("pe != 20", Truth::No),
        ("pe != 21", Truth::Yes),
        ("pe <> 21", Truth::Yes),
        ("pe <> 20", Truth::No),
    ] {
        assert_eq!(Query::parse(q).unwrap().truth(&r), want, "{q}");
    }
    assert_eq!(sx("pe <> 21"), "(!= pe 21)");
    assert_eq!(sx("pe == 21"), "(= pe 21)");
}

#[test]
fn flags_are_bare_negated_or_compared_with_booleans() {
    let mut r = Row::default();
    r.values[Field::Above200dma as usize] = Some(Value::Flag(true));
    for (q, want) in [
        ("above_200dma", Truth::Yes),
        ("not above_200dma", Truth::No),
        ("above_200dma = true", Truth::Yes),
        ("above_200dma == false", Truth::No),
        ("above_200dma != false", Truth::Yes),
        ("above_200dma != true", Truth::No),
        ("above_50dma", Truth::Unknown),
    ] {
        assert_eq!(Query::parse(q).unwrap().truth(&r), want, "{q}");
    }
    assert_eq!(sx("above_200dma != false"), "above_200dma");
    assert_eq!(sx("above_200dma != true"), "(= above_200dma false)");
}

#[test]
fn float_noise_never_decides_a_comparison() {
    let q = Quote {
        regular_market_price: Some(100.0),
        trailing_annual_dividend_yield: Some(0.024),
        dividend_yield: Some(2.4),
        ..Default::default()
    };
    let r = Row::from_quote(&q, 1e7);
    assert!(Query::parse("dividend_yield = 2.4").unwrap().truth(&r) == Truth::Yes);
    assert!(Query::parse("dividend_yield > 2.4").unwrap().truth(&r) == Truth::No);
}

// ── Fields ──

#[test]
fn every_field_parses_by_name_and_in_capitals() {
    for (i, f) in FIELDS.iter().enumerate() {
        assert_eq!(f.field as usize, i, "FIELDS is in Field order");
        assert_eq!(f.field.name(), f.name);
        assert_eq!(Field::lookup(f.name), Some(f.field));
        assert_eq!(Field::lookup(&f.name.to_ascii_uppercase()), Some(f.field));
        let queries = match f.kind {
            Kind::Number => vec![format!("{} > 1", f.name), format!("{} <= -1.5", f.name)],
            Kind::Flag => vec![
                f.name.to_string(),
                format!("not {}", f.name),
                format!("{} = false", f.name),
            ],
        };
        for q in queries {
            let parsed = Query::parse(&q).unwrap_or_else(|e| panic!("{q}: {e}"));
            assert_eq!(parsed.fields(), &[f.field], "{q}");
        }
        // A percentage takes `%`, nothing else does.
        assert_eq!(f.style == Style::Percent, f.unit == "%", "{}", f.name);
        if f.kind == Kind::Number {
            let pct = Query::parse(&format!("{} > 5%", f.name));
            assert_eq!(pct.is_ok(), f.style == Style::Percent, "{}", f.name);
        }
        assert!(!f.about.is_empty() && !f.unit.is_empty());
    }
    // Flags are true or false; numbers are compared.
    assert!(
        FIELDS
            .iter()
            .all(|f| (f.kind == Kind::Flag) == (f.style == Style::Flag))
    );
}

#[test]
fn aliases_name_the_same_field() {
    assert_eq!(Field::lookup("market_cap"), Some(Field::Mcap));
    assert_eq!(Field::lookup("DE"), Some(Field::DebtToEquity));
    assert_eq!(Field::lookup("div_yield"), Some(Field::DividendYield));
    assert_eq!(sx("market_cap > 5000"), "(> mcap 5000)");
    assert_eq!(Field::lookup("roc"), None);
}

#[test]
fn fields_are_listed_once_in_the_order_they_appear() {
    let q = Query::parse("pe < 25 and (roce > 20 or pe > 5) and not above_200dma").unwrap();
    assert_eq!(q.fields(), &[Field::Pe, Field::Roce, Field::Above200dma]);
    assert_eq!(
        q.text(),
        "pe < 25 and (roce > 20 or pe > 5) and not above_200dma"
    );
}

#[test]
fn csv_columns_are_the_identity_then_every_field() {
    let names: Vec<&str> = FIELDS.iter().map(|f| f.name).collect();
    assert_eq!(
        &Match::COLUMNS[..5],
        &["symbol", "name", "currency", "cap_tier", "market_cap"]
    );
    assert_eq!(&Match::COLUMNS[5..], names.as_slice());
}

#[test]
fn field_rows_name_the_market_unit_and_aliases() {
    let rows = field_rows(Market::In);
    assert_eq!(rows.len(), FIELDS.len());
    let mcap = rows.iter().find(|r| r.name == "mcap").unwrap();
    assert_eq!(mcap.unit, "₹ crore");
    assert_eq!(mcap.aliases, "market_cap");
    assert_eq!(mcap.source, "quote");
    let us = field_rows(Market::Us);
    assert_eq!(
        us.iter().find(|r| r.name == "mcap").unwrap().unit,
        "million, listing currency"
    );
    let roce = rows.iter().find(|r| r.name == "roce").unwrap();
    assert_eq!(
        (roce.kind, roce.source, roce.unit),
        ("number", "annual", "%")
    );
    let flag = rows.iter().find(|r| r.name == "above_200dma").unwrap();
    assert_eq!((flag.kind, flag.aliases.as_str()), ("flag", ""));
    let (missing, extra) = crate::output::missing_columns(&rows[0]);
    assert!(missing.is_empty() && extra.is_empty());
}

// ── Rows ──

fn full_quote() -> Quote {
    Quote {
        symbol: Some("X.NS".into()),
        short_name: Some("X Ltd".into()),
        currency: Some("INR".into()),
        regular_market_price: Some(110.0),
        regular_market_change_percent: Some(1.5),
        trailing_pe: Some(22.0),
        forward_pe: Some(18.0),
        price_to_book: Some(3.0),
        market_cap: Some(5.5e10),
        dividend_yield: Some(2.4),
        trailing_annual_dividend_yield: Some(0.024),
        eps_trailing_twelve_months: Some(5.0),
        eps_forward: Some(6.0),
        fifty_two_week_high: Some(125.0),
        fifty_two_week_low: Some(80.0),
        fifty_day_average: Some(100.0),
        two_hundred_day_average: Some(120.0),
        regular_market_volume: Some(1_000),
        average_daily_volume_3_month: Some(2_000),
        return_on_equity: Some(0.185),
        debt_to_equity: Some(45.0),
        profit_margins: Some(0.12),
        revenue_growth: Some(0.08),
        earnings_quarterly_growth: Some(-0.05),
        current_ratio: Some(1.6),
        beta: Some(0.9),
        ..Default::default()
    }
}

#[test]
fn a_quote_fills_its_fields_in_query_units() {
    use Field::*;
    let r = Row::from_quote(&full_quote(), 1e7);
    let num = |f: Field| match r.get(f) {
        Some(Value::Num(x)) => x,
        other => panic!("{}: {other:?}", f.name()),
    };
    assert_eq!(num(Price), 110.0);
    assert_eq!(num(DayChange), 1.5);
    assert_eq!(num(Pe), 22.0);
    assert_eq!(num(ForwardPe), 18.0);
    assert_eq!(num(Pb), 3.0);
    assert_eq!(num(Mcap), 5_500.0, "crore");
    assert_eq!(num(DividendYield), 2.4, "percent");
    assert_eq!(num(Eps), 5.0);
    assert_eq!(num(ForwardEpsGrowth), 20.0);
    assert_eq!(num(From52wHigh), -12.0);
    assert_eq!(num(From52wLow), 37.5);
    assert_eq!(r.get(Above50dma), Some(Value::Flag(true)));
    assert_eq!(r.get(Above200dma), Some(Value::Flag(false)));
    assert_eq!(num(Volume), 1_000.0);
    assert_eq!(num(AvgVolume), 2_000.0);
    assert_eq!(num(Roe), 18.5);
    assert_eq!(num(DebtToEquity), 0.45, "Yahoo's percent as a ratio");
    assert_eq!(num(ProfitMargin), 12.0);
    assert_eq!(num(RevenueGrowth), 8.0);
    assert_eq!(num(EarningsGrowth), -5.0);
    assert_eq!(num(CurrentRatio), 1.6);
    assert_eq!(num(Beta), 0.9);
    // Not on a quote: fetched per stock.
    for f in [Rsi, Change52w, Roce] {
        assert_eq!(r.get(f), None, "{}", f.name());
    }
    // Elsewhere the market cap is in millions.
    assert_eq!(
        Row::from_quote(&full_quote(), 1e6).get(Mcap),
        Some(Value::Num(55_000.0))
    );
}

#[test]
fn missing_or_meaningless_figures_stay_missing() {
    let q = Quote {
        regular_market_price: None,
        trailing_pe: Some(f64::NAN),
        eps_trailing_twelve_months: Some(-2.0),
        eps_forward: Some(1.0),
        market_cap: Some(0.0),
        fifty_two_week_high: Some(120.0),
        two_hundred_day_average: Some(100.0),
        ..Default::default()
    };
    let r = Row::from_quote(&q, 1e7);
    for f in [
        Field::Price,
        Field::Pe,
        Field::Mcap,
        Field::ForwardEpsGrowth,
        Field::From52wHigh,
        Field::Above200dma,
        Field::Roe,
    ] {
        assert_eq!(r.get(f), None, "{}", f.name());
    }
    assert_eq!(r.get(Field::Eps), Some(Value::Num(-2.0)));
}

#[test]
fn a_year_of_closes_gives_rsi_and_the_52_week_change() {
    let dated = [
        (d("2025-11-26"), 90.0),
        (d("2025-11-27"), 100.0),
        (d("2026-05-01"), 150.0),
        (d("2026-11-27"), 120.0),
    ];
    let near = |v: Option<f64>, want: f64| v.is_some_and(|x| (x - want).abs() < 1e-9);
    // The close a year before the last one is the base.
    assert!(near(change_over_year(&dated), 20.0));
    // A few days of slack at the start of the range.
    assert!(near(
        change_over_year(&[(d("2025-12-02"), 100.0), (d("2026-11-27"), 110.0)]),
        10.0
    ));
    // A recent listing has no 52-week change.
    assert_eq!(
        change_over_year(&[(d("2026-03-02"), 100.0), (d("2026-11-27"), 120.0)]),
        None
    );
    assert_eq!(change_over_year(&[]), None);

    let start = d("2025-11-27");
    let rising: Vec<(NaiveDate, f64)> = (0..260)
        .map(|i| (start + chrono::Duration::days(i * 7 / 5), 100.0 + i as f64))
        .collect();
    let mut r = Row::default();
    r.fill_from_closes(&rising);
    assert!(matches!(r.get(Field::Rsi), Some(Value::Num(x)) if (99.0..=100.0).contains(&x)));
    assert!(matches!(r.get(Field::Change52w), Some(Value::Num(x)) if x > 250.0));
    // Too few closes for RSI (14).
    let mut short = Row::default();
    short.fill_from_closes(&rising[..10]);
    assert_eq!(short.get(Field::Rsi), None);
}

#[test]
fn cells_follow_the_field_style() {
    assert_eq!(Field::Roe.cell(Some(Value::Num(18.456))), "18.5%");
    assert_eq!(Field::Mcap.cell(Some(Value::Num(5_500.4))), "5500");
    assert_eq!(Field::Pe.cell(Some(Value::Num(22.0))), "22.00");
    assert_eq!(Field::Above200dma.cell(Some(Value::Flag(true))), "yes");
    assert_eq!(Field::Above200dma.cell(Some(Value::Flag(false))), "no");
    assert_eq!(Field::Pe.cell(None), "—");
}

// ── Missing data ──

#[test]
fn a_missing_field_is_unknown_never_guessed() {
    let q = Query::parse("roce > 20 and pe < 25").unwrap();
    // The fields it has rule it out: not a match, not missing data.
    let ruled_out = row(&[(Field::Pe, 30.0)]);
    assert_eq!(q.truth(&ruled_out), Truth::No);
    assert_eq!(q.judge(&ruled_out), Verdict::NoMatch);
    // Could match: left out for missing data.
    let open = row(&[(Field::Pe, 5.0)]);
    assert_eq!(q.truth(&open), Truth::Unknown);
    assert_eq!(q.judge(&open), Verdict::Missing);

    // `or` with one side true is true, yet the row still lacks a field the
    // query uses: it is left out, not matched.
    let either = Query::parse("roce > 20 or pe < 25").unwrap();
    assert_eq!(either.truth(&open), Truth::Yes);
    assert_eq!(either.judge(&open), Verdict::Missing);
    assert_eq!(either.judge(&ruled_out), Verdict::Missing);

    let not = Query::parse("not roce > 20").unwrap();
    assert_eq!(not.truth(&Row::default()), Truth::Unknown);

    let full = row(&[(Field::Pe, 5.0), (Field::Roce, 25.0)]);
    assert_eq!(q.judge(&full), Verdict::Match);
    assert_eq!(either.judge(&full), Verdict::Match);
    assert_eq!(not.judge(&full), Verdict::NoMatch);
}

// ── Errors ──

#[test]
fn errors_point_at_the_bad_token() {
    // (query, column, width, message part, hint part)
    let cases: &[(&str, usize, usize, &str, Option<&str>)] = &[
        (
            "roc > 20",
            1,
            3,
            "unknown field `roc`",
            Some("did you mean `roce`?"),
        ),
        (
            "pe < 25 and roc > 20",
            13,
            3,
            "unknown field `roc`",
            Some("`roce`"),
        ),
        (
            "divident_yield > 2",
            1,
            14,
            "unknown field",
            Some("`dividend_yield`"),
        ),
        (
            "debt < 1",
            1,
            4,
            "unknown field `debt`",
            Some("`debt_to_equity`"),
        ),
        ("xyz > 1", 1, 3, "unknown field `xyz`", Some("--fields")),
        (
            "pe <",
            5,
            1,
            "expected a number after `<`, found the end of the query",
            None,
        ),
        (
            "pe 25",
            4,
            2,
            "expected a comparison after `pe`, found `25`",
            Some("e.g. `pe > 10`"),
        ),
        (
            "pe and roe > 1",
            4,
            3,
            "expected a comparison after `pe`, found `and`",
            None,
        ),
        (
            "(pe < 25",
            9,
            1,
            "expected `)` to close the `(` at column 1, found the end",
            None,
        ),
        (
            "roe > 1 and (pe < 25 roe > 1)",
            22,
            3,
            "expected `)` to close the `(` at column 13",
            None,
        ),
        (
            "pe < 25)",
            8,
            1,
            "unexpected `)` with no `(` to close",
            None,
        ),
        (
            "pe < 25 roe > 1",
            9,
            3,
            "expected `and`, `or` or the end of the query, found `roe`",
            None,
        ),
        (
            "above_200dma > 1",
            14,
            1,
            "`above_200dma` is true or false and can't be compared with `>`",
            Some("`not above_200dma`"),
        ),
        (
            "above_200dma = 1",
            16,
            1,
            "expected true or false after `=`, found `1`",
            None,
        ),
        (
            "pe = true",
            6,
            4,
            "expected a number after `=`, found `true`",
            Some("`pe` is a number"),
        ),
        (
            "pe < 25%",
            8,
            1,
            "`pe` is not a percentage",
            Some("drop the `%`"),
        ),
        (
            "pe < 25 && roe > 1",
            9,
            2,
            "`&&` is not an operator",
            Some("write `and`"),
        ),
        (
            "pe < 25 || roe > 1",
            9,
            2,
            "`||` is not an operator",
            Some("write `or`"),
        ),
        (
            "!above_200dma",
            1,
            1,
            "`!` is not an operator",
            Some("write `not`"),
        ),
        ("pe # 1", 4, 1, "unexpected character `#`", None),
        ("", 1, 1, "the query is empty", Some("roce > 20")),
        ("   ", 4, 1, "the query is empty", None),
        (
            "and pe < 1",
            1,
            3,
            "expected a field, `not` or `(`, found `and`",
            None,
        ),
        (
            "10 < pe",
            1,
            2,
            "expected a field, `not` or `(`, found `10`",
            Some("the field comes first"),
        ),
        ("pe < 1.2.3", 6, 5, "`1.2.3` is not a number", None),
        (
            "52w_change > 1",
            1,
            10,
            "`52w_change` is not a number or a field",
            Some("start with a letter"),
        ),
        (
            "pe < 25 and",
            12,
            1,
            "expected a field, `not` or `(`, found the end of the query",
            None,
        ),
        ("not", 4, 1, "found the end of the query", None),
        (
            "()",
            2,
            1,
            "expected a field, `not` or `(`, found `)`",
            None,
        ),
        (
            "mcap > 5000 and ₹ > 1",
            17,
            1,
            "unexpected character `₹`",
            None,
        ),
    ];
    for (q, column, width, message, hint) in cases {
        let e = err(q);
        assert_eq!((e.column, e.width), (*column, *width), "{q:?}: {e}");
        assert!(e.message.contains(message), "{q:?}: {e}");
        if let Some(h) = hint {
            assert!(
                e.hint.as_deref().is_some_and(|x| x.contains(h)),
                "{q:?}: {e}"
            );
        }
    }
}

#[test]
fn an_error_draws_a_caret_under_the_token() {
    assert_eq!(
        err("pe < 25 and roc > 20").to_string(),
        "unknown field `roc` at column 13; did you mean `roce`?\n  pe < 25 and roc > 20\n              ^^^"
    );
    assert_eq!(
        err("pe <").to_string(),
        "expected a number after `<`, found the end of the query at column 5\n  pe <\n      ^"
    );
}

#[test]
fn deep_nesting_is_refused_not_overflowed() {
    let ok = format!("{}pe < 1{}", "(".repeat(MAX_DEPTH), ")".repeat(MAX_DEPTH));
    assert_eq!(sx(&ok), "(< pe 1)");
    let deep = format!("{}pe < 1{}", "(".repeat(5_000), ")".repeat(5_000));
    let e = err(&deep);
    assert!(e.message.contains("nests deeper"), "{e}");
    assert_eq!(e.column, MAX_DEPTH + 1);
    let nots = format!("{}above_200dma", "not ".repeat(5_000));
    assert!(err(&nots).message.contains("nests deeper"));
}

#[test]
fn suggestions_find_typos_and_parts_of_names() {
    assert_eq!(suggest("growht", PRESETS.iter().copied()), Some("growth"));
    assert_eq!(suggest("roc", field_names()), Some("roce"));
    assert_eq!(suggest("ROE_", field_names()), Some("roe"));
    assert_eq!(suggest("equity", field_names()), Some("debt_to_equity"));
    assert_eq!(suggest("zzzz", field_names()), None);
    assert_eq!(edit_distance("growht", "growth"), 1);
    assert_eq!(edit_distance("", "abc"), 3);
}

// ── Sorting ──

#[test]
fn sort_takes_a_field_and_a_direction() {
    let s = |f, descending| Sort {
        field: f,
        descending,
    };
    assert_eq!(Sort::parse("roce"), Ok(s(Field::Roce, true)));
    assert_eq!(Sort::parse("roce:desc"), Ok(s(Field::Roce, true)));
    assert_eq!(Sort::parse("PE:ASC"), Ok(s(Field::Pe, false)));
    assert_eq!(Sort::parse(" pe : asc "), Ok(s(Field::Pe, false)));
    assert_eq!(Sort::parse("market_cap:asc"), Ok(s(Field::Mcap, false)));
    assert!(
        Sort::parse("pe:up")
            .unwrap_err()
            .contains("not a direction")
    );
    assert!(
        Sort::parse("roc:asc")
            .unwrap_err()
            .contains("did you mean `roce`?")
    );
    assert!(Sort::parse("").is_err());
    assert!(Sort::parse(":asc").is_err());
}

#[test]
fn rows_without_the_sort_field_go_last() {
    let rows = vec![
        row(&[(Field::Roce, 20.0)]),
        row(&[]),
        row(&[(Field::Roce, 30.0)]),
        row(&[(Field::Roce, 20.0)]),
    ];
    let mut idx = vec![0, 1, 2, 3];
    order(&mut idx, &rows, Sort::parse("roce:desc").unwrap());
    assert_eq!(idx, vec![2, 0, 3, 1], "ties keep their order");
    order(&mut idx, &rows, Sort::parse("roce:asc").unwrap());
    assert_eq!(idx, vec![0, 3, 2, 1]);
}

// ── A screen over a fixture universe ──

/// An Indian stock: P/E, market cap in crore, ROE as a fraction, ROCE in percent.
fn stock(
    sym: &str,
    pe: Option<f64>,
    mcap_cr: f64,
    roe: Option<f64>,
    roce: Option<f64>,
) -> (Quote, Option<f64>) {
    let q = Quote {
        symbol: Some(format!("{sym}.NS")),
        currency: Some("INR".into()),
        regular_market_price: Some(100.0),
        two_hundred_day_average: Some(90.0),
        trailing_pe: pe,
        market_cap: Some(mcap_cr * 1e7),
        return_on_equity: roe,
        ..Default::default()
    };
    (q, roce)
}

fn universe() -> (Vec<Quote>, Vec<Row>) {
    let stocks = [
        stock("ALPHA", Some(18.0), 50_000.0, Some(0.24), Some(28.0)),
        stock("BETA", Some(22.0), 8_000.0, Some(0.30), Some(35.0)),
        // P/E rules it out whatever its ROCE.
        stock("GAMMA", Some(30.0), 90_000.0, Some(0.25), None),
        // Too small.
        stock("DELTA", Some(12.0), 3_000.0, Some(0.40), Some(40.0)),
        // No ROE: left out for missing data.
        stock("EPSILON", Some(15.0), 20_000.0, None, Some(22.0)),
        stock("ZETA", Some(20.0), 12_000.0, Some(0.18), Some(21.0)),
        // ROE too low.
        stock("ETA", Some(10.0), 60_000.0, Some(0.12), Some(25.0)),
        // No P/E: left out for missing data.
        stock("THETA", None, 7_000.0, Some(0.50), Some(30.0)),
        // No ROCE: left out for missing data.
        stock("IOTA", Some(24.0), 15_000.0, Some(0.20), None),
    ];
    let quotes: Vec<Quote> = stocks.iter().map(|(q, _)| q.clone()).collect();
    let rows = stocks
        .iter()
        .map(|(q, roce)| {
            let mut r = Row::from_quote(q, 1e7);
            r.set_num(Field::Roce, *roce);
            r
        })
        .collect();
    (quotes, rows)
}

fn symbols(quotes: &[Quote], idx: &[usize]) -> Vec<String> {
    idx.iter()
        .map(|&i| quotes[i].symbol.clone().unwrap().replace(".NS", ""))
        .collect()
}

#[test]
fn a_fixture_universe_screens_to_the_expected_symbols() {
    let (quotes, rows) = universe();
    let q = Query::parse("roce > 20 and pe < 25 and mcap > 5000 and roe > 15").unwrap();

    // Without --sort: largest market cap first, as the presets list.
    let all = run(&q, &rows, Sort::BY_MCAP, None);
    assert_eq!(symbols(&quotes, &all.matches), ["ALPHA", "ZETA", "BETA"]);
    assert_eq!(all.total, 3);
    assert_eq!(all.missing, 3, "EPSILON, THETA and IOTA lack a field");
    assert_eq!(
        all.missing_by_field,
        vec![(Field::Pe, 1), (Field::Roe, 1), (Field::Roce, 1)]
    );

    // --sort roce:desc --limit 2
    let top = run(&q, &rows, Sort::parse("roce:desc").unwrap(), Some(2));
    assert_eq!(symbols(&quotes, &top.matches), ["BETA", "ALPHA"]);
    assert_eq!((top.total, top.missing), (3, 3));

    // --sort pe:asc
    let cheap = run(&q, &rows, Sort::parse("pe:asc").unwrap(), Some(10));
    assert_eq!(symbols(&quotes, &cheap.matches), ["ALPHA", "ZETA", "BETA"]);

    // `or`, `not` and a flag over the same rows (every price is above its
    // 200-day average).
    let q = Query::parse("(pe < 13 or roce > 30) and not above_200dma = false").unwrap();
    let out = run(&q, &rows, Sort::parse("pe:asc").unwrap(), None);
    assert_eq!(symbols(&quotes, &out.matches), ["ETA", "DELTA", "BETA"]);
    // GAMMA and IOTA lack ROCE and THETA its P/E, and the fields they have
    // settle nothing.
    assert_eq!(out.missing, 3);
    let none = Query::parse("not above_200dma").unwrap();
    let out = run(&none, &rows, Sort::BY_MCAP, None);
    assert_eq!((out.matches.len(), out.total, out.missing), (0, 0, 0));
}

// ── Fields of #360: setups, presets and rankings ──

fn num(r: &Row, f: Field) -> Option<f64> {
    match r.get(f) {
        Some(Value::Num(x)) => Some(x),
        _ => None,
    }
}

#[test]
fn setup_and_analyst_fields_derive_from_the_quote() {
    use Field::*;
    let q = Quote {
        regular_market_open: Some(112.2),
        regular_market_previous_close: Some(110.0),
        target_mean_price: Some(132.0),
        recommendation_mean: Some(2.1),
        number_of_analyst_opinions: Some(12),
        ..full_quote()
    };
    let r = Row::from_quote(&q, 1e7);
    assert_eq!(num(&r, RelVolume), Some(0.5), "1,000 against 2,000 a day");
    assert_eq!(num(&r, Gap), Some(2.0));
    assert_eq!(num(&r, Dma50ToDma200), Some(-16.6667), "100 against 120");
    assert_eq!(
        num(&r, PayoutRatio),
        Some(52.8),
        "2.4% yield at 22x earnings"
    );
    assert_eq!(num(&r, Peg), Some(1.1), "P/E 22 on 20% growth");
    assert_eq!(num(&r, PePb), Some(66.0));
    assert_eq!(num(&r, TargetUpside), Some(20.0));
    assert_eq!(num(&r, AnalystRating), Some(2.1));
    assert_eq!(num(&r, Analysts), Some(12.0));

    // Nothing to divide by, a loss or no coverage: missing, never zero.
    let bare = Quote {
        regular_market_price: Some(50.0),
        regular_market_volume: Some(500),
        average_daily_volume_3_month: Some(0),
        eps_trailing_twelve_months: Some(5.0),
        eps_forward: Some(4.0),
        trailing_pe: Some(10.0),
        recommendation_mean: Some(0.0),
        number_of_analyst_opinions: Some(0),
        ..Default::default()
    };
    let r = Row::from_quote(&bare, 1e7);
    for f in [
        RelVolume,
        Gap,
        Dma50ToDma200,
        PayoutRatio,
        Peg,
        PePb,
        TargetUpside,
        AnalystRating,
        Analysts,
    ] {
        assert_eq!(r.get(f), None, "{}", f.name());
    }
}

/// About a year of daily bars: closes fall for 230 sessions, then climb, so
/// the 50-day average crosses above the 200-day near the end; every bar
/// spans one point either side of its close.
fn crossing_bars(rising: usize) -> Vec<DatedBar> {
    let start = d("2025-11-03");
    let mut closes: Vec<f64> = (0..230).map(|i| 200.0 - i as f64 * 0.5).collect();
    let bottom = *closes.last().unwrap();
    closes.extend((1..=rising).map(|i| bottom + i as f64 * 4.0));
    closes
        .iter()
        .enumerate()
        .map(|(i, c)| DatedBar {
            date: start + chrono::Duration::days(i as i64 * 7 / 5),
            open: Some(*c),
            high: Some(c + 1.0),
            low: Some(c - 1.0),
            close: *c,
            volume: Some(1_000),
        })
        .collect()
}

#[test]
fn history_fields_read_completed_sessions_for_patterns() {
    let all = crossing_bars(60);
    let shows = |bars: &[DatedBar], completed: usize| {
        let mut r = Row::default();
        r.fill_from_bars(bars, completed);
        r.get(Field::GoldenCross)
    };
    // The first length at which the golden cross shows.
    let first = (206..all.len())
        .find(|&n| shows(&all[..n], n) == Some(Value::Flag(true)))
        .expect("the series crosses");
    // The session of the cross still in progress: no pattern yet.
    assert_eq!(shows(&all[..first], first - 1), Some(Value::Flag(false)));
    // Four completed sessions later it still counts, five later it does not.
    assert_eq!(shows(&all[..first + 4], first + 4), Some(Value::Flag(true)));
    assert_eq!(
        shows(&all[..first + 5], first + 5),
        Some(Value::Flag(false))
    );

    // RSI and the 52-week change are the closes' as before.
    let bars = &all[..first];
    let mut by_bars = Row::default();
    by_bars.fill_from_bars(bars, bars.len());
    let mut by_closes = Row::default();
    let dated: Vec<(NaiveDate, f64)> = bars.iter().map(|b| (b.date, b.close)).collect();
    by_closes.fill_from_closes(&dated);
    for f in [Field::Rsi, Field::Change52w] {
        assert_eq!(by_bars.get(f), by_closes.get(f), "{}", f.name());
    }
    // Every bar is as wide as the one before: not NR7, not an inside bar.
    assert_eq!(by_bars.get(Field::Nr7), Some(Value::Flag(false)));
    assert_eq!(by_bars.get(Field::InsideBar), Some(Value::Flag(false)));
    assert_eq!(by_bars.get(Field::DeathCross), Some(Value::Flag(false)));
    assert!(num(&by_bars, Field::Dma200Change1m).is_some());
    // From 200 down to 85.5.
    assert_eq!(num(&by_bars, Field::MaxDrawdown1y), Some(57.25));
    // A short history leaves the long averages unknown.
    let mut short = Row::default();
    short.fill_from_bars(&all[..100], 100);
    assert_eq!(short.get(Field::GoldenCross), None);
    assert_eq!(short.get(Field::Dma200Change1m), None);
    assert_eq!(short.get(Field::Nr7), Some(Value::Flag(false)));
}

/// Four fiscal years with every line the annual fields read, each better
/// than the year before.
fn statements() -> Vec<crate::results::ResultPeriod> {
    (0..4)
        .map(|i| {
            let g = 1.25f64.powi(i);
            let k = f64::from(i);
            let mut p = crate::results::ResultPeriod::new(d(&format!("{}-03-31", 2023 + i)));
            p.currency = Some("INR".into());
            p.revenue = Some(1_000.0 * g);
            p.gross_profit = Some(400.0 * g * (1.0 + 0.01 * k));
            p.pat = Some(100.0 * g);
            p.ocf = Some(120.0 * g);
            p.ebit = Some(200.0 * g);
            p.total_assets = Some(1_000.0 + 100.0 * k);
            p.current_assets = Some(500.0 + 60.0 * k);
            p.current_liabilities = Some(200.0);
            p.total_debt = Some(100.0 - 10.0 * k);
            p.cash = Some(50.0);
            p.retained_earnings = Some(300.0);
            p.total_liabilities = Some(400.0);
            p.shares = Some(100.0);
            p
        })
        .collect()
}

#[test]
fn annual_statements_fill_every_annual_field() {
    use Field::*;
    let cx = frameworks::AnnualCtx {
        today: d("2026-11-30"),
        market_cap: Some(4_000.0),
        currency: Some("INR"),
        financial: false,
    };
    let mut r = Row::default();
    r.fill_from_annual(&statements(), &cx);
    for f in [
        Roce,
        RoceMin3y,
        RevenueCagr3y,
        ProfitCagr3y,
        RevenueUpYears,
        ProfitUpYears,
        CfoToProfit3y,
        Piotroski,
        AltmanZ,
        EarningsYield,
    ] {
        assert!(num(&r, f).is_some(), "{}", f.name());
    }
    assert_eq!(num(&r, Piotroski), Some(9.0), "every signal improves");
    assert_eq!(num(&r, RevenueCagr3y), Some(25.0));
    assert_eq!(num(&r, RevenueUpYears), Some(3.0));
    assert_eq!(num(&r, CfoToProfit3y), Some(120.0));
    // EBIT 390.625 over EV 4,000 + 70 - 50.
    assert_eq!(num(&r, EarningsYield), Some(9.717));
    // A bank: no Altman Z, no earnings yield; the rest stands.
    let bank = frameworks::AnnualCtx {
        financial: true,
        ..cx
    };
    let mut b = Row::default();
    b.fill_from_annual(&statements(), &bank);
    assert_eq!((b.get(AltmanZ), b.get(EarningsYield)), (None, None));
    assert!(num(&b, Piotroski).is_some());
}

#[test]
fn query_presets_are_named_queries_that_parse() {
    let mut seen = std::collections::BTreeSet::new();
    for p in QUERY_PRESETS {
        let q = Query::parse(p.query).unwrap_or_else(|e| panic!("{}: {e}", p.name));
        assert!(!q.fields().is_empty());
        assert!(seen.insert(p.name), "{} twice", p.name);
        assert!(is_name(p.name) && p.name == p.name.to_ascii_lowercase());
        assert!(!PRESETS.contains(&p.name), "{}", p.name);
        assert!(Field::lookup(p.name).is_none() && !is_keyword(p.name));
        assert!(["technical", "framework", "investor"].contains(&p.group));
        assert!(!p.about.is_empty());
        // Any case, like the classic presets; a saved screen can't take it.
        let saved = BTreeMap::new();
        match resolve(&p.name.to_ascii_uppercase(), &saved) {
            Ok(Spec::Builtin { preset, query }) => {
                assert_eq!(preset.name, p.name);
                assert_eq!(query.text(), p.query);
            }
            other => panic!("{}: {other:?}", p.name),
        }
        assert!(
            check_saved(p.name, "pe < 10")
                .unwrap_err()
                .contains("preset")
        );
    }
    // The classics still resolve as before.
    assert!(matches!(
        resolve("Growth", &BTreeMap::new()),
        Ok(Spec::Preset("growth"))
    ));
    // A mistyped preset is suggested.
    let e = resolve("golden-cros", &BTreeMap::new()).unwrap_err();
    assert!(e.contains("did you mean `golden-cross`?"), "{e}");
    let rank = |name: &str| QUERY_PRESETS.iter().find(|p| p.name == name).unwrap().rank;
    assert_eq!(rank("magic-formula"), Some(Framework::MagicFormula));
    assert_eq!(rank("quality-value"), Some(Framework::QualityValue));
    assert_eq!(rank("golden-cross"), None);
}

fn preset_query(name: &str) -> Query {
    let p = QUERY_PRESETS.iter().find(|p| p.name == name).unwrap();
    Query::parse(p.query).unwrap()
}

#[test]
fn presets_run_over_fixture_rows() {
    use Field::*;
    // Technical: two crossed, one did not, one has no history.
    let mut rows = vec![Row::default(); 4];
    for (r, mcap) in rows.iter_mut().zip([500.0, 400.0, 300.0, 200.0]) {
        r.set_num(Mcap, Some(mcap));
    }
    rows[0].set_flag(GoldenCross, Some(true));
    rows[1].set_flag(GoldenCross, Some(false));
    rows[2].set_flag(GoldenCross, Some(true));
    let out = run(&preset_query("golden-cross"), &rows, Sort::BY_MCAP, None);
    assert_eq!((out.matches, out.missing), (vec![0, 2], 1));

    // Dividend leaders: a yield over 2% from 15-70% of earnings.
    let divs = [
        row(&[(DividendYield, 3.0), (PayoutRatio, 40.0)]),
        row(&[(DividendYield, 6.0), (PayoutRatio, 95.0)]), // paid out of more than it earns
        row(&[(DividendYield, 1.0), (PayoutRatio, 30.0)]),
        row(&[(DividendYield, 2.5)]), // no P/E, so no payout
    ];
    let out = run(
        &preset_query("dividend-leaders"),
        &divs,
        Sort::BY_MCAP,
        None,
    );
    assert_eq!((out.matches, out.missing), (vec![0], 1));

    // Compounders: every trait, or out.
    let traits = [
        (Roce, 25.0),
        (RevenueCagr3y, 22.0),
        (ProfitCagr3y, 30.0),
        (DebtToEquity, 0.2),
        (CfoToProfit3y, 95.0),
    ];
    let mut weak = traits;
    weak[2].1 = 12.0;
    let comp = [row(&traits), row(&weak), row(&traits[..4])];
    let out = run(&preset_query("compounders"), &comp, Sort::BY_MCAP, None);
    assert_eq!((out.matches, out.missing), (vec![0], 1));
    assert_eq!(out.missing_by_field, vec![(CfoToProfit3y, 1)]);

    // Piotroski-strong needs both scores.
    let fs = [
        row(&[(Piotroski, 8.0), (AltmanZ, 3.4)]),
        row(&[(Piotroski, 9.0), (AltmanZ, 2.1)]),
        row(&[(Piotroski, 7.0)]),
        row(&[(AltmanZ, 3.4)]),
    ];
    let out = run(&preset_query("piotroski-strong"), &fs, Sort::BY_MCAP, None);
    assert_eq!((out.matches, out.missing), (vec![0], 1));
}

/// Stocks with earnings yield and ROCE, largest market cap first.
fn magic_universe() -> Vec<Row> {
    use Field::*;
    [
        (12.0, Some(30.0)), // A
        (8.0, Some(40.0)),  // B
        (15.0, Some(10.0)), // C
        (10.0, Some(25.0)), // D
        (12.0, Some(30.0)), // F: A's figures, so A's ranks
        (20.0, None),       // E: no ROCE, out of the ranking and counted
    ]
    .iter()
    .enumerate()
    .map(|(i, (ey, roce))| {
        let mut r = row(&[(Pe, 10.0), (Mcap, 1_000.0 - i as f64), (EarningsYield, *ey)]);
        r.set_num(Roce, *roce);
        r
    })
    .collect()
}

#[test]
fn magic_formula_ranks_a_fixture_universe() {
    let rows = magic_universe();
    let q = Query::parse("pe > 0").unwrap();
    let r = run_ranked(&q, &rows, Framework::MagicFormula, None);
    // Earnings yield ranks C 1, A/F 2, D 4, B 5; ROCE ranks B 1, A/F 2,
    // D 4, C 5. Totals: A 4, F 4, B 6, C 6, D 8.
    assert_eq!(r.outcome.matches, vec![0, 4, 1, 2, 3]);
    let places: Vec<(usize, usize)> = r.ranks.iter().map(|k| (k.position, k.score)).collect();
    assert_eq!(places, vec![(1, 4), (1, 4), (3, 6), (3, 6), (5, 8)]);
    assert_eq!((r.outcome.total, r.outcome.missing), (5, 1));
    assert_eq!(r.outcome.missing_by_field, vec![(Field::Roce, 1)]);
    // --limit cuts after ranking.
    let top = run_ranked(&q, &rows, Framework::MagicFormula, Some(2));
    assert_eq!(top.outcome.matches, vec![0, 4]);
    assert_eq!((top.outcome.total, top.ranks.len()), (5, 2));

    // Quality-value ranks P/B lowest first.
    let mut qv = magic_universe();
    let extra = [
        (20.0, 3.0),
        (25.0, 1.0),
        (10.0, 5.0),
        (15.0, 2.0),
        (20.0, 3.0),
        (30.0, 1.0),
    ];
    for (r, (roe, pb)) in qv.iter_mut().zip(extra) {
        r.set_num(Field::Roe, Some(roe));
        r.set_num(Field::Pb, Some(pb));
    }
    let r = run_ranked(&q, &qv, Framework::QualityValue, None);
    assert_eq!(r.outcome.matches[0], 1, "B: best ROCE, ROE and P/B");
    assert_eq!(r.outcome.missing, 1);
    assert!(
        Framework::QualityValue
            .rule()
            .contains("rank of pb (lowest first)")
    );
}

#[test]
fn ranked_rows_lead_with_the_rank() {
    assert_eq!(
        &RankedMatch::COLUMNS[..3],
        &["rank", "rank_score", "framework"]
    );
    assert_eq!(&RankedMatch::COLUMNS[3..], Match::COLUMNS);
    let q = Quote {
        symbol: Some("X.NS".into()),
        ..Default::default()
    };
    let m = RankedMatch {
        rank: Rank {
            position: 2,
            score: 7,
        },
        framework: Framework::MagicFormula,
        row: Match::new(&q, &Row::default()),
    };
    let (missing, extra) = crate::output::missing_columns(&m);
    assert!(
        missing.is_empty() && extra.is_empty(),
        "{missing:?} {extra:?}"
    );
    let v = serde_json::to_value(&m).unwrap();
    assert_eq!(v["rank"], 2);
    assert_eq!(v["rank_score"], 7);
    assert_eq!(v["framework"], "magic-formula");
}
