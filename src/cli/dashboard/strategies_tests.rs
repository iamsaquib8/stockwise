use super::*;
use crate::cli::dashboard::facts::tests::{config, rows, see};
use crate::cli::dashboard::list::Later;
use crate::cli::dashboard::list::tests::when_hidden;
use crate::cli::dashboard::page::tests::text;
use crate::cli::dashboard::practice::{Practice, practise};
use crate::cli::dashboard::strategies_page::{self, Seen};
use crate::cli::run_compare::tests::contents;
use async_trait::async_trait;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::path::PathBuf;
use std::sync::Arc;
use stockwise_engine::PaperBackplane;
use stockwise_types::{Bar, Currency, Dividend, Price, Tick};
use stockwise_vault::{SegmentKind, Vault};
use stockwise_venues::{History, VenueError};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
/// Monday 5 January 2026, 13:30 in UTC: both markets have an open near it.
const FIRST: i64 = 20_458 * DAY_NS + 13 * 3_600 * 1_000_000_000;
const DAYS: i64 = 160;

pub(crate) const CROSS: &str =
    "name = \"cross\"\nkind = \"sma_cross\"\norder_qty = \"30\"\nfast = 3\nslow = 8\n";
const PICK: &str = "name = \"pick\"\nkind = \"rebalance\"\nevery = \"month\"\ntop = 1\nrank_by = \"return(5)\"\n\
                    hold_if = [\"close > 1\"]\nscreen = true\n";

/// Weekdays on which the price goes up and down, each symbol in its own time.
pub(crate) fn bars(symbol: &str, count: i64) -> Vec<Bar> {
    let phase = symbol.bytes().map(f64::from).sum::<f64>();
    (0..count)
        .filter(|n| n % 7 < 5)
        .map(|n| {
            let close = 100.0 + n as f64 * 0.1 + 12.0 * ((n as f64 + phase) / 9.0).sin();
            let close = Decimal::try_from(close).unwrap().round_dp(2);
            let price = Price::try_new(close).unwrap();
            let open_ts_ns = FIRST + n * DAY_NS;
            Bar {
                instrument: symbol.parse().unwrap(),
                open_ts_ns,
                close_ts_ns: open_ts_ns + 6 * 3_600 * 1_000_000_000,
                open: price,
                high: price,
                low: price,
                close: price,
                volume: dec!(1000000),
            }
        })
        .collect()
}

/// The one share that pays a dividend, and when it does.
const PAYS: &str = "ITC.NS";

fn dividend() -> Dividend {
    Dividend {
        instrument: PAYS.parse().unwrap(),
        ex_ns: FIRST + 84 * DAY_NS,
        amount: dec!(2.5),
    }
}

/// Has every symbol except those with `GONE` in it.
pub(crate) struct Shop;

#[async_trait]
impl MarketFeed for Shop {
    fn id(&self) -> &str {
        "shop"
    }
    fn has_dividends(&self, id: &InstrumentId) -> bool {
        id.symbol() == PAYS
    }
    async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
        Err(VenueError::NotFound(id.to_string()))
    }
    async fn fetch_bars(
        &self,
        _: &InstrumentId,
        _: &str,
        _: usize,
    ) -> Result<Vec<Bar>, VenueError> {
        Ok(Vec::new())
    }
    async fn fetch_history(
        &self,
        id: &InstrumentId,
        _: &str,
        from: i64,
        to: i64,
    ) -> Result<History, VenueError> {
        if id.symbol().contains("GONE") {
            return Err(VenueError::NotFound(id.to_string()));
        }
        let mut bars = bars(id.symbol(), DAYS);
        bars.retain(|b| (from..=to).contains(&b.open_ts_ns));
        let mut dividends = vec![dividend()];
        dividends.retain(|d| d.instrument == *id && (from..=to).contains(&d.ex_ns));
        Ok(History {
            bars,
            dividends,
            ..History::default()
        })
    }
}

