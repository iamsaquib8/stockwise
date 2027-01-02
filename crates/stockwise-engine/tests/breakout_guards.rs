//! Guards of setups that buy strength: a cap on how far the price has run, a tight base, and a quick exit when the
//! breakout fails. All prices are made up.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use stockwise_engine::{
    CostModel, FillModel, FillTiming, ReplayConfig, ReplayResult, TomlStrategySpec, extension,
    run_replay,
};
use stockwise_types::{Bar, Currency, InstrumentId, MarketEvent, Money, Price, RiskLimits, Side};

const DAY: i64 = 86_400_000_000_000;

/// `(high, low, close, volume)`, one a day. A day opens at the close before it.
type Day = (f64, f64, f64, i64);

fn bars(days: &[Day]) -> Vec<Bar> {
    let px = |v: f64| Price::try_new(Decimal::try_from(v).unwrap().round_dp(4)).unwrap();
    let mut before = days[0].2;
    (0..)
        .zip(days)
        .map(|(day, &(high, low, close, volume))| Bar {
            instrument: "AAPL".parse().unwrap(),
            open_ts_ns: day * DAY,
            close_ts_ns: day * DAY + DAY / 2,
            open: px(std::mem::replace(&mut before, close).clamp(low, high)),
            high: px(high),
            low: px(low),
            close: px(close),
            volume: Decimal::from(volume),
        })
        .collect()
}

