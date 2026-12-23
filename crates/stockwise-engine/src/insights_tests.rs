use super::*;

const HOUR: i64 = 3_600;

fn share(
    symbol: &str,
    currency: Currency,
    qty: Decimal,
    last: Decimal,
    prev: Decimal,
) -> HoldingFact {
    HoldingFact {
        symbol: symbol.into(),
        currency: Some(currency),
        qty,
        cost: prev,
        price: Ok(PriceFact {
            last,
            prev: Some(prev),
            age_secs: 2,
            day: Day::Today,
            over_24h: false,
        }),
        index: None,
    }
}

/// Real prices of 22 December 2026, made-up holdings.
fn four() -> Vec<HoldingFact> {
    vec![
        share(
            "RELIANCE.NS",
            Currency::INR,
            dec!(100),
            dec!(1235),
            dec!(1235.5),
        ),
        share("TCS.NS", Currency::INR, dec!(20), dec!(2533), dec!(2513.7)),
        share("NVDA", Currency::USD, dec!(10), dec!(135.315), dec!(141.44)),
        share("AAPL", Currency::USD, dec!(15), dec!(342.19), dec!(342.01)),
    ]
}

fn dollars() -> [Rate; 1] {
    [Rate {
        from: Currency::USD,
        rate: dec!(92.78),
        age_secs: HOUR,
    }]
}

fn on(mut fact: HoldingFact, day: &str) -> HoldingFact {
    fact.price.as_mut().unwrap().day = Day::Earlier(day.into());
    fact
}

#[test]
fn the_headline_names_the_change_and_its_cause() {
    let c = changes(&four(), Currency::INR, &dollars());
    assert_eq!(
        c.headline,
        "Down ₹5,096 today. NVDA took off ₹5,683; everything else added ₹587."
    );
    assert_eq!(
        c.detail,
        "−0.65%, to ₹7,75,931. $6,486 of it is in US shares, counted at ₹92.78 to the dollar (rate 1h old)."
    );
    let order: Vec<&str> = c.groups[0].bars.iter().map(|b| b.symbol.as_str()).collect();
    assert_eq!(order, ["NVDA", "TCS.NS", "AAPL", "RELIANCE.NS"]);
    assert_eq!(
        c.groups[0].bars[0].why,
        "10 shares × −$6.13 = −$61.25, or −₹5,683 at ₹92.78 to the dollar. −4.33% since the previous close."
    );
}

#[test]
fn the_bars_add_up_to_the_total() {
    let c = changes(&four(), Currency::INR, &dollars());
    let bars: Decimal = c.groups[0].bars.iter().filter_map(|b| b.amount).sum();
    // 336 rupees, and -58.55 dollars at 92.78.
    assert_eq!(bars, dec!(336) + dec!(-58.55) * dec!(92.78));
}

#[test]
fn two_currencies_without_a_rate_get_two_sentences() {
    let c = changes(&four(), Currency::INR, &[]);
    assert_eq!(
        c.headline,
        "US shares are down $58.55 today. Indian shares are up ₹336."
    );
    assert_eq!(
        c.detail,
        "$6,486 and ₹1,74,160. Not added up, because there is no current exchange rate."
    );
    let groups: Vec<_> = c
        .groups
        .iter()
        .map(|g| (g.currency, g.bars.len()))
        .collect();
    assert_eq!(groups, [(Currency::USD, 2), (Currency::INR, 2)]);
}

#[test]
fn dollars_as_the_base_read_the_same_rate() {
    let rupees = [Rate {
        from: Currency::INR,
        rate: Decimal::ONE / dec!(92.78),
        age_secs: HOUR,
    }];
    let c = changes(&four(), Currency::USD, &rupees);
    assert!(
        c.headline
            .starts_with("Down $54.93 today. NVDA took off $61.25;"),
        "{}",
        c.headline
    );
    assert!(
        c.detail
            .contains("₹1,74,160 of it is in Indian shares, counted at ₹92.78 to the dollar"),
        "{}",
        c.detail
    );
}

