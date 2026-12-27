//! Orders that wait in the paper ledger: how they are stored, shared between processes and filled.

use rusqlite::Connection;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::BTreeMap;
use std::path::PathBuf;
use stockwise_bus::{Clock, WallClock};
use stockwise_engine::{CostModel, EngineError, PaperBackplane, PriceList};
use stockwise_types::{
    Bar, Currency, ExecutionEvent, InstrumentId, MarketEvent, Money, OrderIntent, OrderType, Price,
    Qty, RiskLimits, SessionState, Side, Tick, TimeInForce,
};

use Side::{Buy, Sell};
use TimeInForce::{Day, Fok, Gtc, Ioc};

const DAY_NS: i64 = 86_400 * 1_000_000_000;

struct TempDb(PathBuf);

impl TempDb {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "stockwise_{tag}_{}_{}",
            std::process::id(),
            WallClock::new().now_ns()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> PathBuf {
        self.0.join("paper.db")
    }

    fn open(&self) -> PaperBackplane {
        PaperBackplane::open(&self.path()).unwrap()
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn px(v: Decimal) -> Price {
    Price::try_new(v).unwrap()
}

fn limit(v: Decimal) -> OrderType {
    OrderType::Limit { price: px(v) }
}

fn inst(raw: &str) -> InstrumentId {
    raw.parse().unwrap()
}

fn risk() -> RiskLimits {
    RiskLimits {
        max_order_notional: dec!(50000),
        max_position_weight_pct: dec!(100),
        max_daily_loss: dec!(10000),
        kill_switch_armed: false,
    }
}

fn tick(symbol: &str, ts_ns: i64, last: Decimal) -> MarketEvent {
    MarketEvent::Tick(Tick {
        instrument: inst(symbol),
        ts_ns,
        last: px(last),
        size: Qty::new(dec!(1)),
        bid: None,
        ask: None,
        session: SessionState::Regular,
    })
}

fn bar(symbol: &str, day: i64, ohlc: [Decimal; 4]) -> MarketEvent {
    let [open, high, low, close] = ohlc.map(px);
    MarketEvent::Bar(Bar {
        instrument: inst(symbol),
        open_ts_ns: day * DAY_NS,
        close_ts_ns: (day + 1) * DAY_NS - 1,
        open,
        high,
        low,
        close,
        volume: dec!(1000),
    })
}

fn order(
    symbol: &str,
    id: &str,
    side: Side,
    qty: Decimal,
    order_type: OrderType,
    tif: TimeInForce,
) -> OrderIntent {
    OrderIntent::Submit {
        client_order_id: id.into(),
        instrument: inst(symbol),
        side,
        qty: Qty::new(qty),
        order_type,
        tif,
    }
}

fn funded(paper: &mut PaperBackplane) {
    paper
        .deposit(Money::new(dec!(100000), Currency::USD))
        .unwrap();
}

/// Send an order with a fetched price, without costs, as the CLI does.
fn send(paper: &mut PaperBackplane, order: &OrderIntent, price: Decimal) -> ExecutionEvent {
    let free = CostModel::none();
    paper
        .execute_order(order, px(price), Currency::USD, &free, &risk())
        .unwrap()
}

/// Send a price of now or later to the waiting orders.
fn price(paper: &mut PaperBackplane, event: &MarketEvent) -> Vec<ExecutionEvent> {
    paper
        .on_market(event, &risk(), &BTreeMap::new(), event.ts_ns())
        .unwrap()
}

fn soon() -> i64 {
    WallClock::new().now_ns() + 1_000_000_000
}

fn open_ids(paper: &PaperBackplane) -> Vec<String> {
    let open = paper.open_orders().unwrap();
    open.into_iter().map(|o| o.client_order_id).collect()
}

/// The tables as version 0 created them.
const V0_SCHEMA: &str = r#"
CREATE TABLE cash (currency TEXT PRIMARY KEY, amount TEXT NOT NULL);
CREATE TABLE orders (
    client_order_id TEXT PRIMARY KEY, venue_order_id TEXT NOT NULL, instrument TEXT NOT NULL,
    side TEXT NOT NULL, qty TEXT NOT NULL, order_type TEXT NOT NULL, tif TEXT NOT NULL,
    status TEXT NOT NULL, ts_ns INTEGER NOT NULL
);
CREATE TABLE fills (
    id INTEGER PRIMARY KEY AUTOINCREMENT, client_order_id TEXT NOT NULL,
    venue_order_id TEXT NOT NULL, instrument TEXT NOT NULL, side TEXT NOT NULL,
    fill_price TEXT NOT NULL, fill_qty TEXT NOT NULL, fee_amount TEXT NOT NULL,
    fee_currency TEXT NOT NULL, ts_ns INTEGER NOT NULL
);
"#;

const INSERT_V0_ORDER: &str = r#"
INSERT INTO orders (client_order_id, venue_order_id, instrument, side, qty, order_type, tif, status, ts_ns)
VALUES (?1, ?2, 'NSE:RELIANCE', 'BUY', '10', '{"Limit":{"price":"1000"}}', ?3, ?4, 5)
"#;

fn user_version(path: &PathBuf) -> i64 {
    Connection::open(path)
        .unwrap()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn an_old_ledger_migrates_and_its_orders_fill_only_on_later_prices() {
    let db = TempDb::new("migrate");
    let old = Connection::open(db.path()).unwrap();
    old.execute_batch(V0_SCHEMA).unwrap();
    old.execute_batch("INSERT INTO cash VALUES ('INR:2', '100000')")
        .unwrap();
    for (id, tif, status) in [
        ("z-first", "\"Gtc\"", "open"),
        ("a-second", "\"Gtc\"", "accepted"),
        ("day", "\"Day\"", "open"),
        ("ioc", "\"Ioc\"", "open"),
        ("done", "\"Gtc\"", "cancelled"),
    ] {
        old.execute(INSERT_V0_ORDER, [id, "paper-1", tif, status])
            .unwrap();
    }
    drop(old);

    let mut paper = db.open();
    assert_eq!(user_version(&db.path()), 7);
    // In the order they were placed. Unfilled Ioc and Day orders should not have been
    // left open.
    assert_eq!(open_ids(&paper), ["z-first", "a-second"]);
    let orders = paper.open_orders().unwrap();
    assert_eq!(orders[0].placed_ns, 5);
    assert_eq!(orders[0].order_type, limit(dec!(1000)));

    // Prices from the past, even from after the order was placed, do not fill them.
    let past = [
        bar("NSE:RELIANCE", 20_000, [dec!(900); 4]),
        tick("NSE:RELIANCE", WallClock::new().now_ns() - 1, dec!(900)),
    ];
    for event in &past {
        assert_eq!(price(&mut paper, event), []);
    }
    drop(paper);
    let mut paper = db.open();
    for event in &past {
        assert_eq!(price(&mut paper, event), []);
    }

    let events = price(&mut paper, &tick("NSE:RELIANCE", soon(), dec!(900)));
    let [
        ExecutionEvent::Filled(first),
        ExecutionEvent::Filled(second),
    ] = &events[..]
    else {
        panic!("expected two fills, got {events:?}");
    };
    assert_eq!(first.client_order_id, "z-first");
    assert_eq!(second.client_order_id, "a-second");
    // Delivery charges on 9000: 9 + 9 STT + 0.2673 + 0.009 + 1.669734 GST + 1.35 stamp = 21.30.
    assert_eq!(first.fee, Money::new(dec!(21.30), Currency::INR));
    assert_eq!(paper.cash_balances().unwrap()[0].amount, dec!(81957.40));

    // An older program still running on the file stores orders without the new columns.
    Connection::open(db.path())
        .unwrap()
        .execute(INSERT_V0_ORDER, ["late", "paper-9", "\"Gtc\"", "open"])
        .unwrap();
    assert_eq!(price(&mut paper, &past[1]), []);
    assert_eq!(
        price(&mut paper, &tick("NSE:RELIANCE", soon(), dec!(900))).len(),
        1
    );
    // Its Day orders are for the day they were placed on.
    Connection::open(db.path())
        .unwrap()
        .execute(INSERT_V0_ORDER, ["late-day", "paper-10", "\"Day\"", "open"])
        .unwrap();
    let events = price(&mut paper, &tick("NSE:RELIANCE", soon(), dec!(900)));
    assert!(
        matches!(events[..], [ExecutionEvent::Cancelled { .. }]),
        "{events:?}"
    );
}

#[test]
fn a_ledger_from_a_newer_version_is_refused_and_left_alone() {
    let db = TempDb::new("newer");
    drop(db.open());
    let raw = Connection::open(db.path()).unwrap();
    raw.execute_batch("PRAGMA user_version = 8; DROP TABLE cash;")
        .unwrap();
    let Err(err) = PaperBackplane::open(&db.path()) else {
        panic!("a newer ledger was opened");
    };
    assert!(matches!(
        err,
        EngineError::NewerPaperLedger {
            found: 8,
            supported: 7
        }
    ));
    assert!(err.to_string().contains("update stockwise"), "{err}");
    let tables: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'cash'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(tables, 0);
}

#[test]
fn processes_opening_an_old_ledger_together_migrate_it_once() {
    let db = TempDb::new("race");
    let raw = Connection::open(db.path()).unwrap();
    raw.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
    raw.execute_batch(V0_SCHEMA).unwrap();
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| db.open());
        }
    });
    assert_eq!(user_version(&db.path()), 7);
}

