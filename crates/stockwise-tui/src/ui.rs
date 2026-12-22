//! Pure `ratatui` rendering for the StockWise live terminal trading desk.

use crate::app::{DeskState, DeskTab, OrderTicket, WatchRow};
use crate::totals::Total;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use stockwise_engine::{EmaState, RsiState, SmaState};
use stockwise_types::{Bar, BookLevel, OrderBookL2, Price, Side};

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::Marker;
use ratatui::text::{Line, Span};
use ratatui::widgets::canvas::{Canvas, Line as CanvasLine, Rectangle};
use ratatui::widgets::{
    Block, Borders, Cell, Clear, Paragraph, Row, Sparkline, Table, TableState, Wrap,
};

const BG_BAR: Color = Color::Rgb(18, 22, 28);
const BORDER_MUTED: Color = Color::DarkGray;
const ACCENT: Color = Color::Cyan;
const UP: Color = Color::Green;
const DOWN: Color = Color::Red;
const WARN: Color = Color::Yellow;
const TEXT_MUTED: Color = Color::Gray;
const ROW_SELECTED_BG: Color = Color::Rgb(36, 48, 64);

/// Render the entire StockWise terminal desk into `frame`.
pub fn draw(frame: &mut Frame<'_>, state: &DeskState) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(u16::from(!state.status_line.is_empty())),
            Constraint::Length(1),
        ])
        .split(area);

    draw_header(frame, chunks[0], state);

    match state.tab {
        DeskTab::Watchlist => draw_watchlist_tab(frame, chunks[1], state),
        DeskTab::Chart => draw_chart_tab(frame, chunks[1], state),
        DeskTab::OrderBook => draw_orderbook_tab(frame, chunks[1], state),
        DeskTab::Execution => draw_execution_tab(frame, chunks[1], state),
    }

    draw_status(frame, chunks[2], state);
    draw_footer(frame, chunks[3]);

    if let Some(ticket) = &state.order_ticket {
        draw_order_ticket_modal(frame, area, ticket, state.kill_switch_armed);
    }
}

fn draw_header(frame: &mut Frame<'_>, area: Rect, state: &DeskState) {
    let mut spans = vec![
        Span::styled(
            " StockWise v0.9 ",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::styled("│ ", Style::default().fg(BORDER_MUTED)),
    ];

    for tab in DeskTab::ALL {
        let active = tab == state.tab;
        let label = format!("[{}] {}", tab.number(), tab.short_label());
        let style = if active {
            Style::default()
                .fg(Color::Black)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(TEXT_MUTED)
        };
        spans.push(Span::styled(label, style));
        spans.push(Span::raw(" "));
    }

    spans.push(Span::styled("│", Style::default().fg(BORDER_MUTED)));

    if state.kill_switch_armed {
        spans.push(Span::styled(
            " HALTED ",
            Style::default()
                .fg(Color::White)
                .bg(DOWN)
                .add_modifier(Modifier::BOLD),
        ));
    } else {
        spans.push(Span::styled(
            " PAPER ",
            Style::default()
                .fg(Color::Black)
                .bg(WARN)
                .add_modifier(Modifier::BOLD),
        ));
    }

    spans.push(Span::raw(" "));
    spans.push(Span::styled(
        format!("{} ", state.currency),
        Style::default().fg(Color::White),
    ));

    if let Some(ts) = &state.last_updated {
        spans.push(Span::styled("│ ", Style::default().fg(BORDER_MUTED)));
        spans.push(Span::styled(
            format!("{ts} "),
            Style::default().fg(TEXT_MUTED),
        ));
    }

    let header = Paragraph::new(Line::from(spans)).style(Style::default().bg(BG_BAR));
    frame.render_widget(header, area);
}

/// The last thing that happened, on a line of its own so that it is never cut off by tabs.
fn draw_status(frame: &mut Frame<'_>, area: Rect, state: &DeskState) {
    let color = if state.kill_switch_armed { DOWN } else { WARN };
    let status =
        Paragraph::new(format!(" {}", state.status_line)).style(Style::default().fg(color));
    frame.render_widget(status, area);
}

fn draw_footer(frame: &mut Frame<'_>, area: Rect) {
    let text = if area.width >= 128 {
        " 1-4 Tabs  Tab Group  a Account  j/k Move  s Sort  o Order  ! Kill-Switch  r Refresh  q Quit  (Educational — see DISCLAIMER.md)"
    } else {
        " 1-4 Tabs Tab Group a Account j/k Move s Sort o Order ! Halt r Refresh q Quit"
    };
    let footer = Paragraph::new(text).style(Style::default().fg(TEXT_MUTED).bg(BG_BAR));
    frame.render_widget(footer, area);
}

fn draw_watchlist_tab(frame: &mut Frame<'_>, area: Rect, state: &DeskState) {
    let group_name = state
        .active_group_state()
        .map_or("None", |g| g.name.as_str());
    let rows = state.sorted_rows();

    let mut first = vec![
        Span::styled(
            format!(" {}", state.account().label()),
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" │ Group: ", Style::default().fg(TEXT_MUTED)),
        Span::styled(
            group_name,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" │ Sort: ", Style::default().fg(TEXT_MUTED)),
        Span::styled(state.sort.label(), Style::default().fg(ACCENT)),
        Span::styled(
            format!(" │ {} symbols", rows.len()),
            Style::default().fg(TEXT_MUTED),
        ),
    ];
    if state.kill_switch_armed {
        first.push(Span::styled(" │ ", Style::default().fg(BORDER_MUTED)));
        first.push(Span::styled(
            "KILL-SWITCH ARMED (HALTED)",
            Style::default().fg(DOWN).add_modifier(Modifier::BOLD),
        ));
    }
    let mut lines = vec![Line::from(first)];
    lines.extend(total_lines(state));

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(lines.len() as u16 + 2),
            Constraint::Min(5),
        ])
        .split(area);

    let summary = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(if state.kill_switch_armed {
                DOWN
            } else {
                BORDER_MUTED
            }))
            .title(" Watchlist Summary "),
    );
    frame.render_widget(summary, chunks[0]);

    // Bid, ask, spread and average cost need a wide screen; clipped numbers would mislead.
    let wide = area.width >= 116;
    let mut columns = vec![
        ("SYMBOL", 11, false),
        ("STATE", 11, false),
        ("LAST", 10, true),
        ("CCY", 4, false),
        ("CHG%", 7, true),
    ];
    if wide {
        columns.extend([("BID", 9, true), ("ASK", 9, true), ("SPREAD", 7, true)]);
    }
    columns.push(("QTY", 7, true));
    if wide {
        columns.push(("AVG", 9, true));
    }
    columns.extend([("VALUE", 11, true), ("U.PNL", 10, true)]);

    let align = |right| {
        if right {
            Alignment::Right
        } else {
            Alignment::Left
        }
    };
    let header = Row::new(
        columns
            .iter()
            .map(|(name, _, right)| Cell::from(Line::from(*name).alignment(align(*right)))),
    )
    .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD));

    let table_rows = rows.iter().map(|row| {
        Row::new(columns.iter().map(|(name, width, right)| {
            let (text, style) = watch_cell(row, name, *width, state.now_ns);
            Cell::from(Line::from(text).alignment(align(*right))).style(style)
        }))
    });
    let table_rows: Vec<Row<'_>> = table_rows.collect();
    let widths = columns.iter().map(|(name, width, _)| match *name {
        "SYMBOL" => Constraint::Min(*width),
        _ => Constraint::Length(*width),
    });

    let title = if rows.is_empty() {
        " Watchlist (no symbols: add some with --watch or in stockwise.toml) ".to_string()
    } else {
        format!(" Watchlist — {group_name} ")
    };
    let detail = state.selected_watch_row().map_or_else(String::new, |row| {
        let max = usize::from(area.width).saturating_sub(6);
        format!(" {} ", truncate(&row.state_detail(state.now_ns), max))
    });

    let table = Table::new(table_rows, widths)
        .header(header)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(BORDER_MUTED))
                .title(title)
                .title_bottom(detail),
        )
        .row_highlight_style(
            Style::default()
                .bg(ROW_SELECTED_BG)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▸ ");

    let mut table_state = TableState::default();
    if !rows.is_empty() {
        table_state.select(Some(state.selected_row.min(rows.len() - 1)));
    }
    frame.render_stateful_widget(table, chunks[1], &mut table_state);
}

