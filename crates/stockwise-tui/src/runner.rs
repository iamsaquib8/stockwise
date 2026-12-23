//! Live async terminal desk runner wired to `KeylessRouter` and `PaperBackplane`.

use crate::RestoreGuard;
use crate::app::{DeskCommand, DeskState, DeskTab};
use crate::feeds::DeskFeeds;
use crate::ui;
use anyhow::{Context, Result};
use ratatui::crossterm::event::{self, Event};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use stockwise_bus::{Clock, WallClock};
use stockwise_engine::{CostModel, EngineError, PaperBackplane};
use stockwise_types::{
    Bar, ExecutionEvent, InstrumentId, MarketEvent, OrderBookL2, OrderIntent, OrderType, Price,
    Qty, RiskLimits, Side, Tick, TimeInForce,
};
use stockwise_venues::waiting::{self, Missed};
use stockwise_venues::{KeylessRouter, LiveConfig, MarketFeed, VenueError, ensure_bookable};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

const FETCH_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest wait for a key, and so the shortest time between two frames without one.
const EVENT_POLL: Duration = Duration::from_millis(50);
/// Redraw at least this often, so that ages and feed states move without a new price.
const IDLE_REDRAW: Duration = Duration::from_millis(500);
/// How often the daily bars on screen are read again.
const BARS_REFRESH: Duration = Duration::from_secs(15);
/// A pause of the loop longer than this means the computer slept.
const SLEPT_NS: i64 = 5 * 60 * 1_000_000_000;

enum DetailUpdate {
    Bars(InstrumentId, Result<Vec<Bar>, String>),
    Book(InstrumentId, Result<OrderBookL2, String>),
}

/// Bars and order book of the instrument on the Chart and Book tabs.
struct Detail {
    market: Arc<dyn MarketFeed>,
    refresh: Duration,
    shown: Option<(InstrumentId, DeskTab)>,
    asked_at: Instant,
    tx: mpsc::UnboundedSender<DetailUpdate>,
    rx: mpsc::UnboundedReceiver<DetailUpdate>,
    task: JoinSet<()>,
}

impl Detail {
    fn new(market: Arc<dyn MarketFeed>, refresh: Duration) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            market,
            refresh,
            shown: None,
            asked_at: Instant::now(),
            tx,
            rx,
            task: JoinSet::new(),
        }
    }

    /// Load what the open tab needs and take in what arrived. Returns whether `state` changed.
    fn pump(&mut self, state: &mut DeskState) -> bool {
        let tab = state.tab;
        let wanted = matches!(tab, DeskTab::Chart | DeskTab::OrderBook)
            .then(|| state.selected_instrument())
            .flatten()
            .map(|id| (id, tab));
        let mut changed = false;
        if let Some((id, _)) = &wanted
            && wanted != self.shown
        {
            // Never show one instrument's bars or book under another's name.
            if state.bars.first().is_some_and(|b| b.instrument != *id) {
                state.bars.clear();
            }
            if state.book.as_ref().is_some_and(|b| b.instrument != *id) {
                state.book = None;
            }
            state.bars_note = format!("Loading daily bars for {}...", id.symbol());
            state.book_note = format!("Loading the order book for {}...", id.symbol());
            changed = true;
        }
        let every = if tab == DeskTab::Chart {
            BARS_REFRESH.max(self.refresh)
        } else {
            self.refresh
        };
        let due =
            wanted != self.shown || (self.task.is_empty() && self.asked_at.elapsed() >= every);
        self.shown = wanted.clone();
        while self.task.try_join_next().is_some() {}
        if let Some((id, tab)) = wanted.filter(|_| due) {
            self.asked_at = Instant::now();
            // Only the newest request matters when the cursor moves fast.
            self.task.abort_all();
            let (market, tx) = (Arc::clone(&self.market), self.tx.clone());
            self.task.spawn(async move {
                let update = fetch_detail(market.as_ref(), id, tab).await;
                let _ = tx.send(update);
            });
        }
        while let Ok(update) = self.rx.try_recv() {
            changed = true;
            let selected = state.selected_instrument();
            match update {
                DetailUpdate::Bars(id, _) | DetailUpdate::Book(id, _)
                    if selected.as_ref() != Some(&id) => {}
                DetailUpdate::Bars(id, Ok(bars)) => {
                    state.bars_note = format!("No daily bars for {}.", id.symbol());
                    state.bars = bars;
                }
                DetailUpdate::Bars(id, Err(e)) => {
                    state.bars_note = format!("No daily bars for {}: {e}", id.symbol());
                }
                DetailUpdate::Book(_, Ok(book)) => state.book = Some(book),
                DetailUpdate::Book(id, Err(e)) => {
                    state.book = None;
                    state.book_note = format!("No order book for {}: {e}", id.symbol());
                }
            }
        }
        changed
    }
}

