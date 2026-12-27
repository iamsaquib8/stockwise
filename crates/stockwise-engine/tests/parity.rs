//! The same strategy on the same bars must trade the same in a backtest and in paper trading.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use stockwise_bus::{EventEnvelope, SimulatedClock};
use stockwise_engine::{
    CostModel, FillTiming, OpenOrder, PaperBackplane, PaperBroker, ReplayConfig, SmaCrossStrategy,
    Strategy, StrategyContext, TrailingStopStrategy, run_replay, step,
};
use stockwise_types::{
    Bar, Currency, ExecutionEvent, Fill, InstrumentId, MarketEvent, Money, OrderIntent, OrderType,
    Price, Qty, RiskLimits, Side, TimeInForce,
};

use OrderType::Market;
use Side::{Buy, Sell};
use TimeInForce::{Day, Gtc, Ioc};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
const BTC: &str = "COINBASE:BTC-USD";
const ETH: &str = "COINBASE:ETH-USD";

fn px(v: Decimal) -> Price {
    Price::try_new(v).unwrap()
}

fn inst(raw: &str) -> InstrumentId {
    raw.parse().unwrap()
}

fn bar(symbol: &str, half_day: i64, ohlc: [i64; 4]) -> MarketEvent {
    let [open, high, low, close] = ohlc.map(|v| px(Decimal::from(v)));
    MarketEvent::Bar(Bar {
        instrument: inst(symbol),
        open_ts_ns: half_day * DAY_NS / 2,
        close_ts_ns: (half_day + 1) * DAY_NS / 2 - 1,
        open,
        high,
        low,
        close,
        volume: dec!(1000),
    })
}

/// Sends each order after the numbered event, and records every answer.
struct Recorded<S> {
    inner: S,
    answers: Vec<ExecutionEvent>,
}

impl<S: Strategy> Strategy for Recorded<S> {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        self.inner.on_event(env, ctx)
    }

    fn on_execution(&mut self, env: &EventEnvelope<ExecutionEvent>, ctx: &StrategyContext<'_>) {
        self.answers.push(env.payload.clone());
        self.inner.on_execution(env, ctx);
    }
}

struct Script {
    orders: Vec<(usize, OrderIntent)>,
    seen: usize,
}

impl Strategy for Script {
    fn name(&self) -> &str {
        "script"
    }

    fn on_event(
        &mut self,
        _env: &EventEnvelope<MarketEvent>,
        _ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let now = self.seen;
        self.seen += 1;
        let due = self.orders.iter().filter(|(at, _)| *at == now);
        due.map(|(_, o)| o.clone()).collect()
    }
}

fn limits() -> RiskLimits {
    RiskLimits {
        max_order_notional: dec!(20000),
        max_position_weight_pct: dec!(50),
        max_daily_loss: dec!(500),
        kill_switch_armed: false,
    }
}

/// Everything that has to be equal. Venue order numbers differ by design, so they are blanked. So does
/// the order of what happens to several symbols at one moment: a backtest takes their bars together,
/// and paper trading gets them one by one. Fills are therefore sorted by time and id, and answers by id.
#[derive(Debug, PartialEq)]
struct Outcome {
    fills: Vec<Fill>,
    cash: Decimal,
    open: Vec<OpenOrder>,
    answers: Vec<ExecutionEvent>,
}

impl Outcome {
    fn new(
        fills: &[Fill],
        cash: Decimal,
        open: Vec<OpenOrder>,
        mut answers: Vec<ExecutionEvent>,
    ) -> Self {
        let mut fills = fills.to_vec();
        fills.iter_mut().for_each(|f| f.venue_order_id.clear());
        for answer in &mut answers {
            match answer {
                ExecutionEvent::Accepted { venue_order_id, .. }
                | ExecutionEvent::Filled(Fill { venue_order_id, .. }) => venue_order_id.clear(),
                // The coins here have no prices at the weekend, which paper trading remarks on.
                ExecutionEvent::Rejected { reason, .. } => {
                    if let Some(at) = reason.find(" (no recent price") {
                        reason.truncate(at);
                    }
                }
                _ => {}
            }
        }
        fills.sort_by(|a, b| (a.ts_ns, &a.client_order_id).cmp(&(b.ts_ns, &b.client_order_id)));
        answers.sort_by(|a, b| a.client_order_id().cmp(b.client_order_id()));
        Self {
            fills,
            cash,
            open,
            answers,
        }
    }
}

