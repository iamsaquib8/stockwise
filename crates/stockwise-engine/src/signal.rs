//! What a rule says about one share today, read from the end of a replay.

use crate::benchmark::{Assessment, assess};
use crate::costs::PriceList;
use crate::dividends::DividendSet;
use crate::earnings::{DEFAULT_BADGE_DAYS, EarningsBlock};
use crate::extension::extension;
use crate::reason::Reasons;
use crate::replay::{ReplayConfig, ReplayResult, run_replay_after};
use crate::sim::{FillTiming, OpenOrder};
use crate::strategy::{HeldOff, Strategy, StrategyContext};
use crate::toml_strategy::TomlStrategySpec;
use crate::validation::{cold_symbols, period_count, split_warmup};
use crate::volume::FillModel;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::Serialize;
use std::collections::BTreeSet;
use stockwise_bus::EventEnvelope;
use stockwise_types::{
    Bar, ExecutionEvent, InstrumentId, MarketEvent, Money, OrderIntent, RiskLimits, Side,
};

/// Fewer closed trades than this are too few to judge a rule by.
pub const MIN_TRADES: usize = 20;
/// Bars a share needs beyond the warm-up to be tested at all.
const MIN_BARS_AFTER_WARMUP: usize = 20;
/// Tested days below which there is nothing to judge, as `backtest` has it.
const MIN_TESTED_BARS: usize = 5;
/// A share whose first bar opens this soon after the start has the whole period. Markets close for
/// weekends and holidays.
const START_SLACK_NS: i64 = 10 * 86_400 * 1_000_000_000;
/// A larger account would meet the limits of [`no_limits`], and refused orders read like OUT.
const MAX_ACCOUNT: Decimal = dec!(1_000_000_000_000);
/// When more than this much of what a rule wanted to buy did not fill, its record cannot be compared with
/// holding, which is bought whole.
const MAX_UNFILLED_PCT: Decimal = dec!(10);

/// What to know about a rule with `max_positions`.
const ALONE: &str = "each share is looked at alone, so `max_positions` is not counted: your rule may have no room \
                     for it";

/// What to know about a rule with `max_drawdown_pct`.
const UNLIMITED: &str =
    "`max_drawdown_pct` is not counted here: `run` and `backtest` stop buying after such a loss";

/// What the rule says about one share after its last finished day.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum Answer {
    /// A buy waits for the next price.
    Enter,
    /// The rule bought earlier and has not sold.
    Hold,
    /// A sale of the holding waits for the next price.
    Exit,
    /// No holding and no buy.
    Out,
    /// There is no answer, for this reason.
    NoAnswer(String),
}

impl Answer {
    /// The word the user reads.
    #[must_use]
    pub const fn word(&self) -> &'static str {
        match self {
            Self::Enter => "ENTER",
            Self::Hold => "HOLD",
            Self::Exit => "EXIT",
            Self::Out => "OUT",
            Self::NoAnswer(_) => "NO ANSWER",
        }
    }

    /// The word for programs, in JSON and in the signal log.
    #[must_use]
    pub const fn key(&self) -> &'static str {
        match self {
            Self::Enter => "enter",
            Self::Hold => "hold",
            Self::Exit => "exit",
            Self::Out => "out",
            Self::NoAnswer(_) => "no_answer",
        }
    }

    /// The signal with this [`Self::key`]. NO ANSWER is none.
    #[must_use]
    pub fn from_key(key: &str) -> Option<Self> {
        [Self::Enter, Self::Hold, Self::Exit, Self::Out]
            .into_iter()
            .find(|answer| answer.key() == key)
    }
}

/// Passes everything on to `inner` and remembers what it ordered on the newest event.
pub struct LastDay {
    inner: Box<dyn Strategy>,
    ordered: BTreeSet<String>,
    refused: Option<String>,
}

impl LastDay {
    /// Watch the orders of `inner`.
    #[must_use]
    pub fn new(inner: Box<dyn Strategy>) -> Self {
        Self {
            inner,
            ordered: BTreeSet::new(),
            refused: None,
        }
    }
}

// `loss_limit` is not passed on: a signal says what the rule says today, whatever it lost before.
impl Strategy for LastDay {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let intents = self.inner.on_event(env, ctx);
        self.ordered = intents
            .iter()
            .map(|intent| intent.client_order_id().to_string())
            .collect();
        self.refused = None;
        intents
    }

    fn reasons(&self) -> Reasons {
        self.inner.reasons()
    }

    fn on_bars_end(
        &mut self,
        now_ns: i64,
        waiting: &[OpenOrder],
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let intents = self.inner.on_bars_end(now_ns, waiting, ctx);
        let ids = intents.iter().map(|i| i.client_order_id().to_string());
        self.ordered.extend(ids);
        intents
    }

    fn on_execution(&mut self, env: &EventEnvelope<ExecutionEvent>, ctx: &StrategyContext<'_>) {
        if let ExecutionEvent::Rejected {
            client_order_id,
            reason,
        } = &env.payload
            && self.ordered.contains(client_order_id)
        {
            self.refused = Some(reason.clone());
        }
        self.inner.on_execution(env, ctx);
    }

    fn set_order_prefix(&mut self, prefix: &str) {
        self.inner.set_order_prefix(prefix);
    }

    fn bars_to_wait(&self, instrument: &InstrumentId) -> Option<usize> {
        self.inner.bars_to_wait(instrument)
    }

    fn held_off(&self, instrument: &InstrumentId) -> Option<HeldOff> {
        self.inner.held_off(instrument)
    }

    fn blocked_reason(&self, instrument: &InstrumentId) -> Option<String> {
        self.inner.blocked_reason(instrument)
    }

    fn earnings_blocks(&self) -> Vec<EarningsBlock> {
        self.inner.earnings_blocks()
    }

    fn warnings(&self) -> Vec<String> {
        self.inner.warnings()
    }

    fn left_out(&self) -> Vec<String> {
        self.inner.left_out()
    }

    fn clear_warnings(&mut self) {
        self.inner.clear_warnings();
    }
}

