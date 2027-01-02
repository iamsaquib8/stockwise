//! `max_drawdown_pct` in `run` and `run --once`.

use super::*;
use stockwise_engine::TomlStrategySpec;

/// Holds shares for about 9% of the account for three days, again and again.
fn holding(limit: Option<&str>) -> impl Fn() -> Box<dyn Strategy> {
    holding_of(9, limit)
}

fn holding_of(qty: u32, limit: Option<&str>) -> impl Fn() -> Box<dyn Strategy> {
    holding_with(qty, limit, "")
}

fn holding_with(
    qty: u32,
    limit: Option<&str>,
    more: &str,
) -> impl Fn() -> Box<dyn Strategy> + use<> {
    let limit = limit.map_or(String::new(), |pct| {
        format!("max_drawdown_pct = \"{pct}\"\n")
    });
    let text = format!(
        "name = \"three\"\nkind = \"rules\"\norder_qty = \"{qty}\"\n{limit}entry = [\"close > 1\"]\n\
         exit = [\"close < 1\"]\nexit_after_bars = 3\n{more}"
    );
    move || {
        let spec: TomlStrategySpec = toml::from_str(&text).unwrap();
        spec.build().unwrap()
    }
}

/// A limit that is reached in the middle of the days, with trades before and after it.
const PCT: &str = "0.5";

fn told(said: &[String]) -> Vec<&String> {
    let text = "and `max_drawdown_pct` is";
    said.iter().filter(|line| line.contains(text)).collect()
}

/// `run` over all days with a new start after every `every` of them, or of `run --once` each evening.
async fn stops_as_the_backtest(tag: &str, every: usize, once: bool) {
    stops_with(tag, every, once, "").await;
}

