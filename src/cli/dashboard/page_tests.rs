use super::*;
use crate::cli::config::WorkspaceConfig;
use crate::cli::dashboard::facts::tests::{config, rows, see};

/// `html` as it reads when amounts are not hidden.
pub(crate) fn text(html: &str) -> String {
    let mut out = String::new();
    let mut parts = html.split("<span class=\"m\"><i>");
    out += parts.next().unwrap();
    for part in parts {
        let (amount, rest) = part.split_once("</i></span>").unwrap();
        out += amount;
        out += rest;
    }
    out
}

/// `html` as it reads when they are hidden.
pub(crate) fn hidden_text(html: &str) -> String {
    let mut parts = html.split("<span class=\"m\"><i>");
    let first = parts.next().unwrap().to_string();
    parts.fold(first, |out, part| {
        out + "•" + part.split_once("</i></span>").unwrap().1
    })
}

fn ordinary() -> View {
    see(&config(), &rows())
}

#[test]
fn the_answer_comes_first() {
    let html = text(&page(&ordinary()));
    let at = |text: &str| html.find(text).unwrap_or_else(|| panic!("{text} missing"));
    assert!(at("Down ₹5,096 today.") < at("What needs my attention?"));
    assert!(at("What needs my attention?") < at("What can I do next?"));
    assert_eq!(html.matches("<h1>").count(), 1);
    assert_eq!(html.matches("data-id=\"bar ").count(), 4);
}

#[test]
fn every_change_has_a_sign_and_an_arrow() {
    let html = text(&content(&ordinary()));
    assert!(html.contains("<i class=\"down\">▼</i> −₹5,683"), "{html}");
    assert!(html.contains("<i class=\"up\">▲</i> +₹386"), "{html}");
}

