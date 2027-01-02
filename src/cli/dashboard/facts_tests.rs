use super::*;

/// Tuesday 22 December 2026, 21:30 in India: the NSE is closed, New York is open.
pub(crate) const NOW: i64 = 1_797_955_200;
const NSE_CLOSE: i64 = NOW - 6 * 3_600;

const LOTS: &str = r#"currency = "INR"
[[lots]]
symbol = "RELIANCE.NS"
qty = "100"
unit_cost = "1200"
[[lots]]
symbol = "TCS.NS"
qty = "20"
unit_cost = "3900"
[[lots]]
symbol = "NVDA"
qty = "10"
unit_cost = "120"
[[lots]]
symbol = "AAPL"
qty = "15"
unit_cost = "210"
"#;

pub(crate) fn config() -> WorkspaceConfig {
    WorkspaceConfig::load_from_str(LOTS).unwrap()
}

fn row(symbol: &str, last: Decimal, prev: Decimal, made: i64) -> Row {
    let id: InstrumentId = symbol.parse().unwrap();
    Row {
        id: id.to_string(),
        symbol: id.symbol().into(),
        venue: "yahoo".into(),
        last: Some(last),
        prev: Some(prev),
        ts_ns: Some(made * NS_PER_SEC),
        fetched_at: NOW - 2,
        ..Row::default()
    }
}

/// Real prices of that evening.
pub(crate) fn rows() -> Vec<Row> {
    vec![
        row("RELIANCE.NS", dec!(1235), dec!(1235.5), NSE_CLOSE),
        row("TCS.NS", dec!(2533), dec!(2513.7), NSE_CLOSE),
        row("NVDA", dec!(135.315), dec!(141.44), NOW - 2),
        row("AAPL", dec!(342.19), dec!(342.01), NOW - 2),
        row("USDINR=X", dec!(92.78), dec!(92.70), NOW - 3_600),
        row("^NSEI", dec!(25465.2), dec!(25727.6), NSE_CLOSE),
        row("^GSPC", dec!(7307.58), dec!(7349.47), NOW - 2),
    ]
}

pub(crate) fn see(cfg: &WorkspaceConfig, rows: &[Row]) -> View {
    view(&Sources {
        cfg,
        config_error: None,
        rows,
        held: None,
        test: None,
        paper: Account::None,
        also: Vec::new(),
        loading: false,
        vault: None,
        holdings_dir: None,
        now: NOW,
    })
}

fn facts_of(view: &View) -> Vec<&str> {
    view.attention.iter().map(|i| i.fact.as_str()).collect()
}

#[test]
fn an_ordinary_evening() {
    let v = see(&config(), &rows());
    assert_eq!(v.state, State::Ready);
    assert_eq!(
        v.changes.headline,
        "Down ₹5,096 today. NVDA took off ₹5,683; everything else added ₹587."
    );
    assert_eq!(
        &facts_of(&v)[..3],
        [
            "AAPL is 61% of your holdings.",
            "TCS.NS is 35% below what you paid.",
            "NVDA is down 4.33%.",
        ]
    );
    assert!(
        v.attention.iter().any(|i| i.id.starts_with("risk:")),
        "risk cap breaches should surface in attention: {:?}",
        v.attention
    );
    assert_eq!(v.attention[2].compare, "The S&P 500 is down 0.57%.");
    assert_eq!(v.attention[1].age, "6h old");
    assert!(!v.changes.headline.contains("As of"));
    let moving: Vec<_> = v.markets.iter().map(|m| (m.name, m.moving)).collect();
    assert_eq!(moving, [("NSE", false), ("New York", true)]);
    assert!(
        v.next[0].copy.contains("--alert 'NVDA < 129'"),
        "{:?}",
        v.next
    );
}

#[test]
fn every_price_the_page_needs_is_asked_for_once() {
    let ids: Vec<String> = wanted(&config(), Vec::new())
        .iter()
        .map(|id| id.symbol().to_string())
        .collect();
    assert_eq!(
        ids,
        [
            "RELIANCE.NS",
            "TCS.NS",
            "NVDA",
            "AAPL",
            "USDINR=X",
            "^NSEI",
            "^GSPC"
        ]
    );
}

