//! One test per fill rule, on the broker that backtests and paper trading share.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use stockwise_bus::EventEnvelope;
use stockwise_engine::{
    CostModel, EngineError, FillTiming, OrderTerms, PortfolioLedger, ReplayConfig, ReplayResult,
    SimBroker, Strategy, StrategyContext, run_replay,
};
use stockwise_types::{
    Bar, BookLevel, Currency, ExecutionEvent, Fill, InstrumentId, MarketEvent, Money, OrderBookL2,
    OrderIntent, OrderType, Price, Qty, RiskLimits, SessionState, Side, Tick, TimeInForce,
};

use FillTiming::{NextOpen, SameClose};
use OrderType::Market;
use Side::{Buy, Sell};
use TimeInForce::{Day, Fok, Gtc, Ioc};

const HOUR: i64 = 3_600 * 1_000_000_000;
const DAY_NS: i64 = 24 * HOUR;

fn px(v: Decimal) -> Price {
    Price::try_new(v).unwrap()
}

fn limit(v: Decimal) -> OrderType {
    OrderType::Limit { price: px(v) }
}

fn stop(v: Decimal) -> OrderType {
    OrderType::Stop { trigger: px(v) }
}

fn inst(symbol: &str) -> InstrumentId {
    format!("ALPACA:{symbol}").parse().unwrap()
}

/// Bar with prices given as open, high, low, close.
fn bar(symbol: &str, open_ts_ns: i64, span_ns: i64, ohlc: [i64; 4]) -> MarketEvent {
    let [open, high, low, close] = ohlc.map(|v| px(Decimal::from(v)));
    MarketEvent::Bar(Bar {
        instrument: inst(symbol),
        open_ts_ns,
        close_ts_ns: open_ts_ns + span_ns - 1,
        open,
        high,
        low,
        close,
        volume: dec!(1000),
    })
}

/// Daily bar as Yahoo gives it: from 14:30 UTC for 24 hours less one nanosecond. Day 0 is a
/// Thursday, so day 1 is a Friday and day 4 a Monday.
fn daily(symbol: &str, day: i64, ohlc: [i64; 4]) -> MarketEvent {
    bar(symbol, day * DAY_NS + 14 * HOUR + HOUR / 2, DAY_NS, ohlc)
}

fn tick(symbol: &str, ts_ns: i64, last: i64, bid: i64, ask: i64) -> MarketEvent {
    MarketEvent::Tick(Tick {
        instrument: inst(symbol),
        ts_ns,
        last: px(Decimal::from(last)),
        size: Qty::new(dec!(1)),
        bid: Some(px(Decimal::from(bid))),
        ask: Some(px(Decimal::from(ask))),
        session: SessionState::Regular,
    })
}

fn order(id: &str, side: Side, qty: i64, order_type: OrderType, tif: TimeInForce) -> OrderIntent {
    order_on("A", id, side, qty, order_type, tif)
}

fn order_on(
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

fn limits() -> RiskLimits {
    RiskLimits {
        max_order_notional: dec!(50000),
        max_position_weight_pct: dec!(50),
        max_daily_loss: dec!(10000),
        kill_switch_armed: false,
    }
}

fn cfg(fill_timing: FillTiming) -> ReplayConfig {
    ReplayConfig {
        initial_cash: Money::new(dec!(100000), Currency::USD),
        cost_model: CostModel::none(),
        risk_limits: limits(),
        allow_short: false,
        fill_timing,
        fill_model: stockwise_engine::FillModel::Fixed,
        dividends: Default::default(),
    }
}

/// Broker with 100,000 USD that already holds `held` units of A, traded at 100 on day 0.
fn broker(held: i64, risk: RiskLimits, allow_short: bool) -> SimBroker {
    let mut ledger = PortfolioLedger::new();
    ledger
        .deposit(Money::new(dec!(100000), Currency::USD))
        .unwrap();
    if held != 0 {
        let fill = Fill {
            client_order_id: "seed".into(),
            venue_order_id: "seed".into(),
            instrument: inst("A"),
            side: if held > 0 { Buy } else { Sell },
            fill_price: px(dec!(100)),
            fill_qty: Qty::new(Decimal::from(held.abs())),
            fee: Money::zero(Currency::USD),
            ts_ns: 0,
        };
        ledger.apply_fill(&fill, Currency::USD, dec!(1)).unwrap();
    }
    let terms = OrderTerms::Fixed {
        currency: Currency::USD,
        cost_model: Box::new(CostModel::none()),
    };
    SimBroker::new(ledger, risk, terms, NextOpen, allow_short).unwrap()
}

/// Emits each order after the numbered event, and records what it saw.
#[derive(Default)]
struct Script {
    orders: Vec<(usize, OrderIntent)>,
    seen: usize,
    execs: Vec<ExecutionEvent>,
    last_prices: Vec<Decimal>,
}

impl Strategy for Script {
    fn name(&self) -> &str {
        "script"
    }

    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let last = ctx.last_price(env.payload.instrument()).unwrap();
        self.last_prices.push(last.as_decimal());
        self.seen += 1;
        self.orders
            .iter()
            .filter(|(at, _)| at + 1 == self.seen)
            .map(|(_, o)| o.clone())
            .collect()
    }

    fn on_execution(&mut self, env: &EventEnvelope<ExecutionEvent>, _ctx: &StrategyContext<'_>) {
        self.execs.push(env.payload.clone());
    }
}

