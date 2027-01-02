//! The paper account on the command line: `order buy|sell|cancel|status|positions`, and the
//! waiting orders that these commands and `run` fill.

use crate::cli::config::WorkspaceConfig;
use crate::cli::error::{CliError, bail_invalid, bail_rejected};
use crate::cli::orders::{When, open_order_lines, short_note};
use crate::cli::{OrderPreview, OutputFormat, account, csv_escape, listed, output, symbols};
use anyhow::{Context, Result};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use stockwise_bus::{Clock, WallClock};
use stockwise_engine::fill::{order_type_of, stop_mistake};
use stockwise_engine::{
    CostModel, EngineError, OpenOrder, OrderNote, PaperBackplane, QuoteDate, clean_note,
};
use stockwise_mcp::{McpContext, Order, Outcome, ScratchLedger};
use stockwise_types::{
    Currency, ExecutionEvent, Fill, InstrumentId, Money, OrderIntent, OrderType, Position, Price,
    Qty, RiskLimits, Side, SplitRatio, Tick, TimeInForce,
};
pub(super) use stockwise_venues::risk::only_reduces;
use stockwise_venues::{
    KeylessRouter, MarketFeed, VenueError, ensure_bookable, ensure_supported, waiting,
};

/// The database of the paper account in use. Files that belong to all accounts go by [`account::shared`].
pub(super) fn db_path() -> PathBuf {
    account::path()
}

/// The folder of the saved prices. Tests get one beside their account, for the same reason.
pub(super) fn vault_dir() -> PathBuf {
    #[cfg(test)]
    return account::shared("vault");
    #[cfg(not(test))]
    stockwise_vault::Vault::default_dir()
}

pub(super) fn open_account(cfg: &WorkspaceConfig) -> Result<PaperBackplane> {
    open_account_at(&db_path(), cfg)
}

/// The account as it is now, for a view that must not create or change it, and its cash. Without an
/// account that is what a new one starts with.
pub(super) fn look_at_account(cfg: &WorkspaceConfig) -> Result<(PaperBackplane, Vec<Money>)> {
    let path = db_path();
    let paper = PaperBackplane::look(&path)
        .with_context(|| format!("failed to read paper ledger at {}", path.display()))?;
    let paper = paper.map_or_else(PaperBackplane::open_in_memory, Ok)?;
    let mut cash = paper.cash_balances()?;
    if cash.is_empty() {
        cash.push(cfg.starting_cash.of(cfg.currency));
    }
    Ok((paper, cash))
}

pub(super) fn open_account_at(path: &Path, cfg: &WorkspaceConfig) -> Result<PaperBackplane> {
    let mut paper = PaperBackplane::open(path)
        .with_context(|| format!("failed to open paper ledger at {}", path.display()))?;
    paper.set_starting_cash(cfg.starting_cash.clone());
    start_with_cash(&mut paper, cfg.currency)?;
    Ok(paper)
}

/// Give a new account its starting cash. Another program can do so at the same moment, and the cash must be
/// there once.
fn start_with_cash(paper: &mut PaperBackplane, default_currency: Currency) -> Result<()> {
    if paper.cash_balances()?.is_empty() {
        paper.begin_currency(default_currency)?;
    }
    Ok(())
}

pub(super) fn new_order_id(prefix: &str) -> String {
    format!("{prefix}-{}", WallClock::new().now_ns())
}

/// Signed units of `id` among `positions`.
fn held_qty(positions: &[Position], id: &InstrumentId) -> Decimal {
    let held = positions.iter().find(|p| p.instrument == *id);
    held.map_or(Decimal::ZERO, Position::net_qty)
}

/// What waiting sells of `id` add up to.
fn waiting_sells(orders: &[OpenOrder], id: &InstrumentId) -> Decimal {
    let sells = orders
        .iter()
        .filter(|o| o.side == Side::Sell && o.instrument == *id);
    sells.map(|o| o.qty.as_decimal()).sum()
}

/// Value every holding in `currency` that `marks` lacks at what it cost.
pub(super) fn mark_at_cost(
    positions: &[Position],
    currency: Currency,
    marks: &mut BTreeMap<InstrumentId, Price>,
) {
    for p in positions.iter().filter(|p| p.currency == currency) {
        if let Some(cost) = waiting::average_cost(p) {
            marks.entry(p.instrument.clone()).or_insert(cost);
        }
    }
}

fn warn(notes: &[String]) {
    for note in notes {
        eprintln!("warning: {note}");
    }
}

