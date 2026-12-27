//! Orders limited and priced by the volume of the bars: results worked out by hand, what must hold for
//! any order, and what partly filled orders do to sizes, stops, baskets, limits and statistics.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::{BTreeMap, BTreeSet};
use stockwise_bus::EventEnvelope;
use stockwise_engine::{
    CostModel, FillModel, FillTiming, ReplayConfig, ReplayResult, SizeRule, SizedStrategy,
    Strategy, StrategyContext, TomlStrategySpec, TrailingStopStrategy, benchmark::assess, run_cpcv,
    run_replay, run_replay_after,
};
use stockwise_types::{
    Bar, Currency, ExecutionEvent, InstrumentId, MarketEvent, Money, OrderIntent, OrderType, Price,
    Qty, RiskLimits, Side, TimeInForce,
};

use Side::{Buy, Sell};
use TimeInForce::{Day, Fok, Gtc, Ioc};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
/// Thursday, 30 January 2025, counted from 1970-01-01.
const JAN_30: i64 = 20_118;

fn px(v: Decimal) -> Price {
    Price::try_new(v).unwrap()
}

/// A daily bar with one price, open for 6.5 hours.
fn flat(symbol: &str, day: i64, price: Decimal, volume: i64) -> Bar {
    let open_ts_ns = day * DAY_NS + DAY_NS * 29 / 48;
    Bar {
        instrument: symbol.parse().unwrap(),
        open_ts_ns,
        close_ts_ns: open_ts_ns + DAY_NS * 13 / 48,
        open: px(price),
        high: px(price),
        low: px(price),
        close: px(price),
        volume: Decimal::from(volume),
    }
}

fn days(symbol: &str, rows: &[(Decimal, i64)]) -> Vec<MarketEvent> {
    (JAN_30..)
        .zip(rows)
        .map(|(day, (price, volume))| MarketEvent::Bar(flat(symbol, day, *price, *volume)))
        .collect()
}

/// A share at 100 that never moves, so that size costs nothing.
fn still(volumes: &[i64]) -> Vec<MarketEvent> {
    let rows: Vec<_> = volumes.iter().map(|v| (dec!(100), *v)).collect();
    days("AAPL", &rows)
}

