//! Selling short in a backtest: what borrowed shares cost, how much may be sold, and when the broker
//! buys them back.
//!
//! A strategy that sells short owes shares. Three rules keep its result possible:
//!
//! - **Borrowing costs money for every night.** The yearly rate of the strategy file is charged on the
//!   value at the close before, for each calendar day until the next session, before an order meets a price
//!   of that session.
//! - **No borrowed money.** All shares owed together may be worth no more than the account when a sale
//!   fills. What the sale brings in is kept as security and pays for nothing else.
//! - **The account has to cover the loss.** When it is worth less than [`MAINTENANCE_PCT`] of the shares owed
//!   at a close, everything is bought back at the next open, whatever the strategy wants.

use crate::dividends::DividendPayment;
use crate::strategy::StrategyContext;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};
use std::str::FromStr;
use stockwise_types::{InstrumentId, Side};

/// The account must be worth at least this percent of the shares it owes. It is the least that FINRA lets a
/// broker in the US ask for most shares (rule 4210 (c)(3)).
pub const MAINTENANCE_PCT: Decimal = dec!(30);

/// The highest yearly rate a strategy file can have, in percent.
const HIGHEST_RATE_PCT: Decimal = dec!(1000);

const DAYS_PER_YEAR: Decimal = dec!(365);

/// Client order id of a forced purchase, before its number.
pub const FORCED_ID: &str = "forced-cover";

/// The way a strategy trades: it buys first and sells later, or the other way round.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Direction {
    /// Owns shares and gains when the price rises.
    #[default]
    Long,
    /// Owes shares and gains when the price falls.
    Short,
}

impl Direction {
    /// The side that opens a position.
    #[must_use]
    pub const fn entry(self) -> Side {
        match self {
            Self::Long => Side::Buy,
            Self::Short => Side::Sell,
        }
    }

    /// The side that closes it.
    #[must_use]
    pub const fn exit(self) -> Side {
        match self {
            Self::Long => Side::Sell,
            Self::Short => Side::Buy,
        }
    }

    /// How much is held or owed this way. Negative for a position the other way.
    pub(crate) fn held(self, ctx: &StrategyContext<'_>, instrument: &InstrumentId) -> Decimal {
        let own = ctx.ledger.position(instrument);
        self.entry().sign() * own.map_or(Decimal::ZERO, |p| p.net_qty())
    }

    /// Of two opposite signals the one that opens a position and the one that closes it.
    pub(crate) const fn signals(self, up: bool, down: bool) -> (bool, bool) {
        match self {
            Self::Long => (up, down),
            Self::Short => (down, up),
        }
    }
}

/// The terms of a strategy that sells short.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShortTerms {
    /// What borrowing the shares costs in a year, in percent of their value.
    pub borrow_rate_pct: Decimal,
}

impl ShortTerms {
    /// Read a yearly rate such as `"3%"`.
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        let number = raw.trim().strip_suffix('%').ok_or_else(|| {
            format!("borrow_rate must be a percentage for a year such as \"3%\", got {raw:?}")
        })?;
        let rate = Decimal::from_str(number.trim())
            .map_err(|e| format!("borrow_rate {raw:?} is not a percentage: {e}"))?;
        if rate <= Decimal::ZERO || rate > HIGHEST_RATE_PCT {
            return Err(format!(
                "borrow_rate must be above 0% and at most {HIGHEST_RATE_PCT}%, got {raw:?}"
            ));
        }
        Ok(Self {
            borrow_rate_pct: rate,
        })
    }

    /// What one share costs for `nights` when it was worth `price` at the close before.
    pub(crate) fn cost(self, price: Decimal, nights: i64) -> Option<Decimal> {
        let a_year = price
            .checked_mul(self.borrow_rate_pct)?
            .checked_div(Decimal::ONE_HUNDRED)?;
        let cost = a_year
            .checked_mul(Decimal::from(nights))?
            .checked_div(DAYS_PER_YEAR)?;
        // Not to a number of decimals: some coins cost far less than a cent.
        Some(cost.round_sf(12).unwrap_or(cost))
    }
}

/// Why no strategy can sell `instrument` short, or `None` when it can.
pub(crate) fn why_no_short(instrument: &InstrumentId) -> Option<String> {
    let name = instrument.to_string();
    let name = name.trim_start_matches("AUTO:");
    instrument.is_indian_market().then(|| {
        format!(
            "{name} cannot be sold short in a test: in India shares sold short in the ordinary cash market have to \
             be bought back on the same day, and a strategy here can hold them longer. Test it with a share of \
             another country, or with side = \"long\""
        )
    })
}

/// Shares that had to be bought back because the account could no longer cover the loss. The fills tell when: it
/// takes several bars when little is traded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForcedCover {
    /// The share.
    pub instrument: InstrumentId,
    /// The open at which it was ordered, in UTC nanoseconds, after the close that showed it.
    pub ts_ns: i64,
    /// How many were owed.
    pub qty: Decimal,
    /// What the account was worth then.
    pub equity: Decimal,
    /// What all shares it owed were worth.
    pub owed: Decimal,
}

/// What selling short did to a backtest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShortSummary {
    /// The yearly rate for borrowed shares, in percent.
    pub borrow_rate_pct: Decimal,
    /// What borrowing cost, as a positive amount. It is part of the equity and of the trades' results.
    pub borrow_cost: Decimal,
    /// Positions that had to be closed.
    pub forced_covers: Vec<ForcedCover>,
    /// At the last close the account no longer covered its loss, and no later open was there to buy back at.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ends_uncovered: bool,
    /// The cost of each night and share, with negative cash. JSON has only the sum, because this can be a line
    /// for each day and share.
    #[serde(skip)]
    pub payments: Vec<DividendPayment>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rate_is_a_percentage_for_a_year() {
        for (raw, want) in [
            ("3%", Some(dec!(3))),
            (" 0.25 %", Some(dec!(0.25))),
            ("150%", Some(dec!(150))),
            ("3", None),
            ("0%", None),
            ("-1%", None),
            ("1001%", None),
            ("x%", None),
        ] {
            let got = ShortTerms::parse(raw).ok().map(|t| t.borrow_rate_pct);
            assert_eq!(got, want, "{raw}");
        }
        // 100 at 3.65% is 3.65 a year and 0.01 a night.
        let terms = ShortTerms::parse("3.65%").unwrap();
        assert_eq!(terms.cost(dec!(100), 1), Some(dec!(0.01)));
        assert_eq!(terms.cost(dec!(100), 3), Some(dec!(0.03)));
        // A coin for a hundred-thousandth of a cent.
        assert_eq!(terms.cost(dec!(0.0000001), 1), Some(dec!(0.00000000001)));
    }
}