#[test]
fn processes_creating_an_account_together_wait_for_each_other() {
    for _ in 0..40 {
        let db = TempDb::new("new");
        let start = std::sync::Barrier::new(6);
        std::thread::scope(|s| {
            for _ in 0..6 {
                s.spawn(|| {
                    start.wait();
                    db.open()
                });
            }
        });
        assert_eq!(user_version(&db.path()), 7);
    }
}

/// A copy of an account is a plain file, which the first program that opens it changes to write-ahead logging.
#[test]
fn processes_opening_a_copied_account_together_wait_for_each_other() {
    let old = include_str!("fixtures/paper_format_5.sql");
    for round in 0..40 {
        let db = TempDb::new("copied");
        if round % 2 == 0 {
            drop(db.open());
        } else {
            let raw = Connection::open(db.path()).unwrap();
            raw.execute_batch(old).unwrap();
        }
        let raw = Connection::open(db.path()).unwrap();
        let mode = raw.query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0));
        assert_eq!(mode, Ok("delete".to_string()));
        drop(raw);
        let start = std::sync::Barrier::new(6);
        std::thread::scope(|s| {
            for _ in 0..6 {
                s.spawn(|| {
                    start.wait();
                    db.open()
                });
            }
        });
        assert_eq!(user_version(&db.path()), 7);
    }
}

#[test]
fn processes_seeing_the_same_price_fill_an_order_once() {
    let db = TempDb::new("once");
    let mut first = db.open();
    funded(&mut first);
    let buy = order("ALPACA:AAPL", "buy", Buy, dec!(10), limit(dec!(95)), Gtc);
    assert!(matches!(
        send(&mut first, &buy, dec!(100)),
        ExecutionEvent::Accepted { .. }
    ));
    let event = tick("ALPACA:AAPL", soon(), dec!(90));
    let fills: usize = std::thread::scope(|s| {
        let runs: Vec<_> = (0..8)
            .map(|_| s.spawn(|| price(&mut db.open(), &event).len()))
            .collect();
        runs.into_iter().map(|r| r.join().unwrap()).sum()
    });
    assert_eq!(fills, 1);
    let paper = db.open();
    assert_eq!(paper.recent_fills(10).unwrap().len(), 1);
    assert_eq!(paper.cash_balances().unwrap()[0].amount, dec!(99100));
    assert!(open_ids(&paper).is_empty());
}

#[test]
fn an_order_id_is_used_once() {
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    funded(&mut paper);
    let buy = order("ALPACA:AAPL", "same", Buy, dec!(1), OrderType::Market, Ioc);
    assert!(matches!(
        send(&mut paper, &buy, dec!(100)),
        ExecutionEvent::Filled(_)
    ));
    assert!(matches!(
        send(&mut paper, &buy, dec!(100)),
        ExecutionEvent::Rejected { .. }
    ));
    assert_eq!(paper.recent_fills(10).unwrap().len(), 1);
}

#[test]
fn unfilled_ioc_and_fok_orders_are_cancelled_not_stored_as_open() {
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    funded(&mut paper);
    for (id, tif) in [("ioc", Ioc), ("fok", Fok)] {
        let buy = order("ALPACA:AAPL", id, Buy, dec!(1), limit(dec!(95)), tif);
        assert!(matches!(
            send(&mut paper, &buy, dec!(100)),
            ExecutionEvent::Cancelled { .. }
        ));
    }
    assert!(open_ids(&paper).is_empty());
}