fn cfg() -> ReplayConfig {
    ReplayConfig {
        initial_cash: Money::new(dec!(1_000_000), Currency::USD),
        cost_model: CostModel::none(),
        risk_limits: RiskLimits {
            max_order_notional: dec!(100_000_000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(100_000_000),
            kill_switch_armed: false,
        },
        allow_short: false,
        fill_timing: FillTiming::NextOpen,
        fill_model: FillModel::default(),
        dividends: Default::default(),
    }
}

fn order(id: &str, side: Side, qty: i64, order_type: OrderType, tif: TimeInForce) -> OrderIntent {
    OrderIntent::Submit {
        client_order_id: id.into(),
        instrument: "AAPL".parse().unwrap(),
        side,
        qty: Qty::new(Decimal::from(qty)),
        order_type,
        tif,
    }
}

fn market(id: &str, side: Side, qty: i64, tif: TimeInForce) -> OrderIntent {
    order(id, side, qty, OrderType::Market, tif)
}

/// Sends its orders at the given events and writes down the answers.
#[derive(Default)]
struct Script {
    orders: Vec<(usize, OrderIntent)>,
    seen: usize,
    answers: Vec<String>,
}

impl Script {
    fn new(orders: Vec<(usize, OrderIntent)>) -> Self {
        Self {
            orders,
            ..Self::default()
        }
    }
}

impl Strategy for Script {
    fn name(&self) -> &str {
        "s"
    }

    fn on_event(
        &mut self,
        _env: &EventEnvelope<MarketEvent>,
        _ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        self.seen += 1;
        let now = self.orders.iter().filter(|(at, _)| at + 1 == self.seen);
        now.map(|(_, order)| order.clone()).collect()
    }

    fn on_execution(&mut self, env: &EventEnvelope<ExecutionEvent>, _ctx: &StrategyContext<'_>) {
        self.answers.push(match &env.payload {
            ExecutionEvent::Accepted { .. } => return,
            ExecutionEvent::Filled(f) => format!("{} filled {}", f.client_order_id, f.fill_qty),
            ExecutionEvent::Cancelled { client_order_id } => format!("{client_order_id} cancelled"),
            ExecutionEvent::Rejected {
                client_order_id, ..
            } => format!("{client_order_id} refused"),
        });
    }
}

fn run(
    orders: Vec<(usize, OrderIntent)>,
    events: &[MarketEvent],
    cfg: &ReplayConfig,
) -> (ReplayResult, Vec<String>) {
    let mut script = Script::new(orders);
    let result = run_replay(&mut script, events, cfg).unwrap();
    (result, script.answers)
}

/// Day counted from the first bar, side and quantity of each fill.
fn fills(result: &ReplayResult) -> Vec<(i64, Side, Decimal)> {
    let row = |f: &stockwise_types::Fill| {
        (
            f.ts_ns / DAY_NS - JAN_30,
            f.side,
            f.fill_qty.as_decimal().normalize(),
        )
    };
    result.fills.iter().map(row).collect()
}

fn held(result: &ReplayResult, symbol: &str) -> Decimal {
    let own = result
        .fills
        .iter()
        .filter(|f| f.instrument.symbol() == symbol);
    own.map(|f| f.side.sign() * f.fill_qty.as_decimal()).sum()
}

#[test]
fn a_large_order_gets_a_tenth_of_the_volume_at_the_price_worked_out_by_hand() {
    let events = days(
        "AAPL",
        &[
            (dec!(100), 4_000),
            (dec!(102), 4_000),
            (dec!(102), 4_000),
            (dec!(102), 4_000),
        ],
    );
    let (result, answers) = run(vec![(1, market("b", Buy, 1_000, Ioc))], &events, &cfg());
    assert_eq!(fills(&result), [(2, Buy, dec!(400))]);
    assert_eq!(answers, ["b filled 400", "b cancelled"]);
    // Moves of 0 and 2%: the usual one is the root of 0.0002. 400 of 4,000 is a tenth. The root of
    // 0.0002 x 0.1 is 0.447214%, so 102 becomes 102.45615828.
    assert_eq!(
        result.fills[0].fill_price.as_decimal().normalize(),
        dec!(102.45615828)
    );

    let cut = &result.volume.cut[0];
    assert_eq!((cut.qty, cut.filled), (qty(1_000), qty(400)));
    assert_eq!(result.volume.unfilled_pct(), Some(dec!(60)));
    assert_eq!(result.fill_model, FillModel::default());

    // The fixed model fills it whole at the open, as before.
    let fixed = ReplayConfig {
        fill_model: FillModel::Fixed,
        ..cfg()
    };
    let (result, _) = run(vec![(1, market("b", Buy, 1_000, Ioc))], &events, &fixed);
    assert_eq!(fills(&result), [(2, Buy, dec!(1000))]);
    assert_eq!(result.fills[0].fill_price.as_decimal(), dec!(102));
    assert_eq!(result.volume, Default::default());
}

fn qty(n: i64) -> Qty {
    Qty::new(Decimal::from(n))
}

#[test]
fn the_rest_of_an_order_follows_its_time_in_force() {
    let events = still(&[1_000; 6]);
    let run = |tif| {
        run(
            vec![(0, market("b", Buy, 250, tif))],
            &events,
            &ReplayConfig {
                allow_short: true,
                ..cfg()
            },
        )
    };
    let (all, answers) = run(Gtc);
    assert_eq!(
        fills(&all),
        [(1, Buy, dec!(100)), (2, Buy, dec!(100)), (3, Buy, dec!(50))]
    );
    assert_eq!(answers, ["b filled 100", "b filled 100", "b filled 50"]);
    assert_eq!(all.volume.unfilled_pct(), Some(dec!(0)));

    for tif in [Ioc, Day] {
        let (part, answers) = run(tif);
        assert_eq!(fills(&part), [(1, Buy, dec!(100))], "{tif:?}");
        assert_eq!(answers, ["b filled 100", "b cancelled"], "{tif:?}");
    }
    let (none, answers) = run(Fok);
    assert!(none.fills.is_empty());
    assert_eq!(answers, ["b cancelled"]);
    assert_eq!(none.volume.unfilled_pct(), Some(dec!(100)));
}

#[test]
fn an_exit_goes_on_whatever_its_time_in_force_but_a_new_position_does_not() {
    let events = still(&[10_000, 10_000, 1_000, 1_000, 1_000]);
    let shorts = ReplayConfig {
        allow_short: true,
        ..cfg()
    };
    let orders = vec![
        (0, market("b", Buy, 150, Ioc)),
        (1, market("exit", Sell, 150, Ioc)),
        (3, market("short", Sell, 150, Ioc)),
    ];
    let (result, answers) = run(orders, &events, &shorts);
    assert_eq!(
        fills(&result)[1..],
        [
            (2, Sell, dec!(100)),
            (3, Sell, dec!(50)),
            (4, Sell, dec!(100))
        ]
    );
    assert_eq!(answers.last().unwrap(), "short cancelled");
}

#[test]
fn a_day_order_goes_on_through_the_minutes_of_its_day() {
    const MINUTE_NS: i64 = 60 * 1_000_000_000;
    let events: Vec<_> = (0..5)
        .map(|i| {
            let mut bar = flat("AAPL", JAN_30, dec!(100), 1_000);
            bar.open_ts_ns += i * MINUTE_NS;
            bar.close_ts_ns = bar.open_ts_ns + MINUTE_NS;
            MarketEvent::Bar(bar)
        })
        .collect();
    let (result, _) = run(vec![(0, market("b", Buy, 250, Day))], &events, &cfg());
    let sizes: Vec<_> = result.fills.iter().map(|f| f.fill_qty).collect();
    assert_eq!(sizes, [qty(100), qty(100), qty(50)]);
}

#[test]
fn limits_and_stops_are_cut_too_and_a_reached_stop_goes_on_as_a_market_order() {
    let mut events = still(&[1_000; 5]);
    // The second day trades from 100 down to 90 and closes at 100 again.
    if let MarketEvent::Bar(bar) = &mut events[1] {
        bar.low = px(dec!(90));
    }
    let limit = OrderType::Limit {
        price: px(dec!(95)),
    };
    let (result, _) = run(vec![(0, order("l", Buy, 250, limit, Gtc))], &events, &cfg());
    // Only the second day reached 95.
    assert_eq!(fills(&result), [(1, Buy, dec!(100))]);
    assert_eq!(result.fills[0].fill_price.as_decimal(), dec!(95));
    assert_eq!(result.open_orders[0].qty, qty(150));

    let stop = OrderType::Stop {
        trigger: px(dec!(95)),
    };
    let first = market("b", Buy, 80, Ioc);
    let shorts = ReplayConfig {
        allow_short: true,
        ..cfg()
    };
    let (result, _) = run(
        vec![(0, first), (0, order("s", Sell, 80, stop, Gtc))],
        &events,
        &shorts,
    );
    // The buy leaves 20 of the 100 for the stop. The rest is sold at the next open, though 95 is
    // not reached again.
    assert_eq!(
        fills(&result),
        [(1, Buy, dec!(80)), (1, Sell, dec!(20)), (2, Sell, dec!(60))]
    );
    assert_eq!(result.fills[1].fill_price.as_decimal(), dec!(95));
    assert_eq!(result.fills[2].fill_price.as_decimal(), dec!(100));
}

#[test]
fn an_order_waits_over_a_day_without_trading_and_is_not_sent_twice() {
    // RSI stays oversold on the flat bar, so the strategy asks again.
    let mut rows: Vec<_> = (0..16)
        .map(|i| (dec!(100) - Decimal::from(i), 100_000))
        .collect();
    let last = rows[15].0;
    rows.extend([(last, 0), (last, 0), (last, 100_000), (last, 100_000)]);
    let spec: TomlStrategySpec =
        toml::from_str("name = 'r'\nkind = 'rsi_reversion'\norder_qty = '10'\nperiod = 15")
            .unwrap();
    let events = days("AAPL", &rows);
    let result = run_replay(spec.build().unwrap().as_mut(), &events, &cfg()).unwrap();
    assert_eq!(fills(&result), [(18, Buy, dec!(10))]);
    assert_eq!(result.volume.held_up, 1);
    assert_eq!(result.rejected_orders, 0);
}

#[test]
fn an_index_without_volume_fills_whole_at_the_fixed_slippage_and_is_named() {
    let rows = [(dec!(100), 0), (dec!(110), 0), (dec!(105), 0)];
    let events = days("^NSEI", &rows);
    let mut buy = market("b", Buy, 5_000, Ioc);
    if let OrderIntent::Submit { instrument, .. } = &mut buy {
        *instrument = "^NSEI".parse().unwrap();
    }
    let costs = ReplayConfig {
        cost_model: CostModel::us_zero(),
        ..cfg()
    };
    let (result, _) = run(vec![(0, buy.clone())], &events, &costs);
    let unknown = BTreeSet::from(["^NSEI".parse().unwrap()]);
    assert_eq!(result.volume.unknown, unknown);
    assert!(result.volume.cut.is_empty());

    let fixed = ReplayConfig {
        fill_model: FillModel::Fixed,
        ..costs
    };
    let (before, _) = run(vec![(0, buy)], &events, &fixed);
    assert_eq!(result.fills, before.fills);
    assert_eq!(result.equity_curve, before.equity_curve);
}

#[test]
fn bars_from_before_the_test_say_what_is_usual() {
    let rows = [(dec!(100), 10_000), (dec!(102), 10_000)].repeat(4);
    let events = days("AAPL", &rows);
    let price = |earlier: &[MarketEvent], tested| {
        let mut script = Script::new(vec![(0, market("b", Buy, 100, Ioc))]);
        let result = run_replay_after(&mut script, earlier, tested, &cfg()).unwrap();
        result.fills[0].fill_price.as_decimal()
    };
    // Alone, the first tested day shows no move, so size costs nothing yet.
    assert_eq!(price(&[], &events[4..]), dec!(102));
    assert!(price(&events[..4], &events[4..]) > dec!(102.1));
}

#[test]
fn the_bar_that_fills_an_order_does_not_change_its_price() {
    let rows = [
        (dec!(100), 10_000),
        (dec!(103), 12_000),
        (dec!(101), 9_000),
        (dec!(102), 10_000),
    ];
    let events = days("AAPL", &rows);
    let fill = |events: &[MarketEvent]| {
        let orders = vec![(2, market("b", Buy, 500, Ioc))];
        run(orders, events, &cfg()).0.fills
    };
    let before = fill(&events);
    let mut wild = events;
    if let Some(MarketEvent::Bar(bar)) = wild.last_mut() {
        (bar.high, bar.low, bar.close) = (px(dec!(300)), px(dec!(10)), px(dec!(250)));
        bar.volume = dec!(90_000_000);
    }
    assert_eq!(before, fill(&wild));
    assert_eq!(before[0].fill_qty, qty(500));
}

#[test]
fn size_never_makes_a_share_cheaper_to_buy_or_dearer_to_sell() {
    let rows = [
        (dec!(100), 10_000),
        (dec!(97), 14_000),
        (dec!(99), 8_000),
        (dec!(99), 10_000),
    ];
    let events = days("AAPL", &rows);
    let shorts = ReplayConfig {
        allow_short: true,
        cost_model: CostModel::us_zero(),
        ..cfg()
    };
    for side in [Buy, Sell] {
        let price = |n| {
            let orders = vec![(2, market("o", side, n, Ioc))];
            run(orders, &events, &shorts).0.fills[0].fill_price
        };
        let mut last = px(dec!(99));
        for n in (1..1_100).step_by(37) {
            let next = price(n);
            assert!(
                (next.as_decimal() - last.as_decimal()) * side.sign() >= Decimal::ZERO,
                "{side:?} {n}: {next} after {last}"
            );
            last = next;
        }
    }
}

/// Small deterministic random numbers.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % n
    }
}