async fn stops_with(tag: &str, every: usize, once: bool, more: &'static str) {
    let days = us_days(40);
    let holding = |limit| holding_with(9, limit, more);
    let free = backtest_from(holding(None)(), &days, 5);
    let want = backtest_from(holding(Some(PCT))(), &days, 5);
    assert!(want.len() >= 4 && want.len() + 2 < free.len(), "{want:?}");
    assert_eq!(want[..], free[..want.len()]);
    let last = days.len() - 1;
    listen();
    let db = Db::new(&format!("loss-{tag}"));
    let mut session = Session1::daily(&days);
    session.once = once;
    session.picks = more.contains("max_positions");
    let mut said = Vec::new();
    let mut day = 4;
    while day < last {
        let next = (day + every).min(last);
        let (from, to) = if once {
            let evening = after(&days, next) + HOUR_NS;
            (evening, evening + 2 * HOUR_NS)
        } else {
            (after(&days, day), after(&days, next))
        };
        let started = session.run(&db, holding(Some(PCT))(), from, to).await;
        said.extend(started);
        day = next;
    }
    assert_eq!(trades(&db.fills(), &days), want, "{said:#?}");
    // Said once, and sent once to the targets of `notify`.
    assert_eq!(told(&said).len(), 1, "{said:#?}");
    let sent: Vec<_> = TOLD.take();
    let sent = sent
        .iter()
        .filter(|one| one.kind == Kind::StrategyStopped)
        .collect::<Vec<_>>();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].message.contains("stockwise resume"), "{sent:?}");
    // The pause lasts, so nothing starts again by itself.
    let pauses = db.pauses().of("three").unwrap();
    assert_eq!(pauses.len(), 1);
    assert!(pauses[0].limit.is_some() && pauses[0].to_ns.is_none());
    assert!(db.open().open_orders().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn run_stops_buying_when_the_backtest_does() {
    stops_as_the_backtest("on", 40, false).await;
}

#[tokio::test(start_paused = true)]
async fn the_best_day_survives_restarts_of_run() {
    stops_as_the_backtest("restarts", 5, false).await;
}

#[tokio::test(start_paused = true)]
async fn run_once_stops_buying_on_the_same_day() {
    stops_as_the_backtest("once", 1, true).await;
}

/// The choice between shares comes at the end of the bars, and the losses are looked at after it.
#[tokio::test(start_paused = true)]
async fn a_strategy_with_a_limit_on_the_number_of_shares_stops_too() {
    stops_with("positions", 40, false, "max_positions = 1\n").await;
    stops_with("positions-once", 1, true, "max_positions = 1\n").await;
}

#[tokio::test(start_paused = true)]
async fn after_resume_the_best_day_begins_anew() {
    let days = us_days(40);
    let db = Db::new("loss-resume");
    let session = Session1::daily(&days);
    // This one is reached after the first purchase.
    let limited = holding(Some("0.2"));
    let middle = 25;
    session
        .run(&db, limited(), after(&days, 4), after(&days, middle))
        .await;
    let before = db.fills().len();
    assert!(
        db.pauses()
            .resume("three", at("2026-04-06T00:00:00Z"))
            .unwrap()
    );
    let said = session
        .run(
            &db,
            limited(),
            after(&days, middle),
            after(&days, middle + 3),
        )
        .await;
    // Still far below the old best day, and it buys.
    assert_eq!(told(&said).len(), 0, "{said:#?}");
    assert_eq!(db.fills().len(), before + 1, "{said:#?}");
    assert_eq!(db.fills()[before].side, Side::Buy);
}

#[tokio::test(start_paused = true)]
async fn a_limit_that_is_not_reached_changes_nothing_and_loosens_nothing() {
    let days = us_days(40);
    let want = backtest_from(holding(None)(), &days, 5);
    let db = Db::new("loss-not-reached");
    let session = Session1::daily(&days);
    let (from, to) = (after(&days, 4), after(&days, days.len() - 1));
    let said = session.run(&db, holding(Some("50"))(), from, to).await;
    assert_eq!(trades(&db.fills(), &days), want, "{said:#?}");
    assert!(db.pauses().of("three").unwrap().is_empty());

    // The other limits refuse what they refused before.
    let refuses: [RiskLimits; 3] = [
        RiskLimits {
            kill_switch_armed: true,
            ..limits()
        },
        RiskLimits {
            max_order_notional: dec!(100),
            ..limits()
        },
        RiskLimits {
            max_position_weight_pct: dec!(1),
            ..limits()
        },
    ];
    for (n, risk) in refuses.into_iter().enumerate() {
        let db = Db::new(&format!("loss-others-{n}"));
        let mut session = Session1::daily(&days);
        session.risk = Some(Arc::new(move || Ok(risk)));
        let to = after(&days, 8);
        let said = session.run(&db, holding(Some("50"))(), from, to).await;
        assert_eq!(db.fills(), [], "{n}: {said:#?}");
    }
}

#[tokio::test(start_paused = true)]
async fn nothing_is_bought_while_the_best_day_cannot_be_read_and_sales_go_on() {
    let days = us_days(40);
    let want = backtest_from(holding(None)(), &days, 5);
    let session = Session1::daily(&days);
    let bought = days.iter().position(|b| b.open_ts_ns == want[0].0).unwrap();
    let sold = days.iter().position(|b| b.open_ts_ns == want[1].0).unwrap();
    let limited = holding(Some("50"));
    let db = Db::new("loss-damaged");
    session
        .run(&db, limited(), after(&days, 4), after(&days, bought))
        .await;
    std::fs::write(db.0.join("best-days.json"), "{\"form").unwrap();
    let said = session
        .run(&db, limited(), after(&days, bought), after(&days, sold + 4))
        .await;
    assert_eq!(trades(&db.fills(), &days), want[..2], "{said:#?}");
    assert!(
        said.iter()
            .any(|s| s.contains("nothing is bought: cannot read")),
        "{said:#?}"
    );
    // Without a limit the file does not matter.
    let db = Db::new("loss-damaged-free");
    db.open();
    std::fs::write(db.0.join("best-days.json"), "{\"form").unwrap();
    session
        .run(&db, holding(None)(), after(&days, 4), after(&days, bought))
        .await;
    assert_eq!(db.fills().len(), 1);
}

/// The limit comes at a close at which the basket also buys. The next start has to know that those purchases
/// ended, or it would wait for them for good.
#[tokio::test(start_paused = true)]
async fn a_basket_of_run_once_trades_again_after_resume() {
    let days = us_days(25);
    let flat = [(1000, 1000); 25];
    let mut falling = flat;
    // After the first purchase one share loses a third, so the basket would buy it again that evening.
    falling[13..].fill((670, 670));
    let bars = [
        priced(AAPL, &days, &flat, 0),
        priced("MSFT", &days, &falling, 0),
    ]
    .concat();
    let build = || {
        let text = "name = \"basket\"\nkind = \"rebalance\"\ndrift = \"1%\"\nmax_drawdown_pct = \"3\"\n\
                    [weights]\nAAPL = \"15%\"\nMSFT = \"15%\"\n";
        let spec: TomlStrategySpec = toml::from_str(text).unwrap();
        let spec = spec.with_symbols(&[inst(AAPL), inst("MSFT")]);
        spec.build().unwrap()
    };
    let mut session = Session1::daily(&bars);
    session.basket = true;
    session.once = true;
    let db = Db::new("loss-basket-once");
    let mut said = Vec::new();
    for day in 9..=20 {
        if day == 17 {
            // Bought, and one share of each trimmed the next day. The purchase after the fall was cancelled.
            assert_eq!(db.fills().len(), 4, "{said:#?}");
            assert!(
                said.iter()
                    .any(|s: &String| s.contains("MSFT was cancelled"))
            );
            assert_eq!(told(&said).len(), 1, "{said:#?}");
            assert_eq!(db.pauses().of("basket").unwrap().len(), 1);
            db.pauses().resume("basket", after(&days, day)).unwrap();
        }
        let evening = after(&days, day) + HOUR_NS;
        said.extend(session.run(&db, build(), evening, evening + HOUR_NS).await);
    }
    let fills = db.fills();
    let bought = |f: &&Fill| f.side == Side::Buy && f.instrument == inst("MSFT");
    assert_eq!(fills.iter().filter(bought).count(), 2, "{said:#?}");
}

/// One of two shares is split 5 for 1 while the strategy holds it, and the venue answers nothing about it but quotes. At
/// the close of the other share, that must not look like a loss of 80% of the first one.
#[tokio::test(start_paused = true)]
async fn an_unknown_split_is_no_loss() {
    let days = us_days(30);
    let opens = days.iter().map(|b| b.open_ts_ns);
    let other = walk("MSFT", 4, opens, 13 * HOUR_NS / 2);
    // Two old shares of MSFT are about 10% of the account.
    let limited = holding_of(2, Some("5"));
    let want = backtest_from(holding(None)(), &days, 5);
    let bought = days.iter().position(|d| d.open_ts_ns == want[0].0).unwrap();
    let split_ns = days[bought + 1].open_ts_ns;
    let mut session = Session1::daily(&[&days[..], &other].concat());
    session.split = Some(Split {
        instrument: inst("MSFT"),
        ex_ns: split_ns,
        ratio: SplitRatio::try_new(dec!(5), dec!(1)),
    });
    session.refuses = Some(Refusal {
        id: inst("MSFT"),
        after_ns: split_ns - HOUR_NS,
        times: (0..2_000).collect(),
        asked: Arc::default(),
    });
    let db = Db::new("loss-split");
    let (from, to) = (after(&days, 4), after(&days, bought + 1) + 3 * HOUR_NS);
    let said = session.run(&db, limited(), from, to).await;
    assert_eq!(db.fills().len(), 2, "{said:#?}");
    assert_eq!(told(&said).len(), 0, "{said:#?}");
    assert_eq!(db.pauses().of("three").unwrap(), [], "{said:#?}");
    // The prices of new shares do not count until the split is known.
    let waits = "could not look for splits of MSFT";
    assert!(said.iter().any(|line| line.contains(waits)), "{said:#?}");
}

/// The user pauses the strategy, and the limit is reached meanwhile. After `resume` the next close pauses it again, and
/// this time it says why.
#[tokio::test(start_paused = true)]
async fn a_limit_that_was_reached_during_a_pause_by_hand_counts_after_it() {
    let days = us_days(40);
    let db = Db::new("loss-by-hand");
    let session = Session1::daily(&days);
    let limited = holding(Some("0.2"));
    let want = backtest_from(limited(), &days, 5);
    let bought = days.iter().position(|d| d.open_ts_ns == want[0].0).unwrap();
    session
        .run(&db, limited(), after(&days, 4), after(&days, bought))
        .await;
    assert_eq!(db.fills().len(), 1);
    db.pauses().pause("three", after(&days, bought)).unwrap();
    let middle = 25;
    let said = session
        .run(&db, limited(), after(&days, bought), after(&days, middle))
        .await;
    assert_eq!(told(&said).len(), 0, "{said:#?}");
    db.pauses().resume("three", after(&days, middle)).unwrap();
    let said = session
        .run(
            &db,
            limited(),
            after(&days, middle),
            after(&days, middle + 2),
        )
        .await;
    assert_eq!(told(&said).len(), 1, "{said:#?}");
    let pauses = db.pauses().of("three").unwrap();
    let limits: Vec<bool> = pauses.iter().map(|pause| pause.limit.is_some()).collect();
    assert_eq!(limits, [false, true]);
}

/// A share that the strategy bought before is no longer in the list of `run`, and nobody gives a price for it.
#[tokio::test(start_paused = true)]
async fn a_loss_that_cannot_be_checked_is_said_once() {
    let days = us_days(30);
    let opens = days.iter().map(|b| b.open_ts_ns);
    let other = walk("MSFT", 4, opens, 13 * HOUR_NS / 2);
    let limited = holding_of(2, Some("50"));
    let both = Session1::daily(&[&days[..], &other].concat());
    let db = Db::new("loss-no-price");
    both.run(&db, limited(), after(&days, 4), after(&days, 6))
        .await;
    assert_eq!(db.fills().len(), 2);
    let said = Session1::daily(&days)
        .run(&db, limited(), after(&days, 6), after(&days, 12))
        .await;
    let text = "`three` holds MSFT and there is no price for it";
    let count = said.iter().filter(|line| line.contains(text)).count();
    assert_eq!(count, 1, "{said:#?}");
    // It is no reason to stop.
    assert!(db.fills().len() > 2, "{said:#?}");
    assert_eq!(db.pauses().of("three").unwrap(), []);
}

/// Across a known holiday `max_drawdown_pct` changes no best day and pauses nothing; on a listed weekend session
/// (Budget Sunday 2026-02-01) it updates the best day and pauses just like on any other day.
#[tokio::test(start_paused = true)]
async fn a_holiday_changes_no_best_day_and_a_weekend_session_counts() {
    let best_json = |db: &Db| std::fs::read_to_string(db.0.join("best-days.json")).unwrap();
    let best_date = |db: &Db, id: &InstrumentId, code: &str| {
        let value: serde_json::Value = serde_json::from_str(&best_json(db)).unwrap();
        let at_ns = value["strategies"]["three"][code]["best"]["at_ns"]
            .as_i64()
            .unwrap();
        local_date(id, at_ns)
    };
    let decided_date = |db: &Db, id: &InstrumentId| {
        let value: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(db.0.join("run-days/three.json")).unwrap(),
        )
        .unwrap();
        let shares = value["shares"].as_object().unwrap();
        let ns = shares
            .values()
            .map(|s| s["decided_ns"].as_i64().unwrap())
            .max()
            .unwrap();
        local_date(id, ns)
    };

    // 1. Holiday (2027-07-05, Independence Day observed): unchanged best day, no pause, no holiday day recorded.
    let ibm = us_bars_from("NYSE:IBM", "2027-06-21", 15, &["2027-07-05"]);
    let ibm_id = inst("NYSE:IBM");
    let fri = ibm
        .iter()
        .position(|b| bar_time(SegmentKind::Bars1d, b.open_ts_ns) == "2027-07-02")
        .unwrap();
    for once in [false, true] {
        let db = Db::new(&format!("loss-holiday-{once}"));
        let mut session = Session1::daily(&ibm);
        session.once = once;
        let build = holding_of(9, Some("50"));
        if once {
            for day in 5..=fri {
                let evening = after(&ibm, day) + HOUR_NS;
                session.run(&db, build(), evening, evening + HOUR_NS).await;
            }
        } else {
            session
                .run(&db, build(), after(&ibm, 4), after(&ibm, fri))
                .await;
        }
        let before = best_json(&db);
        let said = if once {
            let mon_noon = at("2027-07-05T16:00:00Z");
            session
                .run(&db, build(), mon_noon, mon_noon + HOUR_NS)
                .await
        } else {
            session
                .run(&db, build(), after(&ibm, fri), at("2027-07-06T12:00:00Z"))
                .await
        };
        assert_eq!(best_json(&db), before, "once={once}: {said:#?}");
        assert!(db.pauses().of("three").unwrap().is_empty(), "once={once}");
        assert!(told(&said).is_empty(), "once={once}: {said:#?}");
        if once {
            assert_eq!(
                decided_date(&db, &ibm_id),
                NaiveDate::from_ymd_opt(2027, 7, 2).unwrap()
            );
        }
    }

    // 2. Listed weekend session (Budget Sunday 2026-02-01): updates best day on a high and pauses on a drop.
    let mut opens: Vec<i64> = (0..18)
        .filter(|d| d % 7 < 5 && *d != 7) // skip Republic Day 2026-01-26
        .map(|d| at("2026-01-19T03:45:00Z") + d * DAY_NS)
        .collect();
    opens.push(at("2026-02-01T03:45:00Z"));
    opens.sort();
    let infy_id = inst("INFY.NS");
    let budget_date = NaiveDate::from_ymd_opt(2026, 2, 1).unwrap();
    let make_bars = |sunday_price: Decimal| {
        let mut bars = walk("INFY.NS", 9, opens.clone().into_iter(), 25 * HOUR_NS / 4);
        for bar in &mut bars {
            let date = local_date(&infy_id, bar.open_ts_ns);
            let p = if date == budget_date {
                sunday_price
            } else {
                dec!(100)
            };
            bar.open = px(p);
            bar.high = px(p);
            bar.low = px(p);
            bar.close = px(p);
        }
        bars
    };

    // High on Budget Sunday updates best_at_ns to 2026-02-01.
    let india_after = |bars: &[Bar], n: usize| bars[n].close_ts_ns + 40 * MINUTE_NS;
    let hold_from = |limit: &str| {
        let text = format!(
            "name = \"three\"\nkind = \"rules\"\norder_qty = \"50\"\nmax_drawdown_pct = \"{limit}\"\n\
             entry = [\"close > 1\"]\nexit = [\"close < 1\"]\n"
        );
        move || {
            let spec: TomlStrategySpec = toml::from_str(&text).unwrap();
            spec.build().unwrap()
        }
    };
    let high_bars = make_bars(dec!(120));
    let budget = high_bars
        .iter()
        .position(|b| local_date(&infy_id, b.open_ts_ns) == budget_date)
        .unwrap();
    let db_high = Db::new("loss-budget-high");
    let high_session = Session1::daily(&high_bars);
    let build = hold_from("50");
    high_session
        .run(
            &db_high,
            build(),
            india_after(&high_bars, 4),
            india_after(&high_bars, budget),
        )
        .await;
    assert_eq!(best_date(&db_high, &infy_id, "INR"), budget_date);
    assert!(db_high.pauses().of("three").unwrap().is_empty());

    // Drop on Budget Sunday pauses the strategy on 2026-02-01.
    let drop_bars = make_bars(dec!(60));
    let db_drop = Db::new("loss-budget-drop");
    let mut drop_session = Session1::daily(&drop_bars);
    drop_session.once = true;
    let build = hold_from("0.5");
    let mut said = Vec::new();
    for day in 5..=budget {
        let evening = india_after(&drop_bars, day) + HOUR_NS;
        said.extend(
            drop_session
                .run(&db_drop, build(), evening, evening + HOUR_NS)
                .await,
        );
    }
    assert_eq!(told(&said).len(), 1, "{said:#?}");
    assert_eq!(db_drop.pauses().of("three").unwrap().len(), 1);
    assert_eq!(decided_date(&db_drop, &infy_id), budget_date);
}