/// [`waiting::catch_up`] for a command, telling the user on stderr what happened to earlier orders.
/// Returns when it looked.
async fn refresh(
    feed: &dyn MarketFeed,
    paper: &mut PaperBackplane,
    limits: &RiskLimits,
) -> Result<i64> {
    let mut notes = Vec::new();
    let now_ns = WallClock::new().now_ns();
    let events = waiting::catch_up(feed, paper, |_| limits.into(), now_ns, &mut notes).await?;
    warn(&notes);
    for event in events {
        eprintln!("note: waiting order {}", event_line(&event));
    }
    Ok(now_ns)
}

/// What `order` does with the account before it sends an order in `id`. An error means that the quantity
/// may be for another number of shares than are held. `before` is the last split of `id` when the command
/// first read the account.
async fn settle_first(
    feed: &dyn MarketFeed,
    paper: &mut PaperBackplane,
    limits: &RiskLimits,
    id: &InstrumentId,
    before: Option<(i64, SplitRatio)>,
) -> Result<()> {
    let looked_ns = refresh(feed, paper, limits).await?;
    if let Some(why) = waiting::split_unknown(paper, id, looked_ns)? {
        bail_rejected!("{why}");
    }
    if let Some(what) = waiting::split_just_booked(paper, id, before)? {
        bail_rejected!("{what}. The order was not sent: check its quantity and send it again");
    }
    // Another program can still book one until the order is placed.
    paper.expect_split(id, before);
    Ok(())
}

/// The market price an order is judged by. Always a live quote, so that a limit order cannot pass
/// off its own limit as market data and fill at it.
///
/// `None` only for a limit order that closes a holding whose symbol is gone from the venue: that
/// one is booked at the user's own price, and `notes` says so.
async fn market_price(
    feed: &dyn MarketFeed,
    id: &InstrumentId,
    order_type: OrderType,
    reduces: bool,
    now_ns: i64,
    notes: &mut Vec<String>,
) -> Result<Option<(Tick, QuoteDate)>> {
    let error = match waiting::fetch_dated_quote(feed, id, now_ns).await {
        Ok(quote) => return Ok(Some(quote)),
        Err(error) => error,
    };
    let gone = reduces && matches!(error, VenueError::NotFound(_));
    if gone && matches!(order_type, OrderType::Limit { .. }) {
        notes.push(format!(
            "{id} has no market price any more. This closes it at the price you gave, which no market confirms"
        ));
        return Ok(None);
    }
    let error =
        anyhow::Error::new(error).context(format!("failed to fetch live reference price for {id}"));
    Err(if gone {
        error.context(format!(
            "{id} has no market price any more; to close it at a price of your own, add --limit. If it has a new symbol, `stockwise order rename` moves it there"
        ))
    } else {
        error
    })
}

/// Refuse a price of the user's own that is far better than any known one: most likely a slip, and
/// it would book money that nobody paid.
fn check_own_price(
    paper: &PaperBackplane,
    held: &[Position],
    id: &InstrumentId,
    side: Side,
    price: Price,
) -> Result<()> {
    let cost = held.iter().find(|p| p.instrument == *id);
    let cost = cost.and_then(waiting::average_cost);
    let known = cost.into_iter().chain(paper.last_seen_price(id)?);
    let known = known.map(|p| p.as_decimal());
    let two = dec!(2);
    match side {
        Side::Sell => {
            if let Some(high) = known.max()
                && price.as_decimal() / two > high
            {
                bail_rejected!(
                    "{price} is more than twice {high}, the higher of what {id} cost and its last known price; check the price (up to {} is accepted)",
                    high * two
                );
            }
        }
        Side::Buy => {
            if let Some(low) = known.min()
                && price.as_decimal() < low / two
            {
                bail_rejected!(
                    "{price} is less than half of {low}, the lower of what {id} was sold for and its last known price; check the price (down to {} is accepted)",
                    low / two
                );
            }
        }
    }
    Ok(())
}

