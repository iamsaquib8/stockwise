//! Which clock an instrument's exchange keeps.

use chrono::{DateTime, NaiveDate};
use stockwise_bus::TzRule;
use stockwise_types::{Currency, InstrumentId, exchange_suffix};

/// Where the clocks change. Everywhere else the UTC time of the open stays the same.
pub(super) fn time_zone(id: &InstrumentId) -> TzRule {
    let suffix = exchange_suffix(id.venue()).or_else(|| Some(id.symbol().rsplit_once('.')?.1));
    match suffix {
        _ if id.is_us_listing() => TzRule::UsEastern,
        Some("TO" | "V") => TzRule::UsEastern,
        Some(
            "L" | "DE" | "F" | "PA" | "AS" | "BR" | "MI" | "MC" | "SW" | "ST" | "CO" | "HE" | "OL"
            | "VI",
        ) => TzRule::Eu(0),
        Some("AX") => TzRule::AuEastern,
        // Johannesburg and Singapore never change their clocks.
        // New Zealand opens at 22:00 or 21:00 UTC the day before.
        Some("NZ") => TzRule::FixedMinutes(720),
        _ => TzRule::UTC,
    }
}

/// Whether the trading days and hours of the instrument's exchange can be carried over from one of
/// its bars to other days. Tel Aviv changes its clocks on other dates than Europe, has shorter
/// Fridays and traded on Sundays until 2026.
pub(super) fn hours_known(id: &InstrumentId) -> bool {
    !id.symbol().ends_with(".TA")
}

/// The date at the instrument's exchange, for "today" and "on Friday". Asian exchanges need their
/// own offset here: after midnight there, UTC is still on the day before.
pub(super) fn local_date(id: &InstrumentId, ts_ns: i64) -> NaiveDate {
    let suffix = exchange_suffix(id.venue()).or_else(|| Some(id.symbol().rsplit_once('.')?.1));
    let zone = match suffix {
        _ if id.is_us_listing() => TzRule::UsEastern,
        // By currency, because an index such as `^NSEI` names no exchange.
        _ if id.quote_currency().ok() == Some(Currency::INR) => TzRule::FixedMinutes(330),
        Some("HK" | "SI" | "SS" | "SZ" | "TW") => TzRule::FixedMinutes(480),
        Some("T" | "KS" | "KQ") => TzRule::FixedMinutes(540),
        Some("JO" | "TA") => TzRule::FixedMinutes(120),
        _ => time_zone(id),
    };
    zone.local_at(DateTime::from_timestamp_nanos(ts_ns))
        .date_naive()
}

/// When the date at the instrument's exchange is later than at `ts_ns`, to the hour.
pub(super) fn next_local_day(id: &InstrumentId, ts_ns: i64) -> i64 {
    const HOUR_NS: i64 = 3_600 * 1_000_000_000;
    let today = local_date(id, ts_ns);
    let hours = (1..=24).find(|h| local_date(id, ts_ns + h * HOUR_NS) > today);
    ts_ns + hours.unwrap_or(24) * HOUR_NS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(symbol: &str, at: &str) -> String {
        let ts = DateTime::parse_from_rfc3339(at).unwrap();
        let ts = ts.timestamp_nanos_opt().unwrap();
        local_date(&symbol.parse().unwrap(), ts).to_string()
    }

    #[test]
    fn an_indian_price_is_yesterdays_after_midnight_in_india() {
        let one_in_the_morning = "2026-12-22T19:30:00Z";
        for symbol in ["RELIANCE.NS", "NSE:RELIANCE", "500325.BO", "^NSEI"] {
            assert_eq!(date(symbol, one_in_the_morning), "2026-12-23", "{symbol}");
            assert_eq!(date(symbol, "2026-12-22T10:00:00Z"), "2026-12-22");
        }
        // New York is still trading on the 22nd.
        assert_eq!(date("AAPL", one_in_the_morning), "2026-12-22");
        assert_eq!(date("AAPL", "2026-12-23T00:55:00Z"), "2026-12-22");
        assert_eq!(date("^GSPC", "2026-12-23T00:55:00Z"), "2026-12-22");
        assert_eq!(date("BTC-USD", one_in_the_morning), "2026-12-22");
    }

    #[test]
    fn exchanges_whose_currency_the_feed_names_keep_their_own_clocks() {
        for (symbol, zone) in [
            ("VOD.L", TzRule::Eu(0)),
            ("LON:VWRL", TzRule::Eu(0)),
            ("MC.PA", TzRule::Eu(0)),
            ("ASML.AS", TzRule::Eu(0)),
            ("KBC.BR", TzRule::Eu(0)),
            ("VOLV-B.ST", TzRule::Eu(0)),
            ("SWX:NESN", TzRule::Eu(0)),
            ("D05.SI", TzRule::UTC),
            ("NPN.JO", TzRule::UTC),
        ] {
            let id: InstrumentId = symbol.parse().unwrap();
            assert_eq!(time_zone(&id), zone, "{symbol}");
            assert!(hours_known(&id), "{symbol}");
        }
        assert!(!hours_known(&"TEVA.TA".parse().unwrap()));
        assert_eq!(date("D05.SI", "2026-12-22T17:00:00Z"), "2026-12-23");
    }

    #[test]
    fn tokyo_opens_on_its_own_date() {
        assert_eq!(date("7203.T", "2026-12-22T23:59:00Z"), "2026-12-23");
    }
}
