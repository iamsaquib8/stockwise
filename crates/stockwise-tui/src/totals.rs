//! Totals that never add two currencies, and the exchange rates to show one figure as well.

use crate::app::WatchRow;
use rust_decimal::Decimal;
use std::collections::{BTreeMap, BTreeSet};
use stockwise_types::{Currency, InstrumentId, Tick};

const NS_PER_SEC: i64 = 1_000_000_000;
/// Longest time since the feed last answered.
const MAX_SILENCE_NS: i64 = 5 * 60 * NS_PER_SEC;
/// Oldest market price: currency trading pauses from Friday to Sunday night.
const MAX_AGE_NS: i64 = 3 * 86_400 * NS_PER_SEC;

/// The quote that links `currency` to the US dollar, or `None` for the dollar itself.
/// Shares' currencies are read as units per dollar: `INRUSD=X` has three digits only.
fn rate_instrument(currency: Currency) -> Option<InstrumentId> {
    let id = match currency.code() {
        "USD" => return None,
        code @ ("USDT" | "BTC" | "ETH" | "SOL") => format!("COINBASE:{code}-USD"),
        code => format!("USD{code}=X"),
    };
    id.parse().ok()
}

#[derive(Debug, Clone)]
struct Rate {
    price: Decimal,
    market_ts_ns: i64,
    received_ns: i64,
}

/// Latest exchange rates, by the instrument that quotes them.
#[derive(Debug, Clone, Default)]
pub struct FxRates {
    rates: BTreeMap<InstrumentId, Rate>,
}

impl FxRates {
    /// Rate quotes needed to express `held` in `base`; none when nothing needs converting.
    #[must_use]
    pub fn needed(held: impl IntoIterator<Item = Currency>, base: Currency) -> Vec<InstrumentId> {
        let mut all: BTreeSet<Currency> = held.into_iter().collect();
        all.insert(base);
        if all.len() == 1 {
            return Vec::new();
        }
        all.into_iter().filter_map(rate_instrument).collect()
    }

    /// Record a rate quote received at `now_ns`.
    pub fn record(&mut self, tick: &Tick, now_ns: i64) {
        let rate = Rate {
            price: tick.last.as_decimal(),
            market_ts_ns: tick.ts_ns,
            received_ns: now_ns,
        };
        self.rates.insert(tick.instrument.clone(), rate);
    }

    /// `amount` in `to`, or `None` when a rate is missing, old or no longer answered.
    /// The quotes used are added to `used`.
    fn convert(
        &self,
        amount: Decimal,
        from: Currency,
        to: Currency,
        now_ns: i64,
        used: &mut BTreeSet<InstrumentId>,
    ) -> Option<Decimal> {
        if from == to {
            return Some(amount);
        }
        // Dollars per unit of the currency, as a fraction so that nothing is rounded early.
        let mut dollars = |currency: Currency| -> Option<(Decimal, Decimal)> {
            let Some(id) = rate_instrument(currency) else {
                return Some((Decimal::ONE, Decimal::ONE));
            };
            let rate = self.rates.get(&id).filter(|r| {
                r.price > Decimal::ZERO
                    && now_ns.saturating_sub(r.received_ns) <= MAX_SILENCE_NS
                    && now_ns.saturating_sub(r.market_ts_ns) <= MAX_AGE_NS
            })?;
            let fraction = if id.venue() == "COINBASE" {
                (rate.price, Decimal::ONE)
            } else {
                (Decimal::ONE, rate.price)
            };
            used.insert(id);
            Some(fraction)
        };
        let (from_num, from_den) = dollars(from)?;
        let (to_num, to_den) = dollars(to)?;
        amount
            .checked_mul(from_num.checked_mul(to_den)?)?
            .checked_div(from_den.checked_mul(to_num)?)
    }

    fn describe(&self, used: &BTreeSet<InstrumentId>, now_ns: i64) -> String {
        let parts: Vec<String> = used
            .iter()
            .filter_map(|id| {
                let rate = self.rates.get(id)?;
                let age = fmt_age(now_ns.saturating_sub(rate.market_ts_ns));
                Some(format!(
                    "{} {}, {age} old",
                    id.symbol(),
                    rate.price.normalize()
                ))
            })
            .collect();
        parts.join("; ")
    }
}

/// Value and unrealized P&L in one currency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Total {
    /// Currency of both amounts.
    pub currency: Currency,
    /// Signed market value.
    pub value: Decimal,
    /// Unrealized P&L.
    pub pnl: Decimal,
}

/// What the holdings of a group add up to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Totals {
    /// One total for each currency held.
    pub by_currency: Vec<Total>,
    /// All of it in the configured currency with the rates used, when they are all current.
    pub converted: Option<(Total, String)>,
    /// Holdings left out: no price yet, an unknown currency, or a number too large to add.
    pub left_out: usize,
}

