//! What a backtest must never get wrong: the arithmetic, knowing the future, and spending money that
//! is not there.

use rust_decimal::Decimal;
use serde_json::Value;
use std::path::Path;
use stockwise_bus::EventEnvelope;
use stockwise_engine::{
    CostModel, DividendSet, FillTiming, OrderTerms, PaperBackplane, PaperBroker, PortfolioLedger,
    ReplayConfig, ReplayResult, SimBroker, SizeRule, SizedStrategy, Strategy, StrategyContext,
    TomlStrategySpec, Weights,
    benchmark::{assess, timing_confidence},
    cold_symbols, period_count, resolve_strategy_spec, run_cpcv, run_replay, run_walk_forward,
    session::Broker,
    split_warmup,
};
use stockwise_types::{
    Bar, Currency, Dividend, ExecutionEvent, Fill, InstrumentId, MarketEvent, Money, OrderIntent,
    OrderType, Price, Qty, RiskLimits, SessionState, Side, Tick, TimeInForce,
};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
const HOUR_NS: i64 = 3_600 * 1_000_000_000;

/// The made-up prices of `data/hand_prices.csv` as daily bars of `symbol`, from day `skip` on.
fn prices(symbol: &str, skip: usize) -> Vec<MarketEvent> {
    let instrument: InstrumentId = symbol.parse().unwrap();
    let rows = include_str!("data/hand_prices.csv").lines().skip(1 + skip);
    rows.enumerate()
        .map(|(day, row)| {
            let cells: Vec<Decimal> = row.split(',').map(|c| c.parse().unwrap()).collect();
            let price = |i: usize| Price::try_new(cells[i]).unwrap();
            let open_ts_ns = day as i64 * DAY_NS + 4 * HOUR_NS;
            MarketEvent::Bar(Bar {
                instrument: instrument.clone(),
                open_ts_ns,
                close_ts_ns: open_ts_ns + 6 * HOUR_NS,
                open: price(1),
                high: price(2),
                low: price(3),
                close: price(4),
                volume: cells[5],
            })
        })
        .collect()
}

fn config(cost_model: CostModel) -> ReplayConfig {
    ReplayConfig {
        initial_cash: Money::new(Decimal::from(100_000), Currency::INR),
        cost_model,
        risk_limits: RiskLimits {
            max_order_notional: Decimal::from(1_000_000),
            max_position_weight_pct: Decimal::from(100),
            max_daily_loss: Decimal::from(1_000_000),
            kill_switch_armed: false,
        },
        allow_short: false,
        fill_timing: FillTiming::NextOpen,
        fill_model: stockwise_engine::FillModel::Fixed,
        dividends: Default::default(),
    }
}

fn replay(spec: &TomlStrategySpec, events: &[MarketEvent]) -> ReplayResult {
    let cfg = config(CostModel::in_delivery());
    let mut strategy = spec.clone().for_backtest().build().unwrap();
    run_replay(strategy.as_mut(), events, &spec.config(&cfg).unwrap()).unwrap()
}

fn built_in(name: &str) -> TomlStrategySpec {
    let spec = resolve_strategy_spec(name, Qty::new(Decimal::ONE)).unwrap();
    spec.with_size("20%").unwrap()
}

/// `scripts/check_backtest.py` worked the expected numbers out without this engine.
#[test]
fn matches_the_hand_calculation() {
    let expected: Value = serde_json::from_str(include_str!("data/hand_expected.json")).unwrap();
    let decimal = |v: &Value| v.as_str().unwrap().parse::<Decimal>().unwrap();
    let result = replay(&built_in("sma-cross"), &prices("NSE:HAND", 0));

    let want: Vec<_> = expected["fills"].as_array().unwrap().iter().collect();
    assert!(want.len() >= 10, "too few trades to prove anything");
    assert_eq!(result.fills.len(), want.len());
    for (fill, want) in result.fills.iter().zip(want) {
        assert_eq!(fill.ts_ns.div_euclid(DAY_NS), want["day"].as_i64().unwrap());
        assert_eq!(fill.side == Side::Buy, want["side"] == "buy");
        assert_eq!(fill.fill_qty.as_decimal(), decimal(&want["qty"]));
        assert_eq!(fill.fill_price.as_decimal(), decimal(&want["price"]));
        assert_eq!(fill.fee.amount, decimal(&want["fee"]));
    }
    assert_eq!(result.total_fees, decimal(&expected["total_fees"]));
    assert_eq!(result.final_equity, decimal(&expected["final_equity"]));
    let close = |got: f64, want: &Value| (got - want.as_f64().unwrap()).abs() < 1e-9;
    assert!(close(
        result.max_drawdown_pct,
        &expected["max_drawdown_pct"]
    ));
    assert!(close(result.sharpe.unwrap(), &expected["sharpe"]));
}