/// A dividend of `amount` a share on day `day` of `bars`.
fn pays(bars: &[Bar], day: usize, amount: Decimal) -> Dividend {
    Dividend {
        instrument: bars[day].instrument.clone(),
        ex_ns: bars[day].open_ts_ns,
        amount,
    }
}

/// Days on which `symbol` stays at 50.
fn still(symbol: &str, like: &[Bar]) -> Vec<Bar> {
    let same = |b: &Bar| Bar {
        instrument: inst(symbol),
        open: px(dec!(50)),
        high: px(dec!(50)),
        low: px(dec!(50)),
        close: px(dec!(50)),
        ..b.clone()
    };
    like.iter().map(same).collect()
}

/// Somebody buys `qty` shares by hand at the open of `bar`, for nothing but their price.
fn buy_by_hand(db: &Db, bar: &Bar, qty: Decimal) {
    let mut paper = db.open();
    let cash = Money::new(dec!(100000), Currency::USD);
    paper.ensure_currency_cash(cash).unwrap();
    let order = OrderIntent::Submit {
        client_order_id: "cli-1".into(),
        instrument: bar.instrument.clone(),
        side: Side::Buy,
        qty: Qty::new(qty),
        order_type: OrderType::Market,
        tif: TimeInForce::Gtc,
    };
    let marks = [(bar.instrument.clone(), bar.open)].into();
    let (free, risk) = (CostModel::none(), limits());
    let before = bar.open_ts_ns - 1;
    paper
        .submit_for_next_price(
            &order,
            bar.open,
            Currency::USD,
            &free,
            &risk,
            &marks,
            before,
        )
        .unwrap();
    let event = MarketEvent::Bar(bar.clone());
    let filled = paper.on_market(&event, &risk, &marks, bar.close_ts_ns);
    assert_eq!(filled.unwrap().len(), 1);
}

