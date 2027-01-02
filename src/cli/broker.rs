//! What the user's own broker gives the commands that show things: quotes, when the settings choose it, and
//! holdings, when the settings turn them on. OpenAlgo is the first broker.
//!
//! Nothing here is saved, added to the user's own holdings, or given to the MCP server.

use super::config::WorkspaceConfig;
use super::openalgo::saved_login;
use super::portfolio::{money, part_text, signed};
use super::quotes::{prices_note, utc_time};
use super::statusbar::{self, Row};
use anyhow::{Context, Result};
use chrono::TimeZone;
use rust_decimal::{Decimal, RoundingStrategy};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use stockwise_engine::insights::parts_of_whole;
use stockwise_types::{Currency, InstrumentId};
use stockwise_venues::brokers::openalgo::{self, OpenAlgoVenue};
use stockwise_venues::{
    BrokerPortfolio, BrokerQuotes, KeylessRouter, OsKeyring, SecretBackend, VenueError,
    ZerodhaCredentials, ZerodhaVenue, load_credentials,
};

/// How long to wait for the holdings before everything else is shown without them.
const PATIENCE: Duration = Duration::from_secs(6);
/// After this a server that failed is opened again, with the key that is saved then.
const OPEN_AGAIN: Duration = Duration::from_secs(60);

/// The server in the settings with the saved login, or why there is none, for a reader.
fn server(cfg: &WorkspaceConfig, backend: &dyn SecretBackend) -> Result<OpenAlgoVenue, String> {
    let name = openalgo::NAME;
    let Some(url) = &cfg.openalgo_url else {
        return Err(format!(
            "{name} has no address: add `url` under `[brokers.openalgo]` in your settings"
        ));
    };
    let opened = stockwise_venues::openalgo_server_url(url)
        .map_err(anyhow::Error::from)
        .and_then(|url| saved_login(&url, backend));
    opened.map_err(|e| match e.downcast_ref() {
        Some(VenueError::AuthMissing(_)) => {
            format!("no key for {name} is saved: run `stockwise venue login openalgo`")
        }
        Some(VenueError::Secret(_)) => {
            let why = e.to_string();
            format!(
                "the key for {name} could not be read: {}",
                why.trim_end_matches('.')
            )
        }
        _ => format!("{e:#}"),
    })
}

/// Whether the broker can be asked for quotes: the settings choose it and name its address, and the key
/// was saved for that address. The server itself is not asked.
pub(super) fn is_ready(cfg: &WorkspaceConfig, backend: &dyn SecretBackend) -> bool {
    cfg.broker_quotes && server(cfg, backend).is_ok()
}

/// The broker's quotes, one for the whole process: a page that asks every few seconds must neither read the
/// keyring each time nor forget that the server is away.
fn quotes(cfg: &WorkspaceConfig) -> Arc<BrokerQuotes> {
    type Opened = (Option<String>, Instant, Arc<BrokerQuotes>);
    static OPENED: Mutex<Option<Opened>> = Mutex::new(None);
    let mut opened = OPENED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((url, at, quotes)) = &*opened
        && *url == cfg.openalgo_url
        && (quotes.problem().is_none() || at.elapsed() < OPEN_AGAIN)
    {
        return Arc::clone(quotes);
    }
    let quotes = Arc::new(BrokerQuotes::new(server(cfg, &OsKeyring)));
    *opened = Some((
        cfg.openalgo_url.clone(),
        Instant::now(),
        Arc::clone(&quotes),
    ));
    quotes
}

/// The free sources, and before them the broker when the settings choose it. Only for showing prices.
pub(super) fn router(cfg: &WorkspaceConfig) -> Result<KeylessRouter> {
    let router = KeylessRouter::new().context("failed to initialize keyless feed router")?;
    Ok(if cfg.broker_quotes {
        router.with_broker(quotes(cfg))
    } else {
        router
    })
}

/// A share that the broker holds for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Share {
    pub id: InstrumentId,
    pub qty: Decimal,
    pub last: Option<Decimal>,
    pub prev: Option<Decimal>,
    /// Where the price is from, and when it was made.
    pub price: Option<(String, i64)>,
}

impl Share {
    pub fn value(&self) -> Option<Decimal> {
        self.qty.checked_mul(self.last?)
    }

    /// Today's change of the value.
    pub fn day(&self) -> Option<Decimal> {
        self.qty.checked_mul(self.last?.checked_sub(self.prev?)?)
    }
}

/// Open the configured Zerodha venue from the keyring, or explain why it is missing.
fn zerodha_venue(backend: &dyn SecretBackend) -> Result<ZerodhaVenue, String> {
    let creds: ZerodhaCredentials = load_credentials("zerodha", backend).map_err(|e| match e {
        VenueError::AuthMissing(_) => {
            "no login for Zerodha is saved: run `stockwise venue login zerodha --exchange`".into()
        }
        VenueError::Secret(err) => {
            let why = err.to_string();
            format!(
                "the login for Zerodha could not be read: {}",
                why.trim_end_matches('.')
            )
        }
        other => other.to_string(),
    })?;
    ZerodhaVenue::new(creds).map_err(|e| e.to_string())
}