#[test]
fn later_prices_never_change_earlier_trades() {
    const CUT: usize = 200;
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/strategies");
    let mut specs: Vec<TomlStrategySpec> = ["sma-cross", "rsi-reversion", "breakout"]
        .map(built_in)
        .into();
    for entry in std::fs::read_dir(examples).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "toml") {
            let spec = resolve_strategy_spec(path.to_str().unwrap(), Qty::new(Decimal::ONE));
            let mut spec = spec.unwrap();
            // Some choose the best ten of a longer list than this one.
            spec.top = spec.top.map(|top| top.min(4));
            // A table of weights names other symbols than those below.
            if !matches!(spec.weights, Some(Weights::Table(_))) {
                // Nobody paid a dividend here, so a rule on dividends trades nothing.
                specs.push(spec.with_figures(stockwise_engine::Figures::default()));
            }
        }
    }
    assert!(specs.len() > 3, "no example strategies found");

    // Different stretches of the same prices, so that the shares do not move together.
    let symbols = ["A", "B", "C", "D", "E", "F"].map(|s| format!("NSE:{s}"));
    let ids: Vec<InstrumentId> = symbols.iter().map(|s| s.parse().unwrap()).collect();
    let mut events: Vec<MarketEvent> = symbols
        .iter()
        .enumerate()
        .flat_map(|(i, symbol)| prices(symbol, i * 7).into_iter().take(260))
        .collect();
    events.sort_by_key(|e| (e.ts_ns(), e.instrument().to_string()));
    let past = &events[..CUT * symbols.len()];
    let end_ns = past.last().unwrap().ts_ns();
    // The index that rules look at began 220 days sooner, and still trades when the shares close. Its
    // 300 days come twice.
    let index: Vec<Bar> = [-220, 80]
        .into_iter()
        .flat_map(|day| {
            let later = day * DAY_NS + 3 * HOUR_NS;
            prices("^NSEI", 0)
                .into_iter()
                .map(move |event| match event {
                    MarketEvent::Bar(bar) => Bar {
                        open_ts_ns: bar.open_ts_ns + later,
                        close_ts_ns: bar.close_ts_ns + later,
                        ..bar
                    },
                    _ => unreachable!(),
                })
        })
        .collect();
    let index_past: Vec<Bar> = index
        .iter()
        .filter(|b| b.close_ts_ns <= end_ns)
        .cloned()
        .collect();

    // Indian shares cannot be sold short, so a strategy that does so gets the same prices under other names.
    let elsewhere: Vec<MarketEvent> = events
        .iter()
        .map(|event| match event {
            MarketEvent::Bar(bar) => MarketEvent::Bar(Bar {
                instrument: format!("{}.DE", bar.instrument.symbol()).parse().unwrap(),
                ..bar.clone()
            }),
            _ => unreachable!(),
        })
        .collect();

    let (mut traded, mut sold_short) = (0, 0);
    for spec in specs {
        let spec = spec.with_symbols(&ids);
        let events = if spec.short_terms().unwrap().is_some() {
            sold_short += 1;
            &elsewhere
        } else {
            &events
        };
        let past = &events[..CUT * symbols.len()];
        let short = replay(&spec.clone().with_references(index_past.clone()), past).fills;
        let mut long = replay(&spec.clone().with_references(index.clone()), events).fills;
        if spec.name == "market_filter" {
            assert!(!short.is_empty(), "the filter let nothing through");
        }
        long.retain(|f| f.ts_ns <= end_ns);
        traded += usize::from(!short.is_empty());
        assert_eq!(short, long, "{} used later prices", spec.name);
    }
    assert!(sold_short > 0, "no example sells short");
    assert!(
        traded >= 5,
        "only {traded} strategies traded before the cut"
    );
}

/// One bar per `(open, close)`, all on consecutive days.
fn bars(symbol: &str, days: &[(i64, i64)]) -> Vec<MarketEvent> {
    let price = |p: i64| Price::try_new(Decimal::from(p)).unwrap();
    days.iter()
        .enumerate()
        .map(|(day, &(open, close))| {
            MarketEvent::Bar(Bar {
                instrument: symbol.parse().unwrap(),
                open_ts_ns: day as i64 * DAY_NS,
                close_ts_ns: day as i64 * DAY_NS + 6 * HOUR_NS,
                open: price(open),
                high: price(open.max(close)),
                low: price(open.min(close)),
                close: price(close),
                volume: Decimal::ONE_THOUSAND,
            })
        })
        .collect()
}

fn in_order(mut events: Vec<MarketEvent>) -> Vec<MarketEvent> {
    events.sort_by_key(|e| (e.ts_ns(), e.instrument().to_string()));
    events
}