#[test]
fn an_order_decided_on_a_bar_waits_for_the_next_open() {
    let db = TempDb::new("next_open");
    let mut paper = db.open();
    funded(&mut paper);
    let aapl = "ALPACA:AAPL";
    let decided = bar(aapl, 100, [dec!(100); 4]);
    let costs = CostModel::us_zero();
    let sent = paper
        .submit_for_next_price(
            &order(aapl, "buy", Buy, dec!(10), OrderType::Market, Ioc),
            px(dec!(100)),
            Currency::USD,
            &costs,
            &risk(),
            &BTreeMap::new(),
            decided.ts_ns(),
        )
        .unwrap();
    assert!(matches!(sent, ExecutionEvent::Accepted { .. }));
    // The bar it was decided on arrives again, for example from a second process.
    assert_eq!(price(&mut paper, &decided), []);
    drop(paper);

    let next = bar(aapl, 101, [dec!(110), dec!(120), dec!(105), dec!(115)]);
    let events = price(&mut db.open(), &next);
    let [ExecutionEvent::Filled(fill)] = &events[..] else {
        panic!("expected a fill, got {events:?}");
    };
    // 110 plus the 5 basis points of slippage the order was sent with.
    assert_eq!(fill.fill_price.as_decimal(), dec!(110.055));
    assert_eq!(fill.ts_ns, 101 * DAY_NS);
}

#[test]
fn a_triggered_stop_limit_and_an_amend_survive_a_restart() {
    let db = TempDb::new("restart");
    let mut paper = db.open();
    funded(&mut paper);
    let aapl = "ALPACA:AAPL";
    let stop_limit = OrderType::StopLimit {
        trigger: px(dec!(105)),
        limit: px(dec!(106)),
    };
    let buy = order(aapl, "sl", Buy, dec!(10), stop_limit, Gtc);
    send(&mut paper, &buy, dec!(100));
    // Jumps over the limit: triggered, but too expensive.
    assert_eq!(price(&mut paper, &tick(aapl, soon(), dec!(110))), []);
    drop(paper);

    let mut paper = db.open();
    assert_eq!(paper.open_orders().unwrap()[0].order_type, limit(dec!(106)));
    let amend = OrderIntent::Amend {
        client_order_id: "sl".into(),
        instrument: inst(aapl),
        new_qty: Some(Qty::new(dec!(4))),
        new_limit: Some(px(dec!(104))),
    };
    send(&mut paper, &amend, dec!(110));
    drop(paper);

    let mut paper = db.open();
    assert_eq!(price(&mut paper, &tick(aapl, soon(), dec!(105))), []);
    let events = price(&mut paper, &tick(aapl, soon(), dec!(103)));
    let [ExecutionEvent::Filled(fill)] = &events[..] else {
        panic!("expected a fill, got {events:?}");
    };
    assert_eq!(fill.fill_qty.as_decimal(), dec!(4));
    assert_eq!(fill.fill_price.as_decimal(), dec!(103));
}

#[test]
fn day_orders_in_the_ledger_end_after_their_first_day_with_prices() {
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    funded(&mut paper);
    let aapl = "ALPACA:AAPL";
    let buy = order(aapl, "day", Buy, dec!(1), limit(dec!(90)), Day);
    send(&mut paper, &buy, dec!(100));
    // Nothing for three days, as over a long weekend, then a day of prices.
    let monday = (soon() / DAY_NS + 3) * DAY_NS;
    assert_eq!(price(&mut paper, &tick(aapl, monday, dec!(100))), []);
    assert_eq!(
        price(&mut paper, &tick(aapl, monday + DAY_NS / 2, dec!(99))),
        []
    );
    let events = price(&mut paper, &tick(aapl, monday + DAY_NS, dec!(80)));
    assert!(matches!(events[..], [ExecutionEvent::Cancelled { .. }]));
    assert!(open_ids(&paper).is_empty());
}

#[test]
fn an_armed_kill_switch_cancels_waiting_entries_and_lets_exits_fill() {
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    funded(&mut paper);
    let aapl = "ALPACA:AAPL";
    let entry = order(aapl, "hold", Buy, dec!(10), OrderType::Market, Ioc);
    send(&mut paper, &entry, dec!(100));
    let add = order(aapl, "add", Buy, dec!(1), limit(dec!(95)), Gtc);
    let stop = OrderType::Stop {
        trigger: px(dec!(95)),
    };
    let exit = order(aapl, "exit", Sell, dec!(10), stop, Gtc);
    send(&mut paper, &add, dec!(100));
    send(&mut paper, &exit, dec!(100));

    let mut armed = risk();
    armed.kill_switch_armed = true;
    let event = tick(aapl, soon(), dec!(94));
    let events = paper
        .on_market(&event, &armed, &BTreeMap::new(), event.ts_ns())
        .unwrap();
    assert!(
        matches!(&events[..], [ExecutionEvent::Cancelled { client_order_id }, ExecutionEvent::Filled(f)]
            if client_order_id == "add" && f.client_order_id == "exit"),
        "{events:?}"
    );
}

#[test]
fn a_holding_without_a_price_delays_new_risk_but_not_an_exit() {
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    funded(&mut paper);
    let (aapl, msft) = ("ALPACA:AAPL", "ALPACA:MSFT");
    let marks = BTreeMap::from([(inst(msft), px(dec!(400)))]);
    let free = CostModel::none();
    for o in [
        order(msft, "msft", Buy, dec!(1), OrderType::Market, Ioc),
        order(aapl, "aapl", Buy, dec!(5), OrderType::Market, Ioc),
        order(aapl, "add", Buy, dec!(1), limit(dec!(95)), Gtc),
        order(
            aapl,
            "exit",
            Sell,
            dec!(5),
            OrderType::Stop {
                trigger: px(dec!(95)),
            },
            Gtc,
        ),
    ] {
        paper
            .execute_order_with_marks(&o, px(dec!(100)), Currency::USD, &free, &risk(), &marks)
            .unwrap();
    }
    let events = price(&mut paper, &tick(aapl, soon(), dec!(94)));
    assert!(matches!(&events[..], [ExecutionEvent::Filled(f)] if f.client_order_id == "exit"));
    assert_eq!(open_ids(&paper), ["add"]);
    let event = tick(aapl, soon(), dec!(94));
    let events = paper
        .on_market(&event, &risk(), &marks, event.ts_ns())
        .unwrap();
    assert!(matches!(&events[..], [ExecutionEvent::Filled(f)] if f.client_order_id == "add"));
}