/// Fills waiting paper orders. The prices they missed come first and are read in the background;
/// until then newer quotes are held back, because one could fill an order at a worse price.
struct WaitingOrders {
    market: Arc<dyn MarketFeed>,
    task: JoinSet<(Missed, Vec<String>)>,
}

impl WaitingOrders {
    fn catch_up(&mut self, paper: &PaperBackplane) -> Result<()> {
        let (orders, positions) = (paper.open_orders()?, paper.positions()?);
        self.task.abort_all();
        self.task = JoinSet::new();
        if !orders.is_empty() {
            let market = Arc::clone(&self.market);
            self.task.spawn(async move {
                let mut notes = Vec::new();
                let now_ns = now_ns();
                let missed =
                    waiting::missed_prices(&*market, &orders, &positions, now_ns, &mut notes).await;
                (missed, notes)
            });
        }
        Ok(())
    }

    /// Show the orders what has arrived. Returns whether `state` changed.
    fn pump(
        &mut self,
        state: &mut DeskState,
        paper: &mut PaperBackplane,
        limits: &RiskLimits,
        feeds: &mut DeskFeeds,
    ) -> bool {
        let mut changed = false;
        if let Some(Ok((missed, notes))) = self.task.try_join_next() {
            if let Some(note) = notes.first() {
                state.status_line.clone_from(note);
                changed = true;
            }
            let shown = waiting::show_missed(paper, missed, limits, state.now_ns);
            changed |= report_waiting(state, paper, shown);
        }
        if self.task.is_empty() {
            for tick in feeds.take_ticks() {
                changed |= show_tick(state, paper, limits, tick);
            }
        }
        changed
    }
}

fn show_tick(
    state: &mut DeskState,
    paper: &mut PaperBackplane,
    limits: &RiskLimits,
    tick: Tick,
) -> bool {
    let now_ns = state.now_ns;
    let marks = state.marks_map();
    paper.set_quote_dates(&state.quote_dates());
    let shown = waiting::on_price(paper, &MarketEvent::Tick(tick), limits, &marks, now_ns);
    report_waiting(state, paper, shown)
}

/// Say what became of waiting orders. Returns whether anything did.
fn report_waiting(
    state: &mut DeskState,
    paper: &PaperBackplane,
    shown: Result<Vec<ExecutionEvent>, EngineError>,
) -> bool {
    let events = match shown {
        Ok(events) => events,
        Err(e) => {
            state.status_line = format!("Waiting orders were not checked: {e}");
            return true;
        }
    };
    let Some(last) = events.last() else {
        return false;
    };
    state.status_line = match last {
        ExecutionEvent::Filled(fill) => format!(
            "WAITING ORDER FILLED: {} {} {} @ {}",
            fill.side, fill.fill_qty, fill.instrument, fill.fill_price
        ),
        ExecutionEvent::Rejected {
            client_order_id,
            reason,
        } => format!("WAITING ORDER REFUSED: {client_order_id}: {reason}"),
        other => format!("WAITING ORDER ENDED: {}", other.client_order_id()),
    };
    let _ = sync_paper_state(state, paper);
    true
}