#[test]
fn the_first_run_shows_the_markets_and_three_ways_to_start() {
    let v = see(&WorkspaceConfig::default(), &rows()[5..]);
    assert_eq!(v.state, State::FirstRun);
    assert_eq!(
        v.changes.headline,
        "The Nifty 50 is down 1.02%. The S&P 500 is down 0.57%."
    );
    assert_eq!(v.next.len(), 3);
    assert!(v.attention.is_empty());
    // The lines to paste are valid settings.
    assert_eq!(
        WorkspaceConfig::load_from_str(&v.next[0].copy)
            .unwrap()
            .lots
            .len(),
        1
    );
}

#[test]
fn loading_names_the_holdings_before_any_price() {
    let v = view(&Sources {
        cfg: &config(),
        config_error: None,
        rows: &[],
        held: None,
        test: None,
        paper: Account::None,
        also: Vec::new(),
        loading: true,
        vault: None,
        holdings_dir: None,
        now: NOW,
    });
    assert_eq!(v.state, State::Loading);
    assert_eq!(v.changes.headline, "Getting prices for your 4 holdings.");
    assert_eq!(v.changes.groups[0].bars.len(), 4);
    assert!(v.attention.is_empty(), "{:?}", v.attention);
}

#[test]
fn offline_keeps_the_last_numbers_and_says_when() {
    let mut rows = rows();
    for row in &mut rows {
        row.stale = true;
    }
    let cfg = config();
    let v = view(&Sources {
        cfg: &cfg,
        config_error: None,
        rows: &rows,
        held: None,
        test: None,
        paper: Account::None,
        also: Vec::new(),
        loading: false,
        vault: None,
        holdings_dir: None,
        now: NOW + 2 * 3_600,
    });
    assert_eq!(v.state, State::Offline);
    assert!(v.changes.headline.starts_with("Down ₹5,096 today."));
    assert!(
        v.changes.headline.contains(" As of "),
        "{}",
        v.changes.headline
    );
    assert_eq!(facts_of(&v)[0], "StockWise cannot reach its price source.");
    assert_eq!(v.attention[0].compare, "The last answer came 2h ago.");
}

#[test]
fn offline_without_any_saved_price_says_so() {
    let v = see(&config(), &[]);
    assert_eq!(v.state, State::Offline);
    assert_eq!(
        v.changes.headline,
        "No prices: the price source does not answer."
    );
}

#[test]
fn a_price_that_stopped_is_left_out_and_named() {
    let mut rows = rows();
    rows[2].stale = true;
    rows[2].fetched_at = NOW - 26 * 60;
    let v = see(&config(), &rows);
    assert_eq!(v.state, State::Ready);
    assert!(
        v.changes.detail.contains("without NVDA"),
        "{}",
        v.changes.detail
    );
    assert_eq!(facts_of(&v)[0], "NVDA has had no new price for 26m.");

    // One failed request is not worth a word.
    rows[2].fetched_at = NOW - 60;
    let v = see(&config(), &rows);
    assert!(
        !v.changes.detail.contains("without"),
        "{}",
        v.changes.detail
    );
}

#[test]
fn a_symbol_that_was_not_found_is_named() {
    let mut rows = rows();
    rows[1] = Row {
        id: rows[1].id.clone(),
        not_found: true,
        ..Row::default()
    };
    let v = see(&config(), &rows);
    assert_eq!(facts_of(&v)[0], "TCS.NS was not found.");
    assert!(v.changes.detail.contains("without TCS.NS"));
}

#[test]
fn an_old_exchange_rate_splits_the_currencies() {
    let mut rows = rows();
    rows[4].ts_ns = Some((NOW - 4 * 86_400) * NS_PER_SEC);
    let v = see(&config(), &rows);
    assert_eq!(v.changes.groups.len(), 2);
    assert!(
        v.changes
            .headline
            .starts_with("US shares are down $58.55 today.")
    );
    assert_eq!(
        facts_of(&v)[0],
        "There is no current exchange rate for USD."
    );
    assert_eq!(v.attention[0].compare, "The last one is 4d old.");
}

#[test]
fn the_age_of_a_price_is_counted_from_the_market() {
    let mut rows = rows();
    rows[2].ts_ns = Some((NOW - 900) * NS_PER_SEC);
    let v = see(&config(), &rows);
    let nvda = v.attention.iter().find(|i| i.fact.starts_with("NVDA"));
    assert_eq!(nvda.unwrap().age, "15m old");
}

