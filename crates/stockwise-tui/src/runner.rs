//! Live async terminal desk runner wired to `KeylessRouter` and `PaperBackplane`.

use crate::RestoreGuard;
use crate::app::{DeskCommand, DeskState};
use crate::ui;
use anyhow::Result;
use ratatui::crossterm::event::{self, Event};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use stockwise_bus::{Clock, WallClock};
use stockwise_engine::{CostModel, PaperBackplane};
use stockwise_types::{
    Bar, ExecutionEvent, InstrumentId, OrderBookL2, OrderIntent, OrderType, Price, Qty, RiskLimits,
    Side, Tick, TimeInForce,
};
use stockwise_venues::{KeylessRouter, MarketFeed, VenueError, ensure_bookable};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

const FETCH_TIMEOUT: Duration = Duration::from_secs(5);
const EVENT_POLL: Duration = Duration::from_millis(50);

enum DeskUpdate {
    Quotes(Vec<(InstrumentId, Result<Tick, String>)>),
    Bars(InstrumentId, Result<Vec<Bar>, String>),
    Book(InstrumentId, Result<Option<OrderBookL2>, String>),
    RefreshDone { ts_label: String },
}

/// Launch the interactive tabbed `ratatui` live trading desk against `KeylessRouter` and
/// a persistent SQLite `PaperBackplane`.
///
/// Terminal state is guaranteed to be restored on normal exit, error return, or panic via
/// [`RestoreGuard`]. Live broker order execution is intentionally never submitted from this TUI.
pub async fn run_desk(
    mut initial: DeskState,
    router: KeylessRouter,
    mut risk_limits: RiskLimits,
    cost_model: CostModel,
    paper_db_path: PathBuf,
) -> Result<()> {
    let mut paper = PaperBackplane::open(&paper_db_path)?;
    sync_paper_state(&mut initial, &paper)?;

    let armed = initial.kill_switch_armed || risk_limits.kill_switch_armed;
    initial.kill_switch_armed = armed;
    risk_limits.kill_switch_armed = armed;

    let mut terminal = ratatui::init();
    let _guard = RestoreGuard;

    let (tx, mut rx) = mpsc::unbounded_channel::<DeskUpdate>();
    let mut order_seq: u64 = 0;
    let refresh_interval = Duration::from_millis(initial.refresh_ms.max(500));

    // Kick off initial market data load immediately without blocking first render.
    spawn_full_refresh(&router, &initial, tx.clone());
    let mut refresh_in_flight = true;
    let mut last_refresh = Instant::now();

    loop {
        terminal.draw(|frame| ui::draw(frame, &initial))?;

        while let Ok(update) = rx.try_recv() {
            match update {
                DeskUpdate::Quotes(results) => {
                    let mut errs = 0_usize;
                    for (inst, res) in results {
                        match res {
                            Ok(tick) => initial.apply_quote(&tick),
                            Err(msg) => {
                                errs += 1;
                                initial.apply_quote_error(&inst, msg);
                            }
                        }
                    }
                    initial.sync_positions(&initial.paper_positions.clone());
                    if errs > 0 {
                        initial.status_line = format!("Updated with {errs} quote error(s)");
                    }
                }
                DeskUpdate::Bars(inst, res) => {
                    if initial.selected_instrument().as_ref() == Some(&inst) {
                        match res {
                            Ok(bars) => initial.bars = bars,
                            Err(msg) => {
                                initial.status_line =
                                    format!("Bars warning ({}): {msg}", inst.symbol());
                            }
                        }
                    }
                }
                DeskUpdate::Book(inst, res) => {
                    if initial.selected_instrument().as_ref() == Some(&inst) {
                        match res {
                            Ok(book) => initial.book = book,
                            Err(msg) => {
                                initial.status_line =
                                    format!("Book warning ({}): {msg}", inst.symbol());
                            }
                        }
                    }
                }
                DeskUpdate::RefreshDone { ts_label } => {
                    initial.last_updated = Some(ts_label);
                    refresh_in_flight = false;
                }
            }
        }

        if event::poll(EVENT_POLL)?
            && let Event::Key(key) = event::read()?
            && let Some(cmd) = initial.handle_key(key)
        {
            match cmd {
                DeskCommand::SubmitOrder {
                    symbol,
                    side,
                    qty,
                    limit,
                } => {
                    order_seq = order_seq.saturating_add(1);
                    handle_submit_order(
                        &mut initial,
                        &mut paper,
                        &cost_model,
                        &risk_limits,
                        symbol,
                        side,
                        qty,
                        limit,
                        order_seq,
                    );
                }
                DeskCommand::KillSwitchToggled(armed) => {
                    risk_limits.kill_switch_armed = armed;
                }
                DeskCommand::SelectInstrument(inst) => {
                    spawn_instrument_detail(&router, inst, tx.clone());
                }
                DeskCommand::RefreshNow => {
                    if !refresh_in_flight {
                        spawn_full_refresh(&router, &initial, tx.clone());
                        refresh_in_flight = true;
                        last_refresh = Instant::now();
                    }
                }
            }
        }

        if !refresh_in_flight && last_refresh.elapsed() >= refresh_interval {
            spawn_full_refresh(&router, &initial, tx.clone());
            refresh_in_flight = true;
            last_refresh = Instant::now();
        }

        if initial.should_quit {
            break;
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
    state.sync_positions(&state.paper_positions.clone());
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn handle_submit_order(
    state: &mut DeskState,
    paper: &mut PaperBackplane,
    cost_model: &CostModel,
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

    if let Err(e) = paper
        .positions()
        .map_err(|e| e.to_string())
        .and_then(|held| {
            ensure_bookable(&inst, side, Qty::new(qty), &held).map_err(|e| e.to_string())
        })
    {
        state.status_line = e.clone();
        set_ticket_error(state, e);
        return;
    }

    let marks = state.marks_map();
    let Some(reference_price) = marks.get(&inst).copied().or(limit_px) else {
        set_ticket_error(
            state,
            format!("No live quote or limit price available for {inst}"),
        );
        return;
    };

    let currency = inst.infer_currency(state.currency);
    let effective_cost = if inst.is_indian_market()
        || inst.venue() == "BINANCE"
        || inst.venue() == "COINBASE"
        || inst.symbol().ends_with("USDT")
        || inst.symbol().ends_with("-USD")
    {
        CostModel::for_instrument(&inst)
    } else {
        cost_model.clone()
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
        qty: Qty::new(qty),
        order_type,
        tif,
    };

    match paper.execute_order_with_marks(
        &intent,
        reference_price,
        currency,
        &effective_cost,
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
            state.status_line = format!("PAPER ACCEPTED: {venue_order_id} ({inst})");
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

fn spawn_full_refresh(
    router: &KeylessRouter,
    state: &DeskState,
    tx: mpsc::UnboundedSender<DeskUpdate>,
) {
    let symbols: Vec<InstrumentId> = state
        .active_group_state()
        .map(|g| g.symbols.clone())
        .unwrap_or_default();
    let selected = state.selected_instrument();
    let router = router.clone();

    tokio::spawn(async move {
        let mut join_set = JoinSet::new();
        for inst in symbols {
            let r = router.clone();
            join_set.spawn(async move {
                let res = match tokio::time::timeout(FETCH_TIMEOUT, r.fetch_quote(&inst)).await {
                    Ok(Ok(tick)) => Ok(tick),
                    Ok(Err(e)) => Err(e.to_string()),
                    Err(_) => Err("timeout".into()),
                };
                (inst, res)
            });
        }

        let mut quote_results = Vec::new();
        while let Some(joined) = join_set.join_next().await {
            if let Ok(pair) = joined {
                quote_results.push(pair);
            }
        }
        let _ = tx.send(DeskUpdate::Quotes(quote_results));

        if let Some(inst) = selected {
            fetch_detail_into(&router, inst, &tx).await;
        }

        let _ = tx.send(DeskUpdate::RefreshDone {
            ts_label: now_utc_hms(),
        });
    });
}

fn spawn_instrument_detail(
    router: &KeylessRouter,
    inst: InstrumentId,
    tx: mpsc::UnboundedSender<DeskUpdate>,
) {
    let router = router.clone();
    tokio::spawn(async move {
        fetch_detail_into(&router, inst, &tx).await;
    });
}

async fn fetch_detail_into(
    router: &KeylessRouter,
    inst: InstrumentId,
    tx: &mpsc::UnboundedSender<DeskUpdate>,
) {
    let bars_res =
        match tokio::time::timeout(FETCH_TIMEOUT, router.fetch_bars(&inst, "1d", 60)).await {
            Ok(Ok(bars)) => Ok(bars),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("timeout".into()),
        };
    let _ = tx.send(DeskUpdate::Bars(inst.clone(), bars_res));

    let book_res = match tokio::time::timeout(FETCH_TIMEOUT, router.fetch_book(&inst, 10)).await {
        Ok(Ok(book)) => Ok(Some(book)),
        Ok(Err(VenueError::Unsupported(_))) => Ok(None),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("timeout".into()),
    };
    let _ = tx.send(DeskUpdate::Book(inst, book_res));
}

fn now_utc_hms() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
        % 86_400;
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_ticket_refuses_an_unknown_quote_currency() {
        let mut state = DeskState {
            tab: crate::app::DeskTab::Watchlist,
            active_group: 0,
            groups: Vec::new(),
            selected_row: 0,
            sort: crate::app::SortOrder::ChangePct,
            currency: stockwise_types::Currency::USD,
            refresh_ms: 5_000,
            kill_switch_armed: false,
            status_line: String::new(),
            last_updated: None,
            bars: Vec::new(),
            book: None,
            paper_cash: Vec::new(),
            paper_positions: Vec::new(),
            recent_fills: Vec::new(),
            order_ticket: None,
            should_quit: false,
        };
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        handle_submit_order(
            &mut state,
            &mut paper,
            &CostModel::none(),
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
}
