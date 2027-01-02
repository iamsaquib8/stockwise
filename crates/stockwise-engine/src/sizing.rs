//! Order sizes as a share of the account, or from the risk to the first stop.

use crate::earnings::EarningsBlock;
use crate::error::EngineError;
use crate::exits::AtrStop;
use crate::indicators::AtrState;
use crate::ledger::PortfolioLedger;
use crate::reason::Reasons;
use crate::short::Direction;
use crate::sim::OpenOrder;
use crate::strategies::event_high_low_close;
use crate::strategy::{HeldOff, MissedRebalance, Strategy, StrategyContext, saved_state};
use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::str::FromStr;
use stockwise_bus::{EventEnvelope, EventPriority, MonotonicSeq};
use stockwise_types::{
    Bar, Currency, ExecutionEvent, InstrumentId, MarketEvent, OrderIntent, Qty, Side, TimeInForce,
};

/// Shares or units a built-in strategy buys when no size is given.
pub const DEFAULT_ORDER_QTY: Decimal = Decimal::ONE;

/// Percent of free cash a sized buy never spends at the signal's close. The order fills at the next
/// open, so this pays for a gap up of about 5%, and for charges. After a larger gap the cash does not
/// pay for all of it, and the rest is refused.
pub const CASH_RESERVE_PCT: Decimal = dec!(5);

/// How [`SizedStrategy`] works out the quantity of a buy.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SizeRule {
    /// This percent of account equity.
    Equity(Decimal),
    /// A fall from the signal's close to the first stop loses this percent of account equity.
    Risk {
        /// Percent of equity to lose.
        risk_pct: Decimal,
        /// Stop distance in percent of the price.
        stop_pct: Option<Decimal>,
        /// Stop distance in ATRs. With both, the closer stop counts.
        atr: Option<AtrStop>,
    },
}

impl SizeRule {
    /// Largest share of equity, in percent, known before any price is seen.
    #[must_use]
    pub fn known_weight_pct(&self) -> Option<Decimal> {
        match *self {
            Self::Equity(pct) => Some(pct),
            Self::Risk {
                risk_pct, stop_pct, ..
            } => (risk_pct * Decimal::ONE_HUNDRED).checked_div(stop_pct?),
        }
    }
}

/// Parse a percentage such as `"25%"`: more than 0 and at most 100.
pub(crate) fn parse_pct(field: &str, raw: &str) -> Result<Decimal, String> {
    let number = raw
        .trim()
        .strip_suffix('%')
        .ok_or_else(|| format!("{field} must be a percentage such as \"25%\", got {raw:?}"))?;
    let pct = Decimal::from_str(number.trim())
        .map_err(|e| format!("{field} {raw:?} is not a percentage: {e}"))?;
    if pct <= Decimal::ZERO || pct > Decimal::ONE_HUNDRED {
        return Err(format!(
            "{field} must be above 0% and at most 100%, got {raw:?}"
        ));
    }
    Ok(pct)
}

/// A percentage that the user gave for `name`, such as `"25%"`: more than 0 and at most 100.
pub fn percentage(name: &'static str, raw: &str) -> Result<Decimal, EngineError> {
    parse_pct(name, raw).map_err(|detail| EngineError::InvalidParameter { name, detail })
}

/// The smallest quantity a buy is rounded to: a whole share, or 0.00000001 of a coin.
pub(crate) fn quantity_step(instrument: &InstrumentId) -> Decimal {
    if instrument.is_crypto_pair() {
        dec!(0.00000001)
    } else {
        Decimal::ONE
    }
}

/// A price for people: two decimals, or four digits when it is below 1.
fn readable(price: Decimal) -> Decimal {
    let rounded = if price < Decimal::ONE {
        price.round_sf(4).unwrap_or(price)
    } else {
        price.round_dp(2)
    };
    rounded.normalize()
}

/// Round down to what can be traded: whole shares, or 8 decimals of a coin.
pub(crate) fn round_down(instrument: &InstrumentId, qty: Decimal) -> Decimal {
    qty.trunc_with_scale(if instrument.is_crypto_pair() { 8 } else { 0 })
}

