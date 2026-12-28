//! `max_drawdown_pct` in a backtest.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use stockwise_bus::EventEnvelope;
use stockwise_engine::calendar::BarSize;
use stockwise_engine::{
    CostModel, FillModel, FillTiming, LossLimit, ReplayConfig, ReplayResult, Strategy,
    StrategyContext, TomlStrategySpec, loss_limit_effect, run_cpcv, run_replay,
};
use stockwise_types::{
    Bar, Currency, ExecutionEvent, InstrumentId, MarketEvent, Money, OrderIntent, OrderType, Price,
    Qty, RiskLimits, Side, TimeInForce,
};

const DAY_NS: i64 = 86_400 * 1_000_000_000;

/// Daily bars that open and close at each price, the first on 1970-01-01.
fn bars(symbol: &str, closes: &[i64]) -> Vec<Bar> {
    let bar = |(day, close): (i64, &i64)| {
        let price = Price::try_new(Decimal::from(*close)).unwrap();
        Bar {
            instrument: symbol.parse::<InstrumentId>().unwrap(),
            open_ts_ns: day * DAY_NS + DAY_NS / 2,
            close_ts_ns: day * DAY_NS + DAY_NS * 3 / 4,
            open: price,
            high: price,
            low: price,
            close: price,
            volume: dec!(1000000),
        }
    };
    (0..).zip(closes).map(bar).collect()
}

