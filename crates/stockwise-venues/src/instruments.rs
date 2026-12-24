//! Broker instrument ids, looked up in the list each broker publishes every morning.
//!
//! Angel One, Dhan and Upstox orders name a share by the broker's own id, not its ticker. The
//! lookup fails closed: no list for today, no exact match or more than one match is an error,
//! so an order can never go out for a share that was guessed.

use crate::http::{build_http_client, map_reqwest_error, read_checked_body};
use crate::session::IST;
use crate::traits::VenueError;
use chrono::{DateTime, Duration, NaiveDate, Utc};
use flate2::read::GzDecoder;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use stockwise_types::{InstrumentId, OrderIntent, private_fs};
use stockwise_vault::Vault;
use tokio::sync::Mutex;

/// The largest list is about 40 MB.
const MAX_LIST_BYTES: usize = 256 * 1024 * 1024;
const DOWNLOAD_TIMEOUT_SECS: u64 = 120;

/// Brokers whose orders need their own instrument id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListBroker {
    /// Angel One `symboltoken`.
    Angel,
    /// Dhan `securityId`.
    Dhan,
    /// Upstox `instrument_token` (instrument key).
    Upstox,
}

impl ListBroker {
    fn id(self) -> &'static str {
        match self {
            Self::Angel => "angel",
            Self::Dhan => "dhan",
            Self::Upstox => "upstox",
        }
    }

    fn urls(self) -> Vec<String> {
        let urls: &[&str] = match self {
            Self::Angel => {
                &["https://margincalculator.angelone.in/OpenAPI_File/files/OpenAPIScripMaster.json"]
            }
            Self::Dhan => &["https://images.dhan.co/api-data/api-scrip-master.csv"],
            Self::Upstox => &[
                "https://assets.upstox.com/market-quote/instruments/exchange/NSE.json.gz",
                "https://assets.upstox.com/market-quote/instruments/exchange/BSE.json.gz",
            ],
        };
        urls.iter().map(ToString::to_string).collect()
    }
}

/// Indian stock exchange an order goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Exchange {
    /// National Stock Exchange.
    Nse,
    /// Bombay Stock Exchange.
    Bse,
}

impl Exchange {
    /// `"NSE"` or `"BSE"`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nse => "NSE",
            Self::Bse => "BSE",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "NSE" | "NSE_EQ" => Some(Self::Nse),
            "BSE" | "BSE_EQ" => Some(Self::Bse),
            _ => None,
        }
    }

    /// Whether a series (NSE) or group (BSE) holds shares and ETFs, not bonds.
    fn is_equity_series(self, series: &str) -> bool {
        match self {
            Self::Nse => matches!(series, "EQ" | "BE"),
            Self::Bse => !matches!(series, "" | "F" | "G"),
        }
    }
}

/// One share as a broker lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listing {
    /// Exchange the listing trades on.
    pub exchange: Exchange,
    /// Exchange ticker, such as `SBIN`.
    pub ticker: String,
    /// The broker's own symbol, such as Angel One's `SBIN-EQ`.
    pub trading_symbol: String,
    /// The id the broker wants in an order.
    pub id: String,
    /// The exchange's numeric code, such as BSE's `500112`.
    pub code: String,
}

/// `None` is a missing or `null` field, so one odd row does not spoil the whole list.
#[derive(Deserialize)]
struct AngelRow {
    token: Option<String>,
    symbol: Option<String>,
    exch_seg: Option<String>,
    instrumenttype: Option<String>,
}

fn parse_angel(body: &[u8]) -> Result<Vec<Listing>, VenueError> {
    let rows: Vec<AngelRow> = serde_json::from_slice(body).map_err(|e| bad_list("angel", e))?;
    let listing = |r: AngelRow| {
        let (token, symbol) = (r.token.unwrap_or_default(), r.symbol?);
        let exchange = Exchange::parse(&r.exch_seg?)?;
        // Shares and bonds have an empty type; indices and contracts name theirs.
        if !r.instrumenttype?.is_empty() {
            return None;
        }
        let ticker = match exchange {
            Exchange::Nse => {
                let (ticker, series) = symbol.rsplit_once('-')?;
                exchange.is_equity_series(series).then_some(ticker)?
            }
            // The list has no BSE group; share and ETF codes start with 5, bonds with 9.
            Exchange::Bse => token.starts_with('5').then_some(symbol.as_str())?,
        };
        Some(Listing {
            exchange,
            ticker: ticker.to_string(),
            code: token.clone(),
            id: token,
            trading_symbol: symbol,
        })
    };
    Ok(rows.into_iter().filter_map(listing).collect())
}

