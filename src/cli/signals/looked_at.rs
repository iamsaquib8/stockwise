//! Prices of the symbols that a rule looks at without trading them, such as a market index.
//!
//! They are the ones that `backtest` loads for the same days of the share, so that both decide alike. An update
//! that failed is no answer here, see [`super::prices`].

use super::prices::{ForSignal, KIND, Loaded, is_finished, is_weekend, plain_error, start_of_day};
use crate::cli::exchange_time::local_date;
use chrono::{Datelike, NaiveDate};
use stockwise_bus::hours::session_ns;
use stockwise_engine::TomlStrategySpec;
use stockwise_types::{Bar, InstrumentId, MarketEvent};
use stockwise_vault::Vault;
use stockwise_venues::MarketFeed;
use stockwise_venues::history::{load_with_lead, unofficial_text};
use stockwise_venues::references::{Needed, name};

/// One symbol that the rule looks at.
struct Series {
    id: InstrumentId,
    bars: Vec<Bar>,
    /// What the user should know about its prices.
    notes: Vec<String>,
    /// Whether they are from the second source.
    instead: bool,
}

/// The prices of all symbols that the rule looks at, or why one has none.
pub(super) struct LookedAt(Result<Vec<Series>, String>);

/// What the rule needs for one share.
pub(super) struct Ready {
    /// Bars of all symbols that it looks at.
    pub bars: Vec<Bar>,
    /// What the user should know.
    pub warnings: Vec<String>,
    /// Whether some of the prices may not be kept, because they are from the second source.
    pub instead: bool,
}

/// What a test of `share` from `from_ns` on needs of the other symbols, as [`crate::cli::references`] has it.
fn needed(spec: &TomlStrategySpec, share: &Loaded, from_ns: i64) -> Option<Needed> {
    let start_ns = start_of_day(&share.id, from_ns);
    let first = share.bars.iter().find(|bar| bar.open_ts_ns >= start_ns);
    let ends = first.into_iter().chain(share.bars.last());
    let ends: Vec<_> = ends.cloned().map(MarketEvent::Bar).collect();
    Needed::new(spec, KIND, &ends)
}

/// Load them once, for the longest period of `shares`.
pub(super) async fn load(
    feed: &dyn MarketFeed,
    vault: &Vault,
    spec: &TomlStrategySpec,
    shares: &[(InstrumentId, Result<Loaded, String>)],
    from_ns: i64,
    now_ns: i64,
) -> LookedAt {
    let ids = match spec.reference_symbols() {
        Ok(ids) => ids,
        Err(e) => return LookedAt(Err(e.to_string())),
    };
    let loaded = shares.iter().filter_map(|(_, share)| share.as_ref().ok());
    let periods: Vec<_> = loaded.filter_map(|s| needed(spec, s, from_ns)).collect();
    let (from, end) = (
        periods.iter().map(|n| n.from).min(),
        periods.iter().map(|n| n.end).max(),
    );
    let Some(lead_ns) = periods.first().map(|n| n.lead_ns) else {
        return LookedAt(Ok(Vec::new()));
    };
    let mut all = Vec::with_capacity(ids.len());
    for id in ids {
        let report = ForSignal::new(false);
        let loaded = load_with_lead(feed, vault, &id, KIND, (from, end), lead_ns, &report).await;
        let noted = report.into_noted();
        let failed = match (&loaded, &noted.stale) {
            (Err(e), _) => format!("could not be loaded: {}", plain_error(&id, e)),
            (Ok(_), Some(why)) => format!("could not be updated: {why}"),
            (Ok(_), None) => String::new(),
        };
        if !failed.is_empty() {
            let why = format!("the rules look at {}, and its prices {failed}", name(&id));
            return LookedAt(Err(why));
        }
        let mut bars = loaded.unwrap_or_default();
        bars.retain(|bar| is_finished(bar, now_ns));
        let last = noted.unofficial.filter(|bar| bars.last() == Some(bar));
        let notes = last.iter().map(unofficial_text);
        all.push(Series {
            notes: notes
                .chain(noted.instead.iter().map(|instead| instead.text()))
                .collect(),
            instead: noted.instead.is_some(),
            id,
            bars,
        });
    }
    LookedAt(Ok(all))
}

impl LookedAt {
    /// The bars for a test of `share` from `from_ns` on. `Err` is the reason for NO ANSWER.
    pub(super) fn ready(
        &self,
        spec: &TomlStrategySpec,
        share: &Loaded,
        from_ns: i64,
    ) -> Result<Ready, String> {
        let all = self.0.as_ref().map_err(Clone::clone)?;
        let (mut bars, mut warnings) = (Vec::new(), Vec::new());
        if let Some(needed) = needed(spec, share, from_ns).filter(|_| !all.is_empty()) {
            for series in all {
                // Those that a check of this share alone has, so that a list changes no answer.
                let days = needed.from.saturating_sub(needed.lead_ns)..=needed.end;
                let own = series.bars.iter().filter(|b| days.contains(&b.open_ts_ns));
                let own: Vec<Bar> = own.cloned().collect();
                let about = needed.check(&series.id, &own);
                warnings.extend(about.map_err(|e| e.to_string())?);
                warnings.extend(series.notes.clone());
                warnings.extend(no_bar(&series.id, &own, share));
                bars.extend(own);
            }
        }
        Ok(Ready {
            bars,
            warnings,
            instead: all.iter().any(|series| series.instead),
        })
    }
}

/// Say so when `id` has no bar for the last day of `share`, because then its last value before that counts, as in a
/// backtest.
fn no_bar(id: &InstrumentId, bars: &[Bar], share: &Loaded) -> Option<String> {
    let last = share.bars.last()?;
    let used = bars
        .iter()
        .rfind(|bar| bar.close_ts_ns <= last.close_ts_ns)?;
    let used = local_date(id, used.open_ts_ns);
    let day = last_session(id, &share.id, last)?;
    (used < day).then(|| {
        format!(
            "{} has no price for {}, so the rule uses the one of {}, as a backtest does",
            name(id),
            super::prices::day_text(day),
            super::prices::day_text(used)
        )
    })
}

/// The day of the last session of `id` that should be over when `bar` of `share` ends: the same day on the same
/// exchange, and the day before where trading begins later.
fn last_session(id: &InstrumentId, share: &InstrumentId, bar: &Bar) -> Option<NaiveDate> {
    let same = (id.is_indian_market() && share.is_indian_market())
        || (id.is_us_listing() && share.is_us_listing());
    if same {
        return Some(local_date(share, bar.open_ts_ns));
    }
    let over = |day: &NaiveDate| {
        let days = i64::from(day.num_days_from_ce() - 719_163);
        !is_weekend(*day)
            && session_ns(id, days).is_some_and(|session| session.end <= bar.close_ts_ns)
    };
    let today = local_date(id, bar.close_ts_ns);
    today.iter_days().rev().take(5).find(over)
}