pub(crate) const END: i64 = FIRST + DAYS * DAY_NS;

/// A paper account with what `all` did there, and a vault that lacks the newest prices.
pub(crate) fn account(tag: &str, all: &[(&str, &[&str], i64)], days: i64) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sw-strategies-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let symbols: BTreeSet<&str> = all.iter().flat_map(|one| one.1.iter().copied()).collect();
    let prices: Vec<Bar> = symbols.iter().flat_map(|s| bars(s, days)).collect();
    let practices: Vec<Practice<'_>> = all
        .iter()
        .map(|(text, symbols, from)| Practice {
            text,
            symbols,
            from_ns: FIRST + from * DAY_NS - 3_600 * 1_000_000_000,
            off: &[],
        })
        .collect();
    practise(&dir.join("paper.db"), &practices, &prices);
    let vault = Vault::open(&dir.join("vault")).unwrap();
    for symbol in symbols {
        let own = bars(symbol, (days - 6).max(1));
        let (id, kind) = (symbol.parse().unwrap(), SegmentKind::Bars1d);
        vault.write_bars(&id, kind, &own).unwrap();
        let last = own.last().unwrap().open_ts_ns;
        vault.add_coverage(&id, kind, FIRST, last).unwrap();
    }
    dir
}

fn numbered(dir: &Path) -> Result<Desk, String> {
    let mut desk = desk(&dir.join("paper.db"), END).map_err(|why| format!("{why:#}"))?;
    for (n, one) in desk.strategies.iter_mut().enumerate() {
        one.number = n + 1;
    }
    Ok(desk)
}

async fn studied(dir: &Path) -> Studied {
    let (paper, vault) = (dir.join("paper.db"), dir.join("vault"));
    study(&Shop, &config(), &paper, &vault, END).await.unwrap()
}

/// The list and then the page of each strategy.
fn pages(desk: &Result<Desk, String>, studied: Later<Studied>) -> Vec<String> {
    pages_on(desk, &studied, None, day(END))
}

fn pages_on(
    desk: &Result<Desk, String>,
    studied: &Later<Studied>,
    older: Option<&str>,
    today: NaiveDate,
) -> Vec<String> {
    let view = see(&config(), &rows());
    let seen = Seen {
        view: &view,
        desk,
        studied,
        older,
        today,
    };
    let mut out = vec![strategies_page::list(&seen)];
    let all = desk.as_ref().map_or(&[][..], |desk| &desk.strategies);
    out.extend(all.iter().map(|one| strategies_page::one(&seen, one)));
    out
}

fn known(studied: Studied) -> Later<Studied> {
    Later::Known(Arc::new(studied))
}

const THREE: [(&str, &[&str], i64); 3] = [
    (CROSS, &["TCS.NS"], 20),
    (
        "name = \"cross us\"\nkind = \"sma_cross\"\norder_qty = \"30\"\nfast = 3\nslow = 8\n",
        &["AAPL"],
        40,
    ),
    (PICK, &["INFY.NS", "RELIANCE.NS"], 60),
];

#[test]
fn only_a_number_is_an_address() {
    assert_eq!(parse("n=12"), Some(12));
    for wrong in [
        "", "n", "n=", "n=-1", "n=+1", "n=1&n=2", "n=1&", "n=cross", "n=12345", "n=%31", "N=1",
        "n=٢",
    ] {
        assert_eq!(parse(wrong), None, "{wrong}");
    }
}

