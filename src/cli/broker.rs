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
use stockwise_venues::{BrokerQuotes, KeylessRouter, OsKeyring, SecretBackend, VenueError};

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

/// The holdings that the broker reports, or why they could not be read. Never saved, and never added to
/// anything of the user's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Held {
    pub shares: Result<Vec<Share>, String>,
}

/// Shares and how many of each the broker holds. `None` unless the settings turn this on.
pub(super) async fn quantities(
    cfg: &WorkspaceConfig,
) -> Option<Result<Vec<(InstrumentId, Decimal)>, String>> {
    quantities_with(cfg, &OsKeyring).await
}

async fn quantities_with(
    cfg: &WorkspaceConfig,
    backend: &dyn SecretBackend,
) -> Option<Result<Vec<(InstrumentId, Decimal)>, String>> {
    if !cfg.broker_holdings {
        return None;
    }
    let server = match server(cfg, backend) {
        Ok(server) => server,
        Err(why) => return Some(Err(why)),
    };
    let late = |_| Err(VenueError::Timeout(openalgo::ID.into()));
    let answer = tokio::time::timeout(PATIENCE, server.holdings()).await;
    Some(match answer.unwrap_or_else(late) {
        Ok(rows) => {
            // One share can be there in two products.
            let mut held: BTreeMap<InstrumentId, Decimal> = BTreeMap::new();
            for row in rows {
                *held.entry(row.instrument.canonical()).or_default() += row.qty;
            }
            held.retain(|_, qty| !qty.is_zero());
            Ok(held.into_iter().collect())
        }
        Err(error) => Err(openalgo::plain(&error)),
    })
}

/// The holdings with their prices. `None` unless the settings turn this on.
pub(super) async fn holdings(cfg: &WorkspaceConfig, now: i64) -> Option<Held> {
    let held = quantities(cfg).await?;
    let feed = router(cfg);
    Some(match (held, feed) {
        (Ok(held), Ok(feed)) => priced(held, feed, now).await,
        (Err(why), _) => Held { shares: Err(why) },
        (_, Err(error)) => Held {
            shares: Err(format!("{error:#}")),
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
        shares: Ok(shares.collect()),
    }
}

/// Said wherever these holdings are shown.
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
        let mut out = format!("Holdings at your broker, from {}\n", openalgo::NAME);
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
            "\n\nTotal at {}: value {}  today {}",
            openalgo::NAME,
            money(Some(value)),
            or_none(day.map(|d| signed(d, 2)))
        );
        if missing > 0 {
            out += &format!("\nWithout {missing} share(s) that have no price here");
        }
        if let Some(prices) = self.prices(tz) {
            out += &format!("\nPrices: {prices}");
        }
        format!("{out}\n{APART}.")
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
        json!({
            "source": openalgo::ID,
            "error": self.shares.as_ref().err(),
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
