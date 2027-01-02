//! Upcoming corporate actions: splits, reverse splits, unit splits, bonus issues,
//! stock dividends, rights issues, buybacks, and regulatory filing hints.
//!
//! These records are strictly informational and separate from historical [`Split`](crate::Split)
//! and [`Dividend`](crate::Dividend) entries used to adjust bars or paper positions.

use crate::{Currency, InstrumentId};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// Classification of an upcoming or recently filed corporate action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    /// Forward share split (e.g. 10 new for 1 old).
    Split,
    /// Reverse share split / consolidation (e.g. 1 new for 8 old).
    ReverseSplit,
    /// Separation of a unit security into component securities.
    UnitSplit,
    /// Bonus share issue (e.g. 1 bonus for 1 held -> 2 new for 1 old).
    Bonus,
    /// Stock dividend paid in additional shares rather than cash.
    StockDividend,
    /// Rights offering / distribution.
    Rights,
    /// Share buyback / repurchase / tender offer.
    Buyback,
    /// Undated regulatory filing hint (e.g. SEC Form 8-K Items 3.03, 5.03, 8.01).
    FilingHint,
}

impl ActionKind {
    /// Short lowercase label for tables and summaries.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Split => "split",
            Self::ReverseSplit => "reverse_split",
            Self::UnitSplit => "unit_split",
            Self::Bonus => "bonus",
            Self::StockDividend => "stock_dividend",
            Self::Rights => "rights",
            Self::Buyback => "buyback",
            Self::FilingHint => "filing_hint",
        }
    }

    /// Parse a kind name case-insensitively (accepts hyphens and common aliases).
    #[must_use]
    pub fn parse_loose(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "split" | "forward_split" => Some(Self::Split),
            "reverse_split" | "consolidation" | "reverse" => Some(Self::ReverseSplit),
            "unit_split" => Some(Self::UnitSplit),
            "bonus" | "bonus_issue" => Some(Self::Bonus),
            "stock_dividend" | "stock_div" => Some(Self::StockDividend),
            "rights" | "rights_issue" | "rights_distribution" => Some(Self::Rights),
            "buyback" | "repurchase" | "tender_offer" => Some(Self::Buyback),
            "filing_hint" | "hint" | "8k" | "8_k" => Some(Self::FilingHint),
            _ => None,
        }
    }
}

impl fmt::Display for ActionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

impl FromStr for ActionKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_loose(s).ok_or_else(|| {
            format!(
                "unknown corporate action kind {s:?}; expected split, reverse_split, unit_split, bonus, stock_dividend, rights, buyback, or filing_hint"
            )
        })
    }
}

/// Exact terms of an upcoming corporate action (never uses floating point).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ActionTerms {
    /// Share ratio as `new` shares for `old` shares (exact `Decimal` values).
    Ratio { new: Decimal, old: Decimal },
    /// Cash amount per share (e.g. buyback tender price or rights subscription price).
    PricePerShare {
        amount: Decimal,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        currency: Option<Currency>,
    },
    /// Free-text purpose or filing description when structured numeric terms are unavailable.
    Text { value: String },
}

impl ActionTerms {
    /// Compare two terms for semantic equality.
    ///
    /// Ratios are compared via exact cross-multiplication (`a.new * b.old == b.new * a.old`)
    /// so `10:1` and `10.0:1.0` or `4:2` and `2:1` agree without floating-point error.
    #[must_use]
    pub fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Ratio { new: n1, old: o1 }, Self::Ratio { new: n2, old: o2 }) => {
                match (n1.checked_mul(*o2), n2.checked_mul(*o1)) {
                    (Some(lhs), Some(rhs)) => lhs == rhs,
                    _ => n1.normalize() == n2.normalize() && o1.normalize() == o2.normalize(),
                }
            }
            (
                Self::PricePerShare {
                    amount: a1,
                    currency: c1,
                },
                Self::PricePerShare {
                    amount: a2,
                    currency: c2,
                },
            ) => a1.normalize() == a2.normalize() && (c1.is_none() || c2.is_none() || c1 == c2),
            (Self::Text { value: t1 }, Self::Text { value: t2 }) => {
                t1.trim().eq_ignore_ascii_case(t2.trim())
            }
            // Structured vs free-text from a second source is not automatically a numeric dispute.
            (Self::Text { .. }, _) | (_, Self::Text { .. }) => true,
            _ => false,
        }
    }
}