#[test]
fn the_lead_explains_the_direction_even_if_another_move_is_larger() {
    // A falls 900, the others rise 500 each: the total is up, although the largest move is down.
    let c = changes(
        &[
            share("A", Currency::USD, dec!(1), dec!(100), dec!(1000)),
            share("B", Currency::USD, dec!(1), dec!(1500), dec!(1000)),
            share("C", Currency::USD, dec!(1), dec!(1500), dec!(1000)),
        ],
        Currency::USD,
        &[],
    );
    assert_eq!(
        c.headline,
        "Up $100.00 today. B added $500.00; everything else took off $400.00."
    );
}

#[test]
fn one_holding_has_no_everything_else() {
    let c = changes(&four()[2..3], Currency::INR, &dollars());
    assert_eq!(c.headline, "Down ₹5,683 today, all from NVDA.");
}

#[test]
fn no_change_says_so() {
    let flat = share("KO", Currency::USD, dec!(5), dec!(70), dec!(70));
    let c = changes(&[flat], Currency::USD, &[]);
    assert_eq!(c.headline, "No change today.");
}

#[test]
fn prices_from_an_earlier_day_name_it() {
    let friday: Vec<_> = four().into_iter().map(|f| on(f, "on Friday")).collect();
    let c = changes(&friday, Currency::INR, &dollars());
    assert!(
        c.headline.starts_with("Down ₹5,096 on Friday. NVDA"),
        "{}",
        c.headline
    );
    assert!(
        c.groups[0].bars[0]
            .why
            .ends_with("since the previous close, on Friday.")
    );

    // Morning in India: Indian prices are today's, US prices last night's.
    let mut mixed = four();
    let us = mixed.split_off(2);
    mixed.extend(us.into_iter().map(|f| on(f, "on Monday")));
    let c = changes(&mixed, Currency::INR, &dollars());
    assert!(
        c.headline
            .starts_with("Down ₹5,096 in the latest sessions."),
        "{}",
        c.headline
    );
    let apart = changes(&mixed, Currency::INR, &[]);
    assert_eq!(
        apart.headline,
        "US shares fell $58.55 on Monday. Indian shares are up ₹336 today."
    );
}

#[test]
fn a_holding_without_a_price_is_named_and_not_counted() {
    let mut facts = four();
    facts[2].price = Err(Unpriced::Silent { secs: 26 * 60 });
    let c = changes(&facts, Currency::INR, &dollars());
    assert!(c.headline.starts_with("Up ₹587 today."), "{}", c.headline);
    assert!(c.detail.contains("without NVDA."), "{}", c.detail);
    let last = c.groups[0].bars.last().unwrap();
    assert_eq!((last.symbol.as_str(), last.amount), ("NVDA", None));
    assert_eq!(
        last.why,
        "10 shares are left out of every total: no answer for 26m."
    );
}

#[test]
fn a_holding_without_a_previous_close_counts_in_the_value_only() {
    let mut facts = four();
    facts[1].price.as_mut().unwrap().prev = None;
    let c = changes(&facts, Currency::INR, &dollars());
    assert!(c.detail.contains("to ₹7,75,931."), "{}", c.detail);
    assert!(
        c.detail
            .ends_with("The change leaves out TCS.NS, which has no previous close."),
        "{}",
        c.detail
    );
}

#[test]
fn without_any_price_there_is_no_total() {
    let mut facts = four()[..1].to_vec();
    facts[0].price = Err(Unpriced::NoPrice);
    let c = changes(&facts, Currency::INR, &[]);
    assert_eq!(c.headline, "No prices yet.");
    assert_eq!(c.detail, "Left out: RELIANCE.NS.");
    assert_eq!(c.groups[0].bars.len(), 1);
}

#[test]
fn a_coin_says_24_hours() {
    let mut coin = share(
        "BTC-USD",
        Currency::USD,
        dec!(0.5),
        dec!(45000),
        dec!(44000),
    );
    coin.price.as_mut().unwrap().over_24h = true;
    let c = changes(&[coin], Currency::USD, &[]);
    assert_eq!(
        c.groups[0].bars[0].why,
        "0.5 units × +$1,000.00 = +$500.00. +2.27% over 24 hours."
    );
}

