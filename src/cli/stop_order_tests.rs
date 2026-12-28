//! A stop order placed by hand, while `run` or `run --once` looks after the account, and the reasons that both write
//! down.

use super::*;

/// Trades nothing by itself.
const IDLE: &str = "name = \"idle\"\nkind = \"rules\"\norder_qty = \"1\"\nentry = [\"close > 1000000\"]\n\
                    exit = [\"close < 1\"]\n";

/// Days at a price of 100, and the tenth with these prices: open, high, low and close.
fn days(tenth: [i64; 4]) -> Vec<Bar> {
    let mut bars = us_days(16);
    for (n, bar) in bars.iter_mut().enumerate() {
        let after = tenth[3];
        let prices = match n {
            0..=9 => [100, 101, 99, 100],
            10 => tenth,
            _ => [after, after + 1, after - 1, after],
        };
        [bar.open, bar.high, bar.low, bar.close] = prices.map(|p| px(p.into()));
        bar.volume = dec!(100000000);
    }
    bars
}

fn stop() -> OrderType {
    OrderType::Stop {
        trigger: px(dec!(90)),
    }
}

/// Ten shares, bought on the sixth day, and an order to sell them placed that evening.
fn account(db: &Db, bars: &[Bar], sale: OrderType) {
    let (free, marks) = (
        CostModel::none(),
        BTreeMap::from([(inst(AAPL), px(dec!(100)))]),
    );
    let mut paper = db.open();
    paper
        .ensure_currency_cash(Money::new(dec!(100000), Currency::USD))
        .unwrap();
    for (id, side, order_type, at_ns) in [
        ("cli-1", Side::Buy, OrderType::Market, bars[5].open_ts_ns),
        ("cli-2", Side::Sell, sale, after(bars, 5)),
    ] {
        let order = OrderIntent::Submit {
            client_order_id: id.into(),
            instrument: inst(AAPL),
            side,
            qty: Qty::new(dec!(10)),
            order_type,
            tif: TimeInForce::Gtc,
        };
        let sent = paper.submit_for_next_price(
            &order,
            px(dec!(100)),
            Currency::USD,
            &free,
            &limits(),
            &marks,
            at_ns,
        );
        assert!(
            matches!(sent, Ok(ExecutionEvent::Accepted { .. })),
            "{sent:?}"
        );
        let bar = MarketEvent::Bar(bars[5].clone());
        let filled = paper.on_market(&bar, &limits(), &marks, bars[5].close_ts_ns);
        assert_eq!(filled.unwrap().len(), usize::from(id == "cli-1"));
    }
}

/// Price and day of the sale, with a program that is always on or with a start every evening.
async fn sold(tag: &str, tenth: [i64; 4], once: bool) -> (Price, usize) {
    let bars = days(tenth);
    let db = Db::new(&format!("stop-{tag}-{once}"));
    account(&db, &bars, stop());
    let mut session = Session1::daily(&bars);
    if once {
        let nights: Vec<_> = (6..14).map(|n| after(&bars, n)).collect();
        evenings(&db, &mut session, IDLE, &nights).await;
    } else {
        start(&db, &session, IDLE, after(&bars, 5), after(&bars, 13)).await;
    }
    let fills = db.fills();
    let [_, sale] = &fills[..] else {
        panic!("{once}: {fills:?}");
    };
    assert_eq!(sale.client_order_id, "cli-2");
    assert!(db.open().open_orders().unwrap().is_empty());
    let day = bars.iter().rposition(|b| b.open_ts_ns <= sale.ts_ns);
    (sale.fill_price, day.unwrap())
}