#[test]
fn shorts_are_allowed_until_they_are_turned_off() {
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    funded(&mut paper);
    let sell = |id| order("ALPACA:AAPL", id, Sell, dec!(1), OrderType::Market, Ioc);
    assert!(matches!(
        send(&mut paper, &sell("s1"), dec!(100)),
        ExecutionEvent::Filled(_)
    ));
    paper.set_allow_short(false);
    assert!(matches!(
        send(&mut paper, &sell("s2"), dec!(100)),
        ExecutionEvent::Rejected { reason, .. } if reason == "short selling disabled"
    ));
}

#[test]
fn whether_the_limits_were_applied_survives_a_restart() {
    let db = TempDb::new("limits");
    let aapl = "ALPACA:AAPL";
    let mut small = risk();
    small.max_order_notional = dec!(10000);
    let free = CostModel::none();
    let send = |paper: &mut PaperBackplane, o: &OrderIntent, price| {
        paper
            .execute_order(o, px(price), Currency::USD, &free, &small)
            .unwrap()
    };
    let meet = |event: &MarketEvent| {
        db.open()
            .on_market(event, &small, &BTreeMap::new(), event.ts_ns())
            .unwrap()
    };
    let mut paper = db.open();
    funded(&mut paper);
    for id in ["buy-1", "buy-2"] {
        let buy = order(aapl, id, Buy, dec!(100), OrderType::Market, Ioc);
        send(&mut paper, &buy, dec!(100));
    }
    let stop = |v| OrderType::Stop { trigger: px(v) };
    let exit = order(aapl, "exit", Sell, dec!(200), stop(dec!(90)), Gtc);
    assert!(matches!(
        send(&mut paper, &exit, dec!(100)),
        ExecutionEvent::Accepted { .. }
    ));
    let half = order(aapl, "half", Sell, dec!(100), OrderType::Market, Ioc);
    send(&mut paper, &half, dec!(100));
    drop(paper);

    // Placed for 200 units, the exit finds only 100. All 200 would sell 17,800.
    let events = meet(&tick(aapl, soon(), dec!(89)));
    assert!(
        matches!(&events[..], [ExecutionEvent::Filled(f), ExecutionEvent::Rejected { reason, .. }]
            if f.fill_qty.as_decimal() == dec!(100) && reason.contains("order notional 17800")),
        "{events:?}"
    );
    let mut paper = db.open();
    assert!(paper.positions().unwrap().is_empty() && open_ids(&paper).is_empty());
    let status: String = Connection::open(db.path())
        .unwrap()
        .query_row(
            "SELECT status FROM orders WHERE client_order_id = 'exit'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "rejected");

    // An entry that passed the limits is not refused for a gap.
    let entry = order(aapl, "entry", Buy, dec!(100), stop(dec!(100)), Gtc);
    send(&mut paper, &entry, dec!(99));
    drop(paper);
    let events = meet(&tick(aapl, soon(), dec!(101)));
    assert!(
        matches!(&events[..], [ExecutionEvent::Filled(_)]),
        "{events:?}"
    );
}

#[test]
fn a_missing_price_ends_one_shot_orders_and_keeps_a_stop_limit_triggered() {
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    funded(&mut paper);
    let (aapl, msft) = ("ALPACA:AAPL", "ALPACA:MSFT");
    let marks = BTreeMap::from([(inst(msft), px(dec!(400)))]);
    let free = CostModel::none();
    let hold = order(msft, "msft", Buy, dec!(1), OrderType::Market, Ioc);
    send(&mut paper, &hold, dec!(400));
    let hold = order(aapl, "aapl", Buy, dec!(5), OrderType::Market, Ioc);
    paper
        .execute_order_with_marks(&hold, px(dec!(90)), Currency::USD, &free, &risk(), &marks)
        .unwrap();
    let stop_limit = OrderType::StopLimit {
        trigger: px(dec!(95)),
        limit: px(dec!(97)),
    };
    let stop = OrderType::Stop {
        trigger: px(dec!(80)),
    };
    let now = WallClock::new().now_ns();
    for o in [
        order(aapl, "market", Buy, dec!(1), OrderType::Market, Gtc),
        order(aapl, "ioc", Buy, dec!(1), limit(dec!(99)), Ioc),
        order(aapl, "fok", Buy, dec!(1), limit(dec!(99)), Fok),
        order(aapl, "sl", Buy, dec!(1), stop_limit, Gtc),
        order(aapl, "flip", Sell, dec!(8), stop, Gtc),
    ] {
        paper
            .submit_for_next_price(&o, px(dec!(90)), Currency::USD, &free, &risk(), &marks, now)
            .unwrap();
    }
    let events = price(&mut paper, &tick(aapl, soon(), dec!(96)));
    let cancelled: Vec<_> = events
        .iter()
        .map(|e| match e {
            ExecutionEvent::Cancelled { client_order_id } => client_order_id.as_str(),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(cancelled, ["market", "ioc", "fok"]);
    assert_eq!(open_ids(&paper), ["sl", "flip"]);

    // The stop-limit triggered at 96, so 94 fills it although 94 is below the trigger.
    let event = tick(aapl, soon(), dec!(94));
    let events = paper
        .on_market(&event, &risk(), &marks, event.ts_ns())
        .unwrap();
    assert!(
        matches!(&events[..], [ExecutionEvent::Filled(f)] if f.client_order_id == "sl"),
        "{events:?}"
    );

    // The part that closes the 6 units held does not need the price; the rest waits for it.
    let events = price(&mut paper, &tick(aapl, soon(), dec!(79)));
    assert!(
        matches!(&events[..], [ExecutionEvent::Filled(f)] if f.fill_qty.as_decimal() == dec!(6)),
        "{events:?}"
    );
    assert_eq!(paper.open_orders().unwrap()[0].qty.as_decimal(), dec!(2));
}

#[test]
fn a_day_order_that_is_over_does_not_block_a_real_exit() {
    use stockwise_bus::{Kind, notice};
    thread_local!(static CANCELLED: std::cell::RefCell<Vec<String>> = Default::default());
    notice::listen(Box::new(|told| {
        if told.kind == Kind::OrderCancelled {
            CANCELLED.with_borrow_mut(|all| all.push(told.message));
        }
    }));
    let db = TempDb::new("stale_day");
    notice::watch_account(&db.path());
    let mut paper = db.open();
    funded(&mut paper);
    let aapl = "ALPACA:AAPL";
    let hold = order(aapl, "hold", Buy, dec!(10), OrderType::Market, Ioc);
    send(&mut paper, &hold, dec!(100));
    let mut armed = risk();
    armed.kill_switch_armed = true;
    let free = CostModel::none();
    let mut exits = 0;
    let mut exit_works = |paper: &mut PaperBackplane| {
        exits += 1;
        let id = format!("exit-{exits}");
        let exit = order(aapl, &id, Sell, dec!(1), OrderType::Market, Ioc);
        paper
            .execute_order(&exit, px(dec!(100)), Currency::USD, &free, &armed)
            .unwrap()
    };
    let raw = Connection::open(db.path()).unwrap();
    let today = WallClock::new().now_ns() / DAY_NS;
    for (id, days_ago, first_day, over) in [
        ("seen-yesterday", 1, Some(today - 1), true),
        ("seen-today", 1, Some(today), false),
        // Never got a price: perhaps the market was closed, but not for two weeks.
        ("long-weekend", 4, None, false),
        ("forgotten", 14, None, true),
    ] {
        let waiting = order(aapl, id, Sell, dec!(10), limit(dec!(200)), Day);
        send(&mut paper, &waiting, dec!(100));
        raw.execute(
            "UPDATE orders SET ts_ns = ?2, first_day = ?3 WHERE client_order_id = ?1",
            rusqlite::params![id, (today - days_ago) * DAY_NS, first_day],
        )
        .unwrap();
        match exit_works(&mut paper) {
            ExecutionEvent::Filled(_) => assert!(over, "{id}"),
            ExecutionEvent::Rejected { reason, .. } => assert!(
                !over && reason.contains(&format!("waiting order {id} already covers")),
                "{id}: {reason}"
            ),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(open_ids(&paper).is_empty(), over, "{id}");
        let told = CANCELLED.take();
        if over {
            assert_eq!(told, ["paper order cancelled: sell 10 AAPL"], "{id}");
        } else {
            assert!(told.is_empty(), "{id}: {told:?}");
            paper.cancel_order(id).unwrap();
            CANCELLED.take();
        }
    }
    // Two of the four exits sold. The next waiting order has to fit what is left.
    assert_eq!(paper.positions().unwrap()[0].net_qty(), dec!(8));
}

/// Cash plus the units held at 100, the price of every trade in the tests below.
fn worth(paper: &PaperBackplane) -> Decimal {
    let units: Decimal = paper.positions().unwrap().iter().map(|p| p.net_qty()).sum();
    paper.cash_balances().unwrap()[0].amount + units * dec!(100)
}

#[test]
fn a_ledger_opened_during_trades_is_consistent() {
    let db = TempDb::new("snapshot");
    let mut writer = db.open();
    funded(&mut writer);
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    assert_eq!(worth(&db.open()), dec!(100000));
                }
            });
        }
        // Stops the readers even when a trade panics.
        struct Stop<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let _stop = Stop(&done);
        for i in 0..400 {
            let buy = order(
                "ALPACA:AAPL",
                &format!("b{i}"),
                Buy,
                dec!(1),
                OrderType::Market,
                Ioc,
            );
            send(&mut writer, &buy, dec!(100));
        }
    });
}

