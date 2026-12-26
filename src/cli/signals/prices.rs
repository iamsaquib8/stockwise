//! Loading current prices for a signal, or the reason why there are none.
//!
//! `backtest` goes on with saved bars when an update fails. Here that could turn last week's ENTER
//! into today's, so a share without current prices gets a reason instead.

use crate::cli::exchange_time::local_date;
use crate::cli::history::{Terminal, clear_progress};
use crate::cli::{bhavcopy, report};
use chrono::{DateTime, NaiveDate};
use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::slice::from_ref;
use std::sync::Mutex;
use stockwise_engine::benchmark::{is_crypto, market_index};
use stockwise_engine::{CostModel, DividendSet, lead_bars};
use stockwise_types::{Bar, InstrumentId, MarketEvent, Qty, SessionState, Tick, exchange_suffix};
use stockwise_vault::{SegmentKind, Vault};
use stockwise_venues::history::{Note, Reporter, load_with_lead, saved_dividends, warmup_lead_ns};
use stockwise_venues::{MarketFeed, VenueError};

/// When the newest price of a market is older than this many days, none of its shares has an answer.
const OLDEST_DAYS: i64 = 5;

/// Current daily bars of one share.
pub(super) struct Loaded {
    /// The share, with what the price feed quotes it in.
    pub id: InstrumentId,
    /// Finished days, those that warm the rule up included.
    pub bars: Vec<Bar>,
    /// The last of `bars`, when its official close is not published yet.
    pub unofficial: Option<Bar>,
    /// Those of the tested days. Coins have none.
    pub dividends: DividendSet,
}

/// What [`load`] found.
pub(super) struct Prices {
    /// One per share, in the order given. `Err` is the reason for NO ANSWER.
    pub shares: Vec<(InstrumentId, Result<Loaded, String>)>,
    /// Bars of each market's index, or why there are none. Key: its [`market_index`] symbol, and
    /// whether the shares compared with it have complete dividends ([`DividendSet::is_total_return`]).
    pub indices: BTreeMap<(&'static str, bool), Result<Vec<Bar>, String>>,
}

/// [`Terminal`] that keeps what decides about an answer.
#[derive(Default)]
struct ForSignal(Mutex<Noted>);

#[derive(Default)]
struct Noted {
    /// Why the prices could not be updated.
    stale: Option<String>,
    unofficial: Option<Bar>,
}

impl Reporter for ForSignal {
    fn note(&self, note: Note<'_>) {
        let mut noted = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match note {
            Note::Stale { error, .. } => noted.stale = Some(format!("{error:#}")),
            Note::Unofficial { bar } => noted.unofficial = Some(bar.clone()),
            other => Terminal.note(other),
        }
    }