fn backtest(strategy: impl Strategy, events: &[MarketEvent]) -> Outcome {
    let cfg = ReplayConfig {
        initial_cash: Money::new(dec!(100000), Currency::USD),
        cost_model: CostModel::for_instrument(events[0].instrument()),
        risk_limits: limits(),
        allow_short: false,
        fill_timing: FillTiming::NextOpen,
        fill_model: stockwise_engine::FillModel::Fixed,
        dividends: Default::default(),
    };
    let mut strategy = Recorded {
        inner: strategy,
        answers: Vec::new(),
    };
    let r = run_replay(&mut strategy, events, &cfg).unwrap();
    // Cash is what the equity is once every position is valued at the last close.
    let mut cash = r.initial_cash.amount;
    for f in &r.fills {
        cash -= f.side.sign() * f.notional(Decimal::ONE).unwrap() + f.fee.amount;
    }
    Outcome::new(&r.fills, cash, r.open_orders, strategy.answers)
}

fn paper(strategy: impl Strategy, events: &[MarketEvent]) -> Outcome {
    let mut account = PaperBackplane::open_in_memory().unwrap();
    account
        .deposit(Money::new(dec!(100000), Currency::USD))
        .unwrap();
    account.set_allow_short(false);
    let mut strategy = Recorded {
        inner: strategy,
        answers: Vec::new(),
    };
    let mut broker = PaperBroker::new(&mut account, limits(), Currency::INR);
    let clock = SimulatedClock::new(0);
    let mut seq = 0;
    for event in events {
        clock.advance_to(event.ts_ns()).unwrap();
        step(&mut strategy, &mut broker, event, &clock, &mut seq).unwrap();
    }
    let mut fills = account.recent_fills(usize::MAX >> 1).unwrap();
    fills.reverse();
    let cash = account.cash_balances().unwrap()[0].amount;
    Outcome::new(
        &fills,
        cash,
        account.open_orders().unwrap(),
        strategy.answers,
    )
}

fn order(
    symbol: &str,
    id: &str,
    side: Side,
    qty: i64,
    order_type: OrderType,
    tif: TimeInForce,
) -> OrderIntent {
    OrderIntent::Submit {
        client_order_id: id.into(),
        instrument: inst(symbol),
        side,
        qty: Qty::new(Decimal::from(qty)),
        order_type,
        tif,
    }
}

/// Two bars a day for both symbols, closing at the same time. Event `2n` is BTC and `2n + 1` ETH
/// for bar `n`. Bars 4 to 7 are missing, as over a weekend.
fn market() -> Vec<MarketEvent> {
    let btc = [
        [1000, 1010, 990, 1000],
        [1020, 1030, 1000, 1010],
        [990, 1000, 970, 980],
        [1000, 1060, 995, 1050],
        [900, 910, 880, 890],
        [895, 900, 880, 885],
        [880, 890, 870, 880],
        [885, 900, 880, 890],
    ];
    let eth = [
        [100, 101, 99, 100],
        [103, 104, 98, 99],
        [97, 108, 96, 107],
        [110, 112, 109, 111],
        [105, 106, 94, 95],
        [93, 97, 92, 96],
        [96, 99, 95, 98],
        [101, 103, 100, 102],
    ];
    let mut events = Vec::new();
    for (n, half_day) in [0, 1, 2, 3, 8, 9, 10, 11].into_iter().enumerate() {
        events.push(bar(BTC, half_day, btc[n]));
        events.push(bar(ETH, half_day, eth[n]));
    }
    events
}