fn random_run(seed: u64) -> (Vec<MarketEvent>, Vec<(usize, OrderIntent)>) {
    let mut rng = Rng(seed);
    let (mut events, mut orders) = (Vec::new(), Vec::new());
    let mut price = 1_000_i64;
    for day in 0..50 {
        let before = price;
        let open = price + rng.below(61) as i64 - 30;
        let close = open + rng.below(61) as i64 - 30;
        price = close.clamp(300, 3_000);
        let cents = |v: i64| px(Decimal::new(v, 1));
        let mut bar = flat("AAPL", JAN_30 + day, dec!(1), 0);
        (bar.open, bar.close) = (cents(open), cents(price));
        bar.high = cents(open.max(price) + rng.below(20) as i64);
        bar.low = cents(open.min(price) - rng.below(20) as i64);
        let quiet = day > 0 && rng.below(6) == 0;
        if quiet {
            // Nothing trades, so the price stands still.
            price = before;
            let same = cents(price);
            (bar.open, bar.high, bar.low, bar.close) = (same, same, same, same);
        } else {
            bar.volume = Decimal::from(1 + rng.below(5_000));
        }
        events.push(MarketEvent::Bar(bar));
        for n in 0..rng.below(3) {
            let near = cents(price + rng.below(61) as i64 - 30);
            let kind = match rng.below(5) {
                0 => OrderType::Limit { price: near },
                1 => OrderType::Stop { trigger: near },
                2 => OrderType::StopLimit {
                    trigger: near,
                    limit: near,
                },
                _ => OrderType::Market,
            };
            let side = [Buy, Sell][rng.below(2) as usize];
            let tif = [Ioc, Fok, Day, Gtc][rng.below(4) as usize];
            let qty = 1 + rng.below(600) as i64;
            let id = format!("o{day}-{n}");
            orders.push((day as usize, order(&id, side, qty, kind, tif)));
        }
    }
    (events, orders)
}