    fn hint(&self, id: &InstrumentId, error: &VenueError) -> String {
        Terminal.hint(id, error)
    }
}

/// Load the daily bars of `ids` that ended by `now_ns`, updated first, for a test from `from_ns` on of
/// a rule that needs `warmup` bars, and the index of each market.
pub(super) async fn load(
    feed: &dyn MarketFeed,
    vault: &Vault,
    ids: &[InstrumentId],
    warmup: usize,
    from_ns: i64,
    now_ns: i64,
) -> Prices {
    let mut shares = Vec::with_capacity(ids.len());
    for (n, id) in ids.iter().enumerate() {
        if ids.len() > 1 && std::io::stderr().is_terminal() {
            eprint!("\r\x1b[K{} of {}: {id} ", n + 1, ids.len());
        }
        let loaded = load_share(feed, vault, id, warmup, from_ns, now_ns).await;
        shares.push((id.clone(), loaded));
    }
    clear_progress();
    let indices = load_indices(feed, vault, &shares, from_ns, now_ns).await;
    refuse_old(&mut shares, &indices, now_ns);
    Prices { shares, indices }
}

async fn load_share(
    feed: &dyn MarketFeed,
    vault: &Vault,
    id: &InstrumentId,
    warmup: usize,
    from_ns: i64,
    now_ns: i64,
) -> Result<Loaded, String> {
    const KIND: SegmentKind = SegmentKind::Bars1d;
    bhavcopy::refuse_raw(id).map_err(|e| e.to_string())?;
    let lead_ns = warmup_lead_ns(lead_bars(warmup), KIND);
    let range = (Some(from_ns), Some(now_ns));
    let report = ForSignal::default();
    let mut bars = load_with_lead(feed, vault, id, KIND, range, lead_ns, &report)
        .await
        .map_err(|e| format!("prices could not be loaded: {e:#}"))?;
    let noted = report.0.into_inner().unwrap_or_else(|e| e.into_inner());
    if let Some(error) = noted.stale {
        return Err(format!("prices could not be updated: {error}"));
    }
    // A long list takes minutes, and a session that ends meanwhile would be there for some shares only.
    bars.retain(|bar| bar.close_ts_ns <= now_ns);
    let tested = &bars[bars.partition_point(|bar| bar.open_ts_ns < from_ns)..];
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
    let mut dividends = DividendSet::new(!is_crypto(&CostModel::for_instrument(&id)));
    if dividends.counted {
        let (known, complete) = saved_dividends(vault, &id, KIND, tested)
            .map_err(|e| format!("its dividends could not be read: {e:#}"))?;
        dividends.add(&id, known, complete);
    }
    Ok(Loaded {
        unofficial: noted.unofficial.filter(|bar| bars.last() == Some(bar)),
        id,
        bars,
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
        let first = share.bars.iter().find(|bar| bar.open_ts_ns >= from_ns);
        let ends = first.into_iter().chain(share.bars.last());
        events.extend(ends.cloned().map(MarketEvent::Bar));
    }
    let mut indices = BTreeMap::new();
    for (key, (ids, mut events)) in periods {
        // The index is asked for up to now, not up to the last bar of the shares. Otherwise it could
        // not show that a share has stopped trading.
        let now = events.last().and_then(|event| match event {
            MarketEvent::Bar(bar) => Some(MarketEvent::Tick(Tick {
                instrument: bar.instrument.clone(),
                ts_ns: now_ns,
                last: bar.close,
                size: Qty::ZERO,
                bid: None,
                ask: None,
                session: SessionState::Closed,
            })),
            _ => None,
        });
        events.extend(now);
        let mut unofficial = Vec::new();
        let kind = SegmentKind::Bars1d;
        let bars =
            report::index_bars(feed, vault, &ids, kind, &events, key.1, &mut unofficial).await;
        for bar in &unofficial {
            Terminal.note(Note::Unofficial { bar });
        }
        let ended = |mut bars: Vec<Bar>| {
            bars.retain(|bar| bar.close_ts_ns <= now_ns);
            bars
        };
        indices.insert(key, bars.map(ended));
    }
    indices
}

/// Replace the bars of each share that lacks the last trading day of its market by the reason. That day
/// is the newest one among the market's index and shares, so a holiday is not a missing price.
fn refuse_old(
    shares: &mut [(InstrumentId, Result<Loaded, String>)],
    indices: &BTreeMap<(&'static str, bool), Result<Vec<Bar>, String>>,
    now_ns: i64,
) {
    let mut newest: BTreeMap<String, NaiveDate> = BTreeMap::new();
    let of_shares = shares
        .iter()
        .filter_map(|(_, share)| share.as_ref().ok())
        .filter_map(|share| Some((market(&share.id), last_day(&share.bars)?)));
    let of_indices = indices
        .iter()
        .filter_map(|((symbol, _), bars)| Some((*symbol, last_day(bars.as_ref().ok()?)?)));
    for (market, day) in of_shares.chain(of_indices) {
        let newest = newest.entry(market.to_string()).or_insert(day);
        *newest = day.max(*newest);
    }
    for (_, share) in shares {
        let Ok(loaded) = share else { continue };
        let Some(newest) = newest.get(market(&loaded.id)).copied() else {
            continue;
        };
        let age = local_date(&loaded.id, now_ns) - newest;
        if age.num_days() > OLDEST_DAYS {
            *share = Err(format!("the newest price is from {}", day_text(newest)));
        } else if last_day(&loaded.bars) < Some(newest) {
            *share = Err(format!("no price for {}", day_text(newest)));
        }
    }
}

/// What has the same trading days as `id`: the shares with the same index, else of the same exchange.
/// `AUTO` is no exchange, so `VOD.L` and `BTC-USD` are kept apart.
fn market(id: &InstrumentId) -> &str {
    if let Some(index) = market_index(from_ref(id)) {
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

fn day_text(day: NaiveDate) -> String {
    day.format("%-d %b %Y").to_string()
}
