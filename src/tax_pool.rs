//! The trades behind each holding, for the countries that pool identical
//! shares instead of matching a sale to a lot: the UK's Section 104 holding
//! ([`crate::tax_uk`]) and Canada's adjusted cost base ([`crate::tax_ca`]).
//!
//! The ledger keeps open lots and one [`Sale`] per lot a sale took shares
//! from. Together they give every purchase (an open lot, or the lot a sale
//! came from) and every sale. Quantities are put in one share count, today's
//! (every split recorded on a lot or sale applied), so a sale before a split
//! and a purchase after it compare like for like; a split changes neither
//! a pool's cost nor its value, only the number of shares (HMRC CG51746,
//! TCGA 1992 s. 127; ITA s. 47 for Canada).
//!
//! Shares are kept in millionths of a share (`i64`) and money in the tax
//! currency's minor units (`i64` pence or cents), so pooling is exact
//! integer arithmetic; a pool's cost is apportioned to a sale with one
//! rounding to the minor unit ([`apportion`]).

use crate::money::{times, to_minor};
use crate::portfolio::{Portfolio, Sale};
use crate::tax::Country;
use chrono::NaiveDate;
use serde::Serialize;
use std::collections::BTreeMap;

/// Millionths of a share: the unit quantities are pooled in.
pub const QTY_SCALE: i64 = 1_000_000;

/// A share quantity in millionths of a share.
pub fn qty_units(q: f64) -> i64 {
    if q.is_finite() {
        (q * QTY_SCALE as f64).round() as i64
    } else {
        0
    }
}

/// Millionths of a share back to shares, for display and JSON.
pub fn qty_shares(q: i64) -> f64 {
    q as f64 / QTY_SCALE as f64
}

/// `amount × num / den`, rounded half away from zero: the part of a pool's
/// cost (or a sale's proceeds) that goes with `num` of its `den` shares.
/// Exact in 128-bit integers; `den` 0 gives 0.
pub fn apportion(amount: i64, num: i64, den: i64) -> i64 {
    if den == 0 {
        return 0;
    }
    let p = amount as i128 * num as i128;
    let d = den as i128;
    let q = p / d;
    let r = p % d;
    // Round half away from zero.
    let q = if 2 * r.abs() >= d.abs() {
        q + if (p < 0) == (d < 0) { 1 } else { -1 }
    } else {
        q
    };
    q as i64
}

/// Whether a trade is a purchase or a sale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Buy,
    Sell,
}

/// One purchase or sale of a symbol, as the pooling engines read it.
#[derive(Debug, Clone, PartialEq)]
pub struct Trade {
    pub date: NaiveDate,
    pub side: Side,
    /// Millionths of a share, in today's share count.
    pub qty: i64,
    /// Minor units of the tax currency. A purchase: what the shares cost,
    /// purchase charges included (allowable expenditure; part of the
    /// adjusted cost base). A sale: the gross proceeds.
    pub amount: i64,
    /// A sale's own charges (incidental costs of disposal; outlays and
    /// expenses), minor units. 0 for a purchase.
    pub charges: i64,
}

impl Trade {
    pub fn buy(date: NaiveDate, qty: i64, cost: i64) -> Self {
        Self {
            date,
            side: Side::Buy,
            qty,
            amount: cost,
            charges: 0,
        }
    }

    pub fn sell(date: NaiveDate, qty: i64, proceeds: i64, charges: i64) -> Self {
        Self {
            date,
            side: Side::Sell,
            qty,
            amount: proceeds,
            charges,
        }
    }
}

/// A symbol's trades, oldest first.
#[derive(Debug, Clone, PartialEq)]
pub struct SymbolTrades {
    pub symbol: String,
    /// The currency the ledger's prices are in (`GBp`, `GBP`, `CAD`).
    pub currency: String,
    pub trades: Vec<Trade>,
    /// Shares held now (open lots), millionths, today's share count.
    pub held: i64,
    /// Some purchase dates are estimates (the same-day, 30-day and
    /// superficial-loss rules depend on them).
    pub estimated_dates: bool,
}

/// What [`trades_for`] gathered from the ledger.
#[derive(Debug, Clone, Default)]
pub struct Ledger {
    pub symbols: Vec<SymbolTrades>,
    /// Symbols in another currency, which `country`'s pooling does not cover.
    pub other_currency: Vec<String>,
    pub notes: Vec<String>,
}

fn date(s: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()
}

