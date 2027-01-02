use super::*;
use crate::cli::dashboard::facts::View;
use crate::cli::dashboard::facts::tests::{NOW, config, rows, see};
use crate::cli::dashboard::page::tests::{hidden_text, text};
use crate::cli::dashboard::share_page;
use rust_decimal_macros::dec;
use stockwise_types::{Dividend, Price, SplitRatio};

const DAY_NS: i64 = 86_400_000_000_000;

/// 800 days of made-up closes up to the day before `now`, 1,000 to 1,799.
pub(crate) fn past(id: &InstrumentId, now: i64) -> History {
    let today = now * 1_000_000_000 / DAY_NS * DAY_NS;
    // Indian shares open at 03:45 UTC.
    let open = |ago: i64| today - ago * DAY_NS + 13_500_000_000_000;
    let bars = (1..=800).rev().map(|ago| {
        let close = Price::try_new(Decimal::from(1_800 - ago)).unwrap();
        Bar {
            instrument: id.clone(),
            open_ts_ns: open(ago),
            close_ts_ns: open(ago) + 22_500_000_000_000,
            open: close,
            high: close,
            low: close,
            close,
            volume: dec!(1000),
        }
    });
    History {
        bars: bars.collect(),
        ..History::default()
    }
}

fn known(history: History) -> Past {
    Past::Known(std::sync::Arc::new(history))
}

fn day(text: &str) -> NaiveDate {
    text.parse().unwrap()
}

fn trade(on: &str, side: Side, qty: Decimal, price: Decimal) -> ChartTrade {
    ChartTrade {
        instrument: "TCS.NS".parse().unwrap(),
        day: day(on).to_epoch_days().into(),
        at_ns: 0,
        side,
        qty,
        price,
        who: "you".into(),
    }
}

fn entry(on: &str, since: &str, answer: Answer, rule: &str) -> LogEntry {
    LogEntry {
        made_at_ns: 1,
        day: day(on),
        since: Some(day(since)),
        instrument: "TCS.NS".parse().unwrap(),
        currency: Currency::INR,
        answer,
        close: dec!(1700),
        official_close: true,
        source: "yahoo".into(),
        strategy: rule.into(),
        settings: format!("{rule} fast=10 slow=30"),
        settings_hash: rule.into(),
        version: "0.9.0".into(),
    }
}

/// TCS.NS is the second holding.
fn view() -> View {
    let mut view = see(&config(), &rows());
    for (i, share) in view.shares.iter_mut().enumerate() {
        share.number = i + 1;
    }
    view
}

const TCS: Asked = Asked {
    number: 2,
    period: Period::Year,
    rule: None,
};

fn sources() -> Sources {
    Sources {
        saved: Ok(Vec::new()),
        past: known(past(&"TCS.NS".parse().unwrap(), NOW)),
        past_error: None,
        trades: Ok(Vec::new()),
        signals: Ok(Vec::new()),
        notes: Ok(Vec::new()),
    }
}

fn tell(asked: Asked, from: Sources) -> Story {
    story(asked, &view().shares, from, day("2026-12-22")).unwrap()
}

#[test]
fn an_address_is_read_into_numbers_and_known_words() {
    let read = |text: &str| Asked::parse(text);
    let plain = Asked {
        number: 3,
        ..Asked::default()
    };
    assert_eq!(read("n=3"), Some(plain));
    let all = Asked {
        period: Period::FiveYears,
        rule: Some(2),
        ..plain
    };
    assert_eq!(read("rule=2&n=3&period=5y"), Some(all));
    for period in Period::EACH {
        let asked = Asked { period, ..plain };
        let address = asked.address();
        assert_eq!(read(address.strip_prefix("share?").unwrap()), Some(asked));
    }
    for wrong in [
        "",
        "n",
        "n=",
        "n=+3",
        "n=3&n=3",
        "period=1y",
        "n=3&period=1Y",
        "n=3&x=1",
        "n=1234567",
        "n=٣",
    ] {
        assert_eq!(read(wrong), None, "{wrong}");
    }
}

