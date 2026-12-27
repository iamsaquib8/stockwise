//! Official end-of-day files ("bhavcopy") of the Indian exchanges: one file per trading
//! day with every share, plus NSE's list of splits and bonuses.
//!
//! Prices in these files are as traded. The "previous close" column is the plain close of
//! the session before, also on the ex-date of a split, so it cannot be used to adjust;
//! [`parse_actions`] reads the exact ratios from NSE's corporate-action file instead.

use crate::http::{build_http_client, map_reqwest_error, parse_decimal_str};
use crate::traits::{ReconnectPolicy, VenueError};
use chrono::{Datelike, NaiveDate};
use reqwest::{Client, StatusCode};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::io::Read;
use std::time::Duration;

/// Whether the commands may load these files. Off while the exchanges' terms are checked. Set it to
/// `true` to switch everything on again, and bring back the help and docs of the commit that set it.
pub const ENABLED: bool = false;

/// Last day NSE published the old file layout.
const NSE_OLD_LAST: (i32, u32, u32) = (2024, 7, 5);
/// Largest download and largest unpacked file accepted; real ones are under 1 and 2 MB.
const MAX_DOWNLOAD: usize = 16 << 20;
const MAX_UNPACKED: u64 = 64 << 20;
/// Wait after every request, so that the exchange sees one slow reader.
const PACE: Duration = Duration::from_millis(300);
const RETRY: ReconnectPolicy = ReconnectPolicy::new(2_000, 15_000, Some(3));
/// NSE cuts the purpose text of a corporate action at this length.
const PURPOSE_LEN: usize = 25;

/// NSE series that are ordinary shares or ETFs, best first when a symbol has two on one
/// day: normal (`EQ`), trade-for-trade (`BE`, `BZ`), and the small-company board (`SM`,
/// `ST`, `SZ`). Left out: bonds, gold bonds, treasury bills, preference and partly paid
/// shares, rights, and REIT and InvIT units.
const NSE_SERIES: &[&str] = &["EQ", "BE", "BZ", "SM", "ST", "SZ"];
/// BSE groups that are ordinary shares or ETFs. Left out: `F` (debt), `G` (government
/// bonds), `IF` (InvIT and REIT units) and `R` (rights).
const BSE_GROUPS: &[&str] = &[
    "A", "B", "E", "T", "X", "XT", "Z", "ZP", "P", "M", "MT", "MS",
];

/// One kind of daily file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DayFile {
    /// Every NSE share, in the layout of its day.
    NseShares,
    /// NSE corporate actions with their ex-dates.
    NseActions,
    /// Closing values of the NSE indices.
    NseIndices,
    /// Every BSE share.
    BseShares,
}

impl DayFile {
    /// First day this file exists for in a layout that is understood here.
    #[must_use]
    pub fn first_day(self) -> NaiveDate {
        let (y, m, d) = match self {
            Self::BseShares => (2024, 1, 1),
            Self::NseIndices => (2012, 1, 1),
            Self::NseShares | Self::NseActions => (2010, 1, 1),
        };
        NaiveDate::from_ymd_opt(y, m, d).unwrap_or_default()
    }

    fn exchange(self) -> &'static str {
        if self == Self::BseShares {
            "bse"
        } else {
            "nse"
        }
    }

    fn path(self, day: NaiveDate) -> String {
        match self {
            Self::NseShares if old_layout(day) => format!(
                "/content/historical/EQUITIES/{}/cm{}bhav.csv.zip",
                day.format("%Y/%b").to_string().to_uppercase(),
                day.format("%d%b%Y").to_string().to_uppercase()
            ),
            Self::NseShares => format!(
                "/content/cm/BhavCopy_NSE_CM_0_0_0_{}_F_0000.csv.zip",
                day.format("%Y%m%d")
            ),
            Self::NseActions => format!(
                "/archives/equities/bhavcopy/pr/PR{}.zip",
                day.format("%d%m%y")
            ),
            Self::NseIndices => {
                format!(
                    "/content/indices/ind_close_all_{}.csv",
                    day.format("%d%m%Y")
                )
            }
            Self::BseShares => format!(
                "/download/BhavCopy/Equity/BhavCopy_BSE_CM_0_0_0_{}_F_0000.CSV",
                day.format("%Y%m%d")
            ),
        }
    }
}

