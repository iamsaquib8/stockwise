//! Daily prices of US shares from Massive (formerly Polygon), with the user's own API key. Written from
//! its public documentation (<https://massive.com/docs/rest/stocks>), and not tried with a real key.

use crate::http::{
    DEFAULT_TIMEOUT_SECS, http_client_builder, map_reqwest_error, now_ts_ns, parse_decimal_value,
    parse_price_value,
};
use crate::secrets::{Secret, SecretBackend};
use crate::traits::{
    History, MarketFeed, OddBar, VenueError, finished_in_range, finished_odd_in_range,
};
use async_trait::async_trait;
use chrono::{DateTime, Duration as Days, NaiveDate, NaiveTime, TimeDelta, Utc};
use reqwest::{Client, StatusCode};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use stockwise_bus::TzRule;
use stockwise_types::{Bar, Dividend, InstrumentId, Price, Tick, private_fs};
use tokio::sync::Mutex;

/// Its name for machines, in the keyring and as a folder.
pub const ID: &str = "massive";
/// The only server the key is sent to.
pub const DEFAULT_BASE_URL: &str = "https://api.massive.com";
/// What the free plan allows. StockWise cannot see which plan a key has, so it keeps to this one.
pub const REQUESTS_A_MINUTE: usize = 5;
/// Requests for one share: its bars and its dividends.
const REQUESTS_A_SHARE: usize = 2;
/// The free plan has two years. A day less, so that a day that begins meanwhile is no error.
const HISTORY_DAYS: i64 = 2 * 365 - 1;
const DAY_NS: i64 = 86_400 * 1_000_000_000;

/// Stored in the keyring under `venue:massive`.
#[derive(Debug, Clone, Deserialize)]
pub struct MassiveCredentials {
    /// The API key of the user's own Massive account.
    pub api_key: Secret,
}

/// The oldest time whose prices StockWise asks for.
#[must_use]
pub fn oldest_ns(now_ns: i64) -> i64 {
    (now_ns.div_euclid(DAY_NS) - HISTORY_DAYS) * DAY_NS
}

/// What Massive calls `instrument`, if it is a US share or fund. A share class comes after a dot there
/// (`BRK-B` is `BRK.B`). Indices need another plan.
#[must_use]
pub fn ticker(instrument: &InstrumentId) -> Option<String> {
    let symbol = instrument.yahoo_ticker();
    let (share, class) = symbol.split_once(['-', '.']).unwrap_or((&symbol, ""));
    let plain = |s: &str| s.bytes().all(|b| b.is_ascii_uppercase());
    if !instrument.is_us_listing() || share.is_empty() || !plain(share) || !plain(class) {
        return None;
    }
    match class.len() {
        0 => Some(share.into()),
        1 => Some(format!("{share}.{class}")),
        // Preferred shares, warrants and units have names of their own there.
        _ => None,
    }
}

/// The trading day of a daily bar. Until 4 December 2026 it is stamped with midnight in New York, and
/// from 7 December on with 21:00 on the evening before, when the night session opens.
fn day_of_bar(ts_ms: i64) -> Option<NaiveDate> {
    let at = DateTime::<Utc>::from_timestamp_millis(ts_ms)?;
    let local = TzRule::UsEastern.local_at(at).naive_local();
    Some((local + TimeDelta::hours(4)).date())
}

/// `time` in New York on `day`, in nanoseconds.
fn new_york_ns(day: NaiveDate, hour: u32, minute: u32) -> Option<i64> {
    let time = day.and_time(NaiveTime::from_hms_opt(hour, minute, 0)?);
    let offset = TzRule::UsEastern.offset_on_local_date(day);
    let at = time.and_local_timezone(offset).single()?;
    at.timestamp_nanos_opt()
}

fn bad(why: impl std::fmt::Display) -> VenueError {
    VenueError::Parse(format!("{ID}: {why}"))
}