fn replay(text: &str, days: &[Day]) -> ReplayResult {
    let spec = TomlStrategySpec::from_toml(text).unwrap().for_backtest();
    let cfg = ReplayConfig {
        initial_cash: Money::new(dec!(100_000), Currency::USD),
        cost_model: CostModel::none(),
        risk_limits: RiskLimits {
            max_order_notional: dec!(1_000_000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(1_000_000),
            kill_switch_armed: false,
        },
        allow_short: false,
        fill_timing: FillTiming::NextOpen,
        fill_model: FillModel::Fixed,
        dividends: Default::default(),
    };
    let cfg = spec.config(&cfg).unwrap();
    let events: Vec<_> = bars(days).into_iter().map(MarketEvent::Bar).collect();
    run_replay(spec.build().unwrap().as_mut(), &events, &cfg).unwrap()
}

/// The day and side of every fill.
fn fills(text: &str, days: &[Day]) -> Vec<(i64, Side)> {
    let fills = replay(text, days).fills;
    fills.iter().map(|f| (f.ts_ns / DAY, f.side)).collect()
}

/// 80 quiet days between 99 and 101, then the days of `after`. The next day is number 80.
fn after_a_base(after: &[Day]) -> Vec<Day> {
    let quiet = (0..80).map(|n| {
        let close = if n % 2 == 0 { 99.8 } else { 100.2 };
        (101.0, 99.0, close, 1_000)
    });
    quiet.chain(after.iter().copied()).collect()
}

/// A steady climb of 60 days after the base, so that the 50-day average is left behind.
fn after_a_long_climb(after: &[Day]) -> Vec<Day> {
    let climb: Vec<Day> = (1..=60)
        .map(|n| 100.0 + 1.5 * f64::from(n))
        .map(|close| (close + 0.5, close - 1.5, close, 1_000))
        .collect();
    after_a_base(&[climb, after.to_vec()].concat())
}

const PLAIN: &str = r#"
name = "b"
kind = "rules"
order_qty = "10"
entry = ["close > highest(55)", "volume > 1.5 * avg_volume(20)"]
exit = ["close < lowest(20)"]
"#;

const GUARDED: &str = r#"
name = "b"
kind = "rules"
order_qty = "10"
entry = [
  "close > highest(55)",
  "volume > 1.5 * avg_volume(20)",
  "close < sma(50) + 3 * atr(14)",
  "close < highest(55) + 1 * atr(14)",
  "highest(20) - lowest(20) < 4 * atr(50)[1]",
]
exit = [{ any_of = ["close < lowest(20)", "close < highest(55) at entry"] }]
"#;

fn preset(more: &str) -> String {
    format!("name = 'p'\nkind = 'breakout'\norder_qty = '10'\n{more}")
}

#[test]
fn a_stretched_gap_up_is_refused() {
    // Three days of gaps on large volume after a long climb: far above the 50-day average.
    let days = after_a_long_climb(&[
        (206.0, 200.0, 205.0, 5_000),
        (222.0, 215.0, 221.0, 5_000),
        (240.0, 232.0, 239.0, 5_000),
        (241.0, 238.0, 240.0, 1_000),
    ]);
    assert_eq!(fills(PLAIN, &days), [(141, Side::Buy)]);
    assert_eq!(fills(GUARDED, &days), []);
}

#[test]
fn a_gap_far_past_the_level_is_refused_right_out_of_the_base() {
    let gap = [(112.0, 108.0, 111.0, 5_000), (112.0, 110.0, 111.0, 1_000)];
    let days = after_a_base(&gap);
    assert_eq!(fills(PLAIN, &days), [(81, Side::Buy)]);
    assert_eq!(fills(GUARDED, &days), []);
}

#[test]
fn a_breakout_from_a_tight_base_is_bought() {
    let days = after_a_base(&[(102.0, 100.0, 101.8, 5_000), (103.0, 101.5, 102.5, 1_000)]);
    assert_eq!(fills(GUARDED, &days), [(81, Side::Buy)]);
}

#[test]
fn a_wide_range_is_no_base() {
    // The same breakout, after swings of 12 within the last 20 days.
    let mut days = after_a_base(&[(102.0, 100.0, 101.8, 5_000), (103.0, 101.5, 102.5, 1_000)]);
    for (n, day) in days[62..80].iter_mut().enumerate() {
        let close = 95.0 - 5.0 * (n as f64 / 17.0 * std::f64::consts::PI).sin();
        *day = (close + 1.0, close - 1.0, close, 1_000);
    }
    assert_eq!(fills(PLAIN, &days), [(81, Side::Buy)]);
    assert_eq!(fills(GUARDED, &days), []);
}

#[test]
fn a_close_back_below_the_level_sells() {
    let failed = [
        (102.0, 100.0, 101.8, 5_000),
        (102.4, 101.5, 102.0, 1_000),
        // The low touches the level, the close does not.
        (102.2, 100.9, 101.2, 1_000),
        (101.3, 100.0, 100.4, 1_000),
        (100.8, 99.8, 100.2, 1_000),
    ];
    let days = after_a_base(&failed);
    assert_eq!(fills(PLAIN, &days), [(81, Side::Buy)]);
    let result = replay(GUARDED, &days);
    let seen: Vec<_> = (result.fills.iter())
        .map(|f| (f.ts_ns / DAY, f.side))
        .collect();
    assert_eq!(seen, [(81, Side::Buy), (84, Side::Sell)]);
    let why: Vec<&str> = result.reasons.values().map(|r| r.text.as_str()).collect();
    assert!(why.contains(&"close < highest(55) at entry"), "{why:?}");
}

#[test]
fn the_level_is_that_of_the_signal_and_does_not_move() {
    // After the breakout at 101 the price climbs, and highest(55) with it. A fall to 103 is above the level.
    let days = after_a_base(&[
        (102.0, 100.0, 101.8, 5_000),
        (104.0, 101.5, 104.0, 1_000),
        (108.0, 104.0, 108.0, 1_000),
        (108.0, 103.0, 103.0, 1_000),
        (104.0, 102.0, 103.0, 1_000),
    ]);
    assert_eq!(fills(GUARDED, &days), [(81, Side::Buy)]);
}

#[test]
fn a_new_position_has_its_own_level() {
    let text = r#"
name = "b"
kind = "rules"
order_qty = "10"
entry = ["close > highest(5)"]
exit = ["close < highest(5) at entry"]
"#;
    let flat = |close: f64| (close + 0.5, close - 0.5, close, 1_000);
    let mut days: Vec<Day> = vec![flat(100.0); 8];
    // Bought above 100.5 and sold below it.
    days.extend([101.0, 101.0, 100.0, 100.0].map(flat));
    // Bought above 101.5. A close at 101 is below that and above the first level.
    days.extend([103.0, 103.0, 101.0, 101.0].map(flat));
    let want = [
        (9, Side::Buy),
        (11, Side::Sell),
        (13, Side::Buy),
        (15, Side::Sell),
    ];
    assert_eq!(fills(text, &days), want);
}

#[test]
fn without_volume_nothing_is_bought() {
    let mut days = after_a_base(&[(102.0, 100.0, 101.8, 5_000), (103.0, 101.5, 102.5, 1_000)]);
    for day in &mut days {
        day.3 = 0;
    }
    assert_eq!(fills(GUARDED, &days), []);
}

#[test]
fn a_short_history_buys_nothing() {
    let days = after_a_base(&[(102.0, 100.0, 101.8, 5_000), (103.0, 101.5, 102.5, 1_000)]);
    assert_eq!(fills(GUARDED, &days[40..]), []);
}

#[test]
fn at_entry_is_refused_where_nothing_is_held() {
    let refused = |text: &str| match TomlStrategySpec::from_toml(text).unwrap().build() {
        Ok(_) => panic!("{text} was accepted"),
        Err(e) => e.to_string(),
    };
    let rules = |list: &str| {
        format!(
            "name='b'\nkind='rules'\norder_qty='1'\n{list}\nexit=['close < lowest(20)']\n{}",
            if list.starts_with("entry") {
                ""
            } else {
                "entry=['close > 1']"
            }
        )
    };
    for text in [
        rules("entry=['close > sma(5) at entry']"),
        rules("filter=['close > sma(5) at entry']"),
        "name='b'\nkind='rebalance'\nevery='month'\nhold_if=['close > sma(5) at entry']".into(),
        "name='b'\nkind='rebalance'\nevery='month'\ntop=1\nrank_by='close / sma(5) at entry'"
            .into(),
    ] {
        let why = refused(&text);
        assert!(why.contains("`at entry` works in `exit` only"), "{why}");
    }
    let alert = stockwise_engine::Watched::new("close < sma(5) at entry").unwrap_err();
    assert!(alert.to_string().contains("at entry"), "{alert}");
    let half = refused(
        "name='b'\nkind='rules'\norder_qty='1'\nentry=['close > 1']\nexit=['close < sma(5) at']",
    );
    assert!(half.contains("expected `entry` after `at`"), "{half}");
}

#[test]
fn the_cap_of_the_preset_refuses_a_stretched_price_only() {
    let stretched = after_a_long_climb(&[
        (206.0, 200.0, 205.0, 5_000),
        (222.0, 215.0, 221.0, 5_000),
        (223.0, 220.0, 221.0, 1_000),
    ]);
    // Without the cap it already bought at the start of the climb. Look at the end of it alone.
    let last = &stretched[61..];
    assert_eq!(fills(&preset(""), last).len(), 1);
    assert_eq!(fills(&preset("max_extension_atr = 3.0"), last), []);
    let base = after_a_base(&[(102.0, 100.0, 101.8, 5_000), (103.0, 101.5, 102.5, 1_000)]);
    assert_eq!(
        fills(&preset("max_extension_atr = 3.0"), &base),
        [(81, Side::Buy)]
    );
}

#[test]
fn the_cap_of_a_short_preset_looks_down() {
    let down: Vec<Day> =
        after_a_long_climb(&[(206.0, 200.0, 205.0, 5_000), (222.0, 215.0, 221.0, 1)])
            .iter()
            .map(|(high, low, close, volume)| (400.0 - low, 400.0 - high, 400.0 - close, *volume))
            .collect();
    let short = "side = 'short'\nborrow_rate = '3%'\n";
    let last = &down[61..];
    assert_eq!(fills(&preset(short), last).len(), 1);
    let capped = preset(&format!("{short}max_extension_atr = 3.0"));
    assert_eq!(fills(&capped, last), []);
}

#[test]
fn the_cap_is_checked_and_named() {
    let spec = |more: &str| TomlStrategySpec::from_toml(&preset(more)).unwrap();
    assert_eq!(spec("").params_label(), "lookback=20");
    assert_eq!(spec("").warmup_bars(), 20);
    let capped = spec("max_extension_atr = 3.0");
    assert_eq!(capped.params_label(), "lookback=20 max_extension_atr=3");
    assert_eq!(capped.warmup_bars(), 50);
    assert!(capped.explain().buys.contains("3 times atr(14)"));
    for wrong in ["0.0", "-1.0", "nan", "inf"] {
        let built = spec(&format!("max_extension_atr = {wrong}")).build();
        assert!(built.is_err(), "{wrong} was accepted");
    }
    let sma = "name='s'\nkind='sma_cross'\norder_qty='1'\nmax_extension_atr=3.0";
    let why = TomlStrategySpec::from_toml(sma).unwrap().build().err();
    let why = why.unwrap().to_string();
    assert!(why.contains("`max_extension_atr` has no effect"), "{why}");
}

#[test]
fn the_extension_is_counted_in_atrs_above_the_average() {
    // Each day has a range of 2 and the same close, so the average is 100 and the ATR is 2.
    let mut days: Vec<Day> = vec![(101.0, 99.0, 100.0, 1_000); 60];
    assert_eq!(extension(&bars(&days)), Some(0.0));
    assert_eq!(extension(&bars(&days[..49])), None);
    // sma(50) = 100.2, and atr(14) = (13 * 2 + 11) / 14.
    days.push((111.0, 109.0, 110.0, 1_000));
    let expected = (110.0 - 100.2) / (37.0 / 14.0);
    let found = extension(&bars(&days)).unwrap();
    assert!((found - expected).abs() < 1e-9, "{found} {expected}");
    // A price that never moves has no ATR to count in.
    assert_eq!(extension(&bars(&vec![(5.0, 5.0, 5.0, 1); 60])), None);
}

#[test]
fn symbols_do_not_share_a_level() {
    let id: InstrumentId = "MSFT".parse().unwrap();
    let days = after_a_base(&[(102.0, 100.0, 101.8, 5_000), (103.0, 101.5, 102.5, 1_000)]);
    let mut both = bars(&days);
    both.extend(bars(&days).into_iter().map(|mut bar| {
        bar.instrument = id.clone();
        // At half the price.
        for price in [&mut bar.open, &mut bar.high, &mut bar.low, &mut bar.close] {
            *price = Price::try_new(price.as_decimal() / dec!(2)).unwrap();
        }
        bar
    }));
    both.sort_by_key(|bar| bar.close_ts_ns);
    let spec = TomlStrategySpec::from_toml(GUARDED).unwrap();
    let events: Vec<_> = both.into_iter().map(MarketEvent::Bar).collect();
    let cfg = ReplayConfig {
        initial_cash: Money::new(dec!(100_000), Currency::USD),
        cost_model: CostModel::none(),
        risk_limits: RiskLimits {
            max_order_notional: dec!(1_000_000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(1_000_000),
            kill_switch_armed: false,
        },
        allow_short: false,
        fill_timing: FillTiming::NextOpen,
        fill_model: FillModel::Fixed,
        dividends: Default::default(),
    };
    let result = run_replay(spec.build().unwrap().as_mut(), &events, &cfg).unwrap();
    // Both are bought and none is sold: 51 is far below the level of the other one.
    assert_eq!(result.fills.len(), 2);
}
