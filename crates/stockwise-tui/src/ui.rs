//! Pure `ratatui` rendering for the StockWise live terminal trading desk.

use crate::app::{DeskState, DeskTab, OrderTicket, WatchGroupState, WatchRow};
use crate::fit::{self, Col, truncate};
use crate::marks::{Mark, Marks};
use crate::panes::Arrangement;
use crate::search::SearchLine;
use crate::split::SPLIT_WIDTH;
use crate::status::Tone;
use crate::totals::Total;
use crate::watchlists::WatchlistPrompt;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use stockwise_engine::{EmaState, RsiState, SmaState};
use stockwise_types::{Bar, BookLevel, OrderBookL2, Price, RiskLimits, Side};

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::Marker;
use ratatui::text::{Line, Span};
use ratatui::widgets::canvas::{Canvas, Line as CanvasLine, Rectangle};
use ratatui::widgets::{
    Block, Borders, Cell, Clear, Paragraph, Row, Sparkline, Table, TableState, Wrap,
};

mod overlay;
mod small;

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
            Constraint::Length(u16::from(
                !state.status_line.is_empty()
                    || state.persistent_note.is_some()
                    || state.search.is_some()
                    || state.watchlist_prompt.is_some(),
            )),
            Constraint::Length(1),
        ])
        .split(area);

    let shape = state.arrangement((area.width, area.height));
    let alone = shape == Arrangement::Single;
    let open = if alone { state.tab } else { DeskTab::Watchlist };
    draw_header(frame, chunks[0], state, open);

    match state.tab {
        _ if !alone => small::draw_panes(frame, chunks[1], state, shape),
        DeskTab::Watchlist => draw_lists(frame, chunks[1], state, false),
        DeskTab::Chart => draw_chart_tab(frame, chunks[1], state, false),
        DeskTab::OrderBook => draw_orderbook_tab(frame, chunks[1], state),
        DeskTab::Execution => draw_execution_tab(frame, chunks[1], state),
        DeskTab::Queue => draw_queue_tab(frame, chunks[1], state),
        DeskTab::Signal => small::draw_signal(frame, chunks[1], state, false, true),
    }

    match (&state.search, &state.watchlist_prompt) {
        (Some(search), _) => draw_search(frame, chunks[2], search, state),
        (None, Some(prompt)) => draw_watchlist_prompt(frame, chunks[2], prompt),
        (None, None) => draw_status(frame, chunks[2], state),
    }
    draw_footer(frame, chunks[3], state);
    if let Some(palette) = &state.palette {
        overlay::draw_palette(frame, area, state, palette);
    }
    if let Some(line) = state.help {
        overlay::draw_help(frame, area, state, line);
    }

    if let Some(ticket) = &state.order_ticket {
        let size = state.size_line();
        draw_order_ticket_modal(frame, area, ticket, size, state.halted_by().is_some());
    }
    if let Some(prompt) = &state.proposal_prompt {
        draw_proposal_prompt_modal(frame, area, prompt);
    }
}

fn draw_header(frame: &mut Frame<'_>, area: Rect, state: &DeskState, open: DeskTab) {
    let brand = Span::styled(
        " StockWise ",
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
    );
    let border = |text| Span::styled(text, Style::default().fg(BORDER_MUTED));
    let mut parts = vec![(7, vec![brand, border("│ ")])];

    for tab in DeskTab::ALL {
        let active = tab.number() == open.number();
        let label = format!("[{}] {}", tab.number(), tab.short_label());
        let style = if active {
            Style::default()
                .fg(Color::Black)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(TEXT_MUTED)
        };
        let rank = if active { 6 } else { 3 };
        parts.push((rank, vec![Span::styled(label, style), Span::raw(" ")]));
    }

    let (word, fg, bg) = match &state.account {
        _ if state.halted_by().is_some() => (" HALTED ".to_string(), Color::White, DOWN),
        // Which account an order goes to must be seen on every tab.
        Some(name) => (
            format!(" PAPER: {} ", truncate(name, 12)),
            Color::Black,
            WARN,
        ),
        None => (" PAPER ORDERS ".to_string(), Color::Black, WARN),
    };
    let badge = Span::styled(
        word,
        Style::default().fg(fg).bg(bg).add_modifier(Modifier::BOLD),
    );
    parts.push((9, vec![border("│"), badge, Span::raw(" ")]));
    let currency = Span::styled(
        format!("{} ", state.currency),
        Style::default().fg(Color::White),
    );
    parts.push((1, vec![currency]));

    if let Some(ts) = &state.last_updated {
        let ts = Span::styled(format!("{ts} "), Style::default().fg(TEXT_MUTED));
        parts.push((4, vec![border("│ "), ts]));
    }

    let header = Paragraph::new(fit::line(parts, area.width)).style(Style::default().bg(BG_BAR));
    frame.render_widget(header, area);
}

