//! Stop orders that wait in the paper account.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::BTreeMap;
use std::path::PathBuf;
use stockwise_engine::fill::{order_type_of, stop_mistake};
use stockwise_engine::{CostModel, PaperBackplane, QuoteDate, SplitOutcome};
use stockwise_types::{
    Bar, Currency, ExecutionEvent, Fill, InstrumentId, MarketEvent, Money, OrderIntent, OrderType,
    Price, Qty, RiskLimits, SessionState, Side, Split, SplitRatio, Tick, TimeInForce,
};

const HOUR_NS: i64 = 3_600 * 1_000_000_000;
const DAY_NS: i64 = 24 * HOUR_NS;
/// Monday 4 January 2027, 05:00 UTC: 10:30 in India.
const MONDAY: i64 = 20_822 * DAY_NS + 5 * HOUR_NS;

struct Account(PathBuf);

impl Account {
    /// Ten shares of INFY.NS, bought for 1100.
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("sw-stops-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let account = Self(dir);
        let mut paper = account.open();
        paper
            .deposit(Money::new(dec!(100000), Currency::INR))
            .unwrap();
        account.send("buy", Side::Buy, dec!(10), OrderType::Market, MONDAY);
        assert_eq!(account.tick(dec!(1100), MONDAY).len(), 1);
        account
    }

    fn open(&self) -> PaperBackplane {
        PaperBackplane::open(&self.0.join("paper.db")).unwrap()
    }

    /// Place an order that waits, in a program of its own.
    fn send(&self, id: &str, side: Side, qty: Decimal, order_type: OrderType, at_ns: i64) {
        let order = OrderIntent::Submit {
            client_order_id: id.into(),
            instrument: infy(),
            side,
            qty: Qty::new(qty),
            order_type,
            tif: TimeInForce::Gtc,
        };
        let (free, last) = (CostModel::none(), px(dec!(1100)));
        let marks = BTreeMap::from([(infy(), last)]);
        let sent = self.open().submit_for_next_price(
            &order,
            last,
            Currency::INR,
            &free,
            &risk(),
            &marks,
            at_ns,
        );
        assert!(
            matches!(sent, Ok(ExecutionEvent::Accepted { .. })),
            "{sent:?}"
        );
    }

    /// Show a price to the waiting orders, after a restart.
    fn see(&self, event: &MarketEvent, at_ns: i64) -> Vec<ExecutionEvent> {
        let mut paper = self.open();
        let marks = BTreeMap::from([(infy(), px(dec!(1100)))]);
        if let MarketEvent::Tick(tick) = event {
            let date = QuoteDate::of(tick, None, at_ns);
            paper.set_quote_dates(&BTreeMap::from([(infy(), date)]));
        }
        paper.on_market(event, &risk(), &marks, at_ns).unwrap()
    }

    fn tick(&self, price: Decimal, at_ns: i64) -> Vec<ExecutionEvent> {
        let tick = Tick {
            instrument: infy(),
            ts_ns: at_ns,
            last: px(price),
            size: Qty::new(dec!(1)),
            bid: None,
            ask: None,
            session: SessionState::Regular,
        };
        self.see(&MarketEvent::Tick(tick), at_ns)
    }

    /// A day of trading: open, high, low and close.
    fn day(&self, n: i64, [open, high, low, close]: [i64; 4]) -> Vec<ExecutionEvent> {
        let open_ts_ns = MONDAY + n * DAY_NS - 5 * HOUR_NS / 4;
        let close_ts_ns = open_ts_ns + 25 * HOUR_NS / 4 - 1;
        let bar = Bar {
            instrument: infy(),
            open_ts_ns,
            close_ts_ns,
            open: px(open.into()),
            high: px(high.into()),
            low: px(low.into()),
            close: px(close.into()),
            volume: dec!(1000000),
        };
        self.see(&MarketEvent::Bar(bar), close_ts_ns)
    }

    fn held(&self) -> Decimal {
        let paper = self.open();
        let position = paper.ledger().position(&infy());
        position.map_or(Decimal::ZERO, |p| p.net_qty())
    }

    fn waiting(&self) -> Vec<(Decimal, OrderType)> {
        let open = self.open().open_orders().unwrap().into_iter();
        open.map(|o| (o.qty.as_decimal(), o.order_type)).collect()
    }
}

