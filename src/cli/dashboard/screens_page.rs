//! Saved screens as finished HTML.

use super::facts::View;
use super::page::{esc, markets, told};
use super::screens::{SavedScreens, ScreenAsk, summarize};
use crate::cli::report::short;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use stockwise_engine::{Change, SavedRow, SavedScreen, Status};

const EXAMPLE: &str = "stockwise screen check examples/strategies/screen_momentum.toml --symbols AAPL,MSFT,JNJ,JPM,XOM";

/// What a refresh of the screens view replaces.
pub(super) fn screens(view: &View, saved: &SavedScreens, ask: ScreenAsk) -> String {
    let mut out = markets(view);
    match saved {
        SavedScreens::Missing | SavedScreens::Empty => {
            let _ = write!(
                out,
                "<div class=\"lead\"><h1>No saved screens yet.</h1>\
                 <p>Run <code>screen check</code> to save a screen and compare choices over time. \
                 Output of rules you chose. Not advice.</p></div></div></div>\
                 <section class=\"wrap piece\"><p>Make and save your first screen:</p>\
                 <div><pre>{}</pre><button type=\"button\" class=\"copy\">Copy</button></div></section>",
                esc(EXAMPLE)
            );
            out
        }
        SavedScreens::Error(err) => {
            let _ = write!(
                out,
                "<div class=\"lead\"><h1>Saved screens could not be read.</h1>\
                 <p>{}</p></div></div></div>",
                esc(err)
            );
            out
        }
        SavedScreens::Ready(list) => {
            let idx = ask
                .id
                .and_then(|id| list.iter().position(|(row_id, _)| *row_id == id))
                .unwrap_or(0);
            let (_, selected) = &list[idx];
            let sum = summarize(selected);
            let headline = format!(
                "{} chose {} of {} from {}.",
                selected.strategy,
                sum.held(),
                plural(sum.total, "symbol"),
                selected.list
            );
            let detail = format!(
                "{} ({}): {} passed, {} no answer, {} does not apply, {} out. Output of rules you chose. Not advice.",
                selected.day,
                selected.currency.code(),
                sum.passed(),
                sum.no_answer,
                sum.does_not_apply,
                sum.out
            );
            let _ = write!(
                out,
                "<div class=\"lead\"><h1>{}</h1><p>{}</p></div></div></div>",
                told(&headline),
                esc(&detail)
            );
            out += &history_table(list, idx);
            out += &detail_table(selected);
            out
        }
    }
}

fn history_table(list: &[(i64, SavedScreen)], selected_idx: usize) -> String {
    let mut out = String::from(
        "<section class=\"wrap piece\"><h2>Saved screens</h2>\
         <table><thead><tr><th>Day</th><th>Strategy</th><th>List</th><th>Currency</th>\
         <th>Chosen</th><th>Passed</th><th>No answer</th><th>Changes</th><th>Version</th></tr></thead><tbody>",
    );
    for (i, (id, one)) in list.iter().enumerate() {
        let sum = summarize(one);
        let href = format!("screens?s={id}");
        let here = if i == selected_idx {
            " aria-current=\"page\""
        } else {
            ""
        };
        let changes = match (sum.new_count, sum.gone_count) {
            (0, 0) => "—".into(),
            (added, removed) => format!("+{added} / −{removed}"),
        };
        let _ = write!(
            out,
            "<tr><td><a href=\"{href}\"{here}>{}</a></td><td>{}</td><td>{}</td><td>{}</td>\
             <td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            esc(&one.day.to_string()),
            esc(&one.strategy),
            esc(&one.list),
            esc(one.currency.code()),
            sum.held(),
            sum.passed(),
            sum.no_answer,
            esc(&changes),
            esc(&one.version)
        );
    }
    out += "</tbody></table></section>";
    out
}

fn detail_table(screen: &SavedScreen) -> String {
    let mut limits = Vec::new();
    if let Some(top) = screen.top {
        limits.push(format!("top {top}"));
    }
    if let Some(keep) = screen.keep {
        limits.push(format!("keep {keep}"));
    }
    let meta = if limits.is_empty() {
        String::new()
    } else {
        format!(" ({})", limits.join(", "))
    };
    let mut out = format!(
        "<section class=\"wrap piece\"><h2>{} on {}{}</h2>\
         <table><thead><tr><th>Place</th><th>Symbol</th><th>Status</th><th>Rank</th>\
         <th>Close</th><th>Days to sell</th><th>Why</th><th>Source</th></tr></thead><tbody>",
        esc(&screen.strategy),
        esc(&screen.day.to_string()),
        esc(&meta)
    );
    for row in &screen.rows {
        let place = row.place.map_or_else(|| "—".into(), |p| p.to_string());
        let rank = row.rank.map_or_else(|| "—".into(), |r| format!("{r:.4}"));
        let close = row.close.map_or_else(|| "—".into(), |c| format!("{c:.2}"));
        let days = row
            .days_to_sell
            .map_or_else(|| "—".into(), |d| format!("{d:.1}"));
        let status = match row.change {
            Some(Change::New) => format!("{} (new)", status_label(row.status)),
            Some(Change::Gone) => format!("{} (gone)", status_label(row.status)),
            None => status_label(row.status).to_string(),
        };
        let source = row_source(row);
        let _ = write!(
            out,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            esc(&place),
            esc(&short(&row.symbol.to_string())),
            esc(&status),
            esc(&rank),
            esc(&close),
            esc(&days),
            esc(&row.why),
            esc(&source)
        );
    }
    out += "</tbody></table></section>";
    out
}

