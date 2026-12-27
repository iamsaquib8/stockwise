//! Orders of `run` in the paper account get what the same orders get in a backtest: the same part of the
//! volume at the same price, whether the day is followed live or looked at afterwards.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::{BTreeMap, BTreeSet};
use stockwise_bus::EventEnvelope;
use stockwise_engine::{
    CostModel, FillModel, FillTiming, LimitedBy, NewPrice, OrderSize, PaperBackplane, ReplayConfig,
    ReplayResult, Strategy, StrategyContext, run_replay_after,
};
use stockwise_types::{
    Bar, Currency, ExecutionEvent, Fill, InstrumentId, MarketEvent, Money, OrderIntent, OrderType,
    Price, Qty, RiskLimits, SessionState, Side, Split, SplitRatio, Tick, TimeInForce,
};

use Side::{Buy, Sell};

const MINUTE_NS: i64 = 60 * 1_000_000_000;
const DAY_NS: i64 = 24 * 60 * MINUTE_NS;
/// Monday, 6 January 2025, counted from 1970-01-01.
const JAN_6: i64 = 20_094;
const NAMES: [&str; 3] = ["AAPL", "MSFT", "NVDA"];
const INDIAN: [&str; 3] = ["TINY.NS", "SMALL.NS", "OTHER.BO"];
/// Minutes of a day in these tests.
const MINUTES: i64 = 5;

fn px(v: Decimal) -> Price {
    Price::try_new(v).unwrap()
}

fn inst(raw: &str) -> InstrumentId {
    raw.parse().unwrap()
}

fn open_ns(day: i64) -> i64 {
    (JAN_6 + day) * DAY_NS + 14 * 60 * MINUTE_NS + 30 * MINUTE_NS
}

fn risk() -> RiskLimits {
    RiskLimits {
        max_order_notional: dec!(100_000_000),
        max_position_weight_pct: dec!(100),
        max_daily_loss: dec!(100_000_000),
        kill_switch_armed: false,
    }
}

/// A day of one share: its first minutes, and the bar of the whole day.
#[derive(Clone)]
struct Day {
    minutes: Vec<Bar>,
    whole: Bar,
}

/// The open of a share on a day: 14:30 UTC, or 03:45 in India.
fn open_of(name: &str, day: i64) -> i64 {
    let indian = name.ends_with(".NS") || name.ends_with(".BO");
    open_ns(day) - if indian { 645 * MINUTE_NS } else { 0 }
}

/// `volumes` are those of the minutes. The rest of the day trades `later`.
fn day(name: &str, day: i64, open: Decimal, close: Decimal, volumes: &[i64], later: i64) -> Day {
    let bar = |from_ns, len_ns, close, volume: i64| Bar {
        instrument: inst(name),
        open_ts_ns: from_ns,
        close_ts_ns: from_ns + len_ns - 1,
        open: px(open),
        high: px(open.max(close)),
        low: px(open.min(close)),
        close: px(close),
        volume: Decimal::from(volume),
    };
    let minutes = volumes.iter().zip(0..);
    Day {
        minutes: minutes
            .map(|(v, n)| bar(open_of(name, day) + n * MINUTE_NS, MINUTE_NS, open, *v))
            .collect(),
        whole: bar(
            open_of(name, day),
            390 * MINUTE_NS,
            close,
            volumes.iter().sum::<i64>() + later,
        ),
    }
}

fn market(id: &str, name: &str, side: Side, qty: i64) -> OrderIntent {
    OrderIntent::Submit {
        client_order_id: id.into(),
        instrument: inst(name),
        side,
        qty: Qty::new(Decimal::from(qty)),
        order_type: OrderType::Market,
        tif: TimeInForce::Ioc,
    }
}

/// Orders by the day after whose close they are sent.
type Plan = Vec<(i64, OrderIntent)>;

struct Script {
    plan: Plan,
    last: InstrumentId,
    day: i64,
}

impl Strategy for Script {
    fn name(&self) -> &str {
        "script"
    }

    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        _: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        if *env.payload.instrument() != self.last {
            return Vec::new();
        }
        self.day += 1;
        let now = self.plan.iter().filter(|(day, _)| *day == self.day);
        now.map(|(_, order)| order.clone()).collect()
    }

    fn on_execution(&mut self, _: &EventEnvelope<ExecutionEvent>, _: &StrategyContext<'_>) {}
}

/// What has to be the same of a fill.
type Got = (String, i64, Side, Decimal, Decimal, Decimal);

fn got(fills: &[Fill]) -> Vec<Got> {
    let mut all: Vec<_> = fills
        .iter()
        .map(|f| {
            (
                f.client_order_id.clone(),
                f.ts_ns.div_euclid(DAY_NS) - JAN_6,
                f.side,
                f.fill_qty.as_decimal(),
                f.fill_price.as_decimal(),
                f.fee.amount,
            )
        })
        .collect();
    all.sort_by_key(|g| (g.0.clone(), g.1));
    all
}

/// How the paper account hears of a day.
#[derive(Debug, Clone, Copy, PartialEq)]
enum How {
    /// A quote at the open, then minute by minute, then the whole day.
    Live,
    /// Only the quote and the whole day.
    Late,
    /// The minutes and then the day, both once it is over, and all of it twice.
    Afterwards,
}

struct Setup {
    /// Days of each share. Those before `first` only say what is usual.
    days: Vec<Vec<Day>>,
    first: usize,
    plan: Plan,
    cash: Decimal,
    costs: CostModel,
}

impl Setup {
    fn currency(&self) -> Currency {
        let first = &self.days[0][0].whole.instrument;
        first.infer_currency(Currency::USD)
    }

    fn backtest(&self) -> Vec<Got> {
        got(&self.tested().fills)
    }

    fn tested(&self) -> ReplayResult {
        let events = |days: &[Vec<Day>]| -> Vec<_> {
            let bars = days.iter().flatten().map(|d| d.whole.clone());
            bars.map(MarketEvent::Bar).collect()
        };
        let (before, tested) = self.days.split_at(self.first);
        let cfg = ReplayConfig {
            initial_cash: Money::new(self.cash, self.currency()),
            cost_model: self.costs.clone(),
            risk_limits: risk(),
            allow_short: false,
            fill_timing: FillTiming::NextOpen,
            fill_model: FillModel::default(),
            dividends: Default::default(),
        };
        let mut script = Script {
            plan: self.plan.clone(),
            last: self.days[0].last().unwrap().whole.instrument.clone(),
            day: i64::try_from(self.first).unwrap() - 1,
        };
        run_replay_after(&mut script, &events(before), &events(tested), &cfg).unwrap()
    }

