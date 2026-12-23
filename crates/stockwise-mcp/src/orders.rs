//! Paper orders for the MCP tools. Placing and previewing run the same [`submit`]; a preview
//! runs it on a throw-away copy of the ledger.

use crate::server::McpContext;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use stockwise_bus::{Clock, WallClock};
use stockwise_engine::{CostModel, OpenOrder, PaperBackplane, QuoteDate};
use stockwise_types::{
    Bar, Currency, ExecutionEvent, InstrumentId, MarketEvent, Money, OrderIntent, OrderType,
    Position, Price, Qty, Side, Tick, TimeInForce, private_fs,
};
use stockwise_vault::{SegmentKind, Vault};
use stockwise_venues::history::{self, Note, Reporter, day_of};
use stockwise_venues::{MarketFeed, ensure_bookable, ensure_supported};

/// Starting paper cash of each currency, the same as the `stockwise order` command's.
const DEFAULT_PAPER_CASH: Decimal = dec!(100_000);

/// How far back venues serve 1-minute bars.
const MINUTE_HISTORY_NS: i64 = 7 * 86_400 * 1_000_000_000;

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

/// What is needed from the venues before the ledger can be touched.
struct Market {
    quotes: BTreeMap<InstrumentId, Tick>,
    dates: BTreeMap<InstrumentId, QuoteDate>,
    failures: BTreeMap<InstrumentId, String>,
    /// Finished 1-minute bars since the waiting orders were placed, oldest first.
    bars: Vec<Bar>,
    waiting: BTreeSet<InstrumentId>,
}

async fn gather(
    ctx: &McpContext,
    ordered: Option<&InstrumentId>,
    notes: &Notes,
) -> Result<Market, String> {
    let (mut held, mut waiting): (Vec<Position>, Vec<OpenOrder>) = (Vec::new(), Vec::new());
    // A missing ledger is empty and is not created here.
    if ctx.paper_db_path.exists() {
        let paper = open(ctx)?;
        held = paper.ledger().positions.values().cloned().collect();
        waiting = paper
            .open_orders()
            .map_err(|e| format!("failed to read waiting orders: {e}"))?;
    }
    let mut ids: BTreeSet<InstrumentId> = ordered.cloned().into_iter().collect();
    ids.extend(
        held.iter()
            .filter(|p| !p.net_qty().is_zero())
            .map(|p| p.instrument.clone()),
    );
    ids.extend(waiting.iter().map(|o| o.instrument.clone()));

    let mut market = Market {
        quotes: BTreeMap::new(),
        dates: BTreeMap::new(),
        failures: BTreeMap::new(),
        bars: Vec::new(),
        waiting: waiting.iter().map(|o| o.instrument.clone()).collect(),
    };
    for id in ids {
        let quote = match (&ctx.router, ensure_supported(&id)) {
            (_, Err(e)) => Err(e.to_string()),
            (None, _) => Err("live quotes are not enabled (offline mode)".to_string()),
            // Crypto venues have no previous close, and some need a second request to say so.
            (Some(router), _) if id.is_crypto_pair() => {
                let quote = router.fetch_quote(&id).await;
                quote.map(|tick| (tick, None)).map_err(|e| e.to_string())
            }
            (Some(router), _) => {
                let quote = router.fetch_quote_with_prev_close(&id).await;
                quote.map_err(|e| e.to_string())
            }
        };
        match quote {
            Ok((tick, prev)) => {
                let date = QuoteDate::of(&tick, prev, WallClock::new().now_ns());
                market.dates.insert(id.clone(), date);
                market.quotes.insert(id, tick);
            }
            Err(e) => {
                market.failures.insert(id, e);
            }
        }
    }

    let Some(router) = &ctx.router else {
        return Ok(market);
    };
    let now = WallClock::new().now_ns();
    for id in &market.waiting {
        let placed = waiting
            .iter()
            .filter(|o| o.instrument == *id)
            .map(|o| o.placed_ns)
            .min()
            .unwrap_or(now);
        if placed < now - MINUTE_HISTORY_NS {
            notes.push(format!(
                "{id}: only the last 7 days of 1-minute bars were checked for waiting orders"
            ));
        }
        let from = placed.max(now - MINUTE_HISTORY_NS);
        let bars = async {
            let vault = Vault::open(&ctx.vault_dir)?;
            history::load_bars(
                router,
                &vault,
                id,
                SegmentKind::Bars1m,
                Some(from),
                None,
                notes,
            )
            .await
        }
        .await;
        match bars {
            Ok(bars) => market.bars.extend(bars),
            Err(e) => notes.push(format!("{id}: no 1-minute bars for waiting orders: {e:#}")),
        }
    }
    market.bars.sort_by_key(|b| b.close_ts_ns);
    Ok(market)
}

impl Market {
    fn marks(&self) -> BTreeMap<InstrumentId, Price> {
        self.quotes
            .iter()
            .map(|(id, tick)| (id.clone(), tick.last))
            .collect()
    }