fn replay(
    cfg: &ReplayConfig,
    events: &[MarketEvent],
    orders: Vec<(usize, OrderIntent)>,
) -> (ReplayResult, Script) {
    let mut script = Script {
        orders,
        ..Script::default()
    };
    let result = run_replay(&mut script, events, cfg).unwrap();
    (result, script)
}

/// Fills as (order, price, time).
fn fills(result: &ReplayResult) -> Vec<(&str, Decimal, i64)> {
    result
        .fills
        .iter()
        .map(|f| {
            (
                f.client_order_id.as_str(),
                f.fill_price.as_decimal(),
                f.ts_ns,
            )
        })
        .collect()
}

/// Executions in short form, such as `filled a@100`.
fn short(events: &[ExecutionEvent]) -> Vec<String> {
    events
        .iter()
        .map(|e| match e {
            ExecutionEvent::Accepted {
                client_order_id, ..
            } => format!("accepted {client_order_id}"),
            ExecutionEvent::Filled(f) => format!(
                "filled {}@{}",
                f.client_order_id,
                f.fill_price.as_decimal().normalize()
            ),
            ExecutionEvent::Cancelled { client_order_id } => format!("cancelled {client_order_id}"),
            ExecutionEvent::Rejected {
                client_order_id,
                reason,
            } => format!("rejected {client_order_id}: {reason}"),
        })
        .collect()
}

/// When a waiting order fills on this bar.
fn open_ts(event: &MarketEvent) -> i64 {
    stockwise_engine::fill::first_price_ts_ns(event)
}

#[test]
fn market_order_decided_on_a_bar_fills_at_the_next_open_plus_slippage() {
    let events = [
        daily("A", 0, [100, 101, 99, 100]),
        daily("A", 1, [110, 130, 108, 120]),
        daily("A", 4, [90, 95, 85, 92]),
    ];
    let orders = vec![
        (0, order("buy", Buy, 1, Market, Ioc)),
        (1, order("sell", Sell, 1, Market, Ioc)),
    ];
    let mut next = cfg(NextOpen);
    next.cost_model = CostModel {
        slippage_bps: dec!(100),
        ..CostModel::none()
    };
    // Day 4 is the Monday after Friday's bar: the weekend costs no bar.
    let (r, _) = replay(&next, &events, orders.clone());
    assert_eq!(
        fills(&r),
        [
            ("buy", dec!(111.10), open_ts(&events[1])),
            ("sell", dec!(89.10), open_ts(&events[2]))
        ]
    );

    next.fill_timing = SameClose;
    let (r, _) = replay(&next, &events, orders);
    assert_eq!(
        fills(&r),
        [
            ("buy", dec!(101.00), events[0].ts_ns()),
            ("sell", dec!(118.80), events[1].ts_ns())
        ]
    );
}

#[test]
fn orders_decided_on_a_quote_fill_on_that_quote() {
    let events = [tick("A", 1, 100, 99, 102), tick("A", 2, 100, 98, 103)];
    let orders = vec![
        (0, order("buy", Buy, 2, Market, Ioc)),
        (0, order("limit", Buy, 1, limit(dec!(102)), Gtc)),
        (1, order("sell", Sell, 2, Market, Ioc)),
    ];
    let (r, _) = replay(&cfg(NextOpen), &events, orders);
    assert_eq!(
        fills(&r),
        [
            ("buy", dec!(102), 1),
            ("limit", dec!(102), 1),
            ("sell", dec!(98), 2)
        ]
    );
}

#[test]
fn a_bar_that_opened_before_the_order_does_not_fill_it() {
    // Both symbols have a bar for the same day. The order for B is decided on A's finished bar,
    // when B's bar of that day, delivered next, has already happened.
    let events = [
        daily("B", 0, [50, 50, 50, 50]),
        daily("A", 1, [100, 100, 100, 100]),
        daily("B", 1, [50, 60, 40, 55]),
        daily("A", 4, [100, 100, 100, 100]),
        daily("B", 4, [58, 60, 44, 55]),
    ];
    let resting = order_on("B", "rest", Buy, 1, limit(dec!(45)), Gtc);
    for timing in [NextOpen, SameClose] {
        let (r, _) = replay(&cfg(timing), &events, vec![(1, resting.clone())]);
        assert_eq!(
            fills(&r),
            [("rest", dec!(45), open_ts(&events[4]))],
            "{timing:?}"
        );
    }
    let market = order_on("B", "market", Buy, 1, Market, Ioc);
    let (r, _) = replay(&cfg(NextOpen), &events, vec![(1, market)]);
    assert_eq!(fills(&r), [("market", dec!(58), open_ts(&events[4]))]);
}

#[test]
fn an_amended_order_is_not_filled_by_a_bar_that_opened_before_the_amend() {
    let events = [
        daily("A", 0, [100, 100, 100, 100]),
        daily("B", 0, [50, 50, 50, 50]),
        daily("A", 1, [100, 100, 100, 100]),
        daily("B", 1, [50, 60, 40, 55]),
        daily("B", 4, [48, 60, 40, 55]),
    ];
    let amend = OrderIntent::Amend {
        client_order_id: "rest".into(),
        instrument: inst("B"),
        new_qty: None,
        new_limit: Some(px(dec!(45))),
    };
    let orders = vec![
        (1, order_on("B", "rest", Buy, 1, limit(dec!(30)), Gtc)),
        (2, amend),
    ];
    let (r, _) = replay(&cfg(NextOpen), &events, orders);
    assert_eq!(fills(&r), [("rest", dec!(45), open_ts(&events[4]))]);
}