/// Sends fixed market orders: `(day, symbol, side, quantity, time in force)`.
struct Script(Vec<(i64, &'static str, Side, i64, TimeInForce)>);

impl Strategy for Script {
    fn name(&self) -> &str {
        "script"
    }

    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        _: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let day = env.payload.ts_ns().div_euclid(DAY_NS);
        let instrument = env.payload.instrument();
        let due = |o: &&(i64, &str, Side, i64, TimeInForce)| {
            o.0 == day && o.1.parse::<InstrumentId>().unwrap() == *instrument
        };
        let orders = self.0.iter().filter(due);
        orders
            .map(|&(day, symbol, side, qty, tif)| OrderIntent::Submit {
                client_order_id: format!("{symbol}-{day}-{side:?}"),
                instrument: instrument.clone(),
                side,
                qty: Qty::new(Decimal::from(qty)),
                order_type: OrderType::Market,
                tif,
            })
            .collect()
    }
}

fn cash(result: &ReplayResult) -> Decimal {
    result
        .fills
        .iter()
        .fold(result.initial_cash.amount, |c, f| {
            c - f.side.sign() * f.fill_qty.as_decimal() * f.fill_price.as_decimal() - f.fee.amount
        })
}

const NO_CASH: &str = "not enough cash";

#[test]
fn ten_buys_cannot_spend_the_cash_twice() {
    let names = ["A", "B", "C", "D", "E", "F", "G", "H", "I", "J"].map(|s| format!("NSE:{s}"));
    let days = [(100, 100), (100, 100), (110, 110)];
    let events = in_order(names.iter().flat_map(|s| bars(s, &days)).collect());
    let orders = names.map(|s| (0, &*s.leak(), Side::Buy, 200, TimeInForce::Ioc));
    let r = run_replay(
        &mut Script(orders.into()),
        &events,
        &config(CostModel::none()),
    )
    .unwrap();
    assert_eq!(r.fills.len(), 5);
    assert_eq!(r.reject_reasons[NO_CASH], 5);
    assert_eq!(cash(&r), Decimal::ZERO);
    assert!((r.total_return_pct - 10.0).abs() < 1e-9);
}

#[test]
fn a_gap_up_buys_only_what_the_cash_pays_for() {
    let events = bars("NSE:A", &[(100, 100), (130, 130)]);
    let buy = Script(vec![(0, "NSE:A", Side::Buy, 1, TimeInForce::Ioc)]);
    let mut sized = SizedStrategy::new(Box::new(buy), SizeRule::Equity(Decimal::ONE_HUNDRED));
    let r = run_replay(&mut sized, &events, &config(CostModel::none())).unwrap();
    assert_eq!(r.fills[0].fill_qty.as_decimal(), Decimal::from(769));
    assert_eq!(cash(&r), Decimal::from(30));
    assert_eq!(r.reject_reasons[NO_CASH], 1);
}

#[test]
fn charges_must_be_affordable_too() {
    let events = bars("NSE:A", &[(100, 100), (100, 100)]);
    let mut buy = Script(vec![(0, "NSE:A", Side::Buy, 1000, TimeInForce::Ioc)]);
    let r = run_replay(&mut buy, &events, &config(CostModel::in_delivery())).unwrap();
    assert!(r.fills[0].fill_qty.as_decimal() < Decimal::ONE_THOUSAND);
    assert!(cash(&r) >= Decimal::ZERO && cash(&r) < Decimal::from(101));
}

/// Bars of one day arrive by name, so a sale may not pay for a buy at the same open.
#[test]
fn same_open_sales_do_not_pay_for_buys_whatever_the_names() {
    for (sold, bought) in [("NSE:A", "NSE:Z"), ("NSE:Z", "NSE:A")] {
        let days = [(100, 100); 4];
        let events = in_order([bars(sold, &days), bars(bought, &days)].concat());
        let mut swap = Script(vec![
            (0, sold, Side::Buy, 1000, TimeInForce::Ioc),
            (1, sold, Side::Sell, 1000, TimeInForce::Ioc),
            (1, bought, Side::Buy, 1000, TimeInForce::Ioc),
            (2, bought, Side::Buy, 1000, TimeInForce::Ioc),
        ]);
        let r = run_replay(&mut swap, &events, &config(CostModel::none())).unwrap();
        assert_eq!(r.reject_reasons[NO_CASH], 1, "{sold} -> {bought}");
        let days: Vec<_> = r.fills.iter().map(|f| f.ts_ns / DAY_NS).collect();
        assert_eq!(days, [1, 2, 3], "{sold} -> {bought}");
    }
}

#[test]
fn a_fill_or_kill_buy_is_all_or_nothing() {
    let events = bars("NSE:A", &[(100, 100), (130, 130)]);
    let mut buy = Script(vec![(0, "NSE:A", Side::Buy, 950, TimeInForce::Fok)]);
    let r = run_replay(&mut buy, &events, &config(CostModel::none())).unwrap();
    assert!(r.fills.is_empty());
    assert_eq!(r.reject_reasons[NO_CASH], 1);
}

#[test]
fn a_buy_that_closes_a_short_is_never_blocked() {
    let events = bars("NSE:A", &[(100, 100), (100, 100), (400, 400)]);
    let mut cfg = config(CostModel::none());
    cfg.allow_short = true;
    cfg.risk_limits.max_position_weight_pct = Decimal::ONE_THOUSAND;
    // The loss is larger than the account, so closing needs money that is not there.
    let mut short = Script(vec![
        (0, "NSE:A", Side::Sell, 900, TimeInForce::Ioc),
        (1, "NSE:A", Side::Buy, 900, TimeInForce::Ioc),
    ]);
    let r = run_replay(&mut short, &events, &cfg).unwrap();
    assert_eq!(r.fills.len(), 2);
    assert!(cash(&r) < Decimal::ZERO);
}

/// On paper a person typed the order, so it is refused whole and not cut to size.
#[test]
fn paper_buys_need_cash_in_the_currency_of_the_share() {
    let mut account = PaperBackplane::open_in_memory().unwrap();
    let dollars = Money::new(Decimal::from(100_000), Currency::USD);
    account.deposit(dollars).unwrap();
    let mut limits = config(CostModel::none()).risk_limits;
    limits.max_position_weight_pct = Decimal::ONE_THOUSAND;
    let mut paper = PaperBroker::new(&mut account, limits, Currency::USD);
    for (symbol, qty, filled) in [
        ("NASDAQ:AAPL", 1_001, false),
        ("NASDAQ:AAPL", 500, true),
        ("NSE:TCS", 1, false),
    ] {
        let instrument: InstrumentId = symbol.parse().unwrap();
        let quote = MarketEvent::Tick(Tick {
            instrument: instrument.clone(),
            ts_ns: DAY_NS,
            last: Price::try_new(Decimal::ONE_HUNDRED).unwrap(),
            size: Qty::new(Decimal::ZERO),
            bid: None,
            ask: None,
            session: SessionState::Regular,
        });
        Broker::on_market(&mut paper, &quote, DAY_NS).unwrap();
        let order = OrderIntent::Submit {
            client_order_id: format!("{symbol}-{qty}"),
            instrument,
            side: Side::Buy,
            qty: Qty::new(Decimal::from(qty)),
            order_type: OrderType::Market,
            tif: TimeInForce::Day,
        };
        match Broker::submit(&mut paper, &order, DAY_NS).unwrap().last() {
            Some(ExecutionEvent::Filled(_)) => assert!(filled, "{symbol} x {qty}"),
            Some(ExecutionEvent::Rejected { reason, .. }) => {
                assert!(!filled && reason == NO_CASH, "{symbol} x {qty}: {reason}");
            }
            other => panic!("{symbol} x {qty}: {other:?}"),
        }
    }
}

fn above_average(days: usize) -> TomlStrategySpec {
    let toml = format!(
        "name = \"above\"\nkind = \"rules\"\nsize = \"20%\"\nentry = [\"close > sma({days})\"]\n\
         exit = [\"close < sma({days})\"]\n"
    );
    toml::from_str(&toml).unwrap()
}

/// Prices that rise by one a day, so every close is above its average.
fn rising(symbol: &str, days: i64) -> Vec<MarketEvent> {
    bars(
        symbol,
        &(0..days).map(|d| (1000 + d, 1000 + d)).collect::<Vec<_>>(),
    )
}

#[test]
fn indicators_are_ready_on_the_first_day_asked_for() {
    let spec = above_average(200);
    let cfg = config(CostModel::none());
    let (earlier, tested) = split_warmup(rising("NSE:A", 260), Some(230 * DAY_NS), 200);
    assert_eq!((earlier.len(), tested.len()), (230, 30));
    let mut ready = spec.build_warm(&earlier, cfg.initial_cash).unwrap();
    let warm = run_replay(ready.as_mut(), &tested, &cfg).unwrap();
    assert_eq!(warm.fills[0].ts_ns, 231 * DAY_NS);
    assert_eq!(warm.equity_curve[0].1, cfg.initial_cash.amount);
    let cold = run_replay(spec.build().unwrap().as_mut(), &tested, &cfg).unwrap();
    assert!(cold.fills.is_empty());
}

#[test]
fn without_a_start_the_first_bars_warm_up() {
    let (earlier, tested) = split_warmup(rising("NSE:A", 100), None, 30);
    assert_eq!((earlier.len(), tested.len()), (30, 70));
    // Too little history: test what there is instead of nothing.
    let (earlier, tested) = split_warmup(rising("NSE:A", 100), None, 98);
    assert_eq!((earlier.len(), tested.len()), (0, 100));
}

#[test]
fn a_basket_still_buys_on_its_first_day() {
    let toml =
        "name = \"b\"\nkind = \"rebalance\"\nevery = \"year\"\nhold_if = [\"close > sma(20)\"]\n";
    let ids = ["NSE:A", "NSE:B"];
    let spec: TomlStrategySpec = toml::from_str(toml).unwrap();
    let spec = spec.with_symbols(&ids.map(|s| s.parse().unwrap()));
    let cfg = config(CostModel::none());
    let events = in_order(ids.iter().flat_map(|s| rising(s, 60)).collect());
    let (earlier, tested) = split_warmup(events, Some(40 * DAY_NS), 20);
    let mut basket = spec.build_warm(&earlier, cfg.initial_cash).unwrap();
    let r = run_replay(basket.as_mut(), &tested, &cfg).unwrap();
    assert_eq!(r.fills.len(), 2);
    assert!(r.fills.iter().all(|f| f.ts_ns <= 42 * DAY_NS));
}

#[test]
fn every_walk_forward_fold_starts_ready_and_on_a_new_day() {
    let spec = above_average(50);
    let cfg = config(CostModel::none());
    let events = in_order(
        ["NSE:A", "NSE:B", "NSE:C"]
            .iter()
            .flat_map(|s| rising(s, 200))
            .collect(),
    );
    let (earlier, tested) = split_warmup(events.clone(), None, 50);
    assert_eq!(period_count(&tested), 150);
    let make = |before: &[MarketEvent]| spec.build_warm(before, cfg.initial_cash);
    let report = run_walk_forward(&events, earlier.len(), 70, 25, 25, &cfg, make).unwrap();
    assert_eq!(report.folds.len(), 3);
    for fold in &report.folds {
        assert_ne!(
            tested[fold.train.end - 1].ts_ns(),
            tested[fold.test.start].ts_ns()
        );
        assert_eq!(fold.test.len(), 25 * 3);
        assert_eq!(fold.out_of_sample.fills.len(), 3);
        assert_eq!(fold.in_sample.fills.len(), 3);
    }
}

#[test]
fn opposite_moves_on_one_day_are_no_drawdown() {
    let events = in_order(
        [
            bars("NSE:A", &[(100, 100), (100, 100), (100, 50)]),
            bars("NSE:B", &[(100, 100), (100, 100), (100, 150)]),
        ]
        .concat(),
    );
    let mut both = Script(vec![
        (0, "NSE:A", Side::Buy, 200, TimeInForce::Ioc),
        (0, "NSE:B", Side::Buy, 200, TimeInForce::Ioc),
    ]);
    let cfg = config(CostModel::none());
    let r = run_replay(&mut both, &events, &cfg).unwrap();
    assert_eq!(r.fills.len(), 2);
    assert_eq!(r.equity_curve.len(), 3);
    assert_eq!(r.max_drawdown_pct, 0.0);
    let held = assess(&r, &events, &cfg, Err("none".into()), 0, 0, Vec::new())
        .unwrap()
        .buy_and_hold;
    assert_eq!(held.equity_curve.len(), 3);
    assert_eq!(held.max_drawdown_pct, 0.0);
}

/// Daily closes with no pattern at all, rising 15% a year on average.
fn random_prices(seed: u64) -> Vec<MarketEvent> {
    random_prices_rising(seed, 0.0006)
}

/// 2,750 days, about eleven years, that move 1.5% a day and rise by `daily` a day on average.
fn random_prices_rising(seed: u64, daily: f64) -> Vec<MarketEvent> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut uniform = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 11) as f64 / (1_u64 << 53) as f64
    };
    let mut close = 1_000_000.0_f64;
    let days: Vec<(i64, i64)> = (0..2_750)
        .map(|_| {
            let normal = (0..12).map(|_| uniform()).sum::<f64>() - 6.0;
            let open = close;
            close *= (daily - 0.015 * 0.015 / 2.0 + 0.015 * normal).exp();
            (open as i64, close as i64)
        })
        .collect();
    bars("NSE:RANDOM", &days)
}