#[derive(Deserialize)]
struct UpstoxRow {
    segment: Option<String>,
    instrument_type: Option<String>,
    instrument_key: Option<String>,
    exchange_token: Option<String>,
    trading_symbol: Option<String>,
}

fn parse_upstox(body: &[u8]) -> Result<Vec<Listing>, VenueError> {
    let rows: Vec<UpstoxRow> = serde_json::from_slice(body).map_err(|e| bad_list("upstox", e))?;
    let listing = |r: UpstoxRow| {
        let (segment, ticker) = (r.segment?, r.trading_symbol?);
        let id = r.instrument_key.unwrap_or_default();
        let exchange = Exchange::parse(&segment)?;
        let keyed = id.is_empty() || id.split_once('|')?.0 == segment;
        (keyed && exchange.is_equity_series(&r.instrument_type?)).then(|| Listing {
            exchange,
            trading_symbol: ticker.clone(),
            ticker,
            id,
            code: r.exchange_token.unwrap_or_default(),
        })
    };
    Ok(rows.into_iter().filter_map(listing).collect())
}

/// The cells of one CSV line. A comma inside double quotes does not end a cell.
fn csv_cells(line: &str) -> Vec<&str> {
    let mut quoted = false;
    line.split(|c| {
        quoted ^= c == '"';
        c == ',' && !quoted
    })
    .map(|cell| cell.trim_matches('"'))
    .collect()
}

fn parse_dhan(body: &[u8]) -> Result<Vec<Listing>, VenueError> {
    let text = std::str::from_utf8(body).map_err(|e| bad_list("dhan", e))?;
    let mut lines = text.lines();
    let header: Vec<&str> = lines.next().unwrap_or_default().split(',').collect();
    let column = |name: &str| {
        let found = header.iter().position(|h| *h == name);
        found.ok_or_else(|| bad_list("dhan", format!("no {name} column")))
    };
    let exchange = column("SEM_EXM_EXCH_ID")?;
    let segment = column("SEM_SEGMENT")?;
    let id = column("SEM_SMST_SECURITY_ID")?;
    let instrument = column("SEM_INSTRUMENT_NAME")?;
    let symbol = column("SEM_TRADING_SYMBOL")?;
    let kind = column("SEM_EXCH_INSTRUMENT_TYPE")?;
    let series = column("SEM_SERIES")?;
    // A list that ends inside a row is not whole; the shares after it would look unlisted.
    let last = text.trim_end().lines().last().unwrap_or_default();
    if csv_cells(last).len() < header.len() {
        return Err(bad_list("dhan", "it ends in the middle of a row"));
    }
    let listing = |line: &str| {
        let cells = csv_cells(line);
        if cells.len() != header.len() || cells[segment] != "E" || cells[instrument] != "EQUITY" {
            return None;
        }
        let exchange = Exchange::parse(cells[exchange])?;
        (cells[kind] != "DBT" && exchange.is_equity_series(cells[series])).then(|| Listing {
            exchange,
            ticker: cells[symbol].to_string(),
            trading_symbol: cells[symbol].to_string(),
            id: cells[id].to_string(),
            code: cells[id].to_string(),
        })
    };
    Ok(lines.filter_map(listing).collect())
}

fn bad_list(broker: &str, why: impl std::fmt::Display) -> VenueError {
    VenueError::Parse(format!("{broker} instrument list: {why}"))
}

