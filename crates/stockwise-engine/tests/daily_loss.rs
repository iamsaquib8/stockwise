//! The daily loss limit counts today's result only: the account's value now less its value when the
//! UTC day began, without deposits.
//!
//! Orders here are limits at the quoted price, which fill there without slippage or fees unless a
//! test says so. The limit is 500. Day 4 was a Monday, day 8 a Friday.

use rusqlite::Connection;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::BTreeMap;
use std::path::PathBuf;
use stockwise_bus::{Clock, WallClock};
use stockwise_engine::{
    Broker, CostModel, EngineError, FillTiming, OrderTerms, PaperBackplane, PaperBroker,
    PortfolioLedger, QuoteDate, RiskGate, RiskRejectReason, SimBroker, StartPrice,
};
use stockwise_types::{
    Bar, Currency, ExecutionEvent, Fill, InstrumentId, MarketEvent, Money, OrderIntent, OrderType,
    Position, Price, Qty, RiskLimits, SessionState, Side, Tick, TimeInForce,
};

use Side::{Buy, Sell};

const HOUR: i64 = 3_600 * 1_000_000_000;
const AAPL: &str = "ALPACA:AAPL";
const MSFT: &str = "ALPACA:MSFT";
const INFY: &str = "NSE:INFY";

fn px(v: Decimal) -> Price {
    Price::try_new(v).unwrap()
}

fn inst(raw: &str) -> InstrumentId {
    raw.parse().unwrap()
}

fn at(day: i64, hour: i64) -> i64 {
    (day * 24 + hour) * HOUR
}

fn limits() -> RiskLimits {
    RiskLimits {
        max_order_notional: dec!(50000),
        max_position_weight_pct: dec!(100),
        max_daily_loss: dec!(500),
        kill_switch_armed: false,
    }
}

fn cash() -> [Money; 2] {
    [Currency::USD, Currency::INR].map(|c| Money::new(dec!(100000), c))
}

fn quote(b: &mut dyn Broker, symbol: &str, ts_ns: i64, price: i64) {
    let event = MarketEvent::Tick(Tick {
        instrument: inst(symbol),
        ts_ns,
        last: px(price.into()),
        size: Qty::new(dec!(1)),
        bid: None,
        ask: None,
        session: SessionState::Regular,
    });
    b.on_market(&event, ts_ns).unwrap();
}

fn bar(b: &mut dyn Broker, symbol: &str, from: i64, to: i64, open: i64, close: i64) {
    let event = MarketEvent::Bar(Bar {
        instrument: inst(symbol),
        open_ts_ns: from,
        close_ts_ns: to,
        open: px(open.into()),
        high: px(open.max(close).into()),
        low: px(open.min(close).into()),
        close: px(close.into()),
        volume: dec!(1000),
    });
    b.on_market(&event, to).unwrap();
}

fn limit_order(id: &str, symbol: &str, side: Side, qty: i64, price: i64) -> OrderIntent {
    OrderIntent::Submit {
        client_order_id: id.into(),
        instrument: inst(symbol),
        side,
        qty: Qty::new(qty.into()),
        order_type: OrderType::Limit {
            price: px(price.into()),
        },
        tif: TimeInForce::Gtc,
    }
}

/// Quote `price` and trade there.
fn trade(b: &mut dyn Broker, symbol: &str, side: Side, qty: i64, ts_ns: i64, price: i64) {
    quote(b, symbol, ts_ns, price);
    let id = format!("{symbol}-{side:?}-{ts_ns}");
    let out = b.submit(&limit_order(&id, symbol, side, qty, price), ts_ns);
    let out = out.unwrap();
    assert!(matches!(out[..], [ExecutionEvent::Filled(_)]), "{out:?}");
}

/// Why a small buy that cannot fill is refused now, if it is. Leaves nothing behind.
fn refused_in(b: &mut dyn Broker, symbol: &str, ts_ns: i64) -> Option<String> {
    let id = format!("probe-{}-{symbol}-{ts_ns}", WallClock::new().now_ns());
    let out = b.submit(&limit_order(&id, symbol, Buy, 1, 1), ts_ns);
    match &out.unwrap()[..] {
        [ExecutionEvent::Accepted { .. }] => {
            let cancel = OrderIntent::Cancel {
                client_order_id: id,
                instrument: inst(symbol),
            };
            b.submit(&cancel, ts_ns).unwrap();
            None
        }
        [ExecutionEvent::Rejected { reason, .. }] => Some(reason.clone()),
        other => panic!("{other:?}"),
    }
}

fn refused(b: &mut dyn Broker, ts_ns: i64) -> Option<String> {
    refused_in(b, AAPL, ts_ns)
}

fn loss(amount: i64) -> Option<String> {
    Some(format!(
        "today's loss of {amount} has reached the daily loss limit of 500"
    ))
}

fn backtest_broker() -> SimBroker {
    let mut ledger = PortfolioLedger::new();
    for money in cash() {
        ledger.deposit(money).unwrap();
    }
    let terms = OrderTerms::PerInstrument {
        fallback: Currency::USD,
    };
    SimBroker::new(ledger, limits(), terms, FillTiming::NextOpen, true).unwrap()
}

/// Run `scenario` as a backtest and on a paper account.
fn everywhere(scenario: impl Fn(&mut dyn Broker)) {
    scenario(&mut backtest_broker());
    let mut account = PaperBackplane::open_in_memory().unwrap();
    for money in cash() {
        account.deposit(money).unwrap();
    }
    scenario(&mut SeesCloses {
        paper: PaperBroker::new(&mut account, limits(), Currency::USD),
        last: BTreeMap::new(),
    });
}

/// A paper account that is running when the market closes, and so sees every day's last price.
struct SeesCloses<'a> {
    paper: PaperBroker<'a>,
    last: BTreeMap<InstrumentId, Tick>,
}

impl Broker for SeesCloses<'_> {
    fn on_market(
        &mut self,
        event: &MarketEvent,
        now_ns: i64,
    ) -> Result<Vec<ExecutionEvent>, EngineError> {
        for tick in self.last.values_mut() {
            let close = at(tick.ts_ns.div_euclid(24 * HOUR), 22);
            if tick.ts_ns < close && close < event.ts_ns() {
                tick.ts_ns = close;
                self.paper
                    .on_market(&MarketEvent::Tick(tick.clone()), close)?;
            }
        }
        let last = match event {
            MarketEvent::Tick(tick) => Some((tick.last, tick.ts_ns)),
            // A daily bar already ends after the close.
            MarketEvent::Bar(bar) if bar.close_ts_ns - bar.open_ts_ns < 6 * HOUR => {
                Some((bar.close, bar.close_ts_ns - 1))
            }
            _ => None,
        };
        if let Some((price, ts_ns)) = last {
            let tick = Tick {
                instrument: event.instrument().clone(),
                ts_ns,
                last: price,
                size: Qty::new(dec!(1)),
                bid: None,
                ask: None,
                session: SessionState::Regular,
            };
            self.last.insert(tick.instrument.clone(), tick);
        }
        self.paper.on_market(event, now_ns)
    }

    fn submit(
        &mut self,
        intent: &OrderIntent,
        now_ns: i64,
    ) -> Result<Vec<ExecutionEvent>, EngineError> {
        self.paper.submit(intent, now_ns)
    }

    fn ledger(&self) -> &PortfolioLedger {
        self.paper.ledger()
    }

    fn last_prices(&self) -> &BTreeMap<InstrumentId, Price> {
        self.paper.last_prices()
    }
}

struct TempDb(PathBuf);