/// Send `intent` to the account with the `quote` that [`market_price`] gave for it.
async fn submit(
    feed: &dyn MarketFeed,
    paper: &mut PaperBackplane,
    cfg: &WorkspaceConfig,
    intent: &OrderIntent,
    cost_model: &CostModel,
    quote: Option<(Tick, QuoteDate)>,
    notes: &mut Vec<String>,
) -> Result<ExecutionEvent> {
    let OrderIntent::Submit {
        instrument: id,
        side,
        qty,
        order_type,
        ..
    } = intent
    else {
        bail_invalid!("only a new order can be sent");
    };
    let held = paper.positions()?;
    let reduces = only_reduces(paper, id, *side, *qty)?;
    let mut quotes = waiting::Quotes::default();
    let reference = match (&quote, order_type) {
        (Some((tick, date)), _) => {
            quotes.insert(tick, *date);
            tick.last
        }
        (None, OrderType::Limit { price }) if reduces => {
            check_own_price(paper, &held, id, *side, *price)?;
            quotes.prices.insert(id.clone(), *price);
            *price
        }
        _ => bail_rejected!("{id} has no market price, and this order would not only close it"),
    };
    let currency = id.booking_currency(*side, *qty, &held, cfg.currency);
    if !paper.begin_currency(currency)? {
        notes.extend(paper.starting_cash_note(currency)?);
    }
    if reduces {
        // The risk checks do not value the other holdings for an exit, so they must not block it.
        mark_at_cost(&held, currency, &mut quotes.prices);
    } else {
        let now_ns = WallClock::new().now_ns();
        waiting::fetch_marks(feed, &held, currency, now_ns, &mut quotes, notes).await?;
    }
    quotes.date_in(paper);
    paper.use_free_ids();
    let event = paper.execute_order_with_marks(
        intent,
        reference,
        currency,
        cost_model,
        &cfg.risk,
        &quotes.prices,
    )?;
    if *side == Side::Buy && !matches!(event, ExecutionEvent::Rejected { .. }) {
        notes.extend(cost_model.assumption().map(String::from));
    }
    if let (ExecutionEvent::Accepted { .. }, Some((tick, date))) = (&event, &quote) {
        notes.extend(waiting::closed_note(tick, date, WallClock::new().now_ns()));
    }
    Ok(event)
}

/// [`preview`] for an exit whose symbol is gone, which the AI tools do not close at a price of the
/// user's own. `None` when the order has a market price or is no exit.
async fn preview_own_price(
    ctx: &McpContext,
    order: &Order,
) -> Result<Option<(Outcome, Vec<String>)>> {
    let (id, side, qty) = (&order.instrument, order.side, order.qty);
    let (Some(feed), true) = (&ctx.router, ctx.paper_db_path.exists()) else {
        return Ok(None);
    };
    let copy = ScratchLedger::of(&ctx.paper_db_path)?;
    let mut paper = PaperBackplane::open(&copy.path())?;
    if !only_reduces(&paper, id, side, qty)? {
        return Ok(None);
    }
    let order_type = order.order_type();
    let (now_ns, mut notes) = (WallClock::new().now_ns(), Vec::new());
    let quote = market_price(feed, id, order_type, true, now_ns, &mut notes).await?;
    let (id, quote) =
        listed::after_change(&paper, id.clone(), quote, order_type, true, &mut notes)?;
    let id = &id;
    let (None, Some(reference_price)) = (quote, order.limit) else {
        return Ok(None);
    };
    let cfg = WorkspaceConfig {
        risk: ctx.risk_limits,
        currency: ctx.default_currency,
        ..WorkspaceConfig::default()
    };
    // As the real order does first. What it says about other orders is not about this one.
    let limits = |_: &mut Vec<String>| (&cfg.risk).into();
    let before = paper.last_split(id)?;
    let settled = waiting::catch_up(feed, &mut paper, limits, now_ns, &mut Vec::new()).await?;
    if let Some(why) = waiting::split_unknown(&paper, id, now_ns)? {
        bail_rejected!("{why}");
    }
    let split = waiting::split_just_booked(&paper, id, before)?;
    notes.extend(split.map(|what| format!("{what}. {}", stockwise_mcp::SPLIT_IN_PREVIEW)));
    let currency = id.booking_currency(side, qty, &paper.positions()?, cfg.currency);
    let intent = OrderIntent::Submit {
        client_order_id: order.client_order_id.clone(),
        instrument: id.clone(),
        side,
        qty,
        order_type,
        tif: TimeInForce::Day,
    };
    let costs = &order.cost_model;
    let event = submit(feed, &mut paper, &cfg, &intent, costs, None, &mut notes).await?;
    let outcome = Outcome {
        reference_price,
        currency,
        cost_model: costs.clone(),
        verdict: Ok(event),
        settled,
    };
    Ok(Some((outcome, notes)))
}

