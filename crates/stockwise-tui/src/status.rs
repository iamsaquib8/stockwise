//! What a row's price is worth right now: streamed, polled, late, failing, or simply closed.

use crate::app::WatchRow;
use crate::totals::fmt_age;
use stockwise_bus::hours::{session_day, session_ns};
use stockwise_types::SessionState;
use stockwise_venues::{SymbolStatus, route_venue};

const MINUTE_NS: i64 = 60_000_000_000;
/// A share that did not trade for this long is either closed or hardly traded.
const QUIET_NS: i64 = 30 * MINUTE_NS;
/// No session lasts this long, so an older price is from an earlier one.
const LAST_SESSION_NS: i64 = 8 * 60 * MINUTE_NS;

/// Whether the instrument's market is trading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Market {
    /// Trading, or no sign that it is not.
    Open,
    /// Open as far as the clock says, but without a recent trade.
    Quiet,
    /// Before the regular session.
    Early,
    /// After the regular session.
    Late,
    Closed,
}

impl WatchRow {
    /// The feed's word where it gives one, otherwise read from the age of the last trade:
    /// the chart feed marks every share quote as regular trading.
    pub(crate) fn market(&self, now_ns: i64) -> Market {
        match self.session {
            SessionState::PreMarket => return Market::Early,
            SessionState::PostMarket => return Market::Late,
            SessionState::Closed => return Market::Closed,
            SessionState::Regular => {}
        }
        let age = now_ns.saturating_sub(self.price_ts_ns);
        if self.last.is_none() || route_venue(&self.instrument) != "yahoo" || age < QUIET_NS {
            return Market::Open;
        }
        // By the exchange and not by the currency: London lists funds in dollars.
        let today = session_day(&self.instrument, now_ns);
        let open = session_ns(&self.instrument, today).is_none_or(|open| open.contains(&now_ns));
        if age < LAST_SESSION_NS && open {
            Market::Quiet
        } else {
            Market::Closed
        }
    }