fn old_layout(day: NaiveDate) -> bool {
    (day.year(), day.month(), day.day()) <= NSE_OLD_LAST
}

/// One share or index on one day, as traded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DayRow {
    /// Exchange ticker, or the index name.
    pub symbol: String,
    /// BSE's number for the share; empty elsewhere.
    pub code: String,
    /// International number of the share; empty where the file has none. See [`same_company`].
    pub isin: String,
    /// First price.
    pub open: Decimal,
    /// Highest price.
    pub high: Decimal,
    /// Lowest price.
    pub low: Decimal,
    /// Official close.
    pub close: Decimal,
    /// Official close of the session before, not adjusted for anything.
    pub prev_close: Decimal,
    /// Shares traded; zero when an index has none.
    pub volume: Decimal,
}

/// Whether two ISINs are of shares of one company; `None` when they do not say.
///
/// A symbol can change and can go to another company later. The ISIN of an Indian company stays, except for
/// its last digits, which are new after a split: `INE` and four characters are the company, and the two
/// after them the kind of security. The units of all funds of one house begin alike, so there only the
/// same ISIN proves anything.
#[must_use]
pub fn same_company(one: &str, other: &str) -> Option<bool> {
    let whole = |isin: &str| isin.len() == 12 && isin.bytes().all(|b| b.is_ascii_alphanumeric());
    if !whole(one) || !whole(other) {
        return None;
    }
    if one == other {
        return Some(true);
    }
    let is_company = |isin: &str| isin.starts_with("INE");
    match (is_company(one), is_company(other)) {
        (true, true) => Some(one[..9] == other[..9]),
        (false, false) => None,
        _ => Some(false),
    }
}

/// A parsed daily file.
#[derive(Debug, Clone, Default)]
pub struct ParsedDay {
    /// Shares (or indices), one row per symbol.
    pub rows: Vec<DayRow>,
    /// Names on the rows left out because a value was missing or impossible.
    pub bad_rows: Vec<String>,
}

/// What a corporate action does to the price.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionEffect {
    /// Earlier prices are multiplied by `num / den`.
    Factor {
        /// Numerator.
        num: Decimal,
        /// Denominator.
        den: Decimal,
    },
    /// The price moves, but the file does not say by how much.
    Unknown(String),
}

/// Kind of an action listed without a readable ex-date. Its `ex_date` is the day of the list
/// and its effect is unknown.
pub const UNDATED: &str = "undated";

/// A corporate action that moves the price of one share.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorporateAction {
    /// NSE ticker.
    pub symbol: String,
    /// First day the share trades without the entitlement.
    pub ex_date: NaiveDate,
    /// `bonus`, `split`, `other` or [`UNDATED`]: a bonus of 1:1 and a split of 2 to 1 on one day are two
    /// actions, although their ratios are the same.
    pub kind: &'static str,
    /// What it does to the price.
    pub effect: ActionEffect,
}

fn bad(file: DayFile, day: NaiveDate, what: &str) -> VenueError {
    VenueError::Parse(format!("{} file for {day}: {what}", file.exchange()))
}

/// Downloads daily files, one at a time and with a pause after each.
#[derive(Debug, Clone)]
pub struct BhavcopyClient {
    client: Client,
    nse: String,
    bse: String,
    pace: Duration,
}

impl BhavcopyClient {
    /// A client for the public archives.
    pub fn new() -> Result<Self, VenueError> {
        Ok(Self {
            client: build_http_client(30)?,
            nse: "https://nsearchives.nseindia.com".to_string(),
            bse: "https://www.bseindia.com".to_string(),
            pace: PACE,
        })
    }

    /// A client for a local test server, without pauses.
    pub fn with_base(base: &str) -> Result<Self, VenueError> {
        Ok(Self {
            nse: base.to_string(),
            bse: base.to_string(),
            pace: Duration::ZERO,
            ..Self::new()?
        })
    }

