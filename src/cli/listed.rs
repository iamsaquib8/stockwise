//! Orders in shares whose currency only the price feed knows, and what happens when the feed
//! changes its mind.

use crate::cli::config::WorkspaceConfig;
use crate::cli::error::{bail_invalid, bail_rejected};
use crate::cli::{OutputFormat, paper, symbols};
use anyhow::{Context, Result};
use stockwise_engine::{PaperBackplane, QuoteDate};
use stockwise_types::{InstrumentId, OrderType, Tick};
use stockwise_vault::Vault;
use stockwise_venues::{KeylessRouter, MarketFeed, VenueError, ensure_supported, with_currency};

/// `id` with what the feed quotes it in. For an exit (`reduces`) from a share that is gone, with
/// what it was booked in.
pub(super) async fn identify(
    feed: &dyn MarketFeed,
    id: &InstrumentId,
    account: Option<&PaperBackplane>,
    reduces: bool,
) -> Result<InstrumentId> {
    match with_currency(feed, id).await {
        Ok(known) => Ok(known),
        Err(VenueError::NotFound(_)) if reduces => booked_as(account, id),
        Err(e) => Err(anyhow::Error::new(e).context(format!(
            "the currency of {id} is not known, so it cannot be ordered"
        ))),
    }
}

fn booked_as(account: Option<&PaperBackplane>, id: &InstrumentId) -> Result<InstrumentId> {
    let saved = account.map(|a| a.saved_unit(id)).transpose()?.flatten();
    Ok(match saved {
        Some(unit) => id.clone().with_unit(unit),
        // Without what the feed says now.
        None => id.to_string().parse()?,
    })
}

/// The instrument, named as its quote names it, and the quote to judge an order by. When the feed quotes the share in another
/// unit than it was booked in, its price cannot close the holding. A limit order may then do it at
/// the user's own price, like one in a share that is gone; other orders are refused.
pub(super) fn after_change(
    account: &PaperBackplane,
    id: InstrumentId,
    quote: Option<(Tick, QuoteDate)>,
    order_type: OrderType,
    reduces: bool,
    notes: &mut Vec<String>,
) -> Result<(InstrumentId, Option<(Tick, QuoteDate)>)> {
    let Some((tick, _)) = &quote else {
        // Gone since [`identify`] asked, and what the feed said then need not be what it is booked in.
        let id = match account.currency_conflict(&id)? {
            Some(_) => booked_as(Some(account), &id)?,
            None => id,
        };
        return Ok((id, quote));
    };
    // Also where the symbol names a currency: the feed may say another one.
    let quoted = tick.instrument.clone();
    let Some(why) = account.currency_conflict(&quoted)? else {
        return Ok((quoted, quote));
    };
    if !reduces || !matches!(order_type, OrderType::Limit { .. }) {
        bail_rejected!("{why}");
    }
    notes.push(format!(
        "the price feed quotes {id} in another unit than it was booked in. This closes it at the price you gave, which no market confirms"
    ));
    Ok((booked_as(Some(account), &id)?, None))
}

/// Execute `stockwise order currency`.
pub(super) async fn accept(
    cfg: &WorkspaceConfig,
    symbol: &str,
    code: &str,
    format: OutputFormat,
) -> Result<()> {
    let id: InstrumentId = symbol
        .parse()
        .with_context(|| format!("invalid symbol `{symbol}`"))?;
    ensure_supported(&id)?;
    let feed = KeylessRouter::new()?;
    let quote = feed.fetch_quote(&id).await;
    let known = symbols::suggest(&id, quote).await?.instrument;
    let Some(unit) = known.unit() else {
        bail_invalid!("the price feed does not say which currency {id} is quoted in");
    };
    if code.trim() != unit.code() {
        bail_invalid!("the price feed quotes {id} in {unit}, not in `{code}`; nothing was changed");
    }
    // The account first: it refuses while something is held.
    paper::open_account(cfg)?.accept_unit(&known)?;
    let mut detail = format!(
        "{id} is booked in {} from now on; the price feed quotes it in {unit}",
        unit.currency()
    );
    let vault_dir = paper::vault_dir();
    if vault_dir.exists()
        && let Some(aside) = Vault::open(&vault_dir)?.set_aside_changed(&known)?
    {
        detail.push_str(&format!(
            ". Its saved prices are in {} now, and new ones are downloaded when they are needed",
            aside.display()
        ));
    }
    crate::cli::emit_status(
        format,
        &crate::cli::CommandStatus {
            command: "order",
            status: "ok",
            mode: "paper".into(),
            detail,
            symbols: vec![id.to_string()],
        },
    )
}