/// Launch the interactive tabbed `ratatui` live trading desk against `KeylessRouter` and
/// a persistent SQLite `PaperBackplane`.
///
/// Terminal state is guaranteed to be restored on normal exit, error return, or panic via
/// [`RestoreGuard`]. Live broker order execution is intentionally never submitted from this TUI.
pub async fn run_desk(
    mut state: DeskState,
    router: KeylessRouter,
    mut risk_limits: RiskLimits,
    paper_db_path: PathBuf,
) -> Result<()> {
    let mut paper = PaperBackplane::open(&paper_db_path)?;
    sync_paper_state(&mut state, &paper)?;

    if paper.clock_in_doubt() {
        state.status_line = waiting::CLOCK_IN_DOUBT.into();
    }

    let armed = state.kill_switch_armed || risk_limits.kill_switch_armed;
    state.kill_switch_armed = armed;
    risk_limits.kill_switch_armed = armed;

    // `ratatui::init` would panic without a terminal.
    let _guard = RestoreGuard;
    let mut terminal = ratatui::try_init()
        .context("the desk needs an interactive terminal; `stockwise watch` prints quotes")?;

    let market: Arc<dyn MarketFeed> = Arc::new(router);
    let refresh = Duration::from_millis(state.refresh_ms.max(500));
    let config = LiveConfig {
        poll_interval: refresh,
        ..LiveConfig::default()
    };
    let mut feeds = DeskFeeds::new(Arc::clone(&market), config);
    let mut detail = Detail::new(Arc::clone(&market), refresh);
    let mut waiting_orders = WaitingOrders {
        market,
        task: JoinSet::new(),
    };
    waiting_orders.catch_up(&paper)?;
    let mut order_seq: u64 = 0;
    let mut last_draw: Option<Instant> = None;
    let mut dirty = true;

    while !state.should_quit {
        let paused_ns = now_ns() - state.now_ns;
        state.now_ns += paused_ns;
        // The computer slept: the orders meet the prices of that time before any newer one.
        if last_draw.is_some() && paused_ns > SLEPT_NS {
            waiting_orders.catch_up(&paper)?;
        }
        // The first frame is drawn before anything is asked of the network.
        if last_draw.is_some() {
            if feeds.pump(&mut state) {
                state.last_updated = Some(ui::fmt_utc_hms(state.now_ns));
                dirty = true;
            }
            dirty |= waiting_orders.pump(&mut state, &mut paper, &risk_limits, &mut feeds);
            dirty |= detail.pump(&mut state);
        }
        if dirty || last_draw.is_none_or(|at| at.elapsed() >= IDLE_REDRAW) {
            terminal.draw(|frame| ui::draw(frame, &state))?;
            last_draw = Some(Instant::now());
            dirty = false;
        }

        // Take every key that is waiting before the next frame, so that held keys do not lag.
        let mut wait = EVENT_POLL;
        while event::poll(wait)? {
            wait = Duration::ZERO;
            dirty = true;
            let Event::Key(key) = event::read()? else {
                continue;
            };
            match state.handle_key(key) {
                Some(DeskCommand::SubmitOrder {
                    symbol,
                    side,
                    qty,
                    limit,
                }) => {
                    order_seq = order_seq.saturating_add(1);
                    handle_submit_order(
                        &mut state,
                        &mut paper,
                        &risk_limits,
                        symbol,
                        side,
                        qty,
                        limit,
                        order_seq,
                    );
                }
                Some(DeskCommand::KillSwitchToggled(armed)) => {
                    risk_limits.kill_switch_armed = armed;
                }
                Some(DeskCommand::RefreshNow) => {
                    feeds.restart();
                    detail.shown = None;
                }
                // `Detail::pump` follows the selection by itself.
                Some(DeskCommand::SelectInstrument(_)) | None => {}
            }
            if state.should_quit {
                break;
            }
        }
    }

    Ok(())
}

