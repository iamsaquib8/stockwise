//! Paper orders for the MCP tools. Placing and previewing run the same [`submit`]; a preview
//! runs it on a throw-away copy of the ledger.

use crate::ToolError;
use crate::server::McpContext;
use crate::tool_error::{plain, saying, whole};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use stockwise_bus::{Clock, WallClock};
use stockwise_engine::fill::{order_type_of, stop_mistake};
use stockwise_engine::{CostModel, OpenOrder, PaperBackplane};
use stockwise_types::{
    Currency, ExecutionEvent, InstrumentId, Money, OrderIntent, OrderType, Position, Price, Qty,
    RiskLimits, Side, TimeInForce, private_fs,
};
use stockwise_venues::history::{
    Note, Reporter, no_lead_text, odd_texts, session_date, unofficial_text,
};
use stockwise_venues::risk::ForWaiting;
use stockwise_venues::{ensure_bookable, ensure_supported, waiting, with_currency};

const OFFLINE: &str = "live quotes are not enabled (offline mode)";

/// Starting paper cash of each currency, the same as the `stockwise order` command's.
const DEFAULT_PAPER_CASH: Decimal = dec!(100_000);

/// Download messages, returned to the caller in the tool result.
#[derive(Default)]
pub struct Notes(Mutex<Vec<String>>);

impl Notes {
    pub(crate) fn push(&self, note: String) {
        if let Ok(mut notes) = self.0.lock()
            // Several strategies can look at the same symbol.
            && !notes.contains(&note)
        {
            notes.push(note);
        }
    }

    /// The messages so far, which are gone afterwards.
    pub fn take(&self) -> Vec<String> {
        self.0
            .lock()
            .map(|mut notes| std::mem::take(&mut *notes))
            .unwrap_or_default()
    }
}

impl Reporter for Notes {
    fn note(&self, note: Note<'_>) {
        match note {
            Note::Downloading { .. } | Note::Finished => {}
            Note::Rewritten { id } => self.push(format!(
                "{id} prices changed at the venue (a split or a restatement); its history was downloaded again"
            )),
            Note::Truncated { id, first_ns } => self.push(format!(
                "the venue no longer offers {id} bars before {}; older ones had the old prices and were removed",
                session_date(id, first_ns)
            )),
            Note::Stale { id, last_ns, error } => self.push(format!(
                "could not refresh {id}, using saved bars up to {}: {error:#}",
                session_date(id, last_ns)
            )),
            Note::NoLead { id, from_ns, error } => self.push(no_lead_text(id, from_ns, error)),
            Note::Unofficial { bar } => self.push(unofficial_text(bar)),
            // The server asks no second source.
            Note::Instead { .. } | Note::NotInstead { .. } | Note::Waiting { .. } => {}
            Note::Odd { id, odd } => odd_texts(id, odd).into_iter().for_each(|t| self.push(t)),
        }
    }

    fn warn(&self, text: &str) {
        self.push(text.into());
    }
}

/// By account: that its format changed and where the copy is, until an answer has said so.
static FORMAT_CHANGES: Mutex<BTreeMap<PathBuf, String>> = Mutex::new(BTreeMap::new());

/// What the next answer has to say about the format of the account, whether it is an error or not.
pub(crate) fn take_format_change(ctx: &McpContext) -> Option<String> {
    let mut changes = FORMAT_CHANGES
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    changes.remove(&ctx.paper_db_path)
}

/// Open the paper account. See [`take_format_change`].
pub(crate) fn open(ctx: &McpContext) -> Result<PaperBackplane, ToolError> {
    let paper =
        PaperBackplane::open(&ctx.paper_db_path).map_err(saying("failed to open paper ledger"))?;
    if let Some(what) = paper.format_change() {
        let mut changes = FORMAT_CHANGES
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        changes.insert(ctx.paper_db_path.clone(), what.to_string());
    }
    Ok(paper)
}

/// The paper account for a tool that only reads: nothing is created or changed, also when the account
/// is in the format of an earlier version. `None` when there is none yet.
pub(crate) fn look(ctx: &McpContext) -> Result<Option<PaperBackplane>, ToolError> {
    PaperBackplane::look(&ctx.paper_db_path).map_err(saying("failed to read paper ledger"))
}

