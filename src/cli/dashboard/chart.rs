//! Lines over time as an SVG that fits every window, and the same numbers as a table.
//!
//! The page draws no numbers by itself: the script reads a chart from the table below it.

use super::page::esc;
use super::share_page::long;
use chrono::{Datelike, NaiveDate};
use rust_decimal::prelude::ToPrimitive;
use std::fmt::Write as _;

pub(super) const HEIGHT: f64 = 320.0;
const TOP: f64 = 22.0;
pub(super) const BOTTOM: f64 = 290.0;

/// Where days and prices are on the drawing. Across it counts in percent, so that it fits every window.
pub(super) struct Scale {
    from: NaiveDate,
    days: f64,
    pub(super) low: f64,
    pub(super) high: f64,
    step: f64,
}

impl Scale {
    /// That fits `points`.
    pub(super) fn new(points: impl Iterator<Item = (NaiveDate, f64)>) -> Option<Self> {
        let points: Vec<(NaiveDate, f64)> = points.filter(|(_, v)| v.is_finite()).collect();
        let first = points.iter().map(|p| p.0).min()?;
        let last = points.iter().map(|p| p.0).max()?;
        let (low, high) = points
            .iter()
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), (_, v)| {
                (a.min(*v), b.max(*v))
            });
        // Falls of a price that never fell are all zero.
        let span = match (high - low).max(high.abs() * 0.01) {
            0.0 => 1.0,
            span => span,
        };
        let step = round_step(span)?;
        let (mut low, mut high) = ((low / step).floor(), (high / step).ceil());
        // A price that never changes can lie on a line of the grid.
        if high - low < 1.0 {
            (low, high) = (low - 1.0, high + 1.0);
        }
        Some(Self {
            from: first,
            days: (last - first).num_days().max(1).to_f64()?,
            low: low * step,
            high: high * step,
            step,
        })
    }

    /// In percent of the width, a little away from both edges.
    pub(super) fn x(&self, day: NaiveDate) -> f64 {
        let days = (day - self.from).num_days().to_f64().unwrap_or(0.0);
        1.0 + days / self.days * 98.0
    }

    /// The lines of the grid.
    fn levels(&self) -> Vec<f64> {
        let count = ((self.high - self.low) / self.step).round();
        (0..=count.to_i32().unwrap_or(0))
            .map(|i| self.low + f64::from(i) * self.step)
            .collect()
    }

    pub(super) fn y(&self, value: f64) -> f64 {
        BOTTOM - (value - self.low) / (self.high - self.low) * (BOTTOM - TOP)
    }
}

/// A round step that gives three to six lines.
fn round_step(span: f64) -> Option<f64> {
    let rough = span / 5.0;
    let unit = 10_f64.powf(rough.log10().floor());
    let step = [1.0, 2.0, 5.0, 10.0]
        .into_iter()
        .find(|m| rough <= m * unit)?
        * unit;
    (step.is_finite() && step > 0.0).then_some(step)
}

/// One line of a chart. `class` is its colour and its pattern.
pub(super) struct Line {
    class: &'static str,
    points: Vec<(NaiveDate, f64)>,
}

impl Line {
    pub(super) fn new(class: &'static str, points: impl Iterator<Item = (NaiveDate, f64)>) -> Self {
        let points = points.filter(|(_, v)| v.is_finite()).collect();
        Self { class, points }
    }

    fn html(&self, scale: &Scale) -> String {
        let points: Vec<String> = self
            .points
            .iter()
            .map(|(day, v)| format!("{:.1},{:.1}", scale.x(*day) * 10.0, scale.y(*v)))
            .collect();
        format!(
            "<polyline class=\"line {}\" points=\"{}\"/>",
            self.class,
            points.join(" ")
        )
    }
}