#[test]
fn rupees_are_grouped_the_indian_way() {
    for (amount, currency, text) in [
        (dec!(775931.08), Currency::INR, "₹7,75,931"),
        (dec!(100000), Currency::INR, "₹1,00,000"),
        (dec!(12345678), Currency::INR, "₹1,23,45,678"),
        (dec!(-50), Currency::INR, "₹50"),
        (dec!(0.4), Currency::INR, "₹0.40"),
        (dec!(6486), Currency::USD, "$6,486"),
        (dec!(-61.25), Currency::USD, "$61.25"),
        (dec!(1234567), Currency::USD, "$1,234,567"),
        (dec!(999), Currency::USD, "$999.00"),
    ] {
        assert_eq!(money(amount, currency), text);
    }
}

fn facts_of(found: &[Insight]) -> Vec<&str> {
    found.iter().map(|i| i.fact.as_str()).collect()
}

fn look(holdings: &[HoldingFact]) -> Vec<Insight> {
    attention(holdings, Currency::USD, &[], &[], None)
}

fn usd(symbol: &str, qty: Decimal, last: Decimal, prev: Decimal) -> HoldingFact {
    share(symbol, Currency::USD, qty, last, prev)
}

fn paper() -> PaperFact {
    PaperFact {
        currency: Currency::USD,
        lost_today: Some(dec!(0)),
        loss_limit: dec!(10000),
        largest: Some(("AAPL".into(), dec!(6.9))),
        weight_limit: dec!(25),
        stopped: false,
    }
}

fn limit_facts(paper: &PaperFact) -> Vec<String> {
    let found = attention(&[], Currency::USD, &[], &[], Some(paper));
    assert!(found.iter().all(|i| i.kind == Kind::Limit));
    found.into_iter().map(|i| i.fact).collect()
}

#[test]
fn an_ordinary_day_has_three_things_to_look_at() {
    let mut facts = four();
    facts[1].cost = dec!(3900);
    facts[2].index = Some(IndexMove {
        name: "S&P 500".into(),
        pct: dec!(-0.57),
    });
    let found = attention(&facts, Currency::INR, &dollars(), &[], None);
    assert_eq!(
        facts_of(&found),
        [
            "AAPL is 61% of your holdings.",
            "TCS.NS is 35% below what you paid.",
            "NVDA is down 4.33%.",
        ]
    );
    assert_eq!(found[0].compare, "The next largest, NVDA, is 16%.");
    assert_eq!(found[1].compare, "₹2,533.00 against ₹3,900.00.");
    assert!(
        found[1]
            .detail
            .starts_with("A loss of ₹27,340 on 20 shares")
    );
    assert_eq!(found[2].compare, "The S&P 500 is down 0.57%.");
    assert_eq!(found[2].age, "2s old");
}

#[test]
fn a_large_holding_shows_from_forty_percent() {
    let split = |a: Decimal| {
        let rest = (dec!(1000) - a) / dec!(2);
        look(&[
            usd("A", dec!(1), a, a),
            usd("B", dec!(1), rest, rest),
            usd("C", dec!(1), rest, rest),
        ])
    };
    assert_eq!(facts_of(&split(dec!(400))), ["A is 40% of your holdings."]);
    assert!(split(dec!(399)).is_empty());
}

#[test]
fn one_holding_is_never_too_concentrated() {
    assert!(look(&[usd("A", dec!(1), dec!(10), dec!(10))]).is_empty());
}

#[test]
fn shares_of_the_total_need_every_rate() {
    let found = attention(&four(), Currency::INR, &[], &[], None);
    assert_eq!(facts_of(&found), ["NVDA is down 4.33%."]);
}