#[test]
fn random_orders_never_get_more_than_the_limit_and_know_no_later_bar() {
    let (mut cut, mut waited) = (0, 0);
    for seed in 0..300 {
        let (events, orders) = random_run(seed);
        let cfg = ReplayConfig {
            allow_short: seed % 2 == 0,
            cost_model: CostModel::us_zero(),
            ..cfg()
        };
        let (result, _) = run(orders.clone(), &events, &cfg);
        cut += result.volume.cut.len();
        waited += result.volume.held_up;

        let mut taken: BTreeMap<i64, Decimal> = BTreeMap::new();
        for fill in &result.fills {
            *taken.entry(fill.ts_ns).or_default() += fill.fill_qty.as_decimal();
        }
        for event in &events {
            let MarketEvent::Bar(bar) = event else {
                unreachable!()
            };
            let got = taken.remove(&bar.open_ts_ns).unwrap_or_default();
            assert!(
                got * dec!(10) <= bar.volume,
                "seed {seed}: {got} of {bar:?}"
            );
        }
        assert!(taken.is_empty(), "seed {seed}: fills outside the bars");
        for (_, order) in &orders {
            let OrderIntent::Submit {
                client_order_id,
                qty,
                ..
            } = order
            else {
                unreachable!()
            };
            let own = result
                .fills
                .iter()
                .filter(|f| f.client_order_id == *client_order_id);
            let got: Decimal = own.map(|f| f.fill_qty.as_decimal()).sum();
            assert!(got <= qty.as_decimal(), "seed {seed}: {client_order_id}");
        }
        for order in &result.volume.cut {
            assert!(order.filled <= order.qty, "seed {seed}: {order:?}");
        }

        // Without the later bars, everything before is the same.
        let known = 10 + (seed as usize % 35);
        let until = events[known - 1].ts_ns();
        let (short, _) = run(orders, &events[..known], &cfg);
        let before = result.fills.iter().filter(|f| f.ts_ns <= until);
        assert!(before.eq(&short.fills), "seed {seed}");
        assert_eq!(result.equity_curve[..known], short.equity_curve);
    }
    assert!(cut > 1_000 && waited > 100, "{cut} cut, {waited} waited");
}

/// Buys while flat until its first position, and asks to sell once, after `sell_at` events.
struct InAndOut {
    seen: usize,
    sell_at: usize,
    bought: bool,
    seq: usize,
}

impl InAndOut {
    fn new(sell_at: usize) -> Self {
        Self {
            seen: 0,
            sell_at,
            bought: false,
            seq: 0,
        }
    }
}

impl Strategy for InAndOut {
    fn name(&self) -> &str {
        "io"
    }

    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        self.seen += 1;
        let position = ctx.ledger.position(env.payload.instrument());
        let held = position.map_or(Decimal::ZERO, |p| p.net_qty());
        self.seq += 1;
        let id = format!("io-{}", self.seq);
        self.bought |= !held.is_zero();
        if !self.bought {
            vec![market(&id, Buy, 1, Ioc)]
        } else if self.seen == self.sell_at {
            let mut sell = market(&id, Sell, 0, Gtc);
            if let OrderIntent::Submit { qty, .. } = &mut sell {
                *qty = Qty::new(held);
            }
            vec![sell]
        } else {
            Vec::new()
        }
    }
}

