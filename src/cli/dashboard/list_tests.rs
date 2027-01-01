use super::*;
use crate::cli::dashboard::facts::tests::{config, rows, see};
use crate::cli::dashboard::list_page;
use crate::cli::dashboard::page::tests::{hidden_text, text};
use chrono::{Days, NaiveDate};
use rust_decimal_macros::dec;
use std::collections::BTreeMap;
use stockwise_engine::returns::{Charge, DatedTrade, DayPrice, ShareHistory, measure_daily};
use stockwise_types::Side;

/// 500 days on which TCS.NS went from 100 to 150 and back to 125, and the fund stood still.
pub(crate) fn report() -> Report {
    let first: NaiveDate = "2025-08-01".parse().unwrap();
    let history = |price: &dyn Fn(u64) -> Decimal| ShareHistory {
        prices: (0..500)
            .map(|n| {
                let close = price(n);
                let day = DayPrice {
                    low: close,
                    high: close,
                    close,
                };
                (first + Days::new(n), day)
            })
            .collect(),
        ..ShareHistory::default()
    };
    let share = history(&|n| match n {
        0..=249 => dec!(100) + Decimal::from(n) / dec!(4.98),
        _ => dec!(150) - Decimal::from(n - 249) / dec!(10),
    });
    let fund = history(&|_| dec!(10));
    let id: InstrumentId = "TCS.NS".parse().unwrap();
    let trades = [DatedTrade {
        instrument: id.clone(),
        day: first,
        side: Side::Buy,
        qty: dec!(20),
        value: dec!(2000),
        charge: Charge::Known(dec!(7)),
    }];
    let histories = BTreeMap::from([(id, share)]);
    let end = first + Days::new(499);
    let (returns, daily) =
        measure_daily(&trades, &histories, Some(&fund), Vec::new(), None, end).unwrap();
    Report {
        returns,
        daily: Some(daily),
        csv_estimated: 0,
        settings_list: None,
        price_notes: vec!["Made-up <note> with ₹12".into()],
        outage: false,
    }
}

fn view() -> View {
    let mut cfg = config();
    cfg.groups = vec![crate::cli::config::WatchGroup {
        name: "Chips <b>".into(),
        watch: vec!["NVDA".parse().unwrap(), "MSFT".parse().unwrap()],
    }];
    let mut view = see(&cfg, &rows());
    for (i, share) in view.shares.iter_mut().enumerate() {
        share.number = i + 1;
    }
    view
}

fn order(view: &View, asked: Listed, report: Option<&Report>) -> Vec<String> {
    let lines = lines(view, asked, report);
    lines.iter().map(|l| l.share.symbol.clone()).collect()
}

fn html(view: &View, asked: Listed, earned: Earned) -> String {
    list_page::holdings(view, asked, &earned)
}

fn known() -> Earned {
    Earned::Later(Later::Known(Arc::new(report())))
}

#[test]
fn an_address_of_the_list_is_read_into_known_words() {
    let usual = Listed::default();
    for (by, ..) in By::EACH {
        for down in [true, false] {
            let asked = Listed {
                by,
                down,
                group: 3,
                line: 50,
            };
            let address = asked.address();
            let query = address.strip_prefix("holdings?").unwrap();
            assert_eq!(Listed::parse(query), Some(asked), "{address}");
        }
    }
    assert_eq!(Listed::parse("line=10"), Some(Listed { line: 10, ..usual }));
    for wrong in [
        "",
        "sort",
        "sort=value",
        "sort=-",
        "line=+9",
        "line=٢٠",
        "group=-1",
        "x=1",
    ] {
        assert_eq!(Listed::parse(wrong), None, "{wrong}");
    }
}

#[test]
fn every_column_sorts_both_ways_and_what_is_not_known_stands_last() {
    let view = view();
    let report = report();
    let by = |by, down| {
        order(
            &view,
            Listed {
                by,
                down,
                ..Listed::default()
            },
            Some(&report),
        )
    };
    assert_eq!(
        by(By::Name, false),
        ["AAPL", "NVDA", "RELIANCE.NS", "TCS.NS"]
    );
    assert_eq!(by(By::Name, true)[0], "TCS.NS");
    assert_eq!(by(By::Part, true)[0], "AAPL");
    assert_eq!(by(By::Day, true)[0], "TCS.NS");
    assert_eq!(by(By::Day, false)[0], "NVDA");
    // Only TCS.NS has imported trades.
    for down in [true, false] {
        assert_eq!(by(By::Earned, down)[0], "TCS.NS");
        assert_eq!(by(By::Index, down)[0], "TCS.NS");
    }
}

#[test]
fn a_group_has_its_shares_and_currencies_are_not_added() {
    let view = view();
    let names: Vec<&str> = view.groups.iter().map(|g| g.0.as_str()).collect();
    assert_eq!(names, ["India", "United States", "Chips <b>"]);
    let of = |group| {
        order(
            &view,
            Listed {
                group,
                ..Listed::default()
            },
            None,
        )
    };
    assert_eq!(of(0).len(), 4);
    assert_eq!(of(1), ["RELIANCE.NS", "TCS.NS"]);
    assert_eq!(of(3), ["NVDA"]);
    // A group that is gone is every share.
    assert_eq!(of(9).len(), 4);
    let all = lines(&view, Listed::default(), None);
    let sums = worth(&all);
    assert_eq!(sums.len(), 2);
    assert!(sums.contains(&(Currency::INR, dec!(174160))));
    let page = html(&view, Listed::default(), Earned::NoTrades);
    assert!(text(&page).contains("₹1,74,160 and $") || text(&page).contains(" and ₹1,74,160"));
    assert!(page.contains("Chips &lt;b&gt;") && !page.contains("Chips <b>"));
}