#[tokio::test(start_paused = true)]
async fn after_a_gap_a_stop_gets_the_same_open_from_run_and_from_run_once() {
    // It opens far below the stop, and later the price is back above it.
    for once in [false, true] {
        let got = sold("gap", [80, 97, 79, 96], once).await;
        assert_eq!(got, (px(dec!(80)), 10), "once: {once}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_stop_reached_during_the_day_sells_on_that_day_in_both() {
    let fall = [100, 101, 70, 72];
    // The first quote of the day that is below the stop. This venue has one at noon.
    assert_eq!(sold("day", fall, false).await, (px(dec!(86)), 10));
    // Looked up afterwards: the day went through the stop.
    assert_eq!(sold("day", fall, true).await, (px(dec!(90)), 10));
}

#[tokio::test(start_paused = true)]
async fn a_stop_that_is_not_reached_waits_in_both() {
    for once in [false, true] {
        let bars = days([100, 101, 91, 95]);
        let db = Db::new(&format!("stop-waits-{once}"));
        account(&db, &bars, stop());
        let mut session = Session1::daily(&bars);
        if once {
            let nights: Vec<_> = (6..14).map(|n| after(&bars, n)).collect();
            evenings(&db, &mut session, IDLE, &nights).await;
        } else {
            start(&db, &session, IDLE, after(&bars, 5), after(&bars, 13)).await;
        }
        assert_eq!(db.fills().len(), 1, "once: {once}");
        assert_eq!(db.open().open_orders().unwrap().len(), 1, "once: {once}");
    }
}

/// Every order that a strategy sent has its condition in the account, whichever way it runs.
#[tokio::test(start_paused = true)]
async fn the_condition_of_each_order_is_in_the_account() {
    let rules = "name = \"dip\"\nkind = \"rules\"\norder_qty = \"1\"\nentry = [\"close < 96\"]\nexit = [\"close < 1\"]\n\
                 exit_after_bars = 2\n";
    for once in [false, true] {
        let bars = days([100, 101, 91, 95]);
        let db = Db::new(&format!("reasons-{once}"));
        let mut session = Session1::daily(&bars);
        if once {
            let nights: Vec<_> = (6..15).map(|n| after(&bars, n)).collect();
            evenings(&db, &mut session, rules, &nights).await;
        } else {
            start(&db, &session, rules, after(&bars, 5), after(&bars, 14)).await;
        }
        let notes = db.open().order_notes().unwrap();
        let fills = db.fills();
        assert!(fills.len() >= 2, "once: {once}: {fills:?}");
        for fill in &fills {
            let reason = notes[&fill.client_order_id].reason.as_deref().unwrap();
            let entry = fill.side == Side::Buy;
            assert_eq!(reason == "close < 96", entry, "once: {once}: {reason}");
            assert!(notes[&fill.client_order_id].note.is_none());
        }
    }
}

/// The volume does not limit an order that somebody placed, so a day with hardly a trade sells all of it, in both.
#[tokio::test(start_paused = true)]
async fn a_stop_reached_on_a_day_with_little_volume_sells_everything() {
    for once in [false, true] {
        let mut bars = days([100, 101, 80, 82]);
        bars[10].volume = dec!(3);
        let db = Db::new(&format!("stop-volume-{once}"));
        account(&db, &bars, stop());
        let mut session = Session1::daily(&bars);
        if once {
            let nights: Vec<_> = (6..14).map(|n| after(&bars, n)).collect();
            evenings(&db, &mut session, IDLE, &nights).await;
        } else {
            start(&db, &session, IDLE, after(&bars, 5), after(&bars, 13)).await;
        }
        let fills = db.fills();
        assert_eq!(fills.len(), 2, "once: {once}: {fills:?}");
        assert_eq!(fills[1].fill_qty, Qty::new(dec!(10)), "once: {once}");
        assert!(db.open().open_orders().unwrap().is_empty());
    }
}

/// The day opens below the limit too, and the price stays there. Each later start is shown the days before that
/// again, on which the shares were worth 100.
#[tokio::test(start_paused = true)]
async fn a_stop_with_a_limit_that_was_jumped_over_gets_no_older_price_in_both() {
    for once in [false, true] {
        let bars = days([80, 84, 78, 82]);
        let db = Db::new(&format!("stop-limit-{once}"));
        let (trigger, limit) = (px(dec!(90)), px(dec!(88)));
        account(&db, &bars, OrderType::StopLimit { trigger, limit });
        let mut session = Session1::daily(&bars);
        if once {
            let nights: Vec<_> = (6..14).map(|n| after(&bars, n)).collect();
            evenings(&db, &mut session, IDLE, &nights).await;
        } else {
            start(&db, &session, IDLE, after(&bars, 5), after(&bars, 11)).await;
            start(&db, &session, IDLE, after(&bars, 11), after(&bars, 13)).await;
        }
        let fills = db.fills();
        assert_eq!(fills.len(), 1, "once: {once}: {fills:?}");
        let waiting = db.open().open_orders().unwrap();
        assert_eq!(waiting[0].order_type, OrderType::Limit { price: limit });
    }
}

/// Across a known holiday (2027-07-05, Independence Day observed), waiting stop, limit and stop-limit orders
/// neither fill, end nor drop. On Tuesday 2027-07-06 they meet the first real price, never Friday's old one.
#[tokio::test(start_paused = true)]
async fn a_holiday_keeps_waiting_stop_and_limit_orders_until_the_first_real_price() {
    let ibm = inst("NYSE:IBM");
    let mut bars = us_bars_from("NYSE:IBM", "2027-06-21", 15, &["2027-07-05"]);
    let fri = bars
        .iter()
        .position(|b| bar_time(SegmentKind::Bars1d, b.open_ts_ns) == "2027-07-02")
        .unwrap();
    let tue = fri + 1;
    assert_eq!(
        bar_time(SegmentKind::Bars1d, bars[tue].open_ts_ns),
        "2027-07-06"
    );
    for (n, bar) in bars.iter_mut().enumerate() {
        let prices = match n {
            n if n < tue => [100, 101, 99, 100],
            n if n == tue => [80, 84, 78, 82],
            _ => [82, 83, 81, 82],
        };
        [bar.open, bar.high, bar.low, bar.close] = prices.map(|p| px(p.into()));
        bar.volume = dec!(100000000);
    }

    let seed = |db: &Db, side: Side, order_type: OrderType, hold_first: bool| {
        let (free, marks) = (
            CostModel::none(),
            BTreeMap::from([(ibm.clone(), px(dec!(100)))]),
        );
        let mut paper = db.open();
        paper
            .ensure_currency_cash(Money::new(dec!(100000), Currency::USD))
            .unwrap();
        if hold_first {
            let buy = OrderIntent::Submit {
                client_order_id: "cli-1".into(),
                instrument: ibm.clone(),
                side: Side::Buy,
                qty: Qty::new(dec!(10)),
                order_type: OrderType::Market,
                tif: TimeInForce::Gtc,
            };
            paper
                .submit_for_next_price(
                    &buy,
                    px(dec!(100)),
                    Currency::USD,
                    &free,
                    &limits(),
                    &marks,
                    bars[fri - 1].open_ts_ns,
                )
                .unwrap();
            paper
                .on_market(
                    &MarketEvent::Bar(bars[fri - 1].clone()),
                    &limits(),
                    &marks,
                    bars[fri - 1].close_ts_ns,
                )
                .unwrap();
        }
        let waiting = OrderIntent::Submit {
            client_order_id: "cli-2".into(),
            instrument: ibm.clone(),
            side,
            qty: Qty::new(dec!(10)),
            order_type,
            tif: TimeInForce::Gtc,
        };
        paper
            .submit_for_next_price(
                &waiting,
                px(dec!(100)),
                Currency::USD,
                &free,
                &limits(),
                &marks,
                after(&bars, fri),
            )
            .unwrap();
        paper
            .on_market(
                &MarketEvent::Bar(bars[fri].clone()),
                &limits(),
                &marks,
                bars[fri].close_ts_ns,
            )
            .unwrap();
    };

    for once in [false, true] {
        for (name, side, order_type, hold_first, want_fill) in [
            (
                "stop",
                Side::Sell,
                OrderType::Stop {
                    trigger: px(dec!(90)),
                },
                true,
                Some(px(dec!(80))),
            ),
            (
                "limit",
                Side::Buy,
                OrderType::Limit {
                    price: px(dec!(85)),
                },
                false,
                Some(px(dec!(80))),
            ),
            (
                "stoplimit",
                Side::Sell,
                OrderType::StopLimit {
                    trigger: px(dec!(90)),
                    limit: px(dec!(88)),
                },
                true,
                None,
            ),
        ] {
            let db = Db::new(&format!("holiday-wait-{name}-{once}"));
            seed(&db, side, order_type, hold_first);
            let before_fills = db.fills().len();
            let mut session = Session1::daily(&bars);
            let mon_noon = at("2027-07-05T16:00:00Z");
            if once {
                evenings(&db, &mut session, IDLE, &[mon_noon]).await;
            } else {
                start(
                    &db,
                    &session,
                    IDLE,
                    after(&bars, fri),
                    at("2027-07-06T12:00:00Z"),
                )
                .await;
            }
            // Nothing filled, ended or dropped on the holiday.
            assert_eq!(db.fills().len(), before_fills, "{name} once={once}");
            let open = db.open().open_orders().unwrap();
            assert_eq!(open.len(), 1, "{name} once={once}");
            assert_eq!(open[0].order_type, order_type, "{name} once={once}");

            if once {
                evenings(&db, &mut session, IDLE, &[after(&bars, tue)]).await;
            } else {
                start(
                    &db,
                    &session,
                    IDLE,
                    at("2027-07-06T12:00:00Z"),
                    after(&bars, tue + 1),
                )
                .await;
            }
            match want_fill {
                Some(price) => {
                    let fills = db.fills();
                    assert_eq!(
                        fills.len(),
                        before_fills + 1,
                        "{name} once={once}: {fills:?}"
                    );
                    let last = fills.last().unwrap();
                    assert_eq!(last.client_order_id, "cli-2", "{name} once={once}");
                    assert_eq!(last.fill_price, price, "{name} once={once}");
                    assert_eq!(
                        local_date(&ibm, last.ts_ns),
                        NaiveDate::from_ymd_opt(2027, 7, 6).unwrap(),
                        "{name} once={once}"
                    );
                    assert!(
                        db.open().open_orders().unwrap().is_empty(),
                        "{name} once={once}"
                    );
                }
                None => {
                    assert_eq!(db.fills().len(), before_fills, "{name} once={once}");
                    let waiting = db.open().open_orders().unwrap();
                    assert_eq!(waiting.len(), 1, "{name} once={once}");
                    assert_eq!(
                        waiting[0].order_type,
                        OrderType::Limit {
                            price: px(dec!(88))
                        },
                        "{name} once={once}"
                    );
                }
            }
        }
    }
}

/// Monday 2027-07-05 is in the list as a holiday, and here the market of a share that waits to be sold is open. The
/// strategy trades another one.
#[tokio::test(start_paused = true)]
async fn a_price_opens_a_listed_holiday_for_an_order_of_a_share_that_is_not_traded() {
    let ibm = inst("NYSE:IBM");
    let mut held = us_bars_from("NYSE:IBM", "2027-06-21", 13, &[]);
    let mon = held
        .iter()
        .position(|b| bar_time(SegmentKind::Bars1d, b.open_ts_ns) == "2027-07-05")
        .unwrap();
    for (n, bar) in held.iter_mut().enumerate() {
        let prices = if n == mon {
            [80, 84, 78, 82]
        } else {
            [100, 101, 99, 100]
        };
        [bar.open, bar.high, bar.low, bar.close] = prices.map(|p| px(p.into()));
        bar.volume = dec!(100000000);
    }
    let db = Db::new("holiday-order-of-another");
    let marks = BTreeMap::from([(ibm.clone(), px(dec!(100)))]);
    let mut paper = db.open();
    paper
        .ensure_currency_cash(Money::new(dec!(100000), Currency::USD))
        .unwrap();
    let waiting = OrderIntent::Submit {
        client_order_id: "cli-1".into(),
        instrument: ibm.clone(),
        side: Side::Buy,
        qty: Qty::new(dec!(10)),
        order_type: OrderType::Limit {
            price: px(dec!(90)),
        },
        tif: TimeInForce::Gtc,
    };
    paper
        .submit_for_next_price(
            &waiting,
            px(dec!(100)),
            Currency::USD,
            &CostModel::none(),
            &limits(),
            &marks,
            after(&held, mon - 1),
        )
        .unwrap();
    drop(paper);
    let traded = us_bars_from("NASDAQ:MSFT", "2027-06-21", 13, &[]);
    let mut session = Session1::daily(&traded);
    session.only_held = held.clone();
    let (from, to) = (after(&held, mon - 1) + MINUTE_NS, held[mon].close_ts_ns);
    let never = || -> Box<dyn Strategy> {
        let text = "name = \"never\"\nkind = \"rules\"\norder_qty = \"1\"\nentry = [\"close < 0\"]\nexit = [\"close < 0\"]\n";
        let spec: stockwise_engine::TomlStrategySpec = toml::from_str(text).unwrap();
        spec.build().unwrap()
    };
    let said = session.run(&db, never(), from, to).await;
    let fills = db.fills();
    assert_eq!(fills.len(), 1, "{said:#?}");
    assert_eq!(fills[0].fill_price, px(dec!(80)), "{said:#?}");
    assert!(fills[0].ts_ns < held[mon].open_ts_ns + HOUR_NS, "{said:#?}");
}
