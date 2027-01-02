//! The panes beside the list: the order book, the paper account and the saved signals of one symbol, in as
//! little as 20 columns. The whole screen has more of each.

use super::*;
use crate::app::Account;
use crate::panes::Arrangement;
use stockwise_types::OrderType;

/// The edge and the title of a pane. The one with the focus is bright and has a mark.
fn frame_of(title: &str, focused: bool) -> Block<'static> {
    let (edge, mark) = if focused {
        (ACCENT, "> ")
    } else {
        (BORDER_MUTED, "")
    };
    Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(edge))
        .title(format!(" {mark}{title} "))
}

/// All panes that `shape` has room for.
pub(super) fn draw_panes(frame: &mut Frame<'_>, area: Rect, state: &DeskState, shape: Arrangement) {
    let wide = shape == Arrangement::Wide;
    let list = if wide {
        (area.width * 2 / 5).max(50)
    } else {
        area.width / 2
    };
    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(list), Constraint::Min(0)])
        .split(area);
    let below = (area.height * 7 / 20).max(9);
    let right = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(below)])
        .split(columns[1]);

    draw_lists(frame, columns[0], state, true);
    draw_chart_tab(frame, right[0], state, state.tab == DeskTab::Chart);
    let lower = state.lower();
    let panes: &[DeskTab] = if wide {
        &crate::panes::LOWER
    } else {
        std::slice::from_ref(&lower)
    };
    let places = Layout::default()
        .direction(Direction::Horizontal)
        .constraints(panes.iter().map(|_| Constraint::Fill(1)))
        .split(right[1]);
    for (pane, place) in panes.iter().zip(places.iter()) {
        let focused = state.tab == *pane;
        match pane {
            DeskTab::OrderBook => draw_book(frame, *place, state, focused),
            DeskTab::Execution => draw_paper(frame, *place, state, focused),
            _ => draw_signal(frame, *place, state, focused, false),
        }
    }
}

