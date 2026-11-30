//! Which lots a sale takes its shares from.
//!
//! Where tax follows the lot sold (the US; specific identification under
//! Treas. Reg. § 1.1012-1(c), with first-in, first-out when no lot is
//! named), a sale can take:
//!
//! - `fifo`: the oldest lots first (the default, and the IRS default);
//! - `lifo`: the newest lots first;
//! - `hifo`: the lots that cost most per share first (purchase charges
//!   included), oldest first among equals;
//! - `mintax`: the lots whose sale adds least tax per share at the country's
//!   rates and holding periods: losses first (short-term, taxed higher,
//!   before long-term at the same loss), then gains, smallest tax first, so
//!   a long-term gain goes before a short-term one of the same size.
//!
//! Naming the lots (`portfolio sell --lots 3,1`) is specific identification
//! by hand. Whatever the method, the broker must be told which lots are sold
//! (standing instruction or at the sale) for its 1099-B to match.
//!
//! India and the countries that pool shares refuse every method but FIFO:
//! in India the cost and holding period of demat shares are first-in,
//! first-out by law (Income-tax Act s. 45(2A)); the UK (Section 104
//! holding) and Canada (adjusted cost base) tax a sale at the shares'
//! average cost, whichever lot the ledger takes them from.

use crate::portfolio::Lot;
use crate::tax::Country;
use chrono::NaiveDate;
use serde::Serialize;

/// Env var for the default method; the config file's `lot_method` is next.
pub const ENV_VAR: &str = "STOCKWISE_LOT_METHOD";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum LotMethod {
    /// Oldest lots first (the default)
    #[default]
    Fifo,
    /// Newest lots first
    Lifo,
    /// Highest cost per share first
    Hifo,
    /// Least tax first: losses, then the gains that add the least tax
    #[value(name = "mintax", alias = "min-tax")]
    #[serde(rename = "mintax")]
    MinTax,
}

impl LotMethod {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "fifo" => Some(Self::Fifo),
            "lifo" => Some(Self::Lifo),
            "hifo" => Some(Self::Hifo),
            "mintax" | "min-tax" | "min_tax" => Some(Self::MinTax),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Fifo => "fifo",
            Self::Lifo => "lifo",
            Self::Hifo => "hifo",
            Self::MinTax => "mintax",
        }
    }

    /// The order the lots go in, for messages.
    pub fn describe(self) -> &'static str {
        match self {
            Self::Fifo => "oldest lots first (FIFO)",
            Self::Lifo => "newest lots first (LIFO)",
            Self::Hifo => "highest-cost lots first (HIFO)",
            Self::MinTax => "lowest-tax lots first (MinTax)",
        }
    }

    /// The default from `STOCKWISE_LOT_METHOD` or the config file's
    /// `lot_method`; `None` when neither is set (FIFO). A value that is not
    /// a method is refused when the config is read.
    pub fn configured() -> Option<Self> {
        crate::config::setting(ENV_VAR, |c| c.lot_method.as_ref())
            .as_deref()
            .and_then(Self::parse)
    }
}

/// How a country matches a sale with the shares bought.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Matching {
    /// Tax follows the lots sold: any method, or lots named.
    Lots,
    /// First-in, first-out by law (Indian demat shares and fund units).
    FifoOnly,
    /// Identical shares are pooled at their average cost (UK, Canada).
    Pooled,
}

pub fn matching(country: Option<Country>) -> Matching {
    match country {
        Some(Country::India) => Matching::FifoOnly,
        Some(Country::Uk | Country::Ca) => Matching::Pooled,
        Some(Country::Us) | None => Matching::Lots,
    }
}

/// Why `method` cannot sell `symbol` (taxed in `country`), or `None`.
pub fn refusal(method: LotMethod, country: Option<Country>, symbol: &str) -> Option<String> {
    if method == LotMethod::Fifo {
        return None;
    }
    match matching(country) {
        Matching::Lots => None,
        Matching::FifoOnly => Some(format!(
            "{symbol}: Indian shares and fund units are sold first-in, first-out — the law \
             fixes the cost and holding period of demat securities that way (Income-tax Act \
             s. 45(2A)), so --lot-method {} does not apply. Drop it to sell oldest first.",
            method.name()
        )),
        Matching::Pooled => {
            let c = country.unwrap_or(Country::Uk);
            Some(format!(
                "{symbol}: {} tax pools identical shares at their average cost ({}), \
                 whichever lot is sold, so --lot-method {} would not change the tax. See \
                 `stockwise tax {}`.",
                c.name(),
                if c == Country::Uk {
                    "same day, 30 days, then the Section 104 holding"
                } else {
                    "adjusted cost base"
                },
                method.name(),
                if c == Country::Uk { "uk" } else { "ca" }
            ))
        }
    }
}