#[test]
fn waiting_orders_are_judged_at_the_open_and_the_strategy_sees_the_close() {
    let events = [
        daily("A", 0, [100, 100, 100, 100]),
        daily("A", 1, [100, 100, 100, 100]),
        daily("A", 4, [99, 99, 50, 50]),
    ];
    let mut risk = cfg(NextOpen);
    risk.risk_limits.max_daily_loss = dec!(100);
    let orders = vec![
        (0, order("first", Buy, 10, Market, Ioc)),
        (1, order("second", Buy, 1, Market, Ioc)),
    ];
    // At the open the loss is 10. At the close it is 500, which would have cancelled the order.
    let (r, script) = replay(&risk, &events, orders);
    assert_eq!(fills(&r)[1], ("second", dec!(99), open_ts(&events[2])));
    assert_eq!(script.last_prices, [dec!(100), dec!(100), dec!(50)]);
}

#[test]
fn waiting_orders_count_towards_the_position_limit() {
    let events = [
        daily("A", 0, [100, 100, 100, 100]),
        daily("A", 1, [100, 100, 100, 100]),
    ];
    // Each is 30% of the account; the limit is 50%.
    let orders = vec![
        (0, order("one", Buy, 300, Market, Ioc)),
        (0, order("two", Buy, 300, Market, Ioc)),
    ];
    let (r, _) = replay(&cfg(NextOpen), &events, orders);
    assert_eq!(fills(&r).len(), 1);
    assert_eq!(
        r.reject_reasons.into_iter().collect::<Vec<_>>(),
        [("projected position weight exceeds limit 50%".to_string(), 1)]
    );
}

#[test]
fn a_second_exit_is_not_reducing_while_the_first_one_waits() {
    let mut armed = limits();
    armed.kill_switch_armed = true;
    let mut b = broker(10, armed, true);
    b.on_market(&daily("A", 1, [100, 100, 100, 100]), 2 * DAY_NS);
    let sell = |id| order(id, Sell, 10, Market, Ioc);
    let first = b.submit(&sell("first"), 2 * DAY_NS).unwrap();
    assert_eq!(short(&first), ["accepted first"]);
    let second = b.submit(&sell("second"), 2 * DAY_NS).unwrap();
    assert_eq!(
        short(&second),
        [
            "rejected second: kill switch is armed; waiting order first already covers this \
          position, so cancel it first"
        ]
    );
    assert_eq!(b.rejections()["kill switch is armed"], 1);
}

#[test]
fn day_orders_end_with_the_first_day_that_had_a_price() {
    // Decided on Friday's bar: Monday is the first day it can trade, and the last.
    let events = [
        daily("A", 1, [100, 100, 100, 100]),
        daily("A", 4, [100, 105, 95, 100]),
        daily("A", 5, [100, 100, 80, 85]),
    ];
    let orders = vec![
        (0, order("miss", Buy, 1, limit(dec!(90)), Day)),
        (0, order("hit", Buy, 1, limit(dec!(96)), Day)),
        (0, order("gtc", Buy, 1, limit(dec!(89)), Gtc)),
    ];
    let (r, script) = replay(&cfg(NextOpen), &events, orders);
    assert_eq!(
        short(&script.execs),
        [
            "accepted miss",
            "accepted hit",
            "accepted gtc",
            "filled hit@96",
            "cancelled miss",
            "filled gtc@89"
        ]
    );
    assert!(r.open_orders.is_empty());
}

#[test]
fn day_orders_last_all_day_on_short_bars_and_end_on_any_later_event() {
    let hourly = |sym, day, hour, ohlc| bar(sym, day * DAY_NS + hour * HOUR, HOUR, ohlc);
    let flat = [100, 100, 100, 100];
    let events = [
        hourly("A", 0, 20, flat),
        hourly("A", 1, 14, flat),
        hourly("A", 1, 15, [100, 100, 94, 100]),
        hourly("B", 4, 14, flat),
    ];
    let orders = vec![
        (0, order("late", Buy, 1, limit(dec!(95)), Day)),
        (0, order("miss", Buy, 1, limit(dec!(90)), Day)),
    ];
    let (_, script) = replay(&cfg(NextOpen), &events, orders);
    assert_eq!(
        short(&script.execs)[2..],
        ["filled late@95", "cancelled miss"]
    );

    // Binance ends its bars a millisecond before midnight.
    let mut b = broker(0, limits(), false);
    b.on_market(&bar("A", 0, DAY_NS, flat), DAY_NS - 1);
    b.submit(&order("day", Buy, 1, limit(dec!(90)), Day), DAY_NS - 1)
        .unwrap();
    let out = b.on_market(&bar("A", DAY_NS, DAY_NS - 999_999, flat), 2 * DAY_NS - 1);
    assert_eq!(short(&out), ["cancelled day"]);
}