/// One line per currency held, then everything in the configured currency if that is possible.
fn total_lines(state: &DeskState) -> Vec<Line<'static>> {
    let totals = state.totals();
    let amounts = |total: &Total, mark: &str| {
        let scale = total.currency.minor_scale().min(2);
        vec![
            Span::styled(
                format!(
                    " {mark}{} {}",
                    total.currency,
                    fmt_decimal_compact(total.value, scale)
                ),
                Style::default().fg(Color::White),
            ),
            Span::styled("  P&L ", Style::default().fg(TEXT_MUTED)),
            Span::styled(fmt_signed_decimal(total.pnl, scale), pnl_style(total.pnl)),
        ]
    };
    let mut lines: Vec<Line<'static>> = totals
        .by_currency
        .iter()
        .map(|total| Line::from(amounts(total, "")))
        .collect();
    let foreign = |t: &Total| t.currency != state.currency;
    match &totals.converted {
        Some((total, source)) => {
            let mut spans = amounts(total, "All ≈ ");
            spans.push(Span::styled(
                format!("  ({source})"),
                Style::default().fg(TEXT_MUTED),
            ));
            lines.push(Line::from(spans));
        }
        None if totals.by_currency.iter().any(foreign) => lines.push(Line::styled(
            format!(
                " No total in {}: waiting for a current exchange rate",
                state.currency
            ),
            Style::default().fg(TEXT_MUTED),
        )),
        None => {}
    }
    if totals.left_out > 0 {
        lines.push(Line::styled(
            format!(
                " Without {} holding(s) with no price or no known currency",
                totals.left_out
            ),
            Style::default().fg(WARN),
        ));
    }
    lines
}

