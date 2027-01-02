//! `run --propose`, with a person who approves while it goes on.

use super::*;
use crate::cli::queue::approve_at;
use stockwise_engine::{TomlStrategySpec, proposal_queue};

fn rules(text: &str) -> Box<dyn Strategy> {
    let text = format!(
        "name = \"three\"\nkind = \"rules\"\nentry = [\"close > 1\"]\nexit = [\"close < 1\"]\n{text}"
    );
    let spec: TomlStrategySpec = toml::from_str(&text).unwrap();
    spec.build().unwrap()
}

fn proposals(db: &Db) -> Vec<Proposal> {
    let path = proposal_queue::path_beside(&db.0.join("paper.db"));
    let queue = ProposalQueue::open_read_only(&path).unwrap().unwrap();
    let mut all = queue.list_read_only(None, 0).unwrap();
    all.reverse();
    all
}

/// Approves each proposal as soon as it is there.
fn approving(db: &Db) -> Meanwhile {
    approving_from(db, 0)
}

/// Approves the proposals that are there at `from_ns` or later.
fn approving_from(db: &Db, from_ns: i64) -> Meanwhile {
    let paper = db.0.join("paper.db");
    Arc::new(move |now_ns| {
        if now_ns >= from_ns {
            approve_all(&paper, &WorkspaceConfig::default(), from_ns).unwrap();
        }
    })
}