#[test]
fn cash_and_positions_fit_together_after_another_process_traded() {
    let db = TempDb::new("two");
    let (mut first, mut second) = (db.open(), db.open());
    funded(&mut first);
    let buy = |id| order("ALPACA:AAPL", id, Buy, dec!(5), OrderType::Market, Ioc);
    assert!(
        !second
            .ensure_currency_cash(Money::zero(Currency::USD))
            .unwrap()
    );
    assert_eq!(worth(&second), dec!(100000));

    send(&mut first, &buy("one"), dec!(100));
    assert_eq!(worth(&second), dec!(100000));
    second.deposit(Money::new(dec!(1), Currency::USD)).unwrap();
    assert_eq!(worth(&second), dec!(100001));
    assert_eq!(second.positions().unwrap()[0].net_qty(), dec!(5));

    send(&mut first, &buy("two"), dec!(100));
    assert!(
        second
            .ensure_currency_cash(Money::zero(Currency::INR))
            .unwrap()
    );
    let usd = second.ledger().cash_balance(Currency::USD).amount;
    assert_eq!(usd, dec!(99001));
    assert_eq!(second.positions().unwrap()[0].net_qty(), dec!(10));
}

#[test]
fn a_migrated_order_waits_from_when_it_was_first_loaded() {
    let db = TempDb::new("eligible");
    let old = Connection::open(db.path()).unwrap();
    old.execute_batch(V0_SCHEMA).unwrap();
    old.execute_batch("INSERT INTO cash VALUES ('INR:2', '100000')")
        .unwrap();
    old.execute(INSERT_V0_ORDER, ["old", "paper-1", "\"Gtc\"", "open"])
        .unwrap();
    let mut paper = db.open();
    let past = tick("NSE:RELIANCE", WallClock::new().now_ns() - 1, dec!(900));
    assert_eq!(price(&mut paper, &past), []);
    // Delivered late, but from after the order became known.
    let late = tick("NSE:RELIANCE", WallClock::new().now_ns(), dec!(900));
    std::thread::sleep(std::time::Duration::from_millis(5));
    assert_eq!(price(&mut paper, &late).len(), 1);
}

#[test]
fn a_waiting_exit_from_format_1_is_checked_when_it_fills() {
    let db = TempDb::new("format_1");
    let mut paper = db.open();
    funded(&mut paper);
    let aapl = "ALPACA:AAPL";
    let mut small = risk();
    small.max_order_notional = dec!(10000);
    let sell = order(aapl, "old", Sell, dec!(90), limit(dec!(110)), Gtc);
    send(&mut paper, &sell, dec!(100));
    drop(paper);
    Connection::open(db.path())
        .unwrap()
        .execute_batch(
            "ALTER TABLE orders DROP COLUMN limits_checked;
             ALTER TABLE orders DROP COLUMN closes_only; PRAGMA user_version = 1;",
        )
        .unwrap();

    let mut paper = db.open();
    assert_eq!(user_version(&db.path()), 7);
    let event = tick(aapl, soon(), dec!(120));
    let events = paper
        .on_market(&event, &small, &BTreeMap::new(), event.ts_ns())
        .unwrap();
    assert!(
        matches!(&events[..], [ExecutionEvent::Rejected { reason, .. }]
            if reason.contains("order notional 10800")),
        "{events:?}"
    );
}

fn held(paper: &PaperBackplane) -> Decimal {
    let position = paper.ledger().position(&inst("AAPL"));
    position.map_or(dec!(0), |p| p.net_qty())
}