#[test]
fn a_trade_before_a_split_stands_at_the_price_of_the_new_shares() {
    let id: InstrumentId = "TCS.NS".parse().unwrap();
    let mut known = past(&id, NOW);
    known.splits = vec![Split {
        instrument: id.clone(),
        ex_ns: i64::from(day("2026-06-01").to_epoch_days()) * DAY_NS + 13_500_000_000_000,
        ratio: SplitRatio::try_new(dec!(2), dec!(1)),
    }];
    known.dividends = vec![Dividend {
        instrument: id,
        ex_ns: i64::from(day("2026-07-01").to_epoch_days()) * DAY_NS + 13_500_000_000_000,
        amount: dec!(5.5),
    }];
    let from = Sources {
        past: self::known(known),
        trades: Ok(vec![
            trade("2026-03-02", Side::Buy, dec!(4), dec!(3000)),
            trade("2026-08-03", Side::Sell, dec!(1), dec!(1650)),
        ]),
        ..sources()
    };
    let story = tell(TCS, from);
    let marks = &story.chart.as_ref().unwrap().marks;
    let of = |what| marks.iter().find(|m| m.what == what).unwrap();
    assert_eq!(of(What::Buy).price, Some(dec!(1500)));
    assert_eq!(of(What::Buy).text, "You bought 8 shares at ₹1,500.00");
    assert_eq!(of(What::Sell).text, "You sold 1 share at ₹1,650.00");
    assert_eq!(of(What::Dividend).day, day("2026-07-01"));
    assert_eq!(of(What::Dividend).text, "Dividend of ₹5.50 a share");
    assert!(of(What::Split).text.contains("2 for 1"));
    // The list has them as they were made, the newest first.
    assert_eq!(story.trades[0].qty, dec!(1));
    assert_eq!(
        (story.trades[1].qty, story.trades[1].price),
        (dec!(4), dec!(3000))
    );
}

/// Without the splits a trade could stand at a price that never was.
#[test]
fn trades_are_not_drawn_while_splits_are_not_known() {
    let bars = past(&"TCS.NS".parse().unwrap(), NOW).bars;
    let trades = || Ok(vec![trade("2026-08-03", Side::Buy, dec!(1), dec!(1650))]);
    let from = |past| Sources {
        saved: Ok(bars.clone()),
        past,
        trades: trades(),
        ..sources()
    };
    for past in [Past::Asking, Past::Failed("offline".into())] {
        let story = tell(TCS, from(past));
        let chart = story.chart.as_ref().unwrap();
        assert!(chart.marks.is_empty(), "{:?}", chart.marks);
        assert_eq!(story.trades.len(), 1);
    }
    let story = tell(TCS, from(Past::Failed("offline".into())));
    assert!(story.missing.iter().any(|m| m.contains("offline")));
    assert!(story.missing.iter().any(|m| m.contains("split")));
}

#[test]
fn a_signal_that_waits_for_days_is_one_mark_of_the_chosen_rule() {
    // As in the log: the newest first.
    let log = vec![
        entry("2026-12-21", "2026-12-21", Answer::Exit, "other"),
        entry("2026-12-18", "2026-12-10", Answer::Hold, "mine"),
        entry("2026-12-11", "2026-12-10", Answer::Enter, "mine"),
        entry("2026-12-10", "2026-12-10", Answer::Enter, "mine"),
    ];
    let from = || Sources {
        signals: Ok(log.clone()),
        ..sources()
    };
    let said = |story: &Story| -> Vec<(NaiveDate, String)> {
        let marks = &story.chart.as_ref().unwrap().marks;
        marks.iter().map(|m| (m.day, m.text.clone())).collect()
    };
    let first = tell(TCS, from());
    assert_eq!(first.asked.rule, Some(0));
    assert_eq!(
        said(&first),
        [(day("2026-12-21"), "other fast=10 slow=30 said EXIT".into())]
    );
    let second = tell(
        Asked {
            rule: Some(1),
            ..TCS
        },
        from(),
    );
    assert_eq!(
        said(&second),
        [(day("2026-12-10"), "mine fast=10 slow=30 said ENTER".into())]
    );
    assert_eq!(second.rules[1].answer, Answer::Hold);
    // A rule that is not there is the first one.
    assert_eq!(
        tell(
            Asked {
                rule: Some(9),
                ..TCS
            },
            from()
        )
        .asked
        .rule,
        Some(0)
    );
    let html = share_page::share(&view(), &second);
    assert!(html.contains("not advice") && html.contains("HOLD is not a signal to buy now"));
}

