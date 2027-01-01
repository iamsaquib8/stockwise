//! Loading current prices for a signal, or the reason why there are none.
//!
//! `backtest` goes on with saved bars when an update fails. Here that could turn last week's ENTER
//! into today's, so a share without current prices gets a reason instead.

use crate::cli::exchange_time::local_date;
use crate::cli::history::{DAY_NS, Terminal, clear_progress};
use crate::cli::{bhavcopy, report, symbols};
use chrono::{DateTime, Datelike, NaiveDate, Weekday};
use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::slice::from_ref;
use std::sync::Mutex;
use stockwise_bus::holidays::exchange_date;
use stockwise_bus::hours;
use stockwise_engine::benchmark::{index_name, is_crypto, market_index};
use stockwise_engine::{CostModel, DividendSet, lead_bars};
use stockwise_types::{Bar, InstrumentId, MarketEvent, exchange_suffix};
use stockwise_vault::{SegmentKind, Vault};
use stockwise_venues::history::{
    Note, Reporter, load_with_lead, range_of, saved_dividends, warmup_lead_ns,
};
use stockwise_venues::references::{Needed, name as ref_name, no_prices_text};
use stockwise_venues::{Instead, MarketFeed, VenueError, route_venue, sources, venue_label};

pub(super) const KIND: SegmentKind = SegmentKind::Bars1d;
/// When the newest price of a market is older than this many days, none of its shares has an answer.
const OLDEST_DAYS: i64 = 5;
/// How long after its close a session counts as finished. Free prices can be 15 minutes late, and a
/// closing auction needs 5. Until then the price of a day can still change. India needs longer, see
/// [`hours::is_final_day`].
const SETTLED_NS: i64 = 20 * 60 * 1_000_000_000;
/// How many days of an index to look at for the last trading day.
const INDEX_DAYS: i64 = 15;

/// Current daily bars of one share.
pub(in crate::cli) struct Loaded {
    /// The share, with what the price feed quotes it in.
    pub id: InstrumentId,
    /// Finished days, those that warm the rule up included.
    pub bars: Vec<Bar>,
    /// Open time of a regular bar for today at the exchange from the source that answered,
    /// including a day that has not finished yet.
    pub today_open_ns: Option<i64>,
    /// The last of `bars`, when its official close is not published yet.
    pub unofficial: Option<Bar>,
    /// Set when `bars` are from another source than usual.
    pub instead: Option<Instead>,
    /// Those of the tested days. Coins have none.
    pub dividends: DividendSet,
}

/// Loaded prices of the symbols that strategy rules look at without trading them.
#[derive(Default)]
pub(in crate::cli) struct References {
    pub bars: Vec<Bar>,
    pub warnings: Vec<String>,
    pub instead: Vec<Instead>,
}

/// What [`load`] found.
pub(in crate::cli) struct Prices {
    /// One per share, in the order given. `Err` is the reason for NO ANSWER.
    pub shares: Vec<(InstrumentId, Result<Loaded, String>)>,
    /// Bars of each market's index, or why there are none. Key: its [`market_index`] symbol, and
    /// whether the shares compared with it have complete dividends ([`DividendSet::is_total_return`]).
    /// The bars can be old when the index could not be updated.
    pub indices: BTreeMap<(&'static str, bool), Result<Vec<Bar>, String>>,
}

/// [`Terminal`] that keeps what decides about an answer.
pub(super) struct ForSignal {
    /// Whether [`progress`] is on the screen, which the notes on each download would replace.
    counted: bool,
    noted: Mutex<Noted>,
}

#[derive(Default)]
pub(super) struct Noted {
    /// Why the prices could not be updated, in plain words.
    pub stale: Option<String>,
    pub unofficial: Option<Bar>,
    /// The source that took over.
    instead: Option<Instead>,
    /// Why no other source could.
    not_instead: Option<String>,
}

impl Noted {
    /// `why` the prices could not be had, and why another source did not help either.
    fn reason(&self, why: String) -> String {
        match &self.not_instead {
            Some(other) => format!("{why}; no other source took over: {other}"),
            None => why,
        }
    }
}

impl ForSignal {
    pub(super) fn new(counted: bool) -> Self {
        Self {
            counted,
            noted: Mutex::default(),
        }
    }

    /// Whether `note` is left out because the count says enough.
    pub(super) fn hides(&self, note: &Note<'_>) -> bool {
        self.counted && matches!(note, Note::Downloading { .. } | Note::Finished)
    }

