use super::prices::{ForSignal, Loaded, Prices, load, plain_error, progress};
use super::{
    Request, Row, SignalCommand, check_with_holidays as check_rule, opened_since, output, request,
};
use crate::cli::config::WorkspaceConfig;
use crate::cli::error::{CliError, json_error};
use crate::cli::history::{DAY_NS, day_of};
use crate::cli::second_source_tests::with_massive;
use crate::cli::{Cli, Command};
use async_trait::async_trait;
use chrono::{DateTime, Datelike, Weekday};
use clap::Parser;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use std::path::PathBuf;
use stockwise_engine::volume::CutOrder;
use stockwise_engine::{Answer, PriceList, Saved, TomlStrategySpec, lead_bars};
use stockwise_types::{
    Bar, Dividend, InstrumentId, Price, Qty, QuoteUnit, SessionState, Side, Tick, private_fs,
};
use stockwise_vault::{SegmentKind, Vault};
use stockwise_venues::history::Note;
use stockwise_venues::history::warmup_lead_ns;
use stockwise_venues::{History, MarketFeed, OddBar, VenueError};

mod for_ai;
mod looked_at;
mod references;
mod saved;
mod scored;
mod told;

const HOUR_NS: i64 = 3_600 * 1_000_000_000;
const WARMUP: usize = 10;
/// First day of every series, long before [`FROM`].
const FIRST: &str = "2024-06-03";
const FROM: &str = "2026-01-01";

/// A price source in memory. It serves the bars that have ended by `now_ns`.
struct Feed {
    now_ns: i64,
    bars: Vec<Bar>,
    /// Yahoo's last price of a session whose official close is late.
    unofficial: Option<Bar>,
    dividends: Vec<Dividend>,
    /// Days that the feed leaves out, because their prices are impossible.
    odd: Vec<(InstrumentId, OddBar)>,
    /// Symbols whose requests fail.
    down: Vec<&'static str>,
    /// Symbols that the feed does not have.
    unknown: Vec<&'static str>,
    /// Symbols whose dividends the feed does not know.
    no_dividends: Vec<&'static str>,
}

impl Feed {
    fn new(now: &str, bars: &[Vec<Bar>]) -> Self {
        Self {
            now_ns: at(now),
            bars: bars.concat(),
            unofficial: None,
            dividends: Vec::new(),
            odd: Vec::new(),
            down: Vec::new(),
            unknown: Vec::new(),
            no_dividends: Vec::new(),
        }
    }

    fn check(&self, id: &InstrumentId) -> Result<(), VenueError> {
        if self.down.contains(&id.symbol()) {
            return Err(VenueError::Disconnected("test".into()));
        }
        if self.unknown.contains(&id.symbol()) {
            let raw = r#"yahoo: HTTP 404 {"chart":{"result":null,"error":{"code":"Not Found"}}}"#;
            return Err(VenueError::NotFound(raw.into()));
        }
        Ok(())
    }
}

#[async_trait]
impl MarketFeed for Feed {
    fn id(&self) -> &str {
        "test"
    }

    async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
        self.check(id)?;
        let bar = self.bars.iter().rfind(|b| b.instrument == *id);
        let bar = bar.ok_or_else(|| VenueError::NotFound(id.to_string()))?;
        Ok(Tick {
            instrument: bar.instrument.clone(),
            ts_ns: bar.close_ts_ns,
            last: bar.close,
            size: Qty::new(dec!(1)),
            bid: None,
            ask: None,
            session: SessionState::Regular,
        })
    }

    async fn fetch_bars(
        &self,
        _: &InstrumentId,
        _: &str,
        _: usize,
    ) -> Result<Vec<Bar>, VenueError> {
        unreachable!()
    }

    fn has_dividends(&self, id: &InstrumentId) -> bool {
        !id.symbol().starts_with('^') && !self.no_dividends.contains(&id.symbol())
    }

    async fn fetch_history(
        &self,
        id: &InstrumentId,
        resolution: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<History, VenueError> {
        assert_eq!(resolution, "1d");
        self.check(id)?;
        let asked = |b: &Bar| {
            b.instrument == *id
                && (from_ns..=to_ns).contains(&b.open_ts_ns)
                && b.close_ts_ns <= self.now_ns
        };
        let paid = |d: &Dividend| d.instrument == *id && (from_ns..=to_ns).contains(&d.ex_ns);
        Ok(History {
            bars: self.bars.iter().filter(|b| asked(b)).cloned().collect(),
            unofficial: self.unofficial.clone().filter(asked),
            dividends: self.dividends.iter().filter(|d| paid(d)).cloned().collect(),
            splits: Vec::new(),
            odd: self
                .odd
                .iter()
                .filter(|(of, _)| of == id)
                .map(|(_, odd)| *odd)
                .collect(),
            hours: None,
        })
    }
}

struct TempVault(PathBuf, Vault);

impl TempVault {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-signals-{tag}-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        private_fs::create_dir_all(&dir).unwrap();
        let vault = Vault::open(&dir).unwrap();
        Self(dir, vault)
    }
}