/// Text and style of `row` in the column called `name`, `width` cells wide.
fn watch_cell(row: &WatchRow, name: &str, width: u16, now_ns: i64) -> (String, Style) {
    let muted = Style::default().fg(TEXT_MUTED);
    let dash = || ("—".to_string(), muted);
    let price = |price: Option<Price>, style| {
        price.map_or_else(dash, |p| (fmt_price(p.as_decimal()), style))
    };
    let width = usize::from(width);
    let amount = |value: Option<Decimal>, signed: bool| {
        value.map_or_else(dash, |v| {
            let style = if signed {
                pnl_style(v)
            } else {
                Style::default().fg(Color::White)
            };
            (fmt_amount(v, signed, width), style)
        })
    };
    match name {
        "SYMBOL" => (
            row.instrument.symbol().to_string(),
            Style::default().fg(Color::White),
        ),
        "LAST" => price(row.last, Style::default()),
        "STATE" => {
            let label = row.state_label(now_ns);
            let color = match label.chars().next() {
                Some('✕') => DOWN,
                Some('!' | '↯') => WARN,
                Some('●') => UP,
                _ => TEXT_MUTED,
            };
            (label.to_string(), Style::default().fg(color))
        }
        "CCY" => (row.currency.map_or("?".into(), |c| c.to_string()), muted),
        "CHG%" => row
            .change_pct
            .map_or_else(dash, |v| (fmt_pct(v), pnl_style(v))),
        "BID" => price(row.bid, Style::default().fg(UP)),
        "ASK" => price(row.ask, Style::default().fg(DOWN)),
        "SPREAD" => row.spread.map_or_else(dash, |v| (fmt_price(v), muted)),
        "QTY" if row.held => {
            let text = fmt_qty(row.qty);
            let fits = text.chars().count() <= width;
            (
                if fits {
                    text
                } else {
                    fmt_amount(row.qty, false, width)
                },
                pnl_style(row.qty),
            )
        }
        "AVG" => price(row.avg_cost, muted),
        "VALUE" => amount(row.market_value, false),
        "U.PNL" => amount(row.unrealized_pnl, true),
        _ => dash(),
    }
}

/// An amount that always fits `width`: fewer decimals first, then thousands, millions, ...
fn fmt_amount(val: Decimal, signed: bool, width: usize) -> String {
    let plus = if signed && val > Decimal::ZERO {
        "+"
    } else {
        ""
    };
    let whole = [(2, 0_u32, ""), (0, 0, "")];
    let scaled = [
        (2, 3, "K"),
        (2, 6, "M"),
        (2, 9, "B"),
        (2, 12, "T"),
        (0, 12, "T"),
    ];
    let mut text = String::new();
    for (dp, power, unit) in whole.into_iter().chain(scaled) {
        let shown = val / Decimal::from(10_i64.pow(power));
        text = format!("{plus}{:.*}{unit}", dp, shown.round_dp(dp as u32));
        if text.chars().count() <= width {
            break;
        }
    }
    text
}