/// The drawing: `level` words the numbers beside it, and `over` is drawn on top of the lines.
pub(super) fn frame(
    what: &str,
    scale: &Scale,
    level: impl Fn(f64) -> String,
    days: &[NaiveDate],
    lines: &[Line],
    over: &str,
) -> String {
    let mut out = format!(
        "<div class=\"chart\" tabindex=\"0\" role=\"group\" aria-label=\"{}. Left and right read it day by day; the table below has the same numbers.\">\
         <svg class=\"levels\" width=\"80\" height=\"{HEIGHT}\" aria-hidden=\"true\">",
        esc(what)
    );
    let levels = scale.levels();
    for each in &levels {
        let _ = write!(
            out,
            "<text class=\"end\" x=\"73\" y=\"{:.1}\">{}</text>",
            scale.y(*each) + 4.0,
            level(*each)
        );
    }
    let _ = write!(
        out,
        "</svg><svg class=\"plot\" width=\"100%\" height=\"{HEIGHT}\" aria-hidden=\"true\">"
    );
    for each in &levels {
        let y = scale.y(*each);
        let _ = write!(
            out,
            "<line class=\"grid\" x1=\"0\" x2=\"100%\" y1=\"{y:.1}\" y2=\"{y:.1}\"/>"
        );
    }
    for (day, name, narrow) in day_names(days) {
        let _ = write!(
            out,
            "<text class=\"mid{}\" x=\"{:.2}%\" y=\"{}\">{name}</text>",
            if narrow { "" } else { " wide" },
            scale.x(day),
            HEIGHT - 8.0
        );
    }
    let lines: String = lines.iter().map(|line| line.html(scale)).collect();
    let _ = write!(
        out,
        "<svg viewBox=\"0 0 1000 {HEIGHT}\" preserveAspectRatio=\"none\" width=\"100%\" height=\"{HEIGHT}\">{lines}</svg>{over}</svg></div>"
    );
    out
}

/// A line and its name below a chart.
pub(super) fn key(class: &str, name: &str) -> String {
    format!(
        "<span><svg viewBox=\"0 0 24 4\" aria-hidden=\"true\"><path class=\"line {class}\" d=\"M0 2H24\"/></svg>{name}</span>"
    )
}

/// The numbers of a chart, the newest first. `heads` name the columns after the day, and `rows` have them as HTML.
pub(super) fn as_table(
    id: &str,
    heads: &[&str],
    rows: &[(NaiveDate, Vec<String>)],
    scale: &Scale,
) -> String {
    let mut out = format!(
        "<details class=\"as-table\" data-id=\"table {id}\"><summary>The same as a table</summary><div class=\"scroll\"><table class=\"points\"><thead><tr><th>Day</th>",
    );
    for head in heads {
        out += &match *head {
            "" => "<th data-plain>What happened</th>".to_string(),
            head => format!("<th>{head}</th>"),
        };
    }
    out += "</tr></thead><tbody>";
    for (day, cells) in rows.iter().rev() {
        let _ = write!(
            out,
            "<tr data-x=\"{:.2}\"><td>{}</td>",
            scale.x(*day),
            long(*day)
        );
        for cell in cells {
            let _ = write!(out, "<td>{cell}</td>");
        }
        out += "</tr>";
    }
    out + "</tbody></table></div></details>"
}

/// The names under the chart, and whether they also fit a narrow window.
fn day_names(days: &[NaiveDate]) -> Vec<(NaiveDate, String, bool)> {
    let (Some(first), Some(last)) = (days.first(), days.last()) else {
        return Vec::new();
    };
    let span = (*last - *first).num_days();
    if span <= 45 {
        let weeks = days.iter().step_by(5).enumerate();
        return weeks
            .map(|(i, day)| (*day, day.format("%-d %b").to_string(), i % 2 == 0))
            .collect();
    }
    let every = match span {
        ..=200 => 1,
        201..=400 => 2,
        401..=1_200 => 6,
        _ => 12,
    };
    let months = (first.year()..=last.year())
        .flat_map(|year| (1..=12).filter_map(move |m| NaiveDate::from_ymd_opt(year, m, 1)))
        .filter(|day| (day.month0() % every == 0) && *first < *day && *day < *last);
    // A name at the very edge would be cut off.
    let edge = (span / 25).max(3);
    let fits =
        months.filter(|day| (*day - *first).num_days() > edge && (*last - *day).num_days() > edge);
    fits.enumerate()
        .map(|(i, day)| {
            let name = if day.month() == 1 {
                day.format("%Y")
            } else {
                day.format("%b")
            };
            (day, name.to_string(), i % 2 == 0)
        })
        .collect()
}