#[test]
fn a_waiting_exit_closes_what_is_left_and_never_opens_a_position() {
    for (open, close, reached) in [(Buy, Sell, dec!(111)), (Sell, Buy, dec!(89))] {
        let exit = limit(if close == Sell { dec!(110) } else { dec!(90) });
        for (id, by_hand, fills) in [("gone", dec!(100), 0), ("half", dec!(50), 1)] {
            let db = TempDb::new(id);
            let mut paper = db.open();
            funded(&mut paper);
            let market = |id, side, qty| order("AAPL", id, side, qty, OrderType::Market, Gtc);
            send(&mut paper, &market("in", open, dec!(100)), dec!(100));
            let waiting = order("AAPL", "exit", close, dec!(100), exit, Gtc);
            send(&mut paper, &waiting, dec!(100));
            send(&mut paper, &market("by-hand", close, by_hand), dec!(100));
            drop(paper);

            let mut paper = db.open();
            let events = price(&mut paper, &tick("AAPL", soon(), reached));
            assert_eq!(held(&paper), dec!(0), "{close:?} {id}: {events:?}");
            assert_eq!(events.len(), fills + 1);
            assert!(
                matches!(events.last(), Some(ExecutionEvent::Rejected { reason, .. })
                    if reason.contains("nothing is left")),
                "{events:?}"
            );
            assert!(open_ids(&paper).is_empty());
        }
    }
}

#[test]
fn two_waiting_exits_close_a_holding_once_but_a_larger_sell_may_go_short() {
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    funded(&mut paper);
    let buy = order("AAPL", "in", Buy, dec!(100), OrderType::Market, Gtc);
    send(&mut paper, &buy, dec!(100));
    for id in ["take-1", "take-2"] {
        let sell = order("AAPL", id, Sell, dec!(100), limit(dec!(110)), Gtc);
        send(&mut paper, &sell, dec!(100));
    }
    price(&mut paper, &tick("AAPL", soon(), dec!(111)));
    assert_eq!(held(&paper), dec!(0));
    let short = order("AAPL", "short", Sell, dec!(10), limit(dec!(120)), Gtc);
    send(&mut paper, &short, dec!(100));
    price(&mut paper, &tick("AAPL", soon(), dec!(121)));
    assert_eq!(held(&paper), dec!(-10));
}

#[test]
fn a_waiting_exit_from_format_3_never_goes_short() {
    let db = TempDb::new("format_3");
    let mut paper = db.open();
    funded(&mut paper);
    let buy = order("AAPL", "in", Buy, dec!(100), OrderType::Market, Gtc);
    send(&mut paper, &buy, dec!(100));
    let exit = order("AAPL", "exit", Sell, dec!(100), limit(dec!(110)), Gtc);
    send(&mut paper, &exit, dec!(100));
    let entry = order("AAPL", "entry", Buy, dec!(7), limit(dec!(90)), Gtc);
    send(&mut paper, &entry, dec!(100));
    drop(paper);
    Connection::open(db.path())
        .unwrap()
        .execute_batch("ALTER TABLE orders DROP COLUMN closes_only; PRAGMA user_version = 3;")
        .unwrap();

    let mut paper = db.open();
    assert_eq!(user_version(&db.path()), 7);
    let sell = order("AAPL", "by-hand", Sell, dec!(100), OrderType::Market, Gtc);
    send(&mut paper, &sell, dec!(100));
    price(&mut paper, &tick("AAPL", soon(), dec!(111)));
    assert_eq!(held(&paper), dec!(0));
    price(&mut paper, &tick("AAPL", soon(), dec!(89)));
    assert_eq!(held(&paper), dec!(7));
}

/// The prices of one share came days late, so its old fill was booked between a sale and a buy of the same open.
/// The buy may still not spend what that sale brought.
#[test]
fn an_old_fill_booked_late_does_not_hide_a_sale_of_the_same_open() {
    let db = TempDb::new("late-fill");
    let mut paper = db.open();
    let cash = Money::new(dec!(11_000), Currency::USD);
    paper.deposit(cash).unwrap();
    let free = CostModel::none();
    let marks: BTreeMap<_, _> = ["MSFT", "INTC", "AAPL"]
        .map(|symbol| (inst(symbol), px(dec!(100))))
        .into();
    let place = |paper: &mut PaperBackplane, id: &str, symbol: &str, side, qty, day: i64| {
        let intent = order(symbol, id, side, qty, OrderType::Market, Gtc);
        let (at, usd) = (px(dec!(100)), Currency::USD);
        paper
            .submit_for_next_price(&intent, at, usd, &free, &risk(), &marks, day * DAY_NS)
            .unwrap();
    };
    let show = |paper: &mut PaperBackplane, symbol: &str, day: i64| {
        let bar = bar(symbol, day, [dec!(100); 4]);
        let ended_ns = bar.ts_ns();
        paper.on_market(&bar, &risk(), &marks, ended_ns).unwrap()
    };
    let first = 20_000;
    place(&mut paper, "held", "MSFT", Buy, dec!(100), first);
    assert_eq!(show(&mut paper, "MSFT", first).len(), 1);
    // 1,000 are left. The sale brings 10,000 at the open of day 4.
    place(&mut paper, "old", "INTC", Buy, dec!(5), first + 1);
    place(&mut paper, "sale", "MSFT", Sell, dec!(100), first + 4);
    place(&mut paper, "buy", "AAPL", Buy, dec!(4), first + 4);
    show(&mut paper, "MSFT", first + 4);
    show(&mut paper, "INTC", first + 1);
    place(&mut paper, "large", "AAPL", Buy, dec!(50), first + 4);
    let bought: Decimal = show(&mut paper, "AAPL", first + 4)
        .iter()
        .filter_map(|event| match event {
            ExecutionEvent::Filled(fill) => Some(fill.fill_qty.as_decimal()),
            _ => None,
        })
        .sum();
    // 500 are free: 5 shares.
    assert_eq!(bought, dec!(5));
}