/// Next to an index the page has the numbers of `report`, and next to the backtest those of `compare`.
#[tokio::test]
async fn the_page_has_the_numbers_of_the_commands() {
    let dir = account("same", &THREE, DAYS);
    let desk = numbered(&dir);
    let before = contents(&dir);
    let studied = studied(&dir).await;
    assert_eq!(contents(&dir), before, "looking changes no file");
    let names: Vec<&str> = studied.drifts.keys().map(String::as_str).collect();
    assert_eq!(names, ["cross", "cross us", "pick"]);
    let pages: Vec<String> = {
        let later = Later::Known(Arc::new(studied));
        let pages = pages_on(&desk, &later, None, day(END));
        let Later::Known(studied) = &later else {
            unreachable!()
        };
        for (name, page) in names_of(&desk).iter().zip(&pages[1..]) {
            let shown = text(page);
            let part = studied.of(name).next().unwrap();
            let measured = part.measured.as_ref().unwrap();
            // As `report --json --daily` prints the last day.
            let last = crate::cli::returns::show::day_json(measured.days.last().unwrap());
            for key in ["growth_pct", "index_growth_pct"] {
                let pct = last[key].as_str().unwrap().trim_start_matches('-');
                assert!(shown.contains(&format!("{pct}%")), "{name} {key} {pct}");
            }
            let r = &measured.returns;
            let money = r.set_aside.unwrap();
            let exact = (r.profit / money * dec!(100)).round_dp(2).abs();
            assert_eq!(
                last["growth_pct"].as_str().unwrap().trim_start_matches('-'),
                format!("{exact:.2}"),
                "the last day is the profit of the whole time"
            );
            let (comparison, _) = studied.drifts[*name].as_ref().unwrap();
            let json = serde_json::to_value(comparison).unwrap();
            let market = &json["markets"][0];
            for side in ["run", "backtest"] {
                let pct = market[side]["return_pct"].as_f64().unwrap();
                assert!(
                    shown.contains(&format!("{:.2}%", pct.abs())),
                    "{name} {side}"
                );
            }
            let both = market["in_both"].as_u64().unwrap();
            assert!(both > 0, "{market}");
            assert!(shown.contains(&format!("Both made {both} of these trades")));
            assert!(shown.contains("Too few trades to conclude anything"));
            assert!(shown.contains("too early to tell"));
        }
        pages
    };
    for page in &pages {
        assert!(page.contains("Paper money"), "{page}");
    }
    // Each reason stands there once.
    let rebalanced = pages[3].split("rebalance").skip(1);
    assert!(
        rebalanced
            .clone()
            .any(|rest| rest.starts_with(" (") && rest.contains(" times)"))
    );
    assert!(!pages[3].contains("rebalance; rebalance"), "{}", pages[3]);
    // A basket that chooses from a list belongs here too.
    assert!(
        pages[3].contains("A basket that chooses from a list of 2 symbols: INFY.NS, RELIANCE.NS.")
    );
    assert!(
        pages[1].contains("sma(3) crosses above sma(8)"),
        "{}",
        pages[1]
    );
    // Each in its own currency, and never together.
    assert!(pages[2].contains('$') && !pages[2].contains('₹'));
    assert!(pages[1].contains('₹') && !pages[1].contains('$'));
    assert!(!pages[0].contains('₹') && !pages[0].contains('$'));
    std::fs::remove_dir_all(&dir).unwrap();
}

fn names_of(desk: &Result<Desk, String>) -> Vec<&str> {
    let all = &desk.as_ref().unwrap().strategies;
    all.iter().map(|one| one.name.as_str()).collect()
}

