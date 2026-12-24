//! Asking the price feed for the currency of a listing whose symbol does not settle it.

use crate::history::Reporter;
use crate::{History, MarketFeed, VenueError};
use stockwise_types::InstrumentId;
use stockwise_vault::Vault;

/// `id`, and for a listing such as `VOD.L` or `MC.PA` with what the feed quotes it in. Everything
/// that books, sizes or adds up money needs the currency first, and must refuse the listing when
/// this fails.
pub async fn with_currency(
    feed: &dyn MarketFeed,
    id: &InstrumentId,
) -> Result<InstrumentId, VenueError> {
    if !id.currency_from_feed() || id.unit().is_some() {
        return Ok(id.clone());
    }
    let quoted = feed.fetch_quote(id).await?.instrument;
    Ok(match quoted.unit() {
        Some(unit) => id.clone().with_unit(unit),
        None => id.clone(),
    })
}

/// Save in `vault` what the feed quotes `id` in, unless that is known or not needed. Its saved
/// prices cannot be read before.
pub(crate) async fn learn_unit(
    feed: &dyn MarketFeed,
    vault: &Vault,
    id: &InstrumentId,
    report: &dyn Reporter,
) -> anyhow::Result<()> {
    if !id.currency_from_feed() || vault.unit(id)?.is_some() {
        return Ok(());
    }
    let known = with_currency(feed, id).await.map_err(|e| {
        let hint = report.hint(id, &e);
        anyhow::Error::new(e).context(format!(
            "the currency of {id} is not known, because its price could not be fetched{hint}"
        ))
    })?;
    vault.learn_unit(&known)?;
    Ok(())
}

/// Whether the feed quotes `page` in the unit the saved prices of `id` are in. An error when it is
/// another currency altogether, so that nothing saved is compared with them or replaced.
pub(crate) fn keeps_unit(vault: &Vault, id: &InstrumentId, page: &History) -> anyhow::Result<bool> {
    // A page can have nothing but a day without its official close.
    let first = page.bars.first().or(page.unofficial.as_ref());
    let Some(said) = first.map(|b| &b.instrument) else {
        return Ok(true);
    };
    let saved = vault.unit(id)?;
    vault.learn_unit(said)?;
    Ok(saved.is_none() || said.unit().is_none() || saved == said.unit())
}