/// The last thing that happened, on a line of its own so that it is never cut off by tabs.
fn draw_status(frame: &mut Frame<'_>, area: Rect, state: &DeskState) {
    let width = usize::from(area.width);
    let note = state.persistent_note.as_deref();
    let said = Some(state.status_line.as_str()).filter(|said| !said.is_empty());
    let color = match state.tone() {
        Tone::Plain => TEXT_MUTED,
        Tone::Good => UP,
        Tone::Warning => WARN,
        Tone::Bad => DOWN,
    };
    let said_text = said.map_or(String::new(), |said| truncate(&format!(" {said}"), width));
    let room = width.saturating_sub(said_text.chars().count());
    let gap = if said.is_some() { " | " } else { " " };
    let note_text = match note {
        // Less than a word of it says nothing.
        Some(note) if room > 10 => truncate(&format!("{gap}{note}"), room),
        _ => String::new(),
    };
    let line = Line::from(vec![
        Span::styled(said_text, Style::default().fg(color)),
        Span::styled(note_text, Style::default().fg(WARN)),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

/// The line that a share is searched with, and what it found.
fn draw_search(frame: &mut Frame<'_>, area: Rect, search: &SearchLine, state: &DeskState) {
    let found = match state.selected_instrument().filter(|_| search.found) {
        _ if search.typed.is_empty() => "type a part of a symbol".to_string(),
        Some(id) => id.symbol().to_string(),
        None => "not in your list. Enter looks for exactly this symbol".to_string(),
    };
    let typed = format!(" Find: {}█", search.typed);
    let room = usize::from(area.width).saturating_sub(typed.chars().count() + 2);
    let line = Line::from(vec![
        Span::styled(typed, Style::default().fg(ACCENT)),
        Span::styled(
            format!("  {}", truncate(&found, room)),
            Style::default().fg(TEXT_MUTED),
        ),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn draw_watchlist_prompt(frame: &mut Frame<'_>, area: Rect, prompt: &WatchlistPrompt) {
    let label = format!(" {}", prompt.label());
    let width = usize::from(area.width);
    // A Chinese character takes two cells.
    let cells = |text: &str| Span::raw(text.to_string()).width();
    let text = if prompt.input.is_empty() || cells(&label) <= width {
        truncate(&label, width)
    } else {
        // The end is where the user types, so the start of what was typed goes.
        let (head, _) = label.split_at(label.len() - prompt.input.len() - '█'.len_utf8());
        let head = if cells(head) * 2 > width {
            truncate(head, width / 2)
        } else {
            head.to_string()
        };
        let mut room = width.saturating_sub(cells(&head) + 2);
        let fits = |c: &char| {
            let left = room.checked_sub(cells(&c.to_string()));
            room = left.unwrap_or(room);
            left.is_some()
        };
        let end: Vec<char> = prompt.input.chars().rev().take_while(fits).collect();
        let typed: String = end.into_iter().rev().collect();
        format!("{head}…{typed}█")
    };
    let line = Paragraph::new(text).style(Style::default().fg(ACCENT));
    frame.render_widget(line, area);
}

/// The keys that work now, as many as have room, and how the prices arrive. What matters least goes first.
fn draw_footer(frame: &mut Frame<'_>, area: Rect, state: &DeskState) {
    let muted = Style::default().fg(TEXT_MUTED);
    let bold = Style::default().fg(ACCENT).add_modifier(Modifier::BOLD);
    let bar = Style::default().bg(BG_BAR);
    let said = if state.help.is_some() {
        " j k Go on and back   Any other key closes the help"
    } else if state.palette.is_some() {
        " Enter Do it   ↑ ↓ Choose   Esc Close   Every letter goes into the line above"
    } else if state.search.is_some() {
        " Enter Stay there   Esc Go back   Every letter goes into the line above"
    } else if state.watchlist_prompt.is_some() {
        " Enter Confirm   Esc Cancel   Use the keys shown above"
    } else {
        ""
    };
    if !said.is_empty() {
        let line = Line::styled(said, muted);
        frame.render_widget(Paragraph::new(line).style(bar), area);
        return;
    }
    let room = crate::panes::has_room((area.width, frame.area().height));
    let keys = crate::keys::KEYS.iter();
    let keys = keys.filter(|key| key.rank > 0 && state.works(key) && (room || key.keys != "z"));
    let mut parts: Vec<(u8, Vec<Span<'static>>)> = keys
        .map(|key| {
            // The way back from one pane to all is no small matter.
            let rank = if key.keys == "z" && state.zoomed {
                10
            } else {
                key.rank
            };
            let name = format!(" {}", state.short_name(key));
            let spans = vec![
                Span::raw(" "),
                Span::styled(key.keys, bold),
                Span::styled(name, muted),
            ];
            (rank, [spans, vec![Span::raw(" ")]].concat())
        })
        .collect();
    if let Some((mark, text)) = crate::status::feed_health(state) {
        let color = match mark {
            '●' => UP,
            '✕' => DOWN,
            _ => TEXT_MUTED,
        };
        let border = Span::styled("│ ", Style::default().fg(BORDER_MUTED));
        let health = Span::styled(format!("{mark} {text}"), Style::default().fg(color));
        parts.push((5, vec![border, health, Span::raw(" ")]));
    }
    let notice = "(Educational — see DISCLAIMER.md)";
    parts.push((4, vec![Span::styled(notice, muted)]));
    let line = fit::line(parts, area.width);
    frame.render_widget(Paragraph::new(line).style(bar), area);
}

/// The list, or two of them, below the totals. `pane` is their place beside the chart.
fn draw_lists(frame: &mut Frame<'_>, area: Rect, state: &DeskState, pane: bool) {
    let group_name = state
        .active_group_state()
        .map_or("None", |g| g.name.as_str());
    let rows = state.sorted_rows();

    let muted = Style::default().fg(TEXT_MUTED);
    let account = Span::styled(
        format!(" {}", state.holder()),
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
    );
    let group = Span::styled(
        group_name.to_string(),
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    );
    let mut first = vec![
        (9, vec![account]),
        (7, vec![Span::styled(" │ Group: ", muted), group]),
        (
            4,
            vec![
                Span::styled(" │ Sort: ", muted),
                Span::styled(state.sort.label(), Style::default().fg(ACCENT)),
            ],
        ),
        (
            5,
            vec![Span::styled(format!(" │ {} symbols", rows.len()), muted)],
        ),
    ];
    if let Some(by) = state.halted_by() {
        let halted = Span::styled(
            format!("HALTED by {by}"),
            Style::default().fg(DOWN).add_modifier(Modifier::BOLD),
        );
        first.push((
            8,
            vec![
                Span::styled(" │ ", Style::default().fg(BORDER_MUTED)),
                halted,
            ],
        ));
    }
    if let Some(report) = &state.risk_report
        && !report.all_breaches.is_empty()
    {
        let label = match report.all_breaches.len() {
            1 => "1 risk cap breach".to_string(),
            n => format!("{n} risk cap breaches"),
        };
        first.push((
            6,
            vec![
                Span::styled(" │ ", Style::default().fg(BORDER_MUTED)),
                Span::styled(
                    label,
                    Style::default().fg(WARN).add_modifier(Modifier::BOLD),
                ),
            ],
        ));
    }
    let inner = area.width.saturating_sub(2);
    let mut lines = vec![fit::line(first, inner)];
    lines.extend(total_lines(state, inner));
    // Beside the chart the rows are for the lists.
    let notes = if pane {
        Vec::new()
    } else {
        crate::status::holiday_lines(state)
    };
    for note in notes {
        lines.push(Line::from(Span::styled(
            truncate(&format!(" {note}"), usize::from(inner)),
            muted,
        )));
    }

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
            .border_style(Style::default().fg(if state.halted_by().is_some() {
                DOWN
            } else {
                BORDER_MUTED
            }))
            .title(" Watchlist Summary "),
    );
    frame.render_widget(summary, chunks[0]);

    let list = |title: String, focused| ListPane {
        group: state.active_group_state(),
        rows: &rows,
        row: state.selected_row,
        title,
        focused,
        has_cursor: true,
        half: pane,
    };
    let has_focus = state.tab == DeskTab::Watchlist;
    let title_of = |index: usize| {
        let group = state.groups.get(index);
        group.map_or_else(|| "None".to_string(), WatchGroupState::title)
    };
    let mine_title = title_of(state.active_group);
    let Some(other) = &state.split else {
        draw_list(
            frame,
            chunks[1],
            state,
            &list(mine_title, pane && has_focus),
        );
        return;
    };
    if !pane && area.width < SPLIT_WIDTH {
        let key = if other.on_left { 'H' } else { 'L' };
        let other = state.groups.get(other.group);
        let other = other.map_or("None", |g| g.name.as_str());
        let title = format!("{mine_title} ({key}: {other})");
        draw_list(frame, chunks[1], state, &list(title, true));
        return;
    }
    // Beside the chart one is above the other: side by side there is no room for a price and its state.
    let sides = Layout::default()
        .direction(if pane {
            Direction::Vertical
        } else {
            Direction::Horizontal
        })
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(chunks[1]);
    let (mine, its) = if other.on_left {
        (sides[1], sides[0])
    } else {
        (sides[0], sides[1])
    };
    let focused = ListPane {
        half: true,
        ..list(mine_title, has_focus)
    };
    draw_list(frame, mine, state, &focused);
    let (rows, row) = state.other_rows(other);
    let beside = ListPane {
        group: state.groups.get(other.group),
        rows: &rows,
        row,
        title: title_of(other.group),
        focused: false,
        has_cursor: false,
        half: true,
    };
    draw_list(frame, its, state, &beside);
}

/// One list of the Watch tab.
struct ListPane<'a> {
    group: Option<&'a WatchGroupState>,
    rows: &'a [&'a WatchRow],
    /// The row under the cursor.
    row: usize,
    title: String,
    /// It is one of several panes, and has the focus.
    focused: bool,
    /// Its symbol is the one that all panes show and that the keys move.
    has_cursor: bool,
    /// It has about half of the width.
    half: bool,
}

fn draw_list(frame: &mut Frame<'_>, area: Rect, state: &DeskState, list: &ListPane<'_>) {
    let rows = list.rows;
    let cells: Vec<Vec<Value>> = rows
        .iter()
        .map(|row| {
            let badge = state.earnings_badge(&row.instrument);
            WATCH_COLUMNS
                .iter()
                .map(|col| {
                    watch_cell(
                        row,
                        col.name,
                        state.now_ns,
                        &state.holidays,
                        badge.as_deref(),
                    )
                })
                .collect()
        })
        .collect();
    // Two borders and the two cells of the selection mark.
    let avail = area.width.saturating_sub(4);
    let mut columns = WATCH_COLUMNS;
    if list.half {
        for (name, rank) in HALF_RANKS {
            if let Some(col) = columns.iter_mut().find(|c| c.name == name) {
                col.rank = rank;
            }
        }
    }
    if rows.windows(2).any(|w| w[0].currency != w[1].currency)
        && let Some(ccy) = columns.iter_mut().find(|c| c.name == "CCY")
    {
        ccy.rank = MIXED_CCY_RANK;
    }
    let (header, table_rows, widths) = fit_table(&columns, cells, avail);

    let max = usize::from(area.width).saturating_sub(6);
    let mark = match (list.focused, list.half) {
        (true, _) => "> ",
        (false, true) => "",
        (false, false) => "Watchlist — ",
    };
    let title = if rows.is_empty() && list.group.is_some_and(|g| g.kind().is_some()) {
        format!("{mark}{} (nothing now)", list.title)
    } else if rows.is_empty() {
        format!("{mark}{} (no symbols: add some with w, then a)", list.title)
    } else {
        format!("{mark}{}", list.title)
    };
    let title = format!(" {title}");
    let detail = rows.get(list.row).map_or_else(String::new, |row| {
        let mut detail = row.state_detail_with(state.now_ns, &state.holidays);
        if let Some(why) = list.group.and_then(|g| g.why(&row.instrument)) {
            detail = format!("{why} · {detail}");
        }
        if let Some(note) = state.notes.get(&row.instrument) {
            detail = if row.error.is_some() || row.stale || row.last.is_none() {
                format!("{detail} · Note: {note}")
            } else {
                format!("Note: {note} · {detail}")
            };
        }
        format!(" {} ", truncate(&detail, max))
    });
    let border = if list.focused { ACCENT } else { BORDER_MUTED };
    // Only one list has the cursor that the keys move, and that must be seen without the border too.
    let (mark, cursor) = if !list.has_cursor {
        ("· ", Style::default())
    } else {
        let bold = Style::default().add_modifier(Modifier::BOLD);
        ("▸ ", bold.bg(ROW_SELECTED_BG))
    };

    let table = Table::new(table_rows, widths)
        .header(header.style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(border))
                .title(format!("{} ", truncate(&title, max)))
                // In the colour of the border it could hardly be read.
                .title_bottom(Line::styled(detail, Style::default().fg(TEXT_MUTED))),
        )
        .row_highlight_style(cursor)
        .highlight_symbol(mark);

    let mut table_state = TableState::default();
    if !rows.is_empty() {
        table_state.select(Some(list.row.min(rows.len() - 1)));
    }
    frame.render_stateful_widget(table, area, &mut table_state);
}

/// One line per currency held, then everything in the configured currency if that is possible.
fn total_lines(state: &DeskState, width: u16) -> Vec<Line<'static>> {
    let totals = state.totals();
    let muted = Style::default().fg(TEXT_MUTED);
    let line = |total: &Total, mark: &str, source: Option<&str>| {
        let scale = total.currency.minor_scale().min(2);
        let value = fmt_decimal_compact(total.value, scale);
        let pnl = fmt_signed_decimal(total.pnl, scale);
        let build = |value: &str, pnl: &str| {
            let mut parts = vec![
                (
                    3,
                    vec![Span::styled(
                        format!(" {mark}{} {value}", total.currency),
                        Style::default().fg(Color::White),
                    )],
                ),
                (
                    2,
                    vec![
                        Span::styled("  P&L ", muted),
                        Span::styled(pnl.to_string(), pnl_style(total.pnl)),
                    ],
                ),
            ];
            if state.at_broker() {
                parts.pop();
            }
            if let Some(source) = source {
                parts.push((1, vec![Span::styled(format!("  ({source})"), muted)]));
            }
            parts
        };
        let full = build(&value, &pnl);
        let chars: usize = full
            .iter()
            .filter(|(rank, _)| *rank > 1)
            .flat_map(|(_, spans)| spans)
            .map(|s| s.content.chars().count())
            .sum();
        if chars <= usize::from(width) {
            fit::line(full, width)
        } else {
            let value = fit::number(&value, total.value, 9);
            let pnl = fit::number(&pnl, total.pnl, 9);
            fit::line(build(&value, &pnl), width)
        }
    };
    let mut lines: Vec<Line<'static>> = totals
        .by_currency
        .iter()
        .map(|total| line(total, "", None))
        .collect();
    let foreign = |t: &Total| t.currency != state.currency;
    match &totals.converted {
        Some((total, source)) => lines.push(line(total, "All ≈ ", Some(source))),
        None if totals.by_currency.iter().any(foreign) => {
            let note = format!(
                " No total in {}: waiting for a current exchange rate",
                state.currency
            );
            lines.push(Line::styled(truncate(&note, usize::from(width)), muted));
        }
        None => {}
    }
    if totals.left_out > 0 {
        let note = format!(
            " Without {} holding(s) with no price or no known currency",
            totals.left_out
        );
        lines.push(Line::styled(
            truncate(&note, usize::from(width)),
            Style::default().fg(WARN),
        ));
    }
    lines
}

/// A cell before it is fitted: the whole text, and the number behind it if it is one.
struct Value {
    text: String,
    number: Option<Decimal>,
    style: Style,
}

fn words(text: impl Into<String>, style: Style) -> Value {
    Value {
        text: text.into(),
        number: None,
        style,
    }
}

fn figure(text: String, number: Decimal, style: Style) -> Value {
    Value {
        text,
        number: Some(number),
        style,
    }
}

fn price_value(price: Decimal, style: Style) -> Value {
    figure(fmt_price(price), price, style)
}

/// Header, rows and widths of the columns of `cols` that fit `avail` cells.
fn fit_table(
    cols: &[Col],
    cells: Vec<Vec<Value>>,
    avail: u16,
) -> (Row<'static>, Vec<Row<'static>>, Vec<Constraint>) {
    let longest: Vec<usize> = (0..cols.len())
        .map(|i| {
            let texts = cells.iter().map(|row| row[i].text.chars().count());
            texts.max().unwrap_or(0)
        })
        .collect();
    let mut layout = fit::columns(cols, &longest, avail);
    // The first column takes what is left, so that the others stay where they are.
    let used: u16 = layout.iter().map(|(_, w)| w + 1).sum();
    if let Some(first) = layout.first_mut() {
        first.1 += (avail + 1).saturating_sub(used);
    }
    let aligned = |text: String, right: bool| {
        let alignment = if right {
            Alignment::Right
        } else {
            Alignment::Left
        };
        Cell::from(Line::from(text).alignment(alignment))
    };
    let header = Row::new(layout.iter().map(|&(i, width)| {
        let name = truncate(cols[i].name, usize::from(width));
        aligned(name, cols[i].right)
    }));
    let rows = cells
        .into_iter()
        .map(|row| {
            Row::new(layout.iter().map(|&(i, width)| {
                let value = &row[i];
                let width = usize::from(width);
                let text = match value.number {
                    Some(number) => fit::number(&value.text, number, width),
                    None => truncate(&value.text, width),
                };
                aligned(text, cols[i].right).style(value.style)
            }))
        })
        .collect();
    let widths = layout.iter().map(|&(_, w)| Constraint::Length(w)).collect();
    (header, rows, widths)
}

const fn col(name: &'static str, width: u16, rank: u8, right: bool) -> Col {
    Col {
        name,
        width,
        rank,
        right,
    }
}

/// Rank of `CCY` when the rows use several currencies: only the symbol and its price stay longer, so
/// that no amount is read in the wrong currency.
const MIXED_CCY_RANK: u8 = 11;

/// Ranks where two lists share the width: how the day went, and how old the price is, stay before what is held.
const HALF_RANKS: [(&str, u8); 4] = [("CHG%", 10), ("STATE", 9), ("U.PNL", 8), ("VALUE", 7)];

const WATCH_COLUMNS: [Col; 12] = [
    col("SYMBOL", 11, 13, false),
    col("STATE", 11, 8, false),
    col("LAST", 9, 12, true),
    col("CCY", 4, 5, false),
    col("CHG%", 7, 7, true),
    col("BID", 9, 2, true),
    col("ASK", 9, 3, true),
    col("SPREAD", 7, 1, true),
    col("QTY", 6, 6, true),
    col("AVG", 9, 4, true),
    col("VALUE", 11, 9, true),
    col("U.PNL", 10, 10, true),
];

/// What `row` says in the column called `name`.
fn watch_cell(
    row: &WatchRow,
    name: &str,
    now_ns: i64,
    holidays: &stockwise_bus::holidays::ExtraDays,
    earnings_badge: Option<&str>,
) -> Value {
    let muted = Style::default().fg(TEXT_MUTED);
    let dash = || words("—", muted);
    let price = |price: Option<Price>, style| {
        price.map_or_else(dash, |p| price_value(p.as_decimal(), style))
    };
    match name {
        "SYMBOL" => match earnings_badge {
            Some(badge) => words(
                format!("{} {badge}", row.instrument.symbol()),
                Style::default().fg(WARN),
            ),
            None => words(row.instrument.symbol(), Style::default().fg(Color::White)),
        },
        "LAST" => price(row.last, Style::default()),
        "STATE" => {
            let label = row.state_label_with(now_ns, holidays);
            let color = match label.chars().next() {
                Some('✕') => DOWN,
                Some('!' | '↯') => WARN,
                Some('●') => UP,
                _ => TEXT_MUTED,
            };
            words(label, Style::default().fg(color))
        }
        "CCY" => words(row.currency.map_or("?".into(), |c| c.to_string()), muted),
        "CHG%" => row
            .change_pct
            .map_or_else(dash, |v| figure(fmt_pct(v), v, pnl_style(v))),
        "BID" => price(row.bid, Style::default().fg(UP)),
        "ASK" => price(row.ask, Style::default().fg(DOWN)),
        "SPREAD" => row.spread.map_or_else(dash, |v| price_value(v, muted)),
        "QTY" if row.held => figure(fmt_qty(row.qty), row.qty, pnl_style(row.qty)),
        "AVG" => price(row.avg_cost, muted),
        "VALUE" => row.market_value.map_or_else(dash, |v| {
            let style = Style::default().fg(Color::White);
            figure(fmt_decimal_compact(v, 2), v, style)
        }),
        "U.PNL" => row
            .unrealized_pnl
            .map_or_else(dash, |v| figure(fmt_signed_decimal(v, 2), v, pnl_style(v))),
        _ => dash(),
    }
}

fn draw_chart_tab(frame: &mut Frame<'_>, area: Rect, state: &DeskState, focused: bool) {
    let marks = state.marks();
    let edge = if focused { ACCENT } else { BORDER_MUTED };
    // In a low pane the candles need the rows.
    let volume_rows = if area.height < 18 { 0 } else { 4 };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(4),
            Constraint::Min(6),
            Constraint::Length(u16::from(marks.is_some())),
            Constraint::Length(volume_rows),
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

    let muted = Style::default().fg(TEXT_MUTED);
    let pair = |label: &str, value: String, style: Style| {
        vec![
            Span::styled(label.to_string(), muted),
            Span::styled(value, style),
        ]
    };
    let inner = chunks[0].width.saturating_sub(2);
    let name = Span::styled(
        format!(" {symbol_label} "),
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    );
    let info_lines = vec![
        fit::line(
            vec![
                (3, vec![name]),
                (2, pair("│ Last: ", last_px, Style::default().fg(ACCENT))),
                (1, pair(" │ Bars: ", state.bars.len().to_string(), muted)),
            ],
            inner,
        ),
        fit::line(
            vec![
                (
                    3,
                    pair(
                        " SMA(20): ",
                        fmt_opt_f64(last_sma, 2),
                        Style::default().fg(WARN),
                    ),
                ),
                (
                    2,
                    pair(
                        " │ EMA(9): ",
                        fmt_opt_f64(last_ema, 2),
                        Style::default().fg(ACCENT),
                    ),
                ),
                (1, pair(" │ RSI(14): ", fmt_opt_f64(last_rsi, 1), rsi_style)),
            ],
            inner,
        ),
    ];

    let info = Paragraph::new(info_lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(edge))
            .title(if focused {
                " > Chart & Streaming Indicators "
            } else {
                " Chart & Streaming Indicators "
            }),
    );
    frame.render_widget(info, chunks[0]);

    if state.bars.is_empty() {
        let placeholder = Paragraph::new(format!("\n{}\n{}", state.bars_note, state.bars_odd))
            .wrap(Wrap { trim: true })
            .alignment(Alignment::Center)
            .style(Style::default().fg(TEXT_MUTED))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(edge))
                    .title(" OHLC Candles "),
            );
        frame.render_widget(placeholder, chunks[1]);

        let empty_vol = Paragraph::new("No volume data")
            .alignment(Alignment::Center)
            .style(Style::default().fg(TEXT_MUTED))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(edge))
                    .title(" Volume "),
            );
        frame.render_widget(empty_vol, chunks[3]);
        return;
    }

    let (min_px, max_px) = bar_price_bounds(&state.bars);
    let mid_px = (min_px + max_px) / 2.0;
    // Wide enough for the longest price beside the border.
    let label = format!("{max_px:.2}")
        .len()
        .max(format!("{min_px:.2}").len());
    let axis = u16::try_from(label + 1).unwrap_or(11).max(11);

    let chart_split = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(axis), Constraint::Min(10)])
        .split(chunks[1]);

    let y_axis_lines = build_y_axis_labels(chart_split[0].height, max_px, mid_px, min_px);
    let y_axis = Paragraph::new(y_axis_lines)
        .alignment(Alignment::Right)
        .style(Style::default().fg(TEXT_MUTED))
        .block(
            Block::default()
                .borders(Borders::LEFT | Borders::TOP | Borders::BOTTOM)
                .border_style(Style::default().fg(edge)),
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
                .border_style(Style::default().fg(edge))
                .title(truncate(
                    if matches!(&marks, Some(Ok(marks)) if !marks.days.is_empty()) {
                        " OHLC Candles  [SMA20: yellow  EMA9: cyan]  ▲ buy ▼ sell ◆ both "
                    } else {
                        " OHLC Candles  [SMA20: yellow  EMA9: cyan] "
                    },
                    usize::from(chart_split[1].width.saturating_sub(1)),
                ))
                .title_bottom(truncate(
                    &state.bars_odd,
                    usize::from(chart_split[1].width.saturating_sub(1)),
                )),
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
    if let Some(marks) = &marks {
        if let Ok(marks) = marks {
            let plot = Rect {
                x: chart_split[1].x,
                y: chart_split[1].y + 1,
                width: chart_split[1].width.saturating_sub(1),
                height: chart_split[1].height.saturating_sub(2),
            };
            draw_marks(frame, plot, marks, bars.len(), (y_lo, y_hi));
        }
        draw_marks_line(frame, chunks[2], marks, state.own_marks);
    }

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
    let volume = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(edge))
        .title(" Volume ");
    let plot = Rect {
        x: chart_split[1].x,
        width: chart_split[1].width.saturating_sub(1),
        ..volume.inner(chunks[3])
    };
    frame.render_widget(volume, chunks[3]);
    let columns = volume_columns(&vol_data, plot.width);
    let sparkline = Sparkline::default()
        .data(&columns)
        .style(Style::default().fg(ACCENT));
    frame.render_widget(sparkline, plot);
}

