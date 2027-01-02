use super::*;
use rust_decimal_macros::dec;
use stockwise_types::{Fill, Money, Qty, Side};

fn fill(id: &str, symbol: &str, side: Side, qty: Decimal, price: Decimal, ts_ns: i64) -> Fill {
    Fill {
        client_order_id: id.into(),
        venue_order_id: "paper".into(),
        instrument: symbol.parse().unwrap(),
        side,
        fill_price: Price::try_new(price).unwrap(),
        fill_qty: Qty::new(qty),
        fee: Money::new(dec!(1), Currency::USD),
        ts_ns,
    }
}

fn ledger(fills: &[Fill]) -> PortfolioLedger {
    let mut ledger = PortfolioLedger::new();
    ledger
        .deposit(Money::new(dec!(1000), Currency::USD))
        .unwrap();
    for fill in fills {
        ledger
            .apply_fill(fill, Currency::USD, Decimal::ONE)
            .unwrap();
    }
    ledger
}

/// The orders of a strategy, as `run` stores them.
fn own(strategy: &str) -> impl Fn(&str) -> bool {
    let names = std::collections::BTreeSet::from([strategy.to_string()]);
    move |id| {
        stockwise_venues::waiting::strategy_of(id, &names).is_some_and(|name| names.contains(name))
    }
}

fn prices(all: &[(&str, Decimal)]) -> BTreeMap<InstrumentId, Price> {
    let price = |(symbol, price): &(&str, Decimal)| {
        (symbol.parse().unwrap(), Price::try_new(*price).unwrap())
    };
    all.iter().map(price).collect()
}

#[test]
fn only_the_trades_of_the_strategy_count_and_open_positions_at_their_price() {
    let all = ledger(&[
        // Another strategy lost 11 before.
        fill("run-1-other-1", "MSFT", Side::Buy, dec!(1), dec!(100), 1),
        fill("run-1-other-2", "MSFT", Side::Sell, dec!(1), dec!(91), 2),
        fill("run-1-a-1", "AAPL", Side::Buy, dec!(4), dec!(50), 3),
        fill("run-1-a-stop-2", "AAPL", Side::Sell, dec!(2), dec!(60), 4),
        // And it goes on losing.
        fill("run-1-other-3", "AAPL", Side::Buy, dec!(3), dec!(60), 5),
        fill("run-1-a-b-1", "MSFT", Side::Buy, dec!(1), dec!(70), 6),
    ]);
    let now = own_money(
        &all,
        &[],
        own("a"),
        &prices(&[("AAPL", dec!(40)), ("MSFT", dec!(1))]),
    )
    .unwrap()
    .0;
    let now = &now[&Currency::USD];
    // 1000 - 11 at the start. Paid 201, got 119, holds 2 at 40.
    assert_eq!((now.start, now.value), (dec!(989), dec!(987)));
    assert!(
        own_money(&all, &[], own("nobody"), &prices(&[]))
            .unwrap()
            .0
            .is_empty()
    );
    // Without a price of its share nobody knows, and the share is named.
    let (money, unpriced) = own_money(&all, &[], own("a"), &prices(&[("MSFT", dec!(1))])).unwrap();
    assert!(money.is_empty());
    let aapl: InstrumentId = "AAPL".parse().unwrap();
    assert_eq!(unpriced, [aapl.canonical()]);
}

#[test]
fn shares_that_somebody_else_sold_are_worth_what_they_brought() {
    let all = ledger(&[
        fill("run-1-a-1", "AAPL", Side::Buy, dec!(4), dec!(50), 3),
        fill("by-hand", "AAPL", Side::Sell, dec!(3), dec!(60), 4),
    ]);
    let now = own_money(&all, &[], own("a"), &prices(&[("AAPL", dec!(10))]))
        .unwrap()
        .0;
    // Paid 201, 3 brought 60 each, and one is still there.
    assert_eq!(
        now[&Currency::USD].value,
        dec!(1000) - dec!(201) + dec!(180) + dec!(10)
    );
}

#[test]
fn a_sale_of_shares_that_were_there_before_is_neither_gain_nor_loss() {
    let all = ledger(&[
        fill("by-hand", "AAPL", Side::Buy, dec!(5), dec!(50), 1),
        fill("run-1-a-1", "AAPL", Side::Buy, dec!(2), dec!(50), 3),
        // It sells everything in the account.
        fill("run-1-a-2", "AAPL", Side::Sell, dec!(7), dec!(60), 4),
        fill("run-1-a-3", "AAPL", Side::Buy, dec!(1), dec!(80), 5),
    ]);
    let now = own_money(&all, &[], own("a"), &prices(&[("AAPL", dec!(90))]))
        .unwrap()
        .0;
    let now = &now[&Currency::USD];
    // Two bought for 101, sold for 119, and one for 81 that is worth 90.
    assert_eq!(
        now.value - now.start,
        dec!(-101) + dec!(119) - dec!(81) + dec!(90)
    );
}

