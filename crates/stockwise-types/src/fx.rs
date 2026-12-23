//! Exchange rates, so that two currencies are only ever added through a current rate.

use crate::{Currency, InstrumentId, Tick};
use rust_decimal::Decimal;
use std::collections::{BTreeMap, BTreeSet};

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
        self.insert(
            tick.instrument.clone(),
            tick.last.as_decimal(),
            tick.ts_ns,
            now_ns,
        );
    }

    /// Record a rate the market made at `market_ts_ns` and the feed answered at `received_ns`.
    pub fn insert(
        &mut self,
        id: InstrumentId,
        price: Decimal,
        market_ts_ns: i64,
        received_ns: i64,
    ) {
        let rate = Rate {
            price,
            market_ts_ns,
            received_ns,
        };
        self.rates.insert(id, rate);
    }

    /// `amount` in `to`, or `None` when a rate is missing, old or no longer answered.
    /// The quotes used are added to `used`.
    #[must_use]
    pub fn convert(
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

    /// The rate `id` quoted and when the market made it.
    #[must_use]
    pub fn quote(&self, id: &InstrumentId) -> Option<(Decimal, i64)> {
        self.rates.get(id).map(|r| (r.price, r.market_ts_ns))
    }

    #[must_use]
    pub fn describe(&self, used: &BTreeSet<InstrumentId>, now_ns: i64) -> String {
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

/// Short age such as `40s`, `3m`, `17h` or `2d`.
#[must_use]
pub fn fmt_age(ns: i64) -> String {
    let secs = (ns / NS_PER_SEC).max(0);
    match secs {
        0..60 => format!("{secs}s"),
        60..3_600 => format!("{}m", secs / 60),
        3_600..172_800 => format!("{}h", secs / 3_600),
        _ => format!("{}d", secs / 86_400),
    }
}
