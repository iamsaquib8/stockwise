//! The report for the terminal.

use super::{Kind, Part, Report};
use crate::cli::returns::show::verdict;
use std::fmt::Write as _;

pub(super) fn text(report: &Report) -> String {
    let mut out = format!(
        "{}\nReal shares, paper strategies and the index. After charges and before tax.\n",
        report.title()
    );
    for part in &report.parts {
        out += &part_text(part);
    }
    out += "\nHow to read this\n";
    for line in report.about() {
        let _ = writeln!(out, "- {line}");
    }
    out
}

/// A name from a file can have anything in it.
fn plain(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

fn part_text(part: &Part) -> String {
    let kind = match part.kind {
        Kind::Real => "REAL MONEY",
        Kind::Paper => "PAPER MONEY",
    };
    let mut out = format!("\n{kind}: {}\n", plain(&part.title));
    if let Some(empty) = &part.empty {
        let _ = writeln!(out, "{}", plain(empty));
        return out;
    }
    if let Some(index) = &part.index {
        let _ = writeln!(out, "Next to {index}");
    }
    for row in &part.rows {
        let line = format!("  {:<28} {:>26} {:>18}", row.label, row.own, row.index);
        let _ = writeln!(out, "{}", line.trim_end());
    }
    if let Some(so_far) = &part.so_far {
        let _ = writeln!(out, "{}", plain(so_far));
    }
    let _ = writeln!(out, "Verdict: {}. {}", verdict(part.verdict), part.why);
    if !part.unsure.is_empty() {
        out += "Missing or not certain\n";
        for line in &part.unsure {
            let _ = writeln!(out, "- {}", plain(line));
        }
    }
    out
}