/// A split recorded on a lot (`2024-10-28:2:1`): its date and ratio. Bonus
/// records (`bonus:...`, Indian bonus shares kept as a lot of their own) and
/// demerger records are not splits.
fn split_of(id: &str) -> Option<(NaiveDate, f64)> {
    let mut parts = id.split(':');
    let (d, n, m) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let r = n.parse::<f64>().ok()? / m.parse::<f64>().ok()?;
    (r.is_finite() && r > 0.0).then_some((date(d)?, r))
}

/// The splits recorded on any lot or sale of one symbol, by date.
fn splits_of(lots: &[&crate::portfolio::Lot], sales: &[&Sale]) -> BTreeMap<NaiveDate, f64> {
    let mut out = BTreeMap::new();
    let ids = lots.iter().flat_map(|l| l.adjustments.iter()).chain(
        sales
            .iter()
            .filter_map(|s| s.origin.as_ref())
            .flat_map(|o| o.adjustments.iter()),
    );
    for id in ids {
        if let Some((d, r)) = split_of(id) {
            out.insert(d, r);
        }
    }
    out
}

/// Every symbol of `portfolio` in a currency `country` taxes in
/// ([`Country::currency_scale`]), with its purchases and sales from the
/// ledger. `currency_of` gives a symbol's quote currency (a live quote's,
/// else its exchange's). Purchases come from the open lots and from the lot
/// each sale was taken from; amounts are scaled into the tax currency
/// (pence-quoted London shares into pounds).
pub fn trades_for(
    portfolio: &Portfolio,
    country: Country,
    currency_of: impl Fn(&str) -> Option<String>,
) -> Ledger {
    let mut symbols: Vec<String> = portfolio
        .holdings
        .iter()
        .map(|h| h.symbol.clone())
        .chain(portfolio.realized.iter().map(|s| s.symbol.clone()))
        .collect();
    symbols.sort();
    symbols.dedup();
    let mut out = Ledger::default();
    for sym in symbols {
        let Some(currency) = currency_of(&sym) else {
            out.other_currency.push(sym);
            continue;
        };
        let Some(scale) = country.currency_scale(&currency) else {
            out.other_currency.push(sym);
            continue;
        };
        let lots: Vec<&crate::portfolio::Lot> = portfolio
            .holding(&sym)
            .map(|h| h.lots.iter().collect())
            .unwrap_or_default();
        let sales: Vec<&Sale> = portfolio
            .realized
            .iter()
            .filter(|s| s.symbol == sym)
            .collect();
        let splits = splits_of(&lots, &sales);
        // Shares split since `day`, as a factor: a quantity in that day's
        // share count times it is in today's.
        let since = |day: NaiveDate| -> f64 {
            splits
                .range(day.succ_opt().unwrap_or(day)..)
                .map(|(_, r)| r)
                .product()
        };
        let money = |x: f64| times(to_minor(x), scale);
        let mut trades = Vec::new();
        let mut held = 0;
        let mut estimated = false;
        let mut bad_dates = false;
        let mut demerged = false;
        for l in &lots {
            let Some(d) = date(&l.date) else {
                bad_dates = true;
                continue;
            };
            estimated |= l.date_estimated;
            demerged |= l.source == crate::portfolio::DEMERGER_SOURCE;
            // An open lot has taken every split recorded: today's count.
            let q = qty_units(l.qty);
            held += q;
            let cost = money(l.qty * l.price) + money(l.charges.unwrap_or(0.0));
            trades.push(Trade::buy(d, q, cost));
        }
        for s in &sales {
            let (Some(bought), Some(sold)) = (date(&s.buy_date), date(&s.sell_date)) else {
                bad_dates = true;
                continue;
            };
            estimated |= s.buy_date_estimated;
            demerged |= s
                .origin
                .as_ref()
                .is_some_and(|o| o.source == crate::portfolio::DEMERGER_SOURCE);
            // The sale's quantity is in the sale day's share count.
            let q = qty_units(s.qty * since(sold));
            let cost = money(s.qty * s.buy_price) + money(s.buy_charges());
            trades.push(Trade::buy(bought, q, cost));
            trades.push(Trade::sell(
                sold,
                q,
                money(s.qty * s.sell_price),
                money(s.sell_charges()),
            ));
        }
        // Oldest first; on one day, purchases before sales.
        trades.sort_by_key(|t| (t.date, t.side == Side::Sell));
        if bad_dates {
            out.notes.push(format!(
                "{sym}: a lot or sale without a valid date is left out; fix it with \
                 `stockwise portfolio lots {sym}`"
            ));
        }
        if demerged {
            out.notes.push(format!(
                "{sym}: demerged shares keep the cost split the ledger recorded; check it \
                 against the official apportionment"
            ));
        }
        out.symbols.push(SymbolTrades {
            symbol: sym,
            currency,
            trades,
            held,
            estimated_dates: estimated,
        });
    }
    out.other_currency.sort();
    out.other_currency.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::portfolio::Lot;

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn apportion_rounds_half_away_from_zero_exactly() {
        // HS284 Example 3: £6,280 × 700 / 1,500 = £2,930.666...
        assert_eq!(apportion(628_000, 700, 1_500), 293_067);
        // £3,349.33 × 400 / 800 = £1,674.665 → £1,674.67.
        assert_eq!(apportion(334_933, 400, 800), 167_467);
        assert_eq!(apportion(-5, 1, 2), -3);
        assert_eq!(apportion(5, 1, 2), 3);
        assert_eq!(apportion(7, 1, 3), 2);
        assert_eq!(apportion(100, 3, 0), 0);
        // No overflow on large amounts and share counts.
        assert_eq!(
            apportion(9_000_000_000_000, 3 * QTY_SCALE, 9 * QTY_SCALE),
            3_000_000_000_000
        );
    }

    #[test]
    fn trades_are_rebuilt_from_lots_and_sales_in_todays_share_count() {
        let mut p = Portfolio::default();
        // 100 shares at 400p, then a 2:1 split, then 50 more at 210p.
        p.add_lot("LOB.L", Lot::new(100.0, 400.0, "2020-01-10", "manual"));
        p.apply_split(
            "LOB.L",
            &crate::portfolio::Split::new("2021-06-01", 2.0, 1.0),
        );
        p.add_lot("LOB.L", Lot::new(50.0, 210.0, "2022-03-01", "manual"));
        // Sell 60 (of the 200 post-split shares from the first lot).
        let sales = p
            .sell_fifo("LOB.L", 60.0, 300.0, "2023-02-01", "manual")
            .unwrap();
        p.realized[0].add_charges(500.0);
        assert_eq!(sales.len(), 1);
        let l = trades_for(&p, Country::Uk, |_| Some("GBp".into()));
        assert!(l.other_currency.is_empty());
        let t = &l.symbols[0];
        assert_eq!(t.symbol, "LOB.L");
        // Pence-quoted: amounts scaled into pounds, in pence.
        // Open: 140 shares (2020 lot, post-split) at 200p, 50 at 210p.
        // Sold: 60 at 200p cost, proceeds 60 × 300p; £5 of charges.
        assert_eq!(
            t.trades,
            vec![
                Trade::buy(d("2020-01-10"), 140 * QTY_SCALE, 28_000),
                Trade::buy(d("2020-01-10"), 60 * QTY_SCALE, 12_000),
                Trade::buy(d("2022-03-01"), 50 * QTY_SCALE, 10_500),
                Trade::sell(d("2023-02-01"), 60 * QTY_SCALE, 18_000, 500),
            ]
        );
        assert_eq!(t.held, 190 * QTY_SCALE);
        // A sale before a later split is put in today's share count.
        let mut p = Portfolio::default();
        p.add_lot("RY.TO", Lot::new(10.0, 100.0, "2020-01-10", "manual"));
        p.sell_fifo("RY.TO", 4.0, 90.0, "2020-06-01", "manual")
            .unwrap();
        p.apply_split(
            "RY.TO",
            &crate::portfolio::Split::new("2021-01-04", 3.0, 1.0),
        );
        let l = trades_for(&p, Country::Ca, |_| Some("CAD".into()));
        let t = &l.symbols[0];
        assert_eq!(
            t.trades,
            vec![
                Trade::buy(d("2020-01-10"), 18 * QTY_SCALE, 60_000),
                Trade::buy(d("2020-01-10"), 12 * QTY_SCALE, 40_000),
                Trade::sell(d("2020-06-01"), 12 * QTY_SCALE, 36_000, 0),
            ]
        );
        // Other currencies are named, not counted.
        let l = trades_for(&p, Country::Uk, |_| Some("CAD".into()));
        assert!(l.symbols.is_empty());
        assert_eq!(l.other_currency, vec!["RY.TO".to_string()]);
    }
}
