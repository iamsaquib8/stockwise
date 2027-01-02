//! What a row's price is worth right now: streamed, polled, late, failing, or simply closed.

use crate::app::{DeskState, WatchRow};
use crate::totals::fmt_age;
use stockwise_bus::holidays::{
    DayStatus, ExtraDays, closed_holiday, day_status, exchange_date, list_ended_notes,
    next_holiday_items, session_window_ns,
};
use stockwise_bus::hours::{session_day, session_ns};
use stockwise_types::{InstrumentId, SessionState};
use stockwise_venues::{SymbolStatus, route_venue};

const MINUTE_NS: i64 = 60_000_000_000;
/// A share that did not trade for this long is either closed or hardly traded.
const QUIET_NS: i64 = 30 * MINUTE_NS;
/// No session lasts this long, so an older price is from an earlier one.
const LAST_SESSION_NS: i64 = 8 * 60 * MINUTE_NS;

/// What kind of message the status line has. The words say it too: the color only helps to see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tone {
    /// The answer to a key.
    Plain,
    /// Something was done.
    Good,
    Warning,
    /// Something failed or is blocked.
    Bad,
}

impl DeskState {
    /// Show `text` in the status line.
    pub(crate) fn say(&mut self, tone: Tone, text: String) {
        self.status_line.clone_from(&text);
        self.toned = Some((tone, text));
    }

    /// What kind of message the status line has now.
    pub(crate) fn tone(&self) -> Tone {
        let toned = self.toned.as_ref();
        let toned = toned.filter(|(_, text)| *text == self.status_line);
        toned.map_or(Tone::Warning, |(tone, _)| *tone)
    }
}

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
    /// Full-day closure on a known exchange holiday (when no regular price exists for today).
    Holiday,
    Closed,
}

impl WatchRow {
    /// Known holiday name for today at the exchange, unless a regular price from today wins.
    pub(crate) fn holiday_name(&self, now_ns: i64, extra: &ExtraDays) -> Option<String> {
        let today = exchange_date(&self.instrument, now_ns);
        if self.last.is_some()
            && self.price_ts_ns > 0
            && exchange_date(&self.instrument, self.price_ts_ns) == today
        {
            return None;
        }
        closed_holiday(&self.instrument, today, extra)
    }

    /// The feed's word where it gives one, otherwise read from the age of the last trade:
    /// the chart feed marks every share quote as regular trading.
    pub(crate) fn market_with(&self, now_ns: i64, extra: &ExtraDays) -> Market {
        match self.session {
            SessionState::PreMarket => return Market::Early,
            SessionState::PostMarket => return Market::Late,
            SessionState::Closed => {
                if route_venue(&self.instrument) == "yahoo"
                    && self.last.is_some()
                    && self.holiday_name(now_ns, extra).is_some()
                {
                    return Market::Holiday;
                }
                return Market::Closed;
            }
            SessionState::Regular => {}
        }
        let age = now_ns.saturating_sub(self.price_ts_ns);
        if self.last.is_none() || route_venue(&self.instrument) != "yahoo" || age < QUIET_NS {
            return Market::Open;
        }
        if self.holiday_name(now_ns, extra).is_some() {
            return Market::Holiday;
        }
        // By the exchange and not by the currency: London lists funds in dollars.
        let local_date = exchange_date(&self.instrument, now_ns);
        let open = match day_status(&self.instrument, local_date, extra) {
            DayStatus::SpecialSession { .. } => {
                session_window_ns(&self.instrument, local_date, extra)
                    .is_none_or(|window| window.contains(&now_ns))
            }
            _ => {
                let today = session_day(&self.instrument, now_ns);
                session_ns(&self.instrument, today).is_none_or(|open| open.contains(&now_ns))
            }
        };
        if age < LAST_SESSION_NS && open {
            Market::Quiet
        } else {
            Market::Closed
        }
    }

