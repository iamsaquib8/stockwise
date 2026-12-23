//! Random accounts of several shares, checked against rules written here and not in the engine:
//! what a fill at the open may know, and what a buy may cost.

use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;
use std::collections::BTreeMap;
use stockwise_bus::EventEnvelope;
use stockwise_engine::{
    CostModel, DividendSet, FillTiming, ReplayConfig, ReplayResult, Strategy, StrategyContext,
    run_replay,
};
use stockwise_types::{
    Bar, Currency, Dividend, Fill, InstrumentId, MarketEvent, Money, OrderIntent, OrderType, Price,
    Qty, RiskLimits, Side, TimeInForce,
};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
const NAMES: [&str; 4] = ["NSE:A", "NSE:B", "NSE:C", "NSE:D"];
const DAYS: usize = 14;

struct Random(u64);

impl Random {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn below(&mut self, n: i64) -> i64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as i64 % n
    }
}

/// `(open, close)` of each share on each day. Gaps and moves are large on purpose.
type Table = Vec<[(i64, i64); 4]>;

fn table(random: &mut Random) -> Table {
    let mut last = [100_i64; 4];
    let mut near = |p: i64| (p * (70 + random.below(61)) / 100).clamp(5, 5_000);
    (0..DAYS)
        .map(|_| {
            std::array::from_fn(|i| {
                let open = near(last[i]);
                last[i] = near(open);
                (open, last[i])
            })
        })
        .collect()
}

fn bars(table: &Table) -> Vec<MarketEvent> {
    let price = |p: i64| Price::try_new(Decimal::from(p)).unwrap();
    let mut events = Vec::new();
    for (day, row) in table.iter().enumerate() {
        for (name, &(open, close)) in NAMES.iter().zip(row) {
            let open_ts_ns = day as i64 * DAY_NS;
            events.push(MarketEvent::Bar(Bar {
                instrument: name.parse().unwrap(),
                open_ts_ns,
                close_ts_ns: open_ts_ns + DAY_NS / 4,
                open: price(open),
                high: price(open.max(close)),
                low: price(open.min(close)),
                close: price(close),
                volume: dec!(1000),
            }));
        }
    }
    events
}

#[derive(Debug, Clone, PartialEq)]
struct Order {
    day: i64,
    name: String,
    side: Side,
    qty: i64,
}

/// Buys and sells at random, never more than it holds, and notes what it asked for.
struct Trader {
    random: Random,
    largest_buy: i64,
    asked: Vec<Order>,
}

impl Strategy for Trader {
    fn name(&self) -> &str {
        "trader"
    }

    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let instrument = env.payload.instrument();
        let held = ctx.ledger.position(instrument).map(|p| p.net_qty());
        let held = i64::try_from(held.unwrap_or_default()).unwrap();
        // Always the same draws, so that a refused order does not change the ones after it.
        let (kind, part) = (self.random.below(5), self.random.below(1_000));
        let (side, qty) = match kind {
            0 | 1 => (Side::Buy, 1 + part * self.largest_buy / 1_000),
            2 | 3 if held > 0 => (Side::Sell, 1 + part * (held - 1) / 1_000),
            _ => return Vec::new(),
        };
        let order = Order {
            day: env.payload.ts_ns() / DAY_NS,
            name: instrument.to_string(),
            side,
            qty,
        };
        self.asked.push(order);
        vec![OrderIntent::Submit {
            client_order_id: format!("o{}", self.asked.len()),
            instrument: instrument.clone(),
            side,
            qty: Qty::new(Decimal::from(qty)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        }]
    }
}

fn run(table: &Table, seed: u64, cfg: &ReplayConfig, largest_buy: i64) -> (ReplayResult, Trader) {
    let mut trader = Trader {
        random: Random::new(seed),
        largest_buy,
        asked: Vec::new(),
    };
    let result = run_replay(&mut trader, &bars(table), cfg).unwrap();
    (result, trader)
}

fn config(max_daily_loss: Decimal) -> ReplayConfig {
    ReplayConfig {
        initial_cash: Money::new(dec!(100000), Currency::INR),
        cost_model: CostModel::in_delivery(),
        risk_limits: RiskLimits {
            max_order_notional: dec!(100000000),
            max_position_weight_pct: dec!(100000),
            max_daily_loss,
            kill_switch_armed: false,
        },
        allow_short: false,
        fill_timing: FillTiming::NextOpen,
        dividends: DividendSet::default(),
    }
}

/// The charges of an Indian delivery trade, written from docs/methodology.md.
fn charges(side: Side, price: Decimal, qty: Decimal) -> Decimal {
    let traded = price * qty;
    let services = dec!(20).min(traded * dec!(0.001)) + traded * dec!(0.0000307);
    let taxes = traded * dec!(0.001);
    let last = match side {
        Side::Buy => traded * dec!(0.00015),
        Side::Sell => dec!(15.93),
    };
    (services * dec!(1.18) + taxes + last)
        .round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero)
}