#[test]
fn random_prices_rarely_look_like_skill() {
    let mut cfg = config(CostModel::us_zero());
    cfg.initial_cash = Money::new(Decimal::from(1_000_000_000), Currency::INR);
    cfg.risk_limits.max_order_notional = Decimal::from(1_000_000_000);
    let spec = built_in("sma-cross");
    let (mut by_psr, mut by_timing) = (0, 0);
    for seed in 1..=200 {
        let events = random_prices(seed);
        let r = run_replay(spec.clone().build().unwrap().as_mut(), &events, &cfg).unwrap();
        let a = assess(&r, &events, &cfg, Err("none".into()), 0, 0, Vec::new()).unwrap();
        by_psr += usize::from(r.psr.unwrap() >= 0.95);
        by_timing += usize::from(a.timing_confidence.unwrap() >= 0.95);
    }
    assert!(by_timing <= 20, "{by_timing} of 200 looked skilled");
    assert!(by_psr > 2 * by_timing, "PSR {by_psr}, timing {by_timing}");
}

#[test]
fn a_planted_edge_is_found() {
    // Moves of many sizes without a trend. The strategy holds on the good days only.
    let held: Vec<f64> = (0..500)
        .map(|d| 0.02 * f64::from(d * d % 97 - 48) / 48.0)
        .collect();
    let own: Vec<f64> = held.iter().map(|r| r.max(0.0)).collect();
    assert!(timing_confidence(&own, &held).unwrap() > 0.99);
}

