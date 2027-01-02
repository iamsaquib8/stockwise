//! Why a strategy sent an order.

use crate::short::Direction;
use serde::{Deserialize, Serialize};
use stockwise_types::OrderIntent;

/// What kind of rule asked for an order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasonKind {
    /// The conditions to open a position.
    Entry,
    /// The conditions to close it.
    ExitRule,
    /// A stop that follows the price by a percentage.
    TrailingStop,
    /// A stop that follows the price by a multiple of ATR.
    AtrStop,
    /// A loss counted from the price paid.
    StopLoss,
    /// A gain counted from the price paid.
    TakeProfit,
    /// It was held for the chosen number of bars.
    Bars,
    /// An upcoming earnings date triggered `exit_before_earnings_days`.
    EarningsExit,
    /// The weights of a basket.
    Rebalance,
    /// The broker closed a short position that had too little money behind it.
    Forced,
    /// One that a newer StockWise wrote down and this one does not know.
    #[serde(other)]
    NotKnown,
}

impl ReasonKind {
    /// For a table.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Entry => "entry rule",
            Self::ExitRule => "exit rule",
            Self::TrailingStop => "trailing stop",
            Self::AtrStop => "ATR stop",
            Self::StopLoss => "stop loss",
            Self::TakeProfit => "take profit",
            Self::Bars => "number of bars",
            Self::EarningsExit => "before earnings",
            Self::Rebalance => "rebalance",
            Self::Forced => "forced purchase",
            Self::NotKnown => "not known",
        }
    }
}

/// Why an order was sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reason {
    pub kind: ReasonKind,
    /// The condition as the strategy file has it, such as `close < lowest(10)`, or a few words.
    pub text: String,
}

impl Reason {
    #[must_use]
    pub fn new(kind: ReasonKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
        }
    }
}

/// The reasons of the orders that a strategy sent since its last event, by their ids.
pub type Reasons = Vec<(String, Reason)>;

/// The reasons of `orders` that a strategy sent for a signal, whose words are `text`.
pub(crate) fn of_signal(orders: &[OrderIntent], direction: Direction, text: &str) -> Reasons {
    let reason = |order: &OrderIntent| match order {
        OrderIntent::Submit {
            client_order_id,
            side,
            ..
        } => {
            let kind = if *side == direction.entry() {
                ReasonKind::Entry
            } else {
                ReasonKind::ExitRule
            };
            Some((client_order_id.clone(), Reason::new(kind, text)))
        }
        _ => None,
    };
    orders.iter().filter_map(reason).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reason_of_a_newer_version_is_read() {
        let read = |kind: &str| -> Reason {
            let text = format!(r#"{{"kind":"{kind}","text":"x"}}"#);
            serde_json::from_str(&text).unwrap()
        };
        assert_eq!(read("atr_stop").kind, ReasonKind::AtrStop);
        assert_eq!(
            read("of_the_future"),
            Reason::new(ReasonKind::NotKnown, "x")
        );
    }
}