fn status_label(status: Status) -> &'static str {
    match status {
        Status::Chosen => "chosen",
        Status::Stays => "stays",
        Status::NoRoom => "no room",
        Status::Out => "out",
        Status::NoAnswer => "no answer",
        Status::DoesNotApply => "does not apply",
        Status::NotKnown => "not known",
    }
}

fn row_source(row: &SavedRow) -> String {
    let mut sources = BTreeSet::new();
    if !row.source.is_empty() {
        sources.insert(row.source.as_str());
    }
    for fig in &row.figures {
        if !fig.origin.source.is_empty() {
            sources.insert(fig.origin.source.as_str());
        }
    }
    if sources.is_empty() {
        "—".into()
    } else {
        sources.into_iter().collect::<Vec<_>>().join(", ")
    }
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;
    use rust_decimal_macros::dec;
    use stockwise_engine::{ListKind, Origin, SavedFigure};
    use stockwise_types::Currency;

    fn sample_view() -> View {
        crate::cli::dashboard::facts::tests::see(
            &crate::cli::dashboard::facts::tests::config(),
            &crate::cli::dashboard::facts::tests::rows(),
        )
    }

    #[test]
    fn empty_and_error_states_are_clear_and_escaped() {
        let view = sample_view();
        let empty = screens(&view, &SavedScreens::Missing, ScreenAsk::default());
        assert!(empty.contains("No saved screens yet."));
        assert!(empty.contains("stockwise screen check"));
        assert!(empty.contains("Not advice."));

        let err = screens(
            &view,
            &SavedScreens::Error("<script>bad</script>".into()),
            ScreenAsk::default(),
        );
        assert!(!err.contains("<script>"));
        assert!(err.contains("&lt;script&gt;bad&lt;/script&gt;"));
    }

    #[test]
    fn ready_state_renders_and_escapes_saved_screen_rows() {
        let view = sample_view();
        let day = NaiveDate::from_ymd_opt(2027, 1, 2).unwrap();
        let evil = "<b>bad</b>";
        let screen = SavedScreen {
            format: 1,
            day,
            made_at_ns: 1,
            list: evil.into(),
            list_kind: ListKind::File,
            currency: Currency::USD,
            strategy: "growth".into(),
            settings: "k".into(),
            settings_hash: "h".into(),
            version: "0.9.0".into(),
            amount: Some(dec!(10000)),
            top: Some(5),
            keep: Some(10),
            rows: vec![SavedRow {
                symbol: "AAPL".parse().unwrap(),
                kind: "listed".into(),
                status: Status::Chosen,
                place: Some(1),
                rank: Some(0.1234),
                why: evil.into(),
                day: Some(day),
                close: Some(dec!(190.5)),
                official_close: Some(true),
                days_to_sell: Some(0.3),
                extension_atr: None,
                source: "yahoo".into(),
                change: Some(Change::New),
                figures: vec![SavedFigure {
                    name: "roce".into(),
                    value: 0.25,
                    origin: Origin {
                        source: "SEC EDGAR".into(),
                        period_end: Some(day),
                        published: day,
                    },
                }],
                parts: Vec::new(),
            }],
        };
        let html = screens(
            &view,
            &SavedScreens::Ready(vec![(1, screen)]),
            ScreenAsk::default(),
        );
        assert!(!html.contains("<b>bad</b>"));
        assert!(html.contains("&lt;b&gt;bad&lt;/b&gt;"));
        assert!(html.contains("chosen (new)"));
        assert!(html.contains("SEC EDGAR, yahoo"));
        assert!(html.contains("top 5, keep 10"));
        assert!(html.contains("screens?s=1"));
        assert!(html.contains("Output of rules you chose. Not advice."));
    }

    #[test]
    fn explicit_selection_stays_pinned_when_newer_screen_is_saved() {
        let view = sample_view();
        let make = |day: (i32, u32, u32), strategy: &str| SavedScreen {
            format: 1,
            day: NaiveDate::from_ymd_opt(day.0, day.1, day.2).unwrap(),
            made_at_ns: 1,
            list: "list.txt".into(),
            list_kind: ListKind::File,
            currency: Currency::USD,
            strategy: strategy.into(),
            settings: "k".into(),
            settings_hash: "h".into(),
            version: "0.9.0".into(),
            amount: None,
            top: None,
            keep: None,
            rows: Vec::new(),
        };
        let a = (1, make((2027, 1, 1), "alpha"));
        let b = (2, make((2027, 1, 2), "beta"));
        let c = (3, make((2027, 1, 3), "gamma"));

        let pinned = ScreenAsk { id: Some(1) };
        let before = screens(
            &view,
            &SavedScreens::Ready(vec![b.clone(), a.clone()]),
            pinned,
        );
        let after = screens(
            &view,
            &SavedScreens::Ready(vec![c.clone(), b.clone(), a.clone()]),
            pinned,
        );
        assert!(before.contains("<h1>alpha chose 0 of 0 symbols from list.txt.</h1>"));
        assert!(after.contains("<h1>alpha chose 0 of 0 symbols from list.txt.</h1>"));

        let default_before = screens(
            &view,
            &SavedScreens::Ready(vec![b.clone(), a.clone()]),
            ScreenAsk::default(),
        );
        let default_after = screens(
            &view,
            &SavedScreens::Ready(vec![c, b, a]),
            ScreenAsk::default(),
        );
        assert!(default_before.contains("<h1>beta chose 0 of 0 symbols from list.txt.</h1>"));
        assert!(default_after.contains("<h1>gamma chose 0 of 0 symbols from list.txt.</h1>"));
    }
}