/// If a saved `holdings/zerodha.json` snapshot exists alongside live `[brokers.zerodha] holdings = true`,
/// return a banner warning explaining both are shown separately with sync age and are NOT double-counted.
pub(super) fn zerodha_overlap_banner(
    holdings_dir: &std::path::Path,
    today: chrono::NaiveDate,
) -> Option<String> {
    let path = holdings_dir.join("zerodha.json");
    let body = std::fs::read(&path).ok()?;
    let val: Value = serde_json::from_slice(&body).ok()?;
    let age_text = match val
        .get("as_of")
        .and_then(Value::as_str)
        .and_then(|s| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
    {
        Some(as_of) => {
            let days = (today - as_of).num_days().max(0);
            format!("as of {as_of}, {days} day(s) ago")
        }
        None => "sync date unknown".to_string(),
    };
    Some(format!(
        "Note: saved holdings/zerodha.json ({age_text}) also exists. Live Zerodha holdings and \
         the saved snapshot are shown separately and are NOT double-counted in totals."
    ))
}

/// The holdings that the broker reports, or why they could not be read. Never saved, and never added to
/// anything of the user's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Held {
    pub source: String,
    pub name: String,
    pub shares: Result<Vec<Share>, String>,
    pub overlap_warning: Option<String>,
}

/// Shares and how many of each the broker holds. `None` unless the settings turn this on.
pub(super) async fn quantities(
    cfg: &WorkspaceConfig,
) -> Option<Result<Vec<(InstrumentId, Decimal)>, String>> {
    quantities_with(cfg, &OsKeyring).await.map(|(_, r)| r)
}

async fn quantities_with(
    cfg: &WorkspaceConfig,
    backend: &dyn SecretBackend,
) -> Option<(
    (&'static str, &'static str),
    Result<Vec<(InstrumentId, Decimal)>, String>,
)> {
    let (id, name, portfolio): (&'static str, &'static str, Box<dyn BrokerPortfolio>) =
        if cfg.broker_holdings {
            match server(cfg, backend) {
                Ok(server) => (openalgo::ID, openalgo::NAME, Box::new(server)),
                Err(why) => return Some(((openalgo::ID, openalgo::NAME), Err(why))),
            }
        } else if cfg.zerodha_holdings {
            match zerodha_venue(backend) {
                Ok(venue) => ("zerodha", "Zerodha", Box::new(venue)),
                Err(why) => return Some((("zerodha", "Zerodha"), Err(why))),
            }
        } else {
            return None;
        };
    let late = |_| Err(VenueError::Timeout(id.into()));
    let answer = tokio::time::timeout(PATIENCE, portfolio.fetch_holdings()).await;
    let res = match answer.unwrap_or_else(late) {
        Ok(rows) => {
            // One share can be there in two products.
            let mut held: BTreeMap<InstrumentId, Decimal> = BTreeMap::new();
            for row in rows {
                let qty = row.total_qty();
                if qty.is_zero() {
                    continue;
                }
                if let Ok(instrument) = row.instrument() {
                    *held.entry(instrument.canonical()).or_default() += qty;
                }
            }
            held.retain(|_, qty| !qty.is_zero());
            Ok(held.into_iter().collect())
        }
        Err(error) if id == openalgo::ID => Err(openalgo::plain(&error)),
        Err(error) => Err(error.to_string()),
    };
    Some(((id, name), res))
}

/// The holdings with their prices. `None` unless the settings turn this on.
pub(super) async fn holdings(cfg: &WorkspaceConfig, now: i64) -> Option<Held> {
    let ((id, name), held) = quantities_with(cfg, &OsKeyring).await?;
    let overlap_warning = if id == "zerodha" {
        let today = super::holdings::trades::india(now.saturating_mul(1_000_000_000));
        super::holdings::folder()
            .ok()
            .and_then(|dir| zerodha_overlap_banner(&dir, today))
    } else {
        None
    };
    let feed = router(cfg);
    Some(match (held, feed) {
        (Ok(held), Ok(feed)) => {
            let mut h = priced(held, feed, now).await;
            h.source = id.to_string();
            h.name = name.to_string();
            h.overlap_warning = overlap_warning;
            h
        }
        (Err(why), _) => Held {
            source: id.to_string(),
            name: name.to_string(),
            shares: Err(why),
            overlap_warning,
        },
        (_, Err(error)) => Held {
            source: id.to_string(),
            name: name.to_string(),
            shares: Err(format!("{error:#}")),
            overlap_warning,
        },
    })
}

async fn priced(held: Vec<(InstrumentId, Decimal)>, feed: KeylessRouter, now: i64) -> Held {
    let ids: Vec<InstrumentId> = held.iter().map(|(id, _)| id.clone()).collect();
    let quotes = statusbar::fetch_all(&Arc::new(feed), &ids).await;
    let shares = held.into_iter().zip(quotes).map(|((id, qty), quote)| {
        // Not kept for later either.
        let row = quote.ok().map(|quoted| Row::shown(&id, &quoted, now));
        Share {
            qty,
            last: row.as_ref().and_then(|r| r.last),
            prev: row.as_ref().and_then(|r| r.prev),
            price: row.and_then(|r| Some((r.venue, r.ts_ns?))),
            id,
        }
    });
    Held {
        source: openalgo::ID.to_string(),
        name: openalgo::NAME.to_string(),
        shares: Ok(shares.collect()),
        overlap_warning: None,
    }
}