/// A buy that was sent but has not been answered yet, so its cash still looks free.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct InFlight {
    client_order_id: String,
    /// What the account puts before that id, with its dash.
    prefix: String,
    currency: Currency,
    qty: Decimal,
    notional: Decimal,
    /// How many fills the account had when the buy was sent.
    fills_before: usize,
    /// Whether nothing of it is left after its first fill, because the rest is cancelled or refused.
    one_fill: bool,
    /// It is a short sale, which needs security instead of cash.
    #[serde(default)]
    short: bool,
}

impl InFlight {
    /// How much of the buy can still fill. The strategy may hear of an answer only with the next bar of
    /// that instrument, which can end later than the one it decides on.
    ///
    /// Another run on the same account can have an order with the same id, but not the same `prefix`.
    fn left(&self, instrument: &InstrumentId, ledger: &PortfolioLedger) -> Decimal {
        let since = ledger.fills.get(self.fills_before..).unwrap_or_default();
        let own = since.iter().filter(|fill| {
            fill.client_order_id.strip_prefix(&self.prefix) == Some(self.client_order_id.as_str())
                && fill.instrument == *instrument
                && (fill.side == Side::Sell) == self.short
        });
        let filled: Decimal = own.map(|fill| fill.fill_qty.as_decimal()).sum();
        if self.one_fill && filled > Decimal::ZERO {
            return Decimal::ZERO;
        }
        (self.qty - filled).max(Decimal::ZERO)
    }

    /// What the rest of the buy is expected to cost.
    fn reserved(&self, instrument: &InstrumentId, ledger: &PortfolioLedger) -> Decimal {
        self.notional * (self.left(instrument, ledger) / self.qty)
    }
}

/// What [`SizedStrategy`] cannot work out again.
#[derive(Serialize, Deserialize)]
struct Saved {
    in_flight: BTreeMap<InstrumentId, InFlight>,
    inner: Option<Value>,
}

/// Wraps a strategy and sets the quantity of every buy from the account, or of every short sale with
/// [`Self::with_direction`].
///
/// - Equity is cash plus open positions at their last prices, in the instrument's currency, when
///   the signal comes.
/// - A buy never costs more than the free cash less [`CASH_RESERVE_PCT`], at the signal's price.
///   Buys sent for other instruments and not filled yet are not free cash.
/// - Quantities are rounded down. A buy of nothing is dropped, and [`Strategy::warnings`] says why.
/// - Short sales are worth no more than the account less what it owes already and [`CASH_RESERVE_PCT`].
/// - Orders that close a position pass through unchanged.
pub struct SizedStrategy {
    inner: Box<dyn Strategy>,
    rule: SizeRule,
    direction: Direction,
    atrs: BTreeMap<InstrumentId, AtrState>,
    in_flight: BTreeMap<InstrumentId, InFlight>,
    /// What the account puts before the order ids, with its dash. Empty in a backtest.
    order_prefix: String,
    warnings: BTreeMap<(InstrumentId, &'static str), String>,
}

impl SizedStrategy {
    /// Wrap `inner`, whose own buy quantities are ignored.
    #[must_use]
    pub fn new(inner: Box<dyn Strategy>, rule: SizeRule) -> Self {
        Self {
            inner,
            rule,
            direction: Direction::Long,
            atrs: BTreeMap::new(),
            in_flight: BTreeMap::new(),
            order_prefix: String::new(),
            warnings: BTreeMap::new(),
        }
    }

    /// Set the size of the orders that open positions this way.
    #[must_use]
    pub const fn with_direction(mut self, direction: Direction) -> Self {
        self.direction = direction;
        self
    }