/// Buys 9 shares on the first day and keeps them.
fn keeping() -> TomlStrategySpec {
    let text = "name = \"three\"\nkind = \"rules\"\norder_qty = \"9\"\nmax_drawdown_pct = \"0.5\"\n\
                entry = [\"close > 1\"]\nexit = [\"close < 1\"]\n";
    toml::from_str(text).unwrap()
}

/// Days of which each has one price.
fn flat(prices: impl IntoIterator<Item = Decimal>) -> Vec<Bar> {
    let prices: Vec<Price> = prices.into_iter().map(px).collect();
    let days = us_days(prices.len().try_into().unwrap());
    let one = |(bar, price): (Bar, Price)| Bar {
        open: price,
        high: price,
        low: price,
        close: price,
        ..bar
    };
    days.into_iter().zip(prices).map(one).collect()
}

/// `run` from day 4 to the last one, or `run --once` on each evening after it.
async fn all_days(db: &Db, session: &mut Session1, once: bool) -> Vec<String> {
    session.once = once;
    let days = session.bars.clone();
    let strategy = || keeping().build().unwrap();
    if !once {
        let (from, to) = (after(&days, 4), after(&days, days.len() - 1));
        return session.run(db, strategy(), from, to).await;
    }
    let mut said = Vec::new();
    for day in 5..days.len() {
        let evening = after(&days, day) + HOUR_NS;
        said.extend(
            session
                .run(db, strategy(), evening, evening + 2 * HOUR_NS)
                .await,
        );
    }
    said
}

