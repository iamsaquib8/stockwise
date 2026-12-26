//! Prices of the symbols that strategy rules look at without trading them.

use crate::cli::error::bail_invalid;
use crate::cli::history;
use anyhow::{Context, Result};
use stockwise_engine::TomlStrategySpec;
use stockwise_types::{Bar, InstrumentId, MarketEvent};
use stockwise_vault::{SegmentKind, Vault};
use stockwise_venues::MarketFeed;
use stockwise_venues::references::{Needed, name, no_prices_text};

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
    let Some(needed) = Needed::new(&spec, kind, events).filter(|_| !symbols.is_empty()) else {
        return Ok((spec, unofficial, warnings));
    };
    let (from, end) = (Some(needed.from), Some(needed.end));
    for id in &symbols {
        let (bars, late) =
            history::load_from(None, feed, vault, id, kind, from, end, needed.lead_ns)
                .await
                .with_context(|| no_prices_text(id))?;
        warnings.extend(needed.check(id, &bars)?);
        unofficial.extend(late);
        all.extend(bars);
    }
    Ok((spec.with_references(all), unofficial, warnings))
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
