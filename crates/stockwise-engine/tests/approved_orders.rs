//! `at entry` for an order that a person approves: the strategy hears first that it was not sent, and much later of
//! its fill.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::BTreeMap;
use std::sync::Arc;
use stockwise_bus::{EventEnvelope, EventPriority, MonotonicSeq, SimulatedClock};
use stockwise_engine::{
    EarningsCalendar, PortfolioLedger, Strategy, StrategyContext, TomlStrategySpec,
};
use stockwise_types::{
    Bar, Currency, ExecutionEvent, Fill, InstrumentId, MarketEvent, Money, OrderIntent, Price, Qty,
    Side,
};

const DAY: i64 = 24 * 60 * 60 * 1_000_000_000;

fn inst() -> InstrumentId {
    "AAPL".parse().unwrap()
}

fn px(price: i64) -> Price {
    Price::try_new(price.into()).unwrap()
}

/// Buys above the two bars before, and sells on a close below that level. `more` are lines of the file.
fn level(more: &str) -> Box<dyn Strategy> {
    let text = format!(
        "name = \"level\"\nkind = \"rules\"\nentry = [\"close > highest(2)\"]\n\
         exit = [\"close < highest(2) at entry\"]\n{more}\n"
    );
    let spec = TomlStrategySpec::from_toml(&text).unwrap();
    let spec = spec.with_symbols(&[inst()]);
    let calendar = Arc::new(EarningsCalendar::default());
    spec.with_earnings(calendar).build().unwrap()
}

struct Desk {
    strategy: Box<dyn Strategy>,
    ledger: PortfolioLedger,
    prices: BTreeMap<InstrumentId, Price>,
    clock: SimulatedClock,
    day: i64,
}

impl Desk {
    fn new(strategy: Box<dyn Strategy>) -> Self {
        let mut ledger = PortfolioLedger::new();
        ledger.set_cash(Money::new(dec!(100_000), Currency::USD));
        Self {
            strategy,
            ledger,
            prices: BTreeMap::new(),
            clock: SimulatedClock::new(0),
            day: 0,
        }
    }

    /// Show the next day. Gives the side and the id of the order that the strategy asks for.
    fn close(&mut self, price: i64) -> Option<(Side, String)> {
        let day = self.day;
        self.day += 1;
        let bar = Bar {
            instrument: inst(),
            open_ts_ns: day * DAY,
            close_ts_ns: day * DAY + DAY / 2,
            open: px(price),
            high: px(price),
            low: px(price),
            close: px(price),
            volume: dec!(1_000),
        };
        self.prices.insert(inst(), px(price));
        let seq = MonotonicSeq(day.unsigned_abs());
        let (at_ns, event) = (bar.close_ts_ns, MarketEvent::Bar(bar));
        let env = EventEnvelope::new(seq, at_ns, EventPriority::Market, event);
        let ctx = StrategyContext::new(&self.clock, &self.ledger, &self.prices);
        let mut asked = self.strategy.on_event(&env, &ctx);
        asked.extend(self.strategy.on_bars_end(at_ns, &[], &ctx));
        assert!(asked.len() < 2, "{asked:?}");
        asked.pop().map(|intent| match intent {
            OrderIntent::Submit {
                client_order_id,
                side,
                ..
            } => (side, client_order_id),
            other => panic!("{other:?}"),
        })
    }

    /// The id of the purchase that the strategy asks for at this price.
    fn signal(&mut self, price: i64) -> String {
        let (side, id) = self.close(price).expect("a signal");
        assert_eq!(side, Side::Buy);
        id
    }

    fn tell(&mut self, event: ExecutionEvent) {
        let env = EventEnvelope::new(MonotonicSeq(0), 0, EventPriority::Execution, event);
        let ctx = StrategyContext::new(&self.clock, &self.ledger, &self.prices);
        self.strategy.on_execution(&env, &ctx);
    }

    fn refuse(&mut self, id: &str) {
        self.tell(ExecutionEvent::Rejected {
            client_order_id: id.into(),
            reason: "not sent".into(),
        });
    }

    /// The order `id` was not sent, and `waits_as` waits for an approval.
    fn stage(&mut self, id: &str, waits_as: &str) {
        self.strategy.on_staged(id, waits_as);
        self.refuse(id);
    }

    /// Buy in the account, without a word to the strategy.
    fn buy(&mut self, id: &str) -> Fill {
        let fill = Fill {
            client_order_id: id.into(),
            venue_order_id: format!("paper-{id}"),
            instrument: inst(),
            side: Side::Buy,
            fill_price: px(105),
            fill_qty: Qty::new(dec!(3)),
            fee: Money::new(dec!(0), Currency::USD),
            ts_ns: self.day * DAY,
        };
        self.ledger
            .apply_fill(&fill, Currency::USD, Decimal::ONE)
            .unwrap();
        fill
    }

