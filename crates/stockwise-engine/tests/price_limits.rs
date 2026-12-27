//! Indian shares that are locked at their daily price limit: who can trade on such a day, and who cannot. All
//! prices are made up.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use stockwise_bus::EventEnvelope;
use stockwise_engine::{
    CostModel, FillModel, FillTiming, ReasonKind, ReplayConfig, ReplayResult, Strategy,
    StrategyContext, TomlStrategySpec, run_replay,
};
use stockwise_types::{
    Bar, Currency, ExecutionEvent, InstrumentId, MarketEvent, Money, OrderIntent, OrderType, Price,
    Qty, RiskLimits, Side, TimeInForce,
};

use Side::{Buy, Sell};
use TimeInForce::{Day, Fok, Gtc, Ioc};

const HOUR_NS: i64 = 3_600 * 1_000_000_000;
/// Monday, 2 March 2026, counted from 1970-01-01.
const MONDAY: i64 = 20_514;
const SHARE: &str = "TINY.NS";

fn px(v: Decimal) -> Price {
    Price::try_new(v).unwrap()
}

/// The session from 09:15 to 15:30 in India on a day after [`MONDAY`], with the open, high, low and close.
fn bar(symbol: &str, day: i64, [open, high, low, close]: [Decimal; 4]) -> Bar {
    let open_ts_ns = (MONDAY + day) * 24 * HOUR_NS + HOUR_NS * 15 / 4;
    Bar {
        instrument: symbol.parse().unwrap(),
        open_ts_ns,
        close_ts_ns: open_ts_ns + HOUR_NS * 25 / 4 - 1,
        open: px(open),
        high: px(high),
        low: px(low),
        close: px(close),
        volume: dec!(100_000),
    }
}

/// Weekdays with one price each.
fn flat(symbol: &str, prices: &[Decimal]) -> Vec<Bar> {
    let weekdays = (0..).filter(|day| day % 7 < 5);
    let bars = weekdays.zip(prices);
    bars.map(|(day, price)| bar(symbol, day, [*price; 4]))
        .collect()
}