fn script() -> Script {
    let limit = |p| OrderType::Limit { price: px(p) };
    let stop = |p| OrderType::Stop { trigger: px(p) };
    let stop_limit = |trigger, limit| OrderType::StopLimit {
        trigger: px(trigger),
        limit: px(limit),
    };
    Script {
        seen: 0,
        orders: vec![
            (0, order(BTC, "x-10", Buy, 5, Market, Ioc)),
            (0, order(BTC, "too-big", Buy, 21, Market, Ioc)),
            (0, order(BTC, "rest", Buy, 2, limit(dec!(975)), Gtc)),
            (1, order(ETH, "ioc-hit", Buy, 3, limit(dec!(103)), Ioc)),
            (1, order(ETH, "ioc-miss", Buy, 3, limit(dec!(102)), Ioc)),
            (
                3,
                order(ETH, "sl", Buy, 4, stop_limit(dec!(105), dec!(106)), Gtc),
            ),
            // Decided on BTC's second bar: ETH's bar of the same period must not fill it.
            (2, order(ETH, "x-2", Buy, 10, Market, Ioc)),
            (3, order(ETH, "day", Buy, 1, limit(dec!(90)), Day)),
            (5, order(BTC, "stop", Sell, 7, stop(dec!(970)), Gtc)),
            (5, order(ETH, "short", Sell, 100, Market, Ioc)),
            // The stop, filled just before, lost over 500: this entry is cancelled at its price.
            (7, order(ETH, "halted", Buy, 1, limit(dec!(107)), Gtc)),
            // Nothing may be added for the rest of that day, but it may the next.
            (9, order(ETH, "same-day", Buy, 1, Market, Ioc)),
            (12, order(ETH, "next-day", Buy, 1, Market, Ioc)),
            (13, order(ETH, "x-3", Sell, 5, Market, Gtc)),
            (14, order(BTC, "unfilled", Buy, 1, limit(dec!(500)), Gtc)),
        ],
    }
}