#[test]
fn every_holding_shows_its_part_of_the_total() {
    let mut view = ordinary();
    let html = content(&view);
    // As the warning says it: AAPL is 61% of the holdings.
    assert!(html.contains("<span class=\"part\">61.4%</span>"), "{html}");
    assert!(html.contains("The percents are parts of all your holdings."));
    assert_eq!(html.matches("class=\"part\"").count(), 4);
    let json = serde_json::to_value(&view).unwrap();
    let bars = json["changes"]["groups"][0]["bars"].as_array().unwrap();
    let apple = bars.iter().find(|b| b["symbol"] == "AAPL").unwrap();
    assert_eq!(apple["pct_of_total"], "61.37");
    view.changes.percents = "<b>".into();
    assert!(content(&view).contains("<p class=\"percents\">&lt;b&gt;</p>"));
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
    view.attention.truncate(3);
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

fn sample_paper() -> Paper {
    Paper {
        answer: "Yes. Nothing is close to a limit.".into(),
        facts: vec![stockwise_engine::insights::PaperFact {
            currency: stockwise_types::Currency::USD,
            lost_today: Some(Decimal::from(8336)),
            loss_limit: Decimal::from(10000),
            // 20.47: cut off it would read 20.4.
            largest: Some(("NVDA".into(), Decimal::new(2047, 2))),
            weight_limit: Decimal::from(25),
            stopped: false,
            worthless: false,
        }],
        since: "05:30".into(),
        cash: vec!["$43,224".into(), "₹1,00,000".into()],
        positions: vec![super::super::limits::Held {
            name: "NVDA, 20".into(),
            value: Some("$2,200".into()),
            gain: Some((Decimal::from(-200), "$200.00".into())),
        }],
        waiting: vec!["Buy 5 <b>".into()],
        notes: vec!["Attention: <b>".into()],
    }
}

/// Next to a price the arrow of a gain tells whether the cost was higher.
#[test]
fn a_hidden_gain_has_no_arrow_and_no_sign() {
    let mut view = ordinary();
    let of = |gain: i64| {
        let mut paper = sample_paper();
        paper.positions[0].gain = Some((gain.into(), "$200.00".into()));
        view.paper = Account::Open(Box::new(paper));
        content(&view)
    };
    let mut of = of;
    let (up, down) = (of(200), of(-200));
    assert_ne!(up, down);
    assert_eq!(hidden_text(&up), hidden_text(&down));
}

#[test]
fn paper_money_is_marked_and_kept_apart() {
    let mut view = ordinary();
    let before = view.changes.clone();
    view.paper = Account::Open(Box::new(sample_paper()));
    let html = text(&content(&view));
    assert!(html.contains("<em>Paper money</em>"));
    assert!(html.contains("$8,336 of $10,000") && html.contains("20.5% of 25%"));
    assert!(html.contains("class=\"near\" width=\"834\""), "{html}");
    assert!(html.contains("<i class=\"down\">▼</i> −$200.00"));
    assert!(html.contains("Buy 5 &lt;b&gt;") && html.contains("Attention: &lt;b&gt;"));
    assert!(html.contains("never added to your holdings"));
    let hidden = hidden_text(&content(&view));
    for own in ["NVDA, 20", "$2,200", "$43,224", "Buy 5"] {
        assert!(html.contains(own) && !hidden.contains(own), "{own}");
    }
    assert_eq!(view.changes, before);
}

#[test]
fn a_paper_account_that_waits_or_is_missing_never_says_yes() {
    let mut view = ordinary();
    let mut paper = sample_paper();
    paper.answer = "Checking. Your open position needs a current price first.".into();
    paper.facts[0].lost_today = None;
    paper.facts[0].largest = None;
    paper.positions[0].value = None;
    paper.positions[0].gain = None;
    view.paper = Account::Open(Box::new(paper));
    let html = text(&content(&view));
    assert!(html.contains("waiting, limit $10,000") && html.contains("waiting, limit 25%"));
    view.paper = Account::Unreadable("format 2".into());
    assert!(content(&view).contains("Not known: format 2."));
    view.paper = Account::None;
    assert!(content(&view).contains("You have no paper account yet."));
}

/// With several paper accounts the page is about one, and says so.
#[test]
fn the_paper_account_is_named_and_the_others_are_not_added() {
    let mut view = ordinary();
    let html = content(&view);
    assert!(html.contains("<em>Paper money</em>"), "{html}");
    let json = serde_json::to_value(&view).unwrap();
    assert!(json.get("account").is_none() && json.get("other_accounts").is_none());
    view.account = Some("trend".into());
    view.other_accounts = vec!["usual".into(), "value".into()];
    let html = content(&view);
    assert!(
        html.contains("<em>Paper money, account trend</em>"),
        "{html}"
    );
    assert!(
        html.contains("which are not in here: usual, value"),
        "{html}"
    );
    assert!(html.contains("dashboard --account usual"), "{html}");
}

#[test]
fn one_key_hides_every_amount_and_number_of_shares() {
    let html = content(&ordinary());
    assert!(text(&html).contains("₹5,683") && text(&html).contains("10 shares"));
    let hidden = hidden_text(&html);
    for sign in ["₹", "$", "10 shares"] {
        assert!(!hidden.contains(sign), "{sign}: {hidden}");
    }
    assert!(
        hidden.contains("61.4%"),
        "a part of the whole says no amount"
    );
}

#[test]
fn amounts_are_found_in_sentences() {
    for (text, hidden) in [
        ("Down ₹5,096 today.", "Down • today."),
        ("10 shares × −$6.13 = −$61.25, or", "• shares × −• = −•, or"),
        ("1 share at AUD 1,200.50. Next", "• share at •. Next"),
        ("0.5 units", "• units"),
        ("USDT 0.39 and FDUSD 12", "• and •"),
        (
            "sma(10) in 2026, 4.33%, Nifty 50",
            "sma(10) in 2026, 4.33%, Nifty 50",
        ),
        ("AB10 shares, ₹, NSE: closed", "AB10 shares, ₹, NSE: closed"),
        ("ü₹1", "ü•"),
        ("<b>₹1</b>", "&lt;b&gt;•&lt;/b&gt;"),
    ] {
        assert_eq!(hidden_text(&told(text)), hidden, "{text}");
        assert_eq!(super::tests::text(&told(text)), esc(text), "{text}");
    }
}

#[test]
fn the_first_page_leads_to_each_share_by_number() {
    let mut view = ordinary();
    for (i, share) in view.shares.iter_mut().enumerate() {
        share.number = i + 7;
    }
    let html = content(&view);
    assert!(
        html.contains("<a href=\"share?n=7\">RELIANCE.NS: price over time"),
        "{html}"
    );
    // The bar and the line about its weight.
    assert_eq!(
        html.matches("<a href=\"share?n=10\">AAPL: ").count(),
        2,
        "{html}"
    );
}

#[cfg(feature = "personal")]
#[test]
fn ipo_radar_shows_actionable_lockin_alerts_beyond_recent_ten() {
    use chrono::NaiveDate;
    use stockwise_personal::ipo::{LockInAlert, LockInSchedule, Market, PostListingEntry};
    use stockwise_types::Currency;

    let listing_date = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
    let entry = |id: &str, alert: LockInAlert| PostListingEntry {
        id: id.to_string(),
        name: id.to_string(),
        symbol: Some(id.to_string()),
        market: Market::NseMainboard,
        currency: Currency::INR,
        listing_date,
        issue_price: None,
        listing_open_price: None,
        current_price: None,
        listing_gain_pct: None,
        current_vs_issue_pct: None,
        lockin: Some(LockInSchedule {
            basis_date: listing_date,
            allotment_date: None,
            listing_date: Some(listing_date),
            allotment_date_estimated: true,
            day30_expiry: NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(),
            day90_expiry: NaiveDate::from_ymd_opt(2027, 3, 1).unwrap(),
            day30_days_remaining: 2,
            day90_days_remaining: 62,
            alert,
        }),
        in_guardrail_window: alert.is_actionable(),
    };
    let mut entries: Vec<_> = (0..11)
        .map(|i| entry(&format!("NEW{i}"), LockInAlert::Scheduled))
        .collect();
    entries.push(entry("OLDER-ALERT", LockInAlert::Upcoming30d { days: 2 }));
    entries.push(entry("OLDER-DONE", LockInAlert::Completed));

    let html = render_ipo_radar(&entries);
    assert!(html.contains("NEW0"));
    assert!(html.contains("NEW9"));
    assert!(!html.contains("NEW10"));
    assert!(html.contains("Actionable Anchor Lock-In Alerts (Earlier Listings)"));
    assert!(html.contains("OLDER-ALERT"));
    assert!(!html.contains("OLDER-DONE"));
}