#[test]
fn ioc_and_fok_get_the_next_open_and_never_wait() {
    let events = [
        daily("A", 0, [100, 100, 100, 100]),
        daily("A", 1, [97, 100, 90, 100]),
        daily("A", 4, [80, 80, 80, 80]),
    ];
    let orders = vec![
        (0, order("ioc", Buy, 1, limit(dec!(98)), Ioc)),
        // 95 trades during the bar, but not at its open.
        (0, order("late", Buy, 1, limit(dec!(95)), Ioc)),
        (0, order("fok", Buy, 1, limit(dec!(95)), Fok)),
    ];
    let (_, script) = replay(&cfg(NextOpen), &events, orders);
    assert_eq!(
        short(&script.execs)[3..],
        ["filled ioc@97", "cancelled late", "cancelled fok"]
    );
}

#[test]
fn the_daily_loss_limit_cancels_waiting_orders_that_add_risk() {
    let mut risk = limits();
    risk.max_daily_loss = dec!(100);
    let mut b = broker(10, risk, false);
    let decided = daily("A", 1, [100, 100, 100, 100]);
    b.on_market(&decided, decided.ts_ns());
    for o in [
        order("add", Buy, 1, limit(dec!(80)), Gtc),
        order("exit", Sell, 10, stop(dec!(85)), Gtc),
    ] {
        b.submit(&o, decided.ts_ns()).unwrap();
    }
    // Opens with a loss of 110 on the day, then reaches both orders.
    let crash = daily("A", 4, [89, 89, 79, 79]);
    let out = b.on_market(&crash, crash.ts_ns());
    assert_eq!(short(&out), ["cancelled add", "filled exit@85"]);
}

#[test]
fn a_waiting_sell_opens_a_short_only_when_shorts_are_allowed() {
    let events = [
        daily("A", 0, [100, 100, 100, 100]),
        daily("A", 1, [100, 100, 100, 100]),
    ];
    // Entry and protective stop from one event: the stop is covered by the waiting buy.
    let entry = vec![
        (0, order("buy", Buy, 5, Market, Ioc)),
        (0, order("stop", Sell, 5, stop(dec!(90)), Gtc)),
        (0, order("more", Sell, 6, stop(dec!(90)), Gtc)),
    ];
    let mut c = cfg(NextOpen);
    let (r, _) = replay(&c, &events, entry.clone());
    assert_eq!(r.fills.len(), 1);
    assert_eq!(r.reject_reasons["short selling disabled"], 1);
    c.allow_short = true;
    let (r, _) = replay(&c, &events, entry);
    assert_eq!(r.rejected_orders, 0);

    // Two exits can both wait; only the first one still has something to sell.
    let mut b = broker(5, limits(), false);
    b.on_market(&events[0], events[0].ts_ns());
    for id in ["x1", "x2"] {
        b.submit(&order(id, Sell, 5, Market, Ioc), events[0].ts_ns())
            .unwrap();
    }
    let out = b.on_market(&events[1], events[1].ts_ns());
    assert_eq!(
        short(&out),
        ["filled x1@100", "rejected x2: short selling disabled"]
    );
}

#[test]
fn orders_fill_in_the_order_they_were_placed() {
    let events = [
        daily("A", 0, [100, 100, 100, 100]),
        daily("A", 1, [100, 100, 100, 100]),
    ];
    let ids: Vec<String> = (1..=11).map(|i| format!("x-{i}")).collect();
    let orders = ids
        .iter()
        .map(|id| (0, order(id, Buy, 1, Market, Ioc)))
        .collect();
    let (r, _) = replay(&cfg(NextOpen), &events, orders);
    let got: Vec<&str> = fills(&r).into_iter().map(|(id, ..)| id).collect();
    assert_eq!(got, ids);
}

#[test]
fn the_result_lists_orders_still_waiting_and_counts_refusals_by_rule() {
    let events = [
        daily("A", 0, [100, 100, 100, 100]),
        daily("A", 1, [100, 100, 100, 100]),
    ];
    let orders = vec![
        (0, order("wait", Buy, 3, limit(dec!(50)), Gtc)),
        (0, order("wait", Buy, 3, limit(dec!(50)), Gtc)),
        (0, order("big", Buy, 501, Market, Ioc)),
        (1, order("bigger", Buy, 600, Market, Ioc)),
        (1, order("last", Buy, 1, Market, Ioc)),
    ];
    let (r, _) = replay(&cfg(NextOpen), &events, orders);
    let open: Vec<_> = r
        .open_orders
        .iter()
        .map(|o| (o.client_order_id.as_str(), o.placed_ns))
        .collect();
    assert_eq!(
        open,
        [("wait", events[0].ts_ns()), ("last", events[1].ts_ns())]
    );
    assert_eq!(r.rejected_orders, 3);
    assert_eq!(r.reject_reasons["order notional exceeds limit 50000"], 2);
    assert_eq!(r.reject_reasons["an open order already has this id"], 1);

    // Reports written before these fields existed still load.
    let mut json = serde_json::to_value(&r).unwrap();
    for field in ["open_orders", "rejected_orders", "reject_reasons"] {
        json.as_object_mut().unwrap().remove(field).unwrap();
    }
    let old: ReplayResult = serde_json::from_value(json).unwrap();
    assert!(old.open_orders.is_empty() && old.rejected_orders == 0);
}