#[test]
fn no_trades_and_plain_holding_give_no_figure() {
    let held = [0.01, -0.02, 0.03, 0.01];
    assert_eq!(timing_confidence(&[0.0; 4], &held), None);
    assert_eq!(timing_confidence(&held, &held), None);
    assert_eq!(timing_confidence(&held.map(|r| r * 0.17), &held), None);
}

/// Holding a few shares next to a lot of cash is not timing, however fast the market rises.
#[test]
fn a_strategy_that_only_holds_gets_no_timing_score() {
    let mut cfg = config(CostModel::us_zero());
    cfg.initial_cash = Money::new(Decimal::from(5_900_000), Currency::INR);
    cfg.risk_limits.max_order_notional = Decimal::from(10_000_000);
    let steady = (0..10).map(|_| rising("NSE:RANDOM", 500)).take(1);
    for events in steady.chain((1..=20).map(random_prices)) {
        let mut one_share = Script(vec![(0, "NSE:RANDOM", Side::Buy, 1, TimeInForce::Ioc)]);
        let r = run_replay(&mut one_share, &events, &cfg).unwrap();
        assert_eq!(r.fills.len(), 1);
        let a = assess(&r, &events, &cfg, Err("none".into()), 0, 0, Vec::new()).unwrap();
        assert_eq!(a.timing_confidence, None);
    }
}

#[test]
fn a_share_with_too_little_history_is_named() {
    let events = in_order([rising("NSE:A", 100), rising("NSE:B", 100).split_off(60)].concat());
    let (earlier, tested) = split_warmup(events, Some(80 * DAY_NS), 50);
    let cold = cold_symbols(&earlier, &tested, 50);
    assert_eq!(cold, [("NSE:B".parse().unwrap(), 20)]);
}

#[test]
fn warnings_about_the_days_before_the_test_are_dropped() {
    let toml = "name = \"r\"\nkind = \"rules\"\nrisk_per_trade = \"1%\"\natr_stop_mult = 3.0\n\
                entry = [\"close > sma(5)\"]\nexit = [\"close < sma(5)\"]\n";
    let spec: TomlStrategySpec = toml::from_str(toml).unwrap();
    let cash = config(CostModel::none()).initial_cash;
    let events = rising("NSE:A", 40);
    let ready = spec.build_warm(&events, cash).unwrap();
    assert!(ready.warnings().is_empty(), "{:?}", ready.warnings());
    // The same days give a warning when they are the test.
    let mut cold = spec.build().unwrap();
    run_replay(cold.as_mut(), &events, &config(CostModel::none())).unwrap();
    assert!(!cold.warnings().is_empty());
}

/// Dividends of the day are booked share by share too, so they wait like sales do.
#[test]
fn same_day_dividends_do_not_pay_for_buys_whatever_the_names() {
    for (payer, bought) in [("NSE:A", "NSE:Z"), ("NSE:Z", "NSE:A")] {
        let days = [(100, 100); 4];
        let events = in_order([bars(payer, &days), bars(bought, &days)].concat());
        let mut cfg = config(CostModel::none());
        cfg.dividends = DividendSet::new(true);
        let paid = Dividend {
            instrument: payer.parse().unwrap(),
            ex_ns: 2 * DAY_NS,
            amount: Decimal::ONE,
        };
        cfg.dividends
            .add(&paid.instrument.clone(), vec![paid], true);
        let mut buys = Script(vec![
            (0, payer, Side::Buy, 1000, TimeInForce::Ioc),
            (1, bought, Side::Buy, 5, TimeInForce::Ioc),
            (2, bought, Side::Buy, 5, TimeInForce::Ioc),
        ]);
        let r = run_replay(&mut buys, &events, &cfg).unwrap();
        assert_eq!(r.dividend_payments.len(), 1);
        assert_eq!(r.reject_reasons[NO_CASH], 1, "{payer} pays for {bought}");
        let days: Vec<_> = r.fills.iter().map(|f| f.ts_ns / DAY_NS).collect();
        assert_eq!(days, [1, 3], "{payer} pays for {bought}");
    }
}