#[test]
fn an_exit_over_several_bars_is_one_trade_with_all_its_charges() {
    let mut rows = vec![(dec!(100), 10_000); 2];
    rows.extend([(dec!(110), 4_000), (dec!(110), 4_000), (dec!(110), 4_000)]);
    let events = days("AAPL", &rows);
    let orders = vec![
        (0, market("b", Buy, 1_000, Ioc)),
        (1, market("s", Sell, 1_000, Gtc)),
    ];
    let costs = ReplayConfig {
        cost_model: CostModel {
            dp_per_sell: dec!(15),
            ..CostModel::none()
        },
        ..cfg()
    };
    let (result, _) = run(orders, &events, &costs);
    assert_eq!(
        fills(&result),
        [
            (1, Buy, dec!(1000)),
            (2, Sell, dec!(400)),
            (3, Sell, dec!(400)),
            (4, Sell, dec!(200))
        ]
    );
    assert_eq!((result.trades, result.winning_trades), (1, 1));
    assert_eq!(result.win_rate, Some(1.0));
    assert_eq!(result.total_fees, dec!(45));
    assert_eq!(result.volume.unfilled_pct(), Some(dec!(0)));
}

#[test]
fn a_size_in_percent_keeps_what_it_got_and_the_next_one_counts_the_whole_account() {
    // Half of 1,000,000 at 100 is 5,000 shares, and a day gives 1,000.
    let events = still(&[10_000; 4]);
    let mut strategy = SizedStrategy::new(Box::new(InAndOut::new(99)), SizeRule::Equity(dec!(50)));
    let result = run_replay(&mut strategy, &events, &cfg()).unwrap();
    assert_eq!(fills(&result), [(1, Buy, dec!(1000))]);
    assert_eq!(result.volume.unfilled_pct(), Some(dec!(80)));
    assert_eq!(result.rejected_orders, 0);
    assert_eq!(result.final_equity, dec!(1_000_000));
}

/// Asks for each symbol on its day.
struct BuyOnce {
    at: Vec<(usize, &'static str)>,
    seen: usize,
    tif: TimeInForce,
}

impl Strategy for BuyOnce {
    fn name(&self) -> &str {
        "once"
    }

    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        _ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let own = env.payload.instrument();
        let day = self.seen / 2;
        self.seen += 1;
        let due = self
            .at
            .iter()
            .filter(|(d, s)| *d == day && *s == own.symbol());
        due.map(|(_, symbol)| {
            let mut buy = market(&format!("{symbol}-{day}"), Buy, 1, self.tif);
            if let OrderIntent::Submit { instrument, .. } = &mut buy {
                *instrument = own.clone();
            }
            buy
        })
        .collect()
    }
}

#[test]
fn only_the_filled_part_of_a_waiting_buy_frees_its_cash() {
    const MUCH: i64 = 10_000_000;
    // 60% of 1,000,000 at 100 is 6,000 AAA. BBB is asked for a day later.
    let run = |aaa: [i64; 5], tif| {
        let rows: Vec<_> = (0..).zip(aaa.map(|v| [(100, v), (100, MUCH)])).collect();
        let inner = BuyOnce {
            at: vec![(0, "AAA"), (1, "BBB")],
            seen: 0,
            tif,
        };
        let mut strategy = SizedStrategy::new(Box::new(inner), SizeRule::Equity(dec!(60)));
        let result = run_replay(&mut strategy, &pairs(&rows), &cfg()).unwrap();
        assert_eq!(result.rejected_orders, 0);
        (held(&result, "AAA"), held(&result, "BBB"))
    };
    // The first day buys 1,000 for 100,000. The other 5,000 keep 500,000 reserved, so BBB gets 95%
    // of 400,000.
    let waits = run([10_000, 10_000, 100_000, 10_000, 10_000], Gtc);
    assert_eq!(waits, (dec!(6000), dec!(3800)));
    // A cancelled rest reserves nothing: BBB gets its 60%.
    let cancelled = run([10_000, 10_000, 100_000, 10_000, 10_000], Ioc);
    assert_eq!(cancelled, (dec!(1000), dec!(6000)));
    // Nothing trades on the first day, so all of the 600,000 stays reserved.
    let held_up = run([10_000, 0, 100_000, 10_000, 10_000], Ioc);
    assert_eq!(held_up, (dec!(6000), dec!(3800)));
}

#[test]
fn a_trailing_stop_sells_everything_once_it_has_fired() {
    // Bought at 100, stop at 90. 80 breaks it; the price is back at 100 while the exit goes on.
    let mut rows = vec![(dec!(100), 10_000); 3];
    rows.push((dec!(80), 10_000));
    rows.extend(vec![
        (dec!(80), 4_000),
        (dec!(100), 4_000),
        (dec!(100), 4_000),
    ]);
    let events = days("AAPL", &rows);
    let inner = Script::new(vec![(0, market("b", Buy, 1_000, Ioc))]);
    let mut strategy = TrailingStopStrategy::new(Box::new(inner), Some(dec!(10)), None);
    let result = run_replay(&mut strategy, &events, &cfg()).unwrap();
    assert_eq!(
        fills(&result),
        [
            (1, Buy, dec!(1000)),
            (4, Sell, dec!(400)),
            (5, Sell, dec!(400)),
            (6, Sell, dec!(200))
        ]
    );
    let exits: BTreeSet<_> = result.fills[1..]
        .iter()
        .map(|f| &f.client_order_id)
        .collect();
    assert_eq!(exits.len(), 1);
    assert_eq!((result.trades, result.rejected_orders), (1, 0));
}