/// The answer after a replay of one share's `bars` through `last_day`, and the open time of the bar it
/// dates from: for ENTER and EXIT the one on which the waiting order was placed, for HOLD the one of
/// the first buy of the open position, and for OUT the one of the last sale. An order can wait for
/// days when little is traded. The open names the trading day, as a daily bar can close on the next
/// UTC day. `None` when the rule never traded, and for NO ANSWER.
///
/// Only for replays with [`FillTiming::NextOpen`](crate::sim::FillTiming::NextOpen): with fills at
/// the same close no order is ever left waiting.
#[must_use]
pub fn read_answer(
    last_day: &LastDay,
    result: &ReplayResult,
    bars: &[Bar],
) -> (Answer, Option<i64>) {
    let mut held = Decimal::ZERO;
    let (mut bought_ns, mut sold_ns) = (None, None);
    for fill in &result.fills {
        if fill.side == Side::Buy && held.is_zero() {
            bought_ns = Some(fill.ts_ns);
        } else if fill.side == Side::Sell {
            sold_ns = Some(fill.ts_ns);
        }
        held += fill.side.sign() * fill.fill_qty.as_decimal();
    }
    let placed_ns = |side| {
        let orders = result.open_orders.iter().filter(|order| order.side == side);
        orders.map(|order| order.placed_ns).min()
    };
    // An order is placed when the bar that decided it closes.
    let decided_ns = |placed_ns| {
        let bar = bars.iter().rfind(|bar| bar.close_ts_ns <= placed_ns);
        bar.map(|bar| bar.open_ts_ns)
    };
    if held > Decimal::ZERO {
        match placed_ns(Side::Sell) {
            Some(placed_ns) => (Answer::Exit, decided_ns(placed_ns)),
            None => (Answer::Hold, bought_ns),
        }
    } else if let Some(placed_ns) = placed_ns(Side::Buy) {
        (Answer::Enter, decided_ns(placed_ns))
    } else if let Some(reason) = &last_day.refused {
        (Answer::NoAnswer(reason.clone()), None)
    } else {
        (Answer::Out, sold_ns)
    }
}

/// What a rule says about one share, and how it did on it.
#[derive(Debug, Clone)]
pub struct ShareSignal {
    /// The share, with what the price feed quotes it in.
    pub instrument: InstrumentId,
    /// What the rule says after `last_bar`.
    pub answer: Answer,
    /// Open of the bar the answer dates from, as [`read_answer`] gives it.
    pub since_ns: Option<i64>,
    /// While the rule waits after a sale (`wait_after_exit`): how many more days have to end until a signal
    /// to buy counts.
    pub waits: Option<usize>,
    /// While the rule holds nothing and buys nothing: the conditions on other symbols that are a reason for it.
    pub held_off: Option<HeldOff>,
    /// Explicit refusal reason when `avoid_earnings_days` suppressed an entry on the latest bar.
    pub blocked_reason: Option<String>,
    /// Upcoming earnings badge such as `"E: 3d"` when an earnings date is within the display horizon.
    pub earnings_badge: Option<String>,
    /// The last finished day.
    pub last_bar: Bar,
    /// How many ATRs its close is above the 50-day average, from [`extension`]. `None` when that is not known.
    pub extension: Option<f64>,
    /// Open time of the first tested bar.
    pub first_ns: i64,
    /// Whether the whole period asked for was there.
    pub full_period: bool,
    /// The replay of the rule on this share alone.
    pub result: ReplayResult,
    /// The replay compared with holding the share.
    pub assessment: Assessment,
}

impl ShareSignal {
    /// Points ahead of holding the share. `None` when the rule never traded.
    #[must_use]
    pub fn ahead_of_holding(&self) -> Option<f64> {
        let ahead = self.result.total_return_pct - self.assessment.buy_and_hold.total_return_pct;
        (!self.result.fills.is_empty()).then_some(ahead)
    }