#[test]
fn oversized_exits_pass_as_a_stop_an_amend_and_a_book_sweep() {
    let mut small = limits();
    small.max_order_notional = dec!(500);
    let now = DAY_NS;

    // A stop already past its trigger is checked again at the price it fills at.
    let mut b = broker(10, small, true);
    b.on_market(&tick("A", now, 90, 90, 90), now);
    let out = b.submit(&order("stop", Sell, 10, stop(dec!(95)), Gtc), now);
    assert_eq!(short(&out.unwrap()), ["filled stop@90"]);
    let out = b.submit(&order("entry", Sell, 10, stop(dec!(95)), Gtc), now);
    assert!(short(&out.unwrap())[0].starts_with("rejected entry: order notional"));

    let amend = |id: &str, qty| OrderIntent::Amend {
        client_order_id: id.into(),
        instrument: inst("A"),
        new_qty: Some(Qty::new(qty)),
        new_limit: None,
    };
    let mut b = broker(10, small, true);
    b.on_market(&tick("A", now, 100, 100, 100), now);
    b.submit(&order("exit", Sell, 5, stop(dec!(95)), Gtc), now)
        .unwrap();
    let out = b.submit(&amend("exit", dec!(10)), now).unwrap();
    assert_eq!(short(&out), ["accepted exit"]);
    let out = b.submit(&amend("exit", dec!(11)), now).unwrap();
    assert!(short(&out)[0].starts_with("rejected exit: order notional"));

    let level = |p, q| BookLevel {
        price: px(p),
        qty: Qty::new(q),
    };
    let book = MarketEvent::BookSnapshot(OrderBookL2 {
        instrument: inst("A"),
        ts_ns: now,
        bids: vec![level(dec!(100), dec!(20))],
        asks: vec![level(dec!(101), dec!(1)), level(dec!(300), dec!(20))],
    });
    let mut b = broker(10, small, true);
    b.on_market(&book, now);
    let out = b.submit(&order("exit", Sell, 10, Market, Ioc), now);
    assert_eq!(short(&out.unwrap()), ["filled exit@100"]);
    // 4 units look like 402 at the mid but cost 1001 from the book.
    let out = b.submit(&order("entry", Buy, 4, Market, Ioc), now);
    assert!(short(&out.unwrap())[0].starts_with("rejected entry: order notional 1001"));
}

#[test]
fn fills_are_dated_on_the_day_the_bar_traded() {
    // Friday, Monday, Tuesday. Each bar closes a day after it opened, less one nanosecond.
    let events = [
        daily("A", 1, [100, 100, 100, 100]),
        daily("A", 4, [100, 100, 100, 100]),
        daily("A", 5, [100, 105, 95, 100]),
    ];
    let orders = vec![
        (0, order("monday", Buy, 1, Market, Ioc)),
        (1, order("tuesday", Buy, 1, limit(dec!(96)), Gtc)),
        (2, order("late", Buy, 1, Market, Ioc)),
    ];
    let days = |timing| -> Vec<(String, i64)> {
        let (r, _) = replay(&cfg(timing), &events, orders.clone());
        let fills = r.fills.into_iter();
        fills
            .map(|f| (f.client_order_id, f.ts_ns / DAY_NS))
            .collect()
    };
    assert_eq!(
        days(NextOpen),
        [("monday".into(), 4), ("tuesday".into(), 5)]
    );
    // At the close, an order still carries the time of the bar that gave the signal.
    assert_eq!(
        days(SameClose),
        [
            ("monday".into(), 2),
            ("tuesday".into(), 5),
            ("late".into(), 6)
        ]
    );
}

#[test]
fn a_day_order_decided_on_a_quote_ends_with_the_day_of_that_quote() {
    let buy = |id| order(id, Buy, 1, limit(dec!(90)), Day);
    let events = [
        tick("A", HOUR, 100, 100, 100),
        tick("A", DAY_NS, 85, 85, 85),
    ];
    let (_, script) = replay(&cfg(NextOpen), &events, vec![(0, buy("day"))]);
    assert_eq!(short(&script.execs), ["accepted day", "cancelled day"]);

    // A quote left over from Friday, seen on Saturday, does not use up Monday.
    let mut b = broker(0, limits(), false);
    b.on_market(&tick("A", DAY_NS, 100, 100, 100), 2 * DAY_NS);
    b.submit(&buy("weekend"), 2 * DAY_NS).unwrap();
    let out = b.on_market(&tick("A", 4 * DAY_NS, 85, 85, 85), 4 * DAY_NS);
    assert_eq!(short(&out), ["filled weekend@85"]);
}

/// Units of A held.
fn held(b: &SimBroker) -> Decimal {
    b.ledger().position(&inst("A")).unwrap().net_qty()
}

/// Send a quote of `price` and return what it caused.
fn quote(b: &mut SimBroker, ts_ns: i64, price: i64) -> Vec<String> {
    short(&b.on_market(&tick("A", ts_ns, price, price, price), ts_ns))
}

fn send(b: &mut SimBroker, ts_ns: i64, o: OrderIntent) -> Vec<String> {
    short(&b.submit(&o, ts_ns).unwrap())
}

