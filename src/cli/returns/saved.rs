//! The imported trades in the form the calculation needs, with an estimate where charges are not known.

use crate::cli::holdings::trades::Trade;
use anyhow::Result;
use chrono::{Datelike, NaiveDate};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::BTreeMap;
use stockwise_engine::PriceList;
use stockwise_engine::returns::{Charge, DatedTrade, LeftOut, plain_name};
use stockwise_types::{InstrumentId, Side};

#[derive(Default)]
pub(super) struct Saved {
    pub(super) trades: Vec<DatedTrade>,
    /// Shares that cannot be used, with the day of their first trade.
    pub(super) left_out: Vec<(NaiveDate, LeftOut)>,
    /// What was traded at Zerodha of a share on a day, sold or bought, without charges in the file.
    at_zerodha: BTreeMap<(InstrumentId, NaiveDate, bool), Decimal>,
}

impl Saved {
    /// Add a trade. Charges that its file does not name are estimated from `list`.
    pub(super) fn add(&mut self, trade: &Trade, list: PriceList) -> Result<()> {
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
            return Ok(());
        }
        let charge = match trade.charges {
            Some(known) => Charge::Known(known),
            None => {
                let delivery = list.for_instrument(&instrument);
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
        };
        self.trades.push(DatedTrade {
            instrument,
            day: trade.date,
            side: trade.side,
            qty: trade.quantity,
            value: trade.value,
            charge,
        });
        Ok(())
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