/// An order that filled in many parts leaves more fills than orders.
#[test]
fn orders_after_one_with_many_fills_get_numbers_of_their_own() {
    let db = TempDb::new("numbers");
    let mut paper = db.open();
    funded(&mut paper);
    let buy = order(
        "ALPACA:AAPL",
        "first",
        Buy,
        dec!(20),
        OrderType::Market,
        Ioc,
    );
    send(&mut paper, &buy, dec!(100));
    drop(paper);
    let raw = Connection::open(db.path()).unwrap();
    for _ in 0..9 {
        raw.execute_batch(
            "INSERT INTO fills SELECT (SELECT MAX(id) + 1 FROM fills), client_order_id, venue_order_id, instrument, side,
             fill_price, '1', fee_amount, fee_currency, ts_ns, booked_ns FROM fills WHERE id = 1",
        )
        .unwrap();
    }
    let number_of = |id: &str| -> String {
        let sql = "SELECT venue_order_id FROM orders WHERE client_order_id = ?1";
        raw.query_row(sql, [id], |r| r.get(0)).unwrap()
    };
    let mut seen = vec![number_of("first")];
    for id in ["second", "third", "fourth"] {
        let waits = order("ALPACA:AAPL", id, Buy, dec!(1), limit(dec!(50)), Gtc);
        // Each from a program of its own, as `order` is.
        send(&mut db.open(), &waits, dec!(100));
        seen.push(number_of(id));
    }
    assert_eq!(seen, ["paper-1", "paper-2", "paper-3", "paper-4"]);
}

/// A repeated request must not trade twice. Only a program that made the id itself gets another one.
#[test]
fn a_known_id_is_refused_unless_the_sender_made_it_from_the_clock() {
    let db = TempDb::new("free-ids");
    let mut paper = db.open();
    funded(&mut paper);
    let buy = |id: &str, kind| order("ALPACA:AAPL", id, Buy, dec!(1), kind, Gtc);
    let filled = |event: ExecutionEvent| match event {
        ExecutionEvent::Filled(fill) => fill.client_order_id,
        other => panic!("{other:?}"),
    };
    for id in ["cli-7", "cli-8", "mine"] {
        assert_eq!(
            filled(send(&mut paper, &buy(id, OrderType::Market), dec!(100))),
            id
        );
    }
    let again = send(&mut paper, &buy("cli-7", OrderType::Market), dec!(100));
    assert!(
        matches!(&again, ExecutionEvent::Rejected { client_order_id, reason }
            if client_order_id == "cli-7" && reason.contains("already exists")),
        "{again:?}"
    );
    paper.use_free_ids();
    for (wanted, got) in [("cli-7", "cli-9"), ("cli-20", "cli-20"), ("mine", "mine-2")] {
        assert_eq!(
            filled(send(&mut paper, &buy(wanted, OrderType::Market), dec!(100))),
            got
        );
    }
    // One that waits is stored, shown and cancelled under its new id.
    let waits = send(&mut paper, &buy("cli-7", limit(dec!(50))), dec!(100));
    assert!(
        matches!(waits, ExecutionEvent::Accepted { .. }),
        "{waits:?}"
    );
    assert_eq!(waits.client_order_id(), "cli-10");
    assert_eq!(open_ids(&paper), ["cli-10"]);
    let ended = paper.cancel_order("cli-10").unwrap();
    assert!(
        matches!(ended, ExecutionEvent::Cancelled { .. }),
        "{ended:?}"
    );
    assert_eq!(paper.recent_fills(100).unwrap().len(), 6);
}

#[test]
fn a_day_order_lasts_for_a_session_that_runs_through_midnight_utc() {
    const HOUR_NS: i64 = DAY_NS / 24;
    // January 14, 2026: Sydney trades from 23:00 to 05:00 UTC, Auckland from 21:00 to 03:45.
    for (symbol, opens_at) in [("BHP.AX", 23), ("ASX:BHP", 23), ("AIR.NZ", 21)] {
        let open = 20_467 * DAY_NS + opens_at * HOUR_NS;
        for (hours_later, fills) in [(4, true), (24, false)] {
            let mut paper = PaperBackplane::open_in_memory().unwrap();
            funded(&mut paper);
            let buy = order(symbol, "day", Buy, dec!(10), limit(dec!(40)), Day);
            let (free, marks) = (CostModel::none(), BTreeMap::new());
            paper
                .submit_for_next_price(
                    &buy,
                    px(dec!(42)),
                    Currency::USD,
                    &free,
                    &risk(),
                    &marks,
                    open,
                )
                .unwrap();
            assert_eq!(price(&mut paper, &tick(symbol, open, dec!(42))), []);
            // The other markets go on with the new UTC day meanwhile.
            let midnight = 20_468 * DAY_NS;
            assert_eq!(price(&mut paper, &tick("AAPL", midnight, dec!(1))), []);
            let later = open + hours_later * HOUR_NS;
            let events = price(&mut paper, &tick(symbol, later, dec!(39)));
            let filled = matches!(events[..], [ExecutionEvent::Filled(_)]);
            assert_eq!(filled, fills, "{symbol} {hours_later}: {events:?}");
            assert_eq!(events.len(), 1);
        }
    }
}

/// What became of an order while another program watched, told like that program heard it.
#[test]
fn the_end_of_an_order_can_be_looked_up_later() {
    let db = TempDb::new("outcome");
    let mut paper = db.open();
    paper
        .deposit(Money::new(dec!(1000), Currency::USD))
        .unwrap();
    let start = soon();
    let (none, free) = (BTreeMap::new(), CostModel::none());
    let mut place = |id: &str, symbol: &str, qty: Decimal| {
        let intent = order(symbol, id, Buy, qty, OrderType::Market, Gtc);
        let (at, usd) = (px(dec!(10)), Currency::USD);
        paper
            .submit_for_next_price(&intent, at, usd, &free, &risk(), &none, start)
            .unwrap();
    };
    place("whole", "AAPL", dec!(10));
    // Costs 20 at the open, so 900 pay for 45 of 90.
    place("cut", "MSFT", dec!(90));
    place("none", "NVDA", dec!(5));
    place("waits", "TSLA", dec!(5));
    let marks = BTreeMap::from([(inst("AAPL"), px(dec!(10))), (inst("MSFT"), px(dec!(20)))]);
    let mut heard = BTreeMap::new();
    for (symbol, price_then) in [("AAPL", dec!(10)), ("MSFT", dec!(20)), ("NVDA", dec!(10))] {
        let quote = tick(symbol, start, price_then);
        for event in paper.on_market(&quote, &risk(), &marks, start).unwrap() {
            let id = event.client_order_id().to_string();
            heard.entry(id).or_insert_with(Vec::new).push(event);
        }
    }
    assert_eq!((heard["whole"].len(), heard["cut"].len()), (1, 2));

    let later = db.open();
    let kinds = |events: &[ExecutionEvent]| -> Vec<_> {
        let kind = |e: &ExecutionEvent| match e {
            ExecutionEvent::Filled(fill) => {
                format!("{} filled {}", fill.client_order_id, fill.fill_qty)
            }
            ExecutionEvent::Rejected {
                client_order_id, ..
            } => format!("{client_order_id} refused"),
            other => format!("{other:?}"),
        };
        events.iter().map(kind).collect()
    };
    for id in ["whole", "cut", "none"] {
        assert_eq!(
            kinds(&later.outcome(id).unwrap()),
            kinds(&heard[id]),
            "{id}"
        );
    }
    assert!(later.outcome("waits").unwrap().is_empty());
    paper.cancel_order("waits").unwrap();
    let cancelled = later.outcome("waits").unwrap();
    assert!(matches!(cancelled[..], [ExecutionEvent::Cancelled { .. }]));
    assert!(later.outcome("unknown").unwrap().is_empty());
    assert!(later.knows_order("waits").unwrap() && !later.knows_order("unknown").unwrap());
}