fn draw_chart_tab(frame: &mut Frame<'_>, area: Rect, state: &DeskState) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(4),
            Constraint::Min(6),
            Constraint::Length(4),
        ])
        .split(area);

    let symbol_label = state
        .selected_instrument()
        .map_or_else(|| "No selection".into(), |id| id.to_string());

    let indicators = compute_indicators(&state.bars);
    let last_sma = indicators.last_sma;
    let last_ema = indicators.last_ema;
    let last_rsi = indicators.last_rsi;

    let last_px = state
        .bars
        .last()
        .map(|b| fmt_price(b.close.as_decimal()))
        .or_else(|| {
            state
                .selected_watch_row()
                .and_then(|r| r.last)
                .map(|p| fmt_price(p.as_decimal()))
        })
        .unwrap_or_else(|| "—".into());

    let rsi_style = match last_rsi {
        Some(v) if v >= 70.0 => Style::default().fg(DOWN).add_modifier(Modifier::BOLD),
        Some(v) if v <= 30.0 => Style::default().fg(UP).add_modifier(Modifier::BOLD),
        Some(_) => Style::default().fg(Color::White),
        None => Style::default().fg(TEXT_MUTED),
    };

    let info_lines = vec![
        Line::from(vec![
            Span::styled(
                format!(" {symbol_label} "),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("│ Last: ", Style::default().fg(TEXT_MUTED)),
            Span::styled(last_px, Style::default().fg(ACCENT)),
            Span::styled(
                format!(" │ Bars: {}", state.bars.len()),
                Style::default().fg(TEXT_MUTED),
            ),
        ]),
        Line::from(vec![
            Span::styled(" SMA(20): ", Style::default().fg(TEXT_MUTED)),
            Span::styled(fmt_opt_f64(last_sma, 2), Style::default().fg(WARN)),
            Span::styled(" │ EMA(9): ", Style::default().fg(TEXT_MUTED)),
            Span::styled(fmt_opt_f64(last_ema, 2), Style::default().fg(ACCENT)),
            Span::styled(" │ RSI(14): ", Style::default().fg(TEXT_MUTED)),
            Span::styled(fmt_opt_f64(last_rsi, 1), rsi_style),
        ]),
    ];

    let info = Paragraph::new(info_lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(BORDER_MUTED))
            .title(" Chart & Streaming Indicators "),
    );
    frame.render_widget(info, chunks[0]);

    if state.bars.is_empty() {
        let placeholder = Paragraph::new(format!("\n{}", state.bars_note))
            .wrap(Wrap { trim: true })
            .alignment(Alignment::Center)
            .style(Style::default().fg(TEXT_MUTED))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(BORDER_MUTED))
                    .title(" OHLC Candles "),
            );
        frame.render_widget(placeholder, chunks[1]);

        let empty_vol = Paragraph::new("No volume data")
            .alignment(Alignment::Center)
            .style(Style::default().fg(TEXT_MUTED))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(BORDER_MUTED))
                    .title(" Volume "),
            );
        frame.render_widget(empty_vol, chunks[2]);
        return;
    }

    let chart_split = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(11), Constraint::Min(10)])
        .split(chunks[1]);

    let (min_px, max_px) = bar_price_bounds(&state.bars);
    let mid_px = (min_px + max_px) / 2.0;

    let y_axis_lines = build_y_axis_labels(chart_split[0].height, max_px, mid_px, min_px);
    let y_axis = Paragraph::new(y_axis_lines)
        .alignment(Alignment::Right)
        .style(Style::default().fg(TEXT_MUTED))
        .block(
            Block::default()
                .borders(Borders::LEFT | Borders::TOP | Borders::BOTTOM)
                .border_style(Style::default().fg(BORDER_MUTED)),
        );
    frame.render_widget(y_axis, chart_split[0]);

    let bars = &state.bars;
    let x_max = (bars.len().max(1)) as f64;
    let span_y = (max_px - min_px).max(1e-6);
    let y_lo = min_px - span_y * 0.06;
    let y_hi = max_px + span_y * 0.06;

    let canvas = Canvas::default()
        .block(
            Block::default()
                .borders(Borders::RIGHT | Borders::TOP | Borders::BOTTOM)
                .border_style(Style::default().fg(BORDER_MUTED))
                .title(" OHLC Candles  [SMA20: yellow  EMA9: cyan] "),
        )
        .marker(Marker::Braille)
        .x_bounds([-0.5, x_max - 0.5])
        .y_bounds([y_lo, y_hi])
        .paint(|ctx| {
            for (idx, bar) in bars.iter().enumerate() {
                let x = idx as f64;
                let o = bar.open.as_decimal().to_f64().unwrap_or(min_px);
                let h = bar.high.as_decimal().to_f64().unwrap_or(o);
                let l = bar.low.as_decimal().to_f64().unwrap_or(o);
                let c = bar.close.as_decimal().to_f64().unwrap_or(o);
                let color = if c >= o { UP } else { DOWN };

                ctx.draw(&CanvasLine {
                    x1: x,
                    y1: l,
                    x2: x,
                    y2: h,
                    color,
                });

                let body_lo = o.min(c);
                let body_h = (o - c).abs().max(span_y * 0.015);
                ctx.draw(&Rectangle {
                    x: x - 0.25,
                    y: body_lo,
                    width: 0.5,
                    height: body_h,
                    color,
                });
            }

            paint_series(ctx, &indicators.sma_series, WARN);
            paint_series(ctx, &indicators.ema_series, ACCENT);
        });
    frame.render_widget(canvas, chart_split[1]);

    let vol_data: Vec<u64> = bars
        .iter()
        .map(|b| {
            let v = b.volume.to_f64().unwrap_or(0.0);
            if v.is_finite() && v > 0.0 {
                v.round().min(u64::MAX as f64) as u64
            } else {
                0
            }
        })
        .collect();
    let sparkline = Sparkline::default()
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(BORDER_MUTED))
                .title(" Volume "),
        )
        .data(&vol_data)
        .style(Style::default().fg(ACCENT));
    frame.render_widget(sparkline, chunks[2]);
}

fn paint_series(
    ctx: &mut ratatui::widgets::canvas::Context<'_>,
    series: &[Option<f64>],
    color: Color,
) {
    let mut prev: Option<(f64, f64)> = None;
    for (idx, val) in series.iter().enumerate() {
        if let Some(y) = val.filter(|v| v.is_finite()) {
            let cur = (idx as f64, y);
            if let Some(p) = prev {
                ctx.draw(&CanvasLine {
                    x1: p.0,
                    y1: p.1,
                    x2: cur.0,
                    y2: cur.1,
                    color,
                });
            }
            prev = Some(cur);
        } else {
            prev = None;
        }
    }
}

struct IndicatorSnapshot {
    sma_series: Vec<Option<f64>>,
    ema_series: Vec<Option<f64>>,
    last_sma: Option<f64>,
    last_ema: Option<f64>,
    last_rsi: Option<f64>,
}

fn compute_indicators(bars: &[Bar]) -> IndicatorSnapshot {
    let mut sma = SmaState::new(20);
    let mut ema = EmaState::new(9);
    let mut rsi = RsiState::new(14);

    let mut sma_series = Vec::with_capacity(bars.len());
    let mut ema_series = Vec::with_capacity(bars.len());
    let mut last_sma = None;
    let mut last_ema = None;
    let mut last_rsi = None;

    for bar in bars {
        let close = bar.close.as_decimal().to_f64().unwrap_or(f64::NAN);
        let s = sma.update(close);
        let e = ema.update(close);
        let r = rsi.update(close);
        sma_series.push(s);
        ema_series.push(e);
        last_sma = s;
        last_ema = e;
        last_rsi = r;
    }

    IndicatorSnapshot {
        sma_series,
        ema_series,
        last_sma,
        last_ema,
        last_rsi,
    }
}

