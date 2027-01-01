use super::*;
use crate::verdict::Verdict;
use chrono::Days;
use rust_decimal_macros::dec;

fn day(text: &str) -> NaiveDate {
    text.parse().unwrap()
}

fn id(symbol: &str) -> InstrumentId {
    symbol.parse().unwrap()
}

/// A price that moves in a straight line from one day to another, on every day of the week.
fn line(from: (&str, Decimal), to: (&str, Decimal)) -> ShareHistory {
    let (first, last) = (day(from.0), day(to.0));
    let days = (last - first).num_days();
    let prices = (0..=days)
        .map(|n| {
            let close = from.1 + (to.1 - from.1) * Decimal::from(n) / Decimal::from(days.max(1));
            let price = DayPrice {
                low: close,
                high: close,
                close,
            };
            (first + Days::new(n as u64), price)
        })
        .collect();
    ShareHistory {
        prices,
        ..ShareHistory::default()
    }
}

fn flat(price: Decimal) -> ShareHistory {
    line(("2023-01-01", price), ("2026-12-31", price))
}

fn trade(symbol: &str, on: &str, side: Side, qty: Decimal, price: Decimal) -> DatedTrade {
    DatedTrade {
        instrument: id(symbol),
        day: day(on),
        side,
        qty,
        value: qty * price,
        charge: Charge::Known(Decimal::ZERO),
    }
}

fn buy(symbol: &str, on: &str, qty: Decimal, price: Decimal) -> DatedTrade {
    trade(symbol, on, Side::Buy, qty, price)
}

fn sell(symbol: &str, on: &str, qty: Decimal, price: Decimal) -> DatedTrade {
    trade(symbol, on, Side::Sell, qty, price)
}

fn run(
    trades: &[DatedTrade],
    shares: &[(&str, ShareHistory)],
    fund: &ShareHistory,
    as_of: &str,
) -> Returns {
    let shares = shares.iter().map(|(s, h)| (id(s), h.clone())).collect();
    measure(trades, &shares, Some(fund), Vec::new(), day(as_of)).unwrap()
}