/// The column of a plot of `width` cells where the braille canvas draws the middle of candle `place`.
fn candle_column(place: usize, candles: usize, width: u16) -> usize {
    let last_dot = f64::from(width) * 2.0 - 1.0;
    let dot = (place as f64 + 0.5) / candles as f64 * last_dot;
    dot.round() as usize / 2
}

/// Put the marks over the candles. Days that share a column share a mark, so none hides another.
fn draw_marks(
    frame: &mut Frame<'_>,
    plot: Rect,
    marks: &Marks,
    candles: usize,
    (y_lo, y_hi): (f64, f64),
) {
    if plot.width == 0 || plot.height == 0 {
        return;
    }
    let mut columns: BTreeMap<usize, Mark> = BTreeMap::new();
    for (place, mark) in &marks.days {
        let column = candle_column(*place, candles, plot.width);
        columns.entry(column).or_default().join(mark);
    }
    let style = Style::default()
        .fg(Color::White)
        .add_modifier(Modifier::BOLD);
    let last_row = plot.height - 1;
    for (column, mark) in columns {
        let price = mark.price().and_then(|price| price.to_f64());
        let (Some(price), Ok(column)) = (price, u16::try_from(column)) else {
            continue;
        };
        // What was paid can be a little outside of the candles.
        let from_top = ((y_hi - price) / (y_hi - y_lo)).clamp(0.0, 1.0);
        let row = (from_top * f64::from(last_row)).round() as u16;
        let x = plot.x + column.min(plot.width - 1);
        let mut put = |row: u16, c: char| {
            if let Some(cell) = frame.buffer_mut().cell_mut((x, plot.y + row)) {
                cell.set_char(c).set_style(style);
            }
        };
        put(row, mark.symbol());
        if let Some(number) = mark.number() {
            // Above a sale and below the others, where there is room.
            let above = (mark.buys == 0 || row == last_row) && row > 0;
            if above {
                put(row - 1, number);
            } else if row < last_row {
                put(row + 1, number);
            }
        }
    }
}