    /// Download one file and check that it can be read. `None` means the exchange answered
    /// that it has no such file: a holiday, or not published yet. For
    /// [`DayFile::NseActions`] only the corporate-action list is returned, without the rest
    /// of its bundle.
    ///
    /// A refusal (403, 429, any other unexpected answer) is an error and is not retried.
    pub async fn fetch(
        &self,
        file: DayFile,
        day: NaiveDate,
    ) -> Result<Option<Vec<u8>>, VenueError> {
        let mut attempt = 0;
        loop {
            let answer = self.fetch_once(file, day).await;
            tokio::time::sleep(self.pace).await;
            match answer {
                // Slow or failing server: wait and try again. Never after a refusal.
                Err(VenueError::Timeout(_) | VenueError::Disconnected(_))
                    if RETRY.should_retry(attempt) =>
                {
                    let wait = RETRY.delay_for_attempt(attempt);
                    tokio::time::sleep(if self.pace.is_zero() { self.pace } else { wait }).await;
                    attempt += 1;
                }
                other => return other,
            }
        }
    }

    async fn fetch_once(
        &self,
        file: DayFile,
        day: NaiveDate,
    ) -> Result<Option<Vec<u8>>, VenueError> {
        let venue = file.exchange();
        let base = if file == DayFile::BseShares {
            &self.bse
        } else {
            &self.nse
        };
        let mut response = self
            .client
            .get(format!("{base}{}", file.path(day)))
            .send()
            .await
            .map_err(|e| map_reqwest_error(venue, e))?;
        let status = response.status();
        match status {
            StatusCode::OK => {}
            StatusCode::NOT_FOUND => return Ok(None),
            StatusCode::TOO_MANY_REQUESTS => {
                return Err(VenueError::RateLimited {
                    venue: venue.to_string(),
                    retry_after_ms: None,
                });
            }
            s if s.is_server_error() => {
                return Err(VenueError::Disconnected(format!("{venue}: HTTP {s}")));
            }
            s => {
                return Err(VenueError::Rejected {
                    venue: venue.to_string(),
                    reason: format!("the exchange refused the download (HTTP {s}); try later"),
                });
            }
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| map_reqwest_error(venue, e))?
        {
            if body.len() + chunk.len() > MAX_DOWNLOAD {
                return Err(bad(file, day, "larger than any real one"));
            }
            body.extend_from_slice(&chunk);
        }
        if body.trim_ascii_start().starts_with(b"<") {
            // BSE answers a missing file with its home page.
            if file == DayFile::BseShares && contains(&body, b"BSE (formerly Bombay Stock") {
                return Ok(None);
            }
            return Err(VenueError::Rejected {
                venue: venue.to_string(),
                reason: "a web page came back instead of the file; the exchange may be refusing automated downloads, try later".to_string(),
            });
        }
        if file == DayFile::NseActions {
            body = unzip(&body, |name| name.to_ascii_lowercase().starts_with("bc"))
                .map_err(|e| bad(file, day, &e))?;
            parse_actions(day, &body)?;
        } else {
            parse_day(file, day, &body)?;
        }
        Ok(Some(body))
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// The first entry of a zip archive whose name passes `wanted`, checked against its CRC.
fn unzip(zip: &[u8], wanted: impl Fn(&str) -> bool) -> Result<Vec<u8>, String> {
    let u16_at = |at: usize| -> Option<usize> {
        let b = zip.get(at..at.checked_add(2)?)?;
        Some(usize::from(u16::from_le_bytes([b[0], b[1]])))
    };
    let u32_at = |at: usize| -> Option<usize> {
        let b = zip.get(at..at.checked_add(4)?)?;
        usize::try_from(u32::from_le_bytes([b[0], b[1], b[2], b[3]])).ok()
    };
    let broken = || "damaged zip archive".to_string();
    // The directory's own position is in the end record: 22 bytes plus a comment.
    let tail = zip.len().saturating_sub(22 + 65_535);
    let end = zip[tail..]
        .windows(4)
        .rposition(|w| w == b"PK\x05\x06")
        .ok_or("not a zip archive")?
        + tail;
    let count = u16_at(end + 10).ok_or_else(broken)?;
    let mut at = u32_at(end + 16).ok_or_else(broken)?;
    for _ in 0..count {
        if zip.get(at..at + 4) != Some(b"PK\x01\x02") {
            return Err(broken());
        }
        let field = |offset| u32_at(at + offset).ok_or_else(broken);
        let short = |offset| u16_at(at + offset).ok_or_else(broken);
        let (method, crc, packed) = (short(10)?, field(16)?, field(20)?);
        let (name_len, extra, comment) = (short(28)?, short(30)?, short(32)?);
        let local = field(42)?;
        let name = zip.get(at + 46..at + 46 + name_len).ok_or_else(broken)?;
        if wanted(&String::from_utf8_lossy(name)) {
            let start = local
                + 30
                + u16_at(local + 26).ok_or_else(broken)?
                + u16_at(local + 28).ok_or_else(broken)?;
            let data = zip
                .get(start..start.saturating_add(packed))
                .ok_or_else(broken)?;
            let mut out = Vec::new();
            match method {
                0 => data.take(MAX_UNPACKED + 1).read_to_end(&mut out),
                8 => flate2::read::DeflateDecoder::new(data)
                    .take(MAX_UNPACKED + 1)
                    .read_to_end(&mut out),
                _ => return Err("unknown zip compression".to_string()),
            }
            .map_err(|_| broken())?;
            if out.len() as u64 > MAX_UNPACKED {
                return Err("unpacks to more than any real file".to_string());
            }
            let mut sum = flate2::Crc::new();
            sum.update(&out);
            if usize::try_from(sum.sum()).ok() != Some(crc) {
                return Err(broken());
            }
            return Ok(out);
        }
        at += 46 + name_len + extra + comment;
    }
    Err("the zip archive does not hold the expected file".to_string())
}

/// Split one CSV line, honouring double quotes.
fn fields(line: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut quoted = false;
    for c in line.chars() {
        match c {
            '"' => quoted = !quoted,
            ',' if !quoted => out.push(String::new()),
            _ => {
                if let Some(last) = out.last_mut() {
                    last.push(c);
                }
            }
        }
    }
    for field in &mut out {
        *field = field.trim().to_string();
    }
    out
}

/// Column names of one layout.
struct Layout {
    symbol: &'static str,
    code: Option<&'static str>,
    series: Option<(&'static str, &'static [&'static str])>,
    /// Column, and the ways its date has been written.
    date: (&'static str, &'static [&'static str]),
    /// Open, high, low, close.
    prices: [&'static str; 4],
    /// Previous close, or for indices the change in points.
    prev: &'static str,
    volume: &'static str,
}

fn layout(file: DayFile, day: NaiveDate) -> Layout {
    match file {
        DayFile::NseShares if old_layout(day) => Layout {
            symbol: "SYMBOL",
            code: None,
            series: Some(("SERIES", NSE_SERIES)),
            date: ("TIMESTAMP", &["%d-%b-%Y", "%d-%b-%y"]),
            prices: ["OPEN", "HIGH", "LOW", "CLOSE"],
            prev: "PREVCLOSE",
            volume: "TOTTRDQTY",
        },
        DayFile::NseIndices => Layout {
            symbol: "Index Name",
            code: None,
            series: None,
            date: ("Index Date", &["%d-%m-%Y", "%d/%m/%Y"]),
            prices: [
                "Open Index Value",
                "High Index Value",
                "Low Index Value",
                "Closing Index Value",
            ],
            prev: "Points Change",
            volume: "Volume",
        },
        _ => Layout {
            symbol: "TckrSymb",
            code: (file == DayFile::BseShares).then_some("FinInstrmId"),
            series: Some((
                "SctySrs",
                if file == DayFile::BseShares {
                    BSE_GROUPS
                } else {
                    NSE_SERIES
                },
            )),
            date: ("TradDt", &["%Y-%m-%d"]),
            prices: ["OpnPric", "HghPric", "LwPric", "ClsPric"],
            prev: "PrvsClsgPric",
            volume: "TtlTradgVol",
        },
    }
}

/// Read a daily price file as downloaded (still zipped, for NSE shares).
pub fn parse_day(file: DayFile, day: NaiveDate, body: &[u8]) -> Result<ParsedDay, VenueError> {
    let unpacked;
    let text = if file == DayFile::NseShares {
        unpacked = unzip(body, |name| name.to_ascii_lowercase().ends_with(".csv"))
            .map_err(|e| bad(file, day, &e))?;
        String::from_utf8_lossy(&unpacked)
    } else {
        String::from_utf8_lossy(body)
    };
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let header = fields(
        lines
            .next()
            .unwrap_or_default()
            .trim_start_matches('\u{feff}'),
    );
    let column = |name: &str| {
        header
            .iter()
            .position(|h| h.eq_ignore_ascii_case(name))
            .ok_or_else(|| {
                bad(
                    file,
                    day,
                    &format!("no `{name}` column; the layout changed"),
                )
            })
    };
    let l = layout(file, day);
    let symbol = column(l.symbol)?;
    let code = l.code.map(column).transpose()?;
    let series = l
        .series
        .map(|(name, list)| Ok::<_, VenueError>((column(name)?, list)))
        .transpose()?;
    // The files of the first years have none.
    let isin = column("ISIN").ok();
    let date = column(l.date.0)?;
    let mut prices = [0; 4];
    for (at, name) in prices.iter_mut().zip(l.prices) {
        *at = column(name)?;
    }
    let (prev, volume) = (column(l.prev)?, column(l.volume)?);

    let mut parsed = ParsedDay::default();
    let mut best: HashMap<String, (usize, DayRow)> = HashMap::new();
    for line in lines {
        let row = fields(line);
        let get = |at: usize| row.get(at).map_or("", String::as_str);
        let rank = match series {
            None => 0,
            Some((at, list)) => match list.iter().position(|s| *s == get(at)) {
                Some(rank) => rank,
                None => continue,
            },
        };
        let number = |at: usize| parse_decimal_str(get(at), "price").ok();
        let read = || -> Option<DayRow> {
            let written = |format: &&str| NaiveDate::parse_from_str(get(date), format) == Ok(day);
            if !l.date.1.iter().any(written) {
                return None;
            }
            let [open, high, low, close] = prices.map(number);
            let (open, high, low, close) = (open?, high?, low?, close?);
            let prev = number(prev)?;
            let is_index = file == DayFile::NseIndices;
            let volume = match number(volume) {
                Some(v) => v,
                None if is_index => Decimal::ZERO,
                None => return None,
            };
            // A few BSE tickers are written with a space, which no symbol here can have.
            let name = if is_index {
                get(symbol).to_string()
            } else {
                get(symbol).replace(' ', "")
            };
            let sane = low > Decimal::ZERO
                && low <= open.min(close)
                && high >= open.max(close)
                && volume >= Decimal::ZERO
                && !name.is_empty()
                && (is_index || name.bytes().all(|b| b.is_ascii_graphic() && b != b':'));
            sane.then(|| DayRow {
                symbol: name,
                code: code.map_or(String::new(), |at| get(at).to_string()),
                isin: isin.map_or(String::new(), |at| get(at).to_string()),
                open,
                high,
                low,
                close,
                prev_close: if is_index { close - prev } else { prev },
                volume,
            })
        };
        let Some(row) = read() else {
            parsed.bad_rows.push(get(symbol).to_string());
            continue;
        };
        let seen = best.get(&row.symbol).map(|(rank, _)| *rank);
        if seen.is_none_or(|seen| rank < seen) {
            best.insert(row.symbol.clone(), (rank, row));
        }
    }
    parsed.rows = best.into_values().map(|(_, row)| row).collect();
    parsed.rows.sort_by(|a, b| a.symbol.cmp(&b.symbol));
    // A changed layout would show up as rows that are all bad.
    if parsed.rows.is_empty() || parsed.bad_rows.len() > parsed.rows.len() {
        return Err(bad(file, day, "most rows cannot be read"));
    }
    Ok(parsed)
}

/// Read NSE's corporate-action list, keeping what moves a share price beyond a dividend.
/// The same action is listed once per series; it is returned once. `listed` is the day of the
/// list.
pub fn parse_actions(listed: NaiveDate, body: &[u8]) -> Result<Vec<CorporateAction>, VenueError> {
    let text = String::from_utf8_lossy(body);
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let header = fields(lines.next().unwrap_or_default());
    let column = |name: &str| {
        header
            .iter()
            .position(|h| h == name)
            .ok_or_else(|| VenueError::Parse(format!("nse corporate actions: no `{name}` column")))
    };
    let (series, symbol) = (column("SERIES")?, column("SYMBOL")?);
    let (ex_date, purpose) = (column("EX_DT")?, column("PURPOSE")?);
    let mut actions = Vec::new();
    for line in lines {
        let row = fields(line);
        let get = |at: usize| row.get(at).map_or("", String::as_str);
        if !NSE_SERIES.contains(&get(series)) {
            continue;
        }
        let raw_date = get(ex_date);
        // `%Y` would read a two-digit year as the first century.
        let year = raw_date.rsplit('/').next().map_or(0, str::len);
        let format = match year {
            // Newer lists have dates such as 2026-12-23.
            _ if raw_date.contains('-') => "%Y-%m-%d",
            2 => "%d/%m/%y",
            _ => "%d/%m/%Y",
        };
        let ex_date = NaiveDate::parse_from_str(raw_date, format).ok();
        for (kind, effect) in effects(get(purpose)) {
            // NSE has listed splits without a date. One share's gap must not cost the others
            // their prices, and its owner must hear of it.
            let (ex_date, kind, effect) = match ex_date {
                Some(ex_date) => (ex_date, kind, effect),
                None => (
                    listed,
                    UNDATED,
                    ActionEffect::Unknown(get(purpose).to_string()),
                ),
            };
            let action = CorporateAction {
                symbol: get(symbol).to_string(),
                ex_date,
                kind,
                effect,
            };
            if !actions.contains(&action) {
                actions.push(action);
            }
        }
    }
    Ok(actions)
}

/// The number at the start of `text` after spaces, `RS`, `RE` and dots, and what follows it.
fn leading_number(text: &str) -> Option<(Decimal, &str)> {
    let mut rest = text.trim_start();
    for unit in ["RS", "RE"] {
        rest = rest.strip_prefix(unit).unwrap_or(rest);
    }
    rest = rest.trim_start_matches(['.', ' ']);
    let len = rest
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(rest.len());
    let number = rest[..len].trim_end_matches('.').parse().ok()?;
    (number > Decimal::ZERO).then_some((number, &rest[len..]))
}

/// What a purpose such as `BONUS 1:1` or `FVSPLT FRM RS 10 TO RE 1` does to the price.
fn effects(purpose: &str) -> Vec<(&'static str, ActionEffect)> {
    let text = purpose.to_ascii_uppercase();
    // The text may have been cut inside its last number.
    let cut = |rest: &str| rest.is_empty() && text.len() >= PURPOSE_LEN;
    let unknown = || ActionEffect::Unknown(purpose.to_string());
    let mut found = Vec::new();
    let bonus = text.find("BON").map(|at| {
        let after = &text[at + 3..];
        after.strip_prefix("US").unwrap_or(after)
    });
    if let Some(after) = bonus.filter(|after| !after.starts_with('D')) {
        let ratio = || {
            let (new, rest) = leading_number(after)?;
            let (held, rest) = leading_number(rest.trim_start().strip_prefix(':')?)?;
            (!cut(rest)).then_some(ActionEffect::Factor {
                num: held,
                den: new + held,
            })
        };
        found.push(("bonus", ratio().unwrap_or_else(unknown)));
    }
    if let Some(at) = ["SPLT", "SPLIT", "SUB-DIV", "CNSLDATN", "CONSOL"]
        .iter()
        .find_map(|word| Some(text.find(word)? + word.len()))
    {
        let ratio = || {
            let from = text[at..]
                .find("FRM")
                .map(|i| at + i + 3)
                .or_else(|| text[at..].find("FROM").map(|i| at + i + 4))
                .unwrap_or(at);
            let (old, rest) = leading_number(&text[from..])?;
            let to = rest.find("TO")? + 2;
            let (new, rest) = leading_number(&rest[to..])?;
            // Cut or not, `5` of a split from 10 cannot have been `50`.
            let sure =
                !cut(rest) || (new < old && new * Decimal::TEN >= old && (old % new).is_zero());
            (sure && new != old).then_some(ActionEffect::Factor { num: new, den: old })
        };
        found.push(("split", ratio().unwrap_or_else(unknown)));
    }
    if found.is_empty()
        && [
            "RIGHT",
            "RGHTS",
            "MERGER",
            "SCHEME",
            "ARRANGEMENT",
            "SPIN",
            "CAP RED",
            "REDUCTION",
        ]
        .iter()
        .any(|word| text.contains(word))
    {
        found.push(("other", unknown()));
    }
    found
}

#[cfg(test)]
#[path = "bhavcopy_tests.rs"]
mod tests;