/// Add the current price of `position` to `quotes`, or say why there is none.
async fn quote_holding(
    ctx: &McpContext,
    position: &Position,
    quotes: &mut waiting::Quotes,
    notes: &Notes,
) -> Result<(), ToolError> {
    let router = ctx.router.as_ref();
    let router = router.ok_or_else(|| ToolError::offline(OFFLINE))?;
    let (one, now_ns) = (std::slice::from_ref(position), WallClock::new().now_ns());
    let mut found = Vec::new();
    let fetched =
        waiting::fetch_marks(router, one, position.currency, now_ns, quotes, &mut found).await;
    found.into_iter().for_each(|note| notes.push(note));
    fetched.map_err(whole)
}

/// Correct `paper` for splits, and show its waiting orders the prices since they were placed.
async fn settle(
    ctx: &McpContext,
    paper: &mut PaperBackplane,
    now_ns: i64,
    notes: &Notes,
) -> Result<Vec<ExecutionEvent>, ToolError> {
    let open = paper
        .open_orders()
        .map_err(saying("failed to read waiting orders"))?;
    let Some(router) = &ctx.router else {
        if !open.is_empty() {
            notes.push(
                "waiting orders were not checked: live quotes are not enabled (offline mode)"
                    .into(),
            );
        }
        return Ok(Vec::new());
    };
    let limits = |found: &mut Vec<String>| match ctx.limits() {
        Ok(limits) => ForWaiting::from(&limits),
        Err(why) => {
            found.push(format!(
                "of the waiting orders only those that reduce a position were checked: {why}"
            ));
            ForWaiting {
                limits: RiskLimits {
                    kill_switch_armed: true,
                    ..ctx.risk_limits
                },
                exits_only: true,
            }
        }
    };
    let mut found = Vec::new();
    let events = waiting::catch_up(router, paper, limits, now_ns, &mut found).await;
    found.into_iter().for_each(|note| notes.push(note));
    Ok(events.unwrap_or_else(|e| {
        notes.push(format!(
            "could not check every waiting order: {e}; get_paper_fills has what was filled"
        ));
        Vec::new()
    }))
}

/// Fill what can be filled of the waiting orders, when there is a ledger.
pub(crate) async fn settle_waiting(
    ctx: &McpContext,
    notes: &Notes,
) -> Result<Vec<ExecutionEvent>, ToolError> {
    if !ctx.paper_db_path.exists() {
        return Ok(Vec::new());
    }
    settle(ctx, &mut open(ctx)?, WallClock::new().now_ns(), notes).await
}

/// A paper order as a tool or a command asks for it.
pub struct Order {
    /// Id the fills are found by.
    pub client_order_id: String,
    /// What to trade.
    pub instrument: InstrumentId,
    /// Buy or sell.
    pub side: Side,
    /// How much.
    pub qty: Qty,
    /// Worst price to accept; `None` trades at the market.
    pub limit: Option<Price>,
    /// Wait until the price is there. The AI tools do not offer it.
    pub stop: Option<Price>,
    /// Charges and slippage. What the size of a market order costs is looked up when it is sent.
    pub cost_model: CostModel,
}

impl Order {
    /// Its type, from the prices.
    #[must_use]
    pub const fn order_type(&self) -> OrderType {
        order_type_of(self.limit, self.stop)
    }
}

/// What became of an [`Order`].
pub struct Outcome {
    /// The market price it was checked against.
    pub reference_price: Price,
    /// Currency it is booked in.
    pub currency: Currency,
    /// The charges and slippage of the order, with those for its size.
    pub cost_model: CostModel,
    /// What the order did, or why it was refused.
    pub verdict: Result<ExecutionEvent, ToolError>,
    /// Fills and cancellations of orders that were already waiting.
    pub settled: Vec<ExecutionEvent>,
}

/// Only shrinks what is held, counting the orders already waiting on the same side.
fn reduces(order: &Order, held: &[Position], waiting: &[OpenOrder]) -> bool {
    let queued: Decimal = waiting
        .iter()
        .filter(|o| o.instrument == order.instrument && o.side == order.side)
        .map(|o| o.qty.as_decimal())
        .sum();
    held.iter()
        .filter(|p| p.instrument == order.instrument)
        .any(|p| order.qty.as_decimal() + queued <= p.closable_qty(order.side))
}

/// Said of a split that a preview finds, after what is held then.
pub const SPLIT_IN_PREVIEW: &str = "The real order corrects the account first and is then not sent, so check \
     the quantity and send it again";