impl TempDb {
    fn new(tag: &str) -> Self {
        let now = WallClock::new().now_ns();
        let name = format!("stockwise_loss_{tag}_{}_{now}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Self(dir);
        for money in cash() {
            db.open().deposit(money).unwrap();
        }
        db
    }

    fn open(&self) -> PaperBackplane {
        PaperBackplane::open(&self.0.join("paper.db")).unwrap()
    }

    /// Do `work` in a new process, as far as the ledger can tell.
    fn process<T>(&self, work: impl FnOnce(&mut dyn Broker) -> T) -> T {
        let mut paper = self.open();
        work(&mut PaperBroker::new(&mut paper, limits(), Currency::USD))
    }

    fn sql(&self, sql: &str) {
        let raw = Connection::open(self.0.join("paper.db")).unwrap();
        raw.execute_batch(sql).unwrap();
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn an_old_loss_does_not_block_a_flat_day() {
    everywhere(|b| {
        trade(b, AAPL, Buy, 10, at(4, 15), 1000);
        quote(b, AAPL, at(5, 15), 850);
        assert_eq!(refused(b, at(5, 15)), loss(1500));
        quote(b, AAPL, at(6, 15), 700);
        assert_eq!(refused(b, at(6, 15)), loss(1500));
        // 30% down since it was bought, but nothing was lost today.
        quote(b, AAPL, at(7, 15), 700);
        assert_eq!(refused(b, at(7, 15)), None);
        quote(b, AAPL, at(7, 16), 651);
        assert_eq!(refused(b, at(7, 16)), None);
        quote(b, AAPL, at(7, 17), 650);
        assert_eq!(refused(b, at(7, 17)), loss(500));
    });
}

#[test]
fn an_old_gain_does_not_hide_todays_loss() {
    everywhere(|b| {
        trade(b, AAPL, Buy, 10, at(4, 15), 500);
        quote(b, AAPL, at(5, 15), 1000);
        // Down 6% today, up 4,400 since it was bought.
        quote(b, AAPL, at(6, 15), 940);
        assert_eq!(refused(b, at(6, 15)), loss(600));
        // An exit still passes, and selling does not change the figure.
        trade(b, AAPL, Sell, 10, at(6, 16), 940);
        assert_eq!(refused(b, at(6, 16)), loss(600));
    });
}

#[test]
fn a_short_is_measured_from_the_start_of_the_day_too() {
    everywhere(|b| {
        trade(b, AAPL, Sell, 10, at(4, 15), 1000);
        quote(b, AAPL, at(5, 15), 700);
        // Still 2,400 in profit, but it cost 600 today. Buying AAPL would only reduce the short.
        quote(b, AAPL, at(6, 15), 760);
        assert_eq!(refused_in(b, MSFT, at(6, 15)), loss(600));
        assert_eq!(refused(b, at(6, 15)), None);
    });
}

#[test]
fn selling_at_an_earlier_loss_does_not_count_today() {
    everywhere(|b| {
        trade(b, AAPL, Buy, 10, at(4, 15), 1000);
        quote(b, AAPL, at(5, 15), 700);
        // Sold 10 below yesterday's price: 100 lost today, 3,100 in all.
        trade(b, AAPL, Sell, 10, at(6, 15), 690);
        assert_eq!(refused(b, at(6, 15)), None);
        // Bought back and down another 40: 500 lost today.
        trade(b, AAPL, Buy, 10, at(6, 16), 690);
        quote(b, AAPL, at(6, 17), 650);
        assert_eq!(refused(b, at(6, 17)), loss(500));
    });
}

#[test]
fn round_trips_within_the_day_add_up() {
    everywhere(|b| {
        trade(b, AAPL, Buy, 10, at(4, 14), 1000);
        trade(b, AAPL, Sell, 10, at(4, 15), 970);
        assert_eq!(refused(b, at(4, 15)), None);
        trade(b, AAPL, Buy, 10, at(4, 16), 1000);
        trade(b, AAPL, Sell, 10, at(4, 17), 980);
        assert_eq!(refused(b, at(4, 17)), loss(500));
    });
}

#[test]
fn fees_paid_today_count() {
    everywhere(|b| {
        // Delivery charges on 10,000: 10 brokerage, 10 STT, 0.297 exchange, 0.01 SEBI, 1.86 GST and
        // 1.5 stamp duty make 23.66. A fall of 477 more is the first to reach 500.
        trade(b, INFY, Buy, 1, at(4, 5), 10000);
        quote(b, INFY, at(4, 6), 9524);
        assert_eq!(refused_in(b, INFY, at(4, 6)), None);
        quote(b, INFY, at(4, 7), 9523);
        let reason = refused_in(b, INFY, at(4, 7)).unwrap();
        assert!(reason.starts_with("today's loss of 500."), "{reason}");
        // The next day begins at the price, not at the cost.
        quote(b, INFY, at(5, 5), 9024);
        assert_eq!(refused_in(b, INFY, at(5, 5)), None);
    });
}

#[test]
fn a_gap_overnight_counts_for_the_new_day_as_each_price_arrives() {
    everywhere(|b| {
        trade(b, AAPL, Buy, 10, at(4, 15), 1000);
        trade(b, MSFT, Buy, 10, at(4, 15), 1000);
        quote(b, AAPL, at(5, 14), 970);
        assert_eq!(refused(b, at(5, 14)), None);
        // The second one is measured from yesterday too, although the day began before its price.
        quote(b, MSFT, at(5, 15), 980);
        assert_eq!(refused(b, at(5, 15)), loss(500));
    });
}

#[test]
fn the_figure_starts_again_at_midnight_utc() {
    everywhere(|b| {
        trade(b, AAPL, Buy, 10, at(4, 22), 1000);
        quote(b, AAPL, at(4, 23), 940);
        assert_eq!(refused(b, at(5, 0) - 1), loss(600));
        assert_eq!(refused(b, at(5, 0)), None);
        // An hour's bar that ends at midnight still counts for the old day, as does an order
        // decided on it. One that crosses midnight counts for the new day.
        bar(b, AAPL, at(5, 22), at(5, 23), 940, 940);
        bar(b, AAPL, at(5, 23), at(6, 0), 940, 880);
        assert_eq!(refused(b, at(6, 0)), loss(600));
        bar(b, AAPL, at(6, 1), at(6, 2), 880, 880);
        assert_eq!(refused(b, at(6, 2)), None);
        bar(b, AAPL, at(6, 23), at(7, 1), 880, 820);
        assert_eq!(refused(b, at(7, 1)), loss(600));
    });
}

#[test]
fn a_daily_bar_counts_for_the_day_it_opened_however_it_ends() {
    // Ends at the session's close, at midnight, and 24 hours after it opened as Yahoo's do.
    for (open, close) in [(14, 21), (0, 24), (14, 38)] {
        everywhere(|b| {
            let day = |b: &mut dyn Broker, day, from, to| {
                bar(b, AAPL, at(day, open), at(day, close), from, to);
                at(day, close)
            };
            let now = day(b, 4, 1000, 1000);
            b.submit(&limit_order("in", AAPL, Buy, 10, 1000), now)
                .unwrap();
            // Bought at the open. 300 lost by the close, 300 more overnight and 100 that day.
            let now = day(b, 5, 1000, 970);
            assert_eq!(refused(b, now), None);
            let now = day(b, 6, 940, 930);
            assert_eq!(refused(b, now), None);
            // 100 overnight and 500 during the day.
            let now = day(b, 7, 920, 870);
            assert_eq!(refused(b, now), loss(600));
            let now = day(b, 8, 870, 870);
            assert_eq!(refused(b, now), None);
        });
    }
}

#[test]
fn a_waiting_order_is_cancelled_by_todays_loss_only() {
    everywhere(|b| {
        trade(b, AAPL, Buy, 10, at(4, 15), 1000);
        let now = at(4, 15);
        b.submit(&limit_order("a", AAPL, Buy, 1, 945), now).unwrap();
        b.submit(&limit_order("b", AAPL, Buy, 1, 900), now).unwrap();
        let mut fill = |open: i64, day| {
            let event = MarketEvent::Bar(Bar {
                instrument: inst(AAPL),
                open_ts_ns: at(day, 14),
                close_ts_ns: at(day, 21),
                open: px(open.into()),
                high: px(open.into()),
                low: px(open.into()),
                close: px(open.into()),
                volume: dec!(1),
            });
            b.on_market(&event, at(day, 21)).unwrap()
        };
        // Opens 600 down on the day.
        assert!(matches!(
            fill(940, 5)[..],
            [ExecutionEvent::Cancelled { .. }]
        ));
        // 400 down on the day and 1,000 since it was bought.
        assert!(matches!(fill(900, 6)[..], [ExecutionEvent::Filled(_)]));
    });
}

#[test]
fn currencies_are_judged_apart() {
    everywhere(|b| {
        trade(b, INFY, Buy, 10, at(4, 5), 1000);
        trade(b, AAPL, Buy, 10, at(4, 15), 1000);
        quote(b, INFY, at(5, 5), 900);
        quote(b, AAPL, at(5, 15), 1100);
        assert_eq!(refused_in(b, INFY, at(5, 15)), loss(1000));
        assert_eq!(refused(b, at(5, 15)), None);
    });
}

#[test]
fn a_restart_or_a_second_process_sees_the_same_loss() {
    let db = TempDb::new("restart");
    db.process(|b| trade(b, AAPL, Buy, 10, at(4, 15), 1000));
    db.process(|b| quote(b, AAPL, at(4, 22), 1200));
    db.process(|b| {
        quote(b, AAPL, at(5, 14), 1160);
        assert_eq!(refused(b, at(5, 14)), None);
    });
    // Two that are open at the same time.
    let (mut one, mut two) = (db.open(), db.open());
    let mut one = PaperBroker::new(&mut one, limits(), Currency::USD);
    let mut two = PaperBroker::new(&mut two, limits(), Currency::USD);
    quote(&mut one, AAPL, at(5, 15), 1150);
    assert_eq!(refused(&mut one, at(5, 15)), loss(500));
    trade(&mut two, AAPL, Sell, 10, at(5, 16), 1150);
    assert_eq!(refused(&mut two, at(5, 16)), loss(500));
    assert_eq!(refused(&mut one, at(5, 16)), loss(500));
    // Nothing is held any more, and the loss is still there after another restart.
    db.process(|b| {
        quote(b, AAPL, at(5, 20), 1300);
        assert_eq!(refused(b, at(5, 20)), loss(500));
        // An event from yesterday does not bring yesterday back.
        assert_eq!(refused_at(b, at(4, 21), 1200), loss(500));
        quote(b, AAPL, at(6, 14), 1300);
        assert_eq!(refused(b, at(6, 14)), None);
    });
}

#[test]
fn money_paid_in_is_not_a_profit() {
    let db = TempDb::new("deposit");
    db.process(|b| trade(b, AAPL, Buy, 10, at(4, 22), 1000));
    db.process(|b| quote(b, AAPL, at(5, 15), 940));
    db.open()
        .deposit(Money::new(dec!(5000), Currency::USD))
        .unwrap();
    let mut paper = db.open();
    paper
        .ensure_currency_cash(Money::new(dec!(9000), Currency::USDT))
        .unwrap();
    db.process(|b| {
        quote(b, AAPL, at(5, 16), 940);
        assert_eq!(refused(b, at(5, 16)), loss(600));
    });
    // Nor is money taken out a loss.
    db.open()
        .deposit(Money::new(dec!(-5000), Currency::USD))
        .unwrap();
    db.process(|b| {
        quote(b, AAPL, at(5, 17), 960);
        assert_eq!(refused(b, at(5, 17)), None);
    });
}

#[test]
fn fridays_price_is_good_on_monday_but_an_older_one_only_counts_against_you() {
    let monday = |last_seen: i64| {
        let db = TempDb::new("monday");
        db.process(|b| trade(b, AAPL, Buy, 10, at(4, 15), 500));
        db.process(|b| quote(b, AAPL, at(last_seen, 22), 1000));
        db.process(|b| {
            quote(b, AAPL, at(11, 14), 1100);
            quote(b, AAPL, at(11, 15), 1040);
            let after_a_rise = refused(b, at(11, 15));
            quote(b, AAPL, at(11, 16), 940);
            (after_a_rise, refused(b, at(11, 16)))
        })
    };
    // Up 400 on the day, then down 600.
    assert_eq!(monday(8), (None, loss(600)));
    // Thursday's price may have missed a rise on Friday, so the loss counts from the higher of it
    // and today's first price.
    let (after_a_rise, down) = monday(7);
    let after_a_rise = after_a_rise.unwrap();
    assert!(
        after_a_rise.starts_with("today's loss of 600 "),
        "{after_a_rise}"
    );
    assert!(
        after_a_rise.contains("no recent price from before today for AUTO:AAPL"),
        "{after_a_rise}"
    );
    assert!(down.unwrap().starts_with("today's loss of 1600 "));
}

#[test]
fn an_unknown_start_never_offsets_a_loss_elsewhere() {
    let db = TempDb::new("offset");
    db.process(|b| {
        trade(b, AAPL, Buy, 10, at(4, 15), 1000);
        trade(b, MSFT, Buy, 10, at(4, 15), 1000);
        quote(b, MSFT, at(8, 22), 1000);
    });
    db.process(|b| {
        // AAPL's price is a week old. It is up, which proves nothing about today.
        quote(b, AAPL, at(11, 15), 2000);
        quote(b, MSFT, at(11, 15), 940);
        let reason = refused(b, at(11, 15)).unwrap();
        assert!(reason.starts_with("today's loss of 600 "), "{reason}");
    });
}

#[test]
fn a_ledger_from_before_starts_counts_from_the_cost_for_one_day() {
    let db = TempDb::new("upgrade");
    db.process(|b| {
        trade(b, AAPL, Buy, 10, at(4, 15), 1000);
        trade(b, MSFT, Buy, 10, at(11, 14), 1000);
        trade(b, MSFT, Sell, 10, at(11, 15), 980);
    });
    db.sql(
        "DROP TABLE trading_day; DROP TABLE day_start; DROP TABLE last_prices;
         ALTER TABLE orders DROP COLUMN closes_only; PRAGMA user_version = 2;",
    );
    db.process(|b| {
        // 200 lost on MSFT earlier today and 300 on AAPL at some time.
        quote(b, AAPL, at(11, 16), 970);
        let reason = refused(b, at(11, 16)).unwrap();
        assert!(reason.starts_with("today's loss of 500 "), "{reason}");
        assert!(reason.contains("AUTO:AAPL"), "{reason}");
        quote(b, AAPL, at(12, 15), 970);
        assert_eq!(refused(b, at(12, 15)), None);
    });
}

#[test]
fn a_loss_on_a_bar_from_yesterday_is_not_booked_away() {
    // A daily bar of day 5 arrives at its end, on day 6, and the order after it is still judged by
    // day 5's loss when another process sends it.
    let db = TempDb::new("bar");
    db.process(|b| {
        trade(b, AAPL, Buy, 10, at(4, 22), 1000);
        bar(b, AAPL, at(5, 14), at(6, 14), 1000, 940);
    });
    let mut paper = db.open();
    let free = CostModel::none();
    let sent = paper.submit_for_next_price(
        &limit_order("next", AAPL, Buy, 1, 1),
        px(dec!(940)),
        Currency::USD,
        &free,
        &limits(),
        &BTreeMap::new(),
        at(6, 14),
    );
    let Ok(ExecutionEvent::Rejected { reason, .. }) = sent else {
        panic!("{sent:?}");
    };
    assert_eq!(Some(reason), loss(600));
}

#[test]
fn a_price_that_is_not_current_is_not_kept_for_tomorrow() {
    let last_price = |not_current: bool| {
        let db = TempDb::new("at_cost");
        db.process(|b| trade(b, MSFT, Buy, 10, at(4, 15), 1000));
        let mut paper = db.open();
        if not_current {
            paper.set_not_current([inst(MSFT)].into());
        }
        let marks = BTreeMap::from([(inst(MSFT), px(dec!(777)))]);
        let free = CostModel::none();
        paper
            .execute_order_with_marks(
                &limit_order("o", AAPL, Buy, 1, 1),
                px(dec!(100)),
                Currency::USD,
                &free,
                &limits(),
                &marks,
            )
            .unwrap();
        let raw = Connection::open(db.0.join("paper.db")).unwrap();
        raw.query_row(
            "SELECT price FROM last_prices WHERE instrument = 'AUTO:MSFT'",
            [],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    assert_eq!(last_price(false), "777");
    assert_eq!(last_price(true), "1000");
}

/// The figure the gate used before: today's sales against their cost, and every open position
/// against its cost.
fn since_purchase(ledger: &PortfolioLedger, marks: &BTreeMap<InstrumentId, Price>) -> Decimal {
    let open = ledger.positions.values().map(|p| {
        let mark = marks.get(&p.instrument).copied();
        mark.map_or(dec!(0), |m| p.checked_unrealized_pnl(m).unwrap())
    });
    ledger.daily_pnl(Currency::USD) + open.sum::<Decimal>()
}

#[test]
fn only_the_daily_loss_rule_differs_from_the_gate_before() {
    let mut seed = 5_u64;
    let mut below = move |n: i64| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (seed >> 33) as i64 % n
    };
    let (mut both, mut only_new, mut only_old, mut other) = (0, 0, 0, 0);
    for _ in 0..400 {
        let mut b = backtest_broker();
        let mut prices = [1000_i64, 1000];
        let (mut day, mut began) = (4, dec!(100000));
        for step in 0..40 {
            let (i, ts_ns) = (below(2) as usize, at(4, 0) + step * 5 * HOUR);
            if ts_ns >= at(day + 1, 0) {
                day += 1;
                began = b.ledger().equity(Currency::USD, b.last_prices()).unwrap();
            }
            prices[i] = (prices[i] * (96 + below(9)) / 100).max(5);
            let symbol = [AAPL, MSFT][i];
            quote(&mut b, symbol, ts_ns, prices[i]);
            let (ledger, marks) = (b.ledger().clone(), b.last_prices().clone());

            // An account that is only watched: its value now less its value at midnight.
            let today = ledger.equity(Currency::USD, &marks).unwrap() - began;
            let price_of = |i: &InstrumentId| marks.get(i).copied();
            let figure = ledger.today_pnl(Currency::USD, price_of).unwrap();
            assert_eq!(figure, (today, Vec::new()));
            let before = since_purchase(&ledger, &marks);

            let side = if below(2) == 0 { Buy } else { Sell };
            let qty = 1 + below(60);
            let order = limit_order(&format!("o{step}"), symbol, side, qty, prices[i]);
            let check = |max_daily_loss| {
                let mut gate = RiskGate::new(RiskLimits {
                    max_daily_loss,
                    kill_switch_armed: step == 39,
                    ..limits()
                });
                let last = Some(px(prices[i].into()));
                let one = Decimal::ONE;
                gate.check_order(&order, last, one, Currency::USD, &ledger, &marks, ts_ns)
            };
            let (now, unlimited) = (check(dec!(500)), check(dec!(1000000000)));
            let held = ledger
                .position(&inst(symbol))
                .map_or(dec!(0), |p| p.net_qty());
            let after = held + side.sign() * Decimal::from(qty);
            let reduces = held * after >= dec!(0) && after.abs() < held.abs();
            let armed = matches!(unlimited, Err(RiskRejectReason::KillSwitchArmed));
            if !armed && !reduces && today <= dec!(-500) {
                assert!(
                    matches!(&now, Err(RiskRejectReason::DailyLossExceeded { daily_pnl, .. })
                        if *daily_pnl == today)
                );
            } else {
                assert_eq!(now, unlimited);
            }
            if unlimited.is_ok() && !reduces {
                match (before <= dec!(-500), today <= dec!(-500)) {
                    (true, true) => both += 1,
                    (true, false) => only_old += 1,
                    (false, true) => only_new += 1,
                    (false, false) => other += 1,
                }
            }
            b.submit(&order, ts_ns).unwrap();
        }
    }
    println!("refused by both {both}, now {only_new}, before {only_old}, neither {other}");
    assert!(both > 100 && only_new > 100 && only_old > 100 && other > 100);
}

/// Give `b` a price made at `ts_ns` that it only gets to see at `now_ns`.
fn quote_late(b: &mut dyn Broker, symbol: &str, ts_ns: i64, now_ns: i64, price: i64) {
    let event = MarketEvent::Tick(Tick {
        instrument: inst(symbol),
        ts_ns,
        last: px(price.into()),
        size: Qty::new(dec!(1)),
        bid: None,
        ask: None,
        session: SessionState::Regular,
    });
    b.on_market(&event, now_ns).unwrap();
}

/// Quote `price` and tell what a small buy is refused for, without the note on unknown starts.
fn refused_at(b: &mut dyn Broker, ts_ns: i64, price: i64) -> Option<String> {
    quote(b, AAPL, ts_ns, price);
    refused(b, ts_ns).map(|reason| reason.split(" (no ").next().unwrap().to_string())
}

#[test]
fn an_unknown_start_counts_from_the_cost_when_the_older_price_is_lower() {
    let db = TempDb::new("three_weeks");
    db.process(|b| {
        trade(b, AAPL, Buy, 10, at(4, 15), 1000);
        quote(b, AAPL, at(5, 15), 700);
    });
    // Three weeks later. Nobody knows when it fell, so the loss since the purchase counts.
    db.process(|b| assert_eq!(refused_at(b, at(25, 15), 700), loss(3000)));
}

#[test]
fn a_price_from_before_the_close_is_not_the_start_of_the_next_day() {
    let db = TempDb::new("midday");
    db.process(|b| {
        trade(b, AAPL, Buy, 10, at(4, 15), 1200);
        quote(b, AAPL, at(4, 16), 1000);
    });
    // It may have closed at 1200 or more on Monday.
    db.process(|b| assert_eq!(refused_at(b, at(5, 15), 1000), loss(2000)));
    // Seen after Tuesday's close, it is good for Wednesday.
    db.process(|b| quote(b, AAPL, at(5, 22), 1000));
    db.process(|b| assert_eq!(refused_at(b, at(6, 15), 990), None));
}

#[test]
fn yesterdays_close_seen_after_midnight_is_not_a_price_of_today() {
    let db = TempDb::new("after_midnight");
    db.process(|b| trade(b, AAPL, Buy, 10, at(4, 15), 1200));
    db.process(|b| {
        quote_late(b, AAPL, at(4, 21), at(5, 1), 1000);
        // Monday's close is what Tuesday began with.
        assert_eq!(refused(b, at(5, 1)), None);
    });
    // Tuesday's own prices were never seen.
    db.process(|b| assert_eq!(refused_at(b, at(6, 15), 1000), loss(2000)));
}

#[test]
fn a_clock_that_was_ahead_does_not_lose_todays_loss() {
    for ahead in [1, 30] {
        let db = TempDb::new("ahead");
        db.process(|b| {
            trade(b, AAPL, Buy, 10, at(11, 14), 1000);
            assert_eq!(refused_at(b, at(11, 15), 940), loss(600));
        });
        db.process(|b| quote(b, AAPL, at(11 + ahead, 16), 940));
        db.process(|b| assert_eq!(refused_at(b, at(11, 17), 940), loss(600)));
        // The days until the clock is right again count their own losses.
        db.process(|b| quote(b, AAPL, at(12, 15), 1500));
        db.process(|b| quote(b, AAPL, at(13, 15), 1500));
        db.process(|b| assert_eq!(refused_at(b, at(13, 16), 1000), loss(5000)));
    }
}

#[test]
fn a_clock_that_was_behind_does_not_lose_todays_loss() {
    for behind in [1, 6] {
        let db = TempDb::new("behind");
        db.process(|b| {
            trade(b, AAPL, Buy, 10, at(11, 15), 1000);
            quote(b, AAPL, at(11, 22), 1200);
        });
        db.process(|b| {
            trade(b, AAPL, Sell, 10, at(12, 15), 1140);
            assert_eq!(refused(b, at(12, 15)), loss(600));
        });
        db.process(|b| assert!(refused_at(b, at(12 - behind, 16), 1140).is_some()));
        db.process(|b| assert!(refused_at(b, at(12, 17), 1140).is_some()));
        db.process(|b| assert_eq!(refused_at(b, at(13, 17), 1140), None));
    }
}

#[test]
fn fills_booked_after_the_stored_day_count_for_the_first_order_of_the_new_day() {
    let db = TempDb::new("booked_after");
    db.process(|b| {
        trade(b, MSFT, Buy, 10, at(12, 14), 1000);
        trade(b, MSFT, Sell, 10, at(12, 15), 940);
    });
    db.sql("UPDATE trading_day SET day = 11; DELETE FROM day_start;");
    for hour in [16, 17] {
        let mut paper = db.open();
        let mut b = PaperBroker::new(&mut paper, limits(), Currency::USD);
        b.mark(inst(AAPL), px(dec!(100)));
        assert_eq!(refused(&mut b, at(12, hour)), loss(600));
    }
}

#[test]
fn the_gain_of_a_fill_from_yesterday_does_not_hide_todays_loss() {
    let scenario = |fall: i64| {
        let db = TempDb::new("late_fill");
        db.process(|b| {
            trade(b, MSFT, Buy, 10, at(4, 15), 1000);
            quote(b, AAPL, at(4, 15), 1000);
            let wait = limit_order("w", AAPL, Buy, 10, 900);
            b.submit(&wait, at(4, 15)).unwrap();
        });
        db.process(|b| {
            quote(b, MSFT, at(5, 14), 1000);
            // Yesterday's bar arrives only now. It fills the order and closes at 1000.
            bar(b, AAPL, at(4, 20), at(4, 21), 900, 1000);
            assert_eq!(b.ledger().fills.len(), 2);
            quote(b, AAPL, at(5, 15), 1000);
            quote(b, MSFT, at(5, 15), 940);
            let now = refused(b, at(5, 15)).unwrap();
            assert!(now.starts_with("today's loss of 600 "), "{now}");
        });
        // The same after a restart, and for a loss on the late holding itself.
        db.process(|b| {
            quote(b, MSFT, at(5, 16), 1000);
            refused_at(b, at(5, 16), 1000 - fall)
        })
    };
    assert_eq!(scenario(0), None);
    assert_eq!(scenario(60), loss(600));
}

#[test]
fn a_refused_order_still_saves_the_day_and_the_price() {
    let stored = |db: &TempDb, sql: &str| {
        let raw = Connection::open(db.0.join("paper.db")).unwrap();
        raw.query_row(sql, [], |r| r.get::<_, String>(0)).unwrap()
    };
    for duplicate in [true, false] {
        let db = TempDb::new("refused");
        db.process(|b| trade(b, AAPL, Buy, 10, at(4, 15), 1000));
        let old = format!("{AAPL}-Buy-{}", at(4, 15));
        let (id, costs) = if duplicate {
            (old.as_str(), CostModel::none())
        } else {
            ("new", CostModel::in_intraday())
        };
        let mut paper = db.open();
        let sent = paper.execute_order(
            &limit_order(id, AAPL, Buy, 1, 1),
            px(dec!(1500)),
            Currency::USD,
            &costs,
            &limits(),
        );
        assert_eq!(sent.is_ok(), duplicate, "{sent:?}");
        assert_eq!(stored(&db, "SELECT price FROM last_prices"), "1500");
        let day: i64 = stored(&db, "SELECT CAST(day AS TEXT) FROM trading_day")
            .parse()
            .unwrap();
        assert!(day > 4);
        assert_eq!(
            stored(&db, "SELECT CAST(COUNT(*) AS TEXT) FROM orders"),
            "1"
        );
    }
}

#[test]
fn what_an_unknown_start_may_not_do() {
    let db = TempDb::new("unsure_gain");
    db.process(|b| {
        trade(b, AAPL, Buy, 10, at(4, 15), 1000);
        trade(b, MSFT, Buy, 10, at(4, 15), 1000);
        quote(b, MSFT, at(8, 22), 1000);
    });
    db.process(|b| {
        // Up 5000 since the first price of the day, which may only make up for an earlier fall.
        quote(b, AAPL, at(11, 14), 2000);
        quote(b, AAPL, at(11, 15), 2500);
        quote(b, MSFT, at(11, 15), 940);
        let reason = refused(b, at(11, 15)).unwrap();
        assert!(reason.starts_with("today's loss of 600 "), "{reason}");
    });

    // A price made yesterday is not the first of today, however late it is seen.
    let db = TempDb::new("first");
    db.process(|b| trade(b, AAPL, Buy, 10, at(4, 15), 1000));
    db.process(|b| {
        quote(b, AAPL, at(5, 14), 1000);
        quote_late(b, AAPL, at(4, 16), at(5, 15), 2000);
        assert_eq!(refused_at(b, at(5, 16), 1000), None);
    });
}

#[test]
fn a_holding_without_a_price_now_never_shows_a_gain() {
    everywhere(|b| {
        trade(b, AAPL, Buy, 10, at(4, 15), 1000);
        trade(b, AAPL, Sell, 5, at(5, 15), 1100);
        let figure = |price: Option<i64>| {
            let price_of = |_: &InstrumentId| price.map(|p| px(p.into()));
            b.ledger().today_pnl(Currency::USD, price_of).unwrap().0
        };
        assert_eq!(figure(Some(1100)), dec!(1000));
        assert_eq!(figure(None), dec!(0));
    });
}

#[test]
fn an_older_price_does_not_replace_a_newer_one() {
    let db = TempDb::new("older");
    db.process(|b| {
        trade(b, AAPL, Buy, 10, at(4, 15), 500);
        quote(b, AAPL, at(5, 22), 1000);
        quote_late(b, AAPL, at(5, 16), at(5, 23), 900);
    });
    db.process(|b| assert_eq!(refused_at(b, at(6, 15), 940), loss(600)));
}

#[test]
fn a_mark_is_kept_and_counts_once() {
    let db = TempDb::new("mark");
    let stored = |sql: &str| -> i64 {
        let raw = Connection::open(db.0.join("paper.db")).unwrap();
        raw.query_row(sql, [], |r| r.get(0)).unwrap()
    };
    db.process(|b| trade(b, MSFT, Buy, 10, at(4, 15), 1000));
    let mut paper = db.open();
    let mut b = PaperBroker::new(&mut paper, limits(), Currency::USD);
    b.mark(inst(MSFT), px(dec!(990)));
    // Saved beside the event of another symbol, and still there for the orders after it.
    let msft = "SELECT CAST(price AS INTEGER) FROM last_prices WHERE instrument = 'AUTO:MSFT'";
    quote(&mut b, AAPL, at(5, 15), 100);
    assert_eq!(stored(msft), 990);
    for day in 5..9 {
        quote(&mut b, AAPL, at(day, 16), 100);
        assert_eq!(refused(&mut b, at(day, 16)), None);
    }
    // It was not seen again on the days after.
    let day = "SELECT day FROM last_prices WHERE instrument = 'AUTO:MSFT'";
    assert_eq!(stored(day), 5);
    // Only the last two days are kept.
    assert_eq!(stored("SELECT COUNT(DISTINCT day) FROM day_start"), 2);
}

#[test]
fn a_known_start_can_be_given() {
    let db = TempDb::new("given");
    db.process(|b| trade(b, AAPL, Buy, 10, at(4, 15), 1000));
    let mut paper = db.open();
    let mut b = PaperBroker::new(&mut paper, limits(), Currency::USD);
    assert_eq!(refused_at(&mut b, at(25, 14), 700), loss(3000));
    let price = px(dec!(710));
    b.set_start(
        inst(AAPL),
        StartPrice {
            price,
            day: 24,
            made_ns: 0,
        },
    );
    assert_eq!(refused_at(&mut b, at(25, 15), 700), loss(3000));
    b.set_start(
        inst(AAPL),
        StartPrice {
            price,
            day: 25,
            made_ns: 0,
        },
    );
    assert_eq!(refused_at(&mut b, at(25, 16), 700), None);
    assert_eq!(refused_at(&mut b, at(25, 17), 660), loss(500));
}

#[test]
fn a_venues_previous_close_is_the_start_only_where_that_is_sure() {
    let start = |symbol: &str, made: i64, now: i64| {
        let tick = Tick {
            instrument: inst(symbol),
            ts_ns: made,
            last: px(dec!(20)),
            size: Qty::new(dec!(1)),
            bid: None,
            ask: None,
            session: SessionState::Regular,
        };
        let start = StartPrice::from_quote(&tick, Some(px(dec!(10))), now)?;
        assert_eq!(start.day, now.div_euclid(24 * HOUR));
        Some(start.price.as_decimal())
    };
    // From today's session: its previous close. Day 11 is a Monday.
    assert_eq!(start(AAPL, at(11, 15), at(11, 15)), Some(dec!(10)));
    assert_eq!(start(INFY, at(11, 5), at(11, 15)), Some(dec!(10)));
    // Before the market opens the quote itself is the last close.
    assert_eq!(start(AAPL, at(8, 21), at(11, 10)), Some(dec!(20)));
    assert_eq!(start(INFY, at(8, 10), at(11, 1)), Some(dec!(20)));
    // Made before Friday's close, or on Thursday.
    assert_eq!(start(AAPL, at(8, 20), at(11, 10)), None);
    assert_eq!(start(AAPL, at(7, 21), at(11, 10)), None);
    // In summer New York closes an hour earlier. Day 200 of 1970 was a Monday in July.
    assert_eq!(start(AAPL, at(197, 20), at(200, 10)), Some(dec!(20)));
    assert_eq!(start(AAPL, at(197, 19), at(200, 10)), None);
    // Open around the clock or through midnight UTC.
    assert_eq!(start("BINANCE:BTCUSDT", at(11, 15), at(11, 15)), None);
    assert_eq!(start("ASX:BHP", at(11, 1), at(11, 1)), None);
}

/// Paper trading that misses prices, restarts, has a wrong clock and gets old bars late.
///
/// Every holding is in its own currency, so each figure is that of one holding.
#[test]
fn random_paper_trading_is_never_looser_than_before_when_the_start_is_not_known() {
    const COIN: &str = "BINANCE:BTCUSDT";
    let markets = [
        (AAPL, Currency::USD, 14..21),
        (INFY, Currency::INR, 4..10),
        (COIN, Currency::USDT, 0..24),
    ];
    let loose = RiskLimits {
        max_order_notional: dec!(100000000),
        max_position_weight_pct: dec!(1000000),
        max_daily_loss: dec!(100000000),
        kill_switch_armed: false,
    };
    let (mut exact, mut unsure_refused, mut jumps, mut late) = (0, 0, 0, 0);
    for seed in 0..48_u64 {
        let mut state = seed * 104_729 + 5;
        let mut below = move |n: i64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) as i64 % n
        };
        // Half of the runs have a right clock and no old bars, so the exact figure is known.
        let calm = seed % 2 == 0;
        let db = TempDb::new(&format!("random{seed}"));
        db.open()
            .deposit(Money::new(dec!(100000), Currency::USDT))
            .unwrap();
        let mut paper = db.open();
        let mut prices = [1000_i64, 1000, 1000];
        let (mut now, mut began) = (at(4, 0), [dec!(100000); 3]);
        for step in 0..70 {
            let marks: BTreeMap<_, _> = (0..3)
                .map(|i| (inst(markets[i].0), px(prices[i].into())))
                .collect();
            let most = if below(9) == 0 { 90 } else { 7 };
            let next = now + (1 + below(most)) * HOUR;
            if next.div_euclid(24 * HOUR) > now.div_euclid(24 * HOUR) {
                began = [0, 1, 2].map(|i| paper.ledger().equity(markets[i].1, &marks).unwrap());
            }
            now = next;
            let hour = now.div_euclid(HOUR).rem_euclid(24);
            let weekend = (now.div_euclid(24 * HOUR) + 3).rem_euclid(7) > 4;
            for (price, (symbol, _, open)) in prices.iter_mut().zip(&markets) {
                if open.contains(&hour) && (!weekend || *symbol == COIN) {
                    *price = (*price * (90 + below(21)) / 100).clamp(50, 20000);
                }
            }
            let mut clock = now;
            if !calm && below(8) == 0 {
                clock += (below(7) - 3) * 24 * HOUR;
                jumps += 1;
            }
            if below(3) == 0 {
                paper = db.open();
            }
            let i = below(3) as usize;
            let symbol = markets[i].0;
            let id = format!("o{step}");
            let mut b = PaperBroker::new(&mut paper, loose, Currency::USD);
            if !calm && below(6) == 0 {
                // An order from yesterday, filled by a bar from then that comes only now.
                let then = clock - 24 * HOUR;
                let limit = (prices[i] * (80 + below(41)) / 100).max(1);
                let side = if below(2) == 0 { Buy } else { Sell };
                b.mark(inst(symbol), px(prices[i].into()));
                b.submit(
                    &limit_order(&id, symbol, side, 1 + below(9), limit),
                    then - HOUR,
                )
                .unwrap();
                quote(&mut b, markets[(i + 1) % 3].0, clock, prices[(i + 1) % 3]);
                let n = b.ledger().fills.len();
                bar(&mut b, symbol, then, then + HOUR, limit, prices[i]);
                late += b.ledger().fills.len() - n;
            } else {
                quote(&mut b, symbol, clock, prices[i]);
                if below(3) > 0 {
                    let side = if below(2) == 0 { Buy } else { Sell };
                    let order = limit_order(&id, symbol, side, 1 + below(9), prices[i]);
                    b.submit(&order, clock).unwrap();
                }
            }

            let marks: BTreeMap<_, _> = (0..3)
                .map(|i| (inst(markets[i].0), px(prices[i].into())))
                .collect();
            let ledger = b.ledger();
            for (i, (symbol, currency, _)) in markets.iter().enumerate() {
                let price_of = |i: &InstrumentId| marks.get(i).copied();
                let (figure, unsure) = ledger.today_pnl(*currency, price_of).unwrap();
                let context = format!("seed {seed} step {step} {symbol}");
                if unsure.is_empty() {
                    if calm {
                        let equity = ledger.equity(*currency, &marks).unwrap();
                        assert_eq!(figure, equity - began[i], "{context}");
                        exact += 1;
                    }
                    continue;
                }
                let held = ledger.position(&inst(symbol));
                let open = held.map_or(dec!(0), |p| {
                    p.checked_unrealized_pnl(marks[&inst(symbol)]).unwrap()
                });
                let before = ledger.daily_pnl(*currency) + open;
                assert!(figure <= before, "{context}: {figure} above {before}");
                if before <= dec!(-500) && open != dec!(0) {
                    // An order that adds to the holding.
                    let side = if held.unwrap().net_qty() > dec!(0) {
                        Buy
                    } else {
                        Sell
                    };
                    let last = marks.get(&inst(symbol)).copied();
                    let order = limit_order("x", symbol, side, 1, prices[i]);
                    let one = Decimal::ONE;
                    let refused = RiskGate::new(limits())
                        .check_order(&order, last, one, *currency, ledger, &marks, clock)
                        .unwrap_err();
                    assert!(
                        matches!(refused, RiskRejectReason::DailyLossExceeded { .. }),
                        "{context}: {refused}"
                    );
                    unsure_refused += 1;
                }
            }
        }
    }
    println!("exact {exact}, refused while unsure {unsure_refused}, jumps {jumps}, late {late}");
    assert!(exact > 300 && unsure_refused > 300 && jumps > 50 && late > 50);
}

#[test]
fn a_bar_that_ends_at_the_close_begins_the_next_day_and_one_before_it_does_not() {
    let refused_after = |from: i64, to: i64| {
        let db = TempDb::new("bars");
        db.process(|b| {
            trade(b, AAPL, Buy, 10, at(4, 15), 1000);
            bar(b, AAPL, from, to - 1, 700, 700);
        });
        db.process(|b| refused_at(b, at(5, 15), 700))
    };
    let minute = HOUR / 60;
    // A daily bar and the last minute of the session. Feeds end a bar just before the next.
    assert_eq!(refused_after(at(4, 14) + 30 * minute, at(4, 21)), None);
    assert_eq!(refused_after(at(4, 21) - minute, at(4, 21)), None);
    assert_eq!(refused_after(at(4, 18), at(4, 18) + minute), loss(3000));
}

#[test]
fn a_price_after_hours_is_not_the_close() {
    let db = TempDb::new("after_hours");
    db.process(|b| {
        trade(b, AAPL, Buy, 10, at(4, 15), 1000);
        let event = MarketEvent::Tick(Tick {
            instrument: inst(AAPL),
            ts_ns: at(4, 22),
            last: px(dec!(700)),
            size: Qty::new(dec!(1)),
            bid: None,
            ask: None,
            session: SessionState::PostMarket,
        });
        b.on_market(&event, at(4, 22)).unwrap();
    });
    db.process(|b| assert_eq!(refused_at(b, at(5, 15), 700), loss(3000)));
}

#[test]
fn a_loss_stays_when_the_holding_is_opened_again_in_another_currency() {
    let mut ledger = PortfolioLedger::new();
    let mut fill = |side, price: Decimal, currency| {
        let fill = Fill {
            client_order_id: "f".into(),
            venue_order_id: "f".into(),
            instrument: inst(AAPL),
            side,
            fill_price: px(price),
            fill_qty: Qty::new(dec!(10)),
            fee: Money::zero(currency),
            ts_ns: 0,
        };
        ledger.apply_fill(&fill, currency, Decimal::ONE).unwrap();
    };
    fill(Buy, dec!(1000), Currency::USD);
    fill(Sell, dec!(940), Currency::USD);
    fill(Buy, dec!(100), Currency::INR);
    let figure = |currency| {
        ledger
            .today_pnl(currency, |_| Some(px(dec!(90))))
            .unwrap()
            .0
    };
    assert_eq!(figure(Currency::USD), dec!(-600));
    assert_eq!(figure(Currency::INR), dec!(-100));
}

/// One run of a program: a quote made at `made`, the clock at `clock`, and an order at that price.
fn program(
    db: &TempDb,
    symbol: &str,
    (made, clock): (i64, i64),
    (price, prev_close): (i64, Option<i64>),
    (side, qty): (Side, i64),
) -> String {
    let mut paper = db.open();
    let tick = Tick {
        instrument: inst(symbol),
        ts_ns: made,
        last: px(price.into()),
        size: Qty::new(dec!(1)),
        bid: None,
        ask: None,
        session: SessionState::Regular,
    };
    let date = QuoteDate::of(&tick, prev_close.map(|p| px(p.into())), clock);
    paper.set_quote_dates(&BTreeMap::from([(inst(symbol), date)]));
    let mut b = PaperBroker::new(&mut paper, limits(), Currency::USD);
    b.on_market(&MarketEvent::Tick(tick), clock).unwrap();
    let id = format!("{made}-{clock}-{side:?}");
    let order = limit_order(&id, symbol, side, qty, price);
    match b.submit(&order, clock).unwrap().pop().unwrap() {
        ExecutionEvent::Rejected { reason, .. } => reason.split(" (").next().unwrap().into(),
        ExecutionEvent::Filled(_) => "filled".into(),
        other => format!("{other:?}"),
    }
}

#[test]
fn a_fill_from_a_day_the_clock_was_ahead_does_not_drop_a_holding() {
    // Day 5 is a Tuesday.
    let db = TempDb::new("order_of_fills");
    let (tue, wed, thu) = (at(5, 15), at(6, 15), at(7, 16));
    let sent = [
        program(
            &db,
            AAPL,
            (tue, tue + 48 * HOUR),
            (500, Some(500)),
            (Buy, 10),
        ),
        program(
            &db,
            AAPL,
            (tue + HOUR, tue + HOUR),
            (1000, Some(500)),
            (Buy, 10),
        ),
        program(&db, AAPL, (wed, wed), (600, Some(600)), (Sell, 10)),
    ];
    assert_eq!(sent, ["filled", "filled", "filled"]);
    // Down 3000 today and 4000 since the purchase.
    for (minute, prev) in [(0, Some(900)), (1, None)] {
        let now = thu + minute * HOUR / 60;
        let answer = program(&db, AAPL, (now, now), (600, prev), (Buy, 1));
        assert_eq!(Some(answer), loss(4000));
    }
    // An exit always passes.
    let out = program(&db, AAPL, (thu, thu), (600, Some(900)), (Sell, 1));
    assert_eq!(out, "filled");
}

#[test]
fn a_ledger_with_fills_out_of_order_opens() {
    let db = TempDb::new("reordered");
    let today = WallClock::new().now_ns().div_euclid(24 * HOUR);
    // Bought with the clock a day ahead, then sold and bought again in another currency.
    for (n, (side, currency, day)) in [
        ("BUY", "USD:2", today),
        ("SELL", "USD:2", today - 1),
        ("BUY", "INR:2", today - 1),
    ]
    .into_iter()
    .enumerate()
    {
        db.sql(&format!(
            "INSERT INTO fills (client_order_id, venue_order_id, instrument, side, fill_price,
                fill_qty, fee_amount, fee_currency, ts_ns, booked_ns)
             VALUES ('x{n}', 'x{n}', 'ALPACA:AAPL', '{side}', '100', '10', '0', '{currency}',
                {ts}, {ts})",
            ts = at(day, 15)
        ));
    }
    let paper = PaperBackplane::open(&db.0.join("paper.db")).unwrap();
    let held = paper.positions().unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(
        (held[0].currency, held[0].net_qty()),
        (Currency::INR, dec!(10))
    );
}

#[test]
fn a_loss_taken_while_the_clock_is_behind_counts_on_the_day_of_the_price() {
    let db = TempDb::new("behind_sale");
    let (tue, wed) = (at(5, 15), at(6, 15));
    program(&db, AAPL, (tue, tue), (1000, Some(1000)), (Buy, 10));
    let out = program(&db, AAPL, (wed, tue + 1), (940, Some(1000)), (Sell, 10));
    assert_eq!(out, "filled");
    let now = wed + 2 * HOUR;
    let answer = program(&db, MSFT, (now, now), (100, Some(100)), (Buy, 1));
    assert_eq!(Some(answer), loss(600));
}

#[test]
fn a_price_from_after_the_clocks_time_is_not_a_close() {
    for prev in [None, Some(1000)] {
        let db = TempDb::new("behind_price");
        let (tue, wed) = (at(5, 15), at(6, 15));
        program(&db, AAPL, (tue, tue), (1000, Some(1000)), (Buy, 10));
        let evening = at(5, 21) + HOUR / 2;
        let out = program(&db, AAPL, (wed, evening), (700, prev), (Sell, 1));
        assert_eq!(out, "filled");
        let now = wed + HOUR;
        let answer = program(&db, AAPL, (now, now), (700, prev), (Buy, 1));
        assert_eq!(Some(answer), loss(3000));
    }
}

#[test]
fn one_millisecond_before_the_close_is_the_close_and_one_minute_is_not() {
    let refused_after = |made: i64| {
        let db = TempDb::new("last_moment");
        db.process(|b| {
            trade(b, AAPL, Buy, 10, at(4, 15), 1000);
            quote(b, AAPL, made, 700);
        });
        db.process(|b| refused_at(b, at(5, 15), 700))
    };
    assert_eq!(refused_after(at(4, 21) - 1_000_000), None);
    assert_eq!(refused_after(at(4, 21) - HOUR / 60), loss(3000));
}

#[test]
fn a_quote_from_outside_regular_trading_is_no_start() {
    for session in [SessionState::PreMarket, SessionState::PostMarket] {
        for made in [at(4, 22), at(5, 10)] {
            let tick = Tick {
                instrument: inst(AAPL),
                ts_ns: made,
                last: px(dec!(20)),
                size: Qty::new(dec!(1)),
                bid: None,
                ask: None,
                session,
            };
            let date = QuoteDate::of(&tick, Some(px(dec!(10))), at(5, 11));
            assert_eq!((date.ts_ns, date.start), (None, None));
        }
    }
}

#[test]
fn the_doubt_about_a_clock_is_remembered_until_a_day_after() {
    let db = TempDb::new("doubt");
    let day = |day, hour| (at(day, hour), at(day, hour));
    program(&db, AAPL, day(5, 15), (1000, Some(1000)), (Buy, 10));
    let ahead = (at(5, 16), at(6, 16));
    program(&db, MSFT, ahead, (100, Some(100)), (Buy, 1));
    assert!(db.open().clock_in_doubt() || WallClock::new().now_ns() > at(6, 0));
    program(&db, MSFT, day(5, 17), (100, Some(100)), (Buy, 1));
    // The clock was right on days 6, 7 and 8, and AAPL lost 100 on each. Day 6 is the one it
    // showed too early, and day 7 the one after.
    let answers = [6, 7, 8].map(|d| {
        let price = 700 - (d - 6) * 10;
        program(&db, AAPL, day(d, 15), (price, Some(price + 10)), (Buy, 1))
    });
    assert_eq!(Some(answers[0].clone()), loss(3000));
    assert_eq!(Some(answers[1].clone()), loss(3100));
    assert_eq!(answers[2], "filled");
}

#[test]
fn a_price_from_a_clock_that_was_ahead_is_replaced() {
    let db = TempDb::new("future_price");
    let mut paper = db.open();
    let mut b = PaperBroker::new(&mut paper, limits(), Currency::USD);
    b.mark(inst(AAPL), px(dec!(2000)));
    quote(&mut b, MSFT, at(8, 15), 100);
    quote(&mut b, AAPL, at(5, 15), 1000);
    let raw = Connection::open(db.0.join("paper.db")).unwrap();
    let sql = "SELECT CAST(price AS INTEGER) FROM last_prices WHERE instrument = 'AUTO:AAPL'";
    let kept: i64 = raw.query_row(sql, [], |r| r.get(0)).unwrap();
    assert_eq!(kept, 1000);
}

#[test]
fn a_time_after_the_clock_is_noticed_on_the_event_and_on_the_other_quotes() {
    let (evening, wed) = (at(5, 21) + HOUR / 2, at(6, 15));
    let soon = HOUR / 60;
    // How far after the clock AAPL's price is dated, and whether that shows a wrong clock.
    let cases = [
        (wed, true),
        (evening + 3 * soon, true),
        (evening + soon, false),
    ];
    for (made, wrong) in cases {
        for on_event in [true, false] {
            let db = TempDb::new("noticed");
            program(
                &db,
                AAPL,
                (at(5, 15), at(5, 15)),
                (1000, Some(1000)),
                (Buy, 10),
            );
            let mut paper = db.open();
            if !on_event {
                let date = QuoteDate {
                    ts_ns: Some(made),
                    start: None,
                };
                paper.set_quote_dates(&BTreeMap::from([(inst(AAPL), date)]));
            }
            let mut b = PaperBroker::new(&mut paper, limits(), Currency::USD);
            if on_event {
                quote_late(&mut b, AAPL, made, evening, 700);
            } else {
                b.mark(inst(AAPL), px(dec!(700)));
                quote(&mut b, MSFT, evening, 100);
            }
            assert_eq!(paper.clock_in_doubt(), wrong);
            // Either way it is not Tuesday's close.
            let now = (wed + HOUR, wed + HOUR);
            let answer = program(&db, AAPL, now, (700, None), (Buy, 1));
            assert_eq!(Some(answer), loss(3000));
        }
    }
}

#[test]
fn a_symbol_first_traded_today_starts_at_its_last_price() {
    let db = TempDb::new("first_trade");
    db.process(|b| {
        quote(b, AAPL, at(4, 15), 1000);
        b.submit(&limit_order("w", AAPL, Buy, 10, 900), at(4, 15))
            .unwrap();
        quote(b, AAPL, at(4, 21), 1000);
    });
    db.process(|b| {
        quote(b, MSFT, at(5, 14), 100);
        // Yesterday's bar fills the order at 900. It does not end at the close.
        bar(b, AAPL, at(4, 18), at(4, 19), 900, 950);
        assert_eq!(b.ledger().fills.len(), 1);
    });
    // Down 60 from yesterday's close of 1000, up 40 from what it cost.
    db.process(|b| assert_eq!(refused_at(b, at(5, 15), 940), loss(600)));
}

/// The clock jumps ahead and back. Whenever that is noticed, the day is judged at least as strictly
/// as by the rule before: what was realized on the clock's day, and all that is unrealized.
#[test]
fn random_paper_trading_with_a_wrong_clock_is_never_looser_than_before() {
    const COIN: &str = "BINANCE:BTCUSDT";
    const DAY: i64 = 24 * HOUR;
    let markets = [
        (AAPL, Currency::USD, 14..21),
        (MSFT, Currency::USD, 14..21),
        (INFY, Currency::INR, 4..10),
        (COIN, Currency::USDT, 0..24),
    ];
    let loose = RiskLimits {
        max_order_notional: dec!(100000000),
        max_position_weight_pct: dec!(1000000),
        max_daily_loss: dec!(100000000),
        kill_switch_armed: false,
    };
    let (mut doubted, mut refused, mut exits, mut jumps) = (0, 0, 0, [0, 0]);
    for seed in 0..60_u64 {
        let mut state = seed * 7_919 + 3;
        let mut below = move |n: i64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) as i64 % n
        };
        let db = TempDb::new(&format!("clock{seed}"));
        db.open()
            .deposit(Money::new(dec!(100000), Currency::USDT))
            .unwrap();
        let mut paper = db.open();
        // Price, when it was made and the close before.
        let mut quotes = [(1000_i64, at(4, 0), 1000_i64); 4];
        let mut now = at(4, 14);
        let mut own: Vec<Option<Position>> = vec![None; 4];
        let mut realized: Vec<(Currency, i64, Decimal)> = Vec::new();
        let (mut behind_on, mut shown, mut shown_noticed) = (None, None, false);
        for step in 0..70 {
            let most = if below(9) == 0 { 60 } else { 8 };
            now += (1 + below(most)) * HOUR;
            let (today, hour) = (now.div_euclid(DAY), now.div_euclid(HOUR).rem_euclid(24));
            let weekend = (today + 3).rem_euclid(7) > 4;
            for ((price, made, close), (symbol, _, open)) in quotes.iter_mut().zip(&markets) {
                let coin = *symbol == COIN;
                if coin || (open.contains(&hour) && !weekend) {
                    if made.div_euclid(DAY) != today {
                        *close = *price;
                    }
                    *price = (*price * (90 + below(21)) / 100).clamp(50, 20000);
                    *made = now;
                }
            }
            let shift = match below(12) {
                0 => (1 + below(3)) * DAY + below(8) * HOUR,
                1 => -((1 + below(3)) * DAY + below(8) * HOUR),
                _ => 0,
            };
            let clock = now + shift;
            let clock_day = clock.div_euclid(DAY);
            if below(3) == 0 {
                paper = db.open();
            }

            let ticks = [0, 1, 2, 3].map(|i| Tick {
                instrument: inst(markets[i].0),
                ts_ns: quotes[i].1,
                last: px(quotes[i].0.into()),
                size: Qty::new(dec!(1)),
                bid: None,
                ask: None,
                session: SessionState::Regular,
            });
            let with_close = below(4) > 0;
            let dates = [0, 1, 2, 3].map(|i| {
                let close = with_close.then(|| px(quotes[i].2.into()));
                let date = QuoteDate::of(&ticks[i], close, clock);
                (ticks[i].instrument.clone(), date)
            });
            paper.set_quote_dates(&dates.into());
            let i = below(4) as usize;
            let mut b = PaperBroker::new(&mut paper, loose, Currency::USD);
            for tick in &ticks {
                b.mark(tick.instrument.clone(), tick.last);
            }
            b.on_market(&MarketEvent::Tick(ticks[i].clone()), clock)
                .unwrap();
            let side = if below(2) == 0 { Buy } else { Sell };
            let order = limit_order(
                &format!("o{step}"),
                markets[i].0,
                side,
                1 + below(9),
                quotes[i].0,
            );
            let out = b.submit(&order, clock).unwrap();
            let [ExecutionEvent::Filled(fill)] = &out[..] else {
                panic!("{out:?}");
            };
            let position = own[i].get_or_insert_with(|| {
                Position::new(fill.instrument.clone(), markets[i].1, Decimal::ONE)
            });
            let result = position.apply_fill(fill).unwrap();
            realized.push((markets[i].1, clock_day, result));

            if shift != 0 {
                jumps[usize::from(shift < 0)] += 1;
                if shift < 0 {
                    behind_on = Some(today);
                } else {
                    shown_noticed &= shown >= Some(clock_day);
                    shown = shown.max(Some(clock_day));
                }
                continue;
            }
            let context = format!("seed {seed} step {step}");
            let earlier = shown > Some(today);
            shown_noticed |= earlier;
            let known_wrong =
                behind_on == Some(today) || earlier || (shown_noticed && shown == Some(today));
            assert!(paper.clock_in_doubt() || !known_wrong, "{context}");
            if !paper.clock_in_doubt() {
                continue;
            }
            doubted += 1;
            let ledger = paper.ledger();
            let marks: BTreeMap<_, _> = ticks
                .iter()
                .map(|t| (t.instrument.clone(), t.last))
                .collect();
            let held = |i: usize| own[i].as_ref().map_or(dec!(0), Position::net_qty);
            for currency in [Currency::USD, Currency::INR, Currency::USDT] {
                let price_of = |i: &InstrumentId| marks.get(i).copied();
                let (figure, _) = ledger.today_pnl(currency, price_of).unwrap();
                let day = realized
                    .iter()
                    .filter(|r| r.0 == currency && r.1 == today)
                    .map(|r| r.2);
                let open = own.iter().flatten().filter(|p| p.currency == currency);
                let open = open.map(|p| p.checked_unrealized_pnl(marks[&p.instrument]).unwrap());
                let before = day.sum::<Decimal>() + open.sum::<Decimal>();
                assert!(figure <= before, "{context}: {figure} above {before}");
                if before > dec!(-500) {
                    continue;
                }
                for i in (0..4).filter(|i| markets[*i].1 == currency) {
                    for side in [Buy, Sell] {
                        let order = limit_order("x", markets[i].0, side, 1, quotes[i].0);
                        let (last, one) = (Some(ticks[i].last), Decimal::ONE);
                        let answer = RiskGate::new(limits())
                            .check_order(&order, last, one, currency, ledger, &marks, now);
                        if held(i) * side.sign() < dec!(0) {
                            assert_eq!(answer, Ok(()), "{context}: an exit was refused");
                            exits += 1;
                        } else {
                            assert!(
                                matches!(answer, Err(RiskRejectReason::DailyLossExceeded { .. })),
                                "{context}: {answer:?}"
                            );
                            refused += 1;
                        }
                    }
                }
            }
        }
    }
    println!("in doubt {doubted}, refused {refused}, exits {exits}, ahead and behind {jumps:?}");
    assert!(doubted > 500 && refused > 500 && exits > 200 && jumps[0] > 100 && jumps[1] > 100);
}