#[test]
fn an_indian_morning_does_not_call_last_nights_prices_today() {
    let morning = NOW + 12 * 3_600;
    let mut rows = rows();
    for row in &mut rows {
        row.fetched_at = morning;
        if row.id.ends_with(".NS") || row.id.ends_with("^NSEI") {
            row.ts_ns = Some(morning * NS_PER_SEC);
        }
    }
    let cfg = config();
    let v = view(&Sources {
        cfg: &cfg,
        config_error: None,
        rows: &rows,
        held: None,
        test: None,
        paper: Account::None,
        also: Vec::new(),
        loading: false,
        vault: None,
        holdings_dir: None,
        now: morning,
    });
    // 09:30 on Wednesday in India is still Tuesday evening in New York, after its close.
    assert!(
        v.changes.headline.contains("today"),
        "{}",
        v.changes.headline
    );

    let later = NOW + 40 * 3_600;
    for row in &mut rows {
        row.fetched_at = later;
    }
    let v = view(&Sources {
        cfg: &cfg,
        config_error: None,
        rows: &rows,
        held: None,
        test: None,
        paper: Account::None,
        also: Vec::new(),
        loading: false,
        vault: None,
        holdings_dir: None,
        now: later,
    });
    assert!(
        !v.changes.headline.contains("today"),
        "{}",
        v.changes.headline
    );
}

#[test]
fn a_weekend_names_the_last_trading_day() {
    // From Tuesday to Saturday, with Tuesday's prices.
    let saturday = NOW + 4 * 86_400;
    let mut rows = rows();
    for row in &mut rows {
        row.fetched_at = saturday;
    }
    rows[4].ts_ns = Some((saturday - 3_600) * NS_PER_SEC);
    let v = view(&Sources {
        cfg: &config(),
        config_error: None,
        rows: &rows,
        held: None,
        test: None,
        paper: Account::None,
        also: Vec::new(),
        loading: false,
        vault: None,
        holdings_dir: None,
        now: saturday,
    });
    assert!(
        v.changes.headline.starts_with("Down ₹5,096 on Tuesday."),
        "{}",
        v.changes.headline
    );
    assert!(v.markets.iter().all(|m| !m.moving));
}

#[test]
fn unreadable_settings_are_the_first_thing_to_fix() {
    let v = view(&Sources {
        cfg: &config(),
        config_error: Some("line 3: expected a string".into()),
        rows: &rows(),
        held: None,
        test: None,
        paper: Account::None,
        also: Vec::new(),
        loading: false,
        vault: None,
        holdings_dir: None,
        now: NOW,
    });
    assert_eq!(facts_of(&v)[0], "stockwise.toml cannot be read.");
    assert_eq!(v.attention[0].detail, "line 3: expected a string");
    assert!(v.changes.headline.starts_with("Down ₹5,096 today."));
}

#[test]
fn a_command_to_copy_cannot_run_what_a_symbol_says() {
    let mut fact = HoldingFact {
        symbol: "A$(id)`id`'".into(),
        currency: Some(Currency::USD),
        qty: dec!(1),
        cost: Some(dec!(1)),
        coin: false,
        price: Err(Unpriced::NoPrice),
        index: None,
    };
    fact.price = Ok(PriceFact {
        last: dec!(100),
        prev: Some(dec!(110)),
        age_secs: 1,
        day: Day::Today,
        over_24h: false,
    });
    for step in &next(State::Ready, &[fact], None)[..2] {
        assert!(
            step.copy.contains(&shell_quote("A$(id)`id`'")),
            "{}",
            step.copy
        );
        assert!(!step.copy.contains("\""), "{}", step.copy);
    }
}

#[test]
fn the_last_test_decides_the_next_step() {
    let fact = TestFact {
        strategy: "sma-cross".into(),
        symbols: vec!["AAPL".into()],
        from: "2021-12-23".into(),
        to: "2026-12-21".into(),
        tested_at: NOW,
        return_pct: 0.06,
        hold_pct: Some(94.33),
        index: None,
        invested_pct: Some(0.1),
        falls_pct: None,
        pbo: None,
        no_trades: None,
        note: None,
        command: "again".into(),
        larger: "larger".into(),
        curves: Vec::new(),
    };
    let steps = |fact: TestFact| {
        let v = view(&Sources {
            cfg: &config(),
            config_error: None,
            rows: &rows(),
            held: None,
            test: Some(fact),
            paper: Account::None,
            also: Vec::new(),
            loading: false,
            vault: None,
            holdings_dir: None,
            now: NOW,
        });
        v.next
            .into_iter()
            .map(|n| (n.title, n.copy))
            .collect::<Vec<_>>()
    };
    let small = steps(fact.clone());
    assert!(
        small
            .iter()
            .any(|(title, copy)| title.contains("larger size") && copy == "larger")
    );
    let unchecked = steps(TestFact {
        invested_pct: Some(50.0),
        ..fact.clone()
    });
    assert!(unchecked.iter().any(|(_, copy)| copy == "again"));
    let done = steps(TestFact {
        invested_pct: Some(50.0),
        pbo: Some(0.2),
        ..fact
    });
    assert!(
        done.iter()
            .all(|(_, copy)| copy != "again" && copy != "larger")
    );
}