/// The newest trade in view, and how many are not.
fn draw_marks_line(frame: &mut Frame<'_>, area: Rect, marks: &Result<Marks, String>, own: bool) {
    let whose = if own { " Yours: " } else { " Paper: " };
    let muted = Style::default().fg(TEXT_MUTED);
    let mut parts = vec![(5, vec![Span::styled(whose, muted)])];
    match marks {
        Err(why) => {
            let room = usize::from(area.width).saturating_sub(whose.len());
            parts.push((
                4,
                vec![Span::raw(truncate(&format!("not drawn, {why}"), room))],
            ));
        }
        Ok(marks) => {
            let text = marks.newest.as_ref().map_or_else(
                || "no trade in view".to_string(),
                |trade| {
                    let (done, day) = crate::marks::words(trade);
                    let (qty, price) = (fmt_qty(trade.qty), fmt_price(trade.price));
                    format!("{done} {qty} at {price} on {day}")
                },
            );
            parts.push((4, vec![Span::raw(text)]));
            if let Some(trade) = &marks.newest {
                parts.push((
                    2,
                    vec![Span::raw(format!(" by {}", truncate(&trade.who, 24)))],
                ));
            }
            parts.push((3, vec![Span::styled(marks.not_drawn(), muted)]));
        }
    }
    frame.render_widget(Paragraph::new(fit::line(parts, area.width)), area);
}