/// Whether a quote with the clock at `clock` leaves the clock in doubt.
fn doubt_at(db: &TempDb, clock: i64) -> bool {
    let mut paper = db.open();
    let mut b = PaperBroker::new(&mut paper, limits(), Currency::USD);
    quote(&mut b, MSFT, clock, 100);
    paper.clock_in_doubt()
}

#[test]
fn two_programs_around_midnight_do_not_doubt_the_clock() {
    let (midnight, second) = (at(6, 0), HOUR / 3600);
    // One program takes its time before a slow download, the other is done by then.
    for (behind, wrong) in [(second, false), (180 * second, true)] {
        let db = TempDb::new("midnight");
        program(&db, AAPL, (at(5, 15), at(5, 15)), (1000, None), (Buy, 10));
        let sale = midnight + second;
        program(&db, AAPL, (sale, sale), (940, None), (Sell, 10));
        assert_eq!(doubt_at(&db, midnight - behind), wrong);
        assert_eq!(doubt_at(&db, midnight + 2 * second), wrong);
        // The loss of the new day counts for both programs.
        let clock = midnight - second;
        let answer = program(&db, MSFT, (clock, clock), (100, None), (Buy, 1));
        assert_eq!(Some(answer), loss(600));
    }
}

#[test]
fn a_stored_price_from_after_the_clocks_time_shows_a_wrong_clock() {
    let db = TempDb::new("stored_later");
    assert!(!doubt_at(&db, at(5, 20)));
    assert!(doubt_at(&db, at(5, 15)));
}