    /// Mark and word for the STATE column, accounting for user-added `[[holidays]]` entries.
    /// The mark says how the price arrives, the word what to make of it, so that neither depends
    /// on colour.
    pub(crate) fn state_label_with(&self, now_ns: i64, extra: &ExtraDays) -> &'static str {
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
        match (self.market_with(now_ns, extra), streaming) {
            (Market::Holiday, true) => "● holiday",
            (Market::Holiday, false) => "○ holiday",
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

    /// The same in a sentence, for the selected row, accounting for user-added `[[holidays]]`
    /// entries.
    pub(crate) fn state_detail_with(&self, now_ns: i64, extra: &ExtraDays) -> String {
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
        match self.market_with(now_ns, extra) {
            Market::Holiday => {
                let why = self
                    .holiday_name(now_ns, extra)
                    .map_or_else(String::new, |holiday| format!(" ({holiday})"));
                format!("{name}: holiday{why}, last trade {age} ago")
            }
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

/// How the prices of the lists on the screen arrive, in two words: a mark and its meaning. `None` without a list.
pub(crate) fn feed_health(state: &DeskState) -> Option<(char, String)> {
    let other = state.split.as_ref().and_then(|o| state.groups.get(o.group));
    let rows = state.active_group_state().into_iter().chain(other);
    let rows: Vec<&WatchRow> = rows.flat_map(|group| &group.rows).collect();
    let marks = rows.iter().map(|row| {
        let label = row.state_label_with(state.now_ns, &state.holidays);
        label.chars().next().unwrap_or(' ')
    });
    let marks: Vec<char> = marks.collect();
    let bad = marks
        .iter()
        // One with a dropped stream is polled, and so it is current.
        .filter(|mark| matches!(mark, '✕' | '!'))
        .count();
    let any = |status| rows.iter().any(|row| row.status == status);
    Some(match bad {
        _ if rows.is_empty() => return None,
        0 if any(SymbolStatus::Streaming) => ('●', "live".into()),
        0 if any(SymbolStatus::Polling) => ('○', "polled".into()),
        0 => ('…', "loading".into()),
        bad => ('✕', format!("{bad} of {} not current", rows.len())),
    })
}

/// Summary lines for the desk naming the next known holiday per market on screen and any
/// built-in holiday list that has ended.
pub(crate) fn holiday_lines(state: &DeskState) -> Vec<String> {
    if state.now_ns <= 0 {
        return Vec::new();
    }
    let ids: Vec<InstrumentId> = state.rows().map(|r| r.instrument.clone()).collect();
    let mut lines = Vec::new();
    let next = next_holiday_items(&ids, state.now_ns, &state.holidays);
    if !next.is_empty() {
        let parts: Vec<String> = next
            .into_iter()
            .map(|h| format!("{} {} {}", h.market, h.date.format("%-d %b %Y"), h.name))
            .collect();
        lines.push(format!("Next holiday: {}", parts.join(" · ")));
    }
    lines.extend(list_ended_notes(&ids, state.now_ns));
    lines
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
        let extra = ExtraDays::default();
        assert_eq!(
            row("AAPL", 17 * HOUR_NS).state_label_with(NOW, &extra),
            "○ closed"
        );
        assert_eq!(
            row("RELIANCE.NS", 4 * HOUR_NS).state_label_with(NOW, &extra),
            "○ closed"
        );
        assert_eq!(
            row("^NSEI", 4 * HOUR_NS).state_label_with(NOW, &extra),
            "○ closed"
        );
        let detail = row("AAPL", 17 * HOUR_NS).state_detail_with(NOW, &extra);
        assert_eq!(detail, "AAPL: market closed, last trade 17h ago");

        // An open market with a rare trade is not closed, and crypto never is.
        let an_hour_later = NOW + HOUR_NS;
        assert_eq!(
            row("AAPL", 0).state_label_with(an_hour_later, &extra),
            "○ no trade"
        );
        assert_eq!(
            row("AAPL", MINUTE_NS).state_label_with(NOW, &extra),
            "○ polled"
        );
        assert_eq!(
            row("BTC-USD", 17 * HOUR_NS).state_label_with(NOW, &extra),
            "○ polled"
        );
    }

    #[test]
    fn a_dollar_fund_in_london_keeps_the_hours_of_london() {
        use stockwise_types::{Qty, QuoteUnit, Tick};
        let extra = ExtraDays::default();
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
            row.state_label_with(now, &extra)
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
        let extra = ExtraDays::default();
        let mut row = row("AAPL", MINUTE_NS);
        row.session = SessionState::PreMarket;
        assert_eq!(row.state_label_with(NOW, &extra), "○ pre-mkt");
        row.session = SessionState::PostMarket;
        row.status = SymbolStatus::Streaming;
        assert_eq!(row.state_label_with(NOW, &extra), "● after-hrs");
        row.session = SessionState::Closed;
        assert_eq!(row.state_label_with(NOW, &extra), "● closed");
    }

    #[test]
    fn the_bottom_line_says_how_prices_arrive() {
        let ids = ["BTC-USD", "ETH-USD"].map(|s| s.parse().unwrap()).to_vec();
        let group = crate::WatchGroupState::new("coins", ids);
        let usd = stockwise_types::Currency::USD;
        let mut state = DeskState::new(vec![group], usd, 1_000);
        let says = |state: &DeskState| feed_health(state).unwrap().1;
        assert_eq!(says(&state), "loading");
        for (row, status) in [(0, SymbolStatus::Polling), (1, SymbolStatus::Streaming)] {
            let row = &mut state.groups[0].rows[row];
            row.status = status;
            row.last = Some(stockwise_types::Price::try_new(rust_decimal::Decimal::ONE).unwrap());
        }
        assert_eq!(says(&state), "live");
        state.groups[0].rows[1].status = SymbolStatus::Polling;
        state.groups[0].rows[1].stream_error = Some("closed".into());
        assert_eq!(says(&state), "polled");
        state.groups[0].rows[0].error = Some("no answer".into());
        assert_eq!(says(&state), "1 of 2 not current");
        let screen = crate::render_text(&state, 160, 30);
        assert!(screen.contains("✕ 1 of 2 not current"), "{screen}");
        state.groups.clear();
        assert_eq!(feed_health(&state), None);
    }

    #[test]
    fn every_feed_problem_has_its_own_word() {
        let extra = ExtraDays::default();
        let mut row = row("BTC-USD", 0);
        row.status = SymbolStatus::Streaming;
        assert_eq!(row.state_label_with(NOW, &extra), "● live");
        row.status = SymbolStatus::Polling;
        row.stream_error = Some("reset".into());
        assert_eq!(row.state_label_with(NOW, &extra), "↯ dropped");
        assert!(
            row.state_detail_with(NOW, &extra)
                .contains("polling until it is back (reset)")
        );
        row.stale = true;
        assert_eq!(row.state_label_with(NOW, &extra), "! stale");
        row.error = Some("HTTP 500".into());
        assert_eq!(row.state_label_with(NOW, &extra), "✕ failing");
        assert!(row.state_detail_with(NOW, &extra).contains("HTTP 500"));
    }

    #[test]
    fn a_known_holiday_is_named_and_a_price_wins_over_it() {
        let extra = ExtraDays::default();
        // 26 Jan 2026 05:30 UTC = 11:00 IST (Republic Day on NSE).
        let republic = 1_769_405_400_000_000_000_i64;
        let mut infy = row("INFY.NS", 0);
        // Last trade was on Friday 23 Jan 2026 (66h earlier).
        infy.price_ts_ns = republic - 66 * HOUR_NS;
        assert_eq!(infy.state_label_with(republic, &extra), "○ holiday");
        assert!(
            infy.state_detail_with(republic, &extra)
                .contains("Republic Day"),
            "{}",
            infy.state_detail_with(republic, &extra)
        );
        // A regular price from today wins over the holiday list.
        infy.price_ts_ns = republic - MINUTE_NS;
        assert_eq!(infy.state_label_with(republic, &extra), "○ polled");
        assert!(
            !infy
                .state_detail_with(republic, &extra)
                .contains("Republic Day")
        );
    }

    #[test]
    fn desk_shows_next_holiday_and_list_ended_note() {
        use crate::{DeskState, WatchGroupState};
        use stockwise_bus::holidays::{ExtraDay, HolidayScope};
        use stockwise_types::Currency;

        let groups = vec![WatchGroupState::new(
            "core",
            vec!["INFY.NS".parse().unwrap(), "NYSE:IBM".parse().unwrap()],
        )];
        let mut state = DeskState::new(groups, Currency::USD, 1000);
        // 2026-12-27 10:00 UTC
        state.now_ns = 1_798_365_600_000_000_000;
        let lines = holiday_lines(&state);
        assert_eq!(
            lines,
            vec!["Next holiday: NSE 26 Jan 2027 Republic Day · NYSE 1 Jan 2027 New Year's Day"]
        );

        state.holidays = ExtraDays::new(vec![ExtraDay {
            scope: HolidayScope::Nse,
            date: stockwise_bus::holidays::NaiveDate::from_ymd_opt(2027, 1, 12).unwrap(),
            name: "Local test day".into(),
            session: None,
        }]);
        let lines = holiday_lines(&state);
        assert_eq!(
            lines,
            vec!["Next holiday: NSE 12 Jan 2027 Local test day · NYSE 1 Jan 2027 New Year's Day"]
        );

        // 2028-01-03 12:00 UTC (after last year of built-in list)
        state.now_ns = 1_830_513_600_000_000_000;
        state.holidays = ExtraDays::default();
        let ended = holiday_lines(&state);
        assert_eq!(ended.len(), 2, "{ended:?}");
        assert!(ended[0].contains("NSE holiday list ended after 2027"));
        assert!(ended[1].contains("NYSE holiday list ended after 2027"));
    }

    #[test]
    fn special_weekend_session_uses_its_announced_hours() {
        let extra = ExtraDays::default();
        // Sunday 1 Feb 2026: Budget session 09:15–15:30 IST = 03:45–10:00 UTC.
        // 10:00 IST = 04:30 UTC (inside session), with last trade 40 min earlier.
        let during = 1_769_920_200_000_000_000_i64;
        let mut infy = row("INFY.NS", 0);
        infy.price_ts_ns = during - 40 * MINUTE_NS;
        assert_eq!(infy.state_label_with(during, &extra), "○ no trade");
        // After close (16:00 IST = 10:30 UTC).
        let after = 1_769_941_800_000_000_000_i64;
        infy.price_ts_ns = after - 40 * MINUTE_NS;
        assert_eq!(infy.state_label_with(after, &extra), "○ closed");
    }
}