#[test]
fn a_signal_to_buy_says_how_far_the_price_had_run_that_day() {
    let log = vec![
        entry("2026-12-18", "2026-12-18", Answer::Enter, "mine"),
        entry("2026-12-18", "2026-12-18", Answer::Hold, "other"),
        // There is no bar of this day yet.
        entry("2027-01-05", "2027-01-05", Answer::Enter, "third"),
    ];
    let from = Sources {
        signals: Ok(log),
        ..sources()
    };
    let story = tell(TCS, from);
    let run: Vec<Option<f64>> = story.rules.iter().map(|said| said.extension).collect();
    // Each day is 1 higher than the one before, with a range of 1: 24.5 above the average of 50 days.
    assert!(
        run[0].is_some_and(|atrs| (atrs - 24.5).abs() < 1e-6),
        "{run:?}"
    );
    assert_eq!(run[1..], [None, None]);
    let html = share_page::share(&view(), &story);
    assert!(html.contains("<small>extension: 24.5 ATR above 50-day</small>"));
}

#[test]
fn a_period_shows_its_days_and_a_long_one_its_weeks() {
    let of = |period| tell(Asked { period, ..TCS }, sources()).chart.unwrap();
    let month = of(Period::Month);
    assert_eq!(month.step, Step::Day);
    assert_eq!(month.points[0].day, day("2026-11-22"));
    // 800 made-up days, each 1 higher, and the newest price at the end.
    let all = of(Period::All);
    assert_eq!(all.step, Step::Week);
    assert_eq!(all.points[0].close, dec!(1000));
    assert!(all.points.len() < 130, "{}", all.points.len());
    assert_eq!(all.points.last().unwrap().close, dec!(2533));
    assert!(all.open_day);
    assert_eq!(all.change_pct, Some(dec!(153.3)));
    // 200 closes are needed for the average: of 1,000 to 1,199 it is 1,099.5.
    let year = of(Period::Year);
    // The newest price is no close, so it has no average.
    let (newest, closes) = year.points.split_last().unwrap();
    assert!(newest.average.is_none() && closes.iter().all(|p| p.average.is_some()));
    assert!(all.points[0].average.is_none());
    let eve = year.points[year.points.len() - 2];
    assert_eq!((eve.close, eve.average), (dec!(1799), Some(1_699.5)));
}

#[test]
fn the_page_hides_what_is_the_users_and_keeps_the_prices() {
    let from = Sources {
        trades: Ok(vec![trade(
            "2026-08-03",
            Side::Buy,
            dec!(37),
            dec!(1651.25),
        )]),
        notes: Ok(vec![Note {
            id: "TCS.NS".parse().unwrap(),
            day: day("2026-08-04"),
            text: "spent ₹61,096 <b>".into(),
        }]),
        ..sources()
    };
    let html = share_page::share(&view(), &tell(TCS, from));
    let own = [">37<", "1,651.25", "3,900.00", "50,660", "61,096"];
    for amount in own {
        assert!(text(&html).contains(amount), "{amount}: {html}");
        assert!(!hidden_text(&html).contains(amount), "{amount}");
    }
    assert!(hidden_text(&html).contains("The price is ₹2,533.00"));
    assert!(text(&html).contains("&lt;b&gt;") && !html.contains("<b>"));
    for bad in ["NaN", "inf", " style=", "//"] {
        assert!(!html.contains(bad), "{bad}");
    }
}