/// The dividend of a share that somebody bought by hand hid the losses of the strategy.
#[tokio::test(start_paused = true)]
async fn a_dividend_of_others_does_not_delay_the_limit() {
    // 9 shares lose 360 on day 9, and 630 from day 10 on, which is 0.63% of the account.
    let price = |n| match n {
        0..=8 => dec!(1000),
        9 => dec!(960),
        _ => dec!(930),
    };
    let days = flat((0..13).map(price));
    for once in [false, true] {
        let db = Db::new(&format!("loss-others-dividend-{once}"));
        let other = still("KO", &days);
        buy_by_hand(&db, &other[2], dec!(100));
        let mut session = Session1::daily(&days);
        // 1,000 for the 100 shares, while the strategy is losing.
        session.dividends = vec![pays(&other, 9, dec!(10))];
        session.only_held = other;
        let said = all_days(&db, &mut session, once).await;
        let paid = db.open().recorded_dividends().unwrap();
        assert_eq!(paid.iter().map(|d| d.cash).sum::<Decimal>(), dec!(1000));
        let pauses = db.pauses().of("three").unwrap();
        assert_eq!(pauses.len(), 1, "{once}: {said:#?}");
        let evening = days[10].close_ts_ns..days[10].close_ts_ns + 3 * HOUR_NS;
        assert!(evening.contains(&pauses[0].from_ns), "{once}: {said:#?}");
    }
}