    /// Quantity to buy and its notional, or the kind of problem and a sentence about it.
    fn quantity(
        &self,
        instrument: &InstrumentId,
        ctx: &StrategyContext<'_>,
    ) -> Result<(Decimal, InFlight), (&'static str, String)> {
        let currency = ctx.currency_of(instrument);
        let overflow = || ("overflow", "the size is too large to compute".to_string());
        let price = ctx
            .last_price(instrument)
            .map(|p| p.as_decimal())
            .filter(|p| *p > Decimal::ZERO)
            .ok_or_else(|| ("price", "there is no price yet".to_string()))?;
        let equity = ctx
            .equity(currency)
            .map_err(|e| ("equity", format!("account equity is unknown ({e})")))?;
        let share = |pct: Decimal| equity.checked_mul(pct)?.checked_div(Decimal::ONE_HUNDRED);

        let wanted = match self.rule {
            SizeRule::Equity(pct) => share(pct).and_then(|v| v.checked_div(price)),
            SizeRule::Risk {
                risk_pct,
                stop_pct,
                atr,
            } => {
                let by_pct = stop_pct.map(|pct| price * (pct / Decimal::ONE_HUNDRED));
                let by_atr = atr.and_then(|(mult, _)| {
                    Decimal::from_f64(mult * self.atrs.get(instrument)?.value()?)
                });
                let distance = by_pct
                    .into_iter()
                    .chain(by_atr)
                    .min()
                    .filter(|d| *d > Decimal::ZERO)
                    .ok_or_else(|| {
                        let why = "the stop distance is not known yet (ATR is warming up or zero)";
                        ("stop", why.to_string())
                    })?;
                share(risk_pct).and_then(|v| v.checked_div(distance))
            }
        }
        .ok_or_else(overflow)?;

        let promised: Decimal = self
            .in_flight
            .iter()
            .filter(|(_, b)| b.currency == currency)
            .map(|(id, b)| b.reserved(id, ctx.ledger))
            .sum();
        let free = match self.direction {
            Direction::Long => ctx.ledger.cash_balance(currency).amount,
            // The cash is security for the shares owed.
            Direction::Short => ctx
                .ledger
                .owed(currency, ctx.prices())
                .and_then(|owed| equity.checked_sub(owed))
                .ok_or_else(overflow)?,
        };
        let spendable =
            (free - promised) * (Decimal::ONE - CASH_RESERVE_PCT / Decimal::ONE_HUNDRED);
        let affordable = spendable.checked_div(price).ok_or_else(overflow)?;
        let qty = round_down(instrument, wanted.min(affordable));
        if qty <= Decimal::ZERO {
            let unit = if instrument.is_crypto_pair() {
                "the smallest quantity"
            } else {
                "one share"
            };
            return Err((
                "small",
                format!(
                    "the size is too small for {unit} at {} (equity {} {}, spendable cash {})",
                    readable(price),
                    equity.round_dp(2),
                    currency.code(),
                    spendable.max(Decimal::ZERO).round_dp(2)
                ),
            ));
        }
        let notional = qty.checked_mul(price).ok_or_else(overflow)?;
        let buy = InFlight {
            client_order_id: String::new(),
            prefix: self.order_prefix.clone(),
            currency,
            qty,
            notional,
            fills_before: ctx.ledger.fills.len(),
            one_fill: false,
            short: self.direction == Direction::Short,
        };
        Ok((qty, buy))
    }