pub(crate) async fn submit(
    ctx: &McpContext,
    order: &Order,
    notes: &Notes,
) -> Result<Outcome, ToolError> {
    send(ctx, order, false, notes).await
}

/// `preview` says that `ctx` has a copy of the account.
async fn send(
    ctx: &McpContext,
    order: &Order,
    preview: bool,
    notes: &Notes,
) -> Result<Outcome, ToolError> {
    let id = &order.instrument;
    ensure_supported(id).map_err(plain)?;
    let failed = || saying("failed to read the splits looked up");
    // A symbol that can never be booked is refused before any request. The last split is read here too: the
    // quantity was chosen by now, and another program can book one during the requests.
    let (saved, before): (Vec<Position>, _) = if ctx.paper_db_path.exists() {
        let paper = open(ctx)?;
        let saved = paper.ledger().positions.values().cloned().collect();
        (saved, paper.last_split(id).map_err(failed())?)
    } else {
        (Vec::new(), None)
    };
    let known = match &ctx.router {
        Some(router) => with_currency(router, id).await.map_err(saying(format!(
            "the currency of {id} is not known, so it cannot be ordered"
        )))?,
        None => id.clone(),
    };
    let id = &known;
    ensure_bookable(id, order.side, order.qty, &saved).map_err(plain)?;
    let now_ns = WallClock::new().now_ns();
    let quote = match &ctx.router {
        Some(router) => waiting::fetch_dated_quote(router, id, now_ns)
            .await
            .map_err(plain),
        None => Err(ToolError::offline(OFFLINE)),
    };
    let (tick, date) = quote.map_err(|e| {
        e.reworded(|why| {
            format!(
                "no current quote for {id}, so no paper order: {why}. A limit price or a saved close is not a market price"
            )
        })
    })?;
    let reference_price = tick.last;
    if let Some(why) = stop_mistake(order.order_type(), order.side, reference_price) {
        return Err(ToolError::rejected(why));
    }
    let mut cost_model = order.cost_model.at(now_ns);
    if let (None, Some(router)) = (order.limit, &ctx.router) {
        match waiting::order_size(router, id, now_ns).await {
            Ok(size) => cost_model.size = Some(size),
            Err(why) => notes.push(why),
        }
    }
    // What the feed says of the currency counts, also where the symbol names one.
    let id = &tick.instrument;
    let mut paper = open(ctx)?;
    let looked_ns = WallClock::new().now_ns();
    let settled = settle(ctx, &mut paper, looked_ns, notes).await?;
    let mut split = waiting::split_unknown(&paper, id, looked_ns).map_err(failed())?;
    if let Some(what) = waiting::split_just_booked(&paper, id, before).map_err(failed())? {
        if preview {
            notes.push(format!("{what}. {SPLIT_IN_PREVIEW}"));
        } else {
            split = Some(format!(
                "{what}. The order was not sent: check its quantity and send it again"
            ));
        }
    }
    // Until the order is placed, too. A preview goes on with the one it has just found, on its own copy.
    let known = if preview {
        paper.last_split(id).map_err(failed())?
    } else {
        before
    };
    paper.expect_split(id, known);
    let held: Vec<Position> = paper.ledger().positions.values().cloned().collect();
    ensure_bookable(id, order.side, order.qty, &held).map_err(plain)?;
    let currency = id.booking_currency(order.side, order.qty, &held, ctx.default_currency);
    // An order that is refused for its currency must not leave cash in it behind.
    let changed = paper.currency_conflict(id).map_err(plain)?;
    if changed.is_none() {
        paper
            .ensure_currency_cash(Money::new(DEFAULT_PAPER_CASH, currency))
            .map_err(saying("failed to seed paper cash"))?;
    }

    let mut quotes = waiting::Quotes::default();
    quotes.insert(&tick, date);
    let mut unpriced = Vec::new();
    for pos in &held {
        let other = &pos.instrument;
        if pos.currency != currency || pos.net_qty().is_zero() {
            continue;
        }
        if let Err(e) = quote_holding(ctx, pos, &mut quotes, notes).await {
            unpriced.push(format!("{other} ({e})"));
        }
    }
    let waiting = paper
        .open_orders()
        .map_err(saying("failed to read waiting orders"))?;
    let reducing = reduces(order, &held, &waiting);
    // An exit is not held back by another holding's price: carry that one at cost.
    if reducing {
        for pos in &held {
            if let Some(cost) = waiting::average_cost(pos) {
                let other = pos.instrument.clone();
                quotes.prices.entry(other).or_insert(cost);
            }
        }
    }
    // Read last, so that a change made while the quotes were fetched still counts.
    let limits = ctx.limits();
    let verdict = if let Some(why) = split {
        Err(ToolError::rejected(why))
    } else if let (Err(why), false) = (&limits, reducing) {
        Err(ToolError::rejected(format!(
            "the risk limits are not known, so only orders that reduce a position are accepted: {why}"
        )))
    } else if !unpriced.is_empty() && !reducing {
        Err(ToolError::rejected(format!(
            "cannot price open position {}, so the loss and weight limits cannot be checked; only orders that reduce a position are accepted until it has a price",
            unpriced.join(", ")
        )))
    } else {
        let intent = OrderIntent::Submit {
            client_order_id: order.client_order_id.clone(),
            instrument: id.clone(),
            side: order.side,
            qty: order.qty,
            order_type: order.order_type(),
            tif: TimeInForce::Gtc,
        };
        let limits = limits.unwrap_or_else(|why| {
            notes.push(format!(
                "accepted because it only reduces a position; other orders are refused: {why}"
            ));
            RiskLimits {
                kill_switch_armed: true,
                ..ctx.risk_limits
            }
        });
        quotes.date_in(&mut paper);
        paper
            .execute_order_with_marks(
                &intent,
                reference_price,
                currency,
                &cost_model,
                &limits,
                &quotes.prices,
            )
            .map_err(plain)
    };
    // A preview has it among its costs.
    if let (false, Some(size), Ok(event)) = (preview, &cost_model.size, &verdict)
        && !matches!(event, ExecutionEvent::Rejected { .. })
        && let Some(text) = waiting::size_text(size, reference_price, order.qty, currency)
    {
        notes.push(text);
    }
    if paper.clock_in_doubt() {
        notes.push(waiting::CLOCK_IN_DOUBT.into());
    }
    if let Ok(ExecutionEvent::Accepted { .. }) = &verdict
        && let Some(note) = waiting::closed_note(&tick, &date, WallClock::new().now_ns())
    {
        notes.push(note);
    }
    Ok(Outcome {
        reference_price,
        currency,
        cost_model,
        verdict,
        settled,
    })
}

