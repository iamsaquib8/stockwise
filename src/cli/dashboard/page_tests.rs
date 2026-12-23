use super::*;
use crate::cli::config::WorkspaceConfig;
use crate::cli::dashboard::facts::tests::{config, rows, see};

fn ordinary() -> View {
    see(&config(), &rows())
}

#[test]
fn the_answer_comes_first() {
    let html = page(&ordinary());
    let at = |text: &str| html.find(text).unwrap_or_else(|| panic!("{text} missing"));
    assert!(at("Down ₹5,096 today.") < at("What needs my attention?"));
    assert!(at("What needs my attention?") < at("What can I do next?"));
    assert_eq!(html.matches("<h1>").count(), 1);
    assert_eq!(html.matches("data-id=\"bar ").count(), 4);
}

#[test]
fn every_change_has_a_sign_and_an_arrow() {
    let html = content(&ordinary());
    assert!(html.contains("<i class=\"down\">▼</i> −₹5,683"), "{html}");
    assert!(html.contains("<i class=\"up\">▲</i> +₹386"), "{html}");
}

#[test]
fn bars_share_one_zero_line() {
    let html = content(&ordinary());
    let zeros: Vec<&str> = html
        .split("class=\"zero\" x=\"")
        .skip(1)
        .map(|rest| rest.split('"').next().unwrap())
        .collect();
    assert_eq!(zeros.len(), 4);
    assert!(zeros.iter().all(|z| *z == zeros[0]), "{zeros:?}");
    assert!(!html.contains("NaN") && !html.contains("inf\""));
}

#[test]
fn text_from_outside_is_escaped() {
    let mut view = ordinary();
    let evil = "<img src=x onerror=alert(1)>\"'&";
    view.changes.headline = evil.into();
    view.changes.detail = evil.into();
    view.changes.groups[0].title = evil.into();
    view.changes.groups[0].bars[0].symbol = evil.into();
    view.changes.groups[0].bars[0].why = evil.into();
    view.attention[0].fact = evil.into();
    view.attention[0].compare = evil.into();
    view.attention[0].age = evil.into();
    view.attention[0].detail = evil.into();
    view.next[0].title = evil.into();
    view.next[0].copy = evil.into();
    let html = page(&view);
    assert!(!html.contains("<img"), "{html}");
    assert!(html.contains("&lt;img src=x onerror=alert(1)&gt;&quot;&#39;&amp;"));
}

#[test]
fn the_page_names_no_outside_address_and_needs_no_inline_code() {
    let html = page(&ordinary()).replace(LIMITS, "");
    for text in ["http:", "https:", "//", " style=", " onclick", "<style"] {
        assert!(!html.contains(text), "{text}");
    }
    assert_eq!(html.matches("<script").count(), 1);
    let assets = concat!(include_str!("app.css"), include_str!("app.js"));
    assert!(!assets.contains("http") && !assets.contains("@import"));
}

#[test]
fn the_page_says_what_it_is_not() {
    let html = page(&ordinary());
    for text in [
        "cannot place orders",
        "as typed in stockwise.toml",
        "not financial advice",
        "Reload the page for new prices",
    ] {
        assert!(html.contains(text), "{text}");
    }
}

#[test]
fn a_calm_day_says_that_nothing_is_needed() {
    let mut view = ordinary();
    view.attention.clear();
    assert!(content(&view).contains("Nothing needs you right now. Checked at "));
}

#[test]
fn three_lines_show_and_the_rest_are_one_step_away() {
    let mut view = ordinary();
    let again = view.attention.clone();
    view.attention.extend(again);
    let html = content(&view);
    let more = html.find("and 3 more").unwrap();
    assert_eq!(html[..more].matches("class=\"kind").count(), 3);
    assert_eq!(html.matches("class=\"kind").count(), 6);
}

#[test]
fn the_first_run_has_no_empty_sections() {
    let html = content(&see(&WorkspaceConfig::default(), &rows()[5..]));
    assert!(html.contains("Three ways to start"));
    assert!(!html.contains("What needs my attention?"));
    assert!(!html.contains("<ul></ul>") && !html.contains("<h2></h2>"));
}

#[test]
fn tags_are_balanced_in_every_state() {
    for view in [
        ordinary(),
        see(&config(), &[]),
        see(&WorkspaceConfig::default(), &[]),
    ] {
        let html = page(&view);
        for tag in [
            "div", "section", "ul", "li", "details", "summary", "svg", "p", "h2", "span",
        ] {
            let open = html.matches(&format!("<{tag}>")).count()
                + html.matches(&format!("<{tag} ")).count();
            assert_eq!(open, html.matches(&format!("</{tag}>")).count(), "{tag}");
        }
    }
}

fn with_curves(curves: Vec<Curve>) -> String {
    chart(&curves)
}

#[test]
fn the_chart_fits_its_frame_whatever_the_numbers() {
    let day = 86_400;
    let line = |values: &[f64]| Curve {
        name: "A <b>".into(),
        points: (0_i64..)
            .map(|i| i * 200 * day)
            .zip(values.iter().copied())
            .collect(),
    };
    for values in [
        vec![0.0, 26.0, -14.0],
        vec![0.0, 0.01, 0.02],
        vec![0.0, 94_000.0, 3.0],
        vec![0.0, -99.0, -99.9],
        vec![0.0, 0.0, 0.0],
    ] {
        let html = with_curves(vec![line(&values), line(&[0.0, 5.0, 9.0])]);
        assert!(
            html.contains("A &lt;b&gt;") && !html.contains("NaN"),
            "{values:?}"
        );
        let lines = html.matches("class=\"grid\"").count();
        assert!((2..=8).contains(&lines), "{values:?}: {lines} lines");
        for points in html.split(" points=\"").skip(1) {
            for pair in points.split('"').next().unwrap().split(' ') {
                let (x, y) = pair.split_once(',').unwrap();
                let (x, y): (f64, f64) = (x.parse().unwrap(), y.parse().unwrap());
                assert!(
                    (63.9..=590.1).contains(&x) && (11.9..=232.1).contains(&y),
                    "{pair}"
                );
            }
        }
    }
    assert_eq!(with_curves(vec![]), "");
    assert_eq!(with_curves(vec![line(&[1.0])]), "");
    assert_eq!(with_curves(vec![line(&[0.0, f64::NAN])]), "");
}

#[test]
fn a_return_of_nothing_has_no_sign() {
    assert_eq!(percent(-0.3), "0%");
    assert_eq!(percent(-14.0), "−14%");
    assert_eq!(percent(97.1), "+97%");
}

#[test]
fn broken_settings_are_named_before_there_is_a_holding() {
    let mut view = see(&WorkspaceConfig::default(), &rows()[5..]);
    assert!(!content(&view).contains("What needs my attention?"));
    view.attention = ordinary().attention;
    view.attention[0].fact = "stockwise.toml cannot be read.".into();
    let html = content(&view);
    assert!(
        html.contains("stockwise.toml cannot be read.") && html.contains("Three ways to start")
    );
}