/// Approves what is pending in the queue beside `paper`, under the limits of `cfg`: as soon as it was there, or
/// at `from_ns` if that is later.
fn approve_all(paper: &Path, cfg: &WorkspaceConfig, from_ns: i64) -> Result<()> {
    let path = proposal_queue::path_beside(paper);
    let Ok(Some(queue)) = ProposalQueue::open_read_only(&path) else {
        return Ok(());
    };
    for one in queue.list_read_only(Some(ProposalStatus::Pending), 0)? {
        let (prices, now_ns) = (BTreeMap::new(), from_ns.max(one.created_ns + 1));
        let format = OutputFormat::Json;
        approve_at(cfg, &path, paper, &one.id, &prices, now_ns, format)?;
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn approved_orders_trade_as_those_of_a_plain_run() {
    let days = us_days(25);
    let strategy = || rules("order_qty = \"9\"\nexit_after_bars = 3\n");
    let (from, to) = (after(&days, 4), after(&days, 24));
    let plain = Db::new("propose-plain");
    Session1::daily(&days)
        .run(&plain, strategy(), from, to)
        .await;
    // Not the price: the size of an approved order is not held against the traded volume.
    let made = |db: &Db| -> Vec<_> {
        let all = trades(&db.fills(), &days).into_iter();
        all.map(|(bar, side, qty, _, fee)| (bar, side, qty, fee))
            .collect()
    };
    let want = made(&plain);
    assert!(want.len() > 5, "{want:?}");
    // Also in an account that has no cash until the first approval.
    for new in [false, true] {
        let db = Db::new(&format!("propose-approved-{new}"));
        let mut session = Session1::daily(&days);
        session.propose = Some(new);
        session.meanwhile = Some(approving(&db));
        let said = session.run(&db, strategy(), from, to).await;
        assert_eq!(made(&db), want, "{new} {said:#?}");
        // The limits, `compare` and the reports know a strategy's orders by their ids.
        let known = ["three".to_string()].into();
        for fill in db.fills() {
            let id = &fill.client_order_id;
            assert_eq!(waiting::strategy_of(id, &known), Some("three"), "{id}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_signal_that_goes_on_has_one_proposal_to_approve() {
    let days = us_days(6);
    let opens = (0..30).map(|n| days[5].open_ts_ns + n * MINUTE_NS);
    let bars = walk(AAPL, 3, opens, MINUTE_NS);
    let db = Db::new("propose-again");
    let mut session = Session1::daily(&bars);
    session.kind = SegmentKind::Bars1m;
    session.daily = days;
    session.propose = Some(false);
    let (from, to) = (bars[4].close_ts_ns, bars[29].close_ts_ns);
    let said = session
        .run(
            &db,
            rules("size = \"15%\"\n"),
            from + 2 * SECOND_NS,
            to + MINUTE_NS,
        )
        .await;
    let all = proposals(&db);
    assert!(all.len() > 1, "{said:#?}");
    let (last, earlier) = all.split_last().unwrap();
    assert_eq!(last.status, ProposalStatus::Pending);
    for (one, next) in earlier.iter().zip(&all[1..]) {
        assert_eq!(one.status, ProposalStatus::Expired);
        let why = format!("replaced by {}", next.id);
        assert_eq!(one.decision_reason.as_ref(), Some(&why));
    }
}

/// The broker of the start `prefix`, which may trade, and an order that its strategy gives.
fn proposing(db: &Db, prefix: &str) -> RunBroker {
    let mut account = db.open();
    account.begin_currency(Currency::USD).unwrap();
    let names = ("three", db.pauses());
    let risk = fixed(limits());
    let mut broker = RunBroker::new(account, risk, Currency::USD, prefix.into(), names, false);
    broker.propose_queue = Some(proposal_queue::path_beside(&db.0.join("paper.db")));
    broker.trading = true;
    broker.prices.insert(inst(AAPL), px(dec!(180)));
    broker
}

fn order(n: u32, qty: Decimal) -> OrderIntent {
    OrderIntent::Submit {
        client_order_id: format!("three-{n}"),
        instrument: inst(AAPL),
        side: Side::Buy,
        qty: Qty::new(qty),
        order_type: OrderType::Market,
        tif: TimeInForce::Day,
    }
}

#[test]
fn nothing_more_is_proposed_while_an_approved_order_waits() {
    let db = Db::new("propose-waits");
    let mut broker = proposing(&db, "run-1");
    let now_ns = at("2026-12-18T21:00:00Z");
    broker.submit(&order(1, dec!(2)), now_ns).unwrap();
    approve_all(&db.0.join("paper.db"), &WorkspaceConfig::default(), 0).unwrap();
    broker.submit(&order(2, dec!(3)), now_ns + 1).unwrap();
    assert_eq!(broker.staged(), Some("three-1"));
    let all = proposals(&db);
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].execution_order_id.as_deref(), Some("run-1-three-1"));
}

#[test]
fn the_strategy_is_told_which_order_waits() {
    let db = Db::new("propose-which-waits");
    let mut broker = proposing(&db, "run-1");
    let now_ns = at("2026-12-18T21:00:00Z");
    let mut staged = |n, qty| {
        broker
            .submit(&order(n, qty), now_ns + i64::from(n))
            .unwrap();
        broker.staged().map(str::to_string)
    };
    assert_eq!(staged(1, dec!(2)).as_deref(), Some("three-1"));
    assert_eq!(staged(2, dec!(2)).as_deref(), Some("three-1"));
    assert_eq!(staged(3, dec!(3)).as_deref(), Some("three-3"));
    // Refused before it comes to the queue, which still has the one before.
    broker.prices.clear();
    broker.submit(&order(4, dec!(4)), now_ns + 4).unwrap();
    assert_eq!(broker.staged(), None);
}

/// Each start counts the orders anew, so its first one is not the first one of the start before.
#[test]
fn an_order_of_an_earlier_start_is_not_taken_for_one_of_this_start() {
    let db = Db::new("propose-other-start");
    let now_ns = at("2026-12-18T21:00:00Z");
    let mut broker = proposing(&db, "run-1");
    broker.submit(&order(1, dec!(2)), now_ns).unwrap();
    drop(broker);
    let mut broker = proposing(&db, "run-12");
    broker.submit(&order(1, dec!(2)), now_ns + 1).unwrap();
    assert_eq!(broker.staged(), Some("run-1-three-1"));
    // `run --once` goes on with the numbers of the last start.
    broker.resumed = true;
    broker.submit(&order(2, dec!(2)), now_ns + 2).unwrap();
    assert_eq!(broker.staged(), Some("three-1"));
}

/// `bars` with these closes, each of which is the only price of its bar.
fn closing_at(bars: Vec<Bar>, closes: &[i64]) -> Vec<Bar> {
    let bars = bars.into_iter().zip(closes);
    bars.map(|(bar, close)| {
        let price = px(Decimal::from(*close));
        Bar {
            open: price,
            high: price,
            low: price,
            close: price,
            ..bar
        }
    })
    .collect()
}

/// The side of each fill and the number of its bar.
fn filled(db: &Db, bars: &[Bar]) -> Vec<(Side, usize)> {
    let of = |fill: &Fill| bars.iter().rposition(|b| b.open_ts_ns <= fill.ts_ns);
    let fills = db.fills();
    fills.iter().map(|f| (f.side, of(f).unwrap())).collect()
}

fn level(size: &str) -> Box<dyn Strategy> {
    let text = format!(
        "name = \"level\"\nkind = \"rules\"\nentry = [\"close > highest(2)\"]\n\
         exit = [\"close < highest(2) at entry\"]\n{size}\n"
    );
    let spec: TomlStrategySpec = toml::from_str(&text).unwrap();
    spec.build().unwrap()
}

#[tokio::test(start_paused = true)]
async fn an_approved_position_has_the_entry_level_of_a_plain_run() {
    let days = us_days(25);
    let (from, to) = (after(&days, 4), after(&days, 9));
    let plain = Db::new("propose-level-plain");
    Session1::daily(&days)
        .run(&plain, back_below_the_level(), from, to)
        .await;
    let want = filled(&plain, &days);
    let sides: Vec<Side> = want.iter().map(|(side, _)| *side).collect();
    assert_eq!(sides, [Side::Buy, Side::Sell]);

    for restart in [None, Some(7)] {
        let db = Db::new(&format!("propose-level-{restart:?}"));
        let mut session = Session1::daily(&days);
        session.propose = Some(false);
        session.meanwhile = Some(approving(&db));
        let mut start = from;
        if let Some(n) = restart {
            let stop = after(&days, n);
            session.run(&db, back_below_the_level(), from, stop).await;
            start = stop;
        }
        let said = session.run(&db, back_below_the_level(), start, to).await;
        assert_eq!(filled(&db, &days), want, "{restart:?} {said:#?}");
    }
}

/// Three minutes in a row are above the last two, and the level rises with each: 100, 102, 104. The venue is asked
/// once a minute, and so an order is approved a minute after its signal.
const RISING: [i64; 14] = [
    100, 100, 100, 102, 104, 106, 106, 106, 106, 103, 103, 99, 98, 98,
];

fn rising_minutes() -> (Session1, Vec<Bar>) {
    let days = us_days(6);
    let opens = (0..14).map(|n| days[5].open_ts_ns + n * MINUTE_NS);
    let bars = closing_at(walk(AAPL, 3, opens, MINUTE_NS), &RISING);
    let mut session = Session1::daily(&bars);
    session.kind = SegmentKind::Bars1m;
    session.daily = days;
    session.propose = Some(false);
    (session, bars)
}

/// With a fixed number of shares the first proposal stays. A share of the money is another number on each
/// bar, so the last proposal replaces the others.
#[tokio::test(start_paused = true)]
async fn the_level_is_that_of_the_proposal_that_was_approved() {
    for (size, count, sold) in [("order_qty = \"3\"", 1, 13), ("size = \"15%\"", 3, 11)] {
        for restart in [false, true] {
            let (mut session, bars) = rising_minutes();
            let db = Db::new(&format!("propose-rising-{count}-{restart}"));
            let end = |n: usize| bars[n].close_ts_ns + 2 * SECOND_NS;
            session.meanwhile = Some(approving_from(&db, end(5) + 30 * SECOND_NS));
            let mut from = end(2);
            if restart {
                session.run(&db, level(size), from, end(8)).await;
                from = end(8);
            }
            let said = session.run(&db, level(size), from, end(13)).await;
            let want = [(Side::Buy, 7), (Side::Sell, sold)];
            assert_eq!(filled(&db, &bars), want, "{size} {restart} {said:#?}");
            let bought = proposals(&db).into_iter().filter(|p| p.side == Side::Buy);
            assert_eq!(bought.count(), count);
        }
    }
}

/// The second start knows fewer bars, so it counts its orders from another one.
#[tokio::test(start_paused = true)]
async fn a_proposal_of_an_earlier_start_keeps_its_level() {
    let closes = [100, 100, 102, 100, 100, 103, 103, 104, 99, 98, 98];
    let days = closing_at(us_days(11), &closes);
    let db = Db::new("propose-earlier-start");
    let mut session = Session1::daily(&days);
    session.propose = Some(false);
    let noon = after(&days, 5) + HOUR_NS;
    session
        .run(&db, level("order_qty = \"3\""), after(&days, 4), noon)
        .await;
    assert_eq!(proposals(&db).len(), 1);
    assert!(db.fills().is_empty());

    let mut session = Session1::daily(&days[3..]);
    session.propose = Some(false);
    session.meanwhile = Some(approving_from(&db, noon + HOUR_NS));
    let said = session
        .run(&db, level("order_qty = \"3\""), noon, after(&days, 10))
        .await;
    let want = [(Side::Buy, 6), (Side::Sell, 9)];
    assert_eq!(filled(&db, &days), want, "{said:#?}");
}

/// The account refuses the order at first. The next try has a longer id.
#[tokio::test(start_paused = true)]
async fn an_order_that_was_approved_at_the_second_try_has_its_level() {
    let (mut session, bars) = rising_minutes();
    let db = Db::new("propose-second-try");
    let (from, to) = (bars[2].close_ts_ns, bars[13].close_ts_ns);
    let paper = db.0.join("paper.db");
    let refused = std::sync::atomic::AtomicBool::new(false);
    session.meanwhile = Some(Arc::new(move |_| {
        let mut cfg = WorkspaceConfig::default();
        if !refused.load(std::sync::atomic::Ordering::Relaxed) {
            cfg.risk.max_order_notional = dec!(1);
        }
        if approve_all(&paper, &cfg, 0).is_err() {
            refused.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }));
    let strategy = level("order_qty = \"3\"");
    let said = session
        .run(&db, strategy, from + 2 * SECOND_NS, to + 2 * SECOND_NS)
        .await;
    assert_eq!(proposals(&db)[0].approval_attempt, 1, "{said:#?}");
    let fills = filled(&db, &bars);
    assert_eq!(fills.last(), Some(&(Side::Sell, 13)), "{fills:?} {said:#?}");
}

/// Each start stages, decides and ends. The approval and the fill come between two of them.
#[tokio::test(start_paused = true)]
async fn run_once_knows_the_level_of_a_proposal_that_was_approved_after_it() {
    let closes = [100, 100, 100, 100, 100, 103, 103, 104, 99, 98, 98];
    let days = closing_at(us_days(11), &closes);
    let trade = async |db: &Db, propose: bool| {
        let mut session = Session1::daily(&days);
        session.once = true;
        session.propose = propose.then_some(false);
        let mut said = Vec::new();
        for n in 4..11 {
            let from = after(&days, n);
            let strategy = level("order_qty = \"3\"");
            said.extend(session.run(db, strategy, from, from + 5 * HOUR_NS).await);
            approve_all(&db.0.join("paper.db"), &WorkspaceConfig::default(), 0).unwrap();
        }
        said
    };
    let plain = Db::new("propose-once-plain");
    trade(&plain, false).await;
    let want = [(Side::Buy, 6), (Side::Sell, 9)];
    assert_eq!(filled(&plain, &days), want);
    let db = Db::new("propose-once");
    let said = trade(&db, true).await;
    assert_eq!(filled(&db, &days), want, "{said:#?}");
}

/// The second evening comes sooner than a day after the first, whose proposal still waits. So the level is that of the
/// first evening, 100 and not 103, and only what `run --once` saves has it: the fill comes two days later.
#[tokio::test(start_paused = true)]
async fn run_once_saves_the_level_of_a_proposal_that_waits_for_days() {
    let closes = [100, 100, 100, 100, 100, 103, 104, 104, 102, 99, 98];
    let days = closing_at(us_days(11), &closes);
    let db = Db::new("propose-once-waits");
    let mut session = Session1::daily(&days);
    session.once = true;
    session.propose = Some(false);
    let mut said = Vec::new();
    for n in 4..11 {
        let from = after(&days, n) + if n == 5 { 6 * HOUR_NS } else { 0 };
        let strategy = level("order_qty = \"3\"");
        said.extend(session.run(&db, strategy, from, from + 5 * HOUR_NS).await);
        if n > 5 {
            approve_all(&db.0.join("paper.db"), &WorkspaceConfig::default(), from).unwrap();
        }
    }
    let want = [(Side::Buy, 7), (Side::Sell, 10)];
    assert_eq!(filled(&db, &days), want, "{said:#?}");
}
