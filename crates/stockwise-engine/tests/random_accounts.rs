//! Random accounts of several shares, checked against rules written here and not in the engine:
//! what a fill at the open may know, and what a buy may cost.

use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;
use stockwise_bus::EventEnvelope;
use stockwise_engine::{
    CostModel, DividendSet, FillTiming, PaperBackplane, PaperBroker, ReplayConfig, ReplayResult,
    Strategy, StrategyContext, run_replay, session::Broker,
};
use stockwise_types::{
    Bar, Currency, Dividend, ExecutionEvent, Fill, InstrumentId, MarketEvent, Money, OrderIntent,
    OrderType, Price, Qty, RiskLimits, SessionState, Side, Tick, TimeInForce,
};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
const NAMES: [&str; 4] = ["NSE:A", "NSE:B", "NSE:C", "NSE:D"];
const DAYS: usize = 14;

/// Starts the ids of waiting limit orders.
const LIMIT: &str = "limit-";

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

/// Some shares end some days three hours sooner than the others, as around a half day.
fn bars(table: &Table) -> Vec<MarketEvent> {
    let price = |p: i64| Price::try_new(Decimal::from(p)).unwrap();
    let mut events = Vec::new();
    for (day, row) in table.iter().enumerate() {
        for (i, (name, &(open, close))) in NAMES.iter().zip(row).enumerate() {
            let open_ts_ns = day as i64 * DAY_NS;
            events.push(MarketEvent::Bar(Bar {
                instrument: name.parse().unwrap(),
                open_ts_ns,
                close_ts_ns: open_ts_ns
                    + if (day + i) % 3 == 0 {
                        DAY_NS / 8
                    } else {
                        DAY_NS / 4
                    },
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
    /// Highest price of a buy that waits until it is reached. The others trade at the next open.
    limit: Option<i64>,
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
        let (kind, part) = (self.random.below(6), self.random.below(1_000));
        let below = 80 + self.random.below(31);
        let (side, qty) = match kind {
            0 | 1 | 5 => (Side::Buy, 1 + part * self.largest_buy / 1_000),
            2 | 3 if held > 0 => (Side::Sell, 1 + part * (held - 1) / 1_000),
            _ => return Vec::new(),
        };
        let MarketEvent::Bar(bar) = &env.payload else {
            panic!("only bars are replayed");
        };
        let close = i64::try_from(bar.close.as_decimal()).unwrap();
        let limit = (kind == 5).then(|| (close * below / 100).max(1));
        let order = Order {
            day: env.payload.ts_ns() / DAY_NS,
            name: instrument.to_string(),
            side,
            qty,
            limit,
        };
        self.asked.push(order);
        vec![OrderIntent::Submit {
            client_order_id: format!(
                "{}{}",
                if limit.is_some() { LIMIT } else { "o" },
                self.asked.len()
            ),
            instrument: instrument.clone(),
            side,
            qty: Qty::new(Decimal::from(qty)),
            order_type: limit.map_or(OrderType::Market, |l| OrderType::Limit {
                price: Price::try_new(Decimal::from(l)).unwrap(),
            }),
            tif: if limit.is_some() {
                TimeInForce::Gtc
            } else {
                TimeInForce::Ioc
            },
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
    assert_eq!(result.equity_curve.len(), table.len(), "one value per day");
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
        fill_model: stockwise_engine::FillModel::Fixed,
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

/// At the open of day `d` nobody knows how that day ends, for any share. A waiting limit may fill later
/// that day, so only the orders for the open are compared on it.
#[test]
fn fills_at_an_open_do_not_know_how_any_share_ends_the_day() {
    let up_to = |r: ReplayResult, day: usize| -> Vec<Fill> {
        let mut fills = r.fills;
        let last_ns = day as i64 * DAY_NS;
        fills.retain(|f| {
            f.ts_ns < last_ns || f.ts_ns == last_ns && !f.client_order_id.starts_with(LIMIT)
        });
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

/// The most of `asked` that `free` pays for at `price`, charges included.
fn payable(free: Decimal, price: Decimal, asked: Decimal) -> Decimal {
    let mut qty = asked.min((free / price).floor());
    while price * qty + charges(Side::Buy, price, qty) > free {
        qty -= Decimal::ONE;
    }
    qty.max(Decimal::ZERO)
}

/// Works the fills out again from the orders alone.
#[test]
fn buys_cost_at_most_the_cash_from_before_that_open() {
    let (mut cut, mut refused, mut sold, mut dividends, mut limits) = (0, 0, 0, 0, 0);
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

        let mut held = [Decimal::ZERO; 4];
        let mut cash = dec!(100000);
        let mut waiting: Vec<&Order> = Vec::new();
        let (mut want, mut want_refused) = (Vec::new(), 0);
        for (day, row) in table.iter().enumerate().skip(1) {
            // What comes in at this open can be spent from the next one on.
            let mut free = cash;
            let mut arriving = held[payer] * dec!(7);
            if day as i64 != ex_day {
                arriving = Decimal::ZERO;
            }
            dividends += usize::from(!arriving.is_zero());
            let placed = trader.asked.iter().filter(|o| o.day == day as i64 - 1);
            waiting.extend(placed);
            // Orders for the open come first, then the limits, each in the order they were placed.
            waiting.sort_by_key(|o| o.limit.is_some());
            waiting.retain(|order| {
                let i = NAMES.iter().position(|n| *n == order.name).unwrap();
                let (open, close) = row[i];
                let asked = Decimal::from(order.qty);
                let price = match (order.side, order.limit) {
                    (Side::Sell, _) => Decimal::from(open) * dec!(0.9995),
                    (Side::Buy, None) => Decimal::from(open) * dec!(1.0005),
                    (Side::Buy, Some(limit)) if open.min(close) <= limit => {
                        limits += 1;
                        Decimal::from(limit.min(open))
                    }
                    (Side::Buy, Some(_)) => return true,
                };
                // Selling what is held always works.
                let qty = match order.side {
                    Side::Sell => asked,
                    Side::Buy => payable(free, price, asked),
                };
                want_refused += usize::from(qty < asked);
                if qty.is_zero() {
                    refused += 1;
                    return false;
                }
                cut += usize::from(qty < asked);
                let fee = charges(order.side, price, qty);
                if order.side == Side::Buy {
                    free -= price * qty + fee;
                    held[i] += qty;
                } else {
                    let net = price * qty - fee;
                    // Charges above what the sale brings are gone at once.
                    free += net.min(Decimal::ZERO);
                    arriving += net.max(Decimal::ZERO);
                    held[i] -= qty;
                    sold += 1;
                }
                want.push((day as i64, order.name.clone(), order.side, qty, price, fee));
                false
            });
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
        let ends = table[DAYS - 1].map(|(_, close)| Decimal::from(close));
        let worth: Decimal = held.iter().zip(ends).map(|(qty, price)| qty * price).sum();
        assert_eq!(result.final_equity, cash + worth, "seed {seed}");
    }
    let seen = [cut, refused, sold, dividends, limits];
    assert!(seen.iter().all(|n| *n > 200), "too few cases: {seen:?}");
}

/// On paper, dollars pay for American shares and rupees for Indian ones, and never the other way.
#[test]
fn each_currency_pays_for_its_own_shares() {
    let (mut bought, mut refused) = ([0; 2], [0; 2]);
    for seed in 1..=150 {
        let mut random = Random::new(seed);
        let mut cash = [dec!(20000), dec!(50000)];
        let currencies = [Currency::USD, Currency::INR];
        let ids: [InstrumentId; 2] = ["NASDAQ:AAPL", "NSE:TCS"].map(|s| s.parse().unwrap());
        let mut account = PaperBackplane::open_in_memory().unwrap();
        for i in 0..2 {
            account.deposit(Money::new(cash[i], currencies[i])).unwrap();
        }
        let limits = config(dec!(100000000)).risk_limits;
        let mut paper = PaperBroker::new(&mut account, limits, Currency::USD);
        let mut held = [0_i64; 2];
        for step in 1..=20 {
            let i = random.below(2) as usize;
            let (now_ns, last) = (step * 1_000_000_000, 50 + random.below(200));
            let quote = MarketEvent::Tick(Tick {
                instrument: ids[i].clone(),
                ts_ns: now_ns,
                last: Price::try_new(Decimal::from(last)).unwrap(),
                size: Qty::new(Decimal::ZERO),
                bid: None,
                ask: None,
                session: SessionState::Regular,
            });
            Broker::on_market(&mut paper, &quote, now_ns).unwrap();
            let (side, qty) = if held[i] > 0 && random.below(3) == 0 {
                (Side::Sell, 1 + random.below(held[i]))
            } else {
                (Side::Buy, 1 + random.below(200))
            };
            let order = OrderIntent::Submit {
                client_order_id: format!("o{step}"),
                instrument: ids[i].clone(),
                side,
                qty: Qty::new(Decimal::from(qty)),
                order_type: OrderType::Market,
                tif: TimeInForce::Day,
            };
            let slip = side.sign() * dec!(0.0005);
            let price = Decimal::from(last) * (Decimal::ONE + slip);
            let units = Decimal::from(qty);
            let fee = [Decimal::ZERO, charges(side, price, units)][i];
            let change = -side.sign() * price * units - fee;
            let fills = cash[i] + change >= Decimal::ZERO;
            let answer = Broker::submit(&mut paper, &order, now_ns).unwrap();
            match answer.last() {
                Some(ExecutionEvent::Filled(f)) => {
                    assert!(fills, "seed {seed} step {step}");
                    assert_eq!((f.fill_price.as_decimal(), f.fee.amount), (price, fee));
                    cash[i] += change;
                    held[i] += qty * if side == Side::Buy { 1 } else { -1 };
                    bought[i] += usize::from(side == Side::Buy);
                }
                Some(ExecutionEvent::Rejected { reason, .. }) => {
                    assert!(!fills && reason == "not enough cash", "{reason}");
                    refused[i] += 1;
                }
                other => panic!("seed {seed} step {step}: {other:?}"),
            }
            for i in 0..2 {
                let left = paper.ledger().cash_balance(currencies[i]).amount;
                assert_eq!(left, cash[i], "seed {seed} step {step}");
            }
        }
    }
    let seen = [bought, refused].concat();
    assert!(seen.iter().all(|n| *n > 100), "too few cases: {seen:?}");
}