/// One value for each of `width` columns, with every volume in the column where the braille canvas
/// draws the middle of its candle. Days that share a column show the largest.
fn volume_columns(volumes: &[u64], width: u16) -> Vec<u64> {
    let mut columns = vec![0; usize::from(width)];
    for (idx, volume) in volumes.iter().enumerate() {
        if let Some(column) = columns.get_mut(candle_column(idx, volumes.len(), width)) {
            *column = (*volume).max(*column);
        }
    }
    columns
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

    let muted = Style::default().fg(TEXT_MUTED);
    let pair = |label: &str, value: String, color: Color| {
        vec![
            Span::styled(label.to_string(), muted),
            Span::styled(value, Style::default().fg(color)),
        ]
    };
    let name = Span::styled(
        format!(" {symbol_label} "),
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    );
    let parts = vec![
        (6, vec![name]),
        (5, pair("│ Bid: ", best_bid, UP)),
        (4, pair(" │ Ask: ", best_ask, DOWN)),
        (3, pair(" │ Mid: ", mid, ACCENT)),
        (2, pair(" │ Spread: ", spread, Color::White)),
        (1, pair(" │ Levels: ", depth_label, TEXT_MUTED)),
    ];
    let header = Paragraph::new(fit::line(parts, chunks[0].width.saturating_sub(2))).block(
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
    for (area, levels, is_bid) in [(sides[0], bids, true), (sides[1], asks, false)] {
        let (title, price_name, color) = if is_bid {
            (" BIDS ", "BID PRICE", UP)
        } else {
            (" ASKS ", "ASK PRICE", DOWN)
        };
        let mut cols = [
            col("DEPTH", 4, 1, false),
            col("QTY", 9, 2, false),
            col(price_name, 11, 3, false),
        ];
        if !is_bid {
            cols.reverse();
        }
        let avail = area.width.saturating_sub(2);
        // The bars are drawn to whatever width the depth column ends up with.
        let longest: Vec<usize> = cols
            .iter()
            .map(|c| if c.name == "DEPTH" { 24 } else { 0 })
            .collect();
        let bar_width = fit::columns(&cols, &longest, avail)
            .into_iter()
            .find(|(i, _)| cols[*i].name == "DEPTH")
            .map_or(0, |(_, w)| usize::from(w));
        let cells = levels
            .iter()
            .map(|level| {
                let qty = level.qty.as_decimal();
                let fill = depth_bar_len(qty, max_qty, bar_width);
                let pad = if is_bid {
                    bar_width.saturating_sub(fill)
                } else {
                    0
                };
                let bar = format!("{}{}", " ".repeat(pad), "█".repeat(fill));
                let price_style = Style::default().fg(color).add_modifier(Modifier::BOLD);
                let mut row = vec![
                    words(bar, Style::default().fg(color)),
                    figure(fmt_qty(qty), qty, Style::default()),
                    price_value(level.price.as_decimal(), price_style),
                ];
                if !is_bid {
                    row.reverse();
                }
                row
            })
            .collect();
        let (header, rows, widths) = fit_table(&cols, cells, avail);
        let table = Table::new(rows, widths)
            .header(header.style(Style::default().fg(color).add_modifier(Modifier::BOLD)))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(BORDER_MUTED))
                    .title(title),
            );
        frame.render_widget(table, area);
    }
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
    let risk_radar_height = state
        .risk_report
        .as_ref()
        .filter(|r| !r.by_currency.is_empty())
        .map_or(0, |r| {
            let lines: usize = r
                .by_currency
                .iter()
                .map(|c| 1 + c.breaches.len().min(3) + c.sectors.len().min(4))
                .sum();
            (lines as u16).saturating_add(2).min(10)
        });
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(6),
            Constraint::Length(u16::from(state.risk_limits.is_some())),
            Constraint::Length(risk_radar_height),
            Constraint::Percentage(35),
            Constraint::Min(0),
        ])
        .split(area);

    let top = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(vertical[0]);

    let muted = Style::default().fg(TEXT_MUTED);
    let cash_cells = if state.paper_cash.is_empty() {
        vec![vec![
            words("—", muted),
            words("No paper cash deposited", muted),
        ]]
    } else {
        state
            .paper_cash
            .iter()
            .map(|m| {
                let code = words(m.currency.code(), Style::default().fg(ACCENT));
                let text = fmt_decimal_compact(m.amount, m.currency.minor_scale());
                vec![code, figure(text, m.amount, Style::default())]
            })
            .collect()
    };
    let cash_columns = [col("CCY", 4, 2, false), col("BALANCE", 7, 1, false)];
    let avail = top[0].width.saturating_sub(2);
    let (header, rows, widths) = fit_table(&cash_columns, cash_cells, avail);
    let cash_table = Table::new(rows, widths)
        .header(header.style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(BORDER_MUTED))
                .title(match &state.account {
                    Some(name) => format!(" Paper Cash, account {name} "),
                    None => " Paper Cash ".to_string(),
                }),
        );
    frame.render_widget(cash_table, top[0]);

    if let Some(limits) = &state.risk_limits {
        frame.render_widget(limits_line(limits, vertical[1].width), vertical[1]);
    }

    if risk_radar_height > 0
        && let Some(report) = &state.risk_report
    {
        draw_risk_radar_panel(frame, vertical[2], report);
    }

    let risk_lines = if let Some(by) = state.halted_by() {
        // Both do not fit on one line.
        let (by, last) = match (state.kill_switch_armed, state.settings_halt) {
            (true, Some(also)) => ("you (!)".into(), format!("Also: {also} (PAPER ONLY)")),
            (true, None) => (by, "Mode: PAPER ONLY  (! to allow)".into()),
            (false, _) => (by, "Mode: PAPER ONLY".into()),
        };
        vec![
            Line::from(vec![
                Span::styled("Trading: ", Style::default().fg(TEXT_MUTED)),
                Span::styled(
                    format!("halted by {by}"),
                    Style::default().fg(DOWN).add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(Span::styled(
                "Only reducing orders & cancels pass",
                Style::default().fg(DOWN),
            )),
            Line::from(Span::styled(last, Style::default().fg(WARN))),
        ]
    } else {
        vec![
            Line::from(vec![
                Span::styled("Trading: ", Style::default().fg(TEXT_MUTED)),
                Span::styled(
                    "allowed",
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
                    truncate(
                        &format!("{}ms  (! to halt)", state.refresh_ms),
                        usize::from(top[1].width.saturating_sub(11)),
                    ),
                    Style::default().fg(Color::White),
                ),
            ]),
        ]
    };

    let risk_panel = Paragraph::new(risk_lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(if state.halted_by().is_some() {
                DOWN
            } else {
                BORDER_MUTED
            }))
            .title(" RiskGate & Kill-Switch "),
    );
    frame.render_widget(risk_panel, top[1]);

    let marks: BTreeMap<_, _> = state.marks_map();
    let pos_cells = state
        .paper_positions
        .iter()
        .map(|pos| {
            let net_qty = pos.net_qty();
            let scale = pos.currency.minor_scale();
            let signed = |v: Decimal| figure(fmt_signed_decimal(v, scale), v, pnl_style(v));
            let qty_color = match net_qty.cmp(&Decimal::ZERO) {
                Ordering::Greater => UP,
                Ordering::Less => DOWN,
                Ordering::Equal => TEXT_MUTED,
            };
            let avg = pos
                .avg_unit_cost()
                .map_or_else(|| words("—", muted), |v| price_value(v, Style::default()));
            let upnl = marks
                .get(&pos.instrument)
                .map_or_else(|| words("—", muted), |m| signed(pos.unrealized_pnl(*m)));
            vec![
                words(pos.instrument.to_string(), Style::default()),
                words(pos.currency.code(), muted),
                figure(fmt_qty(net_qty), net_qty, Style::default().fg(qty_color)),
                avg,
                signed(pos.realized_pnl),
                upnl,
            ]
        })
        .collect();
    let pos_columns = [
        col("INSTRUMENT", 14, 6, false),
        col("CCY", 4, 2, false),
        col("NET QTY", 8, 5, false),
        col("AVG COST", 9, 3, false),
        col("REALIZED", 10, 1, false),
        col("U.PNL", 10, 4, false),
    ];
    let avail = vertical[3].width.saturating_sub(2);
    let (header, rows, widths) = fit_table(&pos_columns, pos_cells, avail);
    let pos_table = Table::new(rows, widths)
        .header(header.style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(BORDER_MUTED))
                .title(" Open Paper Positions "),
        );
    frame.render_widget(pos_table, vertical[3]);
    if state.paper_positions.is_empty() {
        draw_empty_note(
            frame,
            vertical[3],
            "No open paper positions. Press o to place a paper order.",
        );
    }

    let fill_cells = state
        .recent_fills
        .iter()
        .map(|f| {
            let color = match f.side {
                Side::Buy => UP,
                Side::Sell => DOWN,
            };
            let fee = format!(
                "{} {}",
                fmt_decimal_compact(f.fee.amount, f.fee.currency.minor_scale()),
                f.fee.currency
            );
            vec![
                words(fmt_utc_hms(f.ts_ns), muted),
                words(f.venue_order_id.clone(), muted),
                words(f.instrument.to_string(), Style::default()),
                words(
                    f.side.to_string(),
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ),
                price_value(f.fill_price.as_decimal(), Style::default()),
                figure(
                    fmt_qty(f.fill_qty.as_decimal()),
                    f.fill_qty.as_decimal(),
                    Style::default(),
                ),
                words(fee, Style::default()),
            ]
        })
        .collect();
    let fill_columns = [
        col("TIME", 9, 3, false),
        col("ORDER", 10, 1, false),
        col("INSTRUMENT", 13, 7, false),
        col("SIDE", 4, 6, false),
        col("PRICE", 9, 4, false),
        col("QTY", 7, 5, false),
        col("FEE", 11, 2, false),
    ];
    let avail = vertical[4].width.saturating_sub(2);
    let (header, rows, widths) = fit_table(&fill_columns, fill_cells, avail);
    let fills_table = Table::new(rows, widths)
        .header(header.style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(BORDER_MUTED))
                .title(" Recent Paper Fills "),
        );
    frame.render_widget(fills_table, vertical[4]);
    if state.recent_fills.is_empty() {
        draw_empty_note(frame, vertical[4], "No paper fills yet.");
    }
}

