//! Built-in trading holidays and special weekend/holiday sessions for exchanges whose official
//! notices were verified directly, plus user-added days from `stockwise.toml`.
//!
//! Nothing is downloaded at runtime. Early closes are not part of this list.
//!
//! Coverage:
//! - NSE 2026–2027 (verified directly from official NSE PDFs below)
//! - BSE 2026–2027 (verified directly from official BSE notices/PDFs below)
//! - NYSE 2027 only (verified directly from `nyse.com/markets/hours-calendars`; 2026 was removed
//!   from that page and `ir.theice.com` returned HTTP 403, so NYSE 2026 is left out)
//! - Nasdaq 2026–2027 left out (`nasdaq.com/market-activity/stock-market-holiday-schedule` timed
//!   out and `nasdaqtrader.com/Trader.aspx?id=Calendar` redirects there; `ETA2026-79` alone does
//!   not list the full years, so Nasdaq dates are not copied from NYSE or from memory; plain US
//!   symbols without an explicit exchange such as `AAPL` use NYSE's list by project decision)
//!
//! Every date is the local calendar date at the exchange, never UTC and never the local machine's
//! time zone. A regular price always wins over this list: callers pass `has_regular_price` to
//! [`is_closed_effective`] or check bar dates first.

use crate::TzRule;
pub use chrono::NaiveDate;
use chrono::{DateTime, Datelike, Weekday};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::str::FromStr;
use stockwise_types::{InstrumentId, exchange_suffix};

const MINUTE_NS: i64 = 60 * 1_000_000_000;
const DAY_NS: i64 = 1_440 * MINUTE_NS;

/// Official holiday entry in a built-in table.
struct HolidayEntry {
    year: i32,
    month: u32,
    day: u32,
    name: &'static str,
}

/// Official special trading session on a weekend or holiday.
struct SessionEntry {
    year: i32,
    month: u32,
    day: u32,
    name: &'static str,
    /// Minutes after local exchange midnight, or `None` when timings are not yet notified.
    open_minute: Option<u16>,
    close_minute: Option<u16>,
}

const fn h(year: i32, month: u32, day: u32, name: &'static str) -> HolidayEntry {
    HolidayEntry {
        year,
        month,
        day,
        name,
    }
}

const fn s(
    year: i32,
    month: u32,
    day: u32,
    name: &'static str,
    open_minute: Option<u16>,
    close_minute: Option<u16>,
) -> SessionEntry {
    SessionEntry {
        year,
        month,
        day,
        name,
        open_minute,
        close_minute,
    }
}

const NSE_LAST_YEAR: i32 = 2027;
const BSE_LAST_YEAR: i32 = 2027;
const NYSE_LAST_YEAR: i32 = 2027;

// NSE 2026 weekday trading holidays (Capital Market segment):
// - Annual list (15 days): NSE/CMTR/71775 (Circular Ref. No. 172/2025, 12 Dec 2025)
//   https://nsearchives.nseindia.com/content/circulars/CMTR71775.pdf
// - Added holiday (1 day, 15 Jan): NSE/CMTR/72260 (Circular Ref. No. 07/2026, 12 Jan 2026)
//   https://nsearchives.nseindia.com/content/circulars/CMTR72260.pdf
// NSE 2027 weekday trading holidays (10 days, incl. 29 Oct Diwali Laxmi Pujan with Muhurat):
// - NSE/CMTR/78111 (Circular Ref. No. 173/2026, 22 Dec 2026)
//   https://nsearchives.nseindia.com/content/circulars/CMTR78111.pdf
// Weekend holidays that have no trading session (e.g. 15 Aug, 15 Feb 2026) are omitted because
// weekends are already closed unless listed in `NSE_SESSIONS`.
const NSE_HOLIDAYS: &[HolidayEntry] = &[
    // 2026 (15 annual + 1 added = 16)
    h(2026, 1, 15, "Municipal Corporation Election in Maharashtra"),
    h(2026, 1, 26, "Republic Day"),
    h(2026, 3, 3, "Holi"),
    h(2026, 3, 26, "Shri Ram Navami"),
    h(2026, 3, 31, "Shri Mahavir Jayanti"),
    h(2026, 4, 3, "Good Friday"),
    h(2026, 4, 14, "Dr. Baba Saheb Ambedkar Jayanti"),
    h(2026, 5, 1, "Maharashtra Day"),
    h(2026, 5, 28, "Bakri Id"),
    h(2026, 6, 26, "Muharram"),
    h(2026, 9, 14, "Ganesh Chaturthi"),
    h(2026, 10, 2, "Mahatma Gandhi Jayanti"),
    h(2026, 10, 20, "Dussehra"),
    h(2026, 11, 10, "Diwali-Balipratipada"),
    h(2026, 11, 24, "Prakash Gurpurb Sri Guru Nanak Dev"),
    h(2026, 12, 25, "Christmas"),
    // 2027 (10 days; 29 Oct also has a Muhurat Trading session in `NSE_SESSIONS`)
    h(2027, 1, 26, "Republic Day"),
    h(2027, 3, 10, "Id-Ul-Fitr (Ramadan Eid)"),
    h(2027, 3, 22, "Holi"),
    h(2027, 3, 26, "Good Friday"),
    h(2027, 4, 14, "Dr. Baba Saheb Ambedkar Jayanti"),
    h(2027, 4, 15, "Shri Ram Navami"),
    h(2027, 4, 19, "Shri Mahavir Jayanti"),
    h(2027, 5, 17, "Bakri Id"),
    h(2027, 6, 16, "Muharram"),
    h(2027, 10, 29, "Diwali Laxmi Pujan"),
];

