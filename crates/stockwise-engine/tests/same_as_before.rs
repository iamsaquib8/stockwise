//! A backtest whose symbols all have one cost model gives the numbers it gave before coins and shares could be
//! tested together. `WANT` was printed by this test at version 0.9.0.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::fmt::Write as _;
use stockwise_engine::benchmark::assess;
use stockwise_engine::{
    CostModel, FillModel, FillTiming, ReplayConfig, TomlStrategySpec, run_cpcv, run_replay_after,
    run_walk_forward, split_warmup,
};
use stockwise_types::{Bar, Currency, InstrumentId, MarketEvent, Money, Price, RiskLimits};

const MINUTE_NS: i64 = 60 * 1_000_000_000;
const DAY_NS: i64 = 24 * 60 * MINUTE_NS;

/// Bars of `symbols` on each of `days`, which begin and end at these minutes of the day. The second symbol ends
/// an hour early now and then, and misses a day.
fn bars(symbols: &[&str], days: &[i64], spans: &[(i64, i64)]) -> Vec<MarketEvent> {
    let mut out = Vec::new();
    for (s, symbol) in symbols.iter().enumerate() {
        let instrument: InstrumentId = symbol.parse().unwrap();
        let s = s as i64;
        for (d, day) in days.iter().enumerate() {
            for (n, (from, to)) in spans.iter().enumerate() {
                let i = (d * spans.len() + n) as i64;
                if s == 1 && i % 17 == 5 {
                    continue;
                }
                let early = if s == 1 && i % 11 == 3 {
                    (to - from) / 7
                } else {
                    0
                };
                let at = |i: i64| 100 + 20 * s + i / 40 + (i * i * (7 + s) + i * 31) % 23;
                let px = |v: i64| Price::try_new(Decimal::from(v)).unwrap();
                let (open, close) = (at(i), at(i + 1));
                out.push(MarketEvent::Bar(Bar {
                    instrument: instrument.clone(),
                    open_ts_ns: day * DAY_NS + from * MINUTE_NS,
                    close_ts_ns: day * DAY_NS + (to - early) * MINUTE_NS - 1,
                    open: px(open),
                    high: px(open.max(close) + 1),
                    low: px(open.min(close) - 1),
                    close: px(close),
                    volume: dec!(40_000),
                }));
            }
        }
    }
    out.sort_by_key(MarketEvent::ts_ns);
    out
}

fn float(value: Option<f64>) -> String {
    value.map_or("none".into(), |v| format!("{v:.9}"))
}

fn numbers() -> String {
    let weekdays: Vec<i64> = (20_000..20_420).filter(|d| (d + 3) % 7 < 5).collect();
    let mondays: Vec<i64> = (19_000..20_400).filter(|d| (d + 3) % 7 == 0).collect();
    let all: Vec<i64> = (20_000..20_300).collect();
    let day = [(870, 1_260)];
    let hours: Vec<(i64, i64)> = (0..7)
        .map(|n| (870 + 60 * n, (930 + 60 * n).min(1_260)))
        .collect();
    let cases = [
        (
            "shares",
            bars(&["AAPL", "MSFT"], &weekdays, &day),
            CostModel::us_zero(),
        ),
        (
            "long days",
            bars(&["AAPL", "MSFT"], &weekdays, &[(870, 2_310)]),
            CostModel::us_zero(),
        ),
        (
            "coins",
            bars(&["BTC-USD", "ETH-USD"], &all, &[(0, 1_440)]),
            CostModel::crypto_bps(dec!(10)),
        ),
        (
            "weeks",
            bars(&["AAPL", "MSFT"], &mondays, &[(870, 7_020)]),
            CostModel::us_zero(),
        ),
        (
            "hours",
            bars(&["AAPL", "MSFT"], &weekdays[..60], &hours),
            CostModel::us_zero(),
        ),
        (
            "coin hours",
            bars(
                &["BTC-USD"],
                &all[..20],
                &std::array::from_fn::<_, 24, _>(|n| (60 * n as i64, 60 * n as i64 + 60)),
            ),
            CostModel::crypto_bps(dec!(10)),
        ),
    ];
    let rules = [
        "kind = 'sma_cross'\nsize = '20%'\nfast = 3\nslow = 8",
        "kind = 'rebalance'\nevery = 'week'\ndrift = '3%'",
    ];
    let mut out = String::new();
    for (name, events, cost_model) in cases {
        let cfg = ReplayConfig {
            initial_cash: Money::new(dec!(100_000), Currency::USD),
            cost_model,
            risk_limits: RiskLimits {
                max_order_notional: dec!(10_000_000),
                max_position_weight_pct: dec!(100),
                max_daily_loss: dec!(10_000_000),
                kill_switch_armed: false,
            },
            allow_short: false,
            fill_timing: FillTiming::NextOpen,
            fill_model: FillModel::default(),
            dividends: Default::default(),
        };
        let mut ids: Vec<InstrumentId> = events.iter().map(|e| e.instrument().clone()).collect();
        ids.sort();
        ids.dedup();
        for rule in rules {
            let spec: TomlStrategySpec = toml::from_str(&format!("name = 's'\n{rule}")).unwrap();
            let spec = spec.with_symbols(&ids);
            let warmup = spec.warmup_bars();
            let (earlier, tested) = split_warmup(events.clone(), None, warmup);
            let mut strategy = spec.build_warm(&earlier, cfg.initial_cash).unwrap();
            let r = run_replay_after(strategy.as_mut(), &earlier, &tested, &cfg).unwrap();
            let a = assess(&r, &tested, &cfg, Err("none".into()), warmup, 0, vec![]).unwrap();
            let build = |before: &[MarketEvent]| spec.build_warm(before, cfg.initial_cash);
            let w = run_walk_forward(&events, earlier.len(), 60, 20, 20, &cfg, build).unwrap();
            let c = run_cpcv(&spec, &earlier, &tested, &cfg);
            let c = c.map_or("none".into(), |c| {
                format!(
                    "{} {} {}",
                    c.periods,
                    float(Some(c.pbo.pbo)),
                    float(Some(c.pbo.median_oos_sharpe))
                )
            });
            let held = &a.buy_and_hold;
            writeln!(
                out,
                "{name}: {} {} {} {} {} | {} {} {} {} | {} {} {} | {} {} | {c}",
                earlier.len(),
                r.fills.len(),
                r.equity_curve.len(),
                r.final_equity.normalize(),
                r.total_fees.normalize(),
                float(Some(r.max_drawdown_pct)),
                float(r.sharpe),
                float(r.sortino),
                float(r.psr),
                held.final_equity.normalize(),
                float(Some(held.max_drawdown_pct)),
                float(a.timing_confidence),
                w.folds.len(),
                float(w.avg_oos_sharpe),
            )
            .unwrap();
        }
    }
    out
}