impl Totals {
    /// Add up `rows`, converting to `base` where `fx` allows it.
    #[must_use]
    pub fn of<'a>(
        rows: impl IntoIterator<Item = &'a WatchRow>,
        fx: &FxRates,
        base: Currency,
        now_ns: i64,
    ) -> Self {
        let mut sums: BTreeMap<Currency, (Decimal, Decimal)> = BTreeMap::new();
        let mut left_out = 0;
        for row in rows.into_iter().filter(|r| r.held) {
            let added = (|| {
                let currency = row.currency?;
                let (value, pnl) = sums.get(&currency).copied().unwrap_or_default();
                let sum = (
                    value.checked_add(row.market_value?)?,
                    pnl.checked_add(row.unrealized_pnl?)?,
                );
                sums.insert(currency, sum);
                Some(())
            })();
            left_out += usize::from(added.is_none());
        }
        let converted = (|| {
            if sums.keys().all(|c| *c == base) {
                return None;
            }
            let mut used = BTreeSet::new();
            let (mut value, mut pnl) = (Decimal::ZERO, Decimal::ZERO);
            for (currency, (v, p)) in &sums {
                value = value.checked_add(fx.convert(*v, *currency, base, now_ns, &mut used)?)?;
                pnl = pnl.checked_add(fx.convert(*p, *currency, base, now_ns, &mut used)?)?;
            }
            let total = Total {
                currency: base,
                value,
                pnl,
            };
            Some((total, fx.describe(&used, now_ns)))
        })();
        Self {
            by_currency: sums
                .into_iter()
                .map(|(currency, (value, pnl))| Total {
                    currency,
                    value,
                    pnl,
                })
                .collect(),
            converted,
            left_out,
        }
    }
}

/// Position size used to sort rows: in `base` when every rate is known, else per currency.
pub(crate) fn comparable_values(
    rows: &[&WatchRow],
    fx: &FxRates,
    base: Currency,
    now_ns: i64,
) -> BTreeMap<InstrumentId, (Option<Currency>, Decimal)> {
    let sized = |row: &&WatchRow| Some((row.instrument.clone(), row.currency?, row.market_value?));
    let held: Vec<_> = rows.iter().filter_map(sized).collect();
    let converted: Option<BTreeMap<_, _>> = held
        .iter()
        .map(|(id, currency, value)| {
            let value = fx.convert(value.abs(), *currency, base, now_ns, &mut BTreeSet::new())?;
            Some((id.clone(), (None, value)))
        })
        .collect();
    converted.unwrap_or_else(|| {
        held.into_iter()
            .map(|(id, currency, value)| (id, (Some(currency), value.abs())))
            .collect()
    })
}