// NSE special trading sessions on weekends or holidays:
// - 2026-02-01 (Sun) Union Budget: Normal Market 09:15–15:30 IST.
//   Source: NSE/CMTR/72349 (Circular Ref. No. 11/2026, 16 Jan 2026)
//   https://nsearchives.nseindia.com/content/circulars/CMTR72349.pdf
// - 2026-11-08 (Sun) Muhurat Trading: Continuous Trading 14:20–15:30 IST.
//   Source: NSE/CMTR/76941 (Circular Ref. No. 149/2026, 19 Oct 2026)
//   https://nsearchives.nseindia.com/content/circulars/CMTR76941.pdf
// - 2027-10-29 (Fri) Muhurat Trading: timings to be notified subsequently (left `None`).
//   Source: NSE/CMTR/78111 (Circular Ref. No. 173/2026, 22 Dec 2026)
//   https://nsearchives.nseindia.com/content/circulars/CMTR78111.pdf
const NSE_SESSIONS: &[SessionEntry] = &[
    s(
        2026,
        2,
        1,
        "Union Budget",
        Some(9 * 60 + 15),
        Some(15 * 60 + 30),
    ),
    s(
        2026,
        11,
        8,
        "Muhurat Trading",
        Some(14 * 60 + 20),
        Some(15 * 60 + 30),
    ),
    s(2027, 10, 29, "Muhurat Trading", None, None),
];

// BSE 2026 weekday trading holidays (Equity and Equity Derivatives segments):
// - Annual list (15 days): Notice No. 20251212-8 (12 Dec 2025)
//   https://www.bseindia.com/markets/MarketInfo/DispNewNoticesCirculars.aspx?page=20251212-8
// - Added holiday (1 day, 15 Jan): Notice No. 20260112-8 (12 Jan 2026)
//   https://www.bseindia.com/markets/MarketInfo/DispNewNoticesCirculars.aspx?page=20260112-8
// BSE 2027 weekday trading holidays (10 days, incl. 29 Oct Diwali Laxmi Pujan with Muhurat):
// - Notice No. 20261222-8 (22 Dec 2026)
//   https://www.bseindia.com/downloads/UploadDocs/Notices/20261222-8/20261222-8.pdf
const BSE_HOLIDAYS: &[HolidayEntry] = &[
    // 2026 (15 annual + 1 added = 16)
    h(
        2026,
        1,
        15,
        "Municipal Corporation Elections in Maharashtra",
    ),
    h(2026, 1, 26, "Republic Day"),
    h(2026, 3, 3, "Holi"),
    h(2026, 3, 26, "Shri Ram Navami"),
    h(2026, 3, 31, "Shri Mahavir Jayanti"),
    h(2026, 4, 3, "Good Friday"),
    h(2026, 4, 14, "Dr. Babasaheb Ambedkar Jayanti"),
    h(2026, 5, 1, "Maharashtra Day"),
    h(2026, 5, 28, "Bakri Id"),
    h(2026, 6, 26, "Muharram"),
    h(2026, 9, 14, "Ganesh Chaturthi"),
    h(2026, 10, 2, "Mahatma Gandhi Jayanti"),
    h(2026, 10, 20, "Dussehra"),
    h(2026, 11, 10, "Diwali Balipratipada"),
    h(2026, 11, 24, "Prakash Gurpurb Sri Guru Nanak Dev"),
    h(2026, 12, 25, "Christmas"),
    // 2027 (10 days; 29 Oct also has a Muhurat Trading session in `BSE_SESSIONS`)
    h(2027, 1, 26, "Republic Day"),
    h(2027, 3, 10, "Ramzan Id (Id-Ul-Fitr)"),
    h(2027, 3, 22, "Holi"),
    h(2027, 3, 26, "Good Friday"),
    h(2027, 4, 14, "Dr. Babasaheb Ambedkar Jayanti"),
    h(2027, 4, 15, "Shri Ram Navami"),
    h(2027, 4, 19, "Shri Mahavir Jayanti"),
    h(2027, 5, 17, "Bakri Id"),
    h(2027, 6, 16, "Muharram"),
    h(2027, 10, 29, "Diwali Laxmi Pujan"),
];

// BSE special trading sessions on weekends or holidays:
// - 2026-02-01 (Sun) Union Budget: Continuous Trading 09:15–15:30 IST.
//   Source: Notice No. 20260116-33 (16 Jan 2026)
//   https://www.bseindia.com/markets/MarketInfo/DispNewNoticesCirculars.aspx?page=20260116-33
// - 2026-11-08 (Sun) Muhurat Trading: Continuous Trading 14:20–15:30 IST.
//   Source: Notice No. 20261019-9 (19 Oct 2026)
//   https://www.bseindia.com/downloads/UploadDocs/Notices/20261019-9/20261019-9.pdf
// - 2027-10-29 (Fri) Muhurat Trading: timings to be notified subsequently (left `None`).
//   Source: Notice No. 20261222-8 (22 Dec 2026)
//   https://www.bseindia.com/downloads/UploadDocs/Notices/20261222-8/20261222-8.pdf
const BSE_SESSIONS: &[SessionEntry] = &[
    s(
        2026,
        2,
        1,
        "Union Budget",
        Some(9 * 60 + 15),
        Some(15 * 60 + 30),
    ),
    s(
        2026,
        11,
        8,
        "Muhurat Trading",
        Some(14 * 60 + 20),
        Some(15 * 60 + 30),
    ),
    s(2027, 10, 29, "Muhurat Trading", None, None),
];

