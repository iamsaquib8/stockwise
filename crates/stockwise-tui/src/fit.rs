//! Making text fit a narrow screen without ever drawing part of a number as if it were whole.

use ratatui::text::{Line, Span};
use rust_decimal::Decimal;

const UNITS: [(i64, &str); 4] = [
    (1_000, "K"),
    (1_000_000, "M"),
    (1_000_000_000, "B"),
    (1_000_000_000_000, "T"),
];

fn chars(s: &str) -> usize {
    s.chars().count()
}

/// Cut `s` to `max` cells ending in `…`. A cut that would fall inside or right after a number
/// drops all of it so the ellipsis never looks like part of the number.
pub(crate) fn truncate(s: &str, max: usize) -> String {
    if chars(s) <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let numeric = |c: char| c.is_ascii_digit() || ".,:+-".contains(c);
    let mut out: String = s.chars().take(max - 1).collect();
    if s.chars().nth(max - 1).is_some_and(numeric) || out.ends_with(|c: char| c.is_ascii_digit()) {
        out.truncate(out.trim_end_matches(numeric).len());
    }
    out.push('…');
    out
}

/// `full` if it fits `width`, else `value` in thousands, millions, ..., else `…`.
/// `full` says whether it carries a plus sign or a percent sign.
pub(crate) fn number(full: &str, value: Decimal, width: usize) -> String {
    if chars(full) <= width {
        return full.to_string();
    }
    let plus = if full.starts_with('+') { "+" } else { "" };
    let percent = if full.ends_with('%') { "%" } else { "" };
    for (size, unit) in UNITS {
        // A unit larger than the value would show it as a fraction, or as nothing at all.
        if value.abs() < Decimal::from(size) {
            break;
        }
        let shown = value / Decimal::from(size);
        for dp in [2_usize, 1, 0] {
            let text = format!("{plus}{:.dp$}{unit}{percent}", shown.round_dp(dp as u32));
            if chars(&text) <= width {
                return text;
            }
        }
    }
    // Too small for a unit: keep the whole part and mark the decimals that are cut.
    let whole_fits = full.find('.').is_some_and(|dot| dot + 2 <= width);
    if percent.is_empty() && value.abs() < Decimal::from(1_000) && whole_fits {
        let mut text: String = full.chars().take(width - 1).collect();
        if text.contains(|c: char| ('1'..='9').contains(&c)) {
            text.push('…');
            return text;
        }
    }
    truncate("…", width)
}

/// A table column: its usual width and how early it is given up, lowest `rank` first.
pub(crate) struct Col {
    pub name: &'static str,
    pub width: u16,
    pub rank: u8,
    pub right: bool,
}

/// The columns that fit `avail` cells and the width of each. Whole columns are dropped first;
/// room left over goes to those whose `longest` text is wider than usual, by rank.
pub(crate) fn columns(cols: &[Col], longest: &[usize], avail: u16) -> Vec<(usize, u16)> {
    let mut kept: Vec<(usize, u16)> = cols.iter().enumerate().map(|(i, c)| (i, c.width)).collect();
    let used = |kept: &[(usize, u16)]| {
        kept.iter().map(|(_, w)| w).sum::<u16>() + (kept.len() as u16).saturating_sub(1)
    };
    while kept.len() > 1 && used(&kept) > avail {
        let lowest = (0..kept.len()).min_by_key(|&i| cols[kept[i].0].rank);
        kept.remove(lowest.unwrap_or(0));
    }
    if let [only] = kept.as_mut_slice() {
        only.1 = only.1.min(avail);
    }
    let mut spare = avail.saturating_sub(used(&kept));
    let mut order: Vec<usize> = (0..kept.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(cols[kept[i].0].rank));
    for i in order {
        let wanted =
            u16::try_from(longest.get(kept[i].0).copied().unwrap_or(0)).unwrap_or(u16::MAX);
        let more = wanted.saturating_sub(kept[i].1).min(spare);
        kept[i].1 += more;
        spare -= more;
    }
    kept
}

/// One line made of parts that are shown whole or not at all, the lowest rank going first.
pub(crate) fn line(mut parts: Vec<(u8, Vec<Span<'static>>)>, width: u16) -> Line<'static> {
    let width = usize::from(width);
    let used = |parts: &[(u8, Vec<Span<'static>>)]| {
        let text: String = parts
            .iter()
            .flat_map(|(_, spans)| spans.iter().map(|s| s.content.as_ref()))
            .collect();
        chars(text.trim_end())
    };
    let mut dropped = false;
    while !parts.is_empty() && used(&parts) > width {
        let lowest = (0..parts.len()).rev().min_by_key(|&i| parts[i].0);
        parts.remove(lowest.unwrap_or(0));
        dropped = true;
    }
    let mark = dropped && used(&parts) + 2 <= width;
    let mut spans: Vec<Span<'static>> = parts.into_iter().flat_map(|(_, spans)| spans).collect();
    if mark || (dropped && spans.is_empty() && width > 0) {
        spans.push(Span::raw(if spans.is_empty() { "…" } else { " …" }));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::truncate;

    #[test]
    fn truncate_never_ends_immediately_after_a_digit() {
        assert_eq!(truncate("NYSE 1 Jan 2027", 7), "NYSE …");
        assert_eq!(truncate("price 123456 old", 10), "price …");
    }
}
