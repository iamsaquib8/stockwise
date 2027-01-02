use super::once::Once;
use super::*;
use crate::cli::run_days::Days;
use async_trait::async_trait;
use rust_decimal_macros::dec;
use std::path::{Path, PathBuf};
use stockwise_engine::{
    CostModel, FillTiming, ReplayConfig, SmaCrossStrategy, StrategyContext, TrailingStopStrategy,
    run_replay, run_replay_after,
};
use stockwise_types::{
    Dividend, OrderType, RiskLimits, SessionState, Split, SplitRatio, TimeInForce,
};
use stockwise_venues::ReconnectPolicy;
use stockwise_venues::risk::ReadLimits;

#[path = "run_frames_tests.rs"]
mod frames;
#[path = "run_loss_tests.rs"]
mod losses;
#[path = "run_pause_tests.rs"]
mod paused;

#[path = "same_charges_tests.rs"]
mod same_charges;
#[path = "run_screen_tests.rs"]
mod screens;

const AAPL: &str = "AAPL";
const RELIANCE: &str = "RELIANCE.NS";

/// Simulated time: it moves with Tokio's paused clock, so the loop's own timers drive it.
struct TestClock {
    start_ns: i64,
    since: tokio::time::Instant,
    /// The computer sleeps for the second time after being awake for the first.
    sleep: Option<(i64, i64)>,
}

impl TestClock {
    fn at(start_ns: i64, sleep: Option<(i64, i64)>) -> Self {
        Self {
            start_ns,
            sleep,
            since: tokio::time::Instant::now(),
        }
    }
}

impl Clock for TestClock {
    fn now_ns(&self) -> i64 {
        let awake = i64::try_from(self.since.elapsed().as_nanos()).unwrap();
        let slept = self.sleep.filter(|(after, _)| awake >= *after);
        self.start_ns + awake + slept.map_or(0, |(_, length)| length)
    }
}

/// Recorded bars served as a venue would: a bar once it has finished, and quotes that show the
/// open for the first half of a bar and then a price in between. After a session it goes on
/// showing the close, as Yahoo does, with a time after the session.
struct Venue {
    clock: Arc<TestClock>,
    bars: Vec<Bar>,
    daily: Vec<Bar>,
    /// Extra time before the bar that opened at the first value appears.
    late: Option<(i64, i64)>,
    /// The bars of this share come so much later than they end.
    late_share: Option<(InstrumentId, i64)>,
    /// What a finished day closes at while its official close is late.
    unofficial: Option<Bar>,
    /// What the venue gives for the day of this bar until then, with the price before the closing auction.
    before_final: Option<(Bar, i64)>,
    /// Given with every answer.
    odd: Vec<OddBar>,
    /// Nothing answers between these times.
    down: Option<(i64, i64)>,
    /// The session from the first value to the second is what the venue says is running or next.
    hours: Option<(i64, i64)>,
    /// The first quotes of this share's bars come so much later than the open.
    slow: Option<(InstrumentId, i64)>,
    split: Option<Split>,
    refuses: Option<Refusal>,
    /// Whether a quote comes with the close of the day before.
    closes: bool,
    /// In the last minute before the session that opens then the quote is one of that minute.
    early: Option<i64>,
    no_quotes: bool,
    /// How long an answer with a quote is on its way.
    quotes_take: Option<Duration>,
    /// A quote from after the close is not one of the regular session.
    post_market: bool,
    /// Happens while the venue is asked for a history.
    meanwhile: Option<Meanwhile>,
    /// Listed from the open of the ex-date on.
    dividends: Vec<Dividend>,
    paying: Paying,
}

/// Gets the time.
type Meanwhile = Arc<dyn Fn(i64) + Send + Sync>;

/// How the venue answers about dividends.
#[derive(Clone, Default)]
struct Paying {
    /// So long after the open it names a new one.
    late_ns: i64,
    /// Between these times it does not answer about them.
    down: Option<(i64, i64)>,
    /// When it was asked.
    asked_ns: Arc<std::sync::Mutex<Vec<i64>>>,
}

/// Asked for the history of a share after a point in time, the venue does not answer the `times` given,
/// counted from 0: it gives the bar, and says nothing about splits.
#[derive(Clone)]
struct Refusal {
    id: InstrumentId,
    after_ns: i64,
    times: Vec<usize>,
    asked: Arc<std::sync::atomic::AtomicUsize>,
}

impl Venue {
    fn check(&self) -> Result<i64, VenueError> {
        let now = self.clock.now_ns();
        match self.down {
            Some((from, to)) if (from..to).contains(&now) => {
                Err(VenueError::Disconnected("test".into()))
            }
            _ => Ok(now),
        }
    }
}

/// `bar`, given in new shares, as a venue shows it at `now_ns`: in old ones until the split.
fn as_of(bar: &Bar, split: Option<&Split>, now_ns: i64) -> Bar {
    let mut bar = bar.clone();
    if let Some(split) = split.filter(|s| now_ns < s.ex_ns && s.instrument == bar.instrument) {
        let ratio = split.ratio.unwrap();
        for price in [&mut bar.open, &mut bar.high, &mut bar.low, &mut bar.close] {
            *price = px(ratio.qty(price.as_decimal()).unwrap());
        }
    }
    bar
}

/// What is traded in the first three minutes of a day, from `later_ns` after its open on: most of its volume, at
/// the price of the open.
fn first_minutes(day: &Bar, later_ns: i64) -> Vec<Bar> {
    if day.close_ts_ns - day.open_ts_ns < HOUR_NS {
        return Vec::new();
    }
    let first_ns = day.open_ts_ns + later_ns.div_euclid(MINUTE_NS) * MINUTE_NS;
    let minutes = [dec!(0.6), dec!(0.1), dec!(0.1)].into_iter().zip(0..);
    let minute = |(share, n): (Decimal, i64)| Bar {
        open_ts_ns: first_ns + n * MINUTE_NS,
        close_ts_ns: first_ns + (n + 1) * MINUTE_NS - 1,
        high: day.open,
        low: day.open,
        close: day.open,
        volume: day.volume * share,
        ..day.clone()
    };
    minutes.map(minute).collect()
}

fn price_between(bar: &Bar) -> Price {
    px((bar.open.as_decimal() + bar.close.as_decimal()) / dec!(2))
}

#[async_trait]
impl MarketFeed for Venue {
    fn id(&self) -> &str {
        "test"
    }