// NYSE 2027 full-day closures (applies to NYSE, NYSE American, NYSE Arca, NYSE National, NYSE Texas):
// Source: https://www.nyse.com/markets/hours-calendars (fetched directly on 2026-12-27).
// Early closes (such as Friday, 26 November 2027) are intentionally excluded.
// 2026 is intentionally left out because nyse.com/markets/hours-calendars now shows 2027–2029 only
// and ir.theice.com returned HTTP 403.
const NYSE_HOLIDAYS: &[HolidayEntry] = &[
    h(2027, 1, 1, "New Year's Day"),
    h(2027, 1, 18, "Martin Luther King, Jr. Day"),
    h(2027, 2, 15, "Washington's Birthday"),
    h(2027, 3, 26, "Good Friday"),
    h(2027, 5, 31, "Memorial Day"),
    h(
        2027,
        6,
        18,
        "Juneteenth National Independence Day (observed)",
    ),
    h(2027, 7, 5, "Independence Day (observed)"),
    h(2027, 9, 6, "Labor Day"),
    h(2027, 11, 25, "Thanksgiving Day"),
    h(2027, 12, 24, "Christmas Day (observed)"),
];

// Nasdaq 2026–2027 left out: https://www.nasdaq.com/market-activity/stock-market-holiday-schedule
// timed out and https://www.nasdaqtrader.com/Trader.aspx?id=Calendar redirects there. Equity
// Trader Alert #2026-79 alone covers only Christmas 2026 / New Year's (and contains a typo for
// "Friday, January 1, 2026"), so no full Nasdaq year is typed in here.
const NASDAQ_HOLIDAYS: &[HolidayEntry] = &[];

/// An exchange with a built-in holiday calendar slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Market {
    Nse,
    Bse,
    Nyse,
    Nasdaq,
}

impl Market {
    /// Canonical uppercase exchange name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Nse => "NSE",
            Self::Bse => "BSE",
            Self::Nyse => "NYSE",
            Self::Nasdaq => "NASDAQ",
        }
    }

    /// Time zone of the exchange's trading calendar.
    #[must_use]
    pub const fn tz(self) -> TzRule {
        match self {
            Self::Nse | Self::Bse => TzRule::IST,
            Self::Nyse | Self::Nasdaq => TzRule::UsEastern,
        }
    }

    /// The last calendar year covered by this market's built-in list, or `None` if no year was
    /// verified from an official notice.
    #[must_use]
    pub const fn last_year(self) -> Option<i32> {
        match self {
            Self::Nse => Some(NSE_LAST_YEAR),
            Self::Bse => Some(BSE_LAST_YEAR),
            Self::Nyse => Some(NYSE_LAST_YEAR),
            Self::Nasdaq => None,
        }
    }

    /// Map an instrument to its [`Market`].
    ///
    /// Plain US symbols on venue `AUTO` (such as `AAPL` and `^GSPC`) use [`Self::Nyse`] because
    /// NYSE and Nasdaq close on the same days as a rule, and a regular price always wins over the
    /// list. Explicit `NASDAQ:` symbols stay on [`Self::Nasdaq`].
    #[must_use]
    pub fn from_instrument(id: &InstrumentId) -> Option<Self> {
        let sym = id.symbol();
        match id.venue() {
            "NSE" | "NSE_EQ" => Some(Self::Nse),
            "BSE" | "BSE_EQ" => Some(Self::Bse),
            "NYSE" | "AMEX" | "ARCA" | "NYSEARCA" => Some(Self::Nyse),
            "NASDAQ" => Some(Self::Nasdaq),
            _ if sym.ends_with(".NS")
                || sym.starts_with("^NSE")
                || sym.starts_with("^CNX")
                || sym.starts_with("^INDIAVIX") =>
            {
                Some(Self::Nse)
            }
            _ if sym.ends_with(".BO") || sym.starts_with("^BSE") => Some(Self::Bse),
            _ if id.is_us_listing() => Some(Self::Nyse),
            _ => None,
        }
    }

    const fn holidays(self) -> &'static [HolidayEntry] {
        match self {
            Self::Nse => NSE_HOLIDAYS,
            Self::Bse => BSE_HOLIDAYS,
            Self::Nyse => NYSE_HOLIDAYS,
            Self::Nasdaq => NASDAQ_HOLIDAYS,
        }
    }

    const fn sessions(self) -> &'static [SessionEntry] {
        match self {
            Self::Nse => NSE_SESSIONS,
            Self::Bse => BSE_SESSIONS,
            Self::Nyse | Self::Nasdaq => &[],
        }
    }
}

/// Which exchange(s) a user-added `[[holidays]]` entry in `stockwise.toml` applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum HolidayScope {
    Nse,
    Bse,
    Nyse,
    Nasdaq,
    /// Applies to both NSE and BSE listings and Indian indices.
    India,
    /// Applies to all US listings, including `AUTO:AAPL` and `^GSPC`.
    Us,
}

impl HolidayScope {
    /// Canonical uppercase label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Nse => "NSE",
            Self::Bse => "BSE",
            Self::Nyse => "NYSE",
            Self::Nasdaq => "NASDAQ",
            Self::India => "INDIA",
            Self::Us => "US",
        }
    }

    /// Higher value wins when two user entries cover the same instrument and date.
    const fn specificity(self) -> u8 {
        match self {
            Self::India | Self::Us => 1,
            Self::Nse | Self::Bse | Self::Nyse | Self::Nasdaq => 2,
        }
    }

    /// Whether this scope applies to `id`.
    #[must_use]
    pub fn matches(self, id: &InstrumentId) -> bool {
        match self {
            Self::Nse => Market::from_instrument(id) == Some(Market::Nse),
            Self::Bse => Market::from_instrument(id) == Some(Market::Bse),
            Self::Nyse => Market::from_instrument(id) == Some(Market::Nyse),
            Self::Nasdaq => Market::from_instrument(id) == Some(Market::Nasdaq),
            Self::India => id.is_indian_market(),
            Self::Us => id.is_us_listing(),
        }
    }
}