/// Short age such as `40s`, `3m`, `17h` or `2d`.
pub(crate) fn fmt_age(ns: i64) -> String {
    let secs = (ns / NS_PER_SEC).max(0);
    match secs {
        0..60 => format!("{secs}s"),
        60..3_600 => format!("{}m", secs / 60),
        3_600..172_800 => format!("{}h", secs / 3_600),
        _ => format!("{}d", secs / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use crate::{DeskState, SortOrder, WatchGroupState, WatchRow, render_text};
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use stockwise_types::{Currency, Lot, Position, Price, Qty, SessionState, Tick};

    const HOUR_NS: i64 = 3_600_000_000_000;

    fn quote(state: &mut DeskState, symbol: &str, last: Decimal) {
        let tick = Tick {
            instrument: symbol.parse().unwrap(),
            ts_ns: state.now_ns,
            last: Price::try_new(last).unwrap(),
            size: Qty::ZERO,
            bid: None,
            ask: None,
            session: SessionState::Regular,
        };
        state.apply_quote(&tick);
    }

    fn hold(state: &mut DeskState, symbol: &str, currency: Currency, qty: Decimal, cost: Decimal) {
        let mut position = Position::new(symbol.parse().unwrap(), currency, Decimal::ONE);
        position.lots.push(Lot {
            qty: Qty::new(qty),
            unit_cost: Price::try_new(cost).unwrap(),
            fee: Decimal::ZERO,
            opened_ts_ns: 0,
        });
        state.declared_positions.push(position);
        state.sync_positions();
    }

    /// 10 NVDA bought at 100, now 141.44: worth 1414.40, up 414.40 dollars.
    /// 100 RELIANCE bought at 1200, now 1235: worth 123,500, up 3,500 rupees.
    fn two_currencies() -> DeskState {
        let ids = ["NVDA", "RELIANCE.NS"].map(|s| s.parse().unwrap()).to_vec();
        let group = WatchGroupState::new("mixed", ids);
        let mut state = DeskState::new(vec![group], Currency::USD, 1_000);
        state.now_ns = 1_000 * HOUR_NS;
        hold(&mut state, "NVDA", Currency::USD, dec!(10), dec!(100));
        hold(
            &mut state,
            "RELIANCE.NS",
            Currency::INR,
            dec!(100),
            dec!(1200),
        );
        quote(&mut state, "NVDA", dec!(141.44));
        quote(&mut state, "RELIANCE.NS", dec!(1235));
        state
    }

    fn by_currency(state: &DeskState) -> Vec<(&'static str, Decimal, Decimal)> {
        let name = |c| if c == Currency::INR { "INR" } else { "USD" };
        let totals = state.totals().by_currency;
        totals
            .iter()
            .map(|t| (name(t.currency), t.value, t.pnl))
            .collect()
    }

    #[test]
    fn dollars_and_rupees_are_never_added() {
        let mut state = two_currencies();
        let separate = vec![
            ("INR", dec!(123500), dec!(3500)),
            ("USD", dec!(1414.40), dec!(414.40)),
        ];
        assert_eq!(by_currency(&state), separate);
        assert_eq!(state.totals().converted, None);
        let screen = render_text(&state, 80, 24);
        assert!(
            screen.contains("INR 123500.00") && screen.contains("USD 1414.40"),
            "{screen}"
        );
        assert!(!screen.contains("124914.40"), "{screen}");

        // 95 rupees to the dollar: 1300 + 1414.40, and 3500 / 95 + 414.40 = 451.2421...
        quote(&mut state, "USDINR=X", dec!(95));
        let (total, source) = state.totals().converted.unwrap();
        assert_eq!(
            (total.value, total.currency),
            (dec!(2714.40), Currency::USD)
        );
        assert_eq!(total.pnl.round_dp(4), dec!(451.2421));
        assert_eq!(source, "USDINR=X 95, 0s old");
        assert_eq!(by_currency(&state), separate);

        // The other way round: 123500 + 1414.40 * 95.
        state.currency = Currency::INR;
        assert_eq!(state.totals().converted.unwrap().0.value, dec!(257868.00));
        state.currency = Currency::USD;

        state.now_ns += HOUR_NS;
        assert_eq!(state.totals().converted, None, "rate no longer answered");
    }

    #[test]
    fn a_listing_keeps_its_own_currency_whatever_the_configured_one_is() {
        let ids = ["AAPL", "SAP.DE", "TCS.NS", "VWRL.L"].map(|s| s.parse().unwrap());
        let group = WatchGroupState::new("mixed", ids.to_vec());
        let mut state = DeskState::new(vec![group], Currency::INR, 1_000);
        let codes: Vec<_> = state.groups[0].rows.iter().map(|r| r.currency).collect();
        let eur = "EUR".parse().unwrap();
        assert_eq!(
            codes[..3],
            [Some(Currency::USD), Some(eur), Some(Currency::INR)]
        );
        assert_eq!(codes[3], ids[3].quote_currency().ok());

        // Bought before the listing's currency was known, and booked as rupees.
        hold(&mut state, "AAPL", Currency::INR, dec!(2), dec!(300));
        quote(&mut state, "AAPL", dec!(343));
        assert_eq!(by_currency(&state), [("USD", dec!(686), dec!(86))]);
        assert_eq!(state.totals().converted, None);
    }

    #[test]
    fn a_price_from_last_week_is_not_an_exchange_rate() {
        let mut state = two_currencies();
        state.now_ns -= 100 * HOUR_NS;
        let old = state.now_ns;
        quote(&mut state, "USDINR=X", dec!(95));
        state.now_ns += 100 * HOUR_NS;
        let tick = Tick {
            instrument: "USDINR=X".parse().unwrap(),
            ts_ns: old,
            last: Price::try_new(dec!(95)).unwrap(),
            size: Qty::ZERO,
            bid: None,
            ask: None,
            session: SessionState::Regular,
        };
        state.apply_quote(&tick);
        assert_eq!(state.totals().converted, None);
    }

    #[test]
    fn holdings_without_a_price_are_counted_as_left_out() {
        let mut state = two_currencies();
        hold(&mut state, "NVDA", Currency::INR, dec!(1), dec!(1));
        // 11 shares at 141.44 dollars, whatever currency the odd lot was booked under.
        assert_eq!(by_currency(&state)[1].1, dec!(1555.84));
        let lse = "VWRL.L".parse().unwrap();
        state.groups[0].rows.push(WatchRow::new(lse));
        hold(&mut state, "VWRL.L", Currency::USD, dec!(1), dec!(1));
        quote(&mut state, "VWRL.L", dec!(100));
        assert_eq!(state.totals().left_out, 1, "listing of unknown currency");
        state.groups[0].rows[0].last = None;
        state.sync_positions();
        assert_eq!(state.totals().left_out, 2);
        assert_eq!(by_currency(&state), [("INR", dec!(123500), dec!(3500))]);
    }

    #[test]
    fn sorting_by_value_does_not_rank_rupees_against_dollars() {
        let mut state = two_currencies();
        state.sort = SortOrder::Value;
        // 100 rupees of difference would win on the bare numbers; at 95 it is 1300 < 1414.40.
        quote(&mut state, "USDINR=X", dec!(95));
        assert_eq!(state.sorted_rows()[0].instrument.symbol(), "NVDA");
    }
}