    pub(super) fn into_noted(self) -> Noted {
        self.noted.into_inner().unwrap_or_else(|e| e.into_inner())
    }
}

/// Why the prices of `id` could not be downloaded, in a few words. The raw reply of a price source says
/// nothing to the user.
pub(super) fn plain_error(id: &InstrumentId, error: &anyhow::Error) -> String {
    let Some(error) = venue_error(error) else {
        // A sentence of StockWise itself.
        return format!("{error:#}").replace("AUTO:", "");
    };
    let why = sources::plain(venue_label(route_venue(id)), error);
    if matches!(error, VenueError::NotFound(_)) {
        return format!("{why}{}", symbols::not_found_hint(id, error));
    }
    why
}

/// What a price source answered, if that is why something failed.
fn venue_error(error: &anyhow::Error) -> Option<&VenueError> {
    error.chain().find_map(|e| e.downcast_ref())
}

/// Whether the session of `bar` is over and its close can be used. Coins have no closing auction.
pub(super) fn is_finished(bar: &Bar, now_ns: i64) -> bool {
    let wait_ns = if bar.instrument.is_crypto_pair() {
        0
    } else {
        SETTLED_NS
    };
    bar.close_ts_ns.saturating_add(wait_ns) <= now_ns && hours::is_final_day(bar, now_ns)
}

/// How far a check of several shares is.
pub(super) fn progress(n: usize, of: usize, id: &InstrumentId) -> String {
    format!("{n} of {of}: {}", report::short(&id.to_string()))
}

impl Reporter for ForSignal {
    fn note(&self, note: Note<'_>) {
        if self.hides(&note) {
            return;
        }
        let mut noted = self.noted.lock().unwrap_or_else(|e| e.into_inner());
        match note {
            Note::Stale { id, error, .. } => noted.stale = Some(plain_error(id, error)),
            Note::Unofficial { bar } => noted.unofficial = Some(bar.clone()),
            Note::Instead { instead, .. } => noted.instead = Some(instead.clone()),
            Note::NotInstead { why, .. } => noted.not_instead = Some(why.into()),
            other => {
                if self.counted {
                    clear_progress();
                }
                Terminal.note(other);
            }
        }
    }