fn bar_price_bounds(bars: &[Bar]) -> (f64, f64) {
    let mut min_p = f64::INFINITY;
    let mut max_p = f64::NEG_INFINITY;
    for bar in bars {
        if let Some(l) = bar.low.as_decimal().to_f64()
            && l.is_finite()
        {
            min_p = min_p.min(l);
        }
        if let Some(h) = bar.high.as_decimal().to_f64()
            && h.is_finite()
        {
            max_p = max_p.max(h);
        }
    }
    if !min_p.is_finite() || !max_p.is_finite() {
        (0.0, 1.0)
    } else if (max_p - min_p).abs() < 1e-12 {
        (min_p * 0.99, max_p * 1.01)
    } else {
        (min_p, max_p)
    }
}

fn build_y_axis_labels(height: u16, max_px: f64, mid_px: f64, min_px: f64) -> Vec<Line<'static>> {
    let inner = height.saturating_sub(2) as usize;
    if inner == 0 {
        return Vec::new();
    }
    let mut lines = vec![Line::from(""); inner];
    lines[0] = Line::from(format!("{max_px:.2}"));
    if inner >= 3 {
        lines[inner / 2] = Line::from(format!("{mid_px:.2}"));
    }
    if inner >= 2 {
        lines[inner - 1] = Line::from(format!("{min_px:.2}"));
    }
    lines
}

fn draw_orderbook_tab(frame: &mut Frame<'_>, area: Rect, state: &DeskState) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(0)])
        .split(area);

    let symbol_label = state
        .book
        .as_ref()
        .map(|b| b.instrument.to_string())
        .or_else(|| state.selected_instrument().map(|id| id.to_string()))
        .unwrap_or_else(|| "No selection".into());

    let (best_bid, best_ask, mid, spread, depth_label) = match &state.book {
        Some(book) => (
            book.best_bid()
                .map_or_else(|| "—".into(), |p| fmt_price(p.as_decimal())),
            book.best_ask()
                .map_or_else(|| "—".into(), |p| fmt_price(p.as_decimal())),
            book.mid().map_or_else(|| "—".into(), fmt_price),
            book.spread().map_or_else(|| "—".into(), fmt_price),
            format!("{}B/{}A", book.bids.len(), book.asks.len()),
        ),
        None => ("—".into(), "—".into(), "—".into(), "—".into(), "0".into()),
    };

    let header = Paragraph::new(Line::from(vec![
        Span::styled(
            format!(" {symbol_label} "),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("│ Bid: ", Style::default().fg(TEXT_MUTED)),
        Span::styled(best_bid, Style::default().fg(UP)),
        Span::styled(" │ Ask: ", Style::default().fg(TEXT_MUTED)),
        Span::styled(best_ask, Style::default().fg(DOWN)),
        Span::styled(" │ Mid: ", Style::default().fg(TEXT_MUTED)),
        Span::styled(mid, Style::default().fg(ACCENT)),
        Span::styled(" │ Spread: ", Style::default().fg(TEXT_MUTED)),
        Span::styled(spread, Style::default().fg(Color::White)),
        Span::styled(
            format!(" │ Levels: {depth_label}"),
            Style::default().fg(TEXT_MUTED),
        ),
    ]))
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(BORDER_MUTED))
            .title(" Level-2 Order Book "),
    );
    frame.render_widget(header, chunks[0]);

    let Some(book) = &state.book else {
        let placeholder = Paragraph::new(format!("\n{}", state.book_note))
            .wrap(Wrap { trim: true })
            .alignment(Alignment::Center)
            .style(Style::default().fg(TEXT_MUTED))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(BORDER_MUTED))
                    .title(" Depth of Market "),
            );
        frame.render_widget(placeholder, chunks[1]);
        return;
    };

    if book.bids.is_empty() && book.asks.is_empty() {
        let placeholder = Paragraph::new("\nOrder book snapshot is empty.")
            .alignment(Alignment::Center)
            .style(Style::default().fg(TEXT_MUTED))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(BORDER_MUTED))
                    .title(" Depth of Market "),
            );
        frame.render_widget(placeholder, chunks[1]);
        return;
    }

    let sides = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(chunks[1]);

    let (bids, asks, max_qty) = sorted_book_levels(book);
    let bar_width = (sides[0].width.saturating_sub(26) as usize).clamp(4, 24);

    let bid_rows = build_bid_rows(&bids, max_qty, bar_width);
    let bid_table = Table::new(
        bid_rows,
        [
            Constraint::Min(bar_width as u16),
            Constraint::Length(9),
            Constraint::Length(11),
        ],
    )
    .header(
        Row::new([
            Cell::from("DEPTH"),
            Cell::from("QTY"),
            Cell::from("BID PRICE"),
        ])
        .style(Style::default().fg(UP).add_modifier(Modifier::BOLD)),
    )
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(BORDER_MUTED))
            .title(" BIDS "),
    );
    frame.render_widget(bid_table, sides[0]);

    let ask_rows = build_ask_rows(&asks, max_qty, bar_width);
    let ask_table = Table::new(
        ask_rows,
        [
            Constraint::Length(11),
            Constraint::Length(9),
            Constraint::Min(bar_width as u16),
        ],
    )
    .header(
        Row::new([
            Cell::from("ASK PRICE"),
            Cell::from("QTY"),
            Cell::from("DEPTH"),
        ])
        .style(Style::default().fg(DOWN).add_modifier(Modifier::BOLD)),
    )
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(BORDER_MUTED))
            .title(" ASKS "),
    );
    frame.render_widget(ask_table, sides[1]);
}

