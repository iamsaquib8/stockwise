//! Screens choose what the basket of the same file holds, and say why.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::{BTreeMap, BTreeSet};
use stockwise_engine::price_limit::LimitDay;
use stockwise_engine::screen::{days_to_sell, in_one_currency, locked, usual_turnover};
use stockwise_engine::{
    CostModel, Figures, FillModel, FillTiming, Judged, ReplayConfig, ShareFigures, Status,
    TomlStrategySpec, check_screen, judge, run_replay,
};
use stockwise_types::{
    Bar, Currency, Dividend, InstrumentId, MarketEvent, Money, Price, RiskLimits, Side,
};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
/// Thursday, 2 January 2025, counted from 1970-01-01.
const FIRST: i64 = 20_090;

fn id(symbol: &str) -> InstrumentId {
    symbol.parse().unwrap()
}

fn bar(symbol: &str, day: i64, close: Decimal, volume: Decimal) -> Bar {
    let close = Price::try_new(close).unwrap();
    let open_ts_ns = day * DAY_NS + DAY_NS * 29 / 48;
    Bar {
        instrument: id(symbol),
        open_ts_ns,
        close_ts_ns: open_ts_ns + DAY_NS / 24 * 6 + DAY_NS / 48,
        open: close,
        high: close,
        low: close,
        close,
        volume,
    }
}

/// Weekdays from [`FIRST`] on.
fn weekdays(count: usize) -> Vec<i64> {
    let is_weekday = |day: &i64| !matches!((day + 3).rem_euclid(7), 5 | 6);
    (FIRST..).filter(is_weekday).take(count).collect()
}

/// `closes`, one on each weekday, with a volume of 1,000.
fn series(symbol: &str, closes: &[i64]) -> Vec<Bar> {
    let days = weekdays(closes.len()).into_iter().zip(closes);
    days.map(|(day, close)| bar(symbol, day, Decimal::from(*close), dec!(1000)))
        .collect()
}

fn spec(body: &str) -> TomlStrategySpec {
    TomlStrategySpec::from_toml(&format!(
        "name = 'b'\nkind = 'rebalance'\nevery = 'month'\n{body}"
    ))
    .unwrap()
}

fn judged(spec: &TomlStrategySpec, shares: &[Vec<Bar>], held: &[&str]) -> Vec<Judged> {
    let ids: Vec<InstrumentId> = shares.iter().map(|s| s[0].instrument.clone()).collect();
    let spec = spec.clone().with_symbols(&ids);
    let pairs: Vec<(&InstrumentId, &[Bar])> =
        ids.iter().zip(shares).map(|(i, b)| (i, &b[..])).collect();
    judge(&spec, &pairs, &held.iter().map(|s| id(s)).collect()).unwrap()
}

/// Prices that wander without a pattern, the same on each run.
fn walk(symbol: &str, seed: u64, days: &[i64]) -> Vec<Bar> {
    let (mut state, mut close) = (seed * 7_919 + 17, dec!(100));
    let step = |day: &i64| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let move_by = Decimal::from((state >> 33) % 601) - dec!(298);
        close = (close * (dec!(1) + move_by / dec!(10000))).round_dp(2);
        bar(symbol, *day, close, dec!(1000000))
    };
    days.iter().map(step).collect()
}