fn draw_risk_radar_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    report: &stockwise_engine::risk_radar::RiskReport,
) {
    let mut lines = Vec::new();
    let inner_w = usize::from(area.width.saturating_sub(2));
    for section in &report.by_currency {
        let bench = section.benchmark.as_deref().unwrap_or("none");
        let beta = section
            .portfolio_beta
            .map_or_else(|| "n/a".into(), |b| format!("{b:.2}"));
        let corr = section
            .portfolio_correlation
            .map_or_else(|| "n/a".into(), |c| format!("{c:.2}"));
        let header = format!(
            " {} ({} held) │ Top5 {:.1}% │ {} β={} r={}",
            section.currency, section.holding_count, section.top5_pct, bench, beta, corr
        );
        lines.push(Line::from(Span::styled(
            truncate(&header, inner_w),
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        )));
        for b in section.breaches.iter().take(3) {
            lines.push(Line::from(Span::styled(
                truncate(&format!(" [!] {}", b.message), inner_w),
                Style::default().fg(WARN).add_modifier(Modifier::BOLD),
            )));
        }
        for s in section.sectors.iter().take(4) {
            let filled = ((s.weight_pct.to_f64().unwrap_or(0.0) / 100.0).clamp(0.0, 1.0) * 10.0)
                .round() as usize;
            let bar = format!(
                "{}{}",
                "█".repeat(filled),
                "░".repeat(10usize.saturating_sub(filled))
            );
            let flag = if s.breached { " [!]" } else { "" };
            let text = format!("  {:<16} {} {:>5.1}%{}", s.sector, bar, s.weight_pct, flag);
            lines.push(Line::from(Span::styled(
                truncate(&text, inner_w),
                Style::default().fg(if s.breached { WARN } else { TEXT_MUTED }),
            )));
        }
    }
    let has_breach = !report.all_breaches.is_empty();
    let title = if has_breach {
        format!(
            " Portfolio Risk Radar ({} alerts) ",
            report.all_breaches.len()
        )
    } else {
        " Portfolio Risk Radar ".to_string()
    };
    let panel = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(if has_breach { WARN } else { BORDER_MUTED }))
            .title(title),
    );
    frame.render_widget(panel, area);
}