/// A copy of a paper ledger to try an order on. It is deleted when this is dropped.
pub struct ScratchLedger(PathBuf);

impl ScratchLedger {
    /// Copy the ledger at `path`, if there is one.
    pub fn of(path: &Path) -> Result<Self, ToolError> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "stockwise-preview-{}-{}-{}",
            std::process::id(),
            WallClock::new().now_ns(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        private_fs::create_dir_all(&dir).map_err(saying("preview failed"))?;
        let copy = Self(dir);
        if path.exists() {
            // A plain file copy would miss what is still in the write-ahead log.
            let target = copy.path().to_string_lossy().into_owned();
            rusqlite::Connection::open(path)
                .and_then(|db| db.execute("VACUUM INTO ?1", [target]))
                .map_err(|e| {
                    ToolError::new(
                        "error",
                        format!("preview could not copy the paper ledger: {e}"),
                    )
                })?;
            PaperBackplane::update_scratch(&copy.path())
                .map_err(saying("preview could not use the paper ledger"))?;
        }
        Ok(copy)
    }

    /// Where the copy is.
    #[must_use]
    pub fn path(&self) -> PathBuf {
        self.0.join("paper.db")
    }
}

impl Drop for ScratchLedger {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// What placing `order` would do now, and what the user should know. The ledger is not changed.
pub async fn preview_order(
    ctx: &McpContext,
    order: &Order,
) -> Result<(Outcome, Vec<String>), ToolError> {
    let notes = Notes::default();
    let outcome = preview(ctx, order, &notes).await?;
    Ok((outcome, notes.take()))
}

/// [`submit`] on a copy of the ledger, removed afterwards.
pub(crate) async fn preview(
    ctx: &McpContext,
    order: &Order,
    notes: &Notes,
) -> Result<Outcome, ToolError> {
    let scratch = ScratchLedger::of(&ctx.paper_db_path)?;
    let copy = McpContext {
        paper_db_path: scratch.path(),
        ..ctx.clone()
    };
    send(&copy, order, true, notes).await
}