#[test]
fn a_cross_that_comes_only_once_still_sells_everything() {
    let mut rows = vec![(dec!(100), 100_000); 4];
    rows.extend([110, 111, 112, 113].map(|p| (Decimal::from(p), 100_000)));
    rows.extend(vec![(dec!(90), 4_000); 8]);
    let toml = "name = 'x'\nkind = 'sma_cross'\norder_qty = '1000'\nfast = 1\nslow = 3";
    let spec: TomlStrategySpec = toml::from_str(toml).unwrap();
    let events = days("AAPL", &rows);
    let result = run_replay(spec.build().unwrap().as_mut(), &events, &cfg()).unwrap();
    let sold: Vec<_> = fills(&result).split_off(1);
    assert_eq!(
        sold,
        [
            (9, Sell, dec!(400)),
            (10, Sell, dec!(400)),
            (11, Sell, dec!(200))
        ]
    );
}

#[test]
fn the_daily_loss_limit_stops_the_rest_of_a_buy_but_not_of_a_sell() {
    // One day of minute bars: a loss of 5 a share on 100 held shares is over the limit of 400.
    const MINUTE_NS: i64 = 60 * 1_000_000_000;
    let minutes = |prices: &[Decimal]| -> Vec<MarketEvent> {
        (0..)
            .zip(prices)
            .map(|(i, price)| {
                let mut bar = flat("AAPL", JAN_30, *price, 1_000);
                bar.open_ts_ns += i * MINUTE_NS;
                bar.close_ts_ns = bar.open_ts_ns + MINUTE_NS;
                MarketEvent::Bar(bar)
            })
            .collect()
    };
    let mut limited = cfg();
    limited.risk_limits.max_daily_loss = dec!(400);
    let events = minutes(&[dec!(100), dec!(100), dec!(95), dec!(95), dec!(95)]);

    let (result, answers) = run(vec![(0, market("b", Buy, 250, Gtc))], &events, &limited);
    assert_eq!(held(&result, "AAPL"), dec!(100));
    assert_eq!(answers, ["b filled 100", "b cancelled"]);

    let events = minutes(&[
        dec!(100),
        dec!(100),
        dec!(100),
        dec!(95),
        dec!(95),
        dec!(95),
    ]);
    let orders = vec![
        (0, market("b", Buy, 200, Gtc)),
        (2, market("s", Sell, 200, Gtc)),
    ];
    let (result, _) = run(orders, &events, &limited);
    assert_eq!(held(&result, "AAPL"), dec!(0));
    assert_eq!(result.trades, 1);
}

fn basket(body: &str) -> Box<dyn Strategy> {
    let ids = ["AAA", "BBB"].map(|s| s.parse::<InstrumentId>().unwrap());
    toml::from_str::<TomlStrategySpec>(&format!("name = 'b'\nkind = 'rebalance'\n{body}"))
        .unwrap()
        .with_symbols(&ids)
        .build()
        .unwrap()
}

/// One bar for AAA and BBB on each given day from 30 January: price and volume of each.
fn pairs(rows: &[(i64, [(i64, i64); 2])]) -> Vec<MarketEvent> {
    let mut out = Vec::new();
    for (day, pair) in rows {
        for (symbol, (price, volume)) in ["AAA", "BBB"].into_iter().zip(pair) {
            let bar = flat(symbol, JAN_30 + day, Decimal::from(*price), *volume);
            out.push(MarketEvent::Bar(bar));
        }
    }
    out
}

fn of<'a>(result: &'a ReplayResult, symbol: &str, side: Side) -> Vec<&'a stockwise_types::Fill> {
    let own = |f: &&stockwise_types::Fill| f.instrument.symbol() == symbol && f.side == side;
    result.fills.iter().filter(own).collect()
}

#[test]
fn a_basket_buys_the_rest_of_a_cut_order_on_the_next_days() {
    const MUCH: i64 = 10_000_000;
    let day = |d| (d, [(100, 10_000), (100, MUCH)]);
    let events = pairs(&[day(0), day(1), day(4), day(5), day(6), day(7)]);
    let mut strategy = basket("every = 'quarter'\n[weights]\nAAA = '40%'\nBBB = '40%'");
    let result = run_replay(strategy.as_mut(), &events, &cfg()).unwrap();
    // 40% of 1,000,000 at 100 is 4,000 shares; AAA gives 1,000 a day.
    let bought: Vec<_> = of(&result, "AAA", Buy).iter().map(|f| f.fill_qty).collect();
    assert_eq!(bought, [qty(1_000); 4]);
    // Orders for 4,000, 3,000 and 2,000 got 1,000 each: 6,000 of 9,000, though all was bought.
    let unfilled = result.volume.unfilled_pct().unwrap();
    assert_eq!(unfilled.round_dp(2), dec!(66.67));
    assert_eq!(of(&result, "BBB", Buy).len(), 1);
    assert_eq!(held(&result, "BBB"), dec!(4000));
}

#[test]
fn a_basket_finishes_its_sells_and_spends_their_cash_as_it_comes() {
    const MUCH: i64 = 100_000_000;
    let after = |d| (d, [(200, 5_000), (100, MUCH)]);
    let events = pairs(&[
        (0, [(100, MUCH), (100, MUCH)]),
        (1, [(100, MUCH), (100, MUCH)]),
        after(4),
        after(5),
        after(6),
        after(7),
        after(8),
        after(11),
    ]);
    let mut strategy = basket("every = 'month'\n[weights]\nAAA = '50%'\nBBB = '45%'");
    let result = run_replay(strategy.as_mut(), &events, &cfg()).unwrap();
    // 5,000 AAA and 4,500 BBB in January. In February AAA is worth 1,000,000 of 1,500,000, so 1,250
    // are sold, 500 a day, and 2,250 BBB are bought with the money.
    let sold = of(&result, "AAA", Sell);
    let sizes: Vec<_> = sold.iter().map(|f| f.fill_qty).collect();
    assert_eq!(sizes, [qty(500), qty(500), qty(250)]);
    assert!(
        sold.iter()
            .all(|f| f.venue_order_id == sold[0].venue_order_id)
    );
    assert_eq!(result.trades, 1);
    let bought = of(&result, "BBB", Buy);
    assert!(bought.len() >= 3, "{bought:?}");
    let off = held(&result, "BBB") - dec!(6750);
    assert!(off.abs() <= dec!(10), "{off}");
    assert_eq!(result.rejected_orders, 0);
}