/// What `order` would do, found out on a copy of the account that is thrown away.
pub(super) async fn preview(ctx: &McpContext, order: &Order) -> Result<OrderPreview> {
    let (outcome, notes) = match preview_own_price(ctx, order).await? {
        Some(found) => found,
        None => stockwise_mcp::preview_order(ctx, order).await?,
    };
    warn(&notes);
    match outcome.verdict {
        Ok(ExecutionEvent::Rejected { reason, .. }) => bail_rejected!("order rejected: {reason}"),
        Err(why) => bail_rejected!("order rejected: {why}"),
        Ok(_) => {}
    }
    let (id, qty) = (&order.instrument, order.qty.as_decimal());
    // A stop trades once the price is there.
    let price = (order.limit.or(order.stop)).unwrap_or(outcome.reference_price);
    let costs = outcome.cost_model.estimate_order(
        order.side,
        price,
        order.qty,
        outcome.currency,
        order.limit.is_none(),
    );
    let notional = qty.checked_mul(price.as_decimal());
    let (Some(costs), Some(notional)) = (costs, notional) else {
        bail_invalid!("cannot estimate the cost of {qty} {id}: quantity out of range");
    };
    Ok(OrderPreview {
        side: if order.side == Side::Buy {
            "buy"
        } else {
            "sell"
        }
        .into(),
        symbol: id.to_string(),
        qty: qty.to_string(),
        limit: match order.stop {
            Some(_) => order.limit.map(|limit| limit.to_string()),
            None => Some(price.to_string()),
        },
        stop: order.stop.map(|stop| stop.to_string()),
        estimated_notional: Some(notional.to_string()),
        status: "validated".into(),
        dry_run: true,
        costs: Some(costs),
    })
}

/// `err` of a [`preview`], with matches when the price feed does not have `id`. The preview gives only
/// text, so the feed is asked again.
async fn explain_preview(
    feed: &dyn MarketFeed,
    id: &InstrumentId,
    err: anyhow::Error,
) -> anyhow::Error {
    if err.downcast_ref::<CliError>().is_some() {
        return err;
    }
    symbols::explained_by_asking(feed, id, err).await
}

/// Execute `stockwise order buy|sell` against the paper account.
#[allow(clippy::too_many_arguments)]
pub async fn order(
    cfg: &WorkspaceConfig,
    side: Side,
    symbol_raw: &str,
    qty_raw: &str,
    terms: Terms<'_>,
    dry_run: bool,
    intraday: bool,
    format: OutputFormat,
) -> Result<()> {
    let (feed, path) = (KeylessRouter::new()?, db_path());
    order_at(
        feed, path, cfg, side, symbol_raw, qty_raw, terms, dry_run, intraday, format,
    )
    .await?;
    Ok(())
}

/// The prices of an order and the note on it, as typed.
#[derive(Debug, Clone, Copy, Default)]
pub struct Terms<'a> {
    pub limit: Option<&'a str>,
    pub stop: Option<&'a str>,
    pub note: Option<&'a str>,
}

impl Terms<'_> {
    /// The limit and the stop.
    fn prices(self) -> Result<[Option<Price>; 2]> {
        let read = |what: &str, raw: Option<&str>| {
            raw.map(|raw| -> Result<Price> {
                let price = Decimal::from_str(raw.trim())
                    .with_context(|| format!("invalid {what} price `{raw}`"))?;
                Ok(Price::try_new(price)?)
            })
            .transpose()
        };
        Ok([read("limit", self.limit)?, read("stop", self.stop)?])
    }
}

/// What a dry run has printed.
#[derive(Debug)]
pub(super) struct Shown {
    pub(super) preview: OrderPreview,
    /// Below it, on stderr.
    pub(super) notes: Vec<String>,
}

/// [`order_at`] without a stop and a note.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) async fn order_on(
    feed: KeylessRouter,
    path: PathBuf,
    cfg: &WorkspaceConfig,
    side: Side,
    symbol: &str,
    qty: &str,
    limit: Option<&str>,
    dry_run: bool,
    intraday: bool,
    format: OutputFormat,
) -> Result<Option<OrderPreview>> {
    let terms = Terms {
        limit,
        ..Terms::default()
    };
    order_at(
        feed, path, cfg, side, symbol, qty, terms, dry_run, intraday, format,
    )
    .await
    .map(|shown| shown.map(|shown| shown.preview))
}

