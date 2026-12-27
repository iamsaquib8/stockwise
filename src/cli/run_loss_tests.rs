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