    async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
        let now = self.check()?;
        if self.no_quotes {
            return Err(VenueError::Disconnected("test".into()));
        }
        let slow = self.slow.as_ref().filter(|(slow, _)| slow == id);
        let first_ns = slow.map_or(0, |(_, by)| *by);
        let bar = self
            .bars
            .iter()
            .rfind(|b| b.instrument == *id && b.open_ts_ns + first_ns <= now)
            .ok_or_else(|| VenueError::NotFound(id.to_string()))?;
        let bar = &as_of(bar, self.split.as_ref(), now);
        let half = (bar.close_ts_ns - bar.open_ts_ns + 1) / 2;
        let (last, ts_ns) = if now > bar.close_ts_ns {
            (bar.close, (bar.close_ts_ns + 1 + MINUTE_NS).min(now))
        } else if now >= bar.open_ts_ns + half {
            (price_between(bar), bar.open_ts_ns + half)
        } else {
            (bar.open, bar.open_ts_ns)
        };
        let soon = |open_ns: &i64| (open_ns - MINUTE_NS..*open_ns).contains(&now);
        let ts_ns = self.early.filter(soon).map_or(ts_ns, |_| now);
        if let Some(way) = self.quotes_take {
            tokio::time::sleep(way).await;
        }
        Ok(Tick {
            instrument: bar.instrument.clone(),
            ts_ns,
            last,
            size: Qty::new(dec!(1)),
            bid: None,
            ask: None,
            session: if self.post_market && now > bar.close_ts_ns {
                SessionState::PostMarket
            } else {
                SessionState::Regular
            },
        })
    }

    async fn fetch_quote_with_prev_close(
        &self,
        id: &InstrumentId,
    ) -> Result<(Tick, Option<Price>), VenueError> {
        let tick = self.fetch_quote(id).await?;
        let day = |ts_ns: i64| ts_ns.div_euclid(DAY_NS);
        let earlier = |b: &&Bar| b.instrument == *id && day(b.open_ts_ns) < day(tick.ts_ns);
        let before = self.daily.iter().rfind(earlier).filter(|_| self.closes);
        let close = before.map(|b| as_of(b, self.split.as_ref(), self.clock.now_ns()).close);
        Ok((tick, close))
    }

    async fn fetch_bars(
        &self,
        _: &InstrumentId,
        _: &str,
        _: usize,
    ) -> Result<Vec<Bar>, VenueError> {
        unreachable!()
    }

    async fn fetch_bars_between(
        &self,
        id: &InstrumentId,
        resolution: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<Vec<Bar>, VenueError> {
        let now = self.check()?;
        let bars = if resolution == "1d" {
            &self.daily
        } else {
            &self.bars
        };
        let late = |b: &Bar| match (self.late, &self.late_share) {
            (Some((open_ns, by)), _) if open_ns == b.open_ts_ns => by,
            (_, Some((share, by))) if *share == b.instrument => *by,
            _ => 0,
        };
        let asked = |b: &&Bar| b.instrument == *id && (from_ns..=to_ns).contains(&b.open_ts_ns);
        let finished = bars.iter().filter(asked);
        let finished = finished.filter(|b| b.close_ts_ns + late(b) <= now).cloned();
        let slow = self.slow.as_ref().filter(|(slow, _)| slow == id);
        let first_minutes: Vec<_> = if resolution == "1m" {
            let own = self.bars.iter().filter(|b| b.instrument == *id);
            own.flat_map(|b| first_minutes(b, slow.map_or(0, |(_, by)| *by)))
                .collect()
        } else {
            Vec::new()
        };
        let minutes = first_minutes.iter().filter(asked);
        let minutes = minutes.filter(|b| b.close_ts_ns <= now).cloned();
        let early = self.before_final.as_ref().filter(|(_, until)| now < *until);
        let shown = |b: Bar| match early {
            Some((early, _)) if early.open_ts_ns == b.open_ts_ns => early.clone(),
            _ => b,
        };
        Ok(finished
            .chain(minutes)
            .map(|b| as_of(&shown(b), self.split.as_ref(), now))
            .collect())
    }

    fn has_dividends(&self, _: &InstrumentId) -> bool {
        !self.dividends.is_empty()
    }

    async fn fetch_history_between(
        &self,
        id: &InstrumentId,
        resolution: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<(Vec<Bar>, Vec<Dividend>), VenueError> {
        let now = self.clock.now_ns();
        self.paying.asked_ns.lock().unwrap().push(now);
        let down = self.paying.down;
        if down.is_some_and(|(from, to)| (from..to).contains(&now)) {
            return Err(VenueError::Disconnected("test".into()));
        }
        let bars = self
            .fetch_bars_between(id, resolution, from_ns, to_ns)
            .await?;
        let listed = from_ns..=to_ns.min(now - self.paying.late_ns);
        let paid = self.dividends.iter();
        let paid = paid.filter(|d| d.instrument == *id && listed.contains(&d.ex_ns));
        Ok((bars, paid.cloned().collect()))
    }

    async fn fetch_history(
        &self,
        id: &InstrumentId,
        resolution: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<History, VenueError> {
        if let Some(meanwhile) = &self.meanwhile {
            meanwhile(self.clock.now_ns());
        }
        if let Some(refusal) = &self.refuses
            && refusal.id == *id
            && refusal.after_ns <= self.clock.now_ns()
            && refusal.times.contains(
                &refusal
                    .asked
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            )
        {
            return Err(VenueError::Disconnected("test".into()));
        }
        let bars = self
            .fetch_bars_between(id, resolution, from_ns, to_ns)
            .await?;
        let now = self.clock.now_ns();
        let unofficial = self.unofficial.clone().filter(|u| {
            u.close_ts_ns <= now
                && (from_ns..=to_ns).contains(&u.open_ts_ns)
                && bars.iter().all(|b| b.open_ts_ns < u.open_ts_ns)
        });
        let split = self.split.iter().cloned();
        let split = split.filter(|s| s.instrument == *id && s.ex_ns <= now);
        let splits = split.filter(|s| (from_ns..=to_ns).contains(&s.ex_ns));
        Ok(History {
            bars,
            splits: splits.collect(),
            unofficial,
            hours: self.hours,
            odd: self.odd.clone(),
            ..History::default()
        })
    }
}

fn px(v: Decimal) -> Price {
    Price::try_new(v).unwrap()
}

fn inst(raw: &str) -> InstrumentId {
    raw.parse().unwrap()
}

fn at(rfc3339: &str) -> i64 {
    DateTime::parse_from_rfc3339(rfc3339)
        .unwrap()
        .timestamp_nanos_opt()
        .unwrap()
}

/// A random walk of `count` bars of `len_ns`, opening at each of `opens`.
fn walk(symbol: &str, seed: u64, opens: impl Iterator<Item = i64>, len_ns: i64) -> Vec<Bar> {
    let (mut seed, mut last) = (seed, 1000_i64);
    let mut next = |span: i64| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (seed >> 33) as i64 % (2 * span + 1) - span
    };
    opens
        .map(|open_ts_ns| {
            let open = last + next(8);
            let close = open + next(20);
            last = close;
            Bar {
                instrument: inst(symbol),
                open_ts_ns,
                close_ts_ns: open_ts_ns + len_ns - 1,
                open: px(open.into()),
                high: px((open.max(close) + next(3).abs()).into()),
                low: px((open.min(close) - next(3).abs()).into()),
                close: px(close.into()),
                volume: dec!(1000),
            }
        })
        .collect()
}

/// Weekday sessions from Monday 2 March 2026, across the change to summer time on the 8th.
fn us_days(count: i64) -> Vec<Bar> {
    let opens = (0..)
        .map(|d| at("2026-03-02T00:00:00Z") + d * DAY_NS)
        .filter(|day| (*day / DAY_NS + 3) % 7 < 5)
        .map(|day| {
            let hour = if day < at("2026-03-08T00:00:00Z") {
                14
            } else {
                13
            };
            day + hour * HOUR_NS + 30 * MINUTE_NS
        })
        .take(usize::try_from(count).unwrap());
    walk(AAPL, 7, opens, 13 * HOUR_NS / 2)
}

/// Weekday sessions in Mumbai from Monday 2 March 2026.
fn indian_days(count: usize) -> Vec<Bar> {
    let days = (0..).map(|d| at("2026-03-02T03:45:00Z") + d * DAY_NS);
    let opens = days.filter(|open| (*open / DAY_NS + 3) % 7 < 5).take(count);
    walk(RELIANCE, 7, opens, 25 * HOUR_NS / 4)
}

fn limits() -> RiskLimits {
    RiskLimits {
        max_order_notional: dec!(20000),
        max_position_weight_pct: dec!(50),
        max_daily_loss: dec!(5000),
        kill_switch_armed: false,
    }
}

fn fixed(limits: RiskLimits) -> LiveRisk {
    LiveRisk::new(limits, Arc::new(move || Ok(limits)))
}

fn sma() -> Box<dyn Strategy> {
    Box::new(SmaCrossStrategy::new("sma", 2, 5, Qty::new(dec!(3))))
}

fn trailing() -> Box<dyn Strategy> {
    Box::new(TrailingStopStrategy::new(sma(), Some(dec!(1)), None))
}

/// Buys whenever it holds nothing, and sells after three bars.
fn three_bars() -> Box<dyn Strategy> {
    let text = "name = \"three\"\nkind = \"rules\"\norder_qty = \"3\"\nentry = [\"close > 1\"]\n\
                exit = [\"close < 1\"]\nexit_after_bars = 3\n";
    let spec: stockwise_engine::TomlStrategySpec = toml::from_str(text).unwrap();
    spec.build().unwrap()
}

/// Buys above the highest price of two bars, and sells on a close back below that level.
fn back_below_the_level() -> Box<dyn Strategy> {
    let text = "name = \"level\"\nkind = \"rules\"\norder_qty = \"3\"\nentry = [\"close > highest(2)\"]\n\
                exit = [\"close < highest(2) at entry\"]\n";
    let spec: stockwise_engine::TomlStrategySpec = toml::from_str(text).unwrap();
    spec.build().unwrap()
}

/// What has to be the same: bar the order filled in, side, size, price and fee.
type Trade = (i64, Side, Qty, Price, Money);

fn trades(fills: &[Fill], bars: &[Bar]) -> Vec<Trade> {
    let bar_of = |f: &Fill| {
        let bar = bars
            .iter()
            .find(|b| {
                b.instrument == f.instrument && (b.open_ts_ns..=b.close_ts_ns).contains(&f.ts_ns)
            })
            .unwrap_or_else(|| panic!("filled outside trading hours: {f:?}"));
        bar.open_ts_ns
    };
    fills
        .iter()
        .map(|f| (bar_of(f), f.side, f.fill_qty, f.fill_price, f.fee))
        .collect()
}

fn backtest(strategy: Box<dyn Strategy>, bars: &[Bar]) -> Vec<Trade> {
    backtest_from(strategy, bars, 0)
}

/// The backtest of the days from `first` on. The bars before them only say how much is usually traded.
fn backtest_from(mut strategy: Box<dyn Strategy>, bars: &[Bar], first: usize) -> Vec<Trade> {
    let id = &bars[0].instrument;
    let cfg = ReplayConfig {
        initial_cash: Money::new(dec!(100000), id.infer_currency(Currency::USD)),
        cost_model: CostModel::for_instrument(id),
        risk_limits: limits(),
        allow_short: false,
        fill_timing: FillTiming::NextOpen,
        fill_model: stockwise_engine::FillModel::default(),
        dividends: Default::default(),
    };
    let events: Vec<_> = bars.iter().cloned().map(MarketEvent::Bar).collect();
    let (earlier, tested) = events.split_at(first);
    let result = run_replay_after(strategy.as_mut(), earlier, tested, &cfg).unwrap();
    trades(&result.fills, bars)
}

/// What `qty` shares cost or bring at `price`, by the days that were over then.
fn paid(side: Side, qty: i64, price: Price, before: &[Bar]) -> Option<Price> {
    let costs = CostModel {
        size: OrderSize::from_bars(before),
        ..CostModel::for_instrument(&before[0].instrument)
    };
    let costs = costs.for_size(Qty::new(qty.into()));
    costs.try_fill_price(side, price)
}

/// The folder of an account, and what its currencies begin with.
struct Db(PathBuf, StartingCash);

impl Db {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("stockwise-run-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir, StartingCash::default())
    }

    fn open(&self) -> PaperBackplane {
        let mut paper = PaperBackplane::open(&self.0.join("paper.db")).unwrap();
        paper.set_starting_cash(self.1.clone());
        paper
    }

    fn pauses(&self) -> Pauses {
        std::fs::create_dir_all(&self.0).unwrap();
        Pauses::beside(&self.0.join("paper.db"))
    }

    fn fills(&self) -> Vec<Fill> {
        let mut fills = self.open().recent_fills(usize::MAX >> 1).unwrap();
        fills.reverse();
        fills
    }
}

/// For a broker that no strategy uses.
fn no_pauses() -> (&'static str, Pauses) {
    ("none", Pauses::beside(Path::new("/nonexistent/paper.db")))
}

impl Drop for Db {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// No quote stream. The real one would look up its host again every 30 simulated seconds, and
/// the paused clock stands still for each of those real lookups.
fn offline() -> LiveConfig {
    let nowhere = || "ws://127.0.0.1:1".to_string();
    LiveConfig {
        yahoo_url: nowhere(),
        binance_url: nowhere(),
        coinbase_url: nowhere(),
        // One failed attempt per session is enough.
        reconnect: ReconnectPolicy::new(86_400_000, 86_400_000, None),
        ..LiveConfig::default()
    }
}

/// One start of the real loop, from `from_ns` to `to_ns`.
struct Session1 {
    kind: SegmentKind,
    /// The size the strategy sees, when it is built from bars of `kind`.
    frame: Option<TimeFrame>,
    bars: Vec<Bar>,
    daily: Vec<Bar>,
    late: Option<(i64, i64)>,
    late_share: Option<(InstrumentId, i64)>,
    unofficial: Option<Bar>,
    /// What the venue gives for the day of this bar until then, with the price before the closing auction.
    before_final: Option<(Bar, i64)>,
    /// Given with every answer.
    odd: Vec<OddBar>,
    down: Option<(i64, i64)>,
    hours: Option<(i64, i64)>,
    slow: Option<(InstrumentId, i64)>,
    split: Option<Split>,
    refuses: Option<Refusal>,
    early: Option<i64>,
    /// The venue has bars and no quotes.
    no_quotes: bool,
    /// Bars decided on before a split, and those when a session ended for one.
    decided: BTreeMap<InstrumentId, i64>,
    /// The bars so far are in the prices the venue gives now.
    current: bool,
    /// The history was saved before the split.
    stale: bool,
    ended: std::sync::Mutex<BTreeMap<InstrumentId, i64>>,
    sleep: Option<(i64, i64)>,
    basket: bool,
    picks: bool,
    /// Bars of symbols that the rules only look at.
    references: Vec<Bar>,
    /// Bars of a share that is only held.
    only_held: Vec<Bar>,
    /// Whether a quote comes with the close of the day before.
    closes: bool,
    /// The basket has `screen = true`: its settings, and the list without what left it.
    screen: Option<(stockwise_engine::TomlStrategySpec, Vec<InstrumentId>)>,
    /// Until then there is no quote of a share that is only held.
    held_quoted_ns: i64,
    /// How long the history took to load.
    loading_ns: i64,
    /// Reads the settings file; without it the limits never change.
    risk: Option<ReadLimits>,
    /// It is a start of `run --once`.
    once: bool,
    /// Its `--wait`.
    wait: Option<Duration>,
    /// It notes the days it decides on, as `run` does.
    keeps_days: bool,
    /// The settings of the strategy, for `run --once`.
    label: &'static str,
    /// Seconds between two quotes, if not the usual ones.
    poll_secs: Option<u64>,
    quotes_take: Option<Duration>,
    /// A quote from after the close is not one of the regular session.
    post_market: bool,
    /// Happens while the venue is asked for a history.
    meanwhile: Option<Meanwhile>,
    /// Listed from the open of the ex-date on.
    dividends: Vec<Dividend>,
    paying: Paying,
    charges: PriceList,
    /// User-added holidays and special sessions for tests.
    holidays: ExtraDays,
    /// Ask in the approval queue, in an account without cash if the value says so.
    propose: Option<bool>,
    /// What `compare` would find.
    kept: std::cell::RefCell<Vec<Line>>,
}

impl Session1 {
    fn daily(bars: &[Bar]) -> Self {
        Self {
            kind: SegmentKind::Bars1d,
            frame: None,
            bars: bars.to_vec(),
            daily: bars.to_vec(),
            late: None,
            late_share: None,
            unofficial: None,
            before_final: None,
            odd: Vec::new(),
            down: None,
            hours: None,
            slow: None,
            split: None,
            refuses: None,
            early: None,
            no_quotes: false,
            decided: BTreeMap::new(),
            current: false,
            stale: false,
            ended: std::sync::Mutex::default(),
            sleep: None,
            basket: false,
            screen: None,
            picks: false,
            references: Vec::new(),
            only_held: Vec::new(),
            closes: false,
            held_quoted_ns: 0,
            loading_ns: 0,
            risk: None,
            once: false,
            wait: None,
            keeps_days: false,
            label: "test",
            poll_secs: None,
            quotes_take: None,
            post_market: false,
            meanwhile: None,
            dividends: Vec::new(),
            paying: Paying::default(),
            charges: PriceList::default(),
            holidays: ExtraDays::default(),
            propose: None,
            kept: Default::default(),
        }
    }

    /// The bars that the strategy sees of saved ones, as the command loads them.
    fn built(&self, bars: Vec<Bar>, now: i64) -> Vec<Bar> {
        let Some(frame) = self.frame else {
            return bars;
        };
        let known = Known {
            from: None,
            to: i64::MAX,
            now,
        };
        frame.build(bars, known).unwrap()
    }

    async fn run(
        &self,
        db: &Db,
        strategy: Box<dyn Strategy>,
        from_ns: i64,
        to_ns: i64,
    ) -> Vec<String> {
        let (ended, said) = self.try_run(db, strategy, from_ns, to_ns).await;
        ended.unwrap();
        said
    }

    async fn try_run(
        &self,
        db: &Db,
        strategy: Box<dyn Strategy>,
        from_ns: i64,
        to_ns: i64,
    ) -> (Result<Ended>, Vec<String>) {
        let clock = Arc::new(TestClock::at(from_ns, self.sleep));
        let venue = Venue {
            clock: Arc::clone(&clock),
            bars: {
                let quoted = |b: &&Bar| b.open_ts_ns >= self.held_quoted_ns;
                let held = self.only_held.iter().filter(quoted).cloned();
                [&self.bars[..], &self.references]
                    .concat()
                    .into_iter()
                    .chain(held)
                    .collect()
            },
            daily: [&self.daily[..], &self.references, &self.only_held].concat(),
            late: self.late,
            late_share: self.late_share.clone(),
            unofficial: self.unofficial.clone(),
            before_final: self.before_final.clone(),
            odd: self.odd.clone(),
            down: self.down,
            hours: self.hours,
            slow: self.slow.clone(),
            split: self.split.clone(),
            refuses: self.refuses.clone(),
            closes: self.closes,
            early: self.early,
            no_quotes: self.no_quotes,
            quotes_take: self.quotes_take,
            post_market: self.post_market,
            meanwhile: self.meanwhile.clone(),
            dividends: self.dividends.clone(),
            paying: self.paying.clone(),
        };
        let mut symbols: Vec<_> = self.bars.iter().map(|b| b.instrument.clone()).collect();
        symbols.sort();
        symbols.dedup();
        let mut known: BTreeMap<_, Vec<Bar>> = BTreeMap::new();
        for bar in &self.references {
            let bars = known.entry(bar.instrument.clone()).or_default();
            let shown = as_of(bar, self.split.as_ref(), from_ns);
            let late = self.late.filter(|(open_ns, _)| *open_ns == bar.open_ts_ns);
            let there_ns = bar.close_ts_ns + late.map_or(0, |(_, by)| by);
            bars.extend((there_ns < from_ns).then_some(shown));
        }
        let history: Vec<_> = self
            .bars
            .iter()
            .filter(|b| {
                let late = self.late.filter(|(open_ns, _)| *open_ns == b.open_ts_ns);
                let late = late.filter(|_| self.frame.is_some());
                let share = self.late_share.iter().find(|(id, _)| *id == b.instrument);
                let by = late.map_or(0, |(_, by)| by) + share.map_or(0, |(_, by)| *by);
                b.close_ts_ns + by < from_ns
            })
            .map(|b| as_of(b, self.split.as_ref(), if self.stale { 0 } else { from_ns }))
            .collect();
        let history = self.built(history, from_ns);
        for bars in known.values_mut() {
            *bars = self.built(std::mem::take(bars), from_ns);
        }
        let mut account = db.open();
        if self.propose != Some(true) {
            account
                .ensure_currency_cash(Money::new(dec!(100000), Currency::USD))
                .unwrap();
        }
        let folder = db.0.join("run-days");
        let days = if self.once {
            Days::claim(&folder, strategy.name(), &symbols).unwrap()
        } else if self.keeps_days {
            Days::watch(&folder, strategy.name(), &symbols).unwrap()
        } else {
            None
        };
        assert_eq!(days.is_some(), self.once || self.keeps_days);
        let days = days.map(Arc::new);
        let mut decided = self.decided.clone();
        let once = days.as_ref().filter(|_| self.once).map(|days| {
            let known_by = match &self.screen {
                Some((spec, listed)) => super::once::known_by(spec, listed),
                None => (super::run_days::keys(&symbols), self.label.into()),
            };
            let once = Once::begin(
                days,
                &symbols,
                (strategy.name(), self.basket, known_by),
                &account,
                &history,
                &mut decided,
            );
            once.unwrap().waiting(Wait::of(true, self.wait))
        });
        let settings = Settings {
            symbols,
            frame: self.frame.unwrap_or(self.kind.into()),
            fallback: Currency::USD,
            live: LiveConfig {
                // Not in step with the loop, so that a quote can be what wakes it.
                poll_interval: Duration::from_secs(self.poll_secs.unwrap_or(
                    if self.kind == SegmentKind::Bars1d {
                        29
                    } else {
                        1
                    },
                )),
                ..offline()
            },
            started_ns: from_ns - self.loading_ns,
            loaded_ns: from_ns,
            decided,
            current: self.current,
            days,
            once,
            charges: self.charges,
            basket: self.basket,
            propose_queue: self
                .propose
                .map(|_| stockwise_engine::proposal_queue::path_beside(&db.0.join("paper.db"))),
            starting_cash: StartingCash::default(),
            screen: self.screen.as_ref().map(|(spec, listed)| {
                let cash = stockwise_types::StartingCash::default();
                let vault = db.0.join("no-vault");
                let screened =
                    super::screen::Screened::new(spec, Some("list.txt"), listed, &cash, vault);
                screened.saving_in(db.0.join("screens.db"))
            }),
            picks: self.picks,
            references: known.into_iter().collect(),
            pauses: db.pauses(),
            best_days: BestDays::beside(&db.0.join("paper.db")),
            holidays: self.holidays.clone(),
        };
        let mut said = Vec::new();
        let mut report = |r: Report<'_>| {
            self.kept.borrow_mut().extend(r.line());
            said.push(match r {
                Report::Bar(..) | Report::Anew { .. } => return,
                Report::Note(s) => format!("note {s}"),
                Report::Decision(s) => s,
                Report::Execution(e) => format!("event {e:?}"),
            });
        };
        let nanos = u64::try_from(to_ns - from_ns).unwrap();
        let ended = run(
            settings,
            self.risk
                .clone()
                .map_or_else(|| fixed(limits()), |read| LiveRisk::new(limits(), read)),
            strategy,
            account,
            history,
            Arc::new(venue),
            clock.as_ref(),
            tokio::time::sleep(Duration::from_nanos(nanos)),
            &mut report,
        )
        .await;
        if let Ok(Ended::Split { decided }) = &ended {
            said.push(format!("split {}", clock.now_ns()));
            *self.ended.lock().unwrap() = decided.clone();
        }
        (ended, said)
    }
}

/// Just after bar `n` has closed.
fn after(bars: &[Bar], n: usize) -> i64 {
    bars[n].close_ts_ns + 10 * MINUTE_NS
}

#[tokio::test(start_paused = true)]
async fn daily_bars_trade_as_in_the_backtest() {
    let bars = us_days(30);
    for (tag, strategy) in [
        ("sma", sma as fn() -> _),
        ("trail", trailing),
        ("three", three_bars),
    ] {
        // `run` starts to trade on day 5, with nothing in the account.
        let first = if tag == "three" { 5 } else { 0 };
        let want = backtest_from(strategy(), &bars, first);
        assert!(want.len() > 3, "{want:?}");
        let db = Db::new(tag);
        let said = Session1::daily(&bars)
            .run(&db, strategy(), after(&bars, 4), after(&bars, 29))
            .await;
        assert_eq!(trades(&db.fills(), &bars), want, "{tag}");
        // One line per bar.
        let decided = said.iter().filter(|s| s.contains(" close ")).count();
        assert_eq!(decided, 25, "{said:#?}");
        assert!(said.iter().any(|s| s.ends_with(": no signal")));
        assert!(!said.iter().any(|s| s.contains("no closing price")));
        assert!(
            said.iter()
                .any(|s| s.contains("BUY 3 at market, waits for the next price"))
        );
    }
}

// What was told on this thread. The process has one listener for all tests.
thread_local!(static TOLD: RefCell<Vec<Notice>> = const { RefCell::new(Vec::new()) });

fn listen() {
    notice::listen(Box::new(|one| TOLD.with_borrow_mut(|told| told.push(one))));
    TOLD.take();
}

#[tokio::test(start_paused = true)]
async fn each_fill_of_a_run_is_told_once_with_the_time_the_account_gives_it() {
    listen();
    let bars = us_days(30);
    let db = Db::new("alerts");
    notice::watch_account(&db.0.join("paper.db"));
    // With a restart in the middle, which must not tell the earlier fills again.
    for (from, to) in [(4, 15), (15, 29)] {
        let (from, to) = (after(&bars, from), after(&bars, to));
        Session1::daily(&bars).run(&db, sma(), from, to).await;
    }
    let told: Vec<_> = TOLD
        .take()
        .into_iter()
        .filter(|one| one.kind == Kind::OrderFilled)
        .map(|one| (one.field("order_id").unwrap().to_string(), one.at))
        .collect();
    let filled: Vec<_> = db
        .fills()
        .into_iter()
        .map(|fill| {
            let since = Duration::from_nanos(fill.ts_ns.try_into().unwrap());
            (fill.client_order_id, std::time::UNIX_EPOCH + since)
        })
        .collect();
    assert!(filled.len() > 3, "{filled:?}");
    assert_eq!(told, filled);
}

/// One share was downloaded on a half day, so its bars end three hours before those of the other.
#[tokio::test(start_paused = true)]
async fn shares_that_end_hours_apart_trade_as_in_the_backtest() {
    let long = us_days(30);
    let prices: Vec<Bar> = long.iter().rev().cloned().collect();
    let short = long.iter().zip(prices).map(|(day, price)| Bar {
        instrument: inst("MSFT"),
        open_ts_ns: day.open_ts_ns,
        close_ts_ns: day.close_ts_ns - 3 * HOUR_NS,
        ..price
    });
    let both: Vec<Bar> = long.iter().cloned().chain(short).collect();
    let mut want = backtest(trailing(), &both);
    let shares: std::collections::BTreeSet<_> = want.iter().map(|t| t.0).collect();
    assert!(want.len() > 6 && shares.len() > 3, "{want:?}");
    let db = Db::new("half-day");
    let said = Session1::daily(&both)
        .run(&db, trailing(), after(&long, 4), after(&long, 29))
        .await;
    let mut got = trades(&db.fills(), &both);
    let key = |t: &Trade| format!("{t:?}");
    want.sort_by_key(key);
    got.sort_by_key(key);
    assert_eq!(got, want, "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn a_share_quoted_in_pence_trades_in_pounds_through_a_change_of_clocks() {
    // London, 08:00 to 16:30, with summer time from Sunday 29 March 2026.
    let opens = (0..)
        .map(|d| at("2026-03-16T00:00:00Z") + d * DAY_NS)
        .filter(|day| (*day / DAY_NS + 3) % 7 < 5)
        .map(|day| {
            let summer = day > at("2026-03-29T00:00:00Z");
            day + if summer { 7 } else { 8 } * HOUR_NS
        })
        .take(30);
    let mut bars = walk("VOD.L", 7, opens, 17 * HOUR_NS / 2);
    let pence = stockwise_types::QuoteUnit::from_feed("GBp").unwrap();
    for bar in &mut bars {
        bar.instrument = inst("LON:VOD").with_unit(pence);
        for price in [&mut bar.open, &mut bar.high, &mut bar.low, &mut bar.close] {
            *price = px(pence.to_main(price.as_decimal()).unwrap());
        }
    }
    let want = backtest(sma(), &bars);
    assert!(want.len() > 3, "{want:?}");
    let db = Db::new("london");
    let said = Session1::daily(&bars)
        .run(&db, sma(), after(&bars, 4), after(&bars, 29))
        .await;
    assert_eq!(trades(&db.fills(), &bars), want, "{said:#?}");
    assert!(want.iter().all(|t| t.4.currency == Currency::GBP));
    assert!(!said.iter().any(|s| s.contains("no closing price")));
    assert_eq!(db.open().saved_unit(&inst("VOD.L")).unwrap(), Some(pence));
}

#[test]
fn saved_prices_in_another_currency_do_not_warm_a_strategy_up() {
    let named = |code| {
        let unit = stockwise_types::QuoteUnit::from_feed(code).unwrap();
        inst("CSPX.L").with_unit(unit)
    };
    let mut bars = us_days(3);
    for bar in &mut bars {
        bar.instrument = named("USD");
    }
    assert!(ensure_same_currency(&named("USD"), &bars).is_ok());
    let why = ensure_same_currency(&named("GBP"), &bars).unwrap_err();
    let command = "`stockwise order currency CSPX.L GBP`";
    assert!(why.to_string().contains(command), "{why}");
    assert!(ensure_same_currency(&inst(AAPL), &us_days(3)).is_ok());
}

#[tokio::test(start_paused = true)]
async fn a_feed_that_changes_its_currency_stops_the_share_and_says_so_once() {
    let mut bars = us_days(20);
    let unit = |code| stockwise_types::QuoteUnit::from_feed(code).unwrap();
    for (n, bar) in bars.iter_mut().enumerate() {
        let code = if n < 14 { "USD" } else { "EUR" };
        bar.instrument = inst("CSPX.L").with_unit(unit(code));
    }
    let db = Db::new("changed");
    let said = Session1::daily(&bars)
        .run(&db, sma(), after(&bars, 4), after(&bars, 19))
        .await;
    let told = said
        .iter()
        .filter(|s| s.starts_with("note warning") && s.contains("now quotes it in EUR"));
    assert_eq!(told.count(), 1, "{said:#?}");
    assert!(said.iter().any(|s| s.contains("SELL 3 at market, refused")));
    let fills = db.fills();
    assert_eq!(fills.len(), 1);
    assert!(
        fills
            .iter()
            .all(|f| f.fee.currency == Currency::USD && f.ts_ns < bars[14].open_ts_ns)
    );
}

#[tokio::test(start_paused = true)]
async fn a_day_that_is_left_out_is_named_once_and_not_traded() {
    let mut bars = us_days(12);
    let odd = bars.remove(8);
    let mut session = Session1::daily(&bars);
    session.odd = vec![OddBar::new(odd.open_ts_ns, odd.close_ts_ns, 0, true)];
    let db = Db::new("odd-day");
    let said = session
        .run(&db, sma(), after(&bars, 5), after(&bars, 10))
        .await;
    let day = stockwise_venues::history::day_of(odd.close_ts_ns);
    let told: Vec<_> = said.iter().filter(|s| s.contains("left out")).collect();
    assert_eq!(told.len(), 1, "{said:#?}");
    assert!(told[0].contains(&day), "{told:?}");
    // It is not also called late, missing or a holiday.
    assert!(
        !said.iter().any(|s| s.contains("no closing price")),
        "{said:#?}"
    );
    let decided = |s: &&String| s.starts_with(&day);
    assert_eq!(said.iter().filter(decided).count(), 0, "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn two_names_of_one_share_trade_as_one() {
    let bars = us_days(25);
    let want = backtest(trailing(), &bars);
    assert!(want.len() > 3, "{want:?}");
    // The backtest and the run get every second bar under the other name.
    let mut mixed = bars.clone();
    for bar in mixed.iter_mut().step_by(2) {
        bar.instrument = inst("NASDAQ:AAPL");
    }
    assert_eq!(backtest(trailing(), &mixed), want);
    let db = Db::new("names");
    let said = Session1::daily(&mixed)
        .run(&db, trailing(), after(&bars, 4), after(&bars, 24))
        .await;
    assert_eq!(trades(&db.fills(), &bars), want, "{said:#?}");
    // One decision for each bar, not one for each name.
    let decided = said.iter().filter(|s| s.contains(" close ")).count();
    assert_eq!(decided, 20, "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn minute_bars_trade_as_in_the_backtest() {
    // Two sessions of an hour, on a Tuesday and a Wednesday.
    let days = [at("2026-06-02T13:30:00Z"), at("2026-06-03T13:30:00Z")];
    let opens = days
        .into_iter()
        .flat_map(|day| (0..60).map(move |m| day + m * MINUTE_NS));
    let bars = walk(AAPL, 3, opens, MINUTE_NS);
    let mut session = Session1::daily(&bars);
    session.kind = SegmentKind::Bars1m;
    session.daily = walk(AAPL, 1, (-3..2).map(|d| days[0] + d * DAY_NS), HOUR_NS);
    let want = backtest(sma(), &bars);
    assert!(want.len() > 15);
    let db = Db::new("minute");
    let from = bars[4].close_ts_ns + 2 * SECOND_NS;
    session
        .run(&db, sma(), from, bars[119].close_ts_ns + MINUTE_NS)
        .await;
    assert_eq!(trades(&db.fills(), &bars), want);
}

#[tokio::test(start_paused = true)]
async fn the_settings_file_halts_a_run_that_is_going() {
    let bars = us_days(30);
    let want = backtest(sma(), &bars);
    let (first_buy, first_sell) = (want[0].0, want[1].0);
    assert!(want.len() > 3);
    for broken in [false, true] {
        let db = Db::new(if broken { "broken" } else { "halted" });
        let mut session = Session1::daily(&bars);
        let clock = Arc::new(std::sync::OnceLock::new());
        let read_clock = Arc::clone(&clock);
        let from = after(&bars, 4);
        // Halted from the middle of the first holding until long after its exit.
        let resume = want[3].0 + DAY_NS / 2;
        session.risk = Some(Arc::new(move || {
            let since: &tokio::time::Instant = read_clock.get_or_init(tokio::time::Instant::now);
            let now = from + i64::try_from(since.elapsed().as_nanos()).unwrap();
            let halted = (first_buy + HOUR_NS..resume).contains(&now);
            if halted && broken {
                return Err("line 3 is broken".into());
            }
            Ok(RiskLimits {
                kill_switch_armed: halted,
                ..limits()
            })
        }));
        let said = session.run(&db, sma(), from, after(&bars, 29)).await;
        let got = trades(&db.fills(), &bars);
        assert_eq!(got[..2], want[..2], "the exit passes: {said:#?}");
        assert!(
            got[2..]
                .iter()
                .all(|t| t.0 > first_sell && t.0 >= resume - DAY_NS),
            "bought while halted: {said:#?}"
        );
        let count = |text: &str| said.iter().filter(|s| s.contains(text)).count();
        let (stop, go) = if broken {
            ("note warning: the risk limits are not known", "read again")
        } else {
            ("note trading is halted", "note trading goes on")
        };
        assert_eq!((count(stop), count(go)), (1, 1), "{said:#?}");
        let why = if broken { "line 3" } else { "kill" };
        assert!(
            said.iter()
                .any(|s| s.contains("BUY") && s.contains("refused") && s.contains(why)),
            "{said:#?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_restart_goes_on_where_the_run_stopped() {
    let bars = us_days(25);
    stopped_and_started("restart", trailing, &bars, backtest(trailing(), &bars)).await;
    // The bars held before a restart count too. `run` starts to trade on day 5.
    let want = backtest_from(three_bars(), &bars, 5);
    assert!(want.len() > 6, "{want:?}");
    stopped_and_started("restart-three", three_bars, &bars, want).await;
    // So does the level that a position was opened at.
    let want = backtest(back_below_the_level(), &bars);
    let sides: Vec<Side> = want.iter().map(|trade| trade.1).collect();
    assert_eq!(sides, [Side::Buy, Side::Sell, Side::Buy]);
    stopped_and_started("restart-level", back_below_the_level, &bars, want).await;
}

async fn stopped_and_started(
    tag: &str,
    strategy: fn() -> Box<dyn Strategy>,
    bars: &[Bar],
    want: Vec<Trade>,
) {
    let db = Db::new(tag);
    let session = Session1::daily(bars);
    // Stop in the middle of a session, before it opens and right after each decision.
    let mut from = after(bars, 4);
    let mut said = Vec::new();
    for n in 5..24 {
        let stop = match n % 3 {
            0 => bars[n].open_ts_ns + HOUR_NS,
            1 => bars[n].open_ts_ns - 3 * HOUR_NS,
            _ => after(bars, n),
        };
        if stop > from {
            said.extend(session.run(&db, strategy(), from, stop).await);
            from = stop + MINUTE_NS;
        }
    }
    said.extend(session.run(&db, strategy(), from, after(bars, 24)).await);
    assert_eq!(trades(&db.fills(), bars), want, "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn a_bar_that_ended_while_stopped_is_not_traded_later() {
    let bars = us_days(25);
    let want = backtest(sma(), &bars);
    // The bar whose signal buys, and the one whose signal sells what it bought.
    let index = |t: &Trade| bars.iter().position(|b| b.open_ts_ns == t.0).unwrap();
    let (buy, sell) = (index(&want[0]) - 1, index(&want[1]) - 1);
    assert!(sell > buy + 1);

    let db = Db::new("missed-buy");
    let session = Session1::daily(&bars);
    let said = session
        .run(&db, sma(), after(&bars, buy), after(&bars, sell))
        .await;
    assert!(db.fills().is_empty(), "{said:#?}");
    assert!(db.open().open_orders().unwrap().is_empty());

    let db = Db::new("missed-sell");
    session
        .run(&db, sma(), after(&bars, 4), bars[sell].open_ts_ns + HOUR_NS)
        .await;
    assert_eq!(db.fills().len(), 1);
    let said = session
        .run(&db, sma(), after(&bars, sell), after(&bars, sell + 1))
        .await;
    assert_eq!(db.fills().len(), 1, "{said:#?}");
    assert!(
        said.iter()
            .any(|s| s.contains("would have closed AUTO:AAPL")),
        "{said:#?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_late_bar_fills_at_a_later_price_never_at_one_already_gone() {
    let bars = us_days(25);
    let want = backtest(sma(), &bars);
    let fill_bar = bars.iter().position(|b| b.open_ts_ns == want[0].0).unwrap();
    let signal = &bars[fill_bar - 1];
    let mut session = Session1::daily(&bars);
    // It appears four hours into the next session.
    let appears = bars[fill_bar].open_ts_ns + 4 * HOUR_NS;
    session.late = Some((signal.open_ts_ns, appears - signal.close_ts_ns));
    let db = Db::new("late");
    session
        .run(&db, sma(), after(&bars, 4), bars[fill_bar].close_ts_ns)
        .await;
    let fills = db.fills();
    assert!(fills[0].ts_ns >= appears, "{fills:?}");
    let base = price_between(&bars[fill_bar]);
    let want = paid(Side::Buy, 3, base, &bars[..fill_bar]);
    assert_eq!(Some(fills[0].fill_price), want);
}

#[tokio::test(start_paused = true)]
async fn a_day_without_a_close_is_reported_and_never_traded() {
    let bars = us_days(25);
    let want = backtest(sma(), &bars);
    let fill_bar = bars.iter().position(|b| b.open_ts_ns == want[0].0).unwrap();
    let unknown = &bars[fill_bar - 1];
    let day = bar_time(SegmentKind::Bars1d, unknown.open_ts_ns);
    let mut session = Session1::daily(&bars);
    session.late = Some((unknown.open_ts_ns, 365 * DAY_NS));
    let db = Db::new("no-close");
    let to = after(&bars, fill_bar);
    let said = session.run(&db, sma(), after(&bars, 4), to).await;
    let notes: Vec<_> = said
        .iter()
        .filter(|s| s.contains(&format!("no closing price for AUTO:AAPL on {day}")))
        .collect();
    // Once while it is awaited, however often it is asked for, and once when it is passed over.
    assert_eq!(notes.len(), 2, "{said:#?}");
    assert!(notes[0].contains("decides nothing"), "{notes:?}");
    assert!(notes[1].contains("goes on without that day"), "{notes:?}");
    assert!(!said.iter().any(|s| s.starts_with(&day)), "{said:#?}");
    // Nothing was bought on the session after it.
    assert!(db.fills().is_empty(), "{said:#?}");

    // A start with the hole in its history says so too.
    session.bars.retain(|b| b.open_ts_ns != unknown.open_ts_ns);
    let db = Db::new("no-close-start");
    let said = session.run(&db, sma(), to, to + HOUR_NS).await;
    assert!(
        said[1].contains(&day) && said[1].contains("goes on without that day"),
        "{said:#?}"
    );
}

/// Yahoo lists some Indian holidays with the close of the day before and no volume. A backtest leaves them
/// out, so `run` must not decide, count or fill on them either.
#[tokio::test(start_paused = true)]
async fn an_indian_day_without_trading_is_no_bar() {
    let open = |day: i64| at("2026-01-19T03:45:00Z") + day * DAY_NS;
    // Weekdays from Monday 19 January. Day 7 is Republic Day.
    let opens = (0..26).filter(|d| d % 7 < 5 && *d != 7).map(open);
    let bars = walk(RELIANCE, 7, opens, 25 * HOUR_NS / 4);
    let friday = bars.iter().rposition(|b| b.open_ts_ns < open(7)).unwrap();
    let close = bars[friday].close;
    let idle = Bar {
        open_ts_ns: open(7),
        close_ts_ns: open(7) + 25 * HOUR_NS / 4 - 1,
        open: close,
        high: close,
        low: close,
        volume: Decimal::ZERO,
        ..bars[friday].clone()
    };
    let mut session = Session1::daily(&bars);
    session.daily.insert(friday + 1, idle);
    // An order waits over the holiday, a holding is counted over it, and the first bar comes after it.
    for first in [friday, friday - 1, friday + 1] {
        let db = Db::new(&format!("idle-{first}"));
        // Half an hour after normal trading the day before is over.
        let from = after(&bars, first - 1) + 30 * MINUTE_NS;
        let to = after(&bars, bars.len() - 1);
        let said = session.run(&db, three_bars(), from, to).await;
        let want = backtest_from(three_bars(), &bars, first);
        assert_eq!(trades(&db.fills(), &bars), want, "{said:#?}");
        assert!(
            !said.iter().any(|s| s.starts_with("2026-01-26")),
            "{said:#?}"
        );
        let closed = said
            .iter()
            .filter(|s| s.contains("is closed on 2026-01-26 (Republic Day)"));
        assert_eq!(closed.count(), 1, "{said:#?}");
        let missing = said
            .iter()
            .filter(|s| s.contains("no closing price for AUTO:RELIANCE.NS on 2026-01-26"));
        assert_eq!(missing.count(), 0, "{said:#?}");
    }
    // After 2027 (list ended), an unlisted Indian idle day is still awaited and passed over.
    let open = |day: i64| at("2028-01-17T03:45:00Z") + day * DAY_NS;
    let opens = (0..14).filter(|d| d % 7 < 5 && *d != 7).map(open);
    let bars = walk(RELIANCE, 7, opens, 25 * HOUR_NS / 4);
    let friday = bars.iter().rposition(|b| b.open_ts_ns < open(7)).unwrap();
    let close = bars[friday].close;
    let idle = Bar {
        open_ts_ns: open(7),
        close_ts_ns: open(7) + 25 * HOUR_NS / 4 - 1,
        open: close,
        high: close,
        low: close,
        volume: Decimal::ZERO,
        ..bars[friday].clone()
    };
    let mut session = Session1::daily(&bars);
    session.daily.insert(friday + 1, idle);
    let db = Db::new("idle-2028");
    let from = after(&bars, friday - 1) + 30 * MINUTE_NS;
    let to = after(&bars, bars.len() - 1);
    let said = session.run(&db, three_bars(), from, to).await;
    let missing = said
        .iter()
        .filter(|s| s.contains("no closing price for AUTO:RELIANCE.NS on 2028-01-24"));
    assert_eq!(missing.count(), 2, "awaited, then passed over: {said:#?}");
}

/// The close of an Indian day can come from an auction after normal trading.
#[tokio::test(start_paused = true)]
async fn an_indian_day_is_decided_on_after_the_closing_auction() {
    let bars = indian_days(25);
    let want = backtest(sma(), &bars);
    let fill_bar = bars.iter().position(|b| b.open_ts_ns == want[0].0).unwrap();
    let end = bars[fill_bar - 1].close_ts_ns;
    // Until the auction is over, Yahoo has a close with which there would be no signal.
    let mut session = Session1::daily(&bars);
    let mut early = bars[fill_bar - 1].clone();
    early.close = px(bars[fill_bar - 2].close.as_decimal() - dec!(100));
    early.low = early.close;
    session.before_final = Some((early, end + 16 * MINUTE_NS));
    let db = Db::new("auction");
    let from = after(&bars, 4) + HOUR_NS;
    let said = session.run(&db, sma(), from, end + 29 * MINUTE_NS).await;
    let day = bar_time(SegmentKind::Bars1d, bars[fill_bar - 1].open_ts_ns);
    let head = format!("{day} AUTO:{RELIANCE} close");
    assert!(!said.iter().any(|s| s.contains(&head)), "{said:#?}");
    let told = said.iter().filter(|s| s.contains("at 16:00 there"));
    assert_eq!(told.count(), 1, "{said:#?}");

    let db = Db::new("auction-over");
    let said = session.run(&db, sma(), from, end + 31 * MINUTE_NS).await;
    assert!(said.iter().any(|s| s.contains(&head)), "{said:#?}");
    assert_eq!(db.open().open_orders().unwrap().len(), 1, "{said:#?}");
    // Started again while the auction runs, it is still in time for the day. After that it is too late.
    for (minutes, orders) in [(15, 1), (29, 1), (31, 0)] {
        let db = Db::new(&format!("auction-again-{minutes}"));
        let again = end + minutes * MINUTE_NS;
        let said = session.run(&db, sma(), again, end + HOUR_NS).await;
        let waiting = db.open().open_orders().unwrap().len();
        assert_eq!(waiting, orders, "{minutes}: {said:#?}");
        let next = said
            .iter()
            .find(|s| s.contains("The first bar to trade on ends"));
        let today = next.unwrap().contains(&format!("ends at {day} 10:30 UTC"));
        assert_eq!(today, orders == 1, "{said:#?}");
    }
    // It fills at the next open, as in the backtest, and not at the price of the auction.
    let db = Db::new("auction-fill");
    let to = bars[fill_bar].close_ts_ns;
    let said = session.run(&db, sma(), from, to).await;
    assert_eq!(trades(&db.fills(), &bars), want[..1], "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn a_day_without_an_official_close_is_decided_on_time_and_only_once() {
    let bars = us_days(25);
    let want = backtest(sma(), &bars);
    let fill_bar = bars.iter().position(|b| b.open_ts_ns == want[0].0).unwrap();
    let signal = &bars[fill_bar - 1];
    let day = bar_time(SegmentKind::Bars1d, signal.open_ts_ns);
    // The official close comes ten hours later, and with it there would be no signal.
    let mut official = bars.clone();
    official[fill_bar - 1].close = px(bars[fill_bar - 2].close.as_decimal() - dec!(100));
    let mut changed = official.clone();
    changed.truncate(fill_bar + 1);
    assert!(backtest(sma(), &changed).is_empty());
    let mut session = Session1::daily(&bars);
    session.daily = official.clone();
    session.late = Some((signal.open_ts_ns, 10 * HOUR_NS));
    session.unofficial = Some(signal.clone());
    let count = |said: &[String], text: &str| said.iter().filter(|s| s.contains(text)).count();

    let db = Db::new("unofficial");
    let to = bars[fill_bar].close_ts_ns;
    let said = session.run(&db, sma(), after(&bars, 4), to).await;
    assert_eq!(trades(&db.fills(), &bars), want[..1], "{said:#?}");
    assert_eq!(
        count(&said, &format!("AUTO:AAPL on {day} is not published yet")),
        1,
        "{said:#?}"
    );
    assert_eq!(count(&said, "no closing price"), 0, "{said:#?}");
    assert_eq!(
        count(&said, &format!("{day} AUTO:AAPL close")),
        1,
        "{said:#?}"
    );

    // Stopped after the decision, and started again before and after the official close came.
    let db = Db::new("unofficial-restart");
    let decided = after(&bars, fill_bar - 1);
    session.run(&db, sma(), after(&bars, 4), decided).await;
    assert_eq!(db.open().open_orders().unwrap().len(), 1);
    let evening = decided + HOUR_NS;
    let mut said = session.run(&db, sma(), decided + MINUTE_NS, evening).await;
    session.bars = official;
    said.extend(session.run(&db, sma(), evening + 11 * HOUR_NS, to).await);
    assert_eq!(trades(&db.fills(), &bars), want[..1], "{said:#?}");
    assert!(db.open().open_orders().unwrap().is_empty());
}

/// Before a half day Yahoo gives the day before the length of the short one as well.
#[tokio::test(start_paused = true)]
async fn an_order_never_fills_on_the_day_it_was_decided_on() {
    let bars = us_days(25);
    let want = backtest(sma(), &bars);
    let fill_bar = bars.iter().position(|b| b.open_ts_ns == want[0].0).unwrap();
    let mut short = bars[fill_bar - 1].clone();
    short.close_ts_ns -= 3 * HOUR_NS;
    for official in [true, false] {
        let mut session = Session1::daily(&bars);
        if official {
            session.daily[fill_bar - 1] = short.clone();
        } else {
            session.daily.remove(fill_bar - 1);
            session.unofficial = Some(short.clone());
        }
        // Asleep over the close, awake in the night: the last quote is the closing one.
        let close = bars[fill_bar - 1].close_ts_ns;
        let from = after(&bars, 4);
        session.sleep = Some((close - 4 * HOUR_NS - from, 13 * HOUR_NS));
        let db = Db::new(if official { "short-day" } else { "short-late" });
        let to = bars[fill_bar].close_ts_ns;
        let said = session.run(&db, sma(), from, to).await;
        assert_eq!(trades(&db.fills(), &bars), want[..1], "{said:#?}");
    }
}

/// Whatever the last bar's length is, the half day is over at 13:00.
#[tokio::test(start_paused = true)]
async fn a_half_day_is_decided_when_it_ends() {
    let mut bars = us_days(25);
    let want = backtest(sma(), &bars);
    let fill_bar = bars.iter().position(|b| b.open_ts_ns == want[0].0).unwrap();
    let half = &mut bars[fill_bar - 1];
    half.close_ts_ns -= 3 * HOUR_NS;
    let (open, end) = (half.open_ts_ns, half.close_ts_ns + 1);
    let mut session = Session1::daily(&bars);
    session.hours = Some((open, end));
    // Started before the first trade, after it, and the day before.
    for (n, from) in [open - HOUR_NS, open + HOUR_NS, after(&bars, fill_bar - 2)]
        .into_iter()
        .enumerate()
    {
        let db = Db::new(&format!("half-day-ends-{n}"));
        session.run(&db, sma(), from, end + 5 * MINUTE_NS).await;
        assert_eq!(db.open().open_orders().unwrap().len(), 1, "start {n}");
    }
}

#[tokio::test(start_paused = true)]
async fn after_an_outage_a_holding_does_not_count_at_an_old_close() {
    let days = us_days(12);
    let mut long = vec![(100, 100); 12];
    let mut short = long.clone();
    // The first share is bought on day 6 and opens at 200 on day 8, when the other gives its signal.
    (long[5], short[8]) = ((99, 100), (99, 100));
    long[8..].fill((200, 200));
    let mut bars = priced(AAPL, &days, &long, 0);
    bars.extend(priced("MSFT", &days, &short, 3 * HOUR_NS));
    let mut session = Session1::daily(&bars);
    // Days 7 and 8 come together, and with them a quote from day 9.
    let (from, to) = (
        days[7].close_ts_ns - 4 * HOUR_NS,
        days[9].open_ts_ns + HOUR_NS,
    );
    session.down = Some((from, to));
    let db = Db::new("outage-old-close");
    let cash = Money::new(dec!(30000), Currency::USD);
    db.open().ensure_currency_cash(cash).unwrap();
    let said = session
        .run(
            &db,
            buy_after_a_rise("15%"),
            after(&days, 4),
            days[11].close_ts_ns,
        )
        .await;
    // 15% of 30,000, and then of 34,500.
    let bought: Vec<_> = db.fills().iter().map(|f| f.fill_qty.as_decimal()).collect();
    assert_eq!(bought, [dec!(45), dec!(51)], "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn a_close_while_the_history_loads_is_still_decided_on() {
    let bars = us_days(25);
    let want = backtest(sma(), &bars);
    let fill_bar = bars.iter().position(|b| b.open_ts_ns == want[0].0).unwrap();
    let mut session = Session1::daily(&bars);
    session.loading_ns = MINUTE_NS;
    let db = Db::new("close-while-loading");
    let from = bars[fill_bar - 1].close_ts_ns + 20 * SECOND_NS;
    let said = session
        .run(&db, sma(), from, bars[fill_bar].close_ts_ns)
        .await;
    assert_eq!(trades(&db.fills(), &bars), want[..1], "{said:#?}");
}

#[test]
fn a_last_price_that_can_still_move_is_not_loaded_at_the_start() {
    let bars = us_days(3);
    let last = bars[2].clone();
    let load = |unofficial: Option<Bar>, after_ns| {
        let mut loaded = bars.clone();
        let used = drop_unsettled(&mut loaded, unofficial, last.close_ts_ns + after_ns);
        (loaded.len(), used.is_some())
    };
    assert_eq!(load(Some(last.clone()), 2 * MINUTE_NS), (2, false));
    assert_eq!(load(Some(last.clone()), LAST_PRICE_SETTLED_NS), (3, true));
    assert_eq!(load(None, 2 * MINUTE_NS), (3, false), "an official close");
}

#[tokio::test(start_paused = true)]
async fn an_outage_delays_bars_but_changes_no_trade() {
    let bars = us_days(25);
    let want = backtest(sma(), &bars);
    let fill_bar = bars.iter().position(|b| b.open_ts_ns == want[1].0).unwrap();
    let mut session = Session1::daily(&bars);
    // From an hour before the close that decides until two hours after it.
    let close = bars[fill_bar - 1].close_ts_ns;
    session.down = Some((close - HOUR_NS, close + 2 * HOUR_NS));
    let db = Db::new("outage");
    let said = session
        .run(&db, sma(), after(&bars, 4), after(&bars, 24))
        .await;
    assert_eq!(trades(&db.fills(), &bars), want);
    let count = |text: &str| said.iter().filter(|s| s.contains(text)).count();
    assert_eq!(count("no new bars for"), 1, "{said:#?}");
    assert_eq!(count("no quotes for"), 1, "{said:#?}");
    assert_eq!(count("are back"), 1, "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn after_a_long_outage_only_the_newest_bar_trades() {
    let bars = us_days(25);
    let want = backtest(sma(), &bars);
    let fill_bar = bars.iter().position(|b| b.open_ts_ns == want[0].0).unwrap();
    let mut session = Session1::daily(&bars);
    session.down = Some((
        bars[fill_bar - 1].close_ts_ns - HOUR_NS,
        bars[fill_bar].close_ts_ns + HOUR_NS,
    ));
    let db = Db::new("long-outage");
    let said = session
        .run(&db, sma(), after(&bars, 4), bars[fill_bar + 1].close_ts_ns)
        .await;
    assert!(db.fills().is_empty(), "{said:#?}");
    assert!(
        said.iter().any(|s| s.contains("BUY 3 at market, not sent")),
        "{said:#?}"
    );
}

#[test]
fn bars_of_one_day_stay_together_when_they_end_hours_apart() {
    let mut due: Vec<(usize, bool, Bar)> = Vec::new();
    // Symbol 0 ends three hours after symbol 1, as around a half day. Symbol 2 is Indian.
    let india = us_days(2).into_iter().map(|mut b| {
        b.open_ts_ns = b.open_ts_ns.div_euclid(DAY_NS) * DAY_NS + 15 * HOUR_NS / 4;
        b.close_ts_ns = b.open_ts_ns + 25 * HOUR_NS / 4 - 1;
        b
    });
    due.extend(india.map(|b| (2, true, b)));
    due.extend(us_days(2).into_iter().map(|b| (0, true, b)));
    due.extend(us_days(2).into_iter().map(|mut b| {
        b.close_ts_ns -= 3 * HOUR_NS;
        (1, true, b)
    }));
    let groups: Vec<Vec<(usize, i64)>> = side_by_side(due)
        .into_iter()
        .map(|g| {
            g.iter()
                .map(|(i, _, b)| (*i, b.open_ts_ns / DAY_NS))
                .collect()
        })
        .collect();
    let day = us_days(1)[0].open_ts_ns / DAY_NS;
    let next = day + 1;
    let want = [
        vec![(2, day)],
        vec![(1, day), (0, day)],
        vec![(2, next)],
        vec![(1, next), (0, next)],
    ];
    assert_eq!(groups, want);
    // A basket decides on the last bar, so one that may not trade comes first.
    let day = us_days(1).remove(0);
    let groups = side_by_side(vec![(0, true, day.clone()), (1, false, day)]);
    let order: Vec<_> = groups[0].iter().map(|(i, trade, _)| (*i, *trade)).collect();
    assert_eq!(order, [(1, false), (0, true)]);
    // One minute after the other.
    let opens = (0..3).map(|m| at("2026-06-02T13:30:00Z") + m * MINUTE_NS);
    let minutes = walk(AAPL, 3, opens, MINUTE_NS);
    let groups = side_by_side(minutes.into_iter().map(|b| (0, true, b)).collect());
    assert_eq!(groups.len(), 3);
}

/// Writes down the coin's price at every bar of the share, by its open.
struct CoinPrice(Arc<std::sync::Mutex<BTreeMap<i64, Option<Price>>>>);

impl Strategy for CoinPrice {
    fn name(&self) -> &str {
        "coin-price"
    }

    fn on_event(
        &mut self,
        env: &stockwise_bus::EventEnvelope<MarketEvent>,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        if let MarketEvent::Bar(bar) = &env.payload
            && bar.instrument == inst(AAPL)
        {
            let price = ctx.last_price(&inst("BTC-USD"));
            self.0.lock().unwrap().insert(bar.open_ts_ns, price);
        }
        Vec::new()
    }
}

#[tokio::test(start_paused = true)]
async fn a_decision_does_not_know_a_close_from_later_that_day() {
    let us = us_days(12);
    // A coin at 1,000 that is at 400 when its day 7 ends, three hours after New York, and back at once.
    let coins = us.iter().enumerate().map(|(n, day)| {
        let open_ts_ns = day.open_ts_ns.div_euclid(DAY_NS) * DAY_NS;
        let close = px(if n == 7 { dec!(400) } else { dec!(1000) });
        Bar {
            instrument: inst("BTC-USD"),
            open_ts_ns,
            close_ts_ns: open_ts_ns + DAY_NS - 1,
            open: px(dec!(1000)),
            high: px(dec!(1000)),
            low: close,
            close,
            volume: dec!(1000),
        }
    });
    let mut bars = us.clone();
    bars.extend(coins);
    let seen = Arc::default();
    let strategy = CoinPrice(Arc::clone(&seen));
    let mut session = Session1::daily(&bars);
    // Asleep over both closes of day 7, so that they come together.
    let midnight = us[7].open_ts_ns.div_euclid(DAY_NS) * DAY_NS + DAY_NS;
    let (from, asleep) = (after(&us, 5), us[7].close_ts_ns - HOUR_NS);
    session.sleep = Some((asleep - from, midnight + HOUR_NS / 2 - asleep));
    let db = Db::new("later-close");
    session
        .run(&db, Box::new(strategy), from, us[8].close_ts_ns)
        .await;
    // Day 7 is decided at 1,000, the last price before the share closed.
    let price = seen.lock().unwrap()[&us[7].open_ts_ns];
    assert_eq!(price, Some(px(dec!(1000))));
}

#[test]
fn orders_due_at_one_open_do_not_know_the_closes_of_that_bar() {
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    paper
        .deposit(Money::new(dec!(100000), Currency::USD))
        .unwrap();
    let mut broker = RunBroker::new(
        paper,
        fixed(limits()),
        Currency::USD,
        "run-1".into(),
        no_pauses(),
        false,
    );
    broker.trading = true;
    let bars = |day: i64, prices: [(i64, i64); 2]| -> Vec<Bar> {
        let bars = [AAPL, "MSFT"].into_iter().zip(prices);
        bars.map(|(symbol, (open, close))| {
            let [o, c] = [open, close].map(|p| Price::try_new(p.into()).unwrap());
            Bar {
                instrument: inst(symbol),
                open_ts_ns: day * DAY_NS,
                close_ts_ns: (day + 1) * DAY_NS - 1,
                open: o,
                high: o.max(c),
                low: o.min(c),
                close: c,
                volume: dec!(1_000_000),
            }
        })
        .collect()
    };
    let show = |broker: &mut RunBroker, day, prices, orders: &[OrderIntent]| {
        let bars = bars(day, prices);
        let together: Vec<_> = bars.iter().collect();
        broker.show_opens(&together).unwrap();
        broker.show_closes(&together).unwrap();
        for bar in bars {
            let now_ns = bar.close_ts_ns;
            Broker::on_market(broker, &MarketEvent::Bar(bar), now_ns).unwrap();
        }
        for order in orders {
            Broker::submit(broker, order, (day + 1) * DAY_NS - 1).unwrap();
        }
    };
    let mut second = order("msft", Side::Buy, 1, None);
    if let OrderIntent::Submit { instrument, .. } = &mut second {
        *instrument = inst("MSFT");
    }
    let calm = [(100, 100), (100, 100)];
    show(
        &mut broker,
        20_000,
        calm,
        &[order("aapl", Side::Buy, 200, None)],
    );
    show(&mut broker, 20_001, calm, &[second]);
    // AAPL loses 16,000 in the course of the day on which MSFT is bought at the open.
    show(&mut broker, 20_002, [(100, 20), (100, 100)], &[]);
    assert_eq!(broker.paper.positions().unwrap().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn two_symbols_trade_in_their_own_currencies() {
    let us = us_days(25);
    let india_opens = us.iter().map(|b| b.open_ts_ns.div_euclid(DAY_NS) * DAY_NS);
    let india = walk(
        RELIANCE,
        21,
        india_opens.map(|day| day + 3 * HOUR_NS + 45 * MINUTE_NS),
        25 * HOUR_NS / 4,
    );
    let mut both = us.clone();
    both.extend(india.iter().cloned());
    let db = Db::new("currencies");
    Session1::daily(&both)
        .run(&db, sma(), after(&us, 4), after(&us, 24))
        .await;
    for bars in [&us, &india] {
        let mut fills = db.fills();
        fills.retain(|f| f.instrument == bars[0].instrument);
        let want = backtest(sma(), bars);
        assert!(want.len() > 1);
        assert_eq!(trades(&fills, bars), want);
    }
    let cash = db.open().cash_balances().unwrap();
    assert_eq!(cash.len(), 2, "{cash:?}");
}

/// Sends its orders after the numbered bar and writes down every answer.
struct Script {
    orders: Vec<(usize, OrderIntent)>,
    seen: usize,
    heard: Arc<std::sync::Mutex<Vec<String>>>,
}

impl Strategy for Script {
    fn name(&self) -> &str {
        "script"
    }

    fn on_event(
        &mut self,
        env: &stockwise_bus::EventEnvelope<MarketEvent>,
        _: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        assert!(matches!(env.payload, MarketEvent::Bar(_)));
        let now = self.seen;
        self.seen += 1;
        let due = self.orders.iter().filter(|(n, _)| *n == now);
        due.map(|(_, o)| o.clone()).collect()
    }

    fn on_execution(
        &mut self,
        env: &stockwise_bus::EventEnvelope<ExecutionEvent>,
        _: &StrategyContext<'_>,
    ) {
        let kind = match &env.payload {
            ExecutionEvent::Accepted { .. } => "accepted",
            ExecutionEvent::Filled(_) => "filled",
            ExecutionEvent::Cancelled { .. } => "cancelled",
            ExecutionEvent::Rejected { .. } => "rejected",
        };
        let id = env.payload.client_order_id();
        self.heard
            .lock()
            .unwrap()
            .push(format!("{}:{id} {kind}", self.seen));
    }
}

fn order(id: &str, side: Side, qty: i64, limit: Option<i64>) -> OrderIntent {
    OrderIntent::Submit {
        client_order_id: id.into(),
        instrument: inst(AAPL),
        side,
        qty: Qty::new(qty.into()),
        order_type: limit.map_or(OrderType::Market, |p| OrderType::Limit {
            price: px(p.into()),
        }),
        tif: TimeInForce::Gtc,
    }
}

#[tokio::test(start_paused = true)]
async fn a_strategy_cancels_and_amends_by_its_own_ids_also_after_a_restart() {
    let bars = us_days(12);
    let heard = Arc::default();
    let script = || -> Box<dyn Strategy> {
        Box::new(Script {
            seen: 0,
            heard: Arc::clone(&heard),
            orders: vec![
                (5, order("a", Side::Buy, 1, Some(10))),
                (5, order("b", Side::Buy, 1, Some(11))),
                (
                    6,
                    OrderIntent::Amend {
                        client_order_id: "a".into(),
                        instrument: inst(AAPL),
                        new_qty: Some(Qty::new(dec!(2))),
                        new_limit: Some(px(dec!(12))),
                    },
                ),
                (
                    8,
                    OrderIntent::Cancel {
                        client_order_id: "b".into(),
                        instrument: inst(AAPL),
                    },
                ),
                (9, order("c", Side::Buy, 1, None)),
                // More than is held: no short, as in a backtest.
                (10, order("d", Side::Sell, 5, None)),
            ],
        })
    };
    let db = Db::new("ids");
    let session = Session1::daily(&bars);
    session
        .run(&db, script(), after(&bars, 4), after(&bars, 6))
        .await;
    assert_eq!(
        *heard.lock().unwrap(),
        ["6:a accepted", "6:b accepted", "7:a accepted"]
    );
    heard.lock().unwrap().clear();
    session
        .run(&db, script(), after(&bars, 7), after(&bars, 11))
        .await;
    // The warm-up repeats the first orders and gets them all cancelled.
    let live: Vec<_> = heard
        .lock()
        .unwrap()
        .iter()
        .filter(|h| h.split(':').next().unwrap().parse::<usize>().unwrap() > 8)
        .cloned()
        .collect();
    assert_eq!(
        live,
        [
            "9:b cancelled",
            "10:c accepted",
            "10:c filled",
            "11:d rejected"
        ]
    );
    let open = db.open().open_orders().unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].qty, Qty::new(dec!(2)));
    assert!(open[0].client_order_id.ends_with("-a"));
}

#[tokio::test(start_paused = true)]
async fn a_holding_without_a_price_blocks_entries_but_no_exit() {
    let bars = us_days(12);
    let db = Db::new("unpriced");
    let mut account = db.open();
    account
        .deposit(Money::new(dec!(100000), Currency::USD))
        .unwrap();
    for (n, symbol) in [AAPL, "MSFT"].into_iter().enumerate() {
        let mut buy = order(&format!("cli-{n}"), Side::Buy, 2, None);
        if let OrderIntent::Submit { instrument, .. } = &mut buy {
            *instrument = inst(symbol);
        }
        let (px, costs) = (px(dec!(100)), CostModel::none());
        let marks = BTreeMap::from([(inst(AAPL), px)]);
        account
            .execute_order_with_marks(&buy, px, Currency::USD, &costs, &limits(), &marks)
            .unwrap();
    }
    drop(account);
    let script = Script {
        seen: 0,
        heard: Arc::default(),
        orders: vec![
            (6, order("in", Side::Buy, 1, None)),
            (6, order("out", Side::Sell, 1, None)),
        ],
    };
    let said = Session1::daily(&bars)
        .run(&db, Box::new(script), after(&bars, 4), after(&bars, 10))
        .await;
    let fills = db.fills();
    assert_eq!(fills.len(), 3, "{said:#?}");
    assert!(fills[2].client_order_id.ends_with("-out"));
    let line = said.iter().find(|s| s.contains("SELL 1")).unwrap();
    assert!(line.contains("BUY 1 at market, refused"), "{line}");
}

#[tokio::test(start_paused = true)]
async fn after_sleep_a_waiting_order_meets_the_missed_prices_first() {
    let day = at("2026-06-02T13:30:00Z");
    let mut bars = walk(AAPL, 3, (0..60).map(|m| day + m * MINUTE_NS), MINUTE_NS);
    for (minute, bar) in bars.iter_mut().enumerate() {
        // Only minute 30 touches 950 on its way down to 940.
        let price = px(if minute < 35 { dec!(1000) } else { dec!(940) });
        (bar.open, bar.high, bar.low, bar.close) = (price, price, price, price);
        if minute == 30 {
            bar.low = px(dec!(945));
        }
    }
    let mut session = Session1::daily(&bars);
    session.daily = walk(AAPL, 1, (-3..1).map(|d| day + d * DAY_NS), HOUR_NS);
    // Awake for five minutes from minute 10, then asleep until minute 45.
    session.sleep = Some((5 * MINUTE_NS + SECOND_NS, 30 * MINUTE_NS));
    let db = Db::new("sleep");
    let mut account = db.open();
    account
        .deposit(Money::new(dec!(100000), Currency::USD))
        .unwrap();
    account
        .submit_for_next_price(
            &order("cli-1", Side::Buy, 1, Some(950)),
            px(dec!(1000)),
            Currency::USD,
            &CostModel::none(),
            &limits(),
            &BTreeMap::new(),
            day + 5 * MINUTE_NS,
        )
        .unwrap();
    drop(account);
    let script = Script {
        seen: 0,
        heard: Arc::default(),
        orders: Vec::new(),
    };
    let from = day + 10 * MINUTE_NS;
    let said = session
        .run(&db, Box::new(script), from, from + 8 * MINUTE_NS)
        .await;
    let fills = db.fills();
    assert_eq!(fills.len(), 1, "{said:#?}");
    assert_eq!(fills[0].fill_price, px(dec!(950)));
    assert_eq!(fills[0].ts_ns, day + 30 * MINUTE_NS);
}

#[test]
fn sessions_follow_the_clocks_of_their_exchange() {
    let daily = |id: &str, open: &str, minutes: i64| {
        let mut bar = us_days(1).remove(0);
        bar.open_ts_ns = at(open);
        bar.close_ts_ns = bar.open_ts_ns + minutes * MINUTE_NS - 1;
        let daily = History {
            bars: vec![bar],
            ..History::default()
        };
        Session::from_daily(&inst(id), &daily).unwrap()
    };
    let (extra, open) = (ExtraDays::default(), BTreeSet::new());
    let (aapl, vod, bhp, btc) = (inst("AAPL"), inst("VOD.L"), inst("BHP.AX"), inst("BTC-USD"));
    let us = daily("AAPL", "2026-03-06T14:30:00Z", 390);
    assert!(us.contains_for(&aapl, at("2026-03-06T20:59:59Z"), &extra, &open));
    assert!(!us.contains_for(&aapl, at("2026-03-06T21:00:00Z"), &extra, &open));
    assert!(!us.contains_for(&aapl, at("2026-03-07T15:00:00Z"), &extra, &open));
    // Summer time began on the 8th.
    assert!(us.contains_for(&aapl, at("2026-03-09T13:30:00Z"), &extra, &open));
    assert!(!us.contains_for(&aapl, at("2026-03-09T20:00:00Z"), &extra, &open));
    let friday = Some((at("2026-03-06T14:30:00Z"), at("2026-03-06T21:00:00Z")));
    let sunday = at("2026-03-08T12:00:00Z");
    assert_eq!(
        us.newest_bar_for(&aapl, SegmentKind::Bars1d, sunday, &extra, &open),
        friday
    );
    let last_minute = Some((at("2026-03-06T20:59:00Z"), at("2026-03-06T21:00:00Z")));
    assert_eq!(
        us.newest_bar_for(&aapl, SegmentKind::Bars1m, sunday, &extra, &open),
        last_minute
    );

    let london = daily("VOD.L", "2026-03-27T08:00:00Z", 510);
    assert!(london.contains_for(&vod, at("2026-03-30T07:00:00Z"), &extra, &open));
    // Sydney opens on Monday while it is Sunday in UTC.
    let sydney = daily("BHP.AX", "2026-03-05T23:00:00Z", 360);
    assert!(sydney.contains_for(&bhp, at("2026-03-08T23:30:00Z"), &extra, &open));
    assert!(!sydney.contains_for(&bhp, at("2026-03-06T23:30:00Z"), &extra, &open));
    assert!(Session::ALWAYS.contains_for(&btc, at("2026-03-07T03:00:00Z"), &extra, &open));
}

/// Trades AAPL by what `other` does, on bars of `other` given later or, for a backtest, now.
fn follows(other: &str, bars: &[Bar]) -> Box<dyn Strategy> {
    let text = format!(
        "name = \"follow\"\nkind = \"rules\"\norder_qty = \"3\"\n\
         entry = [\"close of {other} > sma(2) of {other}\"]\n\
         exit = [\"close of {other} < sma(2) of {other}\"]\n"
    );
    let spec: stockwise_engine::TomlStrategySpec = toml::from_str(&text).unwrap();
    spec.with_references(bars.to_vec()).build().unwrap()
}

#[tokio::test(start_paused = true)]
async fn rules_that_look_at_another_symbol_trade_as_in_the_backtest() {
    let days = us_days(30);
    // Tokyo ends before New York opens. The index opens a little earlier and ends with the share.
    let tokyo = days
        .iter()
        .map(|b| b.open_ts_ns.div_euclid(DAY_NS) * DAY_NS);
    let tokyo = walk("7203.T", 5, tokyo, 6 * HOUR_NS);
    let index = days.iter().map(|b| b.open_ts_ns - HOUR_NS / 2);
    let index = walk("^GSPC", 6, index, 7 * HOUR_NS);
    // One day the index has a holiday, and on another its bar comes ten minutes after the share's.
    let mut holiday = index.clone();
    holiday.remove(12);
    let late = Some((index[15].open_ts_ns, 11 * MINUTE_NS));
    for (tag, other, bars, late) in [
        ("tokyo", "7203.T", tokyo, None),
        ("index", "^GSPC", index, late),
        ("holiday", "^GSPC", holiday, None),
    ] {
        let want = backtest_from(follows(other, &bars), &days, 5);
        assert!(want.len() > 5, "{tag}: {want:?}");
        let db = Db::new(tag);
        let session = Session1 {
            references: bars,
            late,
            ..Session1::daily(&days)
        };
        // Stopped once on the way.
        let (from, noon) = (after(&days, 4), days[17].open_ts_ns + HOUR_NS);
        let mut said = session.run(&db, follows(other, &[]), from, noon).await;
        let (from, to) = (noon + MINUTE_NS, after(&days, 29) + 2 * HOUR_NS);
        said.extend(session.run(&db, follows(other, &[]), from, to).await);
        assert_eq!(trades(&db.fills(), &days), want, "{tag}: {said:#?}");
        let missing = said.iter().filter(|s| s.contains("no bar of")).count();
        assert_eq!(missing, usize::from(tag == "holiday"), "{tag}: {said:#?}");
        // Orders are only for the share.
        assert!(db.fills().iter().all(|f| f.instrument == inst(AAPL)));
    }
}

/// Two US shares that trade on the same days.
fn two_shares() -> Vec<Bar> {
    let mut bars = us_days(25);
    let opens: Vec<_> = bars.iter().map(|b| b.open_ts_ns).collect();
    bars.extend(walk("MSFT", 21, opens.into_iter(), 13 * HOUR_NS / 2));
    bars
}

fn basket() -> Box<dyn Strategy> {
    let text = "name = \"basket\"\nkind = \"rebalance\"\nevery = \"quarter\"\n\
                [weights]\nAAPL = \"15%\"\nMSFT = \"15%\"\n";
    let spec: stockwise_engine::TomlStrategySpec = toml::from_str(text).unwrap();
    spec.with_symbols(&[inst(AAPL), inst("MSFT")])
        .build()
        .unwrap()
}

/// Bars that open and close at `prices`, one for each of `days`, and end `sooner_ns` before those.
fn priced(symbol: &str, days: &[Bar], prices: &[(i64, i64)], sooner_ns: i64) -> Vec<Bar> {
    let bars = days.iter().zip(prices).map(|(day, (open, close))| {
        let [open, close] = [open, close].map(|p| px((*p).into()));
        Bar {
            instrument: inst(symbol),
            open_ts_ns: day.open_ts_ns,
            close_ts_ns: day.close_ts_ns - sooner_ns,
            open,
            high: open.max(close),
            low: open.min(close),
            close,
            volume: dec!(1_000_000_000),
        }
    });
    bars.collect()
}

/// Buys after a day that closes above its open.
fn buy_after_a_rise(size: &str) -> Box<dyn Strategy> {
    let text =
        "name = \"rise\"\nkind = \"rules\"\nentry = [\"close > open\"]\nexit = [\"close < 1\"]\n";
    let spec: stockwise_engine::TomlStrategySpec = toml::from_str(text).unwrap();
    let spec = spec.with_size(size).unwrap();
    spec.with_symbols(&[inst(AAPL), inst("MSFT")])
        .build()
        .unwrap()
}

/// The backtest with `cash`, and `run` with the same from day 4 on.
async fn both_ways(
    tag: &str,
    strategy: impl Fn() -> Box<dyn Strategy>,
    days: &[Bar],
    bars: &[Bar],
    cash: Decimal,
) -> [Vec<Trade>; 2] {
    both_ways_with(tag, strategy, days, Session1::daily(bars), cash).await
}

async fn both_ways_with(
    tag: &str,
    strategy: impl Fn() -> Box<dyn Strategy>,
    days: &[Bar],
    session: Session1,
    cash: Decimal,
) -> [Vec<Trade>; 2] {
    let bars = &session.bars;
    let cash = Money::new(cash, Currency::USD);
    let cfg = ReplayConfig {
        initial_cash: cash,
        cost_model: CostModel::for_instrument(&inst(AAPL)),
        risk_limits: limits(),
        allow_short: false,
        fill_timing: FillTiming::NextOpen,
        fill_model: stockwise_engine::FillModel::default(),
        dividends: Default::default(),
    };
    let events: Vec<_> = bars.iter().cloned().map(MarketEvent::Bar).collect();
    let tested = run_replay(strategy().as_mut(), &events, &cfg).unwrap();
    let db = Db::new(tag);
    db.open().ensure_currency_cash(cash).unwrap();
    let to = days.last().unwrap().close_ts_ns;
    session.run(&db, strategy(), after(days, 4), to).await;
    [trades(&tested.fills, bars), trades(&db.fills(), bars)]
}

/// AAPL and MSFT at 100 until they open at 150 and 151 on day 6 and stay there, each with a quote that
/// may come late.
fn short_of_cash(slow: Option<(&str, i64)>) -> (Vec<Bar>, Session1) {
    let days = us_days(10);
    let prices = |then| -> Vec<_> {
        (0..10)
            .map(|n| if n < 6 { (100, 100) } else { (then, then) })
            .collect()
    };
    let mut bars = priced(AAPL, &days, &prices(150), 0);
    bars.extend(priced("MSFT", &days, &prices(151), 0));
    let mut session = Session1::daily(&bars);
    session.slow = slow.map(|(symbol, by)| (inst(symbol), by));
    (days, session)
}

/// [`scripted`] for a test with the bars of one symbol only.
fn scripted_on_one(orders: &[(usize, &str, Side, i64)]) -> Box<dyn Strategy> {
    scripted_for(orders, 1)
}

/// Sends `orders`, given as the day, symbol, side and quantity, on each day's bar of the symbol.
fn scripted(orders: &[(usize, &str, Side, i64)]) -> Box<dyn Strategy> {
    scripted_for(orders, 2)
}

fn scripted_for(orders: &[(usize, &str, Side, i64)], symbols: usize) -> Box<dyn Strategy> {
    let orders = orders
        .iter()
        .enumerate()
        .map(|(n, (day, symbol, side, qty))| {
            let mut intent = order(&format!("o{n}"), *side, *qty, None);
            if let OrderIntent::Submit { instrument, .. } = &mut intent {
                *instrument = inst(symbol);
            }
            (day * symbols + usize::from(*symbol != AAPL), intent)
        });
    Box::new(Script {
        orders: orders.collect(),
        seen: 0,
        heard: Arc::default(),
    })
}

#[tokio::test(start_paused = true)]
async fn too_little_cash_goes_to_the_same_orders_as_in_the_backtest() {
    // 140 of each are affordable at 100, but not at the 150 they open at.
    let script = [(5, AAPL, Side::Buy, 140), (5, "MSFT", Side::Buy, 140)];
    for slow in [None, Some((AAPL, 45)), Some(("MSFT", 45))] {
        let (days, session) = short_of_cash(slow.map(|(s, by)| (s, by * SECOND_NS)));
        let tag = format!("cash-{}", slow.map_or("none", |s| s.0));
        let [tested, ran] =
            both_ways_with(&tag, || scripted(&script), &days, session, dec!(30000)).await;
        let bought: Vec<_> = tested.iter().map(|t| t.2.as_decimal()).collect();
        assert_eq!(bought[0], dec!(140));
        assert!(bought[1] > dec!(0) && bought[1] < dec!(60), "{bought:?}");
        assert_eq!(ran, tested, "{slow:?}");
    }
}

/// 1,000 shares trade each day, so an order gets 100 of them.
#[tokio::test(start_paused = true)]
async fn a_large_order_gets_the_part_of_the_volume_that_a_backtest_gives_it() {
    let days = us_days(14);
    let bars = two_shares();
    let bars: Vec<_> = bars
        .into_iter()
        .filter(|b| b.open_ts_ns <= days[13].open_ts_ns)
        .collect();
    let script = [
        (5, AAPL, Side::Buy, 9),
        (6, "MSFT", Side::Buy, 10),
        (7, AAPL, Side::Sell, 9),
        (8, AAPL, Side::Buy, 15),
        (10, AAPL, Side::Sell, 10),
    ];
    // A tenth of 100 shares a day.
    let bars: Vec<_> = bars
        .into_iter()
        .map(|b| Bar {
            volume: dec!(100),
            ..b
        })
        .collect();
    let [tested, ran] = both_ways("large", || scripted(&script), &days, &bars, dec!(90000)).await;
    let cut = tested.iter().filter(|t| t.2.as_decimal() == dec!(10));
    assert!(cut.count() >= 2, "{tested:?}");
    assert_eq!(ran, tested);

    let days_of = |trades: &[Trade], side| trades.iter().filter(|t| t.1 == side).count();
    let script = [
        (5, AAPL, Side::Buy, 10),
        (6, AAPL, Side::Buy, 10),
        (7, AAPL, Side::Buy, 10),
        (8, AAPL, Side::Sell, 25),
    ];
    let [tested, ran] = both_ways("rest", || scripted(&script), &days, &bars, dec!(90000)).await;
    assert_eq!(days_of(&tested, Side::Sell), 3, "{tested:?}");
    assert_eq!(ran, tested);
}

/// 60% of the volume of a day trades in its first minute.
#[tokio::test(start_paused = true)]
async fn an_order_is_booked_once_enough_was_traded_for_it() {
    let mut days = us_days(8);
    for day in &mut days {
        day.volume = dec!(200);
    }
    let script = |qty| [(5, AAPL, Side::Buy, qty)];
    for (tag, qty, minutes, booked) in [
        ("soon", 12, 1, 0),
        ("soon", 12, 3, 1),
        ("more", 15, 3, 0),
        ("more", 15, 6, 1),
        ("day", 18, 300, 0),
        ("day", 18, 13 * 30 + 10, 1),
    ] {
        let db = Db::new(&format!("booked-{tag}-{minutes}"));
        let to = days[6].open_ts_ns + minutes * MINUTE_NS;
        let session = Session1::daily(&days);
        let said = session
            .run(&db, scripted_on_one(&script(qty)), after(&days, 4), to)
            .await;
        let fills = db.fills();
        assert_eq!(fills.len(), booked, "{tag} {minutes}: {said:#?}");
        let waits = db.open().open_orders().unwrap();
        assert_eq!(waits.len(), 1 - booked);
        let price = |order: &stockwise_engine::OpenOrder| order.by_volume.unwrap().priced;
        for order in &waits {
            assert_eq!(price(order).unwrap().0, days[6].open);
        }
        for fill in &fills {
            let want = paid(Side::Buy, qty, days[6].open, &days[..6]);
            assert_eq!(Some(fill.fill_price), want);
            assert!(fill.ts_ns < days[6].open_ts_ns + MINUTE_NS, "{fill:?}");
        }
    }
}

/// The volume of a long list is asked for in parts, and every order is still booked soon.
#[tokio::test(start_paused = true)]
async fn the_orders_of_many_shares_are_booked_within_minutes() {
    let days = us_days(8);
    let names = [
        AAPL, "MSFT", "NVDA", "JPM", "KO", "PG", "WMT", "XOM", "CVX", "HD", "JNJ", "MRK",
    ];
    let mut bars = Vec::new();
    for (name, seed) in names.iter().zip(3..) {
        bars.extend(walk(
            name,
            seed,
            days.iter().map(|b| b.open_ts_ns),
            13 * HOUR_NS / 2,
        ));
    }
    bars.sort_by_key(|b| b.open_ts_ns);
    let text = "name = \"all\"\nkind = \"rules\"\norder_qty = \"1\"\nentry = [\"close > 1\"]\n\
                exit = [\"close < 1\"]\n";
    let spec: stockwise_engine::TomlStrategySpec = toml::from_str(text).unwrap();
    let db = Db::new("many");
    let to = days[6].open_ts_ns + 4 * MINUTE_NS;
    let session = Session1::daily(&bars);
    let said = session
        .run(&db, spec.build().unwrap(), after(&days, 4), to)
        .await;
    let fills = db.fills();
    assert_eq!(fills.len(), names.len(), "{said:#?}");
    for fill in fills {
        let day = bars
            .iter()
            .find(|b| b.instrument == fill.instrument && b.open_ts_ns == days[6].open_ts_ns);
        // The first quote of the day, whenever the volume was there.
        let slipped = fill.fill_price.as_decimal() / day.unwrap().open.as_decimal();
        assert!(slipped > dec!(1) && slipped < dec!(1.002), "{fill:?}");
        assert!(fill.ts_ns < days[6].open_ts_ns + MINUTE_NS, "{fill:?}");
    }
}

/// A run that has ended left a large sale of a share that this one does not trade.
#[tokio::test(start_paused = true)]
async fn an_order_left_by_another_run_is_settled_too() {
    let days = us_days(10);
    let opens = days.iter().map(|b| b.open_ts_ns);
    // 300 a day, so 30 of the 50.
    let mut other = walk("MSFT", 21, opens, 13 * HOUR_NS / 2);
    for day in &mut other {
        day.volume = dec!(300);
    }
    let db = Db::new("left-over");
    let mut account = db.open();
    let usd = Currency::USD;
    account
        .ensure_currency_cash(Money::new(dec!(100000), usd))
        .unwrap();
    for (n, side) in [(4, Side::Buy), (5, Side::Sell)] {
        let mut intent = order(&format!("run-1-gone-{n}"), side, 50, None);
        if let OrderIntent::Submit {
            instrument, tif, ..
        } = &mut intent
        {
            (*instrument, *tif) = (inst("MSFT"), TimeInForce::Ioc);
        }
        let size = OrderSize::from_bars(&other[..n]).unwrap();
        let costs = CostModel {
            size: (side == Side::Sell).then(|| size.limited(LimitedBy::Day)),
            ..CostModel::us_zero()
        };
        let limits = RiskLimits {
            max_order_notional: dec!(100000),
            max_position_weight_pct: dec!(100),
            ..limits()
        };
        let (marks, at_ns) = (BTreeMap::new(), other[n].close_ts_ns + 1);
        account
            .submit_for_next_price(&intent, other[n].close, usd, &costs, &limits, &marks, at_ns)
            .unwrap();
        if side == Side::Buy {
            let bought = MarketEvent::Bar(other[n + 1].clone());
            let now_ns = other[n + 1].close_ts_ns;
            account.on_market(&bought, &limits, &marks, now_ns).unwrap();
        }
    }
    drop(account);
    let mut session = Session1::daily(&days);
    session.only_held = other.clone();
    let none: [(usize, &str, Side, i64); 0] = [];
    let said = session
        .run(
            &db,
            scripted_on_one(&none),
            after(&days, 5),
            after(&days, 8),
        )
        .await;
    let sold = db.fills().into_iter().filter(|f| f.side == Side::Sell);
    let sold: Vec<_> = sold.map(|f| (f.ts_ns, f.fill_qty.as_decimal())).collect();
    let [first, second] = &sold[..] else {
        panic!("{sold:?} {said:#?}");
    };
    assert_eq!((first.1, second.1), (dec!(30), dec!(20)));
    assert!(first.0 >= other[6].open_ts_ns && first.0 < other[6].close_ts_ns);
    assert!(second.0 >= other[7].open_ts_ns && second.0 < other[7].close_ts_ns);
}

/// Without a volume nothing is guessed: the order fills whole at once, and the user hears why.
#[tokio::test(start_paused = true)]
async fn an_order_without_a_known_volume_fills_whole_and_says_so_once() {
    let mut days = us_days(10);
    for day in &mut days {
        day.volume = Decimal::ZERO;
    }
    let script = [(5, AAPL, Side::Buy, 15), (7, AAPL, Side::Sell, 15)];
    let db = Db::new("no-volume");
    let session = Session1::daily(&days);
    let to = days[8].open_ts_ns + MINUTE_NS;
    let said = session
        .run(&db, scripted_on_one(&script), after(&days, 4), to)
        .await;
    let fills = db.fills();
    assert_eq!(fills.len(), 2, "{said:#?}");
    let costs = CostModel::for_instrument(&inst(AAPL));
    let want = costs.try_fill_price(Side::Buy, days[6].open);
    assert_eq!(Some(fills[0].fill_price), want);
    let told = said.iter().filter(|s| s.contains("is not checked"));
    assert_eq!(told.count(), 1, "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn the_money_of_a_sale_does_not_pay_for_a_buy_of_the_same_day() {
    let script = [
        (5, AAPL, Side::Buy, 100),
        (7, AAPL, Side::Sell, 100),
        (7, "MSFT", Side::Buy, 80),
    ];
    // MSFT comes long after AAPL was sold: together with it, soon, and when nothing waits for it.
    for slow in [None, Some(40), Some(600)] {
        let (days, session) = short_of_cash(slow.map(|by| ("MSFT", by * SECOND_NS)));
        let tag = format!("sale-{slow:?}");
        let [tested, ran] =
            both_ways_with(&tag, || scripted(&script), &days, session, dec!(25000)).await;
        let last = tested.last().unwrap();
        assert!(
            last.1 == Side::Buy && last.2.as_decimal() < dec!(70),
            "{tested:?}"
        );
        let key = |t: &Trade| format!("{t:?}");
        let [mut tested, mut ran] = [tested, ran];
        tested.sort_by_key(key);
        ran.sort_by_key(key);
        assert_eq!(ran, tested, "{slow:?}");
    }
}

/// While one share does not trade, the others do not wait for it all day.
#[tokio::test(start_paused = true)]
async fn a_share_without_a_price_holds_the_others_up_for_a_moment_only() {
    let script = [(5, AAPL, Side::Buy, 10), (5, "MSFT", Side::Buy, 10)];
    let (days, session) = short_of_cash(Some((AAPL, 3 * HOUR_NS)));
    let db = Db::new("no-price");
    let to = days[6].open_ts_ns + 5 * MINUTE_NS;
    session
        .run(&db, scripted(&script), after(&days, 4), to)
        .await;
    let fills = db.fills();
    assert_eq!(fills.len(), 1, "{fills:?}");
    assert_eq!(fills[0].instrument, inst("MSFT"));
}

#[tokio::test(start_paused = true)]
async fn a_share_of_the_account_is_the_same_when_bars_end_hours_apart() {
    let days = us_days(10);
    let mut long = vec![(100, 100); 10];
    let mut short = long.clone();
    // The first buy fills on day 6, and the other share gives its signal at that day's earlier end.
    (long[5], short[6]) = ((99, 100), (99, 100));
    let mut bars = priced(AAPL, &days, &long, 0);
    bars.extend(priced("MSFT", &days, &short, 3 * HOUR_NS));
    let strategy = || buy_after_a_rise("45%");
    let [tested, ran] = both_ways("sized", strategy, &days, &bars, dec!(30000)).await;
    let bought: Vec<_> = tested.iter().map(|t| t.2.as_decimal()).collect();
    assert_eq!(bought, [dec!(135), dec!(134)]);
    assert_eq!(ran, tested);
}

/// Two runs of one strategy number their orders alike.
#[test]
fn the_fill_of_another_run_does_not_free_the_cash_of_a_waiting_buy() {
    let db = Db::new("two-runs");
    db.open()
        .deposit(Money::new(dec!(30000), Currency::USD))
        .unwrap();
    let [mut own, mut other] = ["run-1", "run-2"].map(|prefix| {
        let limits = RiskLimits {
            max_position_weight_pct: dec!(100),
            ..limits()
        };
        let mut broker = RunBroker::new(
            db.open(),
            fixed(limits),
            Currency::USD,
            prefix.into(),
            no_pauses(),
            false,
        );
        broker.trading = true;
        broker
    });
    own.after_session = true;
    let mut strategy = buy_after_a_rise("45%");
    strategy.set_order_prefix("run-1");
    let days = us_days(2);
    let mut decide = |symbol: &str, sooner_ns: i64| {
        let bar = priced(symbol, &days, &[(99, 100)], sooner_ns).remove(0);
        let clock = TestClock::at(bar.close_ts_ns, None);
        let event = MarketEvent::Bar(bar);
        step(strategy.as_mut(), &mut own, &event, &clock, &mut 0).unwrap();
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let _inside = runtime.enter();

    decide(AAPL, 3 * HOUR_NS);
    let waiting = db.open().open_orders().unwrap();
    let [first] = &waiting[..] else {
        panic!("{waiting:?}");
    };
    assert_eq!(first.qty.as_decimal(), dec!(135));
    let id = waiting::strategy_order_id(&first.client_order_id).unwrap();

    // The other run buys 50 shares of the same company two hours before the own buy can fill.
    let mut quote = Tick {
        instrument: inst(AAPL),
        ts_ns: days[0].close_ts_ns - 2 * HOUR_NS,
        last: px(dec!(100)),
        size: Qty::new(dec!(1000)),
        bid: None,
        ask: None,
        session: SessionState::Regular,
    };
    other
        .price(&MarketEvent::Tick(quote.clone()), quote.ts_ns)
        .unwrap();
    Broker::submit(&mut other, &order(id, Side::Buy, 50, None), quote.ts_ns).unwrap();
    quote.ts_ns += MINUTE_NS;
    other
        .price(&MarketEvent::Tick(quote.clone()), quote.ts_ns)
        .unwrap();
    let fills = db.fills();
    assert_eq!(fills.len(), 1, "{fills:?}");
    assert_eq!(fills[0].client_order_id, format!("run-2-{id}"));

    // 95% of the 25,000 in cash less the 13,500 for the own buy.
    decide("MSFT", 0);
    let waiting = db.open().open_orders().unwrap();
    let second = waiting.iter().find(|o| o.instrument == inst("MSFT"));
    assert_eq!(second.unwrap().qty.as_decimal(), dec!(109));
}

#[tokio::test(start_paused = true)]
async fn a_trailing_stop_starts_at_the_close_when_bars_end_hours_apart() {
    let days = us_days(12);
    let mut long = vec![(100, 100); 12];
    // Bought at 100 on day 6, which closes at 94: the stop is 89.30, not 95.
    (long[5], long[6], long[7]) = ((99, 100), (100, 94), (94, 93));
    long[8] = (93, 89);
    for day in &mut long[9..] {
        *day = (89, 89);
    }
    let mut bars = priced(AAPL, &days, &long, 0);
    bars.extend(priced("MSFT", &days, &[(100, 100); 12], 3 * HOUR_NS));
    let strategy = || -> Box<dyn Strategy> {
        Box::new(TrailingStopStrategy::new(
            buy_after_a_rise("3"),
            Some(dec!(5)),
            None,
        ))
    };
    let [tested, ran] = both_ways("trail-apart", strategy, &days, &bars, dec!(30000)).await;
    let when: Vec<_> = tested.iter().map(|t| (t.0, t.1)).collect();
    let want = [
        (days[6].open_ts_ns, Side::Buy),
        (days[9].open_ts_ns, Side::Sell),
    ];
    assert_eq!(when, want);
    assert_eq!(ran, tested);
}

#[tokio::test(start_paused = true)]
async fn a_basket_is_bought_at_the_start_and_kept_over_a_restart() {
    let (days, bars) = (us_days(25), two_shares());
    let db = Db::new("basket");
    let mut session = Session1::daily(&bars);
    session.basket = true;
    // In the middle of a quarter.
    let said = session
        .run(&db, basket(), after(&days, 9), after(&days, 12))
        .await;
    let fills = db.fills();
    assert_eq!(fills.len(), 2, "{said:#?}");
    assert!(fills.iter().all(|f| f.side == Side::Buy));
    assert!(fills.iter().all(|f| f.ts_ns >= days[11].open_ts_ns));
    assert!(
        said[0].contains("brought to its target weights") && said[0].contains("every restart"),
        "{said:#?}"
    );
    assert!(!said.iter().any(|s| s.contains("nothing was decided")));

    // It rebalances again, and what it holds is still close to the targets.
    let said = session
        .run(&db, basket(), after(&days, 12), after(&days, 15))
        .await;
    let traded: Decimal = db.fills()[2..]
        .iter()
        .map(|f| f.fill_qty.as_decimal())
        .sum();
    assert!(traded <= dec!(3), "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn a_basket_that_missed_its_day_is_bought_on_the_newest_one() {
    let (days, bars) = (us_days(25), two_shares());
    let db = Db::new("basket-outage");
    let mut session = Session1::daily(&bars);
    session.basket = true;
    // The first two closes arrive together. Only the second may be traded on.
    session.down = Some((
        days[10].close_ts_ns - HOUR_NS,
        days[11].close_ts_ns + HOUR_NS,
    ));
    let said = session
        .run(&db, basket(), after(&days, 9), after(&days, 12))
        .await;
    let fills = db.fills();
    assert_eq!(fills.len(), 2, "{said:#?}");
    assert!(fills.iter().all(|f| f.ts_ns >= days[12].open_ts_ns));
}

#[tokio::test(start_paused = true)]
async fn a_basket_started_between_two_ends_of_one_day_buys_the_next_morning() {
    let days = us_days(25);
    for short in [AAPL, "MSFT"] {
        let db = Db::new(&format!("basket-between-{short}"));
        let mut session = Session1::daily(&two_shares());
        session.basket = true;
        // The venue gives one share's bars the end of a half day.
        for bar in &mut session.daily {
            if bar.instrument == inst(short) {
                bar.close_ts_ns -= 3 * HOUR_NS;
            }
        }
        // Started between the two ends, while the venue is down: both closes come together.
        let from = days[10].close_ts_ns - HOUR_NS;
        session.down = Some((from, days[10].close_ts_ns + HOUR_NS));
        let said = session.run(&db, basket(), from, after(&days, 12)).await;
        let fills = db.fills();
        assert!(fills.len() >= 2, "{short}: {said:#?}");
        let first = (days[11].open_ts_ns..=days[11].close_ts_ns).contains(&fills[0].ts_ns);
        assert!(first, "{short}: {said:#?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_strategy_warning_is_shown_once() {
    let bars = us_days(25);
    let db = Db::new("warning");
    let spec =
        stockwise_engine::resolve_strategy_spec("sma-cross", Qty::new(DEFAULT_ORDER_QTY)).unwrap();
    let mut spec = spec.with_size("0.5%").unwrap();
    (spec.fast, spec.slow) = (Some(2), Some(5));
    let said = Session1::daily(&bars)
        .run(
            &db,
            spec.build().unwrap(),
            after(&bars, 4),
            after(&bars, 24),
        )
        .await;
    let warned = said.iter().filter(|s| s.contains("gave no order"));
    assert_eq!(warned.count(), 1, "{said:#?}");
    assert!(db.fills().is_empty());
}

/// `CSPX.L`, quoted in `code`.
fn fund(code: &str) -> InstrumentId {
    inst("CSPX.L").with_unit(stockwise_types::QuoteUnit::from_feed(code).unwrap())
}

#[tokio::test(start_paused = true)]
async fn a_basket_does_not_trade_on_a_close_in_another_unit() {
    let days = us_days(20);
    let mut calm = vec![(100, 100); 20];
    let mut bars = priced("MSFT", &days, &calm, 0);
    // From day 14 on the feed gives another currency, at a tenth of the number.
    calm[14..].fill((10, 10));
    for (n, mut bar) in priced("CSPX.L", &days, &calm, 0).into_iter().enumerate() {
        bar.instrument = fund(if n < 14 { "USD" } else { "EUR" });
        bars.push(bar);
    }
    let text = "name = \"basket\"\nkind = \"rebalance\"\ndrift = \"1%\"\n\
                max_drawdown_pct = \"5\"\n\
                [weights]\n\"CSPX.L\" = \"15%\"\nMSFT = \"15%\"\n";
    let spec: stockwise_engine::TomlStrategySpec = toml::from_str(text).unwrap();
    let strategy = spec.with_symbols(&[inst("CSPX.L"), inst("MSFT")]);
    let db = Db::new("basket-changed");
    let mut session = Session1::daily(&bars);
    session.basket = true;
    let said = session
        .run(
            &db,
            strategy.build().unwrap(),
            after(&days, 9),
            after(&days, 18),
        )
        .await;
    let fills = db.fills();
    assert_eq!(fills.len(), 2, "MSFT has not moved: {said:#?}");
    assert!(fills.iter().all(|f| f.side == Side::Buy));
    let told = said.iter().filter(|s| s.contains("now quotes it in EUR"));
    assert_eq!(told.count(), 1, "{said:#?}");
    // The number would be a loss of 13% of the account, which is over the limit.
    assert_eq!(db.pauses().of("basket").unwrap(), [], "{said:#?}");
    let unchecked = said
        .iter()
        .filter(|s| s.contains("holds CSPX.L and there is no price"));
    assert_eq!(unchecked.count(), 1, "{said:#?}");
}

#[test]
fn a_price_in_another_unit_values_nothing_and_its_order_leaves_no_cash_behind() {
    let db = Db::new("unusable");
    let mut account = db.open();
    let dollars = Money::new(dec!(100000), Currency::USD);
    account.ensure_currency_cash(dollars).unwrap();
    let mut broker = RunBroker::new(
        account,
        fixed(limits()),
        Currency::USD,
        "run-1".into(),
        no_pauses(),
        false,
    );
    broker.trading = true;
    let mut now_ns = WallClock::new().now_ns();
    let mut show = |broker: &mut RunBroker, code, price| {
        now_ns += SECOND_NS;
        let tick = Tick {
            instrument: fund(code),
            ts_ns: now_ns,
            last: px(price),
            size: Qty::new(dec!(1)),
            bid: None,
            ask: None,
            session: SessionState::Regular,
        };
        broker.price(&MarketEvent::Tick(tick), now_ns).unwrap();
        now_ns
    };
    let send = |broker: &mut RunBroker, code, id: &str, side, at| {
        let mut intent = order(id, side, 10, None);
        if let OrderIntent::Submit { instrument, .. } = &mut intent {
            *instrument = fund(code);
        }
        let answer = Broker::submit(broker, &intent, at).unwrap();
        format!("{answer:?}")
    };
    let at = show(&mut broker, "USD", dec!(100));
    send(&mut broker, "USD", "in", Side::Buy, at);
    let at = show(&mut broker, "USD", dec!(100));
    assert_eq!(db.fills().len(), 1);

    show(&mut broker, "EUR", dec!(10));
    let equity = |broker: &RunBroker| {
        let prices = Broker::last_prices(broker);
        broker.paper.ledger().equity(Currency::USD, prices)
    };
    assert!(equity(&broker).is_err(), "{:?}", equity(&broker));
    let refused = send(&mut broker, "EUR", "no", Side::Sell, at);
    assert!(refused.contains("now quotes it in EUR"), "{refused}");

    let at = show(&mut broker, "USD", dec!(100));
    send(&mut broker, "USD", "out", Side::Sell, at);
    show(&mut broker, "USD", dec!(100));
    assert!(broker.paper.positions().unwrap().is_empty());
    let at = show(&mut broker, "EUR", dec!(90));
    let refused = send(&mut broker, "EUR", "again", Side::Buy, at);
    assert!(refused.contains("now quotes it in EUR"), "{refused}");
    let cash = db.open().cash_balances().unwrap();
    assert_eq!(cash.len(), 1, "{cash:?}");
}

/// Go on after a split as the command does: with the bars as they are now, and those not decided on yet
/// still to come. `from_ns` is when the session before began. Returns when that one ended.
fn go_on(session: &mut Session1, said: &[String], from_ns: i64) -> i64 {
    let ended = said.last().and_then(|s| s.strip_prefix("split "));
    let ended_ns: i64 = ended
        .unwrap_or_else(|| panic!("{said:#?}"))
        .parse()
        .unwrap();
    session.loading_ns = ended_ns - from_ns;
    session.decided = std::mem::take(&mut session.ended.lock().unwrap());
    (session.current, session.stale) = (true, false);
    ended_ns
}

/// Two shares are traded and there are no quotes. The bars of a day come together, and the look for a split
/// of the second share fails at first, so the first one is decided on before `run` starts again.
#[tokio::test(start_paused = true)]
async fn a_bar_held_back_for_a_split_is_decided_after_the_restart() {
    let days = us_days(25);
    let opens = days.iter().map(|b| b.open_ts_ns);
    let other = walk("MSFT", 6, opens, 13 * HOUR_NS / 2);
    let both: Vec<Bar> = days.iter().chain(&other).cloned().collect();
    let trades_of = |fills: &[Fill], bars: &[Bar]| {
        let own = fills.iter().filter(|f| f.instrument == bars[0].instrument);
        let own: Vec<_> = own.cloned().collect();
        let when = trades(&own, bars).into_iter().map(|t| (t.0, t.1));
        when.collect::<Vec<_>>()
    };
    let want =
        |bars: &[Bar]| -> Vec<_> { backtest(sma(), bars).iter().map(|t| (t.0, t.1)).collect() };
    // MSFT is decided on the day of the split and trades the morning after.
    let day = (8..23)
        .find(|n| want(&other).iter().any(|t| t.0 == days[n + 1].open_ts_ns))
        .unwrap();
    let mut session = Session1::daily(&both);
    session.no_quotes = true;
    session.split = Some(Split {
        instrument: inst("MSFT"),
        ex_ns: days[day].open_ts_ns,
        ratio: SplitRatio::try_new(dec!(5), dec!(1)),
    });
    session.refuses = Some(Refusal {
        id: inst("MSFT"),
        after_ns: days[day].close_ts_ns,
        times: vec![1, 3],
        asked: Arc::default(),
    });
    let db = Db::new("staggered");
    let (from, to) = (after(&days, 4), after(&days, 24));
    let mut said = session.run(&db, sma(), from, to).await;
    let ended_ns = go_on(&mut session, &said, from);
    // The first share decided on that day, and the second did not.
    let on_that_day = bar_time(SegmentKind::Bars1d, days[day].open_ts_ns);
    let decided = said.iter().filter(|s| s.starts_with(&on_that_day)).count();
    assert_eq!(decided, 1, "{said:#?}");
    said.extend(session.run(&db, sma(), ended_ns, to).await);
    for bars in [&days, &other] {
        assert_eq!(trades_of(&db.fills(), bars), want(bars), "{said:#?}");
    }
}

/// AAPL is traded by what NVDA does, and NVDA is split 10 for 1. To the rules that would be a fall of 90%.
async fn trades_through_a_split_of_a_share_looked_at(tag: &str, refused: bool) {
    let days = us_days(25);
    let opens = days.iter().map(|b| b.open_ts_ns);
    let other = walk("NVDA", 6, opens, 13 * HOUR_NS / 2);
    let want = backtest_from(follows("NVDA", &other), &days, 5);
    // The rules decide on the day of the split, at whose end `run` hears of it, and trade the morning after.
    let day = (12..20)
        .find(|n| want.iter().any(|t| t.0 == days[n + 1].open_ts_ns))
        .unwrap();
    let mut session = Session1 {
        references: other,
        ..Session1::daily(&days)
    };
    session.split = Some(Split {
        instrument: inst("NVDA"),
        ex_ns: days[day].open_ts_ns,
        ratio: SplitRatio::try_new(dec!(10), dec!(1)),
    });
    // The bar comes, and the look for splits right after it gets no answer.
    session.refuses = refused.then(|| Refusal {
        id: inst("NVDA"),
        after_ns: days[day].close_ts_ns,
        times: vec![1, 3],
        asked: Arc::default(),
    });
    let db = Db::new(tag);
    let (from, to) = (after(&days, 4), after(&days, 24));
    let said = session.run(&db, follows("NVDA", &[]), from, to).await;
    let ended_ns = go_on(&mut session, &said, from);
    let late_ns = ended_ns - days[day].close_ts_ns;
    assert!(
        (0..10 * MINUTE_NS).contains(&late_ns),
        "{late_ns} {said:#?}"
    );

    let said = session.run(&db, follows("NVDA", &[]), ended_ns, to).await;
    assert_eq!(trades(&db.fills(), &days), want, "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn a_split_of_a_share_the_rules_look_at_costs_no_decision() {
    trades_through_a_split_of_a_share_looked_at("looked-at", false).await;
}

#[tokio::test(start_paused = true)]
async fn a_bar_waits_while_splits_cannot_be_asked_for() {
    trades_through_a_split_of_a_share_looked_at("looked-at-refused", true).await;
}

/// The strategy holds shares when `old` of them become `new`. Its averages would take the new price for a
/// crash or a jump, and the holding would count at the wrong value.
async fn trades_through_a_split(tag: &str, (new, old): (i64, i64)) {
    let (asleep, early) = (tag == "asleep", tag == "early");
    let bars = us_days(20);
    let want = backtest(sma(), &bars);
    // The day after a buy, so that the holding is corrected before it is sold.
    let bought = want.iter().find(|t| t.1 == Side::Buy).unwrap().0;
    let day = bars.iter().position(|b| b.open_ts_ns == bought).unwrap() + 1;
    assert!(
        want.iter()
            .any(|t| t.1 == Side::Sell && t.0 > bars[day].open_ts_ns)
    );
    let (from, ex_ns) = (after(&bars, 4), bars[day].open_ts_ns);
    let ratio = SplitRatio::try_new(new.into(), old.into()).unwrap();
    let mut session = Session1::daily(&bars);
    session.split = Some(Split {
        instrument: inst(AAPL),
        ex_ns,
        ratio: Some(ratio),
    });
    session.early = early.then_some(ex_ns);
    // Asleep over the open, the account is corrected with the prices missed.
    session.sleep = asleep.then_some((ex_ns - HOUR_NS - from, 2 * HOUR_NS));
    let db = Db::new(&format!("split-{tag}"));
    let said = session.run(&db, sma(), from, after(&bars, 19)).await;
    let ended_ns = go_on(&mut session, &said, from);
    assert!(ended_ns - ex_ns < 2 * HOUR_NS, "{said:#?}");
    assert!(asleep || ended_ns - ex_ns < 2 * MINUTE_NS, "{said:#?}");
    let told = |said: &[String]| {
        said.iter()
            .filter(|s| s.contains(&ratio.to_string()))
            .count()
    };
    assert_eq!(told(&said), 1, "{said:#?}");
    let held = db.open().positions().unwrap()[0].net_qty();
    assert_eq!(Some(held), ratio.qty(dec!(3)));

    // The command starts the strategy again on the new prices.
    session.sleep = None;
    let said = session.run(&db, sma(), ended_ns, after(&bars, 19)).await;
    let when = |trades: &[Trade]| -> Vec<_> { trades.iter().map(|t| (t.0, t.1)).collect() };
    let ran = trades(&db.fills(), &bars);
    assert_eq!(when(&ran), when(&want), "{said:#?}");
    assert_eq!(told(&said), 0, "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn a_strategy_trades_through_a_split_as_in_the_backtest() {
    trades_through_a_split("five", (5, 1)).await;
}

#[tokio::test(start_paused = true)]
async fn a_strategy_trades_through_a_reverse_split_as_in_the_backtest() {
    trades_through_a_split("half", (1, 2)).await;
}

#[tokio::test(start_paused = true)]
async fn a_strategy_trades_through_a_split_that_came_while_the_computer_slept() {
    trades_through_a_split("asleep", (5, 1)).await;
}

/// The venue names the split at the open, so asking on a quote from just before it is too early.
#[tokio::test(start_paused = true)]
async fn a_quote_from_just_before_the_open_does_not_pass_for_a_look_at_the_split() {
    trades_through_a_split("early", (5, 1)).await;
}

/// Without a connection the bars that were saved before a split stand in. Some of them can be newer.
#[tokio::test]
async fn a_strategy_starts_again_on_the_prices_the_venue_gives_now() {
    let bars = us_days(12);
    let clock = Arc::new(TestClock::at(after(&bars, 11), None));
    let venue = |down, listed: Vec<Bar>| Venue {
        odd: Vec::new(),
        clock: Arc::clone(&clock),
        bars: listed.clone(),
        daily: listed,
        late: None,
        late_share: None,
        unofficial: None,
        before_final: None,
        down,
        hours: None,
        slow: None,
        split: None,
        refuses: None,
        closes: false,
        early: None,
        no_quotes: false,
        quotes_take: None,
        post_market: false,
        meanwhile: None,
        dividends: Vec::new(),
        paying: Paying::default(),
    };
    // In the prices of old shares, before a split and before the smallest reverse split there is.
    let before = |new: i64, old: i64, bar: &Bar| {
        let split = Split {
            instrument: inst(AAPL),
            ex_ns: i64::MAX,
            ratio: SplitRatio::try_new(new.into(), old.into()),
        };
        as_of(bar, Some(&split), 0)
    };
    let kind = SegmentKind::Bars1d;
    for (new, old) in [(5, 1), (100, 101)] {
        for stale in [0..11, 0..1, 5..7, 10..11] {
            let mut saved = bars[..11].to_vec();
            for bar in &mut saved[stale] {
                *bar = before(new, old, bar);
            }
            let loaded = (saved.clone(), vec![(inst(AAPL), saved)]);
            let feed = venue(None, bars.clone());
            let (history, looked_at) = at_current_prices(
                &feed,
                loaded,
                kind.into(),
                clock.as_ref(),
                &ExtraDays::default(),
            )
            .await
            .unwrap();
            assert_eq!(history, bars[..11]);
            assert_eq!(looked_at[0].1, bars[..11]);
        }
    }
    // The venue leaves out one day and the last three, which were saved before the split. The day after
    // those has no official close yet, and comes apart from the others.
    let listed = [&bars[..3], &bars[4..8]].concat();
    let mut saved = bars.clone();
    for bar in &mut saved[8..11] {
        *bar = before(5, 1, bar);
    }
    let mut feed = venue(None, listed.clone());
    feed.unofficial = Some(bars[11].clone());
    let loaded = (saved, Vec::new());
    let (history, _) = at_current_prices(
        &feed,
        loaded,
        kind.into(),
        clock.as_ref(),
        &ExtraDays::default(),
    )
    .await
    .unwrap();
    assert_eq!(history, [&listed[..], &bars[11..]].concat());
    // It does not answer, or not about these days.
    for (down, listed) in [(Some((0, i64::MAX)), bars.clone()), (None, Vec::new())] {
        let loaded = (bars[..11].to_vec(), Vec::new());
        let result = at_current_prices(
            &venue(down, listed),
            loaded,
            kind.into(),
            clock.as_ref(),
            &ExtraDays::default(),
        )
        .await;
        assert!(result.unwrap_err().to_string().contains("no prices for"));
    }
}

/// A loaded bar that the venue's new answer leaves out goes, and only such a one is told of.
#[test]
fn a_saved_bar_that_is_left_out_after_a_split_goes_and_is_told_of() {
    let bars = us_days(6);
    let odd =
        |n: usize, left_out| OddBar::new(bars[n].open_ts_ns, bars[n].close_ts_ns, 0, left_out);
    let mut now = History {
        bars: bars.clone(),
        // The first was never loaded, and the range of the fourth is the one that is saved.
        odd: vec![odd(0, true), odd(2, true), odd(3, false), odd(4, false)],
        ..History::default()
    };
    now.bars.remove(2);
    now.bars.remove(0);
    let wider = now
        .bars
        .iter_mut()
        .find(|b| b.open_ts_ns == bars[4].open_ts_ns);
    let wider = wider.unwrap();
    wider.high = px(wider.high.as_decimal() * dec!(1.005));
    let saved = bars[1..].to_vec();
    assert_eq!(odd_changes(&saved, &now), [odd(2, true), odd(4, false)]);
    let kept = replace_bars(saved, now).unwrap();
    let opens: Vec<_> = kept.iter().map(|b| b.open_ts_ns).collect();
    let want: Vec<_> = [1, 3, 4, 5].map(|n: usize| bars[n].open_ts_ns).into();
    assert_eq!(opens, want);
}

/// `run` is started after a split, with bars that were saved before it because the venue did not answer at
/// first. The account is corrected at the start, or was by another command already.
#[tokio::test(start_paused = true)]
async fn a_start_after_a_split_does_not_use_bars_saved_before_it() {
    let bars = us_days(20);
    let want = backtest(sma(), &bars);
    let bought = want.iter().find(|t| t.1 == Side::Buy).unwrap().0;
    let day = bars.iter().position(|b| b.open_ts_ns == bought).unwrap() + 1;
    for booked in [false, true] {
        let mut session = Session1::daily(&bars);
        session.split = Some(Split {
            instrument: inst(AAPL),
            ex_ns: bars[day].open_ts_ns,
            ratio: SplitRatio::try_new(dec!(5), dec!(1)),
        });
        let db = Db::new(&format!("stale-start-{booked}"));
        let stopped = after(&bars, day - 1);
        session.run(&db, sma(), after(&bars, 4), stopped).await;
        let from = bars[day].open_ts_ns + HOUR_NS;
        if booked {
            let split = session.split.clone().unwrap();
            db.open().book_split(&split, from).unwrap();
        }
        session.stale = true;
        let said = session.run(&db, sma(), from, after(&bars, 19)).await;
        let ended_ns = go_on(&mut session, &said, from);
        assert_eq!(ended_ns, from, "{said:#?}");
        // Without a second restart.
        let said = session.run(&db, sma(), from, after(&bars, 19)).await;
        let when = |trades: &[Trade]| -> Vec<_> { trades.iter().map(|t| (t.0, t.1)).collect() };
        assert_eq!(when(&trades(&db.fills(), &bars)), when(&want), "{said:#?}");
    }
}

/// An order that waits over the weekend of a split is for the same money afterwards.
#[tokio::test(start_paused = true)]
async fn an_order_decided_before_a_split_fills_in_new_shares() {
    let bars = us_days(30);
    let want = backtest(sma(), &bars);
    let bought = want.iter().find(|t| t.1 == Side::Buy).unwrap().0;
    let mut session = Session1::daily(&bars);
    session.split = Some(Split {
        instrument: inst(AAPL),
        ex_ns: bought,
        ratio: SplitRatio::try_new(dec!(5), dec!(1)),
    });
    let db = Db::new("split-waiting");
    let day = bars.iter().position(|b| b.open_ts_ns == bought).unwrap();
    let said = session
        .run(&db, sma(), after(&bars, 4), after(&bars, day))
        .await;
    assert!(
        said.iter().any(|s| s.contains("now to buy 15")),
        "{said:#?}"
    );
    session
        .run(&db, sma(), bought + 5 * MINUTE_NS, after(&bars, day))
        .await;
    let fills = db.fills();
    assert_eq!(fills.len(), 1, "{fills:?}");
    assert_eq!(fills[0].fill_qty.as_decimal(), dec!(15));
    assert_eq!(
        Some(fills[0].fill_price),
        paid(Side::Buy, 3, bars[day].open, &bars[..day]),
        "a fifth of the shares at five times the price is the same size"
    );
}

#[tokio::test]
async fn the_status_of_a_run_names_only_orders_of_that_run() {
    let db = Db::new("status");
    let status = RunFile::start(&db.0, "sma-cross", vec![AAPL.into()], "1d").unwrap();
    let last_order = || {
        let file = std::fs::read_dir(&db.0).unwrap().next().unwrap().unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(file.path()).unwrap()).unwrap();
        saved["last_order"].as_str().map(str::to_string)
    };
    // It started again at 20, after a split.
    let own = [order_prefix(12), order_prefix(20)];
    let save = |id: &str| {
        let event = ExecutionEvent::Rejected {
            client_order_id: id.into(),
            reason: format!("test of {id}"),
        };
        Report::Execution(&event).save(&status, &own);
    };
    // A manual order, one of an AI app, and those of an earlier and of a later run.
    for other in [
        "cli-12",
        "mcp-12",
        "run-11-sma-cross-1",
        "run-123-sma-cross-1",
    ] {
        save(other);
        assert_eq!(last_order(), None, "{other}");
    }
    save("run-12-sma-cross-1");
    let shown = last_order().unwrap();
    assert!(shown.contains("test of run-12-sma-cross-1"), "{shown}");
    save("cli-13");
    assert_eq!(last_order(), Some(shown), "the own order stays");
    save("run-20-sma-cross-1");
    let shown = last_order().unwrap();
    assert!(shown.contains("test of run-20-sma-cross-1"), "{shown}");
}

/// After a split `run` loads its bars again, and a symbol it already trades is no wrong name.
#[tokio::test]
async fn only_the_first_load_looks_for_other_names() {
    // The built-in names know HDFC, so nothing is searched.
    let hdfc: [InstrumentId; 1] = ["HDFC".parse().unwrap()];
    let feed = crate::cli::references::tests::Nothing;
    let clock = WallClock::new();
    for (ids, looked_at) in [(&hdfc[..], &[][..]), (&[][..], &hdfc[..])] {
        for first in [true, false] {
            let kind = SegmentKind::Bars1d;
            let loaded = load_bars(
                &feed,
                (ids, &|_| true),
                looked_at,
                kind.into(),
                &clock,
                first,
                &ExtraDays::default(),
            )
            .await;
            let text = format!("{:#}", loaded.unwrap_err());
            assert_eq!(text.contains("did you mean"), first, "{text}");
            assert!(text.contains("404"), "{text}");
        }
    }
}

/// `run` trades AAPL and is started on the day on which NVDA is split, which the account only holds. That is
/// no loss of nine tenths, which would refuse every buy of the day and end the one of MSFT that waits.
#[tokio::test(start_paused = true)]
async fn a_split_of_a_share_that_is_only_held_is_no_loss() {
    let days = us_days(25);
    let walk_of = |symbol, seed| {
        let opens = days.iter().map(|b| b.open_ts_ns);
        walk(symbol, seed, opens, 13 * HOUR_NS / 2)
    };
    let (other, third) = (walk_of("NVDA", 6), walk_of("MSFT", 7));
    let day = 12;
    let open_ns = days[day].open_ts_ns;
    for (tag, from, silent, closes) in [
        ("before-open", open_ns - HOUR_NS, false, true),
        // What the day began with comes only with the first quote after the open.
        ("no-quote-before", open_ns - HOUR_NS, false, true),
        ("after-open", open_ns + HOUR_NS, false, true),
        // The looks get no answer for two and a half hours, in which MSFT has a new price. Between the first two
        // comes the question about the trading hours.
        ("silent", open_ns + HOUR_NS, true, true),
        ("silent-no-closes", open_ns + HOUR_NS, true, false),
    ] {
        let db = Db::new(&format!("only-held-{tag}"));
        let split = Split {
            instrument: inst("NVDA"),
            ex_ns: open_ns,
            ratio: SplitRatio::try_new(dec!(10), dec!(1)),
        };
        // 2 bought the day before, at twice the price when the close of that day is given. Then only today's part
        // of the loss counts today.
        let old = as_of(&other[day - 1], Some(&split), 0);
        let paid = px(old.open.as_decimal() * Decimal::from(1 + u8::from(closes)));
        let (mut paper, usd, at_ns) = (db.open(), Currency::USD, old.open_ts_ns);
        let cash = Money::new(dec!(100000), usd);
        paper.ensure_currency_cash(cash).unwrap();
        let wide = RiskLimits {
            max_order_notional: dec!(50000),
            ..limits()
        };
        let (free, marks) = (CostModel::none(), BTreeMap::from([(inst("NVDA"), paid)]));
        // The buy of MSFT is sent just before `run` starts.
        for (symbol, qty, price, at_ns) in [
            ("NVDA", dec!(2), paid, at_ns),
            ("MSFT", dec!(1), px(dec!(3000)), from - 1),
        ] {
            let order = OrderIntent::Submit {
                client_order_id: symbol.into(),
                instrument: inst(symbol),
                side: Side::Buy,
                qty: Qty::new(qty),
                order_type: OrderType::Limit { price },
                tif: TimeInForce::Gtc,
            };
            paper
                .submit_for_next_price(&order, price, usd, &free, &wide, &marks, at_ns)
                .unwrap();
            if symbol == "NVDA" {
                let price = stockwise_engine::fill::price_quote(inst(symbol), paid, at_ns);
                paper.on_market(&price, &wide, &marks, at_ns).unwrap();
            }
        }
        drop(paper);

        let mut session = Session1::daily(&days);
        session.only_held = [&other[..], &third].concat();
        session.closes = closes;
        if tag == "no-quote-before" {
            session.held_quoted_ns = open_ns;
        }
        session.split = Some(split);
        session.refuses = silent.then(|| Refusal {
            id: inst("NVDA"),
            after_ns: 0,
            times: (0..300).filter(|n| *n != 1).collect(),
            asked: Arc::default(),
        });
        let said = session
            .run(&db, three_bars(), from, after(&days, day))
            .await;
        let held = db.open().positions().unwrap();
        let held = held.iter().map(|p| (p.instrument.symbol(), p.net_qty()));
        let want = [("MSFT", dec!(1)), ("NVDA", dec!(20))];
        assert_eq!(held.collect::<Vec<_>>(), want, "{tag}: {said:#?}");
        let decided: Vec<_> = said.iter().filter(|s| s.contains(" close ")).collect();
        let waits = |s: &&String| s.ends_with("BUY 3 at market, waits for the next price");
        assert!(
            !decided.is_empty() && decided.iter().all(waits),
            "{tag}: {said:#?}"
        );
    }
}

/// Weekday US bars for `symbol` starting Monday `start_monday`, skipping listed `skip_dates`.
fn us_bars_from(symbol: &str, start_monday: &str, count: i64, skip_dates: &[&str]) -> Vec<Bar> {
    let base = at(&format!("{start_monday}T13:30:00Z"));
    let opens = (0..)
        .filter(|d| d % 7 < 5)
        .map(|d| base + d * DAY_NS)
        .filter(|ts| {
            let date = DateTime::from_timestamp_nanos(*ts)
                .format("%Y-%m-%d")
                .to_string();
            !skip_dates.contains(&date.as_str())
        })
        .take(usize::try_from(count).unwrap());
    walk(symbol, 11, opens, 13 * HOUR_NS / 2)
}

#[tokio::test(start_paused = true)]
async fn run_does_not_wait_or_retry_on_a_known_holiday_and_moves_on() {
    let bars = us_bars_from("NYSE:IBM", "2027-06-21", 15, &["2027-07-05"]);
    let fri = bars
        .iter()
        .position(|b| bar_time(SegmentKind::Bars1d, b.open_ts_ns) == "2027-07-02")
        .unwrap();
    let asked_on_holiday = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let clock_start = after(&bars, fri);
    let holiday_start = at("2027-07-05T00:00:00Z");
    let holiday_end = at("2027-07-06T00:00:00Z");
    let mut session = Session1::daily(&bars);
    let asked_clone = Arc::clone(&asked_on_holiday);
    let base_instant = tokio::time::Instant::now();
    session.meanwhile = Some(Arc::new(move |_| {
        let now = clock_start + i64::try_from(base_instant.elapsed().as_nanos()).unwrap();
        if (holiday_start..holiday_end).contains(&now) {
            asked_clone.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }));
    let db = Db::new("known-holiday-no-retry");
    let said = session
        .run(&db, sma(), clock_start, after(&bars, fri + 2))
        .await;
    let closed: Vec<_> = said
        .iter()
        .filter(|s| s.contains("is closed on 2027-07-05 (Independence Day (observed))"))
        .collect();
    assert_eq!(closed.len(), 1, "{said:#?}");
    assert!(
        !said
            .iter()
            .any(|s| s.contains("no closing price for NYSE:IBM on 2027-07-05")),
        "{said:#?}"
    );
    assert!(
        asked_on_holiday.load(std::sync::atomic::Ordering::Relaxed) <= 1,
        "asked {} times on known holiday: {said:#?}",
        asked_on_holiday.load(std::sync::atomic::Ordering::Relaxed)
    );
    assert!(
        said.iter()
            .any(|s| s.starts_with("2027-07-06 NYSE:IBM close")),
        "{said:#?}"
    );
}

#[tokio::test(start_paused = true)]
async fn run_trades_budget_and_muhurat_sunday_sessions_like_a_backtest() {
    use stockwise_bus::holidays::{ExtraDays, session_window_ns};
    // Budget Sunday 2026-02-01 (09:15-15:30 IST = 03:45-10:00 UTC) and Muhurat Sunday 2026-11-08
    // (14:20-15:30 IST = 08:50-10:00 UTC), plus Diwali Laxmi Pujan 2027-10-29 (timings TBA).
    let extra = ExtraDays::default();
    let infy = inst("INFY.NS");
    let muhurat =
        session_window_ns(&infy, NaiveDate::from_ymd_opt(2026, 11, 8).unwrap(), &extra).unwrap();
    assert_eq!(
        (muhurat.start, muhurat.end),
        (at("2026-11-08T08:50:00Z"), at("2026-11-08T10:00:00Z"))
    );
    let regular_session = Session::from_daily(
        &infy,
        &History {
            hours: Some((at("2027-10-28T03:45:00Z"), at("2027-10-28T10:00:00Z"))),
            ..History::default()
        },
    )
    .unwrap();
    let empty = BTreeSet::new();
    let muhurat_27 = NaiveDate::from_ymd_opt(2027, 10, 29).unwrap();
    assert_eq!(
        regular_session.on_day_for(&infy, i64::from(muhurat_27.to_epoch_days()), &extra, &empty),
        Some((at("2027-10-29T03:45:00Z"), at("2027-10-29T10:00:00Z")))
    );

    // Full loop across Budget Sunday 2026-02-01 (trades on Sunday, matches backtest).
    let mut opens: Vec<i64> = (0..18)
        .filter(|d| d % 7 < 5 && *d != 7) // skip Republic Day 2026-01-26
        .map(|d| at("2026-01-19T03:45:00Z") + d * DAY_NS)
        .collect();
    opens.push(at("2026-02-01T03:45:00Z")); // Budget Sunday
    opens.sort();
    let bars = walk("INFY.NS", 9, opens.into_iter(), 25 * HOUR_NS / 4);
    let budget = bars
        .iter()
        .position(|b| bar_time(SegmentKind::Bars1d, b.open_ts_ns) == "2026-02-01")
        .unwrap();
    let db = Db::new("budget-sunday");
    let session = Session1::daily(&bars);
    let from = bars[budget - 3].close_ts_ns + 40 * MINUTE_NS;
    let to = bars[bars.len() - 1].close_ts_ns + 45 * MINUTE_NS;
    let said = session.run(&db, three_bars(), from, to).await;
    let want = backtest_from(three_bars(), &bars, budget - 2);
    assert_eq!(trades(&db.fills(), &bars), want, "{said:#?}");
    assert!(
        said.iter()
            .any(|s| s.starts_with("2026-02-01 AUTO:INFY.NS close")),
        "{said:#?}"
    );
}

/// Muhurat Trading is open for 70 minutes in the afternoon. The Monday after it opens at the usual time.
#[tokio::test(start_paused = true)]
async fn the_hours_of_a_special_session_do_not_hold_on_the_next_day() {
    let days = (0..19).filter(|d| d % 7 < 5 && *d != 15); // Tuesday 2026-11-10 is a holiday.
    let mut bars: Vec<Bar> = walk(
        "INFY.NS",
        9,
        days.map(|d| at("2026-10-26T03:45:00Z") + d * DAY_NS),
        25 * HOUR_NS / 4,
    );
    let sunday = Bar {
        open_ts_ns: at("2026-11-08T08:50:00Z"),
        close_ts_ns: at("2026-11-08T10:00:00Z") - 1,
        ..bars[9].clone()
    };
    bars.insert(10, sunday);
    let db = Db::new("muhurat-sunday");
    let (from, to) = (
        bars[9].close_ts_ns + 40 * MINUTE_NS,
        bars[bars.len() - 1].close_ts_ns + 45 * MINUTE_NS,
    );
    let said = Session1::daily(&bars)
        .run(&db, three_bars(), from, to)
        .await;
    let want = backtest_from(three_bars(), &bars, 10);
    assert_eq!(want[0].0, at("2026-11-09T03:45:00Z"));
    assert_eq!(trades(&db.fills(), &bars), want, "{said:#?}");
    let first = db.fills()[0].ts_ns;
    assert!(first < at("2026-11-09T04:15:00Z"), "{first}: {said:#?}");
}

#[tokio::test(start_paused = true)]
async fn price_always_wins_over_a_wrongly_listed_holiday_in_run() {
    // Include Monday 2027-07-05 (Independence Day observed) as a real trading day with bars & quotes.
    let bars = us_bars_from("NYSE:IBM", "2027-06-21", 15, &[]);
    let mon = bars
        .iter()
        .position(|b| bar_time(SegmentKind::Bars1d, b.open_ts_ns) == "2027-07-05")
        .unwrap();
    let db = Db::new("price-wins-run");
    let session = Session1::daily(&bars);
    let from = after(&bars, mon - 3);
    let to = after(&bars, bars.len() - 1);
    let said = session.run(&db, three_bars(), from, to).await;
    let want = backtest_from(three_bars(), &bars, mon - 2);
    assert_eq!(trades(&db.fills(), &bars), want, "{said:#?}");
    assert!(
        said.iter()
            .any(|s| s.starts_with("2027-07-05 NYSE:IBM close")),
        "{said:#?}"
    );
    assert!(
        !said.iter().any(|s| s.contains("is closed on 2027-07-05")),
        "{said:#?}"
    );
}

/// Monday 2027-07-05 is in the list as a holiday, and here its market is open.
#[tokio::test(start_paused = true)]
async fn a_late_or_failed_answer_does_not_close_a_listed_holiday() {
    let bars = us_bars_from("NYSE:IBM", "2027-06-21", 15, &[]);
    let mon = bars
        .iter()
        .position(|b| bar_time(SegmentKind::Bars1d, b.open_ts_ns) == "2027-07-05")
        .unwrap();
    let (from, to) = (after(&bars, mon - 1), after(&bars, bars.len() - 1));
    // The first quote of the day comes 20 minutes after the open.
    let mut session = Session1::daily(&bars);
    session.slow = Some((inst("NYSE:IBM"), 20 * MINUTE_NS));
    // Friday's order would otherwise be placed before this start.
    let db = Db::new("holiday-late-quote");
    let said = session
        .run(&db, three_bars(), after(&bars, mon - 2), to)
        .await;
    let want = backtest_from(three_bars(), &bars, mon - 1);
    assert_eq!(want[0].0, bars[mon].open_ts_ns);
    assert_eq!(trades(&db.fills(), &bars), want, "{said:#?}");
    // Nothing answers from before the open until after the close.
    let mut session = Session1::daily(&bars);
    session.down = Some((
        bars[mon].open_ts_ns - HOUR_NS,
        bars[mon].close_ts_ns + HOUR_NS,
    ));
    let db = Db::new("holiday-no-answer");
    let said = session.run(&db, three_bars(), from, to).await;
    let decided = said
        .iter()
        .any(|s| s.starts_with("2027-07-05 NYSE:IBM close") && s.contains("BUY"));
    assert!(decided, "{said:#?}");
    assert!(!said.iter().any(|s| s.contains("is closed")), "{said:#?}");
}

/// After the close a venue can need some minutes for the bar, and its quote is no longer a regular one.
#[tokio::test(start_paused = true)]
async fn a_late_bar_after_the_close_still_opens_a_listed_holiday() {
    let bars = us_bars_from("NYSE:IBM", "2027-06-21", 13, &[]);
    let mon = bars
        .iter()
        .position(|b| bar_time(SegmentKind::Bars1d, b.open_ts_ns) == "2027-07-05")
        .unwrap();
    let mut session = Session1::daily(&bars);
    session.post_market = true;
    session.late = Some((bars[mon].open_ts_ns, 20 * MINUTE_NS));
    // Nothing answers while the market is open.
    session.down = Some((bars[mon].open_ts_ns - HOUR_NS, bars[mon].close_ts_ns));
    let db = Db::new("holiday-late-bar");
    let (from, to) = (after(&bars, mon - 1), bars[mon].close_ts_ns + 2 * HOUR_NS);
    let said = session.run(&db, three_bars(), from, to).await;
    let decided = |s: &String| s.starts_with("2027-07-05 NYSE:IBM close");
    assert!(said.iter().any(decided), "{said:#?}");
    assert!(!said.iter().any(|s| s.contains("is closed")), "{said:#?}");
}

/// NSE is closed on 14 and 15 April 2027. The last bar before them is the newest on both days.
#[test]
fn the_newest_short_bar_is_found_over_two_holidays() {
    let id = inst("INFY.NS");
    let daily = History {
        hours: Some((at("2027-04-13T03:45:00Z"), at("2027-04-13T10:00:00Z"))),
        ..History::default()
    };
    let session = Session::from_daily(&id, &daily).unwrap();
    let newest = |frame, now| {
        let (extra, open) = (ExtraDays::default(), BTreeSet::new());
        let (_, end) = session.newest_for(&id, frame, at(now), &extra, &open)?;
        Some(end)
    };
    for frame in [TimeFrame::M5, TimeFrame::M15, TimeFrame::H1] {
        let end = Some(at("2027-04-13T10:00:00Z"));
        assert_eq!(newest(frame, "2027-04-14T12:00:00Z"), end, "{frame:?}");
        assert_eq!(newest(frame, "2027-04-15T12:00:00Z"), end, "{frame:?}");
    }
}

/// The prices that are there at the start show that the market is open.
#[tokio::test(start_paused = true)]
async fn minutes_from_before_the_start_open_a_listed_holiday() {
    let days = us_bars_from("NYSE:IBM", "2027-06-21", 11, &[]);
    let open = at("2027-07-05T13:30:00Z");
    let minutes = walk(
        "NYSE:IBM",
        5,
        (0..90).map(|n| open + n * MINUTE_NS),
        MINUTE_NS,
    );
    let mut session = Session1::daily(&minutes);
    session.kind = SegmentKind::Bars1m;
    session.daily = days;
    session.no_quotes = true;
    let db = Db::new("holiday-minutes");
    let (from, to) = (open + 60 * MINUTE_NS, open + 80 * MINUTE_NS);
    let said = session.run(&db, three_bars(), from, to).await;
    let decided = said
        .iter()
        .filter(|s| s.contains(" NYSE:IBM close "))
        .count();
    assert!(decided >= 15, "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn run_respects_user_added_holiday_and_weekend_session() {
    use stockwise_bus::holidays::{ExtraDay, HolidayScope, SpecialSession};
    let mut bars = us_bars_from("NASDAQ:AAPL", "2027-04-05", 14, &["2027-04-14"]);
    let sat_open = at("2027-04-17T14:00:00Z");
    let sat_bar = Bar {
        open_ts_ns: sat_open,
        close_ts_ns: sat_open + 2 * HOUR_NS - 1,
        ..bars.last().unwrap().clone()
    };
    bars.push(sat_bar);
    bars.sort_by_key(|b| b.open_ts_ns);
    let mut session = Session1::daily(&bars);
    session.holidays = ExtraDays::new(vec![
        ExtraDay {
            scope: HolidayScope::Nasdaq,
            date: NaiveDate::from_ymd_opt(2027, 4, 14).unwrap(),
            name: "User Holiday".into(),
            session: None,
        },
        ExtraDay {
            scope: HolidayScope::Nasdaq,
            date: NaiveDate::from_ymd_opt(2027, 4, 17).unwrap(),
            name: "User Saturday".into(),
            session: Some(SpecialSession {
                name: "User Saturday".into(),
                open_minute: Some(10 * 60),
                close_minute: Some(12 * 60),
            }),
        },
    ]);
    let db = Db::new("user-holidays-run");
    let from = after(&bars, 4);
    let to = after(&bars, bars.len() - 1);
    let said = session.run(&db, three_bars(), from, to).await;
    assert_eq!(
        said.iter()
            .filter(|s| s.contains("is closed on 2027-04-14 (User Holiday)"))
            .count(),
        1,
        "{said:#?}"
    );
    assert!(
        said.iter()
            .any(|s| s.starts_with("2027-04-17 NASDAQ:AAPL close")),
        "{said:#?}"
    );
}

#[tokio::test(start_paused = true)]
async fn run_weekly_bar_ends_on_thursday_when_friday_is_a_known_holiday() {
    let days = us_bars_from("NYSE:IBM", "2027-03-01", 25, &["2027-03-26"]);
    let db = Db::new("weekly-good-friday-2027");
    let mut session = frames::by_week(&days);
    session.bars = days.clone();
    session.daily = days.clone();
    let thu_idx = days
        .iter()
        .position(|b| bar_time(SegmentKind::Bars1d, b.open_ts_ns) == "2027-03-25")
        .unwrap();
    let from = after(&days, thu_idx - 5);
    let thu_evening = at("2027-03-25T21:00:00Z");
    let said = session.run(&db, three_bars(), from, thu_evening).await;
    assert!(
        said.iter()
            .any(|s| s.starts_with("week to 2027-03-25 NYSE:IBM close")),
        "{said:#?}"
    );
    assert!(
        !said.iter().any(|s| s.contains("no closing price for")),
        "{said:#?}"
    );
}

#[tokio::test(start_paused = true)]
async fn run_keeps_crypto_open_and_two_markets_separate() {
    use stockwise_bus::holidays::{ExtraDay, HolidayScope};
    // Crypto trades every day despite a user-added US holiday.
    let btc_opens = (0..10).map(|d| at("2027-07-01T00:00:00Z") + d * DAY_NS);
    let btc = walk("BTC-USD", 5, btc_opens, DAY_NS);
    let mut btc_session = Session1::daily(&btc);
    btc_session.holidays = ExtraDays::new(vec![ExtraDay {
        scope: HolidayScope::Us,
        date: NaiveDate::from_ymd_opt(2027, 7, 5).unwrap(),
        name: "US Closure".into(),
        session: None,
    }]);
    let db = Db::new("crypto-untouched");
    let said = btc_session
        .run(&db, sma(), after(&btc, 2), after(&btc, 8))
        .await;
    assert!(
        said.iter()
            .any(|s| s.starts_with("2027-07-05 AUTO:BTC-USD close")),
        "{said:#?}"
    );
    assert!(!said.iter().any(|s| s.contains("is closed")), "{said:#?}");

    // NASDAQ:AAPL trades on 2027-07-05 while reference NYSE:IBM is closed; it does not wait.
    let nq = us_bars_from("NASDAQ:AAPL", "2027-06-21", 15, &[]);
    let ibm = us_bars_from("NYSE:IBM", "2027-06-21", 15, &["2027-07-05"]);
    let mon = nq
        .iter()
        .position(|b| bar_time(SegmentKind::Bars1d, b.open_ts_ns) == "2027-07-05")
        .unwrap();
    let mut session = Session1::daily(&nq);
    session.references = ibm;
    let db = Db::new("two-markets");
    let said = session
        .run(
            &db,
            sma(),
            after(&nq, mon - 1),
            nq[mon].close_ts_ns + 5 * MINUTE_NS,
        )
        .await;
    assert!(
        said.iter()
            .any(|s| s.starts_with("2027-07-05 NASDAQ:AAPL close")),
        "{said:#?}"
    );
    assert!(
        said.iter()
            .any(|s| s.contains("NYSE:IBM is closed on 2027-07-05")),
        "{said:#?}"
    );
}

#[tokio::test(start_paused = true)]
async fn run_after_2027_behaves_as_today_and_notes_list_ended_once() {
    let ibm = us_bars_from("NYSE:IBM", "2028-01-03", 10, &[]);
    let mut session = Session1::daily(&ibm);
    session.references = us_bars_from("INFY.NS", "2028-01-03", 10, &[])
        .into_iter()
        .map(|b| Bar {
            open_ts_ns: b.open_ts_ns - 9 * HOUR_NS - 45 * MINUTE_NS,
            close_ts_ns: b.close_ts_ns - 10 * HOUR_NS,
            ..b
        })
        .collect();
    let db = Db::new("ended-2028");
    let said = session
        .run(&db, sma(), after(&ibm, 3), after(&ibm, 6))
        .await;
    assert_eq!(
        said.iter()
            .filter(|s| s.contains("NSE holiday list ended after 2027"))
            .count(),
        1,
        "{said:#?}"
    );
    assert_eq!(
        said.iter()
            .filter(|s| s.contains("NYSE holiday list ended after 2027"))
            .count(),
        1,
        "{said:#?}"
    );
}

#[test]
fn run_uses_exchange_date_under_new_york_and_sydney_tz() {
    let extra = ExtraDays::default();
    let empty = BTreeSet::new();
    let infy = inst("INFY.NS");
    let ibm = inst("NYSE:IBM");
    let india = Session::from_daily(
        &infy,
        &History {
            hours: Some((at("2026-01-23T03:45:00Z"), at("2026-01-23T10:00:00Z"))),
            ..History::default()
        },
    )
    .unwrap();
    let us = Session::from_daily(
        &ibm,
        &History {
            hours: Some((at("2027-07-02T13:30:00Z"), at("2027-07-02T20:00:00Z"))),
            ..History::default()
        },
    )
    .unwrap();
    // 2026-01-25T19:00Z is Mon 2026-01-26 00:30 IST (Republic Day), Sun in NY, Mon in Sydney.
    assert_eq!(
        india.on_day_for(
            &infy,
            i64::from(
                NaiveDate::from_ymd_opt(2026, 1, 26)
                    .unwrap()
                    .to_epoch_days()
            ),
            &extra,
            &empty
        ),
        None
    );
    assert!(india.contains_for(&infy, at("2026-02-01T04:00:00Z"), &extra, &empty));
    assert!(!us.contains_for(&ibm, at("2027-07-05T15:00:00Z"), &extra, &empty));
    if std::env::var_os("STOCKWISE_RUN_TZ_CHILD").is_none() {
        let exe = std::env::current_exe().unwrap();
        for tz in ["America/New_York", "Australia/Sydney"] {
            let status = std::process::Command::new(&exe)
                .args([
                    "--exact",
                    "cli::run::tests::run_uses_exchange_date_under_new_york_and_sydney_tz",
                ])
                .env("TZ", tz)
                .env("STOCKWISE_RUN_TZ_CHILD", "1")
                .status()
                .unwrap();
            assert!(status.success(), "failed under TZ={tz}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn warm_up_does_not_give_a_manual_position_an_entry_level() {
    let px = |v: i64| Price::try_new(Decimal::from(v)).unwrap();
    let inst: InstrumentId = AAPL.parse().unwrap();
    let base = us_days(6);
    let levels = [
        (100, 99, 100),
        (100, 99, 100),
        (100, 99, 100),
        // Bar 3 triggers an entry signal (102 > highest(2) = 100) during warm-up.
        (102, 100, 102),
        // Bar 4 is where a manual buy occurs, closing below 100.
        (101, 98, 99),
        // Bar 5 is the live bar after start, still below 100.
        (99, 97, 98),
    ];
    let bars: Vec<Bar> = base
        .into_iter()
        .zip(levels)
        .map(|(mut bar, (high, low, close))| {
            bar.open = px(close);
            bar.high = px(high);
            bar.low = px(low);
            bar.close = px(close);
            bar
        })
        .collect();
    let db = Db::new("warm-up-manual-entry");
    let mut paper = db.open();
    paper.begin_currency(Currency::USD).unwrap();
    let marks = BTreeMap::from([(inst.clone(), px(101))]);
    let manual = OrderIntent::Submit {
        client_order_id: "cli-manual-1".into(),
        instrument: inst.clone(),
        side: Side::Buy,
        qty: Qty::new(dec!(5)),
        order_type: OrderType::Market,
        tif: TimeInForce::Day,
    };
    let placed = paper
        .submit_for_next_price(
            &manual,
            px(101),
            Currency::USD,
            &CostModel::none(),
            &limits(),
            &marks,
            bars[4].open_ts_ns,
        )
        .unwrap();
    assert!(
        matches!(placed, ExecutionEvent::Accepted { .. }),
        "{placed:?}"
    );
    let tick = MarketEvent::Tick(Tick {
        instrument: inst,
        ts_ns: bars[4].open_ts_ns + HOUR_NS,
        last: px(101),
        size: Qty::new(dec!(1_000)),
        bid: None,
        ask: None,
        session: SessionState::Regular,
    });
    let filled = paper
        .on_market(&tick, &limits(), &marks, bars[4].open_ts_ns + HOUR_NS)
        .unwrap();
    assert_eq!(filled.len(), 1, "{filled:?}");
    drop(paper);

    let session = Session1::daily(&bars);
    let _said = session
        .run(
            &db,
            back_below_the_level(),
            after(&bars, 4),
            after(&bars, 5),
        )
        .await;
    // Only the manual buy fill exists; no sell was emitted from the discarded warm-up signal.
    assert_eq!(db.fills().len(), 1);
    assert_eq!(db.fills()[0].client_order_id, "cli-manual-1");
}

#[tokio::test(start_paused = true)]
async fn restart_while_order_waits_past_next_bar_keeps_entry_level() {
    let px = |v: i64| Price::try_new(Decimal::from(v)).unwrap();
    let base = us_days(7);
    let levels = [
        (100, 99, 100, dec!(1_000)),
        (100, 99, 100, dec!(1_000)),
        (100, 99, 100, dec!(1_000)),
        // Bar 3 triggers Buy (102 > highest(2) = 100).
        (102, 100, 102, dec!(1_000)),
        // Bar 4 has no trading (flat, zero volume), so the order stays open past the next bar.
        (101, 101, 101, Decimal::ZERO),
        // Bar 5 fills the resting Buy, then closes below the entry level (100).
        (101, 98, 99, dec!(1_000)),
        // Bar 6 fills the Sell exit.
        (99, 97, 98, dec!(1_000)),
    ];
    let bars: Vec<Bar> = base
        .into_iter()
        .zip(levels)
        .map(|(mut bar, (high, low, close, volume))| {
            bar.open = px(if high == 101 && close == 99 {
                101
            } else {
                close
            });
            bar.high = px(high);
            bar.low = px(low);
            bar.close = px(close);
            bar.volume = volume;
            bar
        })
        .collect();
    let db = Db::new("restart-order-waits-open");
    let session = Session1::daily(&bars);
    // Stop after bar 4 while the bar-3 order is still open past the intervening bar.
    let said1 = session
        .run(
            &db,
            back_below_the_level(),
            after(&bars, 2),
            after(&bars, 4),
        )
        .await;
    assert!(db.fills().is_empty(), "{said1:#?}");
    let open = db.open().open_orders().unwrap();
    assert_eq!(open.len(), 1, "{open:?}");
    assert_eq!(
        db.open()
            .order_signals()
            .unwrap()
            .get(&open[0].client_order_id),
        Some(&bars[3].close_ts_ns)
    );

    // Restart while open; bar 5 fills Buy and closes below 100, bar 6 fills Sell.
    let said2 = session
        .run(
            &db,
            back_below_the_level(),
            after(&bars, 4),
            after(&bars, 6),
        )
        .await;
    let sides: Vec<Side> = db.fills().into_iter().map(|f| f.side).collect();
    assert_eq!(sides, [Side::Buy, Side::Sell], "{said2:#?}");
}

#[tokio::test(start_paused = true)]
async fn restart_after_delayed_fill_keeps_entry_level() {
    let px = |v: i64| Price::try_new(Decimal::from(v)).unwrap();
    let base = us_days(8);
    let levels = [
        (100, 99, 100, dec!(1_000)),
        (100, 99, 100, dec!(1_000)),
        (100, 99, 100, dec!(1_000)),
        // Bar 3 triggers Buy (102 > highest(2) = 100).
        (102, 100, 102, dec!(1_000)),
        // Bar 4 has no trading (flat, zero volume), so the order stays open past bar 4.
        (101, 101, 101, Decimal::ZERO),
        // Bar 5 fills the Buy late, still closing above the entry level (100).
        (101, 100, 101, dec!(1_000)),
        // Bar 6 closes below the entry level (100), triggering Sell.
        (100, 98, 99, dec!(1_000)),
        // Bar 7 fills the Sell exit.
        (99, 97, 98, dec!(1_000)),
    ];
    let bars: Vec<Bar> = base
        .into_iter()
        .zip(levels)
        .map(|(mut bar, (high, low, close, volume))| {
            bar.open = px(close);
            bar.high = px(high);
            bar.low = px(low);
            bar.close = px(close);
            bar.volume = volume;
            bar
        })
        .collect();
    let db = Db::new("restart-delayed-fill");
    let session = Session1::daily(&bars);
    // Run through bar 5 so the bar-3 order fills late after bar 4.
    let said1 = session
        .run(
            &db,
            back_below_the_level(),
            after(&bars, 2),
            after(&bars, 5),
        )
        .await;
    assert_eq!(db.fills().len(), 1, "{said1:#?}");
    assert_eq!(db.fills()[0].side, Side::Buy);
    assert!(db.fills()[0].ts_ns >= bars[5].open_ts_ns);

    // Restart after the delayed fill; warm-up restores bar 3's entry level (100).
    let said2 = session
        .run(
            &db,
            back_below_the_level(),
            after(&bars, 5),
            after(&bars, 7),
        )
        .await;
    let sides: Vec<Side> = db.fills().into_iter().map(|f| f.side).collect();
    assert_eq!(sides, [Side::Buy, Side::Sell], "{said2:#?}");
}

#[tokio::test]
async fn propose_does_not_mutate_paper_db_anchors_expiry_and_avoids_refused_wording() {
    let db = Db::new("propose-no-mutate");
    let paper_path = db.0.join("paper.db");
    let qpath = stockwise_engine::proposal_queue::path_beside(&paper_path);
    let paper = PaperBackplane::open(&paper_path).unwrap();
    assert!(paper.ledger().cash.is_empty());

    let risk = fixed(limits());
    let mut broker = RunBroker::new(
        paper,
        risk,
        Currency::USD,
        "run-1".into(),
        ("sma-cross", db.pauses()),
        false,
    );
    broker.propose_queue = Some(qpath.clone());
    broker.trading = true;
    let aapl = inst("AAPL");
    let price = Price::try_new(dec!(180)).unwrap();
    broker.prices.insert(aapl.clone(), price);

    // Friday close, staged on Sunday (48h later) — expiry must be anchored to staged_at_ns.
    let fri_close = at("2026-12-18T21:00:00Z");
    let sun_now = at("2026-12-20T21:00:00Z");
    broker.staged_at_ns = Some(sun_now);

    let intent = OrderIntent::Submit {
        client_order_id: "ord-1".into(),
        instrument: aapl,
        side: Side::Buy,
        qty: Qty::new(dec!(2)),
        order_type: stockwise_types::OrderType::Market,
        tif: stockwise_types::TimeInForce::Day,
    };
    let event = broker.place(&intent, fri_close).unwrap();

    // paper.db must not have been seeded with cash or orders.
    assert!(broker.paper.ledger().cash.is_empty());
    assert!(broker.paper.open_orders().unwrap().is_empty());

    // Proposal created/expires anchored to sun_now, not fri_close.
    let ro = stockwise_engine::ProposalQueue::open_read_only(&qpath)
        .unwrap()
        .unwrap();
    let items = ro.list_read_only(None, sun_now).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].status, stockwise_engine::ProposalStatus::Pending);
    assert_eq!(items[0].created_ns, sun_now);
    assert_eq!(
        items[0].expires_ns,
        sun_now + stockwise_engine::DEFAULT_TTL_NS
    );

    // Decision and run-status formatting must not describe staged proposals as refused.
    let line = describe(&(intent, Some(event.clone()), None), false);
    assert!(line.contains("staged for approval as prop-1"), "{line}");
    assert!(!line.contains("refused"), "{line}");

    let runs_dir = db.0.join("runs");
    let status = RunFile::start(&runs_dir, "sma-cross", vec!["AAPL".into()], "1d").unwrap();
    let own_event = with_id(&event, "run-1-ord-1");
    Report::Execution(&own_event).save(&status, &["run-1".into()]);
    let saved = std::fs::read_to_string(
        std::fs::read_dir(&runs_dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path(),
    )
    .unwrap();
    assert!(saved.contains("staged for approval as prop-1"), "{saved}");
    assert!(!saved.contains("an order was refused"), "{saved}");
}

#[tokio::test]
async fn propose_propagates_storage_errors_instead_of_swallowing_as_rejected() {
    let db = Db::new("propose-storage-err");
    let paper_path = db.0.join("paper.db");
    // Point the queue path at a directory so SQLite open fails.
    let bad_qpath = db.0.join("not-a-file");
    std::fs::create_dir_all(&bad_qpath).unwrap();
    let paper = PaperBackplane::open(&paper_path).unwrap();
    let mut broker = RunBroker::new(
        paper,
        fixed(limits()),
        Currency::USD,
        "run-1".into(),
        ("sma-cross", db.pauses()),
        false,
    );
    broker.propose_queue = Some(bad_qpath);
    broker.trading = true;
    let aapl = inst("AAPL");
    broker
        .prices
        .insert(aapl.clone(), Price::try_new(dec!(180)).unwrap());
    let intent = OrderIntent::Submit {
        client_order_id: "ord-1".into(),
        instrument: aapl,
        side: Side::Buy,
        qty: Qty::new(dec!(1)),
        order_type: OrderType::Market,
        tif: TimeInForce::Day,
    };

    let err = broker
        .submit(&intent, at("2026-12-18T21:00:00Z"))
        .unwrap_err();
    assert!(
        matches!(err, EngineError::Sqlite(_) | EngineError::Io { .. }),
        "expected storage error, got: {err:?}"
    );
}

#[tokio::test]
async fn propose_checks_working_orders_and_uses_staging_cash_without_mutating_paper_db() {
    let db = Db::new("propose-working-and-cash");
    let paper_path = db.0.join("paper.db");
    let qpath = stockwise_engine::proposal_queue::path_beside(&paper_path);
    let paper = PaperBackplane::open(&paper_path).unwrap();
    let infy = inst("INFY.NS");
    let px_infy = Price::try_new(dec!(1500)).unwrap();

    // Verify staging cash view gives starting cash for missing INR without writing to paper.db.
    let risk = fixed(RiskLimits {
        max_order_notional: dec!(1_000_000),
        max_position_weight_pct: dec!(20),
        max_daily_loss: dec!(50_000),
        kill_switch_armed: false,
    });
    let mut broker = RunBroker::new(
        paper,
        risk,
        Currency::INR,
        "run-1".into(),
        ("sma-cross", db.pauses()),
        false,
    );
    broker.propose_queue = Some(qpath.clone());
    broker.staging_cash = StartingCash::default();
    broker.trading = true;
    broker.prices.insert(infy.clone(), px_infy);
    let now_ns = at("2026-12-18T10:00:00Z");
    broker.staged_at_ns = Some(now_ns);

    // 10 shares @ 1500 = 15,000 INR = 15% of default 100,000 INR -> allowed (would fail at 0 equity).
    let first_intent = OrderIntent::Submit {
        client_order_id: "ord-1".into(),
        instrument: infy.clone(),
        side: Side::Buy,
        qty: Qty::new(dec!(10)),
        order_type: OrderType::Market,
        tif: TimeInForce::Day,
    };
    broker.submit(&first_intent, now_ns).unwrap();
    assert!(broker.paper.ledger().cash.is_empty());

    let ro = stockwise_engine::ProposalQueue::open_read_only(&qpath)
        .unwrap()
        .unwrap();
    let p1 = ro.get_read_only("prop-1", now_ns + 1).unwrap().unwrap();
    assert_eq!(p1.risk_verdict, stockwise_engine::RiskVerdict::Allowed);

    // Now seed INR cash + a working buy order of 10 INFY.NS in paper.db; staging another 10
    // reaches 30% > 20% limit and must be flagged as rejected via check_order_with_working.
    broker.paper.begin_currency(Currency::INR).unwrap();
    let resting = OrderIntent::Submit {
        client_order_id: "working-1".into(),
        instrument: infy.clone(),
        side: Side::Buy,
        qty: Qty::new(dec!(10)),
        order_type: OrderType::Limit {
            price: Price::try_new(dec!(1400)).unwrap(),
        },
        tif: TimeInForce::Gtc,
    };
    let mut marks = BTreeMap::new();
    marks.insert(infy.clone(), px_infy);
    broker
        .paper
        .execute_order_with_marks(
            &resting,
            px_infy,
            Currency::INR,
            &CostModel::none(),
            &broker.risk.gate(),
            &marks,
        )
        .unwrap();
    let second_intent = OrderIntent::Submit {
        client_order_id: "ord-2".into(),
        instrument: infy,
        side: Side::Buy,
        qty: Qty::new(dec!(11)),
        order_type: OrderType::Market,
        tif: TimeInForce::Day,
    };
    broker.submit(&second_intent, now_ns + 2).unwrap();
    let p2 = ro.get_read_only("prop-2", now_ns + 3).unwrap().unwrap();
    assert!(
        matches!(
            p2.risk_verdict,
            stockwise_engine::RiskVerdict::Rejected { .. }
        ),
        "expected working order to trigger weight limit rejection, got {:?}",
        p2.risk_verdict
    );
}

#[tokio::test]
async fn submit_keeps_committed_order_when_signal_write_fails() {
    let db = Db::new("signal-write-fails");
    let paper_path = db.0.join("paper.db");
    let mut paper = PaperBackplane::open(&paper_path).unwrap();
    paper.begin_currency(Currency::USD).unwrap();
    {
        let conn = rusqlite::Connection::open(&paper_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS order_signals (
                client_order_id TEXT PRIMARY KEY,
                signal_ns       INTEGER NOT NULL
            );
            CREATE TRIGGER fail_order_signal_insert
            BEFORE INSERT ON order_signals
            BEGIN
                SELECT RAISE(ABORT, 'signal table locked');
            END;",
        )
        .unwrap();
    }

    let aapl = inst(AAPL);
    let px = Price::try_new(dec!(100)).unwrap();
    let mut broker = RunBroker::new(
        paper,
        fixed(limits()),
        Currency::USD,
        "run-1".into(),
        ("level", db.pauses()),
        false,
    );
    broker.trading = true;
    broker.prices.insert(aapl.clone(), px);

    let intent = OrderIntent::Submit {
        client_order_id: "ord-1".into(),
        instrument: aapl,
        side: Side::Buy,
        qty: Qty::new(dec!(1)),
        order_type: OrderType::Market,
        tif: TimeInForce::Day,
    };
    let events = broker.submit(&intent, at("2026-12-18T15:00:00Z")).unwrap();
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(
        matches!(
            &events[0],
            ExecutionEvent::Accepted {
                client_order_id,
                ..
            } if client_order_id == "ord-1"
        ),
        "{events:?}"
    );
    assert_eq!(broker.paper.open_orders().unwrap().len(), 1);
    assert!(broker.paper.order_signals().unwrap().is_empty());
    assert!(
        broker
            .risk_notes
            .iter()
            .any(|note| note.contains("warning:") && note.contains("signal time")),
        "{:?}",
        broker.risk_notes
    );
}

#[path = "run_once_tests.rs"]
mod once_tests;

#[path = "run_rename_open_tests.rs"]
mod renamed_meanwhile;

#[path = "run_loop_compare_tests.rs"]
mod compared;

#[path = "run_propose_tests.rs"]
mod propose_tests;
