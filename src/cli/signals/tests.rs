use super::prices::{ForSignal, Loaded, Prices, load, progress};
use crate::cli::history::{DAY_NS, day_of, warmup_lead_ns};
use async_trait::async_trait;
use chrono::{DateTime, Datelike, Weekday};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::path::PathBuf;
use stockwise_engine::lead_bars;
use stockwise_types::{
    Bar, Dividend, InstrumentId, Price, Qty, QuoteUnit, SessionState, Tick, private_fs,
};
use stockwise_vault::{SegmentKind, Vault};
use stockwise_venues::history::Note;
use stockwise_venues::{History, MarketFeed, VenueError};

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
    /// Symbols whose requests fail.
    down: Vec<&'static str>,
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
            down: Vec::new(),
            no_dividends: Vec::new(),
        }
    }

    fn check(&self, id: &InstrumentId) -> Result<(), VenueError> {
        if self.down.contains(&id.symbol()) {
            return Err(VenueError::Disconnected("test".into()));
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
    let why = reason(&after, 0);
    assert!(why.starts_with("prices could not be updated: "), "{why}");
    assert!(why.contains("TCS.NS"), "{why}");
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
    let why = reason(&prices, 0);
    assert!(why.starts_with("prices could not be loaded: "), "{why}");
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
    assert!(prices.indices[&("^NSEI", true)].is_err());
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
    let start = "the last trading day could not be checked: ";
    assert!(why.starts_with(start) && why.contains("^NSEI"), "{why}");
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