#[test]
fn an_oversized_exit_never_opens_a_position_when_it_fills() {
    let mut risk = limits();
    risk.max_order_notional = dec!(10000);
    for (sold_before, filled, exit) in [
        (0, vec!["filled exit@89"], -200),
        // Only 100 are left to close. The other 100 would open a short with an order of 17,800.
        (
            1,
            vec![
                "filled exit@89",
                "rejected exit: order notional 17800 exceeds limit 10000",
            ],
            -100,
        ),
        (
            2,
            vec!["rejected exit: order notional 17800 exceeds limit 10000"],
            0,
        ),
    ] {
        let mut b = broker(200, risk, true);
        quote(&mut b, 1, 100);
        let stop_loss = order("exit", Sell, 200, stop(dec!(90)), Gtc);
        assert_eq!(send(&mut b, 1, stop_loss), ["accepted exit"]);
        for i in 0..sold_before {
            let half = order(&format!("half{i}"), Sell, 100, Market, Ioc);
            assert_eq!(send(&mut b, 1, half), [format!("filled half{i}@100")]);
        }
        let before = held(&b);
        assert_eq!(quote(&mut b, 2, 89), filled);
        assert_eq!(held(&b) - before, Decimal::from(exit));
        assert_eq!(held(&b), dec!(0));
        assert!(b.open_orders().is_empty());
    }
}

#[test]
fn an_exit_that_turned_into_an_entry_is_held_to_the_position_limit() {
    let mut risk = limits();
    risk.max_position_weight_pct = dec!(6);
    let mut b = broker(-100, risk, true);
    quote(&mut b, 1, 100);
    send(&mut b, 1, order("cover", Buy, 100, stop(dec!(110)), Gtc));
    // With the waiting cover this makes 60 long, 6% of the account.
    send(&mut b, 1, order("part", Buy, 60, Market, Ioc));
    // At 150 those 60 units would be over 9%.
    let out = quote(&mut b, 2, 150);
    assert_eq!(out[0], "filled cover@150");
    assert!(out[1].starts_with("rejected cover: projected position weight"));
    assert_eq!(held(&b), dec!(0));
}

#[test]
fn an_accepted_entry_fills_after_a_gap_over_the_order_limit() {
    let mut risk = limits();
    risk.max_order_notional = dec!(10000);
    let mut b = broker(0, risk, false);
    let decided = daily("A", 1, [100, 100, 100, 100]);
    b.on_market(&decided, decided.ts_ns());
    let entry = order("entry", Buy, 100, Market, Ioc);
    assert_eq!(send(&mut b, decided.ts_ns(), entry), ["accepted entry"]);
    let next = daily("A", 4, [101, 101, 101, 101]);
    assert_eq!(
        short(&b.on_market(&next, next.ts_ns())),
        ["filled entry@101"]
    );
}

#[test]
fn amending_an_order_decides_again_whether_its_fill_is_checked() {
    let mut risk = limits();
    risk.max_order_notional = dec!(10000);
    let mut b = broker(200, risk, true);
    quote(&mut b, 1, 100);
    let amend = |qty| OrderIntent::Amend {
        client_order_id: "exit".into(),
        instrument: inst("A"),
        new_qty: Some(Qty::new(qty)),
        new_limit: None,
    };
    send(&mut b, 1, order("other", Sell, 150, stop(dec!(50)), Gtc));
    // Reverses the position with the other order, so it is held to the limit and passes.
    send(&mut b, 1, order("exit", Sell, 100, stop(dec!(90)), Gtc));
    let cancel = OrderIntent::Cancel {
        client_order_id: "other".into(),
        instrument: inst("A"),
    };
    send(&mut b, 1, cancel);
    // Alone it only reduces, so 200 units are accepted without the limit.
    assert_eq!(send(&mut b, 1, amend(dec!(200))), ["accepted exit"]);
    send(&mut b, 1, order("half", Sell, 100, Market, Ioc));
    assert_eq!(quote(&mut b, 2, 89).len(), 2);
    assert_eq!(held(&b), dec!(0));
}

#[test]
fn a_fill_that_may_not_open_a_position_still_closes_the_one_held() {
    let exits = |b: &mut SimBroker| {
        quote(b, 1, 100);
        send(b, 1, order("x1", Sell, 6, stop(dec!(90)), Gtc));
        send(b, 1, order("x2", Sell, 10, stop(dec!(90)), Gtc));
        quote(b, 2, 89)
    };
    let mut b = broker(10, limits(), false);
    assert_eq!(
        exits(&mut b),
        [
            "filled x1@89",
            "filled x2@89",
            "rejected x2: short selling disabled"
        ]
    );
    assert_eq!(held(&b), dec!(0));

    let mut risk = limits();
    risk.max_daily_loss = dec!(100);
    let mut b = broker(10, risk, true);
    assert_eq!(
        exits(&mut b),
        ["filled x1@89", "filled x2@89", "cancelled x2"]
    );
    assert_eq!(held(&b), dec!(0));
}