/// An account that holds `shares` and has `cash` dollars, before any price has arrived.
fn holding(shares: &[(&str, i64)], cash: i64) -> SimBroker {
    let mut ledger = PortfolioLedger::new();
    for (i, (symbol, qty)) in shares.iter().enumerate() {
        let fill = Fill {
            client_order_id: format!("before-{i}"),
            venue_order_id: format!("before-{i}"),
            instrument: symbol.parse().unwrap(),
            side: if *qty > 0 { Side::Buy } else { Side::Sell },
            fill_price: Price::try_new(Decimal::ONE_HUNDRED).unwrap(),
            fill_qty: Qty::new(Decimal::from(qty.abs())),
            fee: Money::new(Decimal::ZERO, Currency::USD),
            ts_ns: i as i64,
        };
        ledger
            .apply_fill(&fill, Currency::USD, Decimal::ONE)
            .unwrap();
    }
    ledger.set_cash(Money::new(Decimal::from(cash), Currency::USD));
    let terms = OrderTerms::PerInstrument {
        fallback: Currency::USD,
    };
    let mut limits = config(CostModel::none()).risk_limits;
    limits.max_position_weight_pct = Decimal::ONE_THOUSAND;
    SimBroker::new(ledger, limits, terms, FillTiming::NextOpen, false).unwrap()
}

/// Shows a price of 100 for `symbol` and sends an order for it. Says whether it filled, or why not.
fn trade(
    broker: &mut SimBroker,
    step: i64,
    symbol: &str,
    side: Side,
    qty: i64,
) -> Result<(), String> {
    let instrument: InstrumentId = symbol.parse().unwrap();
    let now_ns = DAY_NS + step * HOUR_NS;
    let quote = MarketEvent::Tick(Tick {
        instrument: instrument.clone(),
        ts_ns: now_ns,
        last: Price::try_new(Decimal::ONE_HUNDRED).unwrap(),
        size: Qty::new(Decimal::ZERO),
        bid: None,
        ask: None,
        session: SessionState::Regular,
    });
    broker.on_market(&quote, now_ns);
    let order = OrderIntent::Submit {
        client_order_id: format!("o{step}"),
        instrument,
        side,
        qty: Qty::new(Decimal::from(qty)),
        order_type: OrderType::Market,
        tif: TimeInForce::Day,
    };
    match broker
        .submit(&order, now_ns)
        .map_err(|e| e.to_string())?
        .pop()
    {
        Some(ExecutionEvent::Filled(_)) => Ok(()),
        Some(ExecutionEvent::Rejected { reason, .. }) => Err(reason),
        other => Err(format!("{other:?}")),
    }
}

#[test]
fn neither_missing_cash_nor_a_missing_price_holds_back_an_exit() {
    // Below zero, and the other holding has no price yet.
    let mut broker = holding(&[("NASDAQ:AAPL", 10), ("NASDAQ:MSFT", 10)], -5_000);
    assert_eq!(trade(&mut broker, 1, "NASDAQ:AAPL", Side::Sell, 4), Ok(()));
    let no_price = trade(&mut broker, 2, "NASDAQ:AAPL", Side::Buy, 1).unwrap_err();
    assert!(no_price.contains("MSFT"), "{no_price}");
    assert_eq!(trade(&mut broker, 3, "NASDAQ:MSFT", Side::Sell, 1), Ok(()));
    // Every holding has a price now, so the cash is what is missing.
    let no_cash = trade(&mut broker, 4, "NASDAQ:AAPL", Side::Buy, 1);
    assert_eq!(no_cash, Err(NO_CASH.to_string()));
    assert_eq!(trade(&mut broker, 5, "NASDAQ:AAPL", Side::Sell, 6), Ok(()));

    // Buying back a short is an exit too.
    let mut broker = holding(&[("NASDAQ:AAPL", -10), ("NASDAQ:MSFT", 10)], -5_000);
    assert_eq!(trade(&mut broker, 1, "NASDAQ:AAPL", Side::Buy, 10), Ok(()));
}

#[test]
fn one_share_with_two_names_is_one_position_and_one_purse() {
    let mut broker = holding(&[("AAPL", 10)], 1_000);
    assert_eq!(trade(&mut broker, 1, "NASDAQ:AAPL", Side::Buy, 9), Ok(()));
    let no_cash = trade(&mut broker, 2, "AAPL", Side::Buy, 9);
    assert_eq!(no_cash, Err(NO_CASH.to_string()));
    assert_eq!(trade(&mut broker, 3, "YAHOO:AAPL", Side::Sell, 19), Ok(()));
    let open = broker.ledger().positions.values();
    assert_eq!(open.filter(|p| !p.net_qty().is_zero()).count(), 0);
}

