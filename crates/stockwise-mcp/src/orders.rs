//! Paper orders for the MCP tools. Placing and previewing run the same [`submit`]; a preview
//! runs it on a throw-away copy of the ledger.

use crate::server::McpContext;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use stockwise_bus::{Clock, WallClock};
use stockwise_engine::{CostModel, OpenOrder, PaperBackplane};
use stockwise_types::{
    Currency, ExecutionEvent, InstrumentId, Money, OrderIntent, OrderType, Position, Price, Qty,
    Side, TimeInForce, private_fs,
};
use stockwise_venues::history::{Note, Reporter, day_of};
use stockwise_venues::{ensure_bookable, ensure_supported, waiting};

const OFFLINE: &str = "live quotes are not enabled (offline mode)";

/// Starting paper cash of each currency, the same as the `stockwise order` command's.
const DEFAULT_PAPER_CASH: Decimal = dec!(100_000);

/// Download messages, returned to the caller in the tool result.
#[derive(Default)]
pub(crate) struct Notes(Mutex<Vec<String>>);

impl Notes {
    pub(crate) fn push(&self, note: String) {
        if let Ok(mut notes) = self.0.lock() {
            notes.push(note);
        }
    }

    pub(crate) fn take(&self) -> Vec<String> {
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
                day_of(first_ns)
            )),
            Note::Stale { id, last_ns, error } => self.push(format!(
                "could not refresh {id}, using saved bars up to {}: {error:#}",
                day_of(last_ns)
            )),
        }
    }
}

fn open(ctx: &McpContext) -> Result<PaperBackplane, String> {
    PaperBackplane::open(&ctx.paper_db_path)
        .map_err(|e| format!("failed to open paper ledger: {e}"))
}

/// Add the current price of `position` to `quotes`, or say why there is none.
async fn quote_holding(
    ctx: &McpContext,
    position: &Position,
    quotes: &mut waiting::Quotes,
    notes: &Notes,
) -> Result<(), String> {
    let router = ctx.router.as_ref().ok_or(OFFLINE)?;
    let (one, now_ns) = (std::slice::from_ref(position), WallClock::new().now_ns());
    let mut found = Vec::new();
    let fetched =
        waiting::fetch_marks(router, one, position.currency, now_ns, quotes, &mut found).await;
    found.into_iter().for_each(|note| notes.push(note));
    fetched.map_err(|e| e.root_cause().to_string())
}

/// Show the waiting orders of `paper` the prices since they were placed.
async fn settle(
    ctx: &McpContext,
    paper: &mut PaperBackplane,
    notes: &Notes,
) -> Result<Vec<ExecutionEvent>, String> {
    let open = paper
        .open_orders()
        .map_err(|e| format!("failed to read waiting orders: {e}"))?;
    if open.is_empty() {
        return Ok(Vec::new());
    }
    let Some(router) = &ctx.router else {
        notes.push(
            "waiting orders were not checked: live quotes are not enabled (offline mode)".into(),
        );
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    let now_ns = WallClock::new().now_ns();
    let events = waiting::catch_up(router, paper, &ctx.risk_limits, now_ns, &mut found).await;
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
) -> Result<Vec<ExecutionEvent>, String> {
    if !ctx.paper_db_path.exists() {
        return Ok(Vec::new());
    }
    settle(ctx, &mut open(ctx)?, notes).await
}

pub(crate) struct Order {
    pub client_order_id: String,
    pub instrument: InstrumentId,
    pub side: Side,
    pub qty: Qty,
    pub limit: Option<Price>,
    pub cost_model: CostModel,
}

impl Order {
    pub(crate) fn order_type(&self) -> OrderType {
        match self.limit {
            Some(price) => OrderType::Limit { price },
            None => OrderType::Market,
        }
    }
}

pub(crate) struct Outcome {
    pub reference_price: Price,
    pub currency: Currency,
    /// What the order did, or why it was refused.
    pub verdict: Result<ExecutionEvent, String>,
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

pub(crate) async fn submit(
    ctx: &McpContext,
    order: &Order,
    notes: &Notes,
) -> Result<Outcome, String> {
    let id = &order.instrument;
    ensure_supported(id).map_err(|e| e.to_string())?;
    // A symbol that can never be booked is refused before any request.
    let saved: Vec<Position> = if ctx.paper_db_path.exists() {
        open(ctx)?.ledger().positions.values().cloned().collect()
    } else {
        Vec::new()
    };
    ensure_bookable(id, order.side, order.qty, &saved).map_err(|e| e.to_string())?;
    let now_ns = WallClock::new().now_ns();
    let quote = match &ctx.router {
        Some(router) => waiting::fetch_dated_quote(router, id, now_ns)
            .await
            .map_err(|e| e.to_string()),
        None => Err(OFFLINE.to_string()),
    };
    let (tick, date) = quote.map_err(|e| {
        format!(
            "no current quote for {id}, so no paper order: {e}. A limit price or a saved close is not a market price"
        )
    })?;
    let reference_price = tick.last;
    let mut paper = open(ctx)?;
    let settled = settle(ctx, &mut paper, notes).await?;
    let held: Vec<Position> = paper.ledger().positions.values().cloned().collect();
    ensure_bookable(id, order.side, order.qty, &held).map_err(|e| e.to_string())?;
    let currency = id.booking_currency(order.side, order.qty, &held, ctx.default_currency);
    paper
        .ensure_currency_cash(Money::new(DEFAULT_PAPER_CASH, currency))
        .map_err(|e| format!("failed to seed paper cash: {e}"))?;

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
        .map_err(|e| format!("failed to read waiting orders: {e}"))?;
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
    let verdict = if !unpriced.is_empty() && !reducing {
        Err(format!(
            "cannot price open position {}, so the loss and weight limits cannot be checked; only orders that reduce a position are accepted until it has a price",
            unpriced.join(", ")
        ))
    } else {
        let intent = OrderIntent::Submit {
            client_order_id: order.client_order_id.clone(),
            instrument: id.clone(),
            side: order.side,
            qty: order.qty,
            order_type: order.order_type(),
            tif: TimeInForce::Gtc,
        };
        quotes.date_in(&mut paper);
        paper
            .execute_order_with_marks(
                &intent,
                reference_price,
                currency,
                &order.cost_model,
                &ctx.risk_limits,
                &quotes.prices,
            )
            .map_err(|e| e.to_string())
    };
    if paper.clock_went_back() {
        notes.push(waiting::CLOCK_WENT_BACK.into());
    }
    Ok(Outcome {
        reference_price,
        currency,
        verdict,
        settled,
    })
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// [`submit`] on a copy of the ledger, removed afterwards.
pub(crate) async fn preview(
    ctx: &McpContext,
    order: &Order,
    notes: &Notes,
) -> Result<Outcome, String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "stockwise-preview-{}-{}-{}",
        std::process::id(),
        WallClock::new().now_ns(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    private_fs::create_dir_all(&dir).map_err(|e| format!("preview failed: {e}"))?;
    let scratch = Scratch(dir);
    let copy = McpContext {
        paper_db_path: scratch.0.join("paper.db"),
        ..ctx.clone()
    };
    if ctx.paper_db_path.exists() {
        // A plain file copy would miss what is still in the write-ahead log.
        let target = copy.paper_db_path.to_string_lossy().into_owned();
        rusqlite::Connection::open(&ctx.paper_db_path)
            .and_then(|db| db.execute("VACUUM INTO ?1", [target]))
            .map_err(|e| format!("preview could not copy the paper ledger: {e}"))?;
    }
    submit(&copy, order, notes).await
}