/// [`order`] with the prices of `feed` and the account at `path`. Returns what a dry run has printed.
#[allow(clippy::too_many_arguments)]
pub(super) async fn order_at(
    feed: KeylessRouter,
    path: PathBuf,
    cfg: &WorkspaceConfig,
    side: Side,
    symbol_raw: &str,
    qty_raw: &str,
    terms: Terms<'_>,
    dry_run: bool,
    intraday: bool,
    format: OutputFormat,
) -> Result<Option<Shown>> {
    if let Err(why) = clean_note(terms.note.unwrap_or_default()) {
        bail_invalid!("{why}");
    }
    symbols::refuse_for_order(symbol_raw)?;
    // Nobody is asked: an order takes only what was typed.
    symbols::settle(&[symbol_raw.to_string()], None).await?;
    symbols::note_listed(symbol_raw);
    let id: InstrumentId = symbol_raw
        .parse()
        .with_context(|| format!("invalid symbol `{symbol_raw}`"))?;
    ensure_supported(&id)?;
    let Some(cost_model) = cfg.charges.for_order(&id, intraday) else {
        bail_invalid!("--intraday applies only to Indian (NSE/BSE) symbols, got {id}");
    };
    let qty_dec = Decimal::from_str(qty_raw.trim())
        .with_context(|| format!("invalid decimal quantity `{qty_raw}`"))?;
    if qty_dec <= Decimal::ZERO {
        bail_invalid!("order quantity must be strictly positive, got {qty_dec}");
    }
    let qty = Qty::new(qty_dec);
    // Read the ledger only if there is one: a dry run must not create it.
    let account = path
        .exists()
        .then(|| PaperBackplane::open(&path))
        .transpose()?;
    let (known_split, held, reduces, selling) = match &account {
        Some(paper) => (
            // Before anything is asked for: the quantity was chosen by now.
            paper.last_split(&id)?,
            paper.positions()?,
            only_reduces(paper, &id, side, qty)?,
            waiting_sells(&paper.open_orders()?, &id),
        ),
        None => (None, Vec::new(), false, Decimal::ZERO),
    };
    let identified = listed::identify(&feed, &id, account.as_ref(), reduces).await;
    let id = symbols::suggest(&id, identified).await?;
    drop(account);
    symbols::suggest(&id, ensure_bookable(&id, side, qty, &held)).await?;
    let [limit, stop] = terms.prices()?;
    let order_type = order_type_of(limit, stop);
    let now_ns = WallClock::new().now_ns();
    if dry_run {
        let ctx = McpContext {
            vault_dir: vault_dir(),
            paper_db_path: path,
            default_currency: cfg.currency,
            starting_cash: cfg.starting_cash.clone(),
            charges: cfg.charges,
            risk_limits: cfg.risk,
            risk_source: None,
            test_log: None,
            allow_short: false,
            max_drawdown_pct: None,
            router: Some(feed),
        };
        let order = Order {
            client_order_id: new_order_id("cli"),
            instrument: id.clone(),
            side,
            qty,
            limit,
            stop,
            cost_model,
        };
        let preview = match preview(&ctx, &order).await {
            Err(err) => {
                return Err(match &ctx.router {
                    Some(feed) if !reduces => explain_preview(feed, &id, err).await,
                    _ => err,
                });
            }
            Ok(preview) => preview,
        };
        let had = held_qty(&held, &id);
        let short = short_note(When::DryRun, side, qty_dec, had, selling, &id);
        let listing = stockwise_venues::symbols::bse_listing_warning(&id, None, intraday);
        let listing = listing.map(|note| format!("note: {note}"));
        let shown = Shown {
            preview,
            notes: short.into_iter().chain(listing).collect(),
        };
        crate::cli::emit_order_preview(format, &shown.preview)?;
        for note in &shown.notes {
            eprintln!("{note}");
        }
        return Ok(Some(shown));
    }

    let mut notes = Vec::new();
    // Only a market order pays for its size.
    let mut cost_model = cost_model;
    if limit.is_none() {
        match waiting::order_size(&feed, &id, now_ns).await {
            Ok(size) => cost_model.size = Some(size),
            Err(why) => notes.push(why),
        }
    }
    let quote = market_price(&feed, &id, order_type, reduces, now_ns, &mut notes).await;
    warn(&notes);
    let quote = match quote {
        Err(err) if !reduces => symbols::suggest(&id, Err(err)).await?,
        quote => quote?,
    };
    let mut paper = open_account_at(&path, cfg)?;
    let mut notes = Vec::new();
    let (id, quote) = listed::after_change(&paper, id, quote, order_type, reduces, &mut notes)?;
    warn(&notes);
    if let Some((tick, _)) = &quote
        && let Some(why) = stop_mistake(order_type, side, tick.last)
    {
        bail_rejected!("{why}");
    }
    settle_first(&feed, &mut paper, &cfg.risk, &id, known_split).await?;
    let held = paper.positions()?;
    ensure_bookable(&id, side, qty, &held)?;
    let selling = waiting_sells(&paper.open_orders()?, &id);
    if let (Some(size), Some((tick, _))) = (&cost_model.size, &quote)
        && let Some(text) = waiting::size_text(
            size,
            tick.last,
            qty,
            id.booking_currency(side, qty, &held, cfg.currency),
        )
    {
        eprintln!("note: {text}");
    }
    let intent = OrderIntent::Submit {
        client_order_id: new_order_id("cli"),
        instrument: id.clone(),
        side,
        qty,
        order_type,
        // A stop protects a holding for longer than a day.
        tif: if stop.is_some() {
            TimeInForce::Gtc
        } else {
            TimeInForce::Day
        },
    };
    let mut notes = Vec::new();
    let event = submit(
        &feed,
        &mut paper,
        cfg,
        &intent,
        &cost_model,
        quote,
        &mut notes,
    )
    .await;
    warn(&notes);
    let event = event?;
    if paper.clock_in_doubt() {
        warn(&[waiting::CLOCK_IN_DOUBT.into()]);
    }
    let when = match event {
        ExecutionEvent::Filled(_) => Some(When::Filled),
        ExecutionEvent::Accepted { .. } => Some(When::Waiting),
        _ => None,
    };
    // The order is there by now, so a note that cannot be saved must not look like a failed order.
    if let (Some(_), Some(note)) = (when, terms.note)
        && let Err(why) = paper.set_note(intent.client_order_id(), note)
    {
        warn(&[format!(
            "the order was placed, but its note was not saved: {why}"
        )]);
    }
    emit_execution_event(format, &event, true)?;
    let had = held_qty(&held, &id);
    if let (Some(When::Waiting), Some(stop)) = (when, stop) {
        let way = match side {
            Side::Buy => "above",
            Side::Sell => "below",
        };
        eprintln!(
            "note: the stop waits until {id} trades at or {way} {stop}, also after today. It is checked while \
             `run` or the desk is on, and with each `order` command"
        );
    }
    if let Some(note) = when.and_then(|w| short_note(w, side, qty_dec, had, selling, &id)) {
        eprintln!("{note}");
    }
    if let ExecutionEvent::Rejected {
        client_order_id,
        reason,
    } = event
    {
        bail_rejected!("order {client_order_id} rejected: {reason}");
    }
    Ok(None)
}