#[test]
fn prices_saved_hours_ago_say_so_before_new_ones_arrive() {
    let cfg = config();
    let saved = rows();
    let first_page = |now| {
        view(&Sources {
            cfg: &cfg,
            config_error: None,
            rows: &saved,
            held: None,
            test: None,
            paper: Account::None,
            also: Vec::new(),
            loading: true,
            vault: None,
            holdings_dir: None,
            now,
        })
    };
    let v = first_page(NOW + 3 * 3_600);
    assert_eq!(v.state, State::Ready);
    assert!(
        v.changes.headline.contains(" As of "),
        "{}",
        v.changes.headline
    );
    assert_eq!(v.changes.groups.len(), 1, "the rate was current then");
    assert!(
        v.attention.iter().all(|i| i.kind == insights::Kind::Look),
        "{:?}",
        v.attention
    );
    assert!(!first_page(NOW).changes.headline.contains("As of"));
}

#[test]
fn offline_over_a_weekend_keeps_the_real_day() {
    let sunday = NOW + 5 * 86_400;
    let mut rows = rows();
    for row in &mut rows {
        row.stale = true;
        row.fetched_at = sunday - 300;
    }
    rows[4].ts_ns = Some((sunday - 86_400) * NS_PER_SEC);
    let v = view(&Sources {
        cfg: &config(),
        config_error: None,
        rows: &rows,
        held: None,
        test: None,
        paper: Account::None,
        also: Vec::new(),
        loading: false,
        vault: None,
        holdings_dir: None,
        now: sunday,
    });
    assert!(
        v.changes.headline.starts_with("Down ₹5,096 on Tuesday."),
        "{}",
        v.changes.headline
    );
    let nvda = v.attention.iter().find(|i| i.id == "moved NVDA").unwrap();
    assert_eq!(nvda.fact, "NVDA fell 4.33% on Tuesday.");
}

#[test]
fn an_exchange_in_the_symbol_stays_in_labels_and_commands() {
    let cfg = WorkspaceConfig::load_from_str(
        "[[lots]]\nsymbol = \"NSE:INFY\"\nqty = \"1\"\nunit_cost = \"1500\"\n",
    )
    .unwrap();
    let v = see(&cfg, &[row("NSE:INFY", dec!(1450), dec!(1500), NOW)]);
    assert_eq!(v.changes.groups[0].bars[0].symbol, "NSE:INFY");
    assert!(
        v.next[0].copy.contains("'NSE:INFY < 1380'"),
        "{}",
        v.next[0].copy
    );
}

#[test]
fn another_fall_is_only_said_after_a_fall() {
    let mut rows = rows();
    for row in &mut rows[..4] {
        row.last = row.prev.map(|p| p * dec!(1.01));
    }
    let v = see(&config(), &rows);
    assert!(v.next[0].title.ends_with("falls 5%"), "{}", v.next[0].title);
}

#[test]
fn a_rate_never_seen_does_not_borrow_the_age_of_another() {
    let mut rows = rows();
    rows.remove(4);
    let v = see(&config(), &rows);
    let rate = v.attention.iter().find(|i| i.id == "rate USD").unwrap();
    assert_eq!(rate.compare, "");
}

#[test]
fn lots_bought_and_sold_have_no_average_price() {
    let cost = |lots: &str| {
        let cfg = WorkspaceConfig::load_from_str(lots).unwrap();
        average_cost(&portfolio::declared_positions(&cfg)[0])
    };
    let lot = |qty: &str, cost: &str| {
        format!("[[lots]]\nsymbol = \"X\"\nqty = \"{qty}\"\nunit_cost = \"{cost}\"\n")
    };
    assert_eq!(
        cost(&(lot("100", "100") + &lot("100", "200"))),
        Some(dec!(150))
    );
    assert_eq!(cost(&(lot("100", "100") + &lot("-50", "200"))), None);
}
