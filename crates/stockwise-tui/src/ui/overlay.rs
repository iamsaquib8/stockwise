//! The help and the commands, over the desk. The top bar stays free, so that the paper badge is always seen.

use super::*;
use crate::keys::Palette;

/// The place of an overlay below the top bar, at most `width` by `height`.
fn place(area: Rect, width: u16, height: u16) -> Rect {
    let width = area.width.min(width);
    let height = area.height.saturating_sub(2).min(height);
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + area.height.min(1),
        width,
        height,
    )
}

fn block(title: &str) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT))
        .title(format!(" {title} "))
}

/// All keys, from the line `from` on.
pub(super) fn draw_help(frame: &mut Frame<'_>, area: Rect, state: &DeskState, from: usize) {
    let lines = state.help_lines();
    let rows = u16::try_from(lines.len() + 2).unwrap_or(u16::MAX);
    let area = place(area, 78, rows);
    let block = block("Keys");
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    let hidden = lines.len().saturating_sub(usize::from(inner.height));
    let from = from.min(hidden);
    let more = if from < hidden { " j more " } else { "" };
    frame.render_widget(block.title_bottom(more), area);
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let width = usize::from(inner.width);
    let lines = lines.into_iter().skip(from).map(|(keys, what)| {
        if keys.is_empty() {
            return Line::styled(truncate(&format!(" {what}"), width), bold);
        }
        Line::from(vec![
            Span::styled(format!("   {keys:<9}"), bold.fg(ACCENT)),
            Span::raw(truncate(what, width.saturating_sub(12))),
        ])
    });
    frame.render_widget(Paragraph::new(lines.collect::<Vec<_>>()), inner);
}

/// The line to type a command, and the ones that fit.
pub(super) fn draw_palette(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &DeskState,
    palette: &Palette,
) {
    let fitting = state.fitting(&palette.typed);
    let area = place(area, 70, 15);
    let block = block("Commands");
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    let width = usize::from(inner.width);
    let muted = Style::default().fg(TEXT_MUTED);
    let mut lines = vec![Line::styled(
        format!(" : {}█", palette.typed),
        Style::default().fg(ACCENT),
    )];
    if fitting.is_empty() {
        lines.push(Line::styled(
            " No command fits. Backspace to go back",
            muted,
        ));
    }
    let rows = usize::from(inner.height.saturating_sub(1)).max(1);
    let from = (palette.chosen + 1).saturating_sub(rows);
    for (n, entry) in fitting.iter().enumerate().skip(from).take(rows) {
        let name = truncate(&entry.name, width.saturating_sub(entry.keys.len() + 4));
        let gap = width.saturating_sub(name.chars().count() + entry.keys.len() + 4);
        let line = Line::from(vec![
            Span::raw(format!(
                " {} {name}",
                if n == palette.chosen { '▸' } else { ' ' }
            )),
            Span::raw(" ".repeat(gap)),
            Span::styled(entry.keys, Style::default().fg(ACCENT)),
            Span::raw(" "),
        ]);
        lines.push(if n == palette.chosen {
            line.style(
                Style::default()
                    .bg(ROW_SELECTED_BG)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            line
        });
    }
    frame.render_widget(Paragraph::new(lines), inner);
}