/// The rows of an answer that has all of them. A next page is an error: what is asked for fits on one.
fn rows(body: &str) -> Result<Vec<Value>, VenueError> {
    let mut answer: Value = serde_json::from_str(body).map_err(|_| bad("no JSON"))?;
    if !matches!(answer["status"].as_str(), Some("OK" | "DELAYED")) {
        return Err(bad("an answer whose status is not OK"));
    }
    if answer.get("next_url").is_some_and(|url| !url.is_null()) {
        return Err(bad("an answer with more pages than expected"));
    }
    match answer["results"].take() {
        Value::Array(rows) => Ok(rows),
        // Nothing traded, or no such share.
        Value::Null => Ok(Vec::new()),
        _ => Err(bad("`results` is no list")),
    }
}

/// The finished days of an answer with bars, stamped like Yahoo's with the regular session. The prices
/// are adjusted for splits and not for dividends, like Yahoo's.
fn parse_bars(
    body: &str,
    instrument: &InstrumentId,
    now_ns: i64,
) -> Result<(Vec<Bar>, Vec<OddBar>), VenueError> {
    let rows = rows(body)?;
    let whole: Value = serde_json::from_str(body).map_err(|_| bad("no JSON"))?;
    if !rows.is_empty() && whole["adjusted"] != true {
        return Err(bad("prices that are not adjusted for splits"));
    }
    let (mut bars, mut odd) = (Vec::with_capacity(rows.len()), Vec::new());
    for row in rows {
        let day = row["t"].as_i64().and_then(day_of_bar);
        let day = day.ok_or_else(|| bad("a bar without a time"))?;
        let at = |hour, minute| new_york_ns(day, hour, minute).ok_or_else(|| bad("an odd day"));
        // Trading goes on until 20:00, and the day is published at 20:15.
        if at(20, 15)? > now_ns {
            continue;
        }
        let price = |key: &str| parse_price_value(&row[key], key);
        let bar = Bar {
            instrument: instrument.clone(),
            open_ts_ns: at(9, 30)?,
            close_ts_ns: at(16, 0)? - 1,
            open: price("o")?,
            high: price("h")?,
            low: price("l")?,
            close: price("c")?,
            volume: parse_decimal_value(&row["v"], "v")?,
        };
        if bar.validate().is_ok() {
            bars.push(bar);
        } else {
            let offset = TzRule::UsEastern.offset_on_local_date(day);
            let offset = i64::from(offset.local_minus_utc());
            odd.push(OddBar {
                close: Some(bar.close.as_decimal()),
                ..OddBar::new(bar.open_ts_ns, bar.close_ts_ns, offset, true)
            });
        }
    }
    Ok((bars, odd))
}

/// Dividends in the units of the bars: adjusted for the splits since.
fn parse_dividends(body: &str, instrument: &InstrumentId) -> Result<Vec<Dividend>, VenueError> {
    let mut dividends: Vec<Dividend> = Vec::new();
    for row in rows(body)? {
        let day = row["ex_dividend_date"].as_str();
        let day = day.and_then(|day| NaiveDate::parse_from_str(day, "%Y-%m-%d").ok());
        let ex_ns = day.and_then(|day| new_york_ns(day, 9, 30));
        let ex_ns = ex_ns.ok_or_else(|| bad("a dividend without a date"))?;
        if row["currency"] != "USD" {
            return Err(bad("a dividend that is not in dollars"));
        }
        let amount = parse_decimal_value(&row["split_adjusted_cash_amount"], "dividend")?;
        if amount <= Decimal::ZERO {
            continue;
        }
        // A special one can come on the day of a usual one, and a day has one amount here.
        match dividends.iter_mut().find(|d| d.ex_ns == ex_ns) {
            Some(same) => same.amount += amount,
            None => dividends.push(Dividend {
                instrument: instrument.clone(),
                ex_ns,
                amount,
            }),
        }
    }
    dividends.sort_by_key(|d| d.ex_ns);
    Ok(dividends)
}

/// Spreads requests, so that no `window` has more than [`REQUESTS_A_MINUTE`]. The times are in a file,
/// because the next command counts for the same key.
#[derive(Debug, Clone)]
pub(crate) struct Pace {
    pub(crate) file: PathBuf,
    pub(crate) window: Duration,
}