fn money(start: Decimal, value: Decimal, first: &str) -> BTreeMap<Currency, OwnMoney> {
    let own = OwnMoney {
        start,
        first_ns: 1,
        first_order: first.into(),
        value,
        others: Vec::new(),
    };
    [(Currency::USD, own)].into()
}

#[test]
fn the_best_day_is_kept_until_the_user_lets_the_strategy_go_on_or_begins_a_new_account() {
    let dir = std::env::temp_dir().join(format!("sw-best-days-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let days = || BestDays::beside(&dir.join("paper.db"));
    let limit = LossLimit {
        pct: dec!(10),
        basket: false,
    };
    let see = |value, pauses: &[Pause], at_ns| {
        let now = money(dec!(1000), value, "first");
        days().see("a", limit, &now, pauses, at_ns).unwrap()
    };
    assert_eq!(
        see(dec!(901), &[], 2),
        None,
        "the start counts as a best day"
    );
    assert_eq!(see(dec!(1200), &[], 3), None);
    assert_eq!(see(dec!(1081), &[], 4), None);
    let stopped = see(dec!(1080), &[], 5).unwrap();
    assert_eq!((stopped.best_at_ns, stopped.lost_pct), (3, dec!(10)));
    // It stays below, whatever the user paused by hand.
    let pause = |limit: Option<&str>, to_ns| Pause {
        ended: Vec::new(),
        from_ns: 5,
        to_ns,
        limit: limit.map(Into::into),
    };
    assert!(see(dec!(1080), &[pause(None, Some(6))], 7).is_some());
    assert!(see(dec!(1080), &[pause(Some("x"), None)], 7).is_some());
    let resumed = [pause(Some("x"), Some(8))];
    assert_eq!(see(dec!(1000), &resumed, 9), None);
    assert_eq!(see(dec!(901), &resumed, 10), None);
    assert!(see(dec!(900), &resumed, 11).is_some());
    // Another strategy has its own, and so has another account.
    let other = days().see("b", limit, &money(dec!(500), dec!(480), "x"), &[], 12);
    assert_eq!(other.unwrap(), None);
    let new = days().see(
        "a",
        limit,
        &money(dec!(500), dec!(480), "new"),
        &resumed,
        12,
    );
    assert_eq!(new.unwrap(), None);

    assert_eq!(days().problem(), None);
    for damaged in ["{", r#"{"format": 2, "strategies": {}}"#] {
        std::fs::write(dir.join("best-days.json"), damaged).unwrap();
        assert!(days().problem().is_some());
        assert!(
            days()
                .see("a", limit, &money(dec!(1), dec!(1), "x"), &[], 1)
                .is_err()
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

const DAY: i64 = 86_400 * 1_000_000_000;

/// A dividend of `cash` for all shares in the account, on a day counted from 1970.
fn paid(symbol: &str, cash: Decimal, day: i64) -> PaperDividendRecord {
    PaperDividendRecord {
        instrument: symbol.parse().unwrap(),
        ex_ns: day * DAY,
        qty: dec!(1),
        amount: cash,
        cash,
        currency: Currency::USD,
        booked_ns: day * DAY + 1,
    }
}

/// What `a` began with and has now, in an account with 1,000 that also has the cash of `paid`.
fn with_dividends(
    fills: &[Fill],
    paid: &[PaperDividendRecord],
    now: &[(&str, Decimal)],
) -> (Decimal, Decimal) {
    let mut all = ledger(fills);
    let cash = all.cash.get_mut(&Currency::USD).unwrap();
    cash.amount += paid.iter().map(|d| d.cash).sum::<Decimal>();
    let (money, _) = own_money(&all, paid, own("a"), &prices(now)).unwrap();
    let money = &money[&Currency::USD];
    (money.start, money.value)
}

#[test]
fn a_dividend_is_money_of_the_strategy_only_for_its_own_shares() {
    use Side::{Buy, Sell};
    let now = [("AAPL", dec!(40)), ("KO", dec!(7))];
    let a = || fill("run-1-a-1", "AAPL", Buy, dec!(4), dec!(50), 5 * DAY);
    let hand = |symbol, side, qty, day: i64| fill("cli-1", symbol, side, qty, dec!(50), day * DAY);
    // 1000 at the start. Paid 201, and holds 4 at 40.
    let none = (dec!(1000), dec!(959));
    assert_eq!(with_dividends(&[a()], &[], &now), none);

    // Of a share that only others hold.
    let other = hand("KO", Buy, dec!(3), 6);
    let ko = [paid("KO", dec!(90), 10)];
    assert_eq!(with_dividends(&[a(), other], &ko, &now), none);
    // Its own counts once.
    let own = [paid("AAPL", dec!(20), 10)];
    let once = (dec!(1000), dec!(979));
    assert_eq!(with_dividends(&[a()], &own, &now), once);
    // Two hold it: 4 of 5 shares.
    let both = [a(), hand("AAPL", Buy, dec!(1), 6)];
    assert_eq!(with_dividends(&both, &own, &now), (dec!(1000), dec!(975)));
    // Somebody else sold all of it before, for 50 each, and then bought some again.
    let sold = [
        a(),
        hand("AAPL", Sell, dec!(4), 6),
        hand("AAPL", Buy, dec!(4), 7),
    ];
    let gone = with_dividends(&sold, &[], &now);
    assert_eq!(gone, (dec!(1000), dec!(999)));
    assert_eq!(with_dividends(&sold, &own, &now), gone);
}

/// It was not there at the start, also when its ex-date was before that.
#[test]
fn a_dividend_that_was_booked_late_is_not_in_the_start() {
    let fills = [
        fill("cli-1", "KO", Side::Buy, dec!(3), dec!(50), DAY),
        fill("run-1-a-1", "AAPL", Side::Buy, dec!(4), dec!(50), 5 * DAY),
    ];
    let now = [("AAPL", dec!(50)), ("KO", dec!(7))];
    let without = with_dividends(&fills, &[], &now);
    let mut late = paid("KO", dec!(90), 3);
    late.booked_ns = 8 * DAY;
    assert_eq!(with_dividends(&fills, &[late], &now), without);
    // One that was booked before the start was there.
    let (start, value) = with_dividends(&fills, &[paid("KO", dec!(90), 3)], &now);
    assert_eq!((start, value), (without.0 + dec!(90), without.1 + dec!(90)));
}

/// What an older version saved can have the dividends of others in it. The strategy did not lose them.
#[test]
fn an_old_best_day_loses_the_dividends_of_others_once() {
    let dir = std::env::temp_dir().join(format!("sw-best-days-old-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let days = BestDays::beside(&dir.join("paper.db"));
    let limit = LossLimit {
        pct: dec!(10),
        basket: false,
    };
    let now = |value| {
        let mut now = money(dec!(1000), value, "first");
        let own = now.get_mut(&Currency::USD).unwrap();
        own.others = vec![(4 * DAY + 5, dec!(200)), (9 * DAY, dec!(300))];
        now
    };
    let save = |value: u32, at_ns: i64| {
        let text = format!(
            r#"{{"format":1,"strategies":{{"a":{{"USD":{{"best":{{"value":"{value}","at_ns":{at_ns}}},"first_order":"first"}}}}}}}}"#
        );
        std::fs::write(dir.join("best-days.json"), text).unwrap();
    };
    let see = |value, at_ns| days.see("a", limit, &now(value), &[], at_ns).unwrap();
    // 1,250 on day 4 had 200 of others in it: the best day had 1,050.
    save(1250, 4 * DAY);
    assert_eq!(see(dec!(950), 10 * DAY), None);
    // Not a second time.
    assert_eq!(see(dec!(946), 11 * DAY), None);
    let stopped = see(dec!(945), 12 * DAY).unwrap();
    assert_eq!((stopped.best_at_ns, stopped.lost_pct), (4 * DAY, dec!(10)));
    // A start that was written down later had all in it that was booked by then.
    save(1500, 1);
    assert_eq!(see(dec!(901), 10 * DAY), None);
    assert!(see(dec!(900), 11 * DAY).is_some());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The shares that the limit counts for the strategy are those that get a dividend, also when somebody sells short by hand.
#[test]
fn a_short_by_hand_that_was_bought_back_takes_no_dividend_away() {
    use Side::{Buy, Sell};
    let now = [("AAPL", dec!(40))];
    let hand = |side, qty, day: i64| fill("cli-1", "AAPL", side, qty, dec!(50), day * DAY);
    let fills = [
        hand(Sell, dec!(10), 4),
        fill("run-1-a-1", "AAPL", Buy, dec!(5), dec!(50), 5 * DAY),
        hand(Buy, dec!(10), 6),
    ];
    let (start, without) = with_dividends(&fills, &[], &now);
    // It paid 251, and its 5 shares are still there.
    assert_eq!(without - start, dec!(-51));
    let with = with_dividends(&fills, &[paid("AAPL", dec!(10), 10)], &now);
    assert_eq!(with, (start, without + dec!(10)));
}