    /// Offer the waiting orders the bars since they were placed, then the current quote.
    fn settle(
        &self,
        ctx: &McpContext,
        paper: &mut PaperBackplane,
        notes: &Notes,
    ) -> Vec<ExecutionEvent> {
        paper.set_quote_dates(&self.dates);
        let marks = self.marks();
        let now = WallClock::new().now_ns();
        let bars = self
            .bars
            .iter()
            .map(|b| (MarketEvent::Bar(b.clone()), b.close_ts_ns));
        let quotes = self
            .waiting
            .iter()
            .filter_map(|id| self.quotes.get(id))
            .map(|t| (MarketEvent::Tick(t.clone()), now));
        let mut events = Vec::new();
        for (event, at) in bars.chain(quotes) {
            match paper.on_market(&event, &ctx.risk_limits, &marks, at) {
                Ok(new) => events.extend(new),
                Err(e) => {
                    notes.push(format!("could not check waiting orders: {e}"));
                    break;
                }
            }
        }
        for id in self
            .waiting
            .iter()
            .filter(|id| !self.quotes.contains_key(id))
        {
            notes.push(format!(
                "no current quote for {id}: {}",
                self.failures.get(id).map_or("unknown", String::as_str)
            ));
        }
        events
    }
}

/// Fill what can be filled of the waiting orders, when there is a ledger.
pub(crate) async fn settle_waiting(
    ctx: &McpContext,
    notes: &Notes,
) -> Result<Vec<ExecutionEvent>, String> {
    if !ctx.paper_db_path.exists() {
        return Ok(Vec::new());
    }
    let market = gather(ctx, None, notes).await?;
    if market.waiting.is_empty() {
        return Ok(Vec::new());
    }
    Ok(market.settle(ctx, &mut open(ctx)?, notes))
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

/// Every lot counts, because the daily loss limit starts from the cost of all of them.
fn average_cost(pos: &Position) -> Option<Price> {
    Price::try_new(pos.avg_unit_cost()?).ok()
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
    let market = gather(ctx, Some(id), notes).await?;
    let Some(reference_price) = market.quotes.get(id).map(|t| t.last) else {
        return Err(format!(
            "no current quote for {id}, so no paper order: {}. A limit price or a saved close is not a market price",
            market.failures.get(id).map_or("unknown", String::as_str)
        ));
    };
    let mut paper = open(ctx)?;
    let settled = market.settle(ctx, &mut paper, notes);
    let held: Vec<Position> = paper.ledger().positions.values().cloned().collect();
    ensure_bookable(id, order.side, order.qty, &held).map_err(|e| e.to_string())?;
    let currency = id.booking_currency(order.side, order.qty, &held, ctx.default_currency);
    paper
        .ensure_currency_cash(Money::new(DEFAULT_PAPER_CASH, currency))
        .map_err(|e| format!("failed to seed paper cash: {e}"))?;

    let mut marks = market.marks();
    let mut unpriced = Vec::new();
    for pos in &held {
        let other = &pos.instrument;
        if pos.currency != currency || pos.net_qty().is_zero() || marks.contains_key(other) {
            continue;
        }
        match average_cost(pos) {
            // No feed can ever price it, so carry it at cost rather than block every order.
            Some(cost) if ensure_supported(other).is_err() => {
                marks.insert(other.clone(), cost);
            }
            _ => unpriced.push(format!(
                "{other} ({})",
                market.failures.get(other).map_or("unknown", String::as_str)
            )),
        }
    }
    let waiting = paper
        .open_orders()
        .map_err(|e| format!("failed to read waiting orders: {e}"))?;
    let reducing = reduces(order, &held, &waiting);
    let quoted = market.marks();
    // An exit is not held back by another holding's price: carry that one at cost.
    if reducing {
        for pos in &held {
            if let Some(cost) = average_cost(pos) {
                marks.entry(pos.instrument.clone()).or_insert(cost);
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
        let at_cost = marks.keys().filter(|id| !quoted.contains_key(id));
        paper.set_not_current(at_cost.cloned().collect());
        paper
            .execute_order_with_marks(
                &intent,
                reference_price,
                currency,
                &order.cost_model,
                &ctx.risk_limits,
                &marks,
            )
            .map_err(|e| e.to_string())
    };
    if paper.clock_went_back() {
        notes.push(
            "the clock showed a later day before, so the daily loss limit counts from what the \
             holdings cost until it gets there again"
                .into(),
        );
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

/// [`submit`] on a copy of the ledger and an empty price cache, both removed afterwards.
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
        vault_dir: scratch.0.join("vault"),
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

#[cfg(test)]
mod tests {
    use super::*;
    use stockwise_types::Fill;

    #[test]
    fn a_holding_that_cannot_be_priced_is_carried_at_the_cost_of_all_its_lots() {
        let id: InstrumentId = "AAPL".parse().unwrap();
        let mut held = Position::new(id.clone(), Currency::USD, Decimal::ONE);
        for (n, price) in [dec!(1000), dec!(500)].into_iter().enumerate() {
            held.apply_fill(&Fill {
                client_order_id: n.to_string(),
                venue_order_id: n.to_string(),
                instrument: id.clone(),
                side: Side::Buy,
                fill_price: Price::try_new(price).unwrap(),
                fill_qty: Qty::new(dec!(10)),
                fee: Money::zero(Currency::USD),
                ts_ns: 0,
            })
            .unwrap();
        }
        let cost = average_cost(&held).unwrap();
        assert_eq!(cost.as_decimal(), dec!(750));
        assert_eq!(held.checked_unrealized_pnl(cost).unwrap(), dec!(0));
    }
}