/// Worked out by hand: 60, 20, 15 and 5 with a line of 40. 20 go to the others, 2 : 1.5 : 0.5.
#[test]
fn what_is_over_the_line_goes_to_the_others_in_proportion() {
    assert_eq!(
        kept_to(&[60.0, 20.0, 15.0, 5.0], 40.0),
        [40.0, 30.0, 22.5, 7.5]
    );
    // The second goes over the line by that, and then stands on it too.
    let twice = kept_to(&[60.0, 28.0, 8.0, 4.0], 30.0);
    assert_eq!(twice[..2], [30.0, 30.0]);
    assert!((twice.iter().sum::<f64>() - 100.0).abs() < 1e-6);
    assert!((twice[2] / twice[3] - 2.0).abs() < 1e-6);
    assert!(
        kept_to(&[60.0, 40.0], 40.0).is_empty(),
        "two shares cannot be under 40%"
    );
    assert_eq!(kept_to(&[50.0, 50.0], 50.0), [50.0, 50.0]);
    assert!(kept_to(&[], 25.0).is_empty());
}

#[test]
fn the_line_names_what_is_over_it_and_gives_no_advice() {
    let view = view();
    let found = weights(&view, 30);
    assert_eq!(found.shares[0].0, "AAPL");
    assert_eq!(found.over.round_dp(1), dec!(31.4));
    let page = |line| {
        html(
            &view,
            Listed {
                line,
                ..Listed::default()
            },
            Earned::NoTrades,
        )
    };
    let over = text(&page(30));
    assert!(over.contains("AAPL is over the 30% line."), "{over}");
    assert!(
        over.contains("would be in other shares") && over.contains("does not say that you should")
    );
    assert!(text(&page(10)).contains("With so few shares this line cannot be kept."));
    // The amount to move is the user's.
    assert!(hidden_text(&page(30)).contains("To keep to it, • would be"));
}

#[test]
fn the_answer_is_that_of_holdings_returns() {
    let report = report();
    let (own, index) = (
        report.returns.profit,
        report.returns.index.as_ref().unwrap().profit,
    );
    assert_eq!((own, index), (dec!(493), dec!(0)));
    let html = html(&view(), Listed::default(), known());
    let page = text(&html);
    assert!(
        page.contains(
            "So far your shares in India made ₹493 more than the same money in the index."
        ),
        "{page}"
    );
    assert!(page.contains("Verdict: too early to tell. "));
    assert!(page.contains("Made-up &lt;note&gt;"));
    // The fall is from 150 to 125, and not from what was put in.
    assert!(page.contains("Deepest: −16.7% on 13 Dec 2026."), "{page}");
    assert!(!page.contains("The index: "), "it never fell");
    // The numbers beside the value chart go away with their own mark.
    let axis = html.split("<tspan class=\"paid\">").collect::<Vec<_>>();
    let without = axis.iter().enumerate().map(|(i, part)| match i {
        0 => *part,
        _ => part.split_once("</tspan>").unwrap().1,
    });
    let hidden = hidden_text(&without.collect::<String>());
    assert!(
        !hidden.contains("₹493") && !hidden.contains("₹2,500"),
        "{hidden}"
    );
    for level in html
        .split("class=\"end\"")
        .skip(1)
        .filter(|l| l.contains('₹'))
    {
        assert!(level.contains("<tspan class=\"paid\">"), "{level}");
    }
}

#[test]
fn the_list_is_whole_in_every_state() {
    let empty = see(
        &crate::cli::config::WorkspaceConfig::default(),
        &rows()[5..],
    );
    let asking = || Earned::Later(Later::Asking);
    let failed = || Earned::Later(Later::Failed("no network".into()));
    for (view, earned) in [
        (view(), Earned::NoTrades),
        (view(), asking()),
        (view(), failed()),
        (view(), known()),
        (empty, asking()),
    ] {
        let html = html(&view, Listed::default(), earned);
        for tag in [
            "div", "section", "svg", "table", "tr", "td", "th", "p", "span", "a", "ul", "li",
            "details", "label", "tspan",
        ] {
            let open = html.matches(&format!("<{tag}>")).count()
                + html.matches(&format!("<{tag} ")).count();
            assert_eq!(open, html.matches(&format!("</{tag}>")).count(), "{tag}");
        }
        for bad in ["NaN", "inf\"", " style=", "//", "<form"] {
            assert!(!html.contains(bad), "{bad}: {html}");
        }
    }
}

/// With a hundred shares the page stays short where it can, and quick.
#[test]
fn a_hundred_shares_are_listed_and_the_smallest_bars_left_out() {
    let mut view = view();
    let one = view.shares[0].clone();
    for n in 5..=100 {
        let mut share = one.clone();
        share.number = n;
        share.symbol = format!("MADEUP{n}.NS");
        share.id = share.symbol.parse().unwrap();
        share.held.as_mut().unwrap().part = Some(Decimal::from(n) / dec!(1000));
        view.shares.push(share);
    }
    let began = std::time::Instant::now();
    let html = html(&view, Listed::default(), known());
    assert!(began.elapsed() < std::time::Duration::from_secs(1));
    assert_eq!(html.matches("<td><a href=\"share?n=").count(), 100);
    assert_eq!(html.matches("class=\"now\"").count(), 15);
    assert!(html.contains("and 85 smaller ones in the list above"));
}
