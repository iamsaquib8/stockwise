use super::*;
use crate::cli::error::CliError;
use async_trait::async_trait;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use std::path::PathBuf;
use stockwise_engine::money_weighted::Yearly;
use stockwise_types::{Bar, Dividend, Price, Split, SplitRatio, Tick};
use stockwise_venues::{History, OddBar, VenueError};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
/// The National Stock Exchange opens at 09:15 in India.
const OPEN_NS: i64 = (3 * 60 + 45) * 60 * 1_000_000_000;

pub(in crate::cli) fn day(text: &str) -> NaiveDate {
    text.parse().unwrap()
}

pub(in crate::cli) fn ns(on: NaiveDate) -> i64 {
    i64::from(on.to_epoch_days()) * DAY_NS + OPEN_NS
}

/// Made-up shares with one price for every day of the week.
pub(in crate::cli) struct Feed {
    /// Symbol, price before `split_on`, price from then on.
    pub(in crate::cli) prices: Vec<(&'static str, Decimal, Decimal)>,
    pub(in crate::cli) dividends: Vec<(&'static str, &'static str, Decimal)>,
    pub(in crate::cli) split: Option<(&'static str, &'static str, i64)>,
    pub(in crate::cli) down: bool,
    /// The one symbol for which the connection fails.
    pub(in crate::cli) slow: Option<&'static str>,
    /// The last day with trading.
    pub(in crate::cli) until: &'static str,
    /// A share that has not traded since [`CHANGE`]. The source goes on giving its last price.
    pub(in crate::cli) halted: Option<&'static str>,
    /// Days that the feed itself noticed as odd, and whether it left them out.
    pub(in crate::cli) odd: Vec<(&'static str, &'static str, bool)>,
}

impl Default for Feed {
    fn default() -> Self {
        Self {
            prices: vec![
                ("TCS.NS", dec!(100), dec!(150)),
                ("INFY.NS", dec!(200), dec!(200)),
                (FUND, dec!(50), dec!(60)),
                ("AAPL", dec!(100), dec!(150)),
                ("^SP500TR", dec!(1000), dec!(1100)),
            ],
            dividends: vec![],
            split: None,
            down: false,
            slow: None,
            until: "2027-12-31",
            halted: None,
            odd: vec![],
        }
    }
}

/// The day from which each share has its second price.
const CHANGE: &str = "2025-06-02";

#[async_trait]
impl MarketFeed for Feed {
    fn id(&self) -> &str {
        "made-up"
    }

    async fn fetch_quote(&self, _: &InstrumentId) -> Result<Tick, VenueError> {
        unreachable!("the report uses daily prices only")
    }

    async fn fetch_bars(
        &self,
        _: &InstrumentId,
        _: &str,
        _: usize,
    ) -> Result<Vec<Bar>, VenueError> {
        unreachable!("the report asks for a range")
    }

