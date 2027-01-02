//! `run` and `run --once` while the strategy is paused.

use super::*;

const PAUSED_BUY: &str = "refused: the strategy is paused";

fn count(said: &[String], text: &str) -> usize {
    said.iter().filter(|line| line.contains(text)).count()
}

/// Days, and the first purchase and sale of [`sma`] on them. Both fill at the open of their bar.
fn bought_and_sold() -> (Vec<Bar>, usize, usize) {
    let days = us_days(40);
    let want = backtest(sma(), &days);
    let bar = |n: usize| days.iter().position(|b| b.open_ts_ns == want[n].0).unwrap();
    assert_eq!((want[0].1, want[1].1), (Side::Buy, Side::Sell));
    assert!(want.len() > 3, "{want:?}");
    let (buy, sell) = (bar(0), bar(1));
    assert!(sell > buy + 1);
    (days, buy, sell)
}

#[tokio::test(start_paused = true)]
async fn a_paused_strategy_buys_nothing_and_goes_on_at_its_next_signal() {
    let (days, _, sell) = bought_and_sold();
    let want = backtest(sma(), &days);
    let session = Session1::daily(&days);
    let db = Db::new("pause-buy");
    db.pauses().pause("sma", 1).unwrap();
    let said = session
        .run(&db, sma(), after(&days, 5), after(&days, sell))
        .await;
    assert_eq!(db.fills(), [], "{said:#?}");
    assert_eq!(count(&said, PAUSED_BUY), 1, "{said:#?}");
    assert_eq!(count(&said, "warning: `sma` is paused. It buys nothing"), 1);

    // The purchase it missed is not made up for. Everything after is as in the backtest.
    assert!(db.pauses().resume("sma", 2).unwrap());
    let said = session
        .run(&db, sma(), after(&days, sell), after(&days, days.len() - 1))
        .await;
    assert_eq!(trades(&db.fills(), &days), want[2..], "{said:#?}");
    assert_eq!(count(&said, "paused"), 0, "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn a_paused_strategy_still_sells_also_after_a_restart() {
    let (days, buy, sell) = bought_and_sold();
    let want = backtest(sma(), &days);
    let session = Session1::daily(&days);
    let db = Db::new("pause-sell");
    let running = session.run(&db, sma(), after(&days, 5), after(&days, buy + 1));
    // While `run` is on, and long after the purchase has filled.
    let pausing = async {
        let wait = after(&days, buy) - after(&days, 5);
        tokio::time::sleep(Duration::from_nanos(wait.unsigned_abs())).await;
        db.pauses().pause("sma", 1).unwrap();
    };
    let (said, ()) = tokio::join!(running, pausing);
    assert_eq!(count(&said, "warning: `sma` is paused"), 1, "{said:#?}");
    let last = after(&days, days.len() - 1);
    let said = session.run(&db, sma(), after(&days, buy + 1), last).await;
    assert_eq!(trades(&db.fills(), &days), want[..2], "{said:#?}");
    assert!(sell < days.len() - 1);
    // Later purchases are each named once.
    let buys = want[2..].iter().filter(|t| t.1 == Side::Buy).count();
    assert!(count(&said, PAUSED_BUY) >= buys && buys > 0, "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn the_stop_of_a_paused_strategy_works() {
    let days = us_days(40);
    let want = backtest(trailing(), &days);
    let bar = days.iter().position(|b| b.open_ts_ns == want[0].0).unwrap();
    let db = Db::new("pause-stop");
    let session = Session1::daily(&days);
    session
        .run(&db, trailing(), after(&days, 5), after(&days, bar))
        .await;
    db.pauses().pause("sma", 1).unwrap();
    let last = after(&days, days.len() - 1);
    let said = session.run(&db, trailing(), after(&days, bar), last).await;
    assert_eq!(trades(&db.fills(), &days), want[..2], "{said:#?}");
    let sold = db.fills()[1].client_order_id.clone();
    assert!(sold.contains("-stop-"), "{sold}");
}

/// The purchase was placed after the close and waits for the next open when the pause comes.
#[tokio::test(start_paused = true)]
async fn a_waiting_purchase_ends_with_the_pause() {
    let (days, buy, sell) = bought_and_sold();
    // Who ends it: `run` itself, the command while `run` is on, or the command while it is off.
    for by in ["run", "command", "off"] {
        let db = Db::new(&format!("pause-waits-{by}"));
        let session = Session1::daily(&days);
        let pause = || {
            db.pauses().pause("sma", 1).unwrap();
            let mut paper = db.open();
            assert_eq!(paper.open_orders().unwrap().len(), 1, "{by}");
            if by != "run" {
                let own = |id: &str| pause::is_purchase_of("sma", id);
                let ended = paper.cancel_opening_buys(own).unwrap();
                assert_eq!(ended.len(), 1, "{by}");
                db.pauses().note_ended("sma", &ended).unwrap();
            }
        };
        let (from, decided) = (after(&days, 5), after(&days, buy - 1) + HOUR_NS);
        let last = after(&days, sell);
        let said = if by == "off" {
            session.run(&db, sma(), from, decided).await;
            pause();
            session.run(&db, sma(), decided, last).await
        } else {
            let pausing = async {
                let wait = (decided - from).unsigned_abs();
                tokio::time::sleep(Duration::from_nanos(wait)).await;
                pause();
            };
            tokio::join!(session.run(&db, sma(), from, last), pausing).0
        };
        assert_eq!(db.fills(), [], "{by}: {said:#?}");
        assert!(db.open().open_orders().unwrap().is_empty());
        let told = count(
            &said,
            "note: BUY 3 AAPL was cancelled, because the strategy is paused",
        );
        assert_eq!(told, usize::from(by == "run"), "{by}: {said:#?}");
    }
}

#[tokio::test(start_paused = true)]
async fn only_the_strategy_with_that_name_is_paused_and_a_sale_that_waits_fills() {
    let (days, _, sell) = bought_and_sold();
    let want = backtest(sma(), &days);
    let db = Db::new("pause-other");
    let session = Session1::daily(&days);
    db.pauses().pause("sma-2", 1).unwrap();
    let said = session
        .run(
            &db,
            sma(),
            after(&days, 5),
            after(&days, sell - 1) + HOUR_NS,
        )
        .await;
    assert_eq!(trades(&db.fills(), &days), want[..1], "{said:#?}");
    assert_eq!(count(&said, "paused"), 0, "{said:#?}");
    let waits = db.open().open_orders().unwrap();
    assert_eq!((waits.len(), waits[0].side), (1, Side::Sell));
    db.pauses().pause("sma", 1).unwrap();
    session
        .run(
            &db,
            sma(),
            after(&days, sell - 1) + HOUR_NS,
            after(&days, sell),
        )
        .await;
    assert_eq!(trades(&db.fills(), &days), want[..2]);
}

#[tokio::test(start_paused = true)]
async fn nobody_buys_while_the_list_of_pauses_cannot_be_read() {
    let (days, buy, sell) = bought_and_sold();
    let want = backtest(sma(), &days);
    let session = Session1::daily(&days);
    let newer = r#"{"format": 2, "strategies": {}}"#;
    for (n, text) in ["{\"form", newer].into_iter().enumerate() {
        let db = Db::new(&format!("pause-damaged-{n}"));
        let file = db.0.join("paused.json");
        db.open();
        std::fs::write(&file, text).unwrap();
        let said = session
            .run(&db, sma(), after(&days, 5), after(&days, buy))
            .await;
        assert_eq!(db.fills(), [], "{said:#?}");
        assert_eq!(count(&said, "warning: nothing is bought: "), 1, "{said:#?}");

        // What it holds is sold all the same.
        std::fs::remove_file(&file).unwrap();
        let db = Db::new(&format!("pause-damaged-later-{n}"));
        session
            .run(&db, sma(), after(&days, 5), after(&days, buy))
            .await;
        std::fs::write(db.0.join("paused.json"), text).unwrap();
        session
            .run(&db, sma(), after(&days, buy), after(&days, sell))
            .await;
        assert_eq!(trades(&db.fills(), &days), want[..2]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_pause_and_its_end_leave_the_kill_switch_alone() {
    let (days, buy, _) = bought_and_sold();
    let mut session = Session1::daily(&days);
    session.risk = Some(Arc::new(|| {
        Ok(RiskLimits {
            kill_switch_armed: true,
            ..limits()
        })
    }));
    for paused in [true, false] {
        let db = Db::new(&format!("pause-kill-{paused}"));
        db.pauses().pause("sma", 1).unwrap();
        if !paused {
            db.pauses().resume("sma", 2).unwrap();
        }
        let said = session
            .run(&db, sma(), after(&days, 5), after(&days, buy))
            .await;
        assert_eq!(db.fills(), [], "{said:#?}");
        assert_eq!(count(&said, PAUSED_BUY), usize::from(paused), "{said:#?}");
        let stopped = said
            .iter()
            .filter(|s| s.contains("refused: ") && s.contains("kill"));
        assert_eq!(stopped.count(), usize::from(!paused), "{said:#?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_paused_basket_keeps_its_shares_and_rebalances_afterwards() {
    let (days, bars) = (us_days(25), two_shares());
    let mut session = Session1::daily(&bars);
    session.basket = true;
    let db = Db::new("pause-basket");
    db.pauses().pause("basket", 1).unwrap();
    let said = session
        .run(&db, basket(), after(&days, 9), after(&days, 12))
        .await;
    assert_eq!(db.fills(), [], "{said:#?}");
    assert!(db.open().open_orders().unwrap().is_empty());
    assert_eq!(
        count(&said, "is paused. It does not rebalance"),
        1,
        "{said:#?}"
    );

    // The rebalance is still due.
    db.pauses().resume("basket", 2).unwrap();
    let said = session
        .run(&db, basket(), after(&days, 12), after(&days, 15))
        .await;
    assert_eq!(db.fills().len(), 2, "{said:#?}");

    // One share left the weights of the file: a paused basket does not even sell it.
    db.pauses().pause("basket", 3).unwrap();
    let text = "name = \"basket\"\nkind = \"rebalance\"\nevery = \"quarter\"\n\
                [weights]\nAAPL = \"1%\"\nMSFT = \"15%\"\n";
    let changed = || {
        let spec: stockwise_engine::TomlStrategySpec = toml::from_str(text).unwrap();
        let spec = spec.with_symbols(&[inst(AAPL), inst("MSFT")]);
        spec.build().unwrap()
    };
    session
        .run(&db, changed(), after(&days, 15), after(&days, 18))
        .await;
    assert_eq!(db.fills().len(), 2);
    db.pauses().resume("basket", 4).unwrap();
    session
        .run(&db, changed(), after(&days, 18), after(&days, 21))
        .await;
    assert_eq!(db.fills()[2].side, Side::Sell);
}

#[tokio::test(start_paused = true)]
async fn a_pause_during_a_run_stops_a_basket_and_ends_its_waiting_purchases() {
    let (days, bars) = (us_days(25), two_shares());
    let mut session = Session1::daily(&bars);
    session.basket = true;
    let db = Db::new("pause-basket-on");
    let (from, last) = (after(&days, 9), after(&days, 14));
    let decided = after(&days, 10) + HOUR_NS;
    let pausing = async {
        let wait = (decided - from).unsigned_abs();
        tokio::time::sleep(Duration::from_nanos(wait)).await;
        assert_eq!(db.open().open_orders().unwrap().len(), 2);
        db.pauses().pause("basket", 1).unwrap();
    };
    let (said, ()) = tokio::join!(session.run(&db, basket(), from, last), pausing);
    assert_eq!(db.fills(), [], "{said:#?}");
    assert!(db.open().open_orders().unwrap().is_empty());
    assert_eq!(count(&said, "was cancelled, because"), 2, "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn run_once_keeps_to_the_pause_and_still_sells() {
    let (days, buy, sell) = bought_and_sold();
    let want = backtest(sma(), &days);
    for bought in [false, true] {
        let mut session = Session1::daily(&days);
        session.once = true;
        let db = Db::new(&format!("pause-once-{bought}"));
        let mut said = Vec::new();
        for day in 5..=sell {
            // The purchase of the day before fills in the start of that evening.
            if day == if bought { buy + 1 } else { 5 } {
                db.pauses().pause("sma", 1).unwrap();
            }
            let evening = after(&days, day) + HOUR_NS;
            said.extend(
                session
                    .run(&db, sma(), evening, evening + 2 * HOUR_NS)
                    .await,
            );
        }
        let expected = if bought { &want[..2] } else { &[] };
        assert_eq!(trades(&db.fills(), &days), expected, "{said:#?}");
        assert_eq!(count(&said, PAUSED_BUY), usize::from(!bought), "{said:#?}");
    }
}

/// The pause was saved and the order not cancelled, for example because the command was interrupted.
#[tokio::test(start_paused = true)]
async fn a_purchase_that_waits_does_not_fill_at_the_first_start_after_a_pause() {
    let (days, buy, sell) = bought_and_sold();
    for once in [false, true] {
        let db = Db::new(&format!("pause-start-{once}"));
        let mut session = Session1::daily(&days);
        session.once = once;
        let evening = after(&days, buy - 1) + HOUR_NS;
        let from = if once { evening } else { after(&days, 5) };
        session.run(&db, sma(), from, evening + 2 * HOUR_NS).await;
        assert_eq!(db.open().open_orders().unwrap().len(), 1);
        db.pauses().pause("sma", 1).unwrap();
        // The next start comes when the market has opened: the first thing it does is to fill what waits.
        let late = days[buy].open_ts_ns + 2 * HOUR_NS;
        let said = session.run(&db, sma(), late, after(&days, sell - 1)).await;
        assert_eq!(db.fills(), [], "{once}: {said:#?}");
        assert_eq!(
            count(&said, "note: BUY 3 AAPL was cancelled"),
            1,
            "{said:#?}"
        );
    }
}

/// Another program can hold the file for a moment. The purchase waits meanwhile, and is not lost.
#[tokio::test(start_paused = true)]
async fn a_waiting_purchase_outlives_a_list_that_cannot_be_read_for_a_while() {
    let (days, buy, _) = bought_and_sold();
    let want = backtest(sma(), &days);
    let session = Session1::daily(&days);
    let open = days[buy].open_ts_ns;
    // While `run` is on, and for a `run` that is started meanwhile.
    for restarted in [false, true] {
        let db = Db::new(&format!("pause-unread-{restarted}"));
        db.open();
        let file = db.0.join("paused.json");
        let first = after(&days, 5);
        let start = if restarted {
            session.run(&db, sma(), first, open - HOUR_NS).await;
            std::fs::write(&file, "{\"form").unwrap();
            open + 2 * MINUTE_NS
        } else {
            first
        };
        let pass = async |from: i64, to: i64| {
            tokio::time::sleep(Duration::from_nanos((to - from).unsigned_abs())).await;
        };
        let holding = async {
            if !restarted {
                pass(start, open - HOUR_NS).await;
                std::fs::write(&file, "{\"form").unwrap();
                pass(open - HOUR_NS, open + 2 * MINUTE_NS).await;
            }
            pass(open + 2 * MINUTE_NS, open + 10 * MINUTE_NS).await;
            assert_eq!(db.fills(), [], "it filled while nobody knew");
            assert_eq!(db.open().open_orders().unwrap().len(), 1);
            std::fs::remove_file(&file).unwrap();
        };
        let (said, ()) = tokio::join!(session.run(&db, sma(), start, after(&days, buy)), holding);
        let filled = trades(&db.fills(), &days);
        assert_eq!(filled.len(), 1, "{restarted}: {said:#?}");
        assert_eq!(
            (filled[0].0, filled[0].1, filled[0].2),
            (want[0].0, want[0].1, want[0].2)
        );
        assert_eq!(count(&said, "note: `sma` can buy again"), 1, "{said:#?}");
    }
}

/// Paused and let go on overnight, while no price came: `run` sees no pause, and its orders are gone.
#[tokio::test(start_paused = true)]
async fn a_basket_buys_again_after_a_pause_that_run_did_not_see() {
    let (days, bars) = (us_days(25), two_shares());
    for once in [false, true] {
        let mut session = Session1::daily(&bars);
        session.basket = true;
        session.once = once;
        let db = Db::new(&format!("pause-unseen-{once}"));
        let from = after(&days, 9);
        let decided = after(&days, 10) + 2 * HOUR_NS;
        let cancel = || {
            let mut paper = db.open();
            let waiting = paper.open_orders().unwrap();
            assert_eq!(waiting.len(), 2);
            db.pauses().pause("basket", 1).unwrap();
            for order in waiting {
                paper.cancel_order(&order.client_order_id).unwrap();
            }
            db.pauses().resume("basket", 2).unwrap();
        };
        let said = if once {
            let evening = after(&days, 10) + HOUR_NS;
            session.run(&db, basket(), evening, decided).await;
            cancel();
            let mut said = Vec::new();
            for day in 11..=14 {
                let evening = after(&days, day) + HOUR_NS;
                said.extend(session.run(&db, basket(), evening, evening + HOUR_NS).await);
            }
            said
        } else {
            let pausing = async {
                let wait = (decided - from).unsigned_abs();
                tokio::time::sleep(Duration::from_nanos(wait)).await;
                cancel();
            };
            tokio::join!(session.run(&db, basket(), from, after(&days, 14)), pausing).0
        };
        assert_eq!(db.fills().len(), 2, "{once}: {said:#?}");
    }
}

/// The first look at the account asks for the prices that a waiting purchase missed. Meanwhile the strategy is
/// paused, or the list of pauses breaks.
#[tokio::test(start_paused = true)]
async fn a_pause_that_comes_while_prices_are_asked_for_counts_too() {
    let (days, buy, _) = bought_and_sold();
    for breaks in [false, true] {
        let db = Db::new(&format!("pause-meanwhile-{breaks}"));
        let mut session = Session1::daily(&days);
        let evening = after(&days, buy - 1) + HOUR_NS;
        session.run(&db, sma(), after(&days, 5), evening).await;
        let pauses = db.pauses();
        session.meanwhile = Some(Arc::new(move |_| {
            if breaks {
                std::fs::write(pauses.path(), "{\"form").unwrap();
            } else {
                pauses.pause("sma", 1).unwrap();
            }
        }));
        let late = days[buy].open_ts_ns + 2 * HOUR_NS;
        let said = session.run(&db, sma(), late, late + HOUR_NS).await;
        assert_eq!(db.fills(), [], "{breaks}: {said:#?}");
        let waiting = db.open().open_orders().unwrap().len();
        assert_eq!(waiting, usize::from(breaks), "{said:#?}");
        let told = count(&said, "note: BUY 3 AAPL was cancelled");
        assert_eq!(told, usize::from(!breaks), "{said:#?}");
    }
}

/// The command saves the pause before it cancels the orders. Here `run` looks in between, and the pause is over
/// by then.
#[tokio::test(start_paused = true)]
async fn run_hears_of_orders_that_were_cancelled_after_it_saw_the_pause() {
    let (days, bars) = (us_days(25), two_shares());
    let mut session = Session1::daily(&bars);
    session.basket = true;
    let db = Db::new("pause-between");
    let from = after(&days, 9);
    let decided = after(&days, 10) + 2 * HOUR_NS;
    let pausing = async {
        let wait = (decided - from).unsigned_abs();
        tokio::time::sleep(Duration::from_nanos(wait)).await;
        db.pauses().pause("basket", 1).unwrap();
        db.pauses().resume("basket", 2).unwrap();
        tokio::time::sleep(Duration::from_secs(1_800)).await;
        let own = |id: &str| pause::is_purchase_of("basket", id);
        let ended = db.open().cancel_opening_buys(own).unwrap();
        assert_eq!(ended.len(), 2);
        db.pauses().note_ended("basket", &ended).unwrap();
    };
    let last = after(&days, 14);
    let (said, ()) = tokio::join!(session.run(&db, basket(), from, last), pausing);
    assert_eq!(db.fills().len(), 2, "{said:#?}");
}