fn sorted_book_levels(book: &OrderBookL2) -> (Vec<BookLevel>, Vec<BookLevel>, Decimal) {
    let mut bids: Vec<BookLevel> = book
        .bids
        .iter()
        .copied()
        .filter(|l| l.qty.as_decimal() > Decimal::ZERO)
        .collect();
    bids.sort_by_key(|a| std::cmp::Reverse(a.price));

    let mut asks: Vec<BookLevel> = book
        .asks
        .iter()
        .copied()
        .filter(|l| l.qty.as_decimal() > Decimal::ZERO)
        .collect();
    asks.sort_by_key(|a| a.price);

    let max_qty = bids
        .iter()
        .chain(asks.iter())
        .map(|l| l.qty.as_decimal())
        .fold(Decimal::ZERO, Decimal::max);

    (bids, asks, max_qty)
}

fn build_bid_rows(bids: &[BookLevel], max_qty: Decimal, bar_width: usize) -> Vec<Row<'static>> {
    bids.iter()
        .map(|lvl| {
            let fill = depth_bar_len(lvl.qty.as_decimal(), max_qty, bar_width);
            let pad = bar_width.saturating_sub(fill);
            let bar = format!("{}{}", " ".repeat(pad), "█".repeat(fill));
            Row::new([
                Cell::from(bar).style(Style::default().fg(UP)),
                Cell::from(fmt_qty(lvl.qty.as_decimal())),
                Cell::from(fmt_price(lvl.price.as_decimal()))
                    .style(Style::default().fg(UP).add_modifier(Modifier::BOLD)),
            ])
        })
        .collect()
}

fn build_ask_rows(asks: &[BookLevel], max_qty: Decimal, bar_width: usize) -> Vec<Row<'static>> {
    asks.iter()
        .map(|lvl| {
            let fill = depth_bar_len(lvl.qty.as_decimal(), max_qty, bar_width);
            let bar = "█".repeat(fill);
            Row::new([
                Cell::from(fmt_price(lvl.price.as_decimal()))
                    .style(Style::default().fg(DOWN).add_modifier(Modifier::BOLD)),
                Cell::from(fmt_qty(lvl.qty.as_decimal())),
                Cell::from(bar).style(Style::default().fg(DOWN)),
            ])
        })
        .collect()
}

fn depth_bar_len(qty: Decimal, max_qty: Decimal, bar_width: usize) -> usize {
    if max_qty <= Decimal::ZERO || qty <= Decimal::ZERO || bar_width == 0 {
        return 0;
    }
    let ratio = (qty / max_qty).to_f64().unwrap_or(0.0).clamp(0.0, 1.0);
    (ratio * bar_width as f64)
        .round()
        .clamp(1.0, bar_width as f64) as usize
}

