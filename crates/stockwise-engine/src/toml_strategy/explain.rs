//! A strategy file in plain words, as the program understood it.

use super::{StrategyKind, TomlStrategySpec};
use crate::rebalance::Weights;
use crate::rules::RuleCondition;
use serde::Serialize;

/// What a strategy does. Every decision is made when a bar has finished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Explained {
    /// When it buys.
    pub buys: String,
    /// When it sells, apart from the stops.
    pub sells: String,
    /// How much it buys.
    pub size: String,
    /// What else ends a position.
    pub stops: Vec<String>,
}

fn list(conditions: &Option<Vec<RuleCondition>>) -> Vec<String> {
    let one_space = |text: &String| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let said = |condition: &RuleCondition| {
        let texts: Vec<String> = condition.texts().iter().map(one_space).collect();
        match texts.len() {
            1 => texts[0].clone(),
            _ => format!("({})", texts.join(" OR ")),
        }
    };
    conditions.iter().flatten().map(said).collect()
}

impl TomlStrategySpec {
    /// Say what a valid strategy does. Check it with [`Self::build`] first.
    #[must_use]
    pub fn explain(&self) -> Explained {
        let short = self.is_short();
        // What a rising and a falling price does, or for `rules` what `entry` and `exit` say.
        let (up, down) = match self.kind {
            StrategyKind::SmaCross => {
                let (fast, slow) = (self.fast(), self.slow());
                let average = format!("when the average close of {fast} bars");
                (
                    format!("{average} rises above that of {slow} bars"),
                    format!("{average} falls back to or below that of {slow} bars"),
                )
            }
            StrategyKind::RsiReversion => (
                format!(
                    "when rsi({}) is {} or lower",
                    self.period(),
                    self.oversold()
                ),
                format!(
                    "when rsi({}) is {} or higher",
                    self.period(),
                    self.overbought()
                ),
            ),
            StrategyKind::Breakout => {
                let before = format!("of the {} bars before", self.lookback());
                (
                    format!("when a bar closes above the highest price {before}"),
                    format!("when a bar closes below the lowest price {before}"),
                )
            }
            StrategyKind::Rules => {
                let entry = [list(&self.entry), list(&self.filter)].concat();
                let (opens, closes) = (
                    format!("when {}, and `exit` does not hold", entry.join(" AND ")),
                    format!("when {}", list(&self.exit).join(" AND ")),
                );
                if short {
                    (closes, opens)
                } else {
                    (opens, closes)
                }
            }
            StrategyKind::Rebalance => self.explain_basket(),
        };
        let (buys, sells) = if short {
            (format!("back, {up}"), format!("short, {down}"))
        } else {
            (up, down)
        };
        let mut size = self.explain_size();
        if let (true, Some(rate)) = (short, &self.borrow_rate) {
            size.push_str(&format!(
                ". Borrowing the shares costs {} a year",
                rate.trim()
            ));
        }
        Explained {
            buys,
            sells,
            size,
            stops: self.explain_stops(),
        }
    }

    /// Whether it sells borrowed shares and buys them back later.
    #[must_use]
    pub fn is_short(&self) -> bool {
        self.side.as_deref() == Some("short")
    }

    fn explain_basket(&self) -> (String, String) {
        let mut when = Vec::new();
        if let Some(every) = self.every {
            when.push(format!(
                "on the first trading day of each {}",
                every.label()
            ));
        }
        if let Some(drift) = &self.drift {
            when.push(format!(
                "when a holding is more than {} points of the account off its target",
                drift.trim().trim_end_matches('%')
            ));
        }
        let when = when.join(", and ");
        let mut held = String::new();
        if let (Some(top), Some(rank)) = (self.top, &self.rank_by) {
            held.push_str(&format!(
                " It holds the {top} symbols with the highest {}.",
                rank.trim()
            ));
        }
        let hold_if = list(&self.hold_if);
        if !hold_if.is_empty() {
            held.push_str(&format!(
                " It holds a symbol only if {}.",
                hold_if.join(" AND ")
            ));
        }
        (
            format!("{when}: what is below its target weight.{held}"),
            format!("{when}: what is above its target weight, and what is no longer to be held"),
        )
    }

    fn explain_size(&self) -> String {
        if self.kind == StrategyKind::Rebalance {
            let weights = match &self.weights {
                Some(Weights::Table(table)) => {
                    let each = table
                        .iter()
                        .map(|(symbol, pct)| format!("{symbol} {}", pct.trim()));
                    each.collect::<Vec<_>>().join(", ")
                }
                _ => "the same weight for each symbol held".into(),
            };
            let least = self.min_trade.as_deref().unwrap_or("0.5%").trim();
            return format!(
                "target weights: {weights}. Orders below {least} of the account are left out"
            );
        }
        let each = if self.is_short() { "short sale" } else { "buy" };
        match (&self.order_qty, &self.size, &self.risk_per_trade) {
            (Some(qty), ..) => format!("a fixed quantity of {} for each {each}", qty.trim()),
            (_, Some(share), _) => format!("{} of the account for each {each}", share.trim()),
            (.., Some(risk)) => format!(
                "so much that a {} to the first stop loses {} of the account",
                if self.is_short() { "rise" } else { "fall" },
                risk.trim()
            ),
            _ => String::new(),
        }
    }

    fn explain_stops(&self) -> Vec<String> {
        let mut stops = Vec::new();
        let (sells, highest, bought) = if self.is_short() {
            (
                "buys back",
                "above the lowest close since the short sale",
                "sold",
            )
        } else {
            ("sells", "below the highest close since the buy", "bought")
        };
        if let Some(pct) = &self.trailing_stop_pct {
            stops.push(format!(
                "{sells} when a bar closes more than {}% {highest}",
                pct.trim()
            ));
        }
        if let Some(mult) = self.atr_stop_mult {
            let period = self.atr_period();
            stops.push(format!(
                "{sells} when a bar closes more than {mult} times atr({period}) {highest}"
            ));
        }
        if let Some(bars) = self.exit_after_bars {
            stops.push(format!(
                "{sells} after {bars} bars, counting the one it was {bought} on"
            ));
        }
        if let Some(pct) = &self.max_drawdown_pct {
            let (ends, still) = match self.kind {
                StrategyKind::Rebalance => ("does not rebalance any more", "keeps its shares"),
                _ if self.is_short() => ("sells short no more", "still buys back"),
                _ => ("buys no more", "still sells"),
            };
            stops.push(format!(
                "{ends} once its money is {}% below the highest value at a close, and {still}",
                pct.trim()
            ));
        }
        stops
    }
}