    fn warn(&self, text: &str) {
        Terminal.warn(text);
    }
}

/// Load the daily bars of `ids` that are finished at `now_ns`, updated first, for a test from `from_ns`
/// on of a rule that needs `warmup` bars, and the index of each market.
#[cfg(test)]
pub(super) async fn load(
    feed: &dyn MarketFeed,
    vault: &Vault,
    ids: &[InstrumentId],
    warmup: usize,
    from_ns: i64,
    now_ns: i64,
) -> Prices {
    load_with_days(feed, vault, ids, warmup, from_ns, now_ns)
        .await
        .0
}

/// [`load`] plus the index trading days already checked, so reference symbols can reuse them.
pub(in crate::cli) async fn load_with_days(
    feed: &dyn MarketFeed,
    vault: &Vault,
    ids: &[InstrumentId],
    warmup: usize,
    from_ns: i64,
    now_ns: i64,
) -> (Prices, BTreeMap<&'static str, IndexDay>) {
    let mut shares = Vec::with_capacity(ids.len());
    let counted = ids.len() > 1;
    for (n, id) in ids.iter().enumerate() {
        if counted && std::io::stderr().is_terminal() {
            eprint!("\r\x1b[K{} ", progress(n + 1, ids.len(), id));
        }
        let report = ForSignal::new(counted);
        let loaded = load_share(feed, vault, id, warmup, (from_ns, now_ns), report).await;
        shares.push((id.clone(), loaded));
    }
    clear_progress();
    let indices = load_indices(feed, vault, &shares, from_ns, now_ns).await;
    let mut last_days = BTreeMap::new();
    let loaded = shares.iter().filter_map(|(_, share)| share.as_ref().ok());
    for symbol in loaded.filter_map(|share| calendar(&share.id)) {
        if !last_days.contains_key(symbol) {
            last_days.insert(symbol, index_day(feed, vault, symbol, now_ns).await);
        }
    }
    refuse_old(&mut shares, &last_days, now_ns);
    (Prices { shares, indices }, last_days)
}

/// Load the finished daily bars of the symbols that `spec`'s rules look at, checked to be current
/// at `now_ns`. Runs only when at least one share in `shares` loaded.
pub(in crate::cli) async fn load_references(
    feed: &dyn MarketFeed,
    vault: &Vault,
    spec: &stockwise_engine::TomlStrategySpec,
    shares: &[(InstrumentId, Result<Loaded, String>)],
    from_ns: i64,
    now_ns: i64,
    last_days: &mut BTreeMap<&'static str, IndexDay>,
) -> Result<References, String> {
    let looked_at = spec.reference_symbols().map_err(|e| e.to_string())?;
    if looked_at.is_empty() {
        return Ok(References::default());
    }
    let mut events = Vec::new();
    for share in shares.iter().filter_map(|(_, share)| share.as_ref().ok()) {
        let start_ns = start_of_day(&share.id, from_ns);
        let first = share.bars.iter().find(|bar| bar.open_ts_ns >= start_ns);
        let ends = first.into_iter().chain(share.bars.last());
        events.extend(ends.cloned().map(MarketEvent::Bar));
    }
    let Some(needed) = Needed::new(spec, KIND, &events) else {
        return Ok(References::default());
    };
    let mut out = References::default();
    let mut newest_by_market = newest_days(shares, last_days);
    for id in &looked_at {
        bhavcopy::refuse_raw(id).map_err(|e| e.to_string())?;
        let report = ForSignal::new(false);
        let start_ns = start_of_day(id, from_ns);
        let range = (Some(start_ns), Some(now_ns));
        let loaded = load_with_lead(feed, vault, id, KIND, range, needed.lead_ns, &report).await;
        let noted = report.into_noted();
        let mut bars = loaded.map_err(|e| match plain_error(id, &e) {
            why if matches!(venue_error(&e), Some(VenueError::NotFound(_))) => {
                format!("{}: {why}", no_prices_text(id))
            }
            why => noted.reason(format!(
                "prices for {}, which the rules look at, could not be loaded: {why}",
                ref_name(id)
            )),
        })?;
        if let Some(error) = &noted.stale {
            return Err(noted.reason(format!(
                "prices for {}, which the rules look at, could not be updated: {error}",
                ref_name(id)
            )));
        }
        bars.retain(|bar| is_finished(bar, now_ns));
        if let Some(bar) = noted.unofficial.filter(|bar| bars.last() == Some(bar)) {
            Terminal.note(Note::Unofficial { bar: &bar });
        }
        out.warnings
            .extend(needed.check(id, &bars).map_err(|e| e.to_string())?);
        if let Some(symbol) = calendar(id)
            && !last_days.contains_key(symbol)
        {
            let day = index_day(feed, vault, symbol, now_ns).await;
            if let Some(newest) = day.newest {
                let entry = newest_by_market.entry(symbol.to_string()).or_insert(newest);
                *entry = newest.max(*entry);
            }
            last_days.insert(symbol, day);
        }
        if let Some(day) = last_day(&bars) {
            let entry = newest_by_market
                .entry(market(id).to_string())
                .or_insert(day);
            *entry = day.max(*entry);
        }
        if let Some(why) = stale_reason(id, &bars, &newest_by_market, last_days, now_ns) {
            return Err(format!(
                "prices for {}, which the rules look at: {why}",
                ref_name(id)
            ));
        }
        if let Some(instead) = noted.instead {
            out.warnings.push(instead.text());
            out.instead.push(instead);
        }
        out.bars.extend(bars);
    }
    Ok(out)
}

/// When the day that begins at midnight UTC, `from_ns`, begins for `id`: in summer Sydney opens the evening
/// before.
pub(super) fn start_of_day(id: &InstrumentId, from_ns: i64) -> i64 {
    range_of(id, (Some(from_ns), None)).0.unwrap_or(from_ns)
}

async fn load_share(
    feed: &dyn MarketFeed,
    vault: &Vault,
    id: &InstrumentId,
    warmup: usize,
    (from_ns, now_ns): (i64, i64),
    report: ForSignal,
) -> Result<Loaded, String> {
    bhavcopy::refuse_raw(id).map_err(|e| e.to_string())?;
    let lead_ns = warmup_lead_ns(lead_bars(warmup), KIND);
    let start_ns = start_of_day(id, from_ns);
    let range = (Some(start_ns), Some(now_ns));
    let loaded = load_with_lead(feed, vault, id, KIND, range, lead_ns, &report).await;
    let noted = report.into_noted();
    let mut bars = loaded.map_err(|e| match plain_error(id, &e) {
        why if matches!(venue_error(&e), Some(VenueError::NotFound(_))) => why,
        why => noted.reason(format!("prices could not be loaded: {why}")),
    })?;
    if let Some(error) = &noted.stale {
        return Err(noted.reason(format!("prices could not be updated: {error}")));
    }
    // A long list takes minutes, and a session that ends meanwhile would be there for some shares only.
    bars.retain(|bar| is_finished(bar, now_ns));
    let tested = &bars[bars.partition_point(|bar| bar.open_ts_ns < start_ns)..];
    let Some(first) = tested.first() else {
        let from = DateTime::from_timestamp_nanos(from_ns).date_naive();
        return Err(format!("no daily prices since {}", day_text(from)));
    };
    let id = first
        .instrument
        .unit()
        .map_or_else(|| id.clone(), |unit| id.clone().with_unit(unit));
    // Never tested without a known currency, so it must not decide about the days of others either.
    id.quote_currency()?;
    let vault_used = match feed.backup() {
        Some(backup) => backup.vault_of(vault, noted.instead.is_some()),
        None => vault,
    };
    let today = exchange_date(&id, now_ns);
    let from_today = |bar: &Bar| {
        (bar.open_ts_ns <= now_ns && exchange_date(&id, bar.open_ts_ns) == today)
            .then_some(bar.open_ts_ns)
    };
    // `load_saved` and the `is_finished` filter above drop an unfinished bar of today; read the
    // vault of the source that answered so a regular price still wins over the holiday list.
    let saved_today = vault_used
        .read_bars(&id, KIND, now_ns.saturating_sub(2 * DAY_NS), now_ns)
        .ok()
        .and_then(|raw| raw.into_iter().rev().find_map(|bar| from_today(&bar)));
    let today_open_ns = saved_today
        .or_else(|| noted.unofficial.as_ref().and_then(from_today))
        .or_else(|| bars.last().and_then(from_today));
    let mut dividends = DividendSet::new(!is_crypto(&CostModel::for_instrument(&id)));
    if dividends.counted {
        let (known, complete) = saved_dividends(vault_used, &id, KIND, tested)
            .map_err(|e| format!("its dividends could not be read: {}", plain_error(&id, &e)))?;
        dividends.add(&id, known, complete);
    }
    Ok(Loaded {
        instead: noted.instead,
        unofficial: noted.unofficial.filter(|bar| bars.last() == Some(bar)),
        id,
        bars,
        today_open_ns,
        dividends,
    })
}

/// The index of each market, once for the longest period of its shares.
async fn load_indices(
    feed: &dyn MarketFeed,
    vault: &Vault,
    shares: &[(InstrumentId, Result<Loaded, String>)],
    from_ns: i64,
    now_ns: i64,
) -> BTreeMap<(&'static str, bool), Result<Vec<Bar>, String>> {
    let mut periods: BTreeMap<_, (Vec<InstrumentId>, Vec<MarketEvent>)> = BTreeMap::new();
    for share in shares.iter().filter_map(|(_, share)| share.as_ref().ok()) {
        let Some(symbol) = market_index(from_ref(&share.id)) else {
            continue;
        };
        let key = (symbol, share.dividends.is_total_return());
        let (ids, events) = periods.entry(key).or_default();
        ids.push(share.id.clone());
        let start_ns = start_of_day(&share.id, from_ns);
        let first = share.bars.iter().find(|bar| bar.open_ts_ns >= start_ns);
        let ends = first.into_iter().chain(share.bars.last());
        events.extend(ends.cloned().map(MarketEvent::Bar));
    }
    let mut indices = BTreeMap::new();
    for (key, (ids, events)) in periods {
        let mut unofficial = Vec::new();
        let bars =
            report::index_bars(feed, vault, &ids, KIND, &events, key.1, &mut unofficial).await;
        for bar in unofficial.iter().filter(|bar| is_finished(bar, now_ns)) {
            Terminal.note(Note::Unofficial { bar });
        }
        let bars = match bars {
            Ok(mut bars) => {
                bars.retain(|bar| is_finished(bar, now_ns));
                Ok(bars)
            }
            // What follows in the message is the raw reply of the price source.
            Err(_) => Err(format!("the {} could not be loaded", index_name(key.0))),
        };
        indices.insert(key, bars);
    }
    indices
}

/// What a market's index says about its last trading day.
pub(in crate::cli) struct IndexDay {
    /// Its newest day, also when that is only a saved one.
    newest: Option<NaiveDate>,
    /// Why it could not be updated.
    failed: Option<String>,
}

/// Look up the last days of the index `symbol`. Apart from [`load_indices`], whose bars end with the
/// shares and can be old saved ones without saying so.
async fn index_day(feed: &dyn MarketFeed, vault: &Vault, symbol: &str, now_ns: i64) -> IndexDay {
    let failed = |why: String| IndexDay {
        newest: None,
        failed: Some(why),
    };
    let id: InstrumentId = match symbol.parse() {
        Ok(id) => id,
        Err(e) => return failed(format!("{e}")),
    };
    let report = ForSignal::new(false);
    let range = (Some(now_ns - INDEX_DAYS * DAY_NS), Some(now_ns));
    let mut bars = match load_with_lead(feed, vault, &id, KIND, range, 0, &report).await {
        Ok(bars) => bars,
        Err(e) => return failed(format!("{} ({symbol})", plain_error(&id, &e))),
    };
    bars.retain(|bar| is_finished(bar, now_ns));
    let Some(newest) = last_day(&bars) else {
        return failed(format!("{symbol} has no recent prices"));
    };
    IndexDay {
        newest: Some(newest),
        failed: (report.into_noted().stale).map(|why| format!("{why} ({symbol})")),
    }
}

fn newest_days(
    shares: &[(InstrumentId, Result<Loaded, String>)],
    indices: &BTreeMap<&'static str, IndexDay>,
) -> BTreeMap<String, NaiveDate> {
    let mut newest: BTreeMap<String, NaiveDate> = BTreeMap::new();
    let of_shares = shares
        .iter()
        .filter_map(|(_, share)| share.as_ref().ok())
        .filter_map(|share| Some((market(&share.id), last_day(&share.bars)?)));
    let of_indices = indices
        .iter()
        .filter_map(|(symbol, index)| Some((*symbol, index.newest?)));
    for (market, day) in of_shares.chain(of_indices) {
        let newest = newest.entry(market.to_string()).or_insert(day);
        *newest = day.max(*newest);
    }
    newest
}

fn stale_reason(
    id: &InstrumentId,
    bars: &[Bar],
    newest_by_market: &BTreeMap<String, NaiveDate>,
    indices: &BTreeMap<&'static str, IndexDay>,
    now_ns: i64,
) -> Option<String> {
    let market = market(id);
    let newest = newest_by_market.get(market).copied()?;
    let unchecked = match indices.get(market) {
        Some(index) => index.failed.as_deref(),
        None => Some("this market has no index here"),
    };
    let today = local_date(id, now_ns);
    let needed = if id.is_crypto_pair() {
        today.pred_opt()
    } else {
        weekday_before(today)
    };
    let last = last_day(bars);
    if (today - newest).num_days() > OLDEST_DAYS {
        Some(format!("the newest price is from {}", day_text(newest)))
    } else if last < Some(newest) {
        Some(format!("no price for {}", day_text(newest)))
    } else {
        unchecked
            .filter(|_| last < needed)
            .map(|why| format!("the last trading day could not be checked: {why}"))
    }
}

/// Replace the bars of each share that lacks the last trading day of its market by the reason. That day
/// is the newest one among the market's index and shares, so a holiday is not a missing price. When the
/// index could not be updated, or the market has none, nothing tells a holiday from a missing price: a
/// share then needs the last weekday before today as well, and a coin yesterday in UTC.
fn refuse_old(
    shares: &mut [(InstrumentId, Result<Loaded, String>)],
    indices: &BTreeMap<&'static str, IndexDay>,
    now_ns: i64,
) {
    let newest = newest_days(shares, indices);
    for (_, share) in shares {
        let Ok(loaded) = share else { continue };
        if let Some(why) = stale_reason(&loaded.id, &loaded.bars, &newest, indices, now_ns) {
            *share = Err(why);
        }
    }
}

pub(super) fn is_weekend(day: NaiveDate) -> bool {
    matches!(day.weekday(), Weekday::Sat | Weekday::Sun)
}

fn weekday_before(day: NaiveDate) -> Option<NaiveDate> {
    day.iter_days().rev().skip(1).find(|day| !is_weekend(*day))
}

/// The index whose days are the trading days of `id`. An index has nothing to be compared with, but it
/// has the days of its own market.
fn calendar(id: &InstrumentId) -> Option<&'static str> {
    market_index(from_ref(id)).or_else(|| {
        if id.is_indian_market() {
            Some("^NSEI")
        } else {
            id.is_us_listing().then_some("^GSPC")
        }
    })
}

/// What has the same trading days as `id`: the shares with the same index, else of the same exchange.
/// `AUTO` is no exchange, so `VOD.L` and `BTC-USD` are kept apart.
fn market(id: &InstrumentId) -> &str {
    if let Some(index) = calendar(id) {
        return index;
    }
    if id.is_crypto_pair() {
        return id.venue();
    }
    exchange_suffix(id.venue())
        .or_else(|| Some(id.symbol().rsplit_once('.')?.1))
        .unwrap_or(id.symbol())
}

/// The trading day of the last bar.
fn last_day(bars: &[Bar]) -> Option<NaiveDate> {
    let bar = bars.last()?;
    Some(local_date(&bar.instrument, bar.open_ts_ns))
}

pub(in crate::cli) fn day_text(day: NaiveDate) -> String {
    day.format("%-d %b %Y").to_string()
}