#[test]
fn the_chart_has_the_same_numbers_as_a_table() {
    let story = tell(TCS, sources());
    let points = story.chart.as_ref().unwrap().points.len();
    let html = share_page::share(&view(), &story);
    assert_eq!(html.matches("<tr data-x=").count(), points);
    assert!(
        html.contains("<td>21 Dec 2026</td><td>₹1,799.00</td><td>₹1,699.50</td>"),
        "{html}"
    );
    for tag in [
        "div", "section", "svg", "table", "tr", "td", "p", "span", "a", "dl", "details",
    ] {
        let open =
            html.matches(&format!("<{tag}>")).count() + html.matches(&format!("<{tag} ")).count();
        assert_eq!(open, html.matches(&format!("</{tag}>")).count(), "{tag}");
    }
}

#[test]
fn looking_makes_no_vault_and_no_signal_log() {
    let dir = std::env::temp_dir().join(format!("stockwise-dash-look-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let id = "TCS.NS".parse().unwrap();
    assert_eq!(saved_bars(&dir.join("vault"), &id), Ok(Vec::new()));
    assert_eq!(saved_signals(&dir.join("signals.db")).unwrap(), []);
    assert_eq!(saved_notes(&dir.join("paper.db")).unwrap(), []);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
}

#[test]
fn odd_prices_draw_nothing_wrong() {
    let id: InstrumentId = "TCS.NS".parse().unwrap();
    let mut flat = past(&id, NOW);
    for bar in &mut flat.bars {
        bar.close = Price::try_new(dec!(0.0004)).unwrap();
    }
    let mut shares = view().shares;
    shares[1].last = None;
    let from = Sources {
        past: known(flat),
        ..sources()
    };
    let story = story(TCS, &shares, from, day("2026-12-22")).unwrap();
    let html = share_page::share(&view(), &story);
    assert!(
        html.contains("has no price yet") || html.contains("TCS.NS"),
        "{html}"
    );
    assert!(!html.contains("NaN") && !html.contains("inf"));
    assert!(html.contains("is outside this chart"), "{html}");
}

#[test]
fn a_note_on_a_paper_order_is_read_without_changing_the_account() {
    use crate::cli::dashboard::limits::tests::bought;
    let path = bought("notes");
    let order = "NVDA-20-100";
    let paper = PaperBackplane::open(&path).unwrap();
    paper.set_note(order, "small on purpose").unwrap();
    drop(paper);
    let before = std::fs::read(&path).unwrap();
    let notes = saved_notes(&path).unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].text, "small on purpose");
    assert_eq!(notes[0].id, "NVDA".parse().unwrap());
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

/// Such as a share whose prices were saved before it left the market.
#[test]
fn a_source_without_prices_leaves_the_saved_ones() {
    let bars = past(&"TCS.NS".parse().unwrap(), NOW).bars;
    let from = Sources {
        saved: Ok(bars),
        past: known(History::default()),
        ..sources()
    };
    let story = tell(TCS, from);
    assert!(story.chart.is_some());
    assert!(
        story.chart.as_ref().unwrap().marks.is_empty(),
        "empty known past must not draw trades against unverified saved bars"
    );
}

/// A fund such as LIQUIDBEES closes at the same price every day, which can lie on a line of the grid.
#[test]
fn a_price_that_never_changes_is_a_line_in_the_middle() {
    for price in [dec!(100), dec!(1000), dec!(37.5), dec!(0.0004)] {
        let mut flat = past(&"TCS.NS".parse().unwrap(), NOW);
        for bar in &mut flat.bars {
            bar.close = Price::try_new(price).unwrap();
        }
        let mut shares = view().shares;
        shares[1].last = None;
        let from = Sources {
            past: known(flat),
            ..sources()
        };
        let story = story(TCS, &shares, from, day("2026-12-22")).unwrap();
        let html = share_page::share(&view(), &story);
        assert!(!html.contains("NaN") && !html.contains("inf"), "{price}");
        assert!(html.matches("class=\"grid\"").count() >= 3, "{price}");
        let line = html.split("class=\"line s0\" points=\"").nth(1).unwrap();
        let (_, y) = line.split_once(',').unwrap();
        let y: f64 = y.split_once(' ').unwrap().0.parse().unwrap();
        assert!((100.0..220.0).contains(&y), "{price} stands at {y}");
    }
}

/// The parts of `html` that are drawn while amounts are hidden.
fn drawn_when_hidden(html: &str) -> String {
    let mut out = String::new();
    for (i, part) in html.split("<g class=\"paid\">").enumerate() {
        let rest = if i == 0 {
            part
        } else {
            part.split_once("</g>").unwrap().1
        };
        out += rest;
    }
    let mut parts = out.split("<p class=\"small paid\">");
    let first = parts.next().unwrap().to_string();
    parts.fold(first, |out, part| out + part.split_once("</p>").unwrap().1)
}

/// A line beside an axis of prices says its price without any number.
#[test]
fn hidden_amounts_cannot_be_read_from_the_chart() {
    let chart = |cost, paid| {
        let mut shares = view().shares;
        shares[1].held.as_mut().unwrap().cost = Some(cost);
        let from = Sources {
            trades: Ok(vec![trade("2026-08-03", Side::Buy, dec!(3), paid)]),
            ..sources()
        };
        let story = story(TCS, &shares, from, day("2026-12-22")).unwrap();
        share_page::share(&view(), &story)
    };
    let one = chart(dec!(1600), dec!(1650));
    assert!(one.contains("Your average cost") && one.contains("class=\"mark buy\""));
    let hidden = hidden_text(&drawn_when_hidden(&one));
    assert!(!hidden.contains("class=\"cost\"") && !hidden.contains("Your average cost</text>"));
    assert!(hidden.contains("class=\"mark buy\""), "the day stays");
    // Nothing that stays depends on what was paid, not even the ends of the axis.
    for (cost, paid) in [
        (dec!(1710), dec!(1750)),
        (dec!(900), dec!(1200)),
        (dec!(9), dec!(9)),
    ] {
        let other = hidden_text(&drawn_when_hidden(&chart(cost, paid)));
        assert_eq!(hidden, other, "{cost} {paid}");
    }
}

#[test]
fn trade_price_is_hidden_when_currency_is_none() {
    let mut shares = view().shares;
    shares[1].currency = None;
    let from = Sources {
        trades: Ok(vec![trade("2026-08-03", Side::Buy, dec!(8), dec!(1517.25))]),
        ..sources()
    };
    let story = story(TCS, &shares, from, day("2026-12-22")).unwrap();
    let html = share_page::share(&view(), &story);
    assert!(
        text(&html).contains("You bought 8 shares at 1517.25"),
        "{html}"
    );
    let hidden = hidden_text(&html);
    assert!(
        hidden.contains("You bought • shares at •"),
        "expected bare trade price to be hidden: {hidden}"
    );
    assert!(!hidden.contains("1517.25"), "{hidden}");
}

#[test]
fn empty_known_past_does_not_draw_trades_against_saved_bars() {
    let id: InstrumentId = "TCS.NS".parse().unwrap();
    let bars = past(&id, NOW).bars;
    let from = Sources {
        saved: Ok(bars),
        past: known(History::default()),
        trades: Ok(vec![trade("2026-08-03", Side::Buy, dec!(2), dec!(1650))]),
        ..sources()
    };
    let story = tell(TCS, from);
    let chart = story.chart.as_ref().unwrap();
    assert!(chart.marks.is_empty(), "{:?}", chart.marks);
    assert_eq!(story.trades.len(), 1);
    assert!(
        story.missing.iter().any(|m| m.contains("split")),
        "{:?}",
        story.missing
    );
}

#[test]
fn a_hidden_gain_on_a_share_has_no_arrow() {
    let page = |gain| {
        let mut view = view();
        view.shares[1].held.as_mut().unwrap().gain = Some(gain);
        let story = story(TCS, &view.shares, sources(), day("2026-12-22")).unwrap();
        share_page::share(&view, &story)
    };
    let (up, down) = (page(dec!(500)), page(dec!(-500)));
    assert!(text(&up).contains("+₹500") && text(&down).contains("−₹500"));
    assert_eq!(hidden_text(&up), hidden_text(&down));
}