#[test]
fn a_move_shows_from_three_percent_either_way() {
    let day = |last: Decimal| look(&[usd("A", dec!(1), last, dec!(100))]);
    assert_eq!(facts_of(&day(dec!(103))), ["A is up 3.00%."]);
    assert_eq!(facts_of(&day(dec!(97))), ["A is down 3.00%."]);
    assert!(day(dec!(102.99)).is_empty() && day(dec!(97.01)).is_empty());
    let friday = look(&[on(usd("A", dec!(1), dec!(97), dec!(100)), "on Friday")]);
    assert_eq!(facts_of(&friday), ["A fell 3.00% on Friday."]);
}

#[test]
fn a_loss_on_cost_shows_from_twenty_percent() {
    let held = |cost: Decimal| {
        let mut fact = usd("A", dec!(1), dec!(80), dec!(80));
        fact.cost = cost;
        look(&[fact])
    };
    assert_eq!(
        facts_of(&held(dec!(100))),
        ["A is 20% below what you paid."]
    );
    assert!(held(dec!(99.9)).is_empty());
}

#[test]
fn a_limit_shows_from_eighty_percent_of_it() {
    assert!(limit_facts(&paper()).is_empty());
    let lost = |amount| PaperFact {
        lost_today: Some(amount),
        ..paper()
    };
    assert!(limit_facts(&lost(dec!(7990))).is_empty());
    assert_eq!(
        limit_facts(&lost(dec!(8000))),
        ["The paper account has lost $8,000 today."]
    );
    let weight = |pct| PaperFact {
        largest: Some(("NVDA".into(), pct)),
        ..paper()
    };
    assert!(limit_facts(&weight(dec!(19.9))).is_empty());
    assert_eq!(
        limit_facts(&weight(dec!(20))),
        ["NVDA is 20.0% of the paper account."]
    );
    let stopped = PaperFact {
        stopped: true,
        lost_today: None,
        ..paper()
    };
    assert_eq!(
        limit_facts(&stopped),
        ["The stop switch for paper orders is on."]
    );
}

#[test]
fn reaching_the_loss_limit_says_that_orders_are_refused() {
    let hit = PaperFact {
        lost_today: Some(dec!(10000)),
        ..paper()
    };
    let found = attention(&[], Currency::USD, &[], &[], Some(&hit));
    assert_eq!(
        found[0].compare,
        "The limit is $10,000, so orders that add risk are refused."
    );
}

#[test]
fn every_missing_price_names_its_reason() {
    for (why, text) in [
        (Unpriced::NotFound, "A was not found."),
        (Unpriced::NoPrice, "A has no price yet."),
        (
            Unpriced::Silent { secs: 1560 },
            "A has had no new price for 26m.",
        ),
        (Unpriced::UnknownCurrency, "The currency of A is not known."),
    ] {
        let mut fact = usd("A", dec!(50), dec!(1), dec!(1));
        fact.price = Err(why);
        let found = look(&[fact]);
        assert_eq!(facts_of(&found), [text]);
        assert_eq!(found[0].kind, Kind::Fix);
        assert_eq!(found[0].compare, "50 shares are left out of the total.");
    }
}

#[test]
fn urgent_things_come_first() {
    let mut facts = four();
    facts[3].price = Err(Unpriced::NotFound);
    let troubles = [Trouble::Config {
        message: "line 3".into(),
    }];
    let stopped = PaperFact {
        stopped: true,
        ..paper()
    };
    let found = attention(&facts, Currency::INR, &dollars(), &troubles, Some(&stopped));
    let kinds: Vec<Kind> = found.iter().map(|i| i.kind).collect();
    assert!(kinds.is_sorted(), "{kinds:?}");
    assert_eq!(found[0].fact, "stockwise.toml cannot be read.");
    assert_eq!(found[1].fact, "AAPL was not found.");
    assert_eq!(found[2].kind, Kind::Limit);
}

#[test]
fn offline_is_said_once_and_not_for_each_holding() {
    let mut facts = four();
    for fact in &mut facts {
        fact.price = Err(Unpriced::Silent { secs: 10_000 });
    }
    let troubles = [
        Trouble::Offline { since_secs: 10_000 },
        Trouble::NoRate {
            currency: Currency::USD,
            age_secs: Some(4 * 86_400),
        },
    ];
    let found = attention(&facts, Currency::INR, &[], &troubles, None);
    assert_eq!(
        facts_of(&found),
        [
            "StockWise cannot reach its price source.",
            "There is no current exchange rate for USD.",
        ]
    );
    assert_eq!(found[1].compare, "The last one is 4d old.");
}