/// No costs, and no limit that matters.
fn free_of_charge() -> ReplayConfig {
    ReplayConfig {
        initial_cash: Money::new(dec!(10000000), Currency::USD),
        cost_model: CostModel::none(),
        risk_limits: RiskLimits {
            max_order_notional: dec!(100000000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(100000000),
            kill_switch_armed: false,
        },
        allow_short: false,
        fill_timing: FillTiming::NextOpen,
        fill_model: FillModel::Fixed,
        dividends: Default::default(),
    }
}

#[test]
fn a_screen_chooses_what_the_basket_holds_after_the_same_day() {
    same_as_the_basket(
        "rank_by = 'return(20)'\nhold_if = ['close > sma(30)']",
        "",
        3,
    );
}

#[test]
fn a_score_chooses_the_same_in_a_screen_and_in_a_basket() {
    let rule = "rank_by = 'score'\nhold_if = ['close > sma(30)']";
    let table = "[score]\n'return(20)' = '60%'\n'-atr(10) / close' = '40%'";
    same_as_the_basket(rule, table, 0);
}

fn same_as_the_basket(rule: &str, table: &str, least_stays: usize) {
    let names = [
        "AAA", "BBB", "CCC", "DDD", "EEE", "FFF", "GGG", "HHH", "III", "JJJ",
    ];
    let days = weekdays(320);
    let shares: Vec<Vec<Bar>> = (1..).zip(names).map(|(n, s)| walk(s, n, &days)).collect();
    let ids: Vec<InstrumentId> = names.iter().map(|s| id(s)).collect();
    let body = format!("top = 3\nkeep = 5\n{rule}\nmin_trade = '0.01%'\n{table}");
    let spec = spec(&body).with_symbols(&ids);
    let mut events: Vec<MarketEvent> = shares.concat().into_iter().map(MarketEvent::Bar).collect();
    events.sort_by_key(MarketEvent::ts_ns);
    let cfg = free_of_charge();
    let result = run_replay(spec.clone().build().unwrap().as_mut(), &events, &cfg).unwrap();
    let held_on = |day: i64| -> BTreeSet<InstrumentId> {
        let mut held: BTreeMap<&InstrumentId, Decimal> = BTreeMap::new();
        for fill in result.fills.iter().filter(|f| f.ts_ns / DAY_NS <= day) {
            *held.entry(&fill.instrument).or_default() +=
                fill.side.sign() * fill.fill_qty.as_decimal();
        }
        let held = held.into_iter().filter(|(_, qty)| *qty > Decimal::ZERO);
        held.map(|(id, _)| id.clone()).collect()
    };
    let month = |day: i64| {
        let date = chrono::NaiveDate::from_epoch_days(i32::try_from(day).unwrap()).unwrap();
        date.format("%Y-%m").to_string()
    };
    let (mut before, mut stayed, mut compared) = (BTreeSet::new(), 0, 0);
    for n in 1..days.len() - 5 {
        if month(days[n]) == month(days[n - 1]) {
            continue;
        }
        let pairs: Vec<(&InstrumentId, &[Bar])> = ids
            .iter()
            .zip(&shares)
            .map(|(id, bars)| (id, &bars[..=n]))
            .collect();
        let judged = judge(&spec, &pairs, &before).unwrap();
        let chosen: BTreeSet<InstrumentId> = ids
            .iter()
            .zip(&judged)
            .filter(|(_, one)| one.status.is_held())
            .map(|(id, _)| id.clone())
            .collect();
        stayed += judged
            .iter()
            .filter(|one| one.status == Status::Stays)
            .count();
        assert_eq!(held_on(days[n + 4]), chosen, "{}", month(days[n]));
        compared += usize::from(!chosen.is_empty());
        before = chosen;
    }
    assert!(
        compared > 8 && stayed >= least_stays,
        "{compared} months, {stayed} stayed"
    );
}

#[test]
fn each_symbol_has_its_reason() {
    let rising: Vec<i64> = (100..130).collect();
    let falling: Vec<i64> = (100..130).rev().collect();
    let shares = [
        series("UP", &rising),
        series("DOWN", &falling),
        series("SHORT", &rising[..4]),
        series("FLAT", &[100; 30]),
    ];
    let spec = spec(
        "top = 1\nrank_by = 'return(5)'\nhold_if = ['close >= sma(3)', { any_of = ['rsi(20) > 99', 'return(10) < 5'] }]",
    );
    let judged = judged(&spec, &shares, &[]);
    let status: Vec<Status> = judged.iter().map(|one| one.status).collect();
    assert_eq!(
        status,
        [
            Status::Chosen,
            Status::Out,
            Status::NoAnswer,
            Status::NoRoom
        ]
    );
    let places: Vec<Option<usize>> = judged.iter().map(|one| one.place).collect();
    assert_eq!(places, [Some(1), None, None, Some(2)]);

    // A condition that fails decides, whatever else is not known.
    let against: Vec<_> = judged[1].against().collect();
    assert_eq!(against.len(), 1);
    assert_eq!(against[0].text, "close >= sma(3)");
    assert_eq!(
        against[0].seen,
        [
            ("close".into(), Some(100.0)),
            ("sma(3)".into(), Some(101.0))
        ]
    );
    // `SHORT` has four bars.
    let against: Vec<&str> = judged[2].against().map(|c| c.text.as_str()).collect();
    assert_eq!(against, ["rsi(20) > 99 OR return(10) < 5", "rank_by"]);
}

#[test]
fn a_cross_is_not_known_before_the_second_value() {
    let spec = spec("hold_if = ['close crosses above 105']");
    let of = |closes: &[i64]| judged(&spec, &[series("AAA", closes)], &[])[0].status;
    assert_eq!(of(&[110]), Status::NoAnswer);
    assert_eq!(of(&[100, 110]), Status::Chosen);
    assert_eq!(of(&[100, 110, 111]), Status::Out);
}

#[test]
fn what_is_held_stays_until_it_falls_below_its_place() {
    // The later the letter, the better: EEE is first and AAA is fifth.
    let shares: Vec<Vec<Bar>> = ["AAA", "BBB", "CCC", "DDD", "EEE"]
        .iter()
        .zip(1..)
        .map(|(symbol, n)| series(symbol, &[100, 100 + n]))
        .collect();
    let held = |keep: &str, before: &[&str]| -> Vec<(Status, Option<usize>)> {
        let spec = spec(&format!("top = 2\n{keep}\nrank_by = 'return(1)'"));
        let judged = judged(&spec, &shares, before);
        judged.iter().map(|one| (one.status, one.place)).collect()
    };
    use Status::{Chosen, NoRoom, Stays};
    let row = |status: [Status; 5]| -> Vec<(Status, Option<usize>)> {
        status.into_iter().zip([5, 4, 3, 2, 1].map(Some)).collect()
    };
    let best = row([NoRoom, NoRoom, NoRoom, Chosen, Chosen]);
    assert_eq!(held("", &["AAA", "BBB"]), best);
    assert_eq!(held("keep = 2", &["AAA", "BBB"]), best);
    assert_eq!(held("keep = 4", &[]), best);
    // BBB is fourth and stays, AAA is below place 4, and the best one fills the other place.
    assert_eq!(
        held("keep = 4", &["AAA", "BBB"]),
        row([NoRoom, Stays, NoRoom, NoRoom, Chosen])
    );
    // Never more than `top`, and the better ones stay.
    assert_eq!(
        held("keep = 5", &["AAA", "BBB", "CCC"]),
        row([NoRoom, Stays, Stays, NoRoom, NoRoom])
    );
}

#[test]
fn too_little_turnover_is_a_reason_but_not_for_an_index() {
    // 30 days at 100 with a volume of 1,000: 100,000 a day.
    let shares = [series("AAA", &[100; 30]), series("^GSPC", &[100; 30])];
    let status = |least: &str| -> Vec<Status> {
        let spec = spec(&format!("min_turnover = {{ USD = '{least}' }}"));
        let judged = judged(&spec, &shares, &[]);
        judged.iter().map(|one| one.status).collect()
    };
    assert_eq!(status("100000"), [Status::Chosen, Status::Chosen]);
    let other = spec("min_turnover = { INR = '5' }");
    check_screen(&other, &[id("^GSPC")]).unwrap();
    let said = check_screen(&other, &[id("^GSPC"), id("AAPL")]).unwrap_err();
    assert!(said.to_string().contains("no amount for USD"), "{said}");
    let spec = spec("hold_if = ['close > 1']\nmin_turnover = { USD = '100001' }");
    let judged = judged(&spec, &shares, &[]);
    assert_eq!(judged[0].status, Status::Out);
    let why: Vec<_> = judged[0].against().collect();
    assert_eq!(why[0].text, "turnover(20) >= 100001");
    assert_eq!(why[0].seen, [("turnover(20)".into(), Some(100_000.0))]);
    assert_eq!(judged[1].status, Status::Chosen);
    assert_eq!(usual_turnover(&shares[0]), Some(dec!(100000)));
    assert_eq!(usual_turnover(&shares[0][..19]), None);
    assert_eq!(usual_turnover(&shares[1]), None);
    // 10% of 100,000 a day.
    assert_eq!(days_to_sell(dec!(25000), dec!(100000)), Some(2.5));
}

#[test]
fn a_basket_with_a_limit_on_turnover_leaves_out_what_trades_too_little() {
    let days = weekdays(60);
    let busy = days.iter().map(|d| bar("BUSY", *d, dec!(100), dec!(1000)));
    let quiet = days.iter().map(|d| bar("QUIET", *d, dec!(100), dec!(10)));
    let mut events: Vec<MarketEvent> = busy.chain(quiet).map(MarketEvent::Bar).collect();
    events.sort_by_key(MarketEvent::ts_ns);
    let spec = spec("min_turnover = { usd = '50000' }").with_symbols(&[id("BUSY"), id("QUIET")]);
    let cfg = free_of_charge();
    let result = run_replay(spec.build().unwrap().as_mut(), &events, &cfg).unwrap();
    let bought: BTreeSet<&str> = result.fills.iter().map(|f| f.instrument.symbol()).collect();
    assert_eq!(bought, BTreeSet::from(["BUSY"]));
}

fn dividend(symbol: &str, day: i64, amount: Decimal) -> Dividend {
    Dividend {
        instrument: id(symbol),
        ex_ns: day * DAY_NS + DAY_NS * 29 / 48,
        amount,
    }
}

#[test]
fn the_dividends_of_the_last_year_count_from_their_day() {
    let days = weekdays(300);
    let bars: Vec<Bar> = days
        .iter()
        .map(|d| bar("PAYS", *d, dec!(50), dec!(1000)))
        .collect();
    // One more than a year before the last bar, one within it, and one on the day after.
    let last = days[299];
    let paid = [
        dividend("PAYS", last - 365, dec!(9)),
        dividend("PAYS", last - 100, dec!(1)),
        dividend("PAYS", last, dec!(0.5)),
        dividend("PAYS", last + 1, dec!(7)),
    ];
    let seen = |first: i64, upto: usize, figures: Option<ShareFigures>| {
        let known = figures.unwrap_or_else(|| ShareFigures::with_dividends(first * DAY_NS, &paid));
        let mut figures = Figures::default();
        figures.insert(id("PAYS"), known);
        let spec = spec("hold_if = ['dividend_yield > 0.02']").with_figures(figures);
        let one = judged(&spec, &[bars[..upto].to_vec()], &[]).remove(0);
        (one.status, one.checks[0].seen[0].1)
    };
    assert_eq!(seen(days[0], 300, None), (Status::Chosen, Some(0.03)));
    // The day before, the last dividend was not paid yet and the first one still counted.
    let (status, paid_before) = seen(days[0], 299, None);
    assert_eq!(status, Status::Chosen);
    assert!((paid_before.unwrap() - 0.2).abs() < 1e-9, "{paid_before:?}");
    // Dividends that are known for less than a year, or not at all, are not taken for none.
    assert_eq!(seen(last - 364, 300, None), (Status::NoAnswer, None));
    let unknown = Some(ShareFigures::without_dividends());
    assert_eq!(seen(days[0], 300, unknown), (Status::NoAnswer, None));
}

#[test]
fn what_cannot_pay_dividends_is_not_called_a_failure() {
    let shares = [series("^GSPC", &[100; 30]), series("AAA", &[100; 30])];
    let mut figures = Figures::default();
    figures.insert(id("AAA"), ShareFigures::with_dividends(0, &[]));
    let rule =
        "top = 2\nrank_by = 'dividend_yield'\nhold_if = ['dividend_yield >= 0', 'close > 200']";
    let spec = spec(rule);
    let without = judge(&spec, &[], &BTreeSet::new()).unwrap_err().to_string();
    assert!(
        without.contains("the rules look at dividend_yield"),
        "{without}"
    );
    let judged = judged(&spec.with_figures(figures), &shares, &[]);
    assert_eq!(judged[0].status, Status::DoesNotApply);
    let why: Vec<&str> = judged[0].against().map(|c| c.text.as_str()).collect();
    assert_eq!(why, ["dividend_yield >= 0", "rank_by"]);
    assert_eq!(judged[1].status, Status::Out);
}

#[test]
fn one_condition_of_several_is_enough_where_another_cannot_apply() {
    let shares = [series("^GSPC", &[100; 30]), series("BTC-USD", &[100; 30])];
    let status = |any: &str, also: &str| {
        let spec = spec(&format!("hold_if = [{{ any_of = [{any}] }}{also}]"));
        let spec = spec.with_figures(Figures::default());
        judged(&spec, &shares, &[])
            .into_iter()
            .map(|j| j.status)
            .collect::<Vec<_>>()
    };
    let paid = "'dividend_yield > 0'";
    let with = |other: &str| format!("{paid}, '{other}'");
    assert_eq!(status(&with("close > 1"), ""), [Status::Chosen; 2]);
    assert_eq!(status(&with("close > 200"), ""), [Status::Out; 2]);
    assert_eq!(status(&with("close > sma(50)"), ""), [Status::NoAnswer; 2]);
    let both = format!("{paid}, 'dividend_yield < 1'");
    assert_eq!(status(&both, ""), [Status::DoesNotApply; 2]);
    // Alone it is still needed.
    assert_eq!(
        status(&with("close > 1"), ", 'dividend_yield > 0'"),
        [Status::DoesNotApply; 2]
    );
}

#[test]
fn a_yield_at_the_limit_is_not_above_it() {
    let days = weekdays(300);
    let yields = |close: Decimal, paid: &[Decimal], rule: &str| {
        let bars: Vec<Bar> = days
            .iter()
            .map(|d| bar("PAYS", *d, close, dec!(1000)))
            .collect();
        let paid: Vec<Dividend> = (1..)
            .zip(paid)
            .map(|(n, amount)| dividend("PAYS", days[299] - 10 * n, *amount))
            .collect();
        let mut figures = Figures::default();
        figures.insert(id("PAYS"), ShareFigures::with_dividends(0, &paid));
        let spec = spec(&format!("hold_if = ['{rule}']")).with_figures(figures);
        judged(&spec, &[bars], &[])[0].status
    };
    assert_eq!(
        yields(dec!(10), &[dec!(0.1), dec!(0.2)], "dividend_yield > 0.03"),
        Status::Out
    );
    for percent in 1..=9 {
        for close in [dec!(3.07), dec!(41.3), dec!(77), dec!(1234.5)] {
            let limit = Decimal::new(percent, 2);
            let paid = [close * limit];
            let above = format!("dividend_yield > {limit}");
            assert_eq!(yields(close, &paid, &above), Status::Out, "{close} {limit}");
            let least = format!("dividend_yield >= {limit}");
            assert_eq!(
                yields(close, &paid, &least),
                Status::Chosen,
                "{close} {limit}"
            );
        }
    }
}

#[test]
fn a_figure_has_no_bars_and_belongs_to_the_symbol() {
    for wrong in [
        "dividend_yield[5] > 0",
        "dividend_yield on 1w > 0",
        "dividend_yield of KO > 0",
    ] {
        let spec = spec(&format!("hold_if = ['{wrong}']"));
        let said = check_screen(&spec, &[id("AAPL")]).unwrap_err().to_string();
        assert!(said.contains("no `[n]`, `on` or `of`"), "{said}");
    }
    let spec = spec("hold_if = ['dividend_yield > 0.03']");
    assert!(spec.figure_names().unwrap() == ["dividend_yield"] && spec.warmup_bars() >= 253);
    let said = spec
        .with_symbols(&[id("AAPL")])
        .build()
        .err()
        .unwrap()
        .to_string();
    assert!(said.contains("this command does not know"), "{said}");
}

#[test]
fn money_and_plain_numbers_are_told_apart() {
    let found = |condition: &str| {
        in_one_currency(&spec(&format!("hold_if = ['rsi(14) < 70', '{condition}']"))).unwrap()
    };
    for condition in [
        "close > 100",
        "turnover(20) > 50000000",
        "avg_volume(20) * close > 50000000",
        "close + 5 > sma(200)",
        "100 < sma(20)",
        "close > 0.1 * close of ^GSPC",
        "close * close > sma(20)",
    ] {
        assert_eq!(found(condition).as_deref(), Some(condition));
    }
    for condition in [
        "close > sma(200)",
        "close > 1.02 * highest(20)",
        "macd(12, 26, 9) > 0",
        "return(126) > return(126) of ^GSPC",
        "close of ^GSPC > sma(200) of ^GSPC",
        "close / sma(200) > 1.1",
        "volume > 2 * avg_volume(20)[1]",
        "atr(20) / close < 0.03",
        "close - sma(20) > atr(14)",
        "dividend_yield > 0.03",
    ] {
        assert_eq!(found(condition), None, "{condition}");
    }
}

#[test]
fn a_score_adds_places_and_not_values() {
    // return(1) of 1, 2, 3 and 400%, and the volume the other way round.
    let share = |symbol: &str, close: i64, volume: i64| {
        let mut bars = series(symbol, &[100, close]);
        bars[1].volume = Decimal::from(volume);
        bars
    };
    let shares = [
        share("AAA", 101, 40),
        share("BBB", 102, 30),
        share("CCC", 103, 30),
        share("DDD", 500, 10),
        share("EEE", 90, 90),
    ];
    let table = "top = 2\nrank_by = 'score'\nhold_if = ['close > 100']\n[score]\n'return(1)' = '70%'\n'volume' = '30%'";
    let found = judged(&spec(table), &shares, &[]);
    // EEE did not pass, so nobody is compared with it. Places in return: 0, 33.3, 66.7, 100; in volume: 100, 50, 50, 0.
    let round = |rank: f64| (rank * 10.0).round() / 10.0;
    let ranks: Vec<Option<f64>> = found.iter().map(|one| one.rank.map(round)).collect();
    assert_eq!(
        ranks,
        [Some(30.0), Some(38.3), Some(61.7), Some(70.0), None]
    );
    assert_eq!(found[1].parts[1], ("volume".to_string(), 50.0));
    assert!(found[4].parts.is_empty());
    let status: Vec<Status> = found.iter().map(|one| one.status).collect();
    use Status::{Chosen, NoRoom, Out};
    assert_eq!(status, [NoRoom, NoRoom, Chosen, Chosen, Out]);

    // Without one part there is no score, and the others are ranked among themselves.
    let more = [&shares[..2], &[series("NEW", &[150])]].concat();
    let found = judged(&spec(table), &more, &[]);
    assert_eq!((found[2].status, found[2].rank), (Status::NoAnswer, None));
    assert_eq!(found[2].against().next().unwrap().text, "score");
    assert_eq!(found[0].rank.map(round), Some(30.0));
}

#[test]
fn a_score_has_nearby_weights_to_try() {
    let table = "top = 2\nrank_by = 'score'\n[score]\n'volume' = '33.3%'\n'close / open' = '66.7%'";
    let spec = spec(table).with_symbols(&[id("AAPL"), id("MSFT")]);
    let nearby = spec.parameter_neighbourhood();
    let weights: Vec<String> = nearby.iter().map(|one| one.params_label()).collect();
    let first = "every=month top=2 score=close/open:33.35%,volume:66.65%";
    assert!(
        weights.iter().any(|label| label.starts_with(first)),
        "{weights:#?}"
    );
    for one in &nearby {
        one.clone().build().unwrap();
    }
}

#[test]
fn files_that_cannot_screen_are_refused() {
    let refusal = |text: &str| {
        let spec = TomlStrategySpec::from_toml(text).unwrap();
        check_screen(&spec, &[id("AAPL"), id("MSFT")])
            .unwrap_err()
            .to_string()
    };
    let basket = "name = 'b'\nkind = 'rebalance'\nevery = 'month'\n";
    let ranked = "top = 2\nrank_by = 'return(5)'";
    for (text, why) in [
        (
            "name = 'b'\nkind = 'breakout'\nsize = '5%'".to_string(),
            "needs a basket file",
        ),
        (basket.to_string(), "nothing to choose by"),
        (
            format!("{basket}[weights]\nAAPL = '5%'"),
            "can't have [weights]",
        ),
        (format!("{basket}keep = 5"), "needs top and rank_by"),
        (
            format!("{basket}top = 2\nrank_by = 'score'"),
            "needs a table",
        ),
        (
            format!("{basket}{ranked}\n[score]\nclose = '100%'"),
            "only with rank_by = \"score\"",
        ),
        (
            format!("{basket}top = 2\nrank_by = 'score'\n[score]\nclose = '90%'"),
            "add up to 90%",
        ),
        (
            format!("{basket}top = 2\nrank_by = 'score'\n[score]\n'close >' = '100%'"),
            "[score] \"close >\"",
        ),
        (format!("{basket}{ranked}\nkeep = 1"), "less than top"),
        (
            format!("{basket}min_turnover = {{ INR = '5' }}"),
            "no amount for USD",
        ),
        (
            format!("{basket}min_turnover = {{ USD = '-5' }}"),
            "above 0",
        ),
        (
            format!("{basket}min_turnover = {{ USD = '5', usd = '6' }}"),
            "two amounts",
        ),
        (format!("{basket}min_turnover = {{}}"), "needs a currency"),
        (
            "name = 'b'\nkind = 'rebalance'\ndrift = '5%'\nmin_turnover = { USD = '5' }"
                .to_string(),
            "every",
        ),
    ] {
        let said = refusal(&text);
        assert!(said.contains(why), "{text}\n{said}");
    }
    // A list that is shorter than `top` is no mistake.
    let spec = spec("top = 30\nrank_by = 'return(5)'");
    check_screen(&spec, &[id("AAPL"), id("MSFT")]).unwrap();
}

#[test]
fn new_settings_make_another_rule_and_old_files_stay_the_same_one() {
    let body = "top = 4\nrank_by = 'return(126)'";
    let settings = |more: &str| spec(&format!("{body}\n{more}")).signal_settings();
    assert_eq!(
        settings("").0,
        "rebalance every=month top=4 return(126) weights=equal hold_if=[] rank_by=return(126) min_trade=0.5%"
    );
    assert_ne!(settings("").1, settings("keep = 8").1);
    assert_ne!(settings("keep = 9").1, settings("keep = 8").1);
    assert_ne!(settings("").1, settings("min_turnover = { USD = '5' }").1);
    assert_eq!(
        settings("min_turnover = { usd = '5.0' }").1,
        settings("min_turnover = { USD = '5' }").1
    );
    assert_ne!(
        settings("min_turnover = { USD = '10000000000000000.01' }").1,
        settings("min_turnover = { USD = '10000000000000000.02' }").1
    );
}

#[test]
fn a_share_at_its_price_limit_is_noticed() {
    let day = |close: Decimal, n: usize| bar("AAA.NS", weekdays(n + 1)[n], close, dec!(1000));
    // 2 January 2025 was a Thursday.
    let bars = [day(dec!(100), 0), day(dec!(105), 1)];
    let bars = bars.map(|mut bar| {
        bar.instrument = id("AAA.NS");
        bar
    });
    assert_eq!(locked(&bars), LimitDay::Up);
    assert!(locked(&bars).stops(Side::Buy));
    assert_eq!(locked(&bars[..1]), LimitDay::Free);
}

#[test]
fn a_small_change_of_a_weight_makes_another_rule() {
    let settings = |first: &str, second: &str| {
        let rule = format!(
            "top = 2\nrank_by = 'score'\n[score]\n'return(20)' = '{first}'\n'close' = '{second}'"
        );
        spec(&rule).signal_settings()
    };
    assert_ne!(
        settings("50.001%", "49.999%").1,
        settings("49.999%", "50.001%").1
    );
    assert_eq!(settings("50.0%", "50%"), settings("50%", "50.00%"));
}

#[test]
fn a_limit_on_turnover_is_known_by_its_exact_amount() {
    let hash = |least: &str| {
        let rule = format!("min_turnover = {{ USD = '{least}' }}");
        spec(&rule).signal_settings().1
    };
    assert_ne!(hash("50000000.000000001"), hash("50000000.000000002"));
    assert_eq!(hash("50000000"), hash("50000000.00"));
}