/// Execute `stockwise order cancel`.
pub async fn cancel(cfg: &WorkspaceConfig, order_id: &str, format: OutputFormat) -> Result<()> {
    let mut paper = open_account(cfg)?;
    refresh(&KeylessRouter::new()?, &mut paper, &cfg.risk).await?;
    let event = paper.cancel_order(order_id)?;
    emit_execution_event(format, &event, true)?;
    if let ExecutionEvent::Rejected {
        client_order_id,
        reason,
    } = event
    {
        bail_rejected!("cancel {client_order_id} rejected: {reason}");
    }
    Ok(())
}

/// Execute `stockwise order status`.
pub async fn status(
    cfg: &WorkspaceConfig,
    order_id: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    let mut paper = open_account(cfg)?;
    refresh(&KeylessRouter::new()?, &mut paper, &cfg.risk).await?;
    let fills = paper.recent_fills_filtered(order_id, 25)?;
    let notes = paper.order_notes()?;
    let mut waiting = paper.open_orders()?;
    waiting.retain(|o| order_id.is_none_or(|id| o.client_order_id == id));
    match format {
        OutputFormat::Json => {
            let rows = status_json(&fills, &waiting, &notes)?;
            println!("{}", serde_json::to_string_pretty(&rows)?);
        }
        OutputFormat::Csv => print!("{}", status_csv(&fills, &waiting, &notes)),
        OutputFormat::Human => {
            if fills.is_empty() && waiting.is_empty() {
                println!("no paper fills yet ({})", db_path().display());
            }
            for (line, order) in open_order_lines(&waiting).iter().zip(&waiting) {
                println!("{line}{}", note_lines(&notes, &order.client_order_id));
            }
            for f in &fills {
                println!(
                    "{} {:?} {} {} @ {} (fee {} {}){}",
                    f.client_order_id,
                    f.side,
                    f.fill_qty.as_decimal(),
                    f.instrument,
                    f.fill_price,
                    f.fee.amount,
                    f.fee.currency.code(),
                    note_lines(&notes, &f.client_order_id)
                );
            }
        }
    }
    Ok(())
}