/// `bars` at 1,000 before the one at `ex`, and at 930 from there on: 9 shares lose 630, 0.63% of the account, and with a
/// dividend of 70 they get 630.
fn falling(bars: Vec<Bar>, ex: usize) -> Vec<Bar> {
    let one = |(n, bar): (usize, Bar)| {
        let price = px(if n < ex { dec!(1000) } else { dec!(930) });
        Bar {
            open: price,
            high: price,
            low: price,
            close: price,
            ..bar
        }
    };
    bars.into_iter().enumerate().map(one).collect()
}

/// An account with 100,000 in the currency of `bars`, where the strategy has all its money.
fn account_for(tag: &str, bars: &[Bar]) -> Db {
    let db = Db::new(tag);
    let currency = bars[0].instrument.infer_currency(Currency::USD);
    let cash = Money::new(dec!(100000), currency);
    db.open().ensure_currency_cash(cash).unwrap();
    db
}

/// The dividend was booked once, within `hours` after the open of its ex-date, and nothing was stopped for it.
fn assert_booked(db: &Db, said: &[String], hours: i64) {
    let paid = db.open().recorded_dividends().unwrap();
    assert_eq!(paid.len(), 1, "{said:#?}");
    assert_eq!(paid[0].cash, dec!(630));
    let after_ns = paid[0].booked_ns - paid[0].ex_ns;
    assert!((0..hours * HOUR_NS).contains(&after_ns), "{after_ns}");
    assert!(told(said).is_empty(), "{:#?}", told(said));
}