/// Another program fills a part of each order and refuses the rest, in one transaction. Whoever asks
/// meanwhile hears of both or of neither.
#[test]
fn the_end_of_an_order_is_read_at_one_moment() {
    const ORDERS: usize = 400;
    let db = TempDb::new("one-moment");
    let mut paper = db.open();
    let id = |n: usize| format!("o{n}");
    for n in 0..ORDERS {
        let intent = order("AAPL", &id(n), Buy, dec!(2), OrderType::Market, Gtc);
        paper.record_open_order(&intent, 1).unwrap();
    }
    let path = db.path();
    let settled = std::thread::spawn(move || {
        let mut other = Connection::open(path).unwrap();
        other
            .busy_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        for n in 0..ORDERS {
            let both = other.transaction().unwrap();
            both.execute(
                "INSERT INTO fills (client_order_id, venue_order_id, instrument, side, fill_price, fill_qty,
                                    fee_amount, fee_currency, ts_ns)
                 VALUES (?1, ?1, 'AUTO:AAPL', 'BUY', '10', '1', '0', 'USD', 2)",
                [id(n)],
            )
            .unwrap();
            let end = "UPDATE orders SET status = 'rejected' WHERE client_order_id = ?1";
            both.execute(end, [id(n)]).unwrap();
            both.commit().unwrap();
        }
    });
    for n in 0..ORDERS {
        loop {
            let heard = paper.outcome(&id(n)).unwrap();
            match heard[..] {
                [] => {}
                [ExecutionEvent::Filled(_), ExecutionEvent::Rejected { .. }] => break,
                _ => panic!("order {n}: {heard:?}"),
            }
        }
    }
    settled.join().unwrap();
}

#[test]
fn a_changed_order_keeps_the_charges_it_was_placed_with() {
    let db = TempDb::new("kept_charges");
    let (infy, inr) = (inst("INFY.NS"), Currency::INR);
    let mut paper = db.open();
    paper.deposit(Money::new(dec!(100000), inr)).unwrap();
    let buy = OrderIntent::Submit {
        client_order_id: "w".into(),
        instrument: infy.clone(),
        side: Buy,
        qty: Qty::new(dec!(10)),
        order_type: limit(dec!(900)),
        tif: Gtc,
    };
    let (old, new) = (
        PriceList::Usual.for_instrument(&infy),
        PriceList::Zerodha.for_instrument(&infy),
    );
    paper
        .execute_order(&buy, px(dec!(1000)), inr, &old, &risk())
        .unwrap();
    // Another program, whose settings name a broker, changes the order.
    let amend = OrderIntent::Amend {
        client_order_id: "w".into(),
        instrument: infy,
        new_qty: None,
        new_limit: Some(px(dec!(950))),
    };
    let mut paper = db.open();
    paper
        .execute_order(&amend, px(dec!(1000)), inr, &new, &risk())
        .unwrap();
    let now_ns = WallClock::new().now_ns();
    let reached = tick("INFY.NS", now_ns, dec!(950));
    let events = paper
        .on_market(&reached, &risk(), &BTreeMap::new(), now_ns)
        .unwrap();
    let [ExecutionEvent::Filled(fill)] = &events[..] else {
        panic!("{events:?}");
    };
    // 9,500: brokerage and STT 9.50 each, exchange 0.28215, SEBI 0.0095, GST, stamp duty 1.425.
    assert_eq!(fill.fee, Money::new(dec!(22.48), inr));
}

/// BSE takes less from 1 January 2027 on. The day on which an order is placed counts, also for one program that is
/// on over New Year, and one that waits then keeps what it was placed with.
#[test]
fn an_order_pays_the_exchange_charge_of_the_day_it_is_placed_on() {
    let db = TempDb::new("new-year");
    let (sbin, inr) = (inst("SBIN.BO"), Currency::INR);
    let mut paper = db.open();
    paper.deposit(Money::new(dec!(100000), inr)).unwrap();
    // As a program makes them once, when it starts.
    let costs = CostModel {
        slippage_bps: Decimal::ZERO,
        ..PriceList::Zerodha.for_instrument(&sbin)
    };
    // 10:00 in India on 31 December 2026, a Thursday.
    let thursday = 1_798_691_400 * 1_000_000_000_i64;
    let mut place = |id: &str, limit_at: Decimal, at_ns: i64| {
        let buy = order("SBIN.BO", id, Buy, dec!(10), limit(limit_at), Gtc);
        let sent = paper.submit_for_next_price(
            &buy,
            px(dec!(1000)),
            inr,
            &costs,
            &risk(),
            &BTreeMap::from([(sbin.clone(), px(dec!(1000)))]),
            at_ns,
        );
        assert!(
            matches!(sent, Ok(ExecutionEvent::Accepted { .. })),
            "{sent:?}"
        );
    };
    place("waits", dec!(900), thursday);
    place("new", dec!(900), thursday + DAY_NS);
    let monday = thursday + 4 * DAY_NS;
    let reached = tick("SBIN.BO", monday, dec!(900));
    let mut paper = db.open();
    let events = paper
        .on_market(&reached, &risk(), &BTreeMap::new(), monday)
        .unwrap();
    let paid: Vec<_> = (events.iter())
        .map(|event| match event {
            ExecutionEvent::Filled(fill) => (fill.client_order_id.as_str(), fill.fee.amount),
            other => panic!("{other:?}"),
        })
        .collect();
    // 9,000: STT 9, stamp duty 1.35, SEBI 0.009, exchange 0.3375 or 0.27, and 18% GST on the last two.
    assert_eq!(paid, [("waits", dec!(10.76)), ("new", dec!(10.68))]);
}