    /// Percent of the value the rule wanted to buy that the volume of the bars did not let through.
    /// `None` when it tried to buy nothing.
    #[must_use]
    pub fn unfilled_buys_pct(&self) -> Option<Decimal> {
        let sum = |values: &mut dyn Iterator<Item = Decimal>| {
            values.fold(Decimal::ZERO, Decimal::saturating_add)
        };
        let bought = self.result.fills.iter().filter(|f| f.side == Side::Buy);
        let bought = sum(&mut bought.map(|f| {
            let price = f.fill_price.as_decimal();
            price.saturating_mul(f.fill_qty.as_decimal())
        }));
        let cut = self.result.volume.cut.iter();
        let unfilled = sum(&mut cut.filter(|c| c.side == Side::Buy).map(|c| {
            let missing = c.qty.as_decimal() - c.filled.as_decimal();
            c.price.as_decimal().saturating_mul(missing)
        }));
        unfilled
            .checked_div(bought.saturating_add(unfilled))?
            .checked_mul(Decimal::ONE_HUNDRED)
    }

    /// Whether too little is traded for this test: over 10% of what the rule wanted to buy did not fill.
    #[must_use]
    pub fn trades_too_little(&self) -> bool {
        self.unfilled_buys_pct()
            .is_some_and(|pct| pct > MAX_UNFILLED_PCT)
    }

    /// Whether the record can be compared with those of other shares.
    #[must_use]
    pub fn is_counted(&self) -> bool {
        self.full_period && !self.trades_too_little()
    }
}

/// Cash to test a share with: 100,000, or 100 times its highest price if that is more, so that
/// whole shares of an expensive one can be bought.
#[must_use]
pub fn account_for(tested: &[Bar]) -> Decimal {
    let high = tested.iter().map(|bar| bar.high.as_decimal()).max();
    high.map_or(Decimal::ZERO, |high| high.saturating_mul(dec!(100)))
        .max(dec!(100_000))
}

/// Limits that never bind up to [`MAX_ACCOUNT`]: a signal follows the rule alone, not `[risk]`.
fn no_limits() -> RiskLimits {
    RiskLimits {
        max_order_notional: dec!(1_000_000_000_000_000),
        max_position_weight_pct: dec!(1_000),
        max_daily_loss: dec!(1_000_000_000_000_000),
        kill_switch_armed: false,
    }
}

