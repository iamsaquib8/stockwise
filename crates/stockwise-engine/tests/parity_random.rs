//! Random orders on random prices must trade the same in a backtest and in paper trading, and no
//! fill may add more to a position than the order limit allows.
//!
//! Runs 1,500 sequences. Set `STOCKWISE_RANDOM_SEQUENCES` to try more.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::BTreeMap;
use stockwise_engine::{
    Broker, FillTiming, OrderTerms, PaperBackplane, PaperBroker, PortfolioLedger, SimBroker,
    StartPrice,
};
use stockwise_types::{
    Bar, BookLevel, Currency, ExecutionEvent, Fill, InstrumentId, MarketEvent, Money, OrderBookL2,
    OrderIntent, OrderType, Price, Qty, RiskLimits, SessionState, Side, Tick, TimeInForce,
};

const HOUR: i64 = 3_600 * 1_000_000_000;
const LIMIT: Decimal = dec!(10000);

struct Random(u64);

impl Random {
    /// A number from 0 up to but not including `n`.
    fn below(&mut self, n: i64) -> i64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (self.0 >> 33) as i64 % n
    }

    /// `price` moved by up to `pct` percent either way.
    fn near(&mut self, price: i64, pct: i64) -> i64 {
        (price * (100 + self.below(2 * pct + 1) - pct) / 100).max(2)
    }

    fn event(&mut self, instrument: InstrumentId, ts_ns: i64, price: i64) -> MarketEvent {
        let level = |p: i64, q: i64| BookLevel {
            price: px(p),
            qty: Qty::new(Decimal::from(q)),
        };
        match self.below(4) {
            0 => MarketEvent::Tick(Tick {
                instrument,
                ts_ns,
                last: px(price),
                size: Qty::new(dec!(1)),
                bid: Some(px(price - 1)),
                ask: Some(px(price + 1)),
                session: SessionState::Regular,
            }),
            1 => MarketEvent::BookSnapshot(OrderBookL2 {
                instrument,
                ts_ns,
                bids: vec![
                    level(price - 1, 60),
                    level(self.near(price, 5).min(price - 1), 90),
                ],
                asks: vec![
                    level(price + 1, 60),
                    level(self.near(price, 5).max(price + 1), 90),
                ],
            }),
            _ => {
                let (a, b, close) = (
                    self.near(price, 6),
                    self.near(price, 6),
                    self.near(price, 4),
                );
                MarketEvent::Bar(Bar {
                    instrument,
                    open_ts_ns: ts_ns,
                    close_ts_ns: ts_ns + HOUR - 1,
                    open: px(price),
                    high: px(price.max(a).max(b).max(close)),
                    low: px(price.min(a).min(b).min(close)),
                    close: px(close),
                    volume: dec!(1000),
                })
            }
        }
    }

    fn order(&mut self, id: String, instrument: InstrumentId, price: i64) -> OrderIntent {
        let far = if self.below(10) == 0 { 90 } else { 8 };
        let (a, b) = (px(self.near(price, far)), px(self.near(price, 8)));
        OrderIntent::Submit {
            client_order_id: id,
            instrument,
            side: if self.below(2) == 0 {
                Side::Buy
            } else {
                Side::Sell
            },
            qty: Qty::new(Decimal::from(10 * (1 + self.below(20)))),
            order_type: match self.below(5) {
                0 | 1 => OrderType::Market,
                2 => OrderType::Limit { price: a },
                3 => OrderType::Stop { trigger: a },
                _ => OrderType::StopLimit {
                    trigger: a,
                    limit: b,
                },
            },
            tif: [
                TimeInForce::Gtc,
                TimeInForce::Gtc,
                TimeInForce::Day,
                TimeInForce::Ioc,
                TimeInForce::Fok,
            ][self.below(5) as usize],
        }
    }
}

fn px(v: i64) -> Price {
    Price::try_new(Decimal::from(v)).unwrap()
}

/// How often the cases the limit is about came up, so that the test cannot pass without them.
#[derive(Debug, Default)]
struct Seen {
    fills: usize,
    /// Exits over the limit.
    large_exits: usize,
    /// Accepted entries whose price moved over the limit before they filled.
    gaps: usize,
    /// Former exits cut down to the position, or refused.
    stopped: usize,
}

/// What the test itself knows, to judge the brokers by.
#[derive(Default)]
struct Judge {
    held: BTreeMap<InstrumentId, Decimal>,
    /// Waiting orders, and whether each was accepted as an entry.
    entries: BTreeMap<String, bool>,
    seen: Seen,
}

fn shrinks(from: Decimal, to: Decimal) -> bool {
    !from.is_zero() && to.abs() < from.abs() && (to.is_zero() || (to > dec!(0)) == (from > dec!(0)))
}

impl Judge {
    fn held(&self, instrument: &InstrumentId) -> Decimal {
        self.held.get(instrument).copied().unwrap_or_default()
    }

