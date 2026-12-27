//! The risk limits of a program that keeps running: read again before each order, and before
//! waiting orders see a price.

use rust_decimal::Decimal;
use std::sync::Arc;
use stockwise_bus::{Kind, Notice, notice};
use stockwise_engine::{EngineError, PaperBackplane};
use stockwise_types::{InstrumentId, Qty, RiskLimits, Side};

/// Reads the limits as they are now, or says why they are not known.
pub type ReadLimits = Arc<dyn Fn() -> Result<RiskLimits, String> + Send + Sync>;

/// Whether an order only shrinks a position, also once the open orders on its side have filled.
/// The risk gate lets such an order through its size limit and its kill switch.
pub fn only_reduces(
    paper: &PaperBackplane,
    instrument: &InstrumentId,
    side: Side,
    qty: Qty,
) -> Result<bool, EngineError> {
    let Some(held) = paper.ledger().position(instrument) else {
        return Ok(false);
    };
    let working: Decimal = paper
        .open_orders()?
        .iter()
        .filter(|o| o.instrument == *instrument && o.side == side)
        .map(|o| o.qty.as_decimal())
        .sum();
    Ok(qty.as_decimal() <= held.closable_qty(side) - working)
}

/// The limits as last read, and what the user was told about them.
pub struct LiveRisk {
    read: ReadLimits,
    now: Result<RiskLimits, String>,
    /// The limits of the last good read.
    known: RiskLimits,
}

impl LiveRisk {
    /// `start` are the limits the program was started with.
    pub fn new(start: RiskLimits, read: ReadLimits) -> Self {
        // An armed switch is news at the first read.
        let known = RiskLimits {
            kill_switch_armed: false,
            ..start
        };
        Self {
            read,
            now: Ok(known),
            known,
        }
    }

    /// Read the limits again. Returns what changed, for the user.
    pub fn refresh(&mut self) -> Vec<String> {
        let now = (self.read)();
        let mut notes = Vec::new();
        let was_halted = self.known.kill_switch_armed;
        if let Ok(limits) = &now {
            let switch_aside = RiskLimits {
                kill_switch_armed: was_halted,
                ..*limits
            };
            if switch_aside != self.known {
                notes.push(format!(
                    "the risk limits in the settings file changed: order {}, position {}%, day loss {}",
                    limits.max_order_notional, limits.max_position_weight_pct, limits.max_daily_loss
                ));
            }
            self.known = *limits;
            if limits.kill_switch_armed && !was_halted {
                let message = "kill switch turned on in the settings file: paper orders that add \
                               risk are refused";
                notice::send(Notice::new(Kind::KillSwitch, "settings", message));
            }
        }
        match (&self.now, &now) {
            (Ok(_), Err(why)) => notes.push(format!("warning: {}", unknown(why))),
            (Err(_), Ok(limits)) if limits.kill_switch_armed => {
                notes.push(HALTED.into());
            }
            (Err(_), Ok(_)) => {
                notes.push("the risk limits can be read again: trading goes on".into());
            }
            (Ok(_), Ok(limits)) if limits.kill_switch_armed && !was_halted => {
                notes.push(HALTED.into());
            }
            (Ok(_), Ok(limits)) if was_halted && !limits.kill_switch_armed => {
                notes.push(
                    "trading goes on: the kill switch in the settings file is off again".into(),
                );
            }
            _ => {}
        }
        self.now = now;
        notes
    }

    /// Why an order that adds risk is refused although its size may be fine: the limits are not known.
    pub fn unknown(&self) -> Option<String> {
        self.now.as_ref().err().map(|why| unknown(why))
    }

    /// What to hold orders to. While the limits are not known only exits pass.
    pub fn gate(&self) -> RiskLimits {
        self.now.clone().unwrap_or(RiskLimits {
            kill_switch_armed: true,
            ..self.known
        })
    }

    /// What to show the waiting orders their next price with.
    pub fn for_waiting(&self) -> ForWaiting {
        ForWaiting {
            limits: self.gate(),
            exits_only: self.now.is_err(),
        }
    }
}