impl FromStr for HolidayScope {
    type Err = ();

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "NSE" => Ok(Self::Nse),
            "BSE" => Ok(Self::Bse),
            "NYSE" => Ok(Self::Nyse),
            "NASDAQ" => Ok(Self::Nasdaq),
            "INDIA" => Ok(Self::India),
            "US" => Ok(Self::Us),
            _ => Err(()),
        }
    }
}

/// A special trading session on a weekend or holiday.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecialSession {
    /// Human-readable reason, such as `"Union Budget"` or `"Muhurat Trading"`.
    pub name: String,
    /// Minutes after local exchange midnight when continuous trading opens, if announced.
    pub open_minute: Option<u16>,
    /// Minutes after local exchange midnight when continuous trading closes, if announced.
    pub close_minute: Option<u16>,
}

/// One user-added holiday or special session from `stockwise.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtraDay {
    /// Market(s) the entry applies to.
    pub scope: HolidayScope,
    /// Local calendar date at the exchange.
    pub date: NaiveDate,
    /// Reason shown to the user.
    pub name: String,
    /// `Some` marks a special trading session (overriding a weekend or holiday closure).
    pub session: Option<SpecialSession>,
}

/// Collection of user-added holidays and special sessions from settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtraDays {
    entries: Vec<ExtraDay>,
}

impl ExtraDays {
    /// Build an [`ExtraDays`] collection from validated entries.
    #[must_use]
    pub const fn new(entries: Vec<ExtraDay>) -> Self {
        Self { entries }
    }

    /// Whether no user days are configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// All configured user entries.
    #[must_use]
    pub fn entries(&self) -> &[ExtraDay] {
        &self.entries
    }

    /// Most specific matching user entry for `(id, date)` (last entry wins on equal specificity).
    fn find(&self, id: &InstrumentId, date: NaiveDate) -> Option<&ExtraDay> {
        self.entries
            .iter()
            .filter(|e| e.date == date && e.scope.matches(id))
            .fold(None, |best, cand| match best {
                None => Some(cand),
                Some(prev) if cand.scope.specificity() >= prev.scope.specificity() => Some(cand),
                Some(_) => best,
            })
    }
}

/// Known calendar status of a local exchange date.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DayStatus {
    /// A special trading session runs on this day (overrides weekend or holiday closure).
    SpecialSession {
        /// Holiday name if the day is also listed as a holiday (e.g. Diwali Laxmi Pujan).
        holiday: Option<String>,
        /// Special session details and optional timings.
        session: SpecialSession,
    },
    /// Full-day closure on a known exchange holiday.
    Holiday {
        /// Official or user-supplied name of the holiday.
        name: String,
    },
    /// Saturday or Sunday with no listed special session.
    Weekend,
    /// Ordinary weekday, or an exchange/year outside the built-in list.
    Regular,
}

/// Next known holiday for a market.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextHoliday {
    /// Exchange or scope label (`"NSE"`, `"BSE"`, `"NYSE"`, `"US"`, ...).
    pub market: String,
    /// Local calendar date at the exchange.
    pub date: NaiveDate,
    /// Holiday name.
    pub name: String,
    /// `true` when a special session (such as Muhurat Trading) runs on this holiday.
    pub has_session: bool,
}

fn entry_date(year: i32, month: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(year, month, day).expect("valid built-in calendar date")
}

fn builtin_holiday(market: Market, date: NaiveDate) -> Option<&'static str> {
    market
        .holidays()
        .iter()
        .find(|e| entry_date(e.year, e.month, e.day) == date)
        .map(|e| e.name)
}

fn builtin_session(market: Market, date: NaiveDate) -> Option<SpecialSession> {
    market
        .sessions()
        .iter()
        .find(|e| entry_date(e.year, e.month, e.day) == date)
        .map(|e| SpecialSession {
            name: e.name.to_string(),
            open_minute: e.open_minute,
            close_minute: e.close_minute,
        })
}

/// Time zone of `id`'s trading calendar (always the exchange's local clock, never the host's).
#[must_use]
pub fn exchange_tz(id: &InstrumentId) -> TzRule {
    if let Some(market) = Market::from_instrument(id) {
        market.tz()
    } else if id.is_us_listing() {
        TzRule::UsEastern
    } else if id.is_indian_market() {
        TzRule::IST
    } else {
        let suffix = exchange_suffix(id.venue()).or_else(|| Some(id.symbol().rsplit_once('.')?.1));
        match suffix {
            Some("TO" | "V") => TzRule::UsEastern,
            Some(
                "L" | "DE" | "F" | "PA" | "AS" | "BR" | "MI" | "MC" | "SW" | "ST" | "CO" | "HE"
                | "OL" | "VI",
            ) => TzRule::Eu(0),
            Some("AX") => TzRule::AuEastern,
            Some("NZ") => TzRule::FixedMinutes(720),
            Some("HK" | "SI" | "SS" | "SZ" | "TW") => TzRule::FixedMinutes(480),
            Some("T" | "KS" | "KQ") => TzRule::FixedMinutes(540),
            Some("JO" | "TA") => TzRule::FixedMinutes(120),
            _ => TzRule::UTC,
        }
    }
}

/// Local calendar date at the exchange of `id` for UTC timestamp `ts_ns`.
///
/// Always uses the exchange's [`TzRule`], never UTC (except for crypto and UTC exchanges) and
/// never the host machine's local time zone.
#[must_use]
pub fn exchange_date(id: &InstrumentId, ts_ns: i64) -> NaiveDate {
    exchange_tz(id)
        .local_at(DateTime::from_timestamp_nanos(ts_ns))
        .date_naive()
}