/// What is written down about orders, by their ids.
type Notes = BTreeMap<String, OrderNote>;

/// The note and the reason of an order, each on a line of its own below it.
fn note_lines(notes: &Notes, id: &str) -> String {
    let Some(found) = notes.get(id) else {
        return String::new();
    };
    let line = |what: &str, text: &Option<String>| {
        text.as_ref()
            .map_or_else(String::new, |text| format!("\n    {what}: {text}"))
    };
    line("note", &found.note) + &line("reason", &found.reason)
}

/// Execute `stockwise order note`.
pub(super) fn note(order_id: &str, text: &str, format: OutputFormat) -> Result<()> {
    note_on(&db_path(), order_id, text, format)
}

fn note_on(path: &Path, order_id: &str, text: &str, format: OutputFormat) -> Result<()> {
    if let Err(why) = clean_note(text) {
        bail_invalid!("{why}");
    }
    // Without an account there is no order to write about, and none is made for it.
    if !path.exists() {
        bail_invalid!("there is no paper account yet, so there is no order `{order_id}`");
    }
    let paper = PaperBackplane::open(path)
        .with_context(|| format!("failed to open paper ledger at {}", path.display()))?;
    let saved = match paper.set_note(order_id, text) {
        Err(EngineError::OrderNotFound(id)) => {
            bail_invalid!("there is no paper order `{id}`. `stockwise order status` shows the ids")
        }
        saved => saved?,
    };
    match format {
        OutputFormat::Json => {
            let row = serde_json::json!({ "client_order_id": order_id, "note": saved });
            println!("{}", serde_json::to_string_pretty(&row)?);
        }
        OutputFormat::Csv => println!(
            "client_order_id,note\n{},{}",
            csv_escape(order_id),
            csv_escape(saved.as_deref().unwrap_or_default())
        ),
        OutputFormat::Human => match saved {
            Some(note) => println!("Note on {order_id}: {note}"),
            None => println!("{order_id} has no note now."),
        },
    }
    Ok(())
}

/// Kind, limit price and trigger price of an order.
fn order_terms(order_type: OrderType) -> (&'static str, Option<Price>, Option<Price>) {
    match order_type {
        OrderType::Market => ("market", None, None),
        OrderType::Limit { price } => ("limit", Some(price), None),
        OrderType::Stop { trigger } => ("stop", None, Some(trigger)),
        OrderType::StopLimit { trigger, limit } => ("stop_limit", Some(limit), Some(trigger)),
    }
}

/// `order status --json`: the fills, newest first, then the waiting orders, told apart by `status`.
pub(super) fn status_json(
    fills: &[Fill],
    waiting: &[OpenOrder],
    notes: &Notes,
) -> Result<Vec<serde_json::Value>> {
    let mut rows = Vec::new();
    for f in fills {
        let mut row = serde_json::to_value(f)?;
        row["status"] = "filled".into();
        rows.push(row);
    }
    for o in waiting {
        let (kind, limit, trigger) = order_terms(o.order_type);
        rows.push(serde_json::json!({
            "client_order_id": o.client_order_id,
            "instrument": o.instrument,
            "side": o.side,
            "qty": o.qty,
            "order_type": kind,
            "limit_price": limit,
            "trigger_price": trigger,
            "tif": o.tif,
            "placed_ns": o.placed_ns,
            "by_volume": o.by_volume,
            "status": "waiting",
        }));
    }
    for row in &mut rows {
        let id = row["client_order_id"].as_str().unwrap_or_default();
        let found = notes.get(id).cloned().unwrap_or_default();
        row["note"] = found.note.into();
        row["reason"] = found.reason.into();
    }
    Ok(rows)
}