fn draw_execution_tab(frame: &mut Frame<'_>, area: Rect, state: &DeskState) {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(6),
            Constraint::Percentage(35),
            Constraint::Min(0),
        ])
        .split(area);

    let top = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(vertical[0]);

    let cash_rows: Vec<Row<'_>> = if state.paper_cash.is_empty() {
        vec![Row::new([
            Cell::from("—").style(Style::default().fg(TEXT_MUTED)),
            Cell::from("No paper cash deposited").style(Style::default().fg(TEXT_MUTED)),
        ])]
    } else {
        state
            .paper_cash
            .iter()
            .map(|m| {
                Row::new([
                    Cell::from(m.currency.code()).style(Style::default().fg(ACCENT)),
                    Cell::from(fmt_decimal_compact(m.amount, m.currency.minor_scale())),
                ])
            })
            .collect()
    };

    let cash_table = Table::new(cash_rows, [Constraint::Length(10), Constraint::Min(12)])
        .header(
            Row::new([Cell::from("CCY"), Cell::from("BALANCE")])
                .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)),
        )
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(BORDER_MUTED))
                .title(" Paper Cash "),
        );
    frame.render_widget(cash_table, top[0]);

    let risk_lines = if state.kill_switch_armed {
        vec![
            Line::from(vec![
                Span::styled("Kill-Switch: ", Style::default().fg(TEXT_MUTED)),
                Span::styled(
                    "ARMED — HALTED",
                    Style::default().fg(DOWN).add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(Span::styled(
                "Only reducing orders & cancels pass",
                Style::default().fg(DOWN),
            )),
            Line::from(vec![
                Span::styled("Mode: ", Style::default().fg(TEXT_MUTED)),
                Span::styled("PAPER ONLY  (! to disarm)", Style::default().fg(WARN)),
            ]),
        ]
    } else {
        vec![
            Line::from(vec![
                Span::styled("Kill-Switch: ", Style::default().fg(TEXT_MUTED)),
                Span::styled(
                    "DISARMED (ACTIVE)",
                    Style::default().fg(UP).add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(vec![
                Span::styled("Mode: ", Style::default().fg(TEXT_MUTED)),
                Span::styled("PAPER ONLY  (live disabled)", Style::default().fg(WARN)),
            ]),
            Line::from(vec![
                Span::styled("Refresh: ", Style::default().fg(TEXT_MUTED)),
                Span::styled(
                    format!("{}ms  (! to halt)", state.refresh_ms),
                    Style::default().fg(Color::White),
                ),
            ]),
        ]
    };

    let risk_panel = Paragraph::new(risk_lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(if state.kill_switch_armed {
                DOWN
            } else {
                BORDER_MUTED
            }))
            .title(" RiskGate & Kill-Switch "),
    );
    frame.render_widget(risk_panel, top[1]);

    let marks: BTreeMap<_, _> = state.marks_map();
    let pos_rows: Vec<Row<'_>> = if state.paper_positions.is_empty() {
        Vec::new()
    } else {
        state
            .paper_positions
            .iter()
            .map(|pos| {
                let net_qty = pos.net_qty();
                let avg = pos.avg_unit_cost().map_or_else(|| "—".into(), fmt_price);
                let upnl = marks
                    .get(&pos.instrument)
                    .map(|mark| pos.unrealized_pnl(*mark));
                let upnl_cell = match upnl {
                    Some(v) => Cell::from(fmt_signed_decimal(v, pos.currency.minor_scale()))
                        .style(pnl_style(v)),
                    None => Cell::from("—").style(Style::default().fg(TEXT_MUTED)),
                };
                Row::new([
                    Cell::from(pos.instrument.to_string()),
                    Cell::from(pos.currency.code()).style(Style::default().fg(TEXT_MUTED)),
                    Cell::from(fmt_qty(net_qty)).style(Style::default().fg(
                        if net_qty > Decimal::ZERO {
                            UP
                        } else if net_qty < Decimal::ZERO {
                            DOWN
                        } else {
                            TEXT_MUTED
                        },
                    )),
                    Cell::from(avg),
                    Cell::from(fmt_signed_decimal(
                        pos.realized_pnl,
                        pos.currency.minor_scale(),
                    ))
                    .style(pnl_style(pos.realized_pnl)),
                    upnl_cell,
                ])
            })
            .collect()
    };

    let pos_table = Table::new(
        pos_rows,
        [
            Constraint::Min(14),
            Constraint::Length(5),
            Constraint::Min(8),
            Constraint::Min(9),
            Constraint::Min(10),
            Constraint::Min(10),
        ],
    )
    .header(
        Row::new([
            Cell::from("INSTRUMENT"),
            Cell::from("CCY"),
            Cell::from("NET QTY"),
            Cell::from("AVG COST"),
            Cell::from("REALIZED"),
            Cell::from("U.PNL"),
        ])
        .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)),
    )
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(BORDER_MUTED))
            .title(" Open Paper Positions "),
    );
    frame.render_widget(pos_table, vertical[1]);
    if state.paper_positions.is_empty() {
        draw_empty_note(
            frame,
            vertical[1],
            "No open paper positions. Press o to place a paper order.",
        );
    }

    let fill_rows: Vec<Row<'_>> = if state.recent_fills.is_empty() {
        Vec::new()
    } else {
        state
            .recent_fills
            .iter()
            .map(|f| {
                let side_style = match f.side {
                    Side::Buy => Style::default().fg(UP).add_modifier(Modifier::BOLD),
                    Side::Sell => Style::default().fg(DOWN).add_modifier(Modifier::BOLD),
                };
                Row::new([
                    Cell::from(fmt_utc_hms(f.ts_ns)).style(Style::default().fg(TEXT_MUTED)),
                    Cell::from(truncate(&f.venue_order_id, 10))
                        .style(Style::default().fg(TEXT_MUTED)),
                    Cell::from(f.instrument.to_string()),
                    Cell::from(f.side.to_string()).style(side_style),
                    Cell::from(fmt_price(f.fill_price.as_decimal())),
                    Cell::from(fmt_qty(f.fill_qty.as_decimal())),
                    Cell::from(format!(
                        "{} {}",
                        fmt_decimal_compact(f.fee.amount, f.fee.currency.minor_scale()),
                        f.fee.currency
                    )),
                ])
            })
            .collect()
    };

    let fills_table = Table::new(
        fill_rows,
        [
            Constraint::Length(9),
            Constraint::Length(10),
            Constraint::Min(13),
            Constraint::Length(5),
            Constraint::Min(9),
            Constraint::Min(7),
            Constraint::Min(11),
        ],
    )
    .header(
        Row::new([
            Cell::from("TIME"),
            Cell::from("ORDER"),
            Cell::from("INSTRUMENT"),
            Cell::from("SIDE"),
            Cell::from("PRICE"),
            Cell::from("QTY"),
            Cell::from("FEE"),
        ])
        .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)),
    )
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(BORDER_MUTED))
            .title(" Recent Paper Fills "),
    );
    frame.render_widget(fills_table, vertical[2]);
    if state.recent_fills.is_empty() {
        draw_empty_note(frame, vertical[2], "No paper fills yet.");
    }
}

/// Say why a table is empty, under its header and as wide as the table.
fn draw_empty_note(frame: &mut Frame<'_>, table: Rect, note: &str) {
    let inner = table.inner(Margin::new(1, 1));
    if inner.height > 1 {
        let line = Rect::new(inner.x, inner.y + 1, inner.width, 1);
        let note = Paragraph::new(note).style(Style::default().fg(TEXT_MUTED));
        frame.render_widget(note, line);
    }
}