impl Pace {
    pub(crate) fn new(file: PathBuf, window: Duration) -> Self {
        Self { file, window }
    }

    fn open(&self) -> std::io::Result<(File, Vec<i64>)> {
        if let Some(folder) = self.file.parent() {
            private_fs::create_dir_all(folder)?;
        }
        let mut options = OpenOptions::new();
        let mut file = options
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.file)?;
        file.lock()?;
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        Ok((file, serde_json::from_str(&text).unwrap_or_default()))
    }

    /// When the request after `taken` may start, in milliseconds.
    fn next(&self, taken: &[i64], now: i64) -> i64 {
        let window = i64::try_from(self.window.as_millis()).unwrap_or(i64::MAX);
        let before = taken.len().checked_sub(REQUESTS_A_MINUTE);
        before.map_or(now, |i| now.max(taken[i].saturating_add(window)))
    }

    /// Times that still count. One far ahead is from a clock that was wrong.
    fn current(&self, mut taken: Vec<i64>, now: i64) -> Vec<i64> {
        taken.retain(|at| *at < now + 3_600_000);
        taken.sort_unstable();
        taken
    }

    /// How long until `requests` more could start.
    fn wait(&self, requests: usize) -> Duration {
        let now = Utc::now().timestamp_millis();
        let Ok((_, taken)) = self.open() else {
            return Duration::ZERO;
        };
        let mut taken = self.current(taken, now);
        for _ in 0..requests {
            taken.push(self.next(&taken, now));
        }
        millis(taken.last().map_or(0, |last| last - now))
    }

    /// Take the next free place, and wait for it.
    pub(crate) async fn turn(&self) -> std::io::Result<()> {
        let now = Utc::now().timestamp_millis();
        let at = {
            let (mut file, taken) = self.open()?;
            let mut taken = self.current(taken, now);
            let at = self.next(&taken, now);
            taken.push(at);
            let kept = taken.split_off(taken.len().saturating_sub(REQUESTS_A_MINUTE));
            file.set_len(0)?;
            file.rewind()?;
            file.write_all(&serde_json::to_vec(&kept)?)?;
            at
        };
        tokio::time::sleep(millis(at - now)).await;
        Ok(())
    }
}

fn millis(ms: i64) -> Duration {
    Duration::from_millis(u64::try_from(ms).unwrap_or(0))
}

/// Daily bars and dividends of the last two years.
#[derive(Debug)]
pub struct MassiveFeed {
    base_url: String,
    api_key: Secret,
    client: Client,
    pace: Pace,
    /// What was downloaded in this run. Two requests give everything there is of a share, so the
    /// stretches that the vault asks for one by one cost no more.
    known: Mutex<BTreeMap<String, History>>,
}

impl MassiveFeed {
    /// With the key in `backend`. `None` without one, also when the keyring cannot be read: then
    /// everything stays as it is without this source.
    #[must_use]
    pub fn open(backend: &dyn SecretBackend, folder: &Path) -> Option<Self> {
        let saved: MassiveCredentials = crate::load_credentials(ID, backend).ok()?;
        Self::new(saved, folder).ok()
    }

    /// Requests are counted in `folder`.
    pub fn new(credentials: MassiveCredentials, folder: &Path) -> Result<Self, VenueError> {
        Self::with_base_url(
            DEFAULT_BASE_URL,
            credentials,
            folder,
            Duration::from_secs(61),
        )
    }

    /// Against a server of a test, with [`REQUESTS_A_MINUTE`] in each `window`.
    pub fn with_base_url(
        base_url: &str,
        credentials: MassiveCredentials,
        folder: &Path,
        window: Duration,
    ) -> Result<Self, VenueError> {
        if !credentials.api_key.is_real() {
            return Err(VenueError::AuthMissing(ID.into()));
        }
        let client = http_client_builder(DEFAULT_TIMEOUT_SECS).build();
        Ok(Self {
            base_url: base_url.trim_end_matches('/').into(),
            api_key: Secret::new(credentials.api_key.expose().trim()),
            client: client
                .map_err(|e| VenueError::Http(format!("failed to build HTTP client: {e}")))?,
            pace: Pace {
                file: folder.join("requests.json"),
                window,
            },
            known: Mutex::default(),
        })
    }