/// Replay `spec` on the daily `bars` of one share, sorted by time, with the whole account. The test
/// starts at `from_ns`, and the bars before it only warm the rule up. `index` holds the bars of the
/// market index, or says why there are none. `charges` are those of the user's broker, as in `backtest`.
///
/// `Err` holds the reason for NO ANSWER, such as too little history.
pub fn test_share(
    spec: &TomlStrategySpec,
    id: &InstrumentId,
    bars: Vec<Bar>,
    from_ns: i64,
    dividends: DividendSet,
    index: Result<Vec<Bar>, String>,
    charges: PriceList,
) -> Result<ShareSignal, String> {
    // Sized before the warm-up is counted, so that the size in the file changes nothing. The same goes for a
    // limit on the number of shares, as each is looked at alone.
    let mut spec = spec.clone().with_size("100%").map_err(|e| e.to_string())?;
    let limited = spec.leave_out_max_positions();
    // A stop that lasts would hide what the rule says today.
    let loss_limited = spec.max_drawdown_pct.take().is_some();
    let warmup = spec.warmup_bars();
    let needed = warmup.saturating_add(MIN_BARS_AFTER_WARMUP);
    let Some(first) = bars.first().filter(|_| bars.len() >= needed) else {
        return Err(format!(
            "too little history: {} days, needs {needed}",
            bars.len()
        ));
    };
    // The bars can name the unit of the price, which a typed id lacks.
    let instrument = first
        .instrument
        .unit()
        .map_or_else(|| id.clone(), |unit| id.clone().with_unit(unit));
    // A price of unknown currency must not be booked.
    let currency = instrument.quote_currency()?;
    let full_period = first.open_ts_ns <= from_ns.saturating_add(START_SLACK_NS);
    let extension = extension(&bars);
    let events = bars.into_iter().map(MarketEvent::Bar).collect();
    // A young share warms up on its own first bars.
    let (earlier, events) = split_warmup(events, full_period.then_some(from_ns), warmup);
    let tested: Vec<Bar> = events
        .iter()
        .filter_map(|event| match event {
            MarketEvent::Bar(bar) => Some(bar.clone()),
            _ => None,
        })
        .collect();
    let (Some(first), Some(last_bar)) = (tested.first(), tested.last()) else {
        return Err("no prices in the tested period".into());
    };
    if tested.len() < MIN_TESTED_BARS {
        return Err(format!(
            "too few days in the tested period: {}, needs {MIN_TESTED_BARS}",
            tested.len()
        ));
    }
    let account = account_for(&tested);
    if account > MAX_ACCOUNT {
        return Err("its price fell too far to test this rule with whole shares".into());
    }

    let config = ReplayConfig {
        initial_cash: Money::new(account, currency),
        cost_model: charges.for_instrument(&instrument),
        risk_limits: no_limits(),
        allow_short: false,
        fill_timing: FillTiming::NextOpen,
        fill_model: FillModel::default(),
        dividends,
    };
    let strategy = spec
        .build_warm(&earlier, config.initial_cash)
        .map_err(|e| e.to_string())?;
    let mut last_day = LastDay::new(strategy);
    let result =
        run_replay_after(&mut last_day, &earlier, &events, &config).map_err(|e| e.to_string())?;
    let mut assessment = assess(
        &result,
        &events,
        &config,
        index,
        warmup,
        period_count(&earlier),
        [last_day.warnings(), last_day.left_out()].concat(),
    )
    .map_err(|e| e.to_string())?;
    let cold = cold_symbols(&earlier, &events, warmup);
    assessment.warnings.extend(cold.iter().map(|(id, bars)| {
        format!(
            "the strategy needs {warmup} bars before its first signal and {id} has {bars} from before \
             the test, so its averages start cold and its signals can come late"
        )
    }));
    if limited {
        assessment.warnings.push(ALONE.into());
    }
    if loss_limited {
        assessment.warnings.push(UNLIMITED.into());
    }
    let (answer, since_ns) = read_answer(&last_day, &result, &tested);
    let waits = last_day.bars_to_wait(&instrument);
    let waits = waits.filter(|_| answer == Answer::Out);
    let held_off = last_day.held_off(&instrument);
    let held_off = held_off.filter(|_| answer == Answer::Out);
    let blocked_reason = last_day.blocked_reason(&instrument);
    let earnings_badge = spec.earnings.as_ref().and_then(|cal| {
        let date = stockwise_bus::holidays::exchange_date(&instrument, last_bar.open_ts_ns);
        cal.badge(&instrument, date, DEFAULT_BADGE_DAYS)
    });
    Ok(ShareSignal {
        // While it waits after a sale it would not buy anyway.
        held_off: held_off.map(|why| HeldOff {
            only: why.only && waits.is_none(),
            ..why
        }),
        blocked_reason,
        earnings_badge,
        waits,
        instrument,
        answer,
        since_ns,
        last_bar: last_bar.clone(),
        extension,
        first_ns: first.open_ts_ns,
        full_period,
        result,
        assessment,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::costs::CostModel;
    use crate::exits::TrailingStopStrategy;
    use crate::replay::run_replay;
    use crate::strategies::SmaCrossStrategy;
    use crate::strategy::{Strategy, StrategyContext};
    use rust_decimal::Decimal;
    use rust_decimal::prelude::FromPrimitive;
    use rust_decimal_macros::dec;
    use stockwise_bus::EventEnvelope;
    use stockwise_types::QuoteUnit;
    use stockwise_types::{
        Bar, Currency, MarketEvent, Money, OrderIntent, OrderType, Price, Qty, RiskLimits, Side,
        TimeInForce,
    };

    const DAY_NS: i64 = 86_400_000_000_000;
    const SESSION_NS: i64 = 6 * 3_600_000_000_000;

    /// Daily bars that open and close at the same price.
    fn daily(closes: &[Decimal]) -> Vec<Bar> {
        closes
            .iter()
            .zip(1..)
            .map(|(&close, day)| {
                let price = Price::try_new(close).unwrap();
                Bar {
                    instrument: "ALPACA:AAPL".parse().unwrap(),
                    open_ts_ns: day * DAY_NS,
                    close_ts_ns: day * DAY_NS + SESSION_NS,
                    open: price,
                    high: price,
                    low: price,
                    close: price,
                    volume: dec!(1000000),
                }
            })
            .collect()
    }

    /// Buys on day 5, and crosses down on day 8.
    fn round_trip() -> Vec<Bar> {
        daily(&[100, 99, 98, 97, 110, 112, 114, 80, 79].map(Decimal::from))
    }

    fn cross(qty: Decimal) -> Box<dyn Strategy> {
        Box::new(SmaCrossStrategy::new("sma", 2, 3, Qty::new(qty)))
    }

    fn cfg(kill_switch_armed: bool) -> ReplayConfig {
        ReplayConfig {
            initial_cash: Money::new(dec!(100000), Currency::USD),
            cost_model: CostModel::none(),
            risk_limits: RiskLimits {
                max_order_notional: dec!(100000),
                max_position_weight_pct: dec!(100),
                max_daily_loss: dec!(100000),
                kill_switch_armed,
            },
            allow_short: false,
            fill_timing: crate::sim::FillTiming::default(),
            fill_model: crate::FillModel::default(),
            dividends: Default::default(),
        }
    }

    fn replay_with(
        inner: Box<dyn Strategy>,
        bars: &[Bar],
        cfg: &ReplayConfig,
    ) -> (LastDay, ReplayResult) {
        let events: Vec<_> = bars.iter().cloned().map(MarketEvent::Bar).collect();
        let mut last_day = LastDay::new(inner);
        let result = run_replay(&mut last_day, &events, cfg).unwrap();
        (last_day, result)
    }

    fn answer_of(inner: Box<dyn Strategy>, bars: &[Bar]) -> (Answer, Option<i64>) {
        let (last_day, result) = replay_with(inner, bars, &cfg(false));
        read_answer(&last_day, &result, bars)
    }

    /// Orders a buy on every bar.
    struct BuyAlways(u64);

    impl Strategy for BuyAlways {
        fn name(&self) -> &str {
            "always"
        }

        fn on_event(
            &mut self,
            env: &EventEnvelope<MarketEvent>,
            _ctx: &StrategyContext<'_>,
        ) -> Vec<OrderIntent> {
            self.0 += 1;
            vec![OrderIntent::Submit {
                client_order_id: format!("always-{}", self.0),
                instrument: env.payload.instrument().clone(),
                side: Side::Buy,
                qty: Qty::new(dec!(1)),
                order_type: OrderType::Market,
                tif: TimeInForce::Ioc,
            }]
        }
    }

    #[test]
    fn a_buy_on_the_last_day_is_enter_and_the_day_after_is_hold() {
        let bars = round_trip();
        assert_eq!(answer_of(cross(dec!(10)), &bars[..4]), (Answer::Out, None));
        assert_eq!(
            answer_of(cross(dec!(10)), &bars[..5]),
            (Answer::Enter, Some(bars[4].open_ts_ns))
        );
        // The position keeps the date of the bar it was bought on.
        for n in [6, 7] {
            assert_eq!(
                answer_of(cross(dec!(10)), &bars[..n]),
                (Answer::Hold, Some(bars[5].open_ts_ns))
            );
        }
    }

    #[test]
    fn a_bar_that_closes_on_the_next_utc_day_dates_by_its_open() {
        let mut bars = round_trip();
        bars[4].close_ts_ns = bars[4].open_ts_ns + DAY_NS;
        assert_eq!(
            answer_of(cross(dec!(10)), &bars[..5]),
            (Answer::Enter, Some(bars[4].open_ts_ns))
        );
    }

    #[test]
    fn a_sell_on_the_last_day_is_exit_and_the_day_after_is_out() {
        let bars = round_trip();
        assert_eq!(
            answer_of(cross(dec!(10)), &bars[..8]),
            (Answer::Exit, Some(bars[7].open_ts_ns))
        );
        assert_eq!(
            answer_of(cross(dec!(10)), &bars),
            (Answer::Out, Some(bars[8].open_ts_ns))
        );
    }

    #[test]
    fn an_exit_that_the_volume_spreads_over_days_stays_exit() {
        let mut bars = daily(&[100, 99, 98, 97, 110, 112, 114, 80, 79, 78].map(Decimal::from));
        for bar in &mut bars[8..] {
            bar.volume = dec!(100); // 10 of the 30 may trade each day
        }
        for n in [9, 10] {
            let (last_day, result) = replay_with(cross(dec!(30)), &bars[..n], &cfg(false));
            assert_eq!(result.fills.last().unwrap().fill_qty.as_decimal(), dec!(10));
            assert_eq!(
                read_answer(&last_day, &result, &bars[..n]),
                (Answer::Exit, Some(bars[7].open_ts_ns)),
                "day {n}"
            );
        }
    }

    #[test]
    fn a_buy_that_waits_over_a_day_without_trades_keeps_its_date() {
        // Signal on day 5. Nothing trades on days 6 and 7, and Yahoo's bars can end a day late.
        let mut bars = daily(&[100, 99, 98, 97, 110, 110, 110].map(Decimal::from));
        for bar in &mut bars {
            bar.close_ts_ns = bar.open_ts_ns + DAY_NS;
        }
        for bar in &mut bars[5..] {
            bar.volume = Decimal::ZERO;
        }
        for n in 5..=7 {
            assert_eq!(
                answer_of(cross(dec!(10)), &bars[..n]),
                (Answer::Enter, Some(bars[4].open_ts_ns)),
                "day {n}"
            );
        }
    }

    #[test]
    fn a_trailing_stop_on_the_last_day_is_exit() {
        // The averages still point up at 133, which is below the stop at 150 less 10%.
        let bars = daily(&[100, 99, 98, 97, 110, 130, 140, 150, 133].map(Decimal::from));
        assert_eq!(answer_of(cross(dec!(10)), &bars).0, Answer::Hold);
        let stopped = TrailingStopStrategy::new(cross(dec!(10)), Some(dec!(10)), None);
        assert_eq!(answer_of(Box::new(stopped), &bars).0, Answer::Exit);
    }

    #[test]
    fn a_second_buy_while_holding_is_hold() {
        let bars = round_trip();
        let (last_day, result) = replay_with(Box::new(BuyAlways(0)), &bars[..4], &cfg(false));
        assert_eq!(result.open_orders.len(), 1);
        assert_eq!(
            read_answer(&last_day, &result, &bars[..4]),
            (Answer::Hold, Some(bars[1].open_ts_ns))
        );
    }

    #[test]
    fn a_refused_order_is_no_answer() {
        let bars = round_trip();
        let (last_day, result) = replay_with(cross(dec!(10)), &bars[..5], &cfg(true));
        let (answer, since) = read_answer(&last_day, &result, &bars[..5]);
        assert_eq!(answer.word(), "NO ANSWER");
        assert!(
            matches!(&answer, Answer::NoAnswer(why) if why.contains("kill switch")),
            "{answer:?}"
        );
        assert_eq!(since, None);
        // A refusal on an earlier day says nothing about today.
        let (last_day, result) = replay_with(cross(dec!(10)), &bars[..6], &cfg(true));
        assert_eq!(
            read_answer(&last_day, &result, &bars[..6]),
            (Answer::Out, None)
        );
    }

    #[test]
    fn answers_have_their_words() {
        let words =
            [Answer::Enter, Answer::Hold, Answer::Exit, Answer::Out].map(|answer| answer.word());
        assert_eq!(words, ["ENTER", "HOLD", "EXIT", "OUT"]);
        for answer in [Answer::Enter, Answer::Hold, Answer::Exit, Answer::Out] {
            assert_eq!(Answer::from_key(answer.key()), Some(answer));
        }
        assert_eq!(Answer::from_key("no_answer"), None);
    }

    #[test]
    fn no_look_at_the_future() {
        let closes: Vec<_> = (0..300)
            .map(|n| {
                let close = 100.0 + 10.0 * (f64::from(n) / 9.0).sin();
                Decimal::from_f64(close).unwrap().round_dp(2)
            })
            .collect();
        let bars = daily(&closes);
        let full = replay_with(cross(dec!(10)), &bars, &cfg(false)).1;
        let (mut enters, mut exits) = (0, 0);
        for n in 30..bars.len() - 1 {
            let answer = answer_of(cross(dec!(10)), &bars[..n]).0;
            let next = bars[n].open_ts_ns; // a fill at the next open carries this time
            let filled = |side| full.fills.iter().any(|f| f.side == side && f.ts_ns == next);
            assert_eq!(answer == Answer::Enter, filled(Side::Buy), "day {n}");
            assert_eq!(answer == Answer::Exit, filled(Side::Sell), "day {n}");
            enters += u32::from(answer == Answer::Enter);
            exits += u32::from(answer == Answer::Exit);
        }
        assert!(enters > 2 && exits > 2, "{enters} {exits}");
    }

    fn spec(body: &str) -> TomlStrategySpec {
        toml::from_str(&format!("name = 't'\norder_qty = '1'\n{body}")).unwrap()
    }

    fn quick_cross() -> TomlStrategySpec {
        spec("kind = 'sma_cross'\nfast = 2\nslow = 3")
    }

    fn share(spec: &TomlStrategySpec, bars: Vec<Bar>, from_ns: i64) -> Result<ShareSignal, String> {
        let id = bars[0].instrument.clone();
        let index = Err("no index".to_string());
        test_share(
            spec,
            &id,
            bars,
            from_ns,
            DividendSet::default(),
            index,
            PriceList::Usual,
        )
    }

    /// 40 days of waves around 100, which a quick cross trades several times.
    fn waves(days: u32) -> Vec<Bar> {
        let closes: Vec<_> = (0..days)
            .map(|n| {
                let close = 100.0 + 10.0 * (f64::from(n) / 3.0).sin();
                Decimal::from_f64(close).unwrap().round_dp(2)
            })
            .collect();
        daily(&closes)
    }

    /// The whole test of `signal check`, for each day of a history and for each kind of rule.
    #[test]
    fn every_signal_is_what_the_full_test_did_next() {
        let closes: Vec<_> = (0..260)
            .map(|n| {
                let n = f64::from(n);
                let close = 100.0 + 0.05 * n + 9.0 * (n / 7.0).sin() + 4.0 * (n / 2.3).cos();
                Decimal::from_f64(close).unwrap().round_dp(2)
            })
            .collect();
        let bars = daily(&closes);
        let from_ns = bars[30].open_ts_ns;
        for (body, stops) in [
            ("kind = 'sma_cross'\nfast = 3\nslow = 8", false),
            (
                "kind = 'sma_cross'\nfast = 3\nslow = 8\ntrailing_stop_pct = '3'",
                true,
            ),
            ("kind = 'rsi_reversion'\nperiod = 5", false),
            (
                "kind = 'breakout'\nlookback = 6\natr_stop_mult = 1.5\natr_period = 5",
                true,
            ),
            (
                "kind = 'rules'\nentry = ['close > sma(10)']\nexit = ['close < sma(5)']\n\
                 exit_after_bars = 4",
                true,
            ),
        ] {
            let spec = spec(body);
            let full = share(&spec, bars.clone(), from_ns).unwrap().result.fills;
            let mut counts = [0; 4];
            for n in 36..bars.len() {
                let signal = share(&spec, bars[..n].to_vec(), from_ns).unwrap();
                let next = full.iter().filter(|f| f.ts_ns == bars[n].open_ts_ns);
                let next: Vec<Side> = next.map(|f| f.side).collect();
                let earlier = full.iter().filter(|f| f.ts_ns < bars[n].open_ts_ns);
                let held: Decimal = earlier
                    .map(|f| f.side.sign() * f.fill_qty.as_decimal())
                    .sum();
                let (want, count) = match (held > Decimal::ZERO, next.as_slice()) {
                    (false, [Side::Buy]) => (Answer::Enter, 0),
                    (true, []) => (Answer::Hold, 1),
                    (true, [Side::Sell]) => (Answer::Exit, 2),
                    (false, []) => (Answer::Out, 3),
                    other => panic!("{body}: day {n}: {other:?}"),
                };
                assert_eq!(signal.answer, want, "{body}: day {n}");
                counts[count] += 1;
            }
            assert!(counts.iter().all(|n| *n > 2), "{body}: {counts:?}");
            // The stops decided something, or this would test the plain rule again.
            let plain = body.split("\ntrailing").next().unwrap();
            let plain = plain.split("\natr").next().unwrap();
            let plain = plain.split("\nexit_after").next().unwrap();
            let plain = share(&self::spec(plain), bars.clone(), from_ns).unwrap();
            assert_eq!(plain.result.fills != full, stops, "{body}");
        }
    }

    #[test]
    fn the_account_grows_with_the_price() {
        assert_eq!(account_for(&daily(&[dec!(900), dec!(800)])), dec!(100000));
        assert_eq!(
            account_for(&daily(&[dec!(900), dec!(150000)])),
            dec!(15000000)
        );
    }

    #[test]
    fn an_expensive_share_is_bought() {
        let mut closes = [
            150_000, 149_000, 148_000, 147_000, 165_000, 166_000, 120_000,
        ]
        .map(Decimal::from)
        .to_vec();
        closes.resize(30, dec!(119000));
        let signal = share(&quick_cross(), daily(&closes), 0).unwrap();
        assert!(signal.result.trades >= 1, "{:?}", signal.assessment);
        assert_eq!(signal.result.initial_cash.amount, dec!(16600000));
    }

    #[test]
    fn the_record_is_the_replay() {
        let bars = waves(60);
        let from_ns = bars[10].open_ts_ns;
        let spec = quick_cross();
        let signal = share(&spec, bars.clone(), from_ns).unwrap();

        let events: Vec<_> = bars.iter().cloned().map(MarketEvent::Bar).collect();
        let (earlier, tested) = split_warmup(events, Some(from_ns), 3);
        let config = ReplayConfig {
            initial_cash: Money::new(dec!(100000), Currency::USD),
            cost_model: CostModel::us_zero(),
            risk_limits: RiskLimits {
                max_order_notional: dec!(1000000000000000),
                max_position_weight_pct: dec!(1000),
                max_daily_loss: dec!(1000000000000000),
                kill_switch_armed: false,
            },
            allow_short: false,
            fill_timing: FillTiming::NextOpen,
            fill_model: FillModel::default(),
            dividends: DividendSet::default(),
        };
        let sized = spec.with_size("100%").unwrap();
        let mut strategy = sized.build_warm(&earlier, config.initial_cash).unwrap();
        let replay = run_replay_after(strategy.as_mut(), &earlier, &tested, &config).unwrap();

        assert!(replay.trades > 1);
        assert_eq!(signal.result.total_return_pct, replay.total_return_pct);
        assert_eq!(signal.result.trades, replay.trades);
        assert_eq!(signal.result.fills, replay.fills);
        assert_eq!(signal.first_ns, from_ns);
        assert!(signal.full_period);
        assert_eq!(signal.last_bar, *bars.last().unwrap());
        assert_eq!(
            signal.ahead_of_holding(),
            Some(replay.total_return_pct - signal.assessment.buy_and_hold.total_return_pct)
        );
    }

    #[test]
    fn a_rule_that_never_traded_is_not_ahead() {
        let closes: Vec<_> = (0..40).map(|n| Decimal::from(200 - n)).collect();
        let signal = share(&quick_cross(), daily(&closes), 0).unwrap();
        assert_eq!(signal.answer, Answer::Out);
        assert_eq!(signal.since_ns, None);
        assert_eq!(signal.ahead_of_holding(), None);
        assert!(signal.assessment.no_trades_reason.is_some());
    }

    #[test]
    fn a_young_share_is_marked() {
        let bars = waves(200);
        let from_ns = bars[0].open_ts_ns - 400 * DAY_NS;
        let spec = spec("kind = 'sma_cross'");
        let signal = share(&spec, bars.clone(), from_ns).unwrap();
        assert!(!signal.full_period);
        // It warms up on its own first bars.
        assert_eq!(signal.first_ns, bars[30].open_ts_ns);
    }

    #[test]
    fn a_period_that_starts_within_ten_days_is_whole() {
        let bars = waves(40);
        let first = bars[0].open_ts_ns;
        for (days, whole) in [(10, true), (11, false)] {
            let from_ns = first - days * DAY_NS;
            let signal = share(&quick_cross(), bars.clone(), from_ns).unwrap();
            assert_eq!(signal.full_period, whole, "{days}");
        }
    }

    #[test]
    fn too_little_history_is_a_reason() {
        let err = share(&spec("kind = 'sma_cross'\nslow = 30"), waves(25), 0).unwrap_err();
        assert_eq!(err, "too little history: 25 days, needs 50");
    }

    #[test]
    fn no_prices_in_the_period_is_a_reason() {
        let err = share(&quick_cross(), waves(40), 100 * DAY_NS).unwrap_err();
        assert_eq!(err, "no prices in the tested period");
    }

    #[test]
    fn the_size_in_the_file_does_not_change_the_test() {
        // A size from the risk would wait for the ATR, but the test buys with the whole account.
        let body = "name = 't'\nkind = 'sma_cross'\nfast = 2\nslow = 3\natr_stop_mult = 3.0\n\
                    atr_period = 100\nrisk_per_trade = '1%'";
        let bars = waves(40);
        let by_risk = share(&toml::from_str(body).unwrap(), bars.clone(), 0).unwrap();
        let by_qty =
            spec("kind = 'sma_cross'\nfast = 2\nslow = 3\natr_stop_mult = 3.0\natr_period = 100");
        assert_eq!(
            by_risk.result.fills,
            share(&by_qty, bars, 0).unwrap().result.fills
        );
    }

    #[test]
    fn a_share_of_unknown_currency_is_not_booked() {
        let mut bars = waves(40);
        let id: InstrumentId = "VOD.L".parse().unwrap();
        for bar in &mut bars {
            bar.instrument = id.clone();
        }
        let err = share(&quick_cross(), bars.clone(), 0).unwrap_err();
        assert_eq!(err, id.quote_currency().unwrap_err());

        let pence = QuoteUnit::from_feed("GBp").unwrap();
        for bar in &mut bars {
            bar.instrument = id.clone().with_unit(pence);
        }
        let signal = share(&quick_cross(), bars, 0).unwrap();
        assert_eq!(signal.result.initial_cash.currency.code(), "GBP");
    }

    #[test]
    fn fewer_than_five_tested_days_is_a_reason() {
        let bars = waves(60);
        let err = share(&quick_cross(), bars.clone(), bars[56].open_ts_ns).unwrap_err();
        assert_eq!(err, "too few days in the tested period: 4, needs 5");
        let signal = share(&quick_cross(), bars.clone(), bars[55].open_ts_ns).unwrap();
        assert_eq!(signal.first_ns, bars[55].open_ts_ns);
    }

    #[test]
    fn a_share_that_fell_too_far_is_a_reason() {
        // 100 times the first price is more than the limits that must never bind.
        let mut closes = vec![dec!(200_000_000_000_000), dec!(5_000_000_000), dec!(9)];
        closes.resize(40, dec!(5));
        let why = "its price fell too far to test this rule with whole shares";
        let err = share(&quick_cross(), daily(&closes), 0).unwrap_err();
        assert_eq!(err, why);
        for (high, tested) in [(dec!(10_000_000_000), true), (dec!(10_000_000_001), false)] {
            closes[0] = high;
            let signal = share(&quick_cross(), daily(&closes), 0);
            assert_eq!(signal.is_ok(), tested, "{high}");
        }
    }

    #[test]
    fn what_a_thin_market_did_not_sell_is_counted() {
        let traded = |volume: Decimal| {
            let mut bars = waves(60);
            for bar in &mut bars {
                bar.volume = volume;
            }
            share(&quick_cross(), bars, 0).unwrap()
        };
        let whole = traded(dec!(1_000_000));
        assert!(whole.result.volume.cut.is_empty());
        assert_eq!(whole.unfilled_buys_pct(), Some(Decimal::ZERO));
        assert!(whole.is_counted());

        // Of about 900 shares, 100 can be bought on a day.
        let thin = traded(dec!(1_000));
        let pct = thin.unfilled_buys_pct().unwrap();
        assert!(pct > dec!(85) && pct < dec!(92), "{pct}");
        assert!(thin.full_period && !thin.is_counted());

        // Counted by value, over all buys: a tenth may be missing, but not more.
        let of_100 = |unfilled: Decimal| {
            let mut signal = whole.clone();
            let mut buy = whole.result.fills[0].clone();
            assert_eq!(buy.side, Side::Buy);
            buy.fill_qty = Qty::new(dec!(100) - unfilled);
            buy.fill_price = Price::try_new(dec!(2)).unwrap();
            signal.result.fills = vec![buy];
            let mut cut = thin.result.volume.cut[0].clone();
            assert_eq!(cut.side, Side::Buy);
            cut.qty = Qty::new(dec!(50));
            cut.filled = Qty::new(dec!(50) - unfilled);
            cut.price = Price::try_new(dec!(2)).unwrap();
            let sale = crate::volume::CutOrder {
                side: Side::Sell,
                ..cut.clone()
            };
            signal.result.volume.cut = vec![cut, sale];
            signal
        };
        assert_eq!(of_100(dec!(10)).unfilled_buys_pct(), Some(dec!(10)));
        assert!(of_100(dec!(10)).is_counted());
        assert!(!of_100(dec!(11)).is_counted());
        let young = ShareSignal {
            full_period: false,
            ..whole
        };
        assert!(!young.is_counted());
    }

    /// A stop that lasts would answer OUT for years, and nobody would know why.
    #[test]
    fn a_limit_on_losses_changes_no_signal_and_is_named() {
        let plain = TomlStrategySpec::from_toml(
            "name = 'x'\nkind = 'rules'\norder_qty = '1'\nentry = ['close > sma(3)']\nexit = ['close < sma(3)']",
        )
        .unwrap();
        let limited = TomlStrategySpec {
            max_drawdown_pct: Some("0.1".into()),
            ..plain.clone()
        };
        for days in 60..80 {
            let [free, stopped] =
                [&plain, &limited].map(|spec| share(spec, waves(days), 0).unwrap());
            assert!(free.result.fills.len() > 3);
            assert_eq!(free.result.fills, stopped.result.fills);
            assert_eq!(
                (&free.answer, free.since_ns),
                (&stopped.answer, stopped.since_ns)
            );
            let said = |share: &ShareSignal| {
                let warnings = share.assessment.warnings.iter();
                warnings.filter(|w| w.contains("max_drawdown_pct")).count()
            };
            assert_eq!((said(&free), said(&stopped)), (0, 1));
        }
    }
}
