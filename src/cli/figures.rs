//! What the rules of a strategy file know of a company besides its prices.

use anyhow::Result;
use stockwise_engine::{Figures, ShareFigures, TomlStrategySpec};
use stockwise_types::{Bar, InstrumentId};
use stockwise_vault::{SegmentKind, Vault};
use stockwise_venues::history::saved_dividends;

/// Give `spec` the figures it looks at, for `shares` with all their bars and the vault these are from. Also returns
/// the symbols whose figures are not known.
pub(super) fn load<'a>(
    spec: TomlStrategySpec,
    kind: SegmentKind,
    shares: impl Iterator<Item = (&'a InstrumentId, &'a [Bar], &'a Vault)>,
) -> Result<(TomlStrategySpec, Vec<InstrumentId>)> {
    if !spec.looks_at_figures()? {
        return Ok((spec, Vec::new()));
    }
    let (mut figures, mut unknown) = (Figures::default(), Vec::new());
    for (id, bars, vault) in shares {
        // Nobody gets a dividend of these.
        if id.is_crypto_pair() || id.symbol().starts_with('^') {
            continue;
        }
        let (paid, complete) = saved_dividends(vault, id, kind, bars)?;
        let first = bars.first().filter(|_| complete);
        let known = first.map(|bar| ShareFigures::with_dividends(bar.open_ts_ns, &paid));
        if known.is_none() {
            unknown.push(id.clone());
        }
        let known = known.unwrap_or_else(ShareFigures::without_dividends);
        figures.insert(id.canonical(), known);
    }
    Ok((spec.with_figures(figures), unknown))
}