/// The method a sale of `symbol` uses: `flag` when given (an error when the
/// country does not allow it), else the configured default where the
/// country allows it (a note when it does not), else FIFO.
pub fn resolve(
    flag: Option<LotMethod>,
    configured: Option<LotMethod>,
    country: Option<Country>,
    symbol: &str,
) -> Result<(LotMethod, Option<String>), String> {
    if let Some(m) = flag {
        return match refusal(m, country, symbol) {
            Some(why) => Err(why),
            None => Ok((m, None)),
        };
    }
    match configured {
        Some(m) if refusal(m, country, symbol).is_some() => Ok((
            LotMethod::Fifo,
            Some(format!(
                "lot_method = \"{}\" in your config does not apply to {symbol} ({}); sold \
                 oldest first.",
                m.name(),
                match matching(country) {
                    Matching::FifoOnly => "Indian shares are first-in, first-out by law",
                    _ => "its tax pools shares at their average cost",
                }
            )),
        )),
        Some(m) => Ok((m, None)),
        None => Ok((LotMethod::Fifo, None)),
    }
}

fn date(s: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()
}

/// A lot's cost per share, purchase charges included.
fn unit_cost(l: &Lot) -> f64 {
    if l.qty > 0.0 {
        l.price + l.charges.unwrap_or(0.0) / l.qty
    } else {
        l.price
    }
}

/// The tax one share of `l` adds when sold at `price` on `sold`: its gain
/// times the country's short- or long-term rate (the gain itself where the
/// country is unknown).
fn tax_per_share(l: &Lot, price: f64, sold: NaiveDate, country: Option<Country>) -> f64 {
    let gain = price - unit_cost(l);
    let Some(c) = country else {
        return gain;
    };
    let long = date(&l.date).is_some_and(|b| c.is_long_term(b, sold));
    gain * if long { c.lt_rate() } else { c.st_rate() } / 100.0
}

/// The lots (0-based indices into `lots`, which are oldest first) that a
/// sale on `sold` at `price` takes shares from under `method`, in order.
/// Lots received after the sale day are left out.
pub fn order(
    lots: &[Lot],
    method: LotMethod,
    sold: NaiveDate,
    price: f64,
    country: Option<Country>,
) -> Vec<usize> {
    let day = sold.to_string();
    let mut idx: Vec<usize> = (0..lots.len())
        .filter(|&i| lots[i].held_from() <= day.as_str())
        .collect();
    match method {
        LotMethod::Fifo => {}
        LotMethod::Lifo => idx.reverse(),
        LotMethod::Hifo => {
            idx.sort_by(|&a, &b| unit_cost(&lots[b]).total_cmp(&unit_cost(&lots[a])));
        }
        LotMethod::MinTax => idx.sort_by(|&a, &b| {
            tax_per_share(&lots[a], price, sold, country)
                .total_cmp(&tax_per_share(&lots[b], price, sold, country))
        }),
    }
    idx
}