#[test]
fn a_script_of_every_order_type_trades_the_same_in_backtest_and_paper() {
    let events = market();
    let replayed = backtest(script(), &events);
    assert_eq!(paper(script(), &events), replayed);

    // Bar times in half days. Slippage is 0.1% on market orders and stops.
    let got: Vec<_> = replayed
        .fills
        .iter()
        .map(|f| {
            (
                f.client_order_id.as_str(),
                f.fill_price.as_decimal().normalize(),
                f.ts_ns / (DAY_NS / 2),
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            ("ioc-hit", dec!(103), 1),
            ("x-10", dec!(1021.02), 1),
            ("rest", dec!(975), 2),
            ("sl", dec!(105), 2),
            ("x-2", dec!(97.097), 2),
            ("stop", dec!(899.1), 8),
            ("next-day", dec!(101.101), 11),
            ("x-3", dec!(100.899), 11),
        ]
    );
    let cancelled: Vec<_> = replayed
        .answers
        .iter()
        .filter_map(|a| match a {
            ExecutionEvent::Cancelled { client_order_id } => Some(client_order_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(cancelled, ["day", "halted", "ioc-miss"]);
    let refused: Vec<_> = replayed
        .answers
        .iter()
        .filter_map(|a| match a {
            ExecutionEvent::Rejected {
                client_order_id, ..
            } => Some(client_order_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(refused, ["same-day", "short", "too-big"]);
    assert_eq!(replayed.open.len(), 1);
}

#[test]
fn a_built_in_strategy_trades_the_same_in_backtest_and_paper() {
    let mut seed = 11_u64;
    let mut last = [1000_i64, 400];
    let mut events = Vec::new();
    for half_day in (0..200).filter(|h| h % 14 < 10) {
        for (i, symbol) in [BTC, ETH].into_iter().enumerate() {
            let mut next = |span: i64| {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                (seed >> 33) as i64 % (2 * span + 1) - span
            };
            let open = last[i] + next(4);
            let close = open + next(15);
            let high = open.max(close) + next(3).abs();
            let low = open.min(close) - next(3).abs();
            last[i] = close;
            events.push(bar(symbol, half_day, [open, high, low, close]));
        }
    }
    let sma = || SmaCrossStrategy::new("sma", 2, 5, Qty::new(dec!(3)));
    let replayed = backtest(sma(), &events);
    assert!(replayed.fills.len() > 20);
    assert_eq!(paper(sma(), &events), replayed);
}

#[test]
fn a_trailing_stop_closes_a_position_that_outgrew_the_order_limit() {
    // 15 units cost 15,000 and grow to 24,000, above the 20,000 limit.
    let closes = [1000, 1000, 1600, 1400, 1400];
    let events: Vec<_> = (0..)
        .zip(closes)
        .map(|(n, c)| bar(BTC, n, [c, c, c, c]))
        .collect();
    let stopped = || {
        let entry = Script {
            seen: 0,
            orders: vec![(0, order(BTC, "entry", Buy, 15, Market, Ioc))],
        };
        TrailingStopStrategy::new(Box::new(entry), Some(dec!(10)), None)
    };
    let replayed = backtest(stopped(), &events);
    assert_eq!(paper(stopped(), &events), replayed);
    let exit = &replayed.fills[1];
    assert_eq!(exit.client_order_id, "script-stop-1");
    assert!(exit.notional(Decimal::ONE).unwrap() > limits().max_order_notional);
}

#[test]
fn daily_bars_that_close_the_next_day_trade_the_same_in_backtest_and_paper() {
    // Yahoo's daily bars: from 14:30 UTC for a day less one nanosecond. Friday, Monday to Thursday.
    let events: Vec<_> = [(1, 1000), (4, 1000), (5, 900), (6, 900), (7, 900)]
        .into_iter()
        .map(|(day, price)| {
            let open_ts_ns = day * DAY_NS + DAY_NS * 29 / 48;
            let price = px(Decimal::from(price));
            MarketEvent::Bar(Bar {
                instrument: inst(BTC),
                open_ts_ns,
                close_ts_ns: open_ts_ns + DAY_NS - 1,
                open: price,
                high: price,
                low: price,
                close: price,
                volume: dec!(1000),
            })
        })
        .collect();
    let script = || Script {
        seen: 0,
        orders: vec![
            (0, order(BTC, "buy", Buy, 10, Market, Ioc)),
            (1, order(BTC, "sell", Sell, 10, Market, Ioc)),
            // Tuesday's open lost over 500. The loss counts when the bar is acted on.
            (2, order(BTC, "blocked", Buy, 1, Market, Ioc)),
            (3, order(BTC, "allowed", Buy, 1, Market, Ioc)),
        ],
    };
    let replayed = backtest(script(), &events);
    assert_eq!(paper(script(), &events), replayed);
    let got: Vec<_> = replayed
        .fills
        .iter()
        .map(|f| (f.client_order_id.as_str(), f.ts_ns / DAY_NS))
        .collect();
    assert_eq!(got, [("buy", 4), ("sell", 5), ("allowed", 7)]);
}

#[test]
fn a_long_held_share_and_todays_losses_trade_the_same_in_backtest_and_paper() {
    // Weekdays from Monday, day 4. The share is bought at 1000, falls to 600, and recovers.
    let prices = [
        [1000, 1000],
        [1000, 1000],
        [960, 900],
        [900, 800],
        [800, 800],
        [770, 700],
        [600, 600],
        [600, 600],
        [600, 650],
        [640, 590],
        [590, 590],
    ];
    let days = (4..).filter(|d| d % 7 != 2 && d % 7 != 3);
    let share = "ALPACA:AAPL";
    let events: Vec<_> = days
        .zip(prices)
        .map(|(day, [open, close])| {
            let (open, close) = (px(Decimal::from(open)), px(Decimal::from(close)));
            MarketEvent::Bar(Bar {
                instrument: inst(share),
                open_ts_ns: day * DAY_NS + DAY_NS * 29 / 48,
                close_ts_ns: day * DAY_NS + DAY_NS * 29 / 48 + DAY_NS - 1,
                open,
                high: open.max(close),
                low: open.min(close),
                close,
                volume: dec!(1000),
            })
        })
        .collect();
    // One order after each bar from the second on, for the next bar's open. The limit is 500.
    let script = || Script {
        seen: 0,
        orders: (0..prices.len())
            .map(|n| {
                let qty = if n == 0 { 10 } else { 1 };
                (n, order(share, &format!("o{n}"), Buy, qty, Market, Ioc))
            })
            .collect(),
    };
    let replayed = backtest(script(), &events);
    assert_eq!(paper(script(), &events), replayed);
    let refused: Vec<_> = replayed
        .answers
        .iter()
        .filter_map(|a| match a {
            ExecutionEvent::Rejected {
                client_order_id, ..
            } => Some(client_order_id.as_str()),
            ExecutionEvent::Cancelled { client_order_id } => Some(client_order_id.as_str()),
            _ => None,
        })
        .collect();
    // Bars 2, 3, 5 and 6 lost 1,000 or more and bar 9 lost 780. Bar 5 opened only 330 down, so o4
    // filled there. By their cost the shares were over 500 down from bar 2 to the end.
    assert_eq!(refused, ["o2", "o3", "o5", "o6", "o9"]);
}
