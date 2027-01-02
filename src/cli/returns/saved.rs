//! The imported trades in the form the calculation needs, with an estimate where charges are not known.

use crate::cli::holdings::trades::Trade;
use anyhow::Result;
use chrono::{Datelike, NaiveDate, NaiveTime};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::BTreeMap;
use stockwise_engine::PriceList;
use stockwise_engine::returns::{Charge, DatedTrade, LeftOut, plain_name};
use stockwise_types::{InstrumentId, Side};

/// In UTC. A day of trading in India lies around it.
const NOON_IN_INDIA: NaiveTime = NaiveTime::from_hms_opt(6, 30, 0).unwrap();

#[derive(Default)]
pub(super) struct Saved {
    pub(super) trades: Vec<DatedTrade>,
    /// Shares that cannot be used, with the day of their first trade.
    pub(super) left_out: Vec<(NaiveDate, LeftOut)>,
    /// What was traded at Zerodha of a share on a day, sold or bought, without charges in the file.
    at_zerodha: BTreeMap<(InstrumentId, NaiveDate, bool), Decimal>,
}

impl Saved {
    /// Start a new broker's trades so depository charges are never shared across two brokers.
    pub(super) fn next_broker(&mut self) {
        self.at_zerodha.clear();
    }

    /// Add a trade. Charges that its file does not name are estimated from `list`, or left unknown.
    /// Returns whether `list` was used to estimate charges.
    pub(super) fn add(&mut self, trade: &Trade, list: Option<PriceList>) -> Result<bool> {
        /// Far above any real trade, and far below where the arithmetic ends.
        const LARGEST: Decimal = dec!(1_000_000_000_000);
        let usable = trade.quantity > Decimal::ZERO
            && trade.quantity <= LARGEST
            && (Decimal::ZERO..=LARGEST).contains(&trade.value)
            && (1990..=2200).contains(&trade.date.year());
        anyhow::ensure!(
            usable,
            "the saved trade {} of {} has an impossible date, quantity or value",
            trade.id,
            trade.date
        );
        let instrument: InstrumentId = trade.symbol.parse()?;
        if trade.currency != "INR" {
            let why = format!(
                "it was traded in {}, and the comparison is in rupees",
                trade.currency
            );
            self.leave_out(trade.date, plain_name(&instrument), why);
            return Ok(false);
        }
        #[cfg(feature = "personal")]
        let list = if instrument.is_amfi_fund() {
            None
        } else {
            list
        };
        let mut estimated = false;
        let charge = match (trade.charges, list) {
            (Some(known), _) => Charge::Known(known),
            (None, Some(list)) => {
                estimated = true;
                let noon = trade.date.and_time(NOON_IN_INDIA).and_utc();
                let noon_ns = noon.timestamp_nanos_opt().unwrap_or(i64::MAX);
                let delivery = list.for_instrument(&instrument).at(noon_ns);
                let charges = |value| delivery.charges(trade.side, value).total().round_dp(2);
                Charge::Estimated(if list == PriceList::Zerodha {
                    // Its file has a line for each part of an order, and it takes the depository charge once
                    // for a share and day. So a trade costs what it adds to the charges of that day.
                    let sold = trade.side == Side::Sell;
                    let key = (instrument.clone(), trade.date, sold);
                    let day = self.at_zerodha.entry(key).or_default();
                    let before = charges(*day);
                    *day += trade.value;
                    charges(*day) - before
                } else {
                    charges(trade.value)
                })
            }
            (None, None) => Charge::Unknown,
        };
        self.trades.push(DatedTrade {
            instrument,
            day: trade.date,
            side: trade.side,
            qty: trade.quantity,
            value: trade.value,
            charge,
        });
        Ok(estimated)
    }

    fn leave_out(&mut self, day: NaiveDate, share: String, why: String) {
        let share: String = share.chars().filter(|c| !c.is_control()).collect();
        let one = LeftOut { share, why };
        match self.left_out.iter_mut().find(|(_, known)| *known == one) {
            Some((first, _)) => *first = day.min(*first),
            None => self.left_out.push((day, one)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// BSE takes less from 1 January 2027 on, and a trade counts with the charge of its own day.
    #[test]
    fn estimated_charges_go_by_the_day_of_the_trade() {
        let paid = |list, day: &str| {
            let trade = Trade {
                id: "1".into(),
                date: day.parse().unwrap(),
                time: None,
                side: Side::Buy,
                isin: "INE000A00001".into(),
                symbol: "MADEUP.BO".into(),
                name: "Made up".into(),
                exchange: "BSE".into(),
                quantity: dec!(1000),
                price: dec!(100),
                value: dec!(100000),
                currency: "INR".into(),
                charges: None,
            };
            let mut saved = Saved::default();
            saved.add(&trade, Some(list)).unwrap();
            match saved.trades[0].charge {
                Charge::Estimated(charge) => charge,
                ref other => panic!("{other:?}"),
            }
        };
        // Worked out by hand: 0.75 rupees less, and 18% GST on them.
        for (list, before, after) in [
            (PriceList::Zerodha, dec!(119.54), dec!(118.66)),
            (PriceList::Groww, dec!(143.14), dec!(142.26)),
        ] {
            assert_eq!(paid(list, "2026-12-31"), before);
            assert_eq!(paid(list, "2027-01-01"), after);
        }
    }

    #[cfg(feature = "personal")]
    #[test]
    fn amfi_mutual_fund_trades_skip_equity_charge_estimation() {
        let trade = Trade {
            id: "mf-1".into(),
            date: "2026-12-31".parse().unwrap(),
            time: None,
            side: Side::Buy,
            isin: "INF846K01EW2".into(),
            symbol: "AMFI:120503".into(),
            name: "Axis ELSS Tax Saver Fund Direct Growth".into(),
            exchange: "AMFI".into(),
            quantity: dec!(100),
            price: dec!(105.4321),
            value: dec!(10543.21),
            currency: "INR".into(),
            charges: None,
        };
        let mut saved = Saved::default();
        let estimated = saved.add(&trade, Some(PriceList::Zerodha)).unwrap();
        assert!(!estimated, "equity PriceList must be skipped for AMFI");
        assert!(matches!(saved.trades[0].charge, Charge::Unknown));
    }
}