/// The lot numbers (1-based, as `portfolio lots` lists them) a sale of `qty`
/// takes under `method`: the first lots of [`order`] that cover `qty`.
pub fn lots_for(
    lots: &[Lot],
    qty: f64,
    method: LotMethod,
    sold: NaiveDate,
    price: f64,
    country: Option<Country>,
) -> Vec<usize> {
    let mut left = qty;
    let mut out = Vec::new();
    for i in order(lots, method, sold, price, country) {
        if left <= 1e-9 {
            break;
        }
        out.push(i + 1);
        left -= lots[i].qty;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    fn lots() -> Vec<Lot> {
        vec![
            // 1: long-term, cheap: a big long-term gain at 150.
            Lot::new(10.0, 50.0, "2020-01-10", "manual"),
            // 2: long-term, cost 140: small long-term gain.
            Lot::new(10.0, 140.0, "2024-01-10", "manual"),
            // 3: short-term, cost 200: short-term loss.
            Lot::new(10.0, 200.0, "2026-03-02", "manual"),
            // 4: short-term, cost 145: small short-term gain.
            Lot::new(10.0, 145.0, "2026-06-01", "manual"),
            // 5: long-term, cost 170: long-term loss.
            Lot::new(10.0, 170.0, "2025-01-15", "manual"),
        ]
    }

    #[test]
    fn methods_order_the_lots() {
        let mut lots = lots();
        // Held from oldest; `portfolio` keeps lots sorted by date.
        lots.sort_by(|a, b| a.date.cmp(&b.date));
        let dates: Vec<&str> = lots.iter().map(|l| l.date.as_str()).collect();
        assert_eq!(
            dates,
            [
                "2020-01-10",
                "2024-01-10",
                "2025-01-15",
                "2026-03-02",
                "2026-06-01"
            ]
        );
        let sold = d("2026-11-30");
        let us = Some(Country::Us);
        assert_eq!(
            order(&lots, LotMethod::Fifo, sold, 150.0, us),
            [0, 1, 2, 3, 4]
        );
        assert_eq!(
            order(&lots, LotMethod::Lifo, sold, 150.0, us),
            [4, 3, 2, 1, 0]
        );
        // Highest cost per share first: 200, 170, 145, 140, 50.
        assert_eq!(
            order(&lots, LotMethod::Hifo, sold, 150.0, us),
            [3, 2, 4, 1, 0]
        );
        // Tax per share at 150: ST loss −50 × 37% = −18.5; LT loss −20 × 20%
        // = −4; LT gain 10 × 20% = 2; ST gain 5 × 37% = 1.85 — the smaller
        // short-term gain adds less tax than the long-term one; LT gain 100
        // × 20% = 20.
        assert_eq!(
            order(&lots, LotMethod::MinTax, sold, 150.0, us),
            [3, 2, 4, 1, 0]
        );
        // At 160 the long-term gain of 20 (×20% = 4) goes before the
        // short-term gain of 15 (×37% = 5.55).
        assert_eq!(
            order(&lots, LotMethod::MinTax, sold, 160.0, us),
            [3, 2, 1, 4, 0]
        );
        // Lots bought after the sale day are not sold.
        assert_eq!(
            order(&lots, LotMethod::Lifo, d("2026-04-01"), 150.0, us),
            [3, 2, 1, 0]
        );
        // The lot numbers that cover 15 shares.
        assert_eq!(
            lots_for(&lots, 15.0, LotMethod::Hifo, sold, 150.0, us),
            [4, 3]
        );
        assert_eq!(lots_for(&lots, 10.0, LotMethod::Lifo, sold, 150.0, us), [5]);
    }

    #[test]
    fn hifo_counts_purchase_charges_and_breaks_ties_oldest_first() {
        let mut a = Lot::new(10.0, 100.0, "2024-01-10", "manual");
        a.charges = Some(50.0); // 105 a share
        let b = Lot::new(10.0, 104.0, "2024-02-10", "manual");
        let c = Lot::new(10.0, 104.0, "2024-03-10", "manual");
        let lots = vec![a, b, c];
        assert_eq!(
            order(&lots, LotMethod::Hifo, d("2026-01-01"), 90.0, None),
            [0, 1, 2]
        );
    }

    #[test]
    fn india_refuses_every_method_but_fifo_and_pooled_countries_too() {
        let india = Some(Country::India);
        assert!(refusal(LotMethod::Fifo, india, "TCS.NS").is_none());
        for m in [LotMethod::Lifo, LotMethod::Hifo, LotMethod::MinTax] {
            let why = refusal(m, india, "TCS.NS").unwrap();
            assert!(why.contains("first-in, first-out"), "{why}");
            assert!(why.contains("45(2A)"), "{why}");
            assert!(resolve(Some(m), None, india, "TCS.NS").is_err());
            assert!(
                refusal(m, Some(Country::Uk), "VOD.L")
                    .unwrap()
                    .contains("Section 104")
            );
            assert!(
                refusal(m, Some(Country::Ca), "RY.TO")
                    .unwrap()
                    .contains("adjusted cost base")
            );
            assert!(refusal(m, Some(Country::Us), "AAPL").is_none());
            assert!(refusal(m, None, "SAP.DE").is_none());
        }
        // A configured method applies where allowed, and is set aside with a
        // note where not.
        let (m, note) = resolve(None, Some(LotMethod::Hifo), Some(Country::Us), "AAPL").unwrap();
        assert_eq!((m, note), (LotMethod::Hifo, None));
        let (m, note) = resolve(None, Some(LotMethod::Hifo), india, "TCS.NS").unwrap();
        assert_eq!(m, LotMethod::Fifo);
        assert!(note.unwrap().contains("first-in, first-out by law"));
        // The flag wins over the config.
        let (m, _) = resolve(
            Some(LotMethod::Lifo),
            Some(LotMethod::Hifo),
            Some(Country::Us),
            "AAPL",
        )
        .unwrap();
        assert_eq!(m, LotMethod::Lifo);
        assert_eq!(
            resolve(None, None, india, "TCS.NS").unwrap(),
            (LotMethod::Fifo, None)
        );
    }

    #[test]
    fn names_parse() {
        for m in [
            LotMethod::Fifo,
            LotMethod::Lifo,
            LotMethod::Hifo,
            LotMethod::MinTax,
        ] {
            assert_eq!(LotMethod::parse(m.name()), Some(m));
        }
        assert_eq!(LotMethod::parse("Min-Tax"), Some(LotMethod::MinTax));
        assert_eq!(LotMethod::parse("average"), None);
    }
}