/// `order status --csv`. Waiting orders leave the fill columns empty.
fn status_csv(fills: &[Fill], waiting: &[OpenOrder], notes: &Notes) -> String {
    let mut out = String::from(
        "client_order_id,venue_order_id,instrument,side,fill_price,fill_qty,fee,ts_ns,status,qty,order_type,limit_price,trigger_price,placed_ns,note,reason\n",
    );
    let written = |id: &str| {
        let found = notes.get(id).cloned().unwrap_or_default();
        [found.note, found.reason].map(|text| csv_escape(&text.unwrap_or_default()))
    };
    for f in fills {
        let [note, reason] = written(&f.client_order_id);
        out.push_str(&format!(
            "{},{},{},{:?},{},{},{},{},filled,,,,,,{note},{reason}\n",
            csv_escape(&f.client_order_id),
            csv_escape(&f.venue_order_id),
            csv_escape(&f.instrument.to_string()),
            f.side,
            f.fill_price,
            f.fill_qty.as_decimal(),
            f.fee.amount,
            f.ts_ns
        ));
    }
    let cell = |p: Option<Price>| p.map(|p| p.to_string()).unwrap_or_default();
    for o in waiting {
        let (kind, limit, trigger) = order_terms(o.order_type);
        let [note, reason] = written(&o.client_order_id);
        out.push_str(&format!(
            "{},,{},{:?},,,,,waiting,{},{kind},{},{},{},{note},{reason}\n",
            csv_escape(&o.client_order_id),
            csv_escape(&o.instrument.to_string()),
            o.side,
            o.qty.as_decimal(),
            cell(limit),
            cell(trigger),
            o.placed_ns
        ));
    }
    out
}

/// Execute `stockwise order positions`.
pub async fn positions(cfg: &WorkspaceConfig, format: OutputFormat) -> Result<()> {
    let mut paper = open_account(cfg)?;
    refresh(&KeylessRouter::new()?, &mut paper, &cfg.risk).await?;
    let positions = paper.positions()?;
    let cash = paper.cash_balances()?;
    match format {
        OutputFormat::Json => {
            let val = output::positions_json(&cash, &positions, cfg.lots.len());
            println!("{}", serde_json::to_string_pretty(&val)?);
        }
        OutputFormat::Csv => print!("{}", output::positions_csv(&positions, &cash)),
        OutputFormat::Human => {
            println!("Paper Cash:");
            for c in &cash {
                println!("  {} {}", c.amount, c.currency.code());
            }
            println!("Paper Positions ({}):", positions.len());
            for p in &positions {
                println!(
                    "  {:<20} qty={} avg={} realized={}",
                    p.instrument,
                    p.net_qty(),
                    p.avg_unit_cost()
                        .map(|d| d.to_string())
                        .unwrap_or_else(|| "-".into()),
                    p.realized_pnl
                );
            }
            if !cfg.lots.is_empty() {
                println!("Declarative Watch Lots (config): {}", cfg.lots.len());
            }
        }
    }
    Ok(())
}

/// One execution event for people.
fn event_line(event: &ExecutionEvent) -> String {
    match event {
        ExecutionEvent::Filled(f) => format!(
            "[FILLED] {} {:?} {} {} @ {} (fee {} {})",
            f.client_order_id,
            f.side,
            f.fill_qty.as_decimal(),
            f.instrument,
            f.fill_price,
            f.fee.amount,
            f.fee.currency.code()
        ),
        ExecutionEvent::Accepted {
            client_order_id,
            venue_order_id,
        } => format!("[ACCEPTED] {client_order_id} -> {venue_order_id}"),
        ExecutionEvent::Cancelled { client_order_id } => format!("[CANCELLED] {client_order_id}"),
        ExecutionEvent::Rejected {
            client_order_id,
            reason,
        } => format!("[REJECTED] {client_order_id}: {reason}"),
    }
}

pub(super) fn emit_execution_event(
    format: OutputFormat,
    event: &ExecutionEvent,
    include_csv_header: bool,
) -> Result<()> {
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(event)?),
        OutputFormat::Csv => {
            if include_csv_header {
                println!("{}", output::EVENT_CSV_HEADER);
            }
            println!("{}", output::execution_event_csv_row(event));
        }
        OutputFormat::Human => println!("{}", event_line(event)),
    }
    Ok(())
}

/// Instruments the account needs prices for: those it holds and those with an open order.
pub(super) fn priced_instruments(paper: &PaperBackplane) -> Result<BTreeSet<InstrumentId>> {
    let held = paper.positions()?.into_iter().map(|p| p.instrument);
    let ordered = paper.open_orders()?.into_iter().map(|o| o.instrument);
    Ok(held.chain(ordered).collect())
}

#[cfg(test)]
#[path = "paper_tests.rs"]
mod tests;