/// How waiting orders meet a price.
#[derive(Debug, Clone, Copy)]
pub struct ForWaiting {
    pub limits: RiskLimits,
    /// The limits are not known. Orders that add risk do not see the price and keep waiting, because
    /// an armed switch would end them for good. Show them the prices they missed later.
    pub exits_only: bool,
}

impl From<&RiskLimits> for ForWaiting {
    fn from(limits: &RiskLimits) -> Self {
        Self {
            limits: *limits,
            exits_only: false,
        }
    }
}

const HALTED: &str = "trading is halted by the kill switch in the settings file: orders that add risk are refused, \
                      exits still pass";

fn unknown(why: &str) -> String {
    format!(
        "the risk limits are not known, so only orders that reduce a position are accepted: {why}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::waiting::on_price;
    use rust_decimal_macros::dec;
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use stockwise_bus::{Clock, WallClock};
    use stockwise_engine::{CostModel, fill::price_quote};
    use stockwise_types::{
        Currency, ExecutionEvent, MarketEvent, Money, OrderIntent, OrderType, Price, SessionState,
        Tick, TimeInForce,
    };

    #[test]
    fn each_change_is_told_once() {
        let start = RiskLimits {
            max_order_notional: dec!(100),
            max_position_weight_pct: dec!(25),
            max_daily_loss: dec!(50),
            kill_switch_armed: false,
        };
        let file = Arc::new(Mutex::new(Ok(start)));
        let read = Arc::clone(&file);
        let mut risk = LiveRisk::new(start, Arc::new(move || read.lock().unwrap().clone()));
        let halted = RiskLimits {
            kill_switch_armed: true,
            ..start
        };
        let smaller = RiskLimits {
            max_order_notional: dec!(10),
            ..start
        };
        for (now, told) in [
            (Ok(start), ""),
            (Ok(halted), "trading is halted"),
            (Err("broken".to_string()), "not known"),
            (Ok(halted), "trading is halted"),
            (Ok(start), "trading goes on"),
            (Ok(smaller), "order 10,"),
            (Err("broken".to_string()), "broken"),
            (Ok(smaller), "read again"),
        ] {
            let stops = !matches!(&now, Ok(limits) if !limits.kill_switch_armed);
            *file.lock().unwrap() = now;
            let notes = risk.refresh();
            assert_eq!(notes.len(), usize::from(!told.is_empty()), "{notes:?}");
            assert!(notes.iter().all(|n| n.contains(told)), "{notes:?}");
            assert_eq!(risk.gate().kill_switch_armed, stops);
            assert!(risk.refresh().is_empty());
        }
    }

    /// What the waiting orders of an account do at `prices` while the limits are not known, and
    /// which of them still wait after that.
    fn unknown_limits(prices: &[(&str, Decimal)]) -> (Vec<String>, PaperBackplane) {
        let limits = RiskLimits {
            max_order_notional: dec!(100000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(100000),
            kill_switch_armed: false,
        };
        let px = |p| Price::try_new(p).unwrap();
        let marks = ["AAPL", "MSFT"].map(|s| (s.parse().unwrap(), px(dec!(100))));
        let marks = BTreeMap::from(marks);
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        let cash = Money::new(dec!(100000), Currency::USD);
        paper.deposit(cash).unwrap();
        for (id, symbol, side, order_type) in [
            ("start", "AAPL", Side::Buy, OrderType::Market),
            (
                "profit",
                "AAPL",
                Side::Sell,
                OrderType::Limit {
                    price: px(dec!(150)),
                },
            ),
            (
                "stop",
                "AAPL",
                Side::Sell,
                OrderType::Stop {
                    trigger: px(dec!(60)),
                },
            ),
            (
                "more",
                "AAPL",
                Side::Buy,
                OrderType::Limit {
                    price: px(dec!(50)),
                },
            ),
            (
                "other",
                "MSFT",
                Side::Buy,
                OrderType::Limit {
                    price: px(dec!(50)),
                },
            ),
        ] {
            let order = OrderIntent::Submit {
                client_order_id: id.into(),
                instrument: symbol.parse().unwrap(),
                side,
                qty: Qty::new(dec!(10)),
                order_type,
                tif: TimeInForce::Gtc,
            };
            let (now, free) = (px(dec!(100)), CostModel::none());
            let usd = Currency::USD;
            paper
                .execute_order_with_marks(&order, now, usd, &free, &limits, &marks)
                .unwrap();
        }
        let mut risk = LiveRisk::new(limits, Arc::new(|| Err("half written".into())));
        risk.refresh();
        let mut ended = Vec::new();
        for (symbol, price) in prices {
            let now_ns = WallClock::new().now_ns();
            let tick = MarketEvent::Tick(Tick {
                instrument: symbol.parse().unwrap(),
                ts_ns: now_ns,
                last: px(*price),
                size: Qty::ZERO,
                bid: None,
                ask: None,
                session: SessionState::Regular,
            });
            let events = on_price(&mut paper, &tick, risk.for_waiting(), &marks, now_ns);
            ended.extend(events.unwrap().iter().map(|e| {
                assert!(matches!(e, ExecutionEvent::Filled(_)), "{e:?}");
                e.client_order_id().to_string()
            }));
        }
        (ended, paper)
    }

    #[test]
    fn with_unknown_limits_only_exits_meet_a_price() {
        let waiting = |paper: &PaperBackplane| {
            let open = paper.open_orders().unwrap();
            open.into_iter()
                .map(|o| o.client_order_id)
                .collect::<Vec<_>>()
        };
        // Both entries are reached, and so is the stop.
        let (ended, mut paper) = unknown_limits(&[("AAPL", dec!(49)), ("MSFT", dec!(49))]);
        assert_eq!(ended, ["stop"]);
        assert_eq!(waiting(&paper), ["profit", "more", "other"]);
        assert!(
            paper
                .positions()
                .unwrap()
                .iter()
                .all(|p| p.net_qty().is_zero())
        );
        // Once the limits are known, the entries fill at the price they missed.
        let now_ns = WallClock::new().now_ns();
        let known = RiskLimits {
            max_order_notional: dec!(100000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(100000),
            kill_switch_armed: false,
        };
        let msft: InstrumentId = "MSFT".parse().unwrap();
        let missed = price_quote(msft, Price::try_new(dec!(49)).unwrap(), now_ns);
        let filled = on_price(&mut paper, &missed, &known, &BTreeMap::new(), now_ns).unwrap();
        assert_eq!(filled.len(), 1);
        assert_eq!(waiting(&paper), ["profit", "more"]);

        let (ended, paper) = unknown_limits(&[("AAPL", dec!(151))]);
        assert_eq!(ended, ["profit"]);
        assert_eq!(waiting(&paper), ["stop", "more", "other"]);

        // An exit that is larger than what is left closes the rest.
        let (_, mut paper) = unknown_limits(&[]);
        let sell = OrderIntent::Submit {
            client_order_id: "by hand".into(),
            instrument: "AAPL".parse().unwrap(),
            side: Side::Sell,
            qty: Qty::new(dec!(5)),
            order_type: OrderType::Market,
            tif: TimeInForce::Gtc,
        };
        let px = |p| Price::try_new(p).unwrap();
        let marks = BTreeMap::from([("AAPL".parse().unwrap(), px(dec!(100)))]);
        let (at, usd, free) = (px(dec!(100)), Currency::USD, CostModel::none());
        paper
            .execute_order_with_marks(&sell, at, usd, &free, &known, &marks)
            .unwrap();
        let unknown = ForWaiting {
            limits: known,
            exits_only: true,
        };
        // Later than the orders, or it could not fill them.
        let now_ns = WallClock::new().now_ns();
        let reached = price_quote("AAPL".parse().unwrap(), px(dec!(151)), now_ns);
        on_price(&mut paper, &reached, unknown, &marks, now_ns).unwrap();
        let held = paper.positions().unwrap();
        assert!(held.iter().all(|p| p.net_qty().is_zero()), "{held:?}");
    }
}