impl fmt::Display for ActionTerms {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ratio { new, old } => write!(f, "{} for {}", new.normalize(), old.normalize()),
            Self::PricePerShare { amount, currency } => match currency {
                Some(c) => write!(f, "{} {}", amount.normalize(), c.code()),
                None => write!(f, "{}", amount.normalize()),
            },
            Self::Text { value } => f.write_str(value.trim()),
        }
    }
}

/// Attribution for one source that reported an [`UpcomingAction`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRef {
    /// Short machine-readable source identifier (e.g. `"alpaca"`, `"massive"`, `"sec_edgar"`).
    pub source: String,
    /// Official reference URL when available (e.g. SEC filing archive URL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// UTC nanosecond timestamp when this source was fetched or read.
    pub fetched_at_ns: i64,
    /// Optional detail or conflict note from this source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// One read-only upcoming corporate action or recent filing hint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpcomingAction {
    /// Canonical instrument identifier (e.g. `AUTO:AAPL`, `AUTO:RELIANCE.NS`).
    pub instrument: InstrumentId,
    /// Kind of corporate action.
    pub kind: ActionKind,
    /// Ex-date in the exchange's local calendar, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ex_date: Option<NaiveDate>,
    /// Record date in the exchange's local calendar, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_date: Option<NaiveDate>,
    /// Payable / distribution date in the exchange's local calendar, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payable_date: Option<NaiveDate>,
    /// Filing date for regulatory hints (e.g. SEC Form 8-K).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filed_date: Option<NaiveDate>,
    /// Exact structured or free-text terms, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terms: Option<ActionTerms>,
    /// Every distinct source that reported this event.
    pub sources: Vec<SourceRef>,
    /// `true` when only a single source reported this event.
    #[serde(default)]
    pub single_source: bool,
    /// `true` when two or more sources disagree on dates or numeric terms.
    #[serde(default)]
    pub disputed: bool,
    /// Latest UTC nanosecond fetch timestamp among [`Self::sources`].
    pub fetched_at_ns: i64,
}

impl UpcomingAction {
    /// Primary calendar date used for sorting and expiry (`ex_date`, else `record_date`).
    #[must_use]
    pub fn anchor_date(&self) -> Option<NaiveDate> {
        self.ex_date.or(self.record_date)
    }

    /// Whether this record came from the local manual overlay file.
    #[must_use]
    pub fn is_manual(&self) -> bool {
        self.sources.iter().any(|s| s.source == "manual")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn ratio_matching_uses_exact_cross_multiplication() {
        let a = ActionTerms::Ratio {
            new: dec!(10.0),
            old: dec!(1.0),
        };
        let b = ActionTerms::Ratio {
            new: dec!(10),
            old: dec!(1),
        };
        let c = ActionTerms::Ratio {
            new: dec!(4),
            old: dec!(2),
        };
        let d = ActionTerms::Ratio {
            new: dec!(2),
            old: dec!(1),
        };
        let e = ActionTerms::Ratio {
            new: dec!(5),
            old: dec!(1),
        };
        assert!(a.matches(&b));
        assert!(c.matches(&d));
        assert!(!a.matches(&e));
    }

    #[test]
    fn action_kind_parses_aliases() {
        assert_eq!(
            ActionKind::parse_loose("forward_split"),
            Some(ActionKind::Split)
        );
        assert_eq!(
            ActionKind::parse_loose("consolidation"),
            Some(ActionKind::ReverseSplit)
        );
        assert_eq!(
            ActionKind::parse_loose("rights_distribution"),
            Some(ActionKind::Rights)
        );
        assert_eq!(
            ActionKind::parse_loose("bonus-issue"),
            Some(ActionKind::Bonus)
        );
        assert_eq!(ActionKind::parse_loose("unknown_kind"), None);
    }

    #[test]
    fn terms_display_normalizes_decimals() {
        let ratio = ActionTerms::Ratio {
            new: dec!(4.000000),
            old: dec!(1.000000),
        };
        assert_eq!(ratio.to_string(), "4 for 1");
        let price = ActionTerms::PricePerShare {
            amount: dec!(1250.50),
            currency: Some(Currency::INR),
        };
        assert_eq!(price.to_string(), "1250.5 INR");
    }
}