fn close_to(yearly: &Yearly, want: f64) {
    match yearly {
        Yearly::Rate { rate } => assert!((rate - want).abs() < 1e-6, "{rate}, not {want}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn profit_is_after_charges_and_the_index_gets_the_same_money_on_the_same_day() {
    let mut bought = buy("TCS.NS", "2025-01-01", dec!(10), dec!(99));
    bought.charge = Charge::Known(dec!(10));
    let share = line(("2025-01-01", dec!(99)), ("2026-01-01", dec!(120)));
    let fund = line(("2025-01-01", dec!(50)), ("2026-01-01", dec!(55)));
    let r = run(&[bought], &[("TCS.NS", share)], &fund, "2026-01-01");
    assert_eq!(
        (r.paid_in, r.value, r.profit),
        (dec!(1000), dec!(1200), dec!(200))
    );
    assert_eq!(r.charges, dec!(10));
    close_to(&r.yearly, 0.2);
    let index = r.index.unwrap();
    assert_eq!((index.value, index.profit), (dec!(1100), dec!(100)));
    close_to(&index.yearly, 0.1);
}

#[test]
fn a_sale_takes_the_same_money_out_of_the_index() {
    let trades = [
        buy("TCS.NS", "2024-01-01", dec!(10), dec!(100)),
        sell("TCS.NS", "2025-01-01", dec!(5), dec!(100)),
    ];
    let fund = line(("2024-01-01", dec!(50)), ("2026-01-01", dec!(50)));
    let mut r = run(&trades, &[("TCS.NS", flat(dec!(100)))], &fund, "2026-01-01");
    assert_eq!(
        (r.paid_in, r.taken_out, r.value),
        (dec!(1000), dec!(500), dec!(500))
    );
    let index = r.index.take().unwrap();
    assert_eq!((index.value, index.profit), (dec!(500), dec!(0)));
    assert_eq!(index.ran_out, None);
    close_to(&index.yearly, 0.0);
}

#[test]
fn an_index_that_cannot_pay_a_sale_goes_into_debt_and_says_so() {
    let trades = [
        buy("TCS.NS", "2024-01-01", dec!(10), dec!(100)),
        sell("TCS.NS", "2025-01-01", dec!(9), dec!(200)),
    ];
    let share = line(("2024-01-01", dec!(100)), ("2025-01-01", dec!(200)));
    let mut share_later = share.clone();
    share_later
        .prices
        .extend(line(("2025-01-02", dec!(200)), ("2025-06-01", dec!(200))).prices);
    let r = run(
        &trades,
        &[("TCS.NS", share_later)],
        &flat(dec!(50)),
        "2025-06-01",
    );
    assert_eq!(r.profit, dec!(1000));
    let index = r.index.unwrap();
    assert_eq!(index.ran_out, Some(day("2025-01-01")));
    assert_eq!((index.value, index.profit), (dec!(-800), dec!(0)));
}

#[test]
fn an_index_that_ran_out_does_not_get_more_money_than_the_shares() {
    // 1,000 becomes 1,800, all is sold and bought again. Only then the fund rises by half.
    let share = line(("2024-01-01", dec!(180)), ("2025-06-01", dec!(180)));
    let mut share_then = share.clone();
    let first = DayPrice {
        low: dec!(100),
        high: dec!(100),
        close: dec!(100),
    };
    share_then.prices.insert(day("2024-01-01"), first);
    let mut fund = flat(dec!(50));
    fund.prices
        .extend(line(("2025-01-01", dec!(75)), ("2025-06-01", dec!(75))).prices);
    let trades = [
        buy("TCS.NS", "2024-01-01", dec!(10), dec!(100)),
        sell("TCS.NS", "2024-02-01", dec!(10), dec!(180)),
        buy("TCS.NS", "2024-02-02", dec!(10), dec!(180)),
    ];
    let r = run(&trades, &[("TCS.NS", share_then)], &fund, "2025-06-01");
    let index = r.index.unwrap();
    assert_eq!((r.profit, index.profit), (dec!(800), dec!(500)));
    assert_eq!(index.ran_out, Some(day("2024-02-01")));
}

#[test]
fn a_split_between_a_buy_and_today_changes_the_shares_and_not_the_money() {
    // Bought 10 at 1,000. After ten for one, the history shows 100 for that day.
    let mut share = line(("2024-01-01", dec!(100)), ("2026-01-01", dec!(150)));
    share.splits.push(ShareSplit {
        day: day("2025-01-01"),
        ratio: Some((10, 1)),
    });
    share.dividends.push((day("2025-06-01"), dec!(2)));
    share.dividends.push((day("2024-06-01"), dec!(1)));
    let trades = [
        buy("TCS.NS", "2024-01-01", dec!(10), dec!(1000)),
        // On the first day of the new shares, and at their price.
        buy("TCS.NS", "2025-01-01", dec!(10), dec!(125)),
    ];
    let r = run(
        &trades,
        &[("TCS.NS", share.clone())],
        &flat(dec!(50)),
        "2026-01-01",
    );
    assert!(r.left_out.is_empty(), "{:?}", r.left_out);
    assert_eq!(r.paid_in, dec!(11250));
    assert_eq!(r.shares[0].qty, dec!(110));
    assert_eq!(r.value, dec!(16500));
    // 100 shares of today before the split, 110 after it.
    assert_eq!(r.dividends, dec!(320));

    // Before the split the same trades are 10 shares, worth the same.
    let r = run(&trades, &[("TCS.NS", share)], &flat(dec!(50)), "2024-01-01");
    assert_eq!((r.shares[0].qty, r.value), (dec!(10), dec!(10000)));
}

#[test]
fn a_part_of_a_share_after_a_bonus_issue_is_paid_out() {
    // Four shares for three: 10 become 13, and a third of one is paid out at the price of that day.
    let mut share = flat(dec!(75));
    share.splits.push(ShareSplit {
        day: day("2024-06-03"),
        ratio: Some((4, 3)),
    });
    let trades = [
        buy("TCS.NS", "2024-01-01", dec!(10), dec!(100)),
        sell("TCS.NS", "2024-09-02", dec!(13), dec!(75)),
    ];
    let r = run(
        &trades,
        &[("TCS.NS", share.clone())],
        &flat(dec!(50)),
        "2026-01-01",
    );
    assert_eq!((r.shares[0].qty, r.value), (dec!(0), dec!(0)));
    assert_eq!(r.taken_out.round_dp(6), dec!(1000));
    // February to September. Sold out then, so no later month is one with shares.
    assert_eq!(r.months.len(), 8);
    // Someone who can hold parts of a share keeps the part.
    let parts = [buy("TCS.NS", "2024-01-01", dec!(0.5), dec!(100))];
    let r = run(&parts, &[("TCS.NS", share)], &flat(dec!(50)), "2026-01-01");
    assert_eq!(r.taken_out, dec!(0));
}

#[test]
fn a_split_that_nobody_named_is_noticed_from_the_price() {
    let share = line(("2024-01-01", dec!(100)), ("2026-01-01", dec!(150)));
    let trades = [
        buy("TCS.NS", "2024-01-01", dec!(10), dec!(1000)),
        buy("INFY.NS", "2024-01-01", dec!(1), dec!(101)),
    ];
    let shares = [("TCS.NS", share.clone()), ("INFY.NS", share)];
    let r = run(&trades, &shares, &flat(dec!(50)), "2026-01-01");
    assert_eq!(r.left_out.len(), 1);
    assert_eq!(r.left_out[0].share, "TCS.NS");
    assert!(r.left_out[0].why.contains("2024-01-01"), "{:?}", r.left_out);
    assert_eq!((r.paid_in, r.value), (dec!(101), dec!(150)));
    assert_eq!(r.verdict.verdict, Verdict::TooEarly);
}

#[test]
fn a_split_without_a_ratio_leaves_out_only_who_held_the_share_then() {
    let mut share = flat(dec!(100));
    share.splits.push(ShareSplit {
        day: day("2024-06-01"),
        ratio: None,
    });
    let held = [buy("TCS.NS", "2024-01-01", dec!(1), dec!(100))];
    let r = run(
        &held,
        &[("TCS.NS", share.clone())],
        &flat(dec!(50)),
        "2026-01-01",
    );
    assert_eq!(r.left_out.len(), 1);
    assert_eq!(r.paid_in, dec!(0));
    let later = [buy("TCS.NS", "2024-06-01", dec!(1), dec!(100))];
    let r = run(&later, &[("TCS.NS", share)], &flat(dec!(50)), "2026-01-01");
    assert!(r.left_out.is_empty());
}

#[test]
fn only_shares_held_before_the_ex_date_get_a_dividend() {
    let mut share = flat(dec!(100));
    for on in ["2024-01-05", "2024-01-10", "2024-01-20", "2024-02-20"] {
        share.dividends.push((day(on), dec!(3)));
    }
    let trades = [
        buy("TCS.NS", "2024-01-09", dec!(10), dec!(100)),
        // Bought on the ex-date: too late. Sold on the ex-date: still paid.
        buy("TCS.NS", "2024-01-10", dec!(5), dec!(100)),
        sell("TCS.NS", "2024-01-20", dec!(15), dec!(100)),
    ];
    let r = run(&trades, &[("TCS.NS", share)], &flat(dec!(50)), "2024-12-31");
    let got: Vec<_> = r.received.iter().map(|p| (p.ex_day, p.cash)).collect();
    assert_eq!(
        got,
        [(day("2024-01-10"), dec!(30)), (day("2024-01-20"), dec!(45))]
    );
    assert_eq!(r.dividends, dec!(75));
    assert_eq!(r.profit, dec!(75));
    // The same cash leaves the index on the same days.
    assert_eq!(r.index.unwrap().profit, dec!(0));
}

#[test]
fn a_dividend_after_the_day_of_the_report_is_not_counted() {
    let mut share = flat(dec!(100));
    share.dividends.push((day("2025-03-01"), dec!(3)));
    let trades = [
        buy("TCS.NS", "2024-01-09", dec!(10), dec!(100)),
        buy("TCS.NS", "2025-02-09", dec!(10), dec!(100)),
    ];
    let r = run(&trades, &[("TCS.NS", share)], &flat(dec!(50)), "2025-02-01");
    assert_eq!((r.dividends, r.paid_in, r.trades), (dec!(0), dec!(1000), 1));
}

#[test]
fn more_sold_than_bought_leaves_the_share_out_with_all_its_trades() {
    let trades = [
        buy("TCS.NS", "2024-01-01", dec!(5), dec!(100)),
        sell("TCS.NS", "2024-06-01", dec!(8), dec!(100)),
        // A sale before the buy of the same day is no short sale.
        sell("INFY.NS", "2024-06-01", dec!(2), dec!(100)),
        buy("INFY.NS", "2024-06-01", dec!(2), dec!(100)),
    ];
    let shares = [("TCS.NS", flat(dec!(100))), ("INFY.NS", flat(dec!(100)))];
    let r = run(&trades, &shares, &flat(dec!(50)), "2026-01-01");
    assert_eq!(r.left_out.len(), 1);
    assert!(r.left_out[0].why.contains("3 more"), "{:?}", r.left_out);
    assert_eq!((r.paid_in, r.taken_out), (dec!(200), dec!(200)));
}

#[test]
fn a_share_without_a_recent_price_is_named_and_one_that_was_sold_needs_none() {
    let old = line(("2023-01-01", dec!(100)), ("2025-01-01", dec!(100)));
    let trades = [
        buy("TCS.NS", "2024-01-01", dec!(5), dec!(100)),
        buy("INFY.NS", "2024-01-01", dec!(5), dec!(100)),
        sell("INFY.NS", "2024-06-01", dec!(5), dec!(110)),
        buy("GONE.NS", "2024-01-01", dec!(5), dec!(100)),
    ];
    let mut infy = old.clone();
    infy.prices.remove(&day("2024-06-01"));
    let shares = [("TCS.NS", old), ("INFY.NS", infy)];
    let r = run(&trades, &shares, &flat(dec!(50)), "2026-01-01");
    let names: Vec<_> = r.left_out.iter().map(|l| l.share.as_str()).collect();
    assert_eq!(names, ["GONE.NS", "TCS.NS"]);
    assert!(r.left_out[1].why.contains("2025-01-01"), "{:?}", r.left_out);
    assert_eq!(r.profit, dec!(50));
    assert_eq!(r.verdict.verdict, Verdict::TooEarly);
    assert!(r.verdict.why.starts_with("Not known"), "{}", r.verdict.why);
}

#[test]
fn unknown_and_estimated_charges_are_counted_apart() {
    let mut trades = vec![buy("TCS.NS", "2024-01-01", dec!(1), dec!(100)); 3];
    trades[0].charge = Charge::Unknown;
    trades[1].charge = Charge::Estimated(dec!(2));
    trades[2].charge = Charge::Known(dec!(3));
    let r = run(
        &trades,
        &[("TCS.NS", flat(dec!(100)))],
        &flat(dec!(50)),
        "2024-02-01",
    );
    assert_eq!((r.charges_unknown, r.charges_estimated), (1, 1));
    assert_eq!((r.charges, r.profit), (dec!(5), dec!(-5)));
    assert_eq!(r.yearly, Yearly::TooShort { days: 31 });
}

#[test]
fn a_day_on_which_the_fund_has_no_price_is_named() {
    let mut fund = flat(dec!(50));
    fund.prices.remove(&day("2024-01-01"));
    fund.prices.get_mut(&day("2023-12-31")).unwrap().close = dec!(40);
    let trades = [buy("TCS.NS", "2024-01-01", dec!(1), dec!(100))];
    let shares = [("TCS.NS", flat(dec!(100)))];
    let r = run(&trades, &shares, &fund, "2026-01-01");
    assert_eq!(r.index.unwrap().value, dec!(125));
    assert!(
        r.notes.iter().any(|n| n.contains("2024-01-01")),
        "{:?}",
        r.notes
    );

    // With nothing in the ten days before, there is no comparison.
    fund.prices.retain(|d, _| *d > day("2024-01-01"));
    let r = run(&trades, &shares, &fund, "2026-01-01");
    assert_eq!(r.index, None);
    assert!(r.months.is_empty());
    assert!(
        r.notes.iter().any(|n| n.contains("2024-01-01")),
        "{:?}",
        r.notes
    );
}

#[test]
fn what_a_fund_pays_out_is_put_back_into_it() {
    let mut fund = flat(dec!(50));
    fund.dividends.push((day("2024-06-01"), dec!(5)));
    let trades = [buy("TCS.NS", "2024-01-01", dec!(1), dec!(100))];
    let r = run(&trades, &[("TCS.NS", flat(dec!(100)))], &fund, "2026-01-01");
    assert_eq!(r.index.unwrap().value, dec!(110));
}

#[test]
fn each_whole_month_is_compared_with_the_index_on_the_same_money() {
    // The share gains 2 a day from 100 and the fund stands still; more money comes in halfway.
    let share = line(("2024-01-10", dec!(100)), ("2024-04-19", dec!(300)));
    let trades = [
        buy("TCS.NS", "2024-01-10", dec!(1), dec!(100)),
        buy("TCS.NS", "2024-02-15", dec!(1), dec!(172)),
    ];
    let r = run(&trades, &[("TCS.NS", share)], &flat(dec!(50)), "2024-04-19");
    // February and March. January began and April ends in the middle.
    assert_eq!(r.months.len(), 2, "{:?}", r.months);
    // One share from 142 to 170, then a second one for 172 on a day that ends at 172, then both to 200.
    let february = (170.0 / 142.0) * (344.0 / 342.0) * (400.0 / 344.0) - 1.0;
    assert!((r.months[0] - february).abs() < 1e-9, "{:?}", r.months);
    assert!((r.months[1] - 124.0 / 400.0).abs() < 1e-9, "{:?}", r.months);
}

#[test]
fn a_month_with_a_sale_has_the_return_of_the_money_that_was_in() {
    let fall = |sold: Decimal| {
        let trades = [
            buy("TCS.NS", "2024-01-10", dec!(10), dec!(100)),
            sell("TCS.NS", "2024-03-02", dec!(10), sold),
            // In and out within one month, with 10% more.
            buy("TCS.NS", "2024-04-05", dec!(10), dec!(100)),
            sell("TCS.NS", "2024-04-10", dec!(10), dec!(110)),
        ];
        let mut share = flat(dec!(100));
        for (on, close) in [("2024-03-02", sold), ("2024-04-10", dec!(110))] {
            let price = DayPrice {
                low: close,
                high: close,
                close,
            };
            share.prices.insert(day(on), price);
        }
        run(&trades, &[("TCS.NS", share)], &flat(dec!(50)), "2024-06-30").months
    };
    for (sold, want) in [(dec!(95), -0.05), (dec!(102), 0.02), (dec!(110), 0.1)] {
        let months = fall(sold);
        // February, March and April. Nothing was in for May and June.
        assert_eq!(months.len(), 3, "{months:?}");
        assert!((months[1] - want).abs() < 1e-9, "{months:?}");
        assert!((months[2] - 0.1).abs() < 1e-9, "{months:?}");
    }
}

#[test]
fn months_that_nobody_can_measure_stop_the_verdict() {
    let mut share = flat(dec!(100));
    let (from, to) = (day("2025-03-05"), day("2025-05-20"));
    share.prices.retain(|d, _| *d < from || *d > to);
    let trades = [buy("TCS.NS", "2023-01-05", dec!(1), dec!(100))];
    let r = run(&trades, &[("TCS.NS", share)], &flat(dec!(50)), "2026-01-01");
    assert!(r.verdict.why.starts_with("Not known"), "{}", r.verdict.why);
}

#[test]
fn a_small_bonus_issue_that_nobody_named_is_noticed_too() {
    // 21 shares for 20, and the old prices are restated.
    let share = line(("2024-01-01", dec!(952.38)), ("2026-01-01", dec!(952.38)));
    let trades = [buy("TCS.NS", "2024-01-01", dec!(10), dec!(1000))];
    let r = run(&trades, &[("TCS.NS", share)], &flat(dec!(50)), "2026-01-01");
    assert_eq!(r.left_out.len(), 1);
}

#[test]
fn a_trade_that_cannot_be_checked_and_a_sudden_fall_are_named() {
    let mut share = line(("2024-01-01", dec!(100)), ("2025-01-01", dec!(100)));
    share
        .prices
        .extend(line(("2025-01-02", dec!(50)), ("2026-01-01", dec!(50))).prices);
    share.prices.remove(&day("2024-03-01"));
    let trades = [buy("TCS.NS", "2024-03-01", dec!(1), dec!(300))];
    let r = run(
        &trades,
        &[("TCS.NS", share.clone())],
        &flat(dec!(50)),
        "2026-01-01",
    );
    for part in ["2024-03-01", "2025-01-02"] {
        assert!(
            r.notes.iter().any(|n| n.contains(part)),
            "{part}: {:?}",
            r.notes
        );
    }
    // With the split named there is nothing sudden, and before the buy it is nobody's business.
    share.splits.push(ShareSplit {
        day: day("2025-01-02"),
        ratio: Some((2, 1)),
    });
    let later = [buy("TCS.NS", "2025-02-01", dec!(1), dec!(50))];
    let r = run(&later, &[("TCS.NS", share)], &flat(dec!(50)), "2026-01-01");
    assert!(
        !r.notes.iter().any(|n| n.contains("2025-01-02")),
        "{:?}",
        r.notes
    );
}

#[test]
fn a_share_with_an_older_price_than_the_others_is_named() {
    let old = line(("2024-01-01", dec!(100)), ("2025-12-28", dec!(100)));
    let trades = [
        buy("TCS.NS", "2024-01-01", dec!(1), dec!(100)),
        buy("INFY.NS", "2024-01-01", dec!(1), dec!(100)),
    ];
    let shares = [("TCS.NS", old), ("INFY.NS", flat(dec!(100)))];
    let r = run(&trades, &shares, &flat(dec!(50)), "2026-01-01");
    let named = |n: &&String| n.contains("TCS.NS") && n.contains("2025-12-28");
    assert_eq!(r.notes.iter().filter(named).count(), 1, "{:?}", r.notes);
}

#[test]
fn a_price_from_before_the_last_market_day_is_named_also_for_the_only_share() {
    let old = line(("2024-01-01", dec!(100)), ("2025-12-28", dec!(100)));
    let trades = [buy("TCS.NS", "2024-01-01", dec!(1), dec!(100))];
    let r = run(&trades, &[("TCS.NS", old)], &flat(dec!(50)), "2026-01-01");
    let named = |n: &String| n.contains("TCS.NS") && n.contains("2025-12-28");
    assert!(r.notes.iter().any(named), "{:?}", r.notes);
}

#[test]
fn holding_the_fund_itself_is_no_different_from_the_index() {
    let fund = line(("2023-01-01", dec!(100)), ("2026-12-31", dec!(180)));
    let price = |on: &str| fund.prices[&day(on)].close;
    let trades: Vec<_> = ["2023-02-03", "2023-09-11", "2025-03-07"]
        .into_iter()
        .map(|on| buy("NIFTYBEES.NS", on, dec!(7), price(on)))
        .collect();
    let r = run(
        &trades,
        &[("NIFTYBEES.NS", fund.clone())],
        &fund,
        "2026-12-31",
    );
    assert!(r.months.len() > 40);
    assert!(r.months.iter().all(|m| m.abs() < 1e-12), "{:?}", r.months);
    assert!((r.profit - r.index.unwrap().profit).abs() < dec!(0.000001));
    assert_eq!(r.verdict.verdict, Verdict::TooEarly);
}

#[test]
fn two_wrong_days_are_dropped_and_a_crash_is_kept() {
    let mut fund = flat(dec!(129));
    for on in ["2024-12-19", "2024-12-20"] {
        fund.prices.get_mut(&day(on)).unwrap().close = dec!(13);
    }
    assert_eq!(
        drop_odd_days(&mut fund),
        [day("2024-12-19"), day("2024-12-20")]
    );
    assert_eq!(fund.prices.get(&day("2024-12-19")), None);

    let mut crashed = line(("2024-01-01", dec!(100)), ("2024-02-01", dec!(100)));
    crashed
        .prices
        .extend(line(("2024-02-02", dec!(40)), ("2024-02-03", dec!(40))).prices);
    assert!(drop_odd_days(&mut crashed).is_empty());

    // The newest day has nothing after it, and is the one that counts most.
    let mut newest = line(("2024-01-01", dec!(129)), ("2024-02-01", dec!(129)));
    newest.prices.get_mut(&day("2024-02-01")).unwrap().close = dec!(12.9);
    assert_eq!(drop_odd_days(&mut newest), [day("2024-02-01")]);

    // Three days up by 20% and three down again.
    let mut wild = flat(dec!(100));
    for (on, close) in [
        ("2024-05-02", dec!(120)),
        ("2024-05-03", dec!(144)),
        ("2024-05-04", dec!(173)),
        ("2024-05-05", dec!(144)),
        ("2024-05-06", dec!(120)),
    ] {
        wild.prices.get_mut(&day(on)).unwrap().close = close;
    }
    assert!(drop_odd_days(&mut wild).is_empty());
}

#[test]
fn no_trades_are_no_result_and_no_error() {
    let r = run(&[], &[], &flat(dec!(50)), "2026-01-01");
    assert_eq!((r.first_day, r.trades, r.profit), (None, 0, dec!(0)));
    assert_eq!(r.yearly, Yearly::NoRate);
}

#[test]
fn a_year_with_most_of_the_money_in_it_for_weeks_says_so() {
    let trades = [
        buy("TCS.NS", "2024-01-01", dec!(1), dec!(100)),
        buy("TCS.NS", "2025-12-01", dec!(99), dec!(100)),
    ];
    let r = run(
        &trades,
        &[("TCS.NS", flat(dec!(100)))],
        &flat(dec!(50)),
        "2026-01-01",
    );
    assert!(
        r.notes.iter().any(|n| n.contains("On average")),
        "{:?}",
        r.notes
    );
}

#[test]
fn a_share_that_was_left_out_before_also_stops_a_verdict() {
    let unmatched = LeftOut {
        share: "MADE UP LIMITED".into(),
        why: "no symbol".into(),
    };
    let r = measure(
        &[],
        &BTreeMap::new(),
        None,
        vec![unmatched.clone()],
        day("2026-01-01"),
    )
    .unwrap();
    assert_eq!(r.left_out, [unmatched]);
    assert_eq!(r.verdict.why, "Not known: what MADE UP LIMITED earned.");
}

fn account(
    trades: &[DatedTrade],
    shares: &[(&str, ShareHistory)],
    index: &ShareHistory,
    begun: &str,
    as_of: &str,
) -> Returns {
    let shares = shares.iter().map(|(s, h)| (id(s), h.clone())).collect();
    let (begun, as_of) = (day(begun), day(as_of));
    measure_set_aside(trades, &shares, Some(index), Vec::new(), begun, as_of).unwrap()
}

#[test]
fn a_strategy_is_judged_on_its_money_also_while_it_waits() {
    // 1,000 is bought and sold for 1,100, then 550 is bought. The index rises by a fifth meanwhile.
    let trades = [
        buy("TCS.NS", "2024-02-01", dec!(10), dec!(100)),
        sell("TCS.NS", "2024-03-01", dec!(10), dec!(110)),
        buy("TCS.NS", "2024-12-02", dec!(5), dec!(110)),
    ];
    let mut share = flat(dec!(110));
    for (on, price) in share.prices.range_mut(..day("2024-03-01")) {
        assert!(*on < day("2024-03-01"));
        *price = DayPrice {
            low: dec!(100),
            high: dec!(100),
            close: dec!(100),
        };
    }
    let index = line(("2024-01-01", dec!(50)), ("2025-01-01", dec!(60)));
    let r = account(
        &trades,
        &[("TCS.NS", share)],
        &index,
        "2024-01-01",
        "2025-01-01",
    );
    // The most that was in at one time.
    assert_eq!(r.set_aside, Some(dec!(1000)));
    assert_eq!(
        (r.first_day, r.profit),
        (Some(day("2024-01-01")), dec!(100))
    );
    close_to(&r.yearly, 1.1_f64.powf(365.0 / 366.0) - 1.0);
    let of_index = r.index.unwrap();
    assert_eq!((of_index.value, of_index.profit), (dec!(1200), dec!(200)));
    // Every month counts, also those without shares: it chose to be out.
    assert_eq!(r.months.len(), 11);
}

#[test]
fn a_strategy_that_never_bought_has_no_result() {
    let r = account(&[], &[], &flat(dec!(50)), "2024-01-01", "2025-01-01");
    assert_eq!((r.set_aside, r.trades, r.profit), (None, 0, dec!(0)));
    assert_eq!(r.index, None);
    assert_eq!(r.verdict.verdict, Verdict::TooEarly);
}

#[test]
fn the_last_month_is_told_apart_from_the_whole_time() {
    let trades = [
        buy("TCS.NS", "2024-01-10", dec!(10), dec!(100)),
        buy("TCS.NS", "2024-03-15", dec!(10), dec!(100)),
    ];
    let mut share = flat(dec!(100));
    for price in share.prices.range_mut(day("2024-03-20")..).map(|p| p.1) {
        price.close = dec!(105);
    }
    let fund = line(("2024-01-01", dec!(50)), ("2024-12-31", dec!(50)));
    let r = run(&trades, &[("TCS.NS", share.clone())], &fund, "2024-03-31");
    let month = r.month.unwrap();
    assert_eq!(
        (month.from, month.to),
        (day("2024-03-01"), day("2024-03-31"))
    );
    assert_eq!(month.profit, dec!(100));
    assert!((month.change - 0.05).abs() < 1e-9, "{month:?}");
    assert_eq!(month.index, Some(0.0));
    // A month without shares has no result.
    let r = run(
        &trades[..1],
        &[("TCS.NS", share.clone())],
        &fund,
        "2023-12-31",
    );
    assert_eq!(r.month, None);
    // For a strategy it is a change of all its money.
    let r = account(
        &trades,
        &[("TCS.NS", share)],
        &fund,
        "2024-01-01",
        "2024-03-31",
    );
    assert_eq!(r.set_aside, Some(dec!(2000)));
    let month = r.month.unwrap();
    assert_eq!(month.profit, dec!(100));
    assert!((month.change - 0.05).abs() < 1e-9, "{month:?}");
}

#[test]
fn a_strategy_without_an_index_is_still_measured() {
    let trades = [buy("VOD.L", "2024-02-01", dec!(10), dec!(100))];
    let shares = [(id("VOD.L"), flat(dec!(100)))].into();
    let (begun, as_of) = (day("2024-01-01"), day("2024-12-31"));
    let r = measure_set_aside(&trades, &shares, None, Vec::new(), begun, as_of).unwrap();
    assert_eq!((r.value, r.index.is_none()), (dec!(1000), true));
    assert_eq!(r.month.unwrap().index, None);
}

#[test]
fn money_that_goes_round_in_one_day_is_set_aside_once() {
    // Ten round trips on one day, and then a change from one share to another at the same open.
    let mut trades = Vec::new();
    for _ in 0..10 {
        trades.push(buy("TCS.NS", "2024-02-01", dec!(10), dec!(100)));
        trades.push(sell("TCS.NS", "2024-02-01", dec!(10), dec!(100)));
    }
    trades.push(buy("TCS.NS", "2024-02-02", dec!(10), dec!(100)));
    trades.push(sell("TCS.NS", "2024-02-05", dec!(10), dec!(100)));
    trades.push(buy("INFY.NS", "2024-02-05", dec!(10), dec!(100)));
    let shares = [("TCS.NS", flat(dec!(100))), ("INFY.NS", flat(dec!(100)))];
    let r = account(
        &trades,
        &shares,
        &flat(dec!(50)),
        "2024-01-01",
        "2024-12-31",
    );
    assert_eq!(r.set_aside, Some(dec!(1000)));
    assert_eq!((r.value, r.profit), (dec!(1000), dec!(0)));
}

fn period(
    trades: &[DatedTrade],
    shares: &[(&str, ShareHistory)],
    fund: &ShareHistory,
    from: &str,
    as_of: &str,
) -> Returns {
    let shares = shares.iter().map(|(s, h)| (id(s), h.clone())).collect();
    measure_period(
        trades,
        &shares,
        Some(fund),
        Vec::new(),
        day(from),
        day(as_of),
    )
    .unwrap()
}

#[test]
fn consecutive_periods_fit_together_and_profits_add_up() {
    // Hand-worked example:
    // 2025-01-01: Buy 10 TCS @ 100, charge 10 -> paid 1,010.
    // 2025-06-01: Dividend 5/share -> 50.
    // 2026-03-31: Close 130 -> end value of period 1 = 10 * 130 = 1,300.
    //   Period 1 profit = 1,300 + 0 + 50 - 1,010 = 340.
    // 2026-04-01..=2026-12-31 (period 2, start close = 2026-03-31 = 130):
    //   Opening = 10 * 130 = 1,300.
    //   2026-05-01: Dividend 4/share -> 40.
    //   2026-06-01: Buy 5 TCS @ 140, charge 20 -> paid 720.
    //   2026-09-01: Sell 3 TCS @ 160, charge 15 -> got 465.
    //   2026-12-31: Close 150 -> end value = 12 * 150 = 1,800.
    //   Period 2 paid_in = 1,300 + 720 = 2,020; charges = 20 + 15 = 35; trades = 2.
    //   Period 2 profit = 1,800 + 465 + 40 - 2,020 = 285.
    // Whole period:
    //   paid_in = 1,010 + 720 = 1,730; taken_out = 465; dividends = 50 + 40 = 90; charges = 45.
    //   profit = 1,800 + 465 + 90 - 1,730 = 625 = 340 + 285.
    // Period 2 gain on money put in = 285 / 2,020 * 100 = 14.1089... -> 14.1%.
    let mut buy1 = buy("TCS.NS", "2025-01-01", dec!(10), dec!(100));
    buy1.charge = Charge::Known(dec!(10));
    let mut buy2 = buy("TCS.NS", "2026-06-01", dec!(5), dec!(140));
    buy2.charge = Charge::Known(dec!(20));
    let mut sell1 = sell("TCS.NS", "2026-09-01", dec!(3), dec!(160));
    sell1.charge = Charge::Known(dec!(15));
    let trades = [buy1, buy2, sell1];

    let mut share = flat(dec!(100));
    for (on, close) in [
        ("2026-03-31", dec!(130)),
        ("2026-06-01", dec!(140)),
        ("2026-09-01", dec!(160)),
        ("2026-12-31", dec!(150)),
    ] {
        share.prices.insert(
            day(on),
            DayPrice {
                low: close,
                high: close,
                close,
            },
        );
    }
    share.dividends.push((day("2025-06-01"), dec!(5)));
    share.dividends.push((day("2026-05-01"), dec!(4)));

    let mut fund = flat(dec!(50));
    for (on, close) in [
        ("2026-03-31", dec!(50)),
        ("2026-05-01", dec!(50)),
        ("2026-06-01", dec!(50)),
        ("2026-09-01", dec!(50)),
        ("2026-12-31", dec!(60)),
    ] {
        fund.prices.insert(
            day(on),
            DayPrice {
                low: close,
                high: close,
                close,
            },
        );
    }

    let p1 = run(&trades, &[("TCS.NS", share.clone())], &fund, "2026-03-31");
    let p2 = period(
        &trades,
        &[("TCS.NS", share.clone())],
        &fund,
        "2026-04-01",
        "2026-12-31",
    );
    let whole = run(&trades, &[("TCS.NS", share)], &fund, "2026-12-31");

    assert_eq!(p1.value, dec!(1300));
    assert_eq!(p2.opening_value, Some(p1.value));
    assert_eq!(p2.first_day, Some(day("2026-04-01")));
    assert_eq!(p2.period_from, Some(day("2026-04-01")));
    assert_eq!(
        (p2.paid_in, p2.taken_out, p2.dividends, p2.value, p2.profit),
        (dec!(2020), dec!(465), dec!(40), dec!(1800), dec!(285))
    );
    assert_eq!((p2.trades, p2.charges), (2, dec!(35)));
    assert_eq!(p1.profit + p2.profit, whole.profit);
    assert_eq!(p1.dividends + p2.dividends, whole.dividends);
    assert_eq!(p1.charges + p2.charges, whole.charges);
    assert_eq!(p1.trades + p2.trades, whole.trades);
    assert_eq!(p2.yearly, Yearly::TooShort { days: 275 });
    assert_eq!(p2.months.len(), 9);
    assert_eq!(p2.verdict.verdict, Verdict::TooEarly);
    assert_eq!(p2.gain_percent(), Some(dec!(14.1)));

    // Index fund gets 1,300 at 50 (26 units), -40 at 50 (-0.8 units), +720 at 50 (+14.4 units),
    // -465 at 50 (-9.3 units) = 30.3 units. At 60 -> 1,818.
    // Index profit = 1,818 + 40 + 465 - 1,300 - 720 = 303.
    // Index gain on money put in = 303 / 2,020 * 100 = 15.0%.
    let index = p2.index.as_ref().unwrap();
    assert_eq!((index.value, index.profit), (dec!(1818), dec!(303)));
    assert_eq!(index.yearly, Yearly::TooShort { days: 275 });
    assert_eq!(p2.index_gain_percent(), Some(dec!(15.0)));
}

#[test]
fn holding_the_fund_across_from_matches_the_index_even_with_a_day_one_jump() {
    // 2026-03-31 close = 50; jumps to 55 on 2026-04-01; ends at 65 on 2027-03-31 (365 days).
    // Bought 10 units on 2025-01-01 at 40.
    // Period 2026-04-01..=2027-03-31 starts at 2026-03-31 close = 50 -> opening = 500.
    // End = 10 * 65 = 650. Profit = 150. Yearly = 150 / 500 = 30.0%.
    let mut fund = line(("2025-01-01", dec!(40)), ("2026-03-31", dec!(50)));
    fund.prices
        .extend(line(("2026-04-01", dec!(55)), ("2027-03-31", dec!(65))).prices);
    let trades = [buy("NIFTYBEES.NS", "2025-01-01", dec!(10), dec!(40))];
    let r = period(
        &trades,
        &[("NIFTYBEES.NS", fund.clone())],
        &fund,
        "2026-04-01",
        "2027-03-31",
    );
    assert_eq!(r.opening_value, Some(dec!(500)));
    assert_eq!(r.value, dec!(650));
    assert_eq!(r.profit, dec!(150));
    assert_eq!(r.gain_percent(), Some(dec!(30.0)));
    close_to(&r.yearly, 0.3);
    let index = r.index.unwrap();
    assert_eq!((index.value, index.profit), (dec!(650), dec!(150)));
    close_to(&index.yearly, 0.3);
    assert_eq!(r.months.len(), 12);
    assert!(r.months.iter().all(|m| m.abs() < 1e-12), "{:?}", r.months);
}

#[test]
fn dividends_on_day_before_first_day_and_last_day_land_in_one_period_each() {
    // 10 shares held throughout at flat 100, bought 2025-01-01 at 100 (paid 1,000).
    // Div on 2026-03-31 (day before from): 2/share = 20 -> period 1 only.
    // Div on 2026-04-01 (from): 3/share = 30 -> period 2 only.
    // Div on 2026-12-31 (as_of): 5/share = 50 -> period 2 only.
    // Div on 2027-01-01 (after as_of): 7/share = 70 -> neither period 1 nor 2.
    // Period 1 profit = 1,000 + 20 - 1,000 = 20.
    // Period 2 opening = 1,000; dividends = 30 + 50 = 80; profit = 1,000 + 80 - 1,000 = 80.
    // Whole profit = 20 + 80 = 100.
    let mut share = line(("2025-01-01", dec!(100)), ("2027-01-10", dec!(100)));
    for (on, amt) in [
        ("2026-03-31", dec!(2)),
        ("2026-04-01", dec!(3)),
        ("2026-12-31", dec!(5)),
        ("2027-01-01", dec!(7)),
    ] {
        share.dividends.push((day(on), amt));
    }
    let trades = [buy("TCS.NS", "2025-01-01", dec!(10), dec!(100))];
    let fund = line(("2025-01-01", dec!(50)), ("2027-01-10", dec!(50)));

    let p1 = run(&trades, &[("TCS.NS", share.clone())], &fund, "2026-03-31");
    let p2 = period(
        &trades,
        &[("TCS.NS", share.clone())],
        &fund,
        "2026-04-01",
        "2026-12-31",
    );
    let whole = run(&trades, &[("TCS.NS", share)], &fund, "2026-12-31");

    assert_eq!((p1.dividends, p1.profit), (dec!(20), dec!(20)));
    assert_eq!((p2.dividends, p2.profit), (dec!(80), dec!(80)));
    let days: Vec<_> = p2.received.iter().map(|d| (d.ex_day, d.cash)).collect();
    assert_eq!(
        days,
        [(day("2026-04-01"), dec!(30)), (day("2026-12-31"), dec!(50))]
    );
    assert_eq!(p1.value, p2.opening_value.unwrap());
    assert_eq!(p1.profit + p2.profit, whole.profit);
}

#[test]
fn bonus_issue_on_day_before_first_day_and_last_day_chains_cleanly() {
    // Buy 10 shares on 2025-01-01 at 100 (paid 1,000). Price in today's shares is flat 75.
    // Case A: 4:3 bonus on 2026-03-31 (day before from).
    //   Period 1 pays 1/3 * 75 = 25 out; holds 13 shares worth 13 * 75 = 975; profit = 0.
    //   Period 2 opens at 13 * 75 = 975, taken_out = 0, ends at 13 * 90 = 1,170; profit = 195.
    // Case B: 4:3 bonus on 2026-04-01 (from).
    //   Period 1 holds 40/3 shares worth 40/3 * 75 = 1,000; taken_out = 0; profit = 0.
    //   Period 2 opens at 40/3 * 75 = 1,000; pays 1/3 * 75 = 25 out; ends at 13 * 90 = 1,170; profit = 195.
    // Case C: 4:3 bonus on 2026-12-31 (as_of).
    //   Period 2 opens at 40/3 * 75 = 1,000; pays 1/3 * 90 = 30 out; ends at 13 * 90 = 1,170; profit = 200.
    //   Period 3 (2027-01-01..=2027-01-10 at 90) opens at 1,170 = period 2 end value.
    let fund = line(("2025-01-01", dec!(50)), ("2027-01-10", dec!(50)));
    let trades = [buy("TCS.NS", "2025-01-01", dec!(10), dec!(100))];
    for (bonus_day, want_p1_out, want_p2_out, want_p2_profit) in [
        ("2026-03-31", dec!(25), dec!(0), dec!(195)),
        ("2026-04-01", dec!(0), dec!(25), dec!(195)),
        ("2026-12-31", dec!(0), dec!(30), dec!(200)),
    ] {
        let mut share = line(("2025-01-01", dec!(75)), ("2027-01-10", dec!(75)));
        for d in (0..=10).map(|n| day("2026-12-31") + Days::new(n)) {
            share.prices.insert(
                d,
                DayPrice {
                    low: dec!(90),
                    high: dec!(90),
                    close: dec!(90),
                },
            );
        }
        share.splits.push(ShareSplit {
            day: day(bonus_day),
            ratio: Some((4, 3)),
        });

        let p1 = run(&trades, &[("TCS.NS", share.clone())], &fund, "2026-03-31");
        let p2 = period(
            &trades,
            &[("TCS.NS", share.clone())],
            &fund,
            "2026-04-01",
            "2026-12-31",
        );
        let whole = run(&trades, &[("TCS.NS", share.clone())], &fund, "2026-12-31");

        assert_eq!(p1.taken_out.round_dp(6), want_p1_out, "{bonus_day}");
        assert_eq!(p2.taken_out.round_dp(6), want_p2_out, "{bonus_day}");
        assert_eq!(p2.opening_value, Some(p1.value), "{bonus_day}");
        assert_eq!(p2.profit.round_dp(6), want_p2_profit, "{bonus_day}");
        assert_eq!(p1.profit + p2.profit, whole.profit, "{bonus_day}");
        assert_eq!(p2.shares[0].qty, dec!(13), "{bonus_day}");

        let p3 = period(
            &trades,
            &[("TCS.NS", share)],
            &fund,
            "2027-01-01",
            "2027-01-10",
        );
        assert_eq!(p3.opening_value, Some(p2.value), "{bonus_day}");
        assert_eq!(p3.profit, dec!(0), "{bonus_day}");
    }
}

#[test]
fn first_day_on_a_weekend_uses_previous_trading_close_without_false_warning() {
    // 2026-04-03 (Fri) was Good Friday; last trading day before Mon 2026-04-06 (and Sun 2026-04-05)
    // is Thu 2026-04-02. Both share and fund lack bars for Fri, Sat, Sun.
    // 10 shares bought 2025-01-01 at 120. Thu 2026-04-02 close = 120; 2026-04-30 close = 132.
    // Opening = 10 * 120 = 1,200; end = 10 * 132 = 1,320; profit = 120.
    let mut share = flat(dec!(120));
    let mut fund = flat(dec!(50));
    for closed in ["2026-04-03", "2026-04-04", "2026-04-05"] {
        share.prices.remove(&day(closed));
        fund.prices.remove(&day(closed));
    }
    share.prices.insert(
        day("2026-04-30"),
        DayPrice {
            low: dec!(132),
            high: dec!(132),
            close: dec!(132),
        },
    );
    let trades = [buy("TCS.NS", "2025-01-01", dec!(10), dec!(120))];
    let r = period(
        &trades,
        &[("TCS.NS", share)],
        &fund,
        "2026-04-06",
        "2026-04-30",
    );
    assert_eq!(r.opening_value, Some(dec!(1200)));
    assert_eq!(r.value, dec!(1320));
    assert_eq!(r.profit, dec!(120));
    assert!(
        !r.notes.iter().any(|n| n.contains("no price for")),
        "{:?}",
        r.notes
    );
}

#[test]
fn first_day_before_first_trade_starts_on_the_first_trade() {
    let trades = [buy("TCS.NS", "2026-06-01", dec!(10), dec!(100))];
    let mut share = flat(dec!(100));
    share.prices.insert(
        day("2026-12-31"),
        DayPrice {
            low: dec!(120),
            high: dec!(120),
            close: dec!(120),
        },
    );
    let r = period(
        &trades,
        &[("TCS.NS", share)],
        &flat(dec!(50)),
        "2026-01-01",
        "2026-12-31",
    );
    assert_eq!(r.opening_value, Some(dec!(0)));
    assert_eq!(r.first_day, Some(day("2026-06-01")));
    assert_eq!(
        (r.paid_in, r.value, r.profit),
        (dec!(1000), dec!(1200), dec!(200))
    );
    assert!(
        r.notes
            .iter()
            .any(|n| n.contains("2026-01-01") && n.contains("2026-06-01")),
        "{:?}",
        r.notes
    );
}

#[test]
fn shares_sold_before_first_day_do_not_appear_and_after_last_sale_is_empty() {
    let trades = [
        buy("SOLD.NS", "2024-01-01", dec!(10), dec!(100)),
        sell("SOLD.NS", "2025-06-01", dec!(10), dec!(120)),
        buy("TCS.NS", "2025-01-01", dec!(5), dec!(100)),
    ];
    let old_only = line(("2024-01-01", dec!(100)), ("2025-06-01", dec!(120)));
    let shares = [("SOLD.NS", old_only.clone()), ("TCS.NS", flat(dec!(100)))];
    let r = period(
        &trades,
        &shares,
        &flat(dec!(50)),
        "2026-04-01",
        "2026-12-31",
    );
    assert!(r.left_out.is_empty(), "{:?}", r.left_out);
    assert_eq!(r.shares.len(), 1);
    assert_eq!(plain_name(&r.shares[0].instrument), "TCS.NS");
    assert_eq!(r.trades, 0);
    assert_eq!(r.opening_value, Some(dec!(500)));

    // First day after the last sale of everything.
    let sold_only = &trades[..2];
    let empty = period(
        sold_only,
        &[("SOLD.NS", old_only)],
        &flat(dec!(50)),
        "2026-04-01",
        "2026-12-31",
    );
    assert!(empty.shares.is_empty());
    assert!(empty.left_out.is_empty());
    assert_eq!(
        (empty.first_day, &empty.index, empty.profit),
        (None, &None, dec!(0))
    );
    assert_eq!(empty.gain_percent(), None);
    assert_eq!(empty.yearly, Yearly::NoRate);
    assert!(
        empty
            .notes
            .iter()
            .any(|n| n.contains("2026-04-01") && n.contains("2026-12-31")),
        "{:?}",
        empty.notes
    );
}

#[test]
fn missing_price_before_first_day_leaves_share_out_and_names_it() {
    // GAP.NS has no prices in 2026-03-18..=2026-04-05 (more than 10 days before 2026-03-31).
    let mut gap = flat(dec!(100));
    gap.prices
        .retain(|d, _| *d < day("2026-03-18") || *d > day("2026-04-05"));
    let trades = [
        buy("GAP.NS", "2025-01-01", dec!(10), dec!(100)),
        buy("TCS.NS", "2025-01-01", dec!(5), dec!(100)),
    ];
    let shares = [("GAP.NS", gap.clone()), ("TCS.NS", flat(dec!(100)))];
    let r = period(
        &trades,
        &shares,
        &flat(dec!(50)),
        "2026-04-01",
        "2026-12-31",
    );
    assert_eq!(r.left_out.len(), 1);
    assert_eq!(r.left_out[0].share, "GAP.NS");
    assert!(r.left_out[0].why.contains("2026-03-17"), "{:?}", r.left_out);
    assert_eq!(r.opening_value, Some(dec!(500)));
    assert_eq!(r.verdict.verdict, Verdict::TooEarly);
    assert!(r.verdict.why.starts_with("Not known"), "{}", r.verdict.why);

    // When it is the only share, the result is unknown (not zero).
    let only = period(
        &trades[..1],
        &[("GAP.NS", gap)],
        &flat(dec!(50)),
        "2026-04-01",
        "2026-12-31",
    );
    assert!(only.is_unknown());
    assert_eq!(only.gain_percent(), None);
}

#[test]
fn older_opening_price_and_fund_missing_before_first_day_are_noted() {
    let mut old = flat(dec!(100));
    for d in ["2026-03-29", "2026-03-30", "2026-03-31"] {
        old.prices.remove(&day(d));
    }
    let mut fund = flat(dec!(50));
    fund.prices.remove(&day("2026-03-31"));
    let trades = [
        buy("OLD.NS", "2025-01-01", dec!(1), dec!(100)),
        buy("TCS.NS", "2025-01-01", dec!(1), dec!(100)),
    ];
    let shares = [("OLD.NS", old), ("TCS.NS", flat(dec!(100)))];
    let r = period(&trades, &shares, &fund, "2026-04-01", "2026-12-31");
    assert!(
        r.notes
            .iter()
            .any(|n| n.contains("OLD.NS") && n.contains("2026-03-28")),
        "{:?}",
        r.notes
    );
    assert!(
        r.notes.iter().any(|n| n.contains("2026-03-31")),
        "{:?}",
        r.notes
    );
}

#[test]
fn measure_period_rejects_from_after_as_of() {
    let err = measure_period(
        &[],
        &BTreeMap::new(),
        None,
        Vec::new(),
        day("2026-12-31"),
        day("2026-04-01"),
    )
    .unwrap_err();
    assert!(err.to_string().contains("2026-12-31"), "{err}");
}

#[test]
fn without_from_new_period_fields_are_none() {
    let trades = [buy("TCS.NS", "2025-01-01", dec!(1), dec!(100))];
    let r = run(
        &trades,
        &[("TCS.NS", flat(dec!(100)))],
        &flat(dec!(50)),
        "2026-01-01",
    );
    assert_eq!(r.period_from, None);
    assert_eq!(r.opening_value, None);
    assert_eq!(r.opening_priced_on, None);
}

#[test]
fn split_on_day_before_first_day_and_last_day_chains_cleanly() {
    // Buy 10 shares on 2025-01-01 at 100 (paid 1,000). 2:1 split restates old close to 50.
    // Close rises to 60 on 2026-12-31.
    // Period 1 (..=2026-03-31): value = 20 * 50 = 1,000; profit = 0.
    // Period 2 (2026-04-01..=2026-12-31): opening = 1,000; end = 20 * 60 = 1,200; profit = 200.
    // Whole: profit = 200. Period 3 (2027-01-01..=2027-01-10): opening = 1,200; profit = 0.
    // Quantity shown at end of period 1 is 20 when split is on 2026-03-31, and 10 when split is later.
    let fund = line(("2025-01-01", dec!(50)), ("2027-01-10", dec!(50)));
    let trades = [buy("TCS.NS", "2025-01-01", dec!(10), dec!(100))];
    for (split_day, want_p1_qty) in [
        ("2026-03-31", dec!(20)),
        ("2026-04-01", dec!(10)),
        ("2026-12-31", dec!(10)),
    ] {
        let mut share = line(("2025-01-01", dec!(50)), ("2027-01-10", dec!(50)));
        for d in (0..=10).map(|n| day("2026-12-31") + Days::new(n)) {
            share.prices.insert(
                d,
                DayPrice {
                    low: dec!(60),
                    high: dec!(60),
                    close: dec!(60),
                },
            );
        }
        share.splits.push(ShareSplit {
            day: day(split_day),
            ratio: Some((2, 1)),
        });

        let p1 = run(&trades, &[("TCS.NS", share.clone())], &fund, "2026-03-31");
        let p2 = period(
            &trades,
            &[("TCS.NS", share.clone())],
            &fund,
            "2026-04-01",
            "2026-12-31",
        );
        let p3 = period(
            &trades,
            &[("TCS.NS", share.clone())],
            &fund,
            "2027-01-01",
            "2027-01-10",
        );
        let whole = run(&trades, &[("TCS.NS", share)], &fund, "2026-12-31");

        assert_eq!(p1.shares[0].qty, want_p1_qty, "{split_day}");
        assert_eq!(p1.value, dec!(1000), "{split_day}");
        assert_eq!(p2.opening_value, Some(p1.value), "{split_day}");
        assert_eq!(p2.shares[0].qty, dec!(20), "{split_day}");
        assert_eq!(
            (p2.value, p2.profit),
            (dec!(1200), dec!(200)),
            "{split_day}"
        );
        assert_eq!(p1.profit + p2.profit, whole.profit, "{split_day}");
        assert_eq!(p3.opening_value, Some(p2.value), "{split_day}");
        assert_eq!(p3.profit, dec!(0), "{split_day}");
    }
}

#[test]
fn negative_and_tiny_negative_gain_percent_format_without_minus_zero() {
    // Tiny loss: buy 100 @ 100 with charge 1 -> paid 10,001; end = 10,000; profit = -1.
    // -1 / 10,001 * 100 = -0.009999... -> rounds to 0.0 (positive zero, never -0.0).
    let mut tiny = buy("TCS.NS", "2026-04-01", dec!(100), dec!(100));
    tiny.charge = Charge::Known(dec!(1));
    let r = period(
        &[tiny],
        &[("TCS.NS", flat(dec!(100)))],
        &flat(dec!(50)),
        "2026-04-01",
        "2026-06-01",
    );
    assert_eq!(r.profit, dec!(-1));
    let pct = r.gain_percent().unwrap();
    assert_eq!(pct, dec!(0));
    assert!(!pct.is_sign_negative(), "{pct}");

    // Larger loss: buy 10 @ 100 (1,000), ends at 859 -> profit = -141 -> -14.1%.
    let mut share = flat(dec!(100));
    share.prices.insert(
        day("2026-06-01"),
        DayPrice {
            low: dec!(85.9),
            high: dec!(85.9),
            close: dec!(85.9),
        },
    );
    let loss = period(
        &[buy("TCS.NS", "2025-01-01", dec!(10), dec!(100))],
        &[("TCS.NS", share)],
        &flat(dec!(50)),
        "2026-04-01",
        "2026-06-01",
    );
    assert_eq!(loss.profit, dec!(-141));
    assert_eq!(loss.gain_percent(), Some(dec!(-14.1)));
}

#[test]
fn left_out_holding_prevents_claiming_nothing_was_held_on_from() {
    let mut gap = flat(dec!(100));
    gap.prices.retain(|d, _| *d < day("2026-03-18"));
    let trades = [
        buy("GAP.NS", "2025-01-01", dec!(10), dec!(100)),
        buy("TCS.NS", "2026-06-01", dec!(5), dec!(100)),
    ];
    let r = period(
        &trades,
        &[("GAP.NS", gap), ("TCS.NS", flat(dec!(100)))],
        &flat(dec!(50)),
        "2026-04-01",
        "2026-12-31",
    );
    assert_eq!(r.left_out.len(), 1);
    assert_eq!(r.left_out[0].share, "GAP.NS");
    assert!(
        !r.notes.iter().any(|n| n.contains("No shares were held on")),
        "{:?}",
        r.notes
    );
}

#[test]
fn charges_on_day_before_first_day_and_on_first_and_last_day_land_in_one_period_each() {
    // 2026-03-31 (day before from): buy 10 @ 100, charge 10 -> period 1 only (paid 1,010, profit -10).
    // 2026-04-01 (from): buy 5 @ 100, charge 5 -> period 2 (paid 505, charge 5).
    // 2026-12-31 (as_of): sell 3 @ 100, charge 3 -> period 2 (got 297, charge 3).
    // Period 2: opening = 1,000; paid_in = 1,505; taken_out = 297; end = 12 * 100 = 1,200;
    //   profit = 1,200 + 297 - 1,505 = -8; charges = 8; trades = 2.
    // Whole: paid_in = 1,515; taken_out = 297; end = 1,200; profit = -18 = -10 + -8; charges = 18.
    let mut b0 = buy("TCS.NS", "2026-03-31", dec!(10), dec!(100));
    b0.charge = Charge::Known(dec!(10));
    let mut b1 = buy("TCS.NS", "2026-04-01", dec!(5), dec!(100));
    b1.charge = Charge::Known(dec!(5));
    let mut s1 = sell("TCS.NS", "2026-12-31", dec!(3), dec!(100));
    s1.charge = Charge::Known(dec!(3));
    let trades = [b0, b1, s1];
    let share = flat(dec!(100));
    let fund = flat(dec!(50));

    let p1 = run(&trades, &[("TCS.NS", share.clone())], &fund, "2026-03-31");
    let p2 = period(
        &trades,
        &[("TCS.NS", share.clone())],
        &fund,
        "2026-04-01",
        "2026-12-31",
    );
    let whole = run(&trades, &[("TCS.NS", share)], &fund, "2026-12-31");

    assert_eq!((p1.charges, p1.trades, p1.profit), (dec!(10), 1, dec!(-10)));
    assert_eq!((p2.charges, p2.trades, p2.profit), (dec!(8), 2, dec!(-8)));
    assert_eq!(p2.opening_value, Some(p1.value));
    assert_eq!(p1.charges + p2.charges, whole.charges);
    assert_eq!(p1.trades + p2.trades, whole.trades);
    assert_eq!(p1.profit + p2.profit, whole.profit);
}

#[test]
fn share_without_prices_sold_before_from_is_left_out_silently() {
    // GONE.NS (absent from histories) and EMPTY.NS (empty price map) were bought and sold completely in 2022-2023.
    // TCS.NS (5 @ 100 = 500) is held across 2026-04-01..=2026-12-31.
    let trades = [
        buy("GONE.NS", "2022-01-01", dec!(10), dec!(100)),
        sell("GONE.NS", "2023-06-01", dec!(10), dec!(120)),
        buy("EMPTY.NS", "2022-01-01", dec!(4), dec!(50)),
        sell("EMPTY.NS", "2023-06-01", dec!(4), dec!(60)),
        buy("TCS.NS", "2025-01-01", dec!(5), dec!(100)),
    ];
    let shares = [
        ("EMPTY.NS", ShareHistory::default()),
        ("TCS.NS", flat(dec!(100))),
    ];
    let r = period(
        &trades,
        &shares,
        &flat(dec!(50)),
        "2026-04-01",
        "2026-12-31",
    );
    assert!(r.left_out.is_empty(), "{:?}", r.left_out);
    assert_eq!(r.shares.len(), 1);
    assert_eq!(plain_name(&r.shares[0].instrument), "TCS.NS");
    assert_eq!(r.opening_value, Some(dec!(500)));
    assert!(!r.verdict.why.starts_with("Not known"), "{}", r.verdict.why);

    // Without --from, both shares without prices are still named.
    let whole = run(&trades, &shares, &flat(dec!(50)), "2026-12-31");
    let names: Vec<_> = whole.left_out.iter().map(|l| l.share.as_str()).collect();
    assert_eq!(names, ["EMPTY.NS", "GONE.NS"]);
}

#[test]
fn uncertain_share_sold_before_from_is_still_named() {
    let mut unclear = flat(dec!(100));
    unclear.splits.push(ShareSplit {
        day: day("2022-06-01"),
        ratio: None,
    });
    let trades = [
        buy("SPLIT.NS", "2022-01-01", dec!(10), dec!(100)),
        sell("SPLIT.NS", "2023-06-01", dec!(10), dec!(100)),
        buy("SHORT.NS", "2022-01-01", dec!(5), dec!(100)),
        sell("SHORT.NS", "2022-06-01", dec!(8), dec!(100)),
        buy("SHORTBACK.NS", "2022-01-01", dec!(5), dec!(100)),
        sell("SHORTBACK.NS", "2022-06-01", dec!(8), dec!(100)),
        buy("SHORTBACK.NS", "2022-07-01", dec!(3), dec!(100)),
        buy("HELD.NS", "2022-01-01", dec!(10), dec!(100)),
        sell("HELD.NS", "2023-06-01", dec!(5), dec!(100)),
        buy("INPERIOD.NS", "2026-05-01", dec!(10), dec!(100)),
        sell("INPERIOD.NS", "2026-06-01", dec!(10), dec!(100)),
        buy("MISFIT.NS", "2022-01-01", dec!(10), dec!(100)),
        sell("MISFIT.NS", "2023-06-01", dec!(10), dec!(100)),
        buy("TCS.NS", "2025-01-01", dec!(5), dec!(100)),
    ];
    let shares = [
        ("SPLIT.NS", unclear),
        ("MISFIT.NS", flat(dec!(50))),
        ("TCS.NS", flat(dec!(100))),
    ];
    let r = period(
        &trades,
        &shares,
        &flat(dec!(50)),
        "2026-04-01",
        "2026-12-31",
    );
    let names: Vec<_> = r.left_out.iter().map(|l| l.share.as_str()).collect();
    assert_eq!(
        names,
        [
            "HELD.NS",
            "INPERIOD.NS",
            "MISFIT.NS",
            "SHORT.NS",
            "SHORTBACK.NS",
            "SPLIT.NS",
        ]
    );
    assert!(r.verdict.why.starts_with("Not known"), "{}", r.verdict.why);
}

/// Nothing was in when the fund had no price, so nobody needs to know it.
#[test]
fn a_month_that_begins_with_nothing_needs_no_older_price_of_the_fund() {
    let mut fund = flat(dec!(50));
    let gap = day("2024-06-04")..day("2024-06-16");
    fund.prices.retain(|d, _| !gap.contains(d));
    let trades = [
        buy("TCS.NS", "2024-05-01", dec!(10), dec!(100)),
        sell("TCS.NS", "2024-05-15", dec!(10), dec!(100)),
        buy("TCS.NS", "2024-06-16", dec!(10), dec!(100)),
    ];
    let shares = [("TCS.NS", flat(dec!(100)))];
    let r = run(&trades, &shares, &fund, "2024-06-30");
    assert_eq!(r.months.len(), 1, "{:?}", r.notes);
    assert!(r.months[0].abs() < 1e-12, "{:?}", r.months);
}

fn daily(
    trades: &[DatedTrade],
    shares: &[(&str, ShareHistory)],
    fund: Option<&ShareHistory>,
    as_of: &str,
) -> (Returns, Vec<DayValue>) {
    let (returns, daily) = daily_from(trades, shares, fund, None, as_of);
    (returns, daily.days)
}

fn daily_from(
    trades: &[DatedTrade],
    shares: &[(&str, ShareHistory)],
    fund: Option<&ShareHistory>,
    from: Option<&str>,
    as_of: &str,
) -> (Returns, Daily) {
    let shares: BTreeMap<_, _> = shares.iter().map(|(s, h)| (id(s), h.clone())).collect();
    let plain = match from {
        Some(from) => measure_period(trades, &shares, fund, Vec::new(), day(from), day(as_of)),
        None => measure(trades, &shares, fund, Vec::new(), day(as_of)),
    }
    .unwrap();
    let from = from.map(day);
    let (returns, daily) =
        measure_daily(trades, &shares, fund, Vec::new(), from, day(as_of)).unwrap();
    assert_eq!(returns, plain, "the days change no other number");
    (returns, daily)
}

#[test]
fn the_last_day_has_the_numbers_of_the_report() {
    let mut share = line(("2025-01-01", dec!(99)), ("2026-01-01", dec!(120)));
    share.dividends = vec![(day("2025-06-02"), dec!(3))];
    share.splits = vec![ShareSplit {
        day: day("2025-05-01"),
        ratio: Some((2, 1)),
    }];
    let mut fund = line(("2025-01-01", dec!(50)), ("2026-01-01", dec!(55)));
    fund.dividends = vec![(day("2025-07-01"), dec!(1))];
    let trades = [
        buy("TCS.NS", "2025-01-01", dec!(5), dec!(198)),
        buy("TCS.NS", "2025-08-01", dec!(7), dec!(111)),
        sell("TCS.NS", "2025-10-01", dec!(4), dec!(114)),
    ];
    let (r, days) = daily(&trades, &[("TCS.NS", share)], Some(&fund), "2026-01-01");
    assert_eq!(days.len(), 366);
    assert_eq!(days[0].day, day("2025-01-01"));
    let last = days.last().unwrap();
    assert_eq!((last.day, last.value), (day("2026-01-01"), r.value));
    assert_eq!(last.index, r.index.map(|i| i.value));
}

/// Money put in is no gain, and money taken out is no fall.
#[test]
fn the_growth_of_a_day_counts_no_money_that_moved() {
    // The price stands still, rises by half, and stands still again.
    let mut share = flat(dec!(100));
    for (on, price) in &mut share.prices {
        if *on >= day("2025-03-01") {
            (price.low, price.high, price.close) = (dec!(150), dec!(150), dec!(150));
        }
    }
    let trades = [
        buy("TCS.NS", "2025-01-01", dec!(10), dec!(100)),
        buy("TCS.NS", "2025-02-01", dec!(90), dec!(100)),
        sell("TCS.NS", "2025-04-01", dec!(80), dec!(150)),
        sell("TCS.NS", "2025-05-01", dec!(20), dec!(150)),
        buy("TCS.NS", "2025-07-01", dec!(2), dec!(150)),
    ];
    let fund = flat(dec!(10));
    let (_, days) = daily(&trades, &[("TCS.NS", share)], Some(&fund), "2025-08-01");
    let on = |text| days.iter().find(|d| d.day == day(text)).unwrap();
    for (text, value, growth) in [
        ("2025-01-01", dec!(1000), 1.0),
        ("2025-02-01", dec!(10000), 1.0),
        ("2025-03-01", dec!(15000), 1.5),
        ("2025-04-01", dec!(3000), 1.5),
        ("2025-06-01", dec!(0), 1.5),
        ("2025-08-01", dec!(300), 1.5),
    ] {
        assert_eq!(on(text).value, value, "{text}");
        assert!(
            (on(text).growth - growth).abs() < 1e-9,
            "{text}: {:?}",
            on(text)
        );
        assert!(
            (on(text).index_growth.unwrap() - 1.0).abs() < 1e-9,
            "{text}"
        );
    }
}

#[test]
fn a_day_without_a_price_is_left_out_and_not_counted_as_zero() {
    let mut share = flat(dec!(100));
    // No price for three weeks, longer than an old one counts.
    let gap = |d: &NaiveDate| (day("2025-03-01")..day("2025-03-22")).contains(d);
    share.prices.retain(|d, _| !gap(d));
    let trades = [buy("TCS.NS", "2025-01-01", dec!(1), dec!(100))];
    let (_, days) = daily(
        &trades,
        &[("TCS.NS", share)],
        Some(&flat(dec!(10))),
        "2025-04-01",
    );
    assert!(
        days.iter()
            .all(|d| d.value == dec!(100) && (d.growth - 1.0).abs() < 1e-9)
    );
    assert!(days.iter().any(|d| d.day == day("2025-03-05")));
    assert!(!days.iter().any(|d| d.day == day("2025-03-20")));
    // Without a fund there is no other line, and without trades there is nothing.
    let share = flat(dec!(100));
    let (_, days) = daily(&trades, &[("TCS.NS", share)], None, "2025-04-01");
    assert!(
        days.iter()
            .all(|d| d.index.is_none() && d.index_growth.is_none())
    );
    assert!(daily(&[], &[], None, "2025-04-01").1.is_empty());
}

#[test]
fn the_money_of_each_share_in_the_fund_adds_up_to_that_of_all() {
    let one = line(("2025-01-01", dec!(99)), ("2026-01-01", dec!(120)));
    let mut two = line(("2025-01-01", dec!(20)), ("2026-01-01", dec!(10)));
    two.dividends = vec![(day("2025-06-02"), dec!(1))];
    let fund = line(("2025-01-01", dec!(50)), ("2026-01-01", dec!(60)));
    let trades = [
        buy("TCS.NS", "2025-01-01", dec!(10), dec!(99)),
        buy("INFY.NS", "2025-03-01", dec!(50), dec!(18.4)),
        sell("INFY.NS", "2025-11-01", dec!(20), dec!(11.7)),
    ];
    let shares = [("TCS.NS", one), ("INFY.NS", two)];
    for from in [None, Some("2025-05-01")] {
        let (r, daily) = daily_from(&trades, &shares, Some(&fund), from, "2026-01-01");
        assert_eq!(daily.in_index.len(), 2);
        let sum: Decimal = daily.in_index.values().sum();
        assert!(
            (sum - r.index.unwrap().profit).abs() < dec!(0.0001),
            "{from:?}"
        );
        // 990 rupees at 50 a unit are 1,188 at 60.
        if from.is_none() {
            assert_eq!(daily.in_index[&id("TCS.NS")].round_dp(4), dec!(198));
        }
        assert_eq!(daily.days.last().unwrap().value, r.value);
    }
    let (_, daily) = daily_from(
        &trades,
        &shares,
        Some(&fund),
        Some("2025-05-01"),
        "2026-01-01",
    );
    // What was held counts at the close of the day before, and grows from there.
    assert_eq!(daily.days[0].day, day("2025-04-30"));
    assert!((daily.days[0].growth - 1.0).abs() < 1e-9);
}