/// Known status of local exchange date `date` for `id`, combining built-in notices and `extra`.
#[must_use]
pub fn day_status(id: &InstrumentId, date: NaiveDate, extra: &ExtraDays) -> DayStatus {
    let market = Market::from_instrument(id);
    let holiday_name = market
        .and_then(|m| builtin_holiday(m, date))
        .map(str::to_string);

    if let Some(user) = extra.find(id, date) {
        return match &user.session {
            Some(session) => DayStatus::SpecialSession {
                holiday: holiday_name,
                session: session.clone(),
            },
            None => DayStatus::Holiday {
                name: user.name.clone(),
            },
        };
    }

    if let Some(m) = market {
        if let Some(session) = builtin_session(m, date) {
            return DayStatus::SpecialSession {
                holiday: holiday_name,
                session,
            };
        }
        if let Some(name) = holiday_name {
            return DayStatus::Holiday { name };
        }
    }

    if matches!(date.weekday(), Weekday::Sat | Weekday::Sun) {
        DayStatus::Weekend
    } else {
        DayStatus::Regular
    }
}

/// Whether `date` (local at the exchange) is a trading day for `id` according to the list.
///
/// Crypto pairs trade every day. Special sessions on weekends or holidays return `true`.
#[must_use]
pub fn is_trading_day(id: &InstrumentId, date: NaiveDate, extra: &ExtraDays) -> bool {
    if id.is_crypto_pair() {
        return true;
    }
    matches!(
        day_status(id, date, extra),
        DayStatus::Regular | DayStatus::SpecialSession { .. }
    )
}

/// Holiday name when `date` is a full-day closure (no special session) for `id`.
#[must_use]
pub fn closed_holiday(id: &InstrumentId, date: NaiveDate, extra: &ExtraDays) -> Option<String> {
    if id.is_crypto_pair() {
        return None;
    }
    match day_status(id, date, extra) {
        DayStatus::Holiday { name } => Some(name),
        DayStatus::SpecialSession { .. } | DayStatus::Weekend | DayStatus::Regular => None,
    }
}

/// Effective closure check where a regular price always wins over the list.
#[must_use]
pub fn is_closed_effective(
    id: &InstrumentId,
    date: NaiveDate,
    has_regular_price: bool,
    extra: &ExtraDays,
) -> bool {
    if has_regular_price {
        return false;
    }
    !is_trading_day(id, date, extra)
}

/// UTC nanosecond window of a special trading session on `date`, when both open and close times
/// are announced. Returns `None` for regular days, closures, and sessions whose times are TBA.
#[must_use]
pub fn session_window_ns(
    id: &InstrumentId,
    date: NaiveDate,
    extra: &ExtraDays,
) -> Option<Range<i64>> {
    let DayStatus::SpecialSession { session, .. } = day_status(id, date, extra) else {
        return None;
    };
    let (open_m, close_m) = (
        i64::from(session.open_minute?),
        i64::from(session.close_minute?),
    );
    let tz = Market::from_instrument(id)
        .map(Market::tz)
        .or_else(|| id.is_us_listing().then_some(TzRule::UsEastern))
        .or_else(|| id.is_indian_market().then_some(TzRule::IST))?;
    let offset_ns = i64::from(tz.offset_on_local_date(date).local_minus_utc()) * 1_000_000_000;
    let day_days = i64::from(date.num_days_from_ce() - 719_163);
    let midnight = day_days.checked_mul(DAY_NS)?.checked_sub(offset_ns)?;
    Some(midnight.checked_add(open_m * MINUTE_NS)?..midnight.checked_add(close_m * MINUTE_NS)?)
}

/// The most recent trading day strictly before `date` (local at the exchange).
#[must_use]
pub fn last_trading_day_before(
    id: &InstrumentId,
    date: NaiveDate,
    extra: &ExtraDays,
) -> Option<NaiveDate> {
    date.iter_days()
        .rev()
        .skip(1)
        .find(|d| is_trading_day(id, *d, extra))
}

/// Earliest known holiday on or after `from_date` for `id`, including user-added holidays.
///
/// A holiday with a special session (such as Diwali Laxmi Pujan with Muhurat Trading) is returned
/// with `has_session: true` unless overridden with a pure `session = true` user session.
#[must_use]
pub fn next_holiday(
    id: &InstrumentId,
    from_date: NaiveDate,
    extra: &ExtraDays,
) -> Option<NextHoliday> {
    if id.is_crypto_pair() {
        return None;
    }
    let market = Market::from_instrument(id);
    let label = market
        .map(Market::as_str)
        .or_else(|| id.is_us_listing().then_some("US"))
        .or_else(|| id.is_indian_market().then_some("INDIA"))?;

    let mut best: Option<NextHoliday> = None;
    let mut consider = |candidate: NextHoliday| match &best {
        None => best = Some(candidate),
        Some(prev) if candidate.date < prev.date => best = Some(candidate),
        Some(_) => {}
    };

    if let Some(m) = market {
        for e in m.holidays() {
            let date = entry_date(e.year, e.month, e.day);
            if date < from_date {
                continue;
            }
            if let Some(user) = extra.find(id, date) {
                match &user.session {
                    Some(session) => consider(NextHoliday {
                        market: label.to_string(),
                        date,
                        name: format!("{} ({})", e.name, session.name),
                        has_session: true,
                    }),
                    None => consider(NextHoliday {
                        market: label.to_string(),
                        date,
                        name: user.name.clone(),
                        has_session: false,
                    }),
                }
            } else {
                let has_session = builtin_session(m, date).is_some();
                let name = match builtin_session(m, date) {
                    Some(session) => format!("{} ({})", e.name, session.name),
                    None => e.name.to_string(),
                };
                consider(NextHoliday {
                    market: label.to_string(),
                    date,
                    name,
                    has_session,
                });
            }
        }
    }

    for user in &extra.entries {
        if user.date < from_date || user.session.is_some() || !user.scope.matches(id) {
            continue;
        }
        // Let a more specific override win for the same date.
        let Some(winner) = extra.find(id, user.date) else {
            continue;
        };
        if winner.session.is_some() {
            continue;
        }
        consider(NextHoliday {
            market: label.to_string(),
            date: winner.date,
            name: winner.name.clone(),
            has_session: false,
        });
    }

    best
}