    fn paper(&self, how: How) -> Vec<Got> {
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        let currency = self.currency();
        paper.deposit(Money::new(self.cash, currency)).unwrap();
        let mut sizes: BTreeMap<InstrumentId, OrderSize> = BTreeMap::new();
        let mut marks = BTreeMap::new();
        for (n, shares) in self.days.iter().enumerate() {
            if n >= self.first {
                self.follow(&mut paper, shares, &marks, how);
            }
            for share in shares {
                let bar = &share.whole;
                sizes.entry(bar.instrument.clone()).or_default().learn(bar);
                marks.insert(bar.instrument.clone(), bar.close);
            }
            let end_ns = shares[0].whole.close_ts_ns;
            for (_, order) in self.plan.iter().filter(|(day, _)| *day == n as i64) {
                let id = order.instrument();
                let costs = CostModel {
                    size: Some(sizes[id].clone().limited(LimitedBy::Day)),
                    ..self.costs.clone()
                };
                let next_day = end_ns.div_euclid(DAY_NS) * DAY_NS + DAY_NS;
                paper.set_allow_short(false);
                paper
                    .submit_for_next_price(
                        order,
                        marks[id],
                        currency,
                        &costs,
                        &risk(),
                        &marks,
                        next_day,
                    )
                    .unwrap();
                paper.set_allow_short(true);
            }
        }
        got(&paper.ledger().fills)
    }

    fn follow(
        &self,
        paper: &mut PaperBackplane,
        shares: &[Day],
        marks: &BTreeMap<InstrumentId, Price>,
        how: How,
    ) {
        let (opened, ended) = (shares[0].whole.open_ts_ns, shares[0].whole.close_ts_ns);
        let mut marks = marks.clone();
        marks.extend(
            shares
                .iter()
                .map(|s| (s.whole.instrument.clone(), s.whole.open)),
        );
        let quotes = |second: i64| -> Vec<NewPrice> {
            let quote = |s: &Day| NewPrice {
                event: MarketEvent::Tick(Tick {
                    instrument: s.whole.instrument.clone(),
                    ts_ns: opened + second * 1_000_000_000,
                    last: s.whole.open,
                    size: Qty::new(dec!(1)),
                    bid: None,
                    ask: None,
                    session: SessionState::Regular,
                }),
                opened_ns: Some(opened),
                whole: None,
            };
            shares.iter().map(quote).collect()
        };
        let whole: Vec<_> = shares.iter().map(|s| s.whole.clone()).collect();
        let count = shares[0].minutes.len();
        let minute =
            |n: usize| -> Vec<Bar> { shares.iter().map(|s| s.minutes[n].clone()).collect() };
        match how {
            How::Live | How::Late => {
                paper
                    .on_prices(quotes(1), &risk(), &marks, opened + MINUTE_NS / 2)
                    .unwrap();
                for n in 0..if how == How::Live { count } else { 0 } {
                    let now_ns = opened + (n as i64 + 1) * MINUTE_NS;
                    paper
                        .on_volume(minute(n), false, &risk(), &marks, now_ns)
                        .unwrap();
                    // A later quote changes nothing for an order that has its price.
                    let later = n as i64 * 60 + 61;
                    paper
                        .on_prices(
                            quotes(later),
                            &risk(),
                            &marks,
                            opened + later * 1_000_000_000,
                        )
                        .unwrap();
                }
                let bars = whole
                    .into_iter()
                    .map(|b| MarketEvent::Bar(b).into())
                    .collect();
                paper.on_prices(bars, &risk(), &marks, ended).unwrap();
            }
            How::Afterwards => {
                for _ in 0..2 {
                    for n in 0..count {
                        let bars = minute(n).into_iter().map(|b| MarketEvent::Bar(b).into());
                        paper
                            .on_prices(bars.collect(), &risk(), &marks, ended)
                            .unwrap();
                    }
                    paper
                        .on_volume(whole.clone(), false, &risk(), &marks, ended)
                        .unwrap();
                }
            }
        }
    }

    fn same(&self, what: &str) -> Vec<Got> {
        let tested = self.backtest();
        for how in [How::Live, How::Late, How::Afterwards] {
            assert_eq!(self.paper(how), tested, "{what} {how:?}");
        }
        tested
    }
}

/// Three weeks of a share that trades 10,000 a day and moves 2% each day, and then `then`.
fn moving(names: &[&str], then: impl Fn(&str, i64) -> Day, count: i64) -> Vec<Vec<Day>> {
    let close = |n: i64| if n % 2 == 0 { dec!(100) } else { dec!(102) };
    (0..21 + count)
        .map(|n| {
            let one = |name: &&str| {
                if n < 21 {
                    day(name, n, close(n), close(n), &[2_000; 5], 0)
                } else {
                    then(name, n)
                }
            };
            names.iter().map(one).collect()
        })
        .collect()
}

fn quiet(name: &str, n: i64) -> Day {
    day(name, n, dec!(100), dec!(100), &[2_000; 5], 0)
}

#[test]
fn a_large_buy_is_cut_and_pays_for_its_size_and_its_rest_is_cancelled() {
    let setup = Setup {
        days: moving(&["AAPL"], quiet, 3),
        first: 20,
        plan: vec![(20, market("big", "AAPL", Buy, 5_000))],
        cash: dec!(10_000_000),
        costs: CostModel::us_zero(),
    };
    let fills = setup.same("cut");
    // A tenth of 10,000 shares. The usual move is about 2% and the share of the volume 10%, so its root is
    // 0.316: 100 costs 0.05% + 0.63% more.
    assert_eq!(fills.len(), 1);
    assert_eq!((fills[0].1, fills[0].3), (21, dec!(1_000)));
    let paid = fills[0].4;
    assert!(paid > dec!(100.66) && paid < dec!(100.69), "{paid}");
}

#[test]
fn a_large_sale_goes_on_at_the_next_opens_until_all_is_sold() {
    let mut plan = vec![];
    for (n, day) in (20..23).enumerate() {
        plan.push((day, market(&format!("b{n}"), "AAPL", Buy, 900)));
    }
    plan.push((23, market("s-1", "AAPL", Sell, 2_700)));
    // A strategy can ask again while the first sale is not done.
    plan.push((24, market("s-2", "AAPL", Sell, 1_700)));
    let setup = Setup {
        days: moving(&["AAPL"], quiet, 7),
        first: 20,
        plan,
        cash: dec!(10_000_000),
        costs: CostModel::us_zero(),
    };
    let fills = setup.same("sale");
    let sold: Vec<_> = fills.iter().filter(|f| f.2 == Sell).collect();
    let parts: Vec<_> = sold.iter().map(|f| (f.0.as_str(), f.1, f.3)).collect();
    assert_eq!(
        parts,
        [
            ("s-1", 24, dec!(1_000)),
            ("s-1", 25, dec!(1_000)),
            ("s-1", 26, dec!(700))
        ]
    );
}