#[test]
fn no_sentence_tells_anyone_to_trade() {
    let mut facts = four();
    facts[0].price = Err(Unpriced::NotFound);
    facts[1].cost = dec!(3900);
    let near = PaperFact {
        lost_today: Some(dec!(9000)),
        largest: Some(("NVDA".into(), dec!(24))),
        stopped: true,
        ..paper()
    };
    let found = attention(&facts, Currency::INR, &dollars(), &[], Some(&near));
    assert!(found.len() >= 6, "{found:?}");
    let c = changes(&facts, Currency::INR, &dollars());
    let mut text = c.headline + " " + &c.detail;
    for i in &found {
        text += &format!(" {} {} {}", i.fact, i.compare, i.detail);
    }
    let text = text.to_lowercase();
    for word in text.split(|c: char| !c.is_alphabetic()) {
        assert!(
            !["buy", "sell", "should", "recommend"].contains(&word),
            "{word}: {text}"
        );
    }
}

/// `sma-cross` on AAPL with 95% of the account, run on 22 December 2026.
pub(crate) fn tested() -> TestFact {
    TestFact {
        strategy: "sma-cross".into(),
        symbols: vec!["AAPL".into()],
        from: "2021-12-23".into(),
        to: "2026-12-21".into(),
        tested_at: 0,
        return_pct: 26.07,
        hold_pct: Some(94.33),
        index: Some(("S&P 500".into(), 56.23)),
        invested_pct: 54.4,
        falls_pct: Some((27.19, 33.42)),
        pbo: Some(0.9),
        no_trades: None,
        command: String::new(),
        curves: Vec::new(),
    }
}

#[test]
fn a_strategy_behind_holding_gets_a_plain_no() {
    let v = judge(&tested());
    assert_eq!(
        v.answer,
        "No. sma-cross on AAPL is 68 points behind holding."
    );
    assert_eq!(
        v.compare,
        "+26.07% against +94.33% for holding and +56.23% for the S&P 500, from 2021-12-23 to 2026-12-21. It had 54% of the account invested on average. Its largest fall was 27%, against 33% for holding."
    );
    assert!(
        v.luck
            .starts_with("Even its best settings were probably luck: in 90% of the checks")
    );
}

#[test]
fn a_tiny_test_is_called_too_small_to_compare() {
    let with = |invested_pct| {
        judge(&TestFact {
            invested_pct,
            ..tested()
        })
    };
    let v = with(0.1);
    assert_eq!(
        v.answer,
        "Too small to compare: sma-cross on AAPL invested 0.1% of the account."
    );
    assert!(v.too_small && with(9.99).too_small && !with(10.0).too_small);
}

#[test]
fn being_ahead_is_a_yes_only_when_luck_does_not_explain_it() {
    let ahead = |pbo| {
        judge(&TestFact {
            return_pct: 99.0,
            pbo,
            ..tested()
        })
    };
    assert_eq!(
        ahead(Some(0.49)).answer,
        "Yes. sma-cross on AAPL is 4.7 points ahead of holding."
    );
    assert!(ahead(Some(0.49)).luck.starts_with("In 49% of the checks"));
    assert_eq!(
        ahead(Some(0.5)).answer,
        "sma-cross on AAPL is 4.7 points ahead of holding, but that is probably luck."
    );
    assert_eq!(ahead(None).luck, "Not checked for luck.");
}

#[test]
fn a_test_without_trades_gives_the_reason() {
    let v = judge(&TestFact {
        no_trades: Some("The rule never fired.".into()),
        ..tested()
    });
    assert_eq!(
        v.answer,
        "Nothing to compare: sma-cross on AAPL made no trades."
    );
    assert_eq!(v.compare, "The rule never fired.");
}