/// Next holiday for each distinct market present in `ids`, evaluated on each market's local date
/// at `now_ns`.
#[must_use]
pub fn next_holiday_items(
    ids: &[InstrumentId],
    now_ns: i64,
    extra: &ExtraDays,
) -> Vec<NextHoliday> {
    let mut by_market: BTreeMap<String, NextHoliday> = BTreeMap::new();
    for id in ids {
        let today = exchange_date(id, now_ns);
        let Some(item) = next_holiday(id, today, extra) else {
            continue;
        };
        by_market
            .entry(item.market.clone())
            .and_modify(|existing| {
                if item.date < existing.date {
                    *existing = item.clone();
                }
            })
            .or_insert(item);
    }
    by_market.into_values().collect()
}

/// Returns `(market, last_year)` when `date` falls after the last year of `id`'s built-in list.
///
/// Exchanges with no verified built-in list (such as Nasdaq) return `None`.
#[must_use]
pub fn list_ended(id: &InstrumentId, date: NaiveDate) -> Option<(Market, i32)> {
    let market = Market::from_instrument(id)?;
    let last_year = market.last_year()?;
    (date.year() > last_year).then_some((market, last_year))
}

/// One deduplicated notice per market whose built-in holiday list has ended by `now_ns` (at that
/// exchange's local date).
#[must_use]
pub fn list_ended_notes(ids: &[InstrumentId], now_ns: i64) -> Vec<String> {
    let mut ended: BTreeSet<(Market, i32)> = BTreeSet::new();
    for id in ids {
        let today = exchange_date(id, now_ns);
        if let Some(pair) = list_ended(id, today) {
            ended.insert(pair);
        }
    }
    ended
        .into_iter()
        .map(|(market, last_year)| {
            format!(
                "the built-in {} holiday list ended after {last_year}; add days with [[holidays]] in stockwise.toml",
                market.as_str()
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Weekday;

    fn id(s: &str) -> InstrumentId {
        s.parse().unwrap()
    }

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn ns(rfc3339: &str) -> i64 {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .timestamp_nanos_opt()
            .unwrap()
    }

    #[test]
    fn builtin_lists_are_sorted_unique_and_on_verified_weekdays() {
        // NSE/BSE 2026: 15 annual + 1 added (15 Jan) = 16; 2027: 10 (incl. 29 Oct Muhurat) = 26 total.
        assert_eq!(NSE_HOLIDAYS.len(), 16 + 10);
        assert_eq!(BSE_HOLIDAYS.len(), 16 + 10);
        // NYSE 2027: 10 full-day closures (early closes excluded, 2026 left out).
        assert_eq!(NYSE_HOLIDAYS.len(), 10);
        assert!(NASDAQ_HOLIDAYS.is_empty());

        for (market, table) in [
            (Market::Nse, NSE_HOLIDAYS),
            (Market::Bse, BSE_HOLIDAYS),
            (Market::Nyse, NYSE_HOLIDAYS),
        ] {
            let mut prev: Option<NaiveDate> = None;
            for entry in table {
                let date = entry_date(entry.year, entry.month, entry.day);
                assert!(
                    !matches!(date.weekday(), Weekday::Sat | Weekday::Sun),
                    "{market:?} {date} fell on weekend"
                );
                if let Some(p) = prev {
                    assert!(date > p, "{market:?} not strictly sorted at {date}");
                }
                prev = Some(date);
            }
        }

        // NSE and BSE share identical dates in 2026 and 2027.
        let nse_dates: Vec<_> = NSE_HOLIDAYS
            .iter()
            .map(|e| (e.year, e.month, e.day))
            .collect();
        let bse_dates: Vec<_> = BSE_HOLIDAYS
            .iter()
            .map(|e| (e.year, e.month, e.day))
            .collect();
        assert_eq!(nse_dates, bse_dates);
    }

    #[test]
    fn india_weekend_and_muhurat_sessions_are_trading_days() {
        let extra = ExtraDays::default();
        for sym in ["RELIANCE.NS", "NSE:INFY", "500325.BO", "BSE:TCS", "^NSEI"] {
            let inst = id(sym);
            // Sunday 1 Feb 2026 (Budget): 09:15–15:30 IST = 03:45–10:00 UTC.
            let budget = d(2026, 2, 1);
            assert!(is_trading_day(&inst, budget, &extra), "{sym}");
            assert_eq!(closed_holiday(&inst, budget, &extra), None);
            assert_eq!(
                session_window_ns(&inst, budget, &extra),
                Some(ns("2026-02-01T03:45:00Z")..ns("2026-02-01T10:00:00Z")),
                "{sym}"
            );
            // Sunday 8 Nov 2026 (Muhurat): 14:20–15:30 IST = 08:50–10:00 UTC.
            let muhurat_26 = d(2026, 11, 8);
            assert!(is_trading_day(&inst, muhurat_26, &extra), "{sym}");
            assert_eq!(
                session_window_ns(&inst, muhurat_26, &extra),
                Some(ns("2026-11-08T08:50:00Z")..ns("2026-11-08T10:00:00Z")),
                "{sym}"
            );
            // Friday 29 Oct 2027 (Diwali Laxmi Pujan + Muhurat, timings TBA).
            let muhurat_27 = d(2027, 10, 29);
            assert!(is_trading_day(&inst, muhurat_27, &extra), "{sym}");
            assert_eq!(closed_holiday(&inst, muhurat_27, &extra), None);
            assert_eq!(session_window_ns(&inst, muhurat_27, &extra), None);
        }
    }

    #[test]
    fn price_always_wins_and_unlisted_days_behave_as_today() {
        let extra = ExtraDays::default();
        let infy = id("INFY.NS");
        // Known holiday with no price is closed; with a regular price it is a trading day.
        let republic = d(2026, 1, 26);
        assert!(is_closed_effective(&infy, republic, false, &extra));
        assert!(!is_closed_effective(&infy, republic, true, &extra));
        // Known late addition (15 Jan 2026, added 12 Jan) is closed without a price, open with one.
        let election = d(2026, 1, 15);
        assert_eq!(
            closed_holiday(&infy, election, &extra).as_deref(),
            Some("Municipal Corporation Election in Maharashtra")
        );
        assert!(!is_closed_effective(&infy, election, true, &extra));
        // Ordinary unlisted weekday behaves as a trading day (and with no price, today's rules apply).
        let ordinary = d(2026, 1, 16);
        assert!(is_trading_day(&infy, ordinary, &extra));
        assert!(!is_closed_effective(&infy, ordinary, false, &extra));
        // NYSE 2026 and explicit NASDAQ: symbols were not verified directly, so they behave as today.
        assert!(is_trading_day(&id("NYSE:IBM"), d(2026, 7, 3), &extra));
        assert!(is_trading_day(&id("NASDAQ:AAPL"), d(2027, 7, 5), &extra));
        // NYSE 2027 is verified and also applies to plain US symbols such as AUTO:AAPL.
        assert_eq!(
            closed_holiday(&id("NYSE:IBM"), d(2027, 7, 5), &extra).as_deref(),
            Some("Independence Day (observed)")
        );
        assert_eq!(
            closed_holiday(&id("AUTO:AAPL"), d(2027, 7, 5), &extra).as_deref(),
            Some("Independence Day (observed)")
        );
    }

    #[test]
    fn plain_us_symbols_use_nyse_holiday_list() {
        let extra = ExtraDays::default();
        let new_year = d(2027, 1, 1);
        for sym in ["AAPL", "AUTO:MSFT", "^GSPC", "NYSE:IBM"] {
            let inst = id(sym);
            assert_eq!(Market::from_instrument(&inst), Some(Market::Nyse), "{sym}");
            assert_eq!(
                closed_holiday(&inst, new_year, &extra).as_deref(),
                Some("New Year's Day"),
                "{sym}"
            );
            assert!(!is_closed_effective(&inst, new_year, true, &extra), "{sym}");
        }
        // Explicit NASDAQ: stays unverified/empty.
        assert_eq!(
            Market::from_instrument(&id("NASDAQ:AAPL")),
            Some(Market::Nasdaq)
        );
        assert!(is_trading_day(&id("NASDAQ:AAPL"), new_year, &extra));
        // Non-US symbols are unaffected.
        assert_eq!(Market::from_instrument(&id("BTC-USD")), None);
    }

    #[test]
    fn user_added_days_and_sessions_override_builtins_and_respect_specificity() {
        let extra = ExtraDays::new(vec![
            ExtraDay {
                scope: HolidayScope::India,
                date: d(2027, 3, 5),
                name: "Regional closure".into(),
                session: None,
            },
            ExtraDay {
                scope: HolidayScope::Nse,
                date: d(2027, 3, 5),
                name: "NSE open override".into(),
                session: Some(SpecialSession {
                    name: "Special session".into(),
                    open_minute: Some(10 * 60),
                    close_minute: Some(12 * 60),
                }),
            },
            ExtraDay {
                scope: HolidayScope::Us,
                date: d(2027, 8, 12),
                name: "User US holiday".into(),
                session: None,
            },
            ExtraDay {
                scope: HolidayScope::Nse,
                date: d(2027, 10, 29),
                name: "Muhurat".into(),
                session: Some(SpecialSession {
                    name: "Muhurat Trading".into(),
                    open_minute: Some(18 * 60),
                    close_minute: Some(19 * 60),
                }),
            },
        ]);

        // Specific NSE session beats broader INDIA holiday; BSE still closes.
        assert!(is_trading_day(&id("INFY.NS"), d(2027, 3, 5), &extra));
        assert_eq!(
            closed_holiday(&id("500325.BO"), d(2027, 3, 5), &extra).as_deref(),
            Some("Regional closure")
        );
        // US scope covers AUTO:AAPL as well as NYSE:IBM and NASDAQ:AAPL.
        for sym in ["AAPL", "NYSE:IBM", "NASDAQ:AAPL"] {
            assert_eq!(
                closed_holiday(&id(sym), d(2027, 8, 12), &extra).as_deref(),
                Some("User US holiday"),
                "{sym}"
            );
        }
        // User session fills in timings for 29 Oct 2027 Muhurat (18:00–19:00 IST = 12:30–13:30 UTC).
        assert_eq!(
            session_window_ns(&id("INFY.NS"), d(2027, 10, 29), &extra),
            Some(ns("2027-10-29T12:30:00Z")..ns("2027-10-29T13:30:00Z"))
        );
    }

    #[test]
    fn after_last_year_behaves_as_today_and_reports_once_per_market() {
        let extra = ExtraDays::default();
        // 2028-01-03 (Mon) is after 2027; NSE/BSE/NYSE behave as regular weekdays.
        assert!(is_trading_day(&id("INFY.NS"), d(2028, 1, 3), &extra));
        assert!(is_trading_day(&id("NYSE:IBM"), d(2028, 1, 3), &extra));
        let now_2028 = ns("2028-01-03T12:00:00Z");
        // Multiple NSE and NYSE symbols still produce only one note per market.
        let notes = list_ended_notes(
            &[
                id("INFY.NS"),
                id("TCS.NS"),
                id("NYSE:IBM"),
                id("NYSE:JPM"),
                id("NASDAQ:AAPL"),
                id("BTC-USD"),
            ],
            now_2028,
        );
        assert_eq!(
            notes,
            vec![
                "the built-in NSE holiday list ended after 2027; add days with [[holidays]] in stockwise.toml",
                "the built-in NYSE holiday list ended after 2027; add days with [[holidays]] in stockwise.toml",
            ]
        );
        // Nothing emitted during 2026 or 2027.
        assert!(list_ended_notes(&[id("INFY.NS")], ns("2027-12-31T18:29:00Z")).is_empty());
        // At 18:30 UTC on 31 Dec 2027, Mumbai is already 1 Jan 2028 00:00 IST.
        assert_eq!(
            list_ended_notes(&[id("INFY.NS")], ns("2027-12-31T18:30:00Z")).len(),
            1
        );
    }

    #[test]
    fn exchange_date_uses_exchange_clock_under_new_york_and_sydney_tz() {
        // Test binary re-execution helper: no `unsafe set_var` in multithreaded tests.
        let nse = id("INFY.NS");
        let nyse = id("NYSE:IBM");
        // 2026-01-25T19:00:00Z = 2026-01-26 00:30 IST (Mon, Republic Day),
        //                        = 2026-01-25 14:00 EST (Sun in New York),
        //                        = 2026-01-26 06:00 AEDT (Mon in Sydney).
        assert_eq!(
            exchange_date(&nse, ns("2026-01-25T19:00:00Z")),
            d(2026, 1, 26)
        );
        assert_eq!(
            exchange_date(&nse, ns("2026-01-26T19:00:00Z")),
            d(2026, 1, 27)
        );
        // 2027-07-05T02:00:00Z = 2027-07-04 22:00 EDT (Sun in NY),
        //                        = 2027-07-05 12:00 AEST (Mon in Sydney).
        assert_eq!(
            exchange_date(&nyse, ns("2027-07-05T02:00:00Z")),
            d(2027, 7, 4)
        );
        assert_eq!(
            exchange_date(&nyse, ns("2027-07-06T02:00:00Z")),
            d(2027, 7, 5)
        );

        // Re-run this assertion in child processes with TZ=America/New_York and TZ=Australia/Sydney.
        if std::env::var_os("STOCKWISE_TZ_CHILD").is_none() {
            let exe = std::env::current_exe().unwrap();
            for tz in ["America/New_York", "Australia/Sydney"] {
                let status = std::process::Command::new(&exe)
                    .args([
                        "--exact",
                        "holidays::tests::exchange_date_uses_exchange_clock_under_new_york_and_sydney_tz",
                    ])
                    .env("TZ", tz)
                    .env("STOCKWISE_TZ_CHILD", "1")
                    .status()
                    .unwrap();
                assert!(status.success(), "failed under TZ={tz}");
            }
        }
    }

    #[test]
    fn next_holiday_finds_upcoming_days_including_muhurat_and_user_additions() {
        let extra = ExtraDays::new(vec![ExtraDay {
            scope: HolidayScope::Nse,
            date: d(2027, 1, 12),
            name: "User test day".into(),
            session: None,
        }]);
        let items = next_holiday_items(
            &[id("INFY.NS"), id("TCS.NS"), id("NYSE:IBM"), id("BTC-USD")],
            ns("2026-12-27T10:00:00Z"),
            &extra,
        );
        assert_eq!(
            items,
            vec![
                NextHoliday {
                    market: "NSE".into(),
                    date: d(2027, 1, 12),
                    name: "User test day".into(),
                    has_session: false,
                },
                NextHoliday {
                    market: "NYSE".into(),
                    date: d(2027, 1, 1),
                    name: "New Year's Day".into(),
                    has_session: false,
                },
            ]
        );

        // After 16 Jun 2027, next India holiday is 29 Oct 2027 Diwali Laxmi Pujan (Muhurat Trading).
        let muhurat = next_holiday(&id("INFY.NS"), d(2027, 6, 17), &ExtraDays::default()).unwrap();
        assert_eq!(muhurat.date, d(2027, 10, 29));
        assert_eq!(muhurat.name, "Diwali Laxmi Pujan (Muhurat Trading)");
        assert!(muhurat.has_session);
    }

    #[test]
    fn last_trading_day_before_skips_holidays_and_includes_budget_sunday() {
        let extra = ExtraDays::default();
        let infy = id("INFY.NS");
        // Day after Republic Day (Mon 26 Jan 2026) -> Fri 23 Jan 2026.
        assert_eq!(
            last_trading_day_before(&infy, d(2026, 1, 27), &extra),
            Some(d(2026, 1, 23))
        );
        // Day after Budget Sunday (1 Feb 2026) -> Sun 1 Feb 2026.
        assert_eq!(
            last_trading_day_before(&infy, d(2026, 2, 2), &extra),
            Some(d(2026, 2, 1))
        );
        // In 2028 (after last year), behaves as weekday_before.
        assert_eq!(
            last_trading_day_before(&infy, d(2028, 1, 3), &extra),
            Some(d(2027, 12, 31))
        );
    }
}