/// The best prices of both sides, with the spread between them.
fn draw_book(frame: &mut Frame<'_>, area: Rect, state: &DeskState, focused: bool) {
    let block = frame_of("Book", focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let muted = Style::default().fg(TEXT_MUTED);
    let filled = |book: &&OrderBookL2| !(book.bids.is_empty() && book.asks.is_empty());
    let Some(book) = state.book.as_ref().filter(filled) else {
        let why = Paragraph::new(state.book_note.as_str()).wrap(Wrap { trim: true });
        frame.render_widget(why.style(muted), inner);
        return;
    };
    let (bids, asks, most) = sorted_book_levels(book);
    let each = usize::from(inner.height.saturating_sub(1)) / 2;
    let bids = &bids[..bids.len().min(each)];
    let asks = &asks[..asks.len().min(each)];
    let width = usize::from(inner.width);
    let prices = bids.iter().chain(asks);
    let price = prices.map(|level| fmt_price(level.price.as_decimal()).len());
    let price = price.max().unwrap_or(0).min(width);
    // The bars get what the quantities leave, and at least four cells where there is room.
    let qty = bids.iter().chain(asks);
    let qty = qty.map(|level| fmt_qty(level.qty.as_decimal()).len());
    let qty = qty.max().unwrap_or(0).min(width.saturating_sub(price + 6));
    let qty = qty.max(7).min(width.saturating_sub(price + 1));
    let bar = width.saturating_sub(price + qty + 2);
    let line = |level: &BookLevel, color| {
        let amount = level.qty.as_decimal();
        let at = level.price.as_decimal();
        let at = fit::number(&fmt_price(at), at, price);
        let size = fit::number(&fmt_qty(amount), amount, qty);
        let fill = "█".repeat(depth_bar_len(amount, most, bar));
        Line::from(vec![
            Span::styled(format!("{at:>price$}"), Style::default().fg(color)),
            Span::raw(format!(" {size:>qty$} ")),
            Span::styled(fill, Style::default().fg(color)),
        ])
    };
    let mut lines: Vec<Line<'_>> = asks.iter().rev().map(|level| line(level, DOWN)).collect();
    let spread = book.spread().map_or_else(|| "—".into(), fmt_price);
    lines.push(Line::styled(format!("spread {spread}"), muted));
    lines.extend(bids.iter().map(|level| line(level, UP)));
    frame.render_widget(Paragraph::new(lines), inner);
}

/// `parts` in lines of at most `width` cells. A part stays whole, so that no price is apart from its name.
fn wrapped(parts: &[String], width: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for part in parts {
        match lines.last_mut() {
            Some(line) if line.chars().count() + 1 + part.chars().count() <= width => {
                line.push(' ');
                line.push_str(part);
            }
            _ => lines.push(truncate(part, width)),
        }
    }
    lines
}

/// What the paper account has of the symbol, and the limits for its next order.
fn draw_paper(frame: &mut Frame<'_>, area: Rect, state: &DeskState, focused: bool) {
    let title = match &state.account {
        Some(name) => format!("Paper & risk: {}", truncate(name, 12)),
        None => "Paper & risk".to_string(),
    };
    let block = frame_of(&title, focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let muted = Style::default().fg(TEXT_MUTED);
    let mut lines = Vec::new();
    if let Some(by) = state.halted_by() {
        let halted = Style::default().fg(DOWN).add_modifier(Modifier::BOLD);
        lines.push(Line::styled(format!("halted by {by}"), halted));
    }
    let Some(row) = state.selected_watch_row() else {
        lines.push(Line::styled("No symbol selected", muted));
        frame.render_widget(Paragraph::new(lines), inner);
        return;
    };
    let id = &row.instrument;
    let held = state.holding(Account::Paper, id);
    let mut row = row.clone();
    row.apply_position(held.as_ref());
    if state.changed_units.contains_key(id) {
        row.leave_unvalued();
    }
    let width = usize::from(inner.width);
    let amount = |name: &str, value: Decimal, unit: &str| {
        let room = width.saturating_sub(name.len() + unit.len() + 1);
        let value = fit::number(&fmt_decimal_compact(value, 2), value, room);
        format!("{name} {value}{unit}")
    };
    let currency = row.currency.map_or_else(String::new, |c| format!(" {c}"));
    if row.held {
        let cost = row.avg_cost.map(|cost| cost.as_decimal());
        let price = cost.map_or_else(|| "a mixed cost".to_string(), fmt_price);
        let whole = format!("{} held at {price}", fmt_qty(row.qty));
        if whole.chars().count() <= width {
            lines.push(Line::raw(whole));
        } else {
            let qty = fit::number(&fmt_qty(row.qty), row.qty, width.saturating_sub(5));
            lines.push(Line::raw(format!("held {qty}")));
            lines.extend(cost.map(|cost| Line::raw(amount("cost", cost, ""))));
        }
        let (text, style) = match row.unrealized_pnl {
            Some(pnl) => {
                let room = width.saturating_sub(currency.len());
                let text = fit::number(&fmt_signed_decimal(pnl, 2), pnl, room);
                (format!("{text}{currency}"), pnl_style(pnl))
            }
            None => ("no current value".to_string(), muted),
        };
        lines.push(Line::styled(text, style));
    } else {
        lines.push(Line::styled("Nothing held", muted));
    }
    let price_of = |price: &Price| fmt_price(price.as_decimal());
    for order in state.waiting_orders.iter().filter(|o| o.instrument == *id) {
        let qty = fmt_qty(order.qty.as_decimal());
        let mut parts = vec![format!("waits: {} {qty}", order.side)];
        match &order.order_type {
            OrderType::Market => {}
            OrderType::Limit { price } => parts.push(format!("at {}", price_of(price))),
            OrderType::Stop { trigger } => parts.push(format!("stop {}", price_of(trigger))),
            OrderType::StopLimit { trigger, limit } => {
                parts.push(format!("stop {}", price_of(trigger)));
                parts.push(format!("limit {}", price_of(limit)));
            }
        }
        // A price that is cut off could be read as another one, so a long order goes on in the next line.
        lines.extend(
            wrapped(&parts, width)
                .into_iter()
                .map(|line| Line::styled(line, Style::default().fg(WARN))),
        );
    }
    let cash = state
        .paper_cash
        .iter()
        .find(|m| Some(m.currency) == row.currency);
    if let Some(cash) = cash {
        lines.push(Line::styled(amount("cash", cash.amount, &currency), muted));
    }
    if let Some(limits) = &state.risk_limits {
        let weight = fmt_qty(limits.max_position_weight_pct);
        lines.push(Line::styled(format!("position max {weight}%"), muted));
        let order = amount("order max", limits.max_order_notional, "");
        lines.push(Line::styled(order, muted));
        let loss = amount("day loss max", limits.max_daily_loss, "");
        lines.push(Line::styled(loss, muted));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

/// What the user's own rules said about the symbol, and the note on it. Nothing is calculated here. `alone` it
/// has to name the symbol, because no list is beside it.
pub(super) fn draw_signal(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &DeskState,
    focused: bool,
    alone: bool,
) {
    let alone = state.selected_instrument().filter(|_| alone);
    let title = alone.map_or_else(
        || "Signal".to_string(),
        |id| format!("Signal · {}", crate::watchlists::shown(&id)),
    );
    let block = frame_of(&title, focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let muted = Style::default().fg(TEXT_MUTED);
    let Some(id) = state.selected_instrument() else {
        frame.render_widget(Paragraph::new("No symbol selected").style(muted), inner);
        return;
    };
    let mut lines = Vec::new();
    if let Some(note) = state.notes.get(&id) {
        lines.push(Line::raw(format!("Note: {note}")));
    }
    let said = state.said_about(&id);
    if said.is_empty() {
        let name = crate::watchlists::shown(&id);
        lines.push(Line::styled("No saved signal of the last 7 days.", muted));
        let ask = format!("stockwise signal check RULE --symbols {name}");
        lines.push(Line::styled(ask, muted));
    }
    lines.extend(said.into_iter().map(Line::raw));
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
}