impl Drop for Account {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn infy() -> InstrumentId {
    "INFY.NS".parse().unwrap()
}

fn px(price: Decimal) -> Price {
    Price::try_new(price).unwrap()
}

fn risk() -> RiskLimits {
    RiskLimits {
        max_order_notional: dec!(1000000),
        max_position_weight_pct: dec!(100),
        max_daily_loss: dec!(1000000),
        kill_switch_armed: false,
    }
}

fn stop(trigger: Decimal) -> OrderType {
    order_type_of(None, Some(px(trigger)))
}

fn filled(events: &[ExecutionEvent]) -> &Fill {
    match events {
        [ExecutionEvent::Filled(fill)] => fill,
        other => panic!("{other:?}"),
    }
}

#[test]
fn it_waits_over_days_and_restarts_and_sells_at_the_stop() {
    let account = Account::new("waits");
    account.send("stop", Side::Sell, dec!(10), stop(dec!(1050)), MONDAY + 1);
    assert!(account.day(1, [1100, 1120, 1051, 1110]).is_empty());
    assert!(account.day(2, [1110, 1130, 1080, 1090]).is_empty());
    let events = account.day(3, [1090, 1095, 1040, 1045]);
    assert_eq!(filled(&events).fill_price, px(dec!(1050)));
    assert_eq!((account.held(), account.waiting()), (dec!(0), vec![]));
}

#[test]
fn after_a_gap_it_fills_at_the_price_that_was_there() {
    let account = Account::new("gap");
    account.send("stop", Side::Sell, dec!(10), stop(dec!(1050)), MONDAY + 1);
    let events = account.day(1, [1000, 1080, 990, 1070]);
    assert_eq!(filled(&events).fill_price, px(dec!(1000)));

    // The same from a quote, and for a buy above the price.
    let account = Account::new("gap-buy");
    account.send("stop", Side::Buy, dec!(5), stop(dec!(1150)), MONDAY + 1);
    let events = account.tick(dec!(1200), MONDAY + DAY_NS);
    assert_eq!(filled(&events).fill_price, px(dec!(1200)));
    assert_eq!(account.held(), dec!(15));
}

#[test]
fn with_a_limit_it_sells_for_no_less_and_may_not_sell_at_all() {
    let account = Account::new("limit");
    let order = order_type_of(Some(px(dec!(1040))), Some(px(dec!(1050))));
    account.send("stop", Side::Sell, dec!(10), order, MONDAY + 1);
    // It opens below the limit and stays there.
    assert!(account.day(1, [1000, 1030, 990, 1020]).is_empty());
    let limit = OrderType::Limit {
        price: px(dec!(1040)),
    };
    assert_eq!(account.waiting(), [(dec!(10), limit)]);
    let events = account.day(2, [1020, 1060, 1010, 1055]);
    assert_eq!(filled(&events).fill_price, px(dec!(1040)));
}

#[test]
fn a_split_moves_the_stop_with_the_shares() {
    let account = Account::new("split");
    account.send("stop", Side::Sell, dec!(10), stop(dec!(1050)), MONDAY + 1);
    let split = Split {
        instrument: infy(),
        ex_ns: MONDAY + DAY_NS - 5 * HOUR_NS / 4,
        ratio: SplitRatio::try_new(dec!(2), dec!(1)),
    };
    let booked = account.open().book_split(&split, MONDAY + DAY_NS).unwrap();
    assert!(matches!(booked, SplitOutcome::Booked(_)), "{booked:?}");
    assert_eq!(account.waiting(), [(dec!(20), stop(dec!(525)))]);
    // The new price of 550 is no fall.
    assert!(account.day(1, [550, 560, 540, 545]).is_empty());
    let events = account.day(2, [540, 545, 520, 522]);
    let fill = filled(&events);
    assert_eq!(
        (fill.fill_qty.as_decimal(), fill.fill_price),
        (dec!(20), px(dec!(525)))
    );
    assert_eq!(account.held(), dec!(0));
}

#[test]
fn it_never_sells_more_than_what_is_left() {
    for (sold, left) in [(dec!(4), dec!(6)), (dec!(10), dec!(0))] {
        let account = Account::new(&format!("left-{left}"));
        account.send("stop", Side::Sell, dec!(10), stop(dec!(1050)), MONDAY + 1);
        account.send("hand", Side::Sell, sold, OrderType::Market, MONDAY + 2);
        let events = account.tick(dec!(1100), MONDAY + HOUR_NS);
        assert_eq!(filled(&events).client_order_id, "hand");
        assert_eq!(account.held(), left);
        let events = account.day(1, [1040, 1045, 1030, 1035]);
        if left.is_zero() {
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, ExecutionEvent::Filled(_))),
                "{events:?}"
            );
        } else {
            // The part that is no longer held is refused, with a reason.
            let [
                ExecutionEvent::Filled(fill),
                ExecutionEvent::Rejected { reason, .. },
            ] = &events[..]
            else {
                panic!("{events:?}")
            };
            assert_eq!(fill.fill_qty.as_decimal(), left);
            assert!(reason.contains("nothing is left"), "{reason}");
        }
        assert_eq!((account.held(), account.waiting()), (dec!(0), vec![]));
    }
}

#[test]
fn prices_from_before_it_was_placed_do_not_count() {
    let account = Account::new("before");
    // Placed on Monday at noon; the low of that morning is no reason to sell.
    account.send(
        "stop",
        Side::Sell,
        dec!(10),
        stop(dec!(1050)),
        MONDAY + 2 * HOUR_NS,
    );
    assert!(account.day(0, [1060, 1110, 1000, 1100]).is_empty());
    assert_eq!(account.waiting().len(), 1);
}

#[test]
fn a_stop_that_makes_no_sense_is_explained() {
    let last = px(dec!(1100));
    let why = |side, limit: Option<Decimal>, stop: Decimal| {
        stop_mistake(order_type_of(limit.map(px), Some(px(stop))), side, last)
    };
    assert_eq!(why(Side::Sell, None, dec!(1050)), None);
    assert_eq!(why(Side::Buy, None, dec!(1150)), None);
    assert_eq!(why(Side::Sell, Some(dec!(1050)), dec!(1050)), None);
    assert_eq!(why(Side::Buy, Some(dec!(1160)), dec!(1150)), None);
    for (side, limit, stop, said) in [
        (Side::Sell, None, dec!(1100), "waits for a lower price"),
        (Side::Sell, None, dec!(1150), "waits for a lower price"),
        (Side::Buy, None, dec!(1050), "waits for a higher price"),
        (Side::Sell, Some(dec!(1060)), dec!(1050), "above the stop"),
        (Side::Buy, Some(dec!(1140)), dec!(1150), "below the stop"),
    ] {
        let why = why(side, limit, stop).unwrap();
        assert!(why.contains(said), "{why}");
    }
    for order_type in [OrderType::Market, order_type_of(Some(last), None)] {
        assert_eq!(stop_mistake(order_type, Side::Sell, last), None);
    }
}