    /// Judge the fills in `events`. `at_once` is set for those an order got when it was placed.
    fn fills(&mut self, events: &[ExecutionEvent], at_once: bool, allow_short: bool) {
        for (i, event) in events.iter().enumerate() {
            let ExecutionEvent::Filled(f) = event else {
                let entry = self.entries.get(event.client_order_id()).copied();
                if !at_once
                    && entry == Some(false)
                    && matches!(event, ExecutionEvent::Rejected { reason, .. } if reason.contains("exceeds limit"))
                {
                    self.seen.stopped += 1;
                    let id = event.client_order_id();
                    let cut = events[..i].iter().any(|e| e.client_order_id() == id);
                    assert!(!cut || events[i - 1].client_order_id() == id);
                }
                continue;
            };
            self.seen.fills += 1;
            let before = self.held(&f.instrument);
            let after = before + f.side.sign() * f.fill_qty.as_decimal();
            self.held.insert(f.instrument.clone(), after);
            assert!(allow_short || after >= dec!(0), "short: {f:?}");
            let over = f.notional(Decimal::ONE).unwrap() > LIMIT;
            if !over {
                continue;
            }
            if shrinks(before, after) {
                self.seen.large_exits += 1;
            } else {
                // The documented gap rule: only a waiting order that was within the limit when it
                // was accepted as an entry may exceed it.
                assert!(
                    !at_once && self.entries[&f.client_order_id],
                    "position {before} to {after}: {f:?}"
                );
                self.seen.gaps += 1;
            }
        }
    }

    /// Note how a new or amended order was accepted. `others` waits on its side.
    fn accepted(
        &mut self,
        order: &stockwise_engine::OpenOrder,
        others: Decimal,
        last: Option<Price>,
    ) {
        let (sign, qty) = (order.side.sign(), order.qty.as_decimal());
        let held = self.held(&order.instrument);
        let alone = shrinks(held, held + sign * qty);
        let covered = held + sign * others;
        let exit = alone && shrinks(covered, covered + sign * qty);
        let Some(last) = last.map(|p| p.as_decimal()) else {
            // Nothing to measure it at yet, so its fill has to be within the limit.
            self.entries.insert(order.client_order_id.clone(), false);
            return;
        };
        let own = |p: Price| p.as_decimal();
        let price = match (order.order_type, order.side) {
            (OrderType::Market, _) => last,
            (OrderType::Limit { price }, Side::Buy) => own(price),
            (OrderType::Limit { price }, Side::Sell) => own(price).max(last),
            (OrderType::Stop { trigger }, Side::Buy) => own(trigger).max(last),
            (OrderType::Stop { trigger }, Side::Sell) => own(trigger),
            (OrderType::StopLimit { limit, .. }, Side::Buy) => own(limit),
            (OrderType::StopLimit { trigger, limit }, Side::Sell) => {
                own(limit).max(own(trigger).min(last))
            }
        };
        assert!(
            exit || qty * price <= LIMIT,
            "accepted over the limit: {order:?}"
        );
        self.entries.insert(order.client_order_id.clone(), !exit);
    }
}

/// Order numbers differ by design.
fn blank(mut events: Vec<ExecutionEvent>) -> Vec<ExecutionEvent> {
    for event in &mut events {
        if let ExecutionEvent::Accepted { venue_order_id, .. }
        | ExecutionEvent::Filled(Fill { venue_order_id, .. }) = event
        {
            venue_order_id.clear();
        }
    }
    events
}

/// Today's result is the same, and paper trading knew the start of the day for every holding.
fn same_result_today(sim: &SimBroker, paper: &PaperBroker<'_>) {
    let prices = sim.last_prices();
    let [exact, stored] = [sim.ledger(), paper.ledger()].map(|ledger| {
        let price_of = |i: &InstrumentId| prices.get(i).copied();
        ledger.today_pnl(Currency::USD, price_of).unwrap()
    });
    assert_eq!(stored, exact);
    assert_eq!(stored.1, []);
}