#[test]
fn one_cost_model_gives_the_numbers_of_version_0_9_0() {
    let got = numbers();
    assert_eq!(got, WANT, "\n{got}");
}

const WANT: &str = "\
shares: 15 208 292 19292.28037558 0 | 80.707719624 -4.937109642 -5.505613034 0.000000100 | 116572.0505 16.061858831 0.000000000 | 11 -4.913178783 | 288 0.000000000 -2.974829196
shares: 0 194 300 128133.36250107 0 | 15.774266730 0.695264135 1.016945233 0.775714574 | 120496.09 16.066227927 0.641210685 | 12 0.723087417 | 300 0.000000000 0.742868046
long days: 15 208 292 19292.28037558 0 | 80.707719624 -4.937109642 -5.505613034 0.000000100 | 116572.0505 16.061858831 0.000000000 | 11 -4.913178783 | 288 0.000000000 -2.974829196
long days: 0 194 300 128133.36250107 0 | 15.774266730 0.695264135 1.016945233 0.775714574 | 120496.09 16.066227927 0.641210685 | 12 0.723087417 | 300 0.000000000 0.742868046
coins: 15 208 292 17898.8031738995656859 1890.79 | 82.101196826 -5.125236937 -5.672801841 0.000000036 | 116405.1523089406 16.069254700 0.000000000 | 11 -5.094934134 | 288 0.000000000 -3.065885639
coins: 0 165 300 124623.4757562587698348 569.22 | 15.784301381 0.671411790 0.982084687 0.767885790 | 120342.5280551404 16.083916084 0.588852932 | 12 0.676612580 | 300 0.000000000 0.730634923
weeks: 15 137 192 33549.49317226 0 | 66.468385645 -2.216663003 -2.476124796 0.000014458 | 112094.0505 16.061858831 0.000000000 | 6 -2.307667718 | 188 0.057142857 -1.359573486
weeks: 0 217 200 120042.699188 0 | 15.402947660 0.326317563 0.477924996 0.738448301 | 115838.09 16.066227927 0.591049266 | 7 0.346744003 | 200 0.114285714 0.325501660
hours: 15 293 412 10849.31527082 0 | 89.202026316 -12.701224272 -14.224131642 0.000000001 | 111804.0505 16.061858831 0.000000000 | 17 -12.863362708 | 408 0.000000000 -8.131260076
hours: 0 45 420 105732.54403031 0 | 15.932816108 1.325581856 1.915927994 0.740960054 | 115423.09 16.066227927 0.209450520 | 18 0.749184507 | 420 0.785714286 1.318064671
coin hours: 8 205 472 15732.0500130231997144 1760.84 | 84.416915960 -27.105423191 -31.788362630 0.000000006 | 120513.56944934008 18.032786885 0.000000000 | 20 -28.879001759 | 468 0.000000000 -12.529168736
coin hours: 0 2 480 109002.32823718477801 99.77 | 17.720667566 4.191808898 6.390721065 0.837717081 | 127744.3836163 18.032786885 0.013438041 | 21 1.335825790 | 480 0.857142857 4.187242300
";