#[test]
fn orders_are_measured_at_the_price_they_will_get_not_at_their_own() {
    let mut risk = limits();
    risk.max_order_notional = dec!(10000);
    let stop_limit = |trigger, limit| OrderType::StopLimit {
        trigger: px(trigger),
        limit: px(limit),
    };
    let bar = daily("A", 1, [100, 100, 100, 100]);
    for (side, qty, order_type, notional) in [
        // Below the market, so it sells at the market.
        (Sell, 900, limit(dec!(1)), Some("90000")),
        (Sell, 90, limit(dec!(1)), None),
        (Sell, 90, limit(dec!(120)), Some("10800")),
        // Already past its trigger.
        (Buy, 900, stop(dec!(1)), Some("90000")),
        (Buy, 90, stop(dec!(110)), None),
        (Sell, 900, stop_limit(dec!(95), dec!(1)), Some("85500")),
        (Sell, 105, stop_limit(dec!(95), dec!(1)), None),
        (Sell, 105, stop_limit(dec!(200), dec!(1)), Some("10500")),
        (Buy, 90, stop_limit(dec!(1), dec!(120)), Some("10800")),
    ] {
        // Waiting for the next bar, and against a quote.
        for event in [&bar, &tick("A", 1, 100, 100, 100)] {
            let mut b = broker(0, risk, true);
            b.on_market(event, event.ts_ns());
            let out = send(
                &mut b,
                event.ts_ns(),
                order("o", side, qty, order_type, Gtc),
            );
            let refusal =
                notional.map(|n| format!("rejected o: order notional {n} exceeds limit 10000"));
            match refusal {
                Some(refusal) => assert_eq!(out, [refusal]),
                None => assert!(!out[0].starts_with("rejected"), "{out:?}"),
            }
        }
    }

    // The last price allows 90 units, the ask of 130 does not.
    let mut b = broker(0, risk, true);
    b.on_market(&tick("A", 1, 100, 99, 130), 1);
    for (id, order_type) in [("market", Market), ("stop", stop(dec!(90)))] {
        assert_eq!(
            send(&mut b, 1, order(id, Buy, 90, order_type, Ioc)),
            [format!(
                "rejected {id}: order notional 11700 exceeds limit 10000"
            )]
        );
    }
}

#[test]
fn numbers_too_large_for_the_ledger_are_refused_without_a_panic() {
    let huge = |scale| Decimal::from_i128_with_scale(50_000_000_000_000_000_000_000_000_000, scale);
    let at = |ts_ns, price| {
        let MarketEvent::Tick(t) = tick("A", ts_ns, 1, 1, 1) else {
            unreachable!()
        };
        MarketEvent::Tick(Tick {
            last: px(price),
            bid: None,
            ask: None,
            ..t
        })
    };
    // Selling 10 for 5e28 fits, 40% of it as a fee is computed as 40 times that and does not.
    let mut ledger = broker(10, limits(), false).ledger().clone();
    let terms = OrderTerms::Fixed {
        currency: Currency::USD,
        cost_model: Box::new(CostModel::crypto_bps(dec!(4000))),
    };
    let mut b = SimBroker::new(ledger.clone(), limits(), terms, NextOpen, false).unwrap();
    quote(&mut b, 1, 100);
    send(&mut b, 1, order("exit", Sell, 10, limit(dec!(200)), Gtc));
    let events = b.on_market(&at(2, huge(1)), 2);
    assert_eq!(
        short(&events),
        ["rejected exit: decimal overflow during order fee"]
    );
    let sold = b.submit(&order("exit", Sell, 10, Market, Ioc), 2);
    assert!(
        matches!(sold, Err(EngineError::Overflow("order fee"))),
        "{sold:?}"
    );

    // Two orders whose quantities no longer add up.
    ledger = broker(0, limits(), false).ledger().clone();
    let terms = OrderTerms::Fixed {
        currency: Currency::USD,
        cost_model: Box::new(CostModel::none()),
    };
    let mut b = SimBroker::new(ledger, limits(), terms, NextOpen, false).unwrap();
    let tiny = Decimal::new(1, 26);
    b.on_market(&at(1, tiny), 1);
    let mut buy = |id: &str| {
        let intent = OrderIntent::Submit {
            client_order_id: id.into(),
            instrument: inst("A"),
            side: Buy,
            qty: Qty::new(huge(0)),
            order_type: limit(Decimal::new(1, 27)),
            tif: Gtc,
        };
        b.submit(&intent, 1)
    };
    assert_eq!(short(&buy("one").unwrap()), ["accepted one"]);
    let out = short(&buy("two").unwrap());
    assert!(
        out[0].starts_with("rejected two") && out[0].contains("overflow"),
        "{out:?}"
    );
}

#[test]
fn filling_at_the_close_checks_the_order_limit_at_the_price_with_slippage() {
    let events = [daily("A", 1, [100, 100, 100, 100])];
    let mut c = cfg(SameClose);
    c.risk_limits.max_order_notional = dec!(10000);
    c.cost_model = CostModel {
        slippage_bps: dec!(100),
        ..CostModel::none()
    };
    // At the close both are worth 10,000 or less; with slippage 100 units cost 10,100.
    for order_type in [stop(dec!(90)), Market] {
        let orders = vec![
            (0, order("over", Buy, 100, order_type, Ioc)),
            (0, order("under", Buy, 99, order_type, Ioc)),
        ];
        let (r, script) = replay(&c, &events, orders);
        assert_eq!(
            short(&script.execs),
            [
                "rejected over: order notional 10100.00 exceeds limit 10000",
                "filled under@101"
            ]
        );
        assert_eq!(r.fills.len(), 1);
    }
}

/// A quote or a book with 100 as the last price or the middle, and an ask of 130 for 4 units.
fn wide(book: bool) -> MarketEvent {
    if !book {
        return tick("A", 1, 100, 99, 130);
    }
    let level = |p, q| BookLevel {
        price: px(p),
        qty: Qty::new(q),
    };
    MarketEvent::BookSnapshot(OrderBookL2 {
        instrument: inst("A"),
        ts_ns: 1,
        bids: vec![level(dec!(99), dec!(20))],
        asks: vec![level(dec!(101), dec!(1)), level(dec!(140), dec!(20))],
    })
}

