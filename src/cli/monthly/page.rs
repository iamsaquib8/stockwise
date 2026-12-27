//! The report as one page without scripts, that loads nothing.

use super::{Kind, Part, Report};
use crate::cli::report::GENERATOR;
use crate::cli::report_html::esc;
use crate::cli::returns::show::verdict;
use std::fmt::Write as _;
use stockwise_engine::verdict::Verdict;

/// In a page that misses something that may be there the next time.
pub(super) const INCOMPLETE: &str = "<meta name=\"stockwise-page\" content=\"incomplete\">";

const STYLE: &str = "
:root{color-scheme:light dark;--page:#f7f7f7;--card:#fff;--ink:#191919;--soft:#5f5f5f;--line:#dcdcdc;--up:#0b7a5b;--down:#b53a08}
@media (prefers-color-scheme:dark){:root{--page:#101010;--card:#191919;--ink:#efefef;--soft:#a6a6a6;--line:#363636;--up:#35b08a;--down:#f08a68}}
*{box-sizing:border-box}
body{margin:0;background:var(--page);color:var(--ink);font:16px/1.5 system-ui,-apple-system,'Segoe UI',Roboto,sans-serif}
main{max-width:820px;margin:0 auto;padding:28px 16px 48px}
h1{font-size:30px;line-height:1.2;margin:0}
h2{font-size:20px;line-height:1.3;margin:2px 0 0;overflow-wrap:anywhere}
h3{font-size:15px;margin:18px 0 4px}
p{margin:6px 0}
.soft{color:var(--soft)}
section{background:var(--card);border:1px solid var(--line);border-radius:10px;padding:18px 20px;margin-top:18px}
section.paper{border-style:dashed;border-width:2px}
.kind{font-size:13px;font-weight:650;color:var(--soft);margin:0}
.verdict{display:inline-block;font-weight:650;border:1.5px solid var(--soft);border-radius:99px;padding:1px 12px;margin:10px 0 2px}
.ahead{color:var(--up);border-color:var(--up)}
.behind{color:var(--down);border-color:var(--down)}
.scroll{overflow-x:auto;margin-top:12px}
table{border-collapse:collapse;width:100%;font-variant-numeric:tabular-nums}
th,td{padding:7px 8px;text-align:right;border-bottom:1px solid var(--line);white-space:nowrap}
th{font-weight:500;color:var(--soft);font-size:14px;white-space:normal}
th:first-child,td:first-child{text-align:left;white-space:normal}
ul{margin:4px 0 0;padding-left:20px}
li{margin:3px 0;overflow-wrap:anywhere}
@media print{:root{color-scheme:light;--page:#fff;--card:#fff;--ink:#191919;--soft:#555;--line:#ddd}main{max-width:none;padding:0}section{break-inside:avoid}}
";

pub(super) fn page(report: &Report) -> String {
    let title = esc(&report.title());
    let mut out = format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         {GENERATOR} {}\">\n{}<title>{title}</title>\n<style>{STYLE}</style>\n</head>\n<body>\n<main>\n\
         <h1>{title}</h1>\n<p class=\"soft\">Real shares, paper strategies and the index. After charges and before tax.</p>\n",
        env!("CARGO_PKG_VERSION"),
        if report.outage {
            format!("{INCOMPLETE}\n")
        } else {
            String::new()
        }
    );
    for part in &report.parts {
        out += &section(part);
    }
    out += "<section>\n<h2>How to read this</h2>\n";
    out += &list(report.about());
    out += "</section>\n</main>\n</body>\n</html>\n";
    out
}

fn list<'a>(lines: impl IntoIterator<Item = &'a str>) -> String {
    let mut out = String::from("<ul>\n");
    for line in lines {
        let _ = writeln!(out, "<li>{}</li>", esc(line));
    }
    out + "</ul>\n"
}

fn section(part: &Part) -> String {
    let (class, kind) = match part.kind {
        Kind::Real => ("real", "Real money"),
        Kind::Paper => ("paper", "Paper money"),
    };
    let mut out = format!(
        "<section class=\"{class}\">\n<p class=\"kind\">{kind}</p>\n<h2>{}</h2>\n",
        esc(&part.title)
    );
    if let Some(empty) = &part.empty {
        let _ = writeln!(out, "<p>{}</p>\n</section>", esc(empty));
        return out;
    }
    let colour = match part.verdict {
        Verdict::Ahead => " ahead",
        Verdict::Behind => " behind",
        Verdict::TooEarly => "",
    };
    let _ = writeln!(
        out,
        "<p class=\"verdict{colour}\">{}</p>\n<p class=\"soft\">{}</p>",
        verdict(part.verdict),
        esc(&part.why)
    );
    if let Some(so_far) = &part.so_far {
        let _ = writeln!(out, "<p>{}</p>", esc(so_far));
    }
    let own = match part.kind {
        Kind::Real => "Your shares",
        Kind::Paper => "Strategy",
    };
    let index = part.index.as_deref().unwrap_or("Index");
    let _ = writeln!(
        out,
        "<div class=\"scroll\"><table>\n<tr><th></th><th scope=\"col\">{own}</th><th scope=\"col\">{}</th></tr>",
        esc(index)
    );
    for row in &part.rows {
        let _ = writeln!(
            out,
            "<tr><th scope=\"row\">{}</th><td>{}</td><td>{}</td></tr>",
            esc(&row.label),
            esc(&row.own),
            esc(&row.index)
        );
    }
    out += "</table></div>\n";
    if !part.unsure.is_empty() {
        out += "<h3>Missing or not certain</h3>\n";
        out += &list(part.unsure.iter().map(String::as_str));
    }
    out + "</section>\n"
}