/// At the open of day `d` nobody knows how that day ends, for any share.
#[test]
#[ignore = "a daily loss limit still sees that day's closes; fixed on fix/495-engine"]
fn fills_at_an_open_do_not_know_how_any_share_ends_the_day() {
    let up_to = |r: ReplayResult, day: usize| -> Vec<Fill> {
        let mut fills = r.fills;
        fills.retain(|f| f.ts_ns <= day as i64 * DAY_NS);
        fills
    };
    let (mut compared, mut wrong) = (0, Vec::new());
    for seed in 1..=300 {
        let mut random = Random::new(seed);
        let real = table(&mut random);
        // The same opens on the last day, and any other ending.
        let day = 3 + random.below(DAYS as i64 - 3) as usize;
        let mut other = real[..=day].to_vec();
        for share in &mut other[day] {
            share.1 = (share.0 * (70 + random.below(61)) / 100).max(5);
        }
        let cfg = config(dec!(3000));
        let a = up_to(run(&real, seed, &cfg, 400).0, day);
        let b = up_to(run(&other, seed, &cfg, 400).0, day);
        compared += a.len();
        if a != b {
            wrong.push((seed, day));
        }
    }
    assert!(compared > 1_000, "only {compared} fills to compare");
    assert!(wrong.is_empty(), "{} of 300 differ: {wrong:?}", wrong.len());
}

/// Works the fills out again from the orders alone.
#[test]
fn buys_cost_at_most_the_cash_from_before_that_open() {
    let (mut cut, mut refused, mut sold, mut dividends) = (0, 0, 0, 0);
    for seed in 1..=1_000 {
        let mut random = Random::new(seed);
        let table = table(&mut random);
        let mut cfg = config(dec!(100000000));
        cfg.dividends = DividendSet::new(true);
        let (payer, ex_day) = (random.below(4) as usize, 1 + random.below(DAYS as i64 - 1));
        let id: InstrumentId = NAMES[payer].parse().unwrap();
        let paid = Dividend {
            instrument: id.clone(),
            ex_ns: ex_day * DAY_NS,
            amount: dec!(7),
        };
        cfg.dividends.add(&id, vec![paid], true);
        let (result, trader) = run(&table, seed, &cfg, 600);

        let mut held: BTreeMap<&str, Decimal> = BTreeMap::new();
        let mut cash = dec!(100000);
        let (mut want, mut want_refused) = (Vec::new(), 0);
        for day in 1..DAYS as i64 {
            // What comes in at this open can be spent from the next one on.
            let (mut free, mut arriving) = (cash, Decimal::ZERO);
            for (i, name) in NAMES.iter().enumerate() {
                let had = held.entry(name).or_default();
                if i == payer && day == ex_day {
                    arriving += dec!(7) * *had;
                    dividends += usize::from(!had.is_zero());
                }
                let mut orders = trader.asked.iter();
                let Some(order) = orders.find(|o| o.day == day - 1 && o.name == *name) else {
                    continue;
                };
                let open = Decimal::from(table[day as usize][i].0);
                let asked = Decimal::from(order.qty);
                let (price, qty) = match order.side {
                    // Selling what is held always works.
                    Side::Sell => (open * dec!(0.9995), asked),
                    Side::Buy => {
                        let price = open * dec!(1.0005);
                        let mut qty = asked.min((free / price).floor());
                        while price * qty + charges(Side::Buy, price, qty) > free {
                            qty -= Decimal::ONE;
                        }
                        (price, qty.max(Decimal::ZERO))
                    }
                };
                want_refused += usize::from(qty < asked);
                if qty.is_zero() {
                    refused += 1;
                    continue;
                }
                cut += usize::from(qty < asked);
                let fee = charges(order.side, price, qty);
                if order.side == Side::Buy {
                    free -= price * qty + fee;
                    *had += qty;
                } else {
                    arriving += price * qty - fee;
                    *had -= qty;
                    sold += 1;
                }
                want.push((day, (*name).to_string(), order.side, qty, price, fee));
            }
            assert!(free >= Decimal::ZERO);
            cash = free + arriving;
        }
        let got: Vec<_> = result
            .fills
            .iter()
            .map(|f| {
                let (qty, price) = (f.fill_qty.as_decimal(), f.fill_price.as_decimal());
                let name = f.instrument.to_string();
                (f.ts_ns / DAY_NS, name, f.side, qty, price, f.fee.amount)
            })
            .collect();
        assert_eq!(got, want, "seed {seed}");
        assert_eq!(result.rejected_orders, want_refused, "seed {seed}");
        let worth: Decimal = NAMES
            .iter()
            .enumerate()
            .map(|(i, name)| held[name] * Decimal::from(table[DAYS - 1][i].1))
            .sum();
        assert_eq!(result.final_equity, cash + worth, "seed {seed}");
    }
    let seen = [cut, refused, sold, dividends];
    assert!(seen.iter().all(|n| *n > 200), "too few cases: {seen:?}");
}