#[test]
fn fills_booked_out_of_order_show_a_wrong_clock() {
    for (days, wrong) in [([7, 6], true), ([6, 7], false)] {
        let db = TempDb::new("booked_order");
        for (n, day) in days.into_iter().enumerate() {
            db.sql(&format!(
                "INSERT INTO fills (client_order_id, venue_order_id, instrument, side, fill_price,
                    fill_qty, fee_amount, fee_currency, ts_ns, booked_ns)
                 VALUES ('x{n}', 'x{n}', '{AAPL}', 'BUY', '100', '1', '0', 'USD:2', {ts}, {ts})",
                ts = at(day, 15)
            ));
        }
        assert_eq!(doubt_at(&db, at(7, 16)), wrong);
    }
}

#[test]
fn only_a_share_quote_moves_an_order_to_its_day() {
    for (symbol, day) in [(AAPL, 6), ("COINBASE:BTC-USD", 5)] {
        let db = TempDb::new("moved");
        let out = program(&db, symbol, (at(6, 15), at(5, 15)), (100, None), (Buy, 1));
        assert_eq!(out, "filled");
        let raw = Connection::open(db.0.join("paper.db")).unwrap();
        let booked: i64 = raw
            .query_row("SELECT booked_ns FROM fills", [], |r| r.get(0))
            .unwrap();
        assert_eq!(booked.div_euclid(24 * HOUR), day, "{symbol}");
    }
}
