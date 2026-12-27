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