fn sync_paper_state(state: &mut DeskState, paper: &PaperBackplane) -> Result<()> {
    let cash = paper.cash_balances()?;
    let positions = paper.positions()?;
    let fills = paper.recent_fills(50)?;
    state.paper_cash = cash;
    state.paper_positions = positions;
    state.recent_fills = fills;
    state.waiting_orders = paper.open_orders()?;
    state.sync_positions();
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn handle_submit_order(
    state: &mut DeskState,
    paper: &mut PaperBackplane,
    risk_limits: &RiskLimits,
    symbol: String,
    side: Side,
    qty: rust_decimal::Decimal,
    limit: Option<rust_decimal::Decimal>,
    order_seq: u64,
) {
    let inst: InstrumentId = match symbol.parse() {
        Ok(id) => id,
        Err(e) => {
            set_ticket_error(state, format!("Invalid instrument: {e}"));
            return;
        }
    };
    let limit_px = match limit {
        Some(raw) => match Price::try_new(raw) {
            Ok(p) => Some(p),
            Err(e) => {
                set_ticket_error(state, format!("Invalid limit price: {e}"));
                return;
            }
        },
        None => None,
    };

    let quantity = Qty::new(qty);
    let held = paper.positions().map_err(|e| e.to_string());
    let currency = held.and_then(|held| {
        ensure_bookable(&inst, side, quantity, &held).map_err(|e| e.to_string())?;
        Ok(inst.booking_currency(side, quantity, &held, state.currency))
    });
    let currency = match currency {
        Ok(currency) => currency,
        Err(e) => {
            state.status_line = e.clone();
            set_ticket_error(state, e);
            return;
        }
    };

    let marks = state.marks_map();
    let reference_price = match state.order_quote(&inst) {
        Ok(price) => price,
        Err(e) => {
            state.status_line = e.clone();
            set_ticket_error(state, e);
            return;
        }
    };

    let ts_ns = WallClock::new().now_ns();
    let client_order_id = format!("tui-{ts_ns}-{order_seq}");
    let (order_type, tif) = match limit_px {
        Some(price) => (OrderType::Limit { price }, TimeInForce::Gtc),
        None => (OrderType::Market, TimeInForce::Ioc),
    };
    let intent = OrderIntent::Submit {
        client_order_id,
        instrument: inst.clone(),
        side,
        qty: quantity,
        order_type,
        tif,
    };

    paper.set_not_current(state.stale_marks());
    paper.set_quote_dates(&state.quote_dates());
    match paper.execute_order_with_marks(
        &intent,
        reference_price,
        currency,
        &CostModel::for_instrument(&inst),
        risk_limits,
        &marks,
    ) {
        Ok(ExecutionEvent::Filled(fill)) => {
            state.status_line = format!(
                "PAPER FILLED: {} {} {} @ {}",
                fill.side, fill.fill_qty, fill.instrument, fill.fill_price
            );
            state.order_ticket = None;
            let _ = sync_paper_state(state, paper);
        }
        Ok(ExecutionEvent::Accepted { venue_order_id, .. }) => {
            state.status_line = format!(
                "WAITING: {venue_order_id} is off the price of {reference_price}; it fills once the price reaches it"
            );
            state.order_ticket = None;
            let _ = sync_paper_state(state, paper);
        }
        Ok(ExecutionEvent::Rejected { reason, .. }) => {
            state.status_line = format!("ORDER REJECTED: {reason}");
            set_ticket_error(state, format!("Rejected: {reason}"));
        }
        Ok(ExecutionEvent::Cancelled { client_order_id }) => {
            state.status_line = format!("ORDER CANCELLED: {client_order_id}");
            state.order_ticket = None;
            let _ = sync_paper_state(state, paper);
        }
        Err(e) => {
            let msg = format!("Paper execution error: {e}");
            state.status_line = msg.clone();
            set_ticket_error(state, msg);
        }
    }
}

fn set_ticket_error(state: &mut DeskState, msg: String) {
    if let Some(ticket) = state.order_ticket.as_mut() {
        ticket.error = Some(msg);
        ticket.status = None;
    }
}

async fn fetch_detail(market: &dyn MarketFeed, id: InstrumentId, tab: DeskTab) -> DetailUpdate {
    let timeout = |_| "no answer in time".to_string();
    if tab == DeskTab::Chart {
        let bars = tokio::time::timeout(FETCH_TIMEOUT, market.fetch_bars(&id, "1d", 60)).await;
        let bars = bars
            .map_err(timeout)
            .and_then(|r| r.map_err(|e| e.to_string()));
        return DetailUpdate::Bars(id, bars);
    }
    let book = tokio::time::timeout(FETCH_TIMEOUT, market.fetch_book(&id, 10)).await;
    let book = book.map_err(timeout).and_then(|r| {
        r.map_err(|e| match e {
            VenueError::Unsupported(_) => {
                "free share feeds have no depth, Binance and Coinbase pairs do".to_string()
            }
            e => e.to_string(),
        })
    });
    DetailUpdate::Book(id, book)
}

pub(crate) fn now_ns() -> i64 {
    WallClock::new().now_ns()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn order_ticket_refuses_an_unknown_quote_currency() {
        let mut state = DeskState::new(Vec::new(), stockwise_types::Currency::USD, 5_000);
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        handle_submit_order(
            &mut state,
            &mut paper,
            &RiskLimits {
                max_order_notional: rust_decimal::Decimal::ONE_HUNDRED,
                max_position_weight_pct: rust_decimal::Decimal::ONE_HUNDRED,
                max_daily_loss: rust_decimal::Decimal::ONE_HUNDRED,
                kill_switch_armed: false,
            },
            "VWRL.L".into(),
            Side::Buy,
            rust_decimal::Decimal::ONE,
            Some(rust_decimal::Decimal::ONE),
            0,
        );
        assert!(
            state.status_line.contains("quote currency"),
            "{}",
            state.status_line
        );
    }

    #[test]
    fn a_limit_order_needs_a_live_price_and_not_just_its_own_limit() {
        let id: InstrumentId = "NVDA".parse().unwrap();
        let currency = stockwise_types::Currency::USD;
        let group = crate::WatchGroupState::new("us", vec![id.clone()]);
        let mut state = DeskState::new(vec![group], currency, 1_000);
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        paper
            .deposit(stockwise_types::Money::new(dec!(1000), currency))
            .unwrap();
        let limits = RiskLimits {
            max_order_notional: dec!(100000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(100000),
            kill_switch_armed: false,
        };
        let mut submit = |state: &mut DeskState, symbol: &str| {
            state.open_order_ticket();
            handle_submit_order(
                state,
                &mut paper,
                &limits,
                symbol.into(),
                Side::Buy,
                dec!(1),
                Some(dec!(150)),
                1,
            );
            paper.recent_fills(10).unwrap().len()
        };

        assert_eq!(submit(&mut state, "NVDA"), 0);
        let screen = crate::render_text(&state, 80, 24);
        assert!(screen.contains("no current price for NVDA"), "{screen}");
        assert_eq!(submit(&mut state, "MSFT"), 0);
        assert!(state.status_line.contains("not in this list"));

        state.apply_quote(&stockwise_types::Tick {
            instrument: id,
            ts_ns: 1,
            last: Price::try_new(dec!(141)).unwrap(),
            size: Qty::ZERO,
            bid: None,
            ask: None,
            session: stockwise_types::SessionState::Regular,
        });
        assert_eq!(submit(&mut state, "NVDA"), 0, "nobody updates that price");
        state.groups[0].rows[0].status = stockwise_venues::SymbolStatus::Polling;
        assert_eq!(submit(&mut state, "NVDA"), 1);
        state.groups[0].rows[0].last = Some(Price::try_new(dec!(151)).unwrap());
        assert_eq!(submit(&mut state, "NVDA"), 1);
        assert!(state.status_line.starts_with("WAITING"));
        assert_eq!(state.paper_positions[0].avg_unit_cost(), Some(dec!(141)));
    }

    /// Desk with a live price of 100 for `symbol`, and a ledger holding `cash`.
    fn quoted(symbol: &str, cash: &[&str]) -> (DeskState, PaperBackplane) {
        let usd = stockwise_types::Currency::USD;
        let group = crate::WatchGroupState::new("one", vec![symbol.parse().unwrap()]);
        let mut state = DeskState::new(vec![group], usd, 1_000);
        state.groups[0].rows[0].last = Some(Price::try_new(dec!(100)).unwrap());
        state.groups[0].rows[0].status = stockwise_venues::SymbolStatus::Polling;
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        for code in cash {
            let money = stockwise_types::Money::new(dec!(10000), code.parse().unwrap());
            paper.deposit(money).unwrap();
        }
        (state, paper)
    }

    const LIMITS: RiskLimits = RiskLimits {
        max_order_notional: dec!(100000),
        max_position_weight_pct: dec!(100),
        max_daily_loss: dec!(100000),
        kill_switch_armed: false,
    };

    fn market(state: &mut DeskState, paper: &mut PaperBackplane, symbol: &str, side: Side) {
        let symbol = symbol.to_string();
        handle_submit_order(state, paper, &LIMITS, symbol, side, dec!(10), None, 1);
    }

    #[test]
    fn a_german_share_is_booked_in_euros_and_pays_fees() {
        let (mut state, mut paper) = quoted("SAP.DE", &["USD", "EUR"]);
        market(&mut state, &mut paper, "SAP.DE", Side::Buy);
        let fills = paper.recent_fills(1).unwrap();
        let fee = &fills.first().expect(&state.status_line).fee;
        assert_eq!(fee.currency.code(), "EUR");
        assert!(fee.amount > dec!(0), "not a free US trade");
        assert_eq!(state.paper_positions[0].currency.code(), "EUR");
    }

    #[test]
    fn an_old_holding_closes_in_the_currency_it_was_booked_in() {
        let (mut state, mut paper) = quoted("AAPL", &["USD", "INR"]);
        let buy = OrderIntent::Submit {
            client_order_id: "old".into(),
            instrument: "AAPL".parse().unwrap(),
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        let price = Price::try_new(dec!(100)).unwrap();
        let inr = stockwise_types::Currency::INR;
        paper
            .execute_order(&buy, price, inr, &CostModel::none(), &LIMITS)
            .unwrap();
        market(&mut state, &mut paper, "AAPL", Side::Sell);
        let cash = paper.cash_balances().unwrap();
        let usd = cash.iter().find(|m| m.currency != inr).unwrap();
        assert_eq!(usd.amount, dec!(10000), "{}", state.status_line);
        assert_eq!(paper.recent_fills(9).unwrap().len(), 2);
        assert!(state.paper_positions.iter().all(|p| p.lots.is_empty()));
    }

    #[test]
    fn a_waiting_order_is_quoted_and_fills_on_a_later_price() {
        let (mut state, mut paper) = quoted("NVDA", &["USD"]);
        let (qty, limit) = (dec!(1), Some(dec!(90)));
        let symbol = "NVDA".to_string();
        handle_submit_order(
            &mut state,
            &mut paper,
            &LIMITS,
            symbol,
            Side::Buy,
            qty,
            limit,
            1,
        );
        assert!(
            state.status_line.starts_with("WAITING:"),
            "{}",
            state.status_line
        );
        // Also while another group is on screen.
        state.groups.clear();
        let nvda: InstrumentId = "NVDA".parse().unwrap();
        assert_eq!(state.quoted_instruments(), std::slice::from_ref(&nvda));

        let tick = |price| Tick {
            instrument: nvda.clone(),
            ts_ns: now_ns(),
            last: Price::try_new(price).unwrap(),
            size: Qty::ZERO,
            bid: None,
            ask: None,
            session: stockwise_types::SessionState::Regular,
        };
        assert!(!show_tick(&mut state, &mut paper, &LIMITS, tick(dec!(91))));
        assert!(show_tick(&mut state, &mut paper, &LIMITS, tick(dec!(89))));
        assert!(
            state.status_line.starts_with("WAITING ORDER FILLED"),
            "{}",
            state.status_line
        );
        assert!(state.waiting_orders.is_empty());
        assert_eq!(state.paper_positions[0].avg_unit_cost(), Some(dec!(89)));
    }

    /// Desk with prices for AAPL and NVDA, on an account that bought 10 AAPL at 100 weeks ago.
    fn old_holding() -> (DeskState, PaperBackplane) {
        let usd = stockwise_types::Currency::USD;
        let [aapl, nvda]: [InstrumentId; 2] = ["AAPL", "NVDA"].map(|s| s.parse().unwrap());
        let group = crate::WatchGroupState::new("us", vec![aapl.clone(), nvda]);
        let mut state = DeskState::new(vec![group], usd, 1_000);
        state.now_ns = now_ns();
        for row in &mut state.groups[0].rows {
            row.last = Some(Price::try_new(dec!(70)).unwrap());
            row.price_ts_ns = state.now_ns;
            row.status = stockwise_venues::SymbolStatus::Polling;
        }
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        paper
            .deposit(stockwise_types::Money::new(dec!(100000), usd))
            .unwrap();
        let buy = OrderIntent::Submit {
            client_order_id: "old".into(),
            instrument: aapl.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Market,
            tif: TimeInForce::Gtc,
        };
        let then = state.now_ns - 21 * 86_400_000_000_000;
        let (price, free) = (Price::try_new(dec!(100)).unwrap(), CostModel::none());
        let none = std::collections::BTreeMap::new();
        paper
            .submit_for_next_price(&buy, price, usd, &free, &LIMITS, &none, then)
            .unwrap();
        let tick = stockwise_engine::fill::price_quote(aapl, price, then);
        paper.on_market(&tick, &LIMITS, &none, then).unwrap();
        (state, paper)
    }

    /// Today's result with everything at `price`, and whether every start is known.
    fn today(
        paper: &PaperBackplane,
        price: rust_decimal::Decimal,
    ) -> (rust_decimal::Decimal, bool) {
        let price = Price::try_new(price).unwrap();
        let usd = stockwise_types::Currency::USD;
        let (today, unsure) = paper.ledger().today_pnl(usd, |_| Some(price)).unwrap();
        (today, unsure.is_empty())
    }

    #[test]
    fn a_stale_price_is_not_a_price_of_today() {
        for stale in [true, false] {
            let (mut state, mut paper) = old_holding();
            state.groups[0].rows[0].stale = stale;
            state.groups[0].rows[0].last = Some(Price::try_new(dec!(150)).unwrap());
            market(&mut state, &mut paper, "NVDA", Side::Buy);
            assert_eq!(
                paper.recent_fills(9).unwrap().len(),
                2,
                "{}",
                state.status_line
            );
            // From the cost of 100, or from the 150 seen today. NVDA was bought at 70 and slippage.
            let expected = if stale { dec!(0) } else { dec!(-500) };
            assert_eq!((today(&paper, dec!(100)).0 - dec!(300)).trunc(), expected);
        }
    }

    #[test]
    fn the_desk_passes_on_where_the_day_began() {
        let start = Some(stockwise_engine::StartPrice {
            price: Price::try_new(dec!(71)).unwrap(),
            day: now_ns().div_euclid(86_400_000_000_000),
        });
        for by_order in [true, false] {
            let (mut state, mut paper) = old_holding();
            state.groups[0].rows[0].start = start;
            if by_order {
                market(&mut state, &mut paper, "NVDA", Side::Buy);
            } else {
                let tick = Tick {
                    instrument: "NVDA".parse().unwrap(),
                    ts_ns: state.now_ns,
                    last: Price::try_new(dec!(70)).unwrap(),
                    size: Qty::ZERO,
                    bid: None,
                    ask: None,
                    session: stockwise_types::SessionState::Regular,
                };
                show_tick(&mut state, &mut paper, &LIMITS, tick);
            }
            let (result, known) = today(&paper, dec!(70));
            assert!(known);
            assert!(result <= dec!(-10) && result > dec!(-20), "{result}");
        }
    }

    #[test]
    fn a_price_after_hours_goes_without_a_date() {
        let (mut state, _) = old_holding();
        state.groups[0].rows[0].session = stockwise_types::SessionState::PostMarket;
        let dates = state.quote_dates();
        let ts = |symbol: &str| dates[&symbol.parse::<InstrumentId>().unwrap()].ts_ns;
        assert_eq!((ts("AAPL"), ts("NVDA")), (None, Some(state.now_ns)));
    }
}