    /// Set the quantity of each of `intents` that opens a position. One in `still_open` is left out, because an
    /// earlier order for it can still fill.
    fn sized(
        &mut self,
        intents: Vec<OrderIntent>,
        still_open: Option<&InstrumentId>,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let mut out = Vec::new();
        let entry = self.direction.entry();
        for mut intent in intents {
            if let OrderIntent::Submit {
                client_order_id,
                instrument,
                side,
                qty,
                tif,
                ..
            } = &mut intent
                && *side == entry
            {
                if still_open == Some(&*instrument) {
                    continue;
                }
                match self.quantity(instrument, ctx) {
                    Ok((sized, mut buy)) => {
                        *qty = Qty::new(sized);
                        buy.client_order_id.clone_from(client_order_id);
                        // One that closes a position goes on until it is closed.
                        buy.one_fill = matches!(tif, TimeInForce::Ioc | TimeInForce::Fok)
                            && self.direction.held(ctx, instrument) >= Decimal::ZERO;
                        self.in_flight.insert(instrument.clone(), buy);
                    }
                    Err((kind, why)) => {
                        self.warnings
                            .entry((instrument.clone(), kind))
                            .or_insert_with(|| {
                                let what = match self.direction {
                                    Direction::Long => "a buy signal",
                                    Direction::Short => "a signal to sell short",
                                };
                                format!("{instrument}: {what} gave no order: {why}")
                            });
                        continue;
                    }
                }
            }
            out.push(intent);
        }
        out
    }
}

impl Strategy for SizedStrategy {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let instrument = env.payload.instrument();
        // Market orders are answered by the next price of their own instrument at the latest, unless
        // nothing traded or the volume let only a part through.
        let nothing_traded = matches!(&env.payload, MarketEvent::Bar(bar)
            if bar.volume.is_zero() && bar.high == bar.low);
        let still_open = self.in_flight.get(instrument).is_some_and(|buy| {
            let left = buy.left(instrument, ctx.ledger);
            left > Decimal::ZERO && (nothing_traded || left < buy.qty)
        });
        if !still_open {
            self.in_flight.remove(instrument);
        }
        if let SizeRule::Risk {
            atr: Some((_, period)),
            ..
        } = self.rule
            && let Some((high, low, close)) = event_high_low_close(&env.payload)
            && let (Some(h), Some(l), Some(c)) = (high.to_f64(), low.to_f64(), close.to_f64())
        {
            self.atrs
                .entry(instrument.clone())
                .or_insert_with(|| AtrState::new(period))
                .update(h, l, c);
        }

        let intents = self.inner.on_event(env, ctx);
        let still_open = still_open.then_some(instrument);
        self.sized(intents, still_open, ctx)
    }

    fn on_bars_end(
        &mut self,
        now_ns: i64,
        waiting: &[OpenOrder],
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        loop {
            let intents = self.inner.on_bars_end(now_ns, waiting, ctx);
            if intents.is_empty() {
                return intents;
            }
            let ids: Vec<String> = intents.iter().map(|i| i.client_order_id().into()).collect();
            let still_open = |i: &OrderIntent| {
                let earlier = self.in_flight.get(i.instrument());
                earlier.is_some_and(|buy| buy.left(i.instrument(), ctx.ledger) > Decimal::ZERO)
            };
            let intents = intents.into_iter().filter(|i| !still_open(i)).collect();
            let out = self.sized(intents, None, ctx);
            let sent = |id: &String| out.iter().any(|i| i.client_order_id() == id);
            for client_order_id in ids.into_iter().filter(|id| !sent(id)) {
                // What chose the order can give its place to another one, and is asked again if none is left.
                let event = ExecutionEvent::Cancelled { client_order_id };
                let env =
                    EventEnvelope::new(MonotonicSeq(0), now_ns, EventPriority::Execution, event);
                self.inner.on_execution(&env, ctx);
            }
            if !out.is_empty() {
                return out;
            }
        }
    }

    fn reasons(&self) -> Reasons {
        self.inner.reasons()
    }

    fn on_execution(&mut self, env: &EventEnvelope<ExecutionEvent>, ctx: &StrategyContext<'_>) {
        // Fills are looked up in the ledger, which also knows whose they are.
        if let ExecutionEvent::Cancelled { client_order_id }
        | ExecutionEvent::Rejected {
            client_order_id, ..
        } = &env.payload
        {
            self.in_flight
                .retain(|_, buy| buy.client_order_id != *client_order_id);
        }
        self.inner.on_execution(env, ctx);
    }

    fn on_staged(&mut self, id: &str, waits_as: &str) {
        self.inner.on_staged(id, waits_as);
    }

    fn on_reference(&mut self, bar: &Bar) {
        self.inner.on_reference(bar);
    }

    fn set_order_prefix(&mut self, prefix: &str) {
        self.order_prefix = format!("{prefix}-");
        self.inner.set_order_prefix(prefix);
    }

    fn save(&self) -> Option<Value> {
        let saved = Saved {
            in_flight: self.in_flight.clone(),
            inner: self.inner.save(),
        };
        serde_json::to_value(saved).ok()
    }