fn run(seed: u64) -> Seen {
    let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let allow_short = random.below(3) > 0;
    // Half of the accounts are small enough to run out of cash.
    let cash = [dec!(15000), dec!(60000)][random.below(2) as usize];
    let cash = Money::new(cash, Currency::USD);
    let limits = RiskLimits {
        max_order_notional: LIMIT,
        max_position_weight_pct: dec!(50),
        max_daily_loss: dec!(2000),
        kill_switch_armed: false,
    };
    let mut ledger = PortfolioLedger::new();
    ledger.deposit(cash).unwrap();
    let terms = OrderTerms::PerInstrument {
        fallback: Currency::USD,
    };
    let mut sim = SimBroker::new(ledger, limits, terms, FillTiming::NextOpen, allow_short).unwrap();
    let mut account = PaperBackplane::open_in_memory().unwrap();
    account.deposit(cash).unwrap();
    account.set_allow_short(allow_short);
    let mut paper = PaperBroker::new(&mut account, limits, Currency::USD);

    let symbols: [InstrumentId; 2] = ["ALPACA:AAPL", "ALPACA:MSFT"].map(|s| s.parse().unwrap());
    let mut prices = [100_i64, 100];
    let mut judge = Judge::default();
    let (mut ts_ns, mut now_ns, mut sent) = (24 * HOUR, 0_i64, 0);
    for _ in 0..14 {
        let i = random.below(2) as usize;
        // Sometimes the other symbol's bar of the same hour, which nothing may fill any more.
        if random.below(4) > 0 {
            ts_ns += HOUR * (1 + random.below(6));
        }
        // The backtest sees every price. Paper trading has to be told where a day began.
        let day = ts_ns.div_euclid(24 * HOUR);
        for (symbol, price) in sim.last_prices() {
            if day > now_ns.div_euclid(24 * HOUR) {
                let price = *price;
                paper.set_start(
                    symbol.clone(),
                    StartPrice {
                        price,
                        day,
                        made_ns: 0,
                    },
                );
            }
        }
        prices[i] = random.near(prices[i], 12);
        let event = random.event(symbols[i].clone(), ts_ns, prices[i]);
        now_ns = now_ns.max(event.ts_ns());
        let events = blank(Broker::on_market(&mut sim, &event, now_ns).unwrap());
        assert_eq!(blank(paper.on_market(&event, now_ns).unwrap()), events);
        cash_is_left(&sim, allow_short);
        judge.fills(&events, false, allow_short);
        same_result_today(&sim, &paper);

        for _ in 0..random.below(4) {
            let i = random.below(2) as usize;
            let open = sim.open_orders();
            let intent = match random.below(8) {
                kind @ (0 | 1) if !open.is_empty() => {
                    let o = &open[random.below(open.len() as i64) as usize];
                    let (client_order_id, instrument) =
                        (o.client_order_id.clone(), o.instrument.clone());
                    if kind == 0 {
                        OrderIntent::Cancel {
                            client_order_id,
                            instrument,
                        }
                    } else {
                        let price = px(random.near(prices[i], 8));
                        OrderIntent::Amend {
                            client_order_id,
                            instrument,
                            new_qty: Some(Qty::new(Decimal::from(10 * (1 + random.below(20))))),
                            new_limit: (random.below(2) == 0).then_some(price),
                        }
                    }
                }
                _ => {
                    sent += 1;
                    random.order(format!("o{sent}"), symbols[i].clone(), prices[i])
                }
            };
            let id = intent.client_order_id();
            let events = sim.submit(&intent, now_ns).unwrap_or_else(|e| {
                vec![ExecutionEvent::Rejected {
                    client_order_id: id.to_string(),
                    reason: e.to_string(),
                }]
            });
            let events = blank(events);
            assert_eq!(
                blank(paper.submit(&intent, now_ns).unwrap()),
                events,
                "{intent:?}"
            );
            cash_is_left(&sim, allow_short);
            let last = sim.last_prices().get(intent.instrument()).copied();
            let open = sim.open_orders();
            if let Some(ExecutionEvent::Accepted { .. }) = events.last() {
                let mut order = open
                    .iter()
                    .find(|o| o.client_order_id == id)
                    .unwrap()
                    .clone();
                // As it was sent, before a book filled part of it.
                if let OrderIntent::Submit {
                    qty, order_type, ..
                } = &intent
                {
                    (order.qty, order.order_type) = (*qty, *order_type);
                }
                let others = open
                    .iter()
                    .filter(|o| {
                        o.client_order_id != id
                            && o.side == order.side
                            && o.instrument == order.instrument
                    })
                    .map(|o| o.qty.as_decimal())
                    .sum();
                judge.accepted(&order, others, last);
            }
            judge.fills(&events, true, allow_short);
            same_result_today(&sim, &paper);
        }
    }
    assert_eq!(paper.ledger().cash, sim.ledger().cash);
    cash_is_left(&sim, allow_short);
    for symbol in &symbols {
        let net = |ledger: &PortfolioLedger| {
            ledger
                .position(symbol)
                .map_or(dec!(0), |position| position.net_qty())
        };
        assert_eq!(net(sim.ledger()), judge.held(symbol));
        assert_eq!(net(paper.ledger()), judge.held(symbol));
    }
    assert_eq!(account.open_orders().unwrap(), sim.open_orders());
    judge.seen
}

/// Only buying back a short may cost more than there is.
fn cash_is_left(sim: &SimBroker, allow_short: bool) {
    let left = sim.ledger().cash_balance(Currency::USD).amount;
    assert!(allow_short || left >= Decimal::ZERO, "cash is {left}");
}

#[test]
fn random_orders_trade_the_same_and_stay_within_the_order_limit() {
    let sequences = std::env::var("STOCKWISE_RANDOM_SEQUENCES")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(1500);
    let mut seen = Seen::default();
    for seed in 1..=sequences {
        let result = std::panic::catch_unwind(|| run(seed));
        let Ok(new) = result else {
            panic!("sequence {seed} failed, see above");
        };
        seen.fills += new.fills;
        seen.large_exits += new.large_exits;
        seen.gaps += new.gaps;
        seen.stopped += new.stopped;
    }
    println!("{sequences} sequences: {seen:?}");
    assert!(seen.fills > 1000, "{seen:?}");
    assert!(
        seen.large_exits > 0 && seen.gaps > 0 && seen.stopped > 0,
        "{seen:?}"
    );
}
