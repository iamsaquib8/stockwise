//! What a rule says about one share today, read from the end of a replay.

use crate::replay::ReplayResult;
use crate::strategy::{Strategy, StrategyContext};
use rust_decimal::Decimal;
use serde::Serialize;
use std::collections::BTreeSet;
use stockwise_bus::EventEnvelope;
use stockwise_types::{Bar, ExecutionEvent, MarketEvent, OrderIntent, Side};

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

    fn warnings(&self) -> Vec<String> {
        self.inner.warnings()
    }

    fn clear_warnings(&mut self) {
        self.inner.clear_warnings();
    }
}

/// The answer after a replay of one share through `last_day`, and the open time of the bar it dates
/// from: `last_bar` for ENTER and EXIT, the bar of the first buy of the open position for HOLD, and of
/// the last sale for OUT. The open names the trading day, as a daily bar can close on the next UTC
/// day. `None` when the rule never traded, and for NO ANSWER.
#[must_use]
pub fn read_answer(
    last_day: &LastDay,
    result: &ReplayResult,
    last_bar: &Bar,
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
    let waits = |side| result.open_orders.iter().any(|order| order.side == side);
    let today = Some(last_bar.open_ts_ns);
    if held > Decimal::ZERO {
        if waits(Side::Sell) {
            (Answer::Exit, today)
        } else {
            (Answer::Hold, bought_ns)
        }
    } else if waits(Side::Buy) {
        (Answer::Enter, today)
    } else if let Some(reason) = &last_day.refused {
        (Answer::NoAnswer(reason.clone()), None)
    } else {
        (Answer::Out, sold_ns)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::costs::CostModel;
    use crate::exits::TrailingStopStrategy;
    use crate::replay::{ReplayConfig, ReplayResult, run_replay};
    use crate::strategies::SmaCrossStrategy;
    use crate::strategy::{Strategy, StrategyContext};
    use rust_decimal::Decimal;
    use rust_decimal::prelude::FromPrimitive;
    use rust_decimal_macros::dec;
    use stockwise_bus::EventEnvelope;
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
        read_answer(&last_day, &result, bars.last().unwrap())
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
                read_answer(&last_day, &result, &bars[n - 1]),
                (Answer::Exit, Some(bars[n - 1].open_ts_ns)),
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
            read_answer(&last_day, &result, &bars[3]),
            (Answer::Hold, Some(bars[1].open_ts_ns))
        );
    }

    #[test]
    fn a_refused_order_is_no_answer() {
        let bars = round_trip();
        let (last_day, result) = replay_with(cross(dec!(10)), &bars[..5], &cfg(true));
        let (answer, since) = read_answer(&last_day, &result, &bars[4]);
        assert_eq!(answer.word(), "NO ANSWER");
        assert!(
            matches!(&answer, Answer::NoAnswer(why) if why.contains("kill switch")),
            "{answer:?}"
        );
        assert_eq!(since, None);
        // A refusal on an earlier day says nothing about today.
        let (last_day, result) = replay_with(cross(dec!(10)), &bars[..6], &cfg(true));
        assert_eq!(
            read_answer(&last_day, &result, &bars[5]),
            (Answer::Out, None)
        );
    }

    #[test]
    fn answers_have_their_words() {
        let words =
            [Answer::Enter, Answer::Hold, Answer::Exit, Answer::Out].map(|answer| answer.word());
        assert_eq!(words, ["ENTER", "HOLD", "EXIT", "OUT"]);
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
}