#[test]
fn an_exit_can_be_changed_and_a_second_one_names_the_first() {
    let mut broker = holding(&[("NASDAQ:AAPL", 10), ("NASDAQ:MSFT", 10)], 0);
    let aapl: InstrumentId = "NASDAQ:AAPL".parse().unwrap();
    let limit = |price: i64| Price::try_new(Decimal::from(price)).unwrap();
    trade(&mut broker, 1, "NASDAQ:AAPL", Side::Sell, 1).unwrap();
    let exit = OrderIntent::Submit {
        client_order_id: "exit".into(),
        instrument: aapl.clone(),
        side: Side::Sell,
        qty: Qty::new(Decimal::from(9)),
        order_type: OrderType::Limit { price: limit(110) },
        tif: TimeInForce::Gtc,
    };
    broker.submit(&exit, 2 * DAY_NS).unwrap();
    // The other holding has no price yet.
    let lower = OrderIntent::Amend {
        client_order_id: "exit".into(),
        instrument: aapl.clone(),
        new_qty: None,
        new_limit: Some(limit(105)),
    };
    let answer = broker.submit(&lower, 2 * DAY_NS).unwrap();
    assert!(
        matches!(answer[..], [ExecutionEvent::Accepted { .. }]),
        "{answer:?}"
    );

    let mut broker = holding(&[("NASDAQ:AAPL", -10)], -5_000);
    let cover = |id: &str| OrderIntent::Submit {
        client_order_id: id.into(),
        instrument: aapl.clone(),
        side: Side::Buy,
        qty: Qty::new(Decimal::from(10)),
        order_type: OrderType::Limit { price: limit(90) },
        tif: TimeInForce::Gtc,
    };
    broker.submit(&cover("first"), DAY_NS).unwrap();
    let second = trade(&mut broker, 1, "NASDAQ:AAPL", Side::Buy, 10).unwrap_err();
    assert!(
        second.contains("first") && second.contains("cancel"),
        "{second}"
    );
}

/// One share was saved on a day that closed early, so all its bars end three hours sooner.
#[test]
fn a_day_is_one_day_when_its_bars_end_at_different_times() {
    let mut short = bars("NSE:A", &[(100, 100), (100, 100), (100, 50)]);
    for event in &mut short {
        if let MarketEvent::Bar(bar) = event {
            bar.close_ts_ns -= 3 * HOUR_NS;
        }
    }
    let long = bars("NSE:B", &[(100, 100), (100, 100), (100, 150)]);
    let events = in_order([short, long].concat());
    assert_eq!(period_count(&events), 3);
    let mut both = Script(vec![
        (0, "NSE:A", Side::Buy, 200, TimeInForce::Ioc),
        (0, "NSE:B", Side::Buy, 200, TimeInForce::Ioc),
    ]);
    let r = run_replay(&mut both, &events, &config(CostModel::none())).unwrap();
    assert_eq!((r.fills.len(), r.equity_curve.len()), (2, 3));
    assert_eq!(r.max_drawdown_pct, 0.0);
}

#[test]
fn naming_the_first_tested_day_repeats_the_test() {
    let prices = random_prices(5);
    let (earlier, tested) = split_warmup(prices.clone(), None, 14);
    assert_eq!(earlier.len(), 250);
    let first = tested[0].ts_ns() - 6 * HOUR_NS;
    assert_eq!(split_warmup(prices, Some(first), 14), (earlier, tested));
}

fn returns(curve: &[(i64, Decimal)]) -> Vec<f64> {
    let value = |point: &(i64, Decimal)| f64::try_from(point.1).unwrap();
    curve
        .windows(2)
        .map(|two| value(&two[1]) / value(&two[0]) - 1.0)
        .collect()
}

/// Where the figures in docs/methodology.md and in the reports come from. Run it with
/// `cargo test -p stockwise-engine --test honest -- --ignored --nocapture random_prices_look`.
#[test]
#[ignore = "a measurement that takes minutes"]
fn how_often_random_prices_look_good() {
    let mut cfg = config(CostModel::us_zero());
    let plenty = Decimal::from(1_000_000_000);
    cfg.initial_cash = Money::new(plenty, Currency::INR);
    cfg.risk_limits.max_order_notional = plenty;
    cfg.risk_limits.max_daily_loss = plenty;
    let cfg = &cfg;
    for (trend, daily) in [("no trend", 0.0), ("15% a year", 0.0006)] {
        // PSR and Timing of 0.95 or more in 1,000 runs, PBO below 0.5 in 300.
        let count = |name: &str| {
            let (spec, mut good) = (built_in(name), [0_u32; 3]);
            for seed in 1..=1_000 {
                let events = random_prices_rising(seed, daily);
                let mut strategy = spec.clone().build().unwrap();
                let r = run_replay(strategy.as_mut(), &events, cfg).unwrap();
                let a = assess(&r, &events, cfg, Err("none".into()), 0, 0, Vec::new()).unwrap();
                good[0] += u32::from(r.psr.is_some_and(|p| p >= 0.95));
                good[1] += u32::from(a.timing_confidence.is_some_and(|c| c >= 0.95));
                if seed <= 300 {
                    good[2] += u32::from(run_cpcv(&spec, &[], &events, cfg).unwrap().pbo.pbo < 0.5);
                }
            }
            println!(
                "{trend}, {name}: PSR {}, Timing {} of 1000; PBO {} of 300",
                good[0], good[1], good[2]
            );
            good
        };
        let all = std::thread::scope(|threads| {
            ["sma-cross", "rsi-reversion", "breakout"]
                .map(|name| threads.spawn(move || count(name)))
                .map(|thread| thread.join().unwrap())
        });
        // What the Timing line leaves out: buying once, with a tenth, a fifth or half of the account.
        for part in [100, 200, 500] {
            let mut good = 0;
            for seed in 1..=1_000 {
                let events = random_prices_rising(seed, daily);
                let orders = vec![(0, "NSE:RANDOM", Side::Buy, part, TimeInForce::Ioc)];
                let r = run_replay(&mut Script(orders), &events, cfg).unwrap();
                let a = assess(&r, &events, cfg, Err("none".into()), 0, 0, Vec::new()).unwrap();
                assert_eq!((r.fills.len(), a.timing_confidence), (1, None));
                let held = returns(&a.buy_and_hold.equity_curve);
                let own = returns(&r.equity_curve);
                good += u32::from(timing_confidence(&own, &held).is_some_and(|c| c >= 0.95));
            }
            println!(
                "{trend}, bought once with {}%: Timing {good} of 1000",
                part / 10
            );
        }
        let percent = |i: usize, runs: f64| {
            f64::from(all.iter().map(|good| good[i]).sum::<u32>()) / runs * 100.0
        };
        let (psr, timing, pbo) = (percent(0, 3_000.0), percent(1, 3_000.0), percent(2, 900.0));
        println!("{trend}: PSR {psr:.1}%, Timing {timing:.1}%, PBO {pbo:.1}%");
        // When one of these fails, the documents and reports are wrong.
        assert!((3.0..5.0).contains(&timing) && (40.0..50.0).contains(&pbo));
        assert!(daily == 0.0 || (35.0..45.0).contains(&psr));
    }
}