impl Drop for TempVault {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn at(rfc3339: &str) -> i64 {
    let time = DateTime::parse_from_rfc3339(rfc3339).unwrap();
    time.timestamp_nanos_opt().unwrap()
}

fn midnight(day: &str) -> i64 {
    at(&format!("{day}T00:00:00Z"))
}

/// One bar on `day`, in the hours of the exchange of `id`.
fn bar(id: &InstrumentId, day_ns: i64, close: Decimal) -> Bar {
    let (open, hours) = match id.symbol() {
        _ if id.is_crypto_pair() => (0, 24 * HOUR_NS),
        _ if id.is_indian_market() => (15 * HOUR_NS / 4, 25 * HOUR_NS / 4),
        s if s.ends_with(".L") => (8 * HOUR_NS, 17 * HOUR_NS / 2),
        // Opens on the evening before in UTC.
        s if s.ends_with(".AX") => (-HOUR_NS, 6 * HOUR_NS),
        _ => (29 * HOUR_NS / 2, 13 * HOUR_NS / 2),
    };
    let price = Price::try_new(close).unwrap();
    Bar {
        instrument: id.clone(),
        open_ts_ns: day_ns + open,
        close_ts_ns: day_ns + open + hours - 1,
        open: price,
        high: price,
        low: price,
        close: price,
        volume: dec!(1000),
    }
}

/// Bars of `id` from `first` to `last`, on weekdays unless it is a coin, but not on `closed`.
fn series(id: &InstrumentId, first: &str, last: &str, closed: &[&str]) -> Vec<Bar> {
    let (first, last) = (midnight(first), midnight(last));
    (first..=last)
        .step_by(usize::try_from(DAY_NS).unwrap())
        .filter(|day| {
            let weekday = DateTime::from_timestamp_nanos(*day).weekday();
            id.is_crypto_pair() || !matches!(weekday, Weekday::Sat | Weekday::Sun)
        })
        .filter(|day| !closed.contains(&day_of(*day).as_str()))
        .map(|day| bar(id, day, dec!(100)))
        .collect()
}

fn days(symbol: &str, last: &str) -> Vec<Bar> {
    series(&symbol.parse().unwrap(), FIRST, last, &[])
}

async fn check(feed: &Feed, vault: &TempVault, symbols: &[&str]) -> Prices {
    let ids: Vec<InstrumentId> = symbols.iter().map(|s| s.parse().unwrap()).collect();
    let prices = load(feed, &vault.1, &ids, WARMUP, midnight(FROM), feed.now_ns).await;
    let given: Vec<&InstrumentId> = prices.shares.iter().map(|(id, _)| id).collect();
    assert_eq!(given, ids.iter().collect::<Vec<_>>());
    prices
}

fn loaded(prices: &Prices, n: usize) -> &Loaded {
    match &prices.shares[n].1 {
        Ok(loaded) => loaded,
        Err(reason) => panic!("{}: {reason}", prices.shares[n].0),
    }
}

fn reason(prices: &Prices, n: usize) -> &str {
    match &prices.shares[n].1 {
        Ok(_) => panic!("{} has prices", prices.shares[n].0),
        Err(reason) => reason,
    }
}

fn last_day(bars: &[Bar]) -> String {
    day_of(bars.last().unwrap().open_ts_ns)
}

#[tokio::test]
async fn a_failed_update_is_no_answer_even_with_saved_bars() {
    let vault = TempVault::new("stale");
    let bars = [
        days("TCS.NS", "2026-03-05"),
        days("INFY.NS", "2026-03-05"),
        days("^NSEI", "2026-03-05"),
    ];
    let mut feed = Feed::new("2026-03-04T12:00:00Z", &bars);
    let before = check(&feed, &vault, &["TCS.NS", "INFY.NS"]).await;
    assert_eq!(last_day(&loaded(&before, 0).bars), "2026-03-04");

    feed.now_ns = at("2026-03-05T12:00:00Z");
    feed.down = vec!["TCS.NS"];
    let after = check(&feed, &vault, &["TCS.NS", "INFY.NS"]).await;
    let why = "prices could not be updated: Yahoo Finance could not be reached";
    assert_eq!(reason(&after, 0), why);
    assert_eq!(last_day(&loaded(&after, 1).bars), "2026-03-05");
}

#[tokio::test]
async fn a_share_that_was_never_loaded_says_why() {
    let vault = TempVault::new("never");
    let mut feed = Feed::new("2026-03-05T12:00:00Z", &[]);
    let prices = check(&feed, &vault, &["TCS.NS"]).await;
    assert_eq!(reason(&prices, 0), "no daily prices since 1 Jan 2026");
    feed.down = vec!["INFY.NS"];
    let prices = check(&feed, &vault, &["INFY.NS"]).await;
    let why = "prices could not be loaded: Yahoo Finance could not be reached";
    assert_eq!(reason(&prices, 0), why);
}

#[tokio::test]
async fn an_unknown_symbol_is_a_plain_sentence() {
    let vault = TempVault::new("unknown");
    let mut feed = Feed::new("2026-03-05T12:00:00Z", &[]);
    feed.unknown = vec!["NOSUCHXYZ", "SBI.NS", "NOSUCH.L", "NOSUCH-USD"];
    let symbols = ["NOSUCHXYZ", "SBI.NS", "NOSUCH.L", "NOSUCH-USD"];
    let prices = check(&feed, &vault, &symbols).await;
    let why = "Yahoo Finance does not know this symbol";
    assert_eq!(reason(&prices, 0), why);
    let hint = format!("{why} (did you mean SBIN.NS?)");
    assert_eq!(reason(&prices, 1), hint);
    assert_eq!(reason(&prices, 2), why);
    assert_eq!(reason(&prices, 3), "Coinbase does not know this symbol");
}

#[test]
fn a_failed_download_has_a_short_reason() {
    let id: InstrumentId = "TCS.NS".parse().unwrap();
    let raw = |e: VenueError| {
        let error = anyhow::Error::new(e).context(format!("failed to fetch 1d bars for {id}"));
        plain_error(&id, &error)
    };
    for (error, want) in [
        (
            VenueError::Http("yahoo: HTTP 502 <html>Bad Gateway</html>".into()),
            "Yahoo Finance answered with an error (HTTP 502)",
        ),
        (
            VenueError::Http("yahoo: transport error: body".into()),
            "the request to Yahoo Finance failed",
        ),
        (
            VenueError::Parse("yahoo dividend: {\"date\":1}".into()),
            "the answer of Yahoo Finance could not be read",
        ),
        (
            VenueError::Timeout("yahoo: request timed out".into()),
            "Yahoo Finance did not answer in time",
        ),
        (
            VenueError::RateLimited {
                venue: "yahoo".into(),
                retry_after_ms: None,
            },
            "Yahoo Finance got too many requests; try again later",
        ),
        (
            VenueError::Rejected {
                venue: "yahoo".into(),
                reason: "HTTP 403 (auth rejected)".into(),
            },
            "Yahoo Finance refused the request",
        ),
    ] {
        assert_eq!(raw(error), want);
    }
    // StockWise's own sentences stay.
    let own = anyhow::anyhow!("the price feed names another unit for {id} than before");
    let want = "the price feed names another unit for TCS.NS than before";
    assert_eq!(plain_error(&id, &own), want);
}

#[tokio::test]
async fn a_holiday_is_not_a_missing_price() {
    let vault = TempVault::new("holiday");
    let holi = ["2026-03-03"];
    let series = |s: &str| series(&s.parse().unwrap(), FIRST, "2026-03-03", &holi);
    let bars = [series("TCS.NS"), series("INFY.NS"), series("^NSEI")];
    let feed = Feed::new("2026-03-03T12:00:00Z", &bars);
    let prices = check(&feed, &vault, &["TCS.NS", "INFY.NS"]).await;
    for n in 0..2 {
        assert_eq!(last_day(&loaded(&prices, n).bars), "2026-03-02");
    }
}

#[tokio::test]
async fn a_suspended_share_is_named_with_its_missing_day() {
    let vault = TempVault::new("suspended");
    let bars = [days("INFY.NS", "2026-03-04"), days("TCS.NS", "2026-03-05")];
    let feed = Feed::new("2026-03-05T12:00:00Z", &bars);
    let prices = check(&feed, &vault, &["INFY.NS", "TCS.NS"]).await;
    assert_eq!(reason(&prices, 0), "no price for 5 Mar 2026");
    loaded(&prices, 1);
}

#[tokio::test]
async fn a_last_day_with_impossible_prices_is_no_answer() {
    let vault = TempVault::new("impossible");
    let mut infy = days("INFY.NS", "2026-03-05");
    let last = infy.pop().unwrap();
    let mut feed = Feed::new("2026-03-05T12:00:00Z", &[infy, days("^NSEI", "2026-03-05")]);
    feed.odd.push((
        last.instrument.clone(),
        OddBar {
            open_ts_ns: last.open_ts_ns,
            close_ts_ns: last.close_ts_ns,
            day: "2026-03-05".parse().unwrap(),
            left_out: true,
            close: Some(last.close.as_decimal()),
        },
    ));
    let prices = check(&feed, &vault, &["INFY.NS"]).await;
    assert_eq!(reason(&prices, 0), "no price for 5 Mar 2026");
}

#[tokio::test]
async fn a_suspended_share_on_its_own_is_found_by_the_index() {
    let vault = TempVault::new("alone");
    let bars = [
        days("INFY.NS", "2026-03-03"),
        days("^NSEI", "2026-03-05"),
        days("AAPL", "2026-03-03"),
        days("^GSPC", "2026-03-04"),
    ];
    let mut feed = Feed::new("2026-03-05T12:00:00Z", &bars);
    // The one that counts dividends is only for the comparison.
    feed.down = vec!["^SP500TR"];
    let prices = check(&feed, &vault, &["INFY.NS", "AAPL"]).await;
    assert_eq!(reason(&prices, 0), "no price for 5 Mar 2026");
    assert_eq!(reason(&prices, 1), "no price for 4 Mar 2026");
}

#[tokio::test]
async fn an_indian_holiday_leaves_us_shares_alone() {
    let vault = TempVault::new("markets");
    let bars = [
        days("INFY.NS", "2026-03-02"),
        days("^NSEI", "2026-03-02"),
        days("AAPL", "2026-03-03"),
        days("^GSPC", "2026-03-03"),
    ];
    let feed = Feed::new("2026-03-03T22:00:00Z", &bars);
    let prices = check(&feed, &vault, &["INFY.NS", "AAPL"]).await;
    assert_eq!(last_day(&loaded(&prices, 0).bars), "2026-03-02");
    assert_eq!(last_day(&loaded(&prices, 1).bars), "2026-03-03");
}

#[tokio::test]
async fn a_market_without_an_index_is_judged_on_its_own_too() {
    let vault = TempVault::new("weekend");
    let vod: InstrumentId = "VOD.L".parse().unwrap();
    let pence = QuoteUnit::from_feed("GBp").unwrap();
    let vod = vod.with_unit(pence);
    let bars = [
        series(&vod, FIRST, "2026-03-06", &[]),
        days("BTC-USD", "2026-03-07"),
    ];
    // A Sunday.
    let feed = Feed::new("2026-03-08T12:00:00Z", &bars);
    let prices = check(&feed, &vault, &["VOD.L", "BTC-USD"]).await;
    let share = loaded(&prices, 0);
    assert_eq!(last_day(&share.bars), "2026-03-06");
    assert_eq!(prices.shares[0].0.unit(), None);
    assert_eq!(share.id.unit(), Some(pence));
    assert_eq!(last_day(&loaded(&prices, 1).bars), "2026-03-07");
    assert!(prices.indices.is_empty());
}

#[tokio::test]
async fn a_market_without_an_index_needs_the_last_weekday() {
    let vault = TempVault::new("no-calendar");
    let pence = QuoteUnit::from_feed("GBp").unwrap();
    let london = |symbol: &str, last: &str| {
        let id: InstrumentId = symbol.parse().unwrap();
        series(&id.with_unit(pence), FIRST, last, &[])
    };
    let unchecked = "the last trading day could not be checked: this market has no index here";
    // Thursday, 5 March, before London and after Sydney has closed.
    let bars = [
        london("VOD.L", "2026-03-03"),
        london("TSCO.L", "2026-03-04"),
        days("BTC-USD", "2026-03-03"),
        days("ETH-EUR", "2026-03-04"),
        days("BHP.AX", "2026-03-03"),
        days("CBA.AX", "2026-03-04"),
    ];
    let feed = Feed::new("2026-03-05T12:00:00Z", &bars);
    for (symbol, last) in [
        ("VOD.L", None),
        ("TSCO.L", Some("2026-03-04")),
        ("BTC-USD", None),
        ("ETH-EUR", Some("2026-03-04")),
        ("BHP.AX", None),
        // The bar of the 4th opened on the evening of the 3rd in UTC.
        ("CBA.AX", Some("2026-03-03")),
    ] {
        // One at a time, as another share of the market would name the missing day.
        let prices = check(&feed, &vault, &[symbol]).await;
        match last {
            Some(last) => assert_eq!(last_day(&loaded(&prices, 0).bars), last, "{symbol}"),
            None => assert_eq!(reason(&prices, 0), unchecked, "{symbol}"),
        }
    }
}

#[tokio::test]
async fn an_index_keeps_the_days_of_its_own_market() {
    let vault = TempVault::new("index-days");
    // Tuesday, 3 March, was a holiday in India.
    let bars = [
        days("^NSEI", "2026-03-02"),
        days("^NSEBANK", "2026-03-02"),
        days("^CNXIT", "2026-02-27"),
        days("^GSPC", "2026-03-03"),
    ];
    let feed = Feed::new("2026-03-04T05:00:00Z", &bars);
    for symbol in ["^NSEI", "^NSEBANK", "^GSPC"] {
        loaded(&check(&feed, &vault, &[symbol]).await, 0);
    }
    let prices = check(&feed, &vault, &["^CNXIT"]).await;
    assert_eq!(reason(&prices, 0), "no price for 2 Mar 2026");
}

#[tokio::test]
async fn a_day_is_finished_some_minutes_after_the_close() {
    let bars = [
        days("INFY.NS", "2026-03-05"),
        days("^NSEI", "2026-03-05"),
        days("AAPL", "2026-03-05"),
        days("^GSPC", "2026-03-05"),
        days("^SP500TR", "2026-03-05"),
        days("BTC-USD", "2026-03-05"),
    ];
    // India closes at 10:00 UTC, with an auction until 10:15, and New York at 21:00.
    for (n, (symbol, index, now, last)) in [
        ("INFY.NS", "^NSEI", "2026-03-05T10:05:00Z", "2026-03-04"),
        ("INFY.NS", "^NSEI", "2026-03-05T10:29:00Z", "2026-03-04"),
        ("INFY.NS", "^NSEI", "2026-03-05T10:31:00Z", "2026-03-05"),
        ("AAPL", "^GSPC", "2026-03-05T21:05:00Z", "2026-03-04"),
        ("AAPL", "^GSPC", "2026-03-05T21:25:00Z", "2026-03-05"),
    ]
    .into_iter()
    .enumerate()
    {
        let vault = TempVault::new(&format!("settled-{n}"));
        let feed = Feed::new(now, &bars);
        let prices = check(&feed, &vault, &[symbol]).await;
        assert_eq!(last_day(&loaded(&prices, 0).bars), last, "{symbol} {now}");
        let index = prices.indices[&(index, true)].as_ref().unwrap();
        assert_eq!(last_day(index), last, "{symbol} {now}");
    }
    // Coins have no closing auction.
    let vault = TempVault::new("settled-coin");
    let feed = Feed::new("2026-03-06T00:05:00Z", &bars);
    let prices = check(&feed, &vault, &["BTC-USD"]).await;
    assert_eq!(last_day(&loaded(&prices, 0).bars), "2026-03-05");
}

#[tokio::test]
async fn prices_older_than_five_days_are_refused() {
    let vault = TempVault::new("old");
    let bars = [days("AAPL", "2026-03-05"), days("^GSPC", "2026-03-05")];
    let mut feed = Feed::new("2026-03-10T12:00:00Z", &bars);
    loaded(&check(&feed, &vault, &["AAPL"]).await, 0);
    feed.now_ns = at("2026-03-11T12:00:00Z");
    let prices = check(&feed, &vault, &["AAPL"]).await;
    assert_eq!(reason(&prices, 0), "the newest price is from 5 Mar 2026");
}

#[tokio::test]
async fn an_unofficial_close_is_kept_and_named() {
    let vault = TempVault::new("unofficial");
    let bars = [
        days("INFY.NS", "2026-03-04"),
        days("TCS.NS", "2026-03-05"),
        days("^NSEI", "2026-03-05"),
    ];
    let mut feed = Feed::new("2026-03-05T12:00:00Z", &bars);
    let infy: InstrumentId = "INFY.NS".parse().unwrap();
    let late = bar(&infy, midnight("2026-03-05"), dec!(101.5));
    feed.unofficial = Some(late.clone());
    let prices = check(&feed, &vault, &["INFY.NS", "TCS.NS"]).await;
    let share = loaded(&prices, 0);
    assert_eq!(share.bars.last(), Some(&late));
    assert_eq!(share.unofficial, Some(late));
    assert_eq!(loaded(&prices, 1).unofficial, None);
}

#[tokio::test]
async fn a_session_that_ends_during_the_check_is_left_out() {
    let vault = TempVault::new("closing");
    let bars = [days("INFY.NS", "2026-03-05"), days("^NSEI", "2026-03-05")];
    // The feed already has the 5th, but the check began before that session ended.
    let feed = Feed::new("2026-03-05T12:00:00Z", &bars);
    let began = at("2026-03-05T09:59:00Z");
    let ids = ["INFY.NS".parse().unwrap()];
    let prices = load(&feed, &vault.1, &ids, WARMUP, midnight(FROM), began).await;
    assert_eq!(last_day(&loaded(&prices, 0).bars), "2026-03-04");
    let index = prices.indices[&("^NSEI", true)].as_ref().unwrap();
    assert_eq!(last_day(index), "2026-03-04");
}

#[tokio::test]
async fn the_warm_up_and_the_dividends_come_with_the_bars() {
    let vault = TempVault::new("dividends");
    let bars = [
        days("AAPL", "2026-03-05"),
        days("BTC-USD", "2026-03-05"),
        days("^SP500TR", "2026-03-05"),
    ];
    let mut feed = Feed::new("2026-03-06T00:30:00Z", &bars);
    let paid = |symbol: &str, day: &str| Dividend {
        instrument: symbol.parse().unwrap(),
        ex_ns: midnight(day) + 29 * HOUR_NS / 2,
        amount: dec!(0.26),
    };
    let counted = paid("AAPL", "2026-02-09");
    // The other one was paid before the test.
    feed.dividends = vec![
        paid("AAPL", "2025-11-10"),
        counted.clone(),
        paid("BTC-USD", "2026-02-09"),
    ];
    let prices = check(&feed, &vault, &["AAPL", "BTC-USD"]).await;
    let share = loaded(&prices, 0);
    let lead = warmup_lead_ns(lead_bars(WARMUP), SegmentKind::Bars1d);
    let first = share.bars[0].open_ts_ns - (midnight(FROM) - lead);
    assert!((0..5 * DAY_NS).contains(&first), "{first}");
    assert!(share.dividends.is_total_return());
    assert_eq!(share.dividends.dividends, [counted]);
    let coin = loaded(&prices, 1);
    assert!(!coin.dividends.counted && coin.dividends.dividends.is_empty());
}

#[tokio::test]
async fn an_index_covers_the_longest_history_and_fits_the_dividends() {
    let vault = TempVault::new("index");
    let young: InstrumentId = "ARM".parse().unwrap();
    let bars = [
        series(&young, "2026-02-02", "2026-03-05", &[]),
        days("AAPL", "2026-03-05"),
        days("^SP500TR", "2026-03-05"),
        days("^GSPC", "2026-03-05"),
        days("INFY.NS", "2026-03-05"),
        days("MSFT", "2026-03-05"),
    ];
    let mut feed = Feed::new("2026-03-05T22:00:00Z", &bars);
    feed.down = vec!["^NSEI"];
    feed.no_dividends = vec!["MSFT"];
    let prices = check(&feed, &vault, &["ARM", "AAPL", "INFY.NS", "MSFT"]).await;
    let keys: Vec<_> = prices.indices.keys().copied().collect();
    assert_eq!(keys, [("^GSPC", false), ("^GSPC", true), ("^NSEI", true)]);
    let index = prices.indices[&("^GSPC", true)].as_ref().unwrap();
    // The one that counts dividends, as those of both shares are known.
    assert_eq!(index[0].instrument.symbol(), "^SP500TR");
    assert_eq!(day_of(index[0].open_ts_ns), "2026-01-01");
    assert_eq!(last_day(index), "2026-03-05");
    let without = prices.indices[&("^GSPC", false)].as_ref().unwrap();
    assert_eq!(without[0].instrument.symbol(), "^GSPC");
    // Without an index there is still an answer.
    let missing = prices.indices[&("^NSEI", true)].as_ref().unwrap_err();
    let why = "the Nifty 50 without dividends could not be loaded";
    assert_eq!(missing, why);
    loaded(&prices, 2);
}

#[tokio::test]
async fn a_failing_index_lets_no_old_price_through() {
    let vault = TempVault::new("unchecked");
    let bars = [
        days("INFY.NS", "2026-03-03"),
        days("TCS.NS", "2026-03-05"),
        days("^NSEI", "2026-03-05"),
    ];
    let mut feed = Feed::new("2026-03-03T12:00:00Z", &bars);
    // Saves bars of the index up to the 3rd.
    loaded(&check(&feed, &vault, &["INFY.NS"]).await, 0);

    feed.now_ns = at("2026-03-05T12:00:00Z");
    feed.down = vec!["^NSEI"];
    let prices = check(&feed, &vault, &["INFY.NS"]).await;
    let why = reason(&prices, 0);
    let want =
        "the last trading day could not be checked: Yahoo Finance could not be reached (^NSEI)";
    assert_eq!(why, want);
    let prices = check(&feed, &vault, &["TCS.NS"]).await;
    assert_eq!(last_day(&loaded(&prices, 0).bars), "2026-03-05");
    // The other share of the market still names the day.
    let prices = check(&feed, &vault, &["INFY.NS", "TCS.NS"]).await;
    assert_eq!(reason(&prices, 0), "no price for 5 Mar 2026");
}

#[tokio::test]
async fn an_index_without_any_prices_checks_nothing() {
    let vault = TempVault::new("no-index");
    let feed = Feed::new("2026-03-05T12:00:00Z", &[days("INFY.NS", "2026-03-03")]);
    let prices = check(&feed, &vault, &["INFY.NS"]).await;
    let why = "the last trading day could not be checked: ^NSEI has no recent prices";
    assert_eq!(reason(&prices, 0), why);
}

#[tokio::test]
async fn a_price_of_friday_is_current_until_monday_ends() {
    let vault = TempVault::new("monday");
    let bars = [days("INFY.NS", "2026-03-06"), days("TCS.NS", "2026-03-05")];
    // Before the open on Monday in India, where it is already the 9th.
    let mut feed = Feed::new("2026-03-08T19:00:00Z", &bars);
    feed.down = vec!["^NSEI"];
    let prices = check(&feed, &vault, &["INFY.NS"]).await;
    assert_eq!(last_day(&loaded(&prices, 0).bars), "2026-03-06");
    let prices = check(&feed, &vault, &["TCS.NS"]).await;
    assert!(reason(&prices, 0).starts_with("the last trading day could not be checked: "));
}

#[test]
fn a_list_shows_its_count_instead_of_each_download() {
    let id: InstrumentId = "TCS.NS".parse().unwrap();
    assert_eq!(progress(3, 50, &id), "3 of 50: TCS.NS");
    let downloading = Note::Downloading {
        id: &id,
        resolution: "1d",
        from_ns: 0,
    };
    let rewritten = Note::Rewritten { id: &id };
    let (list, single) = (ForSignal::new(true), ForSignal::new(false));
    assert!(list.hides(&downloading) && list.hides(&Note::Finished));
    assert!(!list.hides(&rewritten));
    assert!(!single.hides(&downloading) && !single.hides(&Note::Finished));
}

/// A cross of short averages, which trades often.
const RULE: &str = "name = 'quick'\nkind = 'sma_cross'\nsize = '10%'\nfast = 2\nslow = 3";
/// After the close in India on 5 March 2026, a Thursday.
const NOW: &str = "2026-03-05T12:00:00Z";

fn rule(text: &str) -> TomlStrategySpec {
    toml::from_str(text).unwrap()
}

/// Bars of `symbol` up to `last` at 100, but the days before the end close at `closes`.
fn ending(symbol: &str, last: &str, closes: &[i64]) -> Vec<Bar> {
    let mut bars = days(symbol, last);
    let start = bars.len() - closes.len();
    for (bar, close) in bars[start..].iter_mut().zip(closes) {
        let price = Price::try_new(Decimal::from(*close)).unwrap();
        (bar.open, bar.high, bar.low, bar.close) = (price, price, price, price);
    }
    for bar in &mut bars {
        bar.volume = dec!(10_000_000);
    }
    bars
}

async fn rows(feed: &Feed, vault: &TempVault, rule_text: &str, symbols: &[&str]) -> Vec<Row> {
    rows_paying(PriceList::Usual, feed, vault, rule_text, symbols).await
}

async fn rows_paying(
    charges: PriceList,
    feed: &Feed,
    vault: &TempVault,
    rule_text: &str,
    symbols: &[&str],
) -> Vec<Row> {
    let ids: Vec<InstrumentId> = symbols.iter().map(|s| s.parse().unwrap()).collect();
    let spec = rule(rule_text);
    let clock = || feed.now_ns;
    let extra = stockwise_bus::holidays::ExtraDays::default();
    check_rule(
        feed,
        &vault.1,
        (&spec, charges),
        &extra,
        &ids,
        midnight(FROM),
        feed.now_ns,
        &clock,
    )
    .await
}

/// What `stockwise <line>` asks for, with the settings `cfg`.
fn asked(cfg: &WorkspaceConfig, line: &[&str]) -> anyhow::Result<Request> {
    let cli = Cli::try_parse_from([&["stockwise", "signal", "check"], line].concat())?;
    let Some(Command::Signal {
        action: SignalCommand::Check(args),
    }) = &cli.command
    else {
        panic!("{line:?}");
    };
    request(cfg, args, at(NOW))
}

/// A limit under `[risk]` is no more used for a signal than one in the file, and the answer names it the same way.
#[test]
fn a_limit_on_losses_of_the_settings_reaches_the_answer() {
    let cfg = WorkspaceConfig {
        max_drawdown_pct: Some(dec!(15)),
        ..WorkspaceConfig::default()
    };
    let spec = asked(&cfg, &["sma-cross", "--symbols", "AAPL"])
        .unwrap()
        .spec;
    let plain = asked(
        &WorkspaceConfig::default(),
        &["sma-cross", "--symbols", "AAPL"],
    )
    .unwrap()
    .spec;
    assert_eq!(spec.max_drawdown_pct.as_deref(), Some("15"));
    // The saved record of the rule stays the same one.
    assert_eq!(spec.signal_settings(), plain.signal_settings());
}

fn refusal(cfg: &WorkspaceConfig, line: &[&str]) -> String {
    let error = asked(cfg, line).err().unwrap();
    assert!(error.is::<CliError>(), "{error:?}");
    error.to_string()
}

fn names(rows: &[Row]) -> Vec<&str> {
    rows.iter().map(|row| row.id.symbol()).collect()
}

/// The price goes up for good on the last day but `ago`.
fn rising(ago: usize) -> Vec<i64> {
    (0..=ago).map(|n| 110 + n as i64).collect()
}

#[tokio::test]
async fn one_share_prints_the_card() {
    let vault = TempVault::new("card");
    // 95,000 at the 110 of the signal are 863 shares. They cost 120, so the cash pays for 831, which
    // are sold at 90: -24.9% before costs. The index doubles, which a purchase without costs shows exactly.
    let bars = [
        ending("INFY.NS", "2026-03-05", &[110, 120, 120, 90, 90]),
        ending("^NSEI", "2026-03-05", &[200]),
    ];
    let feed = Feed::new(NOW, &bars);
    let rows = rows(&feed, &vault, RULE, &["INFY.NS"]).await;
    let text = output::human(&rows, &rule(RULE), midnight(FROM));
    assert_eq!(
        text,
        "\
INFY.NS   OUT   your rule sold on 5 Mar 2026
  Rule       : quick fast=2 slow=3, on daily prices up to 5 Mar 2026
  Record     : 1 Jan 2026 to 5 Mar 2026, whole account in this share, after costs
               Your rule      -25.3%
               Holding it     -10.2%
               Nifty 50       100.0% without dividends
               Your [risk] limits and the size in the file are not used here.
  Trades     : 1 closed, 0 at a profit. Too few to judge (needs 20)
  Timing     : no proof that it beats holding the same average amount
               (score 0, needs 95)
  Output of a rule you chose. Not advice.
"
    );
}

#[tokio::test]
async fn a_list_starts_with_the_summary_and_is_never_sorted_by_record() {
    let vault = TempVault::new("list");
    let bars = [
        ending("WIPRO.NS", "2026-03-05", &[110, 120, 120, 90, 90]),
        ending("TCS.NS", "2026-03-05", &rising(1)),
        ending("LT.NS", "2026-03-05", &rising(0)),
        ending("SBIN.NS", "2026-03-04", &[]),
        ending("INFY.NS", "2026-03-05", &[110, 111, 190, 200, 150, 150]),
        ending("^NSEI", "2026-03-05", &[]),
    ];
    let feed = Feed::new(NOW, &bars);
    let given = ["SBIN.NS", "WIPRO.NS", "TCS.NS", "LT.NS", "INFY.NS"];
    let rows = rows(&feed, &vault, RULE, &given).await;
    let sorted = ["LT.NS", "TCS.NS", "WIPRO.NS", "INFY.NS", "SBIN.NS"];
    assert_eq!(names(&rows), sorted);
    let text = output::human(&rows, &rule(RULE), midnight(FROM));
    assert!(
        text.starts_with("Your rule beat holding on 0 of 4 shares. Middle result: "),
        "{text}"
    );
    let shown: Vec<Vec<&str>> = text
        .lines()
        .skip_while(|line| !line.contains("SHARE"))
        .take(6)
        .map(|line| line.split_whitespace().take(3).collect())
        .collect();
    let want = [
        ["SHARE", "SIGNAL", "SINCE"],
        ["LT.NS", "ENTER", "5"],
        ["TCS.NS", "HOLD", "5"],
        ["WIPRO.NS", "OUT", "5"],
        ["INFY.NS", "OUT", "5"],
        ["SBIN.NS", "NO", "ANSWER"],
    ];
    assert_eq!(shown, want, "{text}");
    // The best record of all is shown last of those with an answer.
    let record = |n: usize| rows[n].tested().unwrap().result.total_return_pct;
    assert!((0..3).all(|n| record(n) < record(3)), "{text}");
    assert!(text.contains("no price for 5 Mar 2026"), "{text}");
    let ending = "
  These shares are on your list today. Shares that failed and left the market are missing,
  so the records look better than they were.
  Your [risk] limits and the size in the file are not used here.
  Output of a rule you chose. Not advice.
";
    assert!(text.ends_with(ending), "{text}");
}

/// A signal to buy says how far the price has run, and no other answer does.
#[tokio::test]
async fn a_signal_to_buy_says_how_far_the_price_has_run() {
    let vault = TempVault::new("extension");
    let bars = [
        ending("INFY.NS", "2026-03-05", &[110, 120, 120, 90, 90]),
        ending("^NSEI", "2026-03-05", &[]),
    ];
    let feed = Feed::new(NOW, &bars);
    let base = rows(&feed, &vault, RULE, &["INFY.NS"]).await.remove(0);
    let known = base.signal.as_ref().unwrap().extension;
    assert!(known.is_some() && known == stockwise_engine::extension(&bars[0]));
    let row = |answer: Answer, extension: Option<f64>| {
        let mut signal = base.signal.clone().unwrap();
        (signal.answer, signal.extension) = (answer, extension);
        Row {
            id: base.id.clone(),
            signal: Ok(signal),
            unofficial: false,
            instead: None,
            ref_instead: Vec::new(),
            ref_unofficial: false,
            opened_since: None,
            holiday: None,
            saved: None,
        }
    };
    let human = |rows: &[Row]| output::human(rows, &rule(RULE), midnight(FROM));
    let card = human(&[row(Answer::Enter, Some(5.26))]);
    assert!(
        card.contains("  Extension  : 5.3 ATR above 50-day\n"),
        "{card}"
    );
    let list = human(&[row(Answer::Enter, Some(5.26)), row(Answer::Hold, Some(7.0))]);
    assert_eq!(list.matches("ATR above").count(), 1, "{list}");
    assert!(
        list.contains("INFY.NS: extension: 5.3 ATR above 50-day"),
        "{list}"
    );
    for quiet in [row(Answer::Hold, Some(5.26)), row(Answer::Enter, None)] {
        assert!(!human(&[quiet]).contains("50-day"));
    }
    let json = output::json(&[row(Answer::Hold, Some(5.26))], &rule(RULE), 0);
    assert_eq!(json["shares"][0]["extension_atr"], serde_json::json!(5.26));
}

#[tokio::test]
async fn the_summary_counts_only_shares_with_the_whole_period() {
    let vault = TempVault::new("summary");
    let bars = [
        ending("INFY.NS", "2026-03-05", &[110, 120, 120, 90, 90]),
        ending("^NSEI", "2026-03-05", &[]),
    ];
    let feed = Feed::new(NOW, &bars);
    let base = rows(&feed, &vault, RULE, &["INFY.NS"]).await.remove(0);
    let row = |ahead: Option<f64>, full_period: bool| {
        let mut signal = base.signal.clone().unwrap();
        signal.full_period = full_period;
        signal.assessment.buy_and_hold.total_return_pct = 10.0;
        signal.result.total_return_pct = 10.0 + ahead.unwrap_or(5.0);
        if ahead.is_none() {
            signal.result.fills.clear();
        }
        Row {
            id: base.id.clone(),
            signal: Ok(signal),
            unofficial: false,
            instead: None,
            ref_instead: Vec::new(),
            ref_unofficial: false,
            opened_since: None,
            holiday: None,
            saved: None,
        }
    };
    let failed = || Row {
        signal: Err("no price".into()),
        ..row(None, true)
    };
    let first = |rows: &[Row]| {
        let text = output::human(rows, &rule(RULE), midnight(FROM));
        let summary = text.split("\nRule: ").next().unwrap();
        summary.replace('\n', " ")
    };
    // A rule that never traded beat nothing, also when holding lost, and is not in the middle.
    let some = [
        row(Some(3.0), true),
        row(Some(-5.2), true),
        row(Some(-30.0), true),
        row(None, true),
        failed(),
        row(Some(50.0), false),
    ];
    assert_eq!(
        first(&some),
        "Your rule beat holding on 1 of 4 shares. Middle result: 5 points behind holding. \
         1 share has a shorter history and is not counted."
    );
    let even = [row(Some(1.0), true), row(Some(1.2), true)];
    assert_eq!(
        first(&even),
        "Your rule beat holding on 2 of 2 shares. Middle result: 1 point ahead of holding."
    );
    let idle = [row(None, true), failed()];
    assert_eq!(first(&idle), "Your rule beat holding on 0 of 1 share.");
    let level = [row(Some(0.3), true), row(Some(0.1), true)];
    assert!(first(&level).ends_with("Middle result: level with holding."));
    let young = [row(Some(1.0), false), row(Some(2.0), false)];
    assert_eq!(
        first(&young),
        "No share has prices for the whole period. \
         2 shares have a shorter history and are not counted."
    );
    // What could hardly be bought is left out as well, and counted for one reason only.
    let thin = |ahead: f64, full_period: bool| {
        let mut row = row(Some(ahead), full_period);
        let result = &mut row.signal.as_mut().unwrap().result;
        let id = result.fills[0].instrument.clone();
        result.volume.cut = vec![cut_order(&id, Side::Buy, dec!(5000), dec!(831))];
        row
    };
    let some = [
        row(Some(3.0), true),
        thin(90.0, true),
        thin(80.0, true),
        thin(70.0, false),
    ];
    assert_eq!(
        first(&some),
        "Your rule beat holding on 1 of 1 share. Middle result: 3 points ahead of holding. \
         1 share has a shorter history and is not counted. 2 shares trade too little for this \
         test and are not counted."
    );
    let json = output::json(&some, &rule(RULE), 0);
    let counted = |n: usize| json["shares"][n]["counted_share"].as_bool().unwrap();
    assert_eq!([0, 1, 2, 3].map(counted), [true, false, false, false]);
    assert_eq!(json["counted"], 1);
    assert_eq!(
        first(&[thin(90.0, true), failed()]),
        "No share can be compared with holding. \
         1 share trades too little for this test and is not counted."
    );
    // Only the rows, without a word on records.
    let none = output::human(&[failed(), failed()], &rule(RULE), midnight(FROM));
    assert_eq!(
        none,
        "  SHARE    SIGNAL     REASON\n  INFY.NS  NO ANSWER  no price\n  INFY.NS  NO ANSWER  no price\n"
    );
}

#[test]
fn a_share_under_two_names_is_one_row() {
    let cfg = WorkspaceConfig::default();
    let line = ["sma-cross", "--symbols", "INFY.NS,NSE:INFY,TCS.NS"];
    let ids = asked(&cfg, &line).unwrap().ids;
    let names: Vec<String> = ids.iter().map(ToString::to_string).collect();
    assert_eq!(names, ["AUTO:INFY.NS", "AUTO:TCS.NS"]);
}

#[test]
fn shares_come_from_a_group_or_a_file() {
    let groups = "[[groups]]\nname = 'india'\nwatch = ['INFY.NS', 'TCS.NS']\n\
                  [[groups]]\nname = 'empty'\nwatch = []";
    let cfg = WorkspaceConfig::load_from_str(groups).unwrap();
    let symbols = |line: &[&str]| -> Vec<String> {
        let ids = asked(&cfg, line).unwrap().ids;
        ids.iter().map(|id| id.symbol().to_string()).collect()
    };
    let by_group = symbols(&["sma-cross", "--group", "india"]);
    assert_eq!(by_group, ["INFY.NS", "TCS.NS"]);
    let why = refusal(&cfg, &["sma-cross", "--group", "us"]);
    assert_eq!(
        why,
        "there is no group `us` in your settings; there are: india, empty"
    );
    let why = refusal(&cfg, &["sma-cross", "--group", "empty"]);
    assert_eq!(why, "there are no shares to check");

    let vault = TempVault::new("file");
    let path = vault.0.join("list.txt");
    std::fs::write(&path, "# My list\nAAPL\n\n  INFY.NS \r\n# TCS.NS\n").unwrap();
    let path = path.to_str().unwrap();
    assert_eq!(symbols(&["sma-cross", "--file", path]), ["AAPL", "INFY.NS"]);
    let list = |text: &str| {
        std::fs::write(path, text).unwrap();
        let asked = asked(&cfg, &["sma-cross", "--file", path]);
        asked.map(|request| request.ids.len()).map_err(|e| {
            let json: Value = serde_json::from_str(&json_error(&e)).unwrap();
            assert_eq!(json["error"]["code"], "invalid_input");
            format!("{e:#}").replace(path, "list.txt")
        })
    };
    assert_eq!(list("\u{feff}AAPL\nMSFT\n"), Ok(2));
    assert_eq!(list("\u{feff}# My list\nAAPL\n"), Ok(1));
    assert_eq!(list("AAPL, MSFT # both\n"), Ok(2));
    for line in ["AAPL MSFT", "AAPL\tMSFT"] {
        let why = list(&format!("# My list\n\n{line}\n")).unwrap_err();
        assert!(why.contains("line 3: `AAPL"), "{why}");
        assert!(why.ends_with("separate symbols with commas"), "{why}");
    }
    let why = list("AAPL\nNOPE:X:Y\n").unwrap_err();
    assert!(
        why.starts_with("`list.txt` has a mistake: line 2: invalid symbol `NOPE:X:Y`"),
        "{why}"
    );
    for text in ["", "\u{feff}", "# AAPL\n\n"] {
        assert_eq!(
            list(text).unwrap_err(),
            "there are no symbols in `list.txt`"
        );
    }
    let missing = asked(&cfg, &["sma-cross", "--file", "no-such-list"]);
    let missing = format!("{:#}", missing.err().unwrap());
    assert!(
        missing.starts_with("cannot read `no-such-list`: "),
        "{missing}"
    );
}

#[test]
fn a_check_takes_up_to_100_shares() {
    let cfg = WorkspaceConfig::default();
    let list = |n: usize| -> String {
        let names: Vec<String> = (0..n).map(|n| format!("S{n}.NS")).collect();
        names.join(",")
    };
    let hundred = list(100);
    let ids = asked(&cfg, &["sma-cross", "--symbols", &hundred])
        .unwrap()
        .ids;
    assert_eq!(ids.len(), 100);
    let why = refusal(&cfg, &["sma-cross", "--symbols", &list(101)]);
    assert_eq!(why, "at most 100 shares in one check; got 101");
}

#[test]
fn the_test_period_is_five_years_or_from_the_day_given() {
    let cfg = WorkspaceConfig::default();
    let from = |line: &[&str]| asked(&cfg, line).unwrap().from_ns;
    let five_years = from(&["sma-cross", "--symbols", "AAPL"]);
    // From midnight, so that a check in the morning and one in the evening test the same days.
    assert_eq!(five_years, midnight("2021-03-05"));
    let line = ["sma-cross", "--symbols", "AAPL", "--from", "2024-01-02"];
    assert_eq!(from(&line), midnight("2024-01-02"));
    let late = ["sma-cross", "--symbols", "AAPL", "--from", "2026-03-06"];
    assert_eq!(refusal(&cfg, &late), "`--from` is in the future");
}

#[test]
fn a_bad_rule_file_is_one_error_before_any_download() {
    let cfg = WorkspaceConfig::default();
    let vault = TempVault::new("bad-rule");
    let path = vault.0.join("bad.toml");
    std::fs::write(
        &path,
        "name = 'bad'\nkind = 'sma_cross'\nfast = 30\nslow = 10",
    )
    .unwrap();
    let bad = asked(&cfg, &[path.to_str().unwrap(), "--symbols", "AAPL"]);
    let why = format!("{:#}", bad.err().unwrap());
    assert!(why.starts_with("failed to load strategy `"), "{why}");
    assert!(why.contains("requires 0 < fast < slow"), "{why}");
}

#[tokio::test]
async fn a_signal_whose_open_is_gone_says_so() {
    let vault = TempVault::new("gone");
    let gone =
        "\n  Note       : the market has opened since, so the price the rule would get is gone\n";
    let bars = [
        ending("INFY.NS", "2026-03-05", &rising(0)),
        ending("TCS.NS", "2026-03-05", &rising(0)),
        ending("LT.NS", "2026-03-05", &[]),
        ending("^NSEI", "2026-03-05", &[]),
    ];
    // Before the open on Friday, then at 11:00 in India.
    let mut feed = Feed::new("2026-03-06T03:44:00Z", &bars);
    let early = rows(&feed, &vault, RULE, &["INFY.NS"]).await;
    assert_eq!(early[0].opened_since, Some(false));
    let text = output::human(&early, &rule(RULE), midnight(FROM));
    let headline = "INFY.NS   ENTER   your rule gave a buy signal on 5 Mar 2026\n";
    assert!(text.starts_with(headline) && !text.contains(gone), "{text}");

    feed.now_ns = at("2026-03-06T05:30:00Z");
    let late = rows(&feed, &vault, RULE, &["INFY.NS"]).await;
    let text = output::human(&late, &rule(RULE), midnight(FROM));
    assert!(text.starts_with(headline) && text.contains(gone), "{text}");

    // No order waits for LT.
    let list = rows(&feed, &vault, RULE, &["INFY.NS", "LT.NS", "TCS.NS"]).await;
    assert!(list.iter().all(|row| row.opened_since == Some(true)));
    let text = output::human(&list, &rule(RULE), midnight(FROM));
    let line = "\n  INFY.NS, TCS.NS: the market has opened since, so the price the rule would get is gone\n";
    assert!(text.contains(line), "{text}");
}

#[test]
fn the_next_open_skips_weekends_and_past_holidays() {
    let opened = |symbol: &str, last: &str, now: &str| {
        let id: InstrumentId = symbol.parse().unwrap();
        opened_since(&id, &bar(&id, midnight(last), dec!(100)), at(now))
    };
    // Friday to Monday, and the clocks of New York change on Sunday, 8 March.
    assert_eq!(
        Some(false),
        opened("AAPL", "2026-03-06", "2026-03-08T20:00:00Z")
    );
    assert_eq!(
        Some(false),
        opened("AAPL", "2026-03-06", "2026-03-09T13:29:00Z")
    );
    assert_eq!(
        Some(true),
        opened("AAPL", "2026-03-06", "2026-03-09T13:30:00Z")
    );
    // Friday, 25 December is a holiday: the next open is on Monday.
    assert_eq!(
        Some(false),
        opened("AAPL", "2026-12-24", "2026-12-26T12:00:00Z")
    );
    assert_eq!(
        Some(true),
        opened("AAPL", "2026-12-24", "2026-12-28T15:00:00Z")
    );
    // Nothing tells a holiday from a missing price in London.
    assert_eq!(
        Some(true),
        opened("VOD.L", "2026-12-24", "2026-12-26T12:00:00Z")
    );
    // Coins trade every day.
    assert_eq!(
        Some(true),
        opened("BTC-USD", "2026-03-06", "2026-03-07T00:00:00Z")
    );
    // Its hours are not known.
    assert_eq!(
        None,
        opened("TEVA.TA", "2026-03-05", "2026-03-09T12:00:00Z")
    );
}

#[tokio::test]
async fn a_never_traded_rule_says_no_trades() {
    let vault = TempVault::new("idle");
    let bars = [
        ending("INFY.NS", "2026-03-05", &[]),
        ending("TCS.NS", "2026-03-05", &[]),
        ending("^NSEI", "2026-03-05", &[]),
    ];
    let feed = Feed::new(NOW, &bars);
    let both = rows(&feed, &vault, RULE, &["INFY.NS", "TCS.NS"]).await;
    let text = output::human(&both[..1], &rule(RULE), midnight(FROM));
    let headline = "INFY.NS   OUT   your rule has not bought in this period\n";
    assert!(text.starts_with(headline), "{text}");
    let trades =
        "  Trades     : no trades in this period: the strategy's rules gave no buy signal\n";
    assert!(text.contains(trades), "{text}");
    assert!(!text.contains("Timing"), "{text}");
    let text = output::human(&both, &rule(RULE), midnight(FROM));
    assert!(
        text.starts_with("Your rule beat holding on 0 of 2 shares.\n"),
        "{text}"
    );
    assert_eq!(text.matches("  no trades\n").count(), 2, "{text}");
}

#[tokio::test]
async fn a_signal_pays_the_charges_of_the_chosen_broker() {
    let falls = [110, 120, 120, 90, 90, 90];
    for (symbol, index, now) in [
        ("INFY.NS", "^NSEI", NOW),
        ("AAPL", "^GSPC", "2026-03-05T22:00:00Z"),
    ] {
        let vault = TempVault::new(&format!("charges-{symbol}"));
        let bars = [
            ending(symbol, "2026-03-05", &falls),
            ending(index, "2026-03-05", &[]),
        ];
        let feed = Feed::new(now, &bars);
        let mut all = Vec::new();
        for list in [PriceList::Usual, PriceList::Zerodha] {
            let rows = rows_paying(list, &feed, &vault, RULE, &[symbol]).await;
            let signal = rows[0].signal.as_ref().unwrap();
            assert!(signal.result.trades > 0, "{symbol}");
            let costs = list.for_instrument(&signal.instrument);
            for fill in &signal.result.fills {
                let (price, qty, one) = (fill.fill_price, fill.fill_qty, Decimal::ONE);
                let fee = costs.compute_fees(fill.side, price, qty, one, fill.fee.currency);
                assert_eq!(fill.fee, fee, "{symbol}");
            }
            all.push(signal.result.total_fees);
        }
        // Zerodha's list is for India only.
        assert_eq!(all[0] == all[1], symbol == "AAPL", "{symbol}: {all:?}");
    }
}

/// The session of 1 January opens in Sydney at 23:00 UTC on 31 December.
#[tokio::test]
async fn a_test_in_sydney_begins_on_the_first_day_asked_for() {
    let vault = TempVault::new("sydney-start");
    let bars = [
        ending("BHP.AX", "2026-03-04", &rising(3)),
        ending("^AXJO", "2026-03-04", &[]),
        ending("INFY.NS", "2026-03-04", &rising(3)),
        ending("^NSEI", "2026-03-04", &[]),
    ];
    let feed = Feed::new(NOW, &bars);
    for row in rows(&feed, &vault, RULE, &["BHP.AX", "INFY.NS"]).await {
        let first_ns = row.signal.unwrap().first_ns;
        let day = stockwise_bus::hours::session_date(&row.id, first_ns);
        assert_eq!(day.to_string(), FROM, "{}", row.id);
    }
}

#[tokio::test]
async fn an_armed_kill_switch_changes_nothing() {
    let vault = TempVault::new("switch");
    let bars = [
        ending("INFY.NS", "2026-03-05", &rising(0)),
        ending("TCS.NS", "2026-03-05", &rising(3)),
        ending("^NSEI", "2026-03-05", &[]),
    ];
    let feed = Feed::new(NOW, &bars);
    let mut shown = Vec::new();
    for risk in [
        "",
        "[risk]\nkill_switch_armed = true\nmax_order_notional = '1'\n\
         max_position_weight_pct = '1'\nmax_daily_loss = '1'",
    ] {
        let group = "[[groups]]\nname = 'india'\nwatch = ['INFY.NS', 'TCS.NS']\n";
        let cfg = WorkspaceConfig::load_from_str(&format!("{group}{risk}")).unwrap();
        assert_eq!(cfg.risk.kill_switch_armed, !risk.is_empty());
        let asked = asked(&cfg, &["sma-cross", "--group", "india"]).unwrap();
        let (spec, ids) = ((&asked.spec, cfg.charges), &asked.ids);
        let (from_ns, clock) = (midnight(FROM), || feed.now_ns);
        let extra = stockwise_bus::holidays::ExtraDays::default();
        let rows = check_rule(
            &feed,
            &vault.1,
            spec,
            &extra,
            ids,
            from_ns,
            feed.now_ns,
            &clock,
        )
        .await;
        shown.push(output::human(&rows, spec.0, midnight(FROM)));
    }
    assert!(shown[0].contains("ENTER") && shown[0].contains("HOLD"));
    assert_eq!(shown[0], shown[1]);
}

#[tokio::test]
async fn a_rule_that_waits_after_its_sale_says_for_how_long() {
    let vault = TempVault::new("waits");
    let bars = [
        ending("INFY.NS", "2026-03-05", &[]),
        ending("^NSEI", "2026-03-05", &[]),
    ];
    let feed = Feed::new(NOW, &bars);
    // Buys and sells in the first days, and then waits for longer than the period.
    let text = "name = 'w'\nkind = 'rules'\nsize = '10%'\nentry = ['close > 0']\nexit = ['close < 0']\n\
                exit_after_bars = 1\nwait_after_exit = 300\nmax_positions = 5";
    let rows = rows(&feed, &vault, text, &["INFY.NS"]).await;
    let json = output::json(&rows, &rule(text), midnight(FROM));
    let share = &json["shares"][0];
    let days = share["waits_days"].as_u64().unwrap();
    assert_eq!(share["signal"], "out", "{share:#}");
    assert!((200..300).contains(&days), "{share:#}");
    let card = output::human(&rows, &rule(text), midnight(FROM));
    let words = card.split_whitespace().collect::<Vec<_>>().join(" ");
    let waits = format!("waits until {days} more days have ended before it buys again");
    assert!(words.contains(&waits), "{card}");
    assert!(words.contains("each share is looked at alone"), "{card}");
    let left_out = "wait_after_exit = 300 left out a buy after 1 sale";
    assert!(words.contains(left_out), "{card}");
}

#[tokio::test]
async fn json_has_the_documented_keys() {
    let vault = TempVault::new("json");
    let bars = [
        ending("INFY.NS", "2026-03-05", &rising(3)),
        ending("SBIN.NS", "2026-03-04", &[]),
        ending("^NSEI", "2026-03-05", &[]),
    ];
    let feed = Feed::new(NOW, &bars);
    let rows = rows(&feed, &vault, RULE, &["SBIN.NS", "INFY.NS"]).await;
    let json = output::json(&rows, &rule(RULE), midnight(FROM));
    let keys =
        |value: &Value| -> Vec<String> { value.as_object().unwrap().keys().cloned().collect() };
    assert_eq!(
        keys(&json),
        [
            "strategy",
            "settings",
            "period_from",
            "shares",
            "beat_holding",
            "counted",
            "median_points"
        ]
    );
    assert_eq!(json["strategy"], "quick");
    assert_eq!(json["settings"], "sma_cross fast=2 slow=3");
    assert_eq!(json["period_from"], "2026-01-01");
    assert_eq!(
        (&json["counted"], &json["beat_holding"]),
        (&1.into(), &0.into())
    );
    let share_keys = [
        "symbol",
        "signal",
        "reason",
        "since",
        "day",
        "close",
        "currency",
        "official_close",
        "opened_since",
        "full_period",
        "counted_share",
        "return_pct",
        "holding_pct",
        "index_pct",
        "index",
        "trades",
        "winning_trades",
        "enough_trades",
        "timing_confidence",
        "warnings",
        "saved",
        "saved_signal",
        "not_saved",
        "source",
        "source_note",
        "waits_days",
        "no_buy_because",
        "would_buy_otherwise",
        "blocked_reason",
        "earnings_badge",
        "extension_atr",
    ];
    let (held, failed) = (&json["shares"][0], &json["shares"][1]);
    assert_eq!(keys(held), share_keys);
    assert_eq!(keys(failed), share_keys);
    for (key, want) in [
        ("symbol", "AUTO:INFY.NS"),
        ("signal", "hold"),
        ("since", "2026-03-03"),
        ("day", "2026-03-05"),
        ("close", "113"),
        ("currency", "INR"),
        ("index", "AUTO:^NSEI"),
        ("source", "yahoo"),
    ] {
        assert_eq!(held[key], want, "{key}");
    }
    assert_eq!(held["reason"], Value::Null);
    assert_eq!(held["official_close"], true);
    assert_eq!(held["enough_trades"], false);
    assert_eq!(failed["signal"], "no_answer");
    assert_eq!(failed["reason"], "no price for 5 Mar 2026");
    assert_eq!(held["counted_share"], true);
    // Without an answer a share is not counted, and nothing else is known about it.
    assert_eq!(failed["counted_share"], false);
    let known = failed.as_object().unwrap().iter();
    let known = known.filter(|(_, value)| !value.is_null());
    let known: Vec<&str> = known.map(|(key, _)| key.as_str()).collect();
    let want = ["symbol", "signal", "reason", "counted_share", "warnings"];
    assert_eq!(known, want);
    assert_eq!(held["warnings"], json!([]));
    assert_eq!(failed["warnings"], json!([]));

    let csv = output::csv(&rows);
    let lines: Vec<&str> = csv.lines().collect();
    assert_eq!(lines[0], share_keys.join(","));
    assert!(
        lines[1]
            .starts_with("AUTO:INFY.NS,hold,,2026-03-03,2026-03-05,113,INR,true,false,true,true,"),
        "{csv}"
    );
    let (before, after) = (",".repeat(8), ",".repeat(20));
    assert_eq!(
        lines[2],
        format!("AUTO:SBIN.NS,no_answer,no price for 5 Mar 2026{before}false{after}")
    );
}

#[tokio::test]
async fn an_order_the_engine_refused_is_no_answer() {
    let vault = TempVault::new("refused");
    let bars = [
        ending("INFY.NS", "2026-03-05", &rising(0)),
        ending("^NSEI", "2026-03-05", &[]),
    ];
    let feed = Feed::new(NOW, &bars);
    let mut rows = rows(&feed, &vault, RULE, &["INFY.NS"]).await;
    let mut signal = rows[0].signal.clone().unwrap();
    signal.answer = Answer::NoAnswer("the order was refused".into());
    rows[0].signal = Ok(signal);
    let text = output::human(&rows, &rule(RULE), midnight(FROM));
    assert_eq!(text, "INFY.NS   NO ANSWER   the order was refused\n");
    let json = output::json(&rows, &rule(RULE), 0);
    assert_eq!(json["shares"][0]["signal"], "no_answer");
    assert_eq!(json["shares"][0]["reason"], "the order was refused");
    assert_eq!(json["shares"][0]["trades"], Value::Null);
    assert_eq!(json["counted"], 0);
}

#[tokio::test]
async fn an_unofficial_close_and_a_cold_start_are_told() {
    let vault = TempVault::new("told");
    let infy: InstrumentId = "INFY.NS".parse().unwrap();
    let young: InstrumentId = "LT.NS".parse().unwrap();
    let bars = [
        ending("INFY.NS", "2026-03-04", &[]),
        series(&young, "2026-01-05", "2026-03-05", &[]),
        ending("^NSEI", "2026-03-05", &[]),
    ];
    let mut feed = Feed::new(NOW, &bars);
    feed.unofficial = Some(bar(&infy, midnight("2026-03-05"), dec!(101.5)));
    let both = rows(&feed, &vault, RULE, &["INFY.NS", "LT.NS"]).await;
    let card = output::human(&both[..1], &rule(RULE), midnight(FROM));
    let close = "\n  Close      : not official yet, using Yahoo's last price\n";
    assert!(card.contains(close), "{card}");
    let card = output::human(&both[1..], &rule(RULE), midnight(FROM));
    let cold = "\n  Note       : the strategy needs 3 bars before its first signal and AUTO:LT.NS has 0 from\n";
    assert!(card.contains(cold), "{card}");
    let text = output::human(&both, &rule(RULE), midnight(FROM));
    let close = "\n  INFY.NS: close not official yet, using Yahoo's last price\n";
    assert!(text.contains(close), "{text}");
    let cold = "\n  LT.NS: the strategy needs 3 bars before its first signal and AUTO:LT.NS has 0";
    assert!(text.contains(cold), "{text}");
}

#[tokio::test]
async fn a_share_without_an_index_says_so() {
    let vault = TempVault::new("coin");
    let bars = ending("BTC-USD", "2026-03-04", &rising(2));
    let feed = Feed::new("2026-03-05T12:00:00Z", &[bars]);
    let rows = rows(&feed, &vault, RULE, &["BTC-USD"]).await;
    let text = output::human(&rows, &rule(RULE), midnight(FROM));
    let hold = "BTC-USD   HOLD   your rule bought on 3 Mar 2026. Not a signal to buy now\n";
    assert!(text.starts_with(hold), "{text}");
    let note = "  No index   : there is no index to compare these symbols with\n";
    assert!(text.contains(note), "{text}");
}

/// `bars` with these volumes on the last days.
fn thin(mut bars: Vec<Bar>, volumes: &[i64]) -> Vec<Bar> {
    let start = bars.len() - volumes.len();
    for (bar, volume) in bars[start..].iter_mut().zip(volumes) {
        bar.volume = Decimal::from(*volume);
    }
    bars
}

fn cut_order(id: &InstrumentId, side: Side, qty: Decimal, filled: Decimal) -> CutOrder {
    CutOrder {
        client_order_id: "x".into(),
        venue_order_id: "x".into(),
        instrument: id.clone(),
        side,
        qty: Qty::new(qty),
        filled: Qty::new(filled),
        price: Price::try_new(dec!(120)).unwrap(),
    }
}

#[tokio::test]
async fn orders_that_the_volume_cut_are_told_everywhere() {
    let vault = TempVault::new("cut");
    let falls = [110, 120, 120, 90, 90];
    // The rule wants 863 shares at 120, and a tenth of 1,000 can be bought. So 763 of them, or 88%
    // of the value, do not fill.
    let bars = [
        thin(ending("INFY.NS", "2026-03-05", &falls), &[1000; 5]),
        ending("TCS.NS", "2026-03-05", &falls),
        ending("^NSEI", "2026-03-05", &[]),
    ];
    let feed = Feed::new(NOW, &bars);
    let rows = rows(&feed, &vault, RULE, &["INFY.NS", "TCS.NS"]).await;
    let card = output::human(&rows[..1], &rule(RULE), midnight(FROM));
    let note = "
  Note       : 1 order got less than it wanted on its day, because too little was traded.
               Of what your rule wanted to buy, 88% did not fill. Holding is shown without
               this limit
  Record     : 1 Jan 2026 to 5 Mar 2026, on average 0.7% of the account in this share,
               after costs
";
    assert!(card.contains(note), "{card}");
    assert!(!card.contains("whole account"), "{card}");
    let card = output::human(&rows[1..], &rule(RULE), midnight(FROM));
    assert!(card.contains(", whole account in this share"), "{card}");
    assert!(!card.contains("less than it wanted"), "{card}");

    let table = output::human(&rows, &rule(RULE), midnight(FROM));
    let note = "
  INFY.NS: 1 order got less than it wanted on its day, because too little was traded. Of
  what your rule wanted to buy, 88% did not fill. Holding is shown without this limit
";
    assert!(table.contains(note), "{table}");
    assert!(table.contains("1, too few; trades too little\n"), "{table}");
    let said = "1 order got less than it wanted on its day, because too little was traded. \
                Of what your rule wanted to buy, 88% did not fill. Holding is shown without this \
                limit";
    let json = output::json(&rows, &rule(RULE), 0);
    assert_eq!(json["shares"][0]["warnings"], json!([said]));
    assert_eq!(json["shares"][1]["warnings"], json!([]));
    assert!(output::csv(&rows).contains(said));

    // The rest of a sale goes on, so nothing is missing from what the rule wanted to buy.
    let mut sales = rows[1].signal.clone().unwrap();
    let id = sales.instrument.clone();
    let sale = cut_order(&id, Side::Sell, dec!(831), dec!(831));
    sales.result.volume.cut = vec![sale.clone(), sale];
    let row = Row {
        signal: Ok(sales),
        id,
        unofficial: false,
        instead: None,
        ref_instead: Vec::new(),
        ref_unofficial: false,
        opened_since: None,
        holiday: None,
        saved: None,
    };
    let json = output::json(&[row], &rule(RULE), 0);
    let said = "2 orders got less than they wanted on their day, because too little was traded. \
                Only sales were cut. Holding is shown without this limit";
    assert_eq!(json["shares"][0]["warnings"], json!([said]));
    assert_eq!(json["shares"][0]["counted_share"], true);
}

#[test]
fn a_part_is_never_rounded_to_all_or_nothing() {
    for (pct, shown) in [
        (0.0, "0%"),
        (0.04, "less than 0.1%"),
        (0.14, "0.1%"),
        (9.84, "9.8%"),
        (9.96, "10%"),
        (33.4, "33%"),
        (99.4, "over 99%"),
        (99.99, "over 99%"),
        (100.0, "100%"),
    ] {
        assert_eq!(output::part(pct), shown, "{pct}");
    }
}

#[tokio::test]
async fn a_list_names_the_rule_and_the_days_it_was_tested_on() {
    let vault = TempVault::new("rule-line");
    let bars = [
        ending("INFY.NS", "2026-03-05", &rising(1)),
        ending("TCS.NS", "2026-03-05", &rising(1)),
        ending("AAPL", "2026-03-04", &rising(1)),
        ending("^NSEI", "2026-03-05", &[]),
        ending("^GSPC", "2026-03-04", &[]),
    ];
    let feed = Feed::new(NOW, &bars);
    let one = rows(&feed, &vault, RULE, &["INFY.NS", "TCS.NS"]).await;
    let text = output::human(&one, &rule(RULE), midnight(FROM));
    let line = "\nRule: quick fast=2 slow=3, tested from 1 Jan 2026 up to 5 Mar 2026.\n\n";
    assert!(text.contains(line), "{text}");
    let both = rows(&feed, &vault, RULE, &["INFY.NS", "AAPL", "TCS.NS"]).await;
    let text = output::human(&both, &rule(RULE), midnight(FROM));
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let days = " up to 4 Mar 2026 or 5 Mar 2026, depending on the market. SHARE ";
    assert!(text.contains(days), "{text}");
}

/// What the card says when a waiting order has missed its open.
const GONE: &str =
    "\n  Note       : the market has opened since, so the price the rule would get is gone\n";

#[tokio::test]
async fn a_waiting_order_keeps_the_day_of_its_signal() {
    let vault = TempVault::new("waiting");
    let falls = [110, 120, 120, 90, 90, 90];
    let bars = [
        // The sale of 831 shares gets 100 a day.
        thin(ending("INFY.NS", "2026-03-05", &falls), &[1000, 1000]),
        ending("LT.NS", "2026-03-05", &falls[..4]),
        ending("^NSEI", "2026-03-05", &[]),
    ];
    let feed = Feed::new(NOW, &bars);
    let rows = rows(&feed, &vault, RULE, &["INFY.NS", "LT.NS"]).await;
    assert_eq!(names(&rows), ["INFY.NS", "LT.NS"]);
    let card = |n: usize| output::human(&rows[n..=n], &rule(RULE), midnight(FROM));
    let sale = "INFY.NS   EXIT   your rule gave a sell signal on 3 Mar 2026; the sale is still waiting,\n\
                \x20                because too little was traded\n";
    let text = card(0);
    assert!(text.starts_with(sale) && text.contains(GONE), "{text}");
    // Its sale waits for the next open like any other.
    let text = card(1);
    let plain = "LT.NS   EXIT   your rule gave a sell signal on 5 Mar 2026\n";
    assert!(text.starts_with(plain) && !text.contains(GONE), "{text}");

    let text = output::human(&rows, &rule(RULE), midnight(FROM));
    for line in ["INFY.NS  EXIT    3 Mar", "LT.NS    EXIT    5 Mar"] {
        assert!(text.contains(line), "{text}");
    }
    assert!(
        text.contains("\n  INFY.NS: the market has opened since"),
        "{text}"
    );
    let json = output::json(&rows, &rule(RULE), 0);
    assert_eq!(json["shares"][0]["since"], "2026-03-03");
    assert_eq!(json["shares"][0]["day"], "2026-03-05");
}

#[tokio::test]
async fn a_buy_waits_over_a_day_without_trades() {
    let vault = TempVault::new("waiting-buy");
    let bars = [
        thin(ending("AAPL", "2026-03-05", &[110, 110]), &[0]),
        ending("^GSPC", "2026-03-05", &[]),
    ];
    let feed = Feed::new("2026-03-05T22:00:00Z", &bars);
    let rows = rows(&feed, &vault, RULE, &["AAPL"]).await;
    let text = output::human(&rows, &rule(RULE), midnight(FROM));
    let buy =
        "AAPL   ENTER   your rule gave a buy signal on 4 Mar 2026; the buy is still waiting,\n";
    assert!(text.starts_with(buy) && text.contains(GONE), "{text}");
}

#[tokio::test]
async fn an_indian_share_that_did_not_trade_on_the_last_day_is_no_answer() {
    let vault = TempVault::new("idle");
    let bars = [
        thin(ending("TCS.NS", "2026-03-05", &[110, 110]), &[0]),
        ending("^NSEI", "2026-03-05", &[]),
    ];
    let prices = check(&Feed::new(NOW, &bars), &vault, &["TCS.NS"]).await;
    assert_eq!(reason(&prices, 0), "no price for 5 Mar 2026");
}

#[tokio::test]
async fn a_us_share_is_compared_with_the_index_with_dividends() {
    let vault = TempVault::new("us");
    let bars = [
        ending("AAPL", "2026-03-05", &rising(2)),
        ending("^GSPC", "2026-03-05", &[]),
        ending("^SP500TR", "2026-03-05", &[200]),
    ];
    let feed = Feed::new("2026-03-05T22:00:00Z", &bars);
    let rows = rows(&feed, &vault, RULE, &["AAPL"]).await;
    let text = output::human(&rows, &rule(RULE), midnight(FROM));
    let index = "\n               S&P 500        100.0% with dividends\n";
    assert!(text.contains(index), "{text}");
}

#[tokio::test]
async fn a_rules_file_shows_its_conditions() {
    let vault = TempVault::new("rules");
    let bars = [
        ending("INFY.NS", "2026-03-05", &rising(1)),
        ending("^NSEI", "2026-03-05", &[]),
    ];
    let feed = Feed::new(NOW, &bars);
    let text = "name = \"my\\nrule\\u001b\\t2\"\nkind = 'rules'\nsize = '10%'\n\
                entry = ['close > highest(3)', 'close > sma(5)']\n\
                exit = [{ any_of = ['close < lowest(3)', 'rsi(14) > 95'] }]\ntrailing_stop_pct = '8'";
    let rows = rows(&feed, &vault, text, &["INFY.NS"]).await;
    let card = output::human(&rows, &rule(text), midnight(FROM));
    let shown = "
  Rule       : my rule 2 entry=[\"close > highest(3)\",\"close > sma(5)\"] filter=[]
               exit=[{\"any_of\":[\"close < lowest(3)\",\"rsi(14) > 95\"]}] trailing_stop_pct=8,
               on daily prices up to 5 Mar 2026
";
    assert!(card.contains(shown), "{card}");
}

#[tokio::test]
async fn json_and_csv_say_why_a_rule_never_traded() {
    let vault = TempVault::new("warnings");
    let young: InstrumentId = "LT.NS".parse().unwrap();
    let bars = [
        series(&young, "2026-01-05", "2026-03-05", &[]),
        ending("^NSEI", "2026-03-05", &[]),
    ];
    let feed = Feed::new(NOW, &bars);
    let rows = rows(&feed, &vault, RULE, &["LT.NS"]).await;
    let json = output::json(&rows, &rule(RULE), 0);
    let warnings = json["shares"][0]["warnings"].as_array().unwrap();
    let why = "the strategy's rules gave no buy signal in this period";
    assert_eq!(warnings[0], why);
    let cold = warnings[1].as_str().unwrap();
    assert!(cold.starts_with("the strategy needs 3 bars"), "{cold}");
    assert_eq!(warnings.len(), 2);
    let csv = output::csv(&rows);
    assert!(csv.contains(&format!("{why}; {cold}")), "{csv}");
}

#[test]
fn the_close_has_at_most_six_decimals() {
    let mut bar = bar(&"AAPL".parse().unwrap(), 0, dec!(1));
    for (close, shown) in [
        (dec!(1083.5000000000000), "1083.5"),
        (dec!(184.78999328613280), "184.789993"),
        (dec!(1100.000), "1100"),
    ] {
        bar.close = Price::try_new(close).unwrap();
        assert_eq!(output::close(&bar), shown);
    }
}

#[tokio::test]
async fn the_open_can_go_by_while_the_prices_load() {
    let vault = TempVault::new("slow");
    let bars = [
        ending("INFY.NS", "2026-03-05", &rising(0)),
        ending("^NSEI", "2026-03-05", &[]),
    ];
    // Started a minute before the open.
    let feed = Feed::new("2026-03-06T03:44:00Z", &bars);
    let ids = ["INFY.NS".parse().unwrap()];
    let (spec, from_ns) = (rule(RULE), midnight(FROM));
    let clock = || at("2026-03-06T03:46:00Z");
    let extra = stockwise_bus::holidays::ExtraDays::default();
    let rows = check_rule(
        &feed,
        &vault.1,
        (&spec, PriceList::Usual),
        &extra,
        &ids,
        from_ns,
        feed.now_ns,
        &clock,
    )
    .await;
    assert_eq!(rows[0].opened_since, Some(true));
}

#[test]
fn holiday_and_weekend_sessions_are_not_misread_by_opened_since() {
    let opened = |symbol: &str, last: &str, now: &str| {
        let id: InstrumentId = symbol.parse().unwrap();
        opened_since(&id, &bar(&id, midnight(last), dec!(100)), at(now))
    };
    // Monday 26 Jan 2026 is Republic Day on NSE: market has NOT opened at 11:00 IST (05:30 UTC).
    assert_eq!(
        Some(false),
        opened("INFY.NS", "2026-01-23", "2026-01-26T05:30:00Z")
    );
    // Thursday 15 Jan 2026 was added late as an election holiday on NSE.
    assert_eq!(
        Some(false),
        opened("INFY.NS", "2026-01-14", "2026-01-15T05:30:00Z")
    );
    // Sunday 1 Feb 2026 was the Union Budget live session (09:15–15:30 IST = 03:45–10:00 UTC).
    assert_eq!(
        Some(false),
        opened("INFY.NS", "2026-01-30", "2026-02-01T03:44:00Z")
    );
    assert_eq!(
        Some(true),
        opened("INFY.NS", "2026-01-30", "2026-02-01T03:45:00Z")
    );
    // Sunday 8 Nov 2026 was Diwali Muhurat Trading (14:20–15:30 IST = 08:50–10:00 UTC).
    assert_eq!(
        Some(false),
        opened("INFY.NS", "2026-11-06", "2026-11-08T05:00:00Z")
    );
    assert_eq!(
        Some(true),
        opened("INFY.NS", "2026-11-06", "2026-11-08T08:50:00Z")
    );
    // Friday 29 Oct 2027 has Muhurat Trading with timings TBA: do not guess open time.
    assert_eq!(
        None,
        opened("INFY.NS", "2027-10-28", "2027-10-29T05:00:00Z")
    );
    // Monday 5 Jul 2027 is Independence Day (observed) on NYSE.
    assert_eq!(
        Some(false),
        opened("NYSE:IBM", "2027-07-02", "2027-07-05T15:00:00Z")
    );
    // Price on a holiday wins over the list: with a bar on 26 Jan, next open is Tue 27 Jan.
    assert_eq!(
        Some(false),
        opened("INFY.NS", "2026-01-26", "2026-01-26T05:30:00Z")
    );
    assert_eq!(
        Some(true),
        opened("INFY.NS", "2026-01-26", "2026-01-27T04:00:00Z")
    );
}

#[tokio::test]
async fn signal_check_names_a_known_holiday_and_does_not_warn_opened_since() {
    let vault = TempVault::new("holiday-name");
    let bars = [
        ending("INFY.NS", "2026-01-23", &rising(0)),
        ending("^NSEI", "2026-01-23", &[]),
    ];
    // Monday 26 Jan 2026, 11:00 IST (05:30 UTC) — Republic Day.
    let feed = Feed::new("2026-01-26T05:30:00Z", &bars);
    let checked = rows(&feed, &vault, RULE, &["INFY.NS"]).await;
    assert_eq!(checked[0].opened_since, Some(false));
    assert_eq!(checked[0].holiday.as_deref(), Some("Republic Day"));
    let text = output::human(&checked, &rule(RULE), midnight(FROM));
    assert!(
        text.contains("market closed today for Republic Day"),
        "{text}"
    );
    assert!(!text.contains("the market has opened since"), "{text}");
}

#[tokio::test]
async fn unfinished_bar_on_a_listed_holiday_wins_and_marks_opened_since() {
    let vault = TempVault::new("unfinished-holiday");
    let infy_id: InstrumentId = "INFY.NS".parse().unwrap();
    let nifty_id: InstrumentId = "^NSEI".parse().unwrap();
    let mut infy = ending("INFY.NS", "2026-01-23", &rising(0));
    infy.push(bar(&infy_id, midnight("2026-01-26"), dec!(111)));
    let mut nifty = ending("^NSEI", "2026-01-23", &[]);
    nifty.push(bar(&nifty_id, midnight("2026-01-26"), dec!(101)));
    // The feed already has an unfinished regular bar for Mon 26 Jan 2026 (Republic Day in the list),
    // while `signal check` runs mid-session at 11:00 IST (05:30 UTC).
    let feed = Feed::new("2026-01-26T12:00:00Z", &[infy, nifty]);
    let mid_session = at("2026-01-26T05:30:00Z");
    let clock = || mid_session;
    let spec = rule(RULE);
    let ids = [infy_id];
    let checked = super::check_with_holidays(
        &feed,
        &vault.1,
        (&spec, PriceList::Usual),
        &stockwise_bus::holidays::ExtraDays::default(),
        &ids,
        midnight(FROM),
        mid_session,
        &clock,
    )
    .await;
    // The signal still evaluates only finished days (Fri 23 Jan).
    let signal = checked[0].signal.as_ref().unwrap();
    assert_eq!(day_of(signal.last_bar.open_ts_ns), "2026-01-23");
    // Yet the unfinished bar of 26 Jan proves the market traded today.
    assert_eq!(checked[0].holiday, None);
    assert_eq!(checked[0].opened_since, Some(true));
    let text = output::human(&checked, &spec, midnight(FROM));
    assert!(!text.contains("market closed today for"), "{text}");
    assert!(text.contains("the market has opened since"), "{text}");
}

#[tokio::test]
async fn massive_bar_on_a_listed_holiday_wins_over_the_list() {
    use stockwise_bus::holidays::{ExtraDay, ExtraDays, HolidayScope, exchange_date};

    let now_ns = crate::cli::history::now_ns();
    let dir = TempVault::new("massive-holiday");
    let router = with_massive(&dir.0).await;
    let aapl: InstrumentId = "AAPL".parse().unwrap();
    let from_ns = now_ns - 365 * DAY_NS;
    let prices = load(
        &router,
        &dir.1,
        std::slice::from_ref(&aapl),
        WARMUP,
        from_ns,
        now_ns,
    )
    .await;
    let loaded = prices.shares[0].1.as_ref().unwrap();
    let last_date = exchange_date(&aapl, loaded.bars.last().unwrap().open_ts_ns);
    let extra = ExtraDays::new(vec![ExtraDay {
        scope: HolidayScope::Us,
        date: last_date,
        name: "Mistaken holiday".into(),
        session: None,
    }]);
    let spec = rule(RULE);
    let last_close_plus_hour = loaded.bars.last().unwrap().close_ts_ns + HOUR_NS;
    // Pretend the check ran while that day's bar was still unfinished (5 min after close).
    let mid_settle = loaded.bars.last().unwrap().close_ts_ns + 5 * 60 * 1_000_000_000;
    let clock = || mid_settle;
    let checked = super::check_with_holidays(
        &router,
        &dir.1,
        (&spec, PriceList::Usual),
        &extra,
        &[aapl],
        from_ns,
        mid_settle,
        &clock,
    )
    .await;
    assert!(last_close_plus_hour > mid_settle);
    assert_eq!(checked[0].instead.as_ref().unwrap().source, "massive");
    let signal = checked[0].signal.as_ref().unwrap();
    assert!(exchange_date(&signal.instrument, signal.last_bar.open_ts_ns) < last_date);
    assert_eq!(checked[0].holiday, None);
    assert_eq!(checked[0].opened_since, Some(true));
}

/// What `load` says about AAPL since `from` when Yahoo cannot be reached and Massive has another price
/// for every weekday.
async fn from_massive(tag: &str, from_ns: i64) -> (Result<Loaded, String>, i64) {
    let now_ns = crate::cli::history::now_ns();
    let dir = TempVault::new(tag);
    let router = with_massive(&dir.0).await;
    let ids = ["AAPL".parse().unwrap()];
    let mut prices = load(&router, &dir.1, &ids, WARMUP, from_ns, now_ns).await;
    (prices.shares.remove(0).1, now_ns)
}

#[tokio::test]
async fn a_signal_uses_the_second_source_and_names_it() {
    let year = crate::cli::history::now_ns() - 365 * DAY_NS;
    let (loaded, _) = from_massive("massive", year).await;
    let loaded = loaded.unwrap();
    let instead = loaded.instead.unwrap();
    assert_eq!(instead.source, "massive");
    assert_eq!(instead.reason, "Yahoo Finance could not be reached");
    assert_eq!(instead.last_day, last_day(&loaded.bars));
    assert!(loaded.dividends.is_total_return());

    // How a row with it is shown.
    let vault = TempVault::new("massive-row");
    let bars = [
        ending("INFY.NS", "2026-03-05", &rising(1)),
        ending("^NSEI", "2026-03-05", &[]),
    ];
    let mut rows = rows(&Feed::new(NOW, &bars), &vault, RULE, &["INFY.NS"]).await;
    let json = output::json(&rows, &rule(RULE), 0);
    assert_eq!(json["shares"][0]["source"], "yahoo");
    assert!(json["shares"][0]["source_note"].is_null());
    rows[0].instead = Some(instead.clone());
    let card = output::human(&rows, &rule(RULE), midnight(FROM));
    let words = card.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(words.contains(&instead.text()), "{card}");
    let json = output::json(&rows, &rule(RULE), 0);
    assert_eq!(json["shares"][0]["source"], "massive");
    assert_eq!(json["shares"][0]["source_note"], instead.text());
}

#[tokio::test]
async fn a_signal_over_more_than_two_years_says_what_to_ask_for() {
    let long = crate::cli::history::now_ns() - 1_826 * DAY_NS;
    let (loaded, now_ns) = from_massive("massive-long", long).await;
    let Err(why) = loaded else { panic!("answered") };
    let oldest = day_of(stockwise_venues::feeds::massive::oldest_ns(now_ns));
    assert!(why.starts_with("prices could not be loaded: Yahoo Finance could not be reached; no"));
    assert!(why.contains(&format!("`--from {oldest}`")), "{why}");
}

/// A rule that looks at another symbol is accepted before prices are loaded.
#[test]
fn rules_that_look_at_another_symbol_are_accepted() {
    let file = std::env::temp_dir().join(format!("sw-signal-other-{}.toml", std::process::id()));
    let text =
        "name='a'\nkind='rules'\norder_qty='1'\nentry=['close of KO > 1']\nexit=['close < 1']\n";
    std::fs::write(&file, text).unwrap();
    let spec = super::rule(file.to_str().unwrap()).unwrap();
    std::fs::remove_file(&file).unwrap();
    assert_eq!(
        spec.reference_symbols().unwrap(),
        vec!["KO".parse().unwrap()]
    );
}