#[test]
fn a_new_rebalance_replaces_a_sell_that_is_not_finished() {
    const MUCH: i64 = 100_000_000;
    let after = |d| (d, [(200, 1_000), (100, MUCH)]);
    let mut rows = vec![
        (0, [(100, MUCH), (100, MUCH)]),
        (1, [(100, MUCH), (100, MUCH)]),
    ];
    // Two weeks of Mondays to Fridays.
    rows.extend([4, 5, 6, 7, 8, 11, 12, 13, 14, 15].map(after));
    let mut strategy = basket("every = 'week'\n[weights]\nAAA = '50%'\nBBB = '45%'");
    let result = run_replay(strategy.as_mut(), &pairs(&rows), &cfg()).unwrap();
    let sold = of(&result, "AAA", Sell);
    assert!(sold.iter().all(|f| f.fill_qty == qty(100)));
    // One on each day after the first Monday, and none twice on the second.
    assert_eq!(sold.len(), 9);
    let orders: BTreeSet<_> = sold.iter().map(|f| &f.venue_order_id).collect();
    assert_eq!((orders.len(), result.trades), (2, 2));
    assert_eq!(result.rejected_orders, 0);
}

#[test]
fn fills_at_the_close_keep_the_fixed_model() {
    let close = ReplayConfig {
        fill_timing: FillTiming::SameClose,
        ..cfg()
    };
    let orders = vec![(0, market("b", Buy, 5_000, Ioc))];
    let (result, _) = run(orders, &still(&[10, 10]), &close);
    assert_eq!(fills(&result)[0].2, dec!(5000));
    assert_eq!(result.fill_model, FillModel::Fixed);
}

/// 100, 101, 103, 102, 104, 105, 107, 106 and so on.
fn climbing(day: i64) -> i64 {
    100 + day + [0, 0, 1, -1][day as usize % 4]
}

#[test]
fn one_buy_that_the_volume_delays_or_spreads_is_no_timing() {
    let score = |result: &ReplayResult, events: &[MarketEvent]| {
        let a = assess(result, events, &cfg(), Err("none".into()), 0, 0, Vec::new());
        a.unwrap().timing_confidence
    };
    let run = |orders, volumes: [i64; 3]| {
        let volume = |day: i64| volumes.get(day as usize).copied().unwrap_or(1_000);
        let rows: Vec<_> = (0..24)
            .map(|day| (Decimal::from(climbing(day)), volume(day)))
            .collect();
        let events = days("AAPL", &rows);
        let (result, _) = run(orders, &events, &cfg());
        (result.fills.len(), score(&result, &events).is_some())
    };
    let first = |qty, tif| (0, market("b", Buy, qty, tif));
    let usual = [1_000; 3];
    assert_eq!(run(vec![first(250, Gtc)], usual), (3, false));
    // Nothing trades on the first day, or too little for one share.
    assert_eq!(run(vec![first(150, Gtc)], [1_000, 0, 1_000]), (2, false));
    assert_eq!(run(vec![first(150, Gtc)], [1_000, 5, 1_000]), (2, false));
    // A sale or another buy was decided later, whether or not the volume cuts it.
    for (later, fills) in [
        (market("s", Sell, 50, Ioc), 2),
        (market("c", Buy, 150, Gtc), 3),
    ] {
        let orders = vec![first(50, Ioc), (9, later)];
        assert_eq!(run(orders, usual), (fills, true));
    }

    // A basket orders the rest of its first buy again, and then never drifts far enough.
    let row = |day| (day, [(climbing(day), 10_000), (climbing(day), 10_000_000)]);
    let events = pairs(&(0..24).map(row).collect::<Vec<_>>());
    let mut strategy = basket("drift = '40%'\n[weights]\nAAA = '40%'\nBBB = '40%'");
    let result = run_replay(strategy.as_mut(), &events, &cfg()).unwrap();
    assert!(of(&result, "AAA", Buy).len() > 2);
    assert!(result.fills.iter().all(|f| f.side == Buy));
    assert_eq!(score(&result, &events), None);
}

#[test]
fn cross_validation_prices_the_first_orders_like_the_run_itself() {
    let toml = "name = 'x'\nkind = 'sma_cross'\norder_qty = '5000'\nfast = 2\nslow = 4";
    let spec: TomlStrategySpec = toml::from_str(toml).unwrap();
    // The market is three times as wild before the test as in it.
    let wave = |day: i64| {
        let swing = [0, 2, 4, 5, 3, 1, -2, -4, -3][day as usize % 9];
        Decimal::from(100 + swing * if day < 30 { 3 } else { 1 })
    };
    let rows: Vec<_> = (0..180).map(|day| (wave(day), 100_000)).collect();
    let events = days("AAPL", &rows);
    let (earlier, tested) = events.split_at(30);
    let report = run_cpcv(&spec, earlier, tested, &cfg()).unwrap();
    let headline = |before| {
        let mut ready = spec.build_warm(earlier, cfg().initial_cash).unwrap();
        let result = run_replay_after(ready.as_mut(), before, tested, &cfg()).unwrap();
        result.total_return_pct
    };
    assert_eq!(report.trials[0].total_return_pct, headline(earlier));
    assert_ne!(report.trials[0].total_return_pct, headline(&[]));
}