    /// How long the limit makes the next share wait.
    #[must_use]
    pub fn wait(&self) -> Duration {
        self.pace.wait(REQUESTS_A_SHARE)
    }

    /// Whether everything there is of `instrument` was downloaded in this run.
    pub(crate) fn is_known(&self, instrument: &InstrumentId) -> bool {
        let known = self.known.try_lock();
        ticker(instrument).is_some_and(|ticker| known.is_ok_and(|k| k.contains_key(&ticker)))
    }

    /// The body of a good answer. Nothing else of an answer gets into an error, and the key is only in
    /// the header.
    async fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<String, VenueError> {
        let refused = |reason: &str| VenueError::Rejected {
            venue: ID.into(),
            reason: reason.into(),
        };
        self.pace
            .turn()
            .await
            .map_err(|e| VenueError::Http(format!("{ID}: requests cannot be counted: {e}")))?;
        let request = self.client.get(format!("{}{path}", self.base_url));
        let request = request.query(query).bearer_auth(self.api_key.expose());
        let answer = request.send().await.map_err(|e| map_reqwest_error(ID, e))?;
        match answer.status() {
            status if status.is_success() => {
                answer.text().await.map_err(|e| map_reqwest_error(ID, e))
            }
            StatusCode::UNAUTHORIZED => Err(refused(
                "Massive refused the API key; `stockwise venue login massive` saves another one",
            )),
            StatusCode::FORBIDDEN => Err(refused(
                "Massive says that your plan does not include these prices",
            )),
            StatusCode::NOT_FOUND => Err(VenueError::NotFound(format!("{ID}: HTTP 404"))),
            StatusCode::TOO_MANY_REQUESTS => Err(VenueError::RateLimited {
                venue: ID.into(),
                retry_after_ms: None,
            }),
            status => Err(VenueError::Http(format!("{ID}: HTTP {}", status.as_u16()))),
        }
    }

    /// Everything there is of `instrument`, downloaded once. It can name the share as an earlier request
    /// did, such as `BRK.B` for `BRK-B`.
    async fn all(&self, instrument: &InstrumentId) -> Result<History, VenueError> {
        let ticker = ticker(instrument).ok_or_else(|| {
            VenueError::Unsupported(format!(
                "Massive is only asked for US shares, not {instrument}"
            ))
        })?;
        let mut known = self.known.lock().await;
        if let Some(history) = known.get(&ticker) {
            return Ok(history.clone());
        }
        let now_ns = now_ts_ns();
        let from = DateTime::from_timestamp_nanos(oldest_ns(now_ns)).date_naive();
        let to = TzRule::UsEastern.local_at(DateTime::from_timestamp_nanos(now_ns));
        // The night session of tomorrow can have begun.
        let (from, to) = (
            from.to_string(),
            (to.date_naive() + Days::days(1)).to_string(),
        );
        let bars = self
            .get(
                &format!("/v2/aggs/ticker/{ticker}/range/1/day/{from}/{to}"),
                &[("adjusted", "true"), ("sort", "asc"), ("limit", "50000")],
            )
            .await?;
        let (bars, odd) = parse_bars(&bars, instrument, now_ns)?;
        let paid = self
            .get(
                "/stocks/v1/dividends",
                &[
                    ("ticker", ticker.as_str()),
                    ("ex_dividend_date.gte", &from),
                    ("ex_dividend_date.lte", &to),
                    ("limit", "5000"),
                ],
            )
            .await?;
        let history = History {
            bars,
            odd,
            dividends: parse_dividends(&paid, instrument)?,
            ..History::default()
        };
        known.insert(ticker, history.clone());
        Ok(history)
    }

    /// The newest finished day of AAPL and its close, to try the key.
    pub async fn check(&self) -> Result<(NaiveDate, Price), VenueError> {
        let probe: InstrumentId = "AAPL".parse().map_err(|_| bad("AAPL is no symbol"))?;
        let history = self.all(&probe).await?;
        let last = history
            .bars
            .last()
            .ok_or_else(|| bad("no prices of AAPL"))?;
        let day = DateTime::from_timestamp_nanos(last.open_ts_ns).date_naive();
        Ok((day, last.close))
    }
}