/// On the ex-date the price opens lower by the dividend, and that is no loss.
#[tokio::test(start_paused = true)]
async fn a_fall_by_the_dividend_is_no_loss_on_the_same_day() {
    for (market, days) in [("us", us_days(13)), ("india", indian_days(13))] {
        let days = falling(days, 9);
        for once in [true, false] {
            let db = account_for(&format!("loss-ex-date-{market}-{once}"), &days);
            let mut session = Session1::daily(&days);
            session.dividends = vec![pays(&days, 9, dec!(70))];
            let said = all_days(&db, &mut session, once).await;
            assert_booked(&db, &said, 9);
            // A few times a day, and not in every round.
            let asked = session.paying.asked_ns.lock().unwrap();
            let day = days[9].open_ts_ns..days[10].open_ts_ns;
            let count = asked.iter().filter(|at_ns| day.contains(at_ns)).count();
            assert!((1..=4).contains(&count), "{market} {once}: {count}");
        }
    }
}

/// The source names the dividend 20 minutes after the open, or does not answer for a while. It is asked again on the same
/// day, and not in every round.
#[tokio::test(start_paused = true)]
async fn a_source_that_is_late_with_a_dividend_is_asked_again_on_the_same_day() {
    let days = falling(us_days(13), 9);
    let open = days[9].open_ts_ns;
    let late = Paying {
        late_ns: 20 * MINUTE_NS,
        ..Paying::default()
    };
    let down = Paying {
        down: Some((open, open + 2 * HOUR_NS)),
        ..Paying::default()
    };
    for (what, paying, most) in [("late", late, 4), ("down", down, 16)] {
        let db = account_for(&format!("loss-ex-date-{what}"), &days);
        let mut session = Session1::daily(&days);
        session.dividends = vec![pays(&days, 9, dec!(70))];
        session.paying = paying;
        let said = all_days(&db, &mut session, false).await;
        assert_booked(&db, &said, 7);
        let asked = session.paying.asked_ns.lock().unwrap();
        let day = open..days[10].open_ts_ns;
        let count = asked.iter().filter(|at_ns| day.contains(at_ns)).count();
        assert!((2..=most).contains(&count), "{what}: {count}");
    }
}