/// Bars are sorted by their end. One that is open for longer comes later, though it opened earlier.
#[test]
fn a_bar_that_is_open_when_the_test_starts_is_on_neither_side() {
    let mut long = bars("NSE:B", &[(100, 100); 6]);
    for event in &mut long {
        if let MarketEvent::Bar(bar) = event {
            bar.open_ts_ns += 3 * HOUR_NS;
            bar.close_ts_ns = bar.open_ts_ns + 23 * HOUR_NS;
        }
    }
    let events = in_order([bars("NSE:A", &[(100, 100); 6]), long].concat());
    let (earlier, tested) = split_warmup(events, Some(3 * DAY_NS), 2);
    let opens = |events: &[MarketEvent]| -> Vec<(String, i64)> {
        let bar = |e: &MarketEvent| match e {
            MarketEvent::Bar(bar) => (bar.instrument.symbol().to_string(), bar.open_ts_ns / DAY_NS),
            _ => unreachable!(),
        };
        let mut all: Vec<_> = events.iter().map(bar).collect();
        all.sort();
        all
    };
    let own = |a: &[i64], b: &[i64]| -> Vec<(String, i64)> {
        let a = a.iter().map(|d| ("A".to_string(), *d));
        a.chain(b.iter().map(|d| ("B".to_string(), *d))).collect()
    };
    // B's bar of day 2 ends on day 3, after the test has started.
    assert_eq!(opens(&earlier), own(&[0, 1, 2], &[0, 1]));
    assert_eq!(opens(&tested), own(&[3, 4, 5], &[3, 4, 5]));
}

#[test]
fn cross_validation_starts_ready_and_needs_no_more_history_than_before() {
    let spec = built_in("sma-cross");
    let mut cfg = config(CostModel::us_zero());
    let plenty = Decimal::from(1_000_000_000);
    cfg.initial_cash = Money::new(plenty, Currency::INR);
    cfg.risk_limits.max_order_notional = plenty;
    cfg.risk_limits.max_daily_loss = plenty;
    // The slowest neighbour needs 45 bars, and 8 groups of 10 are compared.
    let prices: Vec<_> = random_prices(3).into_iter().take(125).collect();
    assert_eq!(run_cpcv(&spec, &[], &prices, &cfg).unwrap().periods, 80);
    let (earlier, tested) = split_warmup(prices, None, spec.warmup_bars());
    assert_eq!(earlier.len(), 30);
    assert_eq!(
        run_cpcv(&spec, &earlier, &tested, &cfg).unwrap().periods,
        80
    );
    // With enough before the test, every tested day counts.
    let (earlier, tested) = split_warmup(random_prices(3), None, spec.warmup_bars());
    let report = run_cpcv(&spec, &earlier, &tested, &cfg).unwrap();
    assert_eq!(report.periods, tested.len());
    let mut ready = spec.build_warm(&earlier, cfg.initial_cash).unwrap();
    let headline = run_replay(ready.as_mut(), &tested, &cfg).unwrap();
    assert_eq!(report.trials[0].total_return_pct, headline.total_return_pct);
}

/// What a buy leaves for a later one when it fills whole, is cut to the cash, or is refused, whatever
/// the names.
#[test]
fn a_later_buy_gets_what_a_whole_cut_or_refused_one_left() {
    // In the second half the first share ends its days three hours after the others. The strategy then
    // decides before it hears of the refusal, so what it had reserved is still kept back.
    for (gap, sooner, want) in [
        (100, 0, 905),
        (150, 0, 902),
        (6_000, 0, 950),
        (100, 3, 905),
        (150, 3, 902),
        (6_000, 3, 905),
    ] {
        let bought = [("NSE:Y", "NSE:Z"), ("NSE:Z", "NSE:Y")].map(|(missed, later)| {
            let calm = [(100, 100); 5];
            let mut events = [
                bars("NSE:X", &calm),
                bars(
                    missed,
                    &[(100, 100), (100, 100), (gap, gap), (gap, gap), (gap, gap)],
                ),
                bars(later, &calm),
            ]
            .concat();
            for event in &mut events {
                if let MarketEvent::Bar(bar) = event
                    && bar.instrument.to_string() != missed
                {
                    bar.close_ts_ns -= sooner * HOUR_NS;
                }
            }
            let events = in_order(events);
            let script = Script(vec![
                (0, "NSE:X", Side::Buy, 1, TimeInForce::Ioc),
                (1, "NSE:X", Side::Sell, 950, TimeInForce::Ioc),
                (1, missed, Side::Buy, 1, TimeInForce::Ioc),
                (2, later, Side::Buy, 1, TimeInForce::Ioc),
            ]);
            let mut sized =
                SizedStrategy::new(Box::new(script), SizeRule::Equity(Decimal::ONE_HUNDRED));
            let r = run_replay(&mut sized, &events, &config(CostModel::none())).unwrap();
            let last = r.fills.last().unwrap();
            assert_eq!(last.instrument.to_string(), later);
            last.fill_qty.as_decimal()
        });
        assert_eq!(
            bought,
            [Decimal::from(want); 2],
            "gap to {gap}, {sooner} hours"
        );
    }
}