#[test]
fn a_day_without_trading_fills_nothing_and_the_order_waits_for_the_next() {
    let then = |name: &str, n| {
        if n == 21 {
            day(name, n, dec!(100), dec!(100), &[0; 5], 0)
        } else {
            quiet(name, n)
        }
    };
    let setup = Setup {
        days: moving(&["AAPL"], then, 3),
        first: 20,
        plan: vec![(20, market("wait", "AAPL", Buy, 10))],
        cash: dec!(100_000),
        costs: CostModel::none(),
    };
    let fills = setup.same("idle");
    assert_eq!((fills.len(), fills[0].1), (1, 22));
}

fn quiet_at(name: &str, n: i64, price: i64) -> Day {
    day(name, n, price.into(), price.into(), &[2_000; 5], 0)
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: i64) -> i64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (self.0 >> 33) as i64 % n
    }
}

/// With shares that are often locked at a price limit when the `names` are Indian.
fn random_setup(seed: u64, names: [&'static str; 3]) -> Setup {
    let indian = names == INDIAN;
    let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let mut last = [dec!(100); 3];
    let mut days = Vec::new();
    for n in 0..12 {
        let mut shares = Vec::new();
        for (name, last) in names.iter().zip(&mut last) {
            let near = |random: &mut Random, p: Decimal| {
                (p * Decimal::from(94 + random.below(13)) / dec!(100)).round_dp(2)
            };
            let mut open = near(&mut random, *last);
            let mut close = near(&mut random, open);
            if indian && random.below(3) > 0 {
                let part = [dec!(0.02), dec!(0.05), dec!(0.1), dec!(0.2)][random.below(4) as usize];
                let paise = *last * dec!(100);
                open = if random.below(2) == 0 {
                    (paise * (dec!(1) + part)).floor() / dec!(100)
                } else {
                    (paise * (dec!(1) - part)).ceil() / dec!(100)
                };
                // Some trade away from the limit later.
                if random.below(4) > 0 {
                    close = open;
                }
            }
            *last = close;
            // Some days have hardly any trading, and some of it comes after the minutes that are looked at.
            let most = [10, 400, 3_000, 20_000][random.below(4) as usize];
            let volumes: Vec<_> = (0..MINUTES).map(|_| random.below(most)).collect();
            let later = random.below(most * 4);
            shares.push(day(name, n, open, close, &volumes, later));
        }
        days.push(shares);
    }
    let first = 3 + random.below(3);
    let (mut plan, mut seen) = (Vec::new(), BTreeSet::new());
    for n in first..11 {
        for _ in 0..random.below(4) {
            let name = names[random.below(3) as usize];
            let side = if random.below(5) < 3 { Buy } else { Sell };
            // One buy and one sale of a share a day: strategies send no more.
            if seen.insert((n, name, side == Buy)) {
                let most = [20, 400, 3_000][random.below(3) as usize];
                // All of one strategy, which counts its orders.
                let id = format!("s-{}", seen.len());
                plan.push((n, market(&id, name, side, 1 + random.below(most))));
            }
        }
    }
    Setup {
        days,
        first: usize::try_from(first).unwrap(),
        plan,
        cash: [dec!(5_000), dec!(60_000), dec!(5_000_000)][random.below(3) as usize],
        costs: [CostModel::us_zero(), CostModel::in_delivery()][random.below(2) as usize].clone(),
    }
}

/// Runs 100 sequences. Set `STOCKWISE_RANDOM_SEQUENCES` to try more.
#[test]
fn random_orders_get_the_same_in_the_paper_account_as_in_a_backtest() {
    let wanted = std::env::var("STOCKWISE_RANDOM_SEQUENCES");
    let count = wanted.ok().and_then(|n| n.parse().ok()).unwrap_or(100);
    let (mut fills, mut parts) = (0, 0);
    for seed in 1..=count {
        let setup = random_setup(seed, NAMES);
        let same = setup.same(&format!("seed {seed}"));
        fills += same.len();
        for (_, order) in &setup.plan {
            let OrderIntent::Submit { qty, .. } = order else {
                unreachable!()
            };
            let own = same.iter().filter(|f| f.0 == order.client_order_id());
            let filled: Decimal = own.map(|f| f.3).sum();
            parts += usize::from(filled > dec!(0) && filled < qty.as_decimal());
        }
    }
    assert!(fills > 400 && parts > 50, "{fills} fills, {parts} cut");
}

/// The same with Indian shares, which are often locked at a price limit.
#[test]
fn random_orders_wait_on_locked_days_in_the_paper_account_as_in_a_backtest() {
    let (mut fills, mut locked) = (0, 0);
    for seed in 1..=100 {
        let setup = random_setup(seed, INDIAN);
        fills += setup.same(&format!("seed {seed}")).len();
        locked += setup.tested().volume.locked.len();
    }
    assert!(fills > 200 && locked > 50, "{fills} fills, {locked} locked");
}

fn tiny(n: i64, open: Decimal, close: Decimal) -> Day {
    day("TINY.NS", n, open, close, &[2_000; 5], 0)
}

#[test]
fn a_sale_waits_until_the_share_leaves_its_lower_limit_and_a_buy_ends_at_the_upper_one() {
    let then = |_: &str, n| match n {
        // 100 the day before. Down 5% twice, then away from the limit after the open, at which a sale fills.
        22 => tiny(n, dec!(95), dec!(95)),
        23 => tiny(n, dec!(90.25), dec!(90.25)),
        24 => tiny(n, dec!(85.74), dec!(88)),
        // Up 5% and locked, and the next day free.
        25 => tiny(n, dec!(92.4), dec!(92.4)),
        26 => tiny(n, dec!(93), dec!(93)),
        _ => quiet("TINY.NS", n),
    };
    let setup = Setup {
        days: moving(&["TINY.NS"], then, 7),
        first: 20,
        plan: vec![
            (20, market("b-1", "TINY.NS", Buy, 10)),
            (21, market("s-1", "TINY.NS", Sell, 10)),
            (24, market("b-2", "TINY.NS", Buy, 10)),
            (25, market("b-3", "TINY.NS", Buy, 10)),
        ],
        cash: dec!(100_000),
        costs: CostModel::none(),
    };
    let fills = setup.same("locked");
    let days: Vec<_> = fills.iter().map(|f| (f.0.as_str(), f.1)).collect();
    assert_eq!(days, [("b-1", 21), ("b-3", 26), ("s-1", 24)]);
    let sold = fills[2].4;
    assert!(sold > dec!(85) && sold < dec!(85.74), "{sold}");
}

/// While every price of the day is that of the limit, nobody knows whether the day stays locked.
#[test]
fn an_order_at_a_limit_is_booked_when_another_price_trades() {
    let past = moving(&["TINY.NS"], quiet, 0);
    let size = OrderSize::from_bars(past.iter().map(|d| &d[0].whole)).unwrap();
    // 100 the day before.
    let mut today = tiny(21, dec!(105), dec!(105));
    today.minutes[2].low = px(dec!(104.95));
    let booked_after = |size: OrderSize, side| {
        let inr = Currency::INR;
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        paper.deposit(Money::new(dec!(100_000), inr)).unwrap();
        let costs = CostModel {
            size: Some(size),
            ..CostModel::none()
        };
        let none = BTreeMap::new();
        let placed_ns = open_of("TINY.NS", 21) - MINUTE_NS;
        paper.set_allow_short(true);
        let order = market("o", "TINY.NS", side, 10);
        let last = px(dec!(100));
        paper
            .submit_for_next_price(&order, last, inr, &costs, &risk(), &none, placed_ns)
            .unwrap();
        let booked = today.minutes.iter().position(|minute| {
            let now_ns = minute.close_ts_ns;
            let event = MarketEvent::Bar(minute.clone());
            let got = paper.on_market(&event, &risk(), &none, now_ns).unwrap();
            matches!(got[..], [ExecutionEvent::Filled(_)])
        });
        (booked, paper.ledger().fills.first().map(|f| f.ts_ns))
    };
    let open = open_of("TINY.NS", 21);
    let by_day = size.clone().limited(LimitedBy::Day);
    // It has the price and the time of the open.
    assert_eq!(booked_after(by_day.clone(), Buy), (Some(2), Some(open)));
    // At the upper limit a sale finds a buyer at once.
    assert_eq!(booked_after(by_day.clone(), Sell), (Some(0), Some(open)));
    // An order that an older version placed is booked as that version would.
    let mut old = serde_json::to_value(&by_day).unwrap();
    let limit = old["limit"].as_object_mut().unwrap();
    assert_eq!(limit.remove("price_limits"), Some(true.into()));
    let old = serde_json::from_value(old).unwrap();
    assert_eq!(booked_after(old, Buy), (Some(0), Some(open)));
}

/// A split of ten to one while the share is locked: the limit is counted from the close in new shares.
#[test]
fn a_share_that_is_split_while_it_is_locked_stays_locked() {
    let past = moving(&["TINY.NS"], quiet, 0);
    let mut size = OrderSize::from_bars(past.iter().map(|d| &d[0].whole)).unwrap();
    let inr = Currency::INR;
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    paper.deposit(Money::new(dec!(100_000), inr)).unwrap();
    let none = BTreeMap::new();
    let place = |paper: &mut PaperBackplane, size: &OrderSize, order: OrderIntent, n| {
        let costs = CostModel {
            size: Some(size.clone().limited(LimitedBy::Day)),
            ..CostModel::none()
        };
        let (at, last) = (open_of("TINY.NS", n) - MINUTE_NS, px(dec!(100)));
        paper
            .submit_for_next_price(&order, last, inr, &costs, &risk(), &none, at)
            .unwrap();
    };
    let show = |paper: &mut PaperBackplane, day: Day| {
        let ended_ns = day.whole.close_ts_ns;
        let event = MarketEvent::Bar(day.whole);
        paper.on_market(&event, &risk(), &none, ended_ns).unwrap()
    };
    place(&mut paper, &size, market("b", "TINY.NS", Buy, 10), 21);
    assert_eq!(show(&mut paper, quiet("TINY.NS", 21)).len(), 1);
    size.learn(&quiet("TINY.NS", 21).whole);
    place(&mut paper, &size, market("s", "TINY.NS", Sell, 10), 22);
    assert_eq!(show(&mut paper, tiny(22, dec!(90), dec!(90))), []);

    let split = Split {
        instrument: inst("TINY.NS"),
        ex_ns: open_of("TINY.NS", 23),
        ratio: SplitRatio::try_new(dec!(10), dec!(1)),
    };
    paper.book_split(&split, split.ex_ns).unwrap();
    // 9 the day before in new shares.
    assert_eq!(show(&mut paper, tiny(23, dec!(8.1), dec!(8.1))), []);
    let sold = show(&mut paper, tiny(24, dec!(8), dec!(8)));
    let [ExecutionEvent::Filled(fill)] = &sold[..] else {
        panic!("{sold:?}");
    };
    assert_eq!(fill.fill_qty.as_decimal(), dec!(100));
}

/// An order for less than a tenth of what was traded so far is booked during the day, at the price of the open.
#[test]
fn a_small_order_does_not_wait_for_the_end_of_the_day() {
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    paper
        .deposit(Money::new(dec!(100_000), Currency::USD))
        .unwrap();
    let past = moving(&["AAPL"], quiet, 0);
    let size = OrderSize::from_bars(past.iter().map(|d| &d[0].whole)).unwrap();
    let costs = CostModel {
        size: Some(size.limited(LimitedBy::Day)),
        ..CostModel::none()
    };
    let none = BTreeMap::new();
    paper
        .submit_for_next_price(
            &market("small", "AAPL", Buy, 150),
            px(dec!(100)),
            Currency::USD,
            &costs,
            &risk(),
            &none,
            open_ns(21) - MINUTE_NS,
        )
        .unwrap();
    let today = day("AAPL", 21, dec!(100), dec!(90), &[1_000; 5], 0);
    let quote = |second: i64, last| {
        MarketEvent::Tick(Tick {
            instrument: inst("AAPL"),
            ts_ns: open_ns(21) + second * 1_000_000_000,
            last: px(last),
            size: Qty::new(dec!(1)),
            bid: Some(px(last - dec!(0.5))),
            ask: Some(px(last + dec!(0.5))),
            session: SessionState::Regular,
        })
    };
    let mut show = |event: MarketEvent| {
        let now_ns = event.ts_ns();
        paper.on_market(&event, &risk(), &none, now_ns).unwrap()
    };
    assert_eq!(show(quote(1, dec!(101))), []);
    assert_eq!(show(quote(30, dec!(120))), []);
    let waits = paper.open_orders().unwrap()[0].by_volume.unwrap();
    assert_eq!(
        waits.priced,
        Some((px(dec!(101.5)), open_ns(21) + 1_000_000_000))
    );

    // 100 of the 150 after one minute. The same minute twice is still one minute.
    let mut count = |n: usize| {
        let minute = today.minutes[n].clone();
        let now_ns = minute.close_ts_ns;
        paper
            .on_volume([minute], false, &risk(), &none, now_ns)
            .unwrap()
    };
    assert_eq!(count(0), []);
    assert_eq!(count(0), []);
    let [ExecutionEvent::Filled(fill)] = &count(1)[..] else {
        panic!("not filled");
    };
    assert_eq!(fill.fill_qty.as_decimal(), dec!(150));
    assert_eq!(fill.ts_ns, open_ns(21) + 1_000_000_000);
    // The ask of the open, and for 1.5% of the usual volume 0.12 of the usual move of 2%.
    let paid = fill.fill_price.as_decimal();
    assert!(paid > dec!(101.73) && paid < dec!(101.76), "{paid}");
    assert!(paper.open_orders().unwrap().is_empty());
}

/// A coin trades without a break: its bar of the day comes after the first prices of the next one.
#[test]
fn the_bar_of_a_day_settles_an_order_also_after_the_next_day_has_begun() {
    settles_late(LimitedBy::Day, DAY_NS);
}

#[test]
fn a_longer_bar_settles_an_order_also_after_the_next_one_has_begun() {
    settles_late(LimitedBy::Part(60), 60 * MINUTE_NS);
    settles_late(LimitedBy::Week, 7 * DAY_NS);
}

/// Bars of `len_ns` limit an order, and that of its own comes after the first price of the next one.
fn settles_late(by: LimitedBy, len_ns: i64) {
    let id = "BINANCE:BTCUSDT";
    // A Monday, for the weeks. 1970-01-05 was one.
    let monday = 4 + (JAN_6 - 4).div_euclid(7) * 7;
    let start = |n: i64| monday * DAY_NS + n * len_ns;
    let bar = |day: i64, volume: Decimal| Bar {
        instrument: inst(id),
        open_ts_ns: start(day),
        close_ts_ns: start(day + 1) - 1,
        open: px(dec!(100)),
        high: px(dec!(100)),
        low: px(dec!(100)),
        close: px(dec!(100)),
        volume,
    };
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    let (usdt, none) = (inst(id).infer_currency(Currency::USD), BTreeMap::new());
    paper.deposit(Money::new(dec!(100_000), usdt)).unwrap();
    let costs = CostModel {
        size: OrderSize::from_bars(&[bar(0, dec!(1000))]).map(|s| s.limited(by)),
        ..CostModel::none()
    };
    // Decided a minute into day 1, when the bar of day 0 is there.
    let order = market("run-1-s-1", id, Buy, 300);
    let at_ns = start(1) + MINUTE_NS;
    paper
        .submit_for_next_price(&order, px(dec!(100)), usdt, &costs, &risk(), &none, at_ns)
        .unwrap();
    let quote = |ts_ns: i64, last| {
        MarketEvent::Tick(Tick {
            instrument: inst(id),
            ts_ns,
            last: px(last),
            size: Qty::new(dec!(1)),
            bid: None,
            ask: None,
            session: SessionState::Regular,
        })
    };
    for (ts_ns, last) in [(at_ns + 1, dec!(110)), (start(2) + 1, dec!(120))] {
        let event = quote(ts_ns, last);
        assert_eq!(paper.on_market(&event, &risk(), &none, ts_ns).unwrap(), []);
    }
    // A minute of its own time is no whole bar, and lets 10 of the 300 through.
    let minute = Bar {
        open_ts_ns: at_ns,
        close_ts_ns: at_ns + MINUTE_NS - 1,
        ..bar(1, dec!(100))
    };
    let count = paper.on_volume([minute], false, &risk(), &none, start(2) + 2);
    assert_eq!(count.unwrap(), []);
    let whole = NewPrice::whole(bar(1, dec!(1000)), by);
    let got = paper
        .on_prices(vec![whole], &risk(), &none, start(2) + MINUTE_NS)
        .unwrap();
    let [
        ExecutionEvent::Filled(fill),
        ExecutionEvent::Cancelled { .. },
    ] = &got[..]
    else {
        panic!("{got:?}");
    };
    assert_eq!(
        (fill.fill_qty.as_decimal(), fill.fill_price),
        (dec!(100), px(dec!(110)))
    );
}

/// Strategies on different bar sizes can trade the same share in one account. The bar of the one says nothing
/// about the volume that limits an order of the other, whatever their lengths: a week can have one trading
/// day, and a day can have one hour, as at Diwali.
#[test]
fn a_bar_settles_the_orders_of_its_own_size_only() {
    let id = "AAPL";
    let sizes = [
        LimitedBy::Part(15),
        LimitedBy::Part(60),
        LimitedBy::Day,
        LimitedBy::Week,
    ];
    for minutes in [15, 60, 390, 3 * 1440] {
        let bar = |open_ts_ns: i64| Bar {
            instrument: inst(id),
            open_ts_ns,
            close_ts_ns: open_ts_ns + minutes * MINUTE_NS - 1,
            open: px(dec!(100)),
            high: px(dec!(100)),
            low: px(dec!(100)),
            close: px(dec!(100)),
            volume: dec!(1000),
        };
        for by in sizes {
            let mut paper = PaperBackplane::open_in_memory().unwrap();
            let (usd, none) = (Currency::USD, BTreeMap::new());
            paper.deposit(Money::new(dec!(100_000), usd)).unwrap();
            let costs = CostModel {
                size: OrderSize::from_bars([&bar(open_ns(-7))]).map(|s| s.limited(by)),
                ..CostModel::none()
            };
            let order = market("run-1-s-1", id, Buy, 300);
            let (own, ended) = (bar(open_ns(0)), open_ns(4));
            paper
                .submit_for_next_price(
                    &order,
                    px(dec!(100)),
                    usd,
                    &costs,
                    &risk(),
                    &none,
                    open_ns(0),
                )
                .unwrap();
            for other in sizes.into_iter().filter(|other| *other != by) {
                let other = NewPrice::whole(own.clone(), other);
                let got = paper.on_volume([other], false, &risk(), &none, ended);
                assert_eq!(got.unwrap(), [], "{by:?} {minutes}");
            }
            let own = NewPrice::whole(own, by);
            let got = paper
                .on_volume([own], false, &risk(), &none, ended)
                .unwrap();
            let [
                ExecutionEvent::Filled(fill),
                ExecutionEvent::Cancelled { .. },
            ] = &got[..]
            else {
                panic!("{by:?} {minutes} {got:?}");
            };
            assert_eq!(fill.fill_qty.as_decimal(), dec!(100), "{by:?} {minutes}");
            assert!(paper.open_orders().unwrap().is_empty());
        }
    }
}

/// A summer session in Sydney runs from 23:00 to 05:12 UTC, so it has two dates and is still one day.
#[test]
fn a_session_through_midnight_utc_is_one_day() {
    let id = "BHP.AX";
    // Monday, 5 January 2026 in Sydney.
    let open = |n: i64| (20_457 + n) * DAY_NS + 23 * 60 * MINUTE_NS;
    let bar = |from_ns: i64, len_ns: i64, volume: i64| Bar {
        instrument: inst(id),
        open_ts_ns: from_ns,
        close_ts_ns: from_ns + len_ns - 1,
        open: px(dec!(40)),
        high: px(dec!(40)),
        low: px(dec!(40)),
        close: px(dec!(40)),
        volume: Decimal::from(volume),
    };
    let whole = |n: i64| bar(open(n), 372 * MINUTE_NS, 1_000);
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    let (aud, none) = (inst(id).infer_currency(Currency::USD), BTreeMap::new());
    paper.deposit(Money::new(dec!(100_000), aud)).unwrap();
    let send = |paper: &mut PaperBackplane, order: &OrderIntent, at_ns: i64, limited: bool| {
        let size = OrderSize::from_bars(&[whole(-1)]).unwrap();
        let costs = CostModel {
            size: limited.then(|| size.limited(LimitedBy::Day)),
            ..CostModel::none()
        };
        paper
            .submit_for_next_price(order, px(dec!(40)), aud, &costs, &risk(), &none, at_ns)
            .unwrap();
    };
    let show = |paper: &mut PaperBackplane, bar: Bar| {
        let now_ns = bar.close_ts_ns;
        let event = MarketEvent::Bar(bar);
        paper
            .on_market(&event, &risk(), &BTreeMap::new(), now_ns)
            .unwrap()
    };
    send(&mut paper, &market("b-1", id, Buy, 250), open(-1), false);
    show(&mut paper, bar(open(-1), MINUTE_NS, 1));
    send(
        &mut paper,
        &market("s-1", id, Sell, 250),
        open(-1) + 400 * MINUTE_NS,
        true,
    );
    // 600 before midnight UTC and 400 after it.
    assert_eq!(show(&mut paper, bar(open(0), MINUTE_NS, 600)), []);
    assert_eq!(
        show(&mut paper, bar(open(0) + 90 * MINUTE_NS, MINUTE_NS, 400)),
        []
    );
    show(&mut paper, whole(0));
    // The rest is sold in the next session, which opens on the UTC date on which the last one ended.
    show(&mut paper, whole(1));
    show(&mut paper, whole(2));
    let sold = paper.ledger().fills.iter().filter(|f| f.side == Sell);
    let sold: Vec<_> = sold.map(|f| (f.ts_ns, f.fill_qty.as_decimal())).collect();
    let want = [
        (open(0), dec!(100)),
        (open(1), dec!(100)),
        (open(2), dec!(50)),
    ];
    assert_eq!(sold, want);

    // An order for all that the two parts of the session let through together is booked before its end.
    send(
        &mut paper,
        &market("b-2", id, Buy, 100),
        open(3) - MINUTE_NS,
        true,
    );
    assert_eq!(show(&mut paper, bar(open(3), MINUTE_NS, 600)), []);
    let booked = show(&mut paper, bar(open(3) + 90 * MINUTE_NS, MINUTE_NS, 400));
    assert!(
        matches!(booked[..], [ExecutionEvent::Filled(_)]),
        "{booked:?}"
    );
}

/// An amended order gets a price from after the change. What was traded before still lets it through.
#[test]
fn an_amended_order_gets_a_new_price_and_keeps_the_volume_of_the_day() {
    let past = moving(&["AAPL"], quiet, 0);
    let size = OrderSize::from_bars(past.iter().map(|d| &d[0].whole)).unwrap();
    let costs = CostModel {
        size: Some(size.limited(LimitedBy::Day)),
        ..CostModel::none()
    };
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    paper
        .deposit(Money::new(dec!(100_000), Currency::USD))
        .unwrap();
    let (none, usd) = (BTreeMap::new(), Currency::USD);
    let send = |paper: &mut PaperBackplane, order: &OrderIntent, at_ns| {
        paper
            .submit_for_next_price(order, px(dec!(100)), usd, &costs, &risk(), &none, at_ns)
            .unwrap()
    };
    let order = market("s-1", "AAPL", Buy, 150);
    send(&mut paper, &order, open_ns(21) - MINUTE_NS);
    let minute = |n: i64, price: Decimal| {
        let mut bar = day("AAPL", 21, price, price, &[1_000], 0).minutes.remove(0);
        bar.open_ts_ns += n * MINUTE_NS;
        bar.close_ts_ns += n * MINUTE_NS;
        bar
    };
    let show = |paper: &mut PaperBackplane, bar: Bar| {
        let now_ns = bar.close_ts_ns;
        let event = MarketEvent::Bar(bar);
        paper
            .on_market(&event, &risk(), &BTreeMap::new(), now_ns)
            .unwrap()
    };
    // Priced at 100, and 100 of the 150 are covered.
    assert_eq!(show(&mut paper, minute(0, dec!(100))), []);
    let amend = OrderIntent::Amend {
        client_order_id: "s-1".into(),
        instrument: inst("AAPL"),
        new_qty: Some(Qty::new(dec!(200))),
        new_limit: None,
    };
    let changed = send(&mut paper, &amend, open_ns(21) + MINUTE_NS);
    assert!(
        matches!(changed, ExecutionEvent::Accepted { .. }),
        "{changed:?}"
    );
    let waits = paper.open_orders().unwrap()[0].by_volume.unwrap();
    assert_eq!(waits.priced, None);
    // The second 1,000 shares cover the 200, at the price that they traded at.
    let filled = show(&mut paper, minute(1, dec!(120)));
    let [ExecutionEvent::Filled(fill)] = &filled[..] else {
        panic!("{filled:?}");
    };
    assert_eq!(fill.fill_qty.as_decimal(), dec!(200));
    assert!(fill.fill_price.as_decimal() > dec!(120), "{fill:?}");
}

/// The venue never gives the bar of the day on which the order got its price. A backtest does not see that day,
/// and fills the order at the next open.
#[test]
fn a_day_without_a_bar_is_no_day_in_the_paper_account_either() {
    let days = moving(&["AAPL"], |name, n| quiet_at(name, n, 100 + n), 3);
    let setup = Setup {
        days: days
            .iter()
            .enumerate()
            .filter(|(n, _)| *n != 21)
            .map(|(_, d)| d.clone())
            .collect(),
        first: 20,
        plan: vec![(20, market("s-1", "AAPL", Buy, 50))],
        cash: dec!(100_000),
        costs: CostModel::none(),
    };
    let tested = setup.backtest();
    let size = OrderSize::from_bars(days[..21].iter().map(|d| &d[0].whole)).unwrap();
    let costs = CostModel {
        size: Some(size.limited(LimitedBy::Day)),
        ..CostModel::none()
    };
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    let (none, usd) = (BTreeMap::new(), Currency::USD);
    paper.deposit(Money::new(dec!(100_000), usd)).unwrap();
    let (order, at_ns) = (market("s-1", "AAPL", Buy, 50), open_ns(21) - MINUTE_NS);
    paper
        .submit_for_next_price(&order, px(dec!(100)), usd, &costs, &risk(), &none, at_ns)
        .unwrap();
    // The quote comes, and only 100 shares in the one minute that is known.
    let missing = day("AAPL", 21, dec!(121), dec!(121), &[100], 0)
        .minutes
        .remove(0);
    let next = days[22][0].whole.clone();
    for bar in [missing, next] {
        let now_ns = bar.close_ts_ns;
        let event = MarketEvent::Bar(bar);
        paper.on_market(&event, &risk(), &none, now_ns).unwrap();
    }
    assert_eq!(tested.len(), 1);
    assert_eq!(got(&paper.ledger().fills), tested);
}

/// While a sale of one strategy goes on, that of another one is not taken for the same.
#[test]
fn the_unfinished_order_of_one_strategy_does_not_end_that_of_another() {
    let past = moving(&["AAPL"], quiet, 0);
    let size = OrderSize::from_bars(past.iter().map(|d| &d[0].whole)).unwrap();
    let costs = CostModel {
        size: Some(size.limited(LimitedBy::Day)),
        ..CostModel::none()
    };
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    paper
        .deposit(Money::new(dec!(1_000_000), Currency::USD))
        .unwrap();
    let mut send = |id: &str, at_ns: i64| {
        let (none, usd) = (BTreeMap::new(), Currency::USD);
        let order = market(id, "AAPL", Buy, 10);
        paper
            .submit_for_next_price(&order, px(dec!(100)), usd, &costs, &risk(), &none, at_ns)
            .unwrap()
    };
    let accepted = |event| matches!(event, ExecutionEvent::Accepted { .. });
    assert!(accepted(send("run-1-one-1", open_ns(21))));
    assert!(accepted(send("run-2-two-7", open_ns(21) + 5)));
    assert!(!accepted(send("run-3-one-stop-1", open_ns(21) + 9)));
}

/// The kill switch stops an order that has its price and is not booked yet.
#[test]
fn a_halt_stops_what_is_not_booked_yet_but_no_exit() {
    let halt = RiskLimits {
        kill_switch_armed: true,
        ..risk()
    };
    let past = moving(&["AAPL"], quiet, 0);
    let size = OrderSize::from_bars(past.iter().map(|d| &d[0].whole)).unwrap();
    let costs = CostModel {
        size: Some(size.limited(LimitedBy::Day)),
        ..CostModel::none()
    };
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    paper
        .deposit(Money::new(dec!(100_000), Currency::USD))
        .unwrap();
    let send = |paper: &mut PaperBackplane, order: &OrderIntent, day: i64| {
        let (none, usd) = (BTreeMap::new(), Currency::USD);
        let at_ns = open_ns(day) - MINUTE_NS;
        paper
            .submit_for_next_price(order, px(dec!(100)), usd, &costs, &risk(), &none, at_ns)
            .unwrap();
    };
    let show = |paper: &mut PaperBackplane, bar: &Bar, limits: &RiskLimits, now_ns| {
        let event = MarketEvent::Bar(bar.clone());
        paper
            .on_market(&event, limits, &BTreeMap::new(), now_ns)
            .unwrap()
    };
    send(&mut paper, &market("first", "AAPL", Buy, 300), 21);
    let one = day("AAPL", 21, dec!(100), dec!(100), &[1_000; 5], 0);
    let (first, second) = (&one.minutes[0], &one.minutes[1]);
    assert_eq!(show(&mut paper, first, &risk(), first.close_ts_ns), []);
    let stopped = show(&mut paper, second, &halt, second.close_ts_ns);
    assert_eq!(stopped, []);
    let third = &one.minutes[2];
    let stopped = show(&mut paper, third, &halt, third.close_ts_ns);
    assert!(
        matches!(stopped[..], [ExecutionEvent::Cancelled { .. }]),
        "{stopped:?}"
    );

    send(&mut paper, &market("again", "AAPL", Buy, 300), 22);
    let two = quiet("AAPL", 22).whole;
    show(&mut paper, &two, &risk(), two.close_ts_ns);
    send(&mut paper, &market("out", "AAPL", Sell, 300), 23);
    let three = quiet("AAPL", 23).whole;
    let sold = show(&mut paper, &three, &halt, three.close_ts_ns);
    assert!(matches!(sold[..], [ExecutionEvent::Filled(_)]), "{sold:?}");
}

/// After a 10-for-1 split ten times the shares are usual, so the corrected order costs the same.
#[test]
fn an_order_from_before_a_split_is_judged_in_new_shares() {
    let past = moving(&["AAPL"], quiet, 0);
    let size = OrderSize::from_bars(past.iter().map(|d| &d[0].whole)).unwrap();
    let before = size.impact_bps(Qty::new(dec!(100)));
    let costs = CostModel {
        size: Some(size.limited(LimitedBy::Day)),
        ..CostModel::none()
    };
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    paper
        .deposit(Money::new(dec!(100_000), Currency::USD))
        .unwrap();
    let order = market("old", "AAPL", Buy, 100);
    let (none, usd) = (BTreeMap::new(), Currency::USD);
    let placed_ns = open_ns(20) + 400 * MINUTE_NS;
    paper
        .submit_for_next_price(
            &order,
            px(dec!(100)),
            usd,
            &costs,
            &risk(),
            &none,
            placed_ns,
        )
        .unwrap();
    let split = Split {
        instrument: inst("AAPL"),
        ex_ns: open_ns(21),
        ratio: SplitRatio::try_new(dec!(10), dec!(1)),
    };
    paper.book_split(&split, open_ns(21)).unwrap();
    let bar = day("AAPL", 21, dec!(10), dec!(10), &[20_000; 5], 0).whole;
    let event = MarketEvent::Bar(bar.clone());
    let filled = paper
        .on_market(&event, &risk(), &none, bar.close_ts_ns)
        .unwrap();
    let [ExecutionEvent::Filled(fill)] = &filled[..] else {
        panic!("{filled:?}");
    };
    assert_eq!(fill.fill_qty.as_decimal(), dec!(1_000));
    let paid = (fill.fill_price.as_decimal() / dec!(10) - dec!(1)) * dec!(10_000);
    assert_eq!(paid.round_dp(3), before.round_dp(3));
}

/// A basket tries the rest of a cut buy again, and does not when the cash was not enough. So whoever asks later
/// has to hear which of the two it was.
#[test]
fn the_rest_of_a_cut_buy_was_cancelled_and_not_refused_also_when_asked_later() {
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    let cash = Money::new(dec!(10_000_000), Currency::USD);
    paper.deposit(cash).unwrap();
    let past = moving(&["AAPL"], quiet, 0);
    let size = OrderSize::from_bars(past.iter().map(|d| &d[0].whole)).unwrap();
    let costs = CostModel {
        size: Some(size.limited(LimitedBy::Day)),
        ..CostModel::none()
    };
    let none = BTreeMap::new();
    let (at, usd) = (px(dec!(100)), Currency::USD);
    let order = market("big", "AAPL", Buy, 900);
    let eligible_ns = open_ns(21) - MINUTE_NS;
    paper
        .submit_for_next_price(&order, at, usd, &costs, &risk(), &none, eligible_ns)
        .unwrap();
    // 5,000 shares are traded that day.
    let today = day("AAPL", 21, dec!(100), dec!(90), &[1_000; 5], 0).whole;
    let ended_ns = today.close_ts_ns;
    let heard = paper
        .on_volume([today], false, &risk(), &none, ended_ns)
        .unwrap();
    let [
        ExecutionEvent::Filled(fill),
        ExecutionEvent::Cancelled { .. },
    ] = &heard[..]
    else {
        panic!("{heard:?}");
    };
    assert_eq!(fill.fill_qty.as_decimal(), dec!(500));
    assert_eq!(paper.outcome("big").unwrap(), heard);
}

/// While the limits are not known, only exits see a price. They share its volume all the same.
#[test]
fn two_exits_share_the_volume_of_a_bar_also_when_only_exits_see_it() {
    let bar = |day, minutes: i64| Bar {
        close_ts_ns: open_ns(day) + minutes * MINUTE_NS - 1,
        volume: dec!(1000),
        ..quiet_at("AAPL", day, 100).whole
    };
    for (by, minutes) in [
        (LimitedBy::Part(60), 60),
        (LimitedBy::Day, 390),
        (LimitedBy::Week, 5 * 1440),
    ] {
        let sold = |exits_only: bool| {
            let (usd, none) = (Currency::USD, BTreeMap::new());
            let mut paper = PaperBackplane::open_in_memory().unwrap();
            paper.deposit(Money::new(dec!(100_000), usd)).unwrap();
            let held = market("held", "AAPL", Buy, 300);
            paper
                .execute_order(&held, px(dec!(100)), usd, &CostModel::none(), &risk())
                .unwrap();
            let size = OrderSize::from_bars([&bar(-7, minutes)]).unwrap();
            let costs = CostModel {
                size: Some(size.limited(by)),
                ..CostModel::none()
            };
            for id in ["run-1-a-1", "run-2-b-1"] {
                let order = market(id, "AAPL", Sell, 150);
                let at_ns = open_ns(0);
                paper
                    .submit_for_next_price(
                        &order,
                        px(dec!(100)),
                        usd,
                        &costs,
                        &risk(),
                        &none,
                        at_ns,
                    )
                    .unwrap();
            }
            let price = NewPrice::whole(bar(0, minutes), by);
            let now_ns = open_ns(9);
            let got = if exits_only {
                paper.on_price_for_exits(&price, &risk(), &none, now_ns)
            } else {
                paper.on_prices(vec![price], &risk(), &none, now_ns)
            };
            let sold = got.unwrap().into_iter().filter_map(|event| match event {
                ExecutionEvent::Filled(fill) => Some(fill.fill_qty.as_decimal()),
                _ => None,
            });
            sold.sum::<Decimal>()
        };
        assert_eq!(sold(false), dec!(100), "{by:?}");
        assert_eq!(sold(true), dec!(100), "{by:?}");
    }
}

/// Two strategies want to sell the same shares, and by hand some of them were sold before. Together they sell
/// what is there and no more, whether all orders see the price or only exits.
#[test]
fn two_exits_never_sell_more_than_the_account_holds() {
    for (by, minutes) in [
        (LimitedBy::Bar, 1),
        (LimitedBy::Part(60), 60),
        (LimitedBy::Day, 390),
        (LimitedBy::Week, 5 * 1440),
    ] {
        let bar = |day| Bar {
            close_ts_ns: open_ns(day) + minutes * MINUTE_NS - 1,
            volume: dec!(1_000_000),
            ..quiet_at("AAPL", day, 100).whole
        };
        for exits_only in [false, true] {
            let (usd, none) = (Currency::USD, BTreeMap::new());
            let mut paper = PaperBackplane::open_in_memory().unwrap();
            paper.deposit(Money::new(dec!(100_000), usd)).unwrap();
            paper.set_allow_short(false);
            let by_hand = |paper: &mut PaperBackplane, order: OrderIntent| {
                let costs = CostModel::none();
                let done = paper.execute_order(&order, px(dec!(100)), usd, &costs, &risk());
                assert!(matches!(done.unwrap(), ExecutionEvent::Filled(_)));
            };
            by_hand(&mut paper, market("held", "AAPL", Buy, 300));
            let size = OrderSize::from_bars([&bar(-7)]).unwrap();
            let costs = CostModel {
                size: Some(size.limited(by)),
                ..CostModel::none()
            };
            for id in ["run-1-a-1", "run-2-b-1"] {
                let order = market(id, "AAPL", Sell, 150);
                let sent = paper.submit_for_next_price(
                    &order,
                    px(dec!(100)),
                    usd,
                    &costs,
                    &risk(),
                    &none,
                    open_ns(0),
                );
                assert!(matches!(sent.unwrap(), ExecutionEvent::Accepted { .. }));
            }
            paper.set_allow_short(true);
            by_hand(&mut paper, market("by-hand", "AAPL", Sell, 100));
            for day in 0..3 {
                let price = NewPrice::whole(bar(7 * day), by);
                if exits_only {
                    paper.on_price_for_exits(&price, &risk(), &none, open_ns(30))
                } else {
                    paper.on_prices(vec![price], &risk(), &none, open_ns(30))
                }
                .unwrap();
            }
            let held = paper.ledger().position(&inst("AAPL"));
            let left = held.map_or(Decimal::ZERO, |p| p.net_qty());
            assert_eq!(left, dec!(0), "{by:?} {exits_only}");
        }
    }
}

/// Shares sold short by hand: a purchase that gives them back is an exit, and one of more shares is not.
#[test]
fn a_purchase_that_only_covers_a_short_sale_is_an_exit() {
    for (qty, left) in [(100, 0), (150, 0), (151, -150)] {
        let (usd, none, costs) = (Currency::USD, BTreeMap::new(), CostModel::none());
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        paper.deposit(Money::new(dec!(100_000), usd)).unwrap();
        let sale = market("short", "AAPL", Sell, 150);
        let done = paper.execute_order(&sale, px(dec!(100)), usd, &costs, &risk());
        assert!(matches!(done.unwrap(), ExecutionEvent::Filled(_)));
        for (n, qty) in [qty, 150 - qty]
            .into_iter()
            .filter(|qty| *qty > 0)
            .enumerate()
        {
            let buy = market(&format!("run-{n}-a-1"), "AAPL", Buy, qty);
            let price = px(dec!(100));
            let sent =
                paper.submit_for_next_price(&buy, price, usd, &costs, &risk(), &none, open_ns(0));
            assert!(matches!(sent.unwrap(), ExecutionEvent::Accepted { .. }));
        }
        let price = NewPrice::from(MarketEvent::Bar(quiet_at("AAPL", 1, 100).whole));
        paper
            .on_price_for_exits(&price, &risk(), &none, open_ns(30))
            .unwrap();
        let held = paper.ledger().position(&inst("AAPL"));
        let net = held.map_or(Decimal::ZERO, |p| p.net_qty());
        assert_eq!(net, Decimal::from(left), "{qty}");
    }
}