    async fn fetch_history(
        &self,
        id: &InstrumentId,
        resolution: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<History, VenueError> {
        assert_eq!(resolution, "1d");
        if self.down || self.slow == Some(id.symbol()) {
            return Err(VenueError::Disconnected("no connection".into()));
        }
        let known = self.prices.iter().find(|(s, ..)| *s == id.symbol());
        let Some((symbol, before, after)) = known else {
            return Err(VenueError::NotFound(id.to_string()));
        };
        let odd: Vec<OddBar> = self
            .odd
            .iter()
            .filter(|(s, ..)| s == symbol)
            .map(|(_, on, left_out)| {
                let open = ns(day(on));
                OddBar::new(open, open + 6 * 3_600 * 1_000_000_000, 19_800, *left_out)
            })
            .collect();
        let gone = |open: &i64| odd.iter().any(|o| o.left_out && o.open_ts_ns == *open);
        let bars = (from_ns.div_euclid(DAY_NS)..=to_ns.div_euclid(DAY_NS))
            .map(|d| d * DAY_NS + OPEN_NS)
            .filter(|open| (from_ns..=to_ns).contains(open) && *open <= ns(day(self.until)))
            .filter(|open| !gone(open))
            .map(|open_ts_ns| {
                let price = if open_ts_ns < ns(day(CHANGE)) {
                    before
                } else {
                    after
                };
                let price = Price::try_new(*price).unwrap();
                Bar {
                    instrument: id.clone(),
                    open_ts_ns,
                    close_ts_ns: open_ts_ns + 6 * 3_600 * 1_000_000_000,
                    open: price,
                    high: price,
                    low: price,
                    close: price,
                    volume: if self.halted == Some(*symbol) && open_ts_ns >= ns(day(CHANGE)) {
                        Decimal::ZERO
                    } else {
                        dec!(1000)
                    },
                }
            })
            .collect();
        let dividends = self.dividends.iter().filter(|(s, ..)| s == symbol);
        Ok(History {
            bars,
            dividends: dividends
                .map(|(_, on, amount)| Dividend {
                    instrument: id.clone(),
                    ex_ns: ns(day(on)),
                    amount: *amount,
                })
                .collect(),
            splits: self
                .split
                .iter()
                .filter(|(s, ..)| s == symbol)
                .map(|(_, on, new)| Split {
                    instrument: id.clone(),
                    ex_ns: ns(day(on)),
                    ratio: SplitRatio::try_new((*new).into(), Decimal::ONE),
                })
                .collect(),
            odd,
            ..History::default()
        })
    }
}

pub(in crate::cli) fn line(symbol: &str, on: &str, side: &str, qty: &str, value: &str) -> Value {
    json!({
        "id": format!("{on}-{side}-{value}"), "date": on, "time": null, "side": side,
        "isin": "INE000A00000", "symbol": symbol, "name": "MADE UP LIMITED", "exchange": "NSE",
        "quantity": qty, "price": "1", "value": value, "currency": "INR", "charges": "0"
    })
}

/// A folder with `trades` in it as the import saves them.
pub(in crate::cli) fn folder(tag: &str, trades: &[Value]) -> PathBuf {
    let folder = std::env::temp_dir().join(format!("sw-returns-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let file = json!({"format": 1, "broker": "groww", "trades": trades});
    std::fs::write(folder.join("groww-trades.json"), file.to_string()).unwrap();
    folder
}

/// The holdings as their import saves them: symbol and quantity, and one share without a symbol.
fn add_holdings(folder: &Path, held: &[(&str, &str)], unmatched: Option<&str>) {
    let share = |symbol: &str, quantity: &str| {
        json!({"isin": format!("IN-{symbol}"), "symbol": symbol, "name": symbol,
               "quantity": quantity, "average_price": "1", "reason": "no symbol"})
    };
    let held: Vec<Value> = held.iter().map(|(s, q)| share(s, q)).collect();
    let left_out: Vec<Value> = unmatched.iter().map(|name| share(name, "5")).collect();
    let file = json!({"format": 1, "broker": "groww", "as_of": "2026-12-20",
                      "holdings": held, "left_out": left_out});
    std::fs::write(folder.join("groww.json"), file.to_string()).unwrap();
}

async fn of(tag: &str, feed: &Feed, trades: &[Value], to: &str) -> Report {
    let folder = folder(tag, trades);
    let report = report(feed, &folder, Some(day(to)), ns(day("2026-12-24"))).await;
    std::fs::remove_dir_all(&folder).unwrap();
    report.unwrap()
}

#[tokio::test]
async fn saved_trades_are_measured_against_the_fund() {
    let trades = [line("TCS.NS", "2025-01-01", "buy", "10", "1000")];
    let report = of("plain", &Feed::default(), &trades, "2026-01-01").await;
    let r = &report.returns;
    assert_eq!(
        (r.paid_in, r.value, r.profit),
        (dec!(1000), dec!(1500), dec!(500))
    );
    assert_eq!(r.index.as_ref().unwrap().value, dec!(1200));
    assert!(matches!(r.yearly, Yearly::Rate { rate } if (rate - 0.5).abs() < 1e-6));

    let text = show::text(&report);
    for part in [
        "1 January 2025 to 1 January 2026",
        "NIFTYBEES.NS",
        FUND_NAME,
        "50.0%",
        "20.0%",
        "300.00 more than",
        "too early to tell",
        "11 whole months so far",
    ] {
        assert!(text.contains(part), "no `{part}` in:\n{text}");
    }
    let out = show::json(&report);
    assert_eq!(out["profit"], "500.00");
    assert_eq!(out["index"]["profit"], "200.00");
    assert_eq!(out["index"]["symbol"], FUND);
    assert_eq!(
        out["index"]["dividends"],
        "kept in the fund and in its price"
    );
    assert_eq!(out["verdict"]["verdict"], "too_early");
    assert_eq!(out["yearly"]["status"], "rate");
}

#[tokio::test]
async fn unknown_charges_are_estimated_and_the_report_says_so() {
    let mut trade = line("TCS.NS", "2025-01-01", "buy", "10", "1000");
    trade["charges"] = Value::Null;
    let report = of("charges", &Feed::default(), &[trade], "2025-02-01").await;
    let r = &report.returns;
    assert_eq!((r.charges_estimated, r.charges_unknown), (1, 0));
    // The file is Groww's. Brokerage 5, the smallest, tax 1, stamp duty 0.15, exchange and SEBI 0.0317, and
    // 18% GST on brokerage and fees.
    assert_eq!(r.charges, dec!(7.09));
    let text = show::text(&report);
    assert!(text.contains("estimate"), "{text}");
    assert!(text.contains("less than a year"), "{text}");
    assert!(!text.contains('%'), "{text}");
    assert_eq!(show::json(&report)["charges"]["estimated_trades"], 1);
    assert_eq!(show::json(&report)["yearly"]["status"], "too_short");
}

#[tokio::test]
async fn a_split_after_the_buy_is_applied_to_the_trade() {
    let feed = Feed {
        split: Some(("TCS.NS", "2025-03-03", 10)),
        dividends: vec![
            ("TCS.NS", "2025-07-01", dec!(2)),
            ("TCS.NS", "2025-02-03", dec!(1)),
        ],
        ..Feed::default()
    };
    // One old share for 1,000 is ten of today for 100 each.
    let trades = [line("TCS.NS", "2025-01-01", "buy", "1", "1000")];
    let report = of("split", &feed, &trades, "2026-01-01").await;
    let r = &report.returns;
    assert!(r.left_out.is_empty(), "{:?}", r.left_out);
    assert_eq!(
        (r.shares[0].qty, r.value, r.dividends),
        (dec!(10), dec!(1500), dec!(30))
    );
    let out = show::json(&report);
    assert_eq!(
        out["dividends"],
        json!([{"symbol": "TCS.NS", "year": 2025, "amount": "30.00"}])
    );
    assert!(show::text(&report).contains("before tax"));
}

#[tokio::test]
async fn what_cannot_be_measured_is_named_with_the_reason() {
    let mut dollars = line("AAPL", "2025-01-01", "buy", "1", "200");
    dollars["currency"] = "USD".into();
    let trades = [
        line("TCS.NS", "2025-01-01", "buy", "10", "1000"),
        line("GONE.NS", "2025-01-01", "buy", "1", "100"),
        dollars,
    ];
    let report = of("named", &Feed::default(), &trades, "2026-01-01").await;
    assert_eq!(report.returns.paid_in, dec!(1000));
    let left: Vec<_> = report
        .returns
        .left_out
        .iter()
        .map(|l| l.share.as_str())
        .collect();
    assert_eq!(left, ["AAPL", "GONE.NS"]);
    let text = show::text(&report);
    for part in ["AAPL", "USD", "GONE.NS"] {
        assert!(text.contains(part), "no `{part}` in:\n{text}");
    }
    assert_eq!(show::json(&report)["left_out"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn when_nothing_can_be_measured_no_zero_stands_for_it() {
    // Yahoo no longer knows the only share.
    let trades = [line("GONE.NS", "2025-01-01", "buy", "1", "100")];
    let report = of("unknown", &Feed::default(), &trades, "2026-01-01").await;
    let text = show::text(&report);
    assert!(text.contains("GONE.NS") && !text.contains("0.00"), "{text}");
    let out = show::json(&report);
    for field in [
        "profit",
        "value",
        "paid_in",
        "sold_for",
        "dividends_received",
    ] {
        assert_eq!(out[field], Value::Null, "{field}");
    }
    assert_eq!(out["charges"]["total"], Value::Null);
}

#[tokio::test]
async fn without_a_connection_there_is_an_error_and_no_report() {
    let feed = Feed {
        down: true,
        ..Feed::default()
    };
    let folder = folder("down", &[line("TCS.NS", "2025-01-01", "buy", "1", "100")]);
    let err = report(&feed, &folder, None, ns(day("2026-12-24"))).await;
    std::fs::remove_dir_all(&folder).unwrap();
    assert!(format!("{:#}", err.err().unwrap()).contains("no connection"));
}

#[tokio::test]
async fn without_the_fund_the_shares_are_still_shown() {
    let mut feed = Feed::default();
    feed.prices.retain(|(symbol, ..)| *symbol != FUND);
    let trades = [line("TCS.NS", "2025-01-01", "buy", "10", "1000")];
    let report = of("no-fund", &feed, &trades, "2026-01-01").await;
    assert_eq!(
        (report.returns.profit, &report.returns.index),
        (dec!(500), &None)
    );
    let text = show::text(&report);
    assert!(text.contains("No comparison with the index"), "{text}");
    assert_eq!(show::json(&report)["index"], Value::Null);
}

#[tokio::test]
async fn no_saved_trades_say_how_to_get_them() {
    let missing = std::env::temp_dir().join(format!("sw-returns-none-{}", std::process::id()));
    let now = ns(day("2026-12-24"));
    let err = report(&Feed::default(), &missing, None, now)
        .await
        .err()
        .unwrap();
    assert!(err.downcast_ref::<CliError>().is_some());
    assert!(
        err.to_string().contains("stockwise holdings trades"),
        "{err}"
    );

    let folder = folder("later", &[line("TCS.NS", "2025-01-01", "buy", "1", "100")]);
    let future = report(&Feed::default(), &folder, Some(day("2027-01-01")), now).await;
    assert!(future.err().unwrap().to_string().contains("2027-01-01"));
    let early = report(&Feed::default(), &folder, Some(day("2024-12-31")), now).await;
    assert!(early.err().unwrap().to_string().contains("2025-01-01"));
    std::fs::write(
        folder.join("groww-trades.json"),
        r#"{"format": 2, "broker": "groww", "trades": []}"#,
    )
    .unwrap();
    let newer = report(&Feed::default(), &folder, None, now).await;
    let newer = format!("{:#}", newer.err().unwrap());
    std::fs::remove_dir_all(&folder).unwrap();
    assert!(
        newer.contains("groww-trades.json") && newer.contains("newer"),
        "{newer}"
    );
}

#[tokio::test]
async fn it_ends_on_the_last_day_with_a_price_and_names_later_trades() {
    let feed = Feed {
        until: "2026-12-23",
        ..Feed::default()
    };
    let folder = folder(
        "latest",
        &[
            line("TCS.NS", "2026-01-01", "buy", "1", "150"),
            line("TCS.NS", "2026-12-24", "buy", "1", "150"),
        ],
    );
    // 02:00 on 25 December in India is still the 24th in UTC.
    let now = ns(day("2026-12-24")) + 17 * 3_600 * 1_000_000_000;
    let latest = report(&feed, &folder, None, now).await.unwrap();
    let today = report(&feed, &folder, Some(day("2026-12-25")), now).await;
    std::fs::remove_dir_all(&folder).unwrap();
    assert_eq!(
        (latest.returns.as_of, latest.returns.trades),
        (day("2026-12-23"), 1)
    );
    let text = show::text(&latest);
    assert!(text.contains("1 trade after 23 December 2026"), "{text}");
    assert_eq!(today.unwrap().returns.trades, 2);
}

#[tokio::test]
async fn a_share_left_out_later_does_not_matter_for_an_earlier_day() {
    let mut dollars = line("AAPL", "2026-06-01", "buy", "1", "200");
    dollars["currency"] = "USD".into();
    let trades = [line("TCS.NS", "2025-01-01", "buy", "1", "100"), dollars];
    let report = of("later-left", &Feed::default(), &trades, "2026-03-31").await;
    assert!(report.returns.left_out.is_empty());
}

#[tokio::test]
async fn shares_that_do_not_follow_from_the_trades_are_left_out() {
    let trades = [
        line("TCS.NS", "2025-01-01", "buy", "10", "1000"),
        line("INFY.NS", "2025-01-01", "buy", "1", "200"),
    ];
    let folder = folder("differ", &trades);
    let now = ns(day("2026-12-24"));
    let unknown = report(&Feed::default(), &folder, None, now).await.unwrap();
    add_holdings(
        &folder,
        &[("TCS.NS", "10"), ("INFY.NS", "3")],
        Some("MADE UP LIMITED"),
    );
    let compared = report(&Feed::default(), &folder, None, now).await.unwrap();
    std::fs::remove_dir_all(&folder).unwrap();

    assert!(unknown.returns.left_out.is_empty());
    assert!(
        show::text(&unknown).contains("holdings import"),
        "{}",
        show::text(&unknown)
    );

    let left: Vec<_> = compared
        .returns
        .left_out
        .iter()
        .map(|l| l.share.as_str())
        .collect();
    assert_eq!(left, ["INFY.NS", "MADE UP LIMITED"]);
    assert_eq!(compared.returns.paid_in, dec!(1000));
    let text = show::text(&compared);
    assert!(
        text.contains("3 in your holdings") && text.contains("1 by your trades"),
        "{text}"
    );
    assert!(!text.contains("holdings import"), "{text}");
}

#[tokio::test]
async fn a_share_that_no_longer_trades_has_no_price() {
    let feed = Feed {
        halted: Some("TCS.NS"),
        ..Feed::default()
    };
    let trades = [
        line("TCS.NS", "2025-01-01", "buy", "1", "100"),
        line("INFY.NS", "2025-01-01", "buy", "1", "200"),
    ];
    let report = of("halted", &feed, &trades, "2026-01-01").await;
    let left = &report.returns.left_out;
    assert_eq!(left.len(), 1);
    assert!(left[0].why.contains("2025-06-01"), "{left:?}");
}

#[tokio::test]
async fn days_that_the_feed_left_out_are_named() {
    let feed = Feed {
        odd: vec![
            ("TCS.NS", "2025-12-31", true),
            // Kept, with a wider range: it is priced, so there is nothing to say.
            ("TCS.NS", "2025-12-30", false),
            (FUND, "2025-03-03", true),
        ],
        ..Feed::default()
    };
    let trades = [line("TCS.NS", "2025-01-01", "buy", "10", "1000")];
    let report = of("odd", &feed, &trades, "2026-01-01").await;
    let text = show::text(&report);
    for part in [
        "TCS.NS on 2025-12-31 that",
        "NIFTYBEES.NS on 2025-03-03 that",
    ] {
        assert!(text.contains(part), "no `{part}` in:\n{text}");
    }
    assert!(!text.contains("2025-12-30"), "{text}");
}

#[tokio::test]
async fn the_index_in_debt_is_explained() {
    let trades = [
        line("TCS.NS", "2025-01-01", "buy", "10", "1000"),
        line("TCS.NS", "2025-06-03", "sell", "9", "1350"),
    ];
    let report = of("debt", &Feed::default(), &trades, "2026-01-01").await;
    let text = show::text(&report);
    assert!(text.contains("3 June 2025"), "{text}");
    assert!(text.contains("more than the fund was worth"), "{text}");
}

#[tokio::test]
async fn a_damaged_trade_is_refused_with_the_name_of_the_file() {
    for (tag, field, value) in [
        ("year", "date", "0202-01-01"),
        ("value", "value", "10000000000000000000000"),
        ("quantity", "quantity", "0"),
    ] {
        let mut trade = line("TCS.NS", "2025-01-01", "buy", "1", "100");
        trade[field] = value.into();
        let folder = folder(tag, &[trade]);
        let err = report(&Feed::default(), &folder, None, ns(day("2026-12-24"))).await;
        std::fs::remove_dir_all(&folder).unwrap();
        let err = format!("{:#}", err.err().unwrap());
        assert!(err.contains("Groww"), "{err}");
    }
}

#[tokio::test]
async fn the_report_gives_no_advice_and_no_promise() {
    let trades = [line("TCS.NS", "2025-01-01", "buy", "10", "1000")];
    let text = show::text(&of("advice", &Feed::default(), &trades, "2026-01-01").await);
    assert!(text.contains("record of the past"), "{text}");
    for word in ["should", "will earn", "expect", "recommend", "guarantee"] {
        assert!(!text.contains(word), "`{word}` in:\n{text}");
    }
}

/// Add the trades of Zerodha to `folder`, without charges, as its tradebook has none.
fn add_zerodha(folder: &Path, trades: &[Value]) {
    let mut trades = trades.to_vec();
    for trade in &mut trades {
        trade["charges"] = Value::Null;
    }
    let file = json!({"format": 1, "broker": "zerodha", "trades": trades});
    std::fs::write(folder.join("zerodha-trades.json"), file.to_string()).unwrap();
}

/// One buy in two parts, a sale in three, and one more sale on the next day.
fn in_parts() -> [Value; 6] {
    [
        line("TCS.NS", "2025-01-01", "buy", "6", "600"),
        line("TCS.NS", "2025-01-01", "buy", "4", "400"),
        line("TCS.NS", "2025-07-01", "sell", "1", "150"),
        line("TCS.NS", "2025-07-01", "sell", "2", "300"),
        line("TCS.NS", "2025-07-01", "sell", "1", "150"),
        line("TCS.NS", "2025-07-02", "sell", "1", "150"),
    ]
}

#[tokio::test]
async fn zerodha_takes_the_depository_charge_once_for_a_share_and_day() {
    let folder = folder("zerodha", &[]);
    std::fs::remove_file(folder.join("groww-trades.json")).unwrap();
    add_zerodha(&folder, &in_parts());
    let report = report(
        &Feed::default(),
        &folder,
        Some(day("2026-01-01")),
        ns(day("2026-12-24")),
    )
    .await;
    std::fs::remove_dir_all(&folder).unwrap();
    let report = report.unwrap();
    let r = &report.returns;
    // Worked out apart from the program, on each day's money, no brokerage:
    // bought for 1,000: tax 1, stamp duty 0.15, exchange and SEBI 0.0317, 18% GST on these two: 1.19.
    // sold for 600: tax 0.60, exchange and SEBI 0.01902, GST, depository 15.34: 15.96.
    // sold for 150: tax 0.15, exchange and SEBI 0.004755, GST, depository 15.34: 15.50.
    assert_eq!(r.charges, dec!(32.65));
    assert_eq!((r.trades, r.charges_estimated), (6, 6));
    assert_eq!((r.paid_in, r.taken_out), (dec!(1001.19), dec!(718.54)));
    assert_eq!((r.value, r.profit), (dec!(750), dec!(467.35)));
    let text = show::text(&report);
    assert!(text.contains("no charges for 6 of 6 trades"), "{text}");
    assert!(
        text.contains("your Zerodha holdings are not imported"),
        "{text}"
    );
}

#[tokio::test]
async fn a_share_held_at_two_brokers_is_one_share_with_the_charges_of_each() {
    let mut at_groww = line("TCS.NS", "2025-01-01", "buy", "10", "1000");
    at_groww["charges"] = Value::Null;
    let folder = folder("both", &[at_groww]);
    add_zerodha(&folder, &in_parts());
    let (feed, now) = (Feed::default(), ns(day("2026-12-24")));
    let to = Some(day("2026-01-01"));
    let both = report(&feed, &folder, to, now).await.unwrap();
    // The holdings of each broker are compared with its own trades only.
    add_holdings(&folder, &[("TCS.NS", "10")], None);
    let agrees = report(&feed, &folder, to, now).await.unwrap();
    add_holdings(&folder, &[("TCS.NS", "15")], None);
    let differs = report(&feed, &folder, to, now).await.unwrap();
    std::fs::remove_dir_all(&folder).unwrap();

    let r = &both.returns;
    assert_eq!(
        (r.shares.len(), r.shares[0].qty, r.trades),
        (1, dec!(15), 7)
    );
    // 7.09 at Groww and 32.65 at Zerodha, as worked out in the tests of each.
    assert_eq!((r.charges, r.value), (dec!(39.74), dec!(2250)));
    assert_eq!(agrees.returns.shares[0].qty, dec!(15));
    let text = show::text(&agrees);
    assert!(text.contains("your Zerodha holdings are not"), "{text}");
    assert!(!text.contains("your Groww holdings are not"), "{text}");
    // Then nobody knows which trades are missing, so the whole share is left out.
    assert!(differs.returns.shares.is_empty());
    assert_eq!(differs.returns.left_out[0].share, "TCS.NS");
}