fn draw_order_ticket_modal(
    frame: &mut Frame<'_>,
    area: Rect,
    ticket: &OrderTicket,
    kill_switch_armed: bool,
) {
    let w = 54_u16
        .min(area.width.saturating_sub(4))
        .max(20.min(area.width));
    let h = 13_u16
        .min(area.height.saturating_sub(2))
        .max(7.min(area.height));
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    let modal = Rect::new(x, y, w, h);

    frame.render_widget(Clear, modal);

    let border_color = if kill_switch_armed { DOWN } else { ACCENT };
    let title = if kill_switch_armed {
        " PAPER ORDER TICKET [HALTED: reduce-only] "
    } else {
        " PAPER ORDER TICKET "
    };

    let buy_style = if ticket.side == Side::Buy {
        Style::default()
            .fg(Color::Black)
            .bg(UP)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(UP)
    };
    let sell_style = if ticket.side == Side::Sell {
        Style::default()
            .fg(Color::Black)
            .bg(DOWN)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(DOWN)
    };

    let field_line = |idx: usize, label: &str, value: &str, placeholder: &str| {
        let focused = ticket.focused_field == idx;
        let prefix = if focused { "▸ " } else { "  " };
        let val = if value.is_empty() { placeholder } else { value };
        let val_style = if focused {
            Style::default()
                .fg(Color::White)
                .bg(ROW_SELECTED_BG)
                .add_modifier(Modifier::BOLD)
        } else if value.is_empty() {
            Style::default().fg(TEXT_MUTED)
        } else {
            Style::default().fg(Color::White)
        };
        Line::from(vec![
            Span::styled(
                format!("{prefix}{label:<12}: "),
                Style::default().fg(if focused { ACCENT } else { TEXT_MUTED }),
            ),
            Span::styled(format!(" {val} "), val_style),
        ])
    };

    let mut lines = vec![
        Line::from(vec![
            Span::styled("  Side        : ", Style::default().fg(TEXT_MUTED)),
            Span::styled(" [B] BUY ", buy_style),
            Span::raw("  "),
            Span::styled(" [S] SELL ", sell_style),
        ]),
        Line::from(""),
        field_line(0, "Symbol", &ticket.symbol, "e.g. BINANCE:BTCUSDT"),
        field_line(1, "Qty", &ticket.qty, "required > 0"),
        field_line(2, "Limit", &ticket.limit, "blank = MARKET"),
        Line::from(""),
    ];

    if let Some(err) = &ticket.error {
        lines.push(Line::from(Span::styled(
            format!("  ERR: {err}"),
            Style::default().fg(DOWN).add_modifier(Modifier::BOLD),
        )));
    } else if let Some(status) = &ticket.status {
        lines.push(Line::from(Span::styled(
            format!("  {}", truncate(status, w.saturating_sub(4) as usize)),
            Style::default().fg(WARN),
        )));
    } else {
        lines.push(Line::from(""));
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "  Tab Field  B/S Side  Enter Submit  Esc Cancel",
        Style::default().fg(TEXT_MUTED),
    )));

    let popup = Paragraph::new(lines).wrap(Wrap { trim: false }).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(border_color))
            .title(title)
            .style(Style::default().bg(BG_BAR)),
    );
    frame.render_widget(popup, modal);
}

fn pnl_style(val: Decimal) -> Style {
    match val.cmp(&Decimal::ZERO) {
        Ordering::Greater => Style::default().fg(UP),
        Ordering::Less => Style::default().fg(DOWN),
        Ordering::Equal => Style::default().fg(TEXT_MUTED),
    }
}

fn fmt_price(val: Decimal) -> String {
    let abs = val.abs();
    if abs >= Decimal::ONE {
        let dp = if val.normalize().scale() > 2 && abs < Decimal::from(100) {
            4
        } else {
            2
        };
        format!("{:.*}", dp as usize, val.round_dp(dp))
    } else {
        trim_trailing_zeros(val.round_dp(8))
    }
}

fn fmt_qty(val: Decimal) -> String {
    trim_trailing_zeros(val.normalize())
}

fn fmt_pct(val: Decimal) -> String {
    let rounded = val.round_dp(2);
    if rounded > Decimal::ZERO {
        format!("+{rounded:.2}%")
    } else {
        format!("{rounded:.2}%")
    }
}

fn fmt_decimal_compact(val: Decimal, scale: u32) -> String {
    if scale <= 2 {
        format!("{:.*}", scale as usize, val.round_dp(scale))
    } else {
        let rounded = val.round_dp(scale);
        let trimmed = trim_trailing_zeros(rounded);
        if !trimmed.contains('.') {
            format!("{trimmed}.00")
        } else {
            trimmed
        }
    }
}

fn fmt_signed_decimal(val: Decimal, scale: u32) -> String {
    let body = fmt_decimal_compact(val.abs(), scale);
    if val > Decimal::ZERO {
        format!("+{body}")
    } else if val < Decimal::ZERO {
        format!("-{body}")
    } else {
        body
    }
}

fn trim_trailing_zeros(val: Decimal) -> String {
    let s = val.normalize().to_string();
    if s == "-0" { "0".into() } else { s }
}

fn fmt_opt_f64(val: Option<f64>, dp: usize) -> String {
    match val {
        Some(v) if v.is_finite() => format!("{v:.dp$}"),
        _ => "—".into(),
    }
}

pub(crate) fn fmt_utc_hms(ts_ns: i64) -> String {
    let secs = ts_ns.div_euclid(1_000_000_000).rem_euclid(86_400);
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}Z")
}

fn truncate(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}