/// The three limits of the risk gate on one line.
fn limits_line(limits: &RiskLimits, width: u16) -> Paragraph<'static> {
    let draw = |short: bool| {
        let amount = |value: Decimal| {
            let full = fmt_qty(value);
            if short {
                fit::number(&full, value, 7)
            } else {
                full
            }
        };
        let text = |text: String| vec![Span::raw(text)];
        vec![
            (
                3,
                text(format!(
                    " Limits: order {}",
                    amount(limits.max_order_notional)
                )),
            ),
            (
                2,
                text(format!(
                    " · position {}%",
                    amount(limits.max_position_weight_pct)
                )),
            ),
            (
                1,
                text(format!(" · day loss {}", amount(limits.max_daily_loss))),
            ),
        ]
    };
    let full: usize = draw(false)
        .iter()
        .flat_map(|(_, spans)| spans)
        .map(|s| s.content.chars().count())
        .sum();
    Paragraph::new(fit::line(draw(full > usize::from(width)), width))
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
    size: Option<String>,
    kill_switch_armed: bool,
) {
    let w = 54_u16
        .min(area.width.saturating_sub(4))
        .max(20.min(area.width));
    let h = 15_u16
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

    // The end of a long note, where the typing goes on.
    let (typed, room) = (
        ticket.note.chars().count(),
        usize::from(w).saturating_sub(21),
    );
    let note = if typed > room {
        let end = ticket.note.chars().skip(typed - room.saturating_sub(1));
        format!("…{}", end.collect::<String>())
    } else {
        ticket.note.clone()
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
        field_line(3, "Stop", &ticket.stop, "blank = does not wait"),
        field_line(4, "Note", &note, "why, for yourself"),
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
    } else if let Some(size) = size {
        lines.push(Line::from(Span::styled(
            format!("  {}", truncate(&size, w.saturating_sub(4) as usize)),
            Style::default().fg(TEXT_MUTED),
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

fn fit_money_cell(amount: rust_decimal::Decimal, currency: &str, width: usize) -> String {
    let full = format!("{amount} {currency}");
    if full.chars().count() <= width {
        return full;
    }
    let suffix_len = currency.chars().count() + 1;
    if let Some(num_width) = width.checked_sub(suffix_len)
        && num_width > 0
    {
        let num = crate::fit::number(&amount.to_string(), amount, num_width);
        let text = format!("{num} {currency}");
        if text.chars().count() <= width {
            return text;
        }
    }
    crate::fit::truncate(&full, width)
}

fn draw_queue_tab(frame: &mut Frame<'_>, area: Rect, state: &DeskState) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(5), Constraint::Length(6)])
        .split(area);

    let header = Row::new([
        "ID", "Status", "Strategy", "Side", "Qty", "Symbol", "Price", "Fees", "Risk",
    ])
    .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD));

    let rows: Vec<Row<'_>> = state
        .proposals
        .iter()
        .map(|p| {
            let status_color = match p.status {
                stockwise_engine::ProposalStatus::Pending => WARN,
                stockwise_engine::ProposalStatus::Approving => ACCENT,
                stockwise_engine::ProposalStatus::Approved => UP,
                stockwise_engine::ProposalStatus::Rejected => DOWN,
                stockwise_engine::ProposalStatus::Expired => TEXT_MUTED,
            };
            let risk_color = if p.risk_verdict.is_allowed() {
                UP
            } else {
                DOWN
            };
            let qty_cell = crate::fit::number(&p.qty.to_string(), p.qty, 8);
            let price_cell = fit_money_cell(p.reference_price, p.currency.code(), 14);
            let fees_cell = fit_money_cell(p.fees, p.currency.code(), 12);
            Row::new([
                Cell::from(p.id.clone()),
                Cell::from(p.status.as_str()).style(Style::default().fg(status_color)),
                Cell::from(p.strategy.clone()),
                Cell::from(p.side_str()),
                Cell::from(qty_cell),
                Cell::from(p.instrument.to_string()),
                Cell::from(price_cell),
                Cell::from(fees_cell),
                Cell::from(p.risk_verdict.summary()).style(Style::default().fg(risk_color)),
            ])
        })
        .collect();

    let widths = [
        Constraint::Length(9),
        Constraint::Length(9),
        Constraint::Length(14),
        Constraint::Length(5),
        Constraint::Length(8),
        Constraint::Length(14),
        Constraint::Length(14),
        Constraint::Length(12),
        Constraint::Min(12),
    ];

    let title = format!(
        " Approval Queue ({} total) — [a] Approve  [x] Reject  [j/k] Select ",
        state.proposals.len()
    );
    let table = Table::new(rows, widths)
        .header(header)
        .block(
            Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_style(Style::default().fg(BORDER_MUTED)),
        )
        .row_highlight_style(Style::default().bg(ROW_SELECTED_BG));
    let mut table_state = TableState::default();
    if !state.proposals.is_empty() {
        table_state.select(Some(state.selected_proposal.min(state.proposals.len() - 1)));
    }
    frame.render_stateful_widget(table, chunks[0], &mut table_state);

    let detail_text = match state.proposals.get(state.selected_proposal) {
        Some(p) => {
            let breakeven = p
                .breakeven_price
                .map_or_else(|| "n/a".into(), |d| format!("{d} {}", p.currency.code()));
            let reason = p.decision_reason.as_deref().unwrap_or("-");
            vec![
                Line::from(format!(
                    "{} ({}) | {} {} {} @ {} {} | breakeven: {} | rationale: {}",
                    p.id,
                    p.status.as_str(),
                    p.side_str(),
                    p.qty,
                    p.instrument,
                    p.reference_price,
                    p.currency.code(),
                    breakeven,
                    p.rationale,
                )),
                Line::from(format!(
                    "Charges [{}]: total={} {}  exit={}  brokerage={}  stt={}  exchange={}  sebi={}  gst={}  stamp={}  dp={}",
                    p.cost_model,
                    p.fees,
                    p.currency.code(),
                    p.exit_fees,
                    p.charges.brokerage,
                    p.charges.stt,
                    p.charges.exchange,
                    p.charges.sebi,
                    p.charges.gst,
                    p.charges.stamp,
                    p.charges.dp,
                )),
                Line::from(format!(
                    "Risk gate: {} | Decision note: {}",
                    p.risk_verdict.summary(),
                    reason,
                )),
            ]
        }
        None => vec![Line::from(
            "No staged proposals yet. Run `stockwise run <strategy> --propose` to stage orders for review.",
        )],
    };
    let detail = Paragraph::new(detail_text).wrap(Wrap { trim: true }).block(
        Block::default()
            .title(" Selected Proposal Fee & Risk Preview ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(BORDER_MUTED)),
    );
    frame.render_widget(detail, chunks[1]);
}

fn draw_proposal_prompt_modal(
    frame: &mut Frame<'_>,
    area: Rect,
    prompt: &crate::app::ProposalPrompt,
) {
    let width = area.width.clamp(24, 72);
    let height = 7.min(area.height);
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    let modal = Rect::new(x, y, width, height);
    frame.render_widget(Clear, modal);
    let (title, color) = match prompt.action {
        crate::app::ProposalAction::Approve => (" Confirm Proposal Approval (Paper) ", UP),
        crate::app::ProposalAction::Reject => (" Confirm Proposal Rejection ", DOWN),
    };
    let text = vec![
        Line::from(prompt.summary.as_str()),
        Line::from(""),
        Line::from(Span::styled(
            "Press [y] / [Enter] to confirm, or [n] / [Esc] to cancel.",
            Style::default().fg(WARN).add_modifier(Modifier::BOLD),
        )),
    ];
    let paragraph = Paragraph::new(text)
        .alignment(Alignment::Center)
        .wrap(Wrap { trim: true })
        .block(
            Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_style(Style::default().fg(color)),
        );
    frame.render_widget(paragraph, modal);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::WatchGroupState;
    use crate::render_text;
    use rust_decimal_macros::dec;
    use std::collections::BTreeSet;
    use stockwise_types::{
        Currency, Fill, InstrumentId, Money, OrderBookL2, Position, Qty, SessionState, Tick,
    };

    fn px(value: Decimal) -> Price {
        Price::try_new(value).unwrap()
    }

    /// Big and negative everywhere a number is drawn.
    fn large_losses() -> DeskState {
        let ids = ["RELIANCE.NS", "AAPL"].map(|s| s.parse().unwrap());
        let group = WatchGroupState::new("watch", ids.to_vec());
        let mut state = DeskState::new(vec![group], Currency::USD, 5_000);
        state.now_ns = 1_000_000_000_000_000;
        state.last_updated = Some("12:34:56Z".into());
        state.paper_cash = vec![Money::new(dec!(-123456789.12), Currency::USD)];
        let fill = |id: &InstrumentId, side, price, qty| Fill {
            client_order_id: "c".into(),
            venue_order_id: "paper-123456789".into(),
            instrument: id.clone(),
            side,
            fill_price: px(price),
            fill_qty: Qty::new(qty),
            fee: Money::new(dec!(1234.56), id.quote_currency().unwrap()),
            ts_ns: 45_296_000_000_000,
        };
        let held = [
            (&ids[0], Side::Sell, dec!(1250.55), dec!(987654)),
            (&ids[1], Side::Buy, dec!(98765.43), dec!(27340)),
        ];
        for (id, side, price, qty) in held {
            let currency = id.quote_currency().unwrap();
            let mut position = Position::new(id.clone(), currency, Decimal::ONE);
            let fill = fill(id, side, price, qty);
            position.apply_fill(&fill).unwrap();
            state.paper_positions.push(position);
            state.recent_fills.push(fill);
        }
        state.sync_positions();
        for (id, last, close) in [
            (&ids[0], dec!(130000.55), dec!(65000)),
            (&ids[1], dec!(143.25), dec!(98765)),
        ] {
            let tick = Tick {
                instrument: id.clone(),
                ts_ns: state.now_ns,
                last: px(last),
                size: Qty::ZERO,
                bid: Some(px(last)),
                ask: Some(px(last + dec!(1234.5))),
                session: SessionState::Regular,
            };
            state.apply_prev_close(&tick, Some(px(close)), state.now_ns);
            state.apply_quote(&tick);
        }
        let level = |price, qty| BookLevel {
            price: px(price),
            qty: Qty::new(qty),
        };
        state.book = Some(OrderBookL2 {
            instrument: ids[0].clone(),
            ts_ns: 0,
            bids: vec![level(dec!(129999.55), dec!(1234567))],
            asks: vec![level(dec!(130001.55), dec!(7654321))],
        });
        state.bars = (1..30)
            .map(|i| Bar {
                instrument: ids[0].clone(),
                open_ts_ns: i,
                close_ts_ns: i + 1,
                open: px(dec!(98765432) + Decimal::from(i)),
                high: px(dec!(98765999)),
                low: px(dec!(98760001)),
                close: px(dec!(98765000) + Decimal::from(i)),
                volume: dec!(1000),
            })
            .collect();
        state.status_line = "Filled 987654 RELIANCE.NS at 130000.55".into();
        state.risk_limits = Some(RiskLimits {
            max_order_notional: dec!(123456789),
            max_position_weight_pct: dec!(25),
            max_daily_loss: dec!(98765432),
            kill_switch_armed: false,
        });
        state
    }

    /// The words on screen that hold a digit.
    fn numbers(screen: &str) -> BTreeSet<String> {
        let gap = |c: char| {
            c.is_whitespace()
                || ('\u{2500}'..='\u{259f}').contains(&c)
                || "▸·".contains(c)
                || ('\u{2800}'..='\u{28ff}').contains(&c)
        };
        screen
            .split(gap)
            .map(|w| w.trim_matches(|c| "()[],;:".contains(c)).to_string())
            .filter(|w| w.chars().any(|c| c.is_ascii_digit()))
            .collect()
    }

    #[test]
    fn amounts_in_mixed_currencies_always_show_their_currency() {
        let header = |symbols: &[&str], width| {
            let ids = symbols.iter().map(|s| s.parse().unwrap()).collect();
            let group = crate::app::WatchGroupState::new("w", ids);
            let screen = render_text(
                &DeskState::new(vec![group], Currency::USD, 1_000),
                width,
                24,
            );
            let line = screen.lines().find(|l| l.contains("SYMBOL"));
            line.unwrap_or_else(|| panic!("no header in\n{screen}"))
                .to_string()
        };
        for width in 40..=120 {
            let line = header(&["AAPL", "RELIANCE.NS"], width);
            let amounts = line.contains("VALUE") || line.contains("U.PNL");
            assert!(!amounts || line.contains("CCY"), "{width}: {line}");
        }
        assert!(!header(&["AAPL", "NVDA"], 60).contains("CCY"));
    }

    #[test]
    fn a_message_has_the_color_of_its_kind_and_the_note_beside_it_stays_yellow() {
        let color_at = |state: &DeskState, text: &str| {
            let backend = ratatui::backend::TestBackend::new(120, 30);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal.draw(|frame| draw(frame, state)).unwrap();
            let buffer = terminal.backend().buffer();
            let row = buffer.area.height - 2;
            let line: String = (0..120).map(|x| buffer[(x, row)].symbol()).collect();
            let at = line.find(text).unwrap_or_else(|| panic!("{text}: {line}"));
            buffer[(u16::try_from(at).unwrap(), row)].fg
        };
        let mut state = large_losses();
        state.persistent_note = Some("Lock-in ends".into());
        for (tone, color) in [
            (Tone::Plain, TEXT_MUTED),
            (Tone::Good, UP),
            (Tone::Warning, WARN),
            (Tone::Bad, DOWN),
        ] {
            state.say(tone, "Said this".into());
            assert_eq!(color_at(&state, "Said this"), color);
            assert_eq!(color_at(&state, "Lock-in"), WARN);
            // A kind belongs to one message, not to the next.
            state.status_line = "Something else".into();
            assert_eq!(color_at(&state, "Something else"), WARN);
        }
    }

    #[test]
    fn no_width_shows_part_of_a_number_as_if_it_were_all_of_it() {
        let mut state = large_losses();
        for tab in DeskTab::ALL {
            state.set_tab(tab);
            // Everything in full, then every way each number may be shortened.
            let mut allowed = numbers(&render_text(&state, 400, 60));
            let mut alone = state.clone();
            alone.zoomed = true;
            allowed.extend(numbers(&render_text(&alone, 400, 60)));
            for full in allowed.clone() {
                let bare = full.trim_start_matches('+').trim_end_matches('%');
                if let Ok(value) = bare.parse::<Decimal>() {
                    allowed.extend((1..=20).map(|w| fit::number(&full, value, w)));
                }
            }
            let sizes = [None, Some(0), Some(100)];
            let sizes = sizes.into_iter().flat_map(|a| sizes.map(|b| (a, b)));
            for (width, sizes) in (40..=130).flat_map(|w| sizes.clone().map(move |s| (w, s))) {
                if width < 100 && sizes != (None, None) {
                    continue;
                }
                (state.list_percent, state.lower_percent) = sizes;
                let screen = render_text(&state, width, 24);
                for word in numbers(&screen) {
                    let cut = word.strip_suffix('…');
                    let marked = cut.is_some_and(|w| !w.ends_with(|c: char| c.is_ascii_digit()));
                    assert!(
                        marked
                            || allowed.contains(&word)
                            || allowed.iter().any(|a| {
                                cut.is_some_and(|c| c.contains('.') && a.starts_with(c))
                            }),
                        "{word:?} on {tab:?} at {width} columns:\n{screen}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_exec_tab_says_whether_trading_is_allowed_and_within_what() {
        let mut state = large_losses();
        state.set_tab(DeskTab::Execution);
        let screen = render_text(&state, 80, 24);
        assert!(screen.contains("Trading: allowed"), "{screen}");
        let limits = "order 123456789 · position 25% · day loss 98765432";
        assert!(screen.contains(limits), "{screen}");
        state.kill_switch_armed = true;
        let screen = render_text(&state, 80, 24);
        assert!(screen.contains("Trading: halted by you (!)"), "{screen}");
        for by in ["settings file", "unreadable settings"] {
            state.settings_halt = Some(by);
            let screen = render_text(&state, 80, 24);
            assert!(screen.contains("halted by you (!)"), "{screen}");
            let also = format!("Also: {by} (PAPER ONLY)");
            assert!(screen.contains(&also), "{screen}");
        }
        state.kill_switch_armed = false;
        for tab in [DeskTab::Execution, DeskTab::Watchlist] {
            state.set_tab(tab);
            let screen = render_text(&state, 80, 24);
            assert!(screen.contains("by unreadable settings"), "{screen}");
            assert!(screen.contains(" HALTED "), "{screen}");
        }
    }

    #[test]
    fn a_number_is_shortened_with_a_unit_or_not_shown() {
        assert_eq!(fit::number("-27340.00", dec!(-27340), 10), "-27340.00");
        assert_eq!(fit::number("-27340.00", dec!(-27340), 7), "-27.34K");
        assert_eq!(fit::number("+1234567.00", dec!(1234567), 6), "+1235K");
        assert_eq!(fit::number("+1234567.00", dec!(1234567), 5), "+1.2M");
        assert_eq!(fit::number("-100.00%", dec!(-100), 7), "…");
        assert_eq!(fit::number("-999.99", dec!(-999.99), 5), "…");
        assert_eq!(fit::number("0.00001234", dec!(0.00001234), 6), "…");
        assert_eq!(fit::number("12.3456", dec!(12.3456), 6), "12.34…");
        assert_eq!(truncate("price 123456 old", 10), "price …");
    }
}