    /// Mark and word for the STATE column. The mark says how the price arrives, the word
    /// what to make of it, so that neither depends on colour.
    pub(crate) fn state_label(&self, now_ns: i64) -> &'static str {
        if self.error.is_some() {
            return "✕ failing";
        }
        if self.last.is_none() {
            return "… loading";
        }
        if self.stale {
            return "! stale";
        }
        let streaming = self.status == SymbolStatus::Streaming;
        match (self.market(now_ns), streaming) {
            (Market::Closed, true) => "● closed",
            (Market::Closed, false) => "○ closed",
            (Market::Early, true) => "● pre-mkt",
            (Market::Early, false) => "○ pre-mkt",
            (Market::Late, true) => "● after-hrs",
            (Market::Late, false) => "○ after-hrs",
            (Market::Quiet, true) => "● no trade",
            (Market::Quiet, false) => "○ no trade",
            (Market::Open, true) => "● live",
            (Market::Open, false) if self.stream_error.is_some() => "↯ dropped",
            (Market::Open, false) => "○ polled",
        }
    }

    /// The same in a sentence, for the selected row.
    pub(crate) fn state_detail(&self, now_ns: i64) -> String {
        let name = self.instrument.symbol();
        let age = fmt_age(now_ns.saturating_sub(self.price_ts_ns));
        if let Some(error) = &self.error {
            return match self.last {
                Some(_) => format!("{name}: price is {age} old. {error}"),
                None => format!("{name}: {error}"),
            };
        }
        if self.last.is_none() {
            return format!("{name}: waiting for the first price");
        }
        if self.stale {
            return format!("{name}: no answer from {}, price is {age} old", self.venue);
        }
        match self.market(now_ns) {
            Market::Closed => format!("{name}: market closed, last trade {age} ago"),
            Market::Quiet => format!("{name}: no trade for {age}"),
            Market::Early => format!("{name}: pre-market price, {age} old"),
            Market::Late => format!("{name}: after-hours price, {age} old"),
            Market::Open => match &self.stream_error {
                Some(error) if self.status != SymbolStatus::Streaming => {
                    format!("{name}: stream dropped, polling until it is back ({error})")
                }
                _ if self.status == SymbolStatus::Streaming => format!("{name}: streamed live"),
                _ => format!("{name}: polled from {}", self.venue),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use stockwise_types::Price;

    const HOUR_NS: i64 = 60 * MINUTE_NS;
    /// 22 December 2026, 14:18 UTC: before New York opens, after Mumbai closed.
    const NOW: i64 = 1_797_949_080_000_000_000;

    fn row(symbol: &str, age_ns: i64) -> WatchRow {
        let mut row = WatchRow::new(symbol.parse().unwrap());
        row.last = Some(Price::try_new(dec!(100)).unwrap());
        row.price_ts_ns = NOW - age_ns;
        row.status = SymbolStatus::Polling;
        row
    }

    #[test]
    fn a_closed_market_is_not_called_stale_or_broken() {
        assert_eq!(row("AAPL", 17 * HOUR_NS).state_label(NOW), "○ closed");
        assert_eq!(row("RELIANCE.NS", 4 * HOUR_NS).state_label(NOW), "○ closed");
        assert_eq!(row("^NSEI", 4 * HOUR_NS).state_label(NOW), "○ closed");
        let detail = row("AAPL", 17 * HOUR_NS).state_detail(NOW);
        assert_eq!(detail, "AAPL: market closed, last trade 17h ago");

        // An open market with a rare trade is not closed, and crypto never is.
        let an_hour_later = NOW + HOUR_NS;
        assert_eq!(row("AAPL", 0).state_label(an_hour_later), "○ no trade");
        assert_eq!(row("AAPL", MINUTE_NS).state_label(NOW), "○ polled");
        assert_eq!(row("BTC-USD", 17 * HOUR_NS).state_label(NOW), "○ polled");
    }

    #[test]
    fn a_dollar_fund_in_london_keeps_the_hours_of_london() {
        use stockwise_types::{Qty, QuoteUnit, Tick};
        let label = |unit: &str, now: i64| {
            let mut row = row("CSPX.L", 0);
            let id: stockwise_types::InstrumentId = "CSPX.L".parse().unwrap();
            row.apply_tick(&Tick {
                instrument: id.with_unit(QuoteUnit::from_feed(unit).unwrap()),
                ts_ns: now - 40 * MINUTE_NS,
                last: Price::try_new(dec!(799)).unwrap(),
                size: Qty::new(dec!(0)),
                bid: None,
                ask: None,
                session: SessionState::Regular,
            });
            row.state_label(now)
        };
        // 10:00 and 17:00 in London, where trading ends at 16:30.
        let (open, closed) = (NOW - 258 * MINUTE_NS, NOW + 162 * MINUTE_NS);
        for unit in ["USD", "GBp"] {
            assert_eq!(label(unit, open), "○ no trade", "{unit}");
            assert_eq!(label(unit, closed), "○ closed", "{unit}");
        }
    }

    #[test]
    fn the_feed_decides_the_session_when_it_names_one() {
        let mut row = row("AAPL", MINUTE_NS);
        row.session = SessionState::PreMarket;
        assert_eq!(row.state_label(NOW), "○ pre-mkt");
        row.session = SessionState::PostMarket;
        row.status = SymbolStatus::Streaming;
        assert_eq!(row.state_label(NOW), "● after-hrs");
        row.session = SessionState::Closed;
        assert_eq!(row.state_label(NOW), "● closed");
    }

    #[test]
    fn every_feed_problem_has_its_own_word() {
        let mut row = row("BTC-USD", 0);
        row.status = SymbolStatus::Streaming;
        assert_eq!(row.state_label(NOW), "● live");
        row.status = SymbolStatus::Polling;
        row.stream_error = Some("reset".into());
        assert_eq!(row.state_label(NOW), "↯ dropped");
        assert!(
            row.state_detail(NOW)
                .contains("polling until it is back (reset)")
        );
        row.stale = true;
        assert_eq!(row.state_label(NOW), "! stale");
        row.error = Some("HTTP 500".into());
        assert_eq!(row.state_label(NOW), "✕ failing");
        assert!(row.state_detail(NOW).contains("HTTP 500"));
    }
}