fn config() -> ReplayConfig {
    ReplayConfig {
        initial_cash: Money::new(dec!(10000), Currency::USD),
        cost_model: CostModel::none(),
        risk_limits: RiskLimits {
            max_order_notional: dec!(1000000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(1000000),
            kill_switch_armed: false,
        },
        allow_short: false,
        fill_timing: FillTiming::NextOpen,
        fill_model: FillModel::Fixed,
        dividends: Default::default(),
    }
}

/// Holds half of the money for two days, again and again.
fn spec(limit: Option<&str>) -> TomlStrategySpec {
    let limit = limit.map_or(String::new(), |pct| {
        format!("max_drawdown_pct = \"{pct}\"\n")
    });
    let text = format!(
        "name = \"t\"\nkind = \"rules\"\norder_qty = \"50\"\n{limit}entry = [\"close > 1\"]\n\
         exit = [\"close < 1\"]\nexit_after_bars = 2\n"
    );
    TomlStrategySpec::from_toml(&text).unwrap()
}

fn run(spec: TomlStrategySpec, bars: &[Bar]) -> ReplayResult {
    let mut events: Vec<_> = bars.iter().cloned().map(MarketEvent::Bar).collect();
    events.sort_by_key(MarketEvent::ts_ns);
    run_replay(spec.build().unwrap().as_mut(), &events, &config()).unwrap()
}

#[test]
fn after_a_fall_from_the_best_day_nothing_is_bought_and_the_rest_is_sold() {
    // Bought on day 1 at 100 for 5,000. The best close is on day 2 at 10,500, and day 3 is 9,000: 14.29% less.
    let prices = [100, 100, 110, 80, 90, 95, 100, 100, 100];
    let free = run(spec(None), &bars("AAPL", &prices));
    assert_eq!(free.stopped_buying, None);
    assert!(free.fills.len() > 3);
    let limited = run(spec(Some("14")), &bars("AAPL", &prices));
    let stopped = limited.stopped_buying.unwrap();
    assert_eq!(
        (stopped.best_at_ns, stopped.at_ns),
        (2 * DAY_NS + DAY_NS * 3 / 4, 3 * DAY_NS + DAY_NS * 3 / 4)
    );
    assert_eq!(
        (stopped.lost_pct, stopped.limit_pct),
        (dec!(14.29), dec!(14))
    );
    let sides: Vec<Side> = limited.fills.iter().map(|f| f.side).collect();
    assert_eq!(
        sides,
        [Side::Buy, Side::Sell],
        "it is sold after the limit too"
    );
    assert_eq!(limited.fills[..], free.fills[..2]);
    let why = limited.reject_reasons.keys().next().unwrap();
    assert!(why.contains("max_drawdown_pct"), "{why}");
    // Why it bought and sold is known as without the limit.
    for fill in &limited.fills {
        let why = limited.reasons.get(&fill.client_order_id);
        assert!(why.is_some(), "{fill:?}");
        assert_eq!(why, free.reasons.get(&fill.client_order_id));
    }
    // A little more room, and nothing changes.
    let same = run(spec(Some("14.3")), &bars("AAPL", &prices));
    assert_eq!((same.fills, same.stopped_buying), (free.fills, None));
}

#[test]
fn a_purchase_that_waits_when_the_limit_is_reached_is_cancelled() {
    // Bought on day 1, sold on day 3 at the open of 70. The next purchase is decided on at the close of day 3.
    let prices = [100, 100, 100, 70, 70, 70, 70];
    let free = run(spec(None), &bars("AAPL", &prices));
    assert_eq!(free.fills.len(), 4);
    let limited = run(spec(Some("15")), &bars("AAPL", &prices));
    assert_eq!(limited.stopped_buying.unwrap().lost_pct, dec!(15));
    assert_eq!(limited.fills[..], free.fills[..2]);
    assert!(limited.open_orders.is_empty());
}

#[test]
fn the_value_counts_once_every_symbol_has_its_price_of_the_day() {
    // On day 2 one falls by 30 and the other rises by as much: nothing is lost, whichever comes first.
    let one = bars("AAPL", &[100, 100, 70, 70, 70]);
    let other = bars("MSFT", &[100, 100, 130, 130, 130]);
    for all in [[&one[..], &other].concat(), [&other[..], &one].concat()] {
        let result = run(spec(Some("1")), &all);
        assert_eq!(result.stopped_buying, None, "{:?}", result.equity_curve);
    }
}

#[test]
fn a_basket_keeps_its_shares_after_the_limit() {
    let text = |limit: &str| {
        format!(
            "name = \"b\"\nkind = \"rebalance\"\ndrift = \"1%\"\n{limit}[weights]\nAAPL = \"40%\"\nMSFT = \"40%\"\n"
        )
    };
    let all = [
        bars("AAPL", &[100, 100, 60, 60, 200, 200, 200]),
        bars("MSFT", &[100, 100, 90, 90, 90, 90, 90]),
    ]
    .concat();
    let symbols: Vec<InstrumentId> = ["AAPL", "MSFT"].map(|s| s.parse().unwrap()).into();
    let run = |limit: &str| {
        let spec = TomlStrategySpec::from_toml(&text(limit)).unwrap();
        run(spec.with_symbols(&symbols), &all)
    };
    let free = run("");
    let limited = run("max_drawdown_pct = \"15\"\n");
    assert!(limited.stopped_buying.is_some());
    // The sale that was decided on at that close still fills. Later ones do not come.
    let sides: Vec<Side> = limited.fills.iter().map(|f| f.side).collect();
    assert_eq!(sides, [Side::Buy, Side::Buy, Side::Sell]);
    assert!(free.fills.len() > 4, "{:?}", free.fills);
}

#[test]
fn only_a_number_between_0_and_100_is_a_limit_and_the_stricter_one_counts() {
    for bad in ["0", "-5", "100", "15%", "much", ""] {
        let err = spec(Some(bad)).build().err().unwrap().to_string();
        assert!(err.contains("max_drawdown_pct"), "{bad}: {err}");
    }
    for (own, other, both) in [
        (Some("15"), None, Some(dec!(15))),
        (Some("15"), Some(dec!(10)), Some(dec!(10))),
        (Some("15"), Some(dec!(20)), Some(dec!(15))),
        (None, Some(dec!(20)), Some(dec!(20))),
        (None, None, None),
    ] {
        let spec = spec(own).with_max_drawdown(other).unwrap();
        assert_eq!(spec.max_drawdown().unwrap(), both);
    }
    // It does not change what the rule says about a share.
    assert_eq!(
        spec(Some("15")).signal_settings(),
        spec(None).signal_settings()
    );
}

/// The other way round: it opens no more short positions, and buys back the one it has.
#[test]
fn a_strategy_that_sells_short_opens_no_more_and_buys_back() {
    let prices = [100, 100, 95, 125, 110, 100, 100, 100, 100];
    let short = |limit| {
        let mut spec = spec(limit).for_backtest();
        spec.side = Some("short".into());
        spec.borrow_rate = Some("1%".into());
        let config = spec.config(&config()).unwrap();
        let events: Vec<_> = bars("AAPL", &prices)
            .into_iter()
            .map(MarketEvent::Bar)
            .collect();
        run_replay(spec.build().unwrap().as_mut(), &events, &config).unwrap()
    };
    let (free, limited) = (short(None), short(Some("10")));
    assert!(free.fills.len() > 3, "{:?}", free.fills);
    let stopped = limited.stopped_buying.unwrap();
    assert_eq!(stopped.at_ns, 3 * DAY_NS + DAY_NS * 3 / 4);
    let sides: Vec<Side> = limited.fills.iter().map(|f| f.side).collect();
    assert_eq!(sides, [Side::Sell, Side::Buy]);
    assert_eq!(limited.fills[..], free.fills[..2]);
}

/// `max_positions` chooses at the end of a day. The limit leaves that choice alone until it is reached, and then a
/// purchase that was chosen on that close is cancelled.
#[test]
fn the_choice_between_shares_goes_on_until_the_limit() {
    let falls = [100, 98, 94, 90, 86, 82, 78, 74, 70, 66, 62, 58];
    let stays = [100; 12];
    let both = [bars("AAPL", &falls), bars("MSFT", &stays)].concat();
    let choosing = |limit| {
        let mut spec = spec(limit);
        spec.max_positions = Some(1);
        let ids = ["AAPL", "MSFT"].map(|symbol| symbol.parse().unwrap());
        run(spec.with_symbols(&ids), &both)
    };
    let free = choosing(None);
    assert!(free.fills.len() > 3, "{:?}", free.fills);
    let same = choosing(Some("90"));
    assert_eq!(
        (same.fills, same.stopped_buying),
        (free.fills.clone(), None)
    );
    let limited = choosing(Some("5"));
    let stopped = limited.stopped_buying.unwrap();
    let later = |fill: &&stockwise_types::Fill| fill.ts_ns > stopped.at_ns;
    assert!(
        free.fills
            .iter()
            .filter(later)
            .any(|fill| fill.side == Side::Buy)
    );
    assert!(
        limited
            .fills
            .iter()
            .filter(later)
            .all(|fill| fill.side == Side::Sell)
    );
}

/// The test again without the limit, and the parameter sets, have to know the size of the bars: on days, `on 1d` is
/// refused.
#[test]
fn values_of_larger_bars_work_without_the_limit_too() {
    // Six hours a day, up for four weeks and down for four.
    let hours = (0..400 * 6).map(|hour: i64| {
        let (day, part) = (hour / 6, hour % 6);
        let price = Price::try_new(Decimal::from(100 + (day % 56 - 28).abs())).unwrap();
        let open_ts_ns = day * DAY_NS + (14 + part) * DAY_NS / 24;
        MarketEvent::Bar(Bar {
            instrument: "AAPL".parse().unwrap(),
            open_ts_ns,
            close_ts_ns: open_ts_ns + DAY_NS / 24 - 1,
            open: price,
            high: price,
            low: price,
            close: price,
            volume: dec!(1000000),
        })
    });
    let events: Vec<_> = hours.collect();
    let text = "name = \"w\"\nkind = \"rules\"\norder_qty = \"50\"\nentry = [\"close > sma(3) on 1d\"]\n\
                exit = [\"close < sma(3) on 1d\"]\n";
    let hour = BarSize::parse("1h").unwrap();
    let free = TomlStrategySpec::from_toml(text).unwrap().on_bars(hour);
    let limited = free.clone().with_max_drawdown(Some(dec!(0.5))).unwrap();
    let replay = |spec: &TomlStrategySpec| {
        run_replay(spec.clone().build().unwrap().as_mut(), &events, &config()).unwrap()
    };
    let (result, plain) = (replay(&limited), replay(&free));
    assert!(result.stopped_buying.is_some() && plain.fills.len() > 5);
    let effect = loss_limit_effect(&limited, &result, &[], &events, &config());
    let without = effect.unwrap().unwrap().without_limit;
    assert_eq!(without.trades, plain.trades);
    assert_eq!(without.total_return_pct, plain.total_return_pct);
    let [a, b] = [&limited, &free].map(|spec| run_cpcv(spec, &[], &events, &config()).unwrap());
    assert_eq!(a.trials, b.trials);
}

/// Remembers what it was told, and closes more than it holds.
struct TooMuch(Vec<ExecutionEvent>);

impl Strategy for TooMuch {
    fn name(&self) -> &str {
        "too-much"
    }

    fn loss_limit(&self) -> Option<LossLimit> {
        Some(LossLimit {
            pct: dec!(5),
            basket: false,
        })
    }

    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        _: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let day = env.payload.ts_ns() / DAY_NS;
        let order = |id: &str, side, qty| OrderIntent::Submit {
            client_order_id: id.into(),
            instrument: "AAPL".parse().unwrap(),
            side,
            qty: Qty::new(qty),
            order_type: OrderType::Market,
            tif: TimeInForce::Gtc,
        };
        match day {
            0 => vec![order("buy", Side::Buy, dec!(50))],
            2 => vec![
                order("part", Side::Sell, dec!(30)),
                order("rest", Side::Sell, dec!(30)),
                order("more", Side::Sell, dec!(30)),
            ],
            _ => Vec::new(),
        }
    }

    fn on_execution(&mut self, env: &EventEnvelope<ExecutionEvent>, _: &StrategyContext<'_>) {
        self.0.push(env.payload.clone());
    }
}

/// Orders that wait when the limit is reached close the position and open no new one. The strategy hears of those that
/// ended, also when no day follows.
#[test]
fn waiting_orders_close_a_position_and_no_more() {
    for days in [3, 5] {
        let prices = [100, 100, 80, 80, 80];
        let events: Vec<_> = bars("AAPL", &prices[..days])
            .into_iter()
            .map(MarketEvent::Bar)
            .collect();
        let config = ReplayConfig {
            allow_short: true,
            ..config()
        };
        let mut strategy = TooMuch(Vec::new());
        let result = run_replay(&mut strategy, &events, &config).unwrap();
        assert!(result.stopped_buying.is_some());
        let sold = result.fills.iter().filter(|fill| fill.side == Side::Sell);
        let sold: Vec<_> = sold.map(|fill| fill.fill_qty.as_decimal()).collect();
        let want = if days == 5 {
            vec![dec!(30), dec!(20)]
        } else {
            Vec::new()
        };
        assert_eq!(sold, want);
        let ended = strategy
            .0
            .iter()
            .filter(|event| matches!(event, ExecutionEvent::Cancelled { .. }));
        assert_eq!(ended.count(), 1, "{days}: {:?}", strategy.0);
    }
}