#[async_trait]
impl MarketFeed for MassiveFeed {
    fn id(&self) -> &str {
        ID
    }

    /// Refused: the free plan has no current prices, and an old one must not look like one.
    async fn fetch_quote(&self, _: &InstrumentId) -> Result<Tick, VenueError> {
        Err(VenueError::Unsupported(
            "Massive is only used for prices of past days".into(),
        ))
    }

    async fn fetch_bars(
        &self,
        _: &InstrumentId,
        _: &str,
        _: usize,
    ) -> Result<Vec<Bar>, VenueError> {
        Err(VenueError::Unsupported(
            "Massive is only used for whole series of past days".into(),
        ))
    }

    fn has_dividends(&self, instrument: &InstrumentId) -> bool {
        ticker(instrument).is_some()
    }

    async fn fetch_history(
        &self,
        instrument: &InstrumentId,
        resolution: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<History, VenueError> {
        if resolution != "1d" {
            return Err(VenueError::Unsupported(
                "Massive is only used for daily prices".into(),
            ));
        }
        let mut all = self.all(instrument).await?;
        all.dividends
            .retain(|d| (from_ns..=to_ns).contains(&d.ex_ns));
        let bars = all.bars.iter_mut().map(|b| &mut b.instrument);
        let dividends = all.dividends.iter_mut().map(|d| &mut d.instrument);
        for name in bars.chain(dividends) {
            *name = instrument.clone();
        }
        Ok(History {
            bars: finished_in_range(all.bars, from_ns, to_ns),
            odd: finished_odd_in_range(all.odd, from_ns, to_ns),
            dividends: all.dividends,
            ..History::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn id(symbol: &str) -> InstrumentId {
        symbol.parse().unwrap()
    }

    fn ms(at: &str) -> i64 {
        DateTime::parse_from_rfc3339(at).unwrap().timestamp_millis()
    }

    fn ns(at: &str) -> i64 {
        ms(at) * 1_000_000
    }

    #[test]
    fn only_us_shares_have_a_name_there() {
        for (symbol, name) in [
            ("AAPL", Some("AAPL")),
            ("NASDAQ:AAPL", Some("AAPL")),
            ("BRK-B", Some("BRK.B")),
            ("BRK.B", Some("BRK.B")),
            ("BAC-PL", None),
            ("^GSPC", None),
            ("BTC-USD", None),
            ("BINANCE:BTCUSDT", None),
            ("RELIANCE.NS", None),
            ("LON:VOD", None),
            ("SHOP.TO", None),
        ] {
            assert_eq!(ticker(&id(symbol)).as_deref(), name, "{symbol}");
        }
    }

    #[test]
    fn a_bar_has_the_same_day_before_and_after_the_night_session_came() {
        for (stamp, day) in [
            // Midnight in New York, in winter and in summer.
            ("2026-12-04T05:00:00Z", "2026-12-04"),
            ("2026-07-01T04:00:00Z", "2026-07-01"),
            // 21:00 on the evening before. Monday begins on Sunday.
            ("2026-12-07T02:00:00Z", "2026-12-07"),
            ("2026-12-08T02:00:00Z", "2026-12-08"),
            ("2027-07-01T01:00:00Z", "2027-07-01"),
            // The clocks changed on Sunday, 14 March 2027, and on Sunday, 1 November 2026.
            ("2027-03-15T01:00:00Z", "2027-03-15"),
            ("2026-11-02T05:00:00Z", "2026-11-02"),
        ] {
            let found = day_of_bar(ms(stamp)).unwrap();
            assert_eq!(found.to_string(), day, "{stamp}");
        }
    }

    fn answer(rows: &str) -> String {
        format!(r#"{{"ticker":"KO","adjusted":true,"status":"OK","results":[{rows}]}}"#)
    }

    fn row(at: &str, low: &str) -> String {
        format!(
            r#"{{"t":{},"o":70.1,"h":71.25,"l":{low},"c":70.5,"v":1200.5,"n":3}}"#,
            ms(at)
        )
    }

    #[test]
    fn a_bar_gets_the_hours_of_the_regular_session() {
        let body = answer(&row("2026-12-08T02:00:00Z", "69.9"));
        let (bars, odd) = parse_bars(&body, &id("KO"), ns("2026-12-10T00:00:00Z")).unwrap();
        assert!(odd.is_empty());
        assert_eq!(bars[0].open_ts_ns, ns("2026-12-08T14:30:00Z"));
        assert_eq!(bars[0].close_ts_ns, ns("2026-12-08T21:00:00Z") - 1);
        assert_eq!(bars[0].close.as_decimal(), dec!(70.5));
        assert_eq!(bars[0].volume, dec!(1200.5));
    }

    #[test]
    fn a_day_counts_once_trading_after_hours_is_over() {
        let body = answer(&row("2026-12-08T02:00:00Z", "69.9"));
        let at = |now: &str| parse_bars(&body, &id("KO"), ns(now)).unwrap().0.len();
        assert_eq!(at("2026-12-08T21:30:00Z"), 0, "16:30");
        assert_eq!(at("2026-12-09T01:14:59Z"), 0, "20:14");
        assert_eq!(at("2026-12-09T01:15:00Z"), 1, "20:15");
    }

    #[test]
    fn an_impossible_bar_is_left_out_and_told() {
        let body = answer(&row("2026-12-08T02:00:00Z", "70.3"));
        let (bars, odd) = parse_bars(&body, &id("KO"), ns("2026-12-10T00:00:00Z")).unwrap();
        assert!(bars.is_empty());
        assert!(odd[0].left_out);
        assert_eq!(odd[0].day.to_string(), "2026-12-08");
    }

    #[test]
    fn an_answer_that_cannot_be_trusted_is_refused() {
        let now = ns("2026-12-10T00:00:00Z");
        let good = answer(&row("2026-12-08T02:00:00Z", "69.9"));
        for (body, why) in [
            (good.replace("true", "false"), "not adjusted"),
            (good.replace("OK", "ERROR"), "status"),
            (
                good.replace(r#""status""#, r#""next_url":"https://x","status""#),
                "more pages",
            ),
            ("<html>".to_string(), "no JSON"),
        ] {
            let error = parse_bars(&body, &id("KO"), now).unwrap_err();
            assert!(error.to_string().contains(why), "{error}");
        }
        let none = r#"{"ticker":"KO","adjusted":true,"resultsCount":0,"status":"OK"}"#;
        assert!(parse_bars(none, &id("KO"), now).unwrap().0.is_empty());
    }

    #[test]
    fn dividends_are_in_the_units_of_the_bars() {
        let paid = |day: &str, currency: &str| {
            format!(
                r#"{{"ex_dividend_date":"{day}","currency":"{currency}","cash_amount":1.0,"split_adjusted_cash_amount":0.25}}"#
            )
        };
        let twice = [paid("2026-08-10", "USD"), paid("2026-08-10", "USD")].join(",");
        let found = parse_dividends(&answer(&twice), &id("KO")).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].amount, dec!(0.50));
        assert_eq!(found[0].ex_ns, ns("2026-08-10T13:30:00Z"));
        assert!(parse_dividends(&answer(&paid("2026-08-10", "EUR")), &id("KO")).is_err());
    }

    #[test]
    fn a_sixth_request_waits_for_the_first_to_be_a_minute_old() {
        let pace = Pace {
            file: PathBuf::new(),
            window: Duration::from_secs(60),
        };
        let taken = [0, 1_000, 2_000, 3_000];
        assert_eq!(pace.next(&taken, 4_000), 4_000);
        let taken = [0, 1_000, 2_000, 3_000, 4_000];
        assert_eq!(pace.next(&taken, 5_000), 60_000);
        assert_eq!(pace.next(&taken, 90_000), 90_000);
        // A clock that was a day ahead does not stop everything.
        assert_eq!(pace.current(vec![86_400_000, 5], 10), [5]);
    }
}