/// Split an instrument into its exchange and bare ticker. The exchange must be stated, by
/// `NSE:`/`BSE:` or by `.NS`/`.BO`, and the two must agree.
pub(crate) fn exchange_and_ticker<'a>(
    broker: &str,
    instrument: &'a InstrumentId,
) -> Result<(Exchange, &'a str), VenueError> {
    let refuse = |reason: String| VenueError::Rejected {
        venue: broker.to_string(),
        reason,
    };
    let symbol = instrument.symbol();
    let (ticker, suffix) = if let Some(ticker) = symbol.strip_suffix(".NS") {
        (ticker, Some(Exchange::Nse))
    } else if let Some(ticker) = symbol.strip_suffix(".BO") {
        (ticker, Some(Exchange::Bse))
    } else {
        (symbol, None)
    };
    let prefix = Exchange::parse(instrument.venue());
    if prefix.is_none() && instrument.venue() != "AUTO" {
        return Err(refuse(format!("{instrument} is not an NSE or BSE share")));
    }
    match (prefix, suffix) {
        (Some(a), Some(b)) if a != b => Err(refuse(format!(
            "{instrument} names two exchanges; use {ticker}.NS or {ticker}.BO"
        ))),
        (Some(exchange), _) | (None, Some(exchange)) => Ok((exchange, ticker)),
        (None, None) => Err(refuse(format!(
            "{ticker} does not say which exchange; use {ticker}.NS or {ticker}.BO"
        ))),
    }
}

/// The one listing that is exactly `instrument`.
fn find(
    broker: &str,
    listings: &[Listing],
    instrument: &InstrumentId,
) -> Result<Listing, VenueError> {
    let (exchange, ticker) = exchange_and_ticker(broker, instrument)?;
    let mut found = listings.iter().filter(|l| {
        l.exchange == exchange
            && (l.ticker == ticker
                || l.trading_symbol == ticker
                || (exchange == Exchange::Bse && l.code == ticker))
    });
    let refuse = |what: &str| VenueError::Rejected {
        venue: broker.to_string(),
        reason: format!(
            "{ticker} on {} {what} in today's {broker} instrument list, so no order was sent",
            exchange.as_str()
        ),
    };
    let first = found.next().ok_or_else(|| refuse("is not a share"))?;
    if found.any(|other| other.id != first.id) {
        return Err(refuse("matches more than one share"));
    }
    if first.id.is_empty() {
        return Err(refuse("has no id"));
    }
    Ok(first.clone())
}

/// The day whose list applies at `now`. The brokers were seen to publish between 05:30 and
/// 08:20 IST, so until 08:30 the previous day's list is accepted.
fn list_day(now: DateTime<Utc>) -> NaiveDate {
    (now.with_timezone(&IST) - Duration::minutes(8 * 60 + 30)).date_naive()
}

/// A broker's instrument list, downloaded once per day and kept on disk.
#[derive(Debug)]
pub struct InstrumentList {
    broker: ListBroker,
    urls: Vec<String>,
    dir: PathBuf,
    client: Client,
    /// Held while loading, so simultaneous orders share one download.
    loading: Mutex<()>,
}

impl InstrumentList {
    /// The broker's published list, kept in the StockWise data directory.
    pub fn new(broker: ListBroker) -> Result<Self, VenueError> {
        let dir = Vault::default_dir().with_file_name("instruments");
        Self::with_source(broker, broker.urls(), dir)
    }

    /// A list read from `urls` and kept in `dir`.
    pub fn with_source(
        broker: ListBroker,
        urls: Vec<String>,
        dir: PathBuf,
    ) -> Result<Self, VenueError> {
        Ok(Self {
            broker,
            urls,
            dir,
            client: build_http_client(DOWNLOAD_TIMEOUT_SECS)?,
            loading: Mutex::new(()),
        })
    }

    /// The listing for the share in a new order, from the list that applies at `now`.
    pub async fn resolve(
        &self,
        intent: &OrderIntent,
        now: DateTime<Utc>,
    ) -> Result<Listing, VenueError> {
        let broker = self.broker.id();
        let OrderIntent::Submit { instrument, .. } = intent else {
            return Err(VenueError::Unsupported(format!(
                "{broker} submit expects OrderIntent::Submit"
            )));
        };
        // Refuse an unclear symbol before downloading anything.
        exchange_and_ticker(broker, instrument)?;
        find(broker, &self.load(list_day(now)).await?, instrument)
    }

