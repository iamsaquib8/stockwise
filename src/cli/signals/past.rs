//! Loading what prices did after the saved signals.
//!
//! A score looks at the past, so saved prices are good enough when an update fails. It says so.

use super::prices::{ForSignal, KIND, is_finished, plain_error, progress};
use crate::cli::history::{DAY_NS, clear_progress};
use std::collections::{BTreeMap, BTreeSet};
use std::io::IsTerminal;
use std::slice::from_ref;
use stockwise_engine::benchmark::{is_crypto, market_index, total_return_index};
use stockwise_engine::{LogEntry, PriceList, SharePrices};
use stockwise_types::{Bar, InstrumentId};
use stockwise_vault::Vault;
use stockwise_venues::MarketFeed;
use stockwise_venues::history::{load_with_lead, saved_dividends};

/// How long before the first signal to begin, so that the days around it are there also after a holiday.
const LEAD_NS: i64 = 15 * DAY_NS;

/// What [`load_past`] found.
#[derive(Default)]
pub(in crate::cli) struct Past {
    /// Shares that have any prices.
    pub shares: BTreeMap<InstrumentId, SharePrices>,
    /// What could not be updated, and why.
    pub(in crate::cli) not_updated: Vec<(InstrumentId, String)>,
    /// The indices the shares are compared with.
    pub indices: BTreeSet<InstrumentId>,
    /// Shares whose dividends are not known for all days.
    pub no_dividends: Vec<InstrumentId>,
}

/// The finished days with an official close of each share in `entries`, from its first signal to `now_ns`.
pub(super) async fn load_past(
    feed: &dyn MarketFeed,
    vault: &Vault,
    entries: &[&LogEntry],
    charges: PriceList,
    now_ns: i64,
) -> Past {
    let mut first: BTreeMap<&InstrumentId, i64> = BTreeMap::new();
    for entry in entries {
        let from_ns = first.entry(&entry.instrument).or_insert(entry.made_at_ns);
        *from_ns = entry.made_at_ns.min(*from_ns);
    }
    let mut past = Past::default();
    let mut wanted: BTreeMap<(&'static str, bool), i64> = BTreeMap::new();
    let mut index_of = BTreeMap::new();
    let several = first.len() > 1 && std::io::stderr().is_terminal();
    let of = first.len();
    for (n, (id, made_at_ns)) in first.into_iter().enumerate() {
        if several {
            eprint!("\r\x1b[K{} ", progress(n + 1, of, id));
        }
        let from_ns = made_at_ns.div_euclid(DAY_NS) * DAY_NS - LEAD_NS;
        let bars = past.load(feed, vault, id, (from_ns, now_ns)).await;
        let Some(known) = bars.first() else { continue };
        let unit = known.instrument.unit();
        let id = unit.map_or_else(|| id.clone(), |unit| id.clone().with_unit(unit));
        let cost_model = charges.for_instrument(&id);
        let (mut dividends, mut complete) = (Vec::new(), false);
        if !is_crypto(&cost_model) {
            // Without them the returns are those of the price alone.
            (dividends, complete) = saved_dividends(vault, &id, KIND, &bars).unwrap_or_default();
            if !complete {
                past.no_dividends.push(id.clone());
            }
        }
        if let Some(symbol) = market_index(from_ref(&id)) {
            let key = (symbol, complete);
            let start = wanted.entry(key).or_insert(from_ns);
            *start = from_ns.min(*start);
            index_of.insert(id.clone(), key);
        }
        let share = SharePrices {
            bars,
            dividends,
            index: None,
            cost_model,
        };
        past.shares.insert(id, share);
    }
    clear_progress();
    let mut indices = BTreeMap::new();
    for (key, from_ns) in wanted {
        let index = past.index(feed, vault, key, (from_ns, now_ns)).await;
        indices.insert(key, index);
    }
    for (id, key) in index_of {
        if let Some(share) = past.shares.get_mut(&id) {
            share.index = indices[&key].clone();
        }
    }
    past
}

impl Past {
    /// The bars of `id`, none when there are not even saved ones.
    pub(in crate::cli) async fn load(
        &mut self,
        feed: &dyn MarketFeed,
        vault: &Vault,
        id: &InstrumentId,
        (from_ns, now_ns): (i64, i64),
    ) -> Vec<Bar> {
        // The notes on each download would hide the count, and what matters of the others is kept.
        let report = ForSignal::new(true);
        let range = (Some(from_ns), Some(now_ns));
        let loaded = load_with_lead(feed, vault, id, KIND, range, 0, &report).await;
        let noted = report.into_noted();
        let why = match &loaded {
            Ok(_) => noted.stale,
            Err(e) => Some(plain_error(id, e)),
        };
        if let Some(why) = why {
            self.not_updated.push((id.clone(), why));
        }
        let mut bars = loaded.unwrap_or_default();
        // The last price of a session can still differ from its close, and a score must not change.
        bars.retain(|bar| is_finished(bar, now_ns) && noted.unofficial.as_ref() != Some(bar));
        bars
    }

    /// The index `symbol`, the one with dividends when they are known for the shares and it has all days.
    async fn index(
        &mut self,
        feed: &dyn MarketFeed,
        vault: &Vault,
        (symbol, with_dividends): (&'static str, bool),
        range: (i64, i64),
    ) -> Option<Vec<Bar>> {
        let failed = self.not_updated.len();
        let id: InstrumentId = symbol.parse().ok()?;
        let plain = self.load(feed, vault, &id, range).await;
        let better = total_return_index(symbol).filter(|_| with_dividends);
        if let Some(better) = better.and_then(|symbol| symbol.parse::<InstrumentId>().ok()) {
            let days = |bars: &[Bar]| -> Vec<i64> {
                let days = bars.iter().map(|bar| bar.open_ts_ns.div_euclid(DAY_NS));
                days.collect()
            };
            let kept = self.not_updated.len();
            let bars = self.load(feed, vault, &better, range).await;
            if !bars.is_empty() && days(&bars) == days(&plain) {
                self.indices.insert(better);
                return Some(bars);
            }
            // The other one is used, so its own failure says enough.
            self.not_updated.truncate(kept);
        }
        if plain.is_empty() {
            if self.not_updated.len() == failed {
                self.not_updated
                    .push((id, "it has no prices for these days".into()));
            }
            return None;
        }
        self.indices.insert(id);
        Some(plain)
    }
}