/// With bars of a minute the limit is looked at all day long.
#[tokio::test(start_paused = true)]
async fn a_dividend_is_there_before_the_first_minute_is_judged() {
    let days = [at("2026-06-02T13:30:00Z"), at("2026-06-03T13:30:00Z")];
    let opens = days
        .into_iter()
        .flat_map(|day| (0..60).map(move |m| day + m * MINUTE_NS));
    let bars = falling(walk(AAPL, 3, opens, MINUTE_NS), 60);
    let mut session = Session1::daily(&bars);
    session.kind = SegmentKind::Bars1m;
    let daily = (-3..2).map(|d| days[0] + d * DAY_NS);
    session.daily = falling(walk(AAPL, 1, daily, HOUR_NS), 4);
    session.dividends = vec![pays(&bars, 60, dec!(70))];
    let db = account_for("loss-ex-date-minutes", &bars);
    let from = bars[4].close_ts_ns + 2 * SECOND_NS;
    let to = bars[119].close_ts_ns + MINUTE_NS;
    let strategy = keeping().build().unwrap();
    let said = session.run(&db, strategy, from, to).await;
    assert_booked(&db, &said, 1);
    let asked = session.paying.asked_ns.lock().unwrap();
    let count = asked.iter().filter(|at_ns| **at_ns >= days[1]).count();
    assert!((1..=3).contains(&count), "{count}");
}

/// A start in the middle of the ex-date books it, and those after that do not book it again.
#[tokio::test(start_paused = true)]
async fn a_start_on_the_ex_date_books_the_dividend_once() {
    let days = falling(us_days(13), 9);
    let db = account_for("loss-ex-date-start", &days);
    let mut session = Session1::daily(&days);
    session.dividends = vec![pays(&days, 9, dec!(70))];
    let noon = days[9].open_ts_ns + 3 * HOUR_NS;
    let mut said = Vec::new();
    for (once, from, to) in [
        (false, after(&days, 4), after(&days, 8)),
        (false, noon, noon + HOUR_NS),
        (
            true,
            after(&days, 9) + HOUR_NS,
            after(&days, 9) + 3 * HOUR_NS,
        ),
        (false, after(&days, 10), after(&days, 12)),
    ] {
        session.once = once;
        let strategy = keeping().build().unwrap();
        said.extend(session.run(&db, strategy, from, to).await);
    }
    assert_booked(&db, &said, 4);
}

#[test]
fn dividends_are_asked_for_after_the_open_and_after_the_close() {
    let due = |id: &str, now: &str| {
        let none = ExtraDays::default();
        let due_ns = super::super::dividends_due_ns(&inst(id), at(now), &none);
        let time = chrono::DateTime::from_timestamp_nanos(due_ns);
        (due_ns > i64::MIN).then(|| time.format("%d %H:%M").to_string())
    };
    for (id, now, want) in [
        // Winter in New York: 14:30 to 21:00 in UTC. Before the open the evening before counts.
        ("AAPL", "2026-01-14T14:29:00Z", "13 21:00"),
        ("AAPL", "2026-01-14T14:30:00Z", "14 14:30"),
        ("AAPL", "2026-01-14T14:45:00Z", "14 14:45"),
        ("AAPL", "2026-01-14T20:59:00Z", "14 15:30"),
        ("AAPL", "2026-01-14T23:00:00Z", "14 21:00"),
        // Mumbai: 03:45 to 10:00, and the official close comes half an hour later.
        ("TCS.NS", "2026-01-14T03:44:00Z", "13 10:30"),
        ("TCS.NS", "2026-01-14T03:46:00Z", "14 03:45"),
        ("TCS.NS", "2026-01-14T10:29:00Z", "14 04:45"),
        ("TCS.NS", "2026-01-14T10:31:00Z", "14 10:30"),
        // Sydney opens on the evening before, and closes with an auction at 16:12.
        ("BHP.AX", "2026-01-13T22:59:00Z", "13 05:12"),
        ("BHP.AX", "2026-01-13T23:30:00Z", "13 23:15"),
        // Nobody trades on a weekend.
        ("AAPL", "2026-01-17T20:00:00Z", "16 21:00"),
    ] {
        assert_eq!(due(id, now).as_deref(), Some(want), "{id} {now}");
    }
    assert_eq!(due("AAPL", "2026-01-18T20:00:00Z"), None);
}
