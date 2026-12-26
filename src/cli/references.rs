//! Prices of the symbols that strategy rules look at without trading them.

use crate::cli::error::bail_invalid;
use crate::cli::history;
use anyhow::{Context, Result, bail};
use stockwise_engine::{TomlStrategySpec, lead_bars};
use stockwise_types::{Bar, InstrumentId, MarketEvent};
use stockwise_vault::{SegmentKind, Vault};
use stockwise_venues::MarketFeed;

/// A symbol whose last bar is older than this at the end of a test has stopped or is not up to date.
const OLD_NS: i64 = 10 * history::DAY_NS;

fn name(id: &InstrumentId) -> String {
    id.to_string().trim_start_matches("AUTO:").to_string()
}

/// Load what the rules of `spec` look at for a test over `events`, with enough earlier bars to get
/// their indicators ready. Returns the last bars that have no official close yet, and what the user
/// should know. The prices always come from the feed of the symbol, not from exchange files.
pub(super) async fn load(
    spec: TomlStrategySpec,
    feed: &dyn MarketFeed,
    vault: &Vault,
    kind: SegmentKind,
    events: &[MarketEvent],
) -> Result<(TomlStrategySpec, Vec<Bar>, Vec<String>)> {
    let symbols = spec.reference_symbols()?;
    let (mut all, mut unofficial, mut warnings) = (Vec::new(), Vec::new(), Vec::new());
    let opens = events.iter().filter_map(|event| match event {
        MarketEvent::Bar(bar) => Some(bar.open_ts_ns),
        _ => None,
    });
    let (Some(from), Some(end)) = (opens.min(), events.iter().map(MarketEvent::ts_ns).max()) else {
        return Ok((spec, unofficial, warnings));
    };
    let warmup = spec.reference_warmup_bars();
    let lead_ns = history::warmup_lead_ns(lead_bars(warmup), kind);
    for id in &symbols {
        let (bars, late) =
            history::load_from(None, feed, vault, id, kind, Some(from), Some(end), lead_ns)
                .await
                .with_context(|| format!("no prices for {}, which the rules look at", name(id)))?;
        let Some(last) = bars.last() else {
            bail!("no prices for {}, which the rules look at", name(id));
        };
        let ready = bars.iter().filter(|b| b.close_ts_ns < from).count();
        if ready < warmup {
            warnings.push(format!(
                "the rules need {warmup} bars of {} and it has {ready} from before the test, so \
                 conditions on it are false at first",
                name(id)
            ));
        }
        if end - last.close_ts_ns > OLD_NS {
            warnings.push(format!(
                "the last price of {} is from {}, and the rules use it until the end of the test",
                name(id),
                history::day_of(last.open_ts_ns)
            ));
        }
        unofficial.extend(late);
        all.extend(bars);
    }
    let spec = if symbols.is_empty() {
        spec
    } else {
        spec.with_references(all)
    };
    Ok((spec, unofficial, warnings))
}

/// Refuse a symbol whose bars `run` cannot follow.
pub(super) fn ensure_followable(id: &InstrumentId) -> Result<()> {
    if !super::exchange_time::hours_known(id) {
        bail_invalid!(
            "the rules look at {}, and `run` does not know the trading days and hours of its exchange; `backtest` works with it",
            name(id)
        );
    }
    Ok(stockwise_venues::ensure_supported(id)?)
}