#[test]
fn a_waiting_exit_uses_up_the_position_in_every_check_of_the_order_limit() {
    let mut small = limits();
    small.max_order_notional = dec!(500);

    // When it is placed.
    let mut b = broker(10, small, true);
    quote(&mut b, 1, 100);
    send(&mut b, 1, order("first", Sell, 10, stop(dec!(95)), Gtc));
    let out = send(&mut b, 1, order("second", Sell, 10, stop(dec!(95)), Gtc));
    assert!(out[0].starts_with("rejected second: order notional 950"));

    // When it is amended: 5 units are within the limit, 6 are not.
    let second = order("second", Sell, 5, stop(dec!(95)), Gtc);
    assert_eq!(send(&mut b, 1, second), ["accepted second"]);
    let amend = OrderIntent::Amend {
        client_order_id: "second".into(),
        instrument: inst("A"),
        new_qty: Some(Qty::new(dec!(6))),
        new_limit: None,
    };
    let out = send(&mut b, 1, amend);
    assert!(out[0].starts_with("rejected second: order notional 570"));

    // When it is checked again at the price it fills at: 4 units cost about 400 at first.
    for (book, order_type, want) in [
        (false, stop(dec!(90)), "rejected second: order notional 520"),
        (true, stop(dec!(90)), "rejected second: order notional 521"),
        (true, Market, "rejected second: order notional 521"),
    ] {
        let mut b = broker(-10, small, true);
        b.on_market(&wide(book), 1);
        let alone = send(&mut b.clone(), 1, order("alone", Buy, 4, order_type, Ioc));
        assert!(alone[0].starts_with("filled alone@13"), "{alone:?}");
        send(&mut b, 1, order("first", Buy, 10, limit(dec!(50)), Gtc));
        let out = send(&mut b, 1, order("second", Buy, 4, order_type, Ioc));
        assert!(out[0].starts_with(want), "{out:?}");
    }
}

#[test]
fn waiting_orders_are_weighed_at_the_price_of_the_new_order() {
    let mut b = broker(0, limits(), false);
    let decided = daily("A", 1, [100, 100, 100, 100]);
    b.on_market(&decided, decided.ts_ns());
    let first = order("first", Buy, 250, limit(dec!(99)), Gtc);
    assert_eq!(send(&mut b, decided.ts_ns(), first), ["accepted first"]);
    // 490 units are 49% of the account at 100, but 53.9% at the 110 this order may pay.
    let second = order("second", Buy, 240, limit(dec!(110)), Gtc);
    let out = send(&mut b, decided.ts_ns(), second);
    assert!(
        out[0].starts_with("rejected second: projected position weight 53.9"),
        "{out:?}"
    );
}

#[test]
fn a_bar_that_opens_when_the_order_is_placed_may_fill_it() {
    let next = bar("A", HOUR, HOUR, [100, 100, 100, 100]);
    for (placed, want) in [(HOUR, vec!["filled buy@100"]), (HOUR + 1, vec![])] {
        let mut b = broker(0, limits(), false);
        b.on_market(&bar("A", 0, HOUR, [100, 100, 100, 100]), placed);
        send(&mut b, placed, order("buy", Buy, 1, Market, Ioc));
        assert_eq!(short(&b.on_market(&next, 2 * HOUR)), want);
    }
}

#[test]
fn a_waiting_order_leaves_only_the_rest_of_the_book_to_the_next() {
    let mut b = broker(0, limits(), false);
    b.on_market(&bar("A", -HOUR, HOUR, [100, 100, 100, 100]), 0);
    for id in ["one", "two"] {
        send(&mut b, 0, order(id, Buy, 1, Market, Ioc));
    }
    let out = b.on_market(&wide(true), 1);
    assert_eq!(short(&out), ["filled one@101", "filled two@140"]);
    // What an order placed on this book gets follows from what the waiting ones took.
    assert_eq!(
        send(&mut b, 1, order("three", Buy, 19, Market, Fok)),
        ["filled three@140"]
    );
    assert_eq!(
        send(&mut b, 1, order("four", Buy, 1, Market, Ioc)),
        ["cancelled four"]
    );
}

#[test]
fn an_order_placed_before_the_first_price_is_checked_when_it_fills() {
    let mut risk = limits();
    risk.max_order_notional = dec!(10000);
    for (qty, want) in [
        (90, "filled blind@100"),
        (
            900,
            "rejected blind: order notional 90000 exceeds limit 10000",
        ),
    ] {
        let mut b = broker(0, risk, true);
        let blind = order("blind", Sell, qty, limit(dec!(1)), Gtc);
        assert_eq!(send(&mut b, 1, blind), ["accepted blind"]);
        assert_eq!(quote(&mut b, 2, 100), [want]);
    }
}

#[test]
fn a_sell_that_fills_at_once_is_not_covered_by_a_buy_that_still_waits() {
    let mut b = broker(0, limits(), false);
    quote(&mut b, 1, 100);
    let decided = bar("B", 0, HOUR, [50, 50, 50, 50]);
    b.on_market(&decided, HOUR);
    send(&mut b, HOUR, order("buy", Buy, 5, Market, Ioc));
    // A late quote, from before the buy was placed, so it does not fill it.
    let late = tick("A", HOUR - 1, 100, 100, 100);
    assert!(b.on_market(&late, HOUR).is_empty());
    assert_eq!(
        send(&mut b, HOUR, order("sell", Sell, 5, Market, Ioc)),
        ["rejected sell: short selling disabled"]
    );
}