/// Said wherever OpenAlgo holdings are shown.
pub(super) const APART: &str =
    "Read from OpenAlgo. Not saved, and not in the totals of your own holdings";

impl Held {
    fn priced(&self) -> impl Iterator<Item = &Share> {
        self.shares.iter().flatten()
    }

    /// Value and today's change of the shares that have a price, and how many have none. OpenAlgo gives
    /// Indian shares, so both are in rupees.
    pub fn total(&self) -> (Decimal, Option<Decimal>, usize) {
        let value = self.priced().filter_map(Share::value).sum();
        let days: Vec<Decimal> = self.priced().filter_map(Share::day).collect();
        let day = (!days.is_empty()).then(|| days.iter().sum());
        let missing = self.priced().filter(|s| s.value().is_none()).count();
        (value, day, missing)
    }

    /// How much of the broker's own total each share is, in the order of `shares`.
    pub fn parts(&self) -> Vec<Option<Decimal>> {
        let values: Vec<Option<Decimal>> = self.priced().map(Share::value).collect();
        parts_of_whole(&values)
    }

    /// Where the prices are from and when they were made.
    pub fn prices<Tz: TimeZone>(&self, tz: &Tz) -> Option<String>
    where
        Tz::Offset: std::fmt::Display,
    {
        let prices = self.priced().filter_map(|s| s.price.as_ref());
        prices_note(prices.map(|(source, ts_ns)| (source.as_str(), *ts_ns)), tz)
    }

    /// A table of its own, for below that of the user's holdings.
    pub fn table<Tz: TimeZone>(&self, tz: &Tz) -> String
    where
        Tz::Offset: std::fmt::Display,
    {
        let name = if self.name.is_empty() {
            openalgo::NAME
        } else {
            &self.name
        };
        let mut out = format!("Holdings at your broker, from {name}\n");
        if let Some(banner) = &self.overlap_warning {
            out += &format!("{banner}\n");
        }
        let shares = match &self.shares {
            Ok(shares) if shares.is_empty() => return out + "It reports none.",
            Ok(shares) => shares,
            Err(why) => return format!("{out}Not shown: {why}."),
        };
        out += &format!(
            "{:<14} {:>12} {:>12} {:>15} {:>8} {:>13}  CCY",
            "SYMBOL", "QTY", "LAST", "VALUE", "OF TOTAL", "TODAY"
        );
        let or_none = |text: Option<String>| text.unwrap_or_else(|| "n/a".into());
        for (share, part) in shares.iter().zip(self.parts()) {
            out += &format!(
                "\n{:<14} {:>12} {:>12} {:>15} {:>8} {:>13}  {}",
                share.id.symbol(),
                share.qty.normalize().to_string(),
                or_none(share.last.map(|p| p.normalize().to_string())),
                money(share.value()),
                part_text(part),
                or_none(share.day().map(|d| signed(d, 2))),
                Currency::INR.code(),
            );
        }
        let (value, day, missing) = self.total();
        out += &format!(
            "\n\nTotal at {name}: value {}  today {}",
            money(Some(value)),
            or_none(day.map(|d| signed(d, 2)))
        );
        if missing > 0 {
            out += &format!("\nWithout {missing} share(s) that have no price here");
        }
        if let Some(prices) = self.prices(tz) {
            out += &format!("\nPrices: {prices}");
        }
        let apart = if name == openalgo::NAME {
            APART.to_string()
        } else {
            format!("Read from {name}. Not saved, and not in the totals of your own holdings")
        };
        format!("{out}\n{apart}.")
    }

    pub fn json(&self) -> Value {
        let (value, day, _) = self.total();
        let shares: Vec<Value> = self
            .priced()
            .zip(self.parts())
            .map(|(s, part)| {
                json!({
                    "symbol": s.id,
                    "quantity": s.qty,
                    "last": s.last,
                    "prev_close": s.prev,
                    "value": s.value(),
                    "day_change": s.day(),
                    "pct_of_total": part.map(|p| p.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero)),
                    "source": s.price.as_ref().map(|(source, _)| source),
                    "time": s.price.as_ref().map(|(_, ts_ns)| utc_time(*ts_ns)),
                })
            })
            .collect();
        let read = self.shares.is_ok();
        let source = if self.source.is_empty() {
            openalgo::ID
        } else {
            &self.source
        };
        json!({
            "source": source,
            "error": self.shares.as_ref().err(),
            "overlap_warning": self.overlap_warning,
            "currency": Currency::INR.code(),
            "holdings": shares,
            "value": read.then_some(value),
            "day_change": day,
        })
    }
}

impl serde::Serialize for Held {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.json().serialize(serializer)
    }
}

#[cfg(test)]
#[path = "broker_tests.rs"]
mod tests;