    fn restore(&mut self, saved: &Value) -> Result<(), EngineError> {
        let saved: Saved = saved_state(saved)?;
        self.in_flight = saved.in_flight;
        saved
            .inner
            .map_or(Ok(()), |inner| self.inner.restore(&inner))
    }

    fn missed_rebalance(&self) -> Option<MissedRebalance> {
        self.inner.missed_rebalance()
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
        let mut all = self.inner.warnings();
        all.extend(self.warnings.values().cloned());
        all
    }

    fn left_out(&self) -> Vec<String> {
        self.inner.left_out()
    }

    fn clear_warnings(&mut self) {
        self.inner.clear_warnings();
        self.warnings.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::costs::CostModel;
    use crate::error::EngineError;
    use crate::replay::{ReplayConfig, ReplayResult, run_replay};
    use crate::sim::FillTiming;
    use crate::toml_strategy::{TomlStrategySpec, resolve_strategy_spec};
    use stockwise_types::{Money, OrderType, Price, RiskLimits};

    fn limits(weight: Decimal) -> RiskLimits {
        RiskLimits {
            max_order_notional: dec!(10_000_000),
            max_position_weight_pct: weight,
            max_daily_loss: dec!(10_000_000),
            kill_switch_armed: false,
        }
    }

    fn cfg(cash: Decimal, currency: Currency) -> ReplayConfig {
        ReplayConfig {
            initial_cash: Money::new(cash, currency),
            cost_model: CostModel::none(),
            risk_limits: limits(dec!(100)),
            allow_short: false,
            fill_timing: FillTiming::NextOpen,
            fill_model: crate::FillModel::Fixed,
            dividends: Default::default(),
        }
    }

    fn bar(symbol: &str, day: i64, open: Decimal, close: Decimal) -> MarketEvent {
        let px = |v| Price::try_new(v).unwrap();
        MarketEvent::Bar(Bar {
            instrument: symbol.parse().unwrap(),
            open_ts_ns: day * 86_400_000_000_000,
            close_ts_ns: day * 86_400_000_000_000 + 1,
            open: px(open),
            high: px(open.max(close)),
            low: px(open.min(close)),
            close: px(close),
            volume: dec!(1000),
        })
    }

    /// Buys on event 0, sells on event 2, buys on event 4, per instrument.
    #[derive(Default)]
    struct Scripted {
        seen: BTreeMap<InstrumentId, usize>,
        orders: usize,
    }

    impl Strategy for Scripted {
        fn name(&self) -> &str {
            "s"
        }

        fn on_event(
            &mut self,
            env: &EventEnvelope<MarketEvent>,
            ctx: &StrategyContext<'_>,
        ) -> Vec<OrderIntent> {
            let instrument = env.payload.instrument().clone();
            let n = self.seen.entry(instrument.clone()).or_default();
            *n += 1;
            let held = ctx
                .ledger
                .position(&instrument)
                .map_or(Decimal::ZERO, |p| p.net_qty());
            let (side, qty) = match *n {
                1 | 5 => (Side::Buy, Decimal::ONE),
                3 if held > Decimal::ZERO => (Side::Sell, held),
                _ => return Vec::new(),
            };
            self.orders += 1;
            vec![OrderIntent::Submit {
                client_order_id: format!("s-{}", self.orders),
                instrument,
                side,
                qty: Qty::new(qty),
                order_type: OrderType::Market,
                tif: TimeInForce::Ioc,
            }]
        }
    }

    fn run(
        rule: SizeRule,
        events: &[MarketEvent],
        cfg: &ReplayConfig,
    ) -> (ReplayResult, Vec<String>) {
        let mut strategy = SizedStrategy::new(Box::new(Scripted::default()), rule);
        let result = run_replay(&mut strategy, events, cfg).unwrap();
        (result, strategy.warnings())
    }

    fn quantities(result: &ReplayResult) -> Vec<Decimal> {
        result
            .fills
            .iter()
            .map(|f| f.fill_qty.as_decimal())
            .collect()
    }

    fn closes(symbol: &str, closes: &[Decimal]) -> Vec<MarketEvent> {
        (0..)
            .zip(closes)
            .map(|(d, c)| bar(symbol, d, *c, *c))
            .collect()
    }

    #[test]
    fn shares_round_down_and_coins_keep_eight_decimals() {
        let prices = [dec!(301), dec!(301)];
        let usd = cfg(dec!(100_000), Currency::USD);
        // 25,000 / 301 = 83.06 shares.
        let (r, _) = run(SizeRule::Equity(dec!(25)), &closes("AAPL", &prices), &usd);
        assert_eq!(quantities(&r), [dec!(83)]);
        let usdt = cfg(dec!(100_000), Currency::USDT);
        let (r, _) = run(
            SizeRule::Equity(dec!(25)),
            &closes("BTCUSDT", &prices),
            &usdt,
        );
        assert_eq!(quantities(&r), [dec!(83.05647840)]);
        let inr = cfg(dec!(100_000), Currency::INR);
        let (r, _) = run(
            SizeRule::Equity(dec!(25)),
            &closes("INFY.NS", &prices),
            &inr,
        );
        assert_eq!(quantities(&r), [dec!(83)]);
    }

    #[test]
    fn the_second_buy_uses_the_equity_left_after_a_loss() {
        // 50% of 10,000 at 100 is 50 shares; sold at 60 for a loss of 2,000. 50% of 8,000 at 60
        // is 66.7 shares.
        let prices = [100, 100, 60, 60, 60, 60].map(Decimal::from);
        let account = cfg(dec!(10_000), Currency::USD);
        let (r, _) = run(
            SizeRule::Equity(dec!(50)),
            &closes("AAPL", &prices),
            &account,
        );
        assert_eq!(quantities(&r), [dec!(50), dec!(50), dec!(66)]);
    }

    #[test]
    fn only_what_the_same_order_bought_frees_its_cash() {
        let mut buy = InFlight {
            client_order_id: "sma-1".into(),
            prefix: "run-7-".into(),
            currency: Currency::USD,
            qty: dec!(4),
            notional: dec!(100),
            fills_before: 1,
            one_fill: false,
            short: false,
        };
        let mut ledger = PortfolioLedger::default();
        let mut fill = |id: &str, symbol: &str, side: Side| {
            ledger.fills.push(stockwise_types::Fill {
                client_order_id: id.into(),
                venue_order_id: String::new(),
                instrument: symbol.parse().unwrap(),
                side,
                fill_price: Price::try_new(dec!(1)).unwrap(),
                fill_qty: Qty::new(dec!(1)),
                fee: Money::new(dec!(0), Currency::USD),
                ts_ns: 0,
            });
            buy.reserved(&"AAPL".parse().unwrap(), &ledger)
        };
        let all = dec!(100);
        assert_eq!(fill("run-7-sma-1", "AAPL", Side::Buy), all, "before");
        assert_eq!(fill("run-6-sma-1", "AAPL", Side::Buy), all, "another run's");
        assert_eq!(fill("sma-1", "AAPL", Side::Buy), all, "placed by hand");
        assert_eq!(fill("run-7-sma-1", "MSFT", Side::Buy), all, "another share");
        assert_eq!(fill("run-7-sma-1", "AAPL", Side::Sell), all, "a sale");
        assert_eq!(fill("run-7-xsma-1", "AAPL", Side::Buy), all, "another id");
        // One of the four, and later two more.
        assert_eq!(fill("run-7-sma-1", "AAPL", Side::Buy), dec!(75));
        fill("run-7-sma-1", "AAPL", Side::Buy);
        assert_eq!(fill("run-7-sma-1", "AAPL", Side::Buy), dec!(25));
        buy.one_fill = true;
        assert_eq!(buy.reserved(&"AAPL".parse().unwrap(), &ledger), dec!(0));
    }

    /// `MSFT` fills on day 1. `AAPL` signals at the end of that day, which can come before the end of
    /// `MSFT`'s bar, as when one of them was downloaded on a half day.
    #[test]
    fn a_filled_buy_is_not_paid_for_twice() {
        const HOUR: i64 = 3_600_000_000_000;
        let bars = |symbol: &str, opens: [i64; 4], hours: i64| {
            let bars = (0..).zip(opens).map(move |(day, open)| {
                let MarketEvent::Bar(mut b) = bar(symbol, day, open.into(), dec!(100)) else {
                    unreachable!()
                };
                b.close_ts_ns = b.open_ts_ns + hours * HOUR;
                MarketEvent::Bar(b)
            });
            bars.collect::<Vec<_>>()
        };
        let spec: TomlStrategySpec = toml::from_str(
            "name = 'r'\nkind = 'rules'\nsize = '40%'\nentry = ['close > open']\nexit = ['close < 1']",
        )
        .unwrap();
        let spec = spec.with_symbols(&["AAPL", "MSFT"].map(|s| s.parse().unwrap()));
        for hours in [6, 3] {
            let mut events = bars("AAPL", [100, 99, 100, 100], hours);
            events.extend(bars("MSFT", [99, 100, 100, 100], 6));
            events.sort_by_key(MarketEvent::ts_ns);
            let mut strategy = spec.clone().build().unwrap();
            let account = cfg(dec!(100_000), Currency::USD);
            let r = run_replay(strategy.as_mut(), &events, &account).unwrap();
            assert_eq!(quantities(&r), [dec!(400), dec!(400)], "{hours} hours");
        }
    }

    #[test]
    fn a_full_size_survives_a_five_percent_gap_up() {
        let account = cfg(dec!(10_000), Currency::USD);
        let events = [
            bar("AAPL", 0, dec!(100), dec!(100)),
            bar("AAPL", 1, dec!(105), dec!(105)),
        ];
        let (r, _) = run(SizeRule::Equity(dec!(100)), &events, &account);
        assert_eq!(quantities(&r), [dec!(95)]);
        // 95 shares at 105 cost 9,975.
        assert!(dec!(95) * r.fills[0].fill_price.as_decimal() <= dec!(10_000));
    }

    #[test]
    fn two_signals_on_one_day_share_the_cash() {
        let account = cfg(dec!(10_000), Currency::USD);
        let mut events = closes("AAPL", &[dec!(100), dec!(100)]);
        events.extend(closes("MSFT", &[dec!(100), dec!(100)]));
        events.sort_by_key(MarketEvent::ts_ns);
        let (r, _) = run(SizeRule::Equity(dec!(60)), &events, &account);
        // 60 shares, then 95% of the 4,000 that is not promised yet.
        assert_eq!(quantities(&r), [dec!(60), dec!(38)]);
    }

    #[test]
    fn a_size_below_one_share_sends_nothing_and_warns_once() {
        let prices = [500, 500, 500, 500, 500, 500].map(Decimal::from);
        let account = cfg(dec!(10_000), Currency::USD);
        let (r, warnings) = run(
            SizeRule::Equity(dec!(1)),
            &closes("AAPL", &prices),
            &account,
        );
        assert!(r.fills.is_empty());
        assert_eq!(r.rejected_orders, 0);
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].contains("too small for one share at 500"),
            "{warnings:?}"
        );
    }

    #[test]
    fn prices_in_warnings_are_rounded() {
        for (price, shown) in [
            (dec!(1145.3041992187500), "1145.3"),
            (dec!(99.996), "100"),
            (dec!(500), "500"),
            (dec!(0.0000123456), "0.00001235"),
        ] {
            assert_eq!(readable(price).to_string(), shown);
        }
    }

    #[test]
    fn risk_per_trade_loses_its_share_at_the_first_stop() {
        let account = cfg(dec!(100_000), Currency::USD);
        let events = closes("AAPL", &[dec!(200), dec!(200)]);
        let risk = |stop_pct, atr| SizeRule::Risk {
            risk_pct: dec!(1),
            stop_pct,
            atr,
        };
        // 1% is 1,000. A 5% stop is 10 away, so 100 shares lose 1,000 there.
        let (r, _) = run(risk(Some(dec!(5)), None), &events, &account);
        assert_eq!(quantities(&r), [dec!(100)]);

        let wide = |day| {
            let MarketEvent::Bar(mut b) = bar("AAPL", day, dec!(200), dec!(200)) else {
                unreachable!()
            };
            b.high = Price::try_new(dec!(204)).unwrap();
            b.low = Price::try_new(dec!(200)).unwrap();
            MarketEvent::Bar(b)
        };
        let events = [wide(0), wide(1)];
        // ATR 4 twice is 8 away, closer than the 5% stop: 125 shares.
        for stop_pct in [None, Some(dec!(5))] {
            let (r, _) = run(risk(stop_pct, Some((2.0, 1))), &events, &account);
            assert_eq!(quantities(&r), [dec!(125)]);
        }
        // Without an ATR yet the risk is unknown, so nothing is bought.
        let (r, warnings) = run(risk(None, Some((2.0, 14))), &events, &account);
        assert!(r.fills.is_empty());
        assert!(warnings[0].contains("stop distance"), "{warnings:?}");
    }

    fn spec(lines: &str) -> Result<TomlStrategySpec, toml::de::Error> {
        toml::from_str(&format!("name = 't'\nkind = 'breakout'\n{lines}"))
    }

    #[test]
    fn a_file_takes_exactly_one_valid_size() {
        let build = |lines: &str| spec(lines).unwrap().build();
        for good in [
            "order_qty = '2'",
            "size = '25%'",
            "risk_per_trade = '1%'\ntrailing_stop_pct = '5'",
            "risk_per_trade = '0.5%'\natr_stop_mult = 3.0",
            "risk_per_trade = '0.5%'\nstop_loss_pct = '5'",
        ] {
            assert!(build(good).is_ok(), "{good}");
        }
        for (bad, needle) in [
            ("", "exactly one of"),
            ("size = '25%'\norder_qty = '1'", "exactly one of"),
            ("size = '25'", "percentage"),
            ("size = '0%'", "above 0%"),
            ("size = '101%'", "at most 100%"),
            ("size = 'half%'", "not a percentage"),
            ("risk_per_trade = '1%'", "needs a stop"),
            // A target is no stop.
            (
                "risk_per_trade = '1%'\ntake_profit_pct = '5'",
                "needs a stop",
            ),
        ] {
            let Err(EngineError::InvalidStrategySpec(msg)) = build(bad) else {
                panic!("{bad}: accepted");
            };
            assert!(msg.contains(needle), "{bad}: {msg}");
        }
    }

    #[test]
    fn a_size_from_the_command_line_replaces_the_one_in_the_file() {
        let file = spec("risk_per_trade = '1%'\ntrailing_stop_pct = '5'").unwrap();
        let sized = file.clone().with_size("25%").unwrap();
        assert_eq!(
            (sized.size.as_deref(), &sized.risk_per_trade),
            (Some("25%"), &None)
        );
        let fixed = file.with_size("10").unwrap();
        assert_eq!(
            (fixed.order_qty.as_deref(), &fixed.size),
            (Some("10"), &None)
        );
        let builtin = resolve_strategy_spec("breakout", Qty::new(DEFAULT_ORDER_QTY)).unwrap();
        for bad in ["", "ten", "-5", "0", "0%", "150%"] {
            assert!(builtin.clone().with_size(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn sizes_the_risk_limits_would_refuse_fail_before_the_run() {
        let check = |lines: &str| spec(lines).unwrap().check_limits(&limits(dec!(25)));
        assert!(check("size = '25%'").is_ok());
        assert!(check("order_qty = '1'").is_ok());
        assert!(check("risk_per_trade = '1%'\ntrailing_stop_pct = '4'").is_ok());
        assert!(check("risk_per_trade = '1%'\nstop_loss_pct = '4'").is_ok());
        for bad in [
            "size = '25.1%'",
            "risk_per_trade = '1%'\ntrailing_stop_pct = '3'",
            // The closer stop counts.
            "risk_per_trade = '1%'\ntrailing_stop_pct = '9'\nstop_loss_pct = '3'",
        ] {
            let err = check(bad).unwrap_err().to_string();
            assert!(err.contains("max_position_weight_pct"), "{err}");
        }
    }
}