    async fn load(&self, day: NaiveDate) -> Result<Vec<Listing>, VenueError> {
        let _guard = self.loading.lock().await;
        let broker = self.broker.id();
        // `v2` lists keep the rows without an id; older files had dropped them.
        let path = self.dir.join(format!("{broker}-v2-{day}.json"));
        let kept = std::fs::read(&path)
            .ok()
            .and_then(|raw| serde_json::from_slice::<Vec<Listing>>(&raw).ok());
        if let Some(listings) = kept.filter(|l| is_complete(l)) {
            return Ok(listings);
        }

        let mut listings = Vec::new();
        for url in &self.urls {
            let body = self.download(url, day).await?;
            listings.extend(match self.broker {
                ListBroker::Angel => parse_angel(&body)?,
                ListBroker::Dhan => parse_dhan(&body)?,
                ListBroker::Upstox => parse_upstox(&body)?,
            });
        }
        listings.retain(|l| !l.ticker.is_empty());
        if !is_complete(&listings) {
            return Err(bad_list(broker, "it has no NSE or no BSE shares"));
        }
        // The list is good even if it cannot be saved; the next order downloads it again.
        let _ = self.keep(&path, &listings);
        Ok(listings)
    }

    async fn download(&self, url: &str, day: NaiveDate) -> Result<Vec<u8>, VenueError> {
        let broker = self.broker.id();
        let source = format!("{broker} instrument list");
        let sent = self.client.get(url).send().await;
        let mut resp = sent.map_err(|e| map_reqwest_error(&source, e))?;
        if !resp.status().is_success() {
            read_checked_body(&source, resp).await?;
            return Err(bad_list(broker, "unexpected reply"));
        }
        // A broker may publish late; its old list must not be kept as today's.
        let published = resp
            .headers()
            .get(reqwest::header::LAST_MODIFIED)
            .and_then(|v| DateTime::parse_from_rfc2822(v.to_str().ok()?).ok())
            .map(|at| at.with_timezone(&IST).date_naive());
        if published.is_none_or(|published| published < day) {
            return Err(VenueError::Rejected {
                venue: broker.to_string(),
                reason: format!(
                    "{broker} has not published its instrument list for {day} yet, so no order \
                     was sent"
                ),
            });
        }
        let mut body = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| map_reqwest_error(&source, e))?
        {
            if body.len() + chunk.len() > MAX_LIST_BYTES {
                return Err(bad_list(broker, "it is too large"));
            }
            body.extend_from_slice(&chunk);
        }
        if !body.starts_with(&[0x1f, 0x8b]) {
            return Ok(body);
        }
        let mut plain = Vec::new();
        GzDecoder::new(body.as_slice())
            .take(MAX_LIST_BYTES as u64 + 1)
            .read_to_end(&mut plain)
            .map_err(|e| bad_list(broker, e))?;
        if plain.len() > MAX_LIST_BYTES {
            return Err(bad_list(broker, "it is too large"));
        }
        Ok(plain)
    }

    /// Write today's list in one step, then remove this broker's older ones.
    fn keep(&self, path: &Path, listings: &[Listing]) -> std::io::Result<()> {
        private_fs::create_dir_all(&self.dir)?;
        let prefix = format!("{}-", self.broker.id());
        let unique = crate::http::now_ts_ns();
        let tmp = self
            .dir
            .join(format!(".{prefix}{}-{unique}.tmp", std::process::id()));
        let written = private_fs::create_new(&tmp).and_then(|mut file| {
            file.write_all(&serde_json::to_vec(listings)?)?;
            file.sync_all()?;
            std::fs::rename(&tmp, path)
        });
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written?;
        for entry in std::fs::read_dir(&self.dir)?.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // Older days only: another process may already have saved a newer one.
            if name.starts_with(&prefix) && name.ends_with(".json") && entry.path().as_path() < path
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        Ok(())
    }
}

/// A cut-off or wrong file must not be mistaken for a list in which a share is missing.
fn is_complete(listings: &[Listing]) -> bool {
    [Exchange::Nse, Exchange::Bse].iter().all(|e| {
        listings
            .iter()
            .any(|l| l.exchange == *e && !l.id.is_empty())
    })
}