    fn fill(&mut self, id: &str) {
        let fill = self.buy(id);
        self.tell(ExecutionEvent::Filled(fill));
    }

    fn sells(&mut self, price: i64) -> bool {
        self.close(price)
            .is_some_and(|(side, _)| side == Side::Sell)
    }
}

/// After two signals, whose levels are 100 and 102.
fn two_signals() -> (Desk, String, String) {
    let mut desk = Desk::new(level("order_qty = \"3\""));
    assert!(desk.close(100).is_none() && desk.close(100).is_none());
    let first = desk.signal(102);
    desk.stage(&first, &first.clone());
    let second = desk.signal(104);
    (desk, first, second)
}

#[test]
fn the_level_is_that_of_the_order_that_waited() {
    let (mut desk, first, second) = two_signals();
    desk.stage(&second, &first);
    desk.fill(&first);
    assert!(!desk.sells(101));
    assert!(desk.sells(99));

    let (mut desk, _, second) = two_signals();
    desk.stage(&second, &second);
    desk.fill(&second);
    assert!(desk.sells(101));
}

#[test]
fn a_replaced_or_unknown_order_has_no_level() {
    let (mut desk, first, second) = two_signals();
    desk.stage(&second, &second);
    desk.fill(&first);
    assert!(!desk.sells(99));

    // An earlier start of `run` staged it.
    let (mut desk, first, second) = two_signals();
    desk.stage(&second, "run-1-level-9");
    desk.fill(&first);
    assert!(!desk.sells(99));
}

/// Such as by the risk limits. The earlier order still waits.
#[test]
fn a_refused_signal_leaves_the_waiting_order_its_level() {
    let (mut desk, first, second) = two_signals();
    desk.refuse(&second);
    desk.fill(&first);
    assert!(!desk.sells(101));
    assert!(desk.sells(99));

    let (mut desk, _, second) = two_signals();
    desk.refuse(&second);
    desk.fill(&second);
    assert!(!desk.sells(99));
}

#[test]
fn a_cancelled_order_loses_its_level() {
    let (mut desk, first, second) = two_signals();
    desk.stage(&second, &first);
    desk.tell(ExecutionEvent::Cancelled {
        client_order_id: first.clone(),
    });
    desk.fill(&first);
    assert!(!desk.sells(99));
}

#[test]
fn a_position_opened_by_hand_has_no_level_while_an_order_waits() {
    let (mut desk, first, second) = two_signals();
    desk.stage(&second, &first);
    desk.buy("cli-1");
    assert!(!desk.sells(99));
    // Also once the approved order adds to it.
    desk.fill(&first);
    assert!(!desk.sells(98));
}

#[test]
fn a_signal_that_goes_on_for_long_keeps_one_set_of_values() {
    for repeats in [false, true] {
        let mut desk = Desk::new(level("order_qty = \"3\""));
        assert!(desk.close(100).is_none() && desk.close(100).is_none());
        let first = desk.signal(102);
        desk.stage(&first, &first.clone());
        let size = |desk: &Desk| desk.strategy.save().unwrap().to_string().len();
        let after_one = size(&desk);
        for n in 0..500 {
            let id = desk.signal(104 + n);
            desk.stage(&id, if repeats { &first } else { &id });
        }
        assert!(size(&desk) < after_one + 20, "{:?}", desk.strategy.save());
    }
}

/// `run --once` ends between the signal and the fill.
#[test]
fn the_level_of_a_waiting_order_is_saved() {
    let (mut desk, first, second) = two_signals();
    desk.stage(&second, &first);
    let saved = desk.strategy.save().unwrap();
    let mut next = Desk::new(level("order_qty = \"3\""));
    for price in [100, 100, 102, 104] {
        next.close(price);
    }
    next.strategy.restore(&saved).unwrap();
    next.fill(&first);
    assert!(!next.sells(101));
    assert!(next.sells(99));
}

/// A file of an older version does not have the field.
#[test]
fn an_older_saved_state_can_be_read() {
    let (desk, ..) = two_signals();
    let mut saved = desk.strategy.save().unwrap();
    assert!(saved.as_object_mut().unwrap().remove("staged").is_some());
    level("order_qty = \"3\"").restore(&saved).unwrap();
}

#[test]
fn every_wrapper_passes_it_on() {
    for more in [
        "size = \"10%\"",
        "order_qty = \"3\"\nmax_positions = 1",
        "order_qty = \"3\"\ntrailing_stop_pct = \"50\"",
        "order_qty = \"3\"\nmax_drawdown_pct = \"50\"",
        "order_qty = \"3\"\navoid_earnings_days = 2",
    ] {
        let mut desk = Desk::new(level(more));
        assert!(desk.close(100).is_none() && desk.close(100).is_none());
        let id = desk.signal(102);
        desk.stage(&id, &id.clone());
        desk.fill(&id);
        assert!(!desk.sells(101), "{more}");
        assert!(desk.sells(99), "{more}");
    }
}