/// Two people whose strategies made the same percents see the same page, however much money is in it.
#[tokio::test]
async fn hidden_amounts_are_in_nothing_that_stays() {
    let dir = account("hidden", &THREE, DAYS);
    let page = async |times: Decimal| {
        let (mut desk, mut studied) = (numbered(&dir), studied(&dir).await);
        for row in desk
            .as_mut()
            .unwrap()
            .strategies
            .iter_mut()
            .flat_map(|one| &mut one.trades)
        {
            row.quantity *= times;
            row.result = row.result.map(|result| result * times);
            row.notes = vec![format!("₹{} of it", dec!(1000) * times)];
        }
        for part in &mut studied.parts {
            let measured = part.measured.as_mut().unwrap();
            let r = &mut measured.returns;
            for amount in [&mut r.profit, &mut r.charges, &mut r.dividends] {
                *amount *= times;
            }
            r.set_aside = r.set_aside.map(|money| money * times);
            let index = r.index.as_mut().unwrap();
            index.profit *= times;
            for day in &mut measured.days {
                day.value *= times;
                day.index = day.index.map(|value| value * times);
            }
            part.unsure
                .push(format!("MADEUP: there are {times} in your holdings"));
        }
        for (comparison, prices) in studied.drifts.values_mut().map(|d| d.as_mut().unwrap()) {
            prices.push(format!("`run` also sold {times} AAPL"));
            for market in &mut comparison.markets {
                market.run.charges *= times;
                market.backtest.charges *= times;
                for trade in market.only_run.iter_mut().chain(&mut market.only_backtest) {
                    trade.qty *= times;
                    trade.price *= times;
                    trade.reason = Some(format!("the backtest already held {times}"));
                }
            }
        }
        pages(&desk, known(studied))
    };
    let one = page(dec!(1)).await;
    assert!(one[1].contains("Money it used at most"));
    for times in [dec!(3.7), dec!(0.01), dec!(4100)] {
        for (a, b) in one.iter().zip(page(times).await) {
            assert_ne!(a == &b, a.contains("Money it used at most"), "{times}");
            assert_eq!(when_hidden(a), when_hidden(&b), "{times}");
        }
    }
    let hidden = when_hidden(&one[1]);
    assert!(!hidden.contains('₹'), "{hidden}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn texts_of_others_are_escaped() {
    let dir = account("escape", &THREE[..1], DAYS);
    let evil = "<img src=x> \"q\" 'a'";
    let (mut desk, mut studied) = (numbered(&dir), studied(&dir).await);
    let one = &mut desk.as_mut().unwrap().strategies[0];
    one.name = evil.into();
    one.start.as_mut().unwrap().symbols = vec![evil.into()];
    one.start.as_mut().unwrap().resolution = evil.into();
    one.start.as_mut().unwrap().decided = Some(evil.into());
    for row in &mut one.trades {
        row.symbol = evil.into();
        row.reasons = vec![evil.into()];
        row.notes = vec![evil.into()];
    }
    let part = &mut studied.parts[0];
    part.title = evil.into();
    part.index = Some(evil.into());
    part.unsure = vec![evil.into(), format!("No comparison: `{evil}`")];
    part.about = vec![evil.into()];
    part.measured.as_mut().unwrap().verdict.why = evil.into();
    let (mut comparison, _) = studied.drifts.remove("cross").unwrap().unwrap();
    comparison.notes = vec![evil.into()];
    let market = &mut comparison.markets[0];
    market.too_few_trades = Some(evil.into());
    let mut trade = market.only_run.first().cloned();
    for trade in trade.iter_mut() {
        trade.symbol = evil.into();
        trade.signal = evil.into();
        trade.reason = Some(evil.into());
        trade.signal_reason = Some(evil.into());
    }
    market.only_backtest.extend(trade);
    studied
        .drifts
        .insert(evil.into(), Ok((comparison, vec![evil.into()])));
    let mut all = pages(&desk, known(studied));
    all.extend(pages(&desk, Later::Failed(evil.into())));
    all.extend(pages(&Err(evil.into()), Later::Asking));
    for page in &all {
        assert!(!page.contains("<img") && !page.contains("\"q\""), "{page}");
        assert!(page.contains("&lt;img"), "{page}");
    }
    // In a command it is one word.
    assert!(all[1].contains("stockwise compare &#39;&lt;img src=x&gt; &quot;q&quot; &#39;\\&#39;&#39;a&#39;\\&#39;&#39;&#39;"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn short_histories_say_that_they_are_short() {
    let empty = Ok(Desk::default());
    let page = &pages(&empty, Later::Failed("there is no strategy".into()))[0];
    assert!(page.contains("No strategy has run on paper yet."), "{page}");
    assert!(page.contains("stockwise run sma-cross") && !page.contains("no strategy:"));

    // It began on the last evening: there is no bar since.
    let dir = account("none", &[(CROSS, &["TCS.NS"], DAYS - 1)], DAYS);
    let all = pages(&numbered(&dir), known(studied(&dir).await));
    let shown = text(&all[1]);
    assert!(shown.contains("with no trade yet"), "{shown}");
    assert!(shown.contains("It has not traded yet."), "{shown}");
    assert!(shown.contains("Not compared: no bar has ended"), "{shown}");
    assert!(shown.contains("stockwise compare cross"), "{shown}");
    std::fs::remove_dir_all(&dir).unwrap();

    // One closing price is no line.
    let dir = account("one", &THREE[..1], DAYS);
    let mut one = studied(&dir).await;
    one.parts[0].measured.as_mut().unwrap().days.truncate(1);
    let page = &pages(&numbered(&dir), known(one))[1];
    assert!(page.contains("too few closing prices for a line"), "{page}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn what_is_missing_is_named() {
    let dir = account("missing", &THREE, DAYS);
    let desk = numbered(&dir);
    let mut studied = studied(&dir).await;
    let part = &mut studied.parts[0];
    let measured = part.measured.as_mut().unwrap();
    measured.returns.index = None;
    for day in &mut measured.days {
        (day.index, day.index_growth) = (None, None);
    }
    part.index = None;
    part.unsure = vec!["No comparison: the prices of ^NSEI are not known.".into()];
    studied
        .drifts
        .insert("cross".into(), Err("no prices are saved yet".into()));
    let later = known(studied);
    let all = pages_on(&desk, &later, Some("no <network>"), day(END));
    assert!(all[0].contains("of 2 paper strategies"), "{}", all[0]);
    assert!(all[0].contains("1 has no result to compare yet."));
    assert!(all[1].contains("<h1>cross made "), "{}", all[1]);
    assert!(all[1].contains("<p>No comparison: the prices of ^NSEI are not known.</p>"));
    assert!(all[1].contains("Not compared: no prices are saved yet."));
    for page in &all {
        assert!(page.contains("could not be worked out again: no &lt;network&gt;"));
        assert!(!page.contains("These numbers are old"));
    }
    let later_on = pages_on(&desk, &later, None, day(END + 9 * DAY_NS));
    assert!(later_on[1].contains("<strong>These numbers are old:</strong>"));

    let asking = pages(&desk, Later::Asking);
    for page in &asking {
        assert!(page.contains("data-waiting"), "{page}");
    }
    // What is on the disk is there at once.
    assert!(asking[1].contains("sma(3) crosses above sma(8)"));
    let failed = pages(&desk, Later::Failed("no network".into()));
    assert!(failed[1].contains("not known now: no network") && !failed[1].contains("data-waiting"));
    for page in all.iter().chain(&later_on).chain(&asking).chain(&failed) {
        whole(page);
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Every element that opens also closes, and no number is none.
fn whole(html: &str) {
    for tag in [
        "div", "section", "svg", "table", "tr", "td", "th", "p", "span", "a", "ul", "li",
        "details", "h1", "h2", "h3", "small", "strong", "code", "em",
    ] {
        let open =
            html.matches(&format!("<{tag}>")).count() + html.matches(&format!("<{tag} ")).count();
        assert_eq!(open, html.matches(&format!("</{tag}>")).count(), "{tag}");
    }
    for bad in ["NaN", "inf\"", " style=", "<form", "<script"] {
        assert!(!html.contains(bad), "{bad}: {html}");
    }
}

#[test]
fn a_start_or_a_trade_changes_the_state() {
    let dir = account("state", &THREE, DAYS);
    let desk = numbered(&dir).unwrap();
    assert_eq!(desk.state(), numbered(&dir).unwrap().state());
    let mut later = desk.clone();
    later.strategies[1].trades.pop();
    assert_ne!(later.state(), desk.state());
    let mut later = desk.clone();
    later.strategies[0].starts += 1;
    assert_ne!(later.state(), desk.state());
    let pick = &desk.strategies[2];
    let start = pick.start.as_ref().unwrap();
    assert!(start.basket && start.screen && !start.on_now && !start.once);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Buys on the first evening and keeps the share.
const KEEP: &str = "name = \"keep\"\nkind = \"rules\"\norder_qty = \"30\"\nentry = [\"close > 1\"]\nexit = [\"close < 1\"]\n";

/// A dividend that the account booked is in the return of `run` as `compare` prints it, and in that of `report`. The page
/// shows the same two numbers.
#[tokio::test]
async fn a_booked_dividend_is_in_the_numbers_of_the_page() {
    let dir = account("paid", &[(KEEP, &[PAYS], 20)], DAYS);
    let drift = |studied: &Studied| {
        let (comparison, _) = studied.drifts["keep"].as_ref().unwrap();
        serde_json::to_value(comparison).unwrap()
    };
    let value = |json: &serde_json::Value, of: &str| -> Decimal {
        let text = json["markets"][0][of]["final_value"].as_str().unwrap();
        text.parse().unwrap()
    };
    let before = drift(&studied(&dir).await);
    let mut paper = PaperBackplane::open(&dir.join("paper.db")).unwrap();
    let booked_ns = dividend().ex_ns + 1;
    let booked = paper.credit_dividend(&dividend(), Currency::INR, booked_ns);
    assert_eq!(booked.unwrap().unwrap().cash, dec!(75));
    drop(paper);

    let studied = studied(&dir).await;
    let after = drift(&studied);
    assert_eq!(
        after["markets"][0]["initial_cash"],
        before["markets"][0]["initial_cash"]
    );
    assert_eq!(value(&after, "run"), value(&before, "run") + dec!(75));
    // The backtest made the same trade and got the same dividend. Its order costs a little more for its size.
    let apart = value(&after, "run") - value(&after, "backtest");
    assert!((dec!(0)..dec!(1)).contains(&apart), "{apart}");
    let measured = studied.parts[0].measured.clone().unwrap();
    assert_eq!(measured.returns.dividends, dec!(75));
    let growth = measured.days.last().unwrap().growth;

    let page = text(&pages(&numbered(&dir), known(studied))[1]);
    let pct = |of: &str| {
        let pct = after["markets"][0][of]["return_pct"].as_f64();
        strategies_page::plain(pct.unwrap())
    };
    let both = format!(
        "On paper {}, in the backtest {}.",
        pct("run"),
        pct("backtest")
    );
    assert!(page.contains(&both), "{both}: {page}");
    let own = strategies_page::plain((growth - 1.0) * 100.0);
    assert!(page.contains(own.trim_start_matches('−')), "{own}: {page}");
    assert!(
        page.contains("<td>Dividends in it</td><td>₹75</td>"),
        "{page}"
    );
    assert!(
        page.contains("The returns include dividends: 75.00 INR for <code>run</code> and 75.00 INR for the backtest."),
        "{page}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The page shows the difference that `compare` prints, and both are that of the two numbers beside it.
#[tokio::test]
async fn differences_are_those_of_the_numbers_shown() {
    let dir = account("apart", &THREE[..1], DAYS);
    let mut studied = studied(&dir).await;
    let (comparison, _) = studied.drifts.get_mut("cross").unwrap().as_mut().unwrap();
    let market = &mut comparison.markets[0];
    (market.run.return_pct, market.backtest.return_pct) = (9.474, 9.265);
    let last = studied.parts[0].measured.as_mut().unwrap();
    let last = last.days.last_mut().unwrap();
    (last.growth, last.index_growth) = (1.09474, Some(1.092651));
    let pages = pages(&numbered(&dir), known(studied));
    for page in &pages {
        assert!(
            page.contains("+0.20</td>") && !page.contains("0.21</td>"),
            "{page}"
        );
    }
    assert!(pages[1].contains("cross is 0.20 points ahead of its index so far."));
    std::fs::remove_dir_all(&dir).unwrap();
}