#[test]
fn a_buy_cut_to_the_cash_pays_for_its_size_and_its_charges() {
    let events = days(
        "AAPL",
        &[
            (dec!(100), 400_000),
            (dec!(102), 400_000),
            (dec!(102), 400_000),
        ],
    );
    for costs in [
        CostModel::none(),
        CostModel::in_delivery(),
        CostModel::crypto_bps(dec!(10)),
        CostModel::crypto_bps(dec!(-10)),
    ] {
        let mut cfg = cfg();
        cfg.cost_model = costs;
        cfg.risk_limits.max_position_weight_pct = dec!(1_000);
        let (result, _) = run(vec![(1, market("b", Buy, 20_000, Ioc))], &events, &cfg);
        let [fill] = &result.fills[..] else {
            panic!("{:?}", result.fills)
        };
        assert!(fill.fill_price.as_decimal() > dec!(102.2), "no size cost");
        let paid = fill.fill_price.as_decimal() * fill.fill_qty.as_decimal() + fill.fee.amount;
        // The quantity is worked out at the price of the whole order, which is a little higher.
        let left = dec!(1_000_000) - paid;
        assert!(left >= dec!(0) && left < dec!(2_000), "{left}");
    }
}

/// Minutes of a share in Mumbai at 100 that trades 100 in each, of which orders get 10. `days` has the
/// number of minutes on each day.
fn minutes(days: &[i64]) -> Vec<MarketEvent> {
    let bar = |day: i64, minute: i64| {
        let open_ts_ns = (JAN_30 + day) * DAY_NS + (4 * 60 + minute) * 60_000_000_000;
        MarketEvent::Bar(Bar {
            open_ts_ns,
            close_ts_ns: open_ts_ns + 59_999_999_999,
            ..flat("INFY.NS", JAN_30, dec!(100), 100)
        })
    };
    let days = (0..).zip(days);
    days.flat_map(|(day, count)| (0..*count).map(move |minute| bar(day, minute)))
        .collect()
}

#[test]
fn an_order_pays_its_flat_charges_once_a_day_however_many_bars_it_takes() {
    let infy: InstrumentId = "INFY.NS".parse().unwrap();
    let on_infy = |order: OrderIntent| match order {
        OrderIntent::Submit {
            client_order_id,
            side,
            qty,
            order_type,
            tif,
            ..
        } => OrderIntent::Submit {
            client_order_id,
            instrument: infy.clone(),
            side,
            qty,
            order_type,
            tif,
        },
        other => other,
    };
    let tested = |cash, days: &[i64], orders: Vec<(usize, OrderIntent)>| {
        let costs = ReplayConfig {
            initial_cash: Money::new(cash, Currency::INR),
            // Only the cash cuts an order here.
            risk_limits: RiskLimits {
                max_position_weight_pct: dec!(1000),
                ..cfg().risk_limits
            },
            cost_model: CostModel {
                slippage_bps: dec!(0),
                ..CostModel::groww(&infy, false).unwrap()
            },
            ..cfg()
        };
        let orders = orders.into_iter().map(|(at, o)| (at, on_infy(o)));
        run(orders.collect(), &minutes(days), &costs).0
    };
    let fees = |days: &[i64], orders| -> Vec<Decimal> {
        let result = tested(dec!(1_000_000), days, orders);
        result.fills.iter().map(|f| f.fee.amount).collect()
    };
    let buy = |qty| market("b", Buy, qty, Gtc);

    // 2,000 in one day: brokerage 5, STT 2, stamp duty 0.30, exchange 0.0614, SEBI 0.002, GST 0.911412.
    // The first 1,000 alone would be 7.087406.
    assert_eq!(fees(&[4], vec![(0, buy(20))]), [dec!(7.09), dec!(1.18)]);
    // On two days they are two orders at the exchange.
    assert_eq!(fees(&[2, 2], vec![(0, buy(20))]), [dec!(7.09), dec!(7.09)]);
    // Selling 2,000: 8.274812 less the stamp duty of 0.30, and 23.60 for the depository once.
    let sell = (3, market("s", Sell, 20, Gtc));
    let both = fees(&[7], vec![(0, buy(20)), sell]);
    assert_eq!(both[2..], [dec!(30.54), dec!(1.03)]);
    // Two orders pay twice.
    let twice = vec![(0, buy(10)), (1, market("c", Buy, 10, Gtc))];
    assert_eq!(fees(&[4], twice), [dec!(7.09), dec!(7.09)]);

    // After the first 10 for 1,007.09 there are 903 left. That pays 9 more with the 1.07 that they add to the
    // charges of the day. As an order of their own, 9 would cost 906.97.
    let cut = tested(dec!(1910.09), &[4], vec![(0, buy(20))]);
    let bought = |f: &stockwise_types::Fill| (f.fill_qty.as_decimal().normalize(), f.fee.amount);
    let bought: Vec<_> = cut.fills.iter().map(bought).collect();
    assert_eq!(bought, [(dec!(10), dec!(7.09)), (dec!(9), dec!(1.07))]);
}