fn cfg() -> ReplayConfig {
    ReplayConfig {
        initial_cash: Money::new(dec!(1_000_000), Currency::INR),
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

/// Sends its orders at the given bars and writes down the answers.
#[derive(Default)]
struct Script {
    orders: Vec<(usize, OrderIntent)>,
    seen: usize,
    answers: Vec<String>,
}

impl Strategy for Script {
    fn name(&self) -> &str {
        "s"
    }

    fn on_event(
        &mut self,
        _: &EventEnvelope<MarketEvent>,
        _: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let now = self.seen;
        self.seen += 1;
        let due = self.orders.iter().filter(|(at, _)| *at == now);
        due.map(|(_, order)| order.clone()).collect()
    }

    fn on_execution(&mut self, env: &EventEnvelope<ExecutionEvent>, _: &StrategyContext<'_>) {
        if let ExecutionEvent::Cancelled { client_order_id } = &env.payload {
            self.answers.push(format!("{client_order_id} cancelled"));
        }
    }
}

type Fills = Vec<(usize, Side, Decimal)>;

/// The price without the little that the size of the order adds to it.
fn whole(price: Price) -> Decimal {
    price.as_decimal().round_dp(0)
}

/// The fills with the number of their bar, the ids of cancelled orders, and the whole result.
fn run_with(
    orders: &[(usize, OrderIntent)],
    bars: &[Bar],
    cfg: &ReplayConfig,
) -> (Fills, Vec<String>, ReplayResult) {
    let mut script = Script {
        orders: orders.to_vec(),
        ..Script::default()
    };
    let events: Vec<_> = bars.iter().cloned().map(MarketEvent::Bar).collect();
    let result = run_replay(&mut script, &events, cfg).unwrap();
    let on = |ts_ns| {
        let bar = |b: &Bar| (b.open_ts_ns..=b.close_ts_ns).contains(&ts_ns);
        bars.iter().position(bar).unwrap()
    };
    let fills = result
        .fills
        .iter()
        .map(|f| (on(f.ts_ns), f.side, whole(f.fill_price)))
        .collect();
    (fills, script.answers, result)
}

fn run(orders: &[(usize, OrderIntent)], bars: &[Bar]) -> (Fills, Vec<String>, ReplayResult) {
    run_with(orders, bars, &cfg())
}

fn order(id: &str, side: Side, order_type: OrderType, tif: TimeInForce) -> OrderIntent {
    OrderIntent::Submit {
        client_order_id: id.into(),
        instrument: SHARE.parse().unwrap(),
        side,
        qty: Qty::new(dec!(10)),
        order_type,
        tif,
    }
}

fn market(id: &str, side: Side, tif: TimeInForce) -> OrderIntent {
    order(id, side, OrderType::Market, tif)
}

#[test]
fn at_the_upper_limit_a_buy_does_not_fill_and_a_sale_does() {
    // Up 5% to the limit on the third day.
    let bars = flat(SHARE, &[dec!(100), dec!(100), dec!(105), dec!(104)]);
    let orders = [(0, market("b", Buy, Ioc)), (1, market("s", Sell, Ioc))];
    let (fills, _, result) = run(&orders, &bars);
    assert_eq!(fills, [(1, Buy, dec!(100)), (2, Sell, dec!(105))]);
    assert_eq!(result.volume.locked, []);

    // A buy ends, because a later price is a new decision.
    for tif in [Ioc, Fok, Day] {
        let (fills, answers, result) = run(&[(1, market("b", Buy, tif))], &bars);
        assert_eq!(fills, [], "{tif:?}");
        assert_eq!(answers, ["b cancelled"], "{tif:?}");
        let [locked] = &result.volume.locked[..] else {
            panic!("{tif:?}: {:?}", result.volume);
        };
        let what = (
            locked.client_order_id.as_str(),
            locked.side,
            locked.since_ns,
            locked.days,
        );
        assert_eq!(what, ("b", Buy, bars[2].open_ts_ns, 1));
        // It is named once, and not among the orders that wanted too much.
        assert!(result.volume.cut.is_empty());
    }
    // One that is good until cancelled goes on.
    let (fills, ..) = run(&[(1, market("b", Buy, Gtc))], &bars);
    assert_eq!(fills, [(3, Buy, dec!(104))]);
}

#[test]
fn at_the_lower_limit_a_buy_fills_and_a_sale_waits_as_long_as_it_lasts() {
    // Down 10% on three days in a row, over a weekend. The limit is counted down to a whole price step.
    let prices = [100., 100., 90., 81., 72.9, 75.];
    let prices: Vec<_> = prices
        .iter()
        .map(|p| Decimal::try_from(*p).unwrap())
        .collect();
    let bars = flat(SHARE, &prices);
    let (fills, ..) = run(&[(1, market("b", Buy, Ioc))], &bars);
    assert_eq!(fills, [(2, Buy, dec!(90))]);

    let orders = [(0, market("b", Buy, Ioc)), (1, market("s", Sell, Ioc))];
    let (fills, answers, result) = run(&orders, &bars);
    assert_eq!(fills, [(1, Buy, dec!(100)), (5, Sell, dec!(75))]);
    assert!(answers.is_empty());
    assert_eq!(result.volume.locked.len(), 1);
    assert_eq!(result.volume.locked[0].days, 3);
}

#[test]
fn a_stop_that_is_reached_at_the_lower_limit_sells_at_the_next_open() {
    let stop = OrderType::Stop {
        trigger: px(dec!(95)),
    };
    let mut bars = flat(SHARE, &[dec!(100), dec!(100), dec!(90), dec!(97), dec!(98)]);
    let orders = [(0, market("b", Buy, Ioc)), (1, order("s", Sell, stop, Gtc))];
    let (fills, ..) = run(&orders, &bars);
    // The price is above the trigger again, but the stop was reached.
    assert_eq!(fills, [(1, Buy, dec!(100)), (3, Sell, dec!(97))]);

    // One that is not reached goes on waiting, and is not named.
    bars[2] = bar(SHARE, 2, [dec!(98); 4]);
    let (fills, _, result) = run(&orders, &bars);
    assert_eq!(fills, [(1, Buy, dec!(100))]);
    assert_eq!(result.volume.locked, []);
    assert_eq!(result.open_orders.len(), 1);
}

#[test]
fn a_limit_order_below_the_locked_price_is_not_named() {
    let bars = flat(SHARE, &[dec!(100), dec!(100), dec!(105), dec!(99)]);
    let limit = |price| OrderType::Limit { price: px(price) };
    let low = order("low", Buy, limit(dec!(99)), Gtc);
    let (fills, _, result) = run(&[(1, low)], &bars);
    assert_eq!(fills, [(3, Buy, dec!(99))]);
    assert_eq!(result.volume.locked, []);
    let high = order("high", Buy, limit(dec!(110)), Gtc);
    let (fills, _, result) = run(&[(1, high)], &bars);
    assert_eq!(fills, [(3, Buy, dec!(99))]);
    assert_eq!(result.volume.locked.len(), 1);
}

#[test]
fn a_day_that_trades_at_another_price_is_not_locked() {
    let mut bars = flat(SHARE, &[dec!(100), dec!(100), dec!(105), dec!(104)]);
    let orders = [(1, market("b", Buy, Ioc))];
    assert_eq!(run(&orders, &bars).0, []);
    bars[2].low = px(dec!(104.95));
    assert_eq!(run(&orders, &bars).0, [(2, Buy, dec!(105))]);
}

#[test]
fn the_option_and_the_fixed_model_fill_as_before() {
    let bars = flat(SHARE, &[dec!(100), dec!(100), dec!(105), dec!(104)]);
    let orders = [(1, market("b", Buy, Ioc))];
    for fill_model in [
        FillModel::default().with_price_limits(false),
        FillModel::Fixed.with_price_limits(true),
    ] {
        let cfg = ReplayConfig {
            fill_model,
            ..cfg()
        };
        let (fills, _, result) = run_with(&orders, &bars, &cfg);
        assert_eq!(fills.len(), 1, "{fill_model:?}");
        assert_eq!(result.volume.locked, []);
    }
}

#[test]
fn shares_of_other_countries_indices_and_coins_do_not_change() {
    for symbol in ["AAPL", "TINY.L", "^NSEI", "BTC-USD"] {
        let bars = flat(symbol, &[dec!(100), dec!(100), dec!(105), dec!(104)]);
        let OrderIntent::Submit {
            client_order_id,
            side,
            qty,
            order_type,
            tif,
            ..
        } = market("b", Buy, Ioc)
        else {
            unreachable!()
        };
        let buy = OrderIntent::Submit {
            instrument: symbol.parse::<InstrumentId>().unwrap(),
            client_order_id,
            side,
            qty,
            order_type,
            tif,
        };
        let currency = symbol
            .parse::<InstrumentId>()
            .unwrap()
            .infer_currency(Currency::USD);
        let cfg = ReplayConfig {
            initial_cash: Money::new(dec!(1_000_000), currency),
            ..cfg()
        };
        let (fills, _, result) = run_with(&[(1, buy)], &bars, &cfg);
        assert_eq!(fills, [(2, Buy, dec!(105))], "{symbol}");
        assert_eq!(result.volume.locked, [], "{symbol}");
    }
}

#[test]
fn a_day_after_a_gap_fills_as_before_and_is_counted() {
    // Wednesday is missing.
    let mut bars = flat(SHARE, &[dec!(100), dec!(100), dec!(105), dec!(105)]);
    bars.remove(2);
    let (fills, _, result) = run(&[(1, market("b", Buy, Ioc))], &bars);
    assert_eq!(fills, [(2, Buy, dec!(105))]);
    assert_eq!(
        (result.volume.unsure_limits, &result.volume.locked[..]),
        (1, &[][..])
    );
}

#[test]
fn a_basket_buys_the_share_when_it_trades_again() {
    let mut bars = flat(
        SHARE,
        &[dec!(100), dec!(105), dec!(110.25), dec!(108), dec!(108)],
    );
    bars.extend(flat("OTHER.NS", &[dec!(50); 5]));
    bars.sort_by_key(|b| b.open_ts_ns);
    let spec: TomlStrategySpec = toml::from_str(
        "name = 'b'\nkind = 'rebalance'\nevery = 'month'\n[weights]\n'TINY.NS' = '40%'\n'OTHER.NS' = '40%'",
    )
    .unwrap();
    let events: Vec<_> = bars.iter().cloned().map(MarketEvent::Bar).collect();
    let result = run_replay(spec.build().unwrap().as_mut(), &events, &cfg()).unwrap();
    let first = |symbol: &str| {
        let id: InstrumentId = symbol.parse().unwrap();
        let own = result.fills.iter().find(|f| f.instrument == id).unwrap();
        whole(own.fill_price)
    };
    assert_eq!(first("OTHER.NS"), dec!(50));
    // Not at 105 or 110.25, where nobody sold. A large order pays a little more than the 108.
    let paid = first(SHARE);
    assert!(paid >= dec!(108) && paid < dec!(110), "{paid}");
    assert!(!result.volume.locked.is_empty());
}

/// A rule that buys when a day ends above its open, on the days of several shares.
fn rule(lines: &str, bars: &[Bar]) -> ReplayResult {
    let text =
        format!("name = 'r'\nkind = 'rules'\norder_qty = '10'\nentry = ['close > open']\n{lines}");
    let spec: TomlStrategySpec = toml::from_str(&text).unwrap();
    let mut ids: Vec<InstrumentId> = Vec::new();
    for bar in bars {
        if !ids.contains(&bar.instrument) {
            ids.push(bar.instrument.clone());
        }
    }
    let mut events: Vec<_> = bars.iter().cloned().map(MarketEvent::Bar).collect();
    events.sort_by_key(MarketEvent::ts_ns);
    let mut strategy = spec.with_symbols(&ids).build().unwrap();
    run_replay(strategy.as_mut(), &events, &cfg()).unwrap()
}

/// The day of each fill, with its side and symbol.
fn by_day(result: &ReplayResult) -> Vec<(i64, Side, &str)> {
    let day = |f: &stockwise_types::Fill| f.ts_ns / (24 * HOUR_NS) - MONDAY;
    let fills = result.fills.iter();
    fills
        .map(|f| (day(f), f.side, f.instrument.symbol()))
        .collect()
}

/// Weekdays that open and close at these prices.
fn moving(symbol: &str, prices: &[(Decimal, Decimal)]) -> Vec<Bar> {
    let weekdays = (0..).filter(|day| day % 7 < 5);
    let one = |(day, (open, close)): (i64, &(Decimal, Decimal))| {
        let (open, close) = (*open, *close);
        bar(symbol, day, [open, open.max(close), open.min(close), close])
    };
    weekdays.zip(prices).map(one).collect()
}

#[test]
fn a_stop_loss_and_a_target_wait_at_the_lower_limit_and_keep_their_reason() {
    // Bought on Tuesday at 100. On Thursday and Friday the share is locked at its lower limit, 10% down each
    // time, and on Monday it trades again.
    let days = |wednesday: Decimal, limits: [Decimal; 2]| {
        let [thursday, friday] = limits;
        let prices = [
            (dec!(99), dec!(100)),
            (dec!(100), dec!(100)),
            (dec!(100), wednesday),
            (thursday, thursday),
            (friday, friday),
            (dec!(85), dec!(85)),
            (dec!(85), dec!(85)),
        ];
        moving(SHARE, &prices)
    };
    let both =
        "exit = ['close < 1']\nstop_loss_pct = '5'\ntake_profit_pct = '4'\nwait_after_exit = 5";
    for (bars, kind) in [
        (
            days(dec!(94), [dec!(84.6), dec!(76.14)]),
            ReasonKind::StopLoss,
        ),
        // While the sale at the target waits, the price falls through the stop as well.
        (
            days(dec!(105), [dec!(94.5), dec!(85.05)]),
            ReasonKind::TakeProfit,
        ),
    ] {
        let result = rule(both, &bars);
        assert_eq!(by_day(&result), [(1, Buy, "TINY.NS"), (7, Sell, "TINY.NS")]);
        let [locked] = &result.volume.locked[..] else {
            panic!("{:?}", result.volume);
        };
        assert_eq!((locked.side, locked.days), (Sell, 2));
        let sale = &result.fills[1].client_order_id;
        assert_eq!(*sale, locked.client_order_id);
        assert_eq!(result.reasons[sale].kind, kind);
    }
}

#[test]
fn a_share_that_cannot_be_sold_keeps_its_place() {
    // It is bought on Tuesday, asks to be sold on Wednesday and is locked on Thursday and Friday.
    let mut bars = moving(
        SHARE,
        &[
            (dec!(99), dec!(100)),
            (dec!(100), dec!(100)),
            (dec!(100), dec!(94)),
            (dec!(84.6), dec!(84.6)),
            (dec!(76.14), dec!(76.14)),
            (dec!(80), dec!(80)),
            (dec!(80), dec!(80)),
            (dec!(80), dec!(80)),
        ],
    );
    // The other one gives a signal every day from Wednesday on.
    let still = (dec!(50), dec!(50));
    let rises = (dec!(50), dec!(50.5));
    let other = [still, still, rises, rises, rises, rises, rises, rises];
    bars.extend(moving("OTHER.NS", &other));
    let one = "exit = ['close < 1']\nstop_loss_pct = '5'\nmax_positions = 1";
    // The sale fills on Monday, and its place is free from the end of that day on.
    let result = rule(one, &bars);
    assert_eq!(
        by_day(&result),
        [
            (1, Buy, "TINY.NS"),
            (7, Sell, "TINY.NS"),
            (8, Buy, "OTHER.NS")
        ]
    );
}

#[test]
fn a_buy_that_ends_at_the_upper_limit_gives_its_place_back() {
    // Both rise on Monday, and the first of the list gets the only place. It is locked on Tuesday.
    let mut bars = moving(
        SHARE,
        &[
            (dec!(99), dec!(100)),
            (dec!(105), dec!(105)),
            (dec!(105), dec!(105)),
            (dec!(105), dec!(105)),
        ],
    );
    bars.extend(moving("OTHER.NS", &[(dec!(50), dec!(50.5)); 4]));
    let result = rule("exit = ['close < 1']\nmax_positions = 1", &bars);
    assert_eq!(by_day(&result), [(2, Buy, "OTHER.NS")]);
    assert_eq!(result.volume.locked.len(), 1);
    assert_eq!(result.volume.locked[0].side, Buy);
}
